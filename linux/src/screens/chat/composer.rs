use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use iris_chat_core::{AppAction, AppState, CurrentChatSnapshot, OutgoingAttachment};

use crate::app_manager::AppManager;
use crate::screens::chat_list::unix_now;
use crate::widgets::clickable::PointerCursorExt;

use super::mention_draft::{MentionDraft, Span};

type SendCallback = Rc<RefCell<Option<Box<dyn Fn()>>>>;

#[derive(Clone)]
struct EditControls {
    state: Rc<RefCell<Option<(String, String)>>>,
    buffer: gtk::TextBuffer,
    mentions: Rc<RefCell<MentionDraft>>,
    input: glib::WeakRef<gtk::TextView>,
    banner: glib::WeakRef<gtk::Box>,
    send: glib::WeakRef<gtk::Button>,
    attach: glib::WeakRef<gtk::MenuButton>,
    preview: glib::WeakRef<gtk::ScrolledWindow>,
    preview_row: glib::WeakRef<gtk::Box>,
    direct: glib::WeakRef<gtk::CheckButton>,
}

impl EditControls {
    fn active(&self) -> bool {
        self.state.borrow().is_some()
    }

    fn begin(&self, message: &iris_chat_core::ChatMessageSnapshot) {
        let (Some(input), Some(banner), Some(send), Some(attach), Some(preview), Some(direct)) = (
            self.input.upgrade(),
            self.banner.upgrade(),
            self.send.upgrade(),
            self.attach.upgrade(),
            self.preview.upgrade(),
            self.direct.upgrade(),
        ) else {
            return;
        };
        let draft = self
            .state
            .borrow()
            .as_ref()
            .map(|(_, draft)| draft.clone())
            .unwrap_or_else(|| self.mentions.borrow().wire_text());
        *self.state.borrow_mut() = Some((message.id.clone(), draft));
        input.add_css_class("editing-message");
        banner.set_visible(true);
        attach.set_sensitive(false);
        preview.set_visible(false);
        direct.set_visible(false);
        send.set_label("Save");
        send.remove_css_class("circular");
        send.set_tooltip_text(Some("Save changes"));
        restore_mention_draft(&self.buffer, &self.mentions, &message.body);
        input.grab_focus();
    }

    fn cancel(&self) {
        let previous = self.state.borrow_mut().take();
        let Some((_, draft)) = previous else { return };
        let (
            Some(input),
            Some(banner),
            Some(send),
            Some(attach),
            Some(preview),
            Some(preview_row),
        ) = (
            self.input.upgrade(),
            self.banner.upgrade(),
            self.send.upgrade(),
            self.attach.upgrade(),
            self.preview.upgrade(),
            self.preview_row.upgrade(),
        )
        else {
            return;
        };
        input.remove_css_class("editing-message");
        banner.set_visible(false);
        attach.set_sensitive(true);
        send.set_child(Some(&crate::widgets::controls::send_icon()));
        send.add_css_class("circular");
        send.set_tooltip_text(Some("Send"));
        preview.set_visible(preview_row.first_child().is_some());
        restore_mention_draft(&self.buffer, &self.mentions, &draft);
        input.grab_focus();
    }

    fn submit(&self, manager: &Rc<AppManager>, chat_id: &str) {
        if !can_send(manager, chat_id) || manager.current_state().busy.sending_message {
            return;
        }
        let text = self.mentions.borrow().wire_text().trim().to_string();
        if text.is_empty() {
            return;
        }
        let target = self.state.borrow().as_ref().map(|(id, _)| id.clone());
        let Some(message_id) = target else { return };
        let valid = manager
            .current_state()
            .current_chat
            .as_ref()
            .is_some_and(|chat| {
                chat.chat_id == chat_id
                    && chat
                        .messages
                        .iter()
                        .any(|m| m.id == message_id && super::message_actions::can_edit(m))
            });
        if !valid {
            self.cancel();
            return;
        }
        manager.dispatch(AppAction::EditMessage {
            chat_id: chat_id.to_owned(),
            message_id,
            text,
        });
        self.cancel();
    }
}

