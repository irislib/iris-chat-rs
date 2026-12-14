use super::*;

pub(super) fn fips_client_config() -> Config {
    let mut config = Config::new();
    // Never export live contact ancestry to public seeds.
    config.node.strict_client_only = true;
    config.node.routing.mode = fips_core::config::RoutingMode::ReplyLearned;
    config.node.control.enabled = false;
    config
}

// Three default STUN servers reserve twelve candidate sockets per link. Eight
// links fit fips-core's 96-socket endpoint budget; nine do not.
pub(super) const FIPS_WEBRTC_MAX_CONNECTIONS: usize = 8;

/// Configure FIPS WebRTC and Nostr overlay discovery. Returns `true` when
/// external Nostr advert publication should be started for this endpoint.
pub(super) fn configure_fips_webrtc_and_nostr(
    config: &mut Config,
    webrtc_enabled: bool,
    relay_urls: &[String],
    nearby_ip_enabled: bool,
    discovery_scope: &str,
) -> bool {
    if !webrtc_enabled {
        config.node.discovery.nostr.enabled = false;
        config.node.discovery.nostr.advertise = false;
        config.node.discovery.nostr.advert_relays.clear();
        config.node.discovery.nostr.stun_servers.clear();
        config.transports.webrtc = TransportInstances::default();
        return false;
    }

    let external_nostr_discovery = !relay_urls.is_empty() || nearby_ip_enabled;
    if external_nostr_discovery {
        // External advert ingestion preserves in-band FIPS signaling while
        // preventing a device-signed advert and peer query sharing a relay.
        config.node.discovery.nostr.enabled = true;
        config.node.discovery.nostr.peerfinding_source = NostrPeerfindingSource::External;
        config.node.discovery.nostr.advertise = true;
        config.node.discovery.nostr.advert_relays = relay_urls.to_vec();
        config.node.discovery.nostr.app = discovery_scope.to_string();
        // Nearby is an app-scoped, open service: compatible Iris peers are not
        // necessarily in our device roster yet. FIPS still bounds open discovery
        // and authenticates every connection with Noise.
        config.node.discovery.nostr.policy = if nearby_ip_enabled {
            NostrDiscoveryPolicy::Open
        } else {
            NostrDiscoveryPolicy::ConfiguredOnly
        };
        config.transports.webrtc = TransportInstances::Single(WebRtcConfig {
            advertise_on_nostr: Some(true),
            auto_connect: Some(true),
            accept_connections: Some(true),
            max_connections: Some(FIPS_WEBRTC_MAX_CONNECTIONS),
            // Inherit FIPS STUN defaults to discover direct routes through NAT.
            ..WebRtcConfig::default()
        });
        true
    } else {
        // Relay-free, non-nearby endpoints keep WebRTC available for in-band
        // FIPS session negotiation without enabling Nostr discovery or public
        // default STUN servers.
        config.node.discovery.nostr.enabled = false;
        config.node.discovery.nostr.advertise = false;
        config.node.discovery.nostr.advert_relays.clear();
        config.node.discovery.nostr.stun_servers.clear();
        config.transports.webrtc = TransportInstances::Single(WebRtcConfig {
            advertise_on_nostr: Some(false),
            auto_connect: Some(true),
            accept_connections: Some(true),
            max_connections: Some(FIPS_WEBRTC_MAX_CONNECTIONS),
            stun_servers: Some(Vec::new()),
            ..WebRtcConfig::default()
        });
        false
    }
}

pub(super) fn configure_fips_lan(config: &mut Config, udp_enabled: bool, mdns_enabled: bool) {
    config.node.discovery.lan.enabled = udp_enabled && mdns_enabled;
    config.transports.udp = if udp_enabled {
        TransportInstances::Single(UdpConfig {
            bind_addr: Some("0.0.0.0:0".to_string()),
            advertise_on_nostr: Some(false),
            public: Some(false),
            outbound_only: Some(false),
            accept_connections: Some(true),
            ..UdpConfig::default()
        })
    } else {
        TransportInstances::default()
    };
}

pub(super) async fn run_recent_peer_observer(
    endpoint: Arc<FipsEndpoint>,
    recent_peers: Arc<RwLock<DeviceSyncRecentPeers>>,
) {
    loop {
        let peers = match peer_snapshot::query(|| endpoint.peers()).await {
            Ok(peers) => peers,
            Err(_) => return,
        };
        if let Ok(mut recent_peers) = recent_peers.write() {
            if let Err(error) =
                recent_peers.observe_and_flush_if_due(&peers, crate::perflog::now_ms())
            {
                crate::perflog!("fips_recent_peers.observe error={error}");
            }
        }
        sleep(RECENT_PEERS_OBSERVE_INTERVAL).await;
    }
}

pub(super) async fn shutdown_shared_fips(
    endpoint: Arc<FipsEndpoint>,
    pubsub: Option<Arc<FipsPubsubClient>>,
    recent_peers: Option<Arc<RwLock<DeviceSyncRecentPeers>>>,
) {
    if let Some(pubsub) = pubsub {
        pubsub.shutdown_shared().await;
    }
    if let Some(recent_peers) = recent_peers {
        if let Ok(peers) = endpoint.peers().await {
            if let Ok(mut recent_peers) = recent_peers.write() {
                if let Err(error) = recent_peers.observe_and_flush(&peers, crate::perflog::now_ms())
                {
                    crate::perflog!("fips_recent_peers.shutdown error={error}");
                }
            }
        }
    }
    let _ = endpoint.shutdown().await;
}

