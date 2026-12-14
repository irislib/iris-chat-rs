// A separate main-thread runner is required by GTK's macOS backend too.
#[path = "../src/app_manager.rs"]
mod app_manager;
#[path = "../src/calls.rs"]
mod calls;
#[path = "../src/platform/mod.rs"]
mod platform;
#[path = "../src/screens/mod.rs"]
mod screens;
#[path = "../src/secure_storage.rs"]
mod secure_storage;
#[path = "../src/style.rs"]
mod style;
#[path = "../src/updater.rs"]
mod updater;
#[path = "../src/widgets/mod.rs"]
mod widgets;
#[path = "../src/window.rs"]
mod window;

use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::glib;
use iris_chat_core::{
    desktop_update_view, DesktopUpdateFailure, DesktopUpdateSnapshot, DesktopUpdateStage,
    DesktopUpdateStep,
};

const TAG: &str = "v2026.11.17";

#[track_caller]
fn pump_until(mut ready: impl FnMut() -> bool) {
    let context = glib::MainContext::default();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        while context.pending() {
            context.iteration(false);
        }
        if ready() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "GTK update banner did not settle"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn named(root: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
    if root.widget_name() == name {
        return Some(root.clone());
    }
    let mut child = root.first_child();
    while let Some(widget) = child {
        if let Some(found) = named(&widget, name) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

fn screenshot(window: &adw::Window, filename: &str) {
    let Some(directory) = std::env::var_os("IRIS_UPDATE_SHOTS_DIR") else {
        return;
    };
    std::fs::create_dir_all(&directory).unwrap();
    glib::MainContext::default().block_on(glib::timeout_future(Duration::from_millis(120)));
    let paintable = gtk::WidgetPaintable::new(Some(window));
    let mut node = None;
    pump_until(|| {
        let snapshot = gtk::Snapshot::new();
        paintable.snapshot(&snapshot, window.width() as f64, window.height() as f64);
        node = snapshot.to_node();
        node.is_some()
    });
    if let Some(renderer) = window.renderer() {
        renderer
            .render_texture(node.as_ref().unwrap(), None)
            .save_to_png(std::path::Path::new(&directory).join(filename))
            .unwrap();
    }
}

fn main() {
    let data = tempfile::tempdir().unwrap();
    std::env::set_var("IRIS_UI_TEST_RUN_ID", "linux-update-banner");
    std::env::set_var("IRIS_UI_TEST_DATA_DIR", data.path());
    std::env::set_var("IRIS_DEMO_RELAYS", "ws://127.0.0.1:9");
    std::env::set_var("IRIS_FIPS_WEBSOCKET_SEED_URLS", "");
    std::env::set_var("IRIS_UPDATE_DISABLE_AUTO_CHECK", "1");
    std::env::set_var("IRIS_UPDATE_SKIP_OPEN", "1");
    std::env::set_var("XDG_CONFIG_HOME", data.path().join("config"));
    std::env::set_var("XDG_DATA_HOME", data.path().join("data"));

    adw::init().expect("GTK display required");
    style::install_css();

    let manager = Rc::new(app_manager::AppManager::new());
    let updates = manager.updates();
    let state = manager.current_state();

    let banner = widgets::update_banner::UpdateBanner::new(&updates);
    let settings = screens::settings::SettingsView::new(&state, &manager);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.add_css_class("iris-root");
    root.append(&banner.root);
    root.append(&settings.root);

    let window = adw::Window::builder()
        .default_width(960)
        .default_height(680)
        .build();
    window.add_css_class("iris-root");
    window.set_content(Some(&root));
    window.present();
    pump_until(|| settings.root.is_mapped() && window.width() >= 900);

    named(settings.root.upcast_ref(), "settings-category-updates")
        .expect("Updates category row")
        .emit_by_name::<()>("activated", &[]);

    let stripe_status = named(banner.root.upcast_ref(), "desktop-update-stripe-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let stripe_detail = named(banner.root.upcast_ref(), "desktop-update-stripe-detail")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let stripe_progress = named(banner.root.upcast_ref(), "desktop-update-stripe-progress")
        .unwrap()
        .downcast::<gtk::ProgressBar>()
        .unwrap();
    let stripe_spinner = named(banner.root.upcast_ref(), "desktop-update-stripe-spinner")
        .unwrap()
        .downcast::<gtk::Spinner>()
        .unwrap();
    let stripe_auto = named(
        banner.root.upcast_ref(),
        "desktop-update-stripe-auto-download",
    )
    .unwrap()
    .downcast::<gtk::CheckButton>()
    .unwrap();
    let stripe_primary = named(banner.root.upcast_ref(), "desktop-update-stripe-primary")
        .unwrap()
        .downcast::<gtk::Button>()
        .unwrap();
    let stripe_secondary = named(banner.root.upcast_ref(), "desktop-update-stripe-secondary")
        .unwrap()
        .downcast::<gtk::Button>()
        .unwrap();

    let settings_status = named(settings.root.upcast_ref(), "settings-updates-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let settings_detail = named(settings.root.upcast_ref(), "settings-updates-detail")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let settings_progress = named(settings.root.upcast_ref(), "settings-updates-progress")
        .unwrap()
        .downcast::<gtk::ProgressBar>()
        .unwrap();
    let settings_check = named(settings.root.upcast_ref(), "settings-updates-check")
        .unwrap()
        .downcast::<gtk::Button>()
        .unwrap();
    let settings_primary = named(settings.root.upcast_ref(), "settings-updates-primary")
        .unwrap()
        .downcast::<gtk::Button>()
        .unwrap();
    let settings_secondary = named(settings.root.upcast_ref(), "settings-updates-secondary")
        .unwrap()
        .downcast::<gtk::Button>()
        .unwrap();

    pump_until(|| settings_check.is_mapped());
    assert!(!banner.root.is_visible(), "banner starts hidden");

    let steps: Vec<(&str, DesktopUpdateStage, Option<&str>)> = vec![
        (
            "available",
            DesktopUpdateStage::Available {
                version: TAG.into(),
            },
            None,
        ),
        (
            "fetching",
            DesktopUpdateStage::Fetching {
                version: TAG.into(),
            },
            None,
        ),
        (
            "downloading",
            DesktopUpdateStage::Downloading {
                version: TAG.into(),
                downloaded_bytes: 12_400_000,
                total_bytes: Some(36_200_000),
            },
            None,
        ),
        (
            "verifying",
            DesktopUpdateStage::Verifying {
                version: TAG.into(),
            },
            None,
        ),
        (
            "downloaded",
            DesktopUpdateStage::Downloaded {
                version: TAG.into(),
            },
            Some("/tmp/iris-chat-v2026.11.17-linux-x64.deb"),
        ),
        (
            "updated",
            DesktopUpdateStage::Updated {
                version: TAG.into(),
            },
            None,
        ),
        (
            "failed",
            DesktopUpdateStage::Failed {
                version: Some(TAG.into()),
                failure: DesktopUpdateFailure::DownloadStalled,
                context: None,
            },
            None,
        ),
    ];

    for (name, stage, download_path) in steps {
        let view = desktop_update_view(DesktopUpdateSnapshot {
            stage,
            last_checked_secs: Some(1_794_900_000),
            diagnostic: None,
            download_path: download_path.map(str::to_owned),
        });
        updates.apply_preview_view(view.clone());
        pump_until(|| banner.root.is_visible() && stripe_status.text() == view.status);

        assert_eq!(settings_status.text(), view.status, "{name}");
        assert_eq!(
            stripe_detail.is_visible(),
            view.detail.is_some(),
            "{name} stripe detail"
        );
        assert_eq!(
            settings_detail.is_visible(),
            view.detail.is_some(),
            "{name} settings detail"
        );

        match name {
            "available" => {
                assert!(stripe_auto.is_visible());
                assert!(stripe_primary.is_visible());
                assert!(stripe_primary.is_sensitive());
                assert!(settings_primary.is_visible());
                assert!(settings_primary.is_sensitive());
                assert_eq!(
                    stripe_primary.label().as_deref(),
                    view.action_label.as_deref()
                );
                assert_eq!(
                    settings_primary.label().as_deref(),
                    view.action_label.as_deref()
                );
                assert!(settings_check.is_sensitive());
            }
            "fetching" => {
                assert!(stripe_spinner.is_visible());
                assert!(!stripe_progress.is_visible());
                assert!(!stripe_primary.is_visible());
                assert!(!settings_primary.is_visible());
                assert!(!settings_check.is_sensitive());
            }
            "downloading" => {
                assert_eq!(view.status, "Downloading v2026.11.17… 34%");
                assert_eq!(view.detail.as_deref(), Some("12 MB of 36 MB"));
                assert!(stripe_progress.is_visible());
                assert!(settings_progress.is_visible());
                assert!((stripe_progress.fraction() - 0.3425).abs() < 0.001);
                assert!((settings_progress.fraction() - 0.3425).abs() < 0.001);
                assert!(!stripe_spinner.is_visible());
            }
            "verifying" => {
                assert_eq!(view.status, "Checking the download…");
                assert!(stripe_progress.is_visible());
                assert!((stripe_progress.fraction() - 1.0).abs() < 0.001);
            }
            "downloaded" => {
                assert_eq!(view.step, DesktopUpdateStep::Downloaded);
                assert!(stripe_primary.is_visible() && stripe_primary.is_sensitive());
                assert!(settings_primary.is_visible() && settings_primary.is_sensitive());
                assert_eq!(stripe_primary.label().as_deref(), Some("Show download"));
                assert_eq!(settings_primary.label().as_deref(), Some("Show download"));
                assert!(!stripe_auto.is_visible());
            }
            "updated" => {
                assert_eq!(view.step, DesktopUpdateStep::Updated);
                assert_eq!(stripe_status.text(), "Updated to v2026.11.17");
                assert!(!stripe_primary.is_visible());
                assert!(!stripe_secondary.is_visible());
            }
            "failed" => {
                assert!(stripe_primary.is_visible() && stripe_primary.is_sensitive());
                assert!(settings_primary.is_visible() && settings_primary.is_sensitive());
                assert!(stripe_secondary.is_visible() && stripe_secondary.is_sensitive());
                assert!(settings_secondary.is_visible() && settings_secondary.is_sensitive());
                assert_eq!(stripe_primary.label().as_deref(), Some("Retry"));
                assert_eq!(settings_primary.label().as_deref(), Some("Retry"));
                assert_eq!(stripe_secondary.label().as_deref(), Some("Download page"));
                assert_eq!(settings_secondary.label().as_deref(), Some("Download page"));
            }
            _ => unreachable!(),
        }
        screenshot(&window, &format!("linux-update-{name}.png"));
    }

    let up_to_date = desktop_update_view(DesktopUpdateSnapshot {
        stage: DesktopUpdateStage::UpToDate { updated_to: None },
        last_checked_secs: Some(1_794_900_000),
        diagnostic: None,
        download_path: None,
    });
    updates.apply_preview_view(up_to_date);
    pump_until(|| !banner.root.is_visible() && settings_status.text() == "Up to date");

    let weak_banner = banner.root.downgrade();
    let weak_settings = settings.root.downgrade();
    window.set_content(None::<&gtk::Widget>);
    drop((
        banner,
        settings,
        root,
        stripe_status,
        stripe_detail,
        stripe_progress,
        stripe_spinner,
        stripe_auto,
        stripe_primary,
        stripe_secondary,
        settings_status,
        settings_detail,
        settings_progress,
        settings_check,
        settings_primary,
        settings_secondary,
    ));
    window.destroy();
    drop(window);
    pump_until(|| weak_banner.upgrade().is_none() && weak_settings.upgrade().is_none());
    println!("PASS: Linux update banner and settings page verified across all steps");
}