pub(super) struct Composer {
    pub root: gtk::Box,
    send: gtk::Button,
    attach: gtk::MenuButton,
    direct: gtk::CheckButton,
    progress: gtk::ProgressBar,
    ttl: Rc<Cell<Option<u64>>>,
    on_send: SendCallback,
    preview_row: gtk::Box,
    preview_scroll: gtk::ScrolledWindow,
    edit: EditControls,
    mention_completion: super::mention_completion::MentionCompletion,
}

impl Composer {
    pub fn new(chat: &CurrentChatSnapshot, state: &AppState, manager: &Rc<AppManager>) -> Self {
        let outer = gtk::Box::new(gtk::Orientation::Vertical, 6);
        outer.set_margin_top(8);
        outer.set_margin_bottom(8);
        outer.set_margin_start(12);
        outer.set_margin_end(12);

        let editing = Rc::new(RefCell::new(None));
        let edit_banner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let editing_label = gtk::Label::new(Some("Editing message"));
        editing_label.add_css_class("dim-label");
        editing_label.set_hexpand(true);
        editing_label.set_xalign(0.0);
        edit_banner.append(&editing_label);
        let cancel_edit = gtk::Button::with_label("Cancel");
        cancel_edit.show_pointer_cursor();
        cancel_edit.add_css_class("flat");
        edit_banner.append(&cancel_edit);
        edit_banner.set_visible(false);
        outer.append(&edit_banner);

        let preview_scroll = gtk::ScrolledWindow::new();
        preview_scroll.set_hscrollbar_policy(gtk::PolicyType::Automatic);
        preview_scroll.set_vscrollbar_policy(gtk::PolicyType::Never);
        preview_scroll.set_propagate_natural_height(true);
        let preview_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        preview_scroll.set_child(Some(&preview_row));
        outer.append(&preview_scroll);
        rebuild_attachment_previews(&preview_row, manager, &chat.chat_id);
        preview_scroll.set_visible(preview_row.first_child().is_some());

        let direct = gtk::CheckButton::with_label("Send directly");
        direct.set_widget_name("chatDirectFileMode");
        let supports_direct = matches!(chat.kind, iris_chat_core::ChatKind::Direct);
        direct.set_visible(supports_direct && preview_scroll.is_visible());
        let direct_for_preview = direct.clone();
        preview_scroll.connect_visible_notify(move |scroll| {
            direct_for_preview.set_visible(supports_direct && scroll.is_visible());
            if !scroll.is_visible() {
                direct_for_preview.set_active(false);
            }
        });
        outer.append(&direct);

        let progress = gtk::ProgressBar::new();
        progress.set_show_text(false);
        progress.add_css_class("osd");
        outer.append(&progress);

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);

        let attach = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .build();
        attach.add_css_class("flat");
        crate::widgets::controls::composer_control(&attach);
        attach.set_tooltip_text(Some("Add attachment"));
        attach.set_sensitive(!state.busy.uploading_attachment);
        let popover = gtk::Popover::new();
        let sources = gtk::Box::new(gtk::Orientation::Vertical, 2);
        for (label, icon, media_only) in [
            ("Photos and videos", "image-x-generic-symbolic", true),
            ("File", "text-x-generic-symbolic", false),
        ] {
            let source = gtk::Button::new();
            source.show_pointer_cursor();
            let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            content.append(&gtk::Image::from_icon_name(icon));
            content.append(&gtk::Label::new(Some(label)));
            source.set_child(Some(&content));
            source.add_css_class("flat");
            let popover = popover.downgrade();
            let manager_for_attach = manager.clone();
            let chat_id_for_attach = chat.chat_id.clone();
            let preview_row_for_attach = preview_row.clone();
            let preview_scroll_for_attach = preview_scroll.clone();
            let editing_for_attach = editing.clone();
            source.connect_clicked(move |btn| {
                let parent = btn.root().and_then(|r| r.downcast::<gtk::Window>().ok());
                if let Some(popover) = popover.upgrade() {
                    popover.popdown();
                }
                if editing_for_attach.borrow().is_some()
                    || !can_attach(&manager_for_attach, &chat_id_for_attach)
                {
                    return;
                }
                let dialog = gtk::FileDialog::builder().title(label).build();
                if media_only {
                    let media = gtk::FileFilter::new();
                    media.set_name(Some("Photos and videos"));
                    media.add_mime_type("image/*");
                    media.add_mime_type("video/*");
                    let filters = gtk::gio::ListStore::new::<gtk::FileFilter>();
                    filters.append(&media);
                    dialog.set_filters(Some(&filters));
                    dialog.set_default_filter(Some(&media));
                }
                let manager = manager_for_attach.clone();
                let chat_id = chat_id_for_attach.clone();
                let preview_row = preview_row_for_attach.clone();
                let preview_scroll = preview_scroll_for_attach.clone();
                let editing = editing_for_attach.clone();
                dialog.open_multiple(
                    parent.as_ref(),
                    gtk::gio::Cancellable::NONE,
                    move |result| {
                        let Ok(files) = result else { return };
                        if editing.borrow().is_some() || !can_attach(&manager, &chat_id) {
                            return;
                        }
                        for index in 0..files.n_items() {
                            let Some(file) = files.item(index).and_downcast::<gtk::gio::File>()
                            else {
                                continue;
                            };
                            let Some(path) = file.path().filter(|path| path.is_file()) else {
                                continue;
                            };
                            manager.stage_attachment(
                                &chat_id,
                                OutgoingAttachment {
                                    filename: file
                                        .basename()
                                        .map(|p| p.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| "File".into()),
                                    file_path: path.to_string_lossy().into_owned(),
                                },
                            );
                        }
                        rebuild_attachment_previews(&preview_row, &manager, &chat_id);
                        preview_scroll.set_visible(preview_row.first_child().is_some());
                    },
                );
            });
            sources.append(&source);
        }
        popover.set_child(Some(&sources));
        attach.set_popover(Some(&popover));
        row.append(&attach);

