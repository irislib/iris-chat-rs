use super::*;
use std::collections::BTreeSet;

const FIPS_NEARBY_VERSION: u8 = 1;
pub(super) const FIPS_NEARBY_MAX_PACKET_BYTES: usize = 48 * 1024;
pub(in crate::core) const FIPS_NEARBY_OUTBOX_MAX_EVENTS: usize = 256;
pub(super) const FIPS_NEARBY_OUTBOX_MAX_LINKS_PER_EVENT: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(in crate::core) enum FipsNearbyPacket {
    Event {
        v: u8,
        event_id: String,
        event_json: String,
    },
    Receipt {
        v: u8,
        event_id: String,
    },
}

impl FipsNearbyPacket {
    pub(in crate::core) fn event(event_id: String, event_json: String) -> Option<Self> {
        (valid_event_id(&event_id) && event_json.len() <= FIPS_NEARBY_MAX_PACKET_BYTES).then_some(
            Self::Event {
                v: FIPS_NEARBY_VERSION,
                event_id,
                event_json,
            },
        )
    }

    pub(in crate::core) fn receipt(event_id: String) -> Option<Self> {
        valid_event_id(&event_id).then_some(Self::Receipt {
            v: FIPS_NEARBY_VERSION,
            event_id,
        })
    }

    pub(in crate::core) fn encode(&self) -> Option<Vec<u8>> {
        let encoded = serde_json::to_vec(self).ok()?;
        (encoded.len() <= FIPS_NEARBY_MAX_PACKET_BYTES).then_some(encoded)
    }

    #[cfg(test)]
    pub(in crate::core) fn decode(data: &[u8]) -> Option<Self> {
        Self::decode_diagnostic(data).ok()
    }

    pub(super) fn decode_diagnostic(data: &[u8]) -> Result<Self, &'static str> {
        if data.len() > FIPS_NEARBY_MAX_PACKET_BYTES {
            return Err("packet_size");
        }
        let packet = serde_json::from_slice::<Self>(data).map_err(|_| "packet_json")?;
        let (version, event_id) = match &packet {
            Self::Event { v, event_id, .. } | Self::Receipt { v, event_id } => (*v, event_id),
        };
        if version != FIPS_NEARBY_VERSION {
            return Err("packet_version");
        }
        if !valid_event_id(event_id) {
            return Err("packet_id");
        }
        match &packet {
            Self::Event { event_json, .. } if event_json.len() > FIPS_NEARBY_MAX_PACKET_BYTES => {
                Err("event_size")
            }
            _ => Ok(packet),
        }
    }
}

