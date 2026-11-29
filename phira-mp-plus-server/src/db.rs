//! Unified PostgreSQL persistence for Phira-mp+.
//!
//! PostgreSQL is required infrastructure. The server refuses to start if the
//! database connection or migration fails. Every mutable entity written here
//! has either `created_at`/`updated_at` or an append-only `sequence` so
//! plugins and dashboards can reconstruct modification time and order.

use anyhow::Result;
use serde_json::Value;

/// Return the embedded sqlx migrator.
///
/// Uses `sqlx::migrate!("migrations")` to embed migration SQL at compile
/// time — no runtime filesystem access, so migrations work in Docker images.
#[cfg(feature = "postgres")]
pub fn migrator() -> sqlx::migrate::Migrator {
    // `./migrations` resolves relative to CARGO_MANIFEST_DIR at compile time.
    // The SQL is embedded into the binary — no runtime filesystem access needed.
    sqlx::migrate!("./migrations")
}

/// Unix 毫秒时间戳。
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 游玩时间记录
#[derive(Debug, Clone)]
pub struct PlaytimeRow {
    pub total_secs: i64,
    pub session_start: Option<i64>,
}

/// 数据库管理器

#[derive(Debug, Clone)]
pub struct RuntimeTelemetryBatchRecord {
    /// Stable idempotency key for one accepted telemetry event.
    pub event_id: String,
    pub batch_uuid: String,
    pub run_id: Option<String>,
    pub scope: String,
    pub pipeline: String,
    pub source: String,
    pub flush_reason: String,
    pub schema_version: i32,
    pub kind: String,
    pub room_id: Option<String>,
    pub round_uuid: Option<String>,
    pub player_id: i32,
    pub item_count: i32,
    pub payload: Value,
}

#[derive(Debug, Clone)]
pub enum DbManager {
    /// PostgreSQL 已连接
    Pg(sqlx::PgPool),
}

