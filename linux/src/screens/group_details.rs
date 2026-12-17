use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use adw::prelude::*;
use iris_chat_core::{
    is_valid_peer_input, normalize_peer_input, AppAction, AppState, ChatKind, ChatThreadSnapshot,
    GroupDetailsSnapshot, GroupMemberSnapshot,
};

use crate::app_manager::AppManager;
use crate::widgets::image_cache;

#[derive(PartialEq)]
struct CandidateKey {
    chat_id: String,
    display_name: String,
    nickname: Option<String>,
    profile_name: Option<String>,
    subtitle: Option<String>,
    social_connection: Option<iris_chat_core::SocialConnectionSnapshot>,
}

#[derive(PartialEq)]
struct GroupDetailsRenderKey {
    account_pubkey: Option<String>,
    details: Option<GroupDetailsSnapshot>,
    updating_group: bool,
    uploading_attachment: bool,
    creating_invite: bool,
    is_pinned: bool,
    ttl_seconds: Option<u64>,
    is_removed_group: bool,
    image_proxy_enabled: bool,
    image_proxy_url: String,
    image_proxy_key_hex: String,
    image_proxy_salt_hex: String,
    image_proxy_fallback_enabled: bool,
    candidates: Vec<CandidateKey>,
}

struct EntryDraft {
    text: String,
    focused: bool,
    selection: Option<(i32, i32)>,
}

pub(crate) struct GroupDetailsView {
    pub root: gtk::ScrolledWindow,
    pub group_id: String,
    inner: gtk::Box,
    rendered: Option<GroupDetailsRenderKey>,
    name_row: Option<adw::EntryRow>,
    about_row: Option<adw::EntryRow>,
    add_entry: Option<adw::EntryRow>,
    saved_name: String,
    saved_about: String,
}

impl GroupDetailsView {
    pub fn new(group_id: &str) -> Self {
        let root = gtk::ScrolledWindow::new();
        root.set_hscrollbar_policy(gtk::PolicyType::Never);
        root.set_vexpand(true);

        let inner = gtk::Box::new(gtk::Orientation::Vertical, 16);
        inner.set_margin_top(20);
        inner.set_margin_bottom(20);
        inner.set_margin_start(16);
        inner.set_margin_end(16);
        root.set_child(Some(&inner));

        Self {
            root,
            group_id: group_id.to_owned(),
            inner,
            rendered: None,
            name_row: None,
            about_row: None,
            add_entry: None,
            saved_name: String::new(),
            saved_about: String::new(),
        }
    }

    pub fn update(&mut self, state: &AppState, manager: &Rc<AppManager>) {
        let key = render_key(&self.group_id, state);
        if self.rendered.as_ref() == Some(&key) {
            return;
        }

        let prev_name = self.name_row.as_ref().map(capture_entry_draft);
        let prev_about = self.about_row.as_ref().map(capture_entry_draft);
        let prev_add = self.add_entry.as_ref().map(capture_entry_draft);

        while let Some(child) = self.inner.first_child() {
            self.inner.remove(&child);
        }
        self.name_row = None;
        self.about_row = None;
        self.add_entry = None;

        let Some(details) = state
            .group_details
            .as_ref()
            .filter(|d| d.group_id == self.group_id)
        else {
            let label = gtk::Label::new(Some("Loading group…"));
            label.add_css_class("dim-label");
            label.set_vexpand(true);
            label.set_valign(gtk::Align::Center);
            self.inner.append(&label);
            self.saved_name.clear();
            self.saved_about.clear();
            self.rendered = Some(key);
            return;
        };

        let next_name = details.name.clone();
        let next_about = details.about.clone().unwrap_or_default();

        self.inner.append(&super::chat_details_actions(
            manager,
            &format!("group:{}", self.group_id),
            &details.name,
            || {},
        ));
        let (settings_widget, name_row, about_row) =
            settings_card(&self.group_id, details, state, manager);
        self.inner.append(&settings_widget);
        if details.can_manage {
            if let Some(draft) = prev_name.as_ref() {
                if next_name == self.saved_name && (draft.text != self.saved_name || draft.focused)
                {
                    restore_entry_draft(&name_row, draft);
                }
            }
            if let Some(draft) = prev_about.as_ref() {
                if next_about == self.saved_about
                    && (draft.text != self.saved_about || draft.focused)
                {
                    restore_entry_draft(&about_row, draft);
                }
            }
        }
        self.inner
            .append(&members_card(&self.group_id, details, state, manager));
        if details.can_manage {
            self.inner
                .append(&invite_links_card(&self.group_id, details, state, manager));
            let (add_widget, add_entry) =
                add_members_card(&self.group_id, details, state, manager);
            self.inner.append(&add_widget);
            if let Some(draft) = prev_add.as_ref() {
                if !draft.text.is_empty() || draft.focused {
                    restore_entry_draft(&add_entry, draft);
                }
            }
            self.add_entry = Some(add_entry);
        }
        self.inner.append(&delete_chat_card(&self.group_id, manager));

        self.name_row = Some(name_row);
        self.about_row = Some(about_row);
        self.saved_name = next_name;
        self.saved_about = next_about;
        self.rendered = Some(key);
    }
}

