//! Embedded pure-P2P selective forwarding state machine for encrypted IC04 datagrams.
//! Runs inside eligible foreground desktop participants without decrypting or transcoding relayed media.
use super::wire::{
    encode_v4_bundle, is_valid_track_id, peek_header, sender_tag_from_peer, CallV4Nack,
    FLAG_DISCARDABLE, FLAG_ENCRYPTED, FLAG_KEYFRAME, MAX_BUNDLE_V4_BYTES, TRACK_AUDIO,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::{Duration, Instant},
};

const MAX_SUBSCRIPTION_ENTRIES: usize = 64;
const MAX_SUBSCRIBERS: usize = 128;
const MAX_TRACKS_PER_ENTRY: usize = 8;
const MAX_NACK_MISSING_PER_PACKET: usize = 64;
const MAX_KEYFRAME_TRACKS: usize = 256;
const MAX_NACK_PACKETS_PER_SEC: usize = 128;
const DEFAULT_AUDIO_SPEAKER_TTL: Duration = Duration::from_millis(600);
const DEFAULT_OVERLOAD_RECOVERY: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallForwarderStats {
    pub in_packets: u64,
    pub in_bytes: u64,
    pub out_packets: u64,
    pub out_bytes: u64,
    pub nacks_served_locally: u64,
    pub dropped_discardable: u64,
    pub dropped_backpressure: u64,
    pub dropped_audio_backpressure: u64,
    pub dropped_audio_speaker_cap: u64,
    pub audio_bundles_sent: u64,
    pub audio_frames_bundled: u64,
    pub keyframes_coalesced: u64,
    pub cache_packets: usize,
    pub cache_bytes: usize,
    pub overloaded: bool,
    pub out_bytes_per_sec: u64,
    pub out_packets_per_sec: u64,
}

#[derive(Clone, Debug)]
pub struct ForwarderSubscriptionEntry {
    pub sender_tag: u32,
    pub tracks: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct ForwarderDecision {
    pub dst: String,
    pub packet: Vec<u8>,
    pub priority_audio: bool,
}

type CacheKey = (u32, u8, u32, u16);

struct CachedDatagram {
    created_at: Instant,
    payload: Vec<u8>,
}

struct NackWindow {
    window_start: Instant,
    count: usize,
}

/// Pure, zero-key participant selective forwarder core (sans-IO state machine).
/// Supports bounded audio AQM backpressure, concurrent speaker capping, overload
/// detection with hysteresis, and blind cross-speaker IC4B tick bundling.
pub struct CallForwarder {
    room_tag: [u8; 8],
    cache_ttl: Duration,
    max_cache_bytes: usize,
    max_cache_packets: usize,
    max_subscriber_queue: usize,
    max_audio_queue: usize,
    max_concurrent_audio_speakers: usize,
    audio_speaker_ttl: Duration,
    max_audio_bundle_bytes: usize,
    max_out_bytes_per_sec: u64,
    max_out_packets_per_sec: u64,
    overload_recovery: Duration,
    keyframe_cooldown: Duration,

    subscriber_wants: BTreeMap<String, BTreeMap<u32, BTreeSet<u8>>>,
    routes: BTreeMap<(u32, u8), BTreeSet<String>>,
    upstream: BTreeMap<u32, Vec<u8>>,
    bundle_capable: BTreeSet<String>,
    audio_bundles: BTreeMap<String, Vec<Vec<u8>>>,
    active_audio_speakers: BTreeMap<u32, Instant>,

    rate_window_start: Option<Instant>,
    rate_window_bytes: u64,
    rate_window_packets: u64,
    last_out_bytes_per_sec: u64,
    last_out_packets_per_sec: u64,
    overloaded: bool,
    overloaded_until: Option<Instant>,

    cache: BTreeMap<CacheKey, CachedDatagram>,
    cache_order: VecDeque<CacheKey>,
    cache_bytes: usize,

