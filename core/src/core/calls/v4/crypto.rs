//! IC04 SFrame-style ChaCha20-Poly1305 E2EE, parity-independent FIPS ECDH
//! sender-key wrapping, epoch revocation, and BIP-340 Schnorr origin commits.
//!
//! Bit-for-bit interoperable with TypeScript `callCrypto.ts` (`@fips/core`).
use super::wire::{build_aad, is_valid_track_id, CallV4Header};
use hmac::{Hmac, Mac};
use nostr::secp256k1::{
    ecdh::shared_secret_point, schnorr::Signature, All, Keypair, Message, PublicKey, Secp256k1,
    SecretKey, VerifyOnly, XOnlyPublicKey,
};
use rand::RngCore;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::{Duration, Instant},
};

type HmacSha256 = Hmac<Sha256>;

const MEDIA_KEY_INFO: &[u8] = b"iris-call-v4-media-key";
const KEY_WRAP_INFO: &[u8] = b"iris-call-v4-key-wrap";
const ORIGIN_COMMIT_PREFIX: &[u8] = b"iris-call-v4-origin-commit:";
const REMOTE_EPOCH_GRACE: Duration = Duration::from_secs(3);
const MAX_OBSERVED: usize = 512;
const MAX_REMOTE_SENDERS: usize = 128;

#[inline]
fn media_counter(track_id: u8, key_epoch: u16, seq: u32) -> u64 {
    (u64::from(track_id) << 56) | (u64::from(key_epoch) << 40) | u64::from(seq)
}

#[inline]
fn noise_nonce(counter: u64) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[4..12].copy_from_slice(&counter.to_le_bytes());
    Nonce::assume_unique_for_key(bytes)
}

/// RFC 5869 HKDF-SHA256 producing 32 bytes (single T(1) block).
pub fn hkdf_sha256_32(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let Ok(mut extract) =
        <HmacSha256 as Mac>::new_from_slice(if salt.is_empty() { &[0u8; 32] } else { salt })
    else {
        return [0u8; 32];
    };
    extract.update(ikm);
    let prk = extract.finalize().into_bytes();

    let Ok(mut expand) = <HmacSha256 as Mac>::new_from_slice(&prk) else {
        return [0u8; 32];
    };
    expand.update(info);
    expand.update(&[1u8]);
    let okm = expand.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&okm);
    out
}

pub fn derive_media_key(sender_secret: &[u8; 32], room_tag: &[u8; 8]) -> [u8; 32] {
    hkdf_sha256_32(sender_secret, room_tag, MEDIA_KEY_INFO)
}

fn aead_seal_with_key(
    less_safe: &LessSafeKey,
    counter: u64,
    plaintext: &[u8],
    aad: &[u8],
) -> Option<Vec<u8>> {
    let mut in_out = Vec::with_capacity(plaintext.len() + 16);
    in_out.extend_from_slice(plaintext);
    less_safe
        .seal_in_place_append_tag(noise_nonce(counter), Aad::from(aad), &mut in_out)
        .ok()?;
    Some(in_out)
}

fn aead_open_with_key(
    less_safe: &LessSafeKey,
    counter: u64,
    ciphertext: &[u8],
    aad: &[u8],
) -> Option<Vec<u8>> {
    if ciphertext.len() <= 16 {
        return None;
    }
    let mut buf = ciphertext.to_vec();
    let plain = less_safe
        .open_in_place(noise_nonce(counter), Aad::from(aad), &mut buf)
        .ok()?;
    Some(plain.to_vec())
}

fn aead_seal(key: &[u8; 32], counter: u64, plaintext: &[u8], aad: &[u8]) -> Option<Vec<u8>> {
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key).ok()?;
    let less_safe = LessSafeKey::new(unbound);
    aead_seal_with_key(&less_safe, counter, plaintext, aad)
}

fn aead_open(key: &[u8; 32], counter: u64, ciphertext: &[u8], aad: &[u8]) -> Option<Vec<u8>> {
    if ciphertext.len() <= 16 {
        return None;
    }
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key).ok()?;
    let less_safe = LessSafeKey::new(unbound);
    aead_open_with_key(&less_safe, counter, ciphertext, aad)
}

