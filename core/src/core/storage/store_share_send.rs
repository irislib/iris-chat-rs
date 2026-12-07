use super::*;

const META_EXTERNAL_WRITE_VERSION: &str = "external_write_version";

impl AppStore {
    pub(crate) fn external_write_version(&self) -> anyhow::Result<u64> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("storage connection mutex poisoned"))?;
        read_external_write_version(&conn)
    }

    pub(crate) fn save_share_thread_message(
        &mut self,
        thread: &ThreadRecord,
        message: &ChatMessageSnapshot,
        active_chat_id: Option<&str>,
        seen_event_ids: &[String],
    ) -> anyhow::Result<u64> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("storage connection mutex poisoned"))?;
        let tx = conn.transaction()?;
        upsert_thread_header(&tx, &thread.chat_id, thread)?;
        upsert_message_row(&tx, &thread.chat_id, message)?;
        if let Some(active) = active_chat_id {
            tx.execute(
                "INSERT INTO app_meta(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![META_ACTIVE_CHAT_ID, active],
            )?;
        }
        if !seen_event_ids.is_empty() {
            let mut next_seq: i64 = tx
                .query_row(
                    "SELECT COALESCE(MAX(sequence), 0) FROM seen_events",
                    [],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO seen_events(event_id, sequence) VALUES (?1, ?2)",
            )?;
            for event_id in seen_event_ids {
                next_seq = next_seq.saturating_add(1);
                stmt.execute(params![event_id, next_seq])?;
            }
        }
        let version = bump_external_write_version_tx(&tx)?;
        tx.commit()?;
        let entry = self
            .cache
            .threads
            .entry(thread.chat_id.clone())
            .or_default();
        entry.header_hash = Some(hash_thread_header(thread));
        entry
            .messages
            .insert(message.id.clone(), hash_message(message));
        Ok(version)
    }

    pub(crate) fn update_share_message_delivery(
        &mut self,
        chat_id: &str,
        message_id: &str,
        delivery: DeliveryState,
        accepted_relay_urls: &[String],
        pending_relay_event_ids: &[String],
        last_transport_error: Option<&str>,
    ) -> anyhow::Result<bool> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("storage connection mutex poisoned"))?;
        let tx = conn.transaction()?;
        let existing_trace_json: Option<String> = tx
            .query_row(
                "SELECT delivery_trace_json FROM messages WHERE chat_id = ?1 AND id = ?2",
                params![chat_id, message_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(existing_trace_json) = existing_trace_json else {
            return Ok(false);
        };
        let mut trace: MessageDeliveryTraceSnapshot =
            serde_json::from_str(&existing_trace_json).unwrap_or_default();
        for relay_url in accepted_relay_urls {
            let channel = format!("message server: {relay_url}");
            if !trace.transport_channels.contains(&channel) {
                trace.transport_channels.push(channel);
            }
        }
        trace.pending_relay_event_ids = pending_relay_event_ids.to_vec();
        trace.last_transport_error = last_transport_error.map(ToString::to_string);
        let updated_trace_json = serde_json::to_string(&trace)?;
        tx.execute(
            "UPDATE messages SET delivery = ?3, delivery_trace_json = ?4 WHERE chat_id = ?1 AND id = ?2",
            params![
                chat_id,
                message_id,
                serialize_delivery(&delivery),
                updated_trace_json
            ],
        )?;
        bump_external_write_version_tx(&tx)?;
        tx.commit()?;
        self.cache.threads.remove(chat_id);
        Ok(true)
    }
}

fn read_external_write_version(conn: &rusqlite::Connection) -> anyhow::Result<u64> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM app_meta WHERE key = ?1",
            [META_EXTERNAL_WRITE_VERSION],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0))
}

fn bump_external_write_version_tx(tx: &Transaction<'_>) -> anyhow::Result<u64> {
    let current = read_external_write_version(tx)?;
    let next = current.saturating_add(1);
    tx.execute(
        "INSERT INTO app_meta(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![META_EXTERNAL_WRITE_VERSION, next.to_string()],
    )?;
    Ok(next)
}
