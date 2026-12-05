use super::*;
use crate::core::fips_nearby::{
    is_local_udp_address, FipsNearbyOutbox, NativeLanPeer, FIPS_NEARBY_PORT,
};
use crate::updates::FipsNearbyLinkSnapshot;
use fips_core::{FipsEndpointOutboundDatagram, FipsEndpointPeer};

const ACTIVE_POLL_INTERVAL: Duration = Duration::from_secs(1);
const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(3);
const BACKGROUND_ACTIVE_POLL_INTERVAL: Duration = Duration::from_secs(5);
const BACKGROUND_IDLE_POLL_INTERVAL: Duration = Duration::from_secs(30);
const IDLE_BACKOFF_AFTER: Duration = Duration::from_secs(15);
const LOCAL_PATH_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const TIMEOUTS_BEFORE_CLEAR_LINKS: u8 = 2;

fn poll_interval_for(idle_elapsed: Duration, app_in_foreground: bool) -> Duration {
    if app_in_foreground {
        if idle_elapsed < IDLE_BACKOFF_AFTER {
            ACTIVE_POLL_INTERVAL
        } else {
            IDLE_POLL_INTERVAL
        }
    } else if idle_elapsed < IDLE_BACKOFF_AFTER {
        BACKGROUND_ACTIVE_POLL_INTERVAL
    } else {
        BACKGROUND_IDLE_POLL_INTERVAL
    }
}

#[derive(Clone, Copy)]
struct DiscoveryPeerState {
    connected: bool,
    retries: u32,
    failures: u32,
}

#[derive(Default)]
struct DiscoveryRouteEdges {
    previous: BTreeMap<PublicKey, DiscoveryPeerState>,
    last_retry_poke: BTreeMap<PublicKey, std::time::Instant>,
}

impl DiscoveryRouteEdges {
    fn observe(
        &mut self,
        peers: impl Iterator<Item = (PublicKey, DiscoveryPeerState)>,
    ) -> Vec<(PublicKey, bool)> {
        self.update(peers.collect(), std::time::Instant::now())
    }

    fn update(
        &mut self,
        current: BTreeMap<PublicKey, DiscoveryPeerState>,
        now: std::time::Instant,
    ) -> Vec<(PublicKey, bool)> {
        let mut needed = Vec::new();
        for (author, previous) in &self.previous {
            match current.get(author) {
                Some(next) if previous.connected && !next.connected => {
                    needed.push((*author, false));
                    self.last_retry_poke.insert(*author, now);
                }
                None if previous.connected => {
                    needed.push((*author, false));
                }
                Some(next)
                    if (next.retries > previous.retries || next.failures > previous.failures)
                        && self.last_retry_poke.get(author).is_none_or(|last| {
                            now.saturating_duration_since(*last) >= Duration::from_secs(30)
                        }) =>
                {
                    // Configured peers retry autonomously. Core must additionally
                    // require exact private outbound/call demand before querying.
                    needed.push((*author, true));
                    self.last_retry_poke.insert(*author, now);
                }
                _ => {}
            }
        }
        self.last_retry_poke
            .retain(|author, _| current.contains_key(author));
        // The first snapshot is a baseline, not a reason to wake every author.
        // Link loss is immediate; automatic retries cannot bypass quiet cadence.
        self.previous = current;
        needed
    }
}