fn valid_event_id(event_id: &str) -> bool {
    event_id.len() == 64 && event_id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(in crate::core) fn encode_fips_nearby_event(event: &Event) -> Option<Vec<u8>> {
    FipsNearbyPacket::event(event.id.to_string(), serde_json::to_string(event).ok()?)?.encode()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FipsNearbyOutboxLink {
    peer_npub: String,
    link_id: u64,
    attempts: u8,
    retry_at: Instant,
}

#[derive(Clone, Debug)]
pub(super) struct FipsNearbyOutboxEntry {
    pub(super) event_id: String,
    payload: Vec<u8>,
    sent_links: VecDeque<FipsNearbyOutboxLink>,
    pub(super) acknowledged_peers: VecDeque<String>,
    // None is public bootstrap/gossip. Private envelopes have exact live
    // recipients, including an empty set while an invite mapping is unavailable.
    pub(super) recipient_targets: Option<BTreeSet<String>>,
}

impl FipsNearbyOutboxEntry {
    fn acknowledged_by(&self, peer_npub: &str) -> bool {
        self.acknowledged_peers.iter().any(|peer| peer == peer_npub)
    }
}

/// Bounded nearby-event queue shared with the FIPS link monitor.
///
/// Transport acceptance is not a delivery acknowledgement. Retry unacknowledged
/// events on the same link with exponential backoff (2 to 30 seconds), or
/// immediately on a new link. A receipt stops retries to that peer only: another
/// peer may still need the event when it connects. Retention remains bounded.
#[derive(Default, Debug)]
pub(in crate::core) struct FipsNearbyOutbox {
    pub(super) entries: VecDeque<FipsNearbyOutboxEntry>,
}

impl FipsNearbyOutbox {
    pub(in crate::core) fn has_pending_private_for_peer(&self, peer_npub: &str) -> bool {
        self.entries.iter().any(|entry| {
            entry
                .recipient_targets
                .as_ref()
                .is_some_and(|targets| targets.contains(peer_npub))
                && !entry.acknowledged_by(peer_npub)
        })
    }

    #[cfg(test)]
    pub(in crate::core) fn insert(&mut self, event_id: String, payload: Vec<u8>) {
        let targets = private_targets::encoded_private_targets(&payload);
        self.insert_for_targets(event_id, payload, targets);
    }

    pub(in crate::core) fn insert_for_targets(
        &mut self,
        event_id: String,
        payload: Vec<u8>,
        recipient_targets: Option<BTreeSet<String>>,
    ) {
        let (sent_links, acknowledged_peers) = self
            .entries
            .iter()
            .position(|entry| entry.event_id == event_id)
            .and_then(|index| self.entries.remove(index))
            .map(|entry| (entry.sent_links, entry.acknowledged_peers))
            .unwrap_or_default();
        while self.entries.len() >= FIPS_NEARBY_OUTBOX_MAX_EVENTS {
            self.entries.pop_front();
        }
        self.entries.push_back(FipsNearbyOutboxEntry {
            event_id,
            payload,
            sent_links,
            acknowledged_peers,
            recipient_targets,
        });
    }

    #[cfg(test)]
    pub(in crate::core) fn pending_for_link(
        &self,
        peer_npub: &str,
        link_id: u64,
    ) -> Vec<(String, Vec<u8>)> {
        self.pending_for_link_with_public(peer_npub, link_id, true)
    }

    pub(in crate::core) fn pending_for_link_with_public(
        &self,
        peer_npub: &str,
        link_id: u64,
        allow_public: bool,
    ) -> Vec<(String, Vec<u8>)> {
        let now = Instant::now();
        self.entries
            .iter()
            .filter(|entry| allow_public || entry.recipient_targets.is_some())
            .filter(|entry| {
                entry
                    .recipient_targets
                    .as_ref()
                    .is_none_or(|targets| targets.contains(peer_npub))
                    && !entry.acknowledged_by(peer_npub)
                    && !entry.sent_links.iter().any(|link| {
                        link.peer_npub == peer_npub
                            && link.link_id == link_id
                            && now < link.retry_at
                    })
            })
            .map(|entry| (entry.event_id.clone(), entry.payload.clone()))
            .collect()
    }

    pub(in crate::core) fn mark_sent_on_link(
        &mut self,
        peer_npub: &str,
        link_id: u64,
        event_ids: &[String],
    ) {
        let now = Instant::now();
        for entry in self
            .entries
            .iter_mut()
            .filter(|entry| event_ids.contains(&entry.event_id))
        {
            if let Some(link) = entry
                .sent_links
                .iter_mut()
                .find(|link| link.peer_npub == peer_npub && link.link_id == link_id)
            {
                link.attempts = link.attempts.saturating_add(1);
                let delay_secs = (1_u64 << link.attempts.min(5)).min(30);
                link.retry_at = now + Duration::from_secs(delay_secs);
                continue;
            }
            while entry.sent_links.len() >= FIPS_NEARBY_OUTBOX_MAX_LINKS_PER_EVENT {
                entry.sent_links.pop_front();
            }
            entry.sent_links.push_back(FipsNearbyOutboxLink {
                peer_npub: peer_npub.to_string(),
                link_id,
                attempts: 1,
                retry_at: now + Duration::from_secs(2),
            });
        }
    }

    pub(in crate::core) fn acknowledge(&mut self, peer_npub: &str, event_id: &str) -> bool {
        let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.event_id == event_id)
        else {
            return false;
        };
        if entry
            .recipient_targets
            .as_ref()
            .is_some_and(|targets| !targets.contains(peer_npub))
        {
            return false;
        }
        if entry.acknowledged_by(peer_npub) {
            return true;
        }
        while entry.acknowledged_peers.len() >= FIPS_NEARBY_OUTBOX_MAX_LINKS_PER_EVENT {
            entry.acknowledged_peers.pop_front();
        }
        entry.acknowledged_peers.push_back(peer_npub.to_owned());
        true
    }

    pub(super) fn acknowledged_by(&self, peer_npub: &str, event_id: &str) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.event_id == event_id && entry.acknowledged_by(peer_npub))
    }

    // Explicit cancellation (for example group removal) still discards all copies.
    pub(in crate::core) fn forget(&mut self, event_id: &str) {
        self.entries.retain(|entry| entry.event_id != event_id);
    }
}

pub(in crate::core) fn is_fips_nearby_bootstrap_event(event: &Event) -> bool {
    event.kind == Kind::Metadata
        || is_app_keys_event(event)
        || event.kind.as_u16() as u32 == INVITE_EVENT_KIND
}
