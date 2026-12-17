use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Mutex, OnceLock};

use adw::prelude::*;
use gtk::glib;
use iris_chat_core::{
    image_load_urls, peer_input_to_npub, AppAction, AppState, ChatKind, ChatMessageKind,
    ChatMessageSnapshot, ChatThreadSnapshot, CurrentChatSnapshot, DeliveryState,
    MessageAttachmentSnapshot, MessageReactionSnapshot, MessageReactor,
    MessageRecipientDeliverySnapshot, PreferencesSnapshot,
};

use crate::app_manager::AppManager;
use crate::screens::chat_list::{relative_time, unix_now};
use crate::widgets::clickable::PointerCursorExt;
use crate::widgets::{audio_message, image_cache};

mod chat_links;
mod completion_popover;
mod image_clipboard;
mod mention_completion;
mod mention_completion_logic;
#[cfg(feature = "ui-tests")]
mod mention_completion_tests;
#[cfg(feature = "ui-tests")]
pub use mention_completion_tests::verify_ui as verify_mention_completion_ui;
mod mention_draft;
mod mention_editor;
mod mention_text;
#[cfg(feature = "ui-tests")]
pub use image_clipboard::verify_ui as verify_image_clipboard_ui;
mod contact_details;
use contact_details::nickname_card;
#[cfg(feature = "ui-tests")]
mod completion_screenshots;
mod composer;
mod composer_clipboard;
mod emoji_completion;
mod emoji_completion_logic;
#[cfg(feature = "ui-tests")]
mod emoji_completion_tests;
#[cfg(feature = "ui-tests")]
pub use composer_clipboard::tests::verify_ui as verify_composer_clipboard_ui;
#[cfg(feature = "ui-tests")]
pub use emoji_completion_tests::verify_ui as verify_emoji_completion_ui;
mod direct_files;
mod expiry;
#[cfg(feature = "ui-tests")]
pub use direct_files::open_target_for_path as direct_files_open_target;
#[cfg(feature = "ui-tests")]
pub use direct_files::verify_ui as verify_direct_files_ui;
pub(super) use expiry::settings_row as disappearing_messages_row;
mod grouping;
mod message_actions;
mod message_attachment_info;
#[cfg(feature = "ui-tests")]
pub use message_actions::verify_edit_history_ui;
#[cfg(feature = "ui-tests")]
pub use message_actions::verify_ui as verify_message_actions_ui;
mod safety;
mod timeline;
mod view;
pub use view::ChatView;

use chat_links::{install_link_actions, linkified_text};
use safety::{
    blocked_bar, can_change_chat, delayed_capability_bar, is_removed_group, is_user_blocked,
    message_request_bar, present_block_user_dialog_with_outcome, present_report_user_dialog,
    removed_group_bar, BlockDialogOutcome,
};

#[derive(Clone)]
pub struct ChatInfoSnapshot {
    pub social_connection: Option<iris_chat_core::SocialConnectionSnapshot>,
    pub chat_id: String,
    pub display_name: String,
    pub nickname: Option<String>,
    pub contact_note: Option<String>,
    pub profile_name: Option<String>,
    pub subtitle: Option<String>,
    pub picture_url: Option<String>,
    pub about: Option<String>,
    pub is_muted: bool,
    pub show_message_action: bool,
    pub preferences: PreferencesSnapshot,
}

pub fn chat_info_for_owner(
    owner: &str,
    fallback_name: &str,
    fallback_picture: Option<&str>,
    state: &AppState,
) -> ChatInfoSnapshot {
    let chat = state
        .chat_list
        .iter()
        .find(|chat| chat.chat_id == owner && chat.kind == ChatKind::Direct);
    let participant = state.current_chat.as_ref().and_then(|chat| {
        chat.participants
            .iter()
            .find(|person| person.owner_pubkey_hex == owner)
    });
    ChatInfoSnapshot {
        chat_id: owner.to_string(),
        display_name: chat
            .map(|c| c.display_name.clone())
            .or_else(|| participant.map(|p| p.display_name.clone()))
            .unwrap_or_else(|| fallback_name.to_string()),
        social_connection: chat
            .and_then(|c| c.social_connection.clone())
            .or_else(|| participant.and_then(|p| p.social_connection.clone())),
        picture_url: chat
            .and_then(|c| c.picture_url.clone())
            .or_else(|| participant.and_then(|p| p.picture_url.clone()))
            .or_else(|| fallback_picture.map(str::to_string)),
        nickname: chat.and_then(|c| c.nickname.clone()),
        contact_note: chat.and_then(|c| c.contact_note.clone()),
        profile_name: chat.and_then(|c| c.profile_name.clone()),
        subtitle: chat.and_then(|c| c.subtitle.clone()),
        about: chat.and_then(|c| c.about.clone()),
        is_muted: chat.is_some_and(|c| c.is_muted),
        show_message_action: true,
        preferences: state.preferences.clone(),
    }
}

struct ParticipantInfo {
    owner_pubkey_hex: Option<String>,
    name: String,
    picture_url: Option<String>,
    is_me: bool,
}

pub fn render(chat_id: &str, state: &AppState, manager: &Rc<AppManager>) -> gtk::Widget {
    let mut view = ChatView::new(chat_id);
    view.update(state, manager);
    view.root.upcast()
}

pub fn present_chat_info(
    parent: Option<&gtk::Window>,
    info: ChatInfoSnapshot,
    manager: Rc<AppManager>,
) {
    let dialog = adw::Dialog::builder()
        .title(&info.display_name)
        .content_width(360)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 16);
    content.set_margin_top(24);
    content.set_margin_bottom(20);
    content.set_margin_start(20);
    content.set_margin_end(20);

    let header_row = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    header_row.set_halign(gtk::Align::Start);

    let avatar = adw::Avatar::new(72, Some(&info.display_name), true);
    if let Some(url) = info.picture_url.as_deref() {
        if url.starts_with("http://") || url.starts_with("https://") {
            image_cache::fetch_proxied_into_avatar(&avatar, url, &info.preferences, 144);
        }
    }
    header_row.append(&crate::widgets::social_badge::user_avatar(
        &avatar,
        info.social_connection.as_ref(),
        &info.chat_id,
        &manager,
    ));

    let text_column = gtk::Box::new(gtk::Orientation::Vertical, 4);
    text_column.set_valign(gtk::Align::Center);

    let header = gtk::Label::new(None);
    header.set_markup(&crate::widgets::person_name::markup(
        &info.display_name,
        &info.chat_id,
        crate::widgets::person_name::explicit(
            info.nickname.as_deref(),
            info.profile_name.as_deref(),
        ),
    ));
    header.add_css_class("title-2");
    header.set_halign(gtk::Align::Start);
    header.set_xalign(0.0);
    header.set_wrap(true);
    text_column.append(&header);

    if let Some(subtitle) = info.subtitle.as_deref().filter(|s| !s.is_empty()) {
        let sub = gtk::Label::new(Some(subtitle));
        sub.add_css_class("dim-label");
        sub.set_wrap(true);
        sub.set_max_width_chars(36);
        sub.set_xalign(0.0);
        sub.set_halign(gtk::Align::Start);
        text_column.append(&sub);
    }
    header_row.append(&text_column);
    content.append(&header_row);
    if let Some(connection) = &info.social_connection {
        content.append(&crate::widgets::social_badge::description(connection));
    }

    if let Some(about) = info
        .about
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        content.append(&profile_about_card(about));
    }

    if let Some(chat) = manager
        .current_state()
        .current_chat
        .as_ref()
        .filter(|chat| chat.chat_id == info.chat_id)
    {
        content.append(&crate::widgets::contact_actions::profile(
            chat, &manager, &dialog,
        ));
    }
    let common_groups = manager.mutual_groups(&info.chat_id);
    if !common_groups.is_empty() {
        content.append(&common_groups_card(
            common_groups,
            &info.preferences,
            &dialog,
            manager.clone(),
        ));
    }

    content.append(&nickname_card(&info, manager.clone()));

    if info.show_message_action {
        let message = gtk::Button::with_label("Message");
        message.set_halign(gtk::Align::Start);
        let manager_for_message = manager.clone();
        let chat_id_for_message = info.chat_id.clone();
        let dialog_for_message = dialog.downgrade();
        message.connect_clicked(move |_| {
            manager_for_message.dispatch(AppAction::OpenChat {
                chat_id: chat_id_for_message.clone(),
            });
            if let Some(dialog) = dialog_for_message.upgrade() {
                dialog.close();
            }
        });
        content.append(&message);
    }

    let closing = dialog.downgrade();
    content.append(&super::chat_details_actions(
        &manager,
        &info.chat_id,
        &info.display_name,
        move || {
            if let Some(closing) = closing.upgrade() {
                closing.close();
            }
        },
    ));
    let mute = gtk::Button::with_label("Mute notifications…");
    mute.set_halign(gtk::Align::Start);
    let manager_for_mute = manager.clone();
    let chat_id_for_mute = info.chat_id.clone();
    let initial_muted = info.is_muted;
    mute.connect_clicked(move |button| {
        let parent = button
            .root()
            .and_then(|root| root.downcast::<gtk::Window>().ok());
        let muted = chat_is_muted(&manager_for_mute.current_state(), &chat_id_for_mute)
            .unwrap_or(initial_muted);
        super::show_chat_mute_options(
            parent.as_ref(),
            &manager_for_mute,
            &chat_id_for_mute,
            muted,
        );
    });
    content.append(&mute);

    let blocked = is_user_blocked(&manager.current_state().preferences, &info.chat_id);
    let block = gtk::Button::new();
    apply_block_button_state(&block, blocked);
    block.set_halign(gtk::Align::Start);
    let handle_block_outcome: Rc<dyn Fn(BlockDialogOutcome)> = {
        let block = block.downgrade();
        let dialog = dialog.downgrade();
        Rc::new(move |outcome| match outcome {
            BlockDialogOutcome::Blocked => {
                if let Some(block) = block.upgrade() {
                    apply_block_button_state(&block, true);
                }
            }
            BlockDialogOutcome::DeletedChat => {
                if let Some(dialog) = dialog.upgrade() {
                    dialog.close();
                }
            }
        })
    };
    let manager_for_block = manager.clone();
    let chat_id_for_block = info.chat_id.clone();
    let display_name_for_block = info.display_name.clone();
    let outcome_for_block = handle_block_outcome.clone();
    block.connect_clicked(move |btn| {
        let blocked = is_user_blocked(
            &manager_for_block.current_state().preferences,
            &chat_id_for_block,
        );
        if blocked {
            manager_for_block.dispatch(AppAction::SetUserBlocked {
                owner_pubkey_hex: chat_id_for_block.clone(),
                blocked: false,
            });
            apply_block_button_state(btn, false);
            return;
        }
        let parent = btn
            .root()
            .and_then(|root| root.downcast::<gtk::Window>().ok());
        let outcome = outcome_for_block.clone();
        present_block_user_dialog_with_outcome(
            parent.as_ref(),
            chat_id_for_block.clone(),
            display_name_for_block.clone(),
            manager_for_block.clone(),
            move |event| outcome(event),
        );
    });
    content.append(&block);

    let report = gtk::Button::with_label("Report user");
    report.add_css_class("destructive-action");
    report.set_halign(gtk::Align::Start);
    let manager_for_report = manager.clone();
    let chat_id_for_report = info.chat_id.clone();
    let display_name_for_report = info.display_name.clone();
    let outcome_for_report = handle_block_outcome;
    report.connect_clicked(move |btn| {
        let parent = btn
            .root()
            .and_then(|root| root.downcast::<gtk::Window>().ok());
        let outcome = outcome_for_report.clone();
        present_report_user_dialog(
            parent.as_ref(),
            chat_id_for_report.clone(),
            display_name_for_report.clone(),
            manager_for_report.clone(),
            move |event| outcome(event),
        );
    });
    content.append(&report);

    let delete = gtk::Button::with_label("Delete chat");
    delete.add_css_class("destructive-action");
    delete.set_halign(gtk::Align::Start);
    let manager_for_delete = manager.clone();
    let chat_id_for_delete = info.chat_id.clone();
    let dialog_for_delete = dialog.downgrade();
    delete.connect_clicked(move |_| {
        manager_for_delete.dispatch(AppAction::DeleteChat {
            chat_id: chat_id_for_delete.clone(),
        });
        if let Some(dialog) = dialog_for_delete.upgrade() {
            dialog.close();
        }
    });
    content.append(&delete);

    dialog.set_child(Some(&content));
    crate::widgets::dialogs::present(&dialog, parent);
}