        let buffer = gtk::TextBuffer::new(None);
        let mentions = Rc::new(RefCell::new(MentionDraft::default()));
        let manager_for_replay = manager.clone();
        let chat_for_replay = chat.chat_id.clone();
        let editing_for_replay = editing.clone();
        super::mention_editor::install(&buffer, mentions.clone(), move |text| {
            if editing_for_replay.borrow().is_none() {
                manager_for_replay.dispatch(AppAction::SetChatDraft {
                    chat_id: chat_for_replay.clone(),
                    text,
                });
            }
        });
        let input = gtk::TextView::with_buffer(&buffer);
        input.add_css_class("composer-input");
        input.set_accepts_tab(true);
        input.set_widget_name("iris-chat-composer");
        input.set_hexpand(true);
        input.set_wrap_mode(gtk::WrapMode::WordChar);
        input.set_top_margin(9);
        input.set_bottom_margin(9);
        input.set_left_margin(12);
        input.set_right_margin(12);

        let input_scroll = gtk::ScrolledWindow::new();
        input_scroll.set_hexpand(true);
        input_scroll.set_min_content_height(40);
        input_scroll.set_max_content_height(132);
        input_scroll.set_propagate_natural_height(true);
        input_scroll.set_hscrollbar_policy(gtk::PolicyType::Never);
        input_scroll.set_vscrollbar_policy(gtk::PolicyType::Automatic);
        input_scroll.set_child(Some(&input));

        let input_overlay = gtk::Overlay::new();
        input_overlay.set_hexpand(true);
        input_overlay.set_child(Some(&input_scroll));
        super::composer_clipboard::install(
            &input,
            manager,
            &chat.chat_id,
            &direct,
            &preview_row,
            &preview_scroll,
        );

        let placeholder = gtk::Label::new(Some("Message"));
        placeholder.add_css_class("dim-label");
        placeholder.set_halign(gtk::Align::Start);
        placeholder.set_valign(gtk::Align::Start);
        placeholder.set_margin_start(13);
        placeholder.set_margin_top(10);
        placeholder.set_can_target(false);
        input_overlay.add_overlay(&placeholder);

        // Seed before wiring `connect_changed`; the core dedups identical draft writes.
        if !chat.draft.is_empty() {
            restore_mention_draft(&buffer, &mentions, &chat.draft);
        }
        placeholder.set_visible(chat.draft.is_empty());
        row.append(&input_overlay);

