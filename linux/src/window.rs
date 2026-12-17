use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use iris_chat_core::{
    decide_pending_notifications, router_open_chat_id, AccountSnapshot, AppAction, AppState,
    AppUpdate, ChatThreadSnapshot, CurrentChatSnapshot, Screen,
};

use crate::app_manager::AppManager;
use crate::platform::notifications;
use crate::screens;
use crate::widgets::image_cache;

#[path = "window/content.rs"]
mod content;
use content::Content;

pub fn build_ui(app: &adw::Application, present_on_create: bool) -> Option<Rc<AppManager>> {
    if let Some(window) = app
        .active_window()
        .or_else(|| app.windows().into_iter().next())
    {
        window.present();
        return None;
    }

    let manager = Rc::new(AppManager::new());

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .default_width(1080)
        .default_height(740)
        .title("Iris Chat")
        .build();
    window.add_css_class("iris-root");
    crate::widgets::text_size::install(&window, manager.app_data_dir());

    let (header, header_widgets) = build_header(&manager);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_css_class("iris-root");
    toolbar.add_top_bar(&header);

    let content_slot = Content::new();
    content_slot.attach_updates(&manager.updates());
    content_slot.install_section_shortcuts(&window, &manager);
    manager.updates().start_automatic_checks();

    let toast_overlay = adw::ToastOverlay::new();
    content_slot.install_toolbar(&toolbar, &header, &header_widgets.back);
    toolbar.set_content(Some(&content_slot.detail));
    toast_overlay.set_child(Some(&content_slot.root));

    window.set_content(Some(&toast_overlay));

    let calls = crate::calls::Calls::new(&window, manager.clone());
    let current = Rc::new(RefCell::new(manager.current_state()));
    let last_toast: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    attach_user_activity_tracking(&window, &manager, &current);
    apply_state(&content_slot, &header_widgets, &manager, &current.borrow());
    show_toast_if_changed(&toast_overlay, &last_toast, &current.borrow().toast);

    let update_rx = manager.update_rx();
    let content_for_updates = content_slot.clone();
    let header_for_updates = header_widgets.clone();
    let toast_for_updates = toast_overlay.clone();
    let last_toast_for_updates = last_toast.clone();
    let manager_for_updates = manager.clone();
    let current_for_updates = current.clone();
    glib::MainContext::default().spawn_local(async move {
        while let Ok(update) = update_rx.recv().await {
            let Some(update) = manager_for_updates.apply_update(update) else {
                continue;
            };
            match update {
                AppUpdate::CallMedia {
                    call_id,
                    kind,
                    sequence,
                    timestamp_us,
                    key_frame,
                    data,
                } => {
                    calls
                        .borrow()
                        .receive(&call_id, kind, sequence, timestamp_us, key_frame, data)
                }
                AppUpdate::FullState(state) => {
                    let mut slot = current_for_updates.borrow_mut();
                    if state.rev >= slot.rev {
                        let prev_chat_list = slot.chat_list.clone();
                        *slot = state;
                        calls.borrow_mut().sync(if slot.account.is_some() {
                            slot.call.clone()
                        } else {
                            None
                        });
                        manager_for_updates.sync_nearby_preference(&slot);
                        apply_state(
                            &content_for_updates,
                            &header_for_updates,
                            &manager_for_updates,
                            &slot,
                        );
                        show_toast_if_changed(
                            &toast_for_updates,
                            &last_toast_for_updates,
                            &slot.toast,
                        );
                        post_notifications_from_core(
                            &prev_chat_list,
                            &slot,
                            manager_for_updates.window_active(),
                            &manager_for_updates,
                        );
                    }
                }
                AppUpdate::NearbyPublishedEvent { .. } => {}
                AppUpdate::NearbyLanAdvertisementChanged { advertisement } => {
                    manager_for_updates.update_nearby_lan_advertisement(advertisement);
                }
                AppUpdate::NearbyPeersChanged {
                    snapshot,
                    bluetooth_peer_ids,
                    lan_peer_ids,
                } => {
                    manager_for_updates.apply_nearby_peers_update(
                        snapshot,
                        bluetooth_peer_ids,
                        lan_peer_ids,
                    );
                    apply_state(
                        &content_for_updates,
                        &header_for_updates,
                        &manager_for_updates,
                        &current_for_updates.borrow(),
                    );
                }
                AppUpdate::PersistAccountBundle { .. } => {}
                AppUpdate::SignerLoginSignEvent { request_id, .. } => {
                    manager_for_updates.dispatch(AppAction::CancelSignerLogin { request_id });
                }
                AppUpdate::GroupCallMedia { .. } => {}
                AppUpdate::PersistPendingDeviceLink { .. } | AppUpdate::ClearPendingDeviceLink => {}
            }
        }
    });

    let nearby_rx = manager.nearby_update_rx();
    let content_for_nearby = content_slot.clone();
    let header_for_nearby = header_widgets.clone();
    let manager_for_nearby = manager.clone();
    let current_for_nearby = current.clone();
    glib::MainContext::default().spawn_local(async move {
        while let Ok(snapshot) = nearby_rx.recv().await {
            manager_for_nearby.apply_nearby_service_snapshot(snapshot);
            let slot = current_for_nearby.borrow();
            apply_state(
                &content_for_nearby,
                &header_for_nearby,
                &manager_for_nearby,
                &slot,
            );
        }
    });

    let manager_for_focus = manager.clone();
    let current_for_focus = current.clone();
    window.connect_is_active_notify(move |w| {
        let active = w.is_active();
        manager_for_focus.set_window_active(active);
        if active {
            manager_for_focus.dispatch(AppAction::AppForegrounded);
            let state = current_for_focus.borrow();
            mark_active_chat_seen_if_allowed(&state, &manager_for_focus);
        } else {
            manager_for_focus.dispatch(AppAction::AppBackgrounded);
        }
    });

    if present_on_create {
        window.present();
    } else {
        manager.dispatch(AppAction::AppBackgrounded);
    }
    Some(manager)
}