fn chat_is_muted(state: &AppState, chat_id: &str) -> Option<bool> {
    state
        .current_chat
        .as_ref()
        .filter(|chat| chat.chat_id == chat_id)
        .map(|chat| chat.is_muted)
        .or_else(|| {
            state
                .chat_list
                .iter()
                .find(|chat| chat.chat_id == chat_id)
                .map(|chat| chat.is_muted)
        })
}

fn apply_block_button_state(button: &gtk::Button, blocked: bool) {
    button.set_label(if blocked {
        "Unblock user"
    } else {
        "Block user"
    });
    if blocked {
        button.remove_css_class("destructive-action");
    } else {
        button.add_css_class("destructive-action");
    }
}

fn profile_about_card(about: &str) -> gtk::Widget {
    let group = adw::PreferencesGroup::new();
    let row = adw::PreferencesRow::new();
    let body = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    body.set_margin_top(12);
    body.set_margin_bottom(12);
    body.set_margin_start(12);
    body.set_margin_end(12);
    let icon = gtk::Image::from_icon_name("document-edit-symbolic");
    icon.set_valign(gtk::Align::Start);
    body.append(&icon);

    let linkified = linkified_text(about);
    let label = if linkified.urls.is_empty() {
        gtk::Label::new(Some(about))
    } else {
        let label = gtk::Label::new(None);
        label.set_markup(&linkified.markup);
        install_link_actions(&label, linkified.urls);
        label
    };
    label.set_wrap(true);
    label.set_lines(3);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_selectable(true);
    body.append(&label);
    row.set_child(Some(&body));
    group.add(&row);
    group.upcast()
}

fn common_groups_card(
    groups: Vec<ChatThreadSnapshot>,
    preferences: &PreferencesSnapshot,
    dialog: &adw::Dialog,
    manager: Rc<AppManager>,
) -> gtk::Widget {
    let section = adw::PreferencesGroup::builder()
        .title("Groups in common")
        .build();

    for group in groups {
        let title = if group.display_name.trim().is_empty() {
            "Group".to_string()
        } else {
            group.display_name.clone()
        };
        let row = adw::ActionRow::builder()
            .title(title)
            .use_markup(false)
            .activatable(true)
            .build();
        row.set_subtitle(&format!("{} people", group.member_count));
        let avatar = adw::Avatar::new(32, Some(&group.display_name), true);
        if let Some(url) = group.picture_url.as_deref() {
            if url.starts_with("http://") || url.starts_with("https://") {
                image_cache::fetch_proxied_into_avatar(&avatar, url, preferences, 64);
            }
        }
        row.add_prefix(&avatar);
        let chevron = gtk::Image::from_icon_name("go-next-symbolic");
        chevron.add_css_class("dim-label");
        row.add_suffix(&chevron);

        let manager_for_row = manager.clone();
        let dialog_for_row = dialog.downgrade();
        let chat_id = group.chat_id.clone();
        row.connect_activated(move |_| {
            let Some(group_id) = group_id_from_chat_id(&chat_id) else {
                return;
            };
            if let Some(dialog) = dialog_for_row.upgrade() {
                dialog.close();
            }
            manager_for_row.dispatch(AppAction::PushScreen {
                screen: iris_chat_core::Screen::GroupDetails { group_id },
            });
        });
        section.add(&row);
    }

    section.upcast()
}

fn group_id_from_chat_id(chat_id: &str) -> Option<String> {
    let trimmed = chat_id.trim();
    let prefix = "group:";
    let starts_with_group = trimmed
        .get(..prefix.len())
        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix));
    if !starts_with_group {
        return None;
    }
    let group_id = trimmed[prefix.len()..].trim();
    if group_id.is_empty() {
        None
    } else {
        Some(group_id.to_string())
    }
}

fn present_message_info(
    parent: Option<&gtk::Window>,
    message: &ChatMessageSnapshot,
    manager: &Rc<AppManager>,
) {
    let state = manager.current_state();
    let Some((chat, message)) = message_actions::live_message(&state, message) else {
        return;
    };
    let dialog = adw::Dialog::builder()
        .title("Message Details")
        .content_width(420)
        .content_height(560)
        .build();

    let scroll = gtk::ScrolledWindow::new();
    scroll.set_hscrollbar_policy(gtk::PolicyType::Never);
    scroll.set_vscrollbar_policy(gtk::PolicyType::Automatic);
    scroll.set_propagate_natural_height(true);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 14);
    content.set_margin_top(20);
    content.set_margin_bottom(20);
    content.set_margin_start(20);
    content.set_margin_end(20);

    let header_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    header_row.set_halign(gtk::Align::Start);
    let glyph = gtk::Label::new(Some(delivery_glyph(&message.delivery)));
    glyph.add_css_class("title-2");
    header_row.append(&glyph);
    let status_label = gtk::Label::new(Some(delivery_label(&message.delivery)));
    status_label.add_css_class("title-3");
    status_label.set_xalign(0.0);
    header_row.append(&status_label);
    let header_spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    header_spacer.set_hexpand(true);
    header_row.append(&header_spacer);
    let copy_all = gtk::Button::with_label("Copy info");
    copy_all.add_css_class("flat");
    let info_text = Rc::new(RefCell::new(message_info_text(message, Some(chat))));
    let copied_info = info_text.clone();
    copy_all.connect_clicked(move |_| {
        crate::platform::clipboard::copy(&copied_info.borrow());
    });
    header_row.append(&copy_all);
    content.append(&header_row);
    if !message.deleted_for_everyone && !message.edit_history.is_empty() {
        let history = adw::ActionRow::builder()
            .title("Edit history")
            .activatable(true)
            .build();
        history.set_widget_name("messageInfoEditHistory");
        history.add_prefix(&gtk::Image::from_icon_name("document-open-recent-symbolic"));
        history.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let target = message.clone();
        let manager = manager.clone();
        let account = message_actions::account_identity(&state);
        let details = dialog.downgrade();
        history.connect_activated(move |row| {
            if message_actions::account_identity(&manager.current_state()) != account {
                return;
            }
            let parent = row.root().and_downcast::<gtk::Window>();
            if let Some(details) = details.upgrade() {
                details.close();
            }
            message_actions::present_history(parent.as_ref(), &target, &manager);
        });
        let group = adw::PreferencesGroup::new();
        group.add(&history);
        content.append(&group);
    }
    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

    // Status section
    let status_section = info_section("Status");
    info_value_row(
        &status_section,
        "Time",
        &message_info_date_time(message.created_at_secs),
    );
    if let Some(expires) = message.expires_at_secs {
        info_value_row(&status_section, "Deletes", &message_info_date_time(expires));
    }
    info_value_row(&status_section, "Type", message_info_kind(message));
    content.append(&status_section);

    // People
    let people_section = info_section("People");
    if message.is_outgoing {
        if message.recipient_deliveries.is_empty() {
            if matches!(chat.kind, ChatKind::Direct) {
                let info = direct_recipient_info(chat);
                info_recipient_row(
                    &people_section,
                    &info,
                    &format!("{} · No receipt", delivery_label(&message.delivery)),
                    Some(&message.delivery),
                    &state.preferences,
                    manager,
                    &dialog,
                );
            } else {
                info_value_row(&people_section, "Recipients", "No receipts");
            }
        } else {
            for recipient in &message.recipient_deliveries {
                let info = recipient_info(recipient, chat);
                info_recipient_row(
                    &people_section,
                    &info,
                    &format!(
                        "{} · {}",
                        delivery_label(&recipient.delivery),
                        message_info_date_time(recipient.updated_at_secs)
                    ),
                    Some(&recipient.delivery),
                    &state.preferences,
                    manager,
                    &dialog,
                );
            }
        }
    } else {
        let info = message_author_info(message, chat);
        info_recipient_row(
            &people_section,
            &info,
            &format!(
                "{} · {}",
                delivery_label(&message.delivery),
                message_info_date_time(message.created_at_secs)
            ),
            Some(&message.delivery),
            &state.preferences,
            manager,
            &dialog,
        );
    }
    content.append(&people_section);

    // Transport
    let trace = &message.delivery_trace;
    let channels: Vec<String> = trace
        .transport_channels
        .iter()
        .map(|c| pretty_transport_channel(c))
        .collect();
    let queued_device_npubs: Vec<String> = trace
        .queued_protocol_targets
        .iter()
        .map(|id| short_npub(id))
        .collect();
    let has_transport = !channels.is_empty()
        || !queued_device_npubs.is_empty()
        || trace
            .last_transport_error
            .as_deref()
            .map(|s| !s.is_empty())
            .unwrap_or(false);
    if has_transport {
        let transport_section = info_section("Transport");
        if !channels.is_empty() {
            info_multivalue_row(
                &transport_section,
                if message.is_outgoing {
                    "Sent over"
                } else {
                    "Received over"
                },
                &channels,
                false,
            );
        }
        if !trace.pending_relay_event_ids.is_empty() {
            let shortened: Vec<String> = trace
                .pending_relay_event_ids
                .iter()
                .map(|id| short_message_identifier(id))
                .collect();
            info_multivalue_row(
                &transport_section,
                "Pending message servers",
                &shortened,
                true,
            );
        }
        if !queued_device_npubs.is_empty() {
            info_multivalue_row(
                &transport_section,
                "Queued devices",
                &queued_device_npubs,
                true,
            );
        }
        if let Some(error) = trace
            .last_transport_error
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            info_value_row(&transport_section, "Last error", error);
        }
        content.append(&transport_section);
    }

    // IDs
    let ids_section = info_section("IDs");
    info_copy_row(&ids_section, "Message", &message.id, true);
    if let Some(source_event_id) = message
        .source_event_id
        .as_deref()
        .filter(|id| !id.is_empty())
    {
        info_copy_row(&ids_section, "Received event", source_event_id, true);
    }
    for (idx, value) in trace.outer_event_ids.iter().enumerate() {
        info_copy_row(
            &ids_section,
            if idx == 0 { "Network events" } else { "" },
            value,
            true,
        );
    }
    content.append(&ids_section);

    // Attachments
    let attach_section = info_section("Attachments");
    let attach_rows = gtk::Box::new(gtk::Orientation::Vertical, 2);
    message_attachment_info::append_rows(&attach_rows, &message.attachments);
    attach_section.append(&attach_rows);
    attach_section.set_visible(!message.attachments.is_empty());
    content.append(&attach_section);

    // Reactions
    if !message.reactions.is_empty() || !message.reactors.is_empty() {
        let react_section = info_section("Reactions");
        for reaction in &message.reactions {
            info_value_row(&react_section, &reaction.emoji, &reaction.count.to_string());
        }
        for reactor in &message.reactors {
            let value = if reactor.emoji.is_empty() {
                "Removed".to_string()
            } else {
                reactor.emoji.clone()
            };
            let info = reactor_info(reactor, chat);
            info_recipient_row(
                &react_section,
                &info,
                &value,
                None,
                &state.preferences,
                manager,
                &dialog,
            );
        }
        content.append(&react_section);
    }

    // Inner rumor — synthesized from the snapshot so the same shape
    // shows up across platforms. The `id` field matches the rumor hash
    // for messages received as runtime rumors; pubkey is best-effort.
    let rumor_section = info_section("Inner rumor");
    let rumor_json = synthesize_message_rumor_json(message, chat, &state);
    let rumor_label = gtk::Label::new(Some(&rumor_json));
    rumor_label.set_wrap(true);
    rumor_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    rumor_label.set_xalign(0.0);
    rumor_label.add_css_class("monospace");
    rumor_label.set_selectable(true);
    rumor_label.set_margin_start(12);
    rumor_label.set_margin_end(12);
    rumor_label.set_margin_bottom(8);
    rumor_section.append(&rumor_label);
    let rumor_copy = gtk::Button::with_label("Copy rumor JSON");
    rumor_copy.add_css_class("flat");
    rumor_copy.set_halign(gtk::Align::Start);
    rumor_copy.set_margin_start(12);
    rumor_copy.set_margin_bottom(12);
    let rumor_for_copy = rumor_json.clone();
    rumor_copy.connect_clicked(move |_| {
        crate::platform::clipboard::copy(&rumor_for_copy);
    });
    rumor_section.append(&rumor_copy);
    content.append(&rumor_section);

    scroll.set_child(Some(&content));
    dialog.set_child(Some(&scroll));
    crate::widgets::dialogs::present(&dialog, parent);
    message_attachment_info::watch_updates(
        &dialog,
        message,
        chat,
        manager,
        &attach_section,
        &attach_rows,
        info_text,
    );
}

