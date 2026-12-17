use super::*;
use crate::core::share_send::{
    send_shared_content_with_options, ShareSendAttachment, ShareSendRequest,
};
use crate::local_relay::TestRelay;
use nostr::ToBech32;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

struct LocalBlossomServer {
    url: String,
    stop: Arc<AtomicBool>,
    blobs: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LocalBlossomServer {
    fn start(reject_uploads: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local blossom server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking blossom listener");
        let addr = listener.local_addr().expect("blossom addr");
        let stop = Arc::new(AtomicBool::new(false));
        let blobs = Arc::new(Mutex::new(HashMap::new()));
        let stop_thread = stop.clone();
        let blobs_thread = blobs.clone();
        let handle = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        handle_blossom_connection(&mut stream, &blobs_thread, reject_uploads);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://{addr}"),
            stop,
            blobs,
            handle: Some(handle),
        }
    }
}

impl Drop for LocalBlossomServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_blossom_connection(
    stream: &mut std::net::TcpStream,
    blobs: &Arc<Mutex<HashMap<String, Vec<u8>>>>,
    reject_uploads: bool,
) {
    let mut header_buf = Vec::new();
    let mut byte = [0u8; 1];
    while !header_buf.ends_with(b"\r\n\r\n") && header_buf.len() < 16384 {
        if stream.read_exact(&mut byte).is_err() {
            return;
        }
        header_buf.push(byte[0]);
    }
    let header_text = String::from_utf8_lossy(&header_buf);
    let mut lines = header_text.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();
    let mut content_length = 0usize;
    let mut sha256_header = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("x-sha-256") {
                sha256_header = Some(value.trim().to_string());
            }
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 && stream.read_exact(&mut body).is_err() {
        return;
    }

    match method {
        "PUT" if path == "/upload" => {
            if reject_uploads {
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return;
            }
            let hash = sha256_header
                .unwrap_or_else(|| hashtree_core::to_hex(&hashtree_core::sha256(&body)));
            blobs.lock().unwrap().insert(hash.clone(), body);
            let payload = serde_json::json!({ "sha256": hash }).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "GET" => {
            let trimmed = path.trim_start_matches('/').trim_end_matches(".bin");
            if let Some(bytes) = blobs.lock().unwrap().get(trimmed).cloned() {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&bytes);
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
        _ => {
            let _ = stream.write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    }
}

fn started_test_core(
    label: &str,
    owner: &Keys,
    device: &Keys,
    relay_url: Option<&str>,
) -> (AppCore, tempfile::TempDir) {
    let temp_dir = tempfile::Builder::new()
        .prefix(&format!("iris-chat-rs-test-{label}-"))
        .tempdir()
        .expect("temp dir");
    let (update_tx, _update_rx) = flume::unbounded();
    let (core_tx, _core_rx) = flume::unbounded();
    let mut core = AppCore::new(
        update_tx,
        core_tx,
        temp_dir.path().to_string_lossy().to_string(),
        Arc::new(RwLock::new(AppState::empty())),
    );
    core.preferences.nostr_relay_urls = relay_url.map(|u| vec![u.to_string()]).unwrap_or_default();
    core.start_session(
        owner.public_key(),
        Some(owner.clone()),
        device.clone(),
        false,
        true,
    )
    .expect("start session");
    core.sync_local_app_keys_to_protocol_engine("share-test-init");
    for event_id in core
        .pending_relay_publishes
        .keys()
        .cloned()
        .collect::<Vec<_>>()
    {
        core.forget_pending_relay_publish(&event_id);
    }
    core.persist_best_effort();
    (core, temp_dir)
}

fn setup_paired_dm_cores(
    label: &str,
    relay_url: &str,
) -> (
    AppCore,
    tempfile::TempDir,
    Keys,
    Keys,
    AppCore,
    tempfile::TempDir,
    Keys,
    Keys,
) {
    let alice_owner = Keys::generate();
    let alice_device = Keys::generate();
    let bob_owner = Keys::generate();
    let bob_device = Keys::generate();

    let (mut alice, alice_dir) = started_test_core(
        &format!("{label}-alice"),
        &alice_owner,
        &alice_device,
        Some(relay_url),
    );
    let (mut bob, bob_dir) = started_test_core(
        &format!("{label}-bob"),
        &bob_owner,
        &bob_device,
        Some(relay_url),
    );

    publish_personal_invite_for_test(&mut bob);
    let invite_url = bob
        .state
        .public_invite
        .as_ref()
        .expect("bob invite")
        .legacy_url
        .clone();

    let bob_app_keys = signed_app_keys_authorization_event(&bob_owner, bob_device.public_key(), 10);
    let alice_app_keys =
        signed_app_keys_authorization_event(&alice_owner, alice_device.public_key(), 10);

    alice.handle_relay_event(bob_app_keys.clone());
    alice.handle_action(AppAction::AcceptInvite {
        invite_input: invite_url,
    });
    ingest_invite_owner_app_keys(&mut alice, bob_owner.public_key(), vec![bob_app_keys]);
    alice.handle_action(AppAction::SendMessage {
        chat_id: bob_owner.public_key().to_hex(),
        text: "hello bob".to_string(),
    });
    let invite_response = pending_events_with_kind(&alice, INVITE_RESPONSE_KIND)
        .into_iter()
        .next()
        .expect("invite response event");
    let first_msgs = pending_events_with_kind(&alice, MESSAGE_EVENT_KIND);
    assert!(!first_msgs.is_empty(), "expected initial message event");

    bob.handle_relay_event(alice_app_keys.clone());
    bob.handle_relay_event(invite_response);
    ingest_invite_owner_app_keys(&mut bob, alice_owner.public_key(), vec![alice_app_keys]);
    for event in first_msgs {
        bob.handle_relay_event(event);
    }
    assert!(bob.threads[&alice_owner.public_key().to_hex()]
        .messages
        .iter()
        .any(|m| m.body == "hello bob"));

    // Clear initial test handshake outbox & persist cleanly.
    for event_id in alice
        .pending_relay_publishes
        .keys()
        .cloned()
        .collect::<Vec<_>>()
    {
        alice.forget_pending_relay_publish(&event_id);
    }
    bob.pending_relay_publishes.clear();
    alice.persist_best_effort();
    bob.persist_best_effort();

    (
        alice,
        alice_dir,
        alice_owner,
        alice_device,
        bob,
        bob_dir,
        bob_owner,
        bob_device,
    )
}

#[test]
fn share_send_returns_app_active_while_core_is_foreground_and_succeeds_after_suspend() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let (mut core, dir) = started_test_core("share-send-note-to-self", &owner, &device, None);

    let file = dir.path().join("note.txt");
    std::fs::write(&file, b"shared note bytes").expect("write test attachment");

    let request = ShareSendRequest {
        data_dir: dir.path().to_string_lossy().into_owned(),
        owner_nsec: Some(owner.secret_key().to_bech32().expect("owner nsec")),
        owner_pubkey_hex: owner.public_key().to_hex(),
        device_nsec: device.secret_key().to_bech32().expect("device nsec"),
        chat_ids: vec![owner.public_key().to_hex()],
        text: "saved from share sheet".to_string(),
        attachments: vec![ShareSendAttachment {
            file_path: file.to_string_lossy().into_owned(),
            filename: "note.txt".to_string(),
        }],
        retry_event_ids: Vec::new(),
    };

    // While the main core is foreground/active, it holds active-core.lock.
    let busy = send_shared_content_with_options(
        request.clone(),
        Some(Vec::new()),
        Duration::from_millis(60),
        &|_, _, _| {},
        &|| false,
    );
    assert_eq!(busy.status, "app_active");

    // Once suspended, active-core.lock is released and Share Extension sends directly.
    assert!(core.prepare_for_suspend());

    let sent = send_shared_content_with_options(
        request,
        Some(Vec::new()),
        Duration::from_millis(200),
        &|_, _, _| {},
        &|| false,
    );
    assert_eq!(sent.status, "sent", "unexpected response: {sent:?}");
    assert_eq!(
        sent.active_chat_id.as_deref(),
        Some(owner.public_key().to_hex().as_str())
    );

    // Resuming the suspended AppCore must reload from SQLite and show the sent message.
    core.handle_action(AppAction::AppForegrounded);
    let self_thread = core
        .threads
        .get(&owner.public_key().to_hex())
        .expect("note to self thread restored");
    let message = self_thread
        .messages
        .iter()
        .find(|m| m.body == "saved from share sheet")
        .expect("shared message present after foreground reload");
    assert_eq!(message.delivery, DeliveryState::Sent);
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].filename, "note.txt");
}

