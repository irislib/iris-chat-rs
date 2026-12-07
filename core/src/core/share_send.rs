use super::attachment_upload::{
    blossom_servers_from_config, bounded_servers, prepare_outgoing_attachments,
    replicate_tree_with_hooks, upload_files_locally_with_servers, AttachmentChunkStore,
    ATTACHMENT_DEFAULT_BUDGET, PHOTO_METADATA_ERROR, VIDEO_METADATA_ERROR,
};
use super::persistence::apply_persisted_preferences;
use super::publishing_identity::roster_membership;
use super::*;
use hashtree_core::{nhash_decode, Hash};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

mod encrypt;
mod publish;

use encrypt::{
    encrypt_and_store_direct_message, encrypt_and_store_group_message, SharePrivacyContext,
};
use publish::{publish_share_outbox, retry_pending_share_events};

const SHARE_SEND_LOCK_WAIT: Duration = Duration::from_millis(1500);
const SHARE_SEND_MAX_BODY_BYTES: usize = 32 * 1024;
const SHARE_SEND_BLOSSOM_TIMEOUT: Duration = Duration::from_secs(20);
const SHARE_SEND_RELAY_CONCURRENCY: usize = 4;
const SHARE_SEND_RUNTIME_STACK_BYTES: usize = 4 * 1024 * 1024;
const SHARE_SEND_CANCELLED_ERROR: &str = "Share send cancelled";

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ShareSendAttachment {
    pub file_path: String,
    pub filename: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ShareSendRequest {
    pub data_dir: String,
    pub owner_nsec: Option<String>,
    pub owner_pubkey_hex: String,
    pub device_nsec: String,
    #[serde(default)]
    pub chat_ids: Vec<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<ShareSendAttachment>,
    #[serde(default)]
    pub retry_event_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ShareSendResponse {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retry_event_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_chat_id: Option<String>,
}

impl ShareSendResponse {
    fn sent(active_chat_id: Option<String>) -> Self {
        Self {
            status: "sent".to_string(),
            error: None,
            retry_event_ids: Vec::new(),
            active_chat_id,
        }
    }

    fn app_active() -> Self {
        Self {
            status: "app_active".to_string(),
            error: None,
            retry_event_ids: Vec::new(),
            active_chat_id: None,
        }
    }

    fn cancelled(retry_event_ids: Vec<String>) -> Self {
        Self {
            status: "cancelled".to_string(),
            error: None,
            retry_event_ids,
            active_chat_id: None,
        }
    }

    fn failed(message: impl Into<String>, retry_event_ids: Vec<String>) -> Self {
        Self {
            status: "failed".to_string(),
            error: Some(message.into()),
            retry_event_ids,
            active_chat_id: None,
        }
    }
}

pub(crate) fn send_shared_content(
    request: ShareSendRequest,
    on_progress: &(dyn Fn(&str, u64, u64) + Send + Sync),
    is_cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> ShareSendResponse {
    send_shared_content_with_options(
        request,
        None,
        SHARE_SEND_LOCK_WAIT,
        on_progress,
        is_cancelled,
    )
}

pub(crate) fn send_shared_content_with_options(
    request: ShareSendRequest,
    blossom_servers_override: Option<Vec<String>>,
    lock_wait: Duration,
    on_progress: &(dyn Fn(&str, u64, u64) + Send + Sync),
    is_cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> ShareSendResponse {
    if is_cancelled() {
        return ShareSendResponse::cancelled(request.retry_event_ids);
    }
    let data_dir_raw = request.data_dir.trim();
    if data_dir_raw.is_empty() {
        return ShareSendResponse::failed("Open Iris Chat to sign in first.", Vec::new());
    }
    let data_dir = PathBuf::from(data_dir_raw);

    let (owner_pubkey, owner_keys, device_keys) = match parse_share_keys(&request) {
        Ok(keys) => keys,
        Err(error) => return ShareSendResponse::failed(error.to_string(), Vec::new()),
    };

    let _active_lock =
        match ActiveCoreLock::acquire_with_timeout(&data_dir, lock_wait, is_cancelled) {
            Ok(Some(lock)) => lock,
            Ok(None) if is_cancelled() => {
                return ShareSendResponse::cancelled(request.retry_event_ids)
            }
            Ok(None) => return ShareSendResponse::app_active(),
            Err(error) => return ShareSendResponse::failed(error.to_string(), Vec::new()),
        };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .thread_stack_size(SHARE_SEND_RUNTIME_STACK_BYTES)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return ShareSendResponse::failed(error.to_string(), Vec::new()),
    };

    let mut app_store = match open_database(&data_dir).map(AppStore::new) {
        Ok(store) => store,
        Err(error) => return ShareSendResponse::failed(error.to_string(), Vec::new()),
    };
    if let Err(error) = app_store.bind_account(owner_pubkey) {
        return ShareSendResponse::failed(error.to_string(), Vec::new());
    }
    let persisted = match app_store.load_state() {
        Ok(Some(state)) => state,
        Ok(None) => {
            return ShareSendResponse::failed("Open Iris Chat to sign in first.", Vec::new())
        }
        Err(error) => return ShareSendResponse::failed(error.to_string(), Vec::new()),
    };

    let mut preferences = PreferencesSnapshot::default();
    apply_persisted_preferences(&mut preferences, &persisted.preferences);
    let owner_hex = owner_pubkey.to_hex();
    let device_pubkey = device_keys.public_key();
    let device_hex = device_pubkey.to_hex();

    if let Err(message) =
        ensure_device_authorized(&persisted, owner_keys.as_ref(), &owner_hex, &device_hex)
    {
        return ShareSendResponse::failed(message, Vec::new());
    }

    let relay_urls = relay_urls_from_strings(&preferences.nostr_relay_urls);

    if !request.retry_event_ids.is_empty() {
        return retry_pending_share_events(
            &runtime,
            &mut app_store,
            &owner_hex,
            &relay_urls,
            &request.retry_event_ids,
            on_progress,
            is_cancelled,
        );
    }

    let groups: BTreeMap<String, GroupSnapshot> = persisted
        .groups
        .iter()
        .cloned()
        .map(|group| (group.group_id.clone(), group))
        .collect();
    let mut threads: BTreeMap<String, ThreadRecord> = persisted
        .threads
        .iter()
        .map(|thread| {
            let updated_at_secs = thread.updated_at_secs.max(
                thread
                    .messages
                    .iter()
                    .map(|message| message.created_at_secs)
                    .max()
                    .unwrap_or(0),
            );
            (
                thread.chat_id.clone(),
                ThreadRecord {
                    chat_id: thread.chat_id.clone(),
                    unread_count: thread.unread_count,
                    updated_at_secs,
                    messages: thread
                        .messages
                        .iter()
                        .map(chats::chat_message_from_persisted)
                        .collect(),
                    draft: thread.draft.clone(),
                },
            )
        })
        .collect();
    let chat_deletions = app_store.load_chat_deletions().unwrap_or_default();

    let targets = match normalize_target_chats(
        &request.chat_ids,
        &groups,
        &threads,
        &preferences,
        owner_pubkey,
    ) {
        Ok(targets) => targets,
        Err(message) => return ShareSendResponse::failed(message, Vec::new()),
    };

    let has_sibling_devices = persisted
        .app_keys
        .iter()
        .find(|entry| entry.owner_pubkey_hex == owner_hex)
        .is_some_and(|entry| {
            entry
                .devices
                .iter()
                .any(|device| !device.identity_pubkey_hex.eq_ignore_ascii_case(&device_hex))
        });
    let needs_remote_delivery =
        has_sibling_devices || targets.iter().any(|chat_id| chat_id != &owner_hex);

    if needs_remote_delivery && relay_urls.is_empty() {
        return ShareSendResponse::failed("No message servers configured.", Vec::new());
    }

    let trimmed_text = request.text.trim();
    if trimmed_text.is_empty() && request.attachments.is_empty() {
        return ShareSendResponse::failed("Nothing to send.", Vec::new());
    }

    // Load ProtocolEngine before uploading attachments so we fail fast on
    // invalid session state without wasting bandwidth.
    let storage = Arc::new(SqliteStorageAdapter::new(
        app_store.shared(),
        owner_hex.clone(),
        device_hex.clone(),
    )) as Arc<dyn StorageAdapter>;
    let mut protocol_engine = match ProtocolEngine::load_or_create_for_local_device(
        storage.clone(),
        owner_pubkey,
        &device_keys,
    ) {
        Ok(engine) => engine,
        Err(error) => return ShareSendResponse::failed(error.to_string(), Vec::new()),
    };
    if let Some(owner_keys) = owner_keys.as_ref() {
        if let Err(error) = protocol_engine.authenticate_local_owner_for_sending(owner_keys) {
            return ShareSendResponse::failed(error.to_string(), Vec::new());
        }
    }
    for app_keys in &persisted.app_keys {
        if let Ok(owner) = PublicKey::parse(&app_keys.owner_pubkey_hex) {
            let ndr_keys = known_app_keys_to_ndr(app_keys);
            if owner == owner_pubkey {
                if let Some(owner_keys) = owner_keys.as_ref() {
                    if let Ok(event) = load_or_sign_local_app_keys(
                        storage.as_ref(),
                        &ndr_keys,
                        app_keys.created_at_secs,
                        owner_keys,
                    ) {
                        let _ = protocol_engine.ingest_app_keys_event(&event);
                        continue;
                    }
                }
            }
            let _ =
                protocol_engine.ingest_app_keys_snapshot(owner, ndr_keys, app_keys.created_at_secs);
        }
    }

    // Step 1: Prepare & upload attachments (if any) before creating messages.
    let mut attachment_store: Option<Arc<AttachmentChunkStore>> = None;
    let mut staged_roots: Vec<Hash> = Vec::new();
    let final_wire_text = if !request.attachments.is_empty() {
        let outgoing: Vec<OutgoingAttachment> = request
            .attachments
            .iter()
            .map(|item| OutgoingAttachment {
                file_path: item.file_path.clone(),
                filename: item.filename.clone(),
            })
            .collect();
        let prepared = match prepare_outgoing_attachments(&outgoing) {
            Ok(prepared) => prepared,
            Err(message) => return ShareSendResponse::failed(message, Vec::new()),
        };
        let total_bytes: u64 = prepared.iter().map(|item| item.size_bytes).sum();
        let blossom_servers = blossom_servers_override
            .map(|servers| bounded_servers(&servers))
            .unwrap_or_else(|| bounded_servers(&blossom_servers_from_config().1));

        let store = match open_share_attachment_store(&data_dir, &owner_hex, &blossom_servers) {
            Ok(store) => store,
            Err(error) => return ShareSendResponse::failed(error.to_string(), Vec::new()),
        };
        on_progress("uploading", 0, total_bytes.max(1));

        let uploaded = match runtime.block_on(upload_and_replicate_attachments(
            store.clone(),
            &prepared,
            &blossom_servers,
            owner_keys.as_ref().unwrap_or(&device_keys),
            needs_remote_delivery,
            total_bytes,
            on_progress,
            is_cancelled,
        )) {
            Ok(result) => result,
            Err(error) => {
                store.close();
                if is_cancelled() || error.to_string() == SHARE_SEND_CANCELLED_ERROR {
                    return ShareSendResponse::cancelled(Vec::new());
                }
                let raw = error.to_string();
                let message = if raw == PHOTO_METADATA_ERROR || raw == VIDEO_METADATA_ERROR {
                    raw
                } else {
                    "Couldn’t upload attachment. Check your connection and try again.".to_string()
                };
                return ShareSendResponse::failed(message, Vec::new());
            }
        };
        staged_roots = uploaded.roots;
        attachment_store = Some(store);
        format_attachment_links_message(trimmed_text, &uploaded.links)
    } else {
        trimmed_text.to_string()
    };

    if final_wire_text.len() > SHARE_SEND_MAX_BODY_BYTES {
        cleanup_staged_attachments(&attachment_store, &staged_roots);
        return ShareSendResponse::failed("Message is too large (32 KiB maximum).", Vec::new());
    }

    if is_cancelled() {
        cleanup_staged_attachments(&attachment_store, &staged_roots);
        return ShareSendResponse::cancelled(Vec::new());
    }

    on_progress("sending", 0, 0);

    let author_name = preferred_author_name(&persisted, &owner_hex);
    let author_picture_url = persisted
        .owner_profiles
        .get(&owner_hex)
        .and_then(|profile| profile.picture.clone());
    let privacy_ctx = SharePrivacyContext {
        owner_pubkey,
        device_pubkey,
        local_invite_pubkey_hex: protocol_engine
            .local_invite()
            .map(|invite| invite.inviter_ephemeral_public_key.to_string()),
        app_keys: &persisted.app_keys,
    };

    let active_chat_id = targets.first().cloned();
    let mut created_messages: Vec<(String, String)> = Vec::new();
    let mut queued_publishes: Vec<PendingRelayPublish> = Vec::new();
    let mut blocked_direct_targets = 0usize;

    for target_chat_id in &targets {
        let now_secs = chat_deletions
            .get(target_chat_id)
            .copied()
            .map(|deleted_at| deleted_at.saturating_add(1))
            .unwrap_or(0)
            .max(unix_now().get());
        let expires_at_secs = persisted
            .chat_message_ttl_seconds
            .get(target_chat_id)
            .map(|ttl| now_secs.saturating_add(*ttl));

        let send_outcome = if is_group_chat_id(target_chat_id) {
            encrypt_and_store_group_message(
                target_chat_id,
                &final_wire_text,
                now_secs,
                expires_at_secs,
                &author_name,
                &author_picture_url,
                owner_pubkey,
                &owner_hex,
                &groups,
                &mut threads,
                &mut app_store,
                &mut protocol_engine,
                &attachment_store,
                &staged_roots,
                &privacy_ctx,
                active_chat_id.as_deref(),
            )
        } else {
            encrypt_and_store_direct_message(
                target_chat_id,
                &final_wire_text,
                now_secs,
                expires_at_secs,
                &author_name,
                &author_picture_url,
                owner_pubkey,
                &owner_hex,
                &mut threads,
                &mut app_store,
                &mut protocol_engine,
                &attachment_store,
                &staged_roots,
                &privacy_ctx,
                active_chat_id.as_deref(),
            )
        };

        match send_outcome {
            Ok(outcome) => {
                created_messages.push((target_chat_id.clone(), outcome.message_id));
                if outcome.queued_without_session {
                    blocked_direct_targets += 1;
                }
                queued_publishes.extend(outcome.publishes);
            }
            Err(error) => {
                if created_messages.is_empty() {
                    cleanup_staged_attachments(&attachment_store, &staged_roots);
                } else if let Some(store) = &attachment_store {
                    store.close();
                }
                return ShareSendResponse::failed(error.to_string(), Vec::new());
            }
        }
    }

    if let Some(store) = &attachment_store {
        store.close();
    }

    if queued_publishes.is_empty() {
        if blocked_direct_targets > 0 {
            return ShareSendResponse::failed(
                "Open Iris Chat to finish setting up this chat.",
                Vec::new(),
            );
        }
        return ShareSendResponse::sent(active_chat_id);
    }

    let publish_response = publish_share_outbox(
        &runtime,
        &mut app_store,
        &relay_urls,
        queued_publishes,
        active_chat_id,
        on_progress,
        is_cancelled,
    );
    if publish_response.status == "sent" && blocked_direct_targets > 0 {
        return ShareSendResponse::failed(
            "Sent to ready chats. Open Iris Chat to finish setting up remaining chats.",
            Vec::new(),
        );
    }
    publish_response
}

fn load_or_sign_local_app_keys(
    storage: &dyn StorageAdapter,
    app_keys: &AppKeys,
    created_at: u64,
    owner_keys: &Keys,
) -> anyhow::Result<Event> {
    let owner = owner_keys.public_key();
    let cache_key = format!("appcore/nearby-identity-v1/{}", APP_KEYS_EVENT_KIND);
    if let Ok(Some(raw)) = storage.get(&cache_key) {
        if let Ok(cached) = serde_json::from_str::<Event>(&raw) {
            if cached.pubkey == owner
                && cached.created_at.as_secs() == created_at
                && !private_device_labels::obsolete_private_app_keys_event(&cached)
                && AppKeys::from_event(&cached)
                    .is_ok_and(|known| roster_membership(&known) == roster_membership(app_keys))
            {
                return Ok(cached);
            }
        }
    }
    let event = app_keys
        .get_event_at(owner, created_at)
        .sign_with_keys(owner_keys)?;
    let _ = storage.put(&cache_key, serde_json::to_string(&event)?);
    Ok(event)
}

fn parse_share_keys(request: &ShareSendRequest) -> anyhow::Result<(PublicKey, Option<Keys>, Keys)> {
    let owner_pubkey = parse_owner_input(&request.owner_pubkey_hex)?;
    let owner_keys = match request
        .owner_nsec
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(secret) => {
            let keys = Keys::parse(secret).map_err(|_| anyhow::anyhow!("Invalid secret key."))?;
            anyhow::ensure!(
                keys.public_key() == owner_pubkey,
                "Stored account key does not match."
            );
            Some(keys)
        }
        None => None,
    };
    let device_keys = Keys::parse(request.device_nsec.trim())
        .map_err(|_| anyhow::anyhow!("Invalid device key."))?;
    Ok((owner_pubkey, owner_keys, device_keys))
}

fn ensure_device_authorized(
    persisted: &PersistedState,
    owner_keys: Option<&Keys>,
    owner_hex: &str,
    device_hex: &str,
) -> Result<(), &'static str> {
    if matches!(
        persisted.authorization_state,
        Some(PersistedAuthorizationState::Revoked)
    ) {
        return Err("This device is no longer authorized.");
    }
    if owner_keys.is_some() {
        return Ok(());
    }
    if matches!(
        persisted.authorization_state,
        Some(PersistedAuthorizationState::Authorized)
    ) {
        return Ok(());
    }
    let listed = persisted
        .app_keys
        .iter()
        .find(|entry| entry.owner_pubkey_hex == owner_hex)
        .is_some_and(|entry| {
            entry
                .devices
                .iter()
                .any(|device| device.identity_pubkey_hex.eq_ignore_ascii_case(device_hex))
        });
    if listed {
        Ok(())
    } else {
        Err("Open Iris Chat to finish setting up this device.")
    }
}

fn normalize_target_chats(
    chat_ids: &[String],
    groups: &BTreeMap<String, GroupSnapshot>,
    threads: &BTreeMap<String, ThreadRecord>,
    preferences: &PreferencesSnapshot,
    owner_pubkey: PublicKey,
) -> Result<Vec<String>, &'static str> {
    let local_owner = NdrOwnerPubkey::from_bytes(owner_pubkey.to_bytes());
    let mut normalized = Vec::new();
    for raw in chat_ids {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resolved = if trimmed == "iris:note-to-self" {
            owner_pubkey.to_hex()
        } else if is_group_chat_id(trimmed) {
            let Some(group_id) = parse_group_id_from_chat_id(trimmed) else {
                return Err("Invalid chat.");
            };
            let canonical = group_chat_id(&group_id);
            let Some(group) = groups.get(&group_id) else {
                if !threads.contains_key(&canonical) {
                    return Err("Chat could not be found.");
                }
                return Err("You are no longer in this group.");
            };
            if !group.members.contains(&local_owner) {
                return Err("You are no longer in this group.");
            }
            canonical
        } else {
            let Ok((peer_hex, _)) = parse_peer_input(trimmed) else {
                return Err("Invalid chat.");
            };
            if preferences
                .blocked_owner_pubkeys
                .iter()
                .any(|blocked| blocked == &peer_hex)
            {
                return Err("User is blocked.");
            }
            peer_hex
        };
        if !normalized.contains(&resolved) {
            normalized.push(resolved);
        }
    }
    if normalized.is_empty() {
        return Err("Choose at least one chat.");
    }
    Ok(normalized)
}

