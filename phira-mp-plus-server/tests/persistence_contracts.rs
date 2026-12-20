//! Persistence layer contract tests.
//!
//! These tests verify persistence semantics and event type contracts.

#[test]
fn runtime_telemetry_batch_record_constructs() {
    // Verify that RuntimeTelemetryBatchRecord constructs without dual_write.
    let _ = phira_mp_plus_server::db::RuntimeTelemetryBatchRecord {
        event_id: "event-test".to_string(),
        batch_uuid: "test".to_string(),
        run_id: None,
        scope: "test".to_string(),
        pipeline: "test".to_string(),
        source: "test".to_string(),
        flush_reason: "test".to_string(),
        schema_version: 1,
        kind: "touch".to_string(),
        room_id: None,
        round_uuid: None,
        player_id: 0,
        item_count: 1,
        payload: serde_json::json!({}),
    };
}

// ── PersistenceEvent kind contracts ───────────────────────────────────

#[test]
fn user_room_history_event_kind() {
    use phira_mp_plus_server::persistence::message::PersistenceEvent;
    let event = PersistenceEvent::UserRoomHistory {
        user_id: 42,
        room_id: "room-a".into(),
        room_uuid: "uuid".into(),
        joined_at: 1000,
    };
    assert_eq!(event.kind(), "user_room_history");
    let summary = event.summary();
    assert!(summary.contains("user_id=42"), "summary contains user_id");
    assert!(
        summary.contains("room_id=room-a"),
        "summary contains room_id"
    );
}

#[test]
fn user_room_history_enum_constructs() {
    use phira_mp_plus_server::persistence::message::PersistenceEvent;
    let event = PersistenceEvent::UserRoomHistory {
        user_id: 1,
        room_id: "r".into(),
        room_uuid: "u".into(),
        joined_at: 0,
    };
    assert!(
        format!("{event:?}").contains("UserRoomHistory"),
        "debug format mentions variant"
    );
}

#[test]
fn user_offline_event_kind() {
    use phira_mp_plus_server::persistence::message::PersistenceEvent;
    let event = PersistenceEvent::UserOffline {
        user_id: 99,
        server_instance_id: String::new(),
        session_id: String::new(),
        occurred_at: 0,
    };
    assert_eq!(event.kind(), "user_offline");
    assert!(event.summary().contains("user_id=99"));
}

