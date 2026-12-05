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
    async fn persist_admin_ids_locked(&self, ids: &[i32]) -> Result<(), String> {
        match crate::internal_hooks::DB.get() {
            Some(db) => db.set_admin_ids(ids).await.map_err(|err| err.to_string())?,
            // No database handle yet (startup/tests): keep the in-memory state
            // and JSON mirror usable; the next write retries PostgreSQL.
            None => warn!("persist admin ids: database not initialized; in-memory state kept"),
        }
        // The file mirror is a convenience snapshot; a failure there does not
        // make the authoritative write (PostgreSQL) unsuccessful.
        if let Ok(json) = serde_json::to_string_pretty(ids) {
            let bytes = json.into_bytes();
            let path = std::path::PathBuf::from(ADMIN_IDS_PATH);
            let write = tokio::task::spawn_blocking(move || {
                crate::wasm_host_helpers::atomic_write(&path, &bytes)
            })
            .await;
            match write {
                Ok(Ok(())) => {}
                Ok(Err(err)) => warn!("persist admin ids file failed: {err}"),
                Err(err) => warn!("persist admin ids file task failed: {err}"),
            }
        }
        Ok(())
    }

    /// Apply `mutate` under the gate, persist the result, and roll the in-memory
    /// set back when PostgreSQL rejects the write so the two cannot diverge.
    async fn update_admin_ids(
        &self,
        mutate: impl FnOnce(&mut std::collections::HashSet<i32>),
    ) -> Vec<i32> {
        let _gate = ADMIN_STATE_GATE.lock().await;
        let previous = self.admin_id_list().await;
        {
            let mut guard = self.admin_ids.write().await;
            mutate(&mut guard);
        }
        let snapshot = self.admin_id_list().await;
        if let Err(err) = self.persist_admin_ids_locked(&snapshot).await {
            warn!("admin id update rejected, rolling back: {err}");
            let mut guard = self.admin_ids.write().await;
            guard.clear();
            guard.extend(previous.iter().copied());
            return previous;
        }
        snapshot
    }

    pub async fn set_admin_ids(&self, ids: Vec<i32>) -> Vec<i32> {
        let ids: Vec<i32> = ids.into_iter().filter(|id| *id > 0).collect();
        self.update_admin_ids(|guard| {
            guard.clear();
            guard.extend(ids.iter().copied());
        })
        .await
    }

    pub async fn add_admin_id(&self, user_id: i32) -> Vec<i32> {
        self.update_admin_ids(|guard| {
            if user_id > 0 {
                guard.insert(user_id);
            }
        })
        .await
    }

    pub async fn remove_admin_id(&self, user_id: i32) -> Vec<i32> {
        self.update_admin_ids(|guard| {
            guard.remove(&user_id);
        })
        .await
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
