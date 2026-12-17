use super::*;

impl GroupCallSession {
    pub(super) fn active_helpers_in_use(&self, now_ms: u64) -> BTreeSet<String> {
        let mut helpers = BTreeSet::new();
        for h in self.sender_upload_helpers(now_ms) {
            helpers.insert(h);
        }
        if let Some(c) = self.commit_helper(now_ms) {
            helpers.insert(c);
        }
        let eligible = self.topology.eligible_helpers(now_ms);
        for (peer, member) in &self.members {
            let route = self.topology.listener_helper_for_sender_with_eligible(
                &eligible,
                peer,
                member.sender_tag,
                &self.config.local_peer,
                self.config.route_options,
            );
            if let Some(p) = route.primary {
                helpers.insert(p);
            }
        }
        helpers
    }

    pub(super) fn reconcile(&mut self, now_ms: u64) -> Vec<GroupCallOutbox> {
        let health = self.topology_health(now_ms);
        let mode = self.topology.mode(now_ms);
        if mode != self.last_mode || health.mode != self.last_health_mode {
            self.last_mode = mode;
            self.last_health_mode = health.mode;
            self.events
                .push_back(GroupCallEvent::TopologyChanged { mode, health });
        }

        // Adapt receiver-side ActiveAudioSelector cap to room health (4 normally, 2 when degraded).
        self.audio_selector
            .set_max_speakers(health.recommended_audio_cap.min(4));

        let viewport_peers: Vec<ViewportPeer> = self
            .members
            .values()
            .map(|m| ViewportPeer {
                peer: m.peer.clone(),
                video_enabled: m.video_enabled,
                screen_sharing: m.screen_sharing,
            })
            .collect();
        let active_audio = if self.members.len() > 8 || health.mode == CallHealthMode::Degraded {
            let selected = self.audio_selector.select(now_ms);
            if selected.is_empty() {
                None
            } else {
                Some(selected)
            }
        } else {
            None
        };
        let degraded = self.layer_guard.degraded_set();
        let subs = compute_viewport_subscriptions_with_audio(
            &viewport_peers,
            self.focused_peer.as_deref(),
            self.config.max_video_decoders,
            &degraded,
            None,
            self.audio_enabled,
            active_audio.as_ref(),
        );

        let eligible = self.topology.eligible_helpers(now_ms);
        let mut next_direct: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut next_helper: BTreeMap<String, Vec<(u32, Vec<u8>)>> = BTreeMap::new();

        for (peer, sub) in subs {
            let tracks = subscription_to_tracks(sub);
            let Some(sender_tag) = self.members.get(&peer).map(|m| m.sender_tag) else {
                continue;
            };
            let route = self.topology.listener_helper_for_sender_with_eligible(
                &eligible,
                &peer,
                sender_tag,
                &self.config.local_peer,
                self.config.route_options,
            );
            if let Some(primary) = route.primary {
                next_helper
                    .entry(primary)
                    .or_default()
                    .push((sender_tag, tracks));
            } else {
                next_direct.insert(peer, tracks);
            }
        }

        let mut out = Vec::new();

        // Diff-checked direct subscription sync.
        let prev_direct_peers: Vec<String> = self.sent_direct_subs.keys().cloned().collect();
        for peer in prev_direct_peers {
            if !next_direct.contains_key(&peer) && self.members.contains_key(&peer) {
                self.sent_direct_subs.remove(&peer);
                if let Ok(payload) = serde_json::to_vec(&ControlEnvelope::Sub { tracks: Vec::new() })
                {
                    out.push(GroupCallOutbox {
                        dst: peer,
                        payload,
                        priority_audio: false,
                    });
                }
            }
        }
        for (peer, tracks) in next_direct {
            if self.sent_direct_subs.get(&peer) != Some(&tracks) {
                self.sent_direct_subs.insert(peer.clone(), tracks.clone());
                if let Ok(payload) = serde_json::to_vec(&ControlEnvelope::Sub { tracks }) {
                    out.push(GroupCallOutbox {
                        dst: peer,
                        payload,
                        priority_audio: false,
                    });
                }
            }
        }

        // Diff-checked helper subscription sync (O(helpers), not O(N)).
        let prev_helpers: Vec<String> = self.sent_helper_subs.keys().cloned().collect();
        for helper in prev_helpers {
            if !next_helper.contains_key(&helper) && self.members.contains_key(&helper) {
                self.sent_helper_subs.remove(&helper);
                if let Ok(payload) =
                    serde_json::to_vec(&ControlEnvelope::FwdSub { entries: Vec::new() })
                {
                    out.push(GroupCallOutbox {
                        dst: helper,
                        payload,
                        priority_audio: false,
                    });
                }
            }
        }
        for (helper, mut entries) in next_helper {
            entries.sort_by_key(|(tag, _)| *tag);
            if self.sent_helper_subs.get(&helper) != Some(&entries) {
                self.sent_helper_subs.insert(helper.clone(), entries.clone());
                let wire_entries = entries
                    .into_iter()
                    .map(|(sender_tag, tracks)| WireForwarderSub { sender_tag, tracks })
                    .collect();
                if let Ok(payload) = serde_json::to_vec(&ControlEnvelope::FwdSub {
                    entries: wire_entries,
                }) {
                    out.push(GroupCallOutbox {
                        dst: helper,
                        payload,
                        priority_audio: false,
                    });
                }
            }
        }

        self.emit_demand_if_changed();
        out
    }

