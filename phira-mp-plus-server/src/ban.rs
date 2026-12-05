use crate::extensions::{ExtensionDataStore, ExtensionManager, HOST_EXTENSION_OWNER};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::net::IpAddr;
use std::sync::Arc;
use tracing::{info, warn};

#[derive(Debug, Clone, serde::Serialize)]
pub struct UserIpRecord {
    pub ip: String,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
    pub use_count: i32,
}

const BAN_STATUS_KEY: &str = "ban-status";
const BAN_REASON_KEY: &str = "ban-reason";
const BANNED_STATUS: &str = "banned";
const DEFAULT_BAN_REASON: &str = "违反服务器规则";

#[derive(Debug, Clone, Serialize)]
pub struct BanEntry {
    pub user_id: i32,
    pub reason: String,
}

/// Room ban record — bound to the room's UUID (not its name), so
/// the ban stays with that specific room instance across its lifecycle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomBanEntry {
    pub user_id: i32,
    pub reason: String,
    pub banned_at: i64,
}

const IP_BAN_KEY: &str = "ip-ban-list";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpBanEntry {
    pub ip: IpAddr,
    pub reason: String,
    pub banned_at: i64,
}

pub struct BanManager {
    extensions: Arc<ExtensionManager>,
    /// PostgreSQL authority. When set, startup loads these tables and every
    /// ban/unban writes here before updating the in-memory extension mirror.
    pool: std::sync::OnceLock<sqlx::PgPool>,
}

impl BanManager {
    pub fn new(extensions: Arc<ExtensionManager>) -> Self {
        Self {
            extensions,
            pool: std::sync::OnceLock::new(),
        }
    }

    /// Attach the authoritative PostgreSQL pool. Called once during startup;
    /// `load_from_pg` must run after this and before accepting connections.
    pub fn set_pg_pool(&self, pool: sqlx::PgPool) {
        let _ = self.pool.set(pool);
    }

    /// Load the authoritative ban tables into the extension mirror. A query
    /// failure must prevent the server from starting (fail-closed).
    pub async fn load_from_pg(&self) -> Result<(), String> {
        let Some(pool) = self.pool.get() else {
            return Ok(());
        };
        let user_bans: Vec<(i32, String)> =
            sqlx::query_as("SELECT user_id, reason FROM mp_user_bans")
                .fetch_all(pool)
                .await
                .map_err(|e| format!("load user bans: {e}"))?;
        {
            let mut store = self.extensions.store().write().await;
            // PostgreSQL is authoritative: clear the local mirror's user-ban
            // fields before applying the loaded rows so stale local bans do
            // not survive a restart.
            for data in store.user_data.values_mut() {
                if data.contains_key(BAN_STATUS_KEY) {
                    data.insert(BAN_STATUS_KEY.to_string(), String::new());
                    data.insert(BAN_REASON_KEY.to_string(), String::new());
                }
            }
            for (user_id, reason) in &user_bans {
                set_ban_record(&mut store, *user_id, BANNED_STATUS, reason)?;
            }
        }
        let ip_bans: Vec<(String, String, i64)> =
            sqlx::query_as("SELECT ip, reason, created_at FROM mp_ip_bans")
                .fetch_all(pool)
                .await
                .map_err(|e| format!("load ip bans: {e}"))?;
        let mut list = Vec::with_capacity(ip_bans.len());
        for (ip_text, reason, banned_at) in ip_bans {
            // A malformed row in the authority table must abort startup, not
            // silently unban that IP (fail-closed).
            let ip = ip_text
                .parse::<IpAddr>()
                .map_err(|e| format!("invalid IP in mp_ip_bans ({ip_text}): {e}"))?;
            list.push(IpBanEntry {
                ip,
                reason,
                banned_at,
            });
        }
        let json =
            serde_json::to_string(&list).map_err(|e| format!("serialize loaded ip bans: {e}"))?;
        self.extensions.set_global(IP_BAN_KEY, json).await?;

        let room_bans: Vec<(String, i32, String, i64)> = sqlx::query_as(
            "SELECT room_uuid, user_id, reason, created_at FROM mp_room_bans ORDER BY room_uuid",
        )
        .fetch_all(pool)
        .await
        .map_err(|e| format!("load room bans: {e}"))?;
        let mut bans_by_room: std::collections::BTreeMap<String, Vec<RoomBanEntry>> =
            std::collections::BTreeMap::new();
        for (room_uuid, user_id, reason, banned_at) in room_bans {
            bans_by_room
                .entry(room_uuid)
                .or_default()
                .push(RoomBanEntry {
                    user_id,
                    reason,
                    banned_at,
                });
        }
        for (room_uuid, entries) in bans_by_room {
            let json = serde_json::to_string(&entries)
                .map_err(|e| format!("serialize loaded room bans: {e}"))?;
            self.extensions
                .set_room_extra(&room_uuid, "blacklist", json)
                .await?;
        }

        let whitelist: Vec<(String, i32)> =
            sqlx::query_as("SELECT room_uuid, user_id FROM mp_room_whitelist ORDER BY room_uuid")
                .fetch_all(pool)
                .await
                .map_err(|e| format!("load room whitelist: {e}"))?;
        let mut whitelist_by_room: std::collections::BTreeMap<String, Vec<i32>> =
            std::collections::BTreeMap::new();
        for (room_uuid, user_id) in whitelist {
            whitelist_by_room
                .entry(room_uuid)
                .or_default()
                .push(user_id);
        }
        for (room_uuid, entries) in whitelist_by_room {
            let json = serde_json::to_string(&entries)
                .map_err(|e| format!("serialize loaded room whitelist: {e}"))?;
            self.extensions
                .set_room_extra(&room_uuid, "whitelist", json)
                .await?;
        }
        self.extensions.persist().await?;
        info!(
            user_bans = user_bans.len(),
            ip_bans = list.len(),
            "ban authority loaded from PostgreSQL"
        );
        Ok(())
    }

