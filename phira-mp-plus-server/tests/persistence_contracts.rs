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
    // The payload must carry the session generation identity used by the
    // disconnect persistence SQL to gate on the current session (PMP41 P1).
    let payload = event.dead_letter_payload().expect("disconnect has payload");
    assert_eq!(payload.get("session_id").and_then(|v| v.as_str()), Some("sess-1"));
    assert_eq!(payload.get("server_instance_id").and_then(|v| v.as_str()), Some("inst-1"));
    assert_eq!(payload.get("occurred_at").and_then(|v| v.as_i64()), Some(1_000_000));
}

// ── Real PostgreSQL: JSONB batch shape (T165a) ────────────────────────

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

    let len: i32 =
        sqlx::query_scalar("SELECT jsonb_array_length(touch_batches) FROM mp_round_player_data WHERE round_uuid = $1")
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

#[tokio::test]
async fn retention_trims_with_equal_and_null_timestamps() {
    let Ok(url) = std::env::var("PM_TEST_DATABASE_URL") else {
        if std::env::var("PM_REQUIRE_PG_TESTS").is_ok() {
            panic!("PM_REQUIRE_PG_TESTS is set but PM_TEST_DATABASE_URL is missing");
        }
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

    let table = format!(
        "retention_probe_{}",
        uuid::Uuid::new_v4().simple()
    );
    sqlx::query(&format!(
        "CREATE TABLE {table} (id BIGSERIAL PRIMARY KEY, created_at BIGINT)"
    ))
    .execute(&pool)
    .await
    .expect("create probe table");
    sqlx::query(&format!(
        "INSERT INTO {table} (created_at) SELECT 1000 FROM generate_series(1, 2500)"
    ))
    .execute(&pool)
    .await
    .expect("insert equal timestamps");
    sqlx::query(&format!("INSERT INTO {table} (created_at) VALUES (NULL), (NULL)"))
        .execute(&pool)
        .await
        .expect("insert null timestamps");

    let mut retention = std::collections::HashMap::new();
    retention.insert(
        table.clone(),
        phira_mp_plus_server::server::config::TableRetention {
            max_rows: Some(1000),
            days: None,
            time_col: Some("created_at".to_string()),
        },
    );
    let db = phira_mp_plus_server::db::DbManager::Pg(pool.clone());
    db.cleanup_expired(&retention).await;

    let count: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
        .fetch_one(&pool)
        .await
        .expect("count retained");
    assert_eq!(
        count, 800,
        "80% of cap 1000 keeps 800 rows across multiple delete batches"
    );

    sqlx::query(&format!("DROP TABLE {table}"))
        .execute(&pool)
        .await
        .expect("drop probe table");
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
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mp_user_visits WHERE session_id = 'dup-session'",
    )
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
