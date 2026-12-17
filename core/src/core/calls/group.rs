//! Live privacy-preserving IC04 group calls (`PORT_V4 = 39513`).
//!
//! Metadata privacy boundary:
//! - Fresh ephemeral secp256k1 FIPS identity per call (`Keys::generate()`) bound on an
//!   isolated `FipsEndpoint` with `nostr.enabled = false`, `nostr.advertise = false`,
//!   `local.enabled = false`, `lan.enabled = false`. Never reuses account or device keys.
//! - Group call signaling (`GROUP_CALL_SIGNAL_KIND = 25051`) travels exclusively inside
//!   authenticated group sender-key ratchets with `["expiration", ...]` and ZERO `p` tags,
//!   and is never persisted into chat history.
//! - Roster revocation immediately rotates the SFrame sender epoch and kicks removed members.
use super::group_signal::{
    ephemeral_compressed_peer_from_keys, generate_call_id,
};
pub(in crate::core) use super::group_signal::{
    build_group_call_fips_config, build_group_call_signal_tags, canonical_compressed_peer,
    encode_group_call_signal, parse_group_call_signal, GROUP_CALL_SIGNAL_KIND,
};
use super::*;
use crate::call_audio::is_dtx_packet;
use crate::core::calls::v4::{
    crypto::hex_encode,
    session::{GroupCallConfig, GroupCallEvent, GroupCallOutbox, GroupCallSession},
    topology::{CallTopologyMode, ListenerRouteOptions},
    wire::{PORT_V4, TRACK_AUDIO},
};
use crate::state::{ActiveGroupCallSnapshot, GroupCallParticipantSnapshot, GroupCallSnapshot};
use crate::update_announcements::websocket_seed_urls;
use std::collections::BTreeSet;

pub(crate) struct GroupCallEndpointHandle(pub(crate) Arc<fips_core::FipsEndpoint>);

impl std::fmt::Debug for GroupCallEndpointHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GroupCallEndpointHandle")
    }
}

const GROUP_CALL_NOTICE_STALE_SECS: u64 = 95;
const GROUP_CALL_TICK_MS: u64 = 1500;

#[derive(Clone, Debug)]
struct RemoteGroupCallParticipant {
    owner_pubkey_hex: String,
    ephemeral_peer: String,
    video: bool,
    screen: bool,
    muted: bool,
    last_seen_secs: u64,
}

#[derive(Clone, Debug)]
struct ActiveGroupCallNotice {
    group_id: String,
    call_id: String,
    participants: BTreeMap<String, RemoteGroupCallParticipant>,
}

pub(in crate::core) struct ActiveGroupCall {
    pub(super) group_id: String,
    pub(super) chat_id: String,
    pub(super) call_id: String,
    pub(super) local_ephemeral_peer: String,
    pub(super) session: GroupCallSession,
    pub(super) member_by_peer: BTreeMap<String, String>,
    pub(super) peer_by_member: BTreeMap<String, String>,
    pub(super) video: bool,
    pub(super) screen: bool,
    pub(super) muted: bool,
    pub(super) started_at_secs: u64,
    pub(super) endpoint: Option<Arc<fips_core::FipsEndpoint>>,
    pub(super) send_tx: Option<Sender<GroupCallOutbox>>,
    pub(super) tasks: Vec<tokio::task::JoinHandle<()>>,
}

#[derive(Default)]
pub(in crate::core) struct GroupCallRuntime {
    pub(super) active: Option<ActiveGroupCall>,
    notices: BTreeMap<String, ActiveGroupCallNotice>,
}

fn is_mobile_platform() -> bool {
    cfg!(any(target_os = "ios", target_os = "android"))
}