#[test]
fn user_disconnect_event_kind() {
    use phira_mp_plus_server::persistence::message::PersistenceEvent;
    let event = PersistenceEvent::UserDisconnect {
        user_id: 98,
        user_name: "alice".to_string(),
        server_instance_id: "inst-1".to_string(),
        session_id: "sess-1".to_string(),
        occurred_at: 1_000_000,
    };
    assert_eq!(event.kind(), "user_disconnect");
    assert!(event.summary().contains("user_id=98"));
    // The event must carry the session generation identity used by the
    // disconnect persistence SQL to gate on the current session.
    match &event {
        PersistenceEvent::UserDisconnect {
            session_id,
            server_instance_id,
            occurred_at,
            ..
        } => {
            assert_eq!(session_id.as_str(), "sess-1");
            assert_eq!(server_instance_id.as_str(), "inst-1");
            assert_eq!(*occurred_at, 1_000_000);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
    assert!(event.is_authoritative());
}

// ── Real PostgreSQL: JSONB batch shape ────────────────────────

#[tokio::test]
async fn round_batch_jsonb_appends_and_legacy_objects_stay_readable() {
    let Ok(url) = std::env::var("PM_TEST_DATABASE_URL") else {
        if std::env::var("PM_REQUIRE_PG_TESTS").is_ok() {
            panic!("PM_REQUIRE_PG_TESTS is set but PM_TEST_DATABASE_URL is missing");
        }
        // The regular check job has no PostgreSQL service; the db-tests job
        // sets both variables and runs the real assertions.
        return;
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("connect test postgres");
    phira_mp_plus_server::db::DbManager::new(&url)
        .await
        .expect("run migrations");

    let round = format!("round-{}", uuid::Uuid::new_v4());
    let batch = serde_json::json!([{"seq": 1, "count": 1, "payload": []}]).to_string();
    for _ in 0..2 {
        sqlx::query(
            "INSERT INTO mp_round_player_data \
             (data_uuid, round_uuid, player_id, touches, judges, touch_batches, judge_batches, created_at, updated_at, sequence) \
             VALUES (gen_random_uuid()::text, $1, 1, '[]'::jsonb, '[]'::jsonb, $2::jsonb, '[]'::jsonb, 0, 0, nextval('mp_persist_sequence')) \
             ON CONFLICT (round_uuid, player_id) DO UPDATE SET \
               touch_batches = mp_round_player_data.touch_batches || $2::jsonb",
        )
        .bind(&round)
        .bind(&batch)
        .execute(&pool)
        .await
        .expect("append batch");
    }

    let len: i32 = sqlx::query_scalar(
        "SELECT jsonb_array_length(touch_batches) FROM mp_round_player_data WHERE round_uuid = $1",
    )
    .bind(&round)
    .fetch_one(&pool)
    .await
    .expect("read batch length");
    assert_eq!(len, 2, "both batches must be appended, not key-merged");

    // A legacy object row must not make jsonb_array_elements error.
    sqlx::query("UPDATE mp_round_player_data SET touch_batches = '{\"seq\":1}'::jsonb WHERE round_uuid = $1")
        .bind(&round)
        .execute(&pool)
        .await
        .expect("write legacy object");
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mp_round_player_data, \
         jsonb_array_elements(CASE WHEN jsonb_typeof(touch_batches) = 'array' THEN touch_batches ELSE '[]'::jsonb END) AS b \
         WHERE round_uuid = $1",
    )
    .bind(&round)
    .fetch_one(&pool)
    .await
    .expect("legacy object must be readable");
    assert_eq!(rows, 0);

    sqlx::query("DELETE FROM mp_round_player_data WHERE round_uuid = $1")
        .bind(&round)
        .execute(&pool)
        .await
        .expect("cleanup");
}

// ── Real PostgreSQL: connection pool session policy ───────────────────

#[tokio::test]
async fn pooled_connections_apply_configured_timeouts() {
    let Ok(url) = std::env::var("PM_TEST_DATABASE_URL") else {
        if std::env::var("PM_REQUIRE_PG_TESTS").is_ok() {
            panic!("PM_REQUIRE_PG_TESTS is set but PM_TEST_DATABASE_URL is missing");
        }
        // The regular check job has no PostgreSQL service; the db-tests job
        // sets both variables and runs the real assertions.
        return;
    };
    let pool_config = phira_mp_plus_server::db::DbPoolConfig {
        statement_timeout_ms: 1_234,
        lock_timeout_ms: 2_345,
        idle_in_transaction_timeout_ms: 3_456,
        max_connections: 2,
        acquire_timeout_ms: 2_000,
    };
    let manager = phira_mp_plus_server::db::DbManager::new_with_pool_config(&url, pool_config)
        .await
        .expect("connect with explicit pool policy");
    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;
    // Each new connection must carry the session budgets before any query.
    for _ in 0..2 {
        let mut connection = pool.acquire().await.expect("acquire pooled connection");
        let statement_timeout: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&mut *connection)
            .await
            .expect("read statement_timeout");
        assert_eq!(statement_timeout, "1234ms");
        let lock_timeout: String = sqlx::query_scalar("SHOW lock_timeout")
            .fetch_one(&mut *connection)
            .await
            .expect("read lock_timeout");
        assert_eq!(lock_timeout, "2345ms");
        let idle_timeout: String = sqlx::query_scalar("SHOW idle_in_transaction_session_timeout")
            .fetch_one(&mut *connection)
            .await
            .expect("read idle_in_transaction_session_timeout");
        assert_eq!(idle_timeout, "3456ms");
    }
}

// ── Real PostgreSQL: server event idempotency ────────────────────────

#[tokio::test]
async fn duplicate_server_event_id_is_persisted_once() {
    let Ok(url) = std::env::var("PM_TEST_DATABASE_URL") else {
        if std::env::var("PM_REQUIRE_PG_TESTS").is_ok() {
            panic!("PM_REQUIRE_PG_TESTS is set but PM_TEST_DATABASE_URL is missing");
        }
        // The regular check job has no PostgreSQL service; the db-tests job
        // sets both variables and runs the real assertions.
        return;
    };
    let manager = phira_mp_plus_server::db::DbManager::new(&url)
        .await
        .expect("run migrations");
    let event_id = format!("event-{}", uuid::Uuid::new_v4());
    let payload = serde_json::json!({
        "event_id": event_id,
        "room_id": "idempotent-room",
    });
    // A retried write re-delivers the same logical event with the same key.
    for _ in 0..2 {
        assert!(
            manager
                .record_room_event(
                    "room_joined",
                    Some("idempotent-room".to_string()),
                    Some(42),
                    payload.clone(),
                )
                .await,
            "duplicate event insert must be acknowledged, not fail"
        );
    }
    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM mp_events WHERE event_id = $1")
        .bind(&event_id)
        .fetch_one(pool)
        .await
        .expect("count persisted events");
    assert_eq!(rows, 1, "the same event id must be persisted exactly once");
    sqlx::query("DELETE FROM mp_events WHERE event_id = $1")
        .bind(&event_id)
        .execute(pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
async fn old_database_with_duplicate_user_visits_upgrades_cleanly() {
    let Ok(base_url) = std::env::var("PM_TEST_DATABASE_URL") else {
        if std::env::var("PM_REQUIRE_PG_TESTS").is_ok() {
            panic!("PM_REQUIRE_PG_TESTS is set but PM_TEST_DATABASE_URL is missing");
        }
        return;
    };
    let Some((prefix, _)) = base_url.rsplit_once('/') else {
        return;
    };
    let admin_url = format!("{prefix}/postgres");
    let db_name = format!("pmp_upgrade_{}", uuid::Uuid::new_v4().simple());
    let db_url = format!("{prefix}/{db_name}");

    let admin = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&admin_url)
        .await
        .expect("connect admin postgres");
    sqlx::query(&format!("CREATE DATABASE {db_name}"))
        .execute(&admin)
        .await
        .expect("create upgrade probe database");

    let probe = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&db_url)
        .await
        .expect("connect upgrade probe database");
    sqlx::query(
        "CREATE TABLE mp_user_visits (
             visit_id BIGSERIAL PRIMARY KEY,
             event_id TEXT NOT NULL,
             session_id TEXT NOT NULL,
             user_id INTEGER NOT NULL,
             connected_at BIGINT NOT NULL,
             created_at BIGINT NOT NULL,
             UNIQUE(event_id)
         )",
    )
    .execute(&probe)
    .await
    .expect("create pre-constraint user visits table");
    sqlx::query(
        "INSERT INTO mp_user_visits (event_id, session_id, user_id, connected_at, created_at)
         VALUES ('e1','dup-session',1,0,0), ('e2','dup-session',1,0,0), ('e3','dup-session',1,0,0)",
    )
    .execute(&probe)
    .await
    .expect("insert duplicate sessions");
    drop(probe);

    // Startup runs the pre-migration de-dup hook, then the immutable migration
    // adds UNIQUE(session_id). It must not fail with 23505.
    let manager = phira_mp_plus_server::db::DbManager::new(&db_url)
        .await
        .expect("old database must upgrade cleanly");
    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mp_user_visits WHERE session_id = 'dup-session'")
            .fetch_one(pool)
            .await
            .expect("count deduped visits");
    assert_eq!(remaining, 1, "one row per session_id must remain");
    drop(manager);

    sqlx::query(&format!("DROP DATABASE {db_name} WITH (FORCE)"))
        .execute(&admin)
        .await
        .expect("drop upgrade probe database");
}

// ── Real PostgreSQL: retention allowlist and keyset trimming ─────────

fn pg_test_database_url() -> Option<String> {
    match std::env::var("PM_TEST_DATABASE_URL") {
        Ok(url) => Some(url),
        Err(_) => {
            if std::env::var("PM_REQUIRE_PG_TESTS").is_ok() {
                panic!("PM_REQUIRE_PG_TESTS is set but PM_TEST_DATABASE_URL is missing");
            }
            None
        }
    }
}

/// Throw-away database so retention/snapshot assertions are not affected by
/// rows other tests or a developer's local database may contain.
struct IsolatedPgDatabase {
    admin: sqlx::PgPool,
    name: String,
    url: String,
}

