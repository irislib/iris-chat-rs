use super::*;
use nostr_pubsub::{EventBus, EventSource, VerifiedEvent};

const ADVERT_INITIAL_POLL_INTERVAL: Duration = Duration::from_secs(2);
const ADVERT_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const ADVERT_BACKGROUND_REFRESH_INTERVAL: Duration = Duration::from_secs(300);
const ADVERT_EXPIRY_LEAD_SECS: u64 = 2;

#[derive(Default)]
struct OwnAdvertPublication {
    previous: Option<(Event, Instant)>,
    pending_backoff: Option<Duration>,
}

fn same_advert(left: &Event, right: &Event) -> bool {
    // Signing each poll changes the timestamp, ID, signature and expiration.
    // Keep every other field, including unknown tags, in the change detector.
    fn semantic_tags(event: &Event) -> impl Iterator<Item = &nostr::Tag> {
        event
            .tags
            .iter()
            .filter(|tag| tag.as_slice().first().map(String::as_str) != Some("expiration"))
    }
    left.pubkey == right.pubkey
        && left.kind == right.kind
        && left.content == right.content
        && semantic_tags(left).eq(semantic_tags(right))
}

impl OwnAdvertPublication {
    async fn publish_if_due<F, Fut>(
        &mut self,
        event: &Event,
        now: Instant,
        unix_now: u64,
        publish: F,
    ) -> bool
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        if self.previous.as_ref().is_some_and(|(previous, at)| {
            let expires_before_next_poll = previous.tags.expiration().is_some_and(|expiration| {
                expiration.as_secs() <= unix_now.saturating_add(ADVERT_EXPIRY_LEAD_SECS)
            });
            same_advert(previous, event)
                && now.saturating_duration_since(*at) < ADVERT_REFRESH_INTERVAL
                && !expires_before_next_poll
        }) {
            return false;
        }
        if publish().await {
            // Count from the start of publication: network waits must not extend
            // the previous advert's signed lifetime or the refresh interval.
            self.previous = Some((event.clone(), now));
            self.pending_backoff = None;
            true
        } else {
            // Never latch an undelivered advert for 60s/300s (for example when
            // startup runs before message servers finish connecting).
            self.note_unavailable();
            false
        }
    }

    fn note_unavailable(&mut self) {
        self.pending_backoff = Some(match self.pending_backoff {
            None => ADVERT_INITIAL_POLL_INTERVAL,
            Some(current) => current.saturating_mul(2).min(ADVERT_REFRESH_INTERVAL),
        });
    }

    fn reset_backoff(&mut self) {
        self.pending_backoff = None;
    }

    fn next_wait(
        &self,
        now: Instant,
        unix_now: u64,
        has_targets: bool,
        in_foreground: bool,
    ) -> Option<Duration> {
        if !has_targets {
            // Relay-free with no connected pubsub peers has nowhere to publish.
            // Park until a peer connects or transport/foreground state changes.
            return None;
        }
        let refresh_interval = if in_foreground {
            ADVERT_REFRESH_INTERVAL
        } else {
            ADVERT_BACKGROUND_REFRESH_INTERVAL
        };
        if let Some(backoff) = self.pending_backoff {
            return Some(backoff.min(refresh_interval));
        }
        let Some((previous, published_at)) = &self.previous else {
            // Waiting for the first usable advert after bind/STUN: exponential
            // backoff from 2s up to the refresh interval instead of fixed 2s polling.
            return Some(ADVERT_INITIAL_POLL_INTERVAL.min(refresh_interval));
        };
        let refresh_remaining =
            refresh_interval.saturating_sub(now.saturating_duration_since(*published_at));
        let expiry_remaining = previous.tags.expiration().map(|expiration| {
            let lead_deadline = expiration.as_secs().saturating_sub(ADVERT_EXPIRY_LEAD_SECS);
            Duration::from_secs(lead_deadline.saturating_sub(unix_now))
        });
        let due = match expiry_remaining {
            Some(expiry) => refresh_remaining.min(expiry),
            None => refresh_remaining,
        };
        Some(due.max(ADVERT_INITIAL_POLL_INTERVAL))
    }
}

pub(super) fn approved_providers(
    direct: &[PeerConfig],
    routed: &[FipsPeerIdentity],
    update: Option<FipsPeerIdentity>,
    limit: usize,
) -> Vec<FipsPeerIdentity> {
    let mut providers = routed
        .iter()
        .copied()
        .chain(direct.iter().filter_map(|peer| peer.peer_identity().ok()))
        .map(|peer| (peer.pubkey_bytes(), peer))
        .collect::<std::collections::BTreeMap<_, _>>();
    if let Some(update) = update {
        providers.remove(&update.pubkey_bytes());
        let mut selected = providers
            .into_values()
            .take(limit.saturating_sub(1))
            .collect::<Vec<_>>();
        if limit != 0 {
            selected.push(update);
        }
        selected
    } else {
        providers.into_values().take(limit).collect()
    }
}

