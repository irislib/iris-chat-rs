//! Receiver-driven viewport subscriptions, publisher demand aggregation,
//! and per-receiver adaptive layer isolation (`ReceiverLayerGuard`).
use super::wire::{TRACK_AUDIO, TRACK_SCREEN, TRACK_VIDEO_HIGH, TRACK_VIDEO_LOW};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoLayer {
    None,
    Low,
    High,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerSubscription {
    pub audio: bool,
    pub video: VideoLayer,
    pub screen: bool,
}

impl Default for PeerSubscription {
    fn default() -> Self {
        Self {
            audio: true,
            video: VideoLayer::None,
            screen: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ViewportPeer {
    pub peer: String,
    pub video_enabled: bool,
    pub screen_sharing: bool,
}

pub fn subscription_to_tracks(sub: PeerSubscription) -> Vec<u8> {
    let mut tracks = Vec::with_capacity(3);
    if sub.audio {
        tracks.push(TRACK_AUDIO);
    }
    match sub.video {
        VideoLayer::Low => tracks.push(TRACK_VIDEO_LOW),
        VideoLayer::High => tracks.push(TRACK_VIDEO_HIGH),
        VideoLayer::None => {}
    }
    if sub.screen {
        tracks.push(TRACK_SCREEN);
    }
    tracks
}

pub fn tracks_to_subscription(tracks: &[u8]) -> PeerSubscription {
    let has_high = tracks.contains(&TRACK_VIDEO_HIGH);
    let has_low = tracks.contains(&TRACK_VIDEO_LOW);
    PeerSubscription {
        audio: tracks.contains(&TRACK_AUDIO),
        video: if has_high {
            VideoLayer::High
        } else if has_low {
            VideoLayer::Low
        } else {
            VideoLayer::None
        },
        screen: tracks.contains(&TRACK_SCREEN),
    }
}

pub fn compute_viewport_subscriptions(
    peers: &[ViewportPeer],
    focused_peer: Option<&str>,
    max_video_decoders: usize,
    degraded_peers: &BTreeSet<String>,
    overrides: Option<&BTreeMap<String, PeerSubscription>>,
) -> BTreeMap<String, PeerSubscription> {
    let mut result = BTreeMap::new();
    let small_room = peers.len() < 4;

    let mut ordered: Vec<&ViewportPeer> = peers.iter().collect();
    ordered.sort_by_key(|p| {
        (
            if focused_peer == Some(p.peer.as_str()) {
                0
            } else {
                1
            },
            if p.screen_sharing { 0 } else { 1 },
            if p.video_enabled { 0 } else { 1 },
        )
    });

    let mut decoders_used = 0usize;
    for item in ordered {
        if let Some(over) = overrides.and_then(|m| m.get(&item.peer)) {
            result.insert(item.peer.clone(), *over);
            continue;
        }
        let degraded = degraded_peers.contains(&item.peer);
        let is_focused = focused_peer == Some(item.peer.as_str());
        let mut screen = false;
        let mut video = VideoLayer::None;

        if item.screen_sharing && decoders_used < max_video_decoders {
            screen = true;
            decoders_used += 1;
            if item.video_enabled && is_focused && decoders_used < max_video_decoders {
                video = VideoLayer::Low;
                decoders_used += 1;
            }
        } else if item.video_enabled && decoders_used < max_video_decoders {
            let wants_high = is_focused || (focused_peer.is_none() && small_room);
            video = if wants_high && !degraded {
                VideoLayer::High
            } else {
                VideoLayer::Low
            };
            decoders_used += 1;
        }

        result.insert(
            item.peer.clone(),
            PeerSubscription {
                audio: true,
                video,
                screen,
            },
        );
    }

    result
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PublisherDemand {
    pub want_audio: bool,
    pub want_low: bool,
    pub want_high: bool,
    pub want_screen: bool,
    pub audio_targets: Vec<String>,
    pub low_targets: Vec<String>,
    pub high_targets: Vec<String>,
    pub screen_targets: Vec<String>,
}

pub fn aggregate_publisher_demand(subs: &BTreeMap<String, PeerSubscription>) -> PublisherDemand {
    let mut demand = PublisherDemand::default();
    for (peer, sub) in subs {
        if sub.audio {
            demand.audio_targets.push(peer.clone());
        }
        match sub.video {
            VideoLayer::Low => demand.low_targets.push(peer.clone()),
            VideoLayer::High => demand.high_targets.push(peer.clone()),
            VideoLayer::None => {}
        }
        if sub.screen {
            demand.screen_targets.push(peer.clone());
        }
    }
    demand.want_audio = !demand.audio_targets.is_empty();
    demand.want_low = !demand.low_targets.is_empty();
    demand.want_high = !demand.high_targets.is_empty();
    demand.want_screen = !demand.screen_targets.is_empty();
    demand
}

#[derive(Clone, Copy, Debug)]
struct GuardState {
    degraded: bool,
    healthy_ms: u32,
}

pub struct ReceiverLayerGuard {
    downgrade_loss_ratio: f64,
    recover_healthy_ms: u32,
    states: BTreeMap<String, GuardState>,
}

impl Default for ReceiverLayerGuard {
    fn default() -> Self {
        Self::new(0.12, 6000)
    }
}

impl ReceiverLayerGuard {
    pub fn new(downgrade_loss_ratio: f64, recover_healthy_ms: u32) -> Self {
        Self {
            downgrade_loss_ratio,
            recover_healthy_ms,
            states: BTreeMap::new(),
        }
    }

    pub fn is_degraded(&self, peer: &str) -> bool {
        self.states.get(peer).is_some_and(|s| s.degraded)
    }

    pub fn degraded_set(&self) -> BTreeSet<String> {
        self.states
            .iter()
            .filter_map(|(p, s)| s.degraded.then_some(p.clone()))
            .collect()
    }

    pub fn remove_peer(&mut self, peer: &str) {
        self.states.remove(peer);
    }

    pub fn report(
        &mut self,
        peer: &str,
        current_layer: VideoLayer,
        expected: u32,
        received: u32,
        interval_ms: u32,
    ) -> VideoLayer {
        if current_layer == VideoLayer::None {
            return VideoLayer::None;
        }
        let state = self.states.entry(peer.to_string()).or_insert(GuardState {
            degraded: false,
            healthy_ms: 0,
        });
        let loss = if expected > 0 {
            expected.saturating_sub(received) as f64 / expected as f64
        } else if received == 0 {
            1.0
        } else {
            0.0
        };

        if current_layer == VideoLayer::High {
            if loss > self.downgrade_loss_ratio || (expected >= 5 && received == 0) {
                state.degraded = true;
                state.healthy_ms = 0;
                return VideoLayer::Low;
            }
            return VideoLayer::High;
        }

        if state.degraded {
            if loss <= 0.03 && received > 0 {
                state.healthy_ms = state.healthy_ms.saturating_add(interval_ms);
                if state.healthy_ms >= self.recover_healthy_ms {
                    state.degraded = false;
                    state.healthy_ms = 0;
                    return VideoLayer::High;
                }
            } else {
                state.healthy_ms = 0;
            }
            return VideoLayer::Low;
        }

        current_layer
    }
}
