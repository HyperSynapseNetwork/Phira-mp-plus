//! Phira-mp+ 轮次数据持久化存储。
//!
//! 生产实例将每轮游玩的 Touches/Judges 通过 PostgreSQL repository 持久化；
//! 隔离沙箱（benchmark）使用进程内模式，不访问数据库。不再使用本地
//! JSON/JSONL 文件写入。

use crate::plugin::{JudgeEventItem, TouchEventPoint};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tokio::sync::RwLock;
use tracing::info;

/// 轮次元数据
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoundMeta {
    pub round_uuid: String,
    pub chart_id: i32,
    pub chart_name: String,
    pub room_id: String,
    pub players: Vec<i32>,
    pub started_at: i64, // Unix timestamp ms
    pub finished_at: Option<i64>,
}

/// 轮次数据读取器 — 查询某轮某玩家的全部触控/判定记录
#[derive(Debug, Clone, Serialize)]
pub struct RoundPlayerData {
    pub round_uuid: String,
    pub player_id: i32,
    pub touches: Vec<TouchEventPoint>,
    pub judges: Vec<JudgeEventItem>,
}

/// 轮次存储后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoundStoreMode {
    /// 生产模式：轮次元数据持久化到 PostgreSQL。
    Postgres,
    /// 隔离模式：只维护进程内 active_rounds，不访问 PostgreSQL。
    InMemory,
}

/// 轮次数据存储管理器
///
/// 生产实例通过 PostgreSQL repository 持久化轮次元数据；隔离沙箱
/// （benchmark）使用 [`RoundStore::in_memory`]，轮次状态只存在于进程内。
pub struct RoundStore {
    /// 记录的轮次集合: round_uuid → 是否活跃（正在记录）
    active_rounds: RwLock<HashMap<String, bool>>,
    mode: RoundStoreMode,
}

/// Durable round-open boundary used by the room state machine.
///
/// Production wires [`RoundStore`] (PostgreSQL). The trait exists so the
/// room-actor state machine can be exercised with a deterministic in-memory
/// store — notably the "round open failed, revert and retry" path.
#[async_trait]
pub trait RoundStoreBackend: Send + Sync {
    async fn open_round(&self, meta: &RoundMeta) -> std::io::Result<()>;
}

#[async_trait]
impl RoundStoreBackend for RoundStore {
    async fn open_round(&self, meta: &RoundMeta) -> std::io::Result<()> {
        RoundStore::open_round(self, meta).await
    }
}

impl Default for RoundStore {
    fn default() -> Self {
        Self::new()
    }
}

impl RoundStore {
    pub fn new() -> Self {
        Self {
            active_rounds: RwLock::new(HashMap::new()),
            mode: RoundStoreMode::Postgres,
        }
    }

    /// 构造不访问 PostgreSQL 的进程内存储。
    ///
    /// 只用于隔离沙箱（benchmark）与确定性测试；生产必须使用
    /// [`RoundStore::new`]。
    pub fn in_memory() -> Self {
        Self {
            active_rounds: RwLock::new(HashMap::new()),
            mode: RoundStoreMode::InMemory,
        }
    }

    /// 是否为不访问 PostgreSQL 的内存存储。
    pub fn is_in_memory(&self) -> bool {
        self.mode == RoundStoreMode::InMemory
    }

    // ── 轮次生命周期 ──

    /// 开始记录一轮数据
    pub async fn open_round(&self, meta: &RoundMeta) -> std::io::Result<()> {
        if self.mode == RoundStoreMode::Postgres {
            let db = crate::internal_hooks::DB.get().expect("DB not initialized");
            if !db.open_round(meta).await {
                return Err(std::io::Error::other(
                    "PostgreSQL round-open transaction failed",
                ));
            }
        }
        self.active_rounds
            .write()
            .await
            .insert(meta.round_uuid.clone(), true);
        info!(
            "round store: opened round {} (chart={})",
            meta.round_uuid, meta.chart_name
        );
        Ok(())
    }

    /// 关闭一轮记录
    pub async fn close_round(&self, round_uuid: &str) -> std::io::Result<()> {
        if self.mode == RoundStoreMode::Postgres {
            let db = crate::internal_hooks::DB.get().expect("DB not initialized");
            if !db.close_round(round_uuid).await {
                return Err(std::io::Error::other(
                    "PostgreSQL round-close transaction failed",
                ));
            }
        }
        self.active_rounds
            .write()
            .await
            .insert(round_uuid.to_string(), false);
        info!("round store: closed round {round_uuid}");
        Ok(())
    }

    // ── 数据读取 ──

    /// 读取指定轮次+玩家的全部触控和判定数据
    pub async fn read_player_data(
        &self,
        round_uuid: &str,
        player_id: i32,
    ) -> Option<RoundPlayerData> {
        if self.mode == RoundStoreMode::InMemory {
            return None;
        }
        let db = crate::internal_hooks::DB.get().expect("DB not initialized");
        db.read_round_player_data(round_uuid, player_id).await
    }

    /// 列出所有已记录的轮次
    pub async fn list_rounds(&self) -> Vec<RoundMeta> {
        if self.mode == RoundStoreMode::InMemory {
            return Vec::new();
        }
        let db = crate::internal_hooks::DB.get().expect("DB not initialized");
        db.list_rounds(1000).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(round_uuid: &str) -> RoundMeta {
        RoundMeta {
            round_uuid: round_uuid.to_string(),
            chart_id: 1,
            chart_name: "sandbox".to_string(),
            room_id: "__pmp_bench_1".to_string(),
            players: vec![-100_000_000],
            started_at: 0,
            finished_at: None,
        }
    }

    /// 负对照：在未初始化全局 PostgreSQL 句柄的测试进程中，生产模式会
    /// `expect("DB not initialized")` 直接 panic；内存模式必须完整走通。
    #[tokio::test]
    async fn in_memory_round_store_never_touches_postgres() {
        let store = RoundStore::in_memory();
        assert!(store.is_in_memory());

        store.open_round(&meta("bench-round")).await.unwrap();
        assert!(store
            .read_player_data("bench-round", -100_000_000)
            .await
            .is_none());
        assert!(store.list_rounds().await.is_empty());
        store.close_round("bench-round").await.unwrap();

        assert!(!RoundStore::new().is_in_memory());
    }
}