    last_keyframe_at: BTreeMap<(u32, u8), Instant>,
    nack_windows: BTreeMap<String, NackWindow>,
    stats: CallForwarderStats,
}

impl CallForwarder {
    pub fn new(room_tag: [u8; 8]) -> Self {
        Self {
            room_tag,
            cache_ttl: Duration::from_millis(250),
            max_cache_bytes: 2 * 1024 * 1024,
            max_cache_packets: 2048,
            max_subscriber_queue: 128,
            max_audio_queue: 24,
            max_concurrent_audio_speakers: 0,
            audio_speaker_ttl: DEFAULT_AUDIO_SPEAKER_TTL,
            max_audio_bundle_bytes: MAX_BUNDLE_V4_BYTES,
            max_out_bytes_per_sec: 0,
            max_out_packets_per_sec: 0,
            overload_recovery: DEFAULT_OVERLOAD_RECOVERY,
            keyframe_cooldown: Duration::from_millis(500),
            subscriber_wants: BTreeMap::new(),
            routes: BTreeMap::new(),
            upstream: BTreeMap::new(),
            bundle_capable: BTreeSet::new(),
            audio_bundles: BTreeMap::new(),
            active_audio_speakers: BTreeMap::new(),
            rate_window_start: None,
            rate_window_bytes: 0,
            rate_window_packets: 0,
            last_out_bytes_per_sec: 0,
            last_out_packets_per_sec: 0,
            overloaded: false,
            overloaded_until: None,
            cache: BTreeMap::new(),
            cache_order: VecDeque::new(),
            cache_bytes: 0,
            last_keyframe_at: BTreeMap::new(),
            nack_windows: BTreeMap::new(),
            stats: CallForwarderStats::default(),
        }
    }

    /// Configures large-room audio AQM guards (concurrent speaker cap, egress budgets).
    pub fn set_audio_guards(
        &mut self,
        max_concurrent_audio_speakers: usize,
        max_audio_queue: usize,
        max_out_bytes_per_sec: u64,
        max_out_packets_per_sec: u64,
    ) {
        self.max_concurrent_audio_speakers = max_concurrent_audio_speakers;
        self.max_audio_queue = max_audio_queue.max(2);
        self.max_out_bytes_per_sec = max_out_bytes_per_sec;
        self.max_out_packets_per_sec = max_out_packets_per_sec;
    }

    pub fn set_subscriber_bundle_support(&mut self, subscriber_peer: &str, supported: bool) {
        if supported {
            self.bundle_capable.insert(subscriber_peer.to_string());
        } else {
            self.bundle_capable.remove(subscriber_peer);
            self.audio_bundles.remove(subscriber_peer);
        }
    }

    pub fn is_overloaded(&mut self, now: Instant) -> bool {
        self.roll_rate_window(now);
        self.overloaded
    }

    pub fn stats(&self) -> CallForwarderStats {
        let mut s = self.stats.clone();
        s.cache_packets = self.cache.len();
        s.cache_bytes = self.cache_bytes;
        s.overloaded = self.overloaded;
        s.out_bytes_per_sec = self.last_out_bytes_per_sec;
        s.out_packets_per_sec = self.last_out_packets_per_sec;
        s
    }

    fn roll_rate_window(&mut self, now: Instant) {
        let Some(start) = self.rate_window_start else {
            self.rate_window_start = Some(now);
            return;
        };
        let elapsed = now.saturating_duration_since(start);
        if elapsed >= Duration::from_secs(1) {
            let secs = elapsed.as_secs_f64().max(1.0);
            self.last_out_bytes_per_sec = (self.rate_window_bytes as f64 / secs) as u64;
            self.last_out_packets_per_sec = (self.rate_window_packets as f64 / secs) as u64;
            self.rate_window_start = Some(now);
            self.rate_window_bytes = 0;
            self.rate_window_packets = 0;
            if self.overloaded
                && self.overloaded_until.is_some_and(|until| now >= until)
                && !self.rate_exceeds_budget()
            {
                self.overloaded = false;
                self.overloaded_until = None;
            }
        }
    }

    fn rate_exceeds_budget(&self) -> bool {
        (self.max_out_bytes_per_sec > 0
            && (self.rate_window_bytes > self.max_out_bytes_per_sec
                || self.last_out_bytes_per_sec > self.max_out_bytes_per_sec))
            || (self.max_out_packets_per_sec > 0
                && (self.rate_window_packets > self.max_out_packets_per_sec
                    || self.last_out_packets_per_sec > self.max_out_packets_per_sec))
    }