fn build_header(manager: &Rc<AppManager>) -> (adw::HeaderBar, HeaderWidgets) {
    let header = adw::HeaderBar::new();
    let title_label = gtk::Label::new(None);
    title_label.add_css_class("heading");
    title_label.set_xalign(0.0);
    title_label.set_halign(gtk::Align::Start);
    title_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title_label.set_hexpand(true);
    let title_status = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    title_status.set_halign(gtk::Align::Start);
    title_status.set_visible(false);
    let title_status_icon = gtk::Image::from_icon_name("notifications-disabled-symbolic");
    title_status_icon.add_css_class("dim-label");
    title_status.append(&title_status_icon);
    let title_status_label = gtk::Label::new(Some("muted"));
    title_status_label.add_css_class("caption");
    title_status_label.add_css_class("dim-label");
    title_status.append(&title_status_label);
    let title_column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    title_column.set_valign(gtk::Align::Center);
    title_column.set_halign(gtk::Align::Start);
    title_column.append(&title_label);
    title_column.append(&title_status);
    let title_slot = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    title_slot.set_valign(gtk::Align::Center);
    // Expand to fill the header center so an empty-space tap on the
    // chat header still opens the chat info screen, not just clicks
    // landing on the avatar/name. The inner title_column is
    // halign-Start so visual layout stays left-aligned.
    title_slot.set_hexpand(true);
    title_slot.set_halign(gtk::Align::Fill);
    title_slot.append(&title_column);
    // Use an empty title so the header bar doesn't reserve centered space
    // for it; we pack the avatar+name on the left edge instead.
    let empty_title = gtk::Label::new(None);
    header.set_title_widget(Some(&empty_title));

    let back_button = crate::widgets::controls::back_button();
    back_button.set_visible(false);
    {
        let manager = manager.clone();
        back_button.connect_clicked(move |_| {
            manager.dispatch(AppAction::NavigateBack);
        });
    }
    header.pack_start(&back_button);
    header.pack_start(&title_slot);

    let voice_call_button = gtk::Button::from_icon_name("call-start-symbolic");
    voice_call_button.set_tooltip_text(Some("Voice call"));
    let video_call_button = gtk::Button::from_icon_name("camera-video-symbolic");
    video_call_button.set_tooltip_text(Some("Video call"));
    for (button, video) in [(&voice_call_button, false), (&video_call_button, true)] {
        button.add_css_class("flat");
        button.add_css_class("circular");
        button.set_size_request(44, 44);
        let manager = manager.clone();
        button.connect_clicked(move |_| {
            if let Some(chat) = manager.current_state().current_chat {
                manager.dispatch(AppAction::StartCall {
                    chat_id: chat.chat_id,
                    video,
                });
            }
        });
        header.pack_end(button);
    }

    let chat_info_button = gtk::Button::from_icon_name("help-about-symbolic");
    chat_info_button.set_tooltip_text(Some("Chat info"));
    chat_info_button.add_css_class("flat");
    chat_info_button.add_css_class("circular");
    chat_info_button.set_visible(false);
    {
        let manager = manager.clone();
        chat_info_button.connect_clicked(move |btn| {
            let state = manager.current_state();
            let Some(chat) = state.current_chat.as_ref() else {
                return;
            };
            if let Some(group_id) = chat.group_id.as_ref() {
                manager.dispatch(AppAction::PushScreen {
                    screen: Screen::GroupDetails {
                        group_id: group_id.clone(),
                    },
                });
            } else {
                let parent = btn.root().and_then(|r| r.downcast::<gtk::Window>().ok());
                crate::screens::chat::present_chat_info(
                    parent.as_ref(),
                    crate::screens::chat::ChatInfoSnapshot {
                        social_connection: chat.social_connection.clone(),
                        chat_id: chat.chat_id.clone(),
                        display_name: chat.display_name.clone(),
                        nickname: chat.nickname.clone(),
                        contact_note: chat.contact_note.clone(),
                        profile_name: chat.profile_name.clone(),
                        subtitle: chat.subtitle.clone(),
                        picture_url: chat.picture_url.clone(),
                        about: chat.about.clone(),
                        is_muted: chat.is_muted,
                        show_message_action: false,
                        preferences: state.preferences.clone(),
                    },
                    manager.clone(),
                );
            }
        });
    }
    header.pack_end(&chat_info_button);

    let header_widgets = HeaderWidgets {
        back: back_button.clone(),
        chat_info: chat_info_button.clone(),
        voice_call: voice_call_button,
        video_call: video_call_button,
        title: title_label.clone(),
        title_column: title_column.clone(),
        title_status: title_status.clone(),
        title_status_icon: title_status_icon.clone(),
        title_status_label: title_status_label.clone(),
        title_slot: title_slot.clone(),
        avatar_key: Rc::new(RefCell::new(None)),
    };
    (header, header_widgets)
}

