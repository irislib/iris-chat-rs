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
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};

    fn discovery_state(connected: bool, retries: u32, failures: u32) -> DiscoveryPeerState {
        DiscoveryPeerState {
            connected,
            retries,
            failures,
        }
    }

    fn snapshot_peer(npub: String, link_id: u64) -> FipsEndpointPeer {
        let identity = FipsPeerIdentity::from_npub(&npub)
            .unwrap_or_else(|_| fips_core::Identity::generate().peer_identity());
        FipsEndpointPeer {
            identity,
            npub,
            node_addr: fips_core::NodeAddr::from_bytes([7; 16]),
            connected: true,
            transport_addr: Some(format!("127.0.0.1:{}", 1000 + link_id)),
            transport_type: Some("udp".into()),
            link_id,
            srtt_ms: None,
            srtt_age_ms: None,
            packets_sent: 0,
            packets_recv: 0,
            bytes_sent: 0,
            bytes_recv: 0,
            rekey_in_progress: false,
            rekey_draining: false,
            current_k_bit: None,
            last_outbound_route: None,
            direct_probe_pending: false,
            direct_probe_after_ms: None,
            direct_probe_retry_count: 0,
            direct_probe_auto_reconnect: false,
            direct_probe_expires_at_ms: None,
            nostr_traversal_consecutive_failures: 0,
            nostr_traversal_in_cooldown: false,
            nostr_traversal_cooldown_until_ms: None,
            nostr_traversal_last_observed_skew_ms: None,
        }
    }

    #[test]
    fn discovery_route_demand_is_exact_author_and_edge_triggered() {
        let a = Keys::generate().public_key();
        let b = Keys::generate().public_key();
        let mut edges = DiscoveryRouteEdges::default();
        let now = std::time::Instant::now();
        let initial = BTreeMap::from([
            (a, discovery_state(true, 0, 0)),
            (b, discovery_state(false, 5, 2)),
        ]);
        assert!(
            edges.update(initial.clone(), now).is_empty(),
            "initial scope sweep must not force every author"
        );
        assert!(edges.update(initial, now).is_empty());
        let retry = BTreeMap::from([
            (a, discovery_state(true, 0, 0)),
            (b, discovery_state(false, 6, 2)),
        ]);
        assert_eq!(edges.update(retry.clone(), now), vec![(b, true)]);
        assert!(
            edges.update(retry, now).is_empty(),
            "stable failed peer must not wake each1s tick"
        );
        let failure = BTreeMap::from([
            (a, discovery_state(true, 0, 0)),
            (b, discovery_state(false, 6, 3)),
        ]);
        assert!(edges
            .update(failure, now + Duration::from_secs(1))
            .is_empty());
        let disconnected = BTreeMap::from([
            (a, discovery_state(false, 0, 0)),
            (b, discovery_state(false, 6, 3)),
        ]);
        assert_eq!(
            edges.update(disconnected.clone(), now + Duration::from_secs(2)),
            vec![(a, false)]
        );
        assert!(edges
            .update(disconnected, now + Duration::from_secs(3))
            .is_empty());
    }

    #[test]
    fn discovery_autonomous_retry_edges_require_work_and_are_throttled() {
        let author = Keys::generate().public_key();
        let mut edges = DiscoveryRouteEdges::default();
        let now = std::time::Instant::now();
        assert!(edges
            .update(
                BTreeMap::from([(author, discovery_state(false, 0, 0))]),
                now
            )
            .is_empty());
        let mut observations = Vec::new();
        for second in 1..=90_u32 {
            for (peer, requires_pending_work) in edges.update(
                BTreeMap::from([(author, discovery_state(false, second, second))]),
                now + Duration::from_secs(u64::from(second)),
            ) {
                assert_eq!(peer, author);
                assert!(
                    requires_pending_work,
                    "idle retries must never force a query"
                );
                observations.push(second);
            }
        }
        assert_eq!(observations, vec![1, 31, 61]);
    }

    #[test]
    fn discovery_link_loss_bypasses_retry_throttle_once() {
        let author = Keys::generate().public_key();
        let mut edges = DiscoveryRouteEdges::default();
        let now = std::time::Instant::now();
        edges.update(BTreeMap::from([(author, discovery_state(true, 0, 0))]), now);
        assert_eq!(
            edges.update(BTreeMap::from([(author, discovery_state(true, 1, 0))]), now),
            vec![(author, true)]
        );
        let disconnected = BTreeMap::from([(author, discovery_state(false, 2, 1))]);
        assert_eq!(
            edges.update(disconnected.clone(), now + Duration::from_secs(1)),
            vec![(author, false)]
        );
        assert!(edges
            .update(disconnected, now + Duration::from_secs(2))
            .is_empty());
        assert!(edges
            .update(
                BTreeMap::from([(author, discovery_state(false, 3, 2))]),
                now + Duration::from_secs(3),
            )
            .is_empty());
    }

    #[test]
    fn discovery_route_disappearance_pokes_once_and_new_scope_starts_normally() {
        let author = Keys::generate().public_key();
        let mut edges = DiscoveryRouteEdges::default();
        let now = std::time::Instant::now();
        assert!(edges
            .update(BTreeMap::from([(author, discovery_state(true, 0, 0))]), now)
            .is_empty());
        assert_eq!(edges.update(BTreeMap::new(), now), vec![(author, false)]);
        assert!(edges.update(BTreeMap::new(), now).is_empty());
        assert!(edges
            .update(
                BTreeMap::from([(author, discovery_state(false, 1, 1))]),
                now
            )
            .is_empty());
        assert!(edges
            .update(BTreeMap::from([(author, discovery_state(true, 0, 0))]), now)
            .is_empty());
        assert!(edges
            .update(BTreeMap::from([(author, discovery_state(true, 0, 0))]), now)
            .is_empty());
    }

    #[test]
    fn displayed_peer_keys_preserve_identity_validation() {
        let keys = Keys::generate();
        let npub = keys.public_key().to_bech32().unwrap();
        let expected = FipsPeerIdentity::from_npub(&npub)
            .unwrap()
            .pubkey()
            .to_string();
        let invalid_curve_key = PublicKey::from_byte_array([0xff; 32]).to_bech32().unwrap();
        let mut peers = vec![
            snapshot_peer(npub.clone(), 1),
            snapshot_peer(npub.to_uppercase(), 2),
        ];
        peers[1].connected = false;
        peers[1].direct_probe_retry_count = 3;
        for (index, invalid) in [
            "",
            "npub1invalid",
            "nsec1invalid",
            invalid_curve_key.as_str(),
        ]
        .into_iter()
        .enumerate()
        {
            peers.push(snapshot_peer(invalid.into(), 3 + index as u64));
        }
        let mut decodes = 0;
        let mut validated_keys = BTreeMap::new();
        for _ in 0..60 {
            let validated = validated_peer_snapshot(peers.clone(), &mut validated_keys, |npub| {
                decodes += 1;
                fips_core::decode_npub(npub)
            });
            assert_eq!(
                validated.len(),
                2,
                "malformed and invalid-curve peers must be excluded"
            );
            assert_eq!(
                validated
                    .iter()
                    .map(|(peer, _)| peer.link_id)
                    .collect::<Vec<_>>(),
                [1, 2]
            );
            let mut edges = DiscoveryRouteEdges::default();
            let mut reports = Vec::new();
            let mut states = Vec::new();
            for (peer, key) in validated {
                assert_eq!(
                    peer.npub,
                    if peer.link_id == 1 {
                        npub.clone()
                    } else {
                        npub.to_uppercase()
                    }
                );
                let author = PublicKey::from_byte_array(key.serialize());
                assert_eq!(author, keys.public_key());
                assert_eq!(
                    author.to_hex(),
                    expected,
                    "report contents must match the prior validated formatter"
                );
                if peer.connected {
                    reports.push(author.to_hex());
                }
                states.push((
                    author,
                    discovery_state(peer.connected, peer.direct_probe_retry_count, 0),
                ));
            }
            assert_eq!(reports, vec![expected.clone()]);
            assert!(edges.observe(states.into_iter()).is_empty());
            let last = edges.previous.get(&keys.public_key()).unwrap();
            assert!(
                !last.connected,
                "duplicate authors retain the last snapshot entry"
            );
            assert_eq!(last.retries, 3);
        }
        assert_eq!(
            decodes,
            peers.len(),
            "unchanged valid and invalid inputs each need only one real FIPS decode"
        );
    }

    #[test]
    fn cached_peer_validation_preserves_fresh_link_and_retry_state() {
        let author = Keys::generate().public_key();
        let npub = author.to_bech32().unwrap();
        let mut validated_keys = BTreeMap::new();
        let mut decodes = 0;
        let mut edges = DiscoveryRouteEdges::default();
        let now = std::time::Instant::now();
        for (connected, retries, link_id) in [(true, 0, 1), (false, 2, 1), (true, 3, 2)] {
            let mut peer = snapshot_peer(npub.clone(), link_id);
            peer.connected = connected;
            peer.direct_probe_retry_count = retries;
            peer.nostr_traversal_consecutive_failures = retries;
            peer.packets_recv = u64::from(retries);
            let validated = validated_peer_snapshot(vec![peer], &mut validated_keys, |npub| {
                decodes += 1;
                fips_core::decode_npub(npub)
            });
            let [(peer, key)] = validated.as_slice() else {
                panic!("valid peer must survive cached validation");
            };
            assert_eq!(PublicKey::from_byte_array(key.serialize()), author);
            assert_eq!(peer.connected, connected);
            assert_eq!(peer.link_id, link_id);
            assert_eq!(peer.packets_recv, u64::from(retries));
            let needed = edges.update(
                BTreeMap::from([(
                    author,
                    discovery_state(
                        peer.connected,
                        peer.direct_probe_retry_count,
                        peer.nostr_traversal_consecutive_failures,
                    ),
                )]),
                now,
            );
            assert_eq!(
                needed,
                if connected {
                    vec![]
                } else {
                    vec![(author, false)]
                }
            );
            let state = edges.previous.get(&author).unwrap();
            assert_eq!(state.retries, retries);
            assert_eq!(state.failures, retries);
        }
        assert_eq!(decodes, 1, "fresh status must not require key revalidation");
    }

    #[test]
    fn peer_validation_cache_revalidates_changed_and_returning_inputs() {
        let first = Keys::generate().public_key().to_bech32().unwrap();
        let second = Keys::generate().public_key().to_bech32().unwrap();
        let invalid = PublicKey::from_byte_array([0xff; 32]).to_bech32().unwrap();
        let mut validated_keys = BTreeMap::new();
        let mut decodes = BTreeMap::<String, usize>::new();
        for (inputs, expected) in [
            (
                vec![first.clone(), first.clone(), invalid.clone()],
                vec![first.clone(), first.clone()],
            ),
            (
                vec![first.clone(), second.clone(), invalid.clone()],
                vec![first.clone(), second.clone()],
            ),
            (vec![second.clone()], vec![second.clone()]),
            (vec![second.to_uppercase()], vec![second.to_uppercase()]),
            (vec![first.clone(), invalid.clone()], vec![first.clone()]),
            (vec![], vec![]),
        ] {
            let peers = inputs
                .iter()
                .enumerate()
                .map(|(index, npub)| snapshot_peer(npub.clone(), index as u64))
                .collect();
            let validated = validated_peer_snapshot(peers, &mut validated_keys, |npub| {
                *decodes.entry(npub.to_string()).or_default() += 1;
                fips_core::decode_npub(npub)
            });
            assert_eq!(
                validated
                    .iter()
                    .map(|(peer, _)| peer.npub.clone())
                    .collect::<Vec<_>>(),
                expected,
                "changed input must be validated without suppressing valid duplicates"
            );
            assert_eq!(
                validated_keys
                    .keys()
                    .collect::<std::collections::BTreeSet<_>>(),
                inputs.iter().collect::<std::collections::BTreeSet<_>>(),
                "departed peers and invalid inputs must not accumulate"
            );
        }
        assert_eq!(
            decodes[&first], 2,
            "removed peers need validation on return"
        );
        assert_eq!(decodes[&second], 1);
        assert_eq!(
            decodes[&second.to_uppercase()],
            1,
            "cache keys are exact inputs"
        );
        assert_eq!(
            decodes[&invalid], 2,
            "invalid results expire with their input"
        );
    }

    async fn local_endpoint(rendezvous: SocketAddrV4) -> Arc<FipsEndpoint> {
        let mut config = Config::new();
        config.node.control.enabled = false;
        config.node.discovery.local.rendezvous_addr = rendezvous;
        config.node.discovery.local.retry_interval_ms = 20;
        config.node.discovery.lan.enabled = false;
        config.node.discovery.nostr.enabled = false;
        config.node.routing.mode = fips_core::config::RoutingMode::ReplyLearned;
        Arc::new(
            FipsEndpoint::builder()
                .config(config)
                .local_rendezvous()
                .without_system_tun()
                .bind()
                .await
                .expect("bind local FIPS endpoint"),
        )
    }

    async fn next_snapshot(
        receiver: &flume::Receiver<CoreMsg>,
    ) -> (u64, Vec<FipsNearbyLinkSnapshot>) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let message = tokio::time::timeout_at(deadline, receiver.recv_async())
                .await
                .expect("connection monitor update timed out")
                .expect("connection monitor channel closed");
            let CoreMsg::Internal(event) = message else {
                panic!("expected internal connection update");
            };
            match *event {
                InternalEvent::FipsNearbyPeersChanged { generation, peers } => {
                    return (generation, peers);
                }
                InternalEvent::DebugLog { .. } => {}
                _ => panic!("expected FIPS connection snapshot"),
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn routing_identity_is_idle_until_send_and_shared_by_bootstrap_and_outbox() {
        IDENTITY_CONSTRUCTIONS.with(|count| count.set(0));
        let SocketAddr::V4(rendezvous) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
        else {
            panic!("expected IPv4 rendezvous");
        };
        let endpoint = local_endpoint(rendezvous).await;
        let sibling = local_endpoint(rendezvous).await;
        let receiver = sibling
            .register_service_receiver(FIPS_NEARBY_PORT)
            .await
            .unwrap();
        let bootstrap = Arc::new(RwLock::new(Vec::new()));
        let outbox = Arc::new(RwLock::new(FipsNearbyOutbox::default()));
        let (sender, updates) = flume::unbounded();
        let monitor = tokio::spawn(run(
            endpoint.clone(),
            bootstrap.clone(),
            outbox.clone(),
            sender,
            1,
            true,
        ));
        let (_, links) = next_snapshot(&updates).await;
        assert_eq!(links.len(), 1);
        assert_eq!(
            IDENTITY_CONSTRUCTIONS.with(|count| count.get()),
            0,
            "an idle authenticated link needs no routing identity"
        );

        let bootstrap_bytes = b"new bootstrap revision".to_vec();
        let outbox_bytes = b"queued nearby delivery".to_vec();
        *bootstrap.write().unwrap() = vec![bootstrap_bytes.clone()];
        outbox
            .write()
            .unwrap()
            .insert("pending".into(), outbox_bytes.clone());
        let mut received = HashSet::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while received.len() < 2 {
                let mut datagrams = Vec::new();
                receiver.recv_batch_into(&mut datagrams, 8).await.unwrap();
                received.extend(
                    datagrams
                        .into_iter()
                        .map(|datagram| datagram.data.into_vec()),
                );
            }
        })
        .await
        .expect("bootstrap and queued data were not sent");
        assert_eq!(received, HashSet::from([bootstrap_bytes, outbox_bytes]));
        monitor.abort();
        let _ = monitor.await;
        assert_eq!(
            IDENTITY_CONSTRUCTIONS.with(|count| count.get()),
            1,
            "both nonempty batches share one routing identity within the peer snapshot"
        );
        endpoint.shutdown().await.unwrap();
        sibling.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn unacknowledged_nearby_event_retries_without_reconnecting() {
        let SocketAddr::V4(rendezvous) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
        else {
            panic!("expected IPv4 rendezvous");
        };
        let endpoint = local_endpoint(rendezvous).await;
        let sibling = local_endpoint(rendezvous).await;
        let receiver = sibling
            .register_service_receiver(FIPS_NEARBY_PORT)
            .await
            .unwrap();
        let event_id = "ab".repeat(32);
        let payload = b"receipt that was lost during peer restart".to_vec();
        let outbox = Arc::new(RwLock::new(FipsNearbyOutbox::default()));
        outbox
            .write()
            .unwrap()
            .insert(event_id.clone(), payload.clone());
        let (sender, _updates) = flume::unbounded();
        let monitor = tokio::spawn(run(
            endpoint.clone(),
            Arc::new(RwLock::new(Vec::new())),
            outbox.clone(),
            sender,
            1,
            true,
        ));
        let mut datagrams = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            receiver.recv_batch_into(&mut datagrams, 8),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(datagrams
            .iter()
            .any(|datagram| datagram.data.as_ref() == payload.as_slice()));
        let first_link = endpoint
            .peers()
            .await
            .unwrap()
            .into_iter()
            .find(|peer| peer.npub == sibling.npub())
            .unwrap()
            .link_id;
        // The send was accepted, but the receiver deliberately drops it before
        // acknowledgement. Recovery must not depend on identity changes or a new link.
        datagrams.clear();
        tokio::time::timeout(
            Duration::from_secs(6),
            receiver.recv_batch_into(&mut datagrams, 8),
        )
        .await
        .expect("lost nearby event was never retried")
        .unwrap();
        assert!(datagrams
            .iter()
            .any(|datagram| datagram.data.as_ref() == payload.as_slice()));
        let retry_link = endpoint
            .peers()
            .await
            .unwrap()
            .into_iter()
            .find(|peer| peer.npub == sibling.npub())
            .unwrap()
            .link_id;
        assert_eq!(retry_link, first_link);
        outbox
            .write()
            .unwrap()
            .acknowledge(sibling.npub(), &event_id);
        datagrams.clear();
        assert!(
            tokio::time::timeout(
                Duration::from_secs(3),
                receiver.recv_batch_into(&mut datagrams, 8)
            )
            .await
            .is_err(),
            "acknowledged events must stop retrying"
        );
        monitor.abort();
        endpoint.shutdown().await.unwrap();
        sibling.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn authenticated_links_report_with_nearby_disabled_and_clear_on_shutdown() {
        let SocketAddr::V4(rendezvous) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .expect("reserve local rendezvous address")
            .local_addr()
            .expect("reserved rendezvous address")
        else {
            panic!("IPv4 loopback bind returned IPv6");
        };
        let endpoint = local_endpoint(rendezvous).await;
        let sibling = local_endpoint(rendezvous).await;
        let sibling_hex = FipsPeerIdentity::from_npub(sibling.npub())
            .expect("sibling identity")
            .pubkey()
            .to_string();
        let nearby_receiver = sibling
            .register_service_receiver(FIPS_NEARBY_PORT)
            .await
            .expect("register sibling Nearby receiver");
        let bootstrap = Arc::new(RwLock::new(vec![b"nearby bootstrap".to_vec()]));
        let mut outbox = FipsNearbyOutbox::default();
        outbox.insert("queued".to_string(), b"nearby outbox".to_vec());
        // Message events name nobody. Each queued copy carries the target
        // recorded for it; an unrecorded one has nowhere to go.
        let message = |body: &str| {
            EventBuilder::new(Kind::Custom(1060), body)
                .tags([
                    nostr::Tag::parse(["v", "2"]).unwrap(),
                    nostr::Tag::parse(["header", "encrypted-header"]).unwrap(),
                ])
                .sign_with_keys(&Keys::generate())
                .unwrap()
        };
        let private = message("intended private delivery");
        let private_payload = crate::core::fips_nearby::encode_fips_nearby_event(&private).unwrap();
        outbox.insert_for_targets(
            private.id.to_hex(),
            private_payload.clone(),
            Some(std::collections::BTreeSet::from([sibling
                .npub()
                .to_owned()])),
        );
        let elsewhere = message("another recipient");
        outbox.insert_for_targets(
            elsewhere.id.to_hex(),
            crate::core::fips_nearby::encode_fips_nearby_event(&elsewhere).unwrap(),
            Some(std::collections::BTreeSet::from([{
                use nostr::ToBech32;
                Keys::generate().public_key().to_bech32().unwrap()
            }])),
        );
        let unrecorded = message("no recorded target");
        outbox.insert(
            unrecorded.id.to_hex(),
            crate::core::fips_nearby::encode_fips_nearby_event(&unrecorded).unwrap(),
        );
        let outbox = Arc::new(RwLock::new(outbox));
        let (sender, receiver) = flume::unbounded();
        let monitor = tokio::spawn(run(
            endpoint.clone(),
            bootstrap,
            outbox.clone(),
            sender,
            17,
            false,
        ));

        let (generation, connected) = next_snapshot(&receiver).await;
        assert_eq!(generation, 17);
        assert!(connected
            .iter()
            .any(|peer| peer.device_pubkey_hex == sibling_hex));
        let mut nearby_datagrams = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            nearby_receiver.recv_batch_into(&mut nearby_datagrams, 8),
        )
        .await
        .expect("exact-recipient private delivery must remain available")
        .unwrap();
        assert!(!nearby_datagrams.is_empty());
        assert!(
            nearby_datagrams
                .iter()
                .all(|packet| packet.data.as_ref() == private_payload.as_slice()),
            "Nearby disabled must suppress public bootstrap/backlog and other recipients"
        );
        outbox
            .write()
            .unwrap()
            .acknowledge(sibling.npub(), &private.id.to_hex());
        nearby_datagrams.clear();
        assert!(tokio::time::timeout(
            Duration::from_millis(250),
            nearby_receiver.recv_batch_into(&mut nearby_datagrams, 8)
        )
        .await
        .is_err());

        endpoint
            .shutdown()
            .await
            .expect("shutdown observed endpoint");
        let (generation, disconnected) = next_snapshot(&receiver).await;
        assert_eq!(generation, 17);
        assert!(
            disconnected.is_empty(),
            "shutdown must clear connected devices"
        );
        tokio::time::timeout(Duration::from_secs(10), monitor)
            .await
            .expect("connection monitor did not stop")
            .expect("connection monitor panicked");
        sibling.shutdown().await.expect("shutdown sibling endpoint");
    }

    #[test]
    fn poll_interval_backs_off_further_in_background() {
        assert_eq!(
            poll_interval_for(Duration::from_secs(0), true),
            ACTIVE_POLL_INTERVAL
        );
        assert_eq!(
            poll_interval_for(Duration::from_secs(5), false),
            BACKGROUND_ACTIVE_POLL_INTERVAL
        );
        assert_eq!(
            poll_interval_for(IDLE_BACKOFF_AFTER, true),
            IDLE_POLL_INTERVAL
        );
        assert_eq!(
            poll_interval_for(IDLE_BACKOFF_AFTER, false),
            BACKGROUND_IDLE_POLL_INTERVAL
        );
        assert!(BACKGROUND_ACTIVE_POLL_INTERVAL > ACTIVE_POLL_INTERVAL);
        assert!(BACKGROUND_IDLE_POLL_INTERVAL >= IDLE_POLL_INTERVAL * 5);
    }
}
