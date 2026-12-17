use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gtk::glib;
use iris_chat_core::{
    DesktopUpdateObserver, DesktopUpdateStep, DesktopUpdateView, FfiDesktopUpdater,
};
use serde::{Deserialize, Serialize};

const PREFS_FILE: &str = "update-preferences.json";
const DEFAULT_POLL_SECS: u64 = 6 * 60 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePreferences {
    #[serde(default = "default_true")]
    pub auto_check: bool,
    #[serde(default)]
    pub auto_download: bool,
}

fn default_true() -> bool {
    true
}

impl Default for UpdatePreferences {
    fn default() -> Self {
        Self {
            auto_check: true,
            auto_download: false,
        }
    }
}

struct Observer {
    tx: async_channel::Sender<DesktopUpdateView>,
}

impl DesktopUpdateObserver for Observer {
    fn desktop_update_changed(&self, view: DesktopUpdateView) {
        let _ = self.tx.send_blocking(view);
    }
}

type Listener = Box<dyn FnMut(&DesktopUpdateView, UpdatePreferences) -> bool>;

pub struct DesktopUpdates {
    state_dir: PathBuf,
    updater: Arc<FfiDesktopUpdater>,
    view: RefCell<DesktopUpdateView>,
    prefs: RefCell<UpdatePreferences>,
    listeners: RefCell<Vec<Listener>>,
    started: Cell<bool>,
    quit_requested: Cell<bool>,
    poll_source: RefCell<Option<glib::SourceId>>,
    rx: RefCell<Option<async_channel::Receiver<DesktopUpdateView>>>,
}

impl DesktopUpdates {
    pub fn new(app_data_dir: &Path) -> Rc<Self> {
        let state_dir = app_data_dir.join("updates");
        let _ = fs::create_dir_all(&state_dir);
        let prefs = load_preferences(&state_dir.join(PREFS_FILE));
        let (tx, rx) = async_channel::unbounded();
        let updater = FfiDesktopUpdater::new(
            Box::new(Observer { tx }),
            state_dir.to_string_lossy().into_owned(),
            None,
        );
        let initial_view = updater.view();
        Rc::new(Self {
            state_dir,
            updater,
            view: RefCell::new(initial_view),
            prefs: RefCell::new(prefs),
            listeners: RefCell::new(Vec::new()),
            started: Cell::new(false),
            quit_requested: Cell::new(false),
            poll_source: RefCell::new(None),
            rx: RefCell::new(Some(rx)),
        })
    }

    #[allow(dead_code)]
    pub fn view(&self) -> DesktopUpdateView {
        self.view.borrow().clone()
    }

    pub fn preferences(&self) -> UpdatePreferences {
        *self.prefs.borrow()
    }

    pub fn set_auto_check(self: &Rc<Self>, enabled: bool) {
        {
            let mut prefs = self.prefs.borrow_mut();
            if prefs.auto_check == enabled {
                return;
            }
            prefs.auto_check = enabled;
            save_preferences(&self.state_dir, *prefs);
        }
        if enabled {
            self.start_automatic_checks();
        } else {
            self.stop_automatic_checks();
        }
        self.notify_listeners();
    }

    pub fn set_auto_download(self: &Rc<Self>, enabled: bool) {
        {
            let mut prefs = self.prefs.borrow_mut();
            if prefs.auto_download == enabled {
                return;
            }
            prefs.auto_download = enabled;
            save_preferences(&self.state_dir, *prefs);
        }
        self.notify_listeners();
        if enabled && self.view.borrow().step == DesktopUpdateStep::Available {
            self.ensure_event_pump();
            self.updater.install();
        }
    }

    pub fn start_automatic_checks(self: &Rc<Self>) {
        self.ensure_event_pump();
        if auto_check_disabled_by_env() || !self.prefs.borrow().auto_check {
            self.stop_automatic_checks();
            return;
        }
        if !self.started.replace(true) {
            self.check(false);
        }
        if self.poll_source.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local(poll_interval(), move || {
            let Some(this) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if auto_check_disabled_by_env() || !this.prefs.borrow().auto_check {
                this.poll_source.borrow_mut().take();
                return glib::ControlFlow::Break;
            }
            this.check(false);
            glib::ControlFlow::Continue
        });
        *self.poll_source.borrow_mut() = Some(source);
    }

    pub fn stop_automatic_checks(&self) {
        if let Some(source) = self.poll_source.borrow_mut().take() {
            source.remove();
        }
    }

    pub fn check(self: &Rc<Self>, manual: bool) {
        self.ensure_event_pump();
        let auto_download = self.prefs.borrow().auto_download;
        self.updater.check(manual, auto_download);
    }

    pub fn perform_action(self: &Rc<Self>) {
        self.ensure_event_pump();
        self.updater.perform_action();
    }

