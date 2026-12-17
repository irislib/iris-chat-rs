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
    compute_viewport_subscriptions_with_audio(
        peers,
        focused_peer,
        max_video_decoders,
        degraded_peers,
        overrides,
        true,
        None,
    )
}

/// Computes receiver-driven track subscriptions with optional deafen (`audio_enabled = false`)
/// and receiver-selected top-K `active_audio_peers` (computed locally after E2EE decrypt).
pub fn compute_viewport_subscriptions_with_audio(
    peers: &[ViewportPeer],
    focused_peer: Option<&str>,
    max_video_decoders: usize,
    degraded_peers: &BTreeSet<String>,
    overrides: Option<&BTreeMap<String, PeerSubscription>>,
    audio_enabled: bool,
    active_audio_peers: Option<&BTreeSet<String>>,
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

        let audio = if !audio_enabled {
            false
        } else if let Some(active) = active_audio_peers {
            active.is_empty() || active.contains(&item.peer)
        } else {
            true
        };

        result.insert(
            item.peer.clone(),
            PeerSubscription {
                audio,
                video,
                screen,
            },
        );
    }

    result
}

/// Compute RMS amplitude `[0..1]` of a mono PCM frame (used strictly locally / E2EE, never cleartext).
pub fn compute_audio_rms(pcm: &[f32]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    let mut sum = 0.0f64;
    for &s in pcm {
        let v = f64::from(s);
        sum += v * v;
    }
    ((sum / pcm.len() as f64).sqrt() as f32).min(1.0)
}

/// Compact logarithmic 1-byte energy quantization `[0..255]` matching `@iris/calls 0.1.4`.
pub fn quantize_energy_byte(rms: f32) -> u8 {
    if !rms.is_finite() || rms <= 0.0005 {
        return 0;
    }
    let clamped = rms.min(1.0);
    let db = 20.0 * clamped.log10();
    (((db + 66.0) / 66.0) * 255.0).round().clamp(1.0, 255.0) as u8
}

pub fn dequantize_energy_byte(level: u8) -> f32 {
    if level == 0 {
        return 0.0;
    }
    let db = (f32::from(level) / 255.0) * 66.0 - 66.0;
    10.0f32.powf(db / 20.0)
}

#[derive(Clone, Copy, Debug)]
struct SpeakerActivity {
    energy: f32,
    priority: i32,
    last_active_ms: u64,
}

/// Receiver-side top-K active audio selector (zero cleartext VAD exposed to forwarders).
/// Fed strictly by locally decrypted audio RMS or E2EE energy/priority beacons.
pub struct ActiveAudioSelector {
    max_speakers: usize,
    hold_ms: u64,
    energy_floor: f32,
    switch_margin: f32,
    speakers: BTreeMap<String, SpeakerActivity>,
    selected: BTreeSet<String>,
}

impl Default for ActiveAudioSelector {
    fn default() -> Self {
        Self::new(4, 1500, 0.004, 1.25)
    }
}

impl ActiveAudioSelector {
    pub fn new(max_speakers: usize, hold_ms: u64, energy_floor: f32, switch_margin: f32) -> Self {
        Self {
            max_speakers: max_speakers.max(1),
            hold_ms: hold_ms.max(100),
            energy_floor: energy_floor.max(0.0),
            switch_margin: switch_margin.max(1.0),
            speakers: BTreeMap::new(),
            selected: BTreeSet::new(),
        }
    }

    pub fn max_speakers(&self) -> usize {
        self.max_speakers
    }

    pub fn set_max_speakers(&mut self, max_speakers: usize) {
        self.max_speakers = max_speakers.max(1);
    }

    pub fn report_activity(&mut self, peer: &str, energy: f32, priority: i32, now_ms: u64) {
        if !energy.is_finite() || energy < self.energy_floor {
            return;
        }
        let smoothed = self.speakers.get(peer).map_or(energy, |prev| {
            if energy > prev.energy {
                energy
            } else {
                prev.energy * 0.65 + energy * 0.35
            }
        });
        self.speakers.insert(
            peer.to_string(),
            SpeakerActivity {
                energy: smoothed,
                priority,
                last_active_ms: now_ms,
            },
        );
    }

    pub fn remove_peer(&mut self, peer: &str) {
        self.speakers.remove(peer);
        self.selected.remove(peer);
    }

    pub fn clear(&mut self) {
        self.speakers.clear();
        self.selected.clear();
    }

    pub fn select(&mut self, now_ms: u64) -> BTreeSet<String> {
        let expire_ms = self.hold_ms.saturating_mul(2);
        let expired: Vec<String> = self
            .speakers
            .iter()
            .filter_map(|(peer, state)| {
                (now_ms.saturating_sub(state.last_active_ms) > expire_ms).then_some(peer.clone())
            })
            .collect();
        for peer in expired {
            self.speakers.remove(&peer);
            self.selected.remove(&peer);
        }

        let mut candidates: Vec<(String, SpeakerActivity, f32)> = self
            .speakers
            .iter()
            .map(|(peer, &state)| {
                let held = self.selected.contains(peer)
                    && now_ms.saturating_sub(state.last_active_ms) <= self.hold_ms;
                let effective = if held {
                    state.energy * self.switch_margin
                } else {
                    state.energy
                };
                (peer.clone(), state, effective)
            })
            .collect();

        candidates.sort_by(|a, b| {
            b.1.priority
                .cmp(&a.1.priority)
                .then_with(|| {
                    let diff = b.2 - a.2;
                    if diff.abs() > 1e-6 {
                        b.2.total_cmp(&a.2)
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then_with(|| b.1.last_active_ms.cmp(&a.1.last_active_ms))
                .then_with(|| a.0.cmp(&b.0))
        });

        let mut next = BTreeSet::new();
        for (peer, _, _) in candidates.into_iter().take(self.max_speakers) {
            next.insert(peer);
        }
        self.selected = next.clone();
        next
    }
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