fn info_section(title: &str) -> gtk::Box {
    let section = gtk::Box::new(gtk::Orientation::Vertical, 4);
    section.add_css_class("card");
    section.set_margin_top(2);
    section.set_margin_bottom(2);
    let title_label = gtk::Label::new(Some(title));
    title_label.add_css_class("heading");
    title_label.set_xalign(0.0);
    title_label.set_margin_top(10);
    title_label.set_margin_bottom(2);
    title_label.set_margin_start(12);
    title_label.set_margin_end(12);
    section.append(&title_label);
    section
}

fn info_value_row(parent: &gtk::Box, label: &str, value: &str) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.set_margin_top(2);
    row.set_margin_start(12);
    row.set_margin_end(12);
    let label_widget = gtk::Label::new(Some(label));
    label_widget.add_css_class("dim-label");
    label_widget.set_xalign(0.0);
    label_widget.set_width_chars(14);
    row.append(&label_widget);
    let value_widget = gtk::Label::new(Some(value));
    value_widget.set_xalign(0.0);
    value_widget.set_wrap(true);
    value_widget.set_selectable(true);
    value_widget.set_hexpand(true);
    row.append(&value_widget);
    parent.append(&row);
}

fn info_multivalue_row(parent: &gtk::Box, label: &str, values: &[String], monospace: bool) {
    let column = gtk::Box::new(gtk::Orientation::Vertical, 2);
    column.set_margin_top(2);
    column.set_margin_start(12);
    column.set_margin_end(12);
    let label_widget = gtk::Label::new(Some(label));
    label_widget.add_css_class("dim-label");
    label_widget.set_xalign(0.0);
    column.append(&label_widget);
    for value in values {
        let value_widget = gtk::Label::new(Some(value));
        value_widget.set_xalign(0.0);
        value_widget.set_wrap(true);
        value_widget.set_selectable(true);
        if monospace {
            value_widget.add_css_class("monospace");
        }
        column.append(&value_widget);
    }
    parent.append(&column);
}

fn info_copy_row(parent: &gtk::Box, label: &str, value: &str, monospace: bool) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.set_margin_top(2);
    row.set_margin_start(12);
    row.set_margin_end(12);
    let label_widget = gtk::Label::new(Some(label));
    label_widget.add_css_class("dim-label");
    label_widget.set_xalign(0.0);
    label_widget.set_width_chars(14);
    row.append(&label_widget);
    let display = short_message_identifier(value);
    let value_widget = gtk::Label::new(Some(&display));
    value_widget.set_xalign(0.0);
    value_widget.set_wrap(true);
    value_widget.set_selectable(true);
    value_widget.set_hexpand(true);
    if monospace {
        value_widget.add_css_class("monospace");
    }
    row.append(&value_widget);
    let copy = gtk::Button::from_icon_name("edit-copy-symbolic");
    copy.add_css_class("flat");
    let value_owned = value.to_string();
    copy.connect_clicked(move |_| {
        crate::platform::clipboard::copy(&value_owned);
    });
    row.append(&copy);
    parent.append(&row);
}

fn info_recipient_row(
    parent: &gtk::Box,
    info: &ParticipantInfo,
    subtitle: &str,
    delivery: Option<&DeliveryState>,
    preferences: &PreferencesSnapshot,
    manager: &Rc<AppManager>,
    dialog: &adw::Dialog,
) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.set_margin_top(4);
    row.set_margin_bottom(4);
    row.set_margin_start(12);
    row.set_margin_end(12);
    if let Some(owner_pubkey_hex) = info
        .owner_pubkey_hex
        .as_ref()
        .filter(|owner| !owner.is_empty() && !info.is_me)
    {
        let click = gtk::GestureClick::new();
        click.set_button(1);
        let manager_for_click = manager.clone();
        let dialog_for_click = dialog.clone();
        let peer_input = owner_pubkey_hex.clone();
        click.connect_released(move |_, _, _, _| {
            dialog_for_click.close();
            manager_for_click.dispatch(AppAction::CreateChat {
                peer_input: peer_input.clone(),
            });
        });
        row.add_controller(click);
        row.show_pointer_cursor();
    }

    let avatar = adw::Avatar::new(32, Some(&info.name), true);
    if let Some(url) = info.picture_url.as_deref() {
        if url.starts_with("http://") || url.starts_with("https://") {
            image_cache::fetch_proxied_into_avatar(&avatar, url, preferences, 64);
        }
    }
    row.append(&crate::widgets::social_badge::user_avatar(
        &avatar,
        manager
            .contact_social_connection(info.owner_pubkey_hex.as_deref().unwrap_or_default())
            .as_ref(),
        info.owner_pubkey_hex.as_deref().unwrap_or_default(),
        manager,
    ));

    let column = gtk::Box::new(gtk::Orientation::Vertical, 1);
    column.set_hexpand(true);
    let title_widget = gtk::Label::new(None);
    title_widget.set_markup(&crate::widgets::person_name::markup(
        &info.name,
        info.owner_pubkey_hex.as_deref().unwrap_or(""),
        crate::widgets::person_name::explicit_for(
            info.owner_pubkey_hex.as_deref().unwrap_or(""),
            &manager.current_state(),
        ),
    ));
    title_widget.set_xalign(0.0);
    title_widget.add_css_class("body");
    title_widget.set_ellipsize(gtk::pango::EllipsizeMode::End);
    column.append(&title_widget);
    let subtitle_widget = gtk::Label::new(Some(subtitle));
    subtitle_widget.add_css_class("caption");
    subtitle_widget.add_css_class("dim-label");
    subtitle_widget.set_xalign(0.0);
    column.append(&subtitle_widget);
    row.append(&column);
    if let Some(delivery) = delivery {
        let glyph = gtk::Label::new(Some(delivery_glyph(delivery)));
        row.append(&glyph);
    }
    parent.append(&row);
}

pub(crate) fn mark_visible_seen(chat: &CurrentChatSnapshot, manager: &Rc<AppManager>) {
    if !manager.can_mark_active_chat_seen() {
        return;
    }
    let unseen: Vec<String> = chat
        .messages
        .iter()
        .filter(|m| {
            !m.is_outgoing
                && matches!(m.kind, ChatMessageKind::User)
                && !matches!(m.delivery, DeliveryState::Seen)
        })
        .map(|m| m.id.clone())
        .collect();
    if unseen.is_empty() {
        return;
    }
    manager.dispatch(AppAction::MarkMessagesSeen {
        chat_id: chat.chat_id.clone(),
        message_ids: unseen,
    });
}

