use super::*;
mod preview;

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileLinkMatch {
    start: usize,
    end: usize,
    attachment: MessageAttachmentSnapshot,
}

pub(super) fn extract_message_attachments(text: &str) -> (String, Vec<MessageAttachmentSnapshot>) {
    if direct_files::preview(text).is_some() {
        return (text.to_string(), Vec::new());
    }
    let matches = find_file_links(text);
    if matches.is_empty() {
        return (text.trim().to_string(), Vec::new());
    }

    let mut body = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut attachments = Vec::with_capacity(matches.len());

    for found in matches {
        body.push_str(&text[last..found.start]);
        last = found.end;
        attachments.push(found.attachment);
    }
    body.push_str(&text[last..]);

    (body.trim().to_string(), attachments)
}

pub(super) fn message_preview(message: &ChatMessageSnapshot) -> String {
    if message.deleted_for_everyone {
        return "Message deleted".to_string();
    }
    let body = chat_message_body_preview(&message.body);
    if !body.is_empty() {
        return body;
    }
    attachment_list_preview(&message.attachments)
}

pub(super) fn attachment_list_preview(attachments: &[MessageAttachmentSnapshot]) -> String {
    match attachments {
        [] => String::new(),
        [attachment] => attachment_preview_label(attachment).to_string(),
        attachments => {
            if attachments.iter().all(|a| a.is_image) {
                format!("{} photos", attachments.len())
            } else {
                format!("{} attachments", attachments.len())
            }
        }
    }
}

pub(super) fn chat_message_body_preview(body: &str) -> String {
    let text =
        direct_files::preview(body).unwrap_or_else(|| strip_reply_quote(body).trim().to_string());
    preview::without_hash_references(&crate::display_message_mentions(text))
}

pub(crate) fn strip_reply_quote(body: &str) -> &str {
    let Some(remaining) = body.strip_prefix(REPLY_MESSAGE_PREFIX) else {
        return body;
    };
    let Some(separator) = remaining.find("\n\n") else {
        return body;
    };
    let header = &remaining[..separator];
    let Some(split_at) = header.find(':') else {
        return body;
    };
    if split_at == 0 {
        return body;
    }
    &remaining[separator + 2..]
}

const REPLY_MESSAGE_PREFIX: &str = "\u{21A9} ";

fn attachment_preview_label(attachment: &MessageAttachmentSnapshot) -> &'static str {
    if attachment.is_image {
        "Photo"
    } else if attachment.is_video {
        "Video"
    } else if attachment.is_audio {
        "Audio"
    } else {
        "Attachment"
    }
}

pub(super) fn format_attachment_links_message(
    caption: &str,
    attachments: &[(String, String)],
) -> String {
    let file_links = attachments
        .iter()
        .map(|(nhash, filename)| format_file_link(nhash, filename))
        .collect::<Vec<_>>();
    format_message_with_file_links(caption, file_links)
}

/// Reconstruct the canonical transport representation of a projected chat
/// message. `ChatMessageSnapshot::body` intentionally contains only visible
/// text; attachment links live in the separate `attachments` field and must
/// be restored before the message crosses a relay or device-sync boundary.
pub(super) fn message_wire_text(body: &str, attachments: &[MessageAttachmentSnapshot]) -> String {
    let file_links = attachments
        .iter()
        .map(|attachment| format_file_link(&attachment.nhash, &attachment.filename))
        .collect::<Vec<_>>();
    format_message_with_file_links(body, file_links)
}

fn format_message_with_file_links(caption: &str, file_links: Vec<String>) -> String {
    let caption = caption.trim();
    match (caption.is_empty(), file_links.is_empty()) {
        (true, _) => file_links.join("\n"),
        (_, true) => caption.to_string(),
        (false, false) => format!("{caption}\n{}", file_links.join("\n")),
    }
}

pub(super) fn format_file_link(nhash: &str, filename: &str) -> String {
    format!("{}/{}", nhash.trim(), percent_encode_filename(filename))
}

fn find_file_links(text: &str) -> Vec<FileLinkMatch> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < text.len() {
        let Some(relative) = text[i..].find("nhash1") else {
            break;
        };
        let nhash_start = i + relative;
        let mut match_start = nhash_start;

        let prefix = &text[..nhash_start];
        if prefix.ends_with("htree://") {
            match_start = nhash_start - "htree://".len();
        } else if prefix.ends_with("nhash://") {
            match_start = nhash_start - "nhash://".len();
        }

        let mut nhash_end = nhash_start;
        while nhash_end < bytes.len() {
            let Some(&byte) = bytes.get(nhash_end) else {
                break;
            };
            if byte == b'/' {
                break;
            }
            if !byte.is_ascii_alphanumeric() {
                break;
            }
            nhash_end += 1;
        }

        if bytes.get(nhash_end) != Some(&b'/') {
            i = nhash_start + "nhash1".len();
            continue;
        }

        let file_start = nhash_end + 1;
        let mut file_end = file_start;
        while bytes
            .get(file_end)
            .is_some_and(|byte| !byte.is_ascii_whitespace())
        {
            file_end += 1;
        }
        if file_end == file_start {
            i = file_start;
            continue;
        }

        if let Some(attachment) = parse_file_link(&text[match_start..file_end]) {
            out.push(FileLinkMatch {
                start: match_start,
                end: file_end,
                attachment,
            });
        }
        i = file_end;
    }

    out
}

