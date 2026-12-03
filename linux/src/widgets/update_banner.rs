use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use iris_chat_core::DesktopUpdateStep;

use crate::updater::{step_icon_name, DesktopUpdates};

pub struct UpdateBanner {
    pub root: gtk::Box,
}

impl UpdateBanner {
    pub fn new(updates: &Rc<DesktopUpdates>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        root.set_widget_name("desktop-update-stripe");
        root.add_css_class("iris-update-stripe");
        root.set_valign(gtk::Align::Center);
        root.set_visible(false);

        let icon = gtk::Image::from_icon_name("software-update-available-symbolic");
        icon.set_widget_name("desktop-update-stripe-icon");
        icon.set_pixel_size(16);
        icon.set_valign(gtk::Align::Center);
        root.append(&icon);

        let text_col = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text_col.set_hexpand(true);
        text_col.set_valign(gtk::Align::Center);

        let status = gtk::Label::new(None);
        status.set_widget_name("desktop-update-stripe-status");
        status.add_css_class("iris-update-status");
        status.set_xalign(0.0);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        text_col.append(&status);

        let detail = gtk::Label::new(None);
        detail.set_widget_name("desktop-update-stripe-detail");
        detail.add_css_class("caption");
        detail.add_css_class("dim-label");
        detail.set_xalign(0.0);
        detail.set_ellipsize(gtk::pango::EllipsizeMode::End);
        detail.set_visible(false);
        text_col.append(&detail);

        root.append(&text_col);

        let progress = gtk::ProgressBar::new();
        progress.set_widget_name("desktop-update-stripe-progress");
        progress.set_valign(gtk::Align::Center);
        progress.set_size_request(140, -1);
        progress.set_visible(false);
        root.append(&progress);

        let spinner = gtk::Spinner::new();
        spinner.set_widget_name("desktop-update-stripe-spinner");
        spinner.set_valign(gtk::Align::Center);
        spinner.set_visible(false);
        root.append(&spinner);

        let syncing = Rc::new(Cell::new(false));

        let auto_download = gtk::CheckButton::with_label("Download automatically");
        auto_download.set_widget_name("desktop-update-stripe-auto-download");
        auto_download.set_valign(gtk::Align::Center);
        auto_download.set_visible(false);
        {
            let updates = Rc::clone(updates);
            let syncing = Rc::clone(&syncing);
            auto_download.connect_toggled(move |button| {
                if !syncing.get() {
                    updates.set_auto_download(button.is_active());
                }
            });
        }
        root.append(&auto_download);

        let secondary = gtk::Button::new();
        secondary.set_widget_name("desktop-update-stripe-secondary");
        secondary.set_valign(gtk::Align::Center);
        secondary.set_visible(false);
        {
            let updates = Rc::clone(updates);
            secondary.connect_clicked(move |_| updates.perform_secondary_action());
        }
        root.append(&secondary);

        let primary = gtk::Button::new();
        primary.set_widget_name("desktop-update-stripe-primary");
        primary.add_css_class("suggested-action");
        primary.set_valign(gtk::Align::Center);
        primary.set_visible(false);
        {
            let updates = Rc::clone(updates);
            primary.connect_clicked(move |_| updates.perform_action());
        }
        root.append(&primary);

        let root_weak = root.downgrade();
        let icon_weak = icon.downgrade();
        let status_weak = status.downgrade();
        let detail_weak = detail.downgrade();
        let progress_weak = progress.downgrade();
        let spinner_weak = spinner.downgrade();
        let auto_weak = auto_download.downgrade();
        let secondary_weak = secondary.downgrade();
        let primary_weak = primary.downgrade();

        updates.subscribe(move |view, prefs| {
            let (
                Some(root),
                Some(icon),
                Some(status),
                Some(detail),
                Some(progress),
                Some(spinner),
                Some(auto_download),
                Some(secondary),
                Some(primary),
            ) = (
                root_weak.upgrade(),
                icon_weak.upgrade(),
                status_weak.upgrade(),
                detail_weak.upgrade(),
                progress_weak.upgrade(),
                spinner_weak.upgrade(),
                auto_weak.upgrade(),
                secondary_weak.upgrade(),
                primary_weak.upgrade(),
            )
            else {
                return false;
            };

            root.set_visible(view.show_banner);
            if !view.show_banner {
                spinner.stop();
                spinner.set_visible(false);
                return true;
            }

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

            status.set_label(&view.status);
            status.set_tooltip_text(view.detail.as_deref().or(view.diagnostic.as_deref()));

            if let Some(detail_text) = view.detail.as_deref().filter(|s| !s.is_empty()) {
                detail.set_label(detail_text);
                detail.set_visible(true);
            } else {
                detail.set_label("");
                detail.set_visible(false);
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
                auto_download.set_visible(false);
                secondary.set_visible(false);
                primary.set_visible(false);
            } else {
                progress.set_visible(false);
                spinner.stop();
                spinner.set_visible(false);

                let show_auto = view.step == DesktopUpdateStep::Available;
                auto_download.set_visible(show_auto);
                syncing.set(true);
                auto_download.set_active(prefs.auto_download);
                syncing.set(false);

                if let Some(label) = view.secondary_action_label.as_deref() {
                    secondary.set_label(label);
                    secondary.set_visible(true);
                } else {
                    secondary.set_visible(false);
                }

                if let Some(label) = view.action_label.as_deref() {
                    primary.set_label(label);
                    primary.set_visible(true);
                } else {
                    primary.set_visible(false);
                }
            }
            true
        });

        Self { root }
    }
}
