use super::*;
use crate::core::protocol::public_discovery::{DiscoveryRelays, PublicDiscovery};
use fips_core::config::{
    PeerAdmissionConfig, PeerConfig, TransportInstances, UdpConfig, WebSocketConfig,
};
use fips_core::{Config, FipsEndpoint};
use nostr_pubsub::QueryOptions;
use nostr_pubsub_fips::{FipsAnonymousPublisher, FipsDiscoveryScope, FipsPubsubClientOptions};
use std::collections::BTreeSet;

const OPERATION_TIMEOUT: Duration = Duration::from_secs(12);

// Only FIPS provider scopes poll; public relays use live subscriptions.
#[derive(Debug)]
struct DiscoveryCadence {
    next: Duration,
}

impl Default for DiscoveryCadence {
    fn default() -> Self {
        Self {
            next: Duration::from_secs(30),
        }
    }
}

impl DiscoveryCadence {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn after_poll(&mut self, changed: bool) -> Duration {
        if changed {
            self.reset();
        }
        let delay = self.next;
        self.next = (delay * 2).min(Duration::from_secs(120));
        delay
    }
}

fn is_peer_advert_filter(filter: &Filter) -> bool {
    filter
        .kinds
        .as_ref()
        .is_some_and(|kinds| !kinds.is_empty() && kinds.iter().all(|kind| kind.as_u16() == 37195))
}

#[derive(Default)]
struct DiscoveryObservations {
    seen: HashSet<nostr::EventId>,
    order: std::collections::VecDeque<nostr::EventId>,
    advert_valid_until: Option<u64>,
    advert: Option<Event>,
}

impl DiscoveryObservations {
    fn remember(&mut self, event: &Event, advert_ttl_secs: u64) -> bool {
        let unseen = self.seen.insert(event.id);
        if unseen {
            self.order.push_back(event.id);
            if self.order.len() > 128 {
                if let Some(old) = self.order.pop_front() {
                    self.seen.remove(&old);
                }
            }
        }
        if event.kind.as_u16() == 37195 {
            // FIPS also limits the signed expiration by its local maximum
            // advert age. Never let quiet polling sleep past either bound.
            let max_age_until = event
                .created_at
                .as_secs()
                .saturating_add(advert_ttl_secs.saturating_mul(2));
            self.advert_valid_until =
                Some(event.tags.expiration().map_or(max_age_until, |expiration| {
                    expiration.as_secs().min(max_age_until)
                }));
            // Renewed signatures/timestamps/expiration are liveness, not new
            // endpoint semantics. Every accepted event still reaches FIPS and
            // updates this signed deadline, including an identical replay.
            // Multiple different adverts from one signed timestamp can all
            // remain acceptable to FIPS. Replaying A then B must not restart
            // the fast cadence on every poll just because their fields differ.
            let changed = unseen
                && self.advert.as_ref().is_none_or(|previous| {
                    previous.pubkey != event.pubkey
                        || previous.kind != event.kind
                        || previous.content != event.content
                        || !advert_semantic_tags(previous).eq(advert_semantic_tags(event))
                });
            self.advert = Some(event.clone());
            return changed;
        }
        unseen
    }

    fn delay(&mut self, quiet_delay: Duration, adverts: bool, now: u64) -> Duration {
        if !adverts {
            return quiet_delay;
        }
        match self
            .advert_valid_until
            .and_then(|until| until.checked_sub(now))
        {
            Some(remaining) if remaining > 0 => quiet_delay.min(Duration::from_secs(remaining)),
            // With no future deadline there is nothing to refresh before.
            // Quiet missing/expired adverts back off too; real route demand
            // wakes the exact peer. Admission/network time remains additional.
            _ => {
                self.advert_valid_until = None;
                quiet_delay
            }
        }
    }
}

fn advert_semantic_tags(event: &Event) -> impl Iterator<Item = &nostr::Tag> {
    event
        .tags
        .iter()
        .filter(|tag| tag.as_slice().first().map(String::as_str) != Some("expiration"))
}

#[derive(Default)]
struct DiscoveryPoll {
    attempted: bool,
    changed: bool,
    closed: bool,
}

impl DiscoveryPoll {
    fn next_delay(&self, cadence: &mut DiscoveryCadence) -> Option<Duration> {
        self.attempted.then(|| cadence.after_poll(self.changed))
    }
}

#[cfg(test)]
mod provider_wire_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(in crate::core) mod tls_tests;

