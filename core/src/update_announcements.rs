//! Update discovery shares the application's peer and message-server transports.
//! Standalone commands use the same configured servers without a login or VPN.

mod sources;
pub use sources::AvailableUpdateResolver;
#[cfg(test)]
mod shared_tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use fips_core::config::{TransportInstances, WebSocketConfig};
use hashtree_core::{HashTree, HashTreeConfig, MemoryStore, Store};
use hashtree_updater::{
    build_update_store, pick_best_update_check, HashtreeUpdater, NostrEventSubscriber,
    SecurePubsubBlossomConfig, UpdateCheck, UpdateCheckOptions, UpdateError, UpdateEventCache,
    UpdateRef, UpdateStore, UpdateTarget,
};
use nostr::{Keys, ToBech32};
use nostr_pubsub_fips::{FipsPubsubClient, FipsPubsubClientOptions};

pub const HAPS_APP_UPDATE_REF: &str =
    "haps://npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/iris-chat";
pub const HAPS_CLI_UPDATE_REF: &str =
    "haps://npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/iris";
pub const HTREE_UPDATE_REF: &str =
    "htree://npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/releases%2Firis-chat-rs/latest";
const DEFAULT_BLOSSOM_READ_SERVERS: &[&str] = &[
    "https://cdn.iris.to",
    "https://upload.iris.to",
    "https://blossom.primal.net",
];
#[cfg(not(test))]
const UPDATE_MANIFEST_TIMEOUT: Duration = Duration::from_secs(8);
#[cfg(test)]
const UPDATE_MANIFEST_TIMEOUT: Duration = Duration::from_secs(2);
type UpdateProvider = Arc<dyn NostrEventSubscriber>;
pub type SecureUpdateUpdater = HashtreeUpdater<AvailableUpdateResolver, UpdateStore>;
struct RegisteredUpdateProviders {
    providers: Vec<Weak<dyn NostrEventSubscriber>>,
    relay_urls: Vec<String>,
}
static UPDATE_PROVIDERS: OnceLock<Mutex<Option<RegisteredUpdateProviders>>> = OnceLock::new();
static UPDATE_BLOBS: OnceLock<Mutex<Option<Weak<dyn Store>>>> = OnceLock::new();

/// Borrow the account-owned blob service; logout must release it normally.
pub(crate) fn register_update_blob_store(store: Option<Arc<dyn Store>>) {
    *UPDATE_BLOBS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = store.as_ref().map(Arc::downgrade);
}

static UPDATE_EVENTS: OnceLock<Mutex<HashMap<String, UpdateEventCache>>> = OnceLock::new();

pub(crate) fn register_update_providers(providers: &[UpdateProvider], relay_urls: Vec<String>) {
    if let Ok(mut registered) = UPDATE_PROVIDERS.get_or_init(|| Mutex::new(None)).lock() {
        *registered = Some(RegisteredUpdateProviders {
            providers: providers.iter().map(Arc::downgrade).collect(),
            relay_urls,
        });
    }
}

pub(crate) async fn shared_update_providers(
    peer: Option<UpdateProvider>,
    client: Option<nostr_sdk::Client>,
    relay_urls: Vec<String>,
) -> (Vec<UpdateProvider>, Option<String>) {
    let mut providers: Vec<_> = peer.into_iter().collect();
    let mut error = None;
    if let Some(client) = client {
        if !relay_urls.is_empty() {
            match nostr_pubsub_relay::RelayEventBus::with_client(
                client,
                relay_urls,
                UPDATE_MANIFEST_TIMEOUT,
            )
            .await
            {
                Ok(provider) => providers.push(Arc::new(provider)),
                Err(failure) => error = Some(failure.to_string()),
            }
        }
    }
    (providers, error)
}

fn explicit_update_override() -> Result<Option<UpdateRef>, UpdateError> {
    std::env::var("IRIS_UPDATE_HTREE_REF")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(|raw| UpdateRef::parse(&raw))
        .transpose()
}

pub fn secure_update_ref() -> Result<UpdateRef, UpdateError> {
    Ok(explicit_update_override()?.unwrap_or(UpdateRef::parse(HTREE_UPDATE_REF)?))
}

fn secure_update_config() -> SecurePubsubBlossomConfig {
    SecurePubsubBlossomConfig {
        blossom_read_servers: env_csv("IRIS_UPDATE_BLOSSOM_SERVERS").unwrap_or_else(|| {
            DEFAULT_BLOSSOM_READ_SERVERS
                .iter()
                .map(|s| (*s).into())
                .collect()
        }),
        manifest_timeout: UPDATE_MANIFEST_TIMEOUT,
        download_timeout: Duration::from_secs(180),
    }
}