    pub(super) fn emit_demand_if_changed(&mut self) {
        let mut combined: BTreeMap<String, PeerSubscription> = BTreeMap::new();
        for (peer, member) in &self.members {
            combined.insert(peer.clone(), member.direct_sub);
        }
        for (helper, tracks) in &self.helper_demand {
            combined.insert(helper.clone(), tracks_to_subscription(tracks));
        }
        let demand = aggregate_publisher_demand(&combined);
        if demand != self.last_demand {
            self.last_demand = demand.clone();
            self.events.push_back(GroupCallEvent::DemandChanged(demand));
        }
    }

    pub(super) fn direct_targets_for_track(&self, track_id: u8) -> Vec<String> {
        self.members
            .values()
            .filter(|m| match track_id {
                TRACK_AUDIO => m.direct_sub.audio,
                TRACK_VIDEO_LOW => m.direct_sub.video == VideoLayer::Low,
                TRACK_VIDEO_HIGH => m.direct_sub.video == VideoLayer::High,
                TRACK_SCREEN => m.direct_sub.screen,
                _ => false,
            })
            .map(|m| m.peer.clone())
            .collect()
    }

    pub(super) fn zero_helper_capped_targets(&mut self, now_ms: u64) -> Vec<String> {
        let mut targets = Vec::new();
        let mut seen = BTreeSet::new();
        if let Some(focused) = &self.focused_peer {
            if self.members.contains_key(focused) && seen.insert(focused.clone()) {
                targets.push(focused.clone());
            }
        }
        for peer in self.audio_selector.select(now_ms) {
            if targets.len() >= MAX_ZERO_HELPER_DIRECT_TARGETS {
                break;
            }
            if self.members.contains_key(&peer) && seen.insert(peer.clone()) {
                targets.push(peer);
            }
        }
        for peer in self.members.keys() {
            if targets.len() >= MAX_ZERO_HELPER_DIRECT_TARGETS {
                break;
            }
            if seen.insert(peer.clone()) {
                targets.push(peer.clone());
            }
        }
        targets
    }