/// Public infrastructure only. Never inherit contacts, account discovery,
/// listeners, local rendezvous, host BLE, or an identified endpoint's key.
#[derive(Clone)]
pub(in crate::core) struct PrivateMeshProviders {
    config: Config,
    options: FipsPubsubClientOptions,
    slots: Arc<tokio::sync::Semaphore>,
    discovery_slots: Arc<tokio::sync::Semaphore>,
    device_sync_slots: Arc<tokio::sync::Semaphore>,
    device_sync_authors: BTreeSet<PublicKey>,
    relays: Vec<RelayUrl>,
    key: String,
    relay_pool: Option<Arc<DiscoveryRelays>>,
}

impl PrivateMeshProviders {
    pub(in crate::core) fn new(
        peers: Vec<PeerConfig>,
        websocket: Option<WebSocketConfig>,
        providers: Vec<fips_core::PeerIdentity>,
        relays: Vec<RelayUrl>,
    ) -> Self {
        let key = format!("{peers:?}:{websocket:?}:{providers:?}:{relays:?}");
        let mut config = Config::new();
        // Disposable publishers and readers never export routing ancestry.
        config.node.strict_client_only = true;
        config.node.routing.mode = fips_core::config::RoutingMode::ReplyLearned;
        config.node.control.enabled = false;
        config.node.discovery.nostr.enabled = false;
        config.node.discovery.nostr.advertise = false;
        config.node.discovery.local.enabled = false;
        config.node.discovery.lan.enabled = false;
        config.peers = peers;
        config.transports.udp = TransportInstances::Single(UdpConfig {
            bind_addr: Some("0.0.0.0:0".into()),
            advertise_on_nostr: Some(false),
            accept_connections: Some(false),
            public: Some(false),
            ..Default::default()
        });
        if let Some(websocket) = websocket {
            config.transports.websocket = TransportInstances::Single(WebSocketConfig {
                seed_urls: websocket.seed_urls,
                ..Default::default()
            });
        }
        Self {
            config,
            options: FipsPubsubClientOptions {
                routed_peers: providers,
                query_timeout: OPERATION_TIMEOUT,
                max_replay_events: MESH_REPLAY_EVENTS,
                ..Default::default()
            },
            slots: Arc::new(tokio::sync::Semaphore::new(4)),
            discovery_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            device_sync_slots: Arc::new(tokio::sync::Semaphore::new(1)),
            device_sync_authors: BTreeSet::new(),
            relays,
            key,
            relay_pool: None,
        }
    }

    pub(in crate::core) fn with_device_sync_authors(
        mut self,
        authors: impl IntoIterator<Item = PublicKey>,
    ) -> Self {
        self.device_sync_authors = authors.into_iter().collect();
        // Replacing the authorized roster must also replace workers waiting for
        // admission under the previous roster, including after revocation.
        self.key
            .push_str(&format!(":device-sync={:?}", self.device_sync_authors));
        self
    }

    pub(in crate::core) fn with_excluded_peers(
        mut self,
        local_npub: &str,
        siblings: &[fips_core::PeerIdentity],
    ) -> Self {
        let mut denied_keys = HashSet::new();
        let mut denied_npubs = Vec::new();
        if let Ok(local) = fips_core::PeerIdentity::from_pubkey_str(local_npub) {
            denied_keys.insert(local.pubkey_bytes());
            denied_npubs.push(local.npub());
        } else {
            denied_npubs.push(local_npub.to_owned());
        }
        for peer in siblings {
            denied_keys.insert(peer.pubkey_bytes());
            denied_npubs.push(peer.npub());
        }
        denied_npubs.sort();
        denied_npubs.dedup();
        self.config.peers = self
            .config
            .peers
            .into_iter()
            .filter_map(|mut peer| {
                let identity = peer.peer_identity().ok()?;
                (!denied_keys.contains(&identity.pubkey_bytes())).then(|| {
                    peer.npub = identity.npub();
                    peer
                })
            })
            .collect();
        self.options
            .routed_peers
            .retain(|peer| !denied_keys.contains(&peer.pubkey_bytes()));
        self.key.push_str(&format!(":excluded={denied_npubs:?}"));
        self.config.node.peer_admission = PeerAdmissionConfig {
            // URL-only public WSS seeds have no identity until authenticated.
            // Denials apply on every carrier without excluding those providers.
            configured_only: false,
            denied_npubs,
        };
        self
    }

    pub(in crate::core) fn with_relay_pool(mut self, pool: Arc<DiscoveryRelays>) -> Self {
        self.relay_pool = Some(pool);
        self
    }

    pub(in crate::core) fn available(&self) -> bool {
        !self.options.routed_peers.is_empty()
    }

    async fn endpoint(&self) -> Result<PrivateEndpoint, String> {
        let endpoint = FipsEndpoint::builder()
            .config(self.config.clone())
            .identity_nsec(Keys::generate().secret_key().to_secret_hex())
            .without_system_tun()
            .bind()
            .await
            .map_err(|error| error.to_string())?;
        Ok(PrivateEndpoint(Arc::new(endpoint)))
    }