impl IsolatedPgDatabase {
    async fn create(prefix: &str) -> Option<Self> {
        let base_url = pg_test_database_url()?;
        let (server, _) = base_url.rsplit_once('/')?;
        let admin_url = format!("{server}/postgres");
        let name = format!("{prefix}_{}", uuid::Uuid::new_v4().simple());
        let admin = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&admin_url)
            .await
            .expect("connect admin postgres");
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&admin)
            .await
            .expect("create isolated test database");
        Some(Self {
            admin,
            url: format!("{server}/{name}"),
            name,
        })
    }

    async fn destroy(self) {
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.admin)
            .await
            .expect("drop isolated test database");
    }
}

#[tokio::test]
async fn retention_trim_keeps_newest_rows_and_skips_unknown_tables() {
    let Some(database) = IsolatedPgDatabase::create("pmp_retention").await else {
        return;
    };
    let manager = phira_mp_plus_server::db::DbManager::new(&database.url)
        .await
        .expect("migrate isolated retention database");
    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;

    // `playtime.session_start` is nullable, so this covers both tied
    // timestamps and NULL (oldest) rows. user_id is the primary key.
    sqlx::query(
        "INSERT INTO playtime (user_id, total_secs, session_start)
         SELECT g, 0, 1000 FROM generate_series(1, 2500) AS g",
    )
    .execute(pool)
    .await
    .expect("insert tied timestamps");
    sqlx::query(
        "INSERT INTO playtime (user_id, total_secs, session_start)
         VALUES (2501, 0, NULL), (2502, 0, NULL)",
    )
    .execute(pool)
    .await
    .expect("insert null timestamps");

    let newest_user: i64 =
        sqlx::query_scalar("SELECT max(user_id)::bigint FROM playtime WHERE session_start = 1000")
            .fetch_one(pool)
            .await
            .expect("read newest user id");
    let expected_oldest_kept = newest_user - 799;

    let mut retention = std::collections::HashMap::new();
    retention.insert(
        "playtime".to_string(),
        phira_mp_plus_server::server::config::TableRetention {
            max_rows: Some(1000),
            days: None,
            time_col: Some("session_start".to_string()),
        },
    );
    manager.cleanup_expired(&retention).await;

    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM playtime")
        .fetch_one(pool)
        .await
        .expect("count retained rows");
    assert_eq!(total, 800, "row cap 1000 must trim down to 80% (800 rows)");
    let null_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM playtime WHERE session_start IS NULL")
            .fetch_one(pool)
            .await
            .expect("count null timestamps");
    assert_eq!(
        null_rows, 0,
        "NULL timestamps sort oldest and must be trimmed"
    );
    let oldest_kept: i64 = sqlx::query_scalar("SELECT min(user_id)::bigint FROM playtime")
        .fetch_one(pool)
        .await
        .expect("read oldest retained user id");
    assert_eq!(
        oldest_kept, expected_oldest_kept,
        "tie-break by primary key must delete exactly the rows older than the kept prefix"
    );
    let newest_kept: i64 = sqlx::query_scalar("SELECT max(user_id)::bigint FROM playtime")
        .fetch_one(pool)
        .await
        .expect("read newest retained user id");
    assert_eq!(
        newest_kept, newest_user,
        "newest rows must never be deleted"
    );

    // Days-based retention removes only expired rows and keeps fresh ones.
    let now = phira_mp_plus_server::db::now_ms();
    sqlx::query(
        "INSERT INTO playtime (user_id, total_secs, session_start)
         SELECT 3000 + g, 0, 0 FROM generate_series(1, 12) AS g",
    )
    .execute(pool)
    .await
    .expect("insert expired rows");
    sqlx::query(
        "INSERT INTO playtime (user_id, total_secs, session_start)
         SELECT 4000 + g, 0, $1 FROM generate_series(1, 5) AS g",
    )
    .bind(now)
    .execute(pool)
    .await
    .expect("insert fresh rows");

    let mut days_retention = std::collections::HashMap::new();
    days_retention.insert(
        "playtime".to_string(),
        phira_mp_plus_server::server::config::TableRetention {
            max_rows: None,
            days: Some(1),
            time_col: Some("session_start".to_string()),
        },
    );
    manager.cleanup_expired(&days_retention).await;

    let expired: i64 =
        sqlx::query_scalar("SELECT count(*) FROM playtime WHERE user_id BETWEEN 3001 AND 3012")
            .fetch_one(pool)
            .await
            .expect("count expired rows");
    assert_eq!(
        expired, 0,
        "rows older than the retention window must be deleted"
    );
    let fresh: i64 =
        sqlx::query_scalar("SELECT count(*) FROM playtime WHERE user_id BETWEEN 4001 AND 4005")
            .fetch_one(pool)
            .await
            .expect("count fresh rows");
    assert_eq!(fresh, 5, "rows inside the retention window must be kept");

    // A table outside the static allowlist must be skipped untouched.
    let probe = format!("retention_probe_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!(
        "CREATE TABLE {probe} (id BIGSERIAL PRIMARY KEY, created_at BIGINT)"
    ))
    .execute(pool)
    .await
    .expect("create unknown probe table");
    sqlx::query(&format!(
        "INSERT INTO {probe} (created_at) SELECT 0 FROM generate_series(1, 20)"
    ))
    .execute(pool)
    .await
    .expect("seed unknown probe table");
    let mut unknown_retention = std::collections::HashMap::new();
    unknown_retention.insert(
        probe.clone(),
        phira_mp_plus_server::server::config::TableRetention {
            max_rows: Some(5),
            days: Some(1),
            time_col: Some("created_at".to_string()),
        },
    );
    manager.cleanup_expired(&unknown_retention).await;
    let probe_rows: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {probe}"))
        .fetch_one(pool)
        .await
        .expect("count unknown probe rows");
    assert_eq!(
        probe_rows, 20,
        "tables outside the retention allowlist must be skipped, not trimmed"
    );
    sqlx::query(&format!("DROP TABLE {probe}"))
        .execute(pool)
        .await
        .expect("drop unknown probe table");

    drop(manager);
    database.destroy().await;
}

