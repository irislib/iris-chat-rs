use crate::core::AppCore;
use crate::state::AppState;
use crate::updates::{AppUpdate, CoreMsg};
use crate::user_profile;
use crate::{
    catch_core_batch, handle_core_batch_responsive, is_foreground_core_msg, recv_core_batch,
    CoreQueueMetrics, CoreRecoveryState, FfiDatabase, CORE_RESTART_TOAST,
};
use flume::{Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::thread;

pub(crate) struct CoreSupervisor {
    pub(crate) data_dir: String,
    pub(crate) update_tx: Sender<AppUpdate>,
    pub(crate) core_sender: Sender<CoreMsg>,
    pub(crate) priority_sender: Sender<CoreMsg>,
    pub(crate) foreground_rx: Receiver<CoreMsg>,
    pub(crate) background_rx: Receiver<CoreMsg>,
    pub(crate) shared_state: Arc<RwLock<AppState>>,
    pub(crate) shared_db: Arc<RwLock<Option<FfiDatabase>>>,
    pub(crate) runtime_handle: Arc<RwLock<Option<tokio::runtime::Handle>>>,
    pub(crate) shared_user_profiles: user_profile::SharedUserProfiles,
    pub(crate) queue_metrics: Arc<CoreQueueMetrics>,
    pub(crate) recovery: Arc<CoreRecoveryState>,
}

pub(crate) fn spawn_core_supervisor(
    core: AppCore,
    supervisor: CoreSupervisor,
    completion: Sender<()>,
) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("iris-core".to_string())
        .spawn(move || {
            // Drop after core_slot, including unwinding and recovery failure.
            let _completion = completion;
            crate::core::prewarm_default_social_graph();
            let mut core_slot = Some(core);
            // User actions and synchronous shell requests must not sit behind
            // relay/nearby backlog. The core keeps internal work on a
            // background queue and drains it in bounded chunks between
            // foreground batches.
            while let Ok(batch) =
                recv_core_batch(&supervisor.foreground_rx, &supervisor.background_rx)
            {
                let batch_size = batch.len();
                let foreground_count = batch
                    .iter()
                    .filter(|msg| is_foreground_core_msg(msg))
                    .count() as u64;
                let background_count = batch_size as u64 - foreground_count;
                supervisor.queue_metrics.mark_batch_start(
                    batch_size as u64,
                    foreground_count,
                    background_count,
                );
                let t0 = crate::perflog::now_ms();
                crate::perflog!("core.batch.start size={batch_size}");
                let result = match core_slot.as_mut() {
                    Some(core) => catch_core_batch(|| handle_core_batch_responsive(core, batch)),
                    None => break,
                };
                let elapsed_ms = crate::perflog::now_ms().saturating_sub(t0);
                supervisor
                    .queue_metrics
                    .mark_batch_finished(foreground_count, background_count);
                match result {
                    Ok(true) => {
                        crate::perflog!(
                            "core.batch.end size={batch_size} elapsed_ms={elapsed_ms}"
                        );
                    }
                    Ok(false) => {
                        crate::perflog!(
                            "core.batch.end size={batch_size} elapsed_ms={elapsed_ms} result=shutdown"
                        );
                        break;
                    }
                    Err(error) => {
                        if let Some(mut failed_core) = core_slot.take() {
                            failed_core.record_core_panic(error.clone());
                        }
                        crate::perflog!(
                            "core.batch.end size={batch_size} elapsed_ms={elapsed_ms} result=panic"
                        );
                        match recover_core_after_panic(&supervisor, error) {
                            Some(core) => core_slot = Some(core),
                            None => break,
                        }
                    }
                }
            }
            set_shared_db(&supervisor.shared_db, None);
            set_runtime_handle(&supervisor.runtime_handle, None);
            supervisor
                .shared_user_profiles
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            drop(core_slot);
        })
}

pub(crate) fn recover_core_after_panic(
    supervisor: &CoreSupervisor,
    detail: String,
) -> Option<AppCore> {
    let restart_count = supervisor.recovery.mark_panic(detail);
    crate::perflog!("core.supervisor.restart count={restart_count}");
    set_shared_db(&supervisor.shared_db, None);
    set_runtime_handle(&supervisor.runtime_handle, None);
    supervisor
        .shared_user_profiles
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .clear();

    let mut core = match AppCore::try_new_with_priority_sender(
        supervisor.update_tx.clone(),
        supervisor.core_sender.clone(),
        supervisor.priority_sender.clone(),
        supervisor.data_dir.clone(),
        supervisor.shared_state.clone(),
    ) {
        Ok(core) => core,
        Err(error) => {
            crate::perflog!("core.supervisor.restart.failed count={restart_count} error={error}");
            publish_core_failure_state(
                &supervisor.shared_state,
                &supervisor.update_tx,
                CORE_RESTART_TOAST.to_string(),
            );
            return None;
        }
    };

    core.set_shared_user_profiles(Arc::clone(&supervisor.shared_user_profiles));
    core.startup_restore = Arc::clone(&supervisor.recovery.startup_restore);
    set_shared_db(&supervisor.shared_db, Some(core.shared_db()));
    set_runtime_handle(&supervisor.runtime_handle, Some(core.runtime_handle()));
    if let Some(action) = supervisor.recovery.restore_action() {
        crate::perflog!(
            "core.supervisor.restore action={:?}",
            std::mem::discriminant(&action)
        );
        match catch_core_batch(|| core.handle_messages(vec![CoreMsg::Action(action)])) {
            Ok(true) => {}
            Ok(false) => {
                publish_core_failure_state(
                    &supervisor.shared_state,
                    &supervisor.update_tx,
                    CORE_RESTART_TOAST.to_string(),
                );
                return None;
            }
            Err(error) => {
                core.mark_core_panic(format!("core recovery restore panic: {error}"));
                return None;
            }
        }
    }

    crate::perflog!("core.supervisor.recovered count={restart_count}");
    Some(core)
}

pub(crate) fn set_shared_db(
    shared_db: &Arc<RwLock<Option<FfiDatabase>>>,
    value: Option<crate::core::SharedConnection>,
) {
    let value = value.map(FfiDatabase::new);
    match shared_db.write() {
        Ok(mut slot) => *slot = value,
        Err(poison) => *poison.into_inner() = value,
    }
}

pub(crate) fn set_runtime_handle(
    slot: &Arc<RwLock<Option<tokio::runtime::Handle>>>,
    value: Option<tokio::runtime::Handle>,
) {
    match slot.write() {
        Ok(mut guard) => *guard = value,
        Err(poison) => *poison.into_inner() = value,
    }
}

pub(crate) fn publish_core_failure_state(
    shared_state: &Arc<RwLock<AppState>>,
    update_tx: &Sender<AppUpdate>,
    message: String,
) {
    let mut state = match shared_state.read() {
        Ok(slot) => slot.clone(),
        Err(poison) => poison.into_inner().clone(),
    };
    state.toast = Some(message);
    state.rev = state.rev.saturating_add(1).max(1);
    match shared_state.write() {
        Ok(mut slot) => *slot = state.clone(),
        Err(poison) => *poison.into_inner() = state.clone(),
    }
    let _ = update_tx.send(AppUpdate::FullState(state));
}
