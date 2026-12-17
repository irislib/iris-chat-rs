mod app_manager;
mod calls;
mod platform;
mod screens;
mod secure_storage;
mod style;
mod updater;
mod widgets;
mod window;

use adw::prelude::*;
use gtk::glib;

const APP_ID: &str = "to.iris.chat";

fn application_id() -> String {
    let Some(run_id) = std::env::var("IRIS_UI_TEST_RUN_ID")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    else {
        return APP_ID.to_string();
    };
    let suffix: String = run_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(40)
        .collect();
    if suffix.is_empty() {
        APP_ID.to_string()
    } else {
        format!("{APP_ID}.test_{suffix}")
    }
}

fn main() -> glib::ExitCode {
    bootstrap_session_bus();
    // GApplication rejects options it does not know, so take ours out first.
    let (background_args, gtk_args): (Vec<String>, Vec<String>) =
        std::env::args().partition(|arg| arg == platform::startup::BACKGROUND_ARG);
    let start_in_background = !background_args.is_empty();

    let app_id = application_id();
    let app = adw::Application::builder().application_id(&app_id).build();

    app.connect_startup(|_| {
        style::install_css();
        gtk::Window::set_default_icon_name("iris-chat");
    });
    let manager = std::rc::Rc::new(std::cell::RefCell::new(
        None::<std::rc::Rc<app_manager::AppManager>>,
    ));
    let active_manager = manager.clone();
    let manager_for_shutdown = manager.clone();
    app.connect_activate(move |app| {
        if let Some(manager) = window::build_ui(app, !start_in_background) {
            *active_manager.borrow_mut() = Some(manager);
        }
    });
    let weak_app = app.downgrade();
    platform::notifications::install_open_chat_action(&app, move |payload| {
        let Some(app) = weak_app.upgrade() else {
            return;
        };
        // Activation creates the manager on cold start and restores an existing window.
        app.activate();
        if let Some(manager) = manager.borrow().as_ref() {
            manager.receive_notification_chat(payload);
        }
        if let Some(window) = app
            .active_window()
            .or_else(|| app.windows().into_iter().next())
        {
            window.present();
        }
    });
    app.connect_shutdown(move |_| {
        if let Some(manager) = manager_for_shutdown.borrow_mut().take() {
            manager.shutdown();
        }
    });
    app.run_with_args(&gtk_args)
}

// GApplication keys its single-instance behaviour off the session bus.
// Real Linux desktops always have one; in stripped-down environments
// (the dev container, sandboxes) shells often auto-launch a fresh bus
// each time, so two app launches each become their own primary. If we
// don't see a bus but the dev container has stood one up at the known
// path, point the process at it before GApplication registers.
fn bootstrap_session_bus() {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
        return;
    }
    let socket = "/tmp/iris-dbus.sock";
    if std::path::Path::new(socket).exists() {
        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", socket));
    }
}