pub async fn build_secure_update_updater() -> Result<(UpdateRef, SecureUpdateUpdater), UpdateError>
{
    let reference = secure_update_ref()?;
    let updater = build_secure_update_updater_for(std::slice::from_ref(&reference)).await?;
    Ok((reference, updater))
}

async fn build_secure_update_updater_for(
    references: &[UpdateRef],
) -> Result<SecureUpdateUpdater, UpdateError> {
    let primary_ref = references
        .first()
        .ok_or_else(|| UpdateError::Announcement("no update references configured".into()))?;
    let (shared, configured_servers) = UPDATE_PROVIDERS
        .get_or_init(|| Mutex::new(None))
        .lock()
        .map_err(|_| UpdateError::Announcement("update provider lock poisoned".into()))?
        .as_ref()
        .map(|registered| {
            (
                registered
                    .providers
                    .iter()
                    .filter_map(Weak::upgrade)
                    .collect::<Vec<_>>(),
                Some(registered.relay_urls.clone()),
            )
        })
        .unwrap_or_default();
    let providers = if shared.is_empty() {
        standalone_update_providers(primary_ref, configured_servers).await?
    } else {
        shared
    };
    let updater = build_update_updater(providers, secure_update_config())?;
    let reference_uris: Vec<String> = references.iter().map(UpdateRef::to_uri).collect();
    let events: Vec<_> = UPDATE_EVENTS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map_err(|_| UpdateError::Announcement("update event cache lock poisoned".into()))?
        .iter()
        .filter(|(cached_uri, _)| reference_uris.contains(cached_uri))
        .flat_map(|(_, cache)| cache.resolver_events())
        .collect();
    for event in events {
        updater.resolver().ingest_event(event).await?;
    }
    Ok(updater)
}

fn build_update_updater(
    providers: Vec<UpdateProvider>,
    config: SecurePubsubBlossomConfig,
) -> Result<SecureUpdateUpdater, UpdateError> {
    let resolver = AvailableUpdateResolver::new(providers, config.manifest_timeout)?;
    build_update_downloader(resolver, config)
}

pub(crate) fn build_cached_update_downloader(
    resolver: AvailableUpdateResolver,
) -> Result<SecureUpdateUpdater, UpdateError> {
    build_update_downloader(resolver, secure_update_config())
}

fn build_update_downloader(
    resolver: AvailableUpdateResolver,
    config: SecurePubsubBlossomConfig,
) -> Result<SecureUpdateUpdater, UpdateError> {
    let primary = UPDATE_BLOBS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .and_then(Weak::upgrade)
        .unwrap_or_else(|| Arc::new(MemoryStore::new()));
    // The registered store already routes reads over the application's FIPS
    // connection and caches verified blocks for other peers to request.
    let store = build_update_store(primary, None, config)?;
    Ok(HashtreeUpdater::new(
        resolver,
        HashTree::new(HashTreeConfig::new(store).public()),
    ))
}

/// Keep the observed signed root between checks, without treating it as fresh.
pub async fn check_secure_update(
    current_version: String,
    target: UpdateTarget,
) -> Result<(SecureUpdateUpdater, UpdateCheck), UpdateError> {
    check_secure_update_for(HAPS_APP_UPDATE_REF, current_version, target).await
}

