//! Private IC04 group call signal codec (`kind 25051`) and isolated ephemeral FIPS config.
use super::v4::crypto::hex_encode;
use fips_core::config::{TransportInstances, UdpConfig, WebSocketConfig};
use nostr_sdk::prelude::Keys;
use serde::{Deserialize, Serialize};

/// Private group call signal kind (matches web `iris-chat` `GROUP_CALL_SIGNAL_KIND = 25051`).
pub(in crate::core) const GROUP_CALL_SIGNAL_KIND: u32 = 25051;
pub(super) const GROUP_CALL_SIGNAL_TTL_SECS: u64 = 90;
const MAX_GROUP_CALL_SIGNAL_BYTES: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::core) struct GroupCallSignal {
    pub(in crate::core) v: u8,
    pub(in crate::core) t: String,
    pub(in crate::core) call_id: String,
    pub(in crate::core) peer: String,
    pub(in crate::core) video: bool,
    pub(in crate::core) screen: bool,
    pub(in crate::core) muted: bool,
}

pub(in crate::core) fn canonical_compressed_peer(hex: &str) -> Option<String> {
    let clean = hex.trim().to_ascii_lowercase();
    if !clean.is_ascii() {
        return None;
    }
    let hex_body = if clean.len() == 66 && (clean.starts_with("02") || clean.starts_with("03")) {
        clean.get(2..)?
    } else if clean.len() == 64 {
        clean.as_str()
    } else {
        return None;
    };
    if !hex_body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("02{hex_body}"))
}

fn is_valid_group_call_id(id: &str) -> bool {
    (16..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(in crate::core) fn build_group_call_signal_tags(now_secs: u64) -> Vec<Vec<String>> {
    vec![vec![
        "expiration".to_string(),
        now_secs
            .saturating_add(GROUP_CALL_SIGNAL_TTL_SECS)
            .to_string(),
    ]]
}

pub(in crate::core) fn encode_group_call_signal(
    kind: &str,
    call_id: &str,
    ephemeral_peer: &str,
    video: bool,
    screen: bool,
    muted: bool,
) -> Option<String> {
    if !matches!(kind, "join" | "state" | "leave") || !is_valid_group_call_id(call_id) {
        return None;
    }
    let peer = canonical_compressed_peer(ephemeral_peer)?;
    serde_json::to_string(&GroupCallSignal {
        v: 1,
        t: kind.to_string(),
        call_id: call_id.to_string(),
        peer,
        video,
        screen,
        muted,
    })
    .ok()
}

pub(in crate::core) fn parse_group_call_signal(content: &str) -> Option<GroupCallSignal> {
    if content.len() > MAX_GROUP_CALL_SIGNAL_BYTES {
        return None;
    }
    let mut signal: GroupCallSignal = serde_json::from_str(content).ok()?;
    if signal.v != 1
        || !matches!(signal.t.as_str(), "join" | "state" | "leave")
        || !is_valid_group_call_id(&signal.call_id)
    {
        return None;
    }
    signal.peer = canonical_compressed_peer(&signal.peer)?;
    Some(signal)
}

/// Builds an isolated ephemeral `fips_core::Config` for group calls:
/// zero Nostr discovery/advertising, zero LAN/local advertising, fresh UDP port.
pub(in crate::core) fn build_group_call_fips_config(seed_urls: Vec<String>) -> fips_core::Config {
    let mut config = fips_core::Config::new();
    config.node.strict_client_only = false;
    config.node.control.enabled = false;
    config.node.discovery.nostr.enabled = false;
    config.node.discovery.nostr.advertise = false;
    config.node.discovery.nostr.advert_relays.clear();
    config.node.discovery.nostr.stun_servers.clear();
    config.node.discovery.local.enabled = false;
    config.node.discovery.lan.enabled = false;
    config.transports.udp = TransportInstances::Single(UdpConfig {
        bind_addr: Some("0.0.0.0:0".into()),
        advertise_on_nostr: Some(false),
        public: Some(false),
        accept_connections: Some(true),
        ..Default::default()
    });
    if !seed_urls.is_empty() {
        config.transports.websocket = TransportInstances::Single(WebSocketConfig {
            seed_urls,
            ..Default::default()
        });
    }
    config
}

pub(super) fn ephemeral_compressed_peer_from_keys(keys: &Keys) -> Option<String> {
    let secp = nostr::secp256k1::Secp256k1::new();
    let kp =
        nostr::secp256k1::Keypair::from_seckey_slice(&secp, keys.secret_key().as_secret_bytes())
            .ok()?;
    let hex = hex_encode(&kp.public_key().serialize());
    canonical_compressed_peer(&hex)
}

pub(super) fn generate_call_id() -> String {
    let bytes: [u8; 16] = rand::random();
    hex_encode(&bytes)
}