fn capture_entry_draft(entry: &adw::EntryRow) -> EntryDraft {
    let focused = entry
        .root()
        .and_then(|root| root.focus())
        .is_some_and(|focus| &focus == entry.upcast_ref::<gtk::Widget>() || focus.is_ancestor(entry));
    EntryDraft {
        text: entry.text().to_string(),
        focused,
        selection: entry.selection_bounds(),
    }
}

fn restore_entry_draft(entry: &adw::EntryRow, draft: &EntryDraft) {
    if entry.text().as_str() != draft.text {
        entry.set_text(&draft.text);
    }
    if draft.focused {
        entry.grab_focus();
        if let Some((start, end)) = draft.selection {
            entry.select_region(start, end);
        }
    }
}

fn render_key(group_id: &str, state: &AppState) -> GroupDetailsRenderKey {
    let details = state
        .group_details
        .as_ref()
        .filter(|d| d.group_id == group_id)
        .cloned();
    let local_owner_hex = state
        .account
        .as_ref()
        .map(|a| a.public_key_hex.clone())
        .unwrap_or_default();
    let existing_member_hexes: HashSet<&str> = details
        .as_ref()
        .map(|d| {
            d.members
                .iter()
                .map(|m| m.owner_pubkey_hex.as_str())
                .collect()
        })
        .unwrap_or_default();
    let candidates = state
        .chat_list
        .iter()
        .filter(|chat| matches!(chat.kind, ChatKind::Direct))
        .filter(|chat| chat.chat_id != local_owner_hex)
        .filter(|chat| !existing_member_hexes.contains(chat.chat_id.as_str()))
        .map(|chat| CandidateKey {
            chat_id: chat.chat_id.clone(),
            display_name: chat.display_name.clone(),
            nickname: chat.nickname.clone(),
            profile_name: chat.profile_name.clone(),
            subtitle: chat.subtitle.clone(),
            social_connection: chat.social_connection.clone(),
        })
        .collect();
    let chat_id = format!("group:{group_id}");
    let current_group_chat = state
        .current_chat
        .as_ref()
        .filter(|chat| chat.chat_id == chat_id);
    let is_removed_group = current_group_chat.is_some_and(|chat| {
        matches!(chat.kind, ChatKind::Group)
            && !chat
                .participants
                .iter()
                .any(|participant| participant.is_local_owner)
    });
    GroupDetailsRenderKey {
        account_pubkey: state.account.as_ref().map(|a| a.public_key_hex.clone()),
        details,
        updating_group: state.busy.updating_group,
        uploading_attachment: state.busy.uploading_attachment,
        creating_invite: state.busy.creating_invite,
        is_pinned: state.preferences.pinned_chat_ids.contains(&chat_id),
        ttl_seconds: current_group_chat.and_then(|chat| chat.message_ttl_seconds),
        is_removed_group,
        image_proxy_enabled: state.preferences.image_proxy_enabled,
        image_proxy_url: state.preferences.image_proxy_url.clone(),
        image_proxy_key_hex: state.preferences.image_proxy_key_hex.clone(),
        image_proxy_salt_hex: state.preferences.image_proxy_salt_hex.clone(),
        image_proxy_fallback_enabled: state.preferences.image_proxy_fallback_enabled,
        candidates,
    }
}