    pub async fn register_fields(&self) {
        let _ = self
            .extensions
            .register_user_field(
                BAN_STATUS_KEY,
                "",
                HOST_EXTENSION_OWNER,
                "封禁状态: banned 或空",
            )
            .await;
        let _ = self
            .extensions
            .register_user_field(BAN_REASON_KEY, "", HOST_EXTENSION_OWNER, "封禁原因")
            .await;
        let _ = self
            .extensions
            .register_room_field(
                "blacklist",
                "[]",
                HOST_EXTENSION_OWNER,
                "房间黑名单用户ID列表 (JSON)",
            )
            .await;
        let _ = self
            .extensions
            .register_room_field(
                "whitelist",
                "[]",
                HOST_EXTENSION_OWNER,
                "房间白名单用户ID列表 (JSON)",
            )
            .await;
        self.repair_reasons().await;
        info!("blacklist manager initialized");
    }

    // ── IP Ban ──

    pub async fn ban_ip(&self, ip: IpAddr, reason: &str) -> Result<(), String> {
        let reason = normalize_reason(reason);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let mut list = self.get_ip_ban_list_raw().await;
        if list.iter().any(|e| e.ip == ip) {
            return Err(format!("IP {ip} 已在封禁列表中"));
        }
        if let Some(pool) = self.pool.get() {
            sqlx::query(
                "INSERT INTO mp_ip_bans (ip, reason, created_at, updated_at)                  VALUES ($1, $2, $3, $3)                  ON CONFLICT (ip) DO UPDATE SET reason = EXCLUDED.reason, updated_at = EXCLUDED.updated_at",
            )
            .bind(ip.to_string())
            .bind(&reason)
            .bind(now)
            .execute(pool)
            .await
            .map_err(|e| format!("persist IP ban: {e}"))?;
        }
        list.push(IpBanEntry {
            ip,
            reason: reason.clone(),
            banned_at: now,
        });
        let json =
            serde_json::to_string(&list).map_err(|e| format!("serialize ip ban list: {e}"))?;
        self.extensions.set_global(IP_BAN_KEY, json).await?;
        self.extensions.persist().await?;
        info!(%ip, reason, "IP banned");
        Ok(())
    }

    pub async fn unban_ip(&self, ip: IpAddr) -> Result<(), String> {
        if let Some(pool) = self.pool.get() {
            sqlx::query("DELETE FROM mp_ip_bans WHERE ip = $1")
                .bind(ip.to_string())
                .execute(pool)
                .await
                .map_err(|e| format!("delete IP ban: {e}"))?;
        }
        let mut list = self.get_ip_ban_list_raw().await;
        let before = list.len();
        list.retain(|e| e.ip != ip);
        if list.len() == before {
            return Err(format!("IP {ip} 不在封禁列表中"));
        }
        let json =
            serde_json::to_string(&list).map_err(|e| format!("serialize ip ban list: {e}"))?;
        self.extensions.set_global(IP_BAN_KEY, json).await?;
        self.extensions.persist().await?;
        info!(%ip, "IP unbanned");
        Ok(())
    }

    pub async fn is_ip_banned(&self, ip: &IpAddr) -> bool {
        self.get_ip_ban_list_raw().await.iter().any(|e| &e.ip == ip)
    }