/// Check for a signed release, querying the unified Haps ref and legacy
/// `htree://` ref in one parallel window unless `IRIS_UPDATE_HTREE_REF`
/// overrides the update source.
pub async fn check_secure_update_for(
    haps_default_ref: &str,
    current_version: String,
    target: UpdateTarget,
) -> Result<(SecureUpdateUpdater, UpdateCheck), UpdateError> {
    let installed = installed_release_version(&current_version).to_owned();
    if let Some(reference) = explicit_update_override()? {
        let updater = build_secure_update_updater_for(std::slice::from_ref(&reference)).await?;
        let key = reference.resolver_key();
        let resolved = updater.resolver().resolve_event(&key).await;
        if let Some(event) = updater.resolver().latest_event(&key).await? {
            remember_update_event(&reference, event)?;
        }
        let event = resolved?.ok_or_else(|| UpdateError::ReleaseNotFound(reference.to_uri()))?;
        let check = updater
            .check_event(
                &event,
                &UpdateCheckOptions {
                    reference,
                    current_version: installed,
                    target,
                    ..Default::default()
                },
            )
            .await?;
        return Ok((updater, check));
    }

    let primary = UpdateRef::parse(haps_default_ref)?;
    let fallback = UpdateRef::parse(HTREE_UPDATE_REF)?;
    let refs = [primary.clone(), fallback.clone()];
    let updater = build_secure_update_updater_for(&refs).await?;
    let primary_key = primary.resolver_key();
    let fallback_key = fallback.resolver_key();
    let keys = [primary_key.clone(), fallback_key.clone()];
    let results = updater.resolver().resolve_events(&keys).await?;
    for (reference, key) in [(&primary, &primary_key), (&fallback, &fallback_key)] {
        if let Some(event) = updater.resolver().latest_event(key).await? {
            remember_update_event(reference, event)?;
        }
    }

    let mut candidates = Vec::new();
    let mut last_err = None;
    for (idx, (reference, result)) in refs.into_iter().zip(results).enumerate() {
        let is_primary = idx == 0;
        match result {
            Ok(Some(event)) => {
                let opts = UpdateCheckOptions {
                    reference,
                    current_version: installed.clone(),
                    target: target.clone(),
                    ..Default::default()
                };
                match updater.check_event(&event, &opts).await {
                    Ok(check) => candidates.push((is_primary, check)),
                    Err(err) => last_err = Some(err),
                }
            }
            Ok(None) => {
                last_err = Some(UpdateError::ReleaseNotFound(reference.to_uri()));
            }
            Err(err) => {
                last_err = Some(UpdateError::Resolve(err));
            }
        }
    }
    let best = pick_best_update_check(candidates).ok_or_else(|| {
        last_err.unwrap_or_else(|| UpdateError::ReleaseNotFound(primary.to_uri()))
    })?;
    Ok((updater, best))
}

fn installed_release_version(version: &str) -> &str {
    // Local Apple builds can append this marker to the calendar release. The
    // updater accepts YYYY.M.D.N, but not YYYY.M.D.N-debug. Compare the
    // underlying installed release; never rewrite a signed manifest version.
    version.strip_suffix("-debug").unwrap_or(version)
}

fn remember_update_event(
    reference: &UpdateRef,
    event: hashtree_resolver::Event,
) -> Result<(), UpdateError> {
    let id = event.id;
    let uri = reference.to_uri();
    let mut guard = UPDATE_EVENTS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map_err(|_| UpdateError::Announcement("update event cache lock poisoned".into()))?;
    if !guard.contains_key(&uri) {
        guard.insert(uri.clone(), UpdateEventCache::new(reference)?);
    }
    let cache = guard.get_mut(&uri).ok_or_else(|| {
        UpdateError::Announcement("update event cache was not initialized".into())
    })?;
    cache.ingest_event(event)?;
    if cache
        .latest()
        .is_none_or(|latest| latest.as_event().id != id)
    {
        return Err(UpdateError::Announcement(
            "a newer signed release was already observed".into(),
        ));
    }
    Ok(())
}

pub(crate) fn trusted_update_publisher(
    reference: &UpdateRef,
) -> Result<fips_core::PeerIdentity, UpdateError> {
    fips_core::PeerIdentity::from_npub(&reference.npub).map_err(|error| {
        UpdateError::InvalidReference(format!("invalid update publisher: {error}"))
    })
}

fn update_pubsub_options(reference: &UpdateRef) -> Result<FipsPubsubClientOptions, UpdateError> {
    Ok(FipsPubsubClientOptions {
        // Only the configured release authority is a routing target. Event
        // authors observed through pubsub never expand this trusted list.
        routed_peers: vec![trusted_update_publisher(reference)?],
        ..FipsPubsubClientOptions::default()
    })
}