        let emoji_btn = gtk::MenuButton::new();
        emoji_btn.set_icon_name("face-smile-symbolic");
        emoji_btn.add_css_class("flat");
        crate::widgets::controls::composer_control(&emoji_btn);
        emoji_btn.set_tooltip_text(Some("Insert emoji"));
        let emoji_chooser = gtk::EmojiChooser::new();
        emoji_btn.set_popover(Some(&emoji_chooser));
        {
            let buffer_for_emoji = buffer.clone();
            let input_for_emoji = input.clone();
            emoji_chooser.connect_emoji_picked(move |_, emoji_text| {
                buffer_for_emoji.insert_at_cursor(emoji_text);
                input_for_emoji.grab_focus();
            });
        }
        row.append(&emoji_btn);

        {
            let input_for_focus = input.clone();
            gtk::glib::idle_add_local_once(move || {
                input_for_focus.grab_focus();
            });
        }

        {
            let manager_for_typing = manager.clone();
            let chat_id_for_typing = chat.chat_id.clone();
            let placeholder_for_typing = placeholder.clone();
            let editing = editing.clone();
            let mentions = mentions.clone();
            buffer.connect_changed(move |buffer| {
                let text = composer_buffer_text(buffer);
                mentions.borrow_mut().changed(&text);
                placeholder_for_typing.set_visible(text.is_empty());
                if text.is_empty() {
                    manager_for_typing.dispatch(AppAction::StopTyping {
                        chat_id: chat_id_for_typing.clone(),
                    });
                } else if can_send(&manager_for_typing, &chat_id_for_typing) {
                    manager_for_typing.dispatch(AppAction::SendTyping {
                        chat_id: chat_id_for_typing.clone(),
                    });
                }
                if editing.borrow().is_none() && !mentions.borrow().is_replaying() {
                    manager_for_typing.dispatch(AppAction::SetChatDraft {
                        chat_id: chat_id_for_typing.clone(),
                        text: mentions.borrow().wire_text(),
                    });
                }
            });
        }

        let busy = state.busy.sending_message;
        let send = gtk::Button::new();
        send.set_child(Some(&crate::widgets::controls::send_icon()));
        send.add_css_class("suggested-action");
        crate::widgets::controls::composer_control(&send);
        send.set_tooltip_text(Some("Send"));
        send.set_sensitive(!busy);
        row.append(&send);

        let edit = EditControls {
            state: editing,
            buffer: buffer.clone(),
            mentions: mentions.clone(),
            input: input.downgrade(),
            banner: edit_banner.downgrade(),
            send: send.downgrade(),
            attach: attach.downgrade(),
            preview: preview_scroll.downgrade(),
            preview_row: preview_row.downgrade(),
            direct: direct.downgrade(),
        };
        let edit_for_cancel = edit.clone();
        cancel_edit.connect_clicked(move |_| edit_for_cancel.cancel());

        let chat_id = chat.chat_id.clone();
        let ttl = Rc::new(Cell::new(chat.message_ttl_seconds));
        let ttl_for_click = ttl.clone();
        let manager_for_click = manager.clone();
        let buffer_for_click = buffer.clone();
        let preview_row_for_send = preview_row.clone();
        let preview_scroll_for_send = preview_scroll.clone();
        let on_send: SendCallback = Rc::new(RefCell::new(None));
        let sent = on_send.clone();
        let direct_for_click = direct.clone();
        let edit_for_click = edit.clone();
        send.connect_clicked(move |btn| {
            if edit_for_click.active() {
                edit_for_click.submit(&manager_for_click, &chat_id);
                return;
            }
            if submit_composer(
                &manager_for_click,
                &chat_id,
                &buffer_for_click,
                &edit_for_click.mentions,
                ttl_for_click.get(),
                direct_for_click.is_active(),
                &preview_row_for_send,
                &preview_scroll_for_send,
            ) {
                if let Some(callback) = sent.borrow().as_ref() {
                    callback();
                }
                btn.set_sensitive(false);
            }
        });