fn render_message(
    message: &ChatMessageSnapshot,
    chat: &CurrentChatSnapshot,
    cluster_start: bool,
    cluster_end: bool,
    show_footer: bool,
    now: u64,
    prefs: &PreferencesSnapshot,
    manager: &Rc<AppManager>,
) -> gtk::Widget {
    if matches!(message.kind, ChatMessageKind::System) {
        let label = gtk::Label::new(Some(&message.body));
        label.add_css_class("dim-label");
        label.add_css_class("caption");
        label.set_halign(gtk::Align::Center);
        label.set_wrap(true);
        label.set_selectable(true);
        label.set_margin_top(8);
        label.set_margin_bottom(8);
        if let Some(owner) = &message.system_notice_owner_pubkey_hex {
            label.set_selectable(false);
            let button = gtk::Button::new();
            button.show_pointer_cursor();
            button.add_css_class("flat");
            button.set_halign(gtk::Align::Center);
            button.set_tooltip_text(Some("Open profile"));
            button.set_child(Some(&label));
            let manager = manager.clone();
            let owner = owner.clone();
            let label = message
                .body
                .strip_suffix(" was added to the group")
                .or_else(|| message.body.strip_suffix(" joined via invite link"))
                .unwrap_or("Profile")
                .to_string();
            button.connect_clicked(move |button| {
                let parent = button
                    .root()
                    .and_then(|root| root.downcast::<gtk::Window>().ok());
                let info = chat_info_for_owner(&owner, &label, None, &manager.current_state());
                present_chat_info(parent.as_ref(), info, manager.clone());
            });
            return button.upcast();
        }
        return label.upcast();
    }

    let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    row.set_hexpand(true);
    row.set_margin_top(if cluster_start { 6 } else { 1 });
    row.set_margin_bottom(if cluster_end { 6 } else { 1 });

    let column = gtk::Box::new(gtk::Orientation::Vertical, 2);
    column.set_hexpand(false);

    if matches!(chat.kind, ChatKind::Group) && !message.is_outgoing && cluster_start {
        let author = gtk::Label::new(None);
        let owner = message.author_owner_pubkey_hex.as_deref().unwrap_or("");
        author.set_markup(&crate::widgets::person_name::markup(
            &message.author,
            owner,
            crate::widgets::person_name::explicit_for(owner, &manager.current_state()),
        ));
        author.add_css_class("chat-author");
        author.set_halign(gtk::Align::Start);
        column.append(&author);
    }

    let bubble = gtk::Box::new(gtk::Orientation::Vertical, 2);
    bubble.add_css_class(if message.is_outgoing {
        "bubble-out"
    } else {
        "bubble-in"
    });
    if !cluster_start {
        bubble.add_css_class("cluster-continued");
    }
    if !cluster_end {
        bubble.add_css_class("cluster-continuing");
    }
    bubble.set_halign(if message.is_outgoing {
        gtk::Align::End
    } else {
        gtk::Align::Start
    });

    let image_attachments: Vec<MessageAttachmentSnapshot> = message
        .attachments
        .iter()
        .filter(|a| a.is_image)
        .cloned()
        .collect();
    let other_attachments: Vec<&MessageAttachmentSnapshot> = message
        .attachments
        .iter()
        .filter(|a| !a.is_image && !audio_message::is_audio(a))
        .collect();

    if !message.deleted_for_everyone && !image_attachments.is_empty() {
        bubble.append(&image_album(&image_attachments, prefs, manager));
    }

    if message.deleted_for_everyone {
        let deleted = gtk::Label::new(Some("Message deleted"));
        deleted.add_css_class("dim-label");
        bubble.append(&deleted);
    } else if !message.body.is_empty() {
        append_truncatable_body(&bubble, &message.body, manager);
    }

    for attachment in message
        .attachments
        .iter()
        .filter(|a| !message.deleted_for_everyone && !a.is_image && audio_message::is_audio(a))
    {
        bubble.append(&audio_message::widget(&message.id, attachment));
    }

    if let Some(transfer) = message
        .direct_transfer
        .as_ref()
        .filter(|_| !message.deleted_for_everyone)
    {
        bubble.append(&direct_files::card(&chat.chat_id, transfer, manager));
    }

    if !message.deleted_for_everyone && !other_attachments.is_empty() {
        bubble.append(&attachment_summary_widget(&other_attachments, manager));
    }

    if show_footer || !message.edit_history.is_empty() {
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        footer.add_css_class("bubble-meta");
        let time = gtk::Label::new(Some(&relative_time(message.created_at_secs, now)));
        footer.append(&time);
        if !message.deleted_for_everyone && !message.edit_history.is_empty() {
            footer.append(&message_actions::history_button(message, manager));
        }
        if message.is_outgoing {
            let glyph = gtk::Label::new(Some(delivery_glyph(&message.delivery)));
            footer.append(&glyph);
        }
        footer.set_halign(gtk::Align::End);
        footer.set_margin_top(2);
        bubble.append(&footer);
    }

    column.append(&bubble);

    if !message.deleted_for_everyone && !message.reactions.is_empty() {
        column.append(&reactions_row(message, &message.reactions, manager));
    }

    let spacer = message_actions::install_hover_actions(&row, &bubble, message, chat, manager);
    if message.is_outgoing {
        row.append(&spacer);
        row.append(&column);
    } else {
        row.append(&column);
        row.append(&spacer);
    }

    row.upcast()
}

// Cap tall message bodies behind a Show more/less toggle. The
// char-and-newline heuristic plus a hard `lines` cap means a single
// pathological glyph stream still gets ellipsized — Pango won't render
// past the lines limit even if the chars-per-line is unusual.
fn append_truncatable_body(bubble: &gtk::Box, body_text: &str, manager: &Rc<AppManager>) {
    const COLLAPSED_LINES: i32 = 14;
    const LONG_CHAR_THRESHOLD: usize = 600;
    const LONG_NEWLINE_THRESHOLD: usize = 14;

    let linkified = mention_text::linked(body_text, &manager.current_state());
    let body = gtk::Label::new(None);
    body.set_markup(&linkified.markup);
    mention_text::install_actions(&body, manager);
    install_link_actions(&body, linkified.urls);
    body.set_wrap(true);
    body.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    body.set_xalign(0.0);
    body.set_max_width_chars(40);
    body.set_selectable(true);
    body.add_css_class("message-selectable-body");
    if let Some(count) = jumbomoji_count(body_text) {
        body.add_css_class(&format!("bubble-jumbomoji-{count}"));
    }

    let long = body_text.chars().count() > LONG_CHAR_THRESHOLD
        || body_text.matches('\n').count() >= LONG_NEWLINE_THRESHOLD;
    if !long {
        bubble.append(&body);
        return;
    }

    body.set_ellipsize(gtk::pango::EllipsizeMode::End);
    body.set_lines(COLLAPSED_LINES);
    bubble.append(&body);

    let toggle = gtk::Button::with_label("Show more");
    toggle.add_css_class("flat");
    // Intentionally NOT `.link`: Adwaita's `.link` style colours the
    // button with `@accent_color`, which in our palette is the brand
    // purple. Text/icons in chat content are never purple — the
    // toggle stays as a plain flat button and inherits the bubble's
    // muted foreground via the `.bubble-toggle` rule in main.rs.
    toggle.add_css_class("bubble-toggle");
    toggle.set_halign(gtk::Align::Start);

    let expanded = Rc::new(std::cell::Cell::new(false));
    let label_for_click = body.clone();
    let expanded_for_click = Rc::clone(&expanded);
    toggle.connect_clicked(move |btn| {
        let next = !expanded_for_click.get();
        expanded_for_click.set(next);
        if next {
            label_for_click.set_lines(-1);
            label_for_click.set_ellipsize(gtk::pango::EllipsizeMode::None);
            btn.set_label("Show less");
        } else {
            label_for_click.set_ellipsize(gtk::pango::EllipsizeMode::End);
            label_for_click.set_lines(COLLAPSED_LINES);
            btn.set_label("Show more");
        }
    });
    bubble.append(&toggle);
}

fn jumbomoji_count(text: &str) -> Option<usize> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut count = 0usize;
    let mut cluster_open = false;
    let mut last_was_joiner = false;
    for ch in trimmed.chars() {
        let code = ch as u32;
        if ch.is_whitespace() {
            cluster_open = false;
            last_was_joiner = false;
        } else if is_emoji_continuation(code) {
            if !cluster_open {
                return None;
            }
            last_was_joiner = code == 0x200D;
        } else if is_emoji_base(code) {
            if !cluster_open || !last_was_joiner {
                count += 1;
                if count > 5 {
                    return None;
                }
            }
            cluster_open = true;
            last_was_joiner = false;
        } else {
            return None;
        }
    }

    (count > 0).then_some(count)
}

fn is_emoji_continuation(code: u32) -> bool {
    code == 0x200D || code == 0xFE0F || (0x1F3FB..=0x1F3FF).contains(&code)
}

fn is_emoji_base(code: u32) -> bool {
    (0x1F000..=0x1FAFF).contains(&code) || (0x2600..=0x27BF).contains(&code)
}