async fn standalone_update_providers(
    reference: &UpdateRef,
    configured_servers: Option<Vec<String>>,
) -> Result<Vec<UpdateProvider>, UpdateError> {
    // Retain the user's server choices after shared transports stop, including
    // an empty list. Only standalone processes use defaults or CLI overrides.
    let overridden = configured_servers
        .is_none()
        .then(|| env_csv("IRIS_UPDATE_RELAYS"))
        .flatten();
    let relay_only = overridden.as_ref().is_some_and(|relays| !relays.is_empty());
    let relays = configured_servers
        .or(overridden)
        .unwrap_or_else(crate::core::configured_relays);
    let peers = async {
        if relay_only {
            return Ok(None);
        }
        tokio::time::timeout(
            Duration::from_secs(4),
            standalone_update_provider(reference),
        )
        .await
        .map_err(|_| UpdateError::Announcement("timed out starting update peers".into()))?
        .map(Some)
    };
    let servers = async {
        if relays.is_empty() {
            return Ok(None);
        }
        tokio::time::timeout(
            Duration::from_secs(4),
            nostr_pubsub_relay::RelayEventBus::new(relays, UPDATE_MANIFEST_TIMEOUT),
        )
        .await
        .map_err(|_| UpdateError::Announcement("timed out starting update message servers".into()))?
        .map(|provider| Some(Arc::new(provider) as UpdateProvider))
        .map_err(|error| UpdateError::Announcement(error.to_string()))
    };
    let (peers, servers) = tokio::join!(peers, servers);
    let mut providers = Vec::new();
    let mut failures = Vec::new();
    match peers {
        Ok(Some(provider)) => providers.push(provider),
        Ok(None) => {}
        Err(error) => failures.push(error.to_string()),
    }
    match servers {
        Ok(Some(provider)) => providers.push(provider),
        Ok(None) => {}
        Err(error) => failures.push(error.to_string()),
    }
    if providers.is_empty() {
        return Err(UpdateError::Announcement(failures.join("; ")));
    }
    Ok(providers)
}

async fn standalone_update_provider(
    reference: &UpdateRef,
) -> Result<Arc<dyn NostrEventSubscriber>, UpdateError> {
    let mut config = fips_core::Config::new();
    config.node.control.enabled = false;
    config.node.discovery.nostr.enabled = false;
    config.node.discovery.nostr.advertise = false;
    config.transports.websocket = TransportInstances::Single(WebSocketConfig {
        seed_urls: websocket_seed_urls(
            std::env::var("IRIS_FIPS_WEBSOCKET_SEED_URLS")
                .ok()
                .as_deref(),
        ),
        ..WebSocketConfig::default()
    });
    standalone_fips_update_provider(reference, config).await
}

async fn standalone_fips_update_provider(
    reference: &UpdateRef,
    mut config: fips_core::Config,
) -> Result<Arc<dyn NostrEventSubscriber>, UpdateError> {
    // Reading updates does not require carrying unrelated network traffic.
    config.node.strict_client_only = true;
    config.node.routing.mode = fips_core::config::RoutingMode::ReplyLearned;
    let pubsub_options = update_pubsub_options(reference)?;
    let endpoint = fips_core::FipsEndpoint::builder()
        .config(config)
        .identity_nsec(
            Keys::generate()
                .secret_key()
                .to_bech32()
                .unwrap_or_else(|never| match never {}),
        )
        .discovery_scope("iris-chat-updates")
        .local_rendezvous()
        .without_system_tun()
        .bind()
        .await
        .map_err(|error| UpdateError::Announcement(error.to_string()))?;
    let client = Arc::new(
        FipsPubsubClient::start(Arc::new(endpoint), pubsub_options)
            .await
            .map_err(|error| UpdateError::Announcement(error.to_string()))?,
    );
    Ok(Arc::new(client.fresh_subscriber()))
}

