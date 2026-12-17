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
use super::super::fips_nearby::InflightPacketBudget;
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
    wire::{PORT_V4, TRACK_AUDIO, TRACK_SCREEN, TRACK_VIDEO_HIGH, TRACK_VIDEO_LOW},
};
use crate::state::{ActiveGroupCallSnapshot, GroupCallParticipantSnapshot, GroupCallSnapshot};
use crate::update_announcements::websocket_seed_urls;
use std::collections::BTreeSet;

pub(crate) struct GroupCallEndpointHandle(
    pub(crate) Result<Arc<fips_core::FipsEndpoint>, String>,
);

impl std::fmt::Debug for GroupCallEndpointHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Ok(_) => f.write_str("GroupCallEndpointHandle(Ok)"),
            Err(err) => f
                .debug_tuple("GroupCallEndpointHandle")
                .field(err)
                .finish(),
        }
    }
}

const GROUP_CALL_NOTICE_STALE_SECS: u64 = 95;
const GROUP_CALL_MEDIA_TICK_MS: u64 = 30;
const GROUP_CALL_MAINTENANCE_INTERVAL: Duration = Duration::from_millis(1500);
const GROUP_CALL_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(45);
const MAX_PENDING_GROUP_CALL_OUTBOX: usize = 256;
const MAX_GROUP_CALL_DATAGRAM_BYTES: usize = 1400;
const GROUP_CALL_MAX_INFLIGHT_PACKETS: usize = 512;
const GROUP_CALL_LEAVE_DRAIN_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct GroupCallParticipantMediaState {
    pub(super) video: bool,
    pub(super) screen: bool,
    pub(super) muted: bool,
}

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
    pub(super) participant_state: BTreeMap<String, GroupCallParticipantMediaState>,
    pub(super) pending_outbox: VecDeque<GroupCallOutbox>,
    pub(super) video: bool,
    pub(super) screen: bool,
    pub(super) muted: bool,
    pub(super) started_at_secs: u64,
    pub(super) last_maintenance_at: Clock,
    pub(super) last_heartbeat_at: Clock,
    pub(super) rx_budget: InflightPacketBudget,
    pub(super) endpoint: Option<Arc<fips_core::FipsEndpoint>>,
    pub(super) send_tx: Option<Sender<GroupCallOutbox>>,
    pub(super) tasks: Vec<tokio::task::JoinHandle<()>>,
}