fn build_message_popover(
    message: &ChatMessageSnapshot,
    removed_group: bool,
    manager: &Rc<AppManager>,
) -> gtk::Popover {
    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    popover.set_position(gtk::PositionType::Top);

    let column = gtk::Box::new(gtk::Orientation::Vertical, 4);
    column.set_margin_top(6);
    column.set_margin_bottom(6);
    column.set_margin_start(6);
    column.set_margin_end(6);

    let reactions_row = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    reactions_row.set_visible(!message.deleted_for_everyone && !removed_group);
    for emoji in reaction_picker_emojis() {
        let btn = gtk::Button::with_label(&emoji);
        btn.add_css_class("flat");
        btn.add_css_class("circular");
        let manager = manager.clone();
        let chat_id = message.chat_id.clone();
        let message_id = message.id.clone();
        let emoji_owned = emoji.to_string();
        let popover_for_close = popover.downgrade();
        btn.connect_clicked(move |_| {
            if !can_change_chat(&manager, &chat_id) {
                return;
            }
            remember_reaction_emoji(&emoji_owned);
            manager.dispatch(AppAction::ToggleReaction {
                chat_id: chat_id.clone(),
                message_id: message_id.clone(),
                emoji: emoji_owned.clone(),
            });
            if let Some(popover) = popover_for_close.upgrade() {
                popover.popdown();
            }
        });
        reactions_row.append(&btn);
    }
    let more = gtk::Button::from_icon_name("list-add-symbolic");
    more.add_css_class("flat");
    more.add_css_class("circular");
    more.set_tooltip_text(Some("More emoji"));
    let chooser_slot = crate::widgets::dialogs::EphemeralPopoverSlot::new(&more);
    {
        let message = message.clone();
        let manager = manager.clone();
        let owner_popover = popover.downgrade();
        more.connect_clicked(move |more| {
            let chooser =
                build_reaction_emoji_popover(&message, &manager, Some(owner_popover.clone()));
            chooser_slot.present(more, &chooser, None);
        });
    }
    reactions_row.append(&more);
    column.append(&reactions_row);

    let forward = gtk::Button::with_label("Forward");
    forward.add_css_class("flat");
    forward.set_halign(gtk::Align::Fill);
    let forward_message = message.clone();
    let manager_for_forward = manager.clone();
    let popover_for_forward = popover.downgrade();
    forward.connect_clicked(move |btn| {
        let parent = btn.root().and_then(|r| r.downcast::<gtk::Window>().ok());
        present_forward_dialog(
            parent.as_ref(),
            &forwardable_message_text(&forward_message),
            &manager_for_forward,
        );
        if let Some(popover) = popover_for_forward.upgrade() {
            popover.popdown();
        }
    });
    column.append(&forward);
    forward.set_visible(!message.deleted_for_everyone);

    let copy = gtk::Button::with_label("Copy text");
    copy.add_css_class("flat");
    copy.set_halign(gtk::Align::Fill);
    let body = iris_chat_core::display_message_mentions(message.body.clone());
    let popover_for_copy = popover.downgrade();
    copy.connect_clicked(move |_| {
        crate::platform::clipboard::copy(&body);
        if let Some(popover) = popover_for_copy.upgrade() {
            popover.popdown();
        }
    });
    column.append(&copy);
    copy.set_visible(!message.deleted_for_everyone);

    let info_btn = gtk::Button::with_label("Info");
    info_btn.add_css_class("flat");
    info_btn.set_halign(gtk::Align::Fill);
    let popover_for_info = popover.downgrade();
    let info_message = message.clone();
    let manager_for_info = manager.clone();
    let info_account = message_actions::account_identity(&manager.current_state());
    info_btn.connect_clicked(move |btn| {
        if info_account.is_none()
            || message_actions::account_identity(&manager_for_info.current_state()) != info_account
        {
            if let Some(popover) = popover_for_info.upgrade() {
                popover.popdown();
            }
            return;
        }
        let parent = btn.root().and_then(|r| r.downcast::<gtk::Window>().ok());
        present_message_info(parent.as_ref(), &info_message, &manager_for_info);
        if let Some(popover) = popover_for_info.upgrade() {
            popover.popdown();
        }
    });
    column.append(&info_btn);

    message_actions::append_actions(&column, &popover, message, removed_group, manager);

    let delete = gtk::Button::with_label("Delete for me");
    delete.add_css_class("flat");
    delete.add_css_class("error");
    delete.set_halign(gtk::Align::Fill);
    let manager_for_delete = manager.clone();
    let chat_id = message.chat_id.clone();
    let message_id = message.id.clone();
    let popover_for_delete = popover.downgrade();
    delete.connect_clicked(move |_| {
        manager_for_delete.dispatch(AppAction::DeleteLocalMessage {
            chat_id: chat_id.clone(),
            message_id: message_id.clone(),
        });
        if let Some(popover) = popover_for_delete.upgrade() {
            popover.popdown();
        }
    });
    column.append(&delete);

    popover.set_child(Some(&column));
    popover
}

fn build_reaction_emoji_popover(
    message: &ChatMessageSnapshot,
    manager: &Rc<AppManager>,
    owner_popover: Option<glib::WeakRef<gtk::Popover>>,
) -> gtk::Popover {
    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    popover.set_position(gtk::PositionType::Top);

    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_min_content_width(280);
    scrolled.set_min_content_height(320);
    scrolled.set_max_content_height(420);
    scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);

    let column = gtk::Box::new(gtk::Orientation::Vertical, 8);
    column.set_margin_top(8);
    column.set_margin_bottom(8);
    column.set_margin_start(8);
    column.set_margin_end(8);

    let mut shown = Vec::new();
    let message_emojis = message_reaction_emojis(message);
    if !message_emojis.is_empty() {
        append_reaction_emoji_section(
            &column,
            "This message",
            &message_emojis,
            message,
            manager,
            &popover,
            owner_popover.as_ref(),
        );
        shown.extend(message_emojis);
    }

    let recent: Vec<String> = recent_reaction_emojis()
        .into_iter()
        .filter(|emoji| !shown.contains(emoji))
        .collect();
    if !recent.is_empty() {
        append_reaction_emoji_section(
            &column,
            "Recent",
            &recent,
            message,
            manager,
            &popover,
            owner_popover.as_ref(),
        );
        shown.extend(recent);
    }

    for (name, emojis) in REACTION_EMOJI_CATEGORIES {
        let choices = emojis
            .iter()
            .map(|emoji| (*emoji).to_string())
            .collect::<Vec<_>>();
        append_reaction_emoji_section(
            &column,
            name,
            &choices,
            message,
            manager,
            &popover,
            owner_popover.as_ref(),
        );
    }

    scrolled.set_child(Some(&column));
    popover.set_child(Some(&scrolled));
    popover
}

fn append_reaction_emoji_section(
    column: &gtk::Box,
    title: &str,
    emojis: &[String],
    message: &ChatMessageSnapshot,
    manager: &Rc<AppManager>,
    picker_popover: &gtk::Popover,
    owner_popover: Option<&glib::WeakRef<gtk::Popover>>,
) {
    let header = gtk::Label::new(Some(title));
    header.add_css_class("caption");
    header.add_css_class("dim-label");
    header.set_xalign(0.0);
    column.append(&header);

    let flow = gtk::FlowBox::new();
    flow.set_selection_mode(gtk::SelectionMode::None);
    flow.set_max_children_per_line(7);
    flow.set_min_children_per_line(4);
    flow.set_row_spacing(2);
    flow.set_column_spacing(2);

    for emoji in emojis {
        let btn = gtk::Button::with_label(emoji);
        btn.add_css_class("flat");
        btn.add_css_class("circular");
        let manager = manager.clone();
        let chat_id = message.chat_id.clone();
        let message_id = message.id.clone();
        let emoji = emoji.clone();
        let picker_for_close = picker_popover.downgrade();
        let owner_for_close = owner_popover.cloned();
        btn.connect_clicked(move |_| {
            if !can_change_chat(&manager, &chat_id) {
                return;
            }
            remember_reaction_emoji(&emoji);
            manager.dispatch(AppAction::ToggleReaction {
                chat_id: chat_id.clone(),
                message_id: message_id.clone(),
                emoji: emoji.clone(),
            });
            if let Some(picker) = picker_for_close.upgrade() {
                picker.popdown();
            }
            if let Some(owner) = owner_for_close.as_ref().and_then(|owner| owner.upgrade()) {
                owner.popdown();
            }
        });
        flow.insert(&btn, -1);
    }

    column.append(&flow);
}

fn reactions_row(
    message: &ChatMessageSnapshot,
    reactions: &[MessageReactionSnapshot],
    manager: &Rc<AppManager>,
) -> gtk::Widget {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    row.set_widget_name("messageReactions");
    row.set_margin_start(6);
    row.set_margin_end(6);
    row.set_halign(if message.is_outgoing {
        gtk::Align::Start
    } else {
        gtk::Align::End
    });
    for reaction in reactions {
        let chip = gtk::Button::new();
        chip.add_css_class("reaction-chip");
        chip.set_valign(gtk::Align::Center);
        chip.show_pointer_cursor();
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        content.set_baseline_position(gtk::BaselinePosition::Center);
        let emoji = gtk::Label::new(Some(&reaction.emoji));
        emoji.add_css_class("reaction-emoji");
        emoji.set_valign(gtk::Align::Baseline);
        content.append(&emoji);
        if reaction.count > 1 {
            let count = gtk::Label::new(Some(&reaction.count.to_string()));
            count.add_css_class("reaction-count");
            count.set_valign(gtk::Align::Baseline);
            content.append(&count);
        }
        chip.set_child(Some(&content));
        let label = format!("{} {}", reaction.emoji, reaction.count);
        chip.set_tooltip_text(Some(&label));
        chip.update_property(&[gtk::accessible::Property::Label(&label)]);
        chip.set_sensitive(can_change_chat(manager, &message.chat_id));
        if reaction.reacted_by_me {
            chip.add_css_class("reaction-selected");
        }
        let manager = manager.clone();
        let chat_id = message.chat_id.clone();
        let message_id = message.id.clone();
        let emoji = reaction.emoji.clone();
        chip.connect_clicked(move |_| {
            if !can_change_chat(&manager, &chat_id) {
                return;
            }
            remember_reaction_emoji(&emoji);
            manager.dispatch(AppAction::ToggleReaction {
                chat_id: chat_id.clone(),
                message_id: message_id.clone(),
                emoji: emoji.clone(),
            });
        });
        row.append(&chip);
    }
    row.upcast()
}

const DEFAULT_REACTION_EMOJIS: [&str; 7] = ["❤️", "👍", "😂", "😮", "😢", "🙏", "🔥"];
const REACTION_EMOJI_CATEGORIES: &[(&str, &[&str])] = &[
    (
        "Smileys",
        &[
            "😀", "😃", "😄", "😁", "😆", "😅", "😂", "🤣", "😊", "🙂", "🙃", "😉", "😍", "🥰",
            "😘", "😎", "🤩", "🥳", "😏", "😌", "😴", "🤔", "😐", "🙄", "😬", "🥺", "😢", "😭",
            "😠", "🤬", "😱", "🤗",
        ],
    ),
    (
        "Hearts",
        &[
            "❤️",
            "🧡",
            "💛",
            "💚",
            "💙",
            "💜",
            "🖤",
            "🤍",
            "🤎",
            "💖",
            "💗",
            "💓",
            "💕",
            "💔",
            "❤️‍🔥",
            "❤️‍🩹",
        ],
    ),
    (
        "Hands",
        &[
            "👍", "👎", "👌", "✌️", "🤞", "🤟", "🤘", "🤙", "👈", "👉", "👆", "👇", "☝️", "✋",
            "🤚", "👋", "🤝", "🙏", "👏", "🙌", "💪", "🫶",
        ],
    ),
    (
        "Symbols",
        &[
            "✅", "❌", "⭕", "🚫", "⚠️", "💯", "🔥", "✨", "⭐", "🌈", "☀️", "🌙", "⚡", "💥",
            "🎉", "🎊", "🎁", "🏆", "💤", "💭",
        ],
    ),
];
const RECENT_REACTION_EMOJI_LIMIT: usize = 16;
static RECENT_REACTION_EMOJIS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

fn reaction_picker_emojis() -> Vec<String> {
    DEFAULT_REACTION_EMOJIS
        .iter()
        .map(|emoji| (*emoji).to_string())
        .collect()
}

fn message_reaction_emojis(message: &ChatMessageSnapshot) -> Vec<String> {
    unique_reaction_emojis(
        message
            .reactions
            .iter()
            .map(|reaction| reaction.emoji.clone()),
    )
}

fn unique_reaction_emojis(emojis: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut result = Vec::new();
    for emoji in emojis {
        let trimmed = emoji.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            result.push(trimmed.to_string());
        }
    }
    result
}