    pub async fn list_ip_bans(&self) -> Vec<IpBanEntry> {
        self.get_ip_ban_list_raw().await
    }

    /// Ban all IPs a user has ever connected from. Queries user_ip_history.
    pub async fn ban_user_ips(&self, user_id: i32, reason: &str, pool: &sqlx::PgPool) -> usize {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT DISTINCT ip FROM user_ip_history WHERE user_id = $1")
                .bind(user_id)
                .fetch_all(pool)
                .await
                .unwrap_or_default();
        let mut banned = 0usize;
        for (ip,) in &rows {
            if let Ok(addr) = ip.parse::<std::net::IpAddr>() {
                if self.ban_ip(addr, reason).await.is_ok() {
                    banned += 1;
                }
            }
        }
        banned
    }

    /// Query IPs used by a user, ordered by use_count descending.
    pub async fn user_ip_history(&self, user_id: i32, pool: &sqlx::PgPool) -> Vec<UserIpRecord> {
        sqlx::query(
            "SELECT ip, first_seen_at, last_seen_at, use_count
             FROM user_ip_history WHERE user_id = $1
             ORDER BY use_count DESC, last_seen_at DESC",
        )
        .bind(user_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
        .iter()
        .map(|row| UserIpRecord {
            ip: row.get("ip"),
            first_seen_at: row.get("first_seen_at"),
            last_seen_at: row.get("last_seen_at"),
            use_count: row.get("use_count"),
        })
        .collect()
    }

    async fn get_ip_ban_list_raw(&self) -> Vec<IpBanEntry> {
        self.extensions
            .get_global(IP_BAN_KEY)
            .await
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default()
    }

    pub async fn ban_user(&self, user_id: i32, reason: &str) -> Result<String, String> {
        let reason = normalize_reason(reason);
        if let Some(pool) = self.pool.get() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            sqlx::query(
                "INSERT INTO mp_user_bans (user_id, reason, created_at, updated_at)                  VALUES ($1, $2, $3, $3)                  ON CONFLICT (user_id) DO UPDATE SET reason = EXCLUDED.reason, updated_at = EXCLUDED.updated_at",
            )
            .bind(user_id)
            .bind(&reason)
            .bind(now)
            .execute(pool)
            .await
            .map_err(|e| format!("persist user ban: {e}"))?;
        }
        {
            let mut store = self.extensions.store().write().await;
            set_ban_record(&mut store, user_id, BANNED_STATUS, &reason)?;
        }
        self.extensions.persist().await?;
        info!(user = user_id, reason = %reason, "user banned");
        Ok(reason)
    }

    pub async fn unban_user(&self, user_id: i32) -> Result<(), String> {
        if let Some(pool) = self.pool.get() {
            sqlx::query("DELETE FROM mp_user_bans WHERE user_id = $1")
                .bind(user_id)
                .execute(pool)
                .await
                .map_err(|e| format!("delete user ban: {e}"))?;
        }
        {
            let mut store = self.extensions.store().write().await;
            set_ban_record(&mut store, user_id, "", "")?;
        }
        self.extensions.persist().await?;
        info!(user = user_id, "user unbanned");
        Ok(())
    }

    pub async fn ban_reason(&self, user_id: i32) -> Option<String> {
        let store = self.extensions.store().read().await;
        let data = store.user_data.get(&user_id)?;
        if data.get(BAN_STATUS_KEY).map(String::as_str) != Some(BANNED_STATUS) {
            return None;
        }
        Some(normalize_reason(
            data.get(BAN_REASON_KEY)
                .map(String::as_str)
                .unwrap_or_default(),
        ))
    }

    pub async fn is_banned(&self, user_id: i32) -> bool {
        self.ban_reason(user_id).await.is_some()
    }

    pub async fn get_ban_reason(&self, user_id: i32) -> String {
        self.ban_reason(user_id)
            .await
            .unwrap_or_else(|| DEFAULT_BAN_REASON.to_string())
    }

    pub async fn list_banned(&self) -> Vec<BanEntry> {
        let store = self.extensions.store().read().await;
        let mut result = store
            .user_data
            .iter()
            .filter(|(_, data)| data.get(BAN_STATUS_KEY).map(String::as_str) == Some(BANNED_STATUS))
            .map(|(&user_id, data)| BanEntry {
                user_id,
                reason: normalize_reason(
                    data.get(BAN_REASON_KEY)
                        .map(String::as_str)
                        .unwrap_or_default(),
                ),
            })
            .collect::<Vec<_>>();
        result.sort_unstable_by_key(|entry| entry.user_id);
        result
    }