impl AppCore {
    pub(in crate::core) fn join_group_call(&mut self, chat_id: &str, video: bool) {
        if self.calls.active.is_some() {
            self.report_group_call_error("End your current call first.");
            return;
        }
        if !self.can_use_chats() {
            self.report_group_call_error("Sign in to call.");
            return;
        }
        if video && !self.preferences.video_calls_enabled {
            self.report_group_call_error("Turn on video calls in Settings.");
            return;
        }
        if !video && !self.preferences.voice_calls_enabled {
            self.report_group_call_error("Turn on voice calls in Settings.");
            return;
        }
        if self.is_removed_from_group(chat_id) {
            self.report_group_call_error("You are no longer in this group.");
            return;
        }
        let Some(group_id) = parse_group_id_from_chat_id(chat_id) else {
            self.report_group_call_error("Open a group chat to start a group call.");
            return;
        };
        if !self.groups.contains_key(&group_id) {
            self.report_group_call_error("Group was not found.");
            return;
        }
        if self
            .calls
            .group
            .active
            .as_ref()
            .is_some_and(|g| g.group_id == group_id)
        {
            self.sync_group_call_snapshots();
            self.emit_state();
            return;
        }
        if self.calls.group.active.is_some() {
            self.leave_group_call();
        }

        let now_secs = unix_now().get();
        let now_ms = unix_now_ms();
        self.prune_stale_group_call_notices(now_secs);

        let call_id = self
            .calls
            .group
            .notices
            .get(&group_id)
            .map(|n| n.call_id.clone())
            .unwrap_or_else(generate_call_id);

        // Fresh ephemeral FIPS identity per call: completely unlinked from account/device keys!
        let ephemeral_keys = Keys::generate();
        let Some(local_ephemeral_peer) = ephemeral_compressed_peer_from_keys(&ephemeral_keys) else {
            self.report_group_call_error("Could not start group call.");
            return;
        };
        let Ok(local_secret): Result<[u8; 32], _> =
            ephemeral_keys.secret_key().as_secret_bytes().try_into()
        else {
            self.report_group_call_error("Could not start group call.");
            return;
        };
        let mobile = is_mobile_platform();
        let cfg = GroupCallConfig {
            room_id: call_id.clone(),
            local_peer: local_ephemeral_peer.clone(),
            local_secret,
            mobile,
            background: !self.app_in_foreground,
            uplink_kbps: if mobile { 4_000 } else { 25_000 },
            max_fanout: if mobile { 0 } else { 32 },
            max_video_decoders: if mobile { 4 } else { 9 },
            route_options: ListenerRouteOptions::default(),
            max_safe_mesh_peers: 12,
        };
        let Some(mut session) = GroupCallSession::new(cfg) else {
            self.report_group_call_error("Could not initialize group call session.");
            return;
        };

        let mut member_by_peer = BTreeMap::new();
        let mut peer_by_member = BTreeMap::new();
        if let Some(notice) = self.calls.group.notices.get(&group_id).cloned() {
            if notice.call_id == call_id {
                for p in notice.participants.values() {
                    if self.is_owner_group_member(&group_id, &p.owner_pubkey_hex)
                        && !self.is_owner_blocked(&p.owner_pubkey_hex)
                    {
                        let _ = session.admit_member(&p.ephemeral_peer, p.video, p.screen, now_ms);
                        member_by_peer
                            .insert(p.ephemeral_peer.clone(), p.owner_pubkey_hex.clone());
                        peer_by_member
                            .insert(p.owner_pubkey_hex.clone(), p.ephemeral_peer.clone());
                    }
                }
            }
        }

        let active = ActiveGroupCall {
            group_id: group_id.clone(),
            chat_id: chat_id.to_string(),
            call_id: call_id.clone(),
            local_ephemeral_peer: local_ephemeral_peer.clone(),
            session,
            member_by_peer,
            peer_by_member,
            video,
            screen: false,
            muted: false,
            started_at_secs: now_secs,
            endpoint: None,
            send_tx: None,
            tasks: Vec::new(),
        };
        self.calls.group.active = Some(active);

        self.spawn_group_call_transport(call_id.clone(), ephemeral_keys);
        self.send_local_group_call_signal("join");
        self.schedule_group_call_tick(&call_id);
        self.sync_group_call_snapshots();
        self.emit_state();
    }