impl AppCore {
    pub(in crate::core) fn mesh_public_service_authors(&self) -> Vec<PublicKey> {
        let mut authors = Vec::new();
        if let Some(login) = &self.logged_in {
            authors.extend([login.owner_pubkey, login.device_keys.public_key()]);
        }
        if let Ok(reference) = secure_update_ref() {
            if let Ok(publisher) = trusted_update_publisher(&reference) {
                if let Ok(key) = PublicKey::from_slice(&publisher.pubkey_bytes()) {
                    authors.push(key);
                }
            }
        }
        authors.extend(
            super::super::settings::pubsub_policy_options()
                .reputation
                .trusted_raters
                .iter()
                .filter_map(|key| PublicKey::parse(key).ok()),
        );
        authors.sort_unstable();
        authors.dedup();
        authors
    }
}

enum AdvertFetchOutcome {
    Ready(Box<Event>),
    Unavailable,
    Stopped,
}

async fn run_publish_own_adverts<HasTargets, Fetch, FetchFut, Publish, PublishFut>(
    wake: Arc<tokio::sync::Notify>,
    app_in_foreground: Arc<std::sync::atomic::AtomicBool>,
    mut has_targets: HasTargets,
    mut fetch_advert: Fetch,
    mut publish_advert: Publish,
) where
    HasTargets: FnMut() -> bool,
    Fetch: FnMut() -> FetchFut,
    FetchFut: std::future::Future<Output = AdvertFetchOutcome>,
    Publish: FnMut(Event) -> PublishFut,
    PublishFut: std::future::Future<Output = bool>,
{
    let mut published = OwnAdvertPublication::default();
    loop {
        let targets_available = has_targets();
        if targets_available {
            match fetch_advert().await {
                AdvertFetchOutcome::Ready(event) => {
                    let event = *event;
                    published
                        .publish_if_due(&event, Instant::now(), Timestamp::now().as_secs(), || {
                            publish_advert(event.clone())
                        })
                        .await;
                }
                AdvertFetchOutcome::Unavailable => {
                    published.note_unavailable();
                }
                AdvertFetchOutcome::Stopped => break,
            }
        }
        let in_foreground = app_in_foreground.load(std::sync::atomic::Ordering::Acquire);
        let wait = published.next_wait(
            Instant::now(),
            Timestamp::now().as_secs(),
            targets_available,
            in_foreground,
        );
        match wait {
            Some(delay) => {
                tokio::select! {
                    _ = wake.notified() => {
                        published.reset_backoff();
                    }
                    _ = sleep(delay) => {}
                }
            }
            None => {
                wake.notified().await;
                published.reset_backoff();
            }
        }
    }
}

pub(super) async fn publish_own_adverts(
    endpoint: Arc<FipsEndpoint>,
    pubsub: Arc<FipsPubsubClient>,
    public_client: Client,
    relays: Vec<RelayUrl>,
    wake: Arc<tokio::sync::Notify>,
    app_in_foreground: Arc<std::sync::atomic::AtomicBool>,
) {
    let pubsub_for_targets = pubsub.clone();
    let has_relays = !relays.is_empty();
    let endpoint_for_fetch = endpoint.clone();
    run_publish_own_adverts(
        wake,
        app_in_foreground,
        move || has_relays || pubsub_for_targets.connected_peer_count().unwrap_or(0) > 0,
        move || {
            let endpoint = endpoint_for_fetch.clone();
            async move {
                match endpoint.local_nostr_discovery_advert_event().await {
                    Ok(Some(event)) => AdvertFetchOutcome::Ready(Box::new(event)),
                    Ok(None) => AdvertFetchOutcome::Unavailable,
                    Err(_) if endpoint.is_stopped().await => AdvertFetchOutcome::Stopped,
                    Err(_) => AdvertFetchOutcome::Unavailable,
                }
            }
        },
        move |event| {
            let pubsub = pubsub.clone();
            let public_client = public_client.clone();
            let relays = relays.clone();
            async move {
                let mut pubsub_ok = false;
                if let Ok(verified) = VerifiedEvent::try_from(event.clone()) {
                    if pubsub
                        .publish(verified, EventSource::local_index("iris-chat-live-advert"))
                        .await
                        .is_ok()
                        && pubsub.connected_peer_count().unwrap_or(0) > 0
                    {
                        pubsub_ok = true;
                    }
                }
                if !relays.is_empty() {
                    super::super::super::publish_helpers::publish_event_once(
                        &public_client,
                        &relays,
                        &event,
                    )
                    .await
                    .is_ok()
                } else {
                    pubsub_ok
                }
            }
        },
    )
    .await;
}

#[cfg(test)]
#[path = "private_provider/advert_tests.rs"]
mod advert_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_provider_pool_requires_explicit_hints_and_public_updates_keep_their_route() {
        let update =
            FipsPeerIdentity::from_bytes(&Keys::generate().public_key().to_bytes()).unwrap();
        assert!(
            approved_providers(&[], &[], None, 64).is_empty(),
            "contacts, siblings and release services must not become implicit message providers"
        );
        let direct = (0..6)
            .map(|_| {
                PeerConfig::new(
                    Keys::generate().public_key().to_bech32().unwrap(),
                    "udp",
                    "127.0.0.1:7000",
                )
            })
            .collect::<Vec<_>>();
        let routed = direct[0].peer_identity().unwrap();
        let private = approved_providers(&direct, &[routed], None, 64);
        assert_eq!(private.len(), direct.len());
        assert!(!private.contains(&update));
        for limit in 0..5 {
            let public = approved_providers(&direct, &[routed], Some(update), limit);
            assert!(public.len() <= limit);
            assert_eq!(public.contains(&update), limit != 0);
        }
    }
}
