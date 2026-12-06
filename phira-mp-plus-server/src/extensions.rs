//! Phira-mp+ 扩展数据系统
//!
//! 允许插件注册额外的用户数据和房间数据字段。
//! 其他插件和CLI命令可以通过此系统查询这些扩展数据。

use crate::persistence::PersistenceWorker;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use tokio::sync::RwLock;
use tracing::warn;

/// Maximum number of entries in the auth cache. When exceeded, the oldest
/// entries (by cached_at) are evicted on each insertion. This prevents
/// unbounded growth from distinct tokens authenticating over time.
const MAX_AUTH_CACHE_ENTRIES: usize = 4096;

/// Owner name used by the built-in server for fields that plugins must not
/// overwrite (ban status/reason, room black/white lists, ...).
pub(crate) const HOST_EXTENSION_OWNER: &str = "mp";

/// Registry prefix for room fields. The registry uses `room:<key>` keys while
/// per-room values are stored under the bare `<key>` in `room_data`.
const ROOM_FIELD_PREFIX: &str = "room:";

fn room_field_registry_key(key: &str) -> String {
    format!("{ROOM_FIELD_PREFIX}{key}")
}

fn room_field_data_key(field_key: &str) -> Option<&str> {
    field_key.strip_prefix(ROOM_FIELD_PREFIX)
}

/// Who is writing extension data.
///
/// Host internals (ban manager, built-in features) may update reserved
/// fields; external plugins are limited to fields they are allowed to write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionWriteOrigin<'a> {
    /// Server internals.
    Host,
    /// An external plugin, identified by its stable plugin name.
    Plugin(&'a str),
}

impl ExtensionWriteOrigin<'_> {
    fn is_host(self) -> bool {
        matches!(self, Self::Host)
    }

    fn writer_name(self) -> String {
        match self {
            Self::Host => HOST_EXTENSION_OWNER.to_string(),
            Self::Plugin(name) => name.to_string(),
        }
    }
}

/// 扩展字段注册信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionField {
    /// 字段键名
    pub key: String,
    /// 默认值
    pub default_value: String,
    /// 注册该字段的插件名
    pub registered_by: String,
    /// 描述
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthCacheEntry {
    pub user_id: i32,
    pub name: String,
    pub language: String,
    pub cached_at: i64,
}

/// 扩展数据存储
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ExtensionDataStore {
    /// 字段注册表
    #[serde(skip)]
    pub fields: HashMap<String, ExtensionField>,
    /// 用户扩展数据: user_id -> (key -> value)
    pub user_data: HashMap<i32, HashMap<String, String>>,
    /// 房间扩展数据: room_id -> (key -> value)
    pub room_data: HashMap<String, HashMap<String, String>>,
    /// 认证缓存 (token_hash -> 用户信息)，持久化以在重启后恢复
    #[serde(default)]
    pub auth_cache: HashMap<String, AuthCacheEntry>,
    /// 全局扩展数据（key -> value），用于 IP 封禁等跨用户/跨房间设置
    #[serde(default)]
    pub global_data: HashMap<String, String>,
    /// 全局键的归属（key -> owner），由宿主写入时登记；用于阻止插件
    /// 覆盖宿主保留的全局数据。
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub global_owners: HashMap<String, String>,
}

