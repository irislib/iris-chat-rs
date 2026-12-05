use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

use super::{print_stream_envelope, read_account_bundle};

pub(crate) struct MessageRowWatcher {
    conn: Option<Connection>,
    last_rowid: i64,
    last_checked_rev: u64,
    chat: Option<String>,
    owner: String,
    seen: HashSet<String>,
}

impl MessageRowWatcher {
    pub(crate) fn open(
        data_dir: &Path,
        chat: Option<String>,
        owner: String,
        initial_rev: u64,
    ) -> Result<Self> {
        let conn = open_readonly_db_validated(data_dir, &owner)?;
        let (seen, last_rowid) = load_initial_keys_and_rowid(&conn, chat.as_deref())?;
        Ok(Self {
            conn: Some(conn),
            last_rowid,
            last_checked_rev: initial_rev,
            chat,
            owner,
            seen,
        })
    }

    /// Reads only newly inserted message rows when `current_rev` advances.
    /// Zero disk I/O and zero SQLite queries while `current_rev` is unchanged.
    pub(crate) fn poll(&mut self, data_dir: &Path, current_rev: u64) -> Result<Vec<Value>> {
        if current_rev == self.last_checked_rev {
            return Ok(Vec::new());
        }
        self.last_checked_rev = current_rev;
        if self.conn.is_none() {
            self.conn = Some(open_readonly_db_validated(data_dir, &self.owner)?);
        }
        let conn = self.conn.as_ref().expect("watcher connection");
        match query_messages_after_rowid(conn, self.chat.as_deref(), self.last_rowid) {
            Ok((rows, max_rowid)) => {
                self.last_rowid = self.last_rowid.max(max_rowid);
                let mut unseen = Vec::new();
                for message in rows {
                    let key = format!(
                        "{}\0{}",
                        message["chat_id"].as_str().unwrap_or_default(),
                        message["id"].as_str().unwrap_or_default()
                    );
                    if self.seen.insert(key) {
                        unseen.push(message);
                    }
                }
                Ok(unseen)
            }
            Err(_) => {
                // Database may have been reset or replaced; reopen once.
                self.conn = None;
                let conn = open_readonly_db_validated(data_dir, &self.owner)?;
                let (rows, max_rowid) = query_messages_after_rowid(&conn, self.chat.as_deref(), 0)?;
                self.last_rowid = max_rowid;
                self.conn = Some(conn);
                let mut unseen = Vec::new();
                for message in rows {
                    let key = format!(
                        "{}\0{}",
                        message["chat_id"].as_str().unwrap_or_default(),
                        message["id"].as_str().unwrap_or_default()
                    );
                    if self.seen.insert(key) {
                        unseen.push(message);
                    }
                }
                Ok(unseen)
            }
        }
    }
}

fn open_readonly_db_validated(data_dir: &Path, owner: &str) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        data_dir.join("core.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .context("Open Iris chat database")?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(250));
    iris_chat_core::validate_account_storage(&conn, owner)?;
    Ok(conn)
}

fn load_initial_keys_and_rowid(
    conn: &Connection,
    chat: Option<&str>,
) -> Result<(HashSet<String>, i64)> {
    let mut seen = HashSet::new();
    let mut max_rowid = 0_i64;
    match chat {
        Some(chat_id) => {
            let mut stmt =
                conn.prepare("SELECT rowid, chat_id, id FROM messages WHERE chat_id = ?1")?;
            let rows = stmt.query_map([chat_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    format!("{}\0{}", row.get::<_, String>(1)?, row.get::<_, String>(2)?),
                ))
            })?;
            for row in rows {
                let (rowid, key) = row?;
                max_rowid = max_rowid.max(rowid);
                seen.insert(key);
            }
        }
        None => {
            let mut stmt = conn.prepare("SELECT rowid, chat_id, id FROM messages")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    format!("{}\0{}", row.get::<_, String>(1)?, row.get::<_, String>(2)?),
                ))
            })?;
            for row in rows {
                let (rowid, key) = row?;
                max_rowid = max_rowid.max(rowid);
                seen.insert(key);
            }
        }
    }
    Ok((seen, max_rowid))
}