pub fn seal_frame(
    media_key: &[u8; 32],
    header: &CallV4Header,
    plaintext: &[u8],
) -> Option<Vec<u8>> {
    let aad = build_aad(header);
    aead_seal(
        media_key,
        media_counter(header.track_id, header.key_epoch, header.seq),
        plaintext,
        &aad,
    )
}

pub fn open_frame(
    media_key: &[u8; 32],
    header: &CallV4Header,
    ciphertext: &[u8],
) -> Option<Vec<u8>> {
    let aad = build_aad(header);
    aead_open(
        media_key,
        media_counter(header.track_id, header.key_epoch, header.seq),
        ciphertext,
        &aad,
    )
}

pub fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    let bytes = hex.as_bytes();
    let (chunks, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(chunks.len());
    for pair in chunks {
        let s = std::str::from_utf8(pair).ok()?;
        out.push(u8::from_str_radix(s, 16).ok()?);
    }
    Some(out)
}

/// Parity-independent FIPS Noise ECDH: SHA-256 of the raw secp256k1 x-coordinate.
/// Matches `@fips/core::ecdh` and `nvpn-fips-core::noise::handshake::ecdh`.
pub fn fips_ecdh(local_secret: &[u8; 32], peer_compressed_hex: &str) -> Option<[u8; 32]> {
    let secret = SecretKey::from_slice(local_secret).ok()?;
    let clean = peer_compressed_hex.trim();
    let peer_bytes = match clean.len() {
        66 if clean.starts_with("02") || clean.starts_with("03") => hex_decode(clean)?,
        64 => {
            let mut out = Vec::with_capacity(33);
            out.push(0x02);
            out.extend_from_slice(&hex_decode(clean)?);
            out
        }
        _ => return None,
    };
    let pubkey = PublicKey::from_slice(&peer_bytes).ok()?;
    let point = shared_secret_point(&pubkey, &secret);
    let digest = Sha256::digest(point.get(..32)?);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Some(out)
}

fn peer_x_only_bytes(peer_hex: &str) -> Option<[u8; 32]> {
    let clean = peer_hex.trim();
    let x_only_hex = match clean.len() {
        66 if clean.starts_with("02") || clean.starts_with("03") => clean.get(2..)?,
        64 => clean,
        _ => return None,
    };
    let bytes = hex_decode(x_only_hex)?;
    bytes.try_into().ok()
}

fn local_x_only_bytes(local_secret: &[u8; 32]) -> Option<[u8; 32]> {
    let secp = Secp256k1::new();
    let kp = Keypair::from_seckey_slice(&secp, local_secret).ok()?;
    let (x_only, _) = kp.x_only_public_key();
    Some(x_only.serialize())
}

fn wrap_info(sender_x_only: &[u8; 32], recipient_x_only: &[u8; 32]) -> Vec<u8> {
    let mut info = Vec::with_capacity(KEY_WRAP_INFO.len() + 64);
    info.extend_from_slice(KEY_WRAP_INFO);
    info.extend_from_slice(sender_x_only);
    info.extend_from_slice(recipient_x_only);
    info
}

fn wrap_aad(
    room_tag: &[u8; 8],
    epoch: u16,
    sender_x_only: &[u8; 32],
    recipient_x_only: &[u8; 32],
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(74);
    aad.extend_from_slice(room_tag);
    aad.extend_from_slice(&epoch.to_be_bytes());
    aad.extend_from_slice(sender_x_only);
    aad.extend_from_slice(recipient_x_only);
    aad
}

pub fn wrap_sender_key(
    local_secret: &[u8; 32],
    recipient_compressed_hex: &str,
    room_tag: &[u8; 8],
    epoch: u16,
    sender_secret: &[u8; 32],
) -> Option<String> {
    if epoch == 0 {
        return None;
    }
    let sender_x_only = local_x_only_bytes(local_secret)?;
    let recipient_x_only = peer_x_only_bytes(recipient_compressed_hex)?;
    let shared = fips_ecdh(local_secret, recipient_compressed_hex)?;
    let info = wrap_info(&sender_x_only, &recipient_x_only);
    let wrap_key = hkdf_sha256_32(&shared, room_tag, &info);
    let sealed = aead_seal(
        &wrap_key,
        u64::from(epoch),
        sender_secret,
        &wrap_aad(room_tag, epoch, &sender_x_only, &recipient_x_only),
    )?;
    Some(hex_encode(&sealed))
}

