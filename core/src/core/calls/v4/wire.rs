//! IC04 binary datagram header, zero-copy blind inspection, fragmentation,
//! and bounded multi-sender/multi-track reassembly with local NACK tracking.
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};

pub const PORT_V4: u16 = 39513;
pub const HEADER_V4: usize = 36;
pub const CHUNK_V4: usize = 1100;
pub const MAX_AUDIO_V4_BYTES: usize = 1320;
pub const MAX_VIDEO_V4_BYTES: usize = 262_176;

/// IC4B: Cross-speaker opaque IC04 bundle envelope for same-tick helper fanout.
/// Fixed 13-byte header: [0..4] "IC4B" | [4..12] room_tag | [12] count (1..32)
/// followed by repeated [2B len BE][len bytes raw IC04 packet].
pub const BUNDLE_V4_HEADER: usize = 13;
pub const MAX_BUNDLE_V4_BYTES: usize = 1180;
pub const MAX_BUNDLE_V4_ITEMS: usize = 32;

pub const TRACK_AUDIO: u8 = 1;
pub const TRACK_VIDEO_LOW: u8 = 2;
pub const TRACK_VIDEO_HIGH: u8 = 3;
pub const TRACK_SCREEN: u8 = 4;

pub const FLAG_KEYFRAME: u8 = 0x01;
pub const FLAG_DISCARDABLE: u8 = 0x02;
pub const FLAG_ENCRYPTED: u8 = 0x04;
const VALID_FLAGS_MASK: u8 = FLAG_KEYFRAME | FLAG_DISCARDABLE | FLAG_ENCRYPTED;