fn query_messages_after_rowid(
    conn: &Connection,
    chat: Option<&str>,
    after_rowid: i64,
) -> Result<(Vec<Value>, i64)> {
    let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<(i64, Value)> {
        Ok((
            row.get::<_, i64>(0)?,
            json!({
                "chat_id": row.get::<_, String>(1)?,
                "id": row.get::<_, String>(2)?,
                "body": row.get::<_, String>(3)?,
                "is_outgoing": row.get::<_, i64>(4)? != 0,
                "created_at_secs": row.get::<_, i64>(5)?,
                "delivery": row.get::<_, String>(6)?,
            }),
        ))
    };
    let mut messages = Vec::new();
    let mut max_rowid = after_rowid;
    match chat {
        Some(chat_id) => {
            let mut stmt = conn.prepare(
                "SELECT rowid, chat_id, id, body, is_outgoing, created_at_secs, delivery
                 FROM messages
                 WHERE chat_id = ?1 AND rowid > ?2
                 ORDER BY created_at_secs ASC, id ASC",
            )?;
            let rows = stmt.query_map((chat_id, after_rowid), map_row)?;
            for row in rows {
                let (rowid, value) = row?;
                max_rowid = max_rowid.max(rowid);
                messages.push(value);
            }
        }
        None => {
            let mut stmt = conn.prepare(
                "SELECT rowid, chat_id, id, body, is_outgoing, created_at_secs, delivery
                 FROM messages
                 WHERE rowid > ?1
                 ORDER BY created_at_secs ASC, id ASC",
            )?;
            let rows = stmt.query_map([after_rowid], map_row)?;
            for row in rows {
                let (rowid, value) = row?;
                max_rowid = max_rowid.max(rowid);
                messages.push(value);
            }
        }
    }
    Ok((messages, max_rowid))
}

pub(crate) fn latest_message_keys(
    data_dir: &Path,
    chat: Option<&str>,
    owner: &str,
) -> Result<HashSet<String>> {
    let conn = open_existing_db(data_dir)?;
    iris_chat_core::validate_account_storage(&conn, owner)?;
    let mut seen = HashSet::new();
    match chat {
        Some(chat_id) => {
            let mut stmt = conn.prepare("SELECT chat_id, id FROM messages WHERE chat_id = ?1")?;
            let rows = stmt.query_map([chat_id], |row| {
                Ok(format!(
                    "{}\0{}",
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?
                ))
            })?;
            for row in rows {
                seen.insert(row?);
            }
        }
        None => {
            let mut stmt = conn.prepare("SELECT chat_id, id FROM messages")?;
            let rows = stmt.query_map([], |row| {
                Ok(format!(
                    "{}\0{}",
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?
                ))
            })?;
            for row in rows {
                seen.insert(row?);
            }
        }
    }
    Ok(seen)
}

pub(crate) fn new_message_rows(
    data_dir: &Path,
    chat: Option<&str>,
    seen: &HashSet<String>,
    owner: &str,
) -> Result<Vec<Value>> {
    let conn = open_existing_db(data_dir)?;
    iris_chat_core::validate_account_storage(&conn, owner)?;
    let sql = match chat {
        Some(_) => {
            "SELECT chat_id, id, body, is_outgoing, created_at_secs, delivery
             FROM messages
             WHERE chat_id = ?1
             ORDER BY created_at_secs ASC, id ASC"
        }
        None => {
            "SELECT chat_id, id, body, is_outgoing, created_at_secs, delivery
             FROM messages
             ORDER BY created_at_secs ASC, id ASC"
        }
    };
    let mut stmt = conn.prepare(sql)?;
    let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Value> {
        Ok(json!({
            "chat_id": row.get::<_, String>(0)?,
            "id": row.get::<_, String>(1)?,
            "body": row.get::<_, String>(2)?,
            "is_outgoing": row.get::<_, i64>(3)? != 0,
            "created_at_secs": row.get::<_, i64>(4)?,
            "delivery": row.get::<_, String>(5)?,
        }))
    };
    let mut messages = Vec::new();
    match chat {
        Some(chat_id) => {
            let rows = stmt.query_map([chat_id], map_row)?;
            for row in rows {
                push_unseen_message(row?, seen, &mut messages);
            }
        }
        None => {
            let rows = stmt.query_map([], map_row)?;
            for row in rows {
                push_unseen_message(row?, seen, &mut messages);
            }
        }
    }
    Ok(messages)
}