#[tokio::test]
async fn retention_trim_handles_composite_primary_keys() {
    let Some(database) = IsolatedPgDatabase::create("pmp_retention_composite").await else {
        return;
    };
    let manager = phira_mp_plus_server::db::DbManager::new(&database.url)
        .await
        .expect("migrate isolated composite retention database");
    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;

    // 300 tied timestamps; `(round_uuid, user_id)` must break the tie in the
    // same order as the retention cursor.
    sqlx::query(
        "INSERT INTO mp_round_results
             (round_uuid, user_id, room_id, score, accuracy, payload, created_at, updated_at)
         SELECT 'round-' || (g % 10)::text, g, 'room', 0, 0, '{}'::jsonb, 1000, 1000
         FROM generate_series(1, 300) AS g",
    )
    .execute(pool)
    .await
    .expect("insert tied composite-key rows");

    // Cap 100 trims to 80 kept rows, so the first retained row is rank 220.
    let (expected_round, expected_user): (String, i32) = sqlx::query_as(
        "SELECT round_uuid, user_id FROM mp_round_results
         ORDER BY created_at ASC NULLS FIRST, round_uuid ASC, user_id ASC
         OFFSET 220 LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .expect("read the expected retained boundary");

    let mut retention = std::collections::HashMap::new();
    retention.insert(
        "mp_round_results".to_string(),
        phira_mp_plus_server::server::config::TableRetention {
            max_rows: Some(100),
            days: None,
            time_col: Some("created_at".to_string()),
        },
    );
    manager.cleanup_expired(&retention).await;

    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM mp_round_results")
        .fetch_one(pool)
        .await
        .expect("count retained composite rows");
    assert_eq!(total, 80, "row cap 100 must trim down to 80% (80 rows)");

    let survived_older: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mp_round_results
         WHERE (round_uuid, user_id::bigint) < ($1, $2::bigint)",
    )
    .bind(&expected_round)
    .bind(expected_user as i64)
    .fetch_one(pool)
    .await
    .expect("count rows older than the retained prefix");
    assert_eq!(
        survived_older, 0,
        "no row older than the retained prefix may survive a composite-key trim"
    );

    let boundary_kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mp_round_results WHERE round_uuid = $1 AND user_id = $2",
    )
    .bind(&expected_round)
    .bind(expected_user)
    .fetch_one(pool)
    .await
    .expect("count the boundary row");
    assert_eq!(boundary_kept, 1, "the boundary row must be retained");

    drop(manager);
    database.destroy().await;
}

#[tokio::test]
async fn default_retention_cleans_events_and_telemetry_but_keeps_core_tables() {
    let Some(database) = IsolatedPgDatabase::create("pmp_retention_defaults").await else {
        return;
    };
    let manager = phira_mp_plus_server::db::DbManager::new(&database.url)
        .await
        .expect("migrate isolated default-retention database");
    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;

    let now = phira_mp_plus_server::db::now_ms();
    let expired = now - 31 * 86_400_000;
    let fresh = now - 86_400_000;

    for (created_at, rows) in [(expired, 10), (fresh, 5)] {
        sqlx::query(
            "INSERT INTO mp_events (kind, payload, created_at)
             SELECT 'default_retention_probe', '{}'::jsonb, $1
             FROM generate_series(1, $2::int)",
        )
        .bind(created_at)
        .bind(rows)
        .execute(pool)
        .await
        .expect("seed mp_events");
        sqlx::query(
            "INSERT INTO mp_runtime_telemetry_batches
                 (batch_uuid, kind, player_id, item_count, payload, created_at)
             SELECT 'batch-' || g, 'probe', 1, 1, '{}'::jsonb, $1
             FROM generate_series(1, $2::int) AS g",
        )
        .bind(created_at)
        .bind(rows)
        .execute(pool)
        .await
        .expect("seed telemetry batches");
        sqlx::query(
            "INSERT INTO mp_runtime_telemetry_items
                 (batch_uuid, ordinal, kind, player_id, payload, created_at)
             SELECT 'batch-' || g, 0, 'probe', 1, '{}'::jsonb, $1
             FROM generate_series(1, $2::int) AS g",
        )
        .bind(created_at)
        .bind(rows)
        .execute(pool)
        .await
        .expect("seed telemetry items");
    }

    // Core tables carry an equally old timestamp; the DEC-08 default policy
    // must not touch them.
    sqlx::query(
        "INSERT INTO mp_users (user_id, name, first_seen_at, last_seen_at, updated_at)
         VALUES (9001, 'old-user', $1, $1, $1)",
    )
    .bind(expired)
    .execute(pool)
    .await
    .expect("seed core user");
    sqlx::query("INSERT INTO playtime (user_id, total_secs, session_start) VALUES (9001, 10, $1)")
        .bind(expired)
        .execute(pool)
        .await
        .expect("seed core playtime");
    sqlx::query(
        "INSERT INTO mp_rounds
             (round_uuid, room_id, chart_id, chart_name, started_at, created_at, updated_at)
         VALUES ('default-retention-round', 'room', 1, 'chart', $1, $1, $1)",
    )
    .bind(expired)
    .execute(pool)
    .await
    .expect("seed core round");

    let retention = phira_mp_plus_server::server::config::PlusConfig::default().table_retention;
    assert!(
        retention.contains_key("mp_events"),
        "DEC-08 default must enable mp_events retention"
    );
    manager.cleanup_expired(&retention).await;

    for table in [
        "mp_events",
        "mp_runtime_telemetry_batches",
        "mp_runtime_telemetry_items",
    ] {
        let expired_rows: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM {table} WHERE created_at < $1"
        ))
        .bind(expired + 1)
        .fetch_one(pool)
        .await
        .unwrap_or_else(|e| panic!("count expired {table}: {e}"));
        assert_eq!(expired_rows, 0, "{table} expired rows must be deleted");
        let total: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(pool)
            .await
            .unwrap_or_else(|e| panic!("count retained {table}: {e}"));
        assert_eq!(total, 5, "{table} must keep only rows inside 30 days");
    }

    let core_user: i64 = sqlx::query_scalar("SELECT count(*) FROM mp_users WHERE user_id = 9001")
        .fetch_one(pool)
        .await
        .expect("count core user");
    assert_eq!(
        core_user, 1,
        "core user data must survive default retention"
    );
    let core_playtime: i64 =
        sqlx::query_scalar("SELECT count(*) FROM playtime WHERE user_id = 9001")
            .fetch_one(pool)
            .await
            .expect("count core playtime");
    assert_eq!(core_playtime, 1, "playtime must survive default retention");
    let core_round: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mp_rounds WHERE round_uuid = $1")
            .bind("default-retention-round")
            .fetch_one(pool)
            .await
            .expect("count core round");
    assert_eq!(core_round, 1, "round data must survive default retention");

    drop(manager);
    database.destroy().await;
}