pub fn render(group_id: &str, state: &AppState, manager: &Rc<AppManager>) -> gtk::Widget {
    let mut view = GroupDetailsView::new(group_id);
    view.update(state, manager);
    view.root.upcast()
}

fn delete_chat_card(group_id: &str, manager: &Rc<AppManager>) -> gtk::Widget {
    let group = adw::PreferencesGroup::builder()
        .title("Delete chat")
        .description("Removes this group from your chat list and forgets local messages.")
        .build();

    let row = adw::ActionRow::builder()
        .title("Delete chat")
        .activatable(true)
        .build();
    let icon = gtk::Image::from_icon_name("user-trash-symbolic");
    row.add_prefix(&icon);
    row.add_css_class("destructive-action");

    let manager_for_click = manager.clone();
    let chat_id = format!("group:{}", group_id);
    row.connect_activated(move |_| {
        manager_for_click.dispatch(AppAction::DeleteChat {
            chat_id: chat_id.clone(),
        });
    });
    group.add(&row);

    group.upcast()
}

fn settings_card(
    group_id: &str,
    details: &GroupDetailsSnapshot,
    state: &AppState,
    manager: &Rc<AppManager>,
) -> (gtk::Widget, adw::EntryRow, adw::EntryRow) {
    let group = adw::PreferencesGroup::builder()
        .title("Group settings")
        .description(format!(
            "Created by {}. Revision {}.",
            details.created_by_display_name, details.revision
        ))
        .build();

    let avatar_row = adw::ActionRow::new();
    avatar_row.set_activatable(false);
    avatar_row.set_use_markup(false);
    let avatar = adw::Avatar::new(48, Some(&details.name), true);
    if let Some(url) = details.picture_url.as_ref() {
        image_cache::fetch_proxied_into_avatar(&avatar, url, &state.preferences, 96);
    }
    avatar_row.add_prefix(&avatar);
    avatar_row.set_title(&details.name);

    if details.can_manage {
        let change = gtk::Button::with_label("Change photo");
        change.add_css_class("flat");
        change.set_valign(gtk::Align::Center);
        change.set_sensitive(!state.busy.uploading_attachment);
        let manager_for_change = manager.clone();
        let group_id_owned = group_id.to_string();
        change.connect_clicked(move |btn| {
            let parent = btn.root().and_then(|r| r.downcast::<gtk::Window>().ok());
            let dialog = gtk::FileDialog::builder()
                .title("Choose group photo")
                .build();
            let manager = manager_for_change.clone();
            let group_id = group_id_owned.clone();
            dialog.open(
                parent.as_ref(),
                gtk::gio::Cancellable::NONE,
                move |result| {
                    let Ok(file) = result else { return };
                    let Some(path) = file.path() else { return };
                    let filename = file
                        .basename()
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|| "image".to_string());
                    manager.dispatch(AppAction::UpdateGroupPicture {
                        group_id: group_id.clone(),
                        file_path: path.to_string_lossy().to_string(),
                        filename,
                    });
                },
            );
        });
        avatar_row.add_suffix(&change);
    }

    group.add(&avatar_row);

    let name_row = adw::EntryRow::builder().title("Name").build();
    name_row.set_widget_name("group-details-name");
    name_row.set_text(&details.name);

    if details.can_manage {
        let busy = state.busy.updating_group;
        let rename = gtk::Button::with_label(if busy { "Renaming…" } else { "Rename" });
        rename.add_css_class("suggested-action");
        rename.set_valign(gtk::Align::Center);
        rename.set_sensitive(!busy);

        let group_id_for_click = group_id.to_string();
        let manager_for_click = manager.clone();
        let row_for_click = name_row.downgrade();
        rename.connect_clicked(move |_| {
            if manager_for_click.current_state().busy.updating_group {
                return;
            }
            let Some(row_for_click) = row_for_click.upgrade() else {
                return;
            };
            let value = row_for_click.text().trim().to_string();
            if value.is_empty() {
                return;
            }
            manager_for_click.dispatch(AppAction::UpdateGroupName {
                group_id: group_id_for_click.clone(),
                name: value,
            });
        });
        name_row.add_suffix(&rename);

        let group_id_for_apply = group_id.to_string();
        let manager_for_apply = manager.clone();
        name_row.connect_entry_activated(move |row| {
            if manager_for_apply.current_state().busy.updating_group {
                return;
            }
            let value = row.text().trim().to_string();
            if value.is_empty() {
                return;
            }
            manager_for_apply.dispatch(AppAction::UpdateGroupName {
                group_id: group_id_for_apply.clone(),
                name: value,
            });
        });
    } else {
        name_row.set_editable(false);
    }
    group.add(&name_row);

    // About / description row. Admins can edit; everyone else sees the
    // current value read-only (or nothing if unset).
    let about_row = adw::EntryRow::builder().title("Description").build();
    about_row.set_widget_name("group-details-about");
    about_row.set_text(details.about.as_deref().unwrap_or(""));
    if details.can_manage {
        let busy = state.busy.updating_group;
        about_row.set_show_apply_button(true);
        about_row.set_sensitive(!busy);

        let group_id_for_apply = group_id.to_string();
        let manager_for_apply = manager.clone();
        about_row.connect_apply(move |row| {
            if manager_for_apply.current_state().busy.updating_group {
                return;
            }
            let value = row.text().trim().to_string();
            let about = if value.is_empty() { None } else { Some(value) };
            manager_for_apply.dispatch(AppAction::UpdateGroupAbout {
                group_id: group_id_for_apply.clone(),
                about,
            });
        });
    } else {
        about_row.set_editable(false);
    }
    if details.can_manage
        || details
            .about
            .as_deref()
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
    {
        group.add(&about_row);
    }

    let mute_row = adw::ActionRow::builder()
        .title("Mute notifications…")
        .activatable(true)
        .build();
    let mute_icon = gtk::Image::from_icon_name(if details.is_muted {
        "audio-volume-high-symbolic"
    } else {
        "audio-volume-muted-symbolic"
    });
    mute_row.add_prefix(&mute_icon);
    let manager_for_mute = manager.clone();
    let group_id_for_mute = group_id.to_string();
    let chat_id_for_mute = format!("group:{group_id}");
    let fallback_muted = details.is_muted;
    mute_row.connect_activated(move |row| {
        let parent = row
            .root()
            .and_then(|root| root.downcast::<gtk::Window>().ok());
        let muted = manager_for_mute
            .current_state()
            .group_details
            .as_ref()
            .filter(|d| d.group_id == group_id_for_mute)
            .map(|d| d.is_muted)
            .unwrap_or(fallback_muted);
        super::show_chat_mute_options(
            parent.as_ref(),
            &manager_for_mute,
            &chat_id_for_mute,
            muted,
        );
    });
    group.add(&mute_row);

    (group.upcast(), name_row, about_row)
}