pub(crate) fn stream_new_messages(
    data_dir: &Path,
    chat: Option<&str>,
    seen: &mut HashSet<String>,
    owner: &str,
) -> Result<()> {
    let messages = new_message_rows(data_dir, chat, seen, owner)?;
    for message in messages {
        if let (Some(chat_id), Some(id)) = (
            message.get("chat_id").and_then(Value::as_str),
            message.get("id").and_then(Value::as_str),
        ) {
            seen.insert(format!("{chat_id}\0{id}"));
        }
        print_stream_envelope("message", message)?;
    }
    Ok(())
}

pub(crate) fn latest_outgoing_message_row(
    data_dir: &Path,
    chat_id: &str,
    body: &str,
) -> Result<Option<Value>> {
    let conn = open_existing_db(data_dir)?;
    conn.query_row(
        "SELECT chat_id, id, body, is_outgoing, created_at_secs, expires_at_secs, delivery, source_event_id
         FROM messages
         WHERE chat_id = ?1 AND body = ?2 AND is_outgoing = 1
         ORDER BY created_at_secs DESC, id DESC
         LIMIT 1",
        (chat_id, body),
        |row| {
            Ok(json!({
                "id": row.get::<_, String>(1)?,
                "chat_id": row.get::<_, String>(0)?,
                "author": Value::Null,
                "body": row.get::<_, String>(2)?,
                "is_outgoing": row.get::<_, i64>(3)? != 0,
                "created_at_secs": row.get::<_, i64>(4)?,
                "expires_at_secs": row.get::<_, Option<i64>>(5)?,
                "delivery": row.get::<_, String>(6)?,
                "source_event_id": row.get::<_, Option<String>>(7)?,
                "recipient_deliveries": [],
                "delivery_trace": {
                    "outer_event_ids": [],
                    "pending_relay_event_ids": [],
                    "queued_protocol_targets": [],
                    "target_device_ids": [],
                    "transport_channels": [],
                    "last_transport_error": Value::Null,
                },
                "attachments": [],
                "reactions": [],
            }))
        },
    )
    .optional()
    .map_err(Into::into)
}

fn push_unseen_message(message: Value, seen: &HashSet<String>, messages: &mut Vec<Value>) {
    let key = format!(
        "{}\0{}",
        message["chat_id"].as_str().unwrap_or_default(),
        message["id"].as_str().unwrap_or_default()
    );
    if !seen.contains(&key) {
        messages.push(message);
    }
}

pub(crate) fn open_existing_db(data_dir: &Path) -> Result<Connection> {
    let bundle = read_account_bundle(data_dir)?
        .ok_or_else(|| anyhow::anyhow!("Create or restore a profile first."))?;
    if let Some(secret) = &bundle.owner_nsec {
        anyhow::ensure!(
            nostr::Keys::parse(secret)?.public_key().to_hex() == bundle.owner_pubkey_hex,
            "Saved secret key does not match this account."
        );
    }
    let conn = Connection::open_with_flags(
        data_dir.join("core.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .context("Open Iris chat database")?;
    // Keep the ownership check and message queries in the same read snapshot.
    conn.execute_batch("BEGIN DEFERRED TRANSACTION")?;
    iris_chat_core::validate_account_storage(&conn, &bundle.owner_pubkey_hex)?;
    Ok(conn)
}