#[test]
fn share_send_dm_with_attachment_uploads_to_blossom_publishes_privately_and_resumes_ratchet_cleanly(
) {
    let relay = TestRelay::start();
    let _ = relay.wire();
    let blossom = LocalBlossomServer::start(false);

    let (mut alice, alice_dir, alice_owner, alice_device, mut bob, _bob_dir, bob_owner, bob_device) =
        setup_paired_dm_cores("share-send-dm", relay.url());

    assert!(alice.prepare_for_suspend());
    let wire_before = relay.wire().len();

    let sample_file = alice_dir.path().join("report.txt");
    std::fs::write(&sample_file, b"hello encrypted blossom attachment").expect("write file");

    let phases: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let phases_cb = phases.clone();
    let response = send_shared_content_with_options(
        ShareSendRequest {
            data_dir: alice_dir.path().to_string_lossy().into_owned(),
            owner_nsec: Some(alice_owner.secret_key().to_bech32().expect("owner nsec")),
            owner_pubkey_hex: alice_owner.public_key().to_hex(),
            device_nsec: alice_device.secret_key().to_bech32().expect("device nsec"),
            chat_ids: vec![bob_owner.public_key().to_hex()],
            text: "direct from share sheet".to_string(),
            attachments: vec![ShareSendAttachment {
                file_path: sample_file.to_string_lossy().into_owned(),
                filename: "report.txt".to_string(),
            }],
            retry_event_ids: Vec::new(),
        },
        Some(vec![blossom.url.clone()]),
        Duration::from_millis(200),
        &move |phase, _, _| {
            phases_cb.lock().unwrap().push(phase.to_string());
        },
        &|| false,
    );
    assert_eq!(response.status, "sent", "unexpected response: {response:?}");
    assert!(
        !blossom.blobs.lock().unwrap().is_empty(),
        "attachment ciphertext must be replicated to Blossom"
    );
    {
        let recorded = phases.lock().unwrap();
        assert!(recorded.iter().any(|p| p == "uploading"));
        assert!(recorded.iter().any(|p| p == "sending"));
    }

    // Wire-level metadata privacy inspection (only frames published by share_send).
    let wire = relay.wire();
    let share_wire = &wire[wire_before..];
    let published_frames: Vec<(usize, serde_json::Value)> = share_wire
        .iter()
        .filter(|(_, frame)| frame.get(0).and_then(|v| v.as_str()) == Some("EVENT"))
        .cloned()
        .collect();
    assert!(
        !published_frames.is_empty(),
        "expected encrypted outer event on relay"
    );
    let identity_keys = [
        alice_owner.public_key().to_hex(),
        alice_device.public_key().to_hex(),
        bob_owner.public_key().to_hex(),
        bob_device.public_key().to_hex(),
    ];
    for (conn_id, frame) in &published_frames {
        // Send-only connection: never sends REQ and never AUTH with account/device identity.
        assert!(
            !wire
                .iter()
                .any(|(id, other)| id == conn_id && other[0] == "REQ"),
            "share_send must use a separate send-only connection"
        );
        let event_json = &frame[1];
        let event: Event = serde_json::from_value(event_json.clone()).expect("valid nostr event");
        assert_eq!(event.kind.as_u16() as u32, MESSAGE_EVENT_KIND);
        let mut tag_names: Vec<&str> = event
            .tags
            .iter()
            .filter_map(|tag| tag.as_slice().first().map(String::as_str))
            .collect();
        tag_names.sort_unstable();
        assert_eq!(
            tag_names,
            vec!["header", "v"],
            "message event must name nobody (only header and v tags)"
        );
        assert!(
            !identity_keys.contains(&event.pubkey.to_hex()),
            "outer event must not be signed by a public identity key"
        );

        // Deliver the published outer event to Bob and verify decryption.
        bob.handle_relay_event(event);
    }

    let bob_thread = bob
        .threads
        .get(&alice_owner.public_key().to_hex())
        .expect("bob thread from alice");
    let received = bob_thread
        .messages
        .iter()
        .find(|m| m.body == "direct from share sheet")
        .expect("bob decrypted share extension message");
    assert_eq!(received.attachments.len(), 1);
    assert_eq!(received.attachments[0].filename, "report.txt");

    // Resume Alice's suspended AppCore, verify reload + follow-up ratchet continuity.
    alice.handle_action(AppAction::AppForegrounded);
    let alice_thread = alice
        .threads
        .get(&bob_owner.public_key().to_hex())
        .expect("alice thread reloaded");
    let alice_sent = alice_thread
        .messages
        .iter()
        .find(|m| m.body == "direct from share sheet")
        .expect("alice reloaded share extension message");
    assert_eq!(alice_sent.delivery, DeliveryState::Sent);

    alice.pending_relay_publishes.clear();
    alice.handle_action(AppAction::SendMessage {
        chat_id: bob_owner.public_key().to_hex(),
        text: "follow-up from main app".to_string(),
    });
    let followup_events = pending_events_with_kind(&alice, MESSAGE_EVENT_KIND);
    assert!(!followup_events.is_empty());
    for event in followup_events {
        bob.handle_relay_event(event);
    }
    assert!(
        bob.threads[&alice_owner.public_key().to_hex()]
            .messages
            .iter()
            .any(|m| m.body == "follow-up from main app"),
        "follow-up message after suspend/share/resume must decrypt cleanly on the same ratchet"
    );
}

