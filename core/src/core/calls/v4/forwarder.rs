//! Embedded pure-P2P selective forwarding state machine for encrypted IC04 datagrams.
//! Runs inside eligible foreground desktop participants without decrypting or transcoding relayed media.
use super::wire::{
    is_valid_track_id, peek_header, sender_tag_from_peer, CallV4Nack, FLAG_DISCARDABLE,
    FLAG_ENCRYPTED, FLAG_KEYFRAME, TRACK_AUDIO,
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
    pub keyframes_coalesced: u64,
    pub cache_packets: usize,
    pub cache_bytes: usize,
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
pub struct CallForwarder {
    room_tag: [u8; 8],
    cache_ttl: Duration,
    max_cache_bytes: usize,
    max_cache_packets: usize,
    max_subscriber_queue: usize,
    keyframe_cooldown: Duration,

    subscriber_wants: BTreeMap<String, BTreeMap<u32, BTreeSet<u8>>>,
    routes: BTreeMap<(u32, u8), BTreeSet<String>>,
    upstream: BTreeMap<u32, Vec<u8>>,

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
            keyframe_cooldown: Duration::from_millis(500),
            subscriber_wants: BTreeMap::new(),
            routes: BTreeMap::new(),
            upstream: BTreeMap::new(),
            cache: BTreeMap::new(),
            cache_order: VecDeque::new(),
            cache_bytes: 0,
            last_keyframe_at: BTreeMap::new(),
            nack_windows: BTreeMap::new(),
            stats: CallForwarderStats::default(),
        }
    }

    pub fn stats(&self) -> CallForwarderStats {
        let mut s = self.stats.clone();
        s.cache_packets = self.cache.len();
        s.cache_bytes = self.cache_bytes;
        s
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

        let Some(subs) = self.routes.get(&(h.sender_tag, h.track_id)) else {
            return Vec::new();
        };
        let is_audio = h.track_id == TRACK_AUDIO;
        let is_keyframe = (h.flags & FLAG_KEYFRAME) != 0;
        let is_discardable = (h.flags & FLAG_DISCARDABLE) != 0;
        let aqm_threshold = (self.max_subscriber_queue * 6) / 10;

        let mut decisions = Vec::with_capacity(subs.len());
        for dst in subs {
            if dst == from_peer {
                continue;
            }
            if !is_audio {
                let depth = queue_depth(dst);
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
            self.stats.out_packets += 1;
            self.stats.out_bytes += packet.len() as u64;
            decisions.push(ForwarderDecision {
                dst: dst.clone(),
                packet: packet.to_vec(),
                priority_audio: is_audio,
            });
        }
        decisions
    }
}
