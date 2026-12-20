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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbPoolConfig {
    /// PostgreSQL `statement_timeout` in milliseconds (`0` disables it).
    pub statement_timeout_ms: u64,
    /// PostgreSQL `lock_timeout` in milliseconds (`0` disables it).
    pub lock_timeout_ms: u64,
    /// PostgreSQL `idle_in_transaction_session_timeout` in milliseconds
    /// (`0` disables it).
    pub idle_in_transaction_timeout_ms: u64,
    /// Maximum number of connections in the pool.
    pub max_connections: u32,
    /// Maximum time to wait for a pooled connection, in milliseconds.
    pub acquire_timeout_ms: u64,
}

impl Default for DbPoolConfig {
    fn default() -> Self {
        Self {
            statement_timeout_ms: 15_000,
            lock_timeout_ms: 5_000,
            idle_in_transaction_timeout_ms: 30_000,
            max_connections: 10,
            acquire_timeout_ms: 5_000,
        }
    }
}

impl DbPoolConfig {
    /// Session-level `SET` statements applied to every new pooled connection.
    ///
    /// A `0` value disables the corresponding PostgreSQL timeout instead of
    /// setting a zero budget.
    pub fn session_setup_statements(&self) -> Vec<String> {
        vec![
            format!("SET statement_timeout = {}", self.statement_timeout_ms),
            format!("SET lock_timeout = {}", self.lock_timeout_ms),
            format!(
                "SET idle_in_transaction_session_timeout = {}",
                self.idle_in_transaction_timeout_ms
            ),
        ]
    }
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
        Self::new_with_pool_config(database_url, DbPoolConfig::default()).await
    }

    /// Initialize the database with an explicit pool/session policy.
    pub async fn new_with_pool_config(
        database_url: &str,
        pool_config: DbPoolConfig,
    ) -> anyhow::Result<Self> {
        let url = database_url.trim();

        if url.is_empty() {
            anyhow::bail!(
                "database_url 配置为空；必须通过配置文件或 PM_DATABASE_URL \
                 环境变量设置 PostgreSQL 连接地址"
            );
        }

        #[cfg(feature = "postgres")]
        {
            use sqlx::Executor as _;

            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(pool_config.max_connections.max(1))
                .acquire_timeout(std::time::Duration::from_millis(
                    pool_config.acquire_timeout_ms.max(1),
                ))
                // A COPY timeout/failure can leave a connection in an unknown
                // protocol state; never hand it to the next query without a
                // probe (sqlx discards the connection when the probe fails).
                .test_before_acquire(true)
                // Per-session budgets so a single slow statement, lock wait or
                // abandoned transaction cannot pin a pool connection forever.
                .after_connect(move |conn, _meta| {
                    Box::pin(async move {
                        for statement in pool_config.session_setup_statements() {
                            conn.execute(statement.as_str()).await?;
                        }
                        Ok(())
                    })
                })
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
            let _ = pool_config;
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
    ///
    /// 只处理内置保留表白名单中的表与时间列。表名和列名来自静态清单，
    /// 配置无法向 SQL 注入任意标识符；未知表会被跳过并记录告警。
    /// 删除以 `(time_col, 主键)` 为游标分批执行，避免对大表反复使用 OFFSET。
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
            if r.max_rows.is_none() && r.days.is_none() {
                continue;
            }
            let Some(spec) = retention_spec(table) else {
                tracing::warn!(
                    %table,
                    "table retention references a table outside the PMP allowlist; skipped"
                );
                continue;
            };
            let Some(time_col) = r.time_col.as_deref() else {
                tracing::warn!(%table, "table retention missing time_col; skipped");
                continue;
            };
            if !spec.time_columns.contains(&time_col) {
                tracing::warn!(
                    %table, %time_col,
                    "table retention time column is not a known timestamp column for this table; skipped"
                );
                continue;
            }
            // 保留天数：超期删除，按最旧优先分批执行。
            if let Some(days) = r.days {
                if days > 0 {
                    let cutoff = now().saturating_sub(days as i64 * 86_400_000);
                    self.delete_expired_in_batches(pool, spec, time_col, cutoff)
                        .await;
                }
            }
            // 行数上限：超限清最旧行至 80%。
            if let Some(max_rows) = r.max_rows {
                if max_rows > 0 {
                    self.trim_table_to_cap(pool, spec, time_col, max_rows).await;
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

    /// 删除时间列为 `time_col` 且早于 `cutoff` 的行，最旧优先分批发删除。
    async fn delete_expired_in_batches(
        &self,
        pool: &sqlx::PgPool,
        spec: &RetentionTableSpec,
        time_col: &str,
        cutoff: i64,
    ) {
        let table = spec.table;
        let order = ordered_columns(time_col, spec.primary_key, false);
        let sql = format!(
            "DELETE FROM {table} WHERE ctid IN (\
             SELECT ctid FROM {table} WHERE {time_col} < $1 \
             ORDER BY {order} LIMIT $2)"
        );
        for _ in 0..RETENTION_MAX_BATCHES {
            match sqlx::query(&sql)
                .bind(cutoff)
                .bind(RETENTION_BATCH_SIZE)
                .execute(pool)
                .await
            {
                Ok(result) if result.rows_affected() > 0 => continue,
                Ok(_) => return,
                Err(e) => {
                    tracing::warn!(%table, %time_col, error = %e, "table retention (days) cleanup failed");
                    return;
                }
            }
        }
        tracing::warn!(
            %table,
            "table retention (days) reached the batch bound; remaining rows will be trimmed next cycle"
        );
    }

    /// 将表清理到最大行数上限（保留最新 `target` 行，删更旧的全部）。
    ///
    /// 从最旧一行开始，以 `(time_col, primary key)` 游标分批推进：每批只
    /// 扫描游标之后的候选行，不使用 OFFSET，也不会重复扫描已删除区间。
    async fn trim_table_to_cap(
        &self,
        pool: &sqlx::PgPool,
        spec: &RetentionTableSpec,
        time_col: &str,
        cap: u64,
    ) {
        let table = spec.table;
        let count = match sqlx::query_scalar::<_, i64>(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(pool)
            .await
        {
            Ok(count) => count,
            Err(e) => {
                tracing::warn!(%table, error = %e, "table row-cap count failed");
                return;
            }
        };
        let target = std::cmp::max((cap as f64 * 0.8) as i64, 1);
        let mut remaining = count - target;
        if remaining <= 0 {
            return;
        }

        use sqlx::Row;
        let oldest_first = ordered_columns(time_col, spec.primary_key, false);
        let cursor_columns = cursor_column_list(time_col, spec);
        let cursor_keys = cursor_key_select_list(spec);
        let cursor_order = cursor_order_clause(spec);
        let mut cursor: Option<RetentionCursor> = None;
        let mut deleted_total: i64 = 0;
        let max_batches =
            ((count as u64 / RETENTION_BATCH_SIZE as u64) + 8).min(RETENTION_MAX_BATCHES as u64);

        for _ in 0..max_batches {
            if remaining <= 0 {
                break;
            }
            let batch = RETENTION_BATCH_SIZE.min(remaining);
            let (filter, values) = after_cursor_filter(time_col, spec, cursor.as_ref(), 1);
            let where_clause = if filter.is_empty() {
                String::new()
            } else {
                format!("WHERE {filter}")
            };
            let limit_index = values.len() + 1;
            let sql = format!(
                "WITH doomed AS MATERIALIZED (                 SELECT ctid, {cursor_columns} FROM {table} {where_clause}                  ORDER BY {oldest_first} LIMIT ${limit_index}),                  removed AS (                 DELETE FROM {table} t USING doomed d WHERE t.ctid = d.ctid)                 SELECT (SELECT count(*) FROM doomed) AS __pmp_deleted,                  d.__pmp_time, {cursor_keys}                  FROM doomed d ORDER BY {cursor_order} LIMIT 1"
            );

            let mut query = sqlx::query(&sql);
            for value in &values {
                query = match value {
                    RetentionKeyValue::Integer(value) => query.bind(*value),
                    RetentionKeyValue::Text(value) => query.bind(value.as_str()),
                };
            }
            let row = match query.bind(batch).fetch_optional(pool).await {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(%table, %cap, error = %e, "table row-cap trim failed");
                    return;
                }
            };
            let deleted: i64 = match row.try_get("__pmp_deleted") {
                Ok(value) => value,
                Err(e) => {
                    tracing::warn!(%table, error = %e, "table row-cap deleted count unreadable");
                    return;
                }
            };
            if deleted <= 0 {
                break;
            }
            remaining = remaining.saturating_sub(deleted);
            deleted_total += deleted;
            let time: Option<i64> = match row.try_get("__pmp_time") {
                Ok(value) => value,
                Err(e) => {
                    tracing::warn!(%table, %time_col, error = %e, "table row-cap cursor time unreadable");
                    return;
                }
            };
            let mut keys = Vec::with_capacity(spec.primary_key.len());
            for (index, column) in spec.primary_key.iter().enumerate() {
                let name = format!("__pmp_key_{index}");
                let value = match column.kind {
                    RetentionKeyKind::Integer => row
                        .try_get::<i64, _>(name.as_str())
                        .map(RetentionKeyValue::Integer),
                    RetentionKeyKind::Text => row
                        .try_get::<String, _>(name.as_str())
                        .map(RetentionKeyValue::Text),
                };
                match value {
                    Ok(value) => keys.push(value),
                    Err(e) => {
                        tracing::warn!(
                            %table, key = column.name, error = %e,
                            "table row-cap cursor key unreadable"
                        );
                        return;
                    }
                }
            }
            cursor = Some(RetentionCursor { time, keys });
        }
        tracing::info!(%table, %cap, target, deleted = deleted_total, "table trimmed to row cap");
    }
}

/// 分批删除的固定批量；与保留策略配置无关。
const RETENTION_BATCH_SIZE: i64 = 1000;
/// 单次清理最多执行的批次数，避免持续写入时清理任务无法退出。
const RETENTION_MAX_BATCHES: usize = 10_000;

#[derive(Clone, Copy)]
enum RetentionKeyKind {
    Integer,
    Text,
}

struct RetentionKeyColumn {
    name: &'static str,
    kind: RetentionKeyKind,
}

struct RetentionTableSpec {
    table: &'static str,
    primary_key: &'static [RetentionKeyColumn],
    /// Timestamp columns an operator may use for this table.
    time_columns: &'static [&'static str],
}

#[derive(Clone)]
enum RetentionKeyValue {
    Integer(i64),
    Text(String),
}

/// 行数上限清理的游标：最后一条已删除行的 `(time_col, primary key)`。
struct RetentionCursor {
    time: Option<i64>,
    keys: Vec<RetentionKeyValue>,
}

/// Tables eligible for configured retention.
///
/// This list mirrors the current migration schema. It intentionally excludes
/// tables removed by forward migrations (`room_history`, `mp_sim_events`,
/// `mp_round_touch_batches`, `mp_round_judge_batches`). Adding a table here is
/// a deliberate schema change: table names and key columns are static so the
/// retention SQL can never interpolate arbitrary configuration values.
const RETENTION_TABLES: &[RetentionTableSpec] = &[
    RetentionTableSpec {
        table: "playtime",
        primary_key: &[RetentionKeyColumn {
            name: "user_id",
            kind: RetentionKeyKind::Integer,
        }],
        time_columns: &["session_start"],
    },
    RetentionTableSpec {
        table: "mp_users",
        primary_key: &[RetentionKeyColumn {
            name: "user_id",
            kind: RetentionKeyKind::Integer,
        }],
        time_columns: &[
            "first_seen_at",
            "last_seen_at",
            "last_connected_at",
            "last_disconnected_at",
            "updated_at",
        ],
    },
    RetentionTableSpec {
        table: "mp_room_snapshots",
        primary_key: &[RetentionKeyColumn {
            name: "room_id",
            kind: RetentionKeyKind::Text,
        }],
        time_columns: &["created_at", "updated_at"],
    },
    RetentionTableSpec {
        table: "mp_events",
        primary_key: &[RetentionKeyColumn {
            name: "sequence",
            kind: RetentionKeyKind::Integer,
        }],
        time_columns: &["created_at"],
    },
    RetentionTableSpec {
        table: "mp_user_room_history",
        primary_key: &[RetentionKeyColumn {
            name: "id",
            kind: RetentionKeyKind::Integer,
        }],
        time_columns: &["joined_at", "created_at"],
    },
    RetentionTableSpec {
        table: "mp_rounds",
        primary_key: &[RetentionKeyColumn {
            name: "round_uuid",
            kind: RetentionKeyKind::Text,
        }],
        time_columns: &["started_at", "finished_at", "created_at", "updated_at"],
    },
    RetentionTableSpec {
        table: "mp_round_player_data",
        primary_key: &[RetentionKeyColumn {
            name: "data_uuid",
            kind: RetentionKeyKind::Text,
        }],
        time_columns: &["created_at", "updated_at"],
    },
    RetentionTableSpec {
        table: "mp_round_results",
        primary_key: &[
            RetentionKeyColumn {
                name: "round_uuid",
                kind: RetentionKeyKind::Text,
            },
            RetentionKeyColumn {
                name: "user_id",
                kind: RetentionKeyKind::Integer,
            },
        ],
        time_columns: &["created_at", "updated_at"],
    },
    RetentionTableSpec {
        table: "mp_runtime_telemetry_batches",
        primary_key: &[RetentionKeyColumn {
            name: "sequence",
            kind: RetentionKeyKind::Integer,
        }],
        time_columns: &["created_at"],
    },
    RetentionTableSpec {
        table: "mp_runtime_telemetry_items",
        primary_key: &[RetentionKeyColumn {
            name: "sequence",
            kind: RetentionKeyKind::Integer,
        }],
        time_columns: &["created_at"],
    },
    RetentionTableSpec {
        table: "mp_runtime_persistence_meta",
        primary_key: &[RetentionKeyColumn {
            name: "key",
            kind: RetentionKeyKind::Text,
        }],
        time_columns: &["updated_at"],
    },
    RetentionTableSpec {
        table: "mp_runtime_retention_policies",
        primary_key: &[RetentionKeyColumn {
            name: "scope",
            kind: RetentionKeyKind::Text,
        }],
        time_columns: &["updated_at"],
    },
    RetentionTableSpec {
        table: "mp_runtime_benchmark_reports",
        primary_key: &[RetentionKeyColumn {
            name: "sequence",
            kind: RetentionKeyKind::Integer,
        }],
        time_columns: &["created_at"],
    },
    RetentionTableSpec {
        table: "mp_settings",
        primary_key: &[RetentionKeyColumn {
            name: "key",
            kind: RetentionKeyKind::Text,
        }],
        time_columns: &["updated_at"],
    },
    RetentionTableSpec {
        table: "_pmp_schema_version",
        primary_key: &[RetentionKeyColumn {
            name: "version",
            kind: RetentionKeyKind::Integer,
        }],
        time_columns: &["applied_at"],
    },
    RetentionTableSpec {
        table: "user_ip_history",
        primary_key: &[
            RetentionKeyColumn {
                name: "user_id",
                kind: RetentionKeyKind::Integer,
            },
            RetentionKeyColumn {
                name: "ip",
                kind: RetentionKeyKind::Text,
            },
        ],
        time_columns: &["first_seen_at", "last_seen_at"],
    },
    RetentionTableSpec {
        table: "mp_user_visits",
        primary_key: &[RetentionKeyColumn {
            name: "visit_id",
            kind: RetentionKeyKind::Integer,
        }],
        time_columns: &["connected_at", "created_at"],
    },
    RetentionTableSpec {
        table: "mp_server_instances",
        primary_key: &[RetentionKeyColumn {
            name: "instance_id",
            kind: RetentionKeyKind::Text,
        }],
        time_columns: &["created_at", "last_alive_at"],
    },
    RetentionTableSpec {
        table: "mp_user_bans",
        primary_key: &[RetentionKeyColumn {
            name: "user_id",
            kind: RetentionKeyKind::Integer,
        }],
        time_columns: &["created_at", "updated_at"],
    },
    RetentionTableSpec {
        table: "mp_ip_bans",
        primary_key: &[RetentionKeyColumn {
            name: "ip",
            kind: RetentionKeyKind::Text,
        }],
        time_columns: &["created_at", "updated_at"],
    },
    RetentionTableSpec {
        table: "mp_room_bans",
        primary_key: &[
            RetentionKeyColumn {
                name: "room_uuid",
                kind: RetentionKeyKind::Text,
            },
            RetentionKeyColumn {
                name: "user_id",
                kind: RetentionKeyKind::Integer,
            },
        ],
        time_columns: &["created_at", "updated_at"],
    },
    RetentionTableSpec {
        table: "mp_room_whitelist",
        primary_key: &[
            RetentionKeyColumn {
                name: "room_uuid",
                kind: RetentionKeyKind::Text,
            },
            RetentionKeyColumn {
                name: "user_id",
                kind: RetentionKeyKind::Integer,
            },
        ],
        time_columns: &["created_at"],
    },
];

fn retention_spec(table: &str) -> Option<&'static RetentionTableSpec> {
    RETENTION_TABLES.iter().find(|spec| spec.table == table)
}

/// Whether a `table_retention` entry targets a known allowlisted table and one
/// of its declared time columns. Used by config diagnostics (`--check-config`)
/// so typos/removed tables surface as warnings instead of being skipped at
/// runtime.
pub(crate) fn retention_target_is_known(table: &str, time_col: &str) -> bool {
    retention_spec(table).is_some_and(|spec| spec.time_columns.contains(&time_col))
}

fn key_expression(column: &RetentionKeyColumn) -> String {
    match column.kind {
        // Cast integer keys to BIGINT so the boundary row can always be read
        // as i64, whether the column is INT4 or INT8.
        RetentionKeyKind::Integer => format!("{}::bigint", column.name),
        RetentionKeyKind::Text => column.name.to_string(),
    }
}

fn ordered_columns(
    time_col: &str,
    primary_key: &[RetentionKeyColumn],
    newest_first: bool,
) -> String {
    let direction = if newest_first { "DESC" } else { "ASC" };
    let nulls = if newest_first {
        "NULLS LAST"
    } else {
        "NULLS FIRST"
    };
    let mut columns = vec![format!("{time_col} {direction} {nulls}")];
    columns.extend(
        primary_key
            .iter()
            .map(|column| format!("{} {direction}", key_expression(column))),
    );
    columns.join(", ")
}

fn cursor_column_list(time_col: &str, spec: &RetentionTableSpec) -> String {
    std::iter::once(format!("{time_col} AS __pmp_time"))
        .chain(
            spec.primary_key
                .iter()
                .enumerate()
                .map(|(index, column)| format!("{} AS __pmp_key_{index}", key_expression(column))),
        )
        .collect::<Vec<_>>()
        .join(", ")
}

fn cursor_key_select_list(spec: &RetentionTableSpec) -> String {
    (0..spec.primary_key.len())
        .map(|index| format!("d.__pmp_key_{index}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// 反序排序用于取一批游标行的最后一行；与 oldest-first 的逆序一致。
fn cursor_order_clause(spec: &RetentionTableSpec) -> String {
    std::iter::once("__pmp_time DESC NULLS LAST".to_string())
        .chain((0..spec.primary_key.len()).map(|index| format!("__pmp_key_{index} DESC")))
        .collect::<Vec<_>>()
        .join(", ")
}

fn primary_key_tuple(spec: &RetentionTableSpec) -> String {
    if spec.primary_key.len() == 1 {
        key_expression(&spec.primary_key[0])
    } else {
        format!(
            "({})",
            spec.primary_key
                .iter()
                .map(key_expression)
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

fn placeholders(start: usize, count: usize) -> String {
    (start..start + count)
        .map(|index| format!("${index}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Build the keyset predicate selecting rows strictly after the cursor in
/// oldest-first order (`time_col ASC NULLS FIRST, primary key ASC`).
///
/// An empty filter means "start from the oldest row"; the caller still applies
/// `ORDER BY` and `LIMIT`, so the first page stays a bounded index scan.
fn after_cursor_filter(
    time_col: &str,
    spec: &RetentionTableSpec,
    cursor: Option<&RetentionCursor>,
    start_index: usize,
) -> (String, Vec<RetentionKeyValue>) {
    let Some(cursor) = cursor else {
        return (String::new(), Vec::new());
    };
    let key_tuple = primary_key_tuple(spec);
    match cursor.time {
        Some(threshold) => {
            let key_placeholders = placeholders(start_index + 1, spec.primary_key.len());
            let mut values = Vec::with_capacity(cursor.keys.len() + 1);
            values.push(RetentionKeyValue::Integer(threshold));
            values.extend(cursor.keys.iter().cloned());
            (
                format!(
                    "({time_col} > ${start_index} OR                      ({time_col} = ${start_index} AND {key_tuple} > ({key_placeholders})))"
                ),
                values,
            )
        }
        None => {
            let key_placeholders = placeholders(start_index, spec.primary_key.len());
            (
                format!(
                    "(({time_col} IS NULL AND {key_tuple} > ({key_placeholders}))                      OR {time_col} IS NOT NULL)"
                ),
                cursor.keys.clone(),
            )
        }
    }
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
    let table_exists: bool = sqlx::query_scalar("SELECT to_regclass('mp_user_visits') IS NOT NULL")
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
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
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
    fn retention_allowlist_only_accepts_known_tables_and_time_columns() {
        assert!(super::retention_spec("mp_events").is_some());
        assert!(super::retention_spec("mp_room_snapshots").is_some());
        // Tables removed by forward migrations and arbitrary probe tables are
        // not valid retention targets.
        assert!(super::retention_spec("room_history").is_none());
        assert!(super::retention_spec("retention_probe_123").is_none());

        let spec = super::retention_spec("mp_events").expect("mp_events is allowlisted");
        assert!(spec.time_columns.contains(&"created_at"));
        assert!(!spec.time_columns.contains(&"payload"));
        assert_eq!(spec.primary_key.len(), 1);
    }

    #[test]
    fn retention_cursor_is_a_keyset_range_without_offset() {
        let spec = super::retention_spec("mp_events").expect("mp_events is allowlisted");

        // The first page has no lower bound; ORDER BY + LIMIT keeps it bounded.
        let (filter, values) = super::after_cursor_filter("created_at", spec, None, 1);
        assert!(filter.is_empty());
        assert!(values.is_empty());

        let cursor = super::RetentionCursor {
            time: Some(42),
            keys: vec![super::RetentionKeyValue::Integer(7)],
        };
        let (filter, values) = super::after_cursor_filter("created_at", spec, Some(&cursor), 1);
        assert!(filter.contains("created_at > $1"));
        assert!(filter.contains("sequence::bigint > ($2)"));
        assert!(!filter.contains("OFFSET"));
        assert_eq!(values.len(), 2);

        // NULL timestamps sort first; the cursor must cover the remaining NULL
        // rows and then every non-NULL row.
        let null_cursor = super::RetentionCursor {
            time: None,
            keys: vec![super::RetentionKeyValue::Integer(7)],
        };
        let (filter, values) =
            super::after_cursor_filter("created_at", spec, Some(&null_cursor), 1);
        assert!(filter.contains("created_at IS NULL"));
        assert!(filter.contains("created_at IS NOT NULL"));
        assert!(filter.contains("sequence::bigint > ($1)"));
        assert_eq!(values.len(), 1);

        let composite = super::retention_spec("mp_round_results").expect("allowlisted");
        let composite_cursor = super::RetentionCursor {
            time: Some(7),
            keys: vec![
                super::RetentionKeyValue::Text("room-a".to_string()),
                super::RetentionKeyValue::Integer(3),
            ],
        };
        let (filter, _) =
            super::after_cursor_filter("created_at", composite, Some(&composite_cursor), 1);
        assert!(filter.contains("(round_uuid, user_id::bigint) > ($2, $3)"));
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

    #[test]
    fn pool_config_defaults_are_bounded() {
        let config = super::DbPoolConfig::default();
        assert_eq!(config.statement_timeout_ms, 15_000);
        assert_eq!(config.lock_timeout_ms, 5_000);
        assert_eq!(config.idle_in_transaction_timeout_ms, 30_000);
        assert_eq!(config.max_connections, 10);
        assert_eq!(config.acquire_timeout_ms, 5_000);
    }

    #[test]
    fn pool_config_session_setup_sets_every_timeout() {
        let statements = super::DbPoolConfig::default().session_setup_statements();
        assert_eq!(statements.len(), 3);
        assert!(statements[0].starts_with("SET statement_timeout = 15000"));
        assert!(statements[1].starts_with("SET lock_timeout = 5000"));
        assert!(statements[2].starts_with("SET idle_in_transaction_session_timeout = 30000"));
    }

    #[test]
    fn pool_config_zero_disables_session_timeouts() {
        let config = super::DbPoolConfig {
            statement_timeout_ms: 0,
            lock_timeout_ms: 0,
            idle_in_transaction_timeout_ms: 0,
            ..super::DbPoolConfig::default()
        };
        let statements = config.session_setup_statements();
        assert_eq!(statements[0], "SET statement_timeout = 0");
        assert_eq!(statements[1], "SET lock_timeout = 0");
        assert_eq!(statements[2], "SET idle_in_transaction_session_timeout = 0");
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
                i,
                m.version
            );
            // Versions must be strictly increasing.
            assert!(
                m.version > prev_version,
                "migration[{}] version {} <= previous {}",
                i,
                m.version,
                prev_version
            );
            prev_version = m.version;
        }
    }
}