    /// Ban a user from a specific room (by UUID).
    /// Reason defaults to "违规行为" when empty.
    pub async fn room_ban_user(
        &self,
        room_uuid: &str,
        user_id: i32,
        reason: &str,
    ) -> Result<(), String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let reason = if reason.is_empty() {
            "违规行为".to_string()
        } else {
            normalize_reason(reason)
        };
        let mut list = self.get_room_ban_list_raw(room_uuid).await;
        let entry = RoomBanEntry {
            user_id,
            reason: reason.clone(),
            banned_at: now,
        };
        // Check if already banned
        if list.iter().any(|e| e.user_id == user_id) {
            // Update reason
            if let Some(e) = list.iter_mut().find(|e| e.user_id == user_id) {
                e.reason = reason.clone();
                e.banned_at = now;
            }
        } else {
            list.push(entry);
        }
        if let Some(pool) = self.pool.get() {
            sqlx::query(
                "INSERT INTO mp_room_bans (room_uuid, user_id, reason, created_at, updated_at) \
                 VALUES ($1, $2, $3, $4, $4) \
                 ON CONFLICT (room_uuid, user_id) DO UPDATE SET \
                   reason = EXCLUDED.reason, updated_at = EXCLUDED.updated_at",
            )
            .bind(room_uuid)
            .bind(user_id)
            .bind(&reason)
            .bind(now)
            .execute(pool)
            .await
            .map_err(|e| format!("persist room ban: {e}"))?;
        }
        let json = serde_json::to_string(&list).map_err(|e| format!("serialize blacklist: {e}"))?;
        self.extensions
            .set_room_extra(room_uuid, "blacklist", json)
            .await?;
        self.extensions.persist().await?;
        Ok(())
    }

    pub async fn room_unban_user(&self, room_uuid: &str, user_id: i32) -> Result<(), String> {
        if let Some(pool) = self.pool.get() {
            sqlx::query("DELETE FROM mp_room_bans WHERE room_uuid = $1 AND user_id = $2")
                .bind(room_uuid)
                .bind(user_id)
                .execute(pool)
                .await
                .map_err(|e| format!("delete room ban: {e}"))?;
        }
        let mut list = self.get_room_ban_list_raw(room_uuid).await;
        let before = list.len();
        list.retain(|e| e.user_id != user_id);
        if list.len() == before {
            return Err(format!("用户 {} 不在房间黑名单中", user_id));
        }
        let json = serde_json::to_string(&list).map_err(|e| format!("serialize blacklist: {e}"))?;
        self.extensions
            .set_room_extra(room_uuid, "blacklist", json)
            .await?;
        self.extensions.persist().await?;
        Ok(())
    }

    pub async fn is_room_banned(&self, room_uuid: &str, user_id: i32) -> bool {
        self.get_room_ban_list_raw(room_uuid)
            .await
            .iter()
            .any(|e| e.user_id == user_id)
    }

    pub async fn list_room_bans(&self, room_uuid: &str) -> Vec<RoomBanEntry> {
        self.get_room_ban_list_raw(room_uuid).await
    }

    async fn get_room_ban_list_raw(&self, room_uuid: &str) -> Vec<RoomBanEntry> {
        self.extensions
            .get_room_extra(room_uuid, "blacklist")
            .await
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default()
    }

    // ── Room Whitelist（允许名单：非空时仅名单内用户 + 房主/管理员可加入）──

    /// 读取房间白名单用户 ID 列表。
    pub async fn room_whitelist(&self, room_uuid: &str) -> Vec<i32> {
        self.extensions
            .get_room_extra(room_uuid, "whitelist")
            .await
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default()
    }

    /// 将用户加入房间白名单。
    pub async fn whitelist_add_user(&self, room_uuid: &str, user_id: i32) -> Result<(), String> {
        let mut list = self.room_whitelist(room_uuid).await;
        if list.contains(&user_id) {
            return Err(format!("用户 {user_id} 已在房间白名单中"));
        }
        if let Some(pool) = self.pool.get() {
            sqlx::query(
                "INSERT INTO mp_room_whitelist (room_uuid, user_id, created_at) \
                 VALUES ($1, $2, $3) ON CONFLICT (room_uuid, user_id) DO NOTHING",
            )
            .bind(room_uuid)
            .bind(user_id)
            .bind(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0),
            )
            .execute(pool)
            .await
            .map_err(|e| format!("persist room whitelist: {e}"))?;
        }
        list.push(user_id);
        let json = serde_json::to_string(&list).map_err(|e| format!("serialize whitelist: {e}"))?;
        self.extensions
            .set_room_extra(room_uuid, "whitelist", json)
            .await?;
        self.extensions.persist().await?;
        Ok(())
    }

    /// 将用户移出房间白名单。
    pub async fn whitelist_remove_user(&self, room_uuid: &str, user_id: i32) -> Result<(), String> {
        let mut list = self.room_whitelist(room_uuid).await;
        let before = list.len();
        list.retain(|&id| id != user_id);
        if list.len() == before {
            return Err(format!("用户 {user_id} 不在房间白名单中"));
        }
        if let Some(pool) = self.pool.get() {
            sqlx::query("DELETE FROM mp_room_whitelist WHERE room_uuid = $1 AND user_id = $2")
                .bind(room_uuid)
                .bind(user_id)
                .execute(pool)
                .await
                .map_err(|e| format!("delete room whitelist: {e}"))?;
        }
        let json = serde_json::to_string(&list).map_err(|e| format!("serialize whitelist: {e}"))?;
        self.extensions
            .set_room_extra(room_uuid, "whitelist", json)
            .await?;
        self.extensions.persist().await?;
        Ok(())
    }

    /// 清空房间白名单（恢复开放）。
    pub async fn clear_room_whitelist(&self, room_uuid: &str) -> Result<(), String> {
        if let Some(pool) = self.pool.get() {
            sqlx::query("DELETE FROM mp_room_whitelist WHERE room_uuid = $1")
                .bind(room_uuid)
                .execute(pool)
                .await
                .map_err(|e| format!("clear room whitelist: {e}"))?;
        }
        self.extensions
            .set_room_extra(room_uuid, "whitelist", "[]".to_string())
            .await?;
        self.extensions.persist().await?;
        Ok(())
    }

    /// 白名单是否允许该用户加入：白名单为空（开放）或包含该用户 → 允许。
    pub async fn is_room_whitelisted(&self, room_uuid: &str, user_id: i32) -> bool {
        let list = self.room_whitelist(room_uuid).await;
        list.is_empty() || list.contains(&user_id)
    }

    async fn repair_reasons(&self) {
        let repaired = {
            let mut store = self.extensions.store().write().await;
            let mut repaired = 0usize;
            for data in store.user_data.values_mut() {
                if data.get(BAN_STATUS_KEY).map(String::as_str) != Some(BANNED_STATUS) {
                    continue;
                }
                let reason = normalize_reason(
                    data.get(BAN_REASON_KEY)
                        .map(String::as_str)
                        .unwrap_or_default(),
                );
                if data.get(BAN_REASON_KEY).map(String::as_str) != Some(reason.as_str()) {
                    data.insert(BAN_REASON_KEY.to_string(), reason);
                    repaired += 1;
                }
            }
            repaired
        };

        if repaired > 0 {
            if let Err(err) = self.extensions.persist().await {
                warn!(repaired, %err, "failed to persist repaired ban reasons");
            } else {
                info!(repaired, "repaired ban reasons");
            }
        }
    }
}