    pub(super) fn cached_wrapped_key(&mut self, peer: &str) -> Option<(u16, String)> {
        let (epoch, secret) = self.key_ring.local_sender_secret()?;
        if let Some(cached) = self.wrapped_key_cache.get(&(peer.to_string(), epoch)) {
            return Some((epoch, cached.clone()));
        }
        let wrapped = wrap_sender_key(
            &self.config.local_secret,
            peer,
            &self.room_tag,
            epoch,
            &secret,
        )?;
        self.wrapped_key_cache
            .insert((peer.to_string(), epoch), wrapped.clone());
        Some((epoch, wrapped))
    }

    pub(super) fn ensure_direct_sender_key(&mut self, peer: &str) -> Vec<GroupCallOutbox> {
        let epoch = self.key_ring.current_epoch();
        if self.sent_key_epoch.get(peer) == Some(&epoch) {
            return Vec::new();
        }
        let Some((epoch, wrapped_hex)) = self.cached_wrapped_key(peer) else {
            return Vec::new();
        };
        let Ok(payload) = serde_json::to_vec(&ControlEnvelope::SenderKey { epoch, wrapped_hex })
        else {
            return Vec::new();
        };
        self.sent_key_epoch.insert(peer.to_string(), epoch);
        vec![GroupCallOutbox {
            dst: peer.to_string(),
            payload,
            priority_audio: false,
        }]
    }

    pub(super) fn ensure_sender_keys_for_all_members(
        &mut self,
        helpers: &[String],
        now_ms: u64,
    ) -> Vec<GroupCallOutbox> {
        let epoch = self.key_ring.current_epoch();
        let missing: Vec<String> = self
            .members
            .keys()
            .filter(|peer| self.sent_key_epoch.get(*peer) != Some(&epoch))
            .cloned()
            .collect();
        let mut out = Vec::new();
        for peer in missing {
            let Some((epoch, wrapped_hex)) = self.cached_wrapped_key(&peer) else {
                continue;
            };
            let send_direct = !self.direct_peers_authoritative
                || self.direct_peers.contains(&peer)
                || helpers.contains(&peer);
            if send_direct {
                if let Ok(payload) =
                    serde_json::to_vec(&ControlEnvelope::SenderKey { epoch, wrapped_hex })
                {
                    self.sent_key_epoch.insert(peer.clone(), epoch);
                    out.push(GroupCallOutbox {
                        dst: peer,
                        payload,
                        priority_audio: false,
                    });
                }
            } else if let Some(relay_helper) = helpers.first().cloned().or_else(|| self.commit_helper(now_ms)) {
                if let Ok(payload) = serde_json::to_vec(&ControlEnvelope::KeyRelay {
                    sender_peer: self.config.local_peer.clone(),
                    to_peer: peer.clone(),
                    epoch,
                    wrapped_hex,
                }) {
                    self.sent_key_epoch.insert(peer, epoch);
                    out.push(GroupCallOutbox {
                        dst: relay_helper,
                        payload,
                        priority_audio: false,
                    });
                }
            }
        }
        out
    }

    pub(super) fn send_wrapped_key_to_peer(&mut self, peer: &str, now_ms: u64) -> Vec<GroupCallOutbox> {
        self.sent_key_epoch.remove(peer);
        let helpers = self.sender_upload_helpers(now_ms);
        if !self.direct_peers_authoritative || self.direct_peers.contains(peer) || helpers.is_empty()
        {
            self.ensure_direct_sender_key(peer)
        } else {
            self.ensure_sender_keys_for_all_members(&helpers, now_ms)
        }
    }

    pub(super) fn distribute_sender_key_to_active_targets(&mut self, now_ms: u64) -> Vec<GroupCallOutbox> {
        let helpers = self.sender_upload_helpers(now_ms);
        if !helpers.is_empty() {
            self.ensure_sender_keys_for_all_members(&helpers, now_ms)
        } else {
            let peers: Vec<String> = self.members.keys().cloned().collect();
            let mut out = Vec::new();
            for peer in peers.into_iter().take(MAX_ZERO_HELPER_DIRECT_TARGETS) {
                out.extend(self.ensure_direct_sender_key(&peer));
            }
            out
        }
    }
}