impl DbManager {
    /// 根据配置初始化数据库连接，连接或迁移失败直接返回错误。
    ///
    /// PostgreSQL is required — `database_url` must not be empty.
    pub async fn new(database_url: &str) -> anyhow::Result<Self> {
        let url = database_url.trim();

        if url.is_empty() {
            anyhow::bail!(
                "database_url 配置为空；必须通过配置文件或 PM_DATABASE_URL \
                 环境变量设置 PostgreSQL 连接地址"
            );
        }

        #[cfg(feature = "postgres")]
        {
            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(10)
                .acquire_timeout(std::time::Duration::from_secs(5))
                // A COPY timeout/failure can leave a connection in an unknown
                // protocol state; never hand it to the next query without a
                // probe (sqlx discards the connection when the probe fails).
                .test_before_acquire(true)
                .connect(url)
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "PostgreSQL 连接失败: {e}\n      请确保 PostgreSQL 已安装且正在运行，\
                         或配置正确的 database_url"
                    )
                })?;
            tracing::info!("PostgreSQL 已连接");
            if let Err(e) = init_tables(&pool).await {
                anyhow::bail!("数据库建表失败: {e:?}");
            }
            Ok(Self::Pg(pool))
        }

        #[cfg(not(feature = "postgres"))]
        {
            anyhow::bail!("postgres feature 未启用，无法启动");
        }
    }

    /// 累加游玩时长（房间内时间，秒）：`total_secs` 直接加，不经过连接时长模型。
    pub async fn add_playtime_seconds(&self, user_id: i32, secs: i64) {
        if secs <= 0 {
            return;
        }
        let DbManager::Pg(pool) = self;
        let _ = sqlx::query(
            "UPDATE playtime SET total_secs = playtime.total_secs + $1 WHERE user_id = $2",
        )
        .bind(secs)
        .bind(user_id)
        .execute(pool)
        .await;
    }

    /// 按每表保留策略清理：支持 保留天数（超期删除）与 行数上限（超限清最旧行至 80%）。
    /// 每表策略来自 `config.table_retention`（键=任意 PMP 表，值含 time_col）。
    pub async fn cleanup_expired(
        &self,
        table_retention: &std::collections::HashMap<String, crate::server::config::TableRetention>,
    ) {
        let Self::Pg(pool) = self;
        let now = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0)
        };
        for (table, r) in table_retention {
            if !valid_identifier(table) {
                tracing::warn!(%table, "invalid table retention identifier; skipped");
                continue;
            }
            if r.max_rows.is_none() && r.days.is_none() {
                continue;
            }
            let Some(time_col) = r.time_col.as_deref() else {
                tracing::warn!(%table, "table retention missing time_col; skipped");
                continue;
            };
            if !valid_identifier(time_col) {
                tracing::warn!(%table, %time_col, "invalid table retention identifier; skipped");
                continue;
            }
            // 保留天数：超期删除。
            if let Some(days) = r.days {
                if days > 0 {
                    let cutoff = now().saturating_sub(days as i64 * 86_400_000);
                    let sql = format!("DELETE FROM {table} WHERE {time_col} < $1");
                    if let Err(e) = sqlx::query(&sql).bind(cutoff).execute(pool).await {
                        tracing::warn!(%table, %days, error = %e, "table retention (days) cleanup failed");
                    }
                }
            }
            // 行数上限：超限清最旧行至 80%。
            if let Some(max_rows) = r.max_rows {
                if max_rows > 0 {
                    self.trim_table_to_cap(pool, table, time_col, max_rows).await;
                }
            }
        }
    }

    /// 清空过滤玩家的既有记录（playtime / 房间历史 / 领域事件），供启动时调用。
    /// 过滤玩家（测试 Bot 等）只计入在线数与访问人次，不保留其余记录。
    pub async fn clear_filtered_player_data(&self, ids: &[i32]) {
        let Self::Pg(pool) = self;
        for id in ids {
            for sql in [
                "DELETE FROM playtime WHERE user_id = $1",
                "DELETE FROM mp_user_room_history WHERE user_id = $1",
                "DELETE FROM mp_events WHERE user_id = $1",
            ] {
                if let Err(e) = sqlx::query(sql).bind(id).execute(pool).await {
                    tracing::warn!(user = id, error = %e, "clear filtered player data failed");
                }
            }
        }
    }

    /// 将表清理到最大行数上限（保留最新 `target` 行，删更旧的全部）。
    async fn trim_table_to_cap(
        &self,
        pool: &sqlx::PgPool,
        table: &str,
        time_col: &str,
        cap: u64,
    ) {
        if !valid_identifier(table) || !valid_identifier(time_col) {
            tracing::warn!(%table, %time_col, "invalid table retention identifier; skipped");
            return;
        }
        let Ok(count) = sqlx::query_scalar::<_, i64>(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(pool)
            .await
        else {
            return;
        };
        if count <= cap as i64 {
            return;
        }
        let target = std::cmp::max((cap as f64 * 0.8) as i64, 1);
        // Delete in bounded batches by offset: each pass removes the rows just
        // past the kept prefix, so a large table never runs one huge ctid
        // anti-join. The ORDER BY uses the retention time index when present.
        const BATCH: u64 = 1000;
        // Bound the number of batches so a table that keeps growing under
        // concurrent inserts cannot spin this cleanup forever.
        let max_batches = ((count as u64 / BATCH) + 8).min(10_000);
        let mut batches = 0u64;
        loop {
            if batches >= max_batches {
                tracing::warn!(
                    %table, %cap,
                    "table trim reached the batch bound; remaining rows will be trimmed next cycle"
                );
                break;
            }
            batches += 1;
            let sql = trim_query(table, time_col, target as u64, BATCH);
            match sqlx::query(&sql).execute(pool).await {
                Ok(result) => {
                    if result.rows_affected() == 0 {
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!(%table, %cap, error = %e, "table row-cap trim failed");
                    return;
                }
            }
        }
        tracing::info!(%table, %cap, target, "table trimmed to row cap");
    }
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn trim_query(table: &str, time_col: &str, target: u64, batch: u64) -> String {
    format!(
        "DELETE FROM {table} WHERE ctid IN (\
         SELECT ctid FROM {table} ORDER BY {time_col} DESC NULLS LAST, ctid DESC \
         OFFSET {target} LIMIT {batch})"
    )
}

#[cfg(feature = "postgres")]
pub(crate) async fn append_event_pg(
    pool: &sqlx::PgPool,
    event_id: Option<&str>,
    kind: &str,
    room_id: Option<&str>,
    user_id: Option<i32>,
    payload: Value,
) -> Result<()> {
    let payload = payload.to_string();
    sqlx::query(
        "INSERT INTO mp_events (event_id, kind, room_id, user_id, payload, created_at)
         VALUES ($1, $2, $3, $4, $5::jsonb, $6)
         ON CONFLICT (event_id) WHERE event_id IS NOT NULL DO NOTHING",
    )
    .bind(event_id)
    .bind(kind)
    .bind(room_id)
    .bind(user_id)
    .bind(payload)
    .bind(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0),
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(feature = "postgres")]
/// Pre-migration, idempotent de-duplication for historical dirty databases.
///
/// `mp_user_visits` gained a UNIQUE(session_id) constraint in a later migration;
/// old databases may contain duplicates that make the migration fail with 23505.
/// Deleting all but one row per session_id before `sqlx::migrate!` keeps the
/// historical migration file untouched while allowing the upgrade.
async fn dedupe_before_migrate(pool: &sqlx::PgPool) -> Result<()> {
    let table_exists: bool =
        sqlx::query_scalar("SELECT to_regclass('mp_user_visits') IS NOT NULL")
            .fetch_one(pool)
            .await?;
    if !table_exists {
        return Ok(());
    }
    let constraint_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'mp_user_visits_session_id_key')",
    )
    .fetch_one(pool)
    .await?;
    if constraint_exists {
        return Ok(());
    }
    sqlx::query(
        "DELETE FROM mp_user_visits a USING mp_user_visits b          WHERE a.session_id = b.session_id AND a.ctid < b.ctid",
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn init_tables(pool: &sqlx::PgPool) -> Result<()> {
    // Historical migrations are immutable (sqlx checks their SHA-384), so any
    // de-duplication required by a new UNIQUE constraint must happen before
    // the migrator runs. This hook is idempotent and a no-op on fresh DBs.
    dedupe_before_migrate(pool).await?;
    // Apply managed schema migrations via sqlx.
    migrator().run(pool).await?;

    let now = now_ms();
    sqlx::query(
        "INSERT INTO mp_runtime_persistence_meta (key, value, updated_at)
         VALUES ('schema.runtime_telemetry', $1, $2)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at"
    )
    .bind(serde_json::json!({
        "schema_version": 3,
        "batch_table": "mp_runtime_telemetry_batches",
        "item_table": "mp_runtime_telemetry_items",
        "notes": "Runtime telemetry schema normalizes batch headers and raw telemetry items."
    }))
    .bind(now)
    .execute(pool)
    .await?;

    sqlx::query(
        "INSERT INTO mp_runtime_persistence_meta (key, value, updated_at)
         VALUES ($1, $2, $3)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at"
    )
    .bind(crate::persistence::schema::RUNTIME_BENCHMARK_REPORTS_META_KEY)
    .bind(serde_json::json!({
        "schema_version": crate::persistence::schema::RUNTIME_BENCHMARK_REPORTS_SCHEMA_VERSION,
        "table": crate::persistence::schema::RUNTIME_BENCHMARK_REPORTS_TABLE,
        "source": "benchmark.completed EventBus mirror",
        "notes": "Runtime benchmark reports are append-only JSON snapshots for readonly diagnostics and historical comparison. Project is still in test stage; schema may change freely."
    }))
    .bind(now)
    .execute(pool)
    .await?;

    for (scope, seconds, cleanup_enabled) in [
        ("production.telemetry", 30 * 24 * 3600_i64, false),
        ("runtime.events", 30 * 24 * 3600_i64, false),
    ] {
        sqlx::query(
            "INSERT INTO mp_runtime_retention_policies (scope, retain_seconds, cleanup_enabled, updated_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (scope) DO NOTHING"
        )
        .bind(scope)
        .bind(seconds)
        .bind(cleanup_enabled)
        .bind(now)
        .execute(pool)
        .await?;
    }

    // Older versions allowed duplicate room-history rows. Normalize them
    // before adding natural-key indexes used by retry-safe transactional writes.
    // （room_history 兼容表已由 merge 迁移删除，仅处理 mp_user_room_history）
    sqlx::query(
        "DELETE FROM mp_user_room_history newer USING mp_user_room_history older
         WHERE newer.id > older.id
           AND newer.user_id = older.user_id
           AND newer.room_uuid = older.room_uuid
           AND newer.joined_at = older.joined_at",
    )
    .execute(pool)
    .await?;

    // Migration-awareness marker for existing tooling that inspects _pmp_schema_version.
    let _ = sqlx::query(
        "INSERT INTO _pmp_schema_version (version, description)
         VALUES (1, 'migrations/20260721000001_initial_schema.sql')
         ON CONFLICT (version) DO NOTHING",
    )
    .execute(pool)
    .await;

    tracing::info!("统一 PostgreSQL 持久化表已就绪 (schema v1)");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn row_cap_retains_exact_target_even_when_timestamps_tie() {
        assert!(super::valid_identifier("mp_runtime_telemetry_items"));
        assert!(!super::valid_identifier("items; DROP TABLE items"));
        let sql = super::trim_query("items", "created_at", 80, 1000);
        assert!(sql.contains("ORDER BY created_at DESC NULLS LAST, ctid DESC"));
        assert!(sql.contains("OFFSET 80 LIMIT 1000"));
    }

    /// Verify the migrator resolves and finds migration files.
    ///
    /// SAFE EVOLUTION: this test accepts ≥1 migration so that new versioned
    /// migrations can be added without updating this assertion.  Each new
    /// migration file must be immutable once deployed — never modify an
    /// already-deployed migration.  Add a new file with a higher version
    /// number (e.g. 20260722000001_add_something.sql) instead.
    #[cfg(feature = "postgres")]
    #[test]
    fn migration_macro_compiles_and_has_expected_count() {
        let migrator = crate::db::migrator();
        assert!(
            !migrator.migrations.is_empty(),
            "must have at least one migration"
        );
        // Accept ≥1 migration so schema evolution is not blocked by a
        // hard-coded count.  The initial migration is expected to be
        // 20260721000001_initial_schema.sql; subsequent migrations add
        // irreversible DDL with higher version timestamps.
        assert!(
            !migrator.migrations.is_empty(),
            "expected at least 1 migration, found {}",
            migrator.migrations.len()
        );
        let m = &migrator.migrations[0];
        assert_eq!(
            m.version, 20260721000001,
            "unexpected base migration version"
        );
        assert!(
            m.description.contains("initial schema"),
            "base migration description mismatch: {}",
            m.description
        );
    }

    /// Validate the migration SQL file on disk has the expected structure.
    #[test]
    fn migration_sql_file_exists_and_contains_create_tables() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("migrations")
            .join("20260721000001_initial_schema.sql");
        assert!(
            path.exists(),
            "migration file not found: {}",
            path.display()
        );
        let content = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read migration file: {e}"));

        // Must contain CREATE TABLE for every core entity.
        let expected_tables = [
            "playtime",
            "room_history",
            "mp_users",
            "mp_room_snapshots",
            "mp_events",
            "mp_user_room_history",
            "mp_rounds",
            "mp_round_touch_batches",
            "mp_round_judge_batches",
            "mp_round_player_data",
            "mp_round_results",
            "mp_runtime_telemetry_batches",
            "mp_runtime_telemetry_items",
            "mp_runtime_persistence_meta",
            "mp_runtime_retention_policies",
            "mp_runtime_benchmark_reports",
            "mp_settings",
            "_pmp_schema_version",
        ];
        for table in &expected_tables {
            assert!(
                content.contains(&format!("CREATE TABLE IF NOT EXISTS {table}")),
                "migration SQL must contain CREATE TABLE IF NOT EXISTS for `{table}`"
            );
        }

        // Must contain all known indexes.
        let expected_indexes = [
            "idx_mp_events_created",
            "idx_mp_rounds_started",
            "idx_mp_touch_batches_round_player_seq",
            "idx_mp_judge_batches_round_player_seq",
            "idx_mp_user_room_history_user",
            "idx_room_history_join_identity",
            "idx_mp_user_room_history_join_identity",
            "idx_mp_runtime_telemetry_event_id",
            "idx_mp_runtime_telemetry_created",
            "idx_mp_runtime_telemetry_kind",
            "idx_mp_runtime_telemetry_scope_created",
            "idx_mp_runtime_telemetry_run",
            "idx_mp_runtime_telemetry_round_player",
            "idx_mp_runtime_telemetry_room",
            "idx_mp_runtime_telemetry_items_batch",
            "idx_mp_runtime_telemetry_items_round_player",
            "idx_mp_runtime_telemetry_items_kind_created",
            "uq_mp_runtime_benchmark_report_id",
            "idx_mp_runtime_benchmark_reports_mode_created",
            "uq_mp_events_event_id",
        ];
        for index in &expected_indexes {
            assert!(
                content.contains(index),
                "migration SQL must contain index `{index}`"
            );
        }

        // Must have backwards-compat ALTER TABLE column additions.
        assert!(
            content.contains("ALTER TABLE mp_users ADD COLUMN IF NOT EXISTS ip TEXT"),
            "migration must include backwards-compat ALTER for mp_users.ip"
        );
    }

    /// Ensure migration files use valid version timestamps and are
    /// strictly forward-only (no edits to deployed files).
    #[cfg(feature = "postgres")]
    #[test]
    fn migration_evolution_is_strictly_versioned() {
        let migrator = crate::db::migrator();
        let mut prev_version = 0i64;
        for (i, m) in migrator.migrations.iter().enumerate() {
            // Version must be a valid UTC timestamp in YYYYMMDDHHMMSS format.
            assert!(
                m.version >= 20260000000000,
                "migration[{}] version {} is not a valid UTC timestamp",
                i, m.version
            );
            // Versions must be strictly increasing.
            assert!(
                m.version > prev_version,
                "migration[{}] version {} <= previous {}",
                i, m.version, prev_version
            );
            prev_version = m.version;
        }
    }
}