fn parse_file_link(link: &str) -> Option<MessageAttachmentSnapshot> {
    let cleaned = link
        .trim()
        .strip_prefix("htree://")
        .or_else(|| link.trim().strip_prefix("nhash://"))
        .unwrap_or_else(|| link.trim());
    let (nhash, filename_encoded) = cleaned.split_once('/')?;
    let nhash = nhash.trim();
    if !is_valid_nhash(nhash) {
        return None;
    }
    let filename_encoded = filename_encoded.trim();
    if filename_encoded.is_empty() {
        return None;
    }

    let filename = sanitize_attachment_filename(&percent_decode(filename_encoded));
    Some(MessageAttachmentSnapshot {
        uploaded_urls: Vec::new(),
        nhash: nhash.to_string(),
        filename: filename.clone(),
        filename_encoded: filename_encoded.to_string(),
        htree_url: format!("htree://{nhash}/{filename_encoded}"),
        is_image: has_extension(
            &filename,
            &["jpg", "jpeg", "png", "gif", "webp", "svg", "bmp", "avif"],
        ),
        is_video: has_extension(&filename, &["mp4", "webm", "mov", "avi", "mkv"]),
        is_audio: has_extension(&filename, &["mp3", "wav", "ogg", "flac", "m4a", "aac"]),
    })
}

fn is_bidi_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn sanitize_attachment_filename(raw: &str) -> String {
    let basename = raw
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or("");
    let cleaned: String = basename
        .chars()
        .filter(|&ch| !ch.is_control() && !is_bidi_format_char(ch) && !"/\\<>:\"|?*".contains(ch))
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        return "attachment".to_string();
    }
    const MAX_BYTES: usize = 200;
    if trimmed.len() <= MAX_BYTES {
        return trimmed.to_string();
    }
    let (stem, ext) = match trimmed.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() && e.len() <= 16 => (s, Some(e)),
        _ => (trimmed, None),
    };
    let budget = match ext {
        Some(e) => MAX_BYTES.saturating_sub(e.len() + 1),
        None => MAX_BYTES,
    };
    let mut end = budget.min(stem.len());
    while end > 0 && !stem.is_char_boundary(end) {
        end -= 1;
    }
    match ext {
        Some(e) if end > 0 => format!("{}.{}", &stem[..end], e),
        Some(e) => format!("attachment.{e}"),
        None if end > 0 => stem[..end].to_string(),
        None => "attachment".to_string(),
    }
}

fn is_valid_nhash(nhash: &str) -> bool {
    nhash.to_ascii_lowercase().starts_with("nhash1")
        && nhash.chars().all(|ch| ch.is_ascii_alphanumeric())
}

fn has_extension(filename: &str, extensions: &[&str]) -> bool {
    let decoded = percent_decode(filename);
    let Some((_, extension)) = decoded.rsplit_once('.') else {
        return false;
    };
    extensions
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;

    while i < bytes.len() {
        let Some(&byte) = bytes.get(i) else {
            break;
        };
        if byte == b'%' {
            if let (Some(&first), Some(&second)) = (bytes.get(i + 1), bytes.get(i + 2)) {
                let (Some(high), Some(low)) = (hex_value(first), hex_value(second)) else {
                    out.push(byte);
                    i += 1;
                    continue;
                };
                out.push((high << 4) | low);
                i += 3;
                continue;
            }
        }
        out.push(byte);
        i += 1;
    }

    String::from_utf8(out).unwrap_or_else(|_| value.to_string())
}