        let chat_id = chat.chat_id.clone();
        let ttl_for_enter = ttl.clone();
        let manager_for_enter = manager.clone();
        let buffer_for_enter = buffer.clone();
        let preview_row_for_enter = preview_row.clone();
        let preview_scroll_for_enter = preview_scroll.clone();
        let key_controller = gtk::EventControllerKey::new();
        let mentions_for_insert = mentions.clone();
        let buffer_for_insert = buffer.clone();
        let manager_for_insert = manager.clone();
        let chat_for_insert = chat.chat_id.clone();
        let editing_for_insert = edit.state.clone();
        let mention_completion = super::mention_completion::MentionCompletion::new(
            &input,
            &row,
            move |offset, label, token| {
                let text = composer_buffer_text(&buffer_for_insert);
                let byte = text
                    .char_indices()
                    .nth(offset as usize)
                    .map(|(byte, _)| byte)
                    .unwrap_or(text.len());
                mentions_for_insert.borrow_mut().insert(byte, label, token);
                if editing_for_insert.borrow().is_none() {
                    manager_for_insert.dispatch(AppAction::SetChatDraft {
                        chat_id: chat_for_insert.clone(),
                        text: mentions_for_insert.borrow().wire_text(),
                    });
                }
            },
        );
        mention_completion.bind_profiles(manager);
        let mentions_for_key = mention_completion.clone();
        let emoji_completion = super::emoji_completion::EmojiCompletion::new(&input, &row);
        key_controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        let direct_for_enter = direct.clone();
        let sent = on_send.clone();
        let edit_for_enter = edit.clone();
        key_controller.connect_key_pressed(move |_, keyval, _, state| {
            if mentions_for_key.handle_key(keyval, state)
                || emoji_completion.handle_key(keyval, state)
            {
                return glib::Propagation::Stop;
            }
            if keyval == gtk::gdk::Key::Escape && edit_for_enter.active() {
                edit_for_enter.cancel();
                return glib::Propagation::Stop;
            }
            if !matches!(keyval, gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter)
                || state.contains(gtk::gdk::ModifierType::SHIFT_MASK)
            {
                return glib::Propagation::Proceed;
            }

            if edit_for_enter.active() {
                edit_for_enter.submit(&manager_for_enter, &chat_id);
                return glib::Propagation::Stop;
            }
            if submit_composer(
                &manager_for_enter,
                &chat_id,
                &buffer_for_enter,
                &edit_for_enter.mentions,
                ttl_for_enter.get(),
                direct_for_enter.is_active(),
                &preview_row_for_enter,
                &preview_scroll_for_enter,
            ) {
                if let Some(callback) = sent.borrow().as_ref() {
                    callback();
                }
            }
            glib::Propagation::Stop
        });
        input.add_controller(key_controller);