pub(crate) fn websocket_seed_urls(configured: Option<&str>) -> Vec<String> {
    configured
        .unwrap_or("wss://fips2.iris.to/fips,wss://fips1.iris.to/fips")
        .split(',')
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn env_csv(name: &str) -> Option<Vec<String>> {
    std::env::var(name).ok().map(|value| {
        value
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_resolver::{nostr::HASHTREE_KIND, RootResolver};
    use hashtree_updater::build_secure_pubsub_blossom_updater;
    use nostr::{EventBuilder, Kind, Tag, TagKind};
    use nostr_pubsub::{EventBus, EventSource, InMemoryEventBus, VerifiedEvent};

    #[test]
    fn standalone_routes_only_to_the_configured_update_publisher() {
        let default = UpdateRef::parse(HTREE_UPDATE_REF).unwrap();
        assert_eq!(
            update_pubsub_options(&default).unwrap().routed_peers,
            [fips_core::PeerIdentity::from_npub(&default.npub).unwrap()]
        );

        let reference = UpdateRef {
            npub: Keys::generate().public_key().to_bech32().unwrap(),
            tree_name: "releases/test".into(),
            path: Some("latest".into()),
        };
        assert_eq!(
            update_pubsub_options(&reference).unwrap().routed_peers,
            [fips_core::PeerIdentity::from_npub(&reference.npub).unwrap()]
        );
        let malformed = UpdateRef::parse("htree://npub1invalid/releases/test").unwrap();
        assert!(update_pubsub_options(&malformed).is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn standalone_websocket_updater_discovers_local_provider_across_scopes() {
        let rendezvous = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(rendezvous_addr) = rendezvous.local_addr().unwrap() else {
            panic!("expected loopback IPv4 address");
        };
        drop(rendezvous);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let seed_addr = listener.local_addr().unwrap();
        drop(listener);

        // The WebSocket seed cannot reach the local-only publisher. Joining
        // local rendezvous is the only path to its retained signed event.
        let mut seed_config = fips_core::Config::new();
        seed_config.node.routing.mode = fips_core::config::RoutingMode::ReplyLearned;
        seed_config.node.control.enabled = false;
        seed_config.node.discovery.nostr.enabled = false;
        seed_config.node.discovery.lan.enabled = false;
        seed_config.transports.websocket = TransportInstances::Single(WebSocketConfig {
            bind_addr: Some(seed_addr.to_string()),
            ..WebSocketConfig::default()
        });
        let seed = fips_core::FipsEndpoint::builder()
            .config(seed_config)
            .without_system_tun()
            .bind()
            .await
            .unwrap();

        let keys = Keys::generate();
        let reference = UpdateRef {
            npub: keys.public_key().to_bech32().unwrap(),
            tree_name: "releases/local-regression".into(),
            path: Some("latest".into()),
        };
        let mut config = fips_core::Config::new();
        config.node.routing.mode = fips_core::config::RoutingMode::ReplyLearned;
        config.node.control.enabled = false;
        config.node.discovery.nostr.enabled = false;
        config.node.discovery.nostr.advertise = false;
        config.node.discovery.lan.enabled = false;
        config.node.discovery.local.rendezvous_addr = rendezvous_addr;
        config.transports.websocket = TransportInstances::Single(WebSocketConfig {
            seed_urls: vec![format!("ws://{seed_addr}/fips")],
            ..WebSocketConfig::default()
        });
        let mut publisher_config = config.clone();
        publisher_config.transports.websocket =
            TransportInstances::Single(WebSocketConfig::default());
        let publisher_endpoint = Arc::new(
            fips_core::FipsEndpoint::builder()
                .config(publisher_config)
                .identity_nsec(keys.secret_key().to_bech32().unwrap())
                .discovery_scope("hashtree-provider")
                .local_rendezvous()
                .without_system_tun()
                .bind()
                .await
                .unwrap(),
        );
        let publisher = FipsPubsubClient::start(
            publisher_endpoint.clone(),
            FipsPubsubClientOptions::default(),
        )
        .await
        .unwrap();
        let event = EventBuilder::new(Kind::Custom(HASHTREE_KIND), "")
            .tags([
                Tag::identifier(&reference.tree_name),
                Tag::custom(TagKind::Custom("hash".into()), ["42".repeat(32)]),
            ])
            .sign_with_keys(&keys)
            .unwrap();
        publisher
            .publish(
                VerifiedEvent::try_from(event).unwrap(),
                EventSource::local_index("release-test"),
            )
            .await
            .unwrap();

        assert_eq!(
            update_pubsub_options(&reference).unwrap().routed_peers,
            [fips_core::PeerIdentity::from_npub(&reference.npub).unwrap()],
            "same-machine discovery must retain the trusted publisher route"
        );
        let provider = standalone_fips_update_provider(&reference, config)
            .await
            .unwrap();
        let updater = build_secure_pubsub_blossom_updater(
            provider,
            SecurePubsubBlossomConfig {
                blossom_read_servers: Vec::new(),
                ..secure_update_config()
            },
        )
        .await
        .unwrap();
        // Subscribe immediately: production startup must replay the request
        // when the authenticated local provider becomes reachable.
        let resolved = updater.resolver().resolve(&reference.resolver_key()).await;
        drop(updater);
        publisher.shutdown().await;
        publisher_endpoint.shutdown().await.unwrap();
        seed.shutdown().await.unwrap();
        assert_eq!(resolved.unwrap().unwrap().hash, [0x42; 32]);
    }

    #[test]
    fn signed_updater_accepts_installed_calendar_debug_build() {
        let manifest = hashtree_updater::UpdateManifest {
            version: "2026.9.30+3".into(),
            tag: Some("v2026.9.30.3".into()),
            ..Default::default()
        };
        assert!(manifest
            .is_newer_than(installed_release_version("2026.9.24.4-debug"))
            .expect("the locally built Mac version must be comparable"));
        let calendar_manifest = hashtree_updater::UpdateManifest {
            version: "2026.9.30.3".into(),
            ..Default::default()
        };
        for version in ["2026.9.30.3", "2026.9.30.3-debug"] {
            assert!(!calendar_manifest
                .is_newer_than(installed_release_version(version))
                .unwrap());
        }
        assert!(!manifest
            .is_newer_than(installed_release_version("2026.10.1.8-debug"))
            .unwrap());
    }

    #[test]
    fn installed_update_version_preserves_release_and_unknown_suffixes() {
        for version in [
            "2026.9.30.3",
            "2026.9.30",
            "1.2.3-beta.1",
            "2026.9.24.4-unknown",
        ] {
            assert_eq!(installed_release_version(version), version);
        }
        let manifest = hashtree_updater::UpdateManifest {
            version: "2026.9.30+3".into(),
            ..Default::default()
        };
        assert!(manifest
            .is_newer_than(installed_release_version("2026.9.24.4-unknown"))
            .is_err());
        assert!(manifest
            .is_newer_than(installed_release_version("not-a-version-debug"))
            .is_err());
    }

    #[tokio::test]
    async fn shared_provider_resolves_live_signed_release_without_relays() {
        let keys = Keys::generate();
        let reference = UpdateRef {
            npub: keys.public_key().to_bech32().unwrap(),
            tree_name: "releases/iris-chat-rs".into(),
            path: Some("latest".into()),
        };
        let event = EventBuilder::new(Kind::Custom(HASHTREE_KIND), "")
            .tags([
                Tag::identifier(&reference.tree_name),
                Tag::custom(TagKind::Custom("l".into()), ["hashtree"]),
                Tag::custom(TagKind::Custom("hash".into()), ["42".repeat(32)]),
            ])
            .sign_with_keys(&keys)
            .unwrap();
        let provider = Arc::new(InMemoryEventBus::new());
        let shared: Arc<dyn NostrEventSubscriber> = provider.clone();
        // Registered app-provider wiring is covered in an isolated child by
        // shared_tests. Keep this live-delivery test independent of AppCore
        // instances that replace the process registration in parallel tests.
        let updater = build_update_updater(vec![shared], secure_update_config()).unwrap();
        let key = reference.resolver_key();
        let (resolved, _) = tokio::join!(updater.resolver().resolve(&key), async {
            provider
                .publish(
                    VerifiedEvent::try_from(event).unwrap(),
                    EventSource::peer("release-peer"),
                )
                .await
                .unwrap();
        });
        assert_eq!(resolved.unwrap().unwrap().hash, [0x42; 32]);
    }

    #[tokio::test]
    async fn quiet_provider_reports_inconclusive_check() {
        let provider = Arc::new(InMemoryEventBus::new());
        let updater = build_secure_pubsub_blossom_updater(
            provider,
            SecurePubsubBlossomConfig {
                blossom_read_servers: Vec::new(),
                manifest_timeout: Duration::from_millis(1),
                download_timeout: Duration::from_millis(1),
            },
        )
        .await
        .unwrap();
        assert!(updater
            .resolver()
            .resolve(&secure_update_ref().unwrap().resolver_key())
            .await
            .is_err());
    }

    #[test]
    fn release_cache_never_rolls_back_between_checks() {
        let keys = Keys::generate();
        let reference = UpdateRef {
            npub: keys.public_key().to_bech32().unwrap(),
            tree_name: "releases/cache-regression".into(),
            path: None,
        };
        let root = |at| {
            EventBuilder::new(Kind::Custom(HASHTREE_KIND), "")
                .tags([
                    Tag::identifier(&reference.tree_name),
                    Tag::custom(TagKind::Custom("hash".into()), ["42".repeat(32)]),
                ])
                .custom_created_at(nostr::Timestamp::from(at))
                .sign_with_keys(&keys)
                .unwrap()
        };
        let latest = root(2);
        remember_update_event(&reference, latest.clone()).unwrap();
        remember_update_event(&reference, latest.clone()).unwrap();
        assert!(remember_update_event(&reference, root(1)).is_err());
        let cache = UPDATE_EVENTS.get().unwrap().lock().unwrap();
        assert_eq!(
            cache
                .get(&reference.to_uri())
                .unwrap()
                .latest()
                .unwrap()
                .as_event()
                .id,
            latest.id
        );
    }
}