#[tokio::test]
async fn room_snapshot_stale_sequence_does_not_overwrite_newer_payload() {
    let Some(database) = IsolatedPgDatabase::create("pmp_snapshot").await else {
        return;
    };
    let manager = phira_mp_plus_server::db::DbManager::new(&database.url)
        .await
        .expect("migrate isolated snapshot database");
    let room_id = format!("room-{}", uuid::Uuid::new_v4().simple());

    assert!(
        manager
            .record_room_snapshot(
                &room_id,
                "uuid-new",
                serde_json::json!({"room_seq": 10, "marker": "new"}),
            )
            .await
    );
    // Replayed older snapshot: room_seq must gate the upsert.
    assert!(
        manager
            .record_room_snapshot(
                &room_id,
                "uuid-stale",
                serde_json::json!({"room_seq": 5, "marker": "stale"}),
            )
            .await
    );
    let latest = manager
        .get_latest_room_snapshot(&room_id)
        .await
        .expect("read latest snapshot")
        .expect("snapshot exists");
    assert_eq!(latest["marker"].as_str(), Some("new"));
    assert_eq!(latest["room_seq"].as_i64(), Some(10));

    // Equal sequence with a different payload is a legitimate newer replay.
    assert!(
        manager
            .record_room_snapshot(
                &room_id,
                "uuid-new",
                serde_json::json!({"room_seq": 10, "marker": "same-seq-newer"}),
            )
            .await
    );
    let latest = manager
        .get_latest_room_snapshot(&room_id)
        .await
        .expect("read latest snapshot")
        .expect("snapshot exists");
    assert_eq!(latest["marker"].as_str(), Some("same-seq-newer"));

    drop(manager);
    database.destroy().await;
}

// ── Direct PostgreSQL authority: commit-then-ack worker contracts ───────

