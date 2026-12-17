use crate::widgets::clickable::PointerCursorExt;
use adw::prelude::*;
use gtk::gio;

pub(super) struct LinkifiedText {
    pub markup: String,
    pub urls: Vec<String>,
}

pub(super) fn linkified_text(text: &str) -> LinkifiedText {
    let mut output = LinkifiedText {
        markup: String::new(),
        urls: vec![],
    };
    let mut cursor = 0;
    for payment in iris_chat_core::message_payment_links(text.to_owned()) {
        let (Some(start), Some(end)) = (
            super::mention_text::byte_at_utf16(text, payment.start),
            super::mention_text::byte_at_utf16(text, payment.start + payment.length),
        ) else {
            continue;
        };
        let plain = web_linkified_text(&text[cursor..start]);
        output.markup.push_str(&plain.markup);
        output.urls.extend(plain.urls);
        push_link_markup(&mut output.markup, &payment.label, &payment.uri);
        output.urls.push(payment.uri);
        cursor = end;
    }
    let plain = web_linkified_text(&text[cursor..]);
    output.markup.push_str(&plain.markup);
    output.urls.extend(plain.urls);
    output
}

fn web_linkified_text(text: &str) -> LinkifiedText {
    let mut markup = String::new();
    let mut urls = Vec::new();

    for part in text.split_inclusive(char::is_whitespace) {
        let token = part.trim_end();
        let whitespace = &part[token.len()..];
        if let Some((prefix, visible, suffix, href)) = split_link_token(token) {
            markup.push_str(&glib::markup_escape_text(prefix));
            push_link_markup(&mut markup, visible, &href);
            markup.push_str(&glib::markup_escape_text(suffix));
            if !urls.iter().any(|url| url == &href) {
                urls.push(href);
            }
        } else {
            markup.push_str(&glib::markup_escape_text(token));
        }
        markup.push_str(&glib::markup_escape_text(whitespace));
    }

    LinkifiedText { markup, urls }
}

fn split_link_token(token: &str) -> Option<(&str, &str, &str, String)> {
    let start = token
        .char_indices()
        .find_map(|(idx, ch)| ch.is_ascii_alphanumeric().then_some(idx))?;
    let (prefix, candidate) = token.split_at(start);
    if !(candidate.starts_with("https://")
        || candidate.starts_with("http://")
        || candidate.starts_with("www."))
    {
        return None;
    }

    let visible = candidate.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']']);
    if visible.is_empty() {
        return None;
    }
    let suffix = &candidate[visible.len()..];
    Some((prefix, visible, suffix, normalized_link_href(visible)))
}

fn normalized_link_href(token: &str) -> String {
    if token.starts_with("www.") {
        format!("https://{token}")
    } else {
        token.to_string()
    }
}

fn push_link_markup(markup: &mut String, visible: &str, href: &str) {
    markup.push_str(&format!(
        "<a href=\"{}\">{}</a>",
        glib::markup_escape_text(href),
        glib::markup_escape_text(visible)
    ));
}

pub(super) fn install_link_actions(label: &gtk::Label, urls: Vec<String>) {
    if urls.is_empty() {
        return;
    }

    // GtkLabel tracks actual link spans itself, preserving the text-selection
    // cursor elsewhere in a message and the ordinary cursor when disabled.
    label.connect_activate_link(move |_, uri| {
        open_url(uri);
        gtk::glib::Propagation::Stop
    });

    let popover_slot = crate::widgets::dialogs::EphemeralPopoverSlot::new(label);
    let gesture = gtk::GestureClick::new();
    gesture.set_button(3);
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    gesture.connect_pressed(move |gesture, _, x, y| {
        let Some(label) = gesture.widget().and_downcast::<gtk::Label>() else {
            return;
        };
        if label
            .selection_bounds()
            .is_some_and(|(start, end)| start != end)
        {
            return;
        }
        gesture.set_state(gtk::EventSequenceState::Claimed);
        let popover = build_link_popover(&urls);
        popover.set_widget_name("chatLinkMenu");
        popover_slot.present(&label, &popover, Some((x, y)));
    });
    label.add_controller(gesture);
}

fn build_link_popover(urls: &[String]) -> gtk::Popover {
    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    popover.set_position(gtk::PositionType::Top);

    let column = gtk::Box::new(gtk::Orientation::Vertical, 4);
    column.set_margin_top(6);
    column.set_margin_bottom(6);
    column.set_margin_start(6);
    column.set_margin_end(6);

    let multiple = urls.len() > 1;
    for url in urls {
        let display = compact_url(url);
        let open_label = if multiple {
            format!("Open {display}")
        } else {
            "Open link".to_string()
        };
        let open = gtk::Button::with_label(&open_label);
        open.show_pointer_cursor();
        open.add_css_class("flat");
        open.set_halign(gtk::Align::Fill);
        let url_for_open = url.clone();
        let popover_for_open = popover.downgrade();
        open.connect_clicked(move |_| {
            open_url(&url_for_open);
            if let Some(popover) = popover_for_open.upgrade() {
                popover.popdown();
            }
        });
        column.append(&open);

        let copy_label = if multiple {
            format!("Copy {display}")
        } else {
            "Copy link".to_string()
        };
        let copy = gtk::Button::with_label(&copy_label);
        copy.show_pointer_cursor();
        copy.add_css_class("flat");
        copy.set_halign(gtk::Align::Fill);
        let url_for_copy = url.clone();
        let popover_for_copy = popover.downgrade();
        copy.connect_clicked(move |_| {
            crate::platform::clipboard::copy(&url_for_copy);
            if let Some(popover) = popover_for_copy.upgrade() {
                popover.popdown();
            }
        });
        column.append(&copy);
    }

    popover.set_child(Some(&column));
    popover
}

fn compact_url(value: &str) -> String {
    if value.chars().count() <= 18 {
        value.to_string()
    } else {
        let prefix = value.chars().take(8).collect::<String>();
        let suffix = value
            .chars()
            .rev()
            .take(6)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>();
        format!("{prefix}…{suffix}")
    }
}

fn open_url(url: &str) {
    if gio::AppInfo::launch_default_for_uri(url, gio::AppLaunchContext::NONE).is_err() {
        // Wallet URIs contain bearer data; launcher errors can echo the URI.
        eprintln!("Failed to open link");
    }
}