fn attach_user_activity_tracking(
    window: &adw::ApplicationWindow,
    manager: &Rc<AppManager>,
    current: &Rc<RefCell<AppState>>,
) {
    let motion = gtk::EventControllerMotion::new();
    {
        let manager = manager.clone();
        let current = current.clone();
        motion.connect_motion(move |_, _, _| {
            record_user_activity_and_mark_seen(&manager, &current);
        });
    }
    window.add_controller(motion);

    let click = gtk::GestureClick::new();
    {
        let manager = manager.clone();
        let current = current.clone();
        click.connect_pressed(move |_, _, _, _| {
            record_user_activity_and_mark_seen(&manager, &current);
        });
    }
    window.add_controller(click);

    let key = gtk::EventControllerKey::new();
    {
        let manager = manager.clone();
        let current = current.clone();
        key.connect_key_pressed(move |_, _, _, _| {
            record_user_activity_and_mark_seen(&manager, &current);
            glib::Propagation::Proceed
        });
    }
    window.add_controller(key);

    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
    {
        let manager = manager.clone();
        let current = current.clone();
        scroll.connect_scroll(move |_, _, _| {
            record_user_activity_and_mark_seen(&manager, &current);
            glib::Propagation::Proceed
        });
    }
    window.add_controller(scroll);
}

