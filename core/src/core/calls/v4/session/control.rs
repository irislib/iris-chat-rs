use super::*;

impl GroupCallSession {
    /// Handles any inbound datagram (IC04 media, IC4B bundle, IC4C binary origin commit, or JSON control).
    pub fn on_datagram(
        &mut self,
        from_peer: &str,
        data: &[u8],
        now_ms: u64,
        now: Instant,
    ) -> Vec<GroupCallOutbox> {
        if !self.members.contains_key(from_peer) || data.is_empty() {
            return Vec::new();
        }
        self.topology.record_peer_activity(from_peer, now_ms);

        // 1. Cross-speaker opaque IC4B bundle.
        if is_v4_bundle(data) {
            let Some(inner_packets) = decode_v4_bundle(data, Some(&self.room_tag)) else {
                return Vec::new();
            };
            let mut out = Vec::new();
            for inner in inner_packets {
                out.extend(self.handle_media_datagram(from_peer, inner, now_ms, now));
            }
            return out;
        }

        // 2. Single IC04 media packet.
        if is_v4_packet(data) {
            return self.handle_media_datagram(from_peer, data, now_ms, now);
        }

        // 3. Compact binary IC4C BIP-340 origin commitment (direct or relayed by disjoint commit helper).
        if is_origin_commit_packet(data) {
            return self.handle_binary_origin_commit(from_peer, data, now_ms);
        }

        // 4. Compact JSON control envelope.
        let Ok(ctrl) = serde_json::from_slice::<ControlEnvelope>(data) else {
            return Vec::new();
        };
        self.handle_control(from_peer, ctrl, now_ms, now)
    }

    pub(super) fn handle_media_datagram(
        &mut self,
        from_peer: &str,
        packet: &[u8],
        now_ms: u64,
        now: Instant,
    ) -> Vec<GroupCallOutbox> {
        let mut out = Vec::new();
        // If acting as a helper with downstream subscribers for this sender, forward blindly (depth-2).
        for decision in self.forwarder.ingest_datagram(from_peer, packet, now, |_| 0) {
            out.push(GroupCallOutbox {
                dst: decision.dst,
                payload: decision.packet,
                priority_audio: decision.priority_audio,
            });
        }

        // Locally reassemble and decrypt if from an admitted sender.
        let Some(frame) = self.receiver.receive(packet, now) else {
            return out;
        };
        let Some(sender_peer) = self.tag_to_peer.get(&frame.header.sender_tag).cloned() else {
            return out;
        };
        if !self.try_decrypt_and_deliver(from_peer, &sender_peer, frame.clone(), now) {
            // Buffer briefly while requesting the missing sender key epoch.
            while self.pending_decrypt.len() >= MAX_PENDING_DECRYPT_FRAMES {
                self.pending_decrypt.pop_front();
            }
            self.pending_decrypt.push_back(PendingDecrypt {
                from_peer: from_peer.to_string(),
                sender_peer: sender_peer.clone(),
                frame: frame.clone(),
                received_at: now,
            });
            if let Ok(payload) = serde_json::to_vec(&ControlEnvelope::KeyReq {
                epoch: frame.header.key_epoch,
                sender_tag: frame.header.sender_tag,
            }) {
                let dst = self
                    .listener_route_for(&sender_peer, now_ms)
                    .primary
                    .unwrap_or(sender_peer);
                out.push(GroupCallOutbox {
                    dst,
                    payload,
                    priority_audio: false,
                });
            }
        }
        out
    }

    pub(super) fn try_decrypt_and_deliver(
        &mut self,
        from_peer: &str,
        sender_peer: &str,
        frame: CallV4Frame,
        now: Instant,
    ) -> bool {
        let Some(plaintext) =
            self.key_ring
                .open_remote_frame(&frame.header, &frame.payload, now)
        else {
            return false;
        };
        if !self.receiver.accept_verified(&frame.header, now) {
            return true;
        }
        self.origin_verifier
            .observe_frame_from(&frame.header, &frame.payload, Some(from_peer));
        self.events.push_back(GroupCallEvent::DecryptedFrame {
            from_peer: from_peer.to_string(),
            sender_peer: sender_peer.to_string(),
            header: frame.header,
            plaintext,
        });
        true
    }

