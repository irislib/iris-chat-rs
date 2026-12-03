use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use iris_chat_core::DesktopUpdateStep;

use crate::app_manager::AppManager;
use crate::updater::step_icon_name;

pub(super) fn updates_group(manager: &Rc<AppManager>) -> adw::PreferencesGroup {
    let updates = manager.updates();
    let group = adw::PreferencesGroup::builder().title("Updates").build();

    let version = adw::ActionRow::builder()
        .title("Current version")
        .subtitle(iris_chat_core::app_version())
        .subtitle_selectable(true)
        .build();
    group.add(&version);

    let syncing = Rc::new(Cell::new(false));
    let prefs = updates.preferences();

    let auto_check = adw::SwitchRow::builder()
        .title("Check automatically")
        .active(prefs.auto_check)
        .build();
    auto_check.set_widget_name("settings-updates-auto-check");
    {
        let updates = Rc::clone(&updates);
        let syncing = Rc::clone(&syncing);
        auto_check.connect_active_notify(move |row| {
            if !syncing.get() {
                updates.set_auto_check(row.is_active());
            }
        });
    }
    group.add(&auto_check);

    let auto_download = adw::SwitchRow::builder()
        .title("Download automatically")
        .active(prefs.auto_download)
        .build();
    auto_download.set_widget_name("settings-updates-auto-download");
    {
        let updates = Rc::clone(&updates);
        let syncing = Rc::clone(&syncing);
        auto_download.connect_active_notify(move |row| {
            if !syncing.get() {
                updates.set_auto_download(row.is_active());
            }
        });
    }
    group.add(&auto_download);

    let status_container = gtk::Box::new(gtk::Orientation::Vertical, 8);
    status_container.set_margin_top(12);
    status_container.set_margin_bottom(12);
    status_container.set_margin_start(12);
    status_container.set_margin_end(12);

    let status_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    status_row.set_visible(false);
    let icon = gtk::Image::from_icon_name("software-update-available-symbolic");
    icon.set_widget_name("settings-updates-icon");
    icon.set_pixel_size(16);
    status_row.append(&icon);

    let status = gtk::Label::new(None);
    status.set_widget_name("settings-updates-status");
    status.add_css_class("iris-update-status");
    status.set_xalign(0.0);
    status.set_wrap(true);
    status.set_hexpand(true);
    status_row.append(&status);
    status_container.append(&status_row);

    let progress = gtk::ProgressBar::new();
    progress.set_widget_name("settings-updates-progress");
    progress.set_hexpand(true);
    progress.set_visible(false);
    status_container.append(&progress);

    let spinner = gtk::Spinner::new();
    spinner.set_widget_name("settings-updates-spinner");
    spinner.set_halign(gtk::Align::Start);
    spinner.set_visible(false);
    status_container.append(&spinner);

    let detail = gtk::Label::new(None);
    detail.set_widget_name("settings-updates-detail");
    detail.add_css_class("caption");
    detail.add_css_class("dim-label");
    detail.set_xalign(0.0);
    detail.set_wrap(true);
    detail.set_selectable(true);
    detail.set_visible(false);
    status_container.append(&detail);

    let last_checked = gtk::Label::new(None);
    last_checked.set_widget_name("settings-updates-last-checked");
    last_checked.add_css_class("caption");
    last_checked.add_css_class("dim-label");
    last_checked.set_xalign(0.0);
    last_checked.set_visible(false);
    status_container.append(&last_checked);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_margin_top(4);

    let check_button = gtk::Button::with_label("Check for updates");
    check_button.set_widget_name("settings-updates-check");
    {
        let updates = Rc::clone(&updates);
        check_button.connect_clicked(move |_| updates.check(true));
    }
    actions.append(&check_button);

    let primary_button = gtk::Button::new();
    primary_button.set_widget_name("settings-updates-primary");
    primary_button.add_css_class("suggested-action");
    primary_button.set_visible(false);
    {
        let updates = Rc::clone(&updates);
        primary_button.connect_clicked(move |_| updates.perform_action());
    }
    actions.append(&primary_button);

    let secondary_button = gtk::Button::new();
    secondary_button.set_widget_name("settings-updates-secondary");
    secondary_button.set_visible(false);
    {
        let updates = Rc::clone(&updates);
        secondary_button.connect_clicked(move |_| updates.perform_secondary_action());
    }
    actions.append(&secondary_button);

    status_container.append(&actions);

    let row = adw::PreferencesRow::builder()
        .activatable(false)
        .selectable(false)
        .child(&status_container)
        .build();
    group.add(&row);

    let auto_check_weak = auto_check.downgrade();
    let auto_download_weak = auto_download.downgrade();
    let status_row_weak = status_row.downgrade();
    let icon_weak = icon.downgrade();
    let status_weak = status.downgrade();
    let progress_weak = progress.downgrade();
    let spinner_weak = spinner.downgrade();
    let detail_weak = detail.downgrade();
    let last_checked_weak = last_checked.downgrade();
    let check_weak = check_button.downgrade();
    let primary_weak = primary_button.downgrade();
    let secondary_weak = secondary_button.downgrade();

    updates.subscribe(move |view, prefs| {
        let (
            Some(auto_check),
            Some(auto_download),
            Some(status_row),
            Some(icon),
            Some(status),
            Some(progress),
            Some(spinner),
            Some(detail),
            Some(last_checked),
            Some(check_button),
            Some(primary_button),
            Some(secondary_button),
        ) = (
            auto_check_weak.upgrade(),
            auto_download_weak.upgrade(),
            status_row_weak.upgrade(),
            icon_weak.upgrade(),
            status_weak.upgrade(),
            progress_weak.upgrade(),
            spinner_weak.upgrade(),
            detail_weak.upgrade(),
            last_checked_weak.upgrade(),
            check_weak.upgrade(),
            primary_weak.upgrade(),
            secondary_weak.upgrade(),
        )
        else {
            return false;
        };

        syncing.set(true);
        auto_check.set_active(prefs.auto_check);
        auto_download.set_active(prefs.auto_download);
        syncing.set(false);

        let has_status = !view.status.is_empty();
        status_row.set_visible(has_status);
        status.set_label(&view.status);
        icon.set_icon_name(Some(step_icon_name(view.step)));
        if view.step == DesktopUpdateStep::Failed {
            icon.add_css_class("warning");
            icon.remove_css_class("success");
        } else if matches!(
            view.step,
            DesktopUpdateStep::Updated | DesktopUpdateStep::Downloaded
        ) {
            icon.add_css_class("success");
            icon.remove_css_class("warning");
        } else {
            icon.remove_css_class("warning");
            icon.remove_css_class("success");
        }

        if view.busy {
            if let Some(fraction) = view.progress {
                progress.set_fraction(fraction);
                progress.set_visible(true);
                spinner.stop();
                spinner.set_visible(false);
            } else {
                progress.set_visible(false);
                spinner.set_visible(true);
                spinner.start();
            }
        } else {
            progress.set_visible(false);
            spinner.stop();
            spinner.set_visible(false);
        }

        if let Some(detail_text) = view.detail.as_deref().filter(|s| !s.is_empty()) {
            detail.set_label(detail_text);
            detail.set_visible(true);
        } else {
            detail.set_label("");
            detail.set_visible(false);
        }

        if let Some(secs) = view.last_checked_secs.filter(|_| !view.busy) {
            last_checked.set_label(&format_last_checked(secs));
            last_checked.set_visible(true);
        } else {
            last_checked.set_label("");
            last_checked.set_visible(false);
        }

        check_button.set_sensitive(view.can_check && !view.busy);

        if let Some(label) = view.action_label.as_deref().filter(|_| !view.busy) {
            primary_button.set_label(label);
            primary_button.set_visible(true);
        } else {
            primary_button.set_visible(false);
        }

        if let Some(label) = view
            .secondary_action_label
            .as_deref()
            .filter(|_| !view.busy)
        {
            secondary_button.set_label(label);
            secondary_button.set_visible(true);
        } else {
            secondary_button.set_visible(false);
        }

        true
    });

    group
}

fn format_last_checked(unix_secs: u64) -> String {
    glib::DateTime::from_unix_local(unix_secs as i64)
        .ok()
        .and_then(|dt| dt.format("%b %-d, %H:%M").ok())
        .map(|formatted| format!("Last checked {formatted}"))
        .unwrap_or_else(|| "Last checked recently".to_string())
}