    pub(in crate::core) fn leave_group_call(&mut self) {
        let Some(mut active) = self.calls.group.active.take() else {
            return;
        };
        if let Some(signal) = encode_group_call_signal(
            "leave",
            &active.call_id,
            &active.local_ephemeral_peer,
            false,
            false,
            true,
        ) {
            let tags = build_group_call_signal_tags(unix_now().get());
            self.send_group_event(
                &active.chat_id,
                GROUP_CALL_SIGNAL_KIND,
                &signal,
                tags,
                None,
            );
        }
        if let Some(tx) = &active.send_tx {
            for pkt in active.session.close_packets() {
                let _ = tx.try_send(pkt);
            }
        }
        for handle in active.tasks.drain(..) {
            handle.abort();
        }
        drop(active.endpoint.take());
        self.sync_group_call_snapshots();
        self.emit_state();
    }

    pub(in crate::core) fn set_group_call_muted(&mut self, muted: bool) {
        let Some(active) = self.calls.group.active.as_mut() else {
            return;
        };
        if active.muted == muted {
            return;
        }
        active.muted = muted;
        self.send_local_group_call_signal("state");
        self.sync_group_call_snapshots();
        self.emit_state();
    }

    pub(in crate::core) fn set_group_call_video(&mut self, enabled: bool) {
        if enabled && !self.preferences.video_calls_enabled {
            return;
        }
        let Some(active) = self.calls.group.active.as_mut() else {
            return;
        };
        if active.video == enabled {
            return;
        }
        active.video = enabled;
        self.send_local_group_call_signal("state");
        self.sync_group_call_snapshots();
        self.emit_state();
    }

    pub(in crate::core) fn set_group_call_focused_peer(&mut self, owner_pubkey_hex: Option<String>) {
        let now_ms = unix_now_ms();
        let outbox = {
            let Some(active) = self.calls.group.active.as_mut() else {
                return;
            };
            let peer = owner_pubkey_hex
                .as_deref()
                .and_then(|owner| active.peer_by_member.get(owner).cloned());
            active.session.set_focused_peer(peer, now_ms)
        };
        self.flush_group_call_outbox(outbox);
    }

    pub(in crate::core) fn set_group_call_background(&mut self, background: bool) {
        let now_ms = unix_now_ms();
        let mobile = is_mobile_platform();
        let outbox = {
            let Some(active) = self.calls.group.active.as_mut() else {
                return;
            };
            active.session.update_local_capability(
                mobile,
                background,
                if mobile { 4_000 } else { 25_000 },
                if mobile || background { 0 } else { 32 },
                now_ms,
            )
        };
        self.flush_group_call_outbox(outbox);
    }

    pub(in crate::core) fn send_group_call_media(
        &mut self,
        track_id: u8,
        timestamp_us: u64,
        key_frame: bool,
        discardable: bool,
        data: Vec<u8>,
    ) {
        if track_id == TRACK_AUDIO && is_dtx_packet(&data) {
            return;
        }
        let now_ms = unix_now_ms();
        let outbox = {
            let Some(active) = self.calls.group.active.as_mut() else {
                return;
            };
            if track_id == TRACK_AUDIO && active.muted {
                return;
            }
            active.session.send_media_frame(
                track_id,
                &data,
                timestamp_us,
                key_frame,
                discardable,
                now_ms,
            )
        };
        self.flush_group_call_outbox(outbox);
    }