    pub(in crate::core) async fn publish(
        &self,
        event: VerifiedEvent,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), String> {
        if !self.available() {
            return Err("no approved private message provider".into());
        }
        let _slot = self
            .slots
            .acquire()
            .await
            .map_err(|error| error.to_string())?;
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err("private publication cancelled".into());
        }
        let endpoint = self.endpoint().await?;
        let publisher = FipsAnonymousPublisher::start(endpoint.0.clone(), self.options.clone())
            .await
            .map_err(|error| error.to_string())?;
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err("private publication cancelled".into());
        }
        // Only a provider-bound remote OK confirms admission. The application's
        // durable queue still owns retries and recipient receipt tracking.
        publisher
            .publish_once(event, OPERATION_TIMEOUT)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    async fn discover(
        &self,
        filters: Vec<Filter>,
        live: Arc<FipsEndpoint>,
        sender: Sender<CoreMsg>,
        observations: &mut DiscoveryObservations,
    ) -> DiscoveryPoll {
        let mut poll = DiscoveryPoll::default();
        let Some(filter) = filters.first() else {
            return poll;
        };
        let Ok(scope) = FipsDiscoveryScope::from_filter(filter) else {
            return poll;
        };
        // History recovery must not wait behind every contact's relay/provider
        // timeout. One bounded lane is reserved for authorized sibling adverts;
        // each lookup still has its own anonymous, single-author wire context.
        let slots = match &scope {
            FipsDiscoveryScope::Author(author)
                if self.device_sync_authors.contains(author)
                    && filters.iter().all(is_peer_advert_filter) =>
            {
                &self.device_sync_slots
            }
            _ => &self.discovery_slots,
        };
        let Ok(_slot) = slots.acquire().await else {
            return poll;
        };
        // Relay endpoint adverts arrive through shared live pub/sub. Only
        // explicitly configured FIPS providers use this one-subject query lane.
        if !self.available() {
            return poll;
        }
        poll.attempted = true;
        let Ok(endpoint) = self.endpoint().await else {
            return poll;
        };
        let Ok(client) = FipsPubsubClient::start_anonymous_discovery(
            endpoint.0.clone(),
            self.options.clone(),
            scope,
        )
        .await
        else {
            return poll;
        };
        if let Ok(result) = EventBus::query(
            &client,
            filters,
            QueryOptions {
                limit: Some(MESH_REPLAY_EVENTS),
            },
        )
        .await
        {
            for delivery in result.events {
                self.deliver_discovery(
                    delivery.event.into_event(),
                    &live,
                    &sender,
                    observations,
                    &mut poll,
                )
                .await;
            }
        }
        client.shutdown_shared().await;
        poll
    }

    async fn deliver_discovery(
        &self,
        event: Event,
        live: &FipsEndpoint,
        sender: &Sender<CoreMsg>,
        observations: &mut DiscoveryObservations,
        poll: &mut DiscoveryPoll,
    ) {
        if event.kind.as_u16() != 37195 && observations.seen.contains(&event.id) {
            return;
        }
        if event.kind.as_u16() == 37195 {
            // An event is new discovery data only after the endpoint accepts
            // its app/schema/freshness. Re-ingesting an equal advert reports
            // Replaced too, so that boolean alone is not a change detector.
            // Still offer it to FIPS: an exact-peer demand may be repairing an
            // evicted cache entry. Semantic equality suppresses only cadence
            // resets, never this cache repair or signed lifetime update.
            if !live
                .ingest_nostr_discovery_event(event.clone())
                .await
                .unwrap_or(false)
            {
                return;
            }
        } else if sender
            .send(CoreMsg::Internal(Box::new(InternalEvent::MeshEvent(
                event.clone(),
            ))))
            .is_err()
        {
            poll.closed = true;
            return;
        }
        poll.changed |=
            observations.remember(&event, self.config.node.discovery.nostr.advert_ttl_secs);
    }
}

/// Also shuts down after cancellation, including a blocked query/publication.
struct PrivateEndpoint(Arc<FipsEndpoint>);
impl Drop for PrivateEndpoint {
    fn drop(&mut self) {
        let endpoint = self.0.clone();
        tokio::spawn(async move {
            let _ = endpoint.shutdown().await;
        });
    }
}

#[derive(Default)]
pub(in crate::core) struct PrivateMeshDiscovery {
    provider_key: String,
    workers: BTreeMap<String, DiscoveryWorker>,
    relay_discovery: Option<PublicDiscovery>,
}

