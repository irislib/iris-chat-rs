//! Route-aware pure-P2P topology controller.
//! Bit-for-bit consensus with TypeScript `callTopology.ts` (FNV-1a + Murmur3 fmix32 HRW).
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const UNHEALTHY_COOLDOWN_MS: u64 = 15_000;
const MESH_MAX_PEERS: usize = 4;
const OVERLOAD_PENALTY: i64 = 10_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CallTopologyMode {
    Mesh,
    Assisted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CallHealthMode {
    Mesh,
    Assisted,
    Degraded,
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
    #[serde(default)]
    pub overloaded: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListenerRouteOptions {
    pub target_fanout: usize,
    pub max_helpers_per_sender: usize,
    pub max_pool: usize,
}

impl Default for ListenerRouteOptions {
    fn default() -> Self {
        Self {
            target_fanout: 16,
            max_helpers_per_sender: 4,
            max_pool: 8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TopologyHealth {
    pub mode: CallHealthMode,
    pub total_peers: usize,
    pub eligible_helpers: usize,
    pub overloaded_helpers: usize,
    pub recommended_audio_cap: usize,
}

/// Quantizes RTT into coarse shared tiers identical to `@iris/calls 0.1.4`
/// so all peers in a large room converge on the exact same helper pool.
pub fn quantize_rtt_ms(rtt_ms: u32) -> u32 {
    if rtt_ms <= 40 {
        20
    } else if rtt_ms <= 100 {
        70
    } else if rtt_ms <= 220 {
        150
    } else {
        300
    }
}

/// Quantizes advertised uplink into coarse shared tiers so 64 peers pick the same pool.
pub fn quantize_uplink_kbps(uplink_kbps: u32, mobile: bool) -> u32 {
    if mobile {
        return 0;
    }
    if uplink_kbps >= 20_000 {
        25_000
    } else if uplink_kbps >= 8_000 {
        10_000
    } else if uplink_kbps >= 3_000 {
        4_000
    } else {
        1_000
    }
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
    let overload_penalty = if cap.overloaded { OVERLOAD_PENALTY } else { 0 };
    uplink_score + fanout_score - latency_penalty - overload_penalty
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
    last_heard: BTreeMap<String, u64>,
}

impl CallTopology {
    pub fn new(local_peer: String) -> Self {
        Self {
            local_peer,
            capabilities: BTreeMap::new(),
            unhealthy_until: BTreeMap::new(),
            last_heard: BTreeMap::new(),
        }
    }

    pub fn self_peer(&self) -> &str {
        &self.local_peer
    }

    pub fn peer_count(&self) -> usize {
        self.capabilities.len()
    }

    pub fn capability(&self, peer: &str) -> Option<&PeerCapability> {
        self.capabilities.get(peer)
    }

    pub fn update_capability(&mut self, cap: PeerCapability) {
        self.capabilities.insert(cap.peer.clone(), cap);
    }

    pub fn remove_peer(&mut self, peer: &str) {
        self.capabilities.remove(peer);
        self.unhealthy_until.remove(peer);
        self.last_heard.remove(peer);
    }

    pub fn mark_helper_unhealthy(&mut self, peer: &str, now_ms: u64) {
        self.mark_helper_unhealthy_for(peer, now_ms, UNHEALTHY_COOLDOWN_MS);
    }

    pub fn mark_helper_unhealthy_for(&mut self, peer: &str, now_ms: u64, cooldown_ms: u64) {
        self.unhealthy_until.insert(
            peer.to_string(),
            now_ms.saturating_add(cooldown_ms.max(1000)),
        );
    }

    pub fn clear_unhealthy(&mut self, peer: &str) {
        self.unhealthy_until.remove(peer);
    }

    pub fn is_helper_unhealthy(&self, peer: &str, now_ms: u64) -> bool {
        self.unhealthy_until
            .get(peer)
            .is_some_and(|&until| now_ms < until)
    }

    /// Record any verified inbound traffic (media, pong, cap, commit) from a peer.
    pub fn record_peer_activity(&mut self, peer: &str, now_ms: u64) {
        self.last_heard.insert(peer.to_string(), now_ms);
    }

    /// Clears stale `direct: true` and immediately marks a previously eligible helper
    /// unhealthy when the local FIPS direct link drops.
    pub fn mark_direct_disconnected(&mut self, peer: &str, now_ms: u64) -> bool {
        let was_unhealthy = self.is_helper_unhealthy(peer, now_ms);
        let Some(cap) = self.capabilities.get_mut(peer) else {
            return false;
        };
        let was_eligible =
            cap.direct && !cap.mobile && !cap.background && cap.max_fanout >= 2 && !was_unhealthy;
        cap.direct = false;
        if was_eligible {
            self.mark_helper_unhealthy(peer, now_ms);
        }
        was_eligible
    }

    /// Marks any actively used helper silent for > `stale_ms` unhealthy (default 3500-4500ms).
    /// Newly tracked helpers receive one full `stale_ms` grace window before expiring.
    pub fn expire_stale_helpers<'a, I>(
        &mut self,
        active_helpers: I,
        stale_ms: u64,
        now_ms: u64,
    ) -> Vec<String>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let mut expired = Vec::new();
        let mut checked = BTreeSet::new();
        for peer in active_helpers {
            if peer.is_empty() || peer == self.local_peer || !checked.insert(peer) {
                continue;
            }
            if !self.capabilities.contains_key(peer) || self.is_helper_unhealthy(peer, now_ms) {
                continue;
            }
            let Some(&heard) = self.last_heard.get(peer) else {
                self.last_heard.insert(peer.to_string(), now_ms);
                continue;
            };
            if now_ms.saturating_sub(heard) > stale_ms {
                self.mark_helper_unhealthy(peer, now_ms);
                expired.push(peer.to_string());
            }
        }
        expired
    }

    pub fn topology_health(&self, now_ms: u64, max_safe_mesh_peers: usize) -> TopologyHealth {
        let total_peers = self.capabilities.len();
        let eligible = self.eligible_helpers(now_ms);
        let overloaded_helpers = eligible
            .iter()
            .filter(|peer| self.capabilities.get(*peer).is_some_and(|c| c.overloaded))
            .count();
        if total_peers <= MESH_MAX_PEERS {
            return TopologyHealth {
                mode: CallHealthMode::Mesh,
                total_peers,
                eligible_helpers: eligible.len(),
                overloaded_helpers,
                recommended_audio_cap: 8,
            };
        }
        if !eligible.is_empty() {
            let healthy = eligible.len().saturating_sub(overloaded_helpers);
            let recommended_audio_cap = if healthy == 0 {
                2
            } else if total_peers > 16 {
                4
            } else {
                8
            };
            return TopologyHealth {
                mode: CallHealthMode::Assisted,
                total_peers,
                eligible_helpers: eligible.len(),
                overloaded_helpers,
                recommended_audio_cap,
            };
        }
        if total_peers <= max_safe_mesh_peers {
            return TopologyHealth {
                mode: CallHealthMode::Mesh,
                total_peers,
                eligible_helpers: 0,
                overloaded_helpers: 0,
                recommended_audio_cap: 4,
            };
        }
        TopologyHealth {
            mode: CallHealthMode::Degraded,
            total_peers,
            eligible_helpers: 0,
            overloaded_helpers: 0,
            recommended_audio_cap: 2,
        }
    }

    /// Recommended helper pool size scaling cleanly from 4 (<=24 peers) up to `max_pool` (8 at 48..64).
    pub fn recommended_helper_pool_size(&self, total_peers: usize, max_pool: usize) -> usize {
        if total_peers <= 24 {
            return 4;
        }
        total_peers.div_ceil(6).max(4).min(max_pool.max(4))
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

    /// Deterministic helper set a sender uploads to in listener-sharded large rooms.
    /// Matches `@iris/calls 0.1.4` `senderUploadHelpers` bit-for-bit.
    pub fn sender_upload_helpers(
        &self,
        sender_peer: &str,
        sender_tag: u32,
        now_ms: u64,
        options: ListenerRouteOptions,
    ) -> Vec<String> {
        if self.mode(now_ms) == CallTopologyMode::Mesh {
            return Vec::new();
        }
        let helpers: Vec<String> = self
            .eligible_helpers(now_ms)
            .into_iter()
            .filter(|p| p != sender_peer)
            .collect();
        if helpers.is_empty() {
            return Vec::new();
        }
        let target_fanout = options.target_fanout.max(2);
        let max_helpers_per_sender = options.max_helpers_per_sender.max(1);
        let pool_size =
            self.recommended_helper_pool_size(self.capabilities.len(), options.max_pool.max(4));
        let mut ranked: Vec<String> = helpers.into_iter().take(pool_size).collect();
        ranked.sort_by(|a, b| {
            let ha = stable_hash(&format!("{sender_tag}:{a}"));
            let hb = stable_hash(&format!("{sender_tag}:{b}"));
            hb.cmp(&ha).then_with(|| a.cmp(b))
        });
        let listeners = self.capabilities.len().saturating_sub(1);
        let needed = if listeners <= target_fanout {
            1
        } else {
            listeners
                .div_ceil(target_fanout)
                .min(max_helpers_per_sender)
        };
        ranked.truncate(needed);
        ranked
    }

    /// Listener-sharded route for a specific `(sender, listener)` pair.
    /// Matches `@iris/calls 0.1.4` `listenerHelperForSender` bit-for-bit.
    pub fn listener_helper_for_sender(
        &self,
        sender_peer: &str,
        sender_tag: u32,
        listener_peer: &str,
        now_ms: u64,
        options: ListenerRouteOptions,
    ) -> SenderHelperRoute {
        if self.capabilities.len() <= MESH_MAX_PEERS {
            return SenderHelperRoute {
                mode: CallTopologyMode::Mesh,
                primary: None,
                standby: None,
            };
        }
        let eligible = self.eligible_helpers(now_ms);
        self.listener_helper_for_sender_with_eligible(
            &eligible,
            sender_peer,
            sender_tag,
            listener_peer,
            options,
        )
    }

    /// Hot-path variant reusing a precomputed `eligible_helpers(now_ms)` slice
    /// so O(N) reconciliation does O(1) capability sorting instead of O(N^2 log N).
    pub fn listener_helper_for_sender_with_eligible(
        &self,
        eligible: &[String],
        sender_peer: &str,
        sender_tag: u32,
        listener_peer: &str,
        options: ListenerRouteOptions,
    ) -> SenderHelperRoute {
        if self.capabilities.len() <= MESH_MAX_PEERS || eligible.is_empty() {
            return SenderHelperRoute {
                mode: CallTopologyMode::Mesh,
                primary: None,
                standby: None,
            };
        }
        let target_fanout = options.target_fanout.max(2);
        let max_helpers_per_sender = options.max_helpers_per_sender.max(1);
        let pool_size =
            self.recommended_helper_pool_size(self.capabilities.len(), options.max_pool.max(4));
        let mut ranked: Vec<String> = eligible
            .iter()
            .filter(|p| p.as_str() != sender_peer)
            .take(pool_size)
            .cloned()
            .collect();
        if ranked.is_empty() {
            return SenderHelperRoute {
                mode: CallTopologyMode::Mesh,
                primary: None,
                standby: None,
            };
        }
        ranked.sort_by(|a, b| {
            let ha = stable_hash(&format!("{sender_tag}:{a}"));
            let hb = stable_hash(&format!("{sender_tag}:{b}"));
            hb.cmp(&ha).then_with(|| a.cmp(b))
        });
        let listeners = self.capabilities.len().saturating_sub(1);
        if listeners <= target_fanout {
            if ranked.first().is_some_and(|p| p == listener_peer) {
                return SenderHelperRoute {
                    mode: CallTopologyMode::Mesh,
                    primary: None,
                    standby: None,
                };
            }
            let standby = match ranked.get(1) {
                Some(p) if p != listener_peer => Some(p.clone()),
                _ => ranked.get(2).cloned(),
            };
            return SenderHelperRoute {
                mode: CallTopologyMode::Assisted,
                primary: ranked.first().cloned(),
                standby,
            };
        }
        let needed = listeners
            .div_ceil(target_fanout)
            .min(max_helpers_per_sender);
        let mut sender_helpers: Vec<String> = ranked.iter().take(needed).cloned().collect();
        if sender_helpers.iter().any(|p| p == listener_peer) {
            return SenderHelperRoute {
                mode: CallTopologyMode::Mesh,
                primary: None,
                standby: None,
            };
        }
        sender_helpers.sort_by(|a, b| {
            let ha = stable_hash(&format!("{listener_peer}:{sender_tag}:{a}"));
            let hb = stable_hash(&format!("{listener_peer}:{sender_tag}:{b}"));
            hb.cmp(&ha).then_with(|| a.cmp(b))
        });
        let primary = sender_helpers.first().cloned();
        let standby = sender_helpers.get(1).cloned().or_else(|| {
            ranked
                .iter()
                .find(|h| primary.as_deref() != Some(h.as_str()) && h.as_str() != listener_peer)
                .cloned()
        });
        SenderHelperRoute {
            mode: CallTopologyMode::Assisted,
            primary,
            standby,
        }
    }
}
