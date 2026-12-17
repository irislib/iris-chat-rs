use super::*;
use std::cell::Cell;

// Keep the controls out of the message's measured layout. They use the existing
// flexible space beside the bubble, so revealing them never rewraps text or
// shifts the timeline, and touch layouts do not reserve an empty action gutter.
pub fn install_hover_actions(
    row: &gtk::Box,
    bubble: &gtk::Box,
    message: &ChatMessageSnapshot,
    chat: &CurrentChatSnapshot,
    manager: &Rc<AppManager>,
) -> gtk::Overlay {
    let slot = gtk::Overlay::new();
    slot.set_hexpand(true);
    slot.set_overflow(gtk::Overflow::Visible);
    slot.set_child(Some(&gtk::Box::new(gtk::Orientation::Horizontal, 0)));

    let dock = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    dock.set_widget_name("messageActionDock");
    dock.add_css_class("message-action-dock");
    dock.set_halign(if message.is_outgoing {
        gtk::Align::End
    } else {
        gtk::Align::Start
    });
    dock.set_valign(gtk::Align::Center);
    if message.is_outgoing {
        dock.set_margin_end(6);
    } else {
        dock.set_margin_start(6);
    }
    dock.set_visible(false);
    slot.add_overlay(&dock);
    slot.set_measure_overlay(&dock, false);
    slot.set_clip_overlay(&dock, false);

    let reveal = Rc::new(Reveal {
        dock: dock.downgrade(),
        pointer_inside: Cell::new(false),
        focus_inside: Cell::new(false),
        open_popovers: Cell::new(0),
    });
    let removed_group = is_removed_group(chat);
    let menu_slot = crate::widgets::dialogs::EphemeralPopoverSlot::new(bubble);
    let open_menu: Rc<dyn Fn(Option<(f64, f64)>)> = {
        let bubble = bubble.downgrade();
        let message = message.clone();
        let manager = manager.clone();
        let reveal = reveal.clone();
        let menu_slot = menu_slot.clone();
        Rc::new(move |point| {
            let Some(bubble) = bubble.upgrade() else {
                return;
            };
            let menu = build_message_popover(&message, removed_group, &manager);
            menu.set_widget_name("messageActionsMenu");
            retain_while_open(&menu, &reveal);
            menu_slot.present(&bubble, &menu, point);
        })
    };

    if !message.deleted_for_everyone && !removed_group {
        let react = dock_button("face-smile-symbolic", "React", "messageReactButton");
        let chooser_slot = crate::widgets::dialogs::EphemeralPopoverSlot::new(&react);
        let message = message.clone();
        let manager = manager.clone();
        let reveal = reveal.clone();
        react.connect_clicked(move |react| {
            let chooser = build_reaction_emoji_popover(&message, &manager, None);
            chooser.set_widget_name("messageReactionPicker");
            retain_while_open(&chooser, &reveal);
            chooser_slot.present(react, &chooser, None);
        });
        dock.append(&react);
    }

    let info = dock_button("help-about-symbolic", "Info", "messageInfoButton");
    let target = message.clone();
    let manager = manager.clone();
    let account = account_identity(&manager.current_state());
    info.connect_clicked(move |button| {
        if account.is_none() || account_identity(&manager.current_state()) != account {
            return;
        }
        let parent = button
            .root()
            .and_then(|root| root.downcast::<gtk::Window>().ok());
        present_message_info(parent.as_ref(), &target, &manager);
    });
    dock.append(&info);

    let more = dock_button("view-more-symbolic", "More actions", "messageMoreButton");
    let open_for_more = open_menu.clone();
    more.connect_clicked(move |_| open_for_more(None));
    dock.append(&more);

    let motion = gtk::EventControllerMotion::new();
    let state = reveal.clone();
    motion.connect_enter(move |_, _, _| {
        state.pointer_inside.set(true);
        state.update();
    });
    let state = reveal.clone();
    motion.connect_leave(move |_| {
        state.pointer_inside.set(false);
        state.update();
    });
    row.add_controller(motion);

    // Focusing the bubble reveals the same actions for keyboard users. Keep it
    // visible as focus travels from the bubble to its action buttons/popovers.
    bubble.set_focusable(true);
    bubble.set_focus_on_click(false);
    let focus = gtk::EventControllerFocus::new();
    let state = reveal.clone();
    focus.connect_enter(move |_| {
        state.focus_inside.set(true);
        state.update();
    });
    let state = reveal.clone();
    focus.connect_leave(move |_| {
        state.focus_inside.set(false);
        state.update();
    });
    row.add_controller(focus);

    let open_for_click = open_menu.clone();
    let click = gtk::GestureClick::new();
    click.set_button(3);
    click.connect_pressed(move |gesture, _, x, y| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        open_for_click(Some((x, y)));
    });
    bubble.add_controller(click);

    let open_for_long = open_menu.clone();
    let long_press = gtk::GestureLongPress::new();
    long_press.set_touch_only(true);
    long_press.connect_pressed(move |gesture, x, y| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        open_for_long(Some((x, y)));
    });
    bubble.add_controller(long_press);

    let open_for_keys = open_menu;
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        if key == gtk::gdk::Key::Menu
            || (key == gtk::gdk::Key::F10 && modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK))
        {
            open_for_keys(None);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    bubble.add_controller(keys);
    slot
}

fn dock_button(icon: &str, label: &str, name: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.set_widget_name(name);
    button.add_css_class("flat");
    button.add_css_class("circular");
    button.set_tooltip_text(Some(label));
    button.set_focus_on_click(false);
    button.update_property(&[gtk::accessible::Property::Label(label)]);
    button.show_pointer_cursor();
    button
}

struct Reveal {
    dock: glib::WeakRef<gtk::Box>,
    pointer_inside: Cell<bool>,
    focus_inside: Cell<bool>,
    open_popovers: Cell<usize>,
}

impl Reveal {
    fn update(&self) {
        if let Some(dock) = self.dock.upgrade() {
            dock.set_visible(
                self.pointer_inside.get()
                    || self.focus_inside.get()
                    || self.open_popovers.get() > 0,
            );
        }
    }
}

fn retain_while_open(popover: &gtk::Popover, state: &Rc<Reveal>) {
    let on_open = state.clone();
    popover.connect_map(move |_| {
        on_open.open_popovers.set(on_open.open_popovers.get() + 1);
        on_open.update();
    });
    let on_close = state.clone();
    popover.connect_unmap(move |_| {
        on_close
            .open_popovers
            .set(on_close.open_popovers.get().saturating_sub(1));
        on_close.update();
    });
}

#[cfg(feature = "ui-tests")]
mod tests;
#[cfg(feature = "ui-tests")]
pub use tests::verify_ui;
