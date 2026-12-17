//! Sans-IO pure-P2P IC04 group call session controller.
//!
//! Combines:
//! - Direct mesh for `<= 4` participants and dynamic listener-sharded 2-hop
//!   helper pools (`4..8` helpers, ~16 listeners/helper) for `5..64` participants.
//! - Fast silent-helper failover (~3.5 s) via explicit local direct-link state
//!   (`set_direct_peers`) plus 1.5 s FIPS `helper_ping` / `helper_pong` probes.
//! - Compact binary `IC4C` BIP-340 Schnorr origin commitments relayed via a
//!   disjoint standby/commit helper with standby crash failover.
//! - Cross-speaker opaque `IC4B` audio bundling, audio AQM/overload shedding,
//!   receiver-driven E2EE top-K audio selection (`ActiveAudioSelector`, zero
//!   cleartext VAD), and a 0-helper degraded cap (never exploding to 63x mesh).
mod control;
mod routing;

use super::{
    crypto::{
        decode_origin_commit_binary, encode_origin_commit_binary, hex_decode,
        is_origin_commit_packet, unwrap_sender_key, wrap_sender_key, OriginCommitMessage,
        OriginCommitSigner, OriginCommitVerifier, SenderKeyRing,
    },
    forwarder::{CallForwarder, CallForwarderStats, ForwarderSubscriptionEntry},
    subscriptions::{
        aggregate_publisher_demand, compute_audio_rms, compute_viewport_subscriptions_with_audio,
        subscription_to_tracks, tracks_to_subscription, ActiveAudioSelector, PeerSubscription,
        PublisherDemand, ReceiverLayerGuard, VideoLayer, ViewportPeer,
    },
    topology::{
        quantize_rtt_ms, quantize_uplink_kbps, CallHealthMode, CallTopology, CallTopologyMode,
        ListenerRouteOptions, PeerCapability, SenderHelperRoute, TopologyHealth,
    },
    wire::{
        compute_room_tag, decode_v4_bundle, encode_frame, is_v4_bundle, is_v4_packet,
        sender_tag_from_peer, CallV4Frame, CallV4Header, CallV4Nack, CallV4Receiver,
        FLAG_DISCARDABLE, FLAG_ENCRYPTED, FLAG_KEYFRAME, TRACK_AUDIO, TRACK_SCREEN,
        TRACK_VIDEO_HIGH, TRACK_VIDEO_LOW,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::{Duration, Instant},
};

pub const MAX_GROUP_CALL_PEERS: usize = 64;
pub const HELPER_PING_INTERVAL_MS: u64 = 1500;
pub const HELPER_LIVENESS_TIMEOUT_MS: u64 = 3500;
pub const ORIGIN_COMMIT_INTERVAL_MS: u64 = 1000;
pub const MAX_ZERO_HELPER_DIRECT_TARGETS: usize = 4;
const MAX_PENDING_DECRYPT_FRAMES: usize = 4;
const PENDING_DECRYPT_TTL: Duration = Duration::from_millis(500);
const DEFAULT_HELPER_MAX_SPEAKERS: usize = 4;
const DEFAULT_HELPER_AUDIO_QUEUE: usize = 24;
const DEFAULT_HELPER_MAX_OUT_BPS: u64 = 1_600_000;
const DEFAULT_HELPER_MAX_OUT_PPS: u64 = 1200;

#[derive(Clone, Debug)]
pub struct GroupCallConfig {
    pub room_id: String,
    /// Compressed ephemeral FIPS pubkey hex (66 chars). Never an owner or device key.
    pub local_peer: String,
    /// Ephemeral FIPS secret key for pairwise ECDH sender-key wraps and BIP-340 commits.
    pub local_secret: [u8; 32],
    pub mobile: bool,
    pub background: bool,
    pub uplink_kbps: u32,
    pub max_fanout: u32,
    pub max_video_decoders: usize,
    pub route_options: ListenerRouteOptions,
    pub max_safe_mesh_peers: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupCallOutbox {
    pub dst: String,
    pub payload: Vec<u8>,
    pub priority_audio: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupCallEvent {
    DecryptedFrame {
        from_peer: String,
        sender_peer: String,
        header: CallV4Header,
        plaintext: Vec<u8>,
    },
    TopologyChanged {
        mode: CallTopologyMode,
        health: TopologyHealth,
    },
    DemandChanged(PublisherDemand),
    KeyframeRequested {
        track_id: u8,
    },
    HelperFailedOver {
        unhealthy_peer: String,
        reason: &'static str,
    },
    ForgeryDetected {
        sender_peer: String,
        forged_peers: Vec<String>,
    },
}

#[derive(Clone, Debug)]
struct RemoteMember {
    peer: String,
    sender_tag: u32,
    video_enabled: bool,
    screen_sharing: bool,
    bundle_capable: bool,
    direct_sub: PeerSubscription,
}

struct PendingDecrypt {
    from_peer: String,
    sender_peer: String,
    frame: CallV4Frame,
    received_at: Instant,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum ControlEnvelope {
    Cap {
        direct: bool,
        #[serde(rename = "rttMs")]
        rtt_ms: u32,
        #[serde(rename = "uplinkKbps")]
        uplink_kbps: u32,
        mobile: bool,
        background: bool,
        #[serde(rename = "maxFanout")]
        max_fanout: u32,
        #[serde(default)]
        overloaded: bool,
        #[serde(default)]
        bundle: bool,
        #[serde(default)]
        reply: bool,
    },
    Sub {
        tracks: Vec<u8>,
    },
    FwdSub {
        entries: Vec<WireForwarderSub>,
    },
    FwdDemand {
        tracks: Vec<u8>,
    },
    SenderKey {
        epoch: u16,
        #[serde(rename = "wrappedHex")]
        wrapped_hex: String,
    },
    KeyRelay {
        #[serde(rename = "senderPeer")]
        sender_peer: String,
        #[serde(rename = "toPeer")]
        to_peer: String,
        epoch: u16,
        #[serde(rename = "wrappedHex")]
        wrapped_hex: String,
    },
    KeyReq {
        epoch: u16,
        #[serde(rename = "senderTag")]
        sender_tag: u32,
    },
    Nack {
        #[serde(rename = "senderTag")]
        sender_tag: u32,
        #[serde(rename = "trackId")]
        track_id: u8,
        seq: u32,
        missing: Vec<u16>,
    },
    Keyframe {
        #[serde(rename = "senderTag")]
        sender_tag: u32,
        #[serde(rename = "trackId")]
        track_id: u8,
    },
    HelperPing {
        seq: u32,
    },
    HelperPong {
        seq: u32,
    },
    OriginCommit {
        commit: OriginCommitMessage,
    },
    Leave,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireForwarderSub {
    sender_tag: u32,
    tracks: Vec<u8>,
}

fn peer_x_only_32(peer_hex: &str) -> Option<[u8; 32]> {
    let clean = peer_hex.trim();
    let x_hex = if clean.len() == 66 && (clean.starts_with("02") || clean.starts_with("03")) {
        clean.get(2..)?
    } else if clean.len() == 64 {
        clean
    } else {
        return None;
    };
    hex_decode(x_hex)?.try_into().ok()
}

pub struct GroupCallSession {
    config: GroupCallConfig,
    room_tag: [u8; 8],
    local_sender_tag: u32,
    topology: CallTopology,
    key_ring: SenderKeyRing,
    receiver: CallV4Receiver,
    forwarder: CallForwarder,
    origin_signer: OriginCommitSigner,
    origin_verifier: OriginCommitVerifier,
    audio_selector: ActiveAudioSelector,
    layer_guard: ReceiverLayerGuard,

    members: BTreeMap<String, RemoteMember>,
    tag_to_peer: BTreeMap<u32, String>,
    direct_peers: BTreeSet<String>,
    direct_peers_authoritative: bool,
    focused_peer: Option<String>,
    audio_enabled: bool,

    helper_demand: BTreeMap<String, Vec<u8>>,
    sent_direct_subs: BTreeMap<String, Vec<u8>>,
    sent_helper_subs: BTreeMap<String, Vec<(u32, Vec<u8>)>>,
    /// Cached pairwise wrapped sender-key hex keyed by `(recipient_peer, epoch)`.
    wrapped_key_cache: BTreeMap<(String, u16), String>,
    sent_key_epoch: BTreeMap<String, u16>,
    pending_decrypt: VecDeque<PendingDecrypt>,

    ping_seq: u32,
    last_ping_sent_ms: BTreeMap<String, u64>,
    pending_ping_since_ms: BTreeMap<String, u64>,
    last_commit_flush_ms: u64,
    last_mode: CallTopologyMode,
    last_health_mode: CallHealthMode,
    last_demand: PublisherDemand,
    last_overloaded: bool,
    seq_by_track: [u32; 5],

    events: VecDeque<GroupCallEvent>,
}

impl GroupCallSession {
    pub fn new(config: GroupCallConfig) -> Option<Self> {
        let local_sender_tag = sender_tag_from_peer(&config.local_peer)?;
        let room_tag = compute_room_tag(&config.room_id);
        let mut topology = CallTopology::new(config.local_peer.clone());
        let local_cap = PeerCapability {
            peer: config.local_peer.clone(),
            direct: true,
            rtt_ms: quantize_rtt_ms(20),
            uplink_kbps: quantize_uplink_kbps(config.uplink_kbps, config.mobile),
            mobile: config.mobile,
            background: config.background,
            max_fanout: if config.mobile || config.background {
                0
            } else {
                config.max_fanout.min(63)
            },
            overloaded: false,
        };
        topology.update_capability(local_cap);

        let mut key_ring = SenderKeyRing::new(room_tag);
        let _ = key_ring.rotate_local_epoch();

        let mut forwarder = CallForwarder::new(room_tag);
        forwarder.set_audio_guards(
            DEFAULT_HELPER_MAX_SPEAKERS,
            DEFAULT_HELPER_AUDIO_QUEUE,
            DEFAULT_HELPER_MAX_OUT_BPS,
            DEFAULT_HELPER_MAX_OUT_PPS,
        );

        let origin_signer =
            OriginCommitSigner::new(config.local_secret, room_tag, local_sender_tag);
        let origin_verifier = OriginCommitVerifier::new(room_tag);

        Some(Self {
            config,
            room_tag,
            local_sender_tag,
            topology,
            key_ring,
            receiver: CallV4Receiver::new_deferred(room_tag),
            forwarder,
            origin_signer,
            origin_verifier,
            audio_selector: ActiveAudioSelector::default(),
            layer_guard: ReceiverLayerGuard::default(),
            members: BTreeMap::new(),
            tag_to_peer: BTreeMap::new(),
            direct_peers: BTreeSet::new(),
            direct_peers_authoritative: false,
            focused_peer: None,
            audio_enabled: true,
            helper_demand: BTreeMap::new(),
            sent_direct_subs: BTreeMap::new(),
            sent_helper_subs: BTreeMap::new(),
            wrapped_key_cache: BTreeMap::new(),
            sent_key_epoch: BTreeMap::new(),
            pending_decrypt: VecDeque::new(),
            ping_seq: 0,
            last_ping_sent_ms: BTreeMap::new(),
            pending_ping_since_ms: BTreeMap::new(),
            last_commit_flush_ms: 0,
            last_mode: CallTopologyMode::Mesh,
            last_health_mode: CallHealthMode::Mesh,
            last_demand: PublisherDemand::default(),
            last_overloaded: false,
            seq_by_track: [0; 5],
            events: VecDeque::new(),
        })
    }

    pub fn room_tag(&self) -> [u8; 8] {
        self.room_tag
    }

    pub fn local_peer(&self) -> &str {
        &self.config.local_peer
    }

    pub fn local_sender_tag(&self) -> u32 {
        self.local_sender_tag
    }

    pub fn current_epoch(&self) -> u16 {
        self.key_ring.current_epoch()
    }

    #[cfg(test)]
    pub(crate) fn local_media_key_for_test(&self) -> Option<[u8; 32]> {
        self.key_ring.local_media_key().copied()
    }

    pub fn member_count(&self) -> usize {
        self.members.len() + 1
    }

    pub fn topology(&self) -> &CallTopology {
        &self.topology
    }

    pub fn forwarder_stats(&self) -> CallForwarderStats {
        self.forwarder.stats()
    }

    pub fn topology_health(&self, now_ms: u64) -> TopologyHealth {
        self.topology
            .topology_health(now_ms, self.config.max_safe_mesh_peers)
    }

    pub fn drain_events(&mut self) -> Vec<GroupCallEvent> {
        self.events.drain(..).collect()
    }

    pub fn sender_upload_helpers(&self, now_ms: u64) -> Vec<String> {
        self.topology.sender_upload_helpers(
            &self.config.local_peer,
            self.local_sender_tag,
            now_ms,
            self.config.route_options,
        )
    }

    pub fn listener_route_for(&self, sender_peer: &str, now_ms: u64) -> SenderHelperRoute {
        let Some(tag) = sender_tag_from_peer(sender_peer) else {
            return SenderHelperRoute {
                mode: CallTopologyMode::Mesh,
                primary: None,
                standby: None,
            };
        };
        self.topology.listener_helper_for_sender(
            sender_peer,
            tag,
            &self.config.local_peer,
            now_ms,
            self.config.route_options,
        )
    }

    /// Selects a helper strictly disjoint from our primary upload helpers so a
    /// compromised media helper cannot also suppress/forge BIP-340 origin commits.
    pub fn commit_helper(&self, now_ms: u64) -> Option<String> {
        let upload = self.sender_upload_helpers(now_ms);
        let upload_set: BTreeSet<&str> = upload.iter().map(String::as_str).collect();
        let pool_size = self
            .topology
            .recommended_helper_pool_size(self.topology.peer_count(), self.config.route_options.max_pool);
        let pool: Vec<String> = self
            .topology
            .eligible_helpers(now_ms)
            .into_iter()
            .filter(|p| p != &self.config.local_peer)
            .take(pool_size)
            .collect();
        if pool.is_empty() {
            return None;
        }
        pool.iter()
            .find(|p| !upload_set.contains(p.as_str()))
            .or_else(|| upload.get(1))
            .or_else(|| pool.first())
            .cloned()
    }

    pub fn admit_member(
        &mut self,
        peer: &str,
        video_enabled: bool,
        screen_sharing: bool,
        now_ms: u64,
    ) -> Vec<GroupCallOutbox> {
        if peer == self.config.local_peer || self.members.len() + 1 >= MAX_GROUP_CALL_PEERS {
            return Vec::new();
        }
        let Some(sender_tag) = sender_tag_from_peer(peer) else {
            return Vec::new();
        };
        let Some(x_only) = peer_x_only_32(peer) else {
            return Vec::new();
        };
        if let Some(existing) = self.members.get_mut(peer) {
            existing.video_enabled = video_enabled;
            existing.screen_sharing = screen_sharing;
            return self.reconcile(now_ms);
        }
        self.members.insert(
            peer.to_string(),
            RemoteMember {
                peer: peer.to_string(),
                sender_tag,
                video_enabled,
                screen_sharing,
                bundle_capable: false,
                direct_sub: PeerSubscription::default(),
            },
        );
        self.tag_to_peer.insert(sender_tag, peer.to_string());
        let _ = self.origin_verifier.register_sender(sender_tag, &x_only);
        if self.topology.capability(peer).is_none() {
            let direct = !self.direct_peers_authoritative || self.direct_peers.contains(peer);
            self.topology.update_capability(PeerCapability {
                peer: peer.to_string(),
                direct,
                rtt_ms: quantize_rtt_ms(50),
                uplink_kbps: 0,
                mobile: true,
                background: false,
                max_fanout: 0,
                overloaded: false,
            });
        }
        self.topology.record_peer_activity(peer, now_ms);

        let mut out = Vec::new();
        if let Some(pkt) = self.build_cap_packet(false) {
            out.push(GroupCallOutbox {
                dst: peer.to_string(),
                payload: pkt,
                priority_audio: false,
            });
        }
        out.extend(self.reconcile(now_ms));
        out
    }

    pub fn remove_member(&mut self, peer: &str, now_ms: u64) -> Vec<GroupCallOutbox> {
        let Some(removed) = self.members.remove(peer) else {
            return Vec::new();
        };
        self.tag_to_peer.remove(&removed.sender_tag);
        self.direct_peers.remove(peer);
        self.topology.remove_peer(peer);
        self.key_ring.remove_sender(removed.sender_tag);
        self.receiver.remove_sender(removed.sender_tag);
        self.origin_verifier.unregister_sender(removed.sender_tag);
        self.audio_selector.remove_peer(peer);
        self.layer_guard.remove_peer(peer);
        let _ = self.forwarder.remove_subscriber(peer);
        self.helper_demand.remove(peer);
        self.sent_direct_subs.remove(peer);
        self.sent_helper_subs.remove(peer);
        self.sent_key_epoch.remove(peer);
        self.last_ping_sent_ms.remove(peer);
        self.pending_ping_since_ms.remove(peer);
        self.wrapped_key_cache.retain(|(p, _), _| p != peer);
        self.pending_decrypt
            .retain(|item| item.sender_peer != peer && item.from_peer != peer);
        if self.focused_peer.as_deref() == Some(peer) {
            self.focused_peer = None;
        }

        // Immediate sender-key epoch rotation guarantees forward secrecy upon member revocation.
        let _ = self.key_ring.rotate_local_epoch();
        self.wrapped_key_cache.clear();
        self.sent_key_epoch.clear();

        let mut out = self.reconcile(now_ms);
        out.extend(self.distribute_sender_key_to_active_targets(now_ms));
        out
    }

    pub fn set_focused_peer(&mut self, peer: Option<String>, now_ms: u64) -> Vec<GroupCallOutbox> {
        self.focused_peer = peer;
        self.reconcile(now_ms)
    }

    pub fn set_audio_enabled(&mut self, enabled: bool, now_ms: u64) -> Vec<GroupCallOutbox> {
        self.audio_enabled = enabled;
        self.reconcile(now_ms)
    }

    /// Updates the authoritative set of peers with live local FIPS direct links.
    /// Immediately invalidates stale `remoteCap.direct` on dropped helpers for fast failover.
    pub fn set_direct_peers(
        &mut self,
        direct: BTreeSet<String>,
        now_ms: u64,
    ) -> Vec<GroupCallOutbox> {
        self.direct_peers_authoritative = true;
        let prev = std::mem::replace(&mut self.direct_peers, direct);
        let mut changed = false;
        for peer in &prev {
            if !self.direct_peers.contains(peer) && self.members.contains_key(peer) {
                if self.topology.mark_direct_disconnected(peer, now_ms) {
                    self.pending_ping_since_ms.remove(peer);
                    self.events.push_back(GroupCallEvent::HelperFailedOver {
                        unhealthy_peer: peer.clone(),
                        reason: "direct_disconnect",
                    });
                    changed = true;
                }
            }
        }
        for peer in &self.direct_peers {
            if !prev.contains(peer) && self.members.contains_key(peer) {
                if let Some(mut cap) = self.topology.capability(peer).cloned() {
                    if !cap.direct && !cap.mobile && !cap.background && cap.max_fanout >= 2 {
                        cap.direct = true;
                        self.topology.update_capability(cap);
                        self.topology.clear_unhealthy(peer);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.reconcile(now_ms)
        } else {
            Vec::new()
        }
    }

    /// Feeds locally decrypted PCM RMS energy (never cleartext wire VAD) into the
    /// receiver-side top-K active audio selector.
    pub fn report_local_audio_pcm(
        &mut self,
        sender_peer: &str,
        pcm: &[f32],
        priority: i32,
        now_ms: u64,
    ) -> Vec<GroupCallOutbox> {
        let rms = compute_audio_rms(pcm);
        self.report_local_audio_energy(sender_peer, rms, priority, now_ms)
    }

    pub fn report_local_audio_energy(
        &mut self,
        sender_peer: &str,
        energy: f32,
        priority: i32,
        now_ms: u64,
    ) -> Vec<GroupCallOutbox> {
        if !self.members.contains_key(sender_peer) {
            return Vec::new();
        }
        self.audio_selector
            .report_activity(sender_peer, energy, priority, now_ms);
        if self.members.len() > 8 {
            self.reconcile(now_ms)
        } else {
            Vec::new()
        }
    }

    pub fn update_local_capability(
        &mut self,
        mobile: bool,
        background: bool,
        uplink_kbps: u32,
        max_fanout: u32,
        now_ms: u64,
    ) -> Vec<GroupCallOutbox> {
        self.config.mobile = mobile;
        self.config.background = background;
        self.config.uplink_kbps = uplink_kbps;
        self.config.max_fanout = max_fanout;
        let cap = PeerCapability {
            peer: self.config.local_peer.clone(),
            direct: true,
            rtt_ms: quantize_rtt_ms(20),
            uplink_kbps: quantize_uplink_kbps(uplink_kbps, mobile),
            mobile,
            background,
            max_fanout: if mobile || background {
                0
            } else {
                max_fanout.min(63)
            },
            overloaded: self.last_overloaded,
        };
        self.topology.update_capability(cap);
        let mut out = self.broadcast_cap(false);
        out.extend(self.reconcile(now_ms));
        out
    }

    pub fn close_packets(&self) -> Vec<GroupCallOutbox> {
        let Ok(payload) = serde_json::to_vec(&ControlEnvelope::Leave) else {
            return Vec::new();
        };
        self.members
            .keys()
            .map(|peer| GroupCallOutbox {
                dst: peer.clone(),
                payload: payload.clone(),
                priority_audio: false,
            })
            .collect()
    }

    /// Encrypts and routes one local media frame (audio, video low/high, or screen).
    pub fn send_media_frame(
        &mut self,
        track_id: u8,
        plaintext: &[u8],
        timestamp_us: u64,
        key_frame: bool,
        discardable: bool,
        now_ms: u64,
    ) -> Vec<GroupCallOutbox> {
        if plaintext.is_empty() || self.members.is_empty() {
            return Vec::new();
        }
        let Some(seq_slot) = self.seq_by_track.get_mut(usize::from(track_id)) else {
            return Vec::new();
        };
        *seq_slot = seq_slot.wrapping_add(1);
        let seq = *seq_slot;
        let epoch = self.key_ring.current_epoch();
        let mut flags = FLAG_ENCRYPTED;
        if key_frame {
            flags |= FLAG_KEYFRAME;
        }
        if discardable {
            flags |= FLAG_DISCARDABLE;
        }
        let header = CallV4Header {
            room_tag: self.room_tag,
            sender_tag: self.local_sender_tag,
            track_id,
            flags,
            key_epoch: epoch,
            seq,
            timestamp_us,
        };
        let Some(ciphertext) = self.key_ring.seal_local_frame(&header, plaintext) else {
            return Vec::new();
        };
        self.origin_signer.record(&header, &ciphertext);

        let packets = encode_frame(&CallV4Frame {
            header,
            payload: ciphertext,
        });
        if packets.is_empty() {
            return Vec::new();
        }

        let health = self.topology_health(now_ms);
        let mut out = Vec::new();
        let priority_audio = track_id == TRACK_AUDIO;

        match health.mode {
            CallHealthMode::Assisted => {
                let helpers = self.sender_upload_helpers(now_ms);
                // Ensure every member has our current sender key (via direct or blind helper relay).
                out.extend(self.ensure_sender_keys_for_all_members(&helpers, now_ms));
                for helper in helpers {
                    if let Some(demanded) = self.helper_demand.get(&helper) {
                        if !demanded.contains(&track_id) && track_id != TRACK_AUDIO {
                            continue;
                        }
                    }
                    for pkt in &packets {
                        out.push(GroupCallOutbox {
                            dst: helper.clone(),
                            payload: pkt.clone(),
                            priority_audio,
                        });
                    }
                }
            }
            CallHealthMode::Mesh => {
                let targets = self.direct_targets_for_track(track_id);
                for peer in targets {
                    out.extend(self.ensure_direct_sender_key(&peer));
                    for pkt in &packets {
                        out.push(GroupCallOutbox {
                            dst: peer.clone(),
                            payload: pkt.clone(),
                            priority_audio,
                        });
                    }
                }
            }
            CallHealthMode::Degraded => {
                // 0-helper guard: NEVER explode to 63x direct full mesh!
                // Cap direct fanout to at most MAX_ZERO_HELPER_DIRECT_TARGETS audio peers only.
                if track_id != TRACK_AUDIO {
                    return Vec::new();
                }
                let targets = self.zero_helper_capped_targets(now_ms);
                for peer in targets {
                    out.extend(self.ensure_direct_sender_key(&peer));
                    for pkt in &packets {
                        out.push(GroupCallOutbox {
                            dst: peer.clone(),
                            payload: pkt.clone(),
                            priority_audio: true,
                        });
                    }
                }
            }
        }
        out
    }

    /// Periodic maintenance tick: bundles flush, 1.5s helper liveness pings,
    /// 3.5s silent-helper failover, compact binary IC4C origin commits, NACKs, and overload sync.
    pub fn tick(&mut self, now_ms: u64, now: Instant) -> Vec<GroupCallOutbox> {
        let mut out = Vec::new();

        // 1. Flush queued cross-speaker IC4B audio bundles on helper tick.
        for decision in self.forwarder.flush_audio_bundles(now) {
            out.push(GroupCallOutbox {
                dst: decision.dst,
                payload: decision.packet,
                priority_audio: decision.priority_audio,
            });
        }

        // 2. Check overload state hysteresis & dynamically tighten concurrent speaker cap (4 -> 2 -> 1).
        let overloaded = self.forwarder.is_overloaded(now);
        if overloaded != self.last_overloaded {
            self.last_overloaded = overloaded;
            let speaker_cap = if overloaded { 2 } else { DEFAULT_HELPER_MAX_SPEAKERS };
            self.forwarder.set_audio_guards(
                speaker_cap,
                DEFAULT_HELPER_AUDIO_QUEUE,
                DEFAULT_HELPER_MAX_OUT_BPS,
                DEFAULT_HELPER_MAX_OUT_PPS,
            );
            if let Some(mut cap) = self.topology.capability(&self.config.local_peer).cloned() {
                cap.overloaded = overloaded;
                self.topology.update_capability(cap);
            }
            out.extend(self.broadcast_cap(false));
        }

        // 3. Probe liveness of all active primary + standby/commit helpers (~1.5s ping, ~3.5s failover).
        let active_helpers = self.active_helpers_in_use(now_ms);
        let mut failed_any = false;
        let expired = self.topology.expire_stale_helpers(
            active_helpers.iter().map(String::as_str),
            HELPER_LIVENESS_TIMEOUT_MS,
            now_ms,
        );
        for bad in expired {
            self.pending_ping_since_ms.remove(&bad);
            self.events.push_back(GroupCallEvent::HelperFailedOver {
                unhealthy_peer: bad,
                reason: "liveness_timeout",
            });
            failed_any = true;
        }
        for helper in &active_helpers {
            if let Some(&sent_at) = self.pending_ping_since_ms.get(helper) {
                if now_ms.saturating_sub(sent_at) > HELPER_LIVENESS_TIMEOUT_MS {
                    self.topology.mark_helper_unhealthy(helper, now_ms);
                    self.pending_ping_since_ms.remove(helper);
                    self.events.push_back(GroupCallEvent::HelperFailedOver {
                        unhealthy_peer: helper.clone(),
                        reason: "ping_timeout",
                    });
                    failed_any = true;
                    continue;
                }
            }
            let due = self
                .last_ping_sent_ms
                .get(helper)
                .is_none_or(|&last| now_ms.saturating_sub(last) >= HELPER_PING_INTERVAL_MS);
            if due && !self.topology.is_helper_unhealthy(helper, now_ms) {
                self.ping_seq = self.ping_seq.wrapping_add(1);
                if let Ok(payload) = serde_json::to_vec(&ControlEnvelope::HelperPing {
                    seq: self.ping_seq,
                }) {
                    self.last_ping_sent_ms.insert(helper.clone(), now_ms);
                    self.pending_ping_since_ms
                        .entry(helper.clone())
                        .or_insert(now_ms);
                    out.push(GroupCallOutbox {
                        dst: helper.clone(),
                        payload,
                        priority_audio: false,
                    });
                }
            }
        }
        if failed_any {
            out.extend(self.reconcile(now_ms));
        }

        // 4. Flush compact binary IC4C BIP-340 origin commitments via disjoint standby/commit helper.
        if self.origin_signer.pending_count() >= 16
            || (self.origin_signer.pending_count() > 0
                && now_ms.saturating_sub(self.last_commit_flush_ms) >= ORIGIN_COMMIT_INTERVAL_MS)
        {
            if let Some(commit) = self.origin_signer.flush() {
                self.last_commit_flush_ms = now_ms;
                if let Some(binary) = encode_origin_commit_binary(&self.room_tag, &commit) {
                    if let Some(relay_helper) = self.commit_helper(now_ms) {
                        out.push(GroupCallOutbox {
                            dst: relay_helper,
                            payload: binary,
                            priority_audio: false,
                        });
                    } else if self.members.len() <= 4 {
                        for peer in self.members.keys() {
                            out.push(GroupCallOutbox {
                                dst: peer.clone(),
                                payload: binary.clone(),
                                priority_audio: false,
                            });
                        }
                    }
                }
            }
        }

        // 5. Video fragment NACKs to our active helper or direct sender.
        for nack in self.receiver.missing_nacks(now) {
            if let Some(sender_peer) = self.tag_to_peer.get(&nack.sender_tag).cloned() {
                let route = self.listener_route_for(&sender_peer, now_ms);
                let dst = route.primary.unwrap_or(sender_peer);
                if let Ok(payload) = serde_json::to_vec(&ControlEnvelope::Nack {
                    sender_tag: nack.sender_tag,
                    track_id: nack.track_id,
                    seq: nack.seq,
                    missing: nack.missing,
                }) {
                    out.push(GroupCallOutbox {
                        dst,
                        payload,
                        priority_audio: false,
                    });
                }
            }
        }

        // 6. Prune stale pending-decrypt frames.
        self.pending_decrypt
            .retain(|item| now.saturating_duration_since(item.received_at) <= PENDING_DECRYPT_TTL);

        out
    }

}