#[test]
fn share_send_group_publishes_anonymous_sender_event_and_resumes_cleanly() {
    let relay = TestRelay::start();
    let _ = relay.wire();
    let (mut alice, alice_dir, alice_owner, alice_device, mut bob, _bob_dir, bob_owner, bob_device) =
        setup_paired_dm_cores("share-send-group", relay.url());

    // Create group from Alice and deliver its roster/bootstrap to Bob.
    alice.handle_action(AppAction::CreateGroup {
        name: "Share Group".to_string(),
        member_inputs: vec![bob_owner.public_key().to_hex()],
    });
    let group_id = alice.groups.keys().next().expect("created group").clone();
    let group_chat = group_chat_id(&group_id);
    for pending in alice
        .pending_relay_publishes
        .values()
        .cloned()
        .collect::<Vec<_>>()
    {
        if let Ok(event) = serde_json::from_str::<Event>(&pending.event_json) {
            bob.handle_relay_event(event);
        }
    }
    for event_id in alice
        .pending_relay_publishes
        .keys()
        .cloned()
        .collect::<Vec<_>>()
    {
        alice.forget_pending_relay_publish(&event_id);
    }
    alice.persist_best_effort();
    assert!(alice.prepare_for_suspend());
    let wire_before = relay.wire().len();

    let response = send_shared_content_with_options(
        ShareSendRequest {
            data_dir: alice_dir.path().to_string_lossy().into_owned(),
            owner_nsec: Some(alice_owner.secret_key().to_bech32().expect("owner nsec")),
            owner_pubkey_hex: alice_owner.public_key().to_hex(),
            device_nsec: alice_device.secret_key().to_bech32().expect("device nsec"),
            chat_ids: vec![group_chat.clone()],
            text: "group share direct".to_string(),
            attachments: Vec::new(),
            retry_event_ids: Vec::new(),
        },
        Some(Vec::new()),
        Duration::from_millis(200),
        &|_, _, _| {},
        &|| false,
    );
    assert_eq!(response.status, "sent", "unexpected response: {response:?}");

    let wire = relay.wire();
    let share_wire = &wire[wire_before..];
    let identity_keys = [
        alice_owner.public_key().to_hex(),
        alice_device.public_key().to_hex(),
        bob_owner.public_key().to_hex(),
        bob_device.public_key().to_hex(),
    ];
    let events: Vec<Event> = share_wire
        .iter()
        .filter(|(_, frame)| frame.get(0).and_then(|v| v.as_str()) == Some("EVENT"))
        .map(|(_, frame)| serde_json::from_value::<Event>(frame[1].clone()).expect("event"))
        .collect();
    assert!(!events.is_empty());
    for event in &events {
        assert_eq!(event.kind.as_u16() as u32, MESSAGE_EVENT_KIND);
        let mut tag_names: Vec<&str> = event
            .tags
            .iter()
            .filter_map(|tag| tag.as_slice().first().map(String::as_str))
            .collect();
        tag_names.sort_unstable();
        assert_eq!(tag_names, vec!["header", "v"]);
        assert!(!identity_keys.contains(&event.pubkey.to_hex()));
        bob.handle_relay_event(event.clone());
    }
    assert!(
        bob.threads
            .get(&group_chat)
            .is_some_and(|t| t.messages.iter().any(|m| m.body == "group share direct")),
        "bob should decrypt the Share Extension group message"
    );

    // Resume Alice and send a follow-up group message on the continued sender key chain.
    alice.handle_action(AppAction::AppForegrounded);
    assert!(alice.threads[&group_chat]
        .messages
        .iter()
        .any(|m| m.body == "group share direct" && m.delivery == DeliveryState::Sent));
    alice.pending_relay_publishes.clear();
    alice.handle_action(AppAction::SendMessage {
        chat_id: group_chat.clone(),
        text: "group follow-up".to_string(),
    });
    for pending in alice
        .pending_relay_publishes
        .values()
        .cloned()
        .collect::<Vec<_>>()
    {
        if let Ok(event) = serde_json::from_str::<Event>(&pending.event_json) {
            bob.handle_relay_event(event);
        }
    }
    assert!(bob.threads[&group_chat]
        .messages
        .iter()
        .any(|m| m.body == "group follow-up"));
}