    pub(super) fn handle_binary_origin_commit(
        &mut self,
        from_peer: &str,
        raw: &[u8],
        now_ms: u64,
    ) -> Vec<GroupCallOutbox> {
        let Some(commit) = decode_origin_commit_binary(raw, Some(&self.room_tag)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        // If we are the disjoint commit helper receiving a sender's own commit, fan out blindly.
        if sender_tag_from_peer(from_peer) == Some(commit.sender_tag)
            && self.topology.eligible_helpers(now_ms).contains(&self.config.local_peer)
        {
            for peer in self.members.keys() {
                if peer != from_peer {
                    out.push(GroupCallOutbox {
                        dst: peer.clone(),
                        payload: raw.to_vec(),
                        priority_audio: false,
                    });
                }
            }
        }
        out.extend(self.verify_origin_commit(&commit, now_ms));
        out
    }

    pub(super) fn verify_origin_commit(
        &mut self,
        commit: &OriginCommitMessage,
        now_ms: u64,
    ) -> Vec<GroupCallOutbox> {
        let result = self.origin_verifier.verify_commit(commit);
        if result.ok || result.invalid_signature {
            return Vec::new();
        }
        let sender_peer = self
            .tag_to_peer
            .get(&commit.sender_tag)
            .cloned()
            .unwrap_or_default();
        let mut bad_helpers = Vec::new();
        for peer in &result.forged_peers {
            if peer != &sender_peer {
                self.topology.mark_helper_unhealthy(peer, now_ms);
                bad_helpers.push(peer.clone());
            }
        }
        self.events.push_back(GroupCallEvent::ForgeryDetected {
            sender_peer,
            forged_peers: result.forged_peers,
        });
        for bad in bad_helpers {
            self.events.push_back(GroupCallEvent::HelperFailedOver {
                unhealthy_peer: bad,
                reason: "origin_commit_forgery",
            });
        }
        self.reconcile(now_ms)
    }

    pub(super) fn handle_control(
        &mut self,
        from_peer: &str,
        ctrl: ControlEnvelope,
        now_ms: u64,
        now: Instant,
    ) -> Vec<GroupCallOutbox> {
        match ctrl {
            ControlEnvelope::Cap {
                direct,
                rtt_ms,
                uplink_kbps,
                mobile,
                background,
                max_fanout,
                overloaded,
                bundle,
                reply,
            } => {
                // Never allow stale remoteCap.direct to override a confirmed local link drop!
                let effective_direct = if self.direct_peers_authoritative {
                    direct && self.direct_peers.contains(from_peer)
                } else {
                    direct
                };
                let next_cap = PeerCapability {
                    peer: from_peer.to_string(),
                    direct: effective_direct,
                    rtt_ms: quantize_rtt_ms(rtt_ms),
                    uplink_kbps: quantize_uplink_kbps(uplink_kbps, mobile),
                    mobile,
                    background,
                    max_fanout: if mobile || background {
                        0
                    } else {
                        max_fanout.min(63)
                    },
                    overloaded,
                };
                let cap_changed = self.topology.capability(from_peer) != Some(&next_cap);
                if cap_changed {
                    self.topology.update_capability(next_cap);
                }
                if let Some(member) = self.members.get_mut(from_peer) {
                    member.bundle_capable = bundle;
                }
                self.forwarder
                    .set_subscriber_bundle_support(from_peer, bundle);
                let mut out = Vec::new();
                if !reply {
                    if let Some(pkt) = self.build_cap_packet(true) {
                        out.push(GroupCallOutbox {
                            dst: from_peer.to_string(),
                            payload: pkt,
                            priority_audio: false,
                        });
                    }
                }
                if cap_changed {
                    out.extend(self.reconcile(now_ms));
                }
                out
            }
            ControlEnvelope::Sub { tracks } => {
                if let Some(member) = self.members.get_mut(from_peer) {
                    member.direct_sub = tracks_to_subscription(&tracks);
                }
                self.emit_demand_if_changed();
                Vec::new()
            }
            ControlEnvelope::FwdSub { entries } => {
                let converted: Vec<ForwarderSubscriptionEntry> = entries
                    .into_iter()
                    .map(|e| ForwarderSubscriptionEntry {
                        sender_tag: e.sender_tag,
                        tracks: e.tracks,
                    })
                    .collect();
                let changes = self.forwarder.set_subscriptions(from_peer, &converted);
                let mut out = Vec::new();
                for (sender_tag, tracks) in changes {
                    if let Some(sender_peer) = self.tag_to_peer.get(&sender_tag) {
                        if let Ok(payload) = serde_json::to_vec(&ControlEnvelope::FwdDemand { tracks })
                        {
                            out.push(GroupCallOutbox {
                                dst: sender_peer.clone(),
                                payload,
                                priority_audio: false,
                            });
                        }
                    }
                }
                out
            }
            ControlEnvelope::FwdDemand { tracks } => {
                if tracks.is_empty() {
                    self.helper_demand.remove(from_peer);
                } else {
                    self.helper_demand.insert(from_peer.to_string(), tracks);
                }
                self.emit_demand_if_changed();
                Vec::new()
            }
            ControlEnvelope::SenderKey { epoch, wrapped_hex } => {
                self.install_wrapped_sender_key(from_peer, epoch, &wrapped_hex, now);
                Vec::new()
            }
            ControlEnvelope::KeyRelay {
                sender_peer,
                to_peer,
                epoch,
                wrapped_hex,
            } => {
                if to_peer == self.config.local_peer {
                    if self.members.contains_key(&sender_peer) {
                        self.install_wrapped_sender_key(&sender_peer, epoch, &wrapped_hex, now);
                    }
                    Vec::new()
                } else if sender_peer == from_peer && self.members.contains_key(&to_peer) {
                    // Blindly relay pairwise ECDH-wrapped key (helper cannot unwrap it).
                    serde_json::to_vec(&ControlEnvelope::KeyRelay {
                        sender_peer,
                        to_peer: to_peer.clone(),
                        epoch,
                        wrapped_hex,
                    })
                    .ok()
                    .map(|payload| {
                        vec![GroupCallOutbox {
                            dst: to_peer,
                            payload,
                            priority_audio: false,
                        }]
                    })
                    .unwrap_or_default()
                } else {
                    Vec::new()
                }
            }
            ControlEnvelope::KeyReq { sender_tag, .. } => {
                if sender_tag == self.local_sender_tag {
                    self.send_wrapped_key_to_peer(from_peer, now_ms)
                } else if let Some(sender_peer) = self.tag_to_peer.get(&sender_tag) {
                    // Forward key request upstream if acting as helper.
                    serde_json::to_vec(&ControlEnvelope::KeyReq {
                        epoch: 0,
                        sender_tag,
                    })
                    .ok()
                    .map(|payload| {
                        vec![GroupCallOutbox {
                            dst: sender_peer.clone(),
                            payload,
                            priority_audio: false,
                        }]
                    })
                    .unwrap_or_default()
                } else {
                    Vec::new()
                }
            }
            ControlEnvelope::Nack {
                sender_tag,
                track_id,
                seq,
                missing,
            } => {
                let nack = CallV4Nack {
                    sender_tag,
                    track_id,
                    seq,
                    missing,
                };
                self.forwarder
                    .resolve_nack(from_peer, &nack, now)
                    .into_iter()
                    .map(|packet| GroupCallOutbox {
                        dst: from_peer.to_string(),
                        payload: packet,
                        priority_audio: false,
                    })
                    .collect()
            }
            ControlEnvelope::Keyframe {
                sender_tag,
                track_id,
            } => {
                if sender_tag == self.local_sender_tag {
                    self.events
                        .push_back(GroupCallEvent::KeyframeRequested { track_id });
                    return Vec::new();
                }
                if self.forwarder.should_forward_keyframe(sender_tag, track_id, now) {
                    if let Some(sender_peer) = self.tag_to_peer.get(&sender_tag) {
                        if let Ok(payload) = serde_json::to_vec(&ControlEnvelope::Keyframe {
                            sender_tag,
                            track_id,
                        }) {
                            return vec![GroupCallOutbox {
                                dst: sender_peer.clone(),
                                payload,
                                priority_audio: false,
                            }];
                        }
                    }
                }
                Vec::new()
            }
            ControlEnvelope::HelperPing { seq } => serde_json::to_vec(&ControlEnvelope::HelperPong {
                seq,
            })
            .ok()
            .map(|payload| {
                vec![GroupCallOutbox {
                    dst: from_peer.to_string(),
                    payload,
                    priority_audio: false,
                }]
            })
            .unwrap_or_default(),
            ControlEnvelope::HelperPong { .. } => {
                self.pending_ping_since_ms.remove(from_peer);
                Vec::new()
            }
            ControlEnvelope::OriginCommit { commit } => self.verify_origin_commit(&commit, now_ms),
            ControlEnvelope::Leave => self.remove_member(from_peer, now_ms),
        }
    }

    pub(super) fn install_wrapped_sender_key(
        &mut self,
        sender_peer: &str,
        epoch: u16,
        wrapped_hex: &str,
        now: Instant,
    ) {
        let Some(sender_tag) = sender_tag_from_peer(sender_peer) else {
            return;
        };
        let Some(secret) = unwrap_sender_key(
            &self.config.local_secret,
            sender_peer,
            &self.room_tag,
            epoch,
            wrapped_hex,
        ) else {
            return;
        };
        self.key_ring
            .install_remote_key(sender_tag, epoch, &secret, now);

        // Drain any buffered frames waiting for this sender key.
        let mut remaining = VecDeque::new();
        while let Some(item) = self.pending_decrypt.pop_front() {
            if item.sender_peer == sender_peer && item.frame.header.key_epoch == epoch {
                let _ = self.try_decrypt_and_deliver(
                    &item.from_peer,
                    &item.sender_peer,
                    item.frame,
                    now,
                );
            } else {
                remaining.push_back(item);
            }
        }
        self.pending_decrypt = remaining;
    }

    pub(super) fn build_cap_packet(&self, reply: bool) -> Option<Vec<u8>> {
        let cap = self.topology.capability(&self.config.local_peer)?;
        serde_json::to_vec(&ControlEnvelope::Cap {
            direct: cap.direct,
            rtt_ms: cap.rtt_ms,
            uplink_kbps: cap.uplink_kbps,
            mobile: cap.mobile,
            background: cap.background,
            max_fanout: cap.max_fanout,
            overloaded: cap.overloaded,
            bundle: true,
            reply,
        })
        .ok()
    }

    pub(super) fn broadcast_cap(&self, reply: bool) -> Vec<GroupCallOutbox> {
        let Some(payload) = self.build_cap_packet(reply) else {
            return Vec::new();
        };
        self.members
            .keys()
            .map(|peer| GroupCallOutbox {
                dst: peer.clone(),
                payload: payload.clone(),
                priority_audio: false,
            })
            .collect()
    }

}