impl ExtensionDataStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册用户扩展字段
    pub fn register_user_field(
        &mut self,
        key: &str,
        default_value: &str,
        registered_by: &str,
        description: &str,
    ) -> Result<(), String> {
        if self.fields.contains_key(key) {
            return Err(format!("field '{}' already registered", key));
        }
        self.fields.insert(
            key.to_string(),
            ExtensionField {
                key: key.to_string(),
                default_value: default_value.to_string(),
                registered_by: registered_by.to_string(),
                description: description.to_string(),
            },
        );
        Ok(())
    }

    /// 注册房间扩展字段
    pub fn register_room_field(
        &mut self,
        key: &str,
        default_value: &str,
        registered_by: &str,
        description: &str,
    ) -> Result<(), String> {
        // Room fields use the same registry but prefixed. Values are stored
        // under the bare key; see `room_field_data_key`.
        let room_key = room_field_registry_key(key);
        self.register_user_field(&room_key, default_value, registered_by, description)
    }

    /// 获取用户扩展数据
    pub fn get_user_extra(&self, user_id: i32, key: &str) -> Option<&String> {
        self.user_data.get(&user_id)?.get(key)
    }

    /// 设置用户扩展数据（宿主内部写入）。
    pub fn set_user_extra(&mut self, user_id: i32, key: &str, value: String) -> Result<(), String> {
        self.set_user_extra_as(ExtensionWriteOrigin::Host, user_id, key, value)
    }

    /// 以指定来源设置用户扩展数据。
    ///
    /// 由宿主注册（`registered_by == "mp"`）的字段只允许宿主写入；
    /// 外部插件写入会返回错误，而不是静默覆盖封禁状态等保留数据。
    pub fn set_user_extra_as(
        &mut self,
        origin: ExtensionWriteOrigin<'_>,
        user_id: i32,
        key: &str,
        value: String,
    ) -> Result<(), String> {
        let field = self
            .fields
            .get(key)
            .ok_or_else(|| format!("field '{}' is not registered", key))?;
        if !origin.is_host() && field.registered_by == HOST_EXTENSION_OWNER {
            return Err(format!(
                "field '{}' is reserved by the host and cannot be written by plugin '{}'",
                key,
                origin.writer_name()
            ));
        }
        self.user_data
            .entry(user_id)
            .or_default()
            .insert(key.to_string(), value);
        Ok(())
    }

    /// 获取房间扩展数据
    pub fn get_room_extra(&self, room_id: &str, key: &str) -> Option<&String> {
        self.room_data.get(room_id)?.get(key)
    }

    /// 设置房间扩展数据（宿主内部写入）。
    pub fn set_room_extra(
        &mut self,
        room_id: &str,
        key: &str,
        value: String,
    ) -> Result<(), String> {
        self.set_room_extra_as(ExtensionWriteOrigin::Host, room_id, key, value)
    }

    /// 以指定来源设置房间扩展数据。
    ///
    /// 与用户字段相同，宿主注册的房间字段（如 `blacklist`/`whitelist`）
    /// 不接受外部插件写入。
    pub fn set_room_extra_as(
        &mut self,
        origin: ExtensionWriteOrigin<'_>,
        room_id: &str,
        key: &str,
        value: String,
    ) -> Result<(), String> {
        let field_key = room_field_registry_key(key);
        let field = self
            .fields
            .get(&field_key)
            .ok_or_else(|| format!("room field '{}' is not registered", key))?;
        if !origin.is_host() && field.registered_by == HOST_EXTENSION_OWNER {
            return Err(format!(
                "room field '{}' is reserved by the host and cannot be written by plugin '{}'",
                key,
                origin.writer_name()
            ));
        }
        self.room_data
            .entry(room_id.to_string())
            .or_default()
            .insert(key.to_string(), value);
        Ok(())
    }

    /// 列出所有注册的用户字段
    pub fn list_registered_fields(&self) -> Vec<String> {
        self.fields
            .keys()
            .filter(|k| !k.starts_with("room:"))
            .cloned()
            .collect()
    }

    /// 列出所有注册的房间字段
    pub fn list_registered_room_fields(&self) -> Vec<String> {
        self.fields
            .keys()
            .filter_map(|k| room_field_data_key(k))
            .map(str::to_string)
            .collect()
    }

    /// 获取全局扩展数据
    pub fn get_global(&self, key: &str) -> Option<&String> {
        self.global_data.get(key)
    }

    /// 设置全局扩展数据（宿主内部写入）。
    pub fn set_global(&mut self, key: &str, value: String) -> Result<(), String> {
        self.set_global_as(ExtensionWriteOrigin::Host, key, value)
    }

    /// 以指定来源设置全局扩展数据。
    ///
    /// 宿主写入过的全局键会被登记为宿主所有，外部插件之后不能覆盖；
    /// 未登记的键仍允许插件按自身命名空间写入。
    pub fn set_global_as(
        &mut self,
        origin: ExtensionWriteOrigin<'_>,
        key: &str,
        value: String,
    ) -> Result<(), String> {
        let host_reserved = self
            .global_owners
            .get(key)
            .is_some_and(|owner| owner == HOST_EXTENSION_OWNER);
        if !origin.is_host() && host_reserved {
            return Err(format!(
                "global extension '{}' is reserved by the host and cannot be written by plugin '{}'",
                key,
                origin.writer_name()
            ));
        }
        if origin.is_host() {
            self.global_owners
                .insert(key.to_string(), HOST_EXTENSION_OWNER.to_string());
        }
        self.global_data.insert(key.to_string(), value);
        Ok(())
    }

    /// 清理用户数据（用户断开时）
    pub fn cleanup_user(&mut self, user_id: i32) {
        self.user_data.remove(&user_id);
    }

    /// 清理房间数据（房间解散时）
    pub fn cleanup_room(&mut self, room_id: &str) {
        self.room_data.remove(room_id);
    }

    /// 移除指定插件注册的所有扩展字段及其数据。
    /// 返回被移除的字段名列表。
    ///
    /// 宿主字段（`registered_by == "mp"`）永远不会被插件卸载删除。
    pub fn remove_fields_by_plugin(&mut self, plugin_name: &str) -> Vec<String> {
        if plugin_name == HOST_EXTENSION_OWNER {
            return Vec::new();
        }
        let keys: Vec<String> = self
            .fields
            .iter()
            .filter(|(_, f)| f.registered_by == plugin_name)
            .map(|(k, _)| k.clone())
            .collect();
        for key in &keys {
            self.fields.remove(key);
            // User fields are stored under their registry key. Room fields
            // are stored under the bare key in `room_data`, so the registry
            // prefix must be stripped before removing the value.
            for user_data in self.user_data.values_mut() {
                user_data.remove(key);
            }
            if let Some(data_key) = room_field_data_key(key) {
                for room_data in self.room_data.values_mut() {
                    room_data.remove(data_key);
                }
            }
        }
        keys
    }
}