fn members_card(
    group_id: &str,
    details: &GroupDetailsSnapshot,
    state: &AppState,
    manager: &Rc<AppManager>,
) -> gtk::Widget {
    let group = adw::PreferencesGroup::builder()
        .title("Members")
        .description(format!("{} people", details.members.len()))
        .build();

    for member in &details.members {
        group.add(&member_row(group_id, details, member, state, manager));
    }

    group.upcast()
}

fn member_row(
    group_id: &str,
    details: &GroupDetailsSnapshot,
    member: &GroupMemberSnapshot,
    state: &AppState,
    manager: &Rc<AppManager>,
) -> adw::ActionRow {
    let title = crate::widgets::person_name::markup(
        &member.display_name,
        &member.owner_pubkey_hex,
        crate::widgets::person_name::explicit_for(&member.owner_pubkey_hex, state),
    );
    let row = adw::ActionRow::builder().title(title).build();
    if !member.is_local_owner {
        row.set_activatable(true);
        let manager_for_open = manager.clone();
        let peer_input = member.owner_pubkey_hex.clone();
        row.connect_activated(move |_| {
            manager_for_open.dispatch(AppAction::CreateChat {
                peer_input: peer_input.clone(),
            });
        });
    }
    let avatar = adw::Avatar::new(36, Some(&member.display_name), true);
    if let Some(url) = member.picture_url.as_ref() {
        image_cache::fetch_proxied_into_avatar(&avatar, url, &state.preferences, 72);
    }
    row.add_prefix(&crate::widgets::social_badge::user_avatar(
        &avatar,
        member.social_connection.as_ref(),
        &member.owner_pubkey_hex,
        manager,
    ));

    if member.is_local_owner {
        let pill = gtk::Label::new(Some("You"));
        pill.add_css_class("caption");
        pill.set_valign(gtk::Align::Center);
        row.add_suffix(&pill);
    }
    if member.is_creator {
        let pill = gtk::Label::new(Some("Creator"));
        pill.add_css_class("caption");
        pill.add_css_class("accent");
        pill.set_valign(gtk::Align::Center);
        row.add_suffix(&pill);
    } else if member.is_admin {
        let pill = gtk::Label::new(Some("Admin"));
        pill.add_css_class("caption");
        pill.add_css_class("accent");
        pill.set_valign(gtk::Align::Center);
        row.add_suffix(&pill);
    }

    if details.can_manage && !member.is_local_owner {
        let toggle_admin = gtk::Button::with_label(if member.is_admin {
            "Demote"
        } else {
            "Make admin"
        });
        toggle_admin.add_css_class("flat");
        toggle_admin.set_valign(gtk::Align::Center);
        toggle_admin.set_sensitive(!state.busy.updating_group);
        let manager_for_admin = manager.clone();
        let group_id_owned = group_id.to_string();
        let owner_pubkey_hex = member.owner_pubkey_hex.clone();
        let make_admin = !member.is_admin;
        toggle_admin.connect_clicked(move |_| {
            manager_for_admin.dispatch(AppAction::SetGroupAdmin {
                group_id: group_id_owned.clone(),
                owner_pubkey_hex: owner_pubkey_hex.clone(),
                is_admin: make_admin,
            });
        });
        row.add_suffix(&toggle_admin);

        let remove = gtk::Button::from_icon_name("user-trash-symbolic");
        remove.add_css_class("flat");
        remove.set_valign(gtk::Align::Center);
        remove.set_tooltip_text(Some("Remove member"));
        remove.set_sensitive(!state.busy.updating_group);
        let manager_for_remove = manager.clone();
        let group_id_owned = group_id.to_string();
        let owner_pubkey_hex = member.owner_pubkey_hex.clone();
        remove.connect_clicked(move |_| {
            manager_for_remove.dispatch(AppAction::RemoveGroupMember {
                group_id: group_id_owned.clone(),
                owner_pubkey_hex: owner_pubkey_hex.clone(),
            });
        });
        row.add_suffix(&remove);
    }

    row
}