fn record_user_activity_and_mark_seen(manager: &Rc<AppManager>, current: &Rc<RefCell<AppState>>) {
    manager.record_user_activity();
    let state = current.borrow();
    mark_active_chat_seen_if_allowed(&state, manager);
}

fn mark_active_chat_seen_if_allowed(state: &AppState, manager: &Rc<AppManager>) {
    if !matches!(current_screen(state), Screen::Chat { .. }) {
        return;
    }
    if let Some(chat) = state.current_chat.as_ref() {
        screens::chat::mark_visible_seen(chat, manager);
    }
}

fn show_toast_if_changed(
    overlay: &adw::ToastOverlay,
    last_toast: &Rc<RefCell<Option<String>>>,
    current: &Option<String>,
) {
    let same = match (last_toast.borrow().as_ref(), current.as_ref()) {
        (Some(a), Some(b)) => a == b,
        (None, None) => true,
        _ => false,
    };
    if same {
        return;
    }
    *last_toast.borrow_mut() = current.clone();
    if let Some(text) = current {
        if !text.is_empty() {
            let toast = adw::Toast::new(text);
            toast.set_timeout(3);
            overlay.add_toast(toast);
        }
    }
}

#[derive(Clone)]
struct HeaderWidgets {
    back: gtk::Button,
    chat_info: gtk::Button,
    voice_call: gtk::Button,
    video_call: gtk::Button,
    title: gtk::Label,
    title_column: gtk::Box,
    title_status: gtk::Box,
    title_status_icon: gtk::Image,
    title_status_label: gtk::Label,
    title_slot: gtk::Box,
    avatar_key: Rc<RefCell<Option<HeaderAvatarKey>>>,
}

#[derive(PartialEq)]
struct HeaderAvatarKey {
    id: String,
    name: String,
    picture: Option<String>,
    connection: Option<iris_chat_core::SocialConnectionSnapshot>,
    direct: bool,
    preferences: iris_chat_core::PreferencesSnapshot,
}