    pub(in crate::core) fn handle_group_call_signal(
        &mut self,
        chat_id: &str,
        sender_owner: PublicKey,
        content: &str,
        expires_at_secs: Option<u64>,
    ) {
        let now_secs = unix_now().get();
        if expires_at_secs.is_some_and(|exp| exp <= now_secs) {
            return;
        }
        let Some(group_id) = parse_group_id_from_chat_id(chat_id) else {
            return;
        };
        let sender_hex = sender_owner.to_hex();
        if self.is_owner_blocked(&sender_hex) || !self.is_owner_group_member(&group_id, &sender_hex)
        {
            return;
        }
        if self
            .logged_in
            .as_ref()
            .is_some_and(|local| local.owner_pubkey == sender_owner)
        {
            return;
        }
        let Some(signal) = parse_group_call_signal(content) else {
            return;
        };

        self.prune_stale_group_call_notices(now_secs);
        if signal.t == "leave" {
            if let Some(notice) = self.calls.group.notices.get_mut(&group_id) {
                if notice.call_id == signal.call_id {
                    notice.participants.remove(&sender_hex);
                    if notice.participants.is_empty() {
                        self.calls.group.notices.remove(&group_id);
                    }
                }
            }
        } else {
            let notice = self
                .calls
                .group
                .notices
                .entry(group_id.clone())
                .or_insert_with(|| ActiveGroupCallNotice {
                    group_id: group_id.clone(),
                    call_id: signal.call_id.clone(),
                    participants: BTreeMap::new(),
                });
            if notice.call_id != signal.call_id {
                notice.call_id = signal.call_id.clone();
                notice.participants.clear();
            }
            notice.participants.insert(
                sender_hex.clone(),
                RemoteGroupCallParticipant {
                    owner_pubkey_hex: sender_hex.clone(),
                    ephemeral_peer: signal.peer.clone(),
                    video: signal.video,
                    screen: signal.screen,
                    muted: signal.muted,
                    last_seen_secs: now_secs,
                },
            );
        }

        let now_ms = unix_now_ms();
        let mut outbox = Vec::new();
        let mut reply_state = false;
        if let Some(active) = self.calls.group.active.as_mut() {
            if active.group_id == group_id && active.call_id == signal.call_id {
                if signal.t == "leave" {
                    if let Some(old_peer) = active.peer_by_member.remove(&sender_hex) {
                        active.member_by_peer.remove(&old_peer);
                        outbox.extend(active.session.remove_member(&old_peer, now_ms));
                    }
                } else {
                    if let Some(prev_peer) = active.peer_by_member.get(&sender_hex).cloned() {
                        if prev_peer != signal.peer {
                            active.member_by_peer.remove(&prev_peer);
                            outbox.extend(active.session.remove_member(&prev_peer, now_ms));
                        }
                    }
                    active
                        .peer_by_member
                        .insert(sender_hex.clone(), signal.peer.clone());
                    active
                        .member_by_peer
                        .insert(signal.peer.clone(), sender_hex);
                    outbox.extend(active.session.admit_member(
                        &signal.peer,
                        signal.video,
                        signal.screen,
                        now_ms,
                    ));
                    if signal.t == "join" {
                        reply_state = true;
                    }
                }
            }
        }
        self.flush_group_call_outbox(outbox);
        if reply_state {
            self.send_local_group_call_signal("state");
        }
        self.sync_group_call_snapshots();
        self.emit_state();
    }

    pub(in crate::core) fn handle_group_call_roster_changed(
        &mut self,
        group_id: &str,
        members: &[NdrOwnerPubkey],
    ) {
        let allowed: BTreeSet<String> = members.iter().map(ToString::to_string).collect();
        if let Some(notice) = self.calls.group.notices.get_mut(group_id) {
            notice
                .participants
                .retain(|owner, _| allowed.contains(owner));
            if notice.participants.is_empty() {
                self.calls.group.notices.remove(group_id);
            }
        }

        let local_removed = self.logged_in.as_ref().is_some_and(|local| {
            !allowed.contains(&local.owner_pubkey.to_hex())
        });
        if local_removed
            && self
                .calls
                .group
                .active
                .as_ref()
                .is_some_and(|active| active.group_id == group_id)
        {
            self.leave_group_call();
            return;
        }

        let now_ms = unix_now_ms();
        let mut outbox = Vec::new();
        if let Some(active) = self.calls.group.active.as_mut() {
            if active.group_id == group_id {
                let revoked: Vec<(String, String)> = active
                    .peer_by_member
                    .iter()
                    .filter(|(owner, _)| !allowed.contains(*owner))
                    .map(|(o, p)| (o.clone(), p.clone()))
                    .collect();
                for (owner, peer) in revoked {
                    active.peer_by_member.remove(&owner);
                    active.member_by_peer.remove(&peer);
                    outbox.extend(active.session.remove_member(&peer, now_ms));
                }
            }
        }
        self.flush_group_call_outbox(outbox);
        self.sync_group_call_snapshots();
    }