#[test]
fn share_send_retry_event_ids_retries_without_duplicating_message() {
    let relay = TestRelay::start();
    let (
        mut alice,
        alice_dir,
        alice_owner,
        alice_device,
        mut bob,
        _bob_dir,
        bob_owner,
        _bob_device,
    ) = setup_paired_dm_cores("share-send-retry", "ws://127.0.0.1:9");

    assert!(alice.prepare_for_suspend());

    let first = send_shared_content_with_options(
        ShareSendRequest {
            data_dir: alice_dir.path().to_string_lossy().into_owned(),
            owner_nsec: Some(alice_owner.secret_key().to_bech32().expect("owner nsec")),
            owner_pubkey_hex: alice_owner.public_key().to_hex(),
            device_nsec: alice_device.secret_key().to_bech32().expect("device nsec"),
            chat_ids: vec![bob_owner.public_key().to_hex()],
            text: "retry once".to_string(),
            attachments: Vec::new(),
            retry_event_ids: Vec::new(),
        },
        Some(Vec::new()),
        Duration::from_millis(200),
        &|_, _, _| {},
        &|| false,
    );
    assert_eq!(first.status, "failed");
    assert!(!first.retry_event_ids.is_empty());

    // Switch stored relay URL to the live local relay and retry the exact event IDs.
    {
        let conn = open_database(alice_dir.path()).expect("open db");
        let guard = conn.lock().unwrap();
        let urls_json = serde_json::to_string(&vec![relay.url()]).unwrap();
        guard
            .execute(
                "UPDATE preferences SET nostr_relay_urls_json = ?1 WHERE id = 1",
                [urls_json],
            )
            .expect("update relay url");
    }

    let retry = send_shared_content_with_options(
        ShareSendRequest {
            data_dir: alice_dir.path().to_string_lossy().into_owned(),
            owner_nsec: Some(alice_owner.secret_key().to_bech32().expect("owner nsec")),
            owner_pubkey_hex: alice_owner.public_key().to_hex(),
            device_nsec: alice_device.secret_key().to_bech32().expect("device nsec"),
            chat_ids: vec![bob_owner.public_key().to_hex()],
            text: "retry once".to_string(),
            attachments: Vec::new(),
            retry_event_ids: first.retry_event_ids,
        },
        Some(Vec::new()),
        Duration::from_millis(200),
        &|_, _, _| {},
        &|| false,
    );
    assert_eq!(retry.status, "sent", "retry failed: {retry:?}");

    alice.handle_action(AppAction::AppForegrounded);
    let matching: Vec<_> = alice.threads[&bob_owner.public_key().to_hex()]
        .messages
        .iter()
        .filter(|m| m.body == "retry once")
        .collect();
    assert_eq!(matching.len(), 1, "retry must not duplicate the message");
    assert_eq!(matching[0].delivery, DeliveryState::Sent);

    for raw in relay.events() {
        let event: Event = serde_json::from_value(raw).expect("valid relay event");
        bob.handle_relay_event(event);
    }
    let bob_matching: Vec<_> = bob.threads[&alice_owner.public_key().to_hex()]
        .messages
        .iter()
        .filter(|m| m.body == "retry once")
        .collect();
    assert_eq!(bob_matching.len(), 1);
}