struct DiscoveryWorker {
    filters: Vec<Filter>,
    author: PublicKey,
    wake: Arc<tokio::sync::Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for DiscoveryWorker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl PrivateMeshDiscovery {
    pub(in crate::core) fn refresh_author(&self, author: PublicKey) {
        if let Some(relay) = &self.relay_discovery {
            relay.refresh(Some(author));
        }
        for worker in self
            .workers
            .values()
            .filter(|worker| worker.author == author)
        {
            worker.wake.notify_one();
        }
    }

    pub(in crate::core) fn refresh_all(&self) {
        if let Some(relay) = &self.relay_discovery {
            relay.refresh(None);
        }
        for worker in self.workers.values() {
            worker.wake.notify_one();
        }
    }

    pub(in crate::core) fn update(
        &mut self,
        providers: Arc<PrivateMeshProviders>,
        filters: Vec<Filter>,
        live: Arc<FipsEndpoint>,
        sender: Sender<CoreMsg>,
        runtime: &tokio::runtime::Runtime,
    ) {
        if self.provider_key != providers.key {
            self.workers.clear();
            self.relay_discovery = None;
            self.provider_key.clone_from(&providers.key);
        }
        let adverts = filters
            .iter()
            .filter(|filter| is_peer_advert_filter(filter))
            .cloned()
            .collect::<Vec<_>>();
        if providers.relays.is_empty() || adverts.is_empty() {
            self.relay_discovery = None;
        } else {
            let relay = self.relay_discovery.get_or_insert_with(|| {
                let _guard = runtime.enter();
                let pool = providers.relay_pool.clone().unwrap_or_default();
                PublicDiscovery::mesh(runtime.handle(), pool, live.clone())
            });
            let _ = relay.configure(&providers.relays, adverts);
        }
        if !providers.available() {
            self.workers.clear();
            return;
        }
        let mut scopes = std::collections::BTreeMap::<String, Vec<Filter>>::new();
        for filter in filters.into_iter().flat_map(split_provider_authors) {
            let Ok(scope) = FipsDiscoveryScope::from_filter(&filter) else {
                continue;
            };
            scopes.entry(format!("{scope:?}")).or_default().push(filter);
        }
        // Refuse excess scopes rather than combining unrelated lookup subjects.
        if scopes.len() > 512 {
            self.workers.clear();
            return;
        }
        self.workers
            .retain(|key, worker| scopes.get(key) == Some(&worker.filters));
        for (key, filters) in scopes {
            if self.workers.contains_key(&key) {
                continue;
            }
            let Some(scope) = filters
                .first()
                .and_then(|filter| FipsDiscoveryScope::from_filter(filter).ok())
            else {
                continue;
            };
            let author = match scope {
                FipsDiscoveryScope::Author(author) | FipsDiscoveryScope::Device(author) => author,
            };
            let adverts = filters.iter().any(|filter| {
                filter
                    .kinds
                    .as_ref()
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind.as_u16() == 37195))
            });
            let providers = providers.clone();
            let live = live.clone();
            let sender = sender.clone();
            let wake = Arc::new(tokio::sync::Notify::new());
            let requested = wake.clone();
            let worker_filters = filters.clone();
            let task = runtime.spawn(async move {
                let mut observations = DiscoveryObservations::default();
                let mut cadence = DiscoveryCadence::default();
                loop {
                    let poll = providers
                        .discover(
                            worker_filters.clone(),
                            live.clone(),
                            sender.clone(),
                            &mut observations,
                        )
                        .await;
                    if poll.closed {
                        break;
                    }
                    // Unchanged and failed reads both back off. Only accepted
                    // changed semantics or explicit demand resets the quiet schedule.
                    let Some(delay) = poll.next_delay(&mut cadence) else {
                        break;
                    };
                    let delay = observations.delay(delay, adverts, unix_now().get());
                    // A real demand is coalesced during a busy query. It never
                    // interrupts the in-flight anonymous authentication/read.
                    tokio::select! {
                        _ = sleep(delay) => {},
                        _ = requested.notified() => cadence.reset(),
                    }
                }
            });
            self.workers.insert(
                key,
                DiscoveryWorker {
                    filters,
                    author,
                    wake,
                    task,
                },
            );
        }
    }
}

// Unlike public relay discovery, FIPS provider discovery retains one anonymous
// subject per provider context. Do not merge this with the shared relay filters.
fn split_provider_authors(filter: Filter) -> Vec<Filter> {
    let Some(authors) = filter.authors.as_ref().filter(|authors| authors.len() > 1) else {
        return vec![filter];
    };
    authors
        .iter()
        .map(|author| {
            let mut scoped = filter.clone();
            scoped.authors = Some(BTreeSet::from([*author]));
            scoped
        })
        .collect()
}