const FRAME_TTL: Duration = Duration::from_millis(250);
const COMPLETED_TTL: Duration = Duration::from_secs(10);
const NACK_DELAY: Duration = Duration::from_millis(40);
const NACK_RETRY: Duration = Duration::from_millis(50);
const MAX_NACK_ATTEMPTS: u8 = 2;
const MAX_PARTIAL: usize = 48;
const MAX_COMPLETED: usize = 512;
const MAX_TRACKED_TRACKS: usize = 256;
const REPLAY_WINDOW: u32 = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallV4Header {
    pub room_tag: [u8; 8],
    pub sender_tag: u32,
    pub track_id: u8,
    pub flags: u8,
    pub key_epoch: u16,
    pub seq: u32,
    pub timestamp_us: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallV4PacketHeader {
    pub header: CallV4Header,
    pub frag_index: u16,
    pub frag_count: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallV4Frame {
    pub header: CallV4Header,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallV4Nack {
    pub sender_tag: u32,
    pub track_id: u8,
    pub seq: u32,
    pub missing: Vec<u16>,
}

#[inline]
pub fn is_valid_track_id(track_id: u8) -> bool {
    matches!(
        track_id,
        TRACK_AUDIO | TRACK_VIDEO_LOW | TRACK_VIDEO_HIGH | TRACK_SCREEN
    )
}

#[inline]
pub fn is_v4_packet(packet: &[u8]) -> bool {
    packet.len() > HEADER_V4 && packet.starts_with(b"IC04")
}

#[inline]
pub fn is_v4_bundle(packet: &[u8]) -> bool {
    packet.len() > BUNDLE_V4_HEADER + 2 && packet.starts_with(b"IC4B")
}

/// Packs opaque encrypted IC04 packets into bounded IC4B bundle datagrams
/// bit-for-bit interoperable with `@iris/calls 0.1.4` `encodeCallV4Bundle`.
pub fn encode_v4_bundle(
    room_tag: &[u8; 8],
    packets: &[Vec<u8>],
    max_bytes: usize,
) -> Vec<Vec<u8>> {
    if packets.is_empty() {
        return Vec::new();
    }
    let min_cap = BUNDLE_V4_HEADER + 2 + HEADER_V4 + 1;
    let cap = max_bytes.clamp(min_cap, MAX_BUNDLE_V4_BYTES);
    let mut out = Vec::new();
    let mut batch: Vec<&[u8]> = Vec::new();
    let mut batch_bytes = BUNDLE_V4_HEADER;

    let flush = |batch: &mut Vec<&[u8]>, batch_bytes: &mut usize, out: &mut Vec<Vec<u8>>| {
        if batch.is_empty() {
            return;
        }
        let mut buf = Vec::with_capacity(*batch_bytes);
        buf.extend_from_slice(b"IC4B");
        buf.extend_from_slice(room_tag);
        buf.push(batch.len() as u8);
        for pkt in batch.iter() {
            buf.extend_from_slice(&(pkt.len() as u16).to_be_bytes());
            buf.extend_from_slice(pkt);
        }
        out.push(buf);
        batch.clear();
        *batch_bytes = BUNDLE_V4_HEADER;
    };

    for pkt in packets {
        if !is_v4_packet(pkt) || pkt.len() > HEADER_V4 + CHUNK_V4 {
            continue;
        }
        let needed = 2 + pkt.len();
        if BUNDLE_V4_HEADER + needed > cap {
            flush(&mut batch, &mut batch_bytes, &mut out);
            continue;
        }
        if batch.len() >= MAX_BUNDLE_V4_ITEMS || batch_bytes + needed > cap {
            flush(&mut batch, &mut batch_bytes, &mut out);
        }
        batch.push(pkt.as_slice());
        batch_bytes += needed;
    }
    flush(&mut batch, &mut batch_bytes, &mut out);
    out
}

/// Zero-copy unpacker returning slices of each inner IC04 packet.
pub fn decode_v4_bundle<'a>(
    packet: &'a [u8],
    expected_room_tag: Option<&[u8; 8]>,
) -> Option<Vec<&'a [u8]>> {
    if !is_v4_bundle(packet) || packet.len() > MAX_BUNDLE_V4_BYTES {
        return None;
    }
    if let Some(expected) = expected_room_tag {
        if packet.get(4..12)? != expected {
            return None;
        }
    }
    let count = usize::from(*packet.get(12)?);
    if count == 0 || count > MAX_BUNDLE_V4_ITEMS {
        return None;
    }
    let mut items = Vec::with_capacity(count);
    let mut offset = BUNDLE_V4_HEADER;
    for _ in 0..count {
        let len_bytes: [u8; 2] = packet.get(offset..offset + 2)?.try_into().ok()?;
        let len = usize::from(u16::from_be_bytes(len_bytes));
        offset += 2;
        if len <= HEADER_V4 || len > HEADER_V4 + CHUNK_V4 {
            return None;
        }
        let slice = packet.get(offset..offset + len)?;
        if !is_v4_packet(slice) {
            return None;
        }
        if let Some(expected) = expected_room_tag {
            if slice.get(4..12)? != expected {
                return None;
            }
        }
        items.push(slice);
        offset += len;
    }
    if offset != packet.len() {
        return None;
    }
    Some(items)
}

pub fn compute_room_tag(room_id: &str) -> [u8; 8] {
    let mut hasher = Sha256::new();
    hasher.update(b"iris-call-v4-room:");
    hasher.update(room_id.as_bytes());
    let digest = hasher.finalize();
    let mut tag = [0u8; 8];
    if let Some(prefix) = digest.get(..8) {
        tag.copy_from_slice(prefix);
    }
    tag
}

pub fn sender_tag_from_peer(canonical_peer: &str) -> Option<u32> {
    let clean = canonical_peer.trim();
    if !clean.is_ascii() {
        return None;
    }
    let slice = if clean.len() == 66 {
        clean.get(2..10)?
    } else if clean.len() == 64 {
        clean.get(..8)?
    } else {
        return None;
    };
    u32::from_str_radix(slice, 16).ok()
}

pub fn build_aad(h: &CallV4Header) -> [u8; 32] {
    let mut aad = [0u8; 32];
    aad[0..4].copy_from_slice(b"IC04");
    aad[4..12].copy_from_slice(&h.room_tag);
    aad[12..16].copy_from_slice(&h.sender_tag.to_be_bytes());
    aad[16] = h.track_id;
    aad[17] = h.flags & VALID_FLAGS_MASK;
    aad[18..20].copy_from_slice(&h.key_epoch.to_be_bytes());
    aad[20..24].copy_from_slice(&h.seq.to_be_bytes());
    aad[24..32].copy_from_slice(&h.timestamp_us.to_be_bytes());
    aad
}

/// Zero-copy blind header inspection for forwarders and demuxers.
pub fn peek_header(packet: &[u8]) -> Option<CallV4PacketHeader> {
    if packet.len() <= HEADER_V4 || packet.len() > HEADER_V4 + CHUNK_V4 {
        return None;
    }
    if packet.get(..4)? != b"IC04" {
        return None;
    }
    let track_id = *packet.get(16)?;
    let flags = *packet.get(17)?;
    if !is_valid_track_id(track_id) || (flags & !VALID_FLAGS_MASK) != 0 {
        return None;
    }
    let mut room_tag = [0u8; 8];
    room_tag.copy_from_slice(packet.get(4..12)?);
    let sender_tag = u32::from_be_bytes(packet.get(12..16)?.try_into().ok()?);
    let key_epoch = u16::from_be_bytes(packet.get(18..20)?.try_into().ok()?);
    let seq = u32::from_be_bytes(packet.get(20..24)?.try_into().ok()?);
    let timestamp_us = u64::from_be_bytes(packet.get(24..32)?.try_into().ok()?);
    let frag_index = u16::from_be_bytes(packet.get(32..34)?.try_into().ok()?);
    let frag_count = u16::from_be_bytes(packet.get(34..36)?.try_into().ok()?);

    let max = if track_id == TRACK_AUDIO {
        MAX_AUDIO_V4_BYTES
    } else {
        MAX_VIDEO_V4_BYTES
    };
    let max_frags = max.div_ceil(CHUNK_V4) as u16;
    if frag_count == 0
        || frag_count > max_frags
        || frag_index >= frag_count
        || (frag_index + 1 < frag_count && packet.len() != HEADER_V4 + CHUNK_V4)
    {
        return None;
    }
    Some(CallV4PacketHeader {
        header: CallV4Header {
            room_tag,
            sender_tag,
            track_id,
            flags,
            key_epoch,
            seq,
            timestamp_us,
        },
        frag_index,
        frag_count,
    })
}

pub fn encode_frame(frame: &CallV4Frame) -> Vec<Vec<u8>> {
    let h = &frame.header;
    let max = if h.track_id == TRACK_AUDIO {
        MAX_AUDIO_V4_BYTES
    } else {
        MAX_VIDEO_V4_BYTES
    };
    if !is_valid_track_id(h.track_id)
        || (h.flags & !VALID_FLAGS_MASK) != 0
        || frame.payload.is_empty()
        || frame.payload.len() > max
    {
        return Vec::new();
    }
    let frag_count = frame.payload.len().div_ceil(CHUNK_V4) as u16;
    let aad = build_aad(h);
    frame
        .payload
        .chunks(CHUNK_V4)
        .enumerate()
        .map(|(index, chunk)| {
            let mut pkt = Vec::with_capacity(HEADER_V4 + chunk.len());
            pkt.extend_from_slice(&aad);
            pkt.extend_from_slice(&(index as u16).to_be_bytes());
            pkt.extend_from_slice(&frag_count.to_be_bytes());
            pkt.extend_from_slice(chunk);
            pkt
        })
        .collect()
}

struct PartialFrame {
    created: Instant,
    nack_at: Option<Instant>,
    attempts: u8,
    header: CallV4Header,
    received: usize,
    bytes: usize,
    chunks: Vec<Option<Vec<u8>>>,
}

type FrameKey = (u32, u8, u32);
type TrackKey = (u32, u8);

struct ReplayWindow {
    highest: u32,
    seen: std::collections::BTreeSet<u32>,
}

pub struct CallV4Receiver {
    room_tag: [u8; 8],
    defer_replay_commit: bool,
    partial: BTreeMap<FrameKey, PartialFrame>,
    partial_order: VecDeque<FrameKey>,
    completed: BTreeMap<FrameKey, Instant>,
    completed_order: VecDeque<FrameKey>,
    replay: BTreeMap<TrackKey, ReplayWindow>,
    highest: BTreeMap<TrackKey, u32>,
    first: BTreeMap<TrackKey, u32>,
}

impl CallV4Receiver {
    pub fn new(room_tag: [u8; 8]) -> Self {
        Self::with_deferred_replay(room_tag, false)
    }

    /// Defers anti-replay commits until `accept_verified` is called after AEAD
    /// authentication succeeds, preventing unauthenticated pre-AEAD replay poisoning.
    pub fn new_deferred(room_tag: [u8; 8]) -> Self {
        Self::with_deferred_replay(room_tag, true)
    }

    fn with_deferred_replay(room_tag: [u8; 8], defer_replay_commit: bool) -> Self {
        Self {
            room_tag,
            defer_replay_commit,
            partial: BTreeMap::new(),
            partial_order: VecDeque::new(),
            completed: BTreeMap::new(),
            completed_order: VecDeque::new(),
            replay: BTreeMap::new(),
            highest: BTreeMap::new(),
            first: BTreeMap::new(),
        }
    }

    pub fn highest_seq(&self, sender_tag: u32, track_id: u8) -> Option<u32> {
        self.highest.get(&(sender_tag, track_id)).copied()
    }

    pub fn first_seq(&self, sender_tag: u32, track_id: u8) -> Option<u32> {
        self.first.get(&(sender_tag, track_id)).copied()
    }

    pub fn reset_track(&mut self, sender_tag: u32, track_id: u8) {
        self.highest.remove(&(sender_tag, track_id));
        self.first.remove(&(sender_tag, track_id));
        self.replay.remove(&(sender_tag, track_id));
        self.partial
            .retain(|&(s, t, _), _| !(s == sender_tag && t == track_id));
        self.partial_order
            .retain(|&(s, t, _)| !(s == sender_tag && t == track_id));
    }

    pub fn remove_sender(&mut self, sender_tag: u32) {
        self.highest.retain(|&(s, _), _| s != sender_tag);
        self.first.retain(|&(s, _), _| s != sender_tag);
        self.replay.retain(|&(s, _), _| s != sender_tag);
        self.partial.retain(|&(s, _, _), _| s != sender_tag);
        self.partial_order.retain(|&(s, _, _)| s != sender_tag);
        self.completed.retain(|&(s, _, _), _| s != sender_tag);
        self.completed_order.retain(|&(s, _, _)| s != sender_tag);
    }

    fn is_replayed(&self, sender_tag: u32, track_id: u8, seq: u32) -> bool {
        let Some(state) = self.replay.get(&(sender_tag, track_id)) else {
            return false;
        };
        if state.seen.contains(&seq) {
            return true;
        }
        let behind = state.highest.wrapping_sub(seq);
        behind > 0 && behind < 0x8000_0000 && behind >= REPLAY_WINDOW
    }

    /// Commits a frame to the sliding anti-replay window after AEAD verification succeeds.
    pub fn accept_verified(&mut self, header: &CallV4Header, now: Instant) -> bool {
        if self.is_replayed(header.sender_tag, header.track_id, header.seq) {
            return false;
        }
        let t_key = (header.sender_tag, header.track_id);
        if self.replay.contains_key(&t_key) || self.replay.len() < MAX_TRACKED_TRACKS {
            match self.replay.get_mut(&t_key) {
                None => {
                    let mut seen = std::collections::BTreeSet::new();
                    seen.insert(header.seq);
                    self.replay.insert(
                        t_key,
                        ReplayWindow {
                            highest: header.seq,
                            seen,
                        },
                    );
                }
                Some(state) => {
                    let ahead = header.seq.wrapping_sub(state.highest);
                    if ahead > 0 && ahead < 0x8000_0000 {
                        state.highest = header.seq;
                        let highest = state.highest;
                        state.seen.retain(|&s| {
                            let behind = highest.wrapping_sub(s);
                            !(behind >= REPLAY_WINDOW && behind < 0x8000_0000)
                        });
                    }
                    state.seen.insert(header.seq);
                }
            }
        }
        self.record_completed((header.sender_tag, header.track_id, header.seq), now);
        true
    }

    fn expire(&mut self, now: Instant) {
        self.partial
            .retain(|_, f| now.saturating_duration_since(f.created) <= FRAME_TTL);
        self.partial_order.retain(|k| self.partial.contains_key(k));
        self.completed
            .retain(|_, &mut at| now.saturating_duration_since(at) <= COMPLETED_TTL);
        self.completed_order
            .retain(|k| self.completed.contains_key(k));
    }

    fn record_completed(&mut self, key: FrameKey, now: Instant) {
        if self.completed.insert(key, now).is_none() {
            self.completed_order.push_back(key);
        }
        while self.completed.len() > MAX_COMPLETED {
            if let Some(old) = self.completed_order.pop_front() {
                self.completed.remove(&old);
            } else {
                break;
            }
        }
    }

    pub fn missing_nacks(&mut self, now: Instant) -> Vec<CallV4Nack> {
        self.expire(now);
        let mut out = Vec::new();
        for frame in self.partial.values_mut() {
            if frame.header.track_id == TRACK_AUDIO
                || frame.attempts >= MAX_NACK_ATTEMPTS
                || now.saturating_duration_since(frame.created) < NACK_DELAY
                || frame
                    .nack_at
                    .is_some_and(|at| now.saturating_duration_since(at) < NACK_RETRY)
            {
                continue;
            }
            let missing: Vec<u16> = frame
                .chunks
                .iter()
                .enumerate()
                .filter_map(|(i, c)| c.is_none().then_some(i as u16))
                .take(64)
                .collect();
            if missing.is_empty() {
                continue;
            }
            frame.nack_at = Some(now);
            frame.attempts += 1;
            out.push(CallV4Nack {
                sender_tag: frame.header.sender_tag,
                track_id: frame.header.track_id,
                seq: frame.header.seq,
                missing,
            });
            if out.len() >= 4 {
                break;
            }
        }
        out
    }

    pub fn receive(&mut self, packet: &[u8], now: Instant) -> Option<CallV4Frame> {
        self.expire(now);
        let parsed = peek_header(packet)?;
        let h = parsed.header;
        if h.room_tag != self.room_tag {
            return None;
        }

        let t_key = (h.sender_tag, h.track_id);
        if self.highest.contains_key(&t_key) || self.highest.len() < MAX_TRACKED_TRACKS {
            self.first.entry(t_key).or_insert(h.seq);
            let update_high = self
                .highest
                .get(&t_key)
                .is_none_or(|&prev| h.seq.wrapping_sub(prev) < 0x8000_0000);
            if update_high {
                self.highest.insert(t_key, h.seq);
            }
        }

        let f_key = (h.sender_tag, h.track_id, h.seq);
        if self.completed.contains_key(&f_key) || self.is_replayed(h.sender_tag, h.track_id, h.seq)
        {
            return None;
        }

        let max = if h.track_id == TRACK_AUDIO {
            MAX_AUDIO_V4_BYTES
        } else {
            MAX_VIDEO_V4_BYTES
        };
        let body = packet.get(HEADER_V4..)?;
        if parsed.frag_count == 1 {
            if body.len() > max {
                return None;
            }
            if !self.defer_replay_commit {
                self.accept_verified(&h, now);
            }
            return Some(CallV4Frame {
                header: h,
                payload: body.to_vec(),
            });
        }

        if !self.partial.contains_key(&f_key) {
            while self.partial.len() >= MAX_PARTIAL {
                if let Some(old) = self.partial_order.pop_front() {
                    self.partial.remove(&old);
                } else {
                    break;
                }
            }
            self.partial.insert(
                f_key,
                PartialFrame {
                    created: now,
                    nack_at: None,
                    attempts: 0,
                    header: h,
                    received: 0,
                    bytes: 0,
                    chunks: vec![None; parsed.frag_count as usize],
                },
            );
            self.partial_order.push_back(f_key);
        }

        let entry = self.partial.get_mut(&f_key)?;
        if entry.chunks.len() != parsed.frag_count as usize
            || entry.header != h
            || entry
                .chunks
                .get(parsed.frag_index as usize)
                .is_none_or(Option::is_some)
        {
            return None;
        }
        entry.bytes += body.len();
        if entry.bytes > max {
            self.partial.remove(&f_key);
            return None;
        }
        let slot = entry.chunks.get_mut(parsed.frag_index as usize)?;
        *slot = Some(body.to_vec());
        entry.received += 1;
        if entry.received != entry.chunks.len() {
            return None;
        }

        let finished = self.partial.remove(&f_key)?;
        let mut payload = Vec::with_capacity(finished.bytes);
        for chunk in finished.chunks.into_iter().flatten() {
            payload.extend_from_slice(&chunk);
        }
        if !self.defer_replay_commit {
            self.accept_verified(&finished.header, now);
        }
        Some(CallV4Frame {
            header: finished.header,
            payload,
        })
    }
}