/// 扩展数据管理器（线程安全）
pub struct ExtensionManager {
    store: Arc<RwLock<ExtensionDataStore>>,
    persist_path: Option<String>,
    /// Optional reference to PersistenceWorker for extension persistence.
    persistence_worker: RwLock<Option<Weak<PersistenceWorker>>>,
}

impl ExtensionManager {
    pub fn new(persist_path: Option<String>) -> Self {
        let store = if let Some(ref path) = persist_path {
            std::fs::read_to_string(path)
                .ok()
                .and_then(|content| serde_json::from_str(&content).ok())
                .unwrap_or_default()
        } else {
            ExtensionDataStore::new()
        };

        Self {
            store: Arc::new(RwLock::new(store)),
            persist_path,
            persistence_worker: RwLock::new(None),
        }
    }

    pub fn new_in_memory() -> Self {
        Self::new(None)
    }

    /// Attach a PersistenceWorker for extension persistence.
    pub async fn set_persistence_worker(&self, worker: &Arc<PersistenceWorker>) {
        *self.persistence_worker.write().await = Some(Arc::downgrade(worker));
    }

    /// 获取底层存储的引用
    pub fn store(&self) -> &Arc<RwLock<ExtensionDataStore>> {
        &self.store
    }

    /// 持久化数据到磁盘，并在启用 PostgreSQL 时同步写入统一事件流。
    pub async fn persist(&self) -> Result<(), String> {
        let data = self.store.read().await;
        let value = serde_json::to_value(&*data).map_err(|e| format!("serialize: {}", e))?;
        if let Some(ref path) = self.persist_path {
            let json =
                serde_json::to_string_pretty(&value).map_err(|e| format!("serialize: {}", e))?;
            std::fs::write(path, json).map_err(|e| format!("write: {}", e))?;
        }
        self.enqueue_event("extensions.snapshot", value, None, None)
            .await;
        Ok(())
    }

    // === 便捷方法 ===