#[test]
fn share_send_cleans_up_staged_attachment_on_blossom_failure_without_committing_message() {
    let relay = TestRelay::start();
    let blossom = LocalBlossomServer::start(true);
    let (mut alice, alice_dir, alice_owner, alice_device, _bob, _bob_dir, bob_owner, _bob_device) =
        setup_paired_dm_cores("share-send-blossom-fail", relay.url());

    assert!(alice.prepare_for_suspend());

    let sample_file = alice_dir.path().join("photo.txt");
    std::fs::write(&sample_file, b"cannot upload while blossom rejects").expect("write file");

    let response = send_shared_content_with_options(
        ShareSendRequest {
            data_dir: alice_dir.path().to_string_lossy().into_owned(),
            owner_nsec: Some(alice_owner.secret_key().to_bech32().expect("owner nsec")),
            owner_pubkey_hex: alice_owner.public_key().to_hex(),
            device_nsec: alice_device.secret_key().to_bech32().expect("device nsec"),
            chat_ids: vec![bob_owner.public_key().to_hex()],
            text: "should not commit".to_string(),
            attachments: vec![ShareSendAttachment {
                file_path: sample_file.to_string_lossy().into_owned(),
                filename: "photo.txt".to_string(),
            }],
            retry_event_ids: Vec::new(),
        },
        Some(vec![blossom.url.clone()]),
        Duration::from_millis(200),
        &|_, _, _| {},
        &|| false,
    );
    assert_eq!(response.status, "failed");
    assert!(response.retry_event_ids.is_empty());

    alice.handle_action(AppAction::AppForegrounded);
    assert!(
        !alice.threads[&bob_owner.public_key().to_hex()]
            .messages
            .iter()
            .any(|m| m.body == "should not commit"),
        "failed Blossom upload must not commit a chat message"
    );
}