    pub(in crate::core) fn handle_group_call_internal(&mut self, event: InternalEvent) {
        match event {
            InternalEvent::GroupCallTransportReady {
                call_id,
                endpoint,
                send_tx,
                tasks,
            } => self.handle_group_call_transport_ready(&call_id, endpoint, send_tx, tasks),
            InternalEvent::GroupCallPacket {
                call_id,
                source_peer_hex,
                data,
            } => self.handle_group_call_packet(&call_id, &source_peer_hex, &data),
            InternalEvent::GroupCallDirectPeers {
                call_id,
                direct_peers,
            } => self.handle_group_call_direct_peers(&call_id, direct_peers),
            InternalEvent::GroupCallTick { call_id } => self.group_call_tick(&call_id),
            _ => {}
        }
    }

    pub(in crate::core) fn handle_group_call_transport_ready(
        &mut self,
        call_id: &str,
        endpoint: GroupCallEndpointHandle,
        send_tx: Sender<GroupCallOutbox>,
        tasks: Vec<tokio::task::JoinHandle<()>>,
    ) {
        let Some(active) = self.calls.group.active.as_mut() else {
            for handle in tasks {
                handle.abort();
            }
            return;
        };
        if active.call_id != call_id {
            for handle in tasks {
                handle.abort();
            }
            return;
        }
        active.endpoint = Some(endpoint.0);
        active.send_tx = Some(send_tx);
        active.tasks = tasks;
    }

    pub(in crate::core) fn handle_group_call_packet(
        &mut self,
        call_id: &str,
        source_peer_hex: &str,
        data: &[u8],
    ) {
        let Some(peer) = canonical_compressed_peer(source_peer_hex) else {
            return;
        };
        let now_ms = unix_now_ms();
        let now = Clock::now();
        let (outbox, events) = {
            let Some(active) = self.calls.group.active.as_mut() else {
                return;
            };
            if active.call_id != call_id {
                return;
            }
            let outbox = active.session.on_datagram(&peer, data, now_ms, now);
            let events = active.session.drain_events();
            (outbox, events)
        };
        self.flush_group_call_outbox(outbox);
        self.process_group_call_events(call_id, events);
    }

    pub(in crate::core) fn handle_group_call_direct_peers(
        &mut self,
        call_id: &str,
        direct_peers: Vec<String>,
    ) {
        let now_ms = unix_now_ms();
        let direct_set: BTreeSet<String> = direct_peers
            .into_iter()
            .filter_map(|p| canonical_compressed_peer(&p))
            .collect();
        let (outbox, events) = {
            let Some(active) = self.calls.group.active.as_mut() else {
                return;
            };
            if active.call_id != call_id {
                return;
            }
            let outbox = active.session.set_direct_peers(direct_set, now_ms);
            let events = active.session.drain_events();
            (outbox, events)
        };
        self.flush_group_call_outbox(outbox);
        self.process_group_call_events(call_id, events);
    }

    pub(in crate::core) fn group_call_tick(&mut self, call_id: &str) {
        let now_ms = unix_now_ms();
        let now = Clock::now();
        let (outbox, events) = {
            let Some(active) = self.calls.group.active.as_mut() else {
                return;
            };
            if active.call_id != call_id {
                return;
            }
            let outbox = active.session.tick(now_ms, now);
            let events = active.session.drain_events();
            (outbox, events)
        };
        self.flush_group_call_outbox(outbox);
        self.process_group_call_events(call_id, events);
        self.prune_stale_group_call_notices(unix_now().get());
        self.schedule_group_call_tick(call_id);
        self.sync_group_call_snapshots();
    }