    pub async fn register_user_field(
        &self,
        key: &str,
        default_value: &str,
        registered_by: &str,
        description: &str,
    ) -> Result<(), String> {
        let result = self.store.write().await.register_user_field(
            key,
            default_value,
            registered_by,
            description,
        );
        if result.is_ok() {
            self.enqueue_event(
                "extensions.user_field.register",
                serde_json::json!({
                    "key": key,
                    "default_value": default_value,
                    "registered_by": registered_by,
                    "description": description,
                }),
                None,
                None,
            )
            .await;
        }
        result
    }

    pub async fn register_room_field(
        &self,
        key: &str,
        default_value: &str,
        registered_by: &str,
        description: &str,
    ) -> Result<(), String> {
        let result = self.store.write().await.register_room_field(
            key,
            default_value,
            registered_by,
            description,
        );
        if result.is_ok() {
            self.enqueue_event(
                "extensions.room_field.register",
                serde_json::json!({
                    "key": key,
                    "default_value": default_value,
                    "registered_by": registered_by,
                    "description": description,
                }),
                None,
                None,
            )
            .await;
        }
        result
    }

    /// Enqueue a persistence event via the PersistenceWorker.
    /// The worker handles retries, dead-letter journal, and WAL-based crash recovery.
    async fn enqueue_event(
        &self,
        kind: &str,
        mut payload: serde_json::Value,
        user_id: Option<i32>,
        _room_id: Option<String>,
    ) {
        // Include user_id in payload for pipeline extraction if not already set
        if let Some(uid) = user_id {
            if payload.get("user_id").is_none() {
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("user_id".to_string(), serde_json::json!(uid));
                }
            }
        }
        let payload_arc = Arc::new(payload.clone());
        let worker_event = crate::persistence::message::PersistenceEvent::ServerEvent {
            kind: kind.to_string(),
            payload: payload_arc,
        };
        if let Some(worker) = self
            .persistence_worker
            .read()
            .await
            .as_ref()
            .and_then(|w| w.upgrade())
        {
            if worker.enqueue(worker_event).await.is_err() {
                warn!("enqueue_event: worker enqueue failed");
            }
        }
    }

    pub async fn get_user_extra(&self, user_id: i32, key: &str) -> Option<String> {
        self.store
            .read()
            .await
            .get_user_extra(user_id, key)
            .cloned()
    }

    /// 宿主内部写入用户扩展数据。
    pub async fn set_user_extra(
        &self,
        user_id: i32,
        key: &str,
        value: String,
    ) -> Result<(), String> {
        self.set_user_extra_as(ExtensionWriteOrigin::Host, user_id, key, value)
            .await
    }

    /// 外部插件写入用户扩展数据。
    ///
    /// 宿主保留字段（封禁状态等）会返回错误。
    pub async fn set_user_extra_for_plugin(
        &self,
        plugin: &str,
        user_id: i32,
        key: &str,
        value: String,
    ) -> Result<(), String> {
        self.set_user_extra_as(ExtensionWriteOrigin::Plugin(plugin), user_id, key, value)
            .await
    }

    async fn set_user_extra_as(
        &self,
        origin: ExtensionWriteOrigin<'_>,
        user_id: i32,
        key: &str,
        value: String,
    ) -> Result<(), String> {
        let key_owned = key.to_string();
        let result =
            self.store
                .write()
                .await
                .set_user_extra_as(origin, user_id, key, value.clone());
        if result.is_ok() {
            self.enqueue_event(
                "extensions.user.set",
                serde_json::json!({
                    "user_id": user_id,
                    "key": key_owned,
                    "value": value,
                }),
                Some(user_id),
                None,
            )
            .await;
        }
        result
    }

    pub async fn get_room_extra(&self, room_id: &str, key: &str) -> Option<String> {
        self.store
            .read()
            .await
            .get_room_extra(room_id, key)
            .cloned()
    }

    /// 宿主内部写入房间扩展数据。
    pub async fn set_room_extra(
        &self,
        room_id: &str,
        key: &str,
        value: String,
    ) -> Result<(), String> {
        self.set_room_extra_as(ExtensionWriteOrigin::Host, room_id, key, value)
            .await
    }

    /// 外部插件写入房间扩展数据。
    ///
    /// 宿主保留字段（房间黑/白名单等）会返回错误。
    pub async fn set_room_extra_for_plugin(
        &self,
        plugin: &str,
        room_id: &str,
        key: &str,
        value: String,
    ) -> Result<(), String> {
        self.set_room_extra_as(ExtensionWriteOrigin::Plugin(plugin), room_id, key, value)
            .await
    }

    async fn set_room_extra_as(
        &self,
        origin: ExtensionWriteOrigin<'_>,
        room_id: &str,
        key: &str,
        value: String,
    ) -> Result<(), String> {
        let room_owned = room_id.to_string();
        let key_owned = key.to_string();
        let result =
            self.store
                .write()
                .await
                .set_room_extra_as(origin, room_id, key, value.clone());
        if result.is_ok() {
            self.enqueue_event(
                "extensions.room.set",
                serde_json::json!({
                    "room_id": room_owned.clone(),
                    "key": key_owned,
                    "value": value,
                }),
                None,
                Some(room_owned),
            )
            .await;
        }
        result
    }

    pub async fn get_global(&self, key: &str) -> Option<String> {
        self.store.read().await.get_global(key).cloned()
    }

    /// 宿主内部写入全局扩展数据。
    pub async fn set_global(&self, key: &str, value: String) -> Result<(), String> {
        self.set_global_as(ExtensionWriteOrigin::Host, key, value)
            .await
    }

    /// 外部插件写入全局扩展数据。
    ///
    /// 宿主登记过的全局键（如 IP 封禁列表）会返回错误。
    pub async fn set_global_for_plugin(
        &self,
        plugin: &str,
        key: &str,
        value: String,
    ) -> Result<(), String> {
        self.set_global_as(ExtensionWriteOrigin::Plugin(plugin), key, value)
            .await
    }

    async fn set_global_as(
        &self,
        origin: ExtensionWriteOrigin<'_>,
        key: &str,
        value: String,
    ) -> Result<(), String> {
        self.store.write().await.set_global_as(origin, key, value)
    }

    pub async fn list_user_fields(&self) -> Vec<String> {
        self.store.read().await.list_registered_fields()
    }

    pub async fn list_room_fields(&self) -> Vec<String> {
        self.store.read().await.list_registered_room_fields()
    }

    /// 移除指定插件注册的所有扩展字段及其数据。
    /// 返回被移除的字段名列表。
    pub async fn remove_fields_by_plugin(&self, plugin_name: &str) -> Vec<String> {
        self.store
            .write()
            .await
            .remove_fields_by_plugin(plugin_name)
    }

    // ── 认证缓存持久化 ──

    pub async fn get_auth_cache(&self) -> HashMap<String, AuthCacheEntry> {
        self.store.read().await.auth_cache.clone()
    }

    pub async fn set_auth_cache(&self, cache: HashMap<String, AuthCacheEntry>) {
        self.store.write().await.auth_cache = cache;
    }

    /// 更新认证缓存（不会立即写盘 — 由外部定期 persist）
    /// SHA256 hex hash of auth token, used as cache key.
    pub fn token_hash(token: &str) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(token.as_bytes()))
    }

    pub async fn update_auth_cache(&self, token_hash: String, entry: AuthCacheEntry) {
        let mut guard = self.store.write().await;
        guard.auth_cache.insert(token_hash, entry);
        // Evict oldest entries when the cache exceeds the configured maximum.
        // This prevents unbounded growth from distinct tokens authenticating
        // over time. We evict the entries with the oldest cached_at timestamps.
        if guard.auth_cache.len() > MAX_AUTH_CACHE_ENTRIES {
            let excess = guard.auth_cache.len() - MAX_AUTH_CACHE_ENTRIES;
            let mut entries: Vec<(String, i64)> = guard
                .auth_cache
                .iter()
                .map(|(k, v)| (k.clone(), v.cached_at))
                .collect();
            entries.sort_by_key(|(_, ts)| *ts);
            for (key, _) in entries.iter().take(excess) {
                guard.auth_cache.remove(key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with_fields() -> ExtensionDataStore {
        let mut store = ExtensionDataStore::new();
        store
            .register_user_field("ban-status", "", HOST_EXTENSION_OWNER, "host ban status")
            .unwrap();
        store
            .register_user_field("ban-reason", "", HOST_EXTENSION_OWNER, "host ban reason")
            .unwrap();
        store
            .register_user_field("note", "", "other-plugin", "plugin field")
            .unwrap();
        store
            .register_room_field(
                "blacklist",
                "[]",
                HOST_EXTENSION_OWNER,
                "host room ban list",
            )
            .unwrap();
        store
            .register_room_field("theme", "", "other-plugin", "plugin room field")
            .unwrap();
        store
    }

    #[test]
    fn plugin_cannot_write_host_user_field() {
        let mut store = store_with_fields();
        let error = store
            .set_user_extra_as(
                ExtensionWriteOrigin::Plugin("evil"),
                7,
                "ban-status",
                "banned".to_string(),
            )
            .expect_err("plugin must not write a host-owned user field");
        assert!(error.contains("reserved by the host"), "{error}");
        assert_eq!(store.get_user_extra(7, "ban-status"), None);
    }

    #[test]
    fn host_can_write_reserved_user_fields() {
        let mut store = store_with_fields();
        store
            .set_user_extra_as(
                ExtensionWriteOrigin::Host,
                7,
                "ban-status",
                "banned".to_string(),
            )
            .expect("host writes are allowed");
        assert_eq!(
            store.get_user_extra(7, "ban-status").map(String::as_str),
            Some("banned")
        );
    }

    #[test]
    fn plugin_can_write_unreserved_user_fields() {
        let mut store = store_with_fields();
        store
            .set_user_extra_as(
                ExtensionWriteOrigin::Plugin("other-plugin"),
                7,
                "note",
                "hello".to_string(),
            )
            .expect("non-host fields stay plugin-writable");
        assert_eq!(
            store.get_user_extra(7, "note").map(String::as_str),
            Some("hello")
        );
    }

    #[test]
    fn plugin_cannot_write_host_room_field() {
        let mut store = store_with_fields();
        let error = store
            .set_room_extra_as(
                ExtensionWriteOrigin::Plugin("evil"),
                "room-1",
                "blacklist",
                "[]".to_string(),
            )
            .expect_err("plugin must not write a host-owned room field");
        assert!(error.contains("reserved by the host"), "{error}");
        assert_eq!(store.get_room_extra("room-1", "blacklist"), None);
    }

    #[test]
    fn host_can_write_reserved_room_fields() {
        let mut store = store_with_fields();
        store
            .set_room_extra_as(
                ExtensionWriteOrigin::Host,
                "room-1",
                "blacklist",
                "[1]".to_string(),
            )
            .expect("host writes are allowed");
        assert_eq!(
            store
                .get_room_extra("room-1", "blacklist")
                .map(String::as_str),
            Some("[1]")
        );
    }

    #[test]
    fn plugin_can_write_unreserved_room_fields() {
        let mut store = store_with_fields();
        store
            .set_room_extra_as(
                ExtensionWriteOrigin::Plugin("other-plugin"),
                "room-1",
                "theme",
                "dark".to_string(),
            )
            .expect("non-host room fields stay plugin-writable");
        assert_eq!(
            store.get_room_extra("room-1", "theme").map(String::as_str),
            Some("dark")
        );
    }

    #[test]
    fn host_owned_global_is_not_plugin_writable() {
        let mut store = ExtensionDataStore::new();
        store
            .set_global_as(ExtensionWriteOrigin::Host, "ip-ban-list", "[]".to_string())
            .expect("host writes are allowed");
        let error = store
            .set_global_as(
                ExtensionWriteOrigin::Plugin("evil"),
                "ip-ban-list",
                "[{\"ip\":\"127.0.0.1\"}]".to_string(),
            )
            .expect_err("plugin must not overwrite a host-owned global");
        assert!(error.contains("reserved by the host"), "{error}");
        assert_eq!(
            store.get_global("ip-ban-list").map(String::as_str),
            Some("[]")
        );
    }

    #[test]
    fn plugin_can_write_unowned_global() {
        let mut store = ExtensionDataStore::new();
        store
            .set_global_as(
                ExtensionWriteOrigin::Plugin("other-plugin"),
                "other-plugin.cursor",
                "1".to_string(),
            )
            .expect("unowned globals stay plugin-writable");
        assert_eq!(
            store.get_global("other-plugin.cursor").map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn host_fields_are_never_removed_by_plugin_unload() {
        let mut store = store_with_fields();
        assert!(store
            .remove_fields_by_plugin(HOST_EXTENSION_OWNER)
            .is_empty());
        assert!(store.fields.contains_key("ban-status"));
        assert!(store.fields.contains_key("room:blacklist"));

        let removed = store.remove_fields_by_plugin("other-plugin");
        assert_eq!(removed.len(), 2);
        assert!(store.fields.contains_key("ban-status"));
    }

    #[test]
    fn plugin_unload_removes_room_values_but_keeps_host_room_values() {
        let mut store = store_with_fields();
        store
            .set_room_extra_as(
                ExtensionWriteOrigin::Plugin("other-plugin"),
                "room-1",
                "theme",
                "dark".to_string(),
            )
            .expect("plugin room field is writable");
        store
            .set_room_extra("room-1", "blacklist", "[7]".to_string())
            .expect("host room field is writable");

        let removed = store.remove_fields_by_plugin("other-plugin");
        assert!(removed.contains(&"room:theme".to_string()), "{removed:?}");

        assert_eq!(
            store.get_room_extra("room-1", "theme"),
            None,
            "unloading a plugin must remove its room values"
        );
        assert_eq!(
            store
                .get_room_extra("room-1", "blacklist")
                .map(String::as_str),
            Some("[7]"),
            "host room fields must survive plugin unload"
        );
        assert!(store.fields.contains_key("room:blacklist"));
        assert!(!store.fields.contains_key("room:theme"));
    }

    #[tokio::test]
    async fn manager_unload_clears_plugin_room_values_but_keeps_host_values() {
        let manager = ExtensionManager::new_in_memory();
        manager
            .register_room_field("theme", "", "other-plugin", "plugin room field")
            .await
            .unwrap();
        manager
            .register_room_field("blacklist", "[]", HOST_EXTENSION_OWNER, "host ban list")
            .await
            .unwrap();
        manager
            .set_room_extra_for_plugin("other-plugin", "room-1", "theme", "dark".to_string())
            .await
            .expect("plugin room field is writable");
        manager
            .set_room_extra("room-1", "blacklist", "[7]".to_string())
            .await
            .expect("host room field is writable");

        let removed = manager.remove_fields_by_plugin("other-plugin").await;
        assert!(removed.contains(&"room:theme".to_string()), "{removed:?}");
        assert_eq!(manager.get_room_extra("room-1", "theme").await, None);
        assert_eq!(
            manager
                .get_room_extra("room-1", "blacklist")
                .await
                .as_deref(),
            Some("[7]")
        );
    }

    #[tokio::test]
    async fn manager_plugin_path_rejects_reserved_user_field() {
        let manager = ExtensionManager::new_in_memory();
        manager
            .register_user_field("ban-status", "", HOST_EXTENSION_OWNER, "host field")
            .await
            .unwrap();

        let error = manager
            .set_user_extra_for_plugin("evil", 1, "ban-status", "banned".to_string())
            .await
            .expect_err("plugin-facing manager path must reject reserved fields");
        assert!(error.contains("reserved by the host"), "{error}");
        assert_eq!(manager.get_user_extra(1, "ban-status").await, None);

        manager
            .set_user_extra(1, "ban-status", "banned".to_string())
            .await
            .expect("internal manager path must still write reserved fields");
        assert_eq!(
            manager.get_user_extra(1, "ban-status").await.as_deref(),
            Some("banned")
        );
    }
}