pub fn unwrap_sender_key(
    local_secret: &[u8; 32],
    sender_compressed_hex: &str,
    room_tag: &[u8; 8],
    epoch: u16,
    wrapped_hex: &str,
) -> Option<[u8; 32]> {
    if epoch == 0 {
        return None;
    }
    let sealed = hex_decode(wrapped_hex)?;
    if sealed.len() != 48 {
        return None;
    }
    let recipient_x_only = local_x_only_bytes(local_secret)?;
    let sender_x_only = peer_x_only_bytes(sender_compressed_hex)?;
    let shared = fips_ecdh(local_secret, sender_compressed_hex)?;
    let info = wrap_info(&sender_x_only, &recipient_x_only);
    let wrap_key = hkdf_sha256_32(&shared, room_tag, &info);
    let plain = aead_open(
        &wrap_key,
        u64::from(epoch),
        &sealed,
        &wrap_aad(room_tag, epoch, &sender_x_only, &recipient_x_only),
    )?;
    if plain.len() != 32 {
        return None;
    }
    let mut secret = [0u8; 32];
    secret.copy_from_slice(&plain);
    Some(secret)
}

struct RemoteEpochEntry {
    epoch: u16,
    key: [u8; 32],
    cipher: Option<LessSafeKey>,
    installed_at: Instant,
}

pub struct SenderKeyRing {
    room_tag: [u8; 8],
    epoch: u16,
    local_secret: Option<[u8; 32]>,
    local_key: Option<[u8; 32]>,
    local_cipher: Option<LessSafeKey>,
    remotes: BTreeMap<u32, Vec<RemoteEpochEntry>>,
}

impl SenderKeyRing {
    pub fn new(room_tag: [u8; 8]) -> Self {
        Self {
            room_tag,
            epoch: 0,
            local_secret: None,
            local_key: None,
            local_cipher: None,
            remotes: BTreeMap::new(),
        }
    }

    pub fn current_epoch(&self) -> u16 {
        self.epoch
    }

    pub fn local_media_key(&self) -> Option<&[u8; 32]> {
        self.local_key.as_ref()
    }

    pub fn local_sender_secret(&self) -> Option<(u16, [u8; 32])> {
        self.local_secret.map(|s| (self.epoch, s))
    }

    /// Hot-path SFrame seal reusing the cached ChaCha20-Poly1305 key schedule.
    pub fn seal_local_frame(&self, header: &CallV4Header, plaintext: &[u8]) -> Option<Vec<u8>> {
        let cipher = self.local_cipher.as_ref()?;
        let aad = build_aad(header);
        aead_seal_with_key(
            cipher,
            media_counter(header.track_id, header.key_epoch, header.seq),
            plaintext,
            &aad,
        )
    }

    /// Hot-path SFrame open reusing the cached ChaCha20-Poly1305 key schedule.
    pub fn open_remote_frame(
        &mut self,
        header: &CallV4Header,
        ciphertext: &[u8],
        now: Instant,
    ) -> Option<Vec<u8>> {
        let list = self.remotes.get_mut(&header.sender_tag)?;
        while list.len() > 1
            && list.first().is_some_and(|first| {
                now.saturating_duration_since(first.installed_at) > REMOTE_EPOCH_GRACE
            })
        {
            if let Some(mut evicted) = list.pop() {
                evicted.key.fill(0);
            }
        }
        let slot = list.iter().find(|item| item.epoch == header.key_epoch)?;
        let cipher = slot.cipher.as_ref()?;
        let aad = build_aad(header);
        aead_open_with_key(
            cipher,
            media_counter(header.track_id, header.key_epoch, header.seq),
            ciphertext,
            &aad,
        )
    }

