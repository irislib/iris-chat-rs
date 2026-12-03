//! IC04 binary datagram header, zero-copy blind inspection, fragmentation,
//! and bounded multi-sender/multi-track reassembly with local NACK tracking.
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};

pub const PORT_V4: u16 = 39512;
pub const HEADER_V4: usize = 36;
pub const CHUNK_V4: usize = 1100;
pub const MAX_AUDIO_V4_BYTES: usize = 1320;
pub const MAX_VIDEO_V4_BYTES: usize = 262_176;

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

pub struct CallV4Receiver {
    room_tag: [u8; 8],
    partial: BTreeMap<FrameKey, PartialFrame>,
    partial_order: VecDeque<FrameKey>,
    completed: BTreeMap<FrameKey, Instant>,
    completed_order: VecDeque<FrameKey>,
    highest: BTreeMap<TrackKey, u32>,
    first: BTreeMap<TrackKey, u32>,
}

impl CallV4Receiver {
    pub fn new(room_tag: [u8; 8]) -> Self {
        Self {
            room_tag,
            partial: BTreeMap::new(),
            partial_order: VecDeque::new(),
            completed: BTreeMap::new(),
            completed_order: VecDeque::new(),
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
        self.partial
            .retain(|&(s, t, _), _| !(s == sender_tag && t == track_id));
        self.partial_order
            .retain(|&(s, t, _)| !(s == sender_tag && t == track_id));
    }

    pub fn remove_sender(&mut self, sender_tag: u32) {
        self.highest.retain(|&(s, _), _| s != sender_tag);
        self.first.retain(|&(s, _), _| s != sender_tag);
        self.partial.retain(|&(s, _, _), _| s != sender_tag);
        self.partial_order.retain(|&(s, _, _)| s != sender_tag);
        self.completed.retain(|&(s, _, _), _| s != sender_tag);
        self.completed_order.retain(|&(s, _, _)| s != sender_tag);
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
        if self.completed.contains_key(&f_key) {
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
            self.record_completed(f_key, now);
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
        self.record_completed(f_key, now);
        Some(CallV4Frame {
            header: finished.header,
            payload,
        })
    }
}