        outer.append(&row);
        let composer = Self {
            root: outer,
            send,
            attach,
            direct,
            progress,
            ttl,
            on_send,
            preview_row,
            preview_scroll,
            edit,
            mention_completion,
        };
        composer.update(chat, state);
        composer
    }

    pub fn on_send(&self, callback: impl Fn() + 'static) {
        *self.on_send.borrow_mut() = Some(Box::new(callback));
    }

    pub fn install_edit_action(&self, root: &gtk::Box, manager: &Rc<AppManager>, chat_id: &str) {
        let actions = gtk::gio::SimpleActionGroup::new();
        let action = gtk::gio::SimpleAction::new("edit", Some(&String::static_variant_type()));
        let manager = manager.clone();
        let chat_id = chat_id.to_owned();
        let edit = self.edit.clone();
        action.connect_activate(move |_, value| {
            let Some(id) = value.and_then(|v| v.get::<String>()) else {
                return;
            };
            if !can_attach(&manager, &chat_id) {
                return;
            }
            let state = manager.current_state();
            if let Some(message) = state
                .current_chat
                .as_ref()
                .filter(|c| c.chat_id == chat_id)
                .and_then(|c| {
                    c.messages
                        .iter()
                        .find(|m| m.id == id && super::message_actions::can_edit(m))
                })
            {
                edit.begin(message);
            }
        });
        actions.add_action(&action);
        root.insert_action_group("message", Some(&actions));
    }

    pub fn file_drop_target(&self, manager: &Rc<AppManager>, chat_id: &str) -> gtk::DropTarget {
        let target = gtk::DropTarget::new(
            gtk::gdk::FileList::static_type(),
            gtk::gdk::DragAction::COPY,
        );
        target.set_preload(true);
        target.set_propagation_phase(gtk::PropagationPhase::Capture);
        let manager = manager.clone();
        let chat_id = chat_id.to_owned();
        let row = self.preview_row.clone();
        let scroll = self.preview_scroll.clone();
        let manager_for_hover = manager.clone();
        let chat_for_hover = chat_id.clone();
        let edit_for_hover = self.edit.clone();
        target.connect_value_notify(move |target| {
            let valid = !edit_for_hover.active()
                && can_attach(&manager_for_hover, &chat_for_hover)
                && target.value().as_ref().and_then(dropped_files).is_some();
            if let Some(widget) = target.widget() {
                if valid {
                    widget.add_css_class("file-drop-target");
                } else {
                    widget.remove_css_class("file-drop-target");
                }
            }
        });
        target.connect_leave(|target| {
            if let Some(widget) = target.widget() {
                widget.remove_css_class("file-drop-target");
            }
        });
        let edit = self.edit.clone();
        target.connect_drop(move |target, value, _, _| {
            if let Some(widget) = target.widget() {
                widget.remove_css_class("file-drop-target");
            }
            if edit.active() || !can_attach(&manager, &chat_id) {
                return false;
            }
            let Some(files) = dropped_files(value) else {
                return false;
            };
            for attachment in files {
                manager.stage_attachment(&chat_id, attachment);
            }
            rebuild_attachment_previews(&row, &manager, &chat_id);
            scroll.set_visible(row.first_child().is_some());
            true
        });
        target
    }

    pub fn update(&self, chat: &CurrentChatSnapshot, state: &AppState) {
        self.mention_completion
            .set_people(if chat.kind == iris_chat_core::ChatKind::Group {
                chat.participants.clone()
            } else {
                vec![]
            });
        let editing_id = self.edit.state.borrow().as_ref().map(|(id, _)| id.clone());
        if editing_id.is_some_and(|id| {
            !chat
                .messages
                .iter()
                .any(|m| m.id == id && super::message_actions::can_edit(m))
        }) {
            self.edit.cancel();
        }
        // The live buffer owns local edits. Replaying a queued draft here would
        // overwrite newer typing, the selection, or an input method's preedit.
        self.ttl.set(chat.message_ttl_seconds);
        self.direct
            .set_sensitive(!state.busy.sending_message && !state.busy.uploading_attachment);
        self.send.set_sensitive(
            !state.busy.sending_message
                && !super::is_removed_group(chat)
                && chat.direct_chat_capability.as_ref().is_none_or(|state| {
                    matches!(state, iris_chat_core::DirectChatCapabilityState::Available)
                }),
        );
        self.attach.set_sensitive(
            !self.edit.active()
                && !state.busy.uploading_attachment
                && !super::is_removed_group(chat),
        );
        self.progress.set_visible(state.busy.uploading_attachment);
        if state.busy.uploading_attachment {
            if let Some(upload) = state
                .busy
                .upload_progress
                .as_ref()
                .filter(|p| p.total_bytes > 0)
            {
                self.progress.set_fraction(
                    (upload.bytes_uploaded as f64 / upload.total_bytes as f64).clamp(0.0, 1.0),
                );
            } else {
                self.progress.pulse();
            }
        }
    }
}

fn restore_mention_draft(buffer: &gtk::TextBuffer, draft: &Rc<RefCell<MentionDraft>>, wire: &str) {
    let spans = iris_chat_core::message_mentions(wire.to_string())
        .into_iter()
        .filter_map(|mention| {
            let start = super::mention_text::byte_at_utf16(wire, mention.start)?;
            let end = super::mention_text::byte_at_utf16(wire, mention.start + mention.length)?;
            Some(Span {
                range: start..end,
                label: mention.label,
                token: wire[start..end].to_string(),
            })
        })
        .collect();
    let text = draft.borrow_mut().restore(wire, spans);
    draft.borrow_mut().restoring = true;
    buffer.begin_irreversible_action();
    buffer.set_text(&text);
    buffer.end_irreversible_action();
    draft.borrow_mut().restoring = false;
}

fn composer_buffer_text(buffer: &gtk::TextBuffer) -> String {
    let (start, end) = buffer.bounds();
    buffer.text(&start, &end, true).to_string()
}

fn submit_composer(
    manager: &Rc<AppManager>,
    chat_id: &str,
    buffer: &gtk::TextBuffer,
    mentions: &Rc<RefCell<MentionDraft>>,
    ttl_seconds: Option<u64>,
    direct: bool,
    preview_row: &gtk::Box,
    preview_scroll: &gtk::ScrolledWindow,
) -> bool {
    if !can_send(manager, chat_id) {
        return false;
    }
    let text = mentions.borrow().wire_text().trim().to_string();
    let staged = manager.staged_attachments(chat_id);
    if text.is_empty() && staged.is_empty() {
        return false;
    }

    buffer.set_text("");
    dispatch_send(manager, chat_id, text, ttl_seconds, direct);
    rebuild_attachment_previews(preview_row, manager, chat_id);
    preview_scroll.set_visible(preview_row.first_child().is_some());
    true
}

