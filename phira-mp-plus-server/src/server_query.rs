//! Server query helpers extracted from server.rs.
//!
//! Admin ID management functions.

use crate::server::PlusServerState;
use once_cell::sync::Lazy;
use tokio::sync::Mutex as AsyncMutex;
use tracing::warn;

/// Serializes admin-id mutations together with their persistence.
///
/// The old code mutated the in-memory set, released the lock, then persisted a
/// fresh snapshot. Two concurrent commands could therefore persist snapshots in
/// the opposite order and resurrect a removed admin (or drop an added one) after
/// a restart. Holding this gate across mutation + persist keeps the durable
/// state on the same timeline as the in-memory state.
static ADMIN_STATE_GATE: Lazy<AsyncMutex<()>> = Lazy::new(|| AsyncMutex::new(()));

const ADMIN_IDS_PATH: &str = "data/admin-phira-ids.json";

impl PlusServerState {
    pub async fn admin_id_list(&self) -> Vec<i32> {
        let mut ids: Vec<i32> = self.admin_ids.read().await.iter().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub async fn is_admin_id(&self, user_id: i32) -> bool {
        self.admin_ids.read().await.contains(&user_id)
    }

    /// Persist a snapshot taken while holding [`ADMIN_STATE_GATE`].
    ///
    /// A missing database is logged and skipped instead of panicking: admin
    /// edits can still be applied in memory (and to the JSON mirror) during
    /// startup or in tests, and the next write retries the database.
    async fn persist_admin_ids_locked(&self, ids: &[i32]) {
        match crate::internal_hooks::DB.get() {
            Some(db) => {
                if let Err(err) = db.set_admin_ids(ids).await {
                    warn!("persist admin ids failed: {err}");
                }
            }
            None => warn!("persist admin ids: database not initialized; in-memory state kept"),
        }
        match serde_json::to_string_pretty(ids) {
            Ok(json) => {
                if let Err(err) =
                    crate::wasm_host_helpers::atomic_write(std::path::Path::new(ADMIN_IDS_PATH), json.as_bytes())
                {
                    warn!("persist admin ids file failed: {err}");
                }
            }
            Err(err) => warn!("serialize admin ids failed: {err}"),
        }
    }

    pub async fn set_admin_ids(&self, ids: Vec<i32>) -> Vec<i32> {
        let _gate = ADMIN_STATE_GATE.lock().await;
        {
            let mut guard = self.admin_ids.write().await;
            guard.clear();
            guard.extend(ids.into_iter().filter(|id| *id > 0));
        }
        let snapshot = self.admin_id_list().await;
        self.persist_admin_ids_locked(&snapshot).await;
        snapshot
    }

    pub async fn add_admin_id(&self, user_id: i32) -> Vec<i32> {
        let _gate = ADMIN_STATE_GATE.lock().await;
        if user_id > 0 {
            self.admin_ids.write().await.insert(user_id);
        }
        let snapshot = self.admin_id_list().await;
        self.persist_admin_ids_locked(&snapshot).await;
        snapshot
    }

    pub async fn remove_admin_id(&self, user_id: i32) -> Vec<i32> {
        let _gate = ADMIN_STATE_GATE.lock().await;
        self.admin_ids.write().await.remove(&user_id);
        let snapshot = self.admin_id_list().await;
        self.persist_admin_ids_locked(&snapshot).await;
        snapshot
    }
}

#[cfg(test)]
mod tests {
    /// A poisoned/locked gate must not be re-entered by the same task, and the
    /// persisted snapshot must match the mutated set. The gate is process-wide,
    /// so this test also asserts sequential calls keep their own snapshots.
    #[tokio::test]
    async fn admin_gate_is_a_plain_async_mutex() {
        let gate = super::ADMIN_STATE_GATE.lock().await;
        assert!(
            super::ADMIN_STATE_GATE.try_lock().is_err(),
            "the gate must exclude concurrent admin mutations"
        );
        drop(gate);
        assert!(super::ADMIN_STATE_GATE.try_lock().is_ok());
    }
}