fn open_share_attachment_store(
    data_dir: &Path,
    owner_hex: &str,
    blossom_servers: &[String],
) -> anyhow::Result<Arc<AttachmentChunkStore>> {
    let store =
        AttachmentChunkStore::open(&data_dir.join("attachments"), ATTACHMENT_DEFAULT_BUDGET)?;
    store.bind_owner(owner_hex)?;
    store.configure_pending(blossom_servers)?;
    Ok(store)
}

struct UploadedShareAttachments {
    links: Vec<(String, String)>,
    roots: Vec<Hash>,
}

#[allow(clippy::too_many_arguments)]
async fn upload_and_replicate_attachments(
    store: Arc<AttachmentChunkStore>,
    prepared: &[super::attachment_upload::PreparedOutgoingAttachment],
    blossom_servers: &[String],
    upload_keys: &Keys,
    require_remote_replication: bool,
    total_bytes: u64,
    on_progress: &(dyn Fn(&str, u64, u64) + Send + Sync),
    is_cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> anyhow::Result<UploadedShareAttachments> {
    if is_cancelled() {
        anyhow::bail!(SHARE_SEND_CANCELLED_ERROR);
    }
    let local_bytes = Arc::new(AtomicU64::new(0));
    let links = upload_files_locally_with_servers(
        store.clone(),
        prepared,
        blossom_servers,
        Some(local_bytes),
    )
    .await?;

    let mut roots = Vec::with_capacity(links.len());
    for (nhash, _) in &links {
        roots.push(nhash_decode(nhash)?.hash);
    }

    if is_cancelled() {
        for root in &roots {
            let _ = store.resolve_staged(root, false);
        }
        anyhow::bail!(SHARE_SEND_CANCELLED_ERROR);
    }

    if !require_remote_replication || blossom_servers.is_empty() {
        on_progress("uploading", total_bytes.max(1), total_bytes.max(1));
        return Ok(UploadedShareAttachments { links, roots });
    }

    let client = reqwest::Client::builder()
        .timeout(SHARE_SEND_BLOSSOM_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let uploaded_bytes = Arc::new(AtomicU64::new(0));
    let total = total_bytes.max(1);

    for root in &roots {
        if is_cancelled() {
            for staged_root in &roots {
                let _ = store.resolve_staged(staged_root, false);
            }
            anyhow::bail!(SHARE_SEND_CANCELLED_ERROR);
        }
        let mut replicated = false;
        let mut last_error: Option<anyhow::Error> = None;
        for server in blossom_servers {
            if is_cancelled() {
                break;
            }
            let counter = uploaded_bytes.clone();
            let block_cb = |bytes: u64| {
                let next = counter
                    .fetch_add(bytes, Ordering::Relaxed)
                    .saturating_add(bytes);
                on_progress("uploading", next.min(total), total);
            };
            match replicate_tree_with_hooks(
                &store,
                &client,
                upload_keys,
                *root,
                server,
                Some(&block_cb),
                Some(is_cancelled),
            )
            .await
            {
                Ok(()) => {
                    replicated = true;
                    break;
                }
                Err(error) => {
                    last_error = Some(error);
                }
            }
        }
        if !replicated {
            for staged_root in &roots {
                let _ = store.resolve_staged(staged_root, false);
            }
            if is_cancelled() {
                anyhow::bail!(SHARE_SEND_CANCELLED_ERROR);
            }
            return Err(last_error.unwrap_or_else(|| anyhow::anyhow!("attachment upload failed")));
        }
    }

    on_progress("uploading", total, total);
    Ok(UploadedShareAttachments { links, roots })
}

fn cleanup_staged_attachments(store: &Option<Arc<AttachmentChunkStore>>, roots: &[Hash]) {
    if let Some(store) = store {
        for root in roots {
            let _ = store.resolve_staged(root, false);
        }
        store.close();
    }
}

fn preferred_author_name(persisted: &PersistedState, owner_hex: &str) -> String {
    persisted
        .owner_profiles
        .get(owner_hex)
        .and_then(|profile| {
            profile
                .display_name
                .as_deref()
                .or(profile.name.as_deref())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| "me".to_string())
}