pub(super) fn rebuild_attachment_previews(row: &gtk::Box, manager: &Rc<AppManager>, chat_id: &str) {
    while let Some(child) = row.first_child() {
        row.remove(&child);
    }
    for attachment in manager.staged_attachments(chat_id) {
        row.append(&attachment_chip(manager, chat_id, &attachment, row));
    }
}

fn attachment_chip(
    manager: &Rc<AppManager>,
    chat_id: &str,
    attachment: &OutgoingAttachment,
    row: &gtk::Box,
) -> gtk::Widget {
    if is_image_filename(&attachment.filename) {
        if let Some(widget) = image_attachment_chip(manager, chat_id, attachment, row) {
            return widget;
        }
    }

    let chip = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    chip.add_css_class("card");
    chip.set_margin_top(2);
    chip.set_margin_bottom(2);

    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    inner.set_margin_top(6);
    inner.set_margin_bottom(6);
    inner.set_margin_start(10);
    inner.set_margin_end(4);

    let icon = gtk::Image::from_icon_name(attachment_icon_name(&attachment.filename));
    icon.set_pixel_size(20);
    inner.append(&icon);

    let label = gtk::Label::new(Some(&attachment.filename));
    label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    label.set_max_width_chars(24);
    label.set_xalign(0.0);
    inner.append(&label);

    let remove = gtk::Button::from_icon_name("window-close-symbolic");
    remove.show_pointer_cursor();
    remove.add_css_class("flat");
    remove.add_css_class("circular");
    remove.set_tooltip_text(Some("Remove attachment"));
    let manager_for_remove = manager.clone();
    let chat_id_for_remove = chat_id.to_string();
    let file_path = attachment.file_path.clone();
    let row_for_remove = row.downgrade();
    remove.connect_clicked(move |_| {
        manager_for_remove.unstage_attachment(&chat_id_for_remove, &file_path);
        let Some(row_for_remove) = row_for_remove.upgrade() else {
            return;
        };
        rebuild_attachment_previews(&row_for_remove, &manager_for_remove, &chat_id_for_remove);
        if let Some(scroll) = row_for_remove
            .ancestor(gtk::ScrolledWindow::static_type())
            .and_downcast::<gtk::ScrolledWindow>()
        {
            scroll.set_visible(row_for_remove.first_child().is_some());
        }
    });
    inner.append(&remove);

    chip.append(&inner);
    chip.upcast()
}

fn image_attachment_chip(
    manager: &Rc<AppManager>,
    chat_id: &str,
    attachment: &OutgoingAttachment,
    row: &gtk::Box,
) -> Option<gtk::Widget> {
    let texture = gtk::gdk::Texture::from_filename(&attachment.file_path).ok()?;

    let overlay = gtk::Overlay::new();
    overlay.set_margin_top(2);
    overlay.set_margin_bottom(2);
    overlay.set_tooltip_text(Some(&attachment.filename));

    let picture = gtk::Picture::for_paintable(&texture);
    picture.set_can_shrink(true);
    picture.set_size_request(56, 56);
    picture.set_content_fit(gtk::ContentFit::Cover);
    picture.add_css_class("card");
    overlay.set_child(Some(&picture));

    let remove = gtk::Button::from_icon_name("window-close-symbolic");
    remove.show_pointer_cursor();
    remove.add_css_class("circular");
    remove.add_css_class("osd");
    remove.set_tooltip_text(Some("Remove attachment"));
    remove.set_halign(gtk::Align::End);
    remove.set_valign(gtk::Align::Start);
    remove.set_margin_top(2);
    remove.set_margin_end(2);
    let manager_for_remove = manager.clone();
    let chat_id_for_remove = chat_id.to_string();
    let file_path = attachment.file_path.clone();
    let row_for_remove = row.downgrade();
    remove.connect_clicked(move |_| {
        manager_for_remove.unstage_attachment(&chat_id_for_remove, &file_path);
        let Some(row_for_remove) = row_for_remove.upgrade() else {
            return;
        };
        rebuild_attachment_previews(&row_for_remove, &manager_for_remove, &chat_id_for_remove);
        if let Some(scroll) = row_for_remove
            .ancestor(gtk::ScrolledWindow::static_type())
            .and_downcast::<gtk::ScrolledWindow>()
        {
            scroll.set_visible(row_for_remove.first_child().is_some());
        }
    });
    overlay.add_overlay(&remove);

    Some(overlay.upcast())
}

