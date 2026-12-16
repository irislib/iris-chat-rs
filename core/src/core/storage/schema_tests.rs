use super::*;
use nostr::Keys;
use nostr_double_ratchet::DeviceEntry;

#[test]
fn migrates_group_notice_badges_behind_own_replies() {
    let mut conn = Connection::open_in_memory().unwrap();
    ensure_schema(&mut conn).unwrap();
    conn.execute_batch(
        "PRAGMA user_version = 49;
         INSERT INTO threads(chat_id, unread_count) VALUES
            ('group:only', 1), ('group:mixed', 1), ('group:manual', 1), ('group:later', 1);
         INSERT INTO messages(chat_id, id, kind, author, body, is_outgoing, created_at_secs, delivery)
         VALUES
            ('group:only', 'notice', 'system', 'Iris', '', 0, 1, 'received'),
            ('group:only', 'reply', 'user', 'me', '', 1, 3, 'received'),
            ('group:mixed', 'notice', 'system', 'Iris', '', 0, 1, 'received'),
            ('group:mixed', 'peer', 'user', 'peer', '', 0, 2, 'received'),
            ('group:mixed', 'reply', 'user', 'me', '', 1, 3, 'sent'),
            ('group:manual', 'reply', 'user', 'me', '', 1, 3, 'seen'),
            ('group:later', 'reply', 'user', 'me', '', 1, 3, 'sent'),
            ('group:later', 'notice', 'system', 'Iris', '', 0, 4, 'received');"
    ).unwrap();
    ensure_schema(&mut conn).unwrap();
    let mut query = conn
        .prepare("SELECT chat_id, unread_count FROM threads ORDER BY chat_id")
        .unwrap();
    let badges = query
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        badges,
        vec![
            ("group:later".into(), 1),
            ("group:manual".into(), 1),
            ("group:mixed".into(), 1),
            ("group:only".into(), 0),
        ]
    );
    let seen_notices: i64 = conn
        .query_row(
            "SELECT count(*) FROM messages WHERE kind = 'system' AND delivery = 'seen'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(seen_notices, 2);
}