    pub fn rotate_local_epoch(&mut self) -> (u16, [u8; 32]) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.epoch = 1;
        }
        let mut secret = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret);
        let key = derive_media_key(&secret, &self.room_tag);
        let cipher = UnboundKey::new(&CHACHA20_POLY1305, &key)
            .ok()
            .map(LessSafeKey::new);
        self.local_secret = Some(secret);
        self.local_key = Some(key);
        self.local_cipher = cipher;
        (self.epoch, secret)
    }

    pub fn install_remote_key(
        &mut self,
        sender_tag: u32,
        epoch: u16,
        secret: &[u8; 32],
        now: Instant,
    ) {
        if epoch == 0 {
            return;
        }
        if !self.remotes.contains_key(&sender_tag) && self.remotes.len() >= MAX_REMOTE_SENDERS {
            return;
        }
        let key = derive_media_key(secret, &self.room_tag);
        let cipher = UnboundKey::new(&CHACHA20_POLY1305, &key)
            .ok()
            .map(LessSafeKey::new);
        let list = self.remotes.entry(sender_tag).or_default();
        if let Some(slot) = list.iter_mut().find(|item| item.epoch == epoch) {
            slot.key = key;
            slot.cipher = cipher;
            slot.installed_at = now;
        } else {
            list.push(RemoteEpochEntry {
                epoch,
                key,
                cipher,
                installed_at: now,
            });
            list.sort_by_key(|a| std::cmp::Reverse(a.epoch));
            while list.len() > 2 {
                if let Some(mut evicted) = list.pop() {
                    evicted.key.fill(0);
                }
            }
        }
    }

    pub fn remote_media_key(
        &mut self,
        sender_tag: u32,
        epoch: u16,
        now: Instant,
    ) -> Option<[u8; 32]> {
        let list = self.remotes.get_mut(&sender_tag)?;
        while list.len() > 1
            && list.first().is_some_and(|first| {
                now.saturating_duration_since(first.installed_at) > REMOTE_EPOCH_GRACE
            })
        {
            if let Some(mut evicted) = list.pop() {
                evicted.key.fill(0);
            }
        }
        list.iter()
            .find(|item| item.epoch == epoch)
            .map(|item| item.key)
    }

    pub fn remove_sender(&mut self, sender_tag: u32) {
        if let Some(mut list) = self.remotes.remove(&sender_tag) {
            for item in &mut list {
                item.key.fill(0);
            }
        }
    }
}

