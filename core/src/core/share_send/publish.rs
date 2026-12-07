use super::encrypt::push_unique_string;
use super::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) fn retry_pending_share_events(
    runtime: &tokio::runtime::Runtime,
    app_store: &mut AppStore,
    owner_hex: &str,
    relay_urls: &[RelayUrl],
    retry_event_ids: &[String],
    on_progress: &(dyn Fn(&str, u64, u64) + Send + Sync),
    is_cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> ShareSendResponse {
    if relay_urls.is_empty() {
        return ShareSendResponse::failed(
            "No message servers configured.",
            retry_event_ids.to_vec(),
        );
    }
    let all_pending = match app_store.load_pending_relay_publishes(owner_hex) {
        Ok(rows) => rows,
        Err(error) => {
            return ShareSendResponse::failed(error.to_string(), retry_event_ids.to_vec())
        }
    };
    let wanted: HashSet<&str> = retry_event_ids.iter().map(String::as_str).collect();
    let targets: Vec<PendingRelayPublish> = all_pending
        .into_iter()
        .filter(|row| wanted.contains(row.event_id.as_str()))
        .collect();
    if targets.is_empty() {
        return ShareSendResponse::sent(None);
    }
    let active_chat_id = targets.first().and_then(|row| row.chat_id.clone());
    publish_share_outbox(
        runtime,
        app_store,
        relay_urls,
        targets,
        active_chat_id,
        on_progress,
        is_cancelled,
    )
}

pub(super) fn publish_share_outbox(
    runtime: &tokio::runtime::Runtime,
    app_store: &mut AppStore,
    relay_urls: &[RelayUrl],
    pending_rows: Vec<PendingRelayPublish>,
    active_chat_id: Option<String>,
    on_progress: &(dyn Fn(&str, u64, u64) + Send + Sync),
    is_cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> ShareSendResponse {
    let total = pending_rows.len() as u64;
    on_progress("sending", 0, total);

    let results = runtime.block_on(publish_events_anonymously_cancellable(
        relay_urls,
        &pending_rows,
        on_progress,
        is_cancelled,
    ));

    let mut remaining_ids = Vec::new();
    #[derive(Default)]
    struct MessagePublishSummary {
        accepted_relays: Vec<String>,
        still_pending: Vec<String>,
        last_error: Option<String>,
    }
    let mut by_message: HashMap<(String, String), MessagePublishSummary> = HashMap::new();

    for (pending, outcome) in pending_rows.into_iter().zip(results) {
        let msg_key = pending.chat_id.clone().zip(pending.inner_event_id.clone());
        match outcome {
            Ok(accepted_relays) => {
                let _ = app_store.delete_pending_relay_publish(&pending.event_id);
                if let Some(key) = msg_key {
                    let entry = by_message.entry(key).or_default();
                    for relay in accepted_relays {
                        push_unique_string(&mut entry.accepted_relays, &relay);
                    }
                }
            }
            Err(error_detail) => {
                let mut updated = pending.clone();
                updated.attempt_count = updated.attempt_count.saturating_add(1);
                updated.last_error = Some(error_detail.clone());
                let _ = app_store.upsert_pending_relay_publish(&updated);
                remaining_ids.push(pending.event_id.clone());
                if let Some(key) = msg_key {
                    let entry = by_message.entry(key).or_default();
                    entry.still_pending.push(pending.event_id);
                    entry.last_error = Some(error_detail);
                }
            }
        }
    }

    for ((chat_id, message_id), summary) in by_message {
        let delivery = if summary.still_pending.is_empty() {
            DeliveryState::Sent
        } else {
            DeliveryState::Queued
        };
        let _ = app_store.update_share_message_delivery(
            &chat_id,
            &message_id,
            delivery,
            &summary.accepted_relays,
            &summary.still_pending,
            summary.last_error.as_deref(),
        );
    }

    if remaining_ids.is_empty() {
        ShareSendResponse::sent(active_chat_id)
    } else if is_cancelled() {
        ShareSendResponse::cancelled(remaining_ids)
    } else {
        ShareSendResponse::failed(
            "Couldn’t reach message servers. Check your connection and try again.",
            remaining_ids,
        )
    }
}

async fn publish_events_anonymously_cancellable(
    relay_urls: &[RelayUrl],
    pending_rows: &[PendingRelayPublish],
    on_progress: &(dyn Fn(&str, u64, u64) + Send + Sync),
    is_cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> Vec<Result<Vec<String>, String>> {
    let total = pending_rows.len();
    let mut outcomes: Vec<Option<Result<Vec<String>, String>>> = vec![None; total];
    let mut next_index = 0usize;
    let mut completed = 0u64;
    let mut join_set = tokio::task::JoinSet::new();
    let cancelled_flag = Arc::new(AtomicBool::new(false));

    loop {
        if is_cancelled() {
            cancelled_flag.store(true, Ordering::Release);
            join_set.abort_all();
            break;
        }
        while join_set.len() < SHARE_SEND_RELAY_CONCURRENCY && next_index < total {
            let index = next_index;
            next_index += 1;
            let Some(pending) = pending_rows.get(index).cloned() else {
                continue;
            };
            let relays = relay_urls.to_vec();
            let flag = cancelled_flag.clone();
            join_set.spawn(async move {
                if flag.load(Ordering::Acquire) {
                    return (index, Err(SHARE_SEND_CANCELLED_ERROR.to_string()));
                }
                let event = match serde_json::from_str::<Event>(&pending.event_json) {
                    Ok(event) => event,
                    Err(error) => return (index, Err(error.to_string())),
                };
                let result = tokio::time::timeout(
                    RELAY_PUBLISH_ATTEMPT_TIMEOUT,
                    publish_event_to_any_relay_raw(&relays, &event, &pending.label),
                )
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("publish attempt timed out")))
                .map_err(|error| error.to_string());
                (index, result)
            });
        }

        if join_set.is_empty() {
            break;
        }

        tokio::select! {
            next = join_set.join_next() => {
                if let Some(Ok((index, result))) = next {
                    if let Some(slot) = outcomes.get_mut(index) {
                        *slot = Some(result);
                    }
                    completed = completed.saturating_add(1);
                    on_progress("sending", completed, total as u64);
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(80)) => {}
        }
    }

    outcomes
        .into_iter()
        .map(|entry| entry.unwrap_or_else(|| Err(SHARE_SEND_CANCELLED_ERROR.to_string())))
        .collect()
}