fn is_image_filename(filename: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    matches!(
        ext,
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "heic" | "heif" | "avif" | "tif" | "tiff"
    )
}

fn attachment_icon_name(filename: &str) -> &'static str {
    let lower = filename.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "heic" | "heif" => "image-x-generic",
        "mp4" | "mov" | "mkv" | "webm" | "avi" => "video-x-generic",
        "mp3" | "wav" | "ogg" | "flac" | "m4a" | "aac" => "audio-x-generic",
        "zip" | "tar" | "gz" | "rar" | "7z" => "package-x-generic",
        "pdf" | "doc" | "docx" | "txt" | "md" => "text-x-generic",
        _ => "mail-attachment-symbolic",
    }
}

fn dispatch_send(
    manager: &Rc<AppManager>,
    chat_id: &str,
    text: String,
    ttl_seconds: Option<u64>,
    direct: bool,
) {
    let staged = manager.take_staged_attachments(chat_id);
    if !staged.is_empty() {
        manager.dispatch(if direct {
            AppAction::SendDirectFiles {
                chat_id: chat_id.into(),
                attachments: staged,
                caption: text,
            }
        } else {
            AppAction::SendAttachments {
                chat_id: chat_id.into(),
                attachments: staged,
                caption: text,
            }
        });
        return;
    }
    manager.dispatch(send_action(chat_id, text, ttl_seconds));
}

fn send_action(chat_id: &str, text: String, ttl_seconds: Option<u64>) -> AppAction {
    if let Some(ttl) = ttl_seconds.filter(|t| *t > 0) {
        let now = unix_now();
        AppAction::SendDisappearingMessage {
            chat_id: chat_id.to_string(),
            text,
            expires_at_secs: now + ttl,
        }
    } else {
        AppAction::SendMessage {
            chat_id: chat_id.to_string(),
            text,
        }
    }
}

fn can_send(manager: &AppManager, chat_id: &str) -> bool {
    manager
        .current_state()
        .current_chat
        .as_ref()
        .filter(|chat| chat.chat_id == chat_id)
        .is_some_and(|chat| {
            !super::is_removed_group(chat)
                && chat.direct_chat_capability.as_ref().is_none_or(|state| {
                    matches!(state, iris_chat_core::DirectChatCapabilityState::Available)
                })
        })
}

// File lists from remote URI drags and directories are not attachments. Reject
// the entire selection so a partial drop never silently omits a file.
pub(super) fn dropped_files(value: &glib::Value) -> Option<Vec<OutgoingAttachment>> {
    let list = value.get::<gtk::gdk::FileList>().ok()?;
    let files = list.files();
    if files.is_empty() {
        return None;
    }
    files
        .iter()
        .map(|file| {
            let path = file.path()?;
            if !path.is_file() {
                return None;
            }
            Some(OutgoingAttachment {
                filename: path.file_name()?.to_string_lossy().into_owned(),
                file_path: path.to_string_lossy().into_owned(),
            })
        })
        .collect()
}

pub(super) fn can_attach(manager: &AppManager, chat_id: &str) -> bool {
    let state = manager.current_state();
    !state.busy.sending_message
        && !state.busy.uploading_attachment
        && state
            .current_chat
            .as_ref()
            .filter(|chat| chat.chat_id == chat_id)
            .is_some_and(|chat| {
                !super::is_removed_group(chat)
                    && !(matches!(chat.kind, iris_chat_core::ChatKind::Direct)
                        && (chat.is_request || super::is_user_blocked(&state.preferences, chat_id)))
                    && chat
                        .direct_chat_capability
                        .as_ref()
                        .is_none_or(|capability| {
                            matches!(
                                capability,
                                iris_chat_core::DirectChatCapabilityState::Available
                            )
                        })
            })
}