fn recent_reaction_emojis() -> Vec<String> {
    RECENT_REACTION_EMOJIS
        .get_or_init(|| Mutex::new(load_recent_reaction_emojis()))
        .lock()
        .map(|items| items.clone())
        .unwrap_or_default()
}

fn remember_reaction_emoji(emoji: &str) {
    let trimmed = emoji.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Ok(mut items) = RECENT_REACTION_EMOJIS
        .get_or_init(|| Mutex::new(load_recent_reaction_emojis()))
        .lock()
    {
        items.retain(|item| item != trimmed);
        items.insert(0, trimmed.to_string());
        items.truncate(RECENT_REACTION_EMOJI_LIMIT);
        save_recent_reaction_emojis(&items);
    }
}

fn load_recent_reaction_emojis() -> Vec<String> {
    let Some(path) = recent_reaction_emojis_path() else {
        return Vec::new();
    };
    let Ok(contents) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    unique_reaction_emojis(contents.lines().map(str::to_string))
        .into_iter()
        .take(RECENT_REACTION_EMOJI_LIMIT)
        .collect()
}

fn save_recent_reaction_emojis(emojis: &[String]) {
    let Some(path) = recent_reaction_emojis_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, emojis.join("\n"));
}

fn recent_reaction_emojis_path() -> Option<std::path::PathBuf> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config"))
        })?;
    Some(config_home.join("iris-chat").join("recent-reactions.txt"))
}

fn day_chip(label: &str) -> gtk::Widget {
    let chip = gtk::Label::new(Some(label));
    chip.add_css_class("chat-day");
    chip.set_halign(gtk::Align::Center);
    chip.set_margin_top(12);
    chip.set_margin_bottom(6);
    chip.upcast()
}

fn day_label_secs(secs: u64) -> String {
    let Ok(now) = glib::DateTime::now_local() else {
        return "—".into();
    };
    let Some(day) = grouping::local_day(secs) else {
        return "—".into();
    };
    if now
        .format("%Y-%m-%d")
        .is_ok_and(|date| date.as_str() == day)
    {
        return "Today".into();
    }
    if now
        .add_days(-1)
        .and_then(|date| date.format("%Y-%m-%d"))
        .is_ok_and(|date| date.as_str() == day)
    {
        return "Yesterday".into();
    }
    day
}

fn delivery_glyph(state: &DeliveryState) -> &'static str {
    use DeliveryState::*;
    match state {
        Queued | Pending | Sent => "✓",
        Received => "✓✓",
        Seen => "✓✓",
        Failed => "!",
    }
}

fn delivery_label(state: &DeliveryState) -> &'static str {
    use DeliveryState::*;
    match state {
        Queued => "Queued",
        Pending => "Pending",
        Sent => "Sent",
        Received => "Received",
        Seen => "Seen",
        Failed => "Failed",
    }
}

fn message_info_text(message: &ChatMessageSnapshot, chat: Option<&CurrentChatSnapshot>) -> String {
    let trace = &message.delivery_trace;
    let mut lines = vec![
        format!("Message {}", message.id),
        format!("Time {}", message_info_date_time(message.created_at_secs)),
        format!("Type {}", message_info_kind(message)),
        format!("Status {}", delivery_label(&message.delivery)),
    ];
    if let Some(expires) = message.expires_at_secs {
        lines.push(format!("Deletes {}", message_info_date_time(expires)));
    }
    let channels: Vec<String> = trace
        .transport_channels
        .iter()
        .map(|c| pretty_transport_channel(c))
        .collect();
    if !channels.is_empty() {
        lines.push(format!(
            "{} {}",
            if message.is_outgoing {
                "Sent over"
            } else {
                "Received over"
            },
            channels.join(", "),
        ));
    }
    if !message.recipient_deliveries.is_empty() {
        lines.push("Recipients".to_string());
        lines.extend(message.recipient_deliveries.iter().map(|recipient| {
            let name = chat
                .map(|c| recipient_info(recipient, c).name)
                .unwrap_or_else(|| fallback_person_name(&recipient.display_name));
            format!(
                "- {} {} {}",
                name,
                delivery_label(&recipient.delivery),
                message_info_date_time(recipient.updated_at_secs),
            )
        }));
    } else if !message.is_outgoing {
        let name = chat
            .map(|c| message_author_info(message, c).name)
            .unwrap_or_else(|| fallback_person_name(&message.author));
        lines.push(format!("From {name}"));
        lines.push(format!("You {}", delivery_label(&message.delivery)));
    }
    if !trace.outer_event_ids.is_empty() {
        lines.push(format!(
            "Network IDs {}",
            short_message_identifier_list(&trace.outer_event_ids)
        ));
    }
    if !trace.queued_protocol_targets.is_empty() {
        let npubs: Vec<String> = trace
            .queued_protocol_targets
            .iter()
            .map(|id| short_npub(id))
            .collect();
        lines.push(format!("Queued devices {}", npubs.join(", ")));
    }
    if let Some(error) = trace
        .last_transport_error
        .as_deref()
        .filter(|error| !error.is_empty())
    {
        lines.push(format!("Last send error {}", error));
    }
    if let Some(source_event_id) = message
        .source_event_id
        .as_deref()
        .filter(|id| !id.is_empty())
    {
        lines.push(format!(
            "Received as {}",
            short_message_identifier(source_event_id)
        ));
    }
    if !message.attachments.is_empty() {
        lines.push("Attachments".to_string());
        lines.extend(message_attachment_info::text_lines(&message.attachments));
    }
    if !message.reactions.is_empty() {
        lines.push("Reactions".to_string());
        lines.extend(
            message
                .reactions
                .iter()
                .map(|reaction| format!("- {} {}", reaction.emoji, reaction.count)),
        );
    }
    lines.join("\n")
}

fn synthesize_message_rumor_json(
    message: &ChatMessageSnapshot,
    chat: &CurrentChatSnapshot,
    state: &iris_chat_core::AppState,
) -> String {
    let pubkey = if message.is_outgoing {
        state
            .account
            .as_ref()
            .map(|account| account.public_key_hex.clone())
            .unwrap_or_default()
    } else if matches!(chat.kind, ChatKind::Direct) {
        chat.chat_id.clone()
    } else {
        String::new()
    };

    let mut tags: Vec<serde_json::Value> = Vec::new();
    if let Some(expires) = message.expires_at_secs {
        tags.push(serde_json::json!(["expiration", expires.to_string()]));
    }
    for attachment in &message.attachments {
        tags.push(serde_json::json!([
            "imeta",
            format!("url {}", attachment.htree_url)
        ]));
    }

    let mut content = message.body.clone();
    if !message.attachments.is_empty() {
        let urls: Vec<String> = message
            .attachments
            .iter()
            .map(|attachment| attachment.htree_url.clone())
            .collect();
        let joined = urls.join("\n");
        content = if content.is_empty() {
            joined
        } else {
            format!("{}\n{}", content, joined)
        };
    }

    let rumor = serde_json::json!({
        "id": message.id,
        "pubkey": pubkey,
        "created_at": message.created_at_secs,
        "kind": 14,
        "tags": tags,
        "content": content,
    });
    serde_json::to_string_pretty(&rumor).unwrap_or_else(|_| String::from("{}"))
}

fn message_info_kind(message: &ChatMessageSnapshot) -> &'static str {
    match message.kind {
        ChatMessageKind::System => "System",
        _ => {
            if message.is_outgoing {
                "Sent"
            } else {
                "Received"
            }
        }
    }
}

fn participant_info(
    owner_pubkey_hex: Option<&str>,
    display_name: &str,
    picture_url: Option<&str>,
    chat: &CurrentChatSnapshot,
) -> ParticipantInfo {
    let owner = owner_pubkey_hex
        .map(str::trim)
        .filter(|owner| !owner.is_empty());
    if let Some(participant) = owner.and_then(|owner| {
        chat.participants
            .iter()
            .find(|p| p.owner_pubkey_hex == owner)
    }) {
        return ParticipantInfo {
            owner_pubkey_hex: Some(participant.owner_pubkey_hex.clone()),
            name: fallback_person_name(&participant.display_name),
            picture_url: participant.picture_url.clone(),
            is_me: participant.is_local_owner,
        };
    }
    ParticipantInfo {
        owner_pubkey_hex: owner.map(ToString::to_string),
        name: fallback_person_name(display_name),
        picture_url: picture_url.map(ToString::to_string),
        is_me: false,
    }
}

fn recipient_info(
    recipient: &MessageRecipientDeliverySnapshot,
    chat: &CurrentChatSnapshot,
) -> ParticipantInfo {
    participant_info(
        Some(&recipient.owner_pubkey_hex),
        &recipient.display_name,
        recipient.picture_url.as_deref(),
        chat,
    )
}

fn reactor_info(reactor: &MessageReactor, chat: &CurrentChatSnapshot) -> ParticipantInfo {
    participant_info(
        Some(&reactor.author),
        &reactor.display_name,
        reactor.picture_url.as_deref(),
        chat,
    )
}

fn direct_recipient_info(chat: &CurrentChatSnapshot) -> ParticipantInfo {
    participant_info(
        Some(&chat.chat_id),
        &chat.display_name,
        chat.picture_url.as_deref(),
        chat,
    )
}

fn message_author_info(
    message: &ChatMessageSnapshot,
    chat: &CurrentChatSnapshot,
) -> ParticipantInfo {
    let owner = message
        .author_owner_pubkey_hex
        .as_deref()
        .filter(|owner| !owner.is_empty())
        .or_else(|| {
            (!message.is_outgoing && matches!(chat.kind, ChatKind::Direct))
                .then_some(chat.chat_id.as_str())
        });
    participant_info(
        owner,
        &message.author,
        message.author_picture_url.as_deref(),
        chat,
    )
}

fn fallback_person_name(display_name: &str) -> String {
    let trimmed = display_name.trim();
    if trimmed.is_empty() {
        "Iris user".to_string()
    } else {
        trimmed.to_string()
    }
}

fn short_npub(pubkey_input: &str) -> String {
    let npub = peer_input_to_npub(pubkey_input.to_string());
    let value = if npub.is_empty() {
        pubkey_input
    } else {
        npub.as_str()
    };
    short_message_identifier(value)
}

fn pretty_transport_channel(channel: &str) -> String {
    if let Some(rest) = channel.strip_prefix("message server: ") {
        return rest.to_string();
    }
    if channel == "message servers" {
        return "Message server".to_string();
    }
    channel.to_string()
}

fn message_info_date_time(secs: u64) -> String {
    let glib_dt = match gtk::glib::DateTime::from_unix_local(secs as i64) {
        Ok(v) => v,
        Err(_) => return relative_time(secs, unix_now()),
    };
    glib_dt
        .format("%b %-d, %Y · %H:%M")
        .map(|s| s.to_string())
        .unwrap_or_else(|_| relative_time(secs, unix_now()))
}