#[cfg(test)]
pub(super) async fn run(
    endpoint: Arc<FipsEndpoint>,
    bootstrap_payloads: Arc<RwLock<Vec<Vec<u8>>>>,
    outbox: Arc<RwLock<FipsNearbyOutbox>>,
    core_sender: Sender<CoreMsg>,
    generation: u64,
    nearby_enabled: bool,
) {
    run_with_nearby_wake(
        endpoint,
        bootstrap_payloads,
        outbox,
        core_sender,
        generation,
        nearby_enabled,
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(RwLock::new(BTreeMap::new())),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_with_nearby_wake(
    endpoint: Arc<FipsEndpoint>,
    bootstrap_payloads: Arc<RwLock<Vec<Vec<u8>>>>,
    outbox: Arc<RwLock<FipsNearbyOutbox>>,
    core_sender: Sender<CoreMsg>,
    generation: u64,
    nearby_enabled: bool,
    nearby_wake: Arc<tokio::sync::Notify>,
    native_lan_peers: Arc<RwLock<BTreeMap<String, NativeLanPeer>>>,
    app_in_foreground: Arc<std::sync::atomic::AtomicBool>,
) {
    let mut initialized_links = BTreeMap::<String, (u64, u64)>::new();
    let mut current_bootstrap = Vec::new();
    let mut bootstrap_revision = 0_u64;
    let mut reported_links = Vec::new();
    let mut discovery_edges = DiscoveryRouteEdges::default();
    let mut validated_keys = BTreeMap::new();
    let mut last_activity_at = std::time::Instant::now();
    let mut last_local_refresh = BTreeMap::<String, std::time::Instant>::new();
    let carrier = debug_snapshot_file_writes_enabled()
        .then(|| {
            endpoint
                .enable_service_carrier_diagnostics(FIPS_NEARBY_PORT)
                .ok()
        })
        .flatten();
    let mut previous_carrier = None;
    loop {
        let mut had_activity = false;
        let in_foreground = app_in_foreground.load(std::sync::atomic::Ordering::Acquire);
        if in_foreground {
            if let Some(handle) = &carrier {
                let snapshot = handle.snapshot();
                if previous_carrier.as_ref() != Some(&snapshot) {
                    let transports = snapshot
                        .transports
                        .iter()
                        .filter(|value| value.submitted_packets > 0)
                        .map(|value| {
                            format!(
                                "{}:{}/{}",
                                value.transport, value.submitted_packets, value.fips_payload_bytes
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(",");
                    let detail = format!(
                        "generation={generation} discarded={} transports={transports}",
                        snapshot.discarded_outputs
                    );
                    crate::perflog!("fips_nearby.tx.carrier {detail}");
                    let _ =
                        core_sender.send(CoreMsg::Internal(Box::new(InternalEvent::DebugLog {
                            category: "fips_nearby.tx.carrier".to_string(),
                            detail,
                        })));
                    previous_carrier = Some(snapshot);
                }
            }
        }
        if let Ok(payloads) = bootstrap_payloads.read() {
            if *payloads != current_bootstrap {
                current_bootstrap = payloads.clone();
                bootstrap_revision = bootstrap_revision.wrapping_add(1);
                had_activity = true;
            }
        }
        let mut consecutive_timeouts = 0_u8;
        let peers = match peer_snapshot::query_with_timeout_handler(
            || endpoint.peers(),
            || {
                consecutive_timeouts = consecutive_timeouts.saturating_add(1);
                if consecutive_timeouts >= TIMEOUTS_BEFORE_CLEAR_LINKS {
                    report_links(&core_sender, generation, &mut reported_links, Vec::new());
                }
            },
        )
        .await
        {
            Ok(peers) => peers,
            Err(_) => {
                report_links(&core_sender, generation, &mut reported_links, Vec::new());
                return;
            }
        };
        // Cache only exact-string key validation for this monitor's current
        // peers. Connection, retry, and authorization state stay fresh below.
        let peers = validated_peer_snapshot(peers, &mut validated_keys, |npub| {
            let key = fips_core::decode_npub(npub)?;
            Ok::<_, fips_core::IdentityError>((key, PublicKey::from_byte_array(key.serialize())))
        });
        let states = peers.iter().map(|(peer, (_, author))| {
            (
                *author,
                DiscoveryPeerState {
                    connected: peer.connected,
                    retries: peer.direct_probe_retry_count,
                    failures: peer.nostr_traversal_consecutive_failures,
                },
            )
        });
        for (author, requires_pending_work) in discovery_edges.observe(states) {
            let _ = core_sender.send(CoreMsg::Internal(Box::new(
                InternalEvent::FipsPeerDiscoveryNeeded {
                    generation,
                    author,
                    requires_pending_work,
                },
            )));
        }
        let mut current_links = peers
            .iter()
            .filter(|(peer, _)| peer.connected)
            .map(|(peer, (_, author))| FipsNearbyLinkSnapshot {
                device_pubkey_hex: author.to_hex(),
                transport_type: peer.transport_type.clone().unwrap_or_default(),
                transport_addr: peer.transport_addr.clone(),
            })
            .collect::<Vec<_>>();
        current_links.sort_by(|left, right| {
            left.device_pubkey_hex
                .cmp(&right.device_pubkey_hex)
                .then_with(|| left.transport_type.cmp(&right.transport_type))
        });
        if current_links != reported_links {
            had_activity = true;
        }
        report_links(&core_sender, generation, &mut reported_links, current_links);
        // When a connected peer is actively sighted on the local LAN via OS
        // DNS-SD but currently routed over a non-local transport (e.g. WebRTC
        // or router hairpin NAT), periodically nudge FIPS back onto direct LAN UDP.
        let mut local_refresh_targets = Vec::new();
        if in_foreground {
            if let Ok(sighted) = native_lan_peers.read() {
                if !sighted.is_empty() {
                    let now = std::time::Instant::now();
                    for (peer, (key, author)) in peers.iter().filter(|(peer, _)| peer.connected) {
                        let pubkey_hex = author.to_hex();
                        if !sighted.contains_key(&pubkey_hex) {
                            continue;
                        }
                        let on_local_udp = peer
                            .transport_type
                            .as_deref()
                            .is_some_and(|t| t.eq_ignore_ascii_case("udp"))
                            && is_local_udp_address(peer.transport_addr.as_deref());
                        if on_local_udp {
                            last_local_refresh.remove(&pubkey_hex);
                            continue;
                        }
                        let due = last_local_refresh.get(&pubkey_hex).is_none_or(|last| {
                            now.saturating_duration_since(*last) >= LOCAL_PATH_REFRESH_INTERVAL
                        });
                        if due {
                            last_local_refresh.insert(pubkey_hex, now);
                            local_refresh_targets.push(FipsPeerIdentity::from_pubkey(*key));
                        }
                    }
                    last_local_refresh.retain(|hex, _| sighted.contains_key(hex));
                } else {
                    last_local_refresh.clear();
                }
            }
        }
        if !local_refresh_targets.is_empty() {
            let _ = endpoint.refresh_peer_paths(local_refresh_targets).await;
            had_activity = true;
        }
        for (peer, (key, _)) in peers.into_iter().filter(|(peer, _)| peer.connected) {
            let mut identity = None;
            let initialization = (peer.link_id, bootstrap_revision);
            let initialized = if initialized_links.get(&peer.npub) == Some(&initialization) {
                true
            } else {
                let payloads = if nearby_enabled {
                    current_bootstrap.clone()
                } else {
                    Vec::new()
                };
                let sent = if payloads.is_empty() {
                    true
                } else {
                    let datagrams = payloads
                        .into_iter()
                        .map(|data| {
                            FipsEndpointOutboundDatagram::new(
                                FIPS_NEARBY_PORT,
                                FIPS_NEARBY_PORT,
                                data,
                            )
                        })
                        .collect();
                    let identity = *identity.get_or_insert_with(|| {
                        #[cfg(test)]
                        record_identity_construction();
                        FipsPeerIdentity::from_pubkey(key)
                    });
                    endpoint
                        .send_datagram_batch_to_peer(identity, datagrams)
                        .await
                        .is_ok()
                };
                if sent {
                    initialized_links.insert(peer.npub.clone(), initialization);
                }
                sent
            };
            if !initialized {
                continue;
            }

            let pending = outbox
                .read()
                .map(|outbox| {
                    outbox.pending_for_link_with_public(&peer.npub, peer.link_id, nearby_enabled)
                })
                .unwrap_or_default();
            if pending.is_empty() {
                continue;
            }
            let event_ids = pending
                .iter()
                .map(|(event_id, _)| event_id.clone())
                .collect::<Vec<_>>();
            let datagrams = pending
                .into_iter()
                .map(|(_, data)| {
                    FipsEndpointOutboundDatagram::new(FIPS_NEARBY_PORT, FIPS_NEARBY_PORT, data)
                })
                .collect();
            let identity = *identity.get_or_insert_with(|| {
                #[cfg(test)]
                record_identity_construction();
                FipsPeerIdentity::from_pubkey(key)
            });
            if endpoint
                .send_datagram_batch_to_peer(identity, datagrams)
                .await
                .is_ok()
            {
                had_activity = true;
                if let Ok(mut outbox) = outbox.write() {
                    outbox.mark_sent_on_link(&peer.npub, peer.link_id, &event_ids);
                }
            }
        }
        if had_activity {
            last_activity_at = std::time::Instant::now();
        }
        let poll_interval = poll_interval_for(
            last_activity_at.elapsed(),
            app_in_foreground.load(std::sync::atomic::Ordering::Acquire),
        );
        tokio::select! {
            _ = nearby_wake.notified() => {
                last_activity_at = std::time::Instant::now();
            }
            _ = sleep(poll_interval) => {}
        }
    }
}

fn validated_peer_snapshot<K: Copy, E>(
    peers: Vec<FipsEndpointPeer>,
    validated_keys: &mut BTreeMap<String, Option<K>>,
    mut decode: impl FnMut(&str) -> Result<K, E>,
) -> Vec<(FipsEndpointPeer, K)> {
    let current_inputs = peers
        .iter()
        .map(|peer| peer.npub.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    validated_keys.retain(|npub, _| current_inputs.contains(npub.as_str()));
    peers
        .into_iter()
        .filter_map(|peer| {
            let key = validated_keys.get(&peer.npub).copied().unwrap_or_else(|| {
                let key = decode(&peer.npub).ok();
                validated_keys.insert(peer.npub.clone(), key);
                key
            });
            key.map(|key| (peer, key))
        })
        .collect()
}

#[cfg(test)]
thread_local! {
    static IDENTITY_CONSTRUCTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn record_identity_construction() {
    IDENTITY_CONSTRUCTIONS.with(|count| count.set(count.get() + 1));
}

fn report_links(
    core_sender: &Sender<CoreMsg>,
    generation: u64,
    reported_links: &mut Vec<FipsNearbyLinkSnapshot>,
    peers: Vec<FipsNearbyLinkSnapshot>,
) {
    if *reported_links == peers {
        return;
    }
    *reported_links = peers.clone();
    let _ = core_sender.send(CoreMsg::Internal(Box::new(
        InternalEvent::FipsNearbyPeersChanged { generation, peers },
    )));
}

#[cfg(test)]
#[path = "connection_monitor_tests.rs"]
mod tests;