/// Legacy local WAL/dead-letter files from a pre-PostgreSQL-authority release
/// must block startup unless the operator explicitly opts in, and detection
/// must never delete or rewrite them.
#[tokio::test]
async fn legacy_wal_and_dead_letter_artifacts_fail_closed_without_replay() {
    use phira_mp_plus_server::persistence::legacy::{
        detect_legacy_artifacts, legacy_artifacts_error, LegacyConfiguredPaths,
        LEGACY_DEAD_LETTER_FILE_NAME, LEGACY_WAL_FILE_NAME,
    };

    let dir = std::env::temp_dir().join(format!(
        "pmp_legacy_contract_{}",
        uuid::Uuid::new_v4().simple()
    ));
    tokio::fs::create_dir_all(&dir)
        .await
        .expect("create legacy scan directory");
    assert!(
        detect_legacy_artifacts(&dir, &LegacyConfiguredPaths::default())
            .await
            .expect("scan clean layout")
            .is_empty(),
        "a clean layout must not block startup"
    );

    tokio::fs::write(dir.join(LEGACY_WAL_FILE_NAME), b"{\"frame\":1}\n")
        .await
        .expect("write legacy WAL");
    tokio::fs::write(
        dir.join(LEGACY_DEAD_LETTER_FILE_NAME),
        b"{\"kind\":\"user_offline\"}\n",
    )
    .await
    .expect("write legacy dead-letter journal");

    let artifacts = detect_legacy_artifacts(&dir, &LegacyConfiguredPaths::default())
        .await
        .expect("scan legacy artifacts");
    assert_eq!(artifacts.len(), 2, "both legacy artifacts must be reported");
    let message = legacy_artifacts_error(&artifacts);
    assert!(message.contains("--ignore-legacy-wal"), "{message}");
    assert!(message.contains("pending=0"), "{message}");
    assert!(
        dir.join(LEGACY_WAL_FILE_NAME).exists() && dir.join(LEGACY_DEAD_LETTER_FILE_NAME).exists(),
        "detection must leave operator files untouched"
    );
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

/// Authoritative `UserAuthenticated` / `UserOffline` writes must be committed
/// to PostgreSQL before `enqueue` returns, and retrying the same auth event
/// must not double-count the login.
#[tokio::test]
async fn worker_commits_authenticated_user_and_offline_before_ack() {
    use phira_mp_plus_server::persistence::PersistenceEvent;
    use std::time::Duration;

    let Some(database) = IsolatedPgDatabase::create("pmp_worker_auth").await else {
        return;
    };
    let manager = phira_mp_plus_server::db::DbManager::new(&database.url)
        .await
        .expect("migrate worker auth database");
    let worker = phira_mp_plus_server::persistence::PersistenceWorker::spawn(64, manager.clone());
    let event_id = format!("auth-{}", uuid::Uuid::new_v4());
    let session_id = format!("sess-{}", uuid::Uuid::new_v4());
    let user_id = 987_654;
    let connected_at = phira_mp_plus_server::db::now_ms();
    let auth = PersistenceEvent::UserAuthenticated {
        event_id,
        session_id: session_id.clone(),
        user_id,
        user_name: "worker-auth".to_string(),
        language: "zh-CN".to_string(),
        ip: "127.0.0.1".to_string(),
        connected_at,
        server_instance_id: "inst-worker".to_string(),
    };

    worker
        .enqueue(auth.clone())
        .await
        .expect("authenticated-user commit is acknowledged only after commit");

    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;
    let login_count: i64 =
        sqlx::query_scalar("SELECT login_count FROM mp_users WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(pool)
            .await
            .expect("user row must be visible immediately after ack");
    assert_eq!(login_count, 1);
    let visits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mp_user_visits WHERE session_id = $1")
            .bind(&session_id)
            .fetch_one(pool)
            .await
            .expect("visit row must be visible immediately after ack");
    assert_eq!(visits, 1);
    let session_start: Option<i64> =
        sqlx::query_scalar("SELECT session_start FROM playtime WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(pool)
            .await
            .expect("playtime session must be open after ack");
    assert_eq!(session_start, Some(connected_at));

    // Retrying the exact same logical event is idempotent.
    worker
        .enqueue(auth)
        .await
        .expect("duplicate auth retry must be acknowledged without double-counting");
    let login_count: i64 =
        sqlx::query_scalar("SELECT login_count FROM mp_users WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(pool)
            .await
            .expect("read login_count after retry");
    assert_eq!(login_count, 1, "retry must not increment login_count again");
    let visits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mp_user_visits WHERE session_id = $1")
            .bind(&session_id)
            .fetch_one(pool)
            .await
            .expect("read visits after retry");
    assert_eq!(visits, 1, "retry must not insert a duplicate visit");

    // Authoritative offline write closes the exact session generation before ack.
    let offline = PersistenceEvent::UserOffline {
        user_id,
        server_instance_id: "inst-worker".to_string(),
        session_id,
        occurred_at: connected_at + 1_000,
    };
    worker
        .enqueue(offline)
        .await
        .expect("offline commit is acknowledged only after commit");
    let (session_start, total_secs): (Option<i64>, i64) =
        sqlx::query_as("SELECT session_start, total_secs FROM playtime WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(pool)
            .await
            .expect("read playtime after offline ack");
    assert_eq!(
        session_start, None,
        "offline ack must mean session is closed"
    );
    assert_eq!(total_secs, 1, "offline accrues elapsed seconds before ack");
    assert!(!worker.health().degraded);

    worker
        .shutdown(Duration::from_secs(5))
        .await
        .expect("worker shutdown");
    drop(worker);
    drop(manager);
    database.destroy().await;
}

/// `RoundCompleted` commits all results and the round close in one transaction
/// before ack, and replaying the same event is idempotent.
#[tokio::test]
async fn worker_commits_round_completed_atomically_before_ack() {
    use phira_mp_plus_server::persistence::PersistenceEvent;
    use phira_mp_plus_server::room::PlayResult;
    use std::time::Duration;

    fn play_result(user_id: i32, score: i32) -> PlayResult {
        PlayResult {
            user_id,
            record_id: user_id,
            user_name: format!("player-{user_id}"),
            score,
            accuracy: 0.98,
            perfect: 10,
            good: 1,
            bad: 0,
            miss: 0,
            max_combo: 11,
            full_combo: false,
            aborted: false,
            std: 0.1,
            std_score: 0.2,
        }
    }

    let Some(database) = IsolatedPgDatabase::create("pmp_worker_round").await else {
        return;
    };
    let manager = phira_mp_plus_server::db::DbManager::new(&database.url)
        .await
        .expect("migrate worker round database");
    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;
    let round_uuid = format!("round-{}", uuid::Uuid::new_v4());
    let room_id = format!("room-{}", uuid::Uuid::new_v4());
    let started_at = phira_mp_plus_server::db::now_ms();
    sqlx::query(
        "INSERT INTO mp_rounds
             (round_uuid, room_id, chart_id, chart_name, players, started_at, created_at, updated_at)
         VALUES ($1, $2, 1, 'chart', '[]'::jsonb, $3, $3, $3)",
    )
    .bind(&round_uuid)
    .bind(&room_id)
    .bind(started_at)
    .execute(pool)
    .await
    .expect("seed open round");

    let worker = phira_mp_plus_server::persistence::PersistenceWorker::spawn(64, manager.clone());
    let event_id = format!("round-event-{}", uuid::Uuid::new_v4());
    let finished_at = started_at + 5_000;
    let event = PersistenceEvent::RoundCompleted {
        round_uuid: round_uuid.clone(),
        room_id: room_id.clone(),
        event_id: event_id.clone(),
        results: vec![play_result(101, 900), play_result(102, 800)],
        finished_at,
        aborted_users: Vec::new(),
    };

    worker
        .enqueue(event.clone())
        .await
        .expect("round commit is acknowledged only after the transaction commits");
    let result_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mp_round_results WHERE round_uuid = $1")
            .bind(&round_uuid)
            .fetch_one(pool)
            .await
            .expect("count committed round results");
    assert_eq!(result_rows, 2, "all results must be visible immediately");
    let stored_finished_at: Option<i64> =
        sqlx::query_scalar("SELECT finished_at FROM mp_rounds WHERE round_uuid = $1")
            .bind(&round_uuid)
            .fetch_one(pool)
            .await
            .expect("read round finished_at");
    assert_eq!(stored_finished_at, Some(finished_at));
    let completion_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mp_events WHERE event_id = $1")
            .bind(&event_id)
            .fetch_one(pool)
            .await
            .expect("count round completion event");
    assert_eq!(completion_events, 1);

    // Replaying the same logical event is idempotent.
    worker
        .enqueue(event)
        .await
        .expect("duplicate round event must be acknowledged idempotently");
    let result_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mp_round_results WHERE round_uuid = $1")
            .bind(&round_uuid)
            .fetch_one(pool)
            .await
            .expect("count results after replay");
    assert_eq!(result_rows, 2, "replay must not duplicate results");
    let completion_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mp_events WHERE event_id = $1")
            .bind(&event_id)
            .fetch_one(pool)
            .await
            .expect("count events after replay");
    assert_eq!(completion_events, 1, "replay must not duplicate the event");
    assert!(!worker.health().degraded);

    worker
        .shutdown(Duration::from_secs(5))
        .await
        .expect("worker shutdown");
    drop(worker);
    drop(manager);
    database.destroy().await;
}

/// A failed authoritative transaction must be reported to the producer, leave
/// no partial commit behind, and latch readiness as degraded until a later
/// authoritative write commits.
#[tokio::test]
async fn failed_authoritative_write_rolls_back_degrades_and_recovers() {
    use phira_mp_plus_server::persistence::PersistenceEvent;
    use phira_mp_plus_server::room::PlayResult;
    use std::time::Duration;

    let Some(database) = IsolatedPgDatabase::create("pmp_worker_fail").await else {
        return;
    };
    let manager = phira_mp_plus_server::db::DbManager::new(&database.url)
        .await
        .expect("migrate worker failure database");
    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;
    let round_uuid = format!("round-{}", uuid::Uuid::new_v4());
    let room_id = format!("room-{}", uuid::Uuid::new_v4());
    let started_at = phira_mp_plus_server::db::now_ms();
    sqlx::query(
        "INSERT INTO mp_rounds
             (round_uuid, room_id, chart_id, chart_name, players, started_at, created_at, updated_at)
         VALUES ($1, $2, 1, 'chart', '[]'::jsonb, $3, $3, $3)",
    )
    .bind(&round_uuid)
    .bind(&room_id)
    .bind(started_at)
    .execute(pool)
    .await
    .expect("seed open round");
    // Force the result insert inside the round transaction to fail.
    sqlx::query("DROP TABLE mp_round_results CASCADE")
        .execute(pool)
        .await
        .expect("drop round results table");

    let worker = phira_mp_plus_server::persistence::PersistenceWorker::spawn(64, manager.clone());
    let event = PersistenceEvent::RoundCompleted {
        round_uuid: round_uuid.clone(),
        room_id: room_id.clone(),
        event_id: format!("round-event-{}", uuid::Uuid::new_v4()),
        results: vec![PlayResult {
            user_id: 101,
            record_id: 1,
            user_name: "player-101".to_string(),
            score: 900,
            accuracy: 0.98,
            perfect: 10,
            good: 1,
            bad: 0,
            miss: 0,
            max_combo: 11,
            full_combo: false,
            aborted: false,
            std: 0.1,
            std_score: 0.2,
        }],
        finished_at: started_at + 5_000,
        aborted_users: Vec::new(),
    };
    let error = worker
        .enqueue(event)
        .await
        .expect_err("failed round transaction must be reported to the producer");
    assert_eq!(error.kind(), "round_completed");
    assert!(error.message().contains("3 attempt"), "{error}");

    // The transaction rolled back: neither the round close nor the audit event
    // was committed, so the round is still recoverable as unfinished.
    let stored_finished_at: Option<i64> =
        sqlx::query_scalar("SELECT finished_at FROM mp_rounds WHERE round_uuid = $1")
            .bind(&round_uuid)
            .fetch_one(pool)
            .await
            .expect("read round finished_at after failed commit");
    assert_eq!(
        stored_finished_at, None,
        "failed round commit must not close the round partially"
    );
    let completion_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mp_events WHERE kind = 'round.completed' AND room_id = $1",
    )
    .bind(&room_id)
    .fetch_one(pool)
    .await
    .expect("count round completion events");
    assert_eq!(completion_events, 0);

    let health = worker.health();
    assert!(
        health.degraded,
        "authoritative failure must degrade readiness"
    );
    let stats = worker.stats().await;
    assert_eq!(stats.authoritative_persist_failures, 1);
    assert!(stats.dropped >= 1);
    assert!(
        stats
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("round_completed")),
        "last_error must name the failed event: {:?}",
        stats.last_error
    );

    // A later authoritative commit clears the degraded latch.
    worker
        .enqueue(PersistenceEvent::RoomSnapshot {
            room_id: room_id.clone(),
            payload: std::sync::Arc::new(serde_json::json!({"room_seq": 1})),
        })
        .await
        .expect("subsequent authoritative commit must succeed");
    assert!(
        !worker.health().degraded,
        "a successful authoritative commit must clear degraded readiness"
    );
    let snapshot_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mp_room_snapshots WHERE room_id = $1")
            .bind(&room_id)
            .fetch_one(pool)
            .await
            .expect("read committed snapshot");
    assert_eq!(snapshot_rows, 1);

    worker
        .shutdown(Duration::from_secs(5))
        .await
        .expect("worker shutdown");
    drop(worker);
    drop(manager);
    database.destroy().await;
}

/// Best-effort audit events are dropped and counted on database failure
/// without blocking producers, without adding to the authoritative failure
/// count, and without degrading readiness.
#[tokio::test]
async fn best_effort_write_failure_is_dropped_without_degrading_readiness() {
    use phira_mp_plus_server::persistence::PersistenceEvent;
    use std::time::Duration;

    let Some(database) = IsolatedPgDatabase::create("pmp_worker_best_effort").await else {
        return;
    };
    let manager = phira_mp_plus_server::db::DbManager::new(&database.url)
        .await
        .expect("migrate worker best-effort database");
    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;
    sqlx::query("DROP TABLE mp_events CASCADE")
        .execute(pool)
        .await
        .expect("drop events table");
    let worker = phira_mp_plus_server::persistence::PersistenceWorker::spawn(64, manager.clone());

    worker
        .enqueue(PersistenceEvent::server_event(
            "room_joined",
            serde_json::json!({"room_id": "room-a"}),
        ))
        .await
        .expect("best-effort admission never blocks on the database write");
    worker
        .flush(Duration::from_secs(5))
        .await
        .expect("flush must drain the best-effort event");

    let stats = worker.stats().await;
    assert!(stats.dropped >= 1, "dropped event must be counted");
    assert_eq!(stats.authoritative_persist_failures, 0);
    let failures = stats
        .db_dispatch_failures
        .get("production_event")
        .copied()
        .unwrap_or(0);
    assert!(
        failures >= 1,
        "dispatch failure must be observable: {stats:?}"
    );
    assert!(
        stats
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("room_joined")),
        "last_error must name the dropped event: {:?}",
        stats.last_error
    );
    assert!(
        !worker.health().degraded,
        "best-effort failures must not degrade readiness"
    );

    worker
        .shutdown(Duration::from_secs(5))
        .await
        .expect("worker shutdown");
    drop(worker);
    drop(manager);
    database.destroy().await;
}

// ── PER-07: server-instance heartbeat / stale playtime fail-closed ──────

/// A heartbeat that updates zero rows means the crash-recovery anchor row is
/// gone. It must be reported as an error, never a silent no-op success.
#[tokio::test]
async fn heartbeat_reports_missing_instance_row_instead_of_silent_success() {
    let Some(database) = IsolatedPgDatabase::create("pmp_heartbeat").await else {
        return;
    };
    let manager = phira_mp_plus_server::db::DbManager::new(&database.url)
        .await
        .expect("migrate isolated heartbeat database");
    let instance_id = format!("hb-{}", uuid::Uuid::new_v4());

    manager
        .register_server_instance(&instance_id, 1_000)
        .await
        .expect("register instance");
    manager
        .heartbeat_server_instance(&instance_id, 2_000)
        .await
        .expect("heartbeat while the row exists");

    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;
    sqlx::query("DELETE FROM mp_server_instances WHERE instance_id = $1")
        .bind(&instance_id)
        .execute(pool)
        .await
        .expect("delete instance row");

    let error = manager
        .heartbeat_server_instance(&instance_id, 3_000)
        .await
        .expect_err("missing instance row must fail the heartbeat");
    assert!(
        error.contains(&instance_id),
        "error must name the instance: {error}"
    );
    assert!(
        error.contains("missing"),
        "error must state the row is missing: {error}"
    );

    drop(manager);
    database.destroy().await;
}

/// P2-3 recovery path: once the missing row is repaired (the instance is
/// re-registered, e.g. by the recovery flow or an operator), the heartbeat
/// succeeds again. The supervisor-side test proves that this first success
/// clears the readiness degradation instead of latching it until restart.
#[tokio::test]
async fn heartbeat_recovers_after_instance_row_is_re_registered() {
    let Some(database) = IsolatedPgDatabase::create("pmp_heartbeat_recover").await else {
        return;
    };
    let manager = phira_mp_plus_server::db::DbManager::new(&database.url)
        .await
        .expect("migrate isolated heartbeat recovery database");
    let instance_id = format!("hb-recover-{}", uuid::Uuid::new_v4());

    manager
        .register_server_instance(&instance_id, 1_000)
        .await
        .expect("register instance");
    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;
    sqlx::query("DELETE FROM mp_server_instances WHERE instance_id = $1")
        .bind(&instance_id)
        .execute(pool)
        .await
        .expect("delete instance row");
    manager
        .heartbeat_server_instance(&instance_id, 2_000)
        .await
        .expect_err("heartbeat must fail while the row is missing");

    manager
        .register_server_instance(&instance_id, 3_000)
        .await
        .expect("re-register the instance row");
    manager
        .heartbeat_server_instance(&instance_id, 4_000)
        .await
        .expect("heartbeat must succeed after the row is re-registered");
    assert_eq!(
        manager
            .server_instance_last_alive(&instance_id)
            .await
            .expect("read last alive"),
        Some(4_000)
    );

    drop(manager);
    database.destroy().await;
}

/// Startup registration is the anchor for crash-recovery playtime accounting.
/// Losing it must be surfaced (fail-closed), not logged and ignored.
#[tokio::test]
async fn instance_registration_failure_is_reported_for_startup_fail_closed() {
    let Some(database) = IsolatedPgDatabase::create("pmp_register").await else {
        return;
    };
    let manager = phira_mp_plus_server::db::DbManager::new(&database.url)
        .await
        .expect("migrate isolated registration database");
    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;
    sqlx::query("DROP TABLE mp_server_instances")
        .execute(pool)
        .await
        .expect("drop instance table to force a registration failure");

    let error = manager
        .require_server_instance_registration("inst-unregistered", 1_000)
        .await
        .expect_err("registration failure must be fatal to startup");
    assert!(
        error.contains("refusing to start"),
        "error must state startup is refused: {error}"
    );
    assert!(
        error.contains("inst-unregistered"),
        "error must name the instance: {error}"
    );

    drop(manager);
    database.destroy().await;
}

/// A stale session whose `server_instance_id` has no heartbeat row has no
/// trustworthy upper bound. It must accrue 0, not the recovery startup time
/// (which would count server downtime as playtime). A session with a known
/// instance still accrues only up to that instance's last_alive_at.
#[tokio::test]
async fn stale_session_without_instance_row_accrues_zero_playtime() {
    let Some(database) = IsolatedPgDatabase::create("pmp_stale_playtime").await else {
        return;
    };
    let manager = phira_mp_plus_server::db::DbManager::new(&database.url)
        .await
        .expect("migrate isolated playtime database");
    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;

    let ghost_instance = format!("ghost-{}", uuid::Uuid::new_v4());
    let known_instance = format!("known-{}", uuid::Uuid::new_v4());
    let now = phira_mp_plus_server::db::now_ms();
    let session_start = now - 600_000;
    manager
        .register_server_instance(&known_instance, session_start + 120_000)
        .await
        .expect("register known instance");

    sqlx::query(
        "INSERT INTO playtime (user_id, total_secs, session_start, server_instance_id)
         VALUES (900001, 0, $1, $2), (900002, 0, $1, $3)",
    )
    .bind(session_start)
    .bind(&ghost_instance)
    .bind(&known_instance)
    .execute(pool)
    .await
    .expect("insert stale sessions");

    let affected = manager
        .close_all_stale_sessions(3_600)
        .await
        .expect("close stale sessions");
    assert_eq!(affected, 2, "both stale sessions must be closed");

    let (ghost_total, ghost_start): (i64, Option<i64>) =
        sqlx::query_as("SELECT total_secs, session_start FROM playtime WHERE user_id = 900001")
            .fetch_one(pool)
            .await
            .expect("read ghost playtime");
    assert_eq!(
        ghost_total, 0,
        "a missing instance row must accrue 0, never recovery-now minus session_start"
    );
    assert_eq!(ghost_start, None, "stale session_start must be cleared");

    let (known_total, known_start): (i64, Option<i64>) =
        sqlx::query_as("SELECT total_secs, session_start FROM playtime WHERE user_id = 900002")
            .fetch_one(pool)
            .await
            .expect("read known playtime");
    assert_eq!(
        known_total, 120,
        "a known instance must still bound accrual at last_alive_at"
    );
    assert_eq!(known_start, None, "stale session_start must be cleared");

    drop(manager);
    database.destroy().await;
}

// ── DB-05: read queries must surface database errors ────────────────────

/// Empty result sets are a legitimate success; database failures are not.
/// Dropping the backing tables must produce `Err` from every read query so
/// HTTP/CLI/OpenUDS/plugin callers cannot present a broken DB as "no data".
#[tokio::test]
async fn read_queries_report_database_errors_instead_of_empty_lists() {
    let Some(database) = IsolatedPgDatabase::create("pmp_query_errors").await else {
        return;
    };
    let manager = phira_mp_plus_server::db::DbManager::new(&database.url)
        .await
        .expect("migrate isolated query database");
    let phira_mp_plus_server::db::DbManager::Pg(pool) = &manager;

    assert!(
        manager
            .query_events(0, 10, None, None, None)
            .await
            .expect("empty events query")
            .is_empty(),
        "an empty events table is a successful empty result"
    );
    assert!(manager
        .query_room_snapshots(0, 10)
        .await
        .expect("empty snapshots query")
        .is_empty());
    assert!(manager
        .query_touch_batches(0, 10, None, None)
        .await
        .expect("empty touches query")
        .is_empty());
    assert!(manager
        .query_judge_batches(0, 10, None, None)
        .await
        .expect("empty judges query")
        .is_empty());

    for table in ["mp_events", "mp_room_snapshots", "mp_round_player_data"] {
        sqlx::query(&format!("DROP TABLE {table} CASCADE"))
            .execute(pool)
            .await
            .unwrap_or_else(|error| panic!("drop {table}: {error}"));
    }

    assert!(
        manager.query_events(0, 10, None, None, None).await.is_err(),
        "events query must return Err when the table is gone"
    );
    assert!(
        manager.query_room_snapshots(0, 10).await.is_err(),
        "room snapshot query must return Err when the table is gone"
    );
    assert!(
        manager
            .query_touch_batches(0, 10, None, None)
            .await
            .is_err(),
        "touch batch query must return Err when the table is gone"
    );
    assert!(
        manager
            .query_judge_batches(0, 10, None, None)
            .await
            .is_err(),
        "judge batch query must return Err when the table is gone"
    );

    drop(manager);
    database.destroy().await;
}