fn apply_state(slot: &Content, header: &HeaderWidgets, manager: &Rc<AppManager>, state: &AppState) {
    let callable = matches!(current_screen(state), Screen::Chat { .. })
        && state.current_chat.as_ref().is_some_and(|c| {
            c.kind == iris_chat_core::ChatKind::Direct
                && !c.is_request
                && !state.preferences.blocked_owner_pubkeys.contains(&c.chat_id)
                && c.direct_chat_capability.as_ref().is_none_or(|capability| {
                    *capability == iris_chat_core::DirectChatCapabilityState::Available
                })
        });
    header
        .voice_call
        .set_visible(callable && state.preferences.voice_calls_enabled);
    header
        .video_call
        .set_visible(callable && state.preferences.video_calls_enabled);
    header
        .voice_call
        .set_sensitive(state.call.as_ref().is_none_or(|c| c.phase == "ended"));
    header
        .video_call
        .set_sensitive(state.call.as_ref().is_none_or(|c| c.phase == "ended"));

    if manager.bootstrap_in_flight() {
        header.back.set_visible(false);
        header.chat_info.set_visible(false);
        header.title.set_label("Loading");
        header.title_status.set_visible(false);
        slot.replace(&loading_screen());
        return;
    }

    let screen = current_screen(state);
    header
        .back
        .set_visible(slot.show_back(&screen, !state.router.screen_stack.is_empty()));
    header
        .chat_info
        .set_visible(matches!(screen, Screen::Chat { .. }));

    let title_text =
        chat_title(&screen, state).unwrap_or_else(|| screens::title(&screen).to_string());
    let chat_in_view = matches!(screen, Screen::Chat { .. })
        .then(|| state.current_chat.as_ref())
        .flatten();
    let title_markup = if let Some(chat) =
        chat_in_view.filter(|chat| chat.kind == iris_chat_core::ChatKind::Direct)
    {
        crate::widgets::person_name::markup(
            &title_text,
            &chat.chat_id,
            crate::widgets::person_name::explicit(
                chat.nickname.as_deref(),
                chat.profile_name.as_deref(),
            ),
        )
    } else {
        glib::markup_escape_text(if matches!(screen, Screen::ChatList) {
            "Iris Chat"
        } else {
            &title_text
        })
        .to_string()
    };
    if header.title.label() != title_markup {
        header.title.set_markup(&title_markup);
    }
    let header_status: Option<(&str, String)> = chat_in_view.and_then(|chat| {
        if let Some(ttl) = chat.message_ttl_seconds {
            if ttl > 0 {
                return Some(("alarm-symbolic", disappearing_label(ttl)));
            }
        }
        if chat.is_muted {
            return Some(("notifications-disabled-symbolic", "muted".to_string()));
        }
        None
    });
    if let Some((icon_name, label)) = header_status {
        header.title_status_icon.set_icon_name(Some(icon_name));
        header.title_status_label.set_label(&label);
        header.title_status.set_visible(true);
    } else {
        header.title_status.set_visible(false);
    }

    let avatar_key = chat_in_view.map(|chat| HeaderAvatarKey {
        id: chat.chat_id.clone(),
        name: chat.display_name.clone(),
        picture: chat.picture_url.clone(),
        connection: chat.social_connection.clone(),
        direct: chat.kind == iris_chat_core::ChatKind::Direct,
        preferences: state.preferences.clone(),
    });
    if *header.avatar_key.borrow() != avatar_key {
        // Tear down any avatar from a previous render.
        while let Some(child) = header.title_slot.first_child() {
            if child == header.title_column.clone().upcast::<gtk::Widget>() {
                // Keep the heading column in place.
                break;
            }
            header.title_slot.remove(&child);
        }
        if matches!(screen, Screen::Chat { .. }) {
            if let Some(chat) = state.current_chat.as_ref() {
                let avatar = build_chat_header_avatar(chat, state, manager);
                header.title_slot.prepend(&avatar);
                attach_chat_title_click(&header.title_slot, manager, chat);
            }
        } else {
            for ctrl in header
                .title_slot
                .observe_controllers()
                .into_iter()
                .flatten()
            {
                if let Ok(ev) = ctrl.downcast::<gtk::EventController>() {
                    if ev.is::<gtk::GestureClick>() {
                        header.title_slot.remove_controller(&ev);
                    }
                }
            }
        }

        *header.avatar_key.borrow_mut() = avatar_key;
    }

    slot.update(&screen, state, manager);
}

fn loading_screen() -> gtk::Widget {
    let container = gtk::Box::new(gtk::Orientation::Vertical, 12);
    container.set_vexpand(true);
    container.set_hexpand(true);
    container.set_valign(gtk::Align::Center);
    container.set_halign(gtk::Align::Center);
    let spinner = gtk::Spinner::new();
    spinner.start();
    container.append(&spinner);
    container.upcast()
}

fn build_own_avatar(account: &AccountSnapshot, state: &AppState) -> gtk::Widget {
    let label = if account.display_name.is_empty() {
        "Iris user"
    } else {
        account.display_name.as_str()
    };
    let avatar = adw::Avatar::new(28, Some(label), true);
    if let Some(url) = account.picture_url.as_deref() {
        image_cache::fetch_proxied_into_avatar(&avatar, url, &state.preferences, 56);
    }
    avatar.upcast()
}

fn build_chat_header_avatar(
    chat: &CurrentChatSnapshot,
    state: &AppState,
    manager: &AppManager,
) -> gtk::Widget {
    let avatar = adw::Avatar::new(32, Some(&chat.display_name), true);
    if let Some(url) = chat.picture_url.as_deref() {
        image_cache::fetch_proxied_into_avatar(&avatar, url, &state.preferences, 64);
    }
    crate::widgets::social_badge::user_avatar(
        &avatar,
        chat.social_connection.as_ref(),
        if chat.kind == iris_chat_core::ChatKind::Direct {
            &chat.chat_id
        } else {
            ""
        },
        manager,
    )
    .upcast()
}