impl Drop for SenderKeyRing {
    fn drop(&mut self) {
        if let Some(s) = &mut self.local_secret {
            s.fill(0);
        }
        if let Some(k) = &mut self.local_key {
            k.fill(0);
        }
        for list in self.remotes.values_mut() {
            for item in list {
                item.key.fill(0);
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginCommitEntry {
    pub track_id: u8,
    pub key_epoch: u16,
    pub seq: u32,
    pub hash_hex: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginCommitMessage {
    pub sender_tag: u32,
    pub entries: Vec<OriginCommitEntry>,
    pub sig_hex: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OriginVerifyResult {
    pub ok: bool,
    pub verified: usize,
    pub forged: usize,
    pub forged_peers: Vec<String>,
    pub invalid_signature: bool,
}

fn frame_digest16_hex(header: &CallV4Header, ciphertext: &[u8]) -> String {
    let aad = build_aad(header);
    let mut hasher = Sha256::new();
    hasher.update(aad);
    hasher.update(ciphertext);
    let digest = hasher.finalize();
    hex_encode(digest.get(..16).unwrap_or(&[]))
}

fn commit_digest(room_tag: &[u8; 8], sender_tag: u32, entries: &[OriginCommitEntry]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(ORIGIN_COMMIT_PREFIX);
    hasher.update(room_tag);
    hasher.update(format!(":{sender_tag}:").as_bytes());
    for e in entries {
        hasher
            .update(format!("{}:{}:{}:{};", e.track_id, e.key_epoch, e.seq, e.hash_hex).as_bytes());
    }
    let out = hasher.finalize();
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&out);
    digest
}

pub struct OriginCommitSigner {
    secp: Secp256k1<All>,
    secret: [u8; 32],
    room_tag: [u8; 8],
    sender_tag: u32,
    pending: VecDeque<OriginCommitEntry>,
}

impl OriginCommitSigner {
    pub fn new(secret: [u8; 32], room_tag: [u8; 8], sender_tag: u32) -> Self {
        Self {
            secp: Secp256k1::new(),
            secret,
            room_tag,
            sender_tag,
            pending: VecDeque::new(),
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn record(&mut self, header: &CallV4Header, ciphertext: &[u8]) {
        self.pending.push_back(OriginCommitEntry {
            track_id: header.track_id,
            key_epoch: header.key_epoch,
            seq: header.seq,
            hash_hex: frame_digest16_hex(header, ciphertext),
        });
        while self.pending.len() > MAX_ORIGIN_COMMIT_BINARY_ENTRIES {
            self.pending.pop_front();
        }
    }

    pub fn flush(&mut self) -> Option<OriginCommitMessage> {
        if self.pending.is_empty() {
            return None;
        }
        let entries: Vec<OriginCommitEntry> = self.pending.drain(..).collect();
        let digest = commit_digest(&self.room_tag, self.sender_tag, &entries);
        let keypair = Keypair::from_seckey_slice(&self.secp, &self.secret).ok()?;
        let msg = Message::from_digest(digest);
        let sig = self
            .secp
            .sign_schnorr_with_rng(&msg, &keypair, &mut rand::thread_rng());
        Some(OriginCommitMessage {
            sender_tag: self.sender_tag,
            entries,
            sig_hex: hex_encode(sig.as_ref()),
        })
    }
}

impl Drop for OriginCommitSigner {
    fn drop(&mut self) {
        self.secret.fill(0);
    }
}

struct ObservedOriginFrame {
    track_id: u8,
    key_epoch: u16,
    seq: u32,
    hash_hex: String,
    ingress_peer: Option<String>,
}

struct SenderObserved {
    frames: BTreeMap<(u8, u16, u32), ObservedOriginFrame>,
    order: VecDeque<(u8, u16, u32)>,
}

pub struct OriginCommitVerifier {
    secp: Secp256k1<VerifyOnly>,
    room_tag: [u8; 8],
    sender_keys: BTreeMap<u32, XOnlyPublicKey>,
    observed_by_sender: BTreeMap<u32, SenderObserved>,
}

impl OriginCommitVerifier {
    pub fn new(room_tag: [u8; 8]) -> Self {
        Self {
            secp: Secp256k1::verification_only(),
            room_tag,
            sender_keys: BTreeMap::new(),
            observed_by_sender: BTreeMap::new(),
        }
    }

    pub fn register_sender(&mut self, sender_tag: u32, x_only_bytes: &[u8; 32]) -> bool {
        let Ok(pk) = XOnlyPublicKey::from_slice(x_only_bytes) else {
            return false;
        };
        self.sender_keys.insert(sender_tag, pk);
        true
    }

    pub fn unregister_sender(&mut self, sender_tag: u32) {
        self.sender_keys.remove(&sender_tag);
        self.observed_by_sender.remove(&sender_tag);
    }

    pub fn observe_frame(&mut self, header: &CallV4Header, ciphertext: &[u8]) {
        self.observe_frame_from(header, ciphertext, None);
    }

    pub fn observe_frame_from(
        &mut self,
        header: &CallV4Header,
        ciphertext: &[u8],
        ingress_peer: Option<&str>,
    ) {
        let entry = self
            .observed_by_sender
            .entry(header.sender_tag)
            .or_insert_with(|| SenderObserved {
                frames: BTreeMap::new(),
                order: VecDeque::new(),
            });
        let key = (header.track_id, header.key_epoch, header.seq);
        let obs = ObservedOriginFrame {
            track_id: header.track_id,
            key_epoch: header.key_epoch,
            seq: header.seq,
            hash_hex: frame_digest16_hex(header, ciphertext),
            ingress_peer: ingress_peer.map(ToOwned::to_owned),
        };
        if entry.frames.insert(key, obs).is_none() {
            entry.order.push_back(key);
        }
        while entry.frames.len() > MAX_OBSERVED {
            if let Some(old) = entry.order.pop_front() {
                entry.frames.remove(&old);
            } else {
                break;
            }
        }
    }

    pub fn verify_commit(&mut self, commit: &OriginCommitMessage) -> OriginVerifyResult {
        let invalid = || OriginVerifyResult {
            ok: false,
            verified: 0,
            forged: 0,
            forged_peers: Vec::new(),
            invalid_signature: true,
        };
        let Some(&x_only) = self.sender_keys.get(&commit.sender_tag) else {
            return invalid();
        };
        if commit.entries.is_empty()
            || commit.entries.len() > 64
            || !commit.entries.iter().all(|e| {
                e.hash_hex.len() == 32
                    && e.hash_hex
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        {
            return invalid();
        }
        let Some(sig_bytes) = hex_decode(&commit.sig_hex) else {
            return invalid();
        };
        let Ok(sig) = Signature::from_slice(&sig_bytes) else {
            return invalid();
        };
        let digest = commit_digest(&self.room_tag, commit.sender_tag, &commit.entries);
        let msg = Message::from_digest(digest);
        if self.secp.verify_schnorr(&sig, &msg, &x_only).is_err() {
            return invalid();
        }

        let mut verified = 0usize;
        let mut forged = 0usize;
        let mut forged_peers = BTreeSet::new();
        let mut span_by_track_epoch: BTreeMap<(u8, u16), (u32, u32)> = BTreeMap::new();
        let mut per_sender = self.observed_by_sender.get_mut(&commit.sender_tag);

        for entry in &commit.entries {
            let te_key = (entry.track_id, entry.key_epoch);
            let seq = entry.seq;
            span_by_track_epoch
                .entry(te_key)
                .and_modify(|(min_seq, max_seq)| {
                    if min_seq.wrapping_sub(seq) < 0x8000_0000 {
                        *min_seq = seq;
                    }
                    if seq.wrapping_sub(*max_seq) < 0x8000_0000 {
                        *max_seq = seq;
                    }
                })
                .or_insert((seq, seq));
            if let Some(sender_obs) = per_sender.as_deref_mut() {
                let key = (entry.track_id, entry.key_epoch, seq);
                if let Some(seen) = sender_obs.frames.remove(&key) {
                    if seen.hash_hex == entry.hash_hex {
                        verified += 1;
                    } else {
                        forged += 1;
                        if let Some(peer) = seen.ingress_peer {
                            forged_peers.insert(peer);
                        }
                    }
                }
            }
        }

        // Detect uncommitted forged frames strictly inside this signed batch's [min, max] span.
        if let Some(sender_obs) = per_sender {
            let mut to_remove = Vec::new();
            for (&key, seen) in &sender_obs.frames {
                let Some(&(min_seq, max_seq)) =
                    span_by_track_epoch.get(&(seen.track_id, seen.key_epoch))
                else {
                    continue;
                };
                let after_min =
                    seen.seq != min_seq && seen.seq.wrapping_sub(min_seq) < 0x8000_0000;
                let before_max =
                    seen.seq != max_seq && max_seq.wrapping_sub(seen.seq) < 0x8000_0000;
                if after_min && before_max {
                    to_remove.push(key);
                    forged += 1;
                    if let Some(peer) = &seen.ingress_peer {
                        forged_peers.insert(peer.clone());
                    }
                } else {
                    let behind = min_seq.wrapping_sub(seen.seq);
                    if seen.seq != min_seq && behind > 128 && behind < 0x8000_0000 {
                        to_remove.push(key);
                    }
                }
            }
            for key in to_remove {
                sender_obs.frames.remove(&key);
            }
            sender_obs
                .order
                .retain(|k| sender_obs.frames.contains_key(k));
        }

        OriginVerifyResult {
            ok: forged == 0,
            verified,
            forged,
            forged_peers: forged_peers.into_iter().collect(),
            invalid_signature: false,
        }
    }
}

/// IC4C: Compact binary wire envelope for BIP-340 Schnorr OriginCommitMessage
/// (~3.7x smaller than JSON), bit-for-bit interoperable with `@iris/calls 0.1.4`.
///   [0..4]   magic "IC4C"
///   [4..12]  room_tag (8B)
///   [12..16] sender_tag (u32 BE)
///   [16..80] sig (64B BIP-340 Schnorr signature)
///   [80]     count (1..47)
///   [81..]   count * 23B: [1B track_id][2B key_epoch BE][4B seq BE][16B hash16]
pub const ORIGIN_COMMIT_HEADER: usize = 81;
pub const ORIGIN_COMMIT_ENTRY_BYTES: usize = 23;
pub const MAX_ORIGIN_COMMIT_BINARY_ENTRIES: usize = 47;

#[inline]
pub fn is_origin_commit_packet(packet: &[u8]) -> bool {
    packet.len() >= ORIGIN_COMMIT_HEADER + ORIGIN_COMMIT_ENTRY_BYTES && packet.starts_with(b"IC4C")
}

pub fn encode_origin_commit_binary(
    room_tag: &[u8; 8],
    commit: &OriginCommitMessage,
) -> Option<Vec<u8>> {
    if commit.entries.is_empty() || commit.entries.len() > MAX_ORIGIN_COMMIT_BINARY_ENTRIES {
        return None;
    }
    let sig_bytes = hex_decode(&commit.sig_hex)?;
    if sig_bytes.len() != 64 {
        return None;
    }
    let mut out =
        Vec::with_capacity(ORIGIN_COMMIT_HEADER + commit.entries.len() * ORIGIN_COMMIT_ENTRY_BYTES);
    out.extend_from_slice(b"IC4C");
    out.extend_from_slice(room_tag);
    out.extend_from_slice(&commit.sender_tag.to_be_bytes());
    out.extend_from_slice(&sig_bytes);
    out.push(commit.entries.len() as u8);
    for e in &commit.entries {
        if !is_valid_track_id(e.track_id) {
            return None;
        }
        let hash_bytes = hex_decode(&e.hash_hex)?;
        if hash_bytes.len() != 16 {
            return None;
        }
        out.push(e.track_id);
        out.extend_from_slice(&e.key_epoch.to_be_bytes());
        out.extend_from_slice(&e.seq.to_be_bytes());
        out.extend_from_slice(&hash_bytes);
    }
    Some(out)
}

pub fn decode_origin_commit_binary(
    packet: &[u8],
    expected_room_tag: Option<&[u8; 8]>,
) -> Option<OriginCommitMessage> {
    if !is_origin_commit_packet(packet) {
        return None;
    }
    if let Some(expected) = expected_room_tag {
        if packet.get(4..12)? != expected {
            return None;
        }
    }
    let count = usize::from(*packet.get(80)?);
    if count == 0 || count > MAX_ORIGIN_COMMIT_BINARY_ENTRIES {
        return None;
    }
    if packet.len() != ORIGIN_COMMIT_HEADER + count * ORIGIN_COMMIT_ENTRY_BYTES {
        return None;
    }
    let sender_tag = u32::from_be_bytes(packet.get(12..16)?.try_into().ok()?);
    let sig_hex = hex_encode(packet.get(16..80)?);
    let mut entries = Vec::with_capacity(count);
    let mut offset = ORIGIN_COMMIT_HEADER;
    for _ in 0..count {
        let track_id = *packet.get(offset)?;
        if !is_valid_track_id(track_id) {
            return None;
        }
        let key_epoch = u16::from_be_bytes(packet.get(offset + 1..offset + 3)?.try_into().ok()?);
        let seq = u32::from_be_bytes(packet.get(offset + 3..offset + 7)?.try_into().ok()?);
        let hash_hex = hex_encode(packet.get(offset + 7..offset + 23)?);
        entries.push(OriginCommitEntry {
            track_id,
            key_epoch,
            seq,
            hash_hex,
        });
        offset += ORIGIN_COMMIT_ENTRY_BYTES;
    }
    Some(OriginCommitMessage {
        sender_tag,
        entries,
        sig_hex,
    })
}
