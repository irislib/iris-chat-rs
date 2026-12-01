use super::*;

impl AppCore {
    pub(super) fn direct_message_display_sender_owner(
        &self,
        sender_owner: PublicKey,
        sender_device: Option<PublicKey>,
        conversation_owner: Option<PublicKey>,
    ) -> PublicKey {
        let Some(logged_in) = self.logged_in.as_ref() else {
            return sender_owner;
        };
        if sender_device.is_some_and(|device| self.is_known_local_owner_device_pubkey(device))
            || (sender_device.is_none() && self.is_known_local_owner_device_pubkey(sender_owner))
        {
            return logged_in.owner_pubkey;
        }
        if let Some(device) = sender_device {
            let sender_owner_hex = sender_owner.to_hex();
            let device_hex = device.to_hex();
            if self.app_keys.get(&sender_owner_hex).is_some_and(|known| {
                known
                    .devices
                    .iter()
                    .any(|entry| entry.identity_pubkey_hex == device_hex)
            }) {
                return sender_owner;
            }
            if let Some(owner) = self.direct_owner_for_known_device_pubkey(device) {
                return owner;
            }
        } else if !self.app_keys.contains_key(&sender_owner.to_hex()) {
            if let Some(owner) = self.direct_owner_for_known_device_pubkey(sender_owner) {
                return owner;
            }
        }
        if let Some(conversation_owner) = conversation_owner {
            if conversation_owner != logged_in.owner_pubkey
                && (sender_owner == logged_in.owner_pubkey
                    || self.is_known_local_owner_device_pubkey(sender_owner)
                    || sender_device
                        .is_some_and(|device| self.is_known_local_owner_device_pubkey(device)))
            {
                return logged_in.owner_pubkey;
            }
        }
        sender_owner
    }

    pub(in crate::core) fn runtime_rumor_pubkey_matches_authenticated_sender(
        &self,
        sender_owner: PublicKey,
        sender_device: Option<PublicKey>,
        rumor_pubkey: PublicKey,
    ) -> bool {
        if rumor_pubkey == sender_owner {
            return true;
        }
        if sender_device.is_some_and(|device| rumor_pubkey == device) {
            return true;
        }
        let rumor_hex = rumor_pubkey.to_hex();
        if self
            .app_keys
            .get(&sender_owner.to_hex())
            .is_some_and(|known| {
                known
                    .devices
                    .iter()
                    .any(|device| device.identity_pubkey_hex == rumor_hex)
            })
        {
            return true;
        }
        self.direct_owner_for_known_device_pubkey(rumor_pubkey)
            .is_some_and(|owner| owner == sender_owner)
    }

    pub(in crate::core) fn should_accept_direct_runtime_message(
        &mut self,
        sender_owner: PublicKey,
        _chat_id: Option<&str>,
    ) -> bool {
        let Some(local_owner) = self
            .logged_in
            .as_ref()
            .map(|logged_in| logged_in.owner_pubkey)
        else {
            return false;
        };
        let sender_hex = sender_owner.to_hex();
        // Blocked peers are dropped regardless of any other setting,
        // including self-sync rumors from a linked device that
        // happens to share a session with the blocked peer. This is
        // the local-ingest guard; the same blocklist also keeps the
        // peer out of the nostr + push subscriptions in the first
        // place, but events can still arrive via mirrored relays.
        if sender_owner != local_owner && self.is_owner_blocked(&sender_hex) {
            self.push_debug_log(
                "runtime_rumor.blocked_sender.skip",
                format!("sender_owner={sender_hex}"),
            );
            return false;
        }
        self.direct_request_access(&sender_hex) != message_requests::RequestAccess::Denied
    }

    pub(super) fn direct_owner_for_known_device_pubkey(
        &self,
        device_pubkey: PublicKey,
    ) -> Option<PublicKey> {
        if let Some(hint) = self
            .protocol_engine
            .as_ref()
            .and_then(|protocol_engine| protocol_engine.owner_hint_for_device(device_pubkey))
            .filter(|hint| hint.verified)
        {
            return Some(hint.owner);
        }
        if self.is_known_local_owner_device_pubkey(device_pubkey) {
            return self
                .logged_in
                .as_ref()
                .map(|logged_in| logged_in.owner_pubkey);
        }
        let device_hex = device_pubkey.to_hex();
        let mut matched_owner: Option<PublicKey> = None;
        for known in self.app_keys.values() {
            if known
                .devices
                .iter()
                .any(|device| device.identity_pubkey_hex == device_hex)
            {
                let owner = PublicKey::parse(&known.owner_pubkey_hex).ok()?;
                if matched_owner.is_some_and(|existing| existing != owner) {
                    return None;
                }
                matched_owner = Some(owner);
            }
        }
        matched_owner
    }

    pub(super) fn is_known_local_owner_device_pubkey(&self, device_pubkey: PublicKey) -> bool {
        let Some(logged_in) = self.logged_in.as_ref() else {
            return false;
        };
        if device_pubkey == logged_in.device_keys.public_key() {
            return true;
        }
        let owner_hex = logged_in.owner_pubkey.to_hex();
        if self.app_keys.get(&owner_hex).is_some_and(|app_keys| {
            app_keys
                .devices
                .iter()
                .any(|device| device.identity_pubkey_hex == device_pubkey.to_hex())
        }) {
            return true;
        }
        self.protocol_engine
            .as_ref()
            .is_some_and(|protocol_engine| {
                protocol_engine.is_known_local_owner_device(device_pubkey)
            })
    }
}