fn attach_chat_title_click(slot: &gtk::Box, manager: &Rc<AppManager>, chat: &CurrentChatSnapshot) {
    for ctrl in slot.observe_controllers().into_iter().flatten() {
        if let Ok(ev) = ctrl.downcast::<gtk::EventController>() {
            if ev.is::<gtk::GestureClick>() {
                slot.remove_controller(&ev);
            }
        }
    }
    let gesture = gtk::GestureClick::new();
    let manager = manager.clone();
    let chat_id = chat.chat_id.clone();
    let group_id = chat.group_id.clone();
    gesture.connect_released(move |gesture, _, _, _| {
        let widget = gesture
            .widget()
            .and_then(|w| w.root())
            .and_then(|r| r.downcast::<gtk::Window>().ok());
        if let Some(group_id) = group_id.clone() {
            manager.dispatch(AppAction::PushScreen {
                screen: Screen::GroupDetails { group_id },
            });
            return;
        }
        let state = manager.current_state();
        let Some(chat) = state.current_chat.as_ref().filter(|c| c.chat_id == chat_id) else {
            return;
        };
        crate::screens::chat::present_chat_info(
            widget.as_ref(),
            crate::screens::chat::ChatInfoSnapshot {
                social_connection: chat.social_connection.clone(),
                chat_id: chat.chat_id.clone(),
                display_name: chat.display_name.clone(),
                nickname: chat.nickname.clone(),
                contact_note: chat.contact_note.clone(),
                profile_name: chat.profile_name.clone(),
                subtitle: chat.subtitle.clone(),
                picture_url: chat.picture_url.clone(),
                about: chat.about.clone(),
                is_muted: chat.is_muted,
                show_message_action: false,
                preferences: state.preferences.clone(),
            },
            manager.clone(),
        );
    });
    slot.add_controller(gesture);
}

fn post_notifications_from_core(
    prev: &[ChatThreadSnapshot],
    state: &AppState,
    window_active: bool,
    manager: &AppManager,
) {
    manager.clear_read_notifications(state);
    let open_chat_id = router_open_chat_id(state.router.clone());
    let candidates = decide_pending_notifications(
        prev.to_vec(),
        state.chat_list.clone(),
        state.preferences.clone(),
        window_active,
        open_chat_id,
    );
    for candidate in candidates {
        if let Some((id, target)) =
            manager.notification_message_target(&candidate.chat_id, candidate.message_id)
        {
            notifications::notify(&id, &candidate.title, &candidate.body, &target);
        }
    }
}

fn disappearing_label(seconds: u64) -> String {
    match seconds {
        300 => "5 minutes".to_string(),
        3_600 => "1 hour".to_string(),
        86_400 => "24 hours".to_string(),
        604_800 => "1 week".to_string(),
        2_592_000 => "1 month".to_string(),
        7_776_000 => "3 months".to_string(),
        s if s < 3_600 => format!("{} min", s / 60),
        s if s < 86_400 => format!("{} h", s / 3_600),
        s if s < 604_800 => format!("{} d", s / 86_400),
        s if s < 2_592_000 => format!("{} wk", s / 604_800),
        s => format!("{} mo", s / 2_592_000),
    }
}

fn chat_title(screen: &Screen, state: &AppState) -> Option<String> {
    if matches!(screen, Screen::Chat { .. } | Screen::DirectChatInfo { .. }) {
        if let Some(chat) = state.current_chat.as_ref() {
            return Some(chat.display_name.clone());
        }
    }
    if let Screen::GroupDetails { .. } = screen {
        if let Some(details) = state.group_details.as_ref() {
            return Some(details.name.clone());
        }
    }
    None
}

fn current_screen(state: &AppState) -> Screen {
    state
        .router
        .screen_stack
        .last()
        .cloned()
        .unwrap_or_else(|| state.router.default_screen.clone())
}

#[cfg(all(test, feature = "ui-tests"))]
#[path = "window/composer_tests.rs"]
pub mod composer_tests;

#[cfg(all(test, feature = "ui-tests"))]
#[path = "window/nearby_avatar_tests.rs"]
pub mod nearby_avatar_tests;