fn short_message_identifier_list(values: &[String]) -> String {
    values
        .iter()
        .map(|value| short_message_identifier(value))
        .collect::<Vec<_>>()
        .join(", ")
}

fn short_message_identifier(value: &str) -> String {
    let char_count = value.chars().count();
    if char_count <= 16 {
        return value.to_string();
    }
    let start: String = value.chars().take(8).collect();
    let end: String = value.chars().skip(char_count - 8).collect();
    format!("{}...{}", start, end)
}

fn attachment_summary(attachments: &[&MessageAttachmentSnapshot]) -> String {
    if attachments.len() == 1 {
        let a = attachments[0];
        if a.is_video {
            return format!("🎞 {}", a.filename);
        }
        if a.is_audio {
            return format!("🔊 {}", a.filename);
        }
        return format!("📎 {}", a.filename);
    }
    format!("📎 {} attachments", attachments.len())
}

fn attachment_summary_widget(
    attachments: &[&MessageAttachmentSnapshot],
    manager: &Rc<AppManager>,
) -> gtk::Widget {
    let label = gtk::Label::new(Some(&attachment_summary(attachments)));
    label.add_css_class("bubble-meta");
    label.set_xalign(0.0);

    let text = attachments
        .iter()
        .map(|attachment| forwardable_attachment_text(attachment))
        .filter(|url| !url.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        return label.upcast();
    }

    let popover_slot = crate::widgets::dialogs::EphemeralPopoverSlot::new(&label);

    let text_for_click = text.clone();
    let manager_for_click = manager.clone();
    let slot_for_click = popover_slot.clone();
    let gesture = gtk::GestureClick::new();
    gesture.set_button(3);
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    gesture.connect_pressed(move |gesture, _, x, y| {
        let Some(widget) = gesture.widget() else {
            return;
        };
        gesture.set_state(gtk::EventSequenceState::Claimed);
        let popover = build_attachment_text_popover(text_for_click.clone(), &manager_for_click);
        popover.set_widget_name("chatAttachmentMenu");
        slot_for_click.present(&widget, &popover, Some((x, y)));
    });
    label.add_controller(gesture);

    let manager_for_long = manager.clone();
    let long_press = gtk::GestureLongPress::new();
    long_press.set_touch_only(true);
    long_press.set_propagation_phase(gtk::PropagationPhase::Capture);
    long_press.connect_pressed(move |gesture, x, y| {
        let Some(widget) = gesture.widget() else {
            return;
        };
        gesture.set_state(gtk::EventSequenceState::Claimed);
        let popover = build_attachment_text_popover(text.clone(), &manager_for_long);
        popover.set_widget_name("chatAttachmentMenu");
        popover_slot.present(&widget, &popover, Some((x, y)));
    });
    label.add_controller(long_press);

    label.upcast()
}

fn forwardable_message_text(message: &ChatMessageSnapshot) -> String {
    let mut pieces = Vec::new();
    let body = reply_stripped_body(&message.body).trim().to_string();
    if !body.is_empty() {
        pieces.push(body);
    }
    pieces.extend(
        message
            .attachments
            .iter()
            .map(forwardable_attachment_text)
            .filter(|url| !url.is_empty()),
    );
    pieces.join("\n")
}

fn forwardable_attachment_text(attachment: &MessageAttachmentSnapshot) -> String {
    attachment.htree_url.trim().to_string()
}

fn reply_stripped_body(body: &str) -> &str {
    let Some(rest) = body.strip_prefix("↩ ") else {
        return body;
    };
    let Some(separator) = rest.find("\n\n") else {
        return body;
    };
    let header = &rest[..separator];
    if header.contains(':') {
        &rest[(separator + 2)..]
    } else {
        body
    }
}

fn present_forward_dialog(parent: Option<&gtk::Window>, text: &str, manager: &Rc<AppManager>) {
    let text = iris_chat_core::format_forwarded_message(text.to_string());
    if text.is_empty() {
        return;
    }

    let state = manager.current_state();
    let chats = iris_chat_core::share_target_chats(state.account, state.chat_list);
    let dialog = adw::Dialog::builder()
        .title("Forward")
        .content_width(360)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);

    if chats.is_empty() {
        let empty = gtk::Label::new(Some("Start a chat first"));
        empty.add_css_class("dim-label");
        empty.set_vexpand(true);
        content.append(&empty);
        dialog.set_child(Some(&content));
        crate::widgets::dialogs::present(&dialog, parent);
        return;
    }

    let selected = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let send = gtk::Button::with_label("Send");
    send.add_css_class("suggested-action");
    send.set_sensitive(false);

    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_min_content_height(280);
    scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    let list = gtk::Box::new(gtk::Orientation::Vertical, 2);

    for chat in chats {
        let row = gtk::CheckButton::with_label(&chat.display_name);
        row.set_halign(gtk::Align::Fill);
        row.set_margin_top(4);
        row.set_margin_bottom(4);
        row.set_margin_start(4);
        row.set_margin_end(4);
        let chat_id = chat.chat_id.clone();
        let selected_for_toggle = selected.clone();
        let send_for_toggle = send.clone();
        row.connect_toggled(move |check| {
            let mut selected = selected_for_toggle.borrow_mut();
            if check.is_active() {
                if !selected.iter().any(|id| id == &chat_id) {
                    selected.push(chat_id.clone());
                }
            } else {
                selected.retain(|id| id != &chat_id);
            }
            send_for_toggle.set_sensitive(!selected.is_empty());
        });
        list.append(&row);
    }
    scrolled.set_child(Some(&list));
    content.append(&scrolled);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    actions.append(&cancel);
    actions.append(&send);
    content.append(&actions);

    let dialog_for_cancel = dialog.clone();
    cancel.connect_clicked(move |_| {
        dialog_for_cancel.close();
    });

    let dialog_for_send = dialog.clone();
    let selected_for_send = selected.clone();
    let manager_for_send = manager.clone();
    send.connect_clicked(move |_| {
        let targets = selected_for_send.borrow().clone();
        if targets.is_empty() {
            return;
        }
        for chat_id in &targets {
            manager_for_send.dispatch(AppAction::SendMessage {
                chat_id: chat_id.clone(),
                text: text.clone(),
            });
        }
        if let Some(first) = targets.first() {
            manager_for_send.dispatch(AppAction::OpenChat {
                chat_id: first.clone(),
            });
        }
        dialog_for_send.close();
    });

    dialog.set_child(Some(&content));
    crate::widgets::dialogs::present(&dialog, parent);
}

fn image_album(
    attachments: &[MessageAttachmentSnapshot],
    prefs: &PreferencesSnapshot,
    manager: &Rc<AppManager>,
) -> gtk::Widget {
    const ALBUM_WIDTH: i32 = 232;
    const GAP: i32 = 2;
    let container = gtk::Box::new(gtk::Orientation::Vertical, GAP);

    fn cell(
        attachment: &MessageAttachmentSnapshot,
        prefs: &PreferencesSnapshot,
        manager: &Rc<AppManager>,
        album: &[MessageAttachmentSnapshot],
        index: usize,
        width: i32,
        height: i32,
    ) -> gtk::Widget {
        let widget = image_bubble_sized(attachment, prefs, manager, album, index, width, height);
        let overflow = (index == 3 && album.len() > 4).then(|| album.len() - 4);
        if let Some(extra) = overflow {
            let overlay = gtk::Overlay::new();
            overlay.set_child(Some(&widget));
            let shade = gtk::Box::new(gtk::Orientation::Vertical, 0);
            shade.set_hexpand(false);
            shade.set_vexpand(false);
            shade.set_halign(gtk::Align::Fill);
            shade.set_valign(gtk::Align::Fill);
            shade.add_css_class("iris-album-overflow");
            let label = gtk::Label::new(Some(&format!("+{extra}")));
            label.add_css_class("iris-album-overflow-label");
            label.set_halign(gtk::Align::Center);
            label.set_valign(gtk::Align::Center);
            shade.append(&label);
            shade.set_can_target(false);
            overlay.add_overlay(&shade);
            overlay.upcast()
        } else {
            widget
        }
    }

    match attachments.len() {
        0 => {}
        1 => container.append(&cell(
            &attachments[0],
            prefs,
            manager,
            attachments,
            0,
            220,
            220,
        )),
        2 => {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, GAP);
            let cell_w = (ALBUM_WIDTH - GAP) / 2;
            row.append(&cell(
                &attachments[0],
                prefs,
                manager,
                attachments,
                0,
                cell_w,
                150,
            ));
            row.append(&cell(
                &attachments[1],
                prefs,
                manager,
                attachments,
                1,
                cell_w,
                150,
            ));
            container.append(&row);
        }
        3 => {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, GAP);
            let left_w = (ALBUM_WIDTH as f32 * 0.58) as i32 - GAP / 2;
            let right_w = (ALBUM_WIDTH as f32 * 0.42) as i32 - GAP / 2;
            let tall = (ALBUM_WIDTH as f32 * 0.86) as i32;
            let small = (tall - GAP) / 2;
            row.append(&cell(
                &attachments[0],
                prefs,
                manager,
                attachments,
                0,
                left_w,
                tall,
            ));
            let stack = gtk::Box::new(gtk::Orientation::Vertical, GAP);
            stack.append(&cell(
                &attachments[1],
                prefs,
                manager,
                attachments,
                1,
                right_w,
                small,
            ));
            stack.append(&cell(
                &attachments[2],
                prefs,
                manager,
                attachments,
                2,
                right_w,
                small,
            ));
            row.append(&stack);
            container.append(&row);
        }
        _ => {
            let cell_size = (ALBUM_WIDTH - GAP) / 2;
            let row1 = gtk::Box::new(gtk::Orientation::Horizontal, GAP);
            row1.append(&cell(
                &attachments[0],
                prefs,
                manager,
                attachments,
                0,
                cell_size,
                cell_size,
            ));
            row1.append(&cell(
                &attachments[1],
                prefs,
                manager,
                attachments,
                1,
                cell_size,
                cell_size,
            ));
            let row2 = gtk::Box::new(gtk::Orientation::Horizontal, GAP);
            row2.append(&cell(
                &attachments[2],
                prefs,
                manager,
                attachments,
                2,
                cell_size,
                cell_size,
            ));
            row2.append(&cell(
                &attachments[3],
                prefs,
                manager,
                attachments,
                3,
                cell_size,
                cell_size,
            ));
            container.append(&row1);
            container.append(&row2);
        }
    }
    container.upcast()
}