fn queue_pending_outbox(queue: &mut VecDeque<GroupCallOutbox>, outbox: Vec<GroupCallOutbox>) {
    for pkt in outbox {
        while queue.len() >= MAX_PENDING_GROUP_CALL_OUTBOX {
            queue.pop_front();
        }
        queue.push_back(pkt);
    }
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
        self.prune_stale_group_call_notices(now_secs);

        let call_id = self
            .calls
            .group
            .notices
            .get(&group_id)
            .map(|n| n.call_id.clone())
            .unwrap_or_else(generate_call_id);

        if self.begin_group_call_session(
            group_id,
            chat_id.to_string(),
            call_id,
            video,
            false,
            false,
            now_secs,
        ) {
            self.sync_group_call_snapshots();
            self.emit_state();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_group_call_session(
        &mut self,
        group_id: String,
        chat_id: String,
        call_id: String,
        video: bool,
        screen: bool,
        muted: bool,
        started_at_secs: u64,
    ) -> bool {
        let now_ms = unix_now_ms();
        let now_clock = Clock::now();
        // Fresh ephemeral FIPS identity per call: completely unlinked from account/device keys!
        let ephemeral_keys = Keys::generate();
        let Some(local_ephemeral_peer) = ephemeral_compressed_peer_from_keys(&ephemeral_keys) else {
            self.report_group_call_error("Could not start group call.");
            return false;
        };
        let Ok(local_secret): Result<[u8; 32], _> =
            ephemeral_keys.secret_key().as_secret_bytes().try_into()
        else {
            self.report_group_call_error("Could not start group call.");
            return false;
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
            return false;
        };

        let mut member_by_peer = BTreeMap::new();
        let mut peer_by_member = BTreeMap::new();
        let mut participant_state = BTreeMap::new();
        let mut pending_outbox = VecDeque::new();
        if let Some(notice) = self.calls.group.notices.get(&group_id).cloned() {
            if notice.call_id == call_id {
                for p in notice.participants.values() {
                    if self.is_owner_group_member(&group_id, &p.owner_pubkey_hex)
                        && !self.is_owner_blocked(&p.owner_pubkey_hex)
                    {
                        let initial =
                            session.admit_member(&p.ephemeral_peer, p.video, p.screen, now_ms);
                        queue_pending_outbox(&mut pending_outbox, initial);
                        member_by_peer
                            .insert(p.ephemeral_peer.clone(), p.owner_pubkey_hex.clone());
                        peer_by_member
                            .insert(p.owner_pubkey_hex.clone(), p.ephemeral_peer.clone());
                        participant_state.insert(
                            p.owner_pubkey_hex.clone(),
                            GroupCallParticipantMediaState {
                                video: p.video,
                                screen: p.screen,
                                muted: p.muted,
                            },
                        );
                    }
                }
            }
        }

        let rx_budget = InflightPacketBudget::new(GROUP_CALL_MAX_INFLIGHT_PACKETS);
        let active = ActiveGroupCall {
            group_id,
            chat_id,
            call_id: call_id.clone(),
            local_ephemeral_peer,
            session,
            member_by_peer,
            peer_by_member,
            participant_state,
            pending_outbox,
            video,
            screen,
            muted,
            started_at_secs,
            last_maintenance_at: now_clock,
            last_heartbeat_at: now_clock,
            rx_budget: rx_budget.clone(),
            endpoint: None,
            send_tx: None,
            tasks: Vec::new(),
        };
        self.calls.group.active = Some(active);

        self.spawn_group_call_transport(call_id.clone(), ephemeral_keys, rx_budget);
        self.send_local_group_call_signal("join");
        self.schedule_group_call_tick(&call_id);
        true
    }

    pub(in crate::core) fn leave_group_call(&mut self) {
        let Some(active) = self.calls.group.active.take() else {
            return;
        };
        self.send_group_call_leave_signal(&active);
        self.teardown_active_group_call(active);
        self.sync_group_call_snapshots();
        self.emit_state();
    }

    fn send_group_call_leave_signal(&mut self, active: &ActiveGroupCall) {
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
    }

    fn teardown_active_group_call(&self, mut active: ActiveGroupCall) {
        let close_packets = active.session.close_packets();
        let endpoint = active.endpoint.take();
        let tasks: Vec<tokio::task::JoinHandle<()>> = active.tasks.drain(..).collect();
        drop(active.send_tx.take());
        for handle in tasks {
            handle.abort();
        }
        if let Some(endpoint) = endpoint {
            self.runtime.spawn(async move {
                let _ = tokio::time::timeout(GROUP_CALL_LEAVE_DRAIN_TIMEOUT, async {
                    for pkt in close_packets {
                        let peer_xonly = pkt
                            .dst
                            .strip_prefix("02")
                            .or_else(|| pkt.dst.strip_prefix("03"))
                            .unwrap_or(&pkt.dst);
                        if let Some(peer) = fips_peer_from_hex(peer_xonly) {
                            let _ = endpoint
                                .send_datagram(peer, PORT_V4, PORT_V4, pkt.payload)
                                .await;
                        }
                    }
                })
                .await;
                let _ = endpoint.shutdown().await;
            });
        }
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
            match track_id {
                TRACK_AUDIO if active.muted => return,
                TRACK_VIDEO_LOW | TRACK_VIDEO_HIGH if !active.video => return,
                TRACK_SCREEN if !active.screen => return,
                TRACK_AUDIO | TRACK_VIDEO_LOW | TRACK_VIDEO_HIGH | TRACK_SCREEN => {}
                _ => return,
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
        let active_call_id_for_group = self
            .calls
            .group
            .active
            .as_ref()
            .filter(|a| a.group_id == group_id)
            .map(|a| a.call_id.clone());

        // Deterministic glare resolution: when two peers start calls concurrently in
        // the same group, the lexicographically smallest call_id wins.
        if signal.t != "leave" {
            if let Some(active_call_id) = active_call_id_for_group.as_deref() {
                if active_call_id < signal.call_id.as_str() {
                    // Local call wins glare: preserve local notice and notify the peer
                    // so it migrates into our winning call_id.
                    if signal.t == "join" {
                        self.send_local_group_call_signal("state");
                    }
                    return;
                }
            }
        }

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

        // If remote wins glare (`signal.call_id < active.call_id`), cleanly migrate
        // into the winning call while preserving local media preferences.
        if signal.t != "leave"
            && active_call_id_for_group
                .as_deref()
                .is_some_and(|active_call_id| signal.call_id.as_str() < active_call_id)
        {
            if let Some(old) = self.calls.group.active.take() {
                let (video, screen, muted, started_at_secs) =
                    (old.video, old.screen, old.muted, old.started_at_secs);
                self.send_group_call_leave_signal(&old);
                self.teardown_active_group_call(old);
                let _ = self.begin_group_call_session(
                    group_id,
                    chat_id.to_string(),
                    signal.call_id,
                    video,
                    screen,
                    muted,
                    started_at_secs,
                );
                self.sync_group_call_snapshots();
                self.emit_state();
                return;
            }
        }

        let now_ms = unix_now_ms();
        let mut outbox = Vec::new();
        let mut reply_state = false;
        if let Some(active) = self.calls.group.active.as_mut() {
            if active.group_id == group_id && active.call_id == signal.call_id {
                if signal.t == "leave" {
                    active.participant_state.remove(&sender_hex);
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
                    active.participant_state.insert(
                        sender_hex.clone(),
                        GroupCallParticipantMediaState {
                            video: signal.video,
                            screen: signal.screen,
                            muted: signal.muted,
                        },
                    );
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
                    active.participant_state.remove(&owner);
                    outbox.extend(active.session.remove_member(&peer, now_ms));
                }
            }
        }
        self.flush_group_call_outbox(outbox);
        self.sync_group_call_snapshots();
    }

    pub(in crate::core) fn remove_blocked_owner_from_group_calls(&mut self, owner_hex: &str) {
        let owner_hex = owner_hex.trim().to_ascii_lowercase();
        let mut notices_changed = false;
        self.calls.group.notices.retain(|_, notice| {
            if notice.participants.remove(&owner_hex).is_some() {
                notices_changed = true;
            }
            !notice.participants.is_empty()
        });

        let now_ms = unix_now_ms();
        let mut outbox = Vec::new();
        let mut active_changed = false;
        if let Some(active) = self.calls.group.active.as_mut() {
            if let Some(peer) = active.peer_by_member.remove(&owner_hex) {
                active.member_by_peer.remove(&peer);
                active.participant_state.remove(&owner_hex);
                outbox.extend(active.session.remove_member(&peer, now_ms));
                active_changed = true;
            }
        }
        self.flush_group_call_outbox(outbox);
        if notices_changed || active_changed {
            self.sync_group_call_snapshots();
            self.emit_state();
        }
    }

    pub(in crate::core) fn release_group_call_rx_budget(&self, call_id: &str) {
        if let Some(active) = self.calls.group.active.as_ref() {
            if active.call_id == call_id {
                active.rx_budget.release_one();
            }
        }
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
        let endpoint = match endpoint.0 {
            Ok(endpoint) => endpoint,
            Err(error) => {
                for handle in tasks {
                    handle.abort();
                }
                if self
                    .calls
                    .group
                    .active
                    .as_ref()
                    .is_some_and(|a| a.call_id == call_id)
                {
                    self.push_debug_log(
                        "group_call.transport.error",
                        format!("call_id={call_id} error={error}"),
                    );
                    self.leave_group_call();
                    self.report_group_call_error("Could not connect group call.");
                }
                return;
            }
        };
        let matches_active = self
            .calls
            .group
            .active
            .as_ref()
            .is_some_and(|a| a.call_id == call_id);
        if !matches_active {
            for handle in tasks {
                handle.abort();
            }
            self.runtime.spawn(async move {
                let _ = endpoint.shutdown().await;
            });
            return;
        }
        let Some(active) = self.calls.group.active.as_mut() else {
            return;
        };
        active.endpoint = Some(endpoint);
        active.send_tx = Some(send_tx);
        active.tasks = tasks;
        if let Some(tx) = &active.send_tx {
            for pkt in active.pending_outbox.drain(..) {
                let _ = tx.try_send(pkt);
            }
        }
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
        let (outbox, events, run_maintenance, send_heartbeat) = {
            let Some(active) = self.calls.group.active.as_mut() else {
                return;
            };
            if active.call_id != call_id {
                return;
            }
            let outbox = active.session.tick(now_ms, now);
            let events = active.session.drain_events();
            let run_maintenance =
                now.duration_since(active.last_maintenance_at) >= GROUP_CALL_MAINTENANCE_INTERVAL;
            if run_maintenance {
                active.last_maintenance_at = now;
            }
            let send_heartbeat =
                now.duration_since(active.last_heartbeat_at) >= GROUP_CALL_HEARTBEAT_INTERVAL;
            if send_heartbeat {
                active.last_heartbeat_at = now;
            }
            (outbox, events, run_maintenance, send_heartbeat)
        };
        self.flush_group_call_outbox(outbox);
        self.process_group_call_events(call_id, events);
        if send_heartbeat {
            self.send_local_group_call_signal("state");
        }
        if run_maintenance {
            let prev_notices = self.state.active_group_calls.clone();
            let prev_call = self.state.group_call.clone();
            self.prune_stale_group_call_notices(unix_now().get());
            self.sync_group_call_snapshots();
            if self.state.active_group_calls != prev_notices || self.state.group_call != prev_call {
                self.emit_state();
            }
        }
        self.schedule_group_call_tick(call_id);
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
                        if !self.is_owner_blocked(&owner_hex) && self.update_tx.len() < 64 {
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

    fn spawn_group_call_transport(
        &self,
        call_id: String,
        ephemeral_keys: Keys,
        rx_budget: InflightPacketBudget,
    ) {
        let sender = self.core_sender.clone();
        let seed_urls = websocket_seed_urls(None);
        let config = build_group_call_fips_config(seed_urls);
        let secret_hex = ephemeral_keys.secret_key().to_secret_hex();
        self.runtime.spawn(async move {
            let endpoint = match fips_core::FipsEndpoint::builder()
                .config(config)
                .identity_nsec(secret_hex)
                .without_system_tun()
                .bind()
                .await
            {
                Ok(endpoint) => Arc::new(endpoint),
                Err(err) => {
                    let (tx, _rx) = flume::bounded(1);
                    let _ = sender.send(CoreMsg::Internal(Box::new(
                        InternalEvent::GroupCallTransportReady {
                            call_id,
                            endpoint: GroupCallEndpointHandle(Err(format!("bind failed: {err}"))),
                            send_tx: tx,
                            tasks: Vec::new(),
                        },
                    )));
                    return;
                }
            };
            let receiver = match endpoint.register_service_receiver(PORT_V4).await {
                Ok(receiver) => receiver,
                Err(err) => {
                    let _ = endpoint.shutdown().await;
                    let (tx, _rx) = flume::bounded(1);
                    let _ = sender.send(CoreMsg::Internal(Box::new(
                        InternalEvent::GroupCallTransportReady {
                            call_id,
                            endpoint: GroupCallEndpointHandle(Err(format!(
                                "register receiver failed: {err}"
                            ))),
                            send_tx: tx,
                            tasks: Vec::new(),
                        },
                    )));
                    return;
                }
            };

            let rx_sender = sender.clone();
            let rx_call_id = call_id.clone();
            let recv_task = tokio::spawn(async move {
                let mut packets = Vec::with_capacity(32);
                while receiver.recv_batch_into(&mut packets, 32).await.is_some() {
                    for packet in packets.drain(..) {
                        if packet.data.len() > MAX_GROUP_CALL_DATAGRAM_BYTES {
                            continue;
                        }
                        if !rx_budget.try_acquire() {
                            continue;
                        }
                        let source = packet.source_peer.pubkey().to_string();
                        if rx_sender
                            .send(CoreMsg::Internal(Box::new(
                                InternalEvent::GroupCallPacket {
                                    call_id: rx_call_id.clone(),
                                    source_peer_hex: source,
                                    data: packet.data.into_vec(),
                                },
                            )))
                            .is_err()
                        {
                            rx_budget.release_one();
                            return;
                        }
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
                    endpoint: GroupCallEndpointHandle(Ok(endpoint)),
                    send_tx: tx,
                    tasks: vec![recv_task, send_task, monitor_task],
                },
            )));
        });
    }

    fn flush_group_call_outbox(&mut self, outbox: Vec<GroupCallOutbox>) {
        if outbox.is_empty() {
            return;
        }
        let Some(active) = self.calls.group.active.as_mut() else {
            return;
        };
        if let Some(tx) = &active.send_tx {
            for pkt in outbox {
                let _ = tx.try_send(pkt);
            }
        } else {
            queue_pending_outbox(&mut active.pending_outbox, outbox);
        }
    }

    fn send_local_group_call_signal(&mut self, kind: &str) {
        let (chat_id, payload) = {
            let Some(active) = self.calls.group.active.as_mut() else {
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
            if matches!(kind, "join" | "state") {
                active.last_heartbeat_at = Clock::now();
            }
            (active.chat_id.clone(), payload)
        };
        let tags = build_group_call_signal_tags(unix_now().get());
        self.send_group_event(&chat_id, GROUP_CALL_SIGNAL_KIND, &payload, tags, None);
    }

    fn schedule_group_call_tick(&self, call_id: &str) {
        let call_id = call_id.to_string();
        let sender = self.core_sender.clone();
        self.runtime.spawn(async move {
            sleep(Duration::from_millis(GROUP_CALL_MEDIA_TICK_MS)).await;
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
                    let media = active.participant_state.get(owner_hex).copied().or_else(|| {
                        notice_participants.and_then(|map| {
                            map.get(owner_hex).map(|p| GroupCallParticipantMediaState {
                                video: p.video,
                                screen: p.screen,
                                muted: p.muted,
                            })
                        })
                    });
                    GroupCallParticipantSnapshot {
                        owner_pubkey_hex: owner_hex.clone(),
                        display_name: self.owner_display_label(owner_hex),
                        video: media.is_some_and(|p| p.video),
                        screen: media.is_some_and(|p| p.screen),
                        muted: media.is_some_and(|p| p.muted),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::calls::v4::wire::CallV4Header;

    fn group_call_fixture() -> (
        AppCore,
        flume::Receiver<AppUpdate>,
        tempfile::TempDir,
        String,
        String,
        Keys,
        Keys,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (update_tx, update_rx) = flume::unbounded();
        let (core_tx, _core_rx) = flume::unbounded();
        let mut core = AppCore::new(
            update_tx,
            core_tx,
            dir.path().to_string_lossy().into_owned(),
            Arc::new(RwLock::new(AppState::empty())),
        );
        core.preferences.nostr_relay_urls.clear();
        core.handle_action(AppAction::CreateAccount {
            name: "Alice".to_string(),
        });
        let alice_owner = core.logged_in.as_ref().unwrap().owner_pubkey;
        let bob = Keys::generate();
        let carol = Keys::generate();
        let group_id = "grp-call-unit-1".to_string();
        let chat_id = group_chat_id(&group_id);
        let now_secs = unix_now().get();
        let snapshot = GroupSnapshot {
            group_id: group_id.clone(),
            protocol: nostr_double_ratchet::GroupProtocol::sender_key_v1(),
            name: "Team".to_string(),
            about: None,
            picture: None,
            created_by: NdrOwnerPubkey::from_bytes(alice_owner.to_bytes()),
            created_at: NdrUnixSeconds(now_secs),
            updated_at: NdrUnixSeconds(now_secs),
            revision: 1,
            members: vec![
                NdrOwnerPubkey::from_bytes(alice_owner.to_bytes()),
                NdrOwnerPubkey::from_bytes(bob.public_key().to_bytes()),
                NdrOwnerPubkey::from_bytes(carol.public_key().to_bytes()),
            ],
            admins: vec![NdrOwnerPubkey::from_bytes(alice_owner.to_bytes())],
        };
        core.apply_group_roster_snapshot(snapshot, now_secs);
        (core, update_rx, dir, group_id, chat_id, bob, carol)
    }

    fn bind_loopback_endpoint(core: &AppCore) -> Arc<fips_core::FipsEndpoint> {
        let mut cfg = fips_core::Config::new();
        cfg.node.control.enabled = false;
        cfg.node.discovery.nostr.enabled = false;
        cfg.node.discovery.lan.enabled = false;
        cfg.transports.udp =
            fips_core::config::TransportInstances::Single(fips_core::config::UdpConfig {
                bind_addr: Some("127.0.0.1:0".into()),
                advertise_on_nostr: Some(false),
                public: Some(false),
                ..Default::default()
            });
        Arc::new(
            core.runtime
                .block_on(
                    fips_core::FipsEndpoint::builder()
                        .config(cfg)
                        .without_system_tun()
                        .bind(),
                )
                .unwrap(),
        )
    }

    #[test]
    fn group_call_admit_outbox_queues_until_transport_ready_and_bind_error_cleans_up() {
        let (mut core, _updates, _dir, _group_id, chat_id, bob, _carol) = group_call_fixture();
        let now_secs = unix_now().get();
        let call_id = "11".repeat(16);
        let bob_eph = ephemeral_compressed_peer_from_keys(&Keys::generate()).unwrap();
        let bob_join =
            encode_group_call_signal("join", &call_id, &bob_eph, true, false, false).unwrap();
        core.handle_group_call_signal(&chat_id, bob.public_key(), &bob_join, Some(now_secs + 60));

        // Joining with an existing participant must queue initial admit_member packets
        // instead of dropping them while transport is still binding.
        core.join_group_call(&chat_id, true);
        let pending_count = core
            .calls
            .group
            .active
            .as_ref()
            .unwrap()
            .pending_outbox
            .len();
        assert!(
            pending_count > 0,
            "initial admit_member outbox must be buffered before transport is ready"
        );

        // Attaching transport drains pending_outbox into send_tx.
        let endpoint = bind_loopback_endpoint(&core);
        let (send_tx, send_rx) = flume::bounded(256);
        core.handle_group_call_transport_ready(
            &call_id,
            GroupCallEndpointHandle(Ok(endpoint)),
            send_tx,
            Vec::new(),
        );
        assert!(core
            .calls
            .group
            .active
            .as_ref()
            .unwrap()
            .pending_outbox
            .is_empty());
        assert_eq!(send_rx.len(), pending_count);

        // A transport bind error must tear down the call and report an error toast.
        core.leave_group_call();
        core.join_group_call(&chat_id, false);
        let failing_id = core.calls.group.active.as_ref().unwrap().call_id.clone();
        let (dummy_tx, _dummy_rx) = flume::bounded(1);
        core.handle_group_call_transport_ready(
            &failing_id,
            GroupCallEndpointHandle(Err("simulated bind error".into())),
            dummy_tx,
            Vec::new(),
        );
        assert!(core.calls.group.active.is_none());
        assert!(core.state.group_call.is_none());
        assert_eq!(
            core.state.toast.as_deref(),
            Some("Could not connect group call.")
        );
    }

    #[test]
    fn group_call_fast_tick_heartbeat_participant_state_and_glare_resolution() {
        assert!(GROUP_CALL_MEDIA_TICK_MS <= 40);
        let (mut core, _updates, _dir, group_id, chat_id, bob, carol) = group_call_fixture();
        let now_secs = unix_now().get();

        // Start local call and force a larger call_id so remote glare wins cleanly.
        core.join_group_call(&chat_id, true);
        core.set_group_call_muted(true);
        {
            let active = core.calls.group.active.as_mut().unwrap();
            active.call_id = "ff".repeat(16);
            active.last_maintenance_at = Clock::now();
        }
        // Seed a stale notice in another group; a fast tick before maintenance interval
        // must NOT prune notices yet.
        let stale_group = "grp-stale".to_string();
        core.calls.group.notices.insert(
            stale_group.clone(),
            ActiveGroupCallNotice {
                group_id: stale_group.clone(),
                call_id: "aa".repeat(16),
                participants: BTreeMap::from([(
                    bob.public_key().to_hex(),
                    RemoteGroupCallParticipant {
                        owner_pubkey_hex: bob.public_key().to_hex(),
                        ephemeral_peer: format!("02{}", "33".repeat(32)),
                        video: false,
                        screen: false,
                        muted: false,
                        last_seen_secs: now_secs.saturating_sub(GROUP_CALL_NOTICE_STALE_SECS + 10),
                    },
                )]),
            },
        );
        let high_id = "ff".repeat(16);
        core.group_call_tick(&high_id);
        assert!(
            core.calls.group.notices.contains_key(&stale_group),
            "fast media tick must keep maintenance on the slower cadence"
        );

        // Advancing heartbeat and maintenance timers triggers both heartbeat and pruning.
        let before_heartbeat = Clock::now() - GROUP_CALL_HEARTBEAT_INTERVAL - Duration::from_secs(1);
        {
            let active = core.calls.group.active.as_mut().unwrap();
            active.last_maintenance_at =
                Clock::now() - GROUP_CALL_MAINTENANCE_INTERVAL - Duration::from_millis(10);
            active.last_heartbeat_at = before_heartbeat;
        }
        core.group_call_tick(&high_id);
        assert!(!core.calls.group.notices.contains_key(&stale_group));
        assert!(
            core.calls.group.active.as_ref().unwrap().last_heartbeat_at > before_heartbeat,
            "periodic state heartbeat must fire and refresh last_heartbeat_at"
        );

        // Remote joins with lexicographically smaller call_id -> local migrates cleanly,
        // preserving local video/muted flags and admitting Bob.
        let winning_id = "00".repeat(16);
        let bob_eph = ephemeral_compressed_peer_from_keys(&Keys::generate()).unwrap();
        let bob_join =
            encode_group_call_signal("join", &winning_id, &bob_eph, true, true, false).unwrap();
        core.handle_group_call_signal(&chat_id, bob.public_key(), &bob_join, Some(now_secs + 60));
        {
            let active = core.calls.group.active.as_ref().unwrap();
            assert_eq!(active.call_id, winning_id);
            assert!(active.video && active.muted);
            assert_eq!(
                active.peer_by_member.get(&bob.public_key().to_hex()),
                Some(&bob_eph)
            );
        }

        // Participant media state survives even if notices expire/clear.
        core.calls.group.notices.remove(&group_id);
        core.sync_group_call_snapshots();
        let snap = core.state.group_call.as_ref().unwrap();
        assert_eq!(snap.participants.len(), 1);
        assert!(snap.participants[0].video);
        assert!(snap.participants[0].screen);
        assert!(!snap.participants[0].muted);

        // A losing glare join (`larger_id > winning_id`) must NOT clobber our winning call.
        let losing_id = "ee".repeat(16);
        let carol_eph = ephemeral_compressed_peer_from_keys(&Keys::generate()).unwrap();
        let carol_join =
            encode_group_call_signal("join", &losing_id, &carol_eph, false, false, false).unwrap();
        core.handle_group_call_signal(
            &chat_id,
            carol.public_key(),
            &carol_join,
            Some(now_secs + 60),
        );
        assert_eq!(
            core.calls.group.active.as_ref().unwrap().call_id,
            winning_id
        );
        assert!(core.calls.group.notices.get(&group_id).is_none());

        core.leave_group_call();
    }

    #[test]
    fn group_call_block_rotates_epoch_gates_media_tracks_and_disabling_calls_leaves() {
        let (mut core, update_rx, _dir, _group_id, chat_id, bob, carol) = group_call_fixture();
        let now_secs = unix_now().get();
        let call_id = "22".repeat(16);
        let bob_hex = bob.public_key().to_hex();
        let bob_eph = ephemeral_compressed_peer_from_keys(&Keys::generate()).unwrap();
        let carol_eph = ephemeral_compressed_peer_from_keys(&Keys::generate()).unwrap();

        let bob_join =
            encode_group_call_signal("join", &call_id, &bob_eph, true, false, false).unwrap();
        let carol_join =
            encode_group_call_signal("join", &call_id, &carol_eph, false, false, false).unwrap();
        core.handle_group_call_signal(&chat_id, bob.public_key(), &bob_join, Some(now_secs + 60));
        core.handle_group_call_signal(
            &chat_id,
            carol.public_key(),
            &carol_join,
            Some(now_secs + 60),
        );
        core.join_group_call(&chat_id, false);
        assert_eq!(core.calls.group.active.as_ref().unwrap().call_id, call_id);

        // Drain initial admit packets so we can observe track gating cleanly.
        core.calls
            .group
            .active
            .as_mut()
            .unwrap()
            .pending_outbox
            .clear();

        // Video and screen are OFF -> sending video/screen must emit zero packets.
        core.send_group_call_media(TRACK_VIDEO_LOW, 1000, true, false, vec![1, 2, 3, 4]);
        core.send_group_call_media(TRACK_VIDEO_HIGH, 2000, true, false, vec![1, 2, 3, 4]);
        core.send_group_call_media(TRACK_SCREEN, 3000, true, false, vec![1, 2, 3, 4]);
        assert!(core
            .calls
            .group
            .active
            .as_ref()
            .unwrap()
            .pending_outbox
            .is_empty());

        // Blocking Bob immediately evicts Bob from notices & active session and rotates SFrame epoch.
        let epoch_before = core
            .calls
            .group
            .active
            .as_ref()
            .unwrap()
            .session
            .current_epoch();
        core.preferences.blocked_owner_pubkeys.push(bob_hex.clone());
        core.remove_blocked_owner_from_group_calls(&bob_hex);
        let active = core.calls.group.active.as_ref().unwrap();
        assert!(!active.peer_by_member.contains_key(&bob_hex));
        assert!(!active.member_by_peer.contains_key(&bob_eph));
        assert!(
            active.session.current_epoch() > epoch_before,
            "blocking a participant must rotate the SFrame sender key epoch immediately"
        );
        assert!(
            !active.pending_outbox.is_empty(),
            "key rotation after block must queue updated sender keys"
        );

        // Even if a decrypted frame arrives mapped to a blocked owner, it must be dropped.
        while update_rx.try_recv().is_ok() {}
        let carol_hex = carol.public_key().to_hex();
        core.preferences.blocked_owner_pubkeys.push(carol_hex);
        core.process_group_call_events(
            &call_id,
            vec![GroupCallEvent::DecryptedFrame {
                from_peer: carol_eph.clone(),
                sender_peer: carol_eph,
                header: CallV4Header {
                    room_tag: [0; 8],
                    sender_tag: 1,
                    track_id: TRACK_AUDIO,
                    flags: 0x04,
                    key_epoch: 1,
                    seq: 1,
                    timestamp_us: 1000,
                },
                plaintext: vec![9, 9, 9],
            }],
        );
        assert!(!update_rx
            .try_iter()
            .any(|u| matches!(u, AppUpdate::GroupCallMedia { .. })));

        // Disabling voice calls leaves an active voice group call.
        core.set_calls_enabled(false, false);
        assert!(core.calls.group.active.is_none());
        assert!(core.state.group_call.is_none());
    }
}