    fn process_group_call_events(&mut self, call_id: &str, events: Vec<GroupCallEvent>) {
        let mut state_dirty = false;
        for ev in events {
            match ev {
                GroupCallEvent::DecryptedFrame {
                    sender_peer,
                    header,
                    plaintext,
                    ..
                } => {
                    let owner_hex = self
                        .calls
                        .group
                        .active
                        .as_ref()
                        .and_then(|a| a.member_by_peer.get(&sender_peer).cloned());
                    if let Some(owner_hex) = owner_hex {
                        if self.update_tx.len() < 64 {
                            let _ = self.update_tx.send(AppUpdate::GroupCallMedia {
                                call_id: call_id.to_string(),
                                sender_owner_pubkey_hex: owner_hex,
                                track_id: header.track_id,
                                sequence: header.seq,
                                timestamp_us: header.timestamp_us,
                                key_frame: (header.flags & 0x01) != 0,
                                data: plaintext,
                            });
                        }
                    }
                }
                GroupCallEvent::TopologyChanged { .. }
                | GroupCallEvent::HelperFailedOver { .. }
                | GroupCallEvent::ForgeryDetected { .. } => {
                    state_dirty = true;
                }
                GroupCallEvent::DemandChanged(_) | GroupCallEvent::KeyframeRequested { .. } => {}
            }
        }
        if state_dirty {
            self.sync_group_call_snapshots();
            self.emit_state();
        }
    }

    fn spawn_group_call_transport(&self, call_id: String, ephemeral_keys: Keys) {
        let sender = self.core_sender.clone();
        let seed_urls = websocket_seed_urls(None);
        let config = build_group_call_fips_config(seed_urls);
        let secret_hex = ephemeral_keys.secret_key().to_secret_hex();
        self.runtime.spawn(async move {
            let Ok(endpoint) = fips_core::FipsEndpoint::builder()
                .config(config)
                .identity_nsec(secret_hex)
                .without_system_tun()
                .bind()
                .await
            else {
                return;
            };
            let endpoint = Arc::new(endpoint);
            let Ok(receiver) = endpoint.register_service_receiver(PORT_V4).await else {
                return;
            };

            let rx_sender = sender.clone();
            let rx_call_id = call_id.clone();
            let recv_task = tokio::spawn(async move {
                let mut packets = Vec::with_capacity(32);
                while receiver.recv_batch_into(&mut packets, 32).await.is_some() {
                    for packet in packets.drain(..) {
                        if packet.data.len() > 1400 {
                            continue;
                        }
                        let source = packet.source_peer.pubkey().to_string();
                        let _ = rx_sender.send(CoreMsg::Internal(Box::new(
                            InternalEvent::GroupCallPacket {
                                call_id: rx_call_id.clone(),
                                source_peer_hex: source,
                                data: packet.data.into_vec(),
                            },
                        )));
                    }
                }
            });

            let (tx, rx) = flume::bounded::<GroupCallOutbox>(256);
            let tx_endpoint = endpoint.clone();
            let send_task = tokio::spawn(async move {
                while let Ok(pkt) = rx.recv_async().await {
                    let peer_xonly = pkt.dst.strip_prefix("02").or_else(|| pkt.dst.strip_prefix("03")).unwrap_or(&pkt.dst);
                    if let Some(peer) = fips_peer_from_hex(peer_xonly) {
                        let _ = tx_endpoint
                            .send_datagram(peer, PORT_V4, PORT_V4, pkt.payload)
                            .await;
                    }
                }
            });

            let monitor_endpoint = endpoint.clone();
            let monitor_sender = sender.clone();
            let monitor_call_id = call_id.clone();
            let monitor_task = tokio::spawn(async move {
                let mut last_direct: Vec<String> = Vec::new();
                loop {
                    sleep(Duration::from_millis(1000)).await;
                    if let Ok(peers) = monitor_endpoint.peers().await {
                        let mut direct: Vec<String> = peers
                            .into_iter()
                            .filter(|p| p.connected)
                            .filter_map(|p| {
                                let pk = fips_core::decode_npub(&p.npub).ok()?;
                                canonical_compressed_peer(&hex_encode(&pk.serialize()))
                            })
                            .collect();
                        direct.sort();
                        direct.dedup();
                        if direct != last_direct {
                            last_direct = direct.clone();
                            let _ = monitor_sender.send(CoreMsg::Internal(Box::new(
                                InternalEvent::GroupCallDirectPeers {
                                    call_id: monitor_call_id.clone(),
                                    direct_peers: direct,
                                },
                            )));
                        }
                    }
                }
            });

            let _ = sender.send(CoreMsg::Internal(Box::new(
                InternalEvent::GroupCallTransportReady {
                    call_id,
                    endpoint: GroupCallEndpointHandle(endpoint),
                    send_tx: tx,
                    tasks: vec![recv_task, send_task, monitor_task],
                },
            )));
        });
    }