#[test]
fn migrates_v46_discovery_cache_and_preserves_signed_heads_after_close_reopen() {
    use crate::core::storage::AppStore;
    use std::sync::{Arc, Mutex};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("core.sqlite3");
    let keys = Keys::generate();
    let owner = keys.public_key().to_hex();
    let follow = nostr::EventBuilder::new(nostr::Kind::ContactList, "")
        .custom_created_at(nostr::Timestamp::from(10))
        .sign_with_keys(&keys)
        .unwrap();
    let mute = nostr::EventBuilder::new(nostr::Kind::MuteList, "")
        .custom_created_at(nostr::Timestamp::from(11))
        .sign_with_keys(&keys)
        .unwrap();
    let follow_json = serde_json::to_string(&follow).unwrap();
    let mute_json = serde_json::to_string(&mute).unwrap();
    let graph = nostr_social_graph::SocialGraph::new(&owner)
        .to_binary()
        .unwrap();
    {
        let mut conn = Connection::open(&path).unwrap();
        ensure_schema(&mut conn).unwrap();
        conn.execute_batch("ALTER TABLE user_discovery_state DROP COLUMN social_opinion_events_json; PRAGMA user_version = 46;").unwrap();
        conn.execute("INSERT INTO user_discovery_state(id, owner_pubkey_hex, follow_event_id, follow_created_at_secs, social_rank_ready, social_graph, follow_event_json)
            VALUES (1, ?1, ?2, 10, 1, ?3, ?4)", params![owner, follow.id.to_hex(), graph, follow_json]).unwrap();
        conn.execute("INSERT INTO user_discovery_users(owner_pubkey_hex, follow_position, petname) VALUES (?1, 3, 'Friend')", [&owner]).unwrap();
        conn.execute("INSERT INTO user_discovery_social(account_owner_pubkey_hex, target_owner_pubkey_hex, friend_support) VALUES (?1, ?1, 2)", [&owner]).unwrap();
    }
    {
        let mut conn = Connection::open(&path).unwrap();
        ensure_schema(&mut conn).unwrap();
        assert_eq!(user_version(&conn), SCHEMA_VERSION);
        let mut store = AppStore::new(Arc::new(Mutex::new(conn)));
        let mut cache = store.load_user_discovery().unwrap();
        assert!(cache.social_opinion_events.is_empty());
        assert_eq!(cache.owner_pubkey_hex.as_deref(), Some(owner.as_str()));
        assert_eq!(cache.follow_event_id, Some(follow.id.to_hex()));
        assert_eq!(
            cache.follow_event_json.as_deref(),
            Some(follow_json.as_str())
        );
        assert_eq!(cache.social_graph.as_deref(), Some(graph.as_slice()));
        assert_eq!(cache.users[&owner].follow_position, 3);
        assert_eq!(cache.social_friend_support[&owner], 2);
        assert!(cache.social_rank_ready);
        cache.social_opinion_events = vec![follow_json.clone(), mute_json.clone()];
        store.replace_user_discovery(&cache).unwrap();
    }
    {
        let mut conn = Connection::open(&path).unwrap();
        ensure_schema(&mut conn).unwrap();
        assert_eq!(user_version(&conn), SCHEMA_VERSION);
        let cache = AppStore::new(Arc::new(Mutex::new(conn)))
            .load_user_discovery()
            .unwrap();
        assert_eq!(
            cache.social_opinion_events,
            vec![follow_json.clone(), mute_json]
        );
        assert_eq!(cache.follow_event_json, Some(follow_json));
        assert_eq!(cache.social_graph, Some(graph));
        assert_eq!(cache.users[&owner].petname.as_deref(), Some("Friend"));
        assert_eq!(cache.social_friend_support[&owner], 2);
    }
}

#[test]
fn migrates_v39_notices_without_guessing_a_profile_from_the_name() {
    let mut conn = Connection::open_in_memory().unwrap();
    ensure_schema(&mut conn).unwrap();
    conn.execute_batch("ALTER TABLE messages DROP COLUMN system_notice_owner_pubkey_hex;
        INSERT INTO threads(chat_id) VALUES ('group:test');
        INSERT INTO messages(chat_id, id, kind, author, body, is_outgoing, created_at_secs, delivery)
        VALUES ('group:test', 'notice', 'system', 'Iris', 'Alice was added to the group', 0, 10, 'received');
        PRAGMA user_version = 39;").unwrap();
    ensure_schema(&mut conn).unwrap();
    let saved: (String, Option<String>) = conn
        .query_row(
            "SELECT body, system_notice_owner_pubkey_hex FROM messages WHERE id = 'notice'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(saved, ("Alice was added to the group".into(), None));
    assert_eq!(user_version(&conn), SCHEMA_VERSION);
}

#[test]
fn migrates_v35_messages_without_changing_existing_ids_or_content() {
    let mut conn = Connection::open_in_memory().unwrap();
    ensure_schema(&mut conn).unwrap();
    conn.execute_batch(
        "ALTER TABLE messages DROP COLUMN outgoing_event_json;
         INSERT INTO threads(chat_id) VALUES ('chat');
         INSERT INTO messages(chat_id, id, kind, author, body, is_outgoing, created_at_secs, delivery)
             VALUES ('chat', '1', 'user', 'me', 'queued before upgrade', 1, 10, 'queued');
         PRAGMA user_version = 35;",
    ).unwrap();
    ensure_schema(&mut conn).unwrap();
    let saved: (String, String, Option<String>) = conn
        .query_row(
            "SELECT id, body, outgoing_event_json FROM messages WHERE chat_id = 'chat'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(saved, ("1".into(), "queued before upgrade".into(), None));
    assert_eq!(user_version(&conn), SCHEMA_VERSION);
}

#[test]
fn migrates_v29_image_proxy_fallback_to_disabled_without_changing_other_preferences() {
    let mut conn = Connection::open_in_memory().unwrap();
    ensure_schema(&mut conn).unwrap();
    // Recreate the previous version's preferences table and an existing row.
    conn.execute_batch(
        "ALTER TABLE preferences DROP COLUMN image_proxy_fallback_enabled;
         INSERT INTO preferences (
            id, send_typing_indicators, send_read_receipts, desktop_notifications_enabled,
            startup_at_login_enabled, nostr_relay_urls_json, image_proxy_enabled,
            image_proxy_url, image_proxy_key_hex, image_proxy_salt_hex, mobile_push_server_url
         ) VALUES (1, 0, 0, 1, 1, '[]', 1, 'https://custom.example', 'key', 'salt', '');
         PRAGMA user_version = 29;",
    )
    .unwrap();

    ensure_schema(&mut conn).unwrap();

    let values: (i64, String) = conn
        .query_row(
            "SELECT image_proxy_fallback_enabled, image_proxy_url FROM preferences WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(values, (0, "https://custom.example".to_string()));
    conn.execute(
        "UPDATE preferences SET image_proxy_fallback_enabled = 1",
        [],
    )
    .unwrap();
    ensure_schema(&mut conn).unwrap();
    let enabled: i64 = conn
        .query_row(
            "SELECT image_proxy_fallback_enabled FROM preferences WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(enabled, 1, "reopening must preserve explicit opt-in");
}

#[test]
fn migrates_v25_pending_relay_publish_target_columns_removed() {
    const OLD_TARGET_OWNER_COLUMN: &str = concat!("target_owner_pubkey_", "hex");
    const OLD_TARGET_DEVICE_COLUMN: &str = concat!("target_device_", "id");
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        r#"
        CREATE TABLE pending_relay_publishes (
            event_id TEXT PRIMARY KEY,
            owner_pubkey_hex TEXT NOT NULL,
            label TEXT NOT NULL,
            event_json TEXT NOT NULL,
            inner_event_id TEXT,
            {OLD_TARGET_OWNER_COLUMN} TEXT,
            {OLD_TARGET_DEVICE_COLUMN} TEXT,
            chat_id TEXT,
            created_at_secs INTEGER NOT NULL,
            attempt_count INTEGER NOT NULL DEFAULT 0,
            last_error TEXT
        );
        INSERT INTO pending_relay_publishes(
            event_id, owner_pubkey_hex, label, event_json, inner_event_id,
            {OLD_TARGET_OWNER_COLUMN}, {OLD_TARGET_DEVICE_COLUMN}, chat_id, created_at_secs,
            attempt_count, last_error
        )
        VALUES(
            'outer', 'owner', 'appcore-protocol', '{{}}', 'inner',
            'peer', 'device', 'chat', 42, 1, 'retry'
        );
        PRAGMA user_version = 25;
        "#,
    ))
    .unwrap();

    ensure_schema(&mut conn).unwrap();

    assert_eq!(user_version(&conn), SCHEMA_VERSION);
    assert!(!connection_column_exists(
        &conn,
        "pending_relay_publishes",
        OLD_TARGET_OWNER_COLUMN
    ));
    assert!(!connection_column_exists(
        &conn,
        "pending_relay_publishes",
        OLD_TARGET_DEVICE_COLUMN
    ));
    let row = conn
        .query_row(
            "SELECT event_id, inner_event_id, chat_id, attempt_count, last_error
             FROM pending_relay_publishes",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        row,
        (
            "outer".to_string(),
            Some("inner".to_string()),
            Some("chat".to_string()),
            1,
            Some("retry".to_string())
        )
    );
}

#[test]
fn migrates_v9_preferences_pinned_chat_ids_column() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE preferences (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            send_typing_indicators INTEGER NOT NULL,
            send_read_receipts INTEGER NOT NULL,
            desktop_notifications_enabled INTEGER NOT NULL,
            invite_acceptance_notifications_enabled INTEGER NOT NULL DEFAULT 1,
            startup_at_login_enabled INTEGER NOT NULL,
            nearby_bluetooth_enabled INTEGER NOT NULL DEFAULT 0,
            nearby_lan_enabled INTEGER NOT NULL DEFAULT 0,
            nostr_relay_urls_json TEXT NOT NULL,
            image_proxy_enabled INTEGER NOT NULL,
            image_proxy_url TEXT NOT NULL,
            image_proxy_key_hex TEXT NOT NULL,
            image_proxy_salt_hex TEXT NOT NULL,
            mobile_push_server_url TEXT NOT NULL,
            muted_chat_ids_json TEXT NOT NULL DEFAULT '[]'
        );
        PRAGMA user_version = 9;
        "#,
    )
    .unwrap();

    ensure_schema(&mut conn).unwrap();

    assert_eq!(user_version(&conn), SCHEMA_VERSION);
    assert!(connection_column_exists(
        &conn,
        "preferences",
        "pinned_chat_ids_json"
    ));
}

#[test]
fn migrates_v10_to_v11_backfills_messages_fts() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE threads (chat_id TEXT PRIMARY KEY);
        CREATE TABLE messages (
            chat_id TEXT NOT NULL REFERENCES threads(chat_id) ON DELETE CASCADE,
            id TEXT NOT NULL,
            kind TEXT NOT NULL DEFAULT 'user',
            author TEXT NOT NULL DEFAULT '',
            body TEXT NOT NULL,
            is_outgoing INTEGER NOT NULL DEFAULT 0,
            created_at_secs INTEGER NOT NULL DEFAULT 0,
            expires_at_secs INTEGER,
            delivery TEXT NOT NULL DEFAULT 'sent',
            attachments_json TEXT NOT NULL DEFAULT '[]',
            reactions_json TEXT NOT NULL DEFAULT '[]',
            reactors_json TEXT NOT NULL DEFAULT '[]',
            source_event_id TEXT,
            recipient_deliveries_json TEXT NOT NULL DEFAULT '[]',
            delivery_trace_json TEXT NOT NULL DEFAULT '{}',
            PRIMARY KEY (chat_id, id)
        );
        INSERT INTO threads(chat_id) VALUES ('chat-1');
        INSERT INTO messages(chat_id, id, body) VALUES ('chat-1', '1', 'hello world');
        INSERT INTO messages(chat_id, id, body) VALUES ('chat-1', '2', 'goodbye moon');
        PRAGMA user_version = 10;
        "#,
    )
    .unwrap();

    ensure_schema(&mut conn).unwrap();

    assert_eq!(user_version(&conn), SCHEMA_VERSION);
    let hits: Vec<(String, String)> = conn
        .prepare("SELECT chat_id, message_id FROM messages_fts WHERE body MATCH 'hello'")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(hits, vec![("chat-1".to_string(), "1".to_string())]);

    // The triggers seeded by INITIAL_SCHEMA must keep the FTS index
    // in sync for rows inserted after migration.
    conn.execute(
        "INSERT INTO messages(chat_id, id, body) VALUES ('chat-1', '3', 'hello again')",
        [],
    )
    .unwrap();
    let hits: Vec<String> = conn
        .prepare(
            "SELECT message_id FROM messages_fts WHERE body MATCH 'hello'
             ORDER BY rowid",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(hits, vec!["1".to_string(), "3".to_string()]);
}

#[test]
fn migrates_v19_owner_profiles_adds_nickname_column() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE owner_profiles (
            owner_pubkey_hex TEXT PRIMARY KEY,
            name TEXT,
            display_name TEXT,
            picture TEXT,
            updated_at_secs INTEGER NOT NULL
        );
        INSERT INTO owner_profiles
            (owner_pubkey_hex, name, display_name, picture, updated_at_secs)
        VALUES
            ('peer', 'alice', 'Alice', NULL, 1);
        PRAGMA user_version = 19;
        "#,
    )
    .unwrap();

    ensure_schema(&mut conn).unwrap();

    assert_eq!(user_version(&conn), SCHEMA_VERSION);
    assert!(connection_column_exists(
        &conn,
        "owner_profiles",
        "nickname"
    ));
    let row: (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT nickname, display_name FROM owner_profiles WHERE owner_pubkey_hex = 'peer'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, (None, Some("Alice".to_string())));
}