    fn record_out(&mut self, bytes: usize, now: Instant) {
        self.roll_rate_window(now);
        self.stats.out_packets += 1;
        self.stats.out_bytes += bytes as u64;
        self.rate_window_packets += 1;
        self.rate_window_bytes += bytes as u64;
        if self.rate_exceeds_budget() {
            self.overloaded = true;
            self.overloaded_until = Some(now + self.overload_recovery);
        }
    }

    fn allow_audio_speaker(&mut self, sender_tag: u32, now: Instant) -> bool {
        if self.max_concurrent_audio_speakers == 0 {
            return true;
        }
        let ttl = self.audio_speaker_ttl;
        self.active_audio_speakers
            .retain(|_, &mut last| now.saturating_duration_since(last) <= ttl);
        if self.active_audio_speakers.contains_key(&sender_tag) {
            self.active_audio_speakers.insert(sender_tag, now);
            return true;
        }
        if self.active_audio_speakers.len() < self.max_concurrent_audio_speakers {
            self.active_audio_speakers.insert(sender_tag, now);
            return true;
        }
        self.stats.dropped_audio_speaker_cap += 1;
        false
    }

    /// Flushes queued cross-speaker opaque IC04 audio frames as IC4B bundles
    /// (or raw IC04 when only 1 frame is pending for a subscriber).
    pub fn flush_audio_bundles(&mut self, now: Instant) -> Vec<ForwarderDecision> {
        let mut out = Vec::new();
        let pending = std::mem::take(&mut self.audio_bundles);
        for (dst, frames) in pending {
            if frames.is_empty() {
                continue;
            }
            if frames.len() == 1 {
                if let Some(pkt) = frames.into_iter().next() {
                    self.record_out(pkt.len(), now);
                    out.push(ForwarderDecision {
                        dst,
                        packet: pkt,
                        priority_audio: true,
                    });
                }
                continue;
            }
            let frame_count = frames.len() as u64;
            let bundles = encode_v4_bundle(&self.room_tag, &frames, self.max_audio_bundle_bytes);
            if bundles.is_empty() {
                for pkt in frames {
                    self.record_out(pkt.len(), now);
                    out.push(ForwarderDecision {
                        dst: dst.clone(),
                        packet: pkt,
                        priority_audio: true,
                    });
                }
            } else {
                self.stats.audio_frames_bundled += frame_count;
                for bundle in bundles {
                    self.stats.audio_bundles_sent += 1;
                    self.record_out(bundle.len(), now);
                    out.push(ForwarderDecision {
                        dst: dst.clone(),
                        packet: bundle,
                        priority_audio: true,
                    });
                }
            }
        }
        out
    }

    pub fn upstream_tracks(&self, sender_tag: u32) -> Vec<u8> {
        self.upstream.get(&sender_tag).cloned().unwrap_or_default()
    }