pub(super) fn same_host_hashtree_enabled() -> bool {
    same_host_hashtree_setting(std::env::var(SAME_HOST_HASHTREE_ENV).ok().as_deref())
}

pub(super) fn same_host_hashtree_setting(value: Option<&str>) -> bool {
    !value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

pub(super) fn configured_websocket_seeds() -> Option<WebSocketConfig> {
    let configured = std::env::var(WEBSOCKET_SEED_URLS_ENV).ok();
    let seed_urls = websocket_seed_urls(configured.as_deref());
    let bind_addr = std::env::var("IRIS_CHAT_FIPS_WEBSOCKET_BIND_ADDR")
        .ok()
        .filter(|value| !value.trim().is_empty());
    (!seed_urls.is_empty() || bind_addr.is_some()).then_some(WebSocketConfig {
        bind_addr,
        seed_urls,
        ..WebSocketConfig::default()
    })
}

pub(super) fn configured_local_rendezvous_addr() -> Result<Option<SocketAddrV4>, String> {
    let Some(value) = std::env::var(LOCAL_RENDEZVOUS_ADDR_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(None);
    };
    parse_local_rendezvous_addr(&value).map(Some)
}

pub(super) fn parse_local_rendezvous_addr(value: &str) -> Result<SocketAddrV4, String> {
    let address = value.trim().parse::<SocketAddrV4>().map_err(|error| {
        format!("{LOCAL_RENDEZVOUS_ADDR_ENV} must be an IPv4 loopback address: {error}")
    })?;
    if !address.ip().is_loopback() || address.port() == 0 {
        return Err(format!(
            "{LOCAL_RENDEZVOUS_ADDR_ENV} must be a non-zero IPv4 loopback address"
        ));
    }
    Ok(address)
}

impl AppCore {
    pub(super) fn same_host_endpoint_config(&self) -> Option<DeviceSyncConfig> {
        let logged_in = self.logged_in.as_ref()?;
        let owner_hex = logged_in.owner_pubkey.to_hex();
        let device_hex = logged_in.device_keys.public_key().to_hex();
        let local_npub = fips_peer_from_hex(&device_hex)?.npub();
        Some(DeviceSyncConfig {
            key: format!("{owner_hex}:{device_hex}:local-only"),
            owner_hex,
            local_npub,
            roster_at: 0,
            secret_hex: logged_in.device_keys.secret_key().to_secret_hex(),
            relay_urls: Vec::new(),
            siblings: Vec::new(),
            peers: Vec::new(),
            nearby_ip_enabled: false,
        })
    }

    pub(super) fn device_sync_config(&self) -> Option<DeviceSyncConfig> {
        let logged_in = self.logged_in.as_ref()?;
        let owner_hex = logged_in.owner_pubkey.to_hex();
        let local_hex = logged_in.device_keys.public_key().to_hex();
        let local_npub = fips_peer_from_hex(&local_hex)?.npub();
        let roster = self.app_keys.get(&owner_hex);
        let roster_at = self.device_sync_roster_at().unwrap_or_default();
        let siblings = roster
            .into_iter()
            .flat_map(|roster| roster.devices.iter())
            .filter(|device| self.device_sync_peer_is_authorized(&device.identity_pubkey_hex))
            .filter_map(|device| fips_peer_from_hex(&device.identity_pubkey_hex))
            .collect::<Vec<_>>();
        let mut peer_by_npub = BTreeMap::new();
        for peer in self
            .app_keys
            .values()
            .flat_map(|known| known.devices.iter())
            .filter(|device| device.identity_pubkey_hex != local_hex)
            .filter_map(|device| fips_peer_from_hex(&device.identity_pubkey_hex))
        {
            peer_by_npub.insert(peer.npub(), peer);
        }
        for peer in &siblings {
            peer_by_npub.insert(peer.npub(), *peer);
        }
        let peers = peer_by_npub.into_values().collect::<Vec<_>>();
        let relay_urls = logged_in
            .relay_urls
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let ble_requested = self.pending_host_ble.is_some() || self.host_ble_attached;
        let nearby_ip_enabled =
            self.preferences.nearby_enabled && self.preferences.nearby_lan_enabled;
        if peers.is_empty() && siblings.is_empty() && !ble_requested && !nearby_ip_enabled {
            return None;
        }
        let key = format!(
            "{}:{}:{:?}:{}:{}:{}:{}",
            owner_hex,
            roster_at,
            siblings,
            peers
                .iter()
                .map(FipsPeerIdentity::npub)
                .collect::<Vec<_>>()
                .join(","),
            relay_urls.join(","),
            ble_requested,
            nearby_ip_enabled
        );
        Some(DeviceSyncConfig {
            key,
            owner_hex,
            local_npub,
            roster_at,
            secret_hex: logged_in.device_keys.secret_key().to_secret_hex(),
            relay_urls,
            siblings,
            peers,
            nearby_ip_enabled,
        })
    }
}