#[test]
fn migrates_v26_to_current_user_discovery_cache() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("PRAGMA user_version = 26;").unwrap();

    ensure_schema(&mut conn).unwrap();

    assert_eq!(user_version(&conn), SCHEMA_VERSION);
    assert!(connection_table_exists(&conn, "user_discovery_state"));
    assert!(connection_table_exists(&conn, "user_discovery_users"));
    assert!(connection_table_exists(&conn, "user_discovery_social"));
    assert!(connection_table_exists(&conn, "profile_search_candidates"));
    conn.execute(
        "INSERT INTO user_discovery_state(id, follow_event_id, follow_created_at_secs)
         VALUES (1, 'head', 42)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO user_discovery_users(owner_pubkey_hex, follow_position, petname)
         VALUES ('owner', 3, 'Friend')",
        [],
    )
    .unwrap();
}

#[test]
fn migrates_v27_discovery_users_without_losing_social_fields() {
    let owner = Keys::generate();
    let device = Keys::generate().public_key();
    let app_keys_event = AppKeys::new(vec![DeviceEntry::new(device, 41)])
        .get_event_at(owner.public_key(), 41)
        .sign_with_keys(&owner)
        .unwrap();
    let owner_hex = owner.public_key().to_hex();
    let invalid_owner = Keys::generate();
    let mut invalid_event = AppKeys::new(vec![DeviceEntry::new(device, 42)])
        .get_event_at(invalid_owner.public_key(), 42)
        .sign_with_keys(&invalid_owner)
        .unwrap();
    invalid_event.content.push('x');
    let invalid_owner_hex = invalid_owner.public_key().to_hex();
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE user_discovery_users (
             owner_pubkey_hex TEXT PRIMARY KEY,
             follow_position INTEGER NOT NULL,
             petname TEXT,
             app_keys_created_at_secs INTEGER NOT NULL,
             app_keys_event_id TEXT NOT NULL,
             app_keys_event_json TEXT NOT NULL
         );
         PRAGMA user_version = 27;",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO user_discovery_users
         VALUES (?1, 4, NULL, 42, ?2, ?3)",
        params![
            invalid_owner_hex,
            invalid_event.id.to_hex(),
            serde_json::to_string(&invalid_event).unwrap()
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO user_discovery_users
         VALUES (?1, 3, 'Friend', 41, ?2, ?3)",
        params![
            owner_hex,
            app_keys_event.id.to_hex(),
            serde_json::to_string(&app_keys_event).unwrap()
        ],
    )
    .unwrap();

    ensure_schema(&mut conn).unwrap();

    assert_eq!(user_version(&conn), SCHEMA_VERSION);
    let preserved: (String, i64, Option<String>) = conn
        .query_row(
            "SELECT owner_pubkey_hex, follow_position, petname
             FROM user_discovery_users
             WHERE owner_pubkey_hex = ?1",
            [&owner_hex],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        preserved,
        (owner_hex.clone(), 3, Some("Friend".to_string()))
    );
    let migrated_roster: (i64, String) = conn
        .query_row(
            "SELECT created_at_secs, devices_json FROM app_keys
             WHERE owner_pubkey_hex = ?1",
            [&owner_hex],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(migrated_roster.0, 41);
    assert!(migrated_roster.1.contains(&device.to_hex()));
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM app_keys WHERE owner_pubkey_hex = ?1",
            [&invalid_owner_hex],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM user_discovery_users", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap(),
        2
    );
    for removed in [
        "app_keys_created_at_secs",
        "app_keys_event_id",
        "app_keys_event_json",
    ] {
        assert!(!connection_column_exists(
            &conn,
            "user_discovery_users",
            removed
        ));
    }
}

