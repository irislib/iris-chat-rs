//! Route-aware pure-P2P topology controller.
//! Bit-for-bit consensus with TypeScript `callTopology.ts` (FNV-1a + Murmur3 fmix32 HRW).
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const UNHEALTHY_COOLDOWN_MS: u64 = 15_000;
const MESH_MAX_PEERS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CallTopologyMode {
    Mesh,
    Assisted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerCapability {
    pub peer: String,
    pub direct: bool,
    pub rtt_ms: u32,
    pub uplink_kbps: u32,
    pub mobile: bool,
    pub background: bool,
    pub max_fanout: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderHelperRoute {
    pub mode: CallTopologyMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub standby: Option<String>,
}

fn score_capability(cap: &PeerCapability) -> i64 {
    let uplink_score = i64::from(cap.uplink_kbps.min(1_000_000)) * 10;
    let fanout_score = i64::from(cap.max_fanout.min(200)) * 500;
    let latency_penalty = i64::from(cap.rtt_ms.min(1000)) * 20;
    uplink_score + fanout_score - latency_penalty
}

/// FNV-1a + Murmur3 fmix32 finalizer over UTF-16 code units (identical to TS `stableHash` for ASCII/hex strings).
pub fn stable_hash(value: &str) -> u32 {
    let mut h: u32 = 2166136261;
    for unit in value.encode_utf16() {
        h ^= u32::from(unit);
        h = h.wrapping_mul(16777619);
    }
    h ^= h >> 16;
    h = h.wrapping_mul(0x85ebca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2ae35);
    h ^= h >> 16;
    h
}

pub struct CallTopology {
    local_peer: String,
    capabilities: BTreeMap<String, PeerCapability>,
    unhealthy_until: BTreeMap<String, u64>,
}

impl CallTopology {
    pub fn new(local_peer: String) -> Self {
        Self {
            local_peer,
            capabilities: BTreeMap::new(),
            unhealthy_until: BTreeMap::new(),
        }
    }

    pub fn self_peer(&self) -> &str {
        &self.local_peer
    }

    pub fn update_capability(&mut self, cap: PeerCapability) {
        self.capabilities.insert(cap.peer.clone(), cap);
    }

    pub fn remove_peer(&mut self, peer: &str) {
        self.capabilities.remove(peer);
        self.unhealthy_until.remove(peer);
    }

    pub fn mark_helper_unhealthy(&mut self, peer: &str, now_ms: u64) {
        self.unhealthy_until.insert(
            peer.to_string(),
            now_ms.saturating_add(UNHEALTHY_COOLDOWN_MS),
        );
    }

    pub fn eligible_helpers(&self, now_ms: u64) -> Vec<String> {
        let mut candidates: Vec<&PeerCapability> = self
            .capabilities
            .values()
            .filter(|cap| {
                if self
                    .unhealthy_until
                    .get(&cap.peer)
                    .is_some_and(|&until| now_ms < until)
                {
                    return false;
                }
                cap.direct && !cap.mobile && !cap.background && cap.max_fanout >= 2
            })
            .collect();
        candidates.sort_by(|a, b| {
            score_capability(b)
                .cmp(&score_capability(a))
                .then_with(|| a.peer.cmp(&b.peer))
        });
        candidates.into_iter().map(|c| c.peer.clone()).collect()
    }

    pub fn mode(&self, now_ms: u64) -> CallTopologyMode {
        if self.capabilities.len() <= MESH_MAX_PEERS {
            return CallTopologyMode::Mesh;
        }
        if !self.eligible_helpers(now_ms).is_empty() {
            CallTopologyMode::Assisted
        } else {
            CallTopologyMode::Mesh
        }
    }

    pub fn route_for_sender(
        &self,
        sender_peer: &str,
        sender_tag: u32,
        now_ms: u64,
    ) -> SenderHelperRoute {
        if self.mode(now_ms) == CallTopologyMode::Mesh {
            return SenderHelperRoute {
                mode: CallTopologyMode::Mesh,
                primary: None,
                standby: None,
            };
        }
        let helpers: Vec<String> = self
            .eligible_helpers(now_ms)
            .into_iter()
            .filter(|p| p != sender_peer)
            .collect();
        if helpers.is_empty() {
            return SenderHelperRoute {
                mode: CallTopologyMode::Mesh,
                primary: None,
                standby: None,
            };
        }
        let mut pool: Vec<String> = helpers.into_iter().take(4).collect();
        pool.sort_by(|a, b| {
            let ha = stable_hash(&format!("{sender_tag}:{a}"));
            let hb = stable_hash(&format!("{sender_tag}:{b}"));
            hb.cmp(&ha).then_with(|| a.cmp(b))
        });
        SenderHelperRoute {
            mode: CallTopologyMode::Assisted,
            primary: pool.first().cloned(),
            standby: pool.get(1).cloned(),
        }
    }
}