    pub fn perform_secondary_action(self: &Rc<Self>) {
        self.ensure_event_pump();
        self.updater.perform_secondary_action();
    }

    pub fn subscribe<F>(self: &Rc<Self>, mut listener: F)
    where
        F: FnMut(&DesktopUpdateView, UpdatePreferences) -> bool + 'static,
    {
        self.ensure_event_pump();
        let view = self.view.borrow().clone();
        let prefs = *self.prefs.borrow();
        if listener(&view, prefs) {
            self.listeners.borrow_mut().push(Box::new(listener));
        }
    }

    #[allow(dead_code)]
    pub fn apply_preview_view(&self, view: DesktopUpdateView) {
        *self.view.borrow_mut() = view;
        self.notify_listeners();
    }

    fn ensure_event_pump(self: &Rc<Self>) {
        let Some(rx) = self.rx.borrow_mut().take() else {
            return;
        };
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            while let Ok(view) = rx.recv().await {
                let Some(this) = weak.upgrade() else {
                    break;
                };
                this.apply_update_view(view);
            }
        });
    }

    fn apply_update_view(&self, view: DesktopUpdateView) {
        let quit_to_finish = view.quit_to_finish;
        *self.view.borrow_mut() = view;
        self.notify_listeners();
        self.maybe_request_quit(quit_to_finish);
    }

    fn maybe_request_quit(&self, quit_to_finish: bool) {
        if self.should_request_quit(quit_to_finish, skip_open_by_env()) {
            if let Some(app) = gtk::gio::Application::default() {
                use gtk::gio::prelude::ApplicationExt;
                app.quit();
            }
        }
    }

    fn should_request_quit(&self, quit_to_finish: bool, skip_open: bool) -> bool {
        if !quit_to_finish {
            self.quit_requested.set(false);
            return false;
        }
        if skip_open || self.quit_requested.replace(true) {
            return false;
        }
        true
    }

    fn notify_listeners(&self) {
        let view = self.view.borrow().clone();
        let prefs = *self.prefs.borrow();
        let mut listeners = std::mem::take(&mut *self.listeners.borrow_mut());
        listeners.retain_mut(|listener| listener(&view, prefs));
        let mut current = self.listeners.borrow_mut();
        listeners.extend(current.drain(..));
        *current = listeners;
    }
}

impl Drop for DesktopUpdates {
    fn drop(&mut self) {
        self.stop_automatic_checks();
    }
}

pub(crate) fn step_icon_name(step: DesktopUpdateStep) -> &'static str {
    match step {
        DesktopUpdateStep::Failed => "dialog-warning-symbolic",
        DesktopUpdateStep::Updated | DesktopUpdateStep::Downloaded => "object-select-symbolic",
        DesktopUpdateStep::Verifying => "security-high-symbolic",
        DesktopUpdateStep::Installing | DesktopUpdateStep::Restarting => "view-refresh-symbolic",
        _ => "software-update-available-symbolic",
    }
}

fn auto_check_disabled_by_env() -> bool {
    std::env::var("IRIS_UPDATE_DISABLE_AUTO_CHECK")
        .ok()
        .is_some_and(|value| is_env_truthy(&value))
}

fn skip_open_by_env() -> bool {
    std::env::var("IRIS_UPDATE_SKIP_OPEN")
        .ok()
        .is_some_and(|value| is_env_truthy(&value))
}

fn is_env_truthy(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
}

fn poll_interval() -> Duration {
    if let Some(secs) = std::env::var("IRIS_UPDATE_POLL_SECONDS")
        .ok()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|secs| secs.is_finite() && *secs > 0.0)
    {
        return Duration::from_secs_f64(secs);
    }
    Duration::from_secs(DEFAULT_POLL_SECS)
}

fn load_preferences(path: &Path) -> UpdatePreferences {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_preferences(dir: &Path, prefs: UpdatePreferences) {
    let Ok(bytes) = serde_json::to_vec(&prefs) else {
        return;
    };
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let path = dir.join(PREFS_FILE);
    let temp = dir.join(format!(".{PREFS_FILE}.{}", std::process::id()));
    if fs::write(&temp, bytes).is_ok() && fs::rename(&temp, &path).is_err() {
        let _ = fs::remove_file(&temp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quit_to_finish_fires_once_respects_skip_open_and_resets() {
        let dir = tempfile::tempdir().unwrap();
        let updates = DesktopUpdates::new(dir.path());
        assert!(!updates.should_request_quit(false, false));
        assert!(!updates.should_request_quit(true, true));
        assert!(updates.should_request_quit(true, false));
        assert!(!updates.should_request_quit(true, false));
        assert!(!updates.should_request_quit(false, false));
        assert!(updates.should_request_quit(true, false));
        assert!(is_env_truthy("1"));
        assert!(is_env_truthy(" TRUE "));
        assert!(!is_env_truthy("0"));
        assert!(!is_env_truthy("false"));
    }
}