fn percent_encode_filename(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            byte => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message_with_body_and_attachments(
        body: &str,
        attachments: Vec<MessageAttachmentSnapshot>,
    ) -> ChatMessageSnapshot {
        ChatMessageSnapshot {
            edit_history: Vec::new(),
            deleted_for_everyone: false,
            system_notice_owner_pubkey_hex: None,
            direct_transfer: None,
            call: None,
            id: "message-1".to_string(),
            chat_id: "chat-1".to_string(),
            kind: ChatMessageKind::User,
            author: "alice".to_string(),
            author_owner_pubkey_hex: None,
            author_picture_url: None,
            body: body.to_string(),
            attachments,
            reactions: Vec::new(),
            reactors: Vec::new(),
            is_outgoing: false,
            created_at_secs: 1,
            expires_at_secs: None,
            delivery: DeliveryState::Received,
            recipient_deliveries: Vec::new(),
            delivery_trace: Default::default(),
            source_event_id: None,
        }
    }

    #[test]
    fn extracts_plain_nhash_attachment_and_strips_visible_body() {
        let (body, attachments) = extract_message_attachments("here\nnhash1abc123/photo%201.png\n");

        assert_eq!(body, "here");
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].nhash, "nhash1abc123");
        assert_eq!(attachments[0].filename, "photo 1.png");
        assert!(attachments[0].is_image);
    }

    #[test]
    fn accepts_htree_and_nhash_wrappers() {
        let (_, attachments) = extract_message_attachments(
            "htree://nhash1abc123/clip.mp4 nhash://nhash1def456/song.m4a",
        );

        assert_eq!(attachments.len(), 2);
        assert!(attachments[0].is_video);
        assert!(attachments[1].is_audio);
        assert_eq!(attachments[0].htree_url, "htree://nhash1abc123/clip.mp4");
    }

    #[test]
    fn attachment_links_after_multibyte_text_do_not_panic() {
        for prefix in ["🙂🙂", "你好世", "ééééé", "hello 🙂"] {
            for wrapper in ["", "htree://", "nhash://"] {
                let text = format!("{prefix}{wrapper}nhash1abc123/photo.png");
                let (body, attachments) = extract_message_attachments(&text);
                assert_eq!(body, prefix);
                assert_eq!(attachments.len(), 1);
                assert_eq!(attachments[0].filename, "photo.png");
            }
        }
    }

    #[test]
    fn ignores_invalid_links() {
        let (body, attachments) = extract_message_attachments("npub1abc/file.png nhash1bad");

        assert_eq!(body, "npub1abc/file.png nhash1bad");
        assert!(attachments.is_empty());
    }

    #[test]
    fn formats_attachment_messages_with_encoded_filename() {
        assert_eq!(
            format_attachment_links_message(
                "hello",
                &[("nhash1abc123".to_string(), "photo 1.png".to_string())],
            ),
            "hello\nnhash1abc123/photo%201.png"
        );
        assert_eq!(
            format_attachment_links_message(
                "",
                &[("nhash1abc123".to_string(), "m\u{00F6}te.txt".to_string())],
            ),
            "nhash1abc123/m%C3%B6te.txt"
        );
        assert_eq!(
            format_attachment_links_message(
                "album",
                &[
                    ("nhash1abc123".to_string(), "one.png".to_string()),
                    ("nhash1def456".to_string(), "two final.png".to_string()),
                ],
            ),
            "album\nnhash1abc123/one.png\nnhash1def456/two%20final.png"
        );
    }

    #[test]
    fn projected_attachment_message_round_trips_through_wire_text() {
        let original = "\u{21A9} Bob: earlier\n\ncaption\nnhash1abc123/photo%201.png\nnhash1def456/m%C3%B6te.txt";
        let (body, attachments) = extract_message_attachments(original);

        assert_eq!(body, "\u{21A9} Bob: earlier\n\ncaption");
        assert_eq!(attachments.len(), 2);
        let wire = message_wire_text(&body, &attachments);
        assert_eq!(wire, original);

        let reparsed = extract_message_attachments(&wire);
        assert_eq!(reparsed, (body, attachments));
    }

    #[test]
    fn attachment_only_projection_never_serializes_as_empty() {
        let (_, attachments) = extract_message_attachments("nhash1abc123/iris-logo.png");

        assert_eq!(
            message_wire_text("", &attachments),
            "nhash1abc123/iris-logo.png"
        );
    }

    #[test]
    fn message_preview_omits_reply_quote_header() {
        let message = message_with_body_and_attachments(
            "\u{21A9} Bob: earlier message\n\nthis is the actual reply",
            Vec::new(),
        );

        assert_eq!(message_preview(&message), "this is the actual reply");
    }

    #[test]
    fn message_preview_falls_back_to_attachment_for_empty_reply_body() {
        let attachment = MessageAttachmentSnapshot {
            uploaded_urls: Vec::new(),
            nhash: "nhash1abc123".to_string(),
            filename: "photo.jpg".to_string(),
            filename_encoded: "photo.jpg".to_string(),
            htree_url: "htree://nhash1abc123/photo.jpg".to_string(),
            is_image: true,
            is_video: false,
            is_audio: false,
        };
        let message = message_with_body_and_attachments(
            "\u{21A9} Bob: earlier message\n\n",
            vec![attachment],
        );

        assert_eq!(message_preview(&message), "Photo");
    }

    #[test]
    fn message_preview_keeps_malformed_reply_like_text() {
        let message = message_with_body_and_attachments(
            "\u{21A9} looks like a reply without separator",
            Vec::new(),
        );

        assert_eq!(
            message_preview(&message),
            "\u{21A9} looks like a reply without separator"
        );
    }
}