fn add_members_card(
    group_id: &str,
    details: &GroupDetailsSnapshot,
    state: &AppState,
    manager: &Rc<AppManager>,
) -> (gtk::Widget, adw::EntryRow) {
    let group = adw::PreferencesGroup::builder()
        .title("Add members")
        .description("Search or paste a user ID.")
        .build();

    let entry = adw::EntryRow::builder()
        .title("Search or paste user ID")
        .build();
    let busy = state.busy.updating_group;
    let add = gtk::Button::with_label(if busy { "Adding…" } else { "Add" });
    add.add_css_class("suggested-action");
    add.set_valign(gtk::Align::Center);
    add.set_sensitive(false);
    entry.add_suffix(&add);
    group.add(&entry);

    let local_owner_hex = state
        .account
        .as_ref()
        .map(|a| a.public_key_hex.clone())
        .unwrap_or_default();
    let existing_member_hexes: HashSet<String> = details
        .members
        .iter()
        .map(|m| m.owner_pubkey_hex.clone())
        .collect();
    let selected_owners: Rc<RefCell<HashSet<String>>> = Rc::new(RefCell::new(HashSet::new()));

    let update_add_button: Rc<dyn Fn()> = {
        let add = add.downgrade();
        let entry = entry.downgrade();
        let selected_owners = selected_owners.clone();
        let existing_member_hexes = existing_member_hexes.clone();
        let local_owner_hex = local_owner_hex.clone();
        Rc::new(move || {
            let (Some(add), Some(entry)) = (add.upgrade(), entry.upgrade()) else {
                return;
            };
            let pending_count = pending_add_member_inputs(
                &entry.text(),
                &selected_owners.borrow(),
                &existing_member_hexes,
                &local_owner_hex,
            )
            .len();
            add.set_label(&add_member_button_label(pending_count, busy));
            add.set_sensitive(!busy && pending_count > 0);
        })
    };

    {
        let manager_for_btn = manager.clone();
        let entry_for_btn = entry.downgrade();
        let selected_owners_for_btn = selected_owners.clone();
        let existing_member_hexes_for_btn = existing_member_hexes.clone();
        let local_owner_hex_for_btn = local_owner_hex.clone();
        let group_id_owned = group_id.to_string();
        let update_add_button_for_btn = update_add_button.clone();
        add.connect_clicked(move |_| {
            if manager_for_btn.current_state().busy.updating_group {
                return;
            }
            let Some(entry_for_btn) = entry_for_btn.upgrade() else {
                return;
            };
            let inputs = pending_add_member_inputs(
                &entry_for_btn.text(),
                &selected_owners_for_btn.borrow(),
                &existing_member_hexes_for_btn,
                &local_owner_hex_for_btn,
            );
            if inputs.is_empty() {
                return;
            }
            entry_for_btn.set_text("");
            selected_owners_for_btn.borrow_mut().clear();
            update_add_button_for_btn();
            manager_for_btn.dispatch(AppAction::AddGroupMembers {
                group_id: group_id_owned.clone(),
                member_inputs: inputs,
            });
        });
    }

    let candidates: Vec<ChatThreadSnapshot> = state
        .chat_list
        .iter()
        .filter(|chat| matches!(chat.kind, ChatKind::Direct))
        .filter(|chat| chat.chat_id != local_owner_hex)
        .filter(|chat| !existing_member_hexes.contains(&chat.chat_id))
        .cloned()
        .collect();

    if !candidates.is_empty() {
        let results_header = adw::ActionRow::builder()
            .title("Known users")
            .activatable(false)
            .build();
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.add_css_class("flat");
        close.add_css_class("circular");
        close.set_tooltip_text(Some("Close search results"));
        close.set_valign(gtk::Align::Center);
        results_header.add_suffix(&close);
        group.add(&results_header);

        let scroll = gtk::ScrolledWindow::builder()
            .max_content_height(360)
            .propagate_natural_height(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        scroll.set_widget_name("group-member-candidates");
        let list = gtk::ListBox::new();
        list.set_widget_name("group-member-candidate-list");
        list.set_selection_mode(gtk::SelectionMode::None);
        list.add_css_class("boxed-list");
        scroll.set_child(Some(&list));
        group.add(&scroll);

        let mut row_widgets: Vec<(ChatThreadSnapshot, adw::ActionRow)> =
            Vec::with_capacity(candidates.len());
        for chat in &candidates {
            let title = crate::widgets::person_name::markup(
                &chat.display_name,
                &chat.chat_id,
                crate::widgets::person_name::explicit(
                    chat.nickname.as_deref(),
                    chat.profile_name.as_deref(),
                ),
            );
            let row = adw::ActionRow::builder()
                .title(title)
                .activatable(!busy)
                .build();
            if let Some(sub) = chat.subtitle.as_ref().filter(|s| !s.is_empty()) {
                row.set_subtitle(&gtk::glib::markup_escape_text(sub));
            }
            let avatar = adw::Avatar::new(32, Some(&chat.display_name), true);
            row.add_prefix(&crate::widgets::social_badge::user_avatar(
                &avatar,
                chat.social_connection.as_ref(),
                &chat.chat_id,
                &manager,
            ));
            let check = gtk::CheckButton::new();
            check.set_valign(gtk::Align::Center);
            check.set_sensitive(!busy);
            row.add_suffix(&check);

            let selected_owners_for_check = selected_owners.clone();
            let update_add_button_for_check = update_add_button.clone();
            let chat_id_for_check = chat.chat_id.clone();
            check.connect_toggled(move |check| {
                if check.is_active() {
                    selected_owners_for_check
                        .borrow_mut()
                        .insert(chat_id_for_check.clone());
                } else {
                    selected_owners_for_check
                        .borrow_mut()
                        .remove(&chat_id_for_check);
                }
                update_add_button_for_check();
            });

            let check_for_row = check.clone();
            row.connect_activated(move |_| {
                check_for_row.set_active(!check_for_row.is_active());
            });
            list.append(&row);
            row_widgets.push((chat.clone(), row));
        }

        let row_widgets = Rc::new(row_widgets);
        let results_visible = Rc::new(RefCell::new(true));
        let update_results: Rc<dyn Fn()> = {
            let entry = entry.clone();
            let results_header = results_header.clone();
            let row_widgets = row_widgets.clone();
            let results_visible = results_visible.clone();
            let scroll = scroll.clone();
            Rc::new(move || {
                let visible = *results_visible.borrow();
                let query = entry.text().to_lowercase();
                let trimmed = query.trim();
                results_header.set_title(if trimmed.is_empty() {
                    "Known users"
                } else {
                    "Search results"
                });

                let mut shown = 0;
                for (chat, row) in row_widgets.iter() {
                    let matches = trimmed.is_empty()
                        || chat.display_name.to_lowercase().contains(trimmed)
                        || chat.chat_id.to_lowercase().contains(trimmed)
                        || chat
                            .subtitle
                            .as_ref()
                            .map(|s| s.to_lowercase().contains(trimmed))
                            .unwrap_or(false);
                    let show_row = visible && matches;
                    if show_row {
                        shown += 1;
                    }
                    row.set_visible(show_row);
                }
                results_header.set_visible(visible && shown > 0);
                scroll.set_visible(visible && shown > 0);
            })
        };

        {
            let results_visible = results_visible.clone();
            let update_results = update_results.clone();
            close.connect_clicked(move |_| {
                *results_visible.borrow_mut() = false;
                update_results();
            });
        }

        {
            let results_visible = results_visible.clone();
            let update_results = update_results.clone();
            let update_add_button = update_add_button.clone();
            entry.connect_changed(move |_| {
                *results_visible.borrow_mut() = true;
                update_results();
                update_add_button();
            });
        }

        update_results();
    } else {
        let update_add_button = update_add_button.clone();
        entry.connect_changed(move |entry| {
            let _ = entry;
            update_add_button();
        });
    }

    update_add_button();
    (group.upcast(), entry)
}

fn pending_add_member_inputs(
    raw_input: &str,
    selected_owners: &HashSet<String>,
    existing_member_hexes: &HashSet<String>,
    local_owner_hex: &str,
) -> Vec<String> {
    let mut inputs: HashSet<String> = selected_owners
        .iter()
        .filter(|owner| {
            !owner.eq_ignore_ascii_case(local_owner_hex) && !existing_member_hexes.contains(*owner)
        })
        .cloned()
        .collect();

    let normalized = normalize_peer_input(raw_input.to_string());
    if !normalized.is_empty()
        && is_valid_peer_input(normalized.clone())
        && !normalized.eq_ignore_ascii_case(local_owner_hex)
        && !existing_member_hexes.contains(&normalized)
    {
        inputs.insert(normalized);
    }

    let mut inputs: Vec<String> = inputs.into_iter().collect();
    inputs.sort();
    inputs
}

fn add_member_button_label(input_count: usize, busy: bool) -> String {
    if busy {
        "Adding…".to_string()
    } else if input_count > 1 {
        format!("Add {input_count}")
    } else {
        "Add".to_string()
    }
}

fn invite_links_card(
    group_id: &str,
    details: &GroupDetailsSnapshot,
    state: &AppState,
    manager: &Rc<AppManager>,
) -> gtk::Widget {
    let section = adw::PreferencesGroup::builder()
        .title("Invite links")
        .build();
    let uses = adw::ComboRow::builder()
        .title("Uses")
        .model(&gtk::StringList::new(&["No limit", "1", "10", "100"]))
        .build();
    let expiry = adw::ComboRow::builder()
        .title("Expires")
        .model(&gtk::StringList::new(&["In 30 days", "In 7 days", "Never"]))
        .build();
    section.add(&uses);
    section.add(&expiry);
    let create = gtk::Button::with_label(if state.busy.creating_invite {
        "Creating…"
    } else {
        "Create link"
    });
    create.add_css_class("suggested-action");
    create.set_widget_name("groupInviteCreateButton");
    create.set_sensitive(!state.busy.creating_invite);
    let manager_create = manager.clone();
    let id = group_id.to_owned();
    create.connect_clicked(move |_| {
        if manager_create.current_state().busy.creating_invite {
            return;
        }
        manager_create.dispatch(AppAction::CreateGroupInvite {
            group_id: id.clone(),
            max_uses: [None, Some(1), Some(10), Some(100)][uses.selected() as usize],
            expires_in_seconds: [Some(30 * 86400), Some(7 * 86400), None]
                [expiry.selected() as usize],
        });
    });
    section.add(&create);
    for invite in &details.invite_links {
        let row = adw::ExpanderRow::builder()
            .title(&invite.title)
            .use_markup(false)
            .build();
        let count = match invite.max_uses {
            Some(limit) => format!("{} of {limit} joined", invite.use_count),
            None => format!("{} joined", invite.use_count),
        };
        let date = invite
            .expires_at
            .and_then(|expiry| gtk::glib::DateTime::from_unix_local(expiry as i64).ok())
            .and_then(|date| date.format("%x").ok())
            .map(|date| format!(" · Expires {date}"))
            .unwrap_or_default();
        row.set_subtitle(&format!("{count}{date}"));
        row.add_row(&crate::widgets::qr::build(&invite.url, 240));
        let copy = gtk::Button::with_label("Copy");
        let url = invite.url.clone();
        copy.connect_clicked(move |_| crate::platform::clipboard::copy(&url));
        row.add_action(&copy);
        let revoke = gtk::Button::with_label("Revoke");
        revoke.add_css_class("destructive-action");
        let manager = manager.clone();
        let group_id = group_id.to_owned();
        let invite_id = invite.id.clone();
        revoke.connect_clicked(move |_| {
            manager.dispatch(AppAction::RevokeGroupInvite {
                group_id: group_id.clone(),
                invite_id: invite_id.clone(),
            })
        });
        row.add_row(&revoke);
        section.add(&row);
    }
    section.upcast()
}