    pub fn subscribers_for(&self, sender_tag: u32, track_id: u8) -> Vec<String> {
        self.routes
            .get(&(sender_tag, track_id))
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Updates a subscriber's wanted tracks and returns all `(sender_tag, new_union_tracks)` changes.
    pub fn set_subscriptions(
        &mut self,
        subscriber_peer: &str,
        entries: &[ForwarderSubscriptionEntry],
    ) -> Vec<(u32, Vec<u8>)> {
        let mut affected = BTreeSet::new();
        if let Some(prev) = self.subscriber_wants.remove(subscriber_peer) {
            for (sender_tag, tracks) in prev {
                affected.insert(sender_tag);
                for track_id in tracks {
                    if let Some(subs) = self.routes.get_mut(&(sender_tag, track_id)) {
                        subs.remove(subscriber_peer);
                        if subs.is_empty() {
                            self.routes.remove(&(sender_tag, track_id));
                            if track_id == TRACK_AUDIO {
                                self.active_audio_speakers.remove(&sender_tag);
                            }
                        }
                    }
                }
            }
        }

        let mut next: BTreeMap<u32, BTreeSet<u8>> = BTreeMap::new();
        if self.subscriber_wants.len() < MAX_SUBSCRIBERS || entries.is_empty() {
            for entry in entries.iter().take(MAX_SUBSCRIPTION_ENTRIES) {
                let valid: Vec<u8> = entry
                    .tracks
                    .iter()
                    .take(MAX_TRACKS_PER_ENTRY)
                    .copied()
                    .filter(|&t| is_valid_track_id(t))
                    .collect();
                if valid.is_empty() {
                    continue;
                }
                affected.insert(entry.sender_tag);
                let set = next.entry(entry.sender_tag).or_default();
                for t in valid {
                    set.insert(t);
                    self.routes
                        .entry((entry.sender_tag, t))
                        .or_default()
                        .insert(subscriber_peer.to_string());
                }
            }
        }
        if !next.is_empty() {
            self.subscriber_wants
                .insert(subscriber_peer.to_string(), next);
        }

        let mut changes = Vec::new();
        for sender_tag in affected {
            let mut union = Vec::new();
            for track_id in 1u8..=4u8 {
                if self
                    .routes
                    .get(&(sender_tag, track_id))
                    .is_some_and(|s| !s.is_empty())
                {
                    union.push(track_id);
                }
            }
            let prev = self.upstream.get(&sender_tag).cloned().unwrap_or_default();
            if prev != union {
                if union.is_empty() {
                    self.upstream.remove(&sender_tag);
                } else {
                    self.upstream.insert(sender_tag, union.clone());
                }
                changes.push((sender_tag, union));
            }
        }
        changes
    }

    pub fn remove_subscriber(&mut self, subscriber_peer: &str) -> Vec<(u32, Vec<u8>)> {
        self.nack_windows.remove(subscriber_peer);
        self.bundle_capable.remove(subscriber_peer);
        self.audio_bundles.remove(subscriber_peer);
        self.set_subscriptions(subscriber_peer, &[])
    }

    fn prune_cache(&mut self, now: Instant) {
        while let Some(&front) = self.cache_order.front() {
            let expired = self
                .cache
                .get(&front)
                .is_none_or(|item| now.saturating_duration_since(item.created_at) > self.cache_ttl);
            if !expired {
                break;
            }
            self.cache_order.pop_front();
            if let Some(removed) = self.cache.remove(&front) {
                self.cache_bytes = self.cache_bytes.saturating_sub(removed.payload.len());
            }
        }
        while self.cache.len() > self.max_cache_packets || self.cache_bytes > self.max_cache_bytes {
            let Some(old) = self.cache_order.pop_front() else {
                break;
            };
            if let Some(removed) = self.cache.remove(&old) {
                self.cache_bytes = self.cache_bytes.saturating_sub(removed.payload.len());
            }
        }
    }

    fn remember_packet(&mut self, key: CacheKey, payload: &[u8], now: Instant) {
        self.prune_cache(now);
        if self.cache.contains_key(&key) {
            return;
        }
        self.cache_bytes += payload.len();
        self.cache.insert(
            key,
            CachedDatagram {
                created_at: now,
                payload: payload.to_vec(),
            },
        );
        self.cache_order.push_back(key);
        self.prune_cache(now);
    }

    /// Coalesces downstream keyframe storms into bounded upstream PLIs (500ms cooldown).
    pub fn should_forward_keyframe(&mut self, sender_tag: u32, track_id: u8, now: Instant) -> bool {
        let key = (sender_tag, track_id);
        if self
            .last_keyframe_at
            .get(&key)
            .is_some_and(|&at| now.saturating_duration_since(at) < self.keyframe_cooldown)
        {
            self.stats.keyframes_coalesced += 1;
            return false;
        }
        if self.last_keyframe_at.len() >= MAX_KEYFRAME_TRACKS
            && !self.last_keyframe_at.contains_key(&key)
        {
            self.last_keyframe_at
                .retain(|_, &mut at| now.saturating_duration_since(at) < self.keyframe_cooldown);
            if self.last_keyframe_at.len() >= MAX_KEYFRAME_TRACKS {
                return false;
            }
        }
        self.last_keyframe_at.insert(key, now);
        true
    }

    /// Serves rate-limited downstream fragment NACKs directly from local bounded cache.
    pub fn resolve_nack(
        &mut self,
        subscriber_peer: &str,
        nack: &CallV4Nack,
        now: Instant,
    ) -> Vec<Vec<u8>> {
        self.prune_cache(now);
        let subscribed = self
            .routes
            .get(&(nack.sender_tag, nack.track_id))
            .is_some_and(|s| s.contains(subscriber_peer));
        if !subscribed {
            return Vec::new();
        }
        let window = self
            .nack_windows
            .entry(subscriber_peer.to_string())
            .or_insert(NackWindow {
                window_start: now,
                count: 0,
            });
        if now.saturating_duration_since(window.window_start) >= Duration::from_secs(1) {
            window.window_start = now;
            window.count = 0;
        }
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for &frag in nack.missing.iter().take(MAX_NACK_MISSING_PER_PACKET) {
            if window.count >= MAX_NACK_PACKETS_PER_SEC {
                break;
            }
            if !seen.insert(frag) {
                continue;
            }
            window.count += 1;
            let key = (nack.sender_tag, nack.track_id, nack.seq, frag);
            if let Some(cached) = self.cache.get(&key) {
                self.stats.nacks_served_locally += 1;
                self.stats.out_packets += 1;
                self.stats.out_bytes += cached.payload.len() as u64;
                out.push(cached.payload.clone());
            }
        }
        out
    }

    /// Zero-key blind packet routing with depth-2 sender verification, encryption check,
    /// audio priority, and discardable-frame AQM.
    pub fn ingest_datagram<F>(
        &mut self,
        from_peer: &str,
        packet: &[u8],
        now: Instant,
        mut queue_depth: F,
    ) -> Vec<ForwarderDecision>
    where
        F: FnMut(&str) -> usize,
    {
        let Some(parsed) = peek_header(packet) else {
            return Vec::new();
        };
        let h = parsed.header;
        if h.room_tag != self.room_tag || (h.flags & FLAG_ENCRYPTED) == 0 {
            return Vec::new();
        }
        // Depth-2 invariant: a helper only forwards packets received directly from the sender peer.
        if sender_tag_from_peer(from_peer) != Some(h.sender_tag) {
            return Vec::new();
        }
        self.stats.in_packets += 1;
        self.stats.in_bytes += packet.len() as u64;

        if h.track_id != TRACK_AUDIO {
            self.remember_packet(
                (h.sender_tag, h.track_id, h.seq, parsed.frag_index),
                packet,
                now,
            );
        }

        let is_audio = h.track_id == TRACK_AUDIO;
        let subs: Vec<String> = match self.routes.get(&(h.sender_tag, h.track_id)) {
            Some(set) => set.iter().cloned().collect(),
            None => return Vec::new(),
        };
        if is_audio && !self.allow_audio_speaker(h.sender_tag, now) {
            return Vec::new();
        }
        let is_keyframe = (h.flags & FLAG_KEYFRAME) != 0;
        let is_discardable = (h.flags & FLAG_DISCARDABLE) != 0;
        let aqm_threshold = (self.max_subscriber_queue * 6) / 10;
        let mut decisions = Vec::with_capacity(subs.len());
        for dst in subs {
            if dst == from_peer {
                continue;
            }
            let depth = queue_depth(&dst);
            if is_audio {
                if depth >= self.max_audio_queue {
                    self.stats.dropped_audio_backpressure += 1;
                    continue;
                }
                if self.bundle_capable.contains(&dst) {
                    let q = self.audio_bundles.entry(dst).or_default();
                    if q.len() < self.max_audio_queue {
                        q.push(packet.to_vec());
                    } else {
                        self.stats.dropped_audio_backpressure += 1;
                    }
                    continue;
                }
            } else {
                if is_discardable && depth >= aqm_threshold {
                    self.stats.dropped_discardable += 1;
                    continue;
                }
                if (!is_keyframe && depth >= self.max_subscriber_queue)
                    || depth >= self.max_subscriber_queue.saturating_mul(2)
                {
                    self.stats.dropped_backpressure += 1;
                    continue;
                }
            }
            self.record_out(packet.len(), now);
            decisions.push(ForwarderDecision {
                dst,
                packet: packet.to_vec(),
                priority_audio: is_audio,
            });
        }
        decisions
    }
}