fn image_bubble_sized(
    attachment: &MessageAttachmentSnapshot,
    prefs: &PreferencesSnapshot,
    manager: &Rc<AppManager>,
    album: &[MessageAttachmentSnapshot],
    index: usize,
    width: i32,
    height: i32,
) -> gtk::Widget {
    let picture = gtk::Picture::new();
    picture.set_can_shrink(true);
    picture.set_size_request(width, height);
    picture.set_content_fit(gtk::ContentFit::Cover);
    picture.add_css_class("card");
    picture.set_cursor_from_name(Some("pointer"));

    let urls = image_load_urls(
        attachment.htree_url.clone(),
        prefs.clone(),
        Some(((width * 2).max(220)) as u32),
        Some(((height * 2).max(220)) as u32),
        false,
    );
    image_cache::fetch_into_picture(&picture, &attachment.htree_url, &urls, prefs);

    let attachment_text = forwardable_attachment_text(attachment);
    let popover_slot = crate::widgets::dialogs::EphemeralPopoverSlot::new(&picture);

    let text_for_click = attachment_text.clone();
    let manager_for_click = manager.clone();
    let slot_for_click = popover_slot.clone();
    let right_click = gtk::GestureClick::new();
    right_click.set_button(3);
    right_click.set_propagation_phase(gtk::PropagationPhase::Capture);
    right_click.connect_pressed(move |gesture, _, x, y| {
        let Some(widget) = gesture.widget() else {
            return;
        };
        gesture.set_state(gtk::EventSequenceState::Claimed);
        let popover = build_attachment_text_popover(text_for_click.clone(), &manager_for_click);
        popover.set_widget_name("chatAttachmentMenu");
        slot_for_click.present(&widget, &popover, Some((x, y)));
    });
    picture.add_controller(right_click);

    let manager_for_long = manager.clone();
    let long_press = gtk::GestureLongPress::new();
    long_press.set_touch_only(true);
    long_press.set_propagation_phase(gtk::PropagationPhase::Capture);
    long_press.connect_pressed(move |gesture, x, y| {
        let Some(widget) = gesture.widget() else {
            return;
        };
        gesture.set_state(gtk::EventSequenceState::Claimed);
        let popover = build_attachment_text_popover(attachment_text.clone(), &manager_for_long);
        popover.set_widget_name("chatAttachmentMenu");
        popover_slot.present(&widget, &popover, Some((x, y)));
    });
    picture.add_controller(long_press);

    let album_for_click = album.to_vec();
    let prefs_for_click = prefs.clone();
    let left_click = gtk::GestureClick::new();
    left_click.set_button(1);
    left_click.connect_released(move |gesture, _, _, _| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        if let Some(window) = gesture
            .widget()
            .and_then(|w| w.root())
            .and_then(|r| r.downcast::<gtk::Window>().ok())
        {
            present_image_viewer(&window, &album_for_click, index, &prefs_for_click);
        }
    });
    picture.add_controller(left_click);

    picture.upcast()
}

fn present_image_viewer(
    parent: &gtk::Window,
    album: &[MessageAttachmentSnapshot],
    initial_index: usize,
    prefs: &PreferencesSnapshot,
) {
    if album.is_empty() {
        return;
    }
    let dialog = gtk::Window::new();
    dialog.set_transient_for(Some(parent));
    dialog.set_modal(true);
    dialog.set_decorated(false);
    dialog.set_default_size(900, 700);
    dialog.add_css_class("iris-image-viewer");

    let overlay = gtk::Overlay::new();
    let stage = gtk::Box::new(gtk::Orientation::Vertical, 0);
    stage.set_hexpand(true);
    stage.set_vexpand(true);
    stage.add_css_class("iris-image-viewer-stage");

    let picture = gtk::Picture::new();
    picture.set_can_shrink(true);
    picture.set_content_fit(gtk::ContentFit::Contain);
    picture.set_hexpand(true);
    picture.set_vexpand(true);
    stage.append(&picture);
    image_clipboard::install(&picture);
    overlay.set_child(Some(&stage));

    let close_btn = gtk::Button::from_icon_name("window-close-symbolic");
    close_btn.add_css_class("circular");
    close_btn.add_css_class("osd");
    close_btn.set_halign(gtk::Align::End);
    close_btn.set_valign(gtk::Align::Start);
    close_btn.set_margin_top(10);
    close_btn.set_margin_end(10);
    let dialog_for_close = dialog.downgrade();
    close_btn.connect_clicked(move |_| {
        if let Some(dialog) = dialog_for_close.upgrade() {
            dialog.close();
        }
    });
    overlay.add_overlay(&close_btn);

    let current_index = Rc::new(RefCell::new(initial_index.min(album.len() - 1)));
    let album_for_state = album.to_vec();
    let prefs_for_state = prefs.clone();
    let picture_for_state = picture.clone();

    let load_current = Rc::new(move |idx: usize| {
        if let Some(attachment) = album_for_state.get(idx) {
            let urls = image_load_urls(
                attachment.htree_url.clone(),
                prefs_for_state.clone(),
                None,
                None,
                false,
            );
            picture_for_state.set_paintable(None::<&gtk::gdk::Paintable>);
            image_cache::fetch_into_picture(
                &picture_for_state,
                &attachment.htree_url,
                &urls,
                &prefs_for_state,
            );
        }
        if idx > 0 {
            if let Some(neighbor) = album_for_state.get(idx - 1) {
                let urls = image_load_urls(
                    neighbor.htree_url.clone(),
                    prefs_for_state.clone(),
                    None,
                    None,
                    false,
                );
                image_cache::prefetch(&neighbor.htree_url, &urls, &prefs_for_state);
            }
        }
        if let Some(neighbor) = album_for_state.get(idx + 1) {
            let urls = image_load_urls(
                neighbor.htree_url.clone(),
                prefs_for_state.clone(),
                None,
                None,
                false,
            );
            image_cache::prefetch(&neighbor.htree_url, &urls, &prefs_for_state);
        }
    });

    load_current(*current_index.borrow());

    let prev_btn = gtk::Button::from_icon_name("go-previous-symbolic");
    let next_btn = gtk::Button::from_icon_name("go-next-symbolic");
    for btn in [&prev_btn, &next_btn] {
        btn.add_css_class("circular");
        btn.add_css_class("osd");
        btn.set_valign(gtk::Align::Center);
    }
    prev_btn.set_halign(gtk::Align::Start);
    prev_btn.set_margin_start(12);
    next_btn.set_halign(gtk::Align::End);
    next_btn.set_margin_end(12);

    let update_nav = {
        let prev_btn = prev_btn.clone();
        let next_btn = next_btn.clone();
        let album_len = album.len();
        Rc::new(move |idx: usize| {
            prev_btn.set_sensitive(idx > 0);
            next_btn.set_sensitive(idx + 1 < album_len);
            let multi = album_len > 1;
            prev_btn.set_visible(multi);
            next_btn.set_visible(multi);
        })
    };
    update_nav(*current_index.borrow());

    {
        let current_index = current_index.clone();
        let load_current = load_current.clone();
        let update_nav = update_nav.clone();
        prev_btn.connect_clicked(move |_| {
            let mut idx = current_index.borrow_mut();
            if *idx > 0 {
                *idx -= 1;
                load_current(*idx);
                update_nav(*idx);
            }
        });
    }
    {
        let current_index = current_index.clone();
        let load_current = load_current.clone();
        let update_nav = update_nav.clone();
        let album_len = album.len();
        next_btn.connect_clicked(move |_| {
            let mut idx = current_index.borrow_mut();
            if *idx + 1 < album_len {
                *idx += 1;
                load_current(*idx);
                update_nav(*idx);
            }
        });
    }
    overlay.add_overlay(&prev_btn);
    overlay.add_overlay(&next_btn);

    let dialog_for_keys = dialog.downgrade();
    let key_controller = gtk::EventControllerKey::new();
    let current_index_for_keys = current_index.clone();
    let load_current_for_keys = load_current.clone();
    let update_nav_for_keys = update_nav.clone();
    let album_len_for_keys = album.len();
    key_controller.connect_key_pressed(move |_, keyval, _, _| match keyval {
        gtk::gdk::Key::Escape => {
            if let Some(dialog) = dialog_for_keys.upgrade() {
                dialog.close();
            }
            glib::Propagation::Stop
        }
        gtk::gdk::Key::Left => {
            let mut idx = current_index_for_keys.borrow_mut();
            if *idx > 0 {
                *idx -= 1;
                load_current_for_keys(*idx);
                update_nav_for_keys(*idx);
            }
            glib::Propagation::Stop
        }
        gtk::gdk::Key::Right => {
            let mut idx = current_index_for_keys.borrow_mut();
            if *idx + 1 < album_len_for_keys {
                *idx += 1;
                load_current_for_keys(*idx);
                update_nav_for_keys(*idx);
            }
            glib::Propagation::Stop
        }
        _ => glib::Propagation::Proceed,
    });
    dialog.add_controller(key_controller);

    let dialog_for_backdrop = dialog.downgrade();
    let backdrop_click = gtk::GestureClick::new();
    backdrop_click.set_button(1);
    backdrop_click.connect_released(move |_, _, _, _| {
        if let Some(dialog) = dialog_for_backdrop.upgrade() {
            dialog.close();
        }
    });
    stage.add_controller(backdrop_click);

    dialog.set_child(Some(&overlay));
    dialog.present();
}

fn build_attachment_text_popover(text: String, manager: &Rc<AppManager>) -> gtk::Popover {
    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    popover.set_position(gtk::PositionType::Top);

    let column = gtk::Box::new(gtk::Orientation::Vertical, 4);
    column.set_margin_top(6);
    column.set_margin_bottom(6);
    column.set_margin_start(6);
    column.set_margin_end(6);

    let forward = gtk::Button::with_label("Forward");
    forward.add_css_class("flat");
    forward.set_halign(gtk::Align::Fill);
    let manager_for_forward = manager.clone();
    let text_for_forward = text.clone();
    let popover_for_forward = popover.downgrade();
    forward.connect_clicked(move |btn| {
        let parent = btn.root().and_then(|r| r.downcast::<gtk::Window>().ok());
        present_forward_dialog(parent.as_ref(), &text_for_forward, &manager_for_forward);
        if let Some(popover) = popover_for_forward.upgrade() {
            popover.popdown();
        }
    });
    column.append(&forward);

    let copy = gtk::Button::with_label("Copy link");
    copy.add_css_class("flat");
    copy.set_halign(gtk::Align::Fill);
    let text_for_copy = text;
    let popover_for_copy = popover.downgrade();
    copy.connect_clicked(move |_| {
        crate::platform::clipboard::copy(&text_for_copy);
        if let Some(popover) = popover_for_copy.upgrade() {
            popover.popdown();
        }
    });
    column.append(&copy);

    popover.set_child(Some(&column));
    popover
}