#[test]
fn silent_push_while_suspended_reloads_share_extension_write_without_clobbering_ratchet() {
    let relay = TestRelay::start();
    let (mut alice, alice_dir, alice_owner, alice_device, mut bob, _bob_dir, bob_owner, _bob_device) =
        setup_paired_dm_cores("share-send-silent-push", relay.url());

    // Suspend Alice's main core (releases active-core.lock).
    assert!(alice.prepare_for_suspend());
    assert!(alice.suspended);
    assert!(alice.active_core_lock.is_none());

    // Share Extension sends a message while Alice is suspended, advancing the
    // ratchet in SQLite and bumping external_write_version.
    let response = send_shared_content_with_options(
        ShareSendRequest {
            data_dir: alice_dir.path().to_string_lossy().into_owned(),
            owner_nsec: Some(alice_owner.secret_key().to_bech32().expect("owner nsec")),
            owner_pubkey_hex: alice_owner.public_key().to_hex(),
            device_nsec: alice_device.secret_key().to_bech32().expect("device nsec"),
            chat_ids: vec![bob_owner.public_key().to_hex()],
            text: "sent from share sheet before push".to_string(),
            attachments: Vec::new(),
            retry_event_ids: Vec::new(),
        },
        None,
        Duration::from_secs(5),
        &|_, _, _| {},
        &|| false,
    );
    assert_eq!(response.status, "sent", "error={:?}", response.error);

    // Deliver the Share Extension's outer event to Bob, then have Bob reply.
    for raw in relay.events() {
        if let Ok(event) = serde_json::from_value::<Event>(raw) {
            if event.kind.as_u16() as u32 == MESSAGE_EVENT_KIND {
                bob.handle_relay_event(event);
            }
        }
    }
    assert!(
        bob.threads[&alice_owner.public_key().to_hex()]
            .messages
            .iter()
            .any(|m| m.body == "sent from share sheet before push"),
        "bob should decrypt share extension message"
    );

    bob.pending_relay_publishes.clear();
    bob.handle_action(AppAction::SendMessage {
        chat_id: alice_owner.public_key().to_hex(),
        text: "bob reply over silent push".to_string(),
    });
    let bob_reply_event = pending_events_with_kind(&bob, MESSAGE_EVENT_KIND)
        .into_iter()
        .next()
        .expect("bob reply outer event");
    let push_payload = serde_json::json!({ "event": bob_reply_event }).to_string();

    // Deliver Bob's reply to Alice as a silent push while Alice is STILL suspended.
    alice.ingest_mobile_push_payload(&push_payload);
    assert!(
        alice.suspended,
        "non-call silent push must keep core suspended"
    );
    assert!(
        alice.active_core_lock.is_none(),
        "non-call silent push must release active-core.lock before returning"
    );
    assert!(
        alice.device_sync.is_none(),
        "reloading during a suspended silent push must not start background FIPS"
    );

    // Both the Share Extension message and Bob's silent-push reply must be present.
    let alice_messages = &alice.threads[&bob_owner.public_key().to_hex()].messages;
    assert!(
        alice_messages
            .iter()
            .any(|m| m.body == "sent from share sheet before push"),
        "silent push must preserve Share Extension message"
    );
    assert!(
        alice_messages
            .iter()
            .any(|m| m.body == "bob reply over silent push"),
        "silent push must decrypt and persist Bob's reply"
    );

    // Foreground Alice and send a follow-up message to confirm ratchet continuity.
    alice.handle_action(AppAction::AppForegrounded);
    assert!(!alice.suspended);
    alice.pending_relay_publishes.clear();
    alice.handle_action(AppAction::SendMessage {
        chat_id: bob_owner.public_key().to_hex(),
        text: "after silent push".to_string(),
    });
    for event in pending_events_with_kind(&alice, MESSAGE_EVENT_KIND) {
        bob.handle_relay_event(event);
    }
    assert!(
        bob.threads[&alice_owner.public_key().to_hex()]
            .messages
            .iter()
            .any(|m| m.body == "after silent push"),
        "follow-up message after suspended silent push must decrypt cleanly"
    );
}

#[test]
fn open_lookup_connection_configures_busy_timeout() {
    let relay = TestRelay::start();
    let (alice, alice_dir, _, _, _, _, _, _) =
        setup_paired_dm_cores("lookup-busy-timeout", relay.url());
    drop(alice);
    let conn = crate::core::mobile_push::open_lookup_connection(
        &alice_dir.path().to_string_lossy(),
    )
    .expect("open lookup connection");
    let timeout_ms: i64 = conn
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .expect("read busy_timeout");
    assert!(
        timeout_ms >= 500,
        "lookup connection must configure busy_timeout to tolerate concurrent commits, got {timeout_ms}ms"
    );
}