    fn flush_group_call_outbox(&self, outbox: Vec<GroupCallOutbox>) {
        let Some(tx) = self
            .calls
            .group
            .active
            .as_ref()
            .and_then(|a| a.send_tx.as_ref())
        else {
            return;
        };
        for pkt in outbox {
            let _ = tx.try_send(pkt);
        }
    }

    fn send_local_group_call_signal(&mut self, kind: &str) {
        let (chat_id, payload) = {
            let Some(active) = self.calls.group.active.as_ref() else {
                return;
            };
            let Some(payload) = encode_group_call_signal(
                kind,
                &active.call_id,
                &active.local_ephemeral_peer,
                active.video,
                active.screen,
                active.muted,
            ) else {
                return;
            };
            (active.chat_id.clone(), payload)
        };
        let tags = build_group_call_signal_tags(unix_now().get());
        self.send_group_event(&chat_id, GROUP_CALL_SIGNAL_KIND, &payload, tags, None);
    }

    fn schedule_group_call_tick(&self, call_id: &str) {
        let call_id = call_id.to_string();
        let sender = self.core_sender.clone();
        self.runtime.spawn(async move {
            sleep(Duration::from_millis(GROUP_CALL_TICK_MS)).await;
            let _ = sender.send(CoreMsg::Internal(Box::new(
                InternalEvent::GroupCallTick { call_id },
            )));
        });
    }

    fn is_owner_group_member(&self, group_id: &str, owner_hex: &str) -> bool {
        let Ok(pk) = PublicKey::from_hex(owner_hex) else {
            return false;
        };
        let ndr = NdrOwnerPubkey::from_bytes(pk.to_bytes());
        self.groups
            .get(group_id)
            .is_some_and(|g| g.members.contains(&ndr))
    }

    fn prune_stale_group_call_notices(&mut self, now_secs: u64) {
        self.calls.group.notices.retain(|_, notice| {
            notice.participants.retain(|_, p| {
                now_secs.saturating_sub(p.last_seen_secs) <= GROUP_CALL_NOTICE_STALE_SECS
            });
            !notice.participants.is_empty()
        });
    }

    fn sync_group_call_snapshots(&mut self) {
        self.state.active_group_calls = self
            .calls
            .group
            .notices
            .values()
            .map(|n| ActiveGroupCallSnapshot {
                group_id: n.group_id.clone(),
                chat_id: group_chat_id(&n.group_id),
                call_id: n.call_id.clone(),
                participant_count: n.participants.len() as u32,
            })
            .collect();

        self.state.group_call = self.calls.group.active.as_ref().map(|active| {
            let group_name = self
                .groups
                .get(&active.group_id)
                .map(|g| g.name.clone())
                .unwrap_or_else(|| "Group".to_string());
            let notice_participants = self
                .calls
                .group
                .notices
                .get(&active.group_id)
                .map(|n| &n.participants);
            let participants = active
                .peer_by_member
                .keys()
                .map(|owner_hex| {
                    let info = notice_participants.and_then(|map| map.get(owner_hex));
                    GroupCallParticipantSnapshot {
                        owner_pubkey_hex: owner_hex.clone(),
                        display_name: self.owner_display_label(owner_hex),
                        video: info.is_some_and(|p| p.video),
                        screen: info.is_some_and(|p| p.screen),
                        muted: info.is_some_and(|p| p.muted),
                    }
                })
                .collect();
            let mode = match active.session.topology().mode(unix_now_ms()) {
                CallTopologyMode::Mesh => "direct",
                CallTopologyMode::Assisted => "assisted",
            }
            .to_string();
            GroupCallSnapshot {
                call_id: active.call_id.clone(),
                group_id: active.group_id.clone(),
                chat_id: active.chat_id.clone(),
                group_name,
                video: active.video,
                muted: active.muted,
                mode,
                started_at_secs: active.started_at_secs,
                participants,
            }
        });
    }

    fn report_group_call_error(&mut self, message: &str) {
        self.state.toast = Some(message.to_string());
        self.has_emitted_state = false;
        self.emit_state();
    }
}
