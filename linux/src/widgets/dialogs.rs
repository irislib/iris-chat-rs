use adw::prelude::*;

const DISMISSIBLE: &str = "dismiss-on-backdrop";
const CONTROLLER_NAME: &str = "iris-dialog-backdrop";

#[cfg(feature = "ui-tests")]
mod tests;
#[cfg(feature = "ui-tests")]
pub use tests::verify_ui;

/// Present a lightweight dialog with the same click-away behavior as a popover.
pub fn present(dialog: &adw::Dialog, parent: Option<&gtk::Window>) {
    dialog.add_css_class(DISMISSIBLE);
    dialog.present(parent);
    let Some(window) = dialog.root().and_downcast::<gtk::Window>() else {
        return;
    };
    // One controller per window prevents a click from dismissing two stacked
    // dialogs and avoids accumulating handlers as profiles are opened again.
    if window
        .observe_controllers()
        .iter::<gtk::glib::Object>()
        .filter_map(Result::ok)
        .filter_map(|controller| controller.downcast::<gtk::EventController>().ok())
        .any(|controller| controller.name().as_deref() == Some(CONTROLLER_NAME))
    {
        return;
    }
    let click = gtk::GestureClick::new();
    click.set_name(Some(CONTROLLER_NAME));
    click.set_button(gtk::gdk::BUTTON_PRIMARY);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = window.downgrade();
    click.connect_pressed(move |gesture, _, x, y| {
        if let Some(window) = weak.upgrade() {
            if dismiss_at(&window, x, y) {
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
        }
    });
    window.add_controller(click);
}

fn visible_dialog(window: &gtk::Window) -> Option<adw::Dialog> {
    if let Some(window) = window.downcast_ref::<adw::ApplicationWindow>() {
        window.visible_dialog()
    } else {
        window
            .downcast_ref::<adw::Window>()
            .and_then(|window| window.visible_dialog())
    }
}

fn dismiss_at(window: &gtk::Window, x: f64, y: f64) -> bool {
    let Some(dialog) = visible_dialog(window) else {
        return false;
    };
    if !dialog.has_css_class(DISMISSIBLE) || !dialog.can_close() {
        return false;
    }
    let Some(content) = dialog.child() else {
        return false;
    };
    // Let an open menu consume its own outside click first.
    if has_open_popover(&content) {
        return false;
    }
    if window
        .pick(x, y, gtk::PickFlags::DEFAULT)
        .is_some_and(|target| target == content || target.is_ancestor(&content))
    {
        return false;
    }
    let Some(bounds) = content.compute_bounds(window) else {
        return false;
    };
    // Margins belong to the dialog surface too, not to its backdrop.
    if x >= f64::from(bounds.x()) - f64::from(content.margin_start())
        && x < f64::from(bounds.x() + bounds.width()) + f64::from(content.margin_end())
        && y >= f64::from(bounds.y()) - f64::from(content.margin_top())
        && y < f64::from(bounds.y() + bounds.height()) + f64::from(content.margin_bottom())
    {
        return false;
    }
    if content.is_mapped() {
        return dialog.close();
    }

    // libadwaita 1.5 maps the dialog before opening its sheet on a later frame.
    // Closing in that gap is undone by the pending open. Retain the click and
    // close once the content is mapped, without dismissing a newer top dialog.
    let window = window.downgrade();
    dialog.add_tick_callback(move |dialog, _| {
        let Some(window) = window.upgrade() else {
            return gtk::glib::ControlFlow::Break;
        };
        if visible_dialog(&window).as_ref() != Some(dialog)
            || !dialog.has_css_class(DISMISSIBLE)
            || !dialog.can_close()
        {
            return gtk::glib::ControlFlow::Break;
        }
        let Some(content) = dialog.child() else {
            return gtk::glib::ControlFlow::Break;
        };
        if !content.is_mapped() {
            return gtk::glib::ControlFlow::Continue;
        }
        dialog.close();
        gtk::glib::ControlFlow::Break
    });
    true
}

fn has_open_popover(widget: &gtk::Widget) -> bool {
    if widget.is::<gtk::Popover>() && widget.is_mapped() {
        return true;
    }
    let mut child = widget.first_child();
    while let Some(widget) = child {
        if has_open_popover(&widget) {
            return true;
        }
        child = widget.next_sibling();
    }
    false
}

/// Dismiss any unrelated open popover in the same window so two grabbing
/// Wayland xdg_popup surfaces are never active simultaneously.
pub fn popdown_open_popovers_in_root(anchor: &impl IsA<gtk::Widget>) {
    let anchor: &gtk::Widget = anchor.upcast_ref();
    let Some(root) = anchor.root() else {
        return;
    };
    let mut open = Vec::new();
    collect_open_popovers(root.upcast_ref(), anchor, &mut open);
    for popover in open {
        if popover.is_visible() || popover.is_mapped() {
            popover.popdown();
        }
    }
}

fn collect_open_popovers(
    widget: &gtk::Widget,
    anchor: &gtk::Widget,
    open: &mut Vec<gtk::Popover>,
) {
    if let Some(popover) = widget.downcast_ref::<gtk::Popover>() {
        if (popover.is_visible() || popover.is_mapped()) && !anchor.is_ancestor(popover) {
            open.push(popover.clone());
        }
    }
    let mut child = widget.first_child();
    while let Some(next) = child {
        collect_open_popovers(&next, anchor, open);
        child = next.next_sibling();
    }
}

pub fn unparent_popover_safely(popover: &gtk::Popover) {
    if popover.is_visible() || popover.is_mapped() {
        popover.popdown();
    }
    if popover.parent().is_some() {
        popover.unparent();
    }
}

pub fn schedule_unparent_popover(popover: &gtk::Popover) {
    let weak = popover.downgrade();
    gtk::glib::idle_add_local_once(move || {
        let Some(popover) = weak.upgrade() else {
            return;
        };
        if !popover.is_visible() && !popover.is_mapped() && popover.parent().is_some() {
            popover.unparent();
        }
    });
}

#[derive(Clone, Default)]
pub struct EphemeralPopoverSlot {
    active: std::rc::Rc<std::cell::RefCell<gtk::glib::WeakRef<gtk::Popover>>>,
}

impl EphemeralPopoverSlot {
    pub fn new(anchor: &impl IsA<gtk::Widget>) -> Self {
        let slot = Self::default();
        let active = slot.active.clone();
        anchor.connect_destroy(move |_| {
            let existing = {
                let mut guard = active.borrow_mut();
                let prev = guard.upgrade();
                *guard = gtk::glib::WeakRef::new();
                prev
            };
            if let Some(popover) = existing {
                unparent_popover_safely(&popover);
            }
        });
        slot
    }

    pub fn present(
        &self,
        anchor: &impl IsA<gtk::Widget>,
        popover: &gtk::Popover,
        point: Option<(f64, f64)>,
    ) {
        let existing = {
            let mut guard = self.active.borrow_mut();
            let prev = guard.upgrade();
            *guard = gtk::glib::WeakRef::new();
            prev
        };
        if let Some(existing) = existing {
            if existing.is_visible() || existing.is_mapped() {
                existing.popdown();
                schedule_unparent_popover(&existing);
            } else if existing.parent().is_some() {
                existing.unparent();
            }
        }
        popdown_open_popovers_in_root(anchor);
        *self.active.borrow_mut() = popover.downgrade();
        popover.set_parent(anchor);
        popover.set_pointing_to(
            point
                .map(|(x, y)| gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1))
                .as_ref(),
        );
        let active_for_close = self.active.clone();
        popover.connect_closed(move |popover| {
            let is_current = active_for_close
                .borrow()
                .upgrade()
                .is_some_and(|current| current == *popover);
            if is_current {
                *active_for_close.borrow_mut() = gtk::glib::WeakRef::new();
            }
            schedule_unparent_popover(popover);
        });
        let active_for_hide = self.active.clone();
        popover.connect_visible_notify(move |popover| {
            if popover.is_visible() {
                return;
            }
            let is_current = active_for_hide
                .borrow()
                .upgrade()
                .is_some_and(|current| current == *popover);
            if is_current {
                *active_for_hide.borrow_mut() = gtk::glib::WeakRef::new();
            }
            schedule_unparent_popover(popover);
        });
        popover.popup();
    }
}