fn user_version(conn: &Connection) -> u32 {
    conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
        .unwrap() as u32
}

fn connection_column_exists(conn: &Connection, table_name: &str, column_name: &str) -> bool {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table_name})"))
        .unwrap();
    let rows = stmt.query_map([], |row| row.get::<_, String>(1)).unwrap();
    for row in rows {
        if row.unwrap() == column_name {
            return true;
        }
    }
    false
}

fn connection_table_exists(conn: &Connection, table_name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table_name],
        |_| Ok(()),
    )
    .is_ok()
}

#[test]
fn call_history_migration_preserves_existing_messages_without_metadata() {
    let mut conn = Connection::open_in_memory().unwrap();
    ensure_schema(&mut conn).unwrap();
    conn.execute_batch("ALTER TABLE messages DROP COLUMN call_json;
        INSERT INTO threads(chat_id, unread_count, updated_at_secs) VALUES ('peer', 0, 1);
        INSERT INTO messages(chat_id, id, kind, author, body, is_outgoing, created_at_secs, delivery)
        VALUES ('peer', 'old', 'user', 'Friend', 'Hello', 0, 1, 'seen');
        PRAGMA user_version = 33;").unwrap();
    ensure_schema(&mut conn).unwrap();
    let row: (String, Option<String>) = conn
        .query_row(
            "SELECT body, call_json FROM messages WHERE id = 'old'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, ("Hello".into(), None));
    assert_eq!(user_version(&conn), SCHEMA_VERSION);
}

#[test]
fn migrates_v34_private_contact_details_without_changing_nicknames() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE owner_profiles (
        owner_pubkey_hex TEXT PRIMARY KEY, nickname TEXT, name TEXT, display_name TEXT,
        picture TEXT, about TEXT, extra_metadata_json TEXT NOT NULL DEFAULT '{}',
        extra_tags_json TEXT NOT NULL DEFAULT '[]', updated_at_secs INTEGER NOT NULL);
        INSERT INTO owner_profiles(owner_pubkey_hex, nickname, updated_at_secs) VALUES ('peer', 'Alice', 1);
        PRAGMA user_version = 34;").unwrap();
    ensure_schema(&mut conn).unwrap();
    let saved: (String, Option<String>, i64) = conn.query_row(
        "SELECT nickname, contact_note, contact_updated_at_ms FROM owner_profiles WHERE owner_pubkey_hex = 'peer'", [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
    assert_eq!(saved, ("Alice".to_string(), None, 0));
    assert_eq!(user_version(&conn), SCHEMA_VERSION);
}

#[test]
fn migrates_v41_blocked_history_visibility_without_changing_existing_preferences() {
    let mut conn = Connection::open_in_memory().unwrap();
    ensure_schema(&mut conn).unwrap();
    conn.execute_batch("ALTER TABLE preferences DROP COLUMN hide_blocked_group_messages;
         ALTER TABLE pending_relay_publishes DROP COLUMN authored_at_secs;
         INSERT INTO pending_relay_publishes (event_id, owner_pubkey_hex, label, event_json, chat_id, created_at_secs)
         VALUES ('queued-control', 'owner', 'appcore.protocol', '{}', 'peer', 100);
         INSERT INTO preferences (
            id, send_typing_indicators, send_read_receipts, desktop_notifications_enabled,
            startup_at_login_enabled, nostr_relay_urls_json, image_proxy_enabled,
            image_proxy_url, image_proxy_key_hex, image_proxy_salt_hex, mobile_push_server_url,
            blocked_owner_pubkeys_json, allow_message_deletion_by_others
         ) VALUES (1, 0, 1, 1, 0, '[]', 1, 'https://custom.example', 'key', 'salt', '', '[\"blocked-person\"]', 0);
         PRAGMA user_version = 41;").unwrap();
    ensure_schema(&mut conn).unwrap();
    let saved: (i64, String, i64, i64) = conn.query_row(
        "SELECT hide_blocked_group_messages, blocked_owner_pubkeys_json, send_read_receipts, allow_message_deletion_by_others FROM preferences WHERE id = 1", [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))).unwrap();
    assert_eq!(saved, (0, "[\"blocked-person\"]".into(), 1, 0));
    assert_eq!(user_version(&conn), SCHEMA_VERSION);
    let legacy_authored: Option<i64> = conn
        .query_row(
            "SELECT authored_at_secs FROM pending_relay_publishes WHERE event_id = 'queued-control'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_authored, None);
    conn.execute(
        "UPDATE preferences SET hide_blocked_group_messages = 1 WHERE id = 1",
        [],
    )
    .unwrap();
    ensure_schema(&mut conn).unwrap();
    let retained: i64 = conn
        .query_row(
            "SELECT hide_blocked_group_messages FROM preferences WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        retained, 1,
        "reopening must preserve the opted-in preference"
    );
    // A database from the earlier visibility schema must also receive the
    // authored timestamp migration without resetting its preference or queue.
    conn.execute_batch(
        "ALTER TABLE pending_relay_publishes DROP COLUMN authored_at_secs;
         PRAGMA user_version = 42;",
    )
    .unwrap();
    ensure_schema(&mut conn).unwrap();
    let retained: (i64, Option<i64>, i64) = conn
        .query_row(
            "SELECT preferences.hide_blocked_group_messages, pending.authored_at_secs, pending.created_at_secs
             FROM preferences JOIN pending_relay_publishes pending ON pending.event_id = 'queued-control'
             WHERE preferences.id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(retained, (1, None, 100));
    assert_eq!(user_version(&conn), SCHEMA_VERSION);
}

#[test]
fn migrates_v47_request_policy_without_enabling_previously_disabled_requests() {
    for enabled in [false, true] {
        let mut conn = Connection::open_in_memory().unwrap();
        ensure_schema(&mut conn).unwrap();
        conn.execute("INSERT INTO preferences(id, send_typing_indicators, send_read_receipts, desktop_notifications_enabled, startup_at_login_enabled, nostr_relay_urls_json, image_proxy_enabled, image_proxy_url, image_proxy_key_hex, image_proxy_salt_hex, mobile_push_server_url, accept_unknown_direct_messages)
            VALUES (1,1,1,1,0,'[]',1,'','','','',?1)", [enabled]).unwrap();
        conn.execute_batch(
            "ALTER TABLE preferences DROP COLUMN accept_social_graph_direct_messages;
            ALTER TABLE preferences DROP COLUMN accept_overmuted_direct_messages;
            PRAGMA user_version=47;",
        )
        .unwrap();
        ensure_schema(&mut conn).unwrap();
        let actual: (bool, bool, bool) = conn.query_row("SELECT accept_unknown_direct_messages, accept_social_graph_direct_messages, accept_overmuted_direct_messages FROM preferences", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        assert_eq!(actual, (enabled, enabled, false));
    }
}

#[test]
fn migrates_v50_fts_trigger_to_skip_non_body_updates() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let mut conn = Connection::open_in_memory().unwrap();
    ensure_schema(&mut conn).unwrap();
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS messages_fts_au;
         CREATE TRIGGER messages_fts_au AFTER UPDATE ON messages BEGIN
             DELETE FROM messages_fts WHERE rowid = old.rowid;
             INSERT INTO messages_fts(rowid, body, chat_id, message_id)
             VALUES (new.rowid, new.body, new.chat_id, new.id);
         END;
         PRAGMA user_version = 50;",
    )
    .unwrap();

    ensure_schema(&mut conn).unwrap();
    assert_eq!(user_version(&conn), SCHEMA_VERSION);

    conn.execute(
        "INSERT INTO threads(chat_id, unread_count, updated_at_secs, draft) VALUES ('chat-a', 0, 10, '')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages(chat_id, id, kind, author, body, is_outgoing, created_at_secs, delivery)
         VALUES ('chat-a', 'm1', 'user', 'me', 'alpha search needle', 1, 10, 'pending')",
        [],
    )
    .unwrap();

    let fts_writes = Arc::new(AtomicUsize::new(0));
    let sink = fts_writes.clone();
    conn.update_hook(Some(move |_, _: &str, table: &str, _: i64| {
        if table.starts_with("messages_fts") {
            sink.fetch_add(1, Ordering::Relaxed);
        }
    }));

    // Delivery and outgoing-event updates must not re-index FTS5.
    conn.execute(
        "UPDATE messages SET delivery = 'seen', outgoing_event_json = '{\"id\":\"1\"}'
         WHERE chat_id = 'chat-a' AND id = 'm1'",
        [],
    )
    .unwrap();
    assert_eq!(
        fts_writes.load(Ordering::Relaxed),
        0,
        "delivery/metadata updates must not rewrite messages_fts"
    );

    // Body edits must still update the FTS5 index.
    conn.execute(
        "UPDATE messages SET body = 'beta replacement token' WHERE chat_id = 'chat-a' AND id = 'm1'",
        [],
    )
    .unwrap();
    assert!(
        fts_writes.load(Ordering::Relaxed) > 0,
        "body edits must update messages_fts"
    );
    let old_hits: i64 = conn
        .query_row(
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH '\"alpha\"'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let new_hits: i64 = conn
        .query_row(
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH '\"beta\"'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(old_hits, 0);
    assert_eq!(new_hits, 1);

    // Deleting the message must still clean up FTS5.
    conn.execute(
        "DELETE FROM messages WHERE chat_id = 'chat-a' AND id = 'm1'",
        [],
    )
    .unwrap();
    let remaining_hits: i64 = conn
        .query_row(
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH '\"beta\"'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining_hits, 0);
}

#[test]
fn desktop_notification_sound_defaults_off_and_migrates_from_v51() {
    let mut conn = Connection::open_in_memory().unwrap();
    ensure_schema(&mut conn).unwrap();
    conn.execute_batch(
        "ALTER TABLE preferences DROP COLUMN desktop_notification_sound_enabled;
         PRAGMA user_version = 51;",
    )
    .unwrap();
    ensure_schema(&mut conn).unwrap();
    assert_eq!(user_version(&conn), SCHEMA_VERSION);

    let mut store = super::super::AppStore::new(std::sync::Arc::new(std::sync::Mutex::new(conn)));
    let mut prefs = crate::state::PreferencesSnapshot::default();
    assert!(
        !prefs.desktop_notification_sound_enabled,
        "desktop notification sound must default to off (matching Signal Desktop)"
    );
    store.save_preferences(&prefs).unwrap();
    let loaded = store.load_preferences_snapshot().unwrap().unwrap();
    assert!(!loaded.desktop_notification_sound_enabled);

    prefs.desktop_notification_sound_enabled = true;
    store.save_preferences(&prefs).unwrap();
    let loaded = store.load_preferences_snapshot().unwrap().unwrap();
    assert!(loaded.desktop_notification_sound_enabled);
}