fn set_ban_record(
    store: &mut ExtensionDataStore,
    user_id: i32,
    status: &str,
    reason: &str,
) -> Result<(), String> {
    for key in [BAN_STATUS_KEY, BAN_REASON_KEY] {
        if !store.fields.contains_key(key) {
            return Err(format!("field '{}' is not registered", key));
        }
    }

    let data = store.user_data.entry(user_id).or_default();
    data.insert(BAN_REASON_KEY.to_string(), reason.to_string());
    data.insert(BAN_STATUS_KEY.to_string(), status.to_string());
    Ok(())
}

fn normalize_reason(reason: &str) -> String {
    let mut normalized = String::with_capacity(reason.len());
    let mut pending_space = false;

    for ch in reason.trim().chars() {
        if ch.is_control() {
            pending_space = true;
            continue;
        }
        if pending_space
            && !normalized.is_empty()
            && !normalized.chars().last().is_some_and(char::is_whitespace)
        {
            normalized.push(' ');
        }
        pending_space = false;
        normalized.push(ch);
    }

    let normalized = normalized.trim();
    if normalized.is_empty() {
        DEFAULT_BAN_REASON.to_string()
    } else {
        normalized.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_reason, DEFAULT_BAN_REASON};

    #[test]
    fn normalizes_empty_reason() {
        assert_eq!(normalize_reason(" \t\n "), DEFAULT_BAN_REASON);
    }

    #[test]
    fn strips_control_characters_without_hiding_text() {
        assert_eq!(normalize_reason("  spam\nlinks\u{7}  "), "spam links");
    }
}
