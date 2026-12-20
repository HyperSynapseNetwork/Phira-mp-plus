//! Server startup state recovery — legacy-artifact check, crash recovery for
//! unfinished rounds, schema validation, persistent room restoration, and
//! playtime stale session cleanup.
//!
//! PostgreSQL is the single persistence authority: every authoritative write
//! commits in a PostgreSQL transaction before its producer receives success.
//! After a server restart (planned or crash), in-memory state is empty while
//! PostgreSQL still holds data from the previous run. This module re-discovers
//! that data and reconciles the server state so that:
//!
//! 1. Schema version and database health are logged.
//! 2. Legacy local WAL/dead-letter files from a pre-PostgreSQL-authority
//!    release are detected **fail-closed**: when undrained artifacts exist,
//!    startup stops unless the operator explicitly passes `--ignore-legacy-wal`.
//! 3. Unfinished rounds (still without `finished_at`) are verified against
//!    `mp_events` for a completion event and aborted only if truly unfinished.
//! 4. Persistent empty rooms are recreated from mp_settings.
//! 5. All open playtime sessions from the previous instance are closed (with a
//!    1-hour cap on recovered playtime).
//!
//! Every step returns `Err` on failure so that `recover_state` propagates
//! the error and prevents the server from becoming ready.

use std::path::Path;
use std::sync::Arc;

use crate::db::DbManager;
use crate::persistence::legacy::{
    detect_legacy_artifacts, legacy_artifacts_error, LegacyConfiguredPaths, DEFAULT_DATA_DIR,
};
use crate::room_actor::RoomSnapshot;
use anyhow::Result;
use phira_mp_common::RoomId;
use tracing::{error, info, warn};

use super::state::PlusServerState;

/// Stages of the startup recovery sequence, logged in order as each runs.
enum RecoveryStage {
    SchemaValidation,
    LegacyArtifactCheck,
    RoundRecovery,
    RoomRestore,
    PlaytimeCleanup,
}

impl std::fmt::Display for RecoveryStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SchemaValidation => write!(f, "schema-validation"),
            Self::LegacyArtifactCheck => write!(f, "legacy-artifact-check"),
            Self::RoundRecovery => write!(f, "round-recovery"),
            Self::RoomRestore => write!(f, "room-restore"),
            Self::PlaytimeCleanup => write!(f, "playtime-cleanup"),
        }
    }
}

/// Log entry into a recovery stage.
fn log_stage(stage: &RecoveryStage) {
    info!("startup recovery: stage = {stage}");
}

/// DEC-05: a restored host must still be a current online room member.
/// Startup recovery recreates empty rooms before any client joins, so the
/// snapshot host is normally offline and the room must fall back to the system
/// host (`-1`); the first ordinary player then becomes host through the normal
/// `AddUser` path. Kept pure so the decision is unit-testable.
fn restored_room_host(host: Option<i32>, online: bool, room_member: bool) -> Option<i32> {
    host.filter(|_| online && room_member)
}

/// Run all startup recovery steps.
///
/// Must be called **after** the PostgreSQL connection is established and
/// migrations have run, but **before** accepting network connections or
/// initialising plugins that depend on a consistent state.
///
/// Failures are **fatal** — any critical recovery step that fails will
/// prevent the server from becoming ready.
pub async fn recover_state(state: &Arc<PlusServerState>, db: &DbManager) -> Result<()> {
    // ── 1. Schema version validation ────────────────────────────────────
    log_stage(&RecoveryStage::SchemaValidation);
    let schema_version = db.get_schema_version().await;
    match schema_version {
        Some(ver) => info!("startup recovery: schema version = {ver}"),
        None => {
            return Err(anyhow::anyhow!(
                "startup recovery: _pmp_schema_version table is empty or \
                 inaccessible — database may be corrupt"
            ));
        }
    }

    // ── 2. Database diagnostics ─────────────────────────────────────────
    let user_count = db.count_users().await;
    let playtime_count = db.count_playtime().await;
    info!(
        "startup recovery: database state — {} user record(s), \
         {} playtime entry(ies)",
        user_count, playtime_count,
    );

    // ── 3. Legacy WAL/dead-letter artifact check (fail-closed) ──────────
    log_stage(&RecoveryStage::LegacyArtifactCheck);
    // Releases before PostgreSQL became the single persistence authority wrote
    // uncommitted events to local WAL/dead-letter files. New releases never
    // replay those files, so undrained data must not be silently ignored:
    // startup refuses unless the operator explicitly opts in. The default data
    // layout is always scanned; custom old paths still present in the config
    // file are read too (the removed runtime keys are otherwise ignored).
    let configured_legacy_paths =
        LegacyConfiguredPaths::from_config_file(Path::new(&state.config.config_path));
    let legacy_artifacts =
        detect_legacy_artifacts(Path::new(DEFAULT_DATA_DIR), &configured_legacy_paths)
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "startup recovery: legacy WAL/dead-letter check failed (fail-closed): {error}"
                )
            })?;
    if legacy_artifacts.is_empty() {
        info!("startup recovery: no legacy WAL/dead-letter artifacts found");
    } else if state.config.ignore_legacy_wal {
        let description = legacy_artifacts
            .iter()
            .map(|artifact| artifact.describe())
            .collect::<Vec<_>>()
            .join("; ");
        warn!(
            artifacts = %description,
            "startup recovery: ignoring undrained legacy WAL/dead-letter artifacts \
             (--ignore-legacy-wal); files were neither replayed nor deleted"
        );
    } else {
        return Err(anyhow::anyhow!(
            "startup recovery: {}",
            legacy_artifacts_error(&legacy_artifacts)
        ));
    }

    // ── 4. Crash recovery: abort truly unfinished rounds ────────────────
    log_stage(&RecoveryStage::RoundRecovery);
    abort_unfinished_rounds(db).await?;

    // ── 5. Persistent empty room restoration ────────────────────────────
    log_stage(&RecoveryStage::RoomRestore);
    restore_persistent_rooms(state, db).await?;

    // ── 6. Playtime stale session cleanup ───────────────────────────────
    log_stage(&RecoveryStage::PlaytimeCleanup);
    close_all_stale_playtime_sessions(db).await?;

    Ok(())
}

/// Query unfinished rounds and abort those that are truly unfinished. A round
/// may still appear unfinished (finished_at IS NULL) after a crash; if a
/// `round.completed` event exists in mp_events we skip the abort because the
/// round actually completed.
async fn abort_unfinished_rounds(db: &DbManager) -> Result<()> {
    let unfinished = db
        .find_unfinished_rounds()
        .await
        .map_err(|e| anyhow::anyhow!("startup recovery: failed to query unfinished rounds: {e}"))?;
    let count = unfinished.len();
    if count == 0 {
        info!("startup recovery: no unfinished rounds to recover");
        return Ok(());
    }

    let mut aborted: u32 = 0;
    let mut skipped: u32 = 0;
    let mut abort_failures: u32 = 0;

    for round in &unfinished {
        // Safety check: if a round.completed event exists in mp_events then the
        // round actually completed — do NOT abort it. A database error here
        // must abort recovery (fail-closed): treating the error as "no
        // completion event" could abort a genuinely completed round.
        let has_completion = db
            .has_round_completion_event(&round.round_uuid)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "startup recovery: failed to check round.completed event for {} \
                     (fail-closed, not aborting): {e}",
                    round.round_uuid,
                )
            })?;
        if has_completion {
            warn!(
                "crash recovery: round {} has a completion event in mp_events \
                 but finished_at is NULL — skipping abort (round was completed)",
                round.round_uuid,
            );
            skipped += 1;
            continue;
        }

        warn!(
            "crash recovery: aborting unfinished round {} (room={}, \
             chart_id={}, started_at={})",
            round.round_uuid, round.room_id, round.chart_id, round.started_at,
        );
        if db.abort_round(&round.round_uuid).await {
            info!(
                "crash recovery: successfully aborted round {}",
                round.round_uuid
            );
            aborted += 1;
        } else {
            error!("crash recovery: failed to abort round {}", round.round_uuid);
            abort_failures += 1;
        }
    }

    if abort_failures > 0 {
        return Err(anyhow::anyhow!(
            "startup recovery: failed to abort {abort_failures}/{count} unfinished round(s) \
             ({aborted} aborted, {skipped} skipped due to completion event)"
        ));
    }

    if aborted > 0 {
        info!(
            "startup recovery: aborted {aborted} unfinished round(s) from \
             previous server session ({skipped} had completion events and were skipped)",
        );
    } else if skipped > 0 {
        info!(
            "startup recovery: all {skipped} unfinished round(s) had completion events — \
             none were aborted",
        );
    }

    Ok(())
}

/// Restore persistent empty rooms from mp_settings.
///
/// Reads the `persistent_rooms` key from `mp_settings` (a JSON array of room
/// IDs) and recreates each room via `state.create_empty_room()`.
///
/// Returns `Err` if `get_persistent_rooms` itself fails (indicating a database
/// problem).  Individual room creation failures are logged but do not abort the
/// step so that a single misconfigured room does not block the entire startup.
async fn restore_persistent_rooms(state: &Arc<PlusServerState>, db: &DbManager) -> Result<()> {
    let room_ids = match db.get_persistent_rooms().await {
        Ok(Some(ids)) => ids,
        Ok(None) => {
            info!("startup recovery: no persistent empty rooms to restore");
            return Ok(());
        }
        Err(e) => {
            return Err(anyhow::anyhow!(
                "startup recovery: failed to read persistent rooms from DB: {e}"
            ));
        }
    };
    info!(
        "startup recovery: restoring {} persistent empty room(s)",
        room_ids.len()
    );
    for room_id in &room_ids {
        match state.create_empty_room(room_id, None, true).await {
            Ok(_) => {
                info!("startup recovery: restored persistent room {room_id}");
                // Load the latest RoomSnapshot from mp_room_snapshots and
                // apply lock/cycle/chart/hidden state so the persistent room
                // reflects its pre-restart configuration.  A DB/parse error is
                // fail-closed (recovery aborts) rather than silently skipping
                // the snapshot restore.
                let snapshot_opt = db.get_latest_room_snapshot(room_id).await.map_err(|e| {
                    anyhow::anyhow!(
                        "startup recovery: failed to read room snapshot for {room_id} \
                             (fail-closed): {e}"
                    )
                })?;
                if let Some(payload) = snapshot_opt {
                    match serde_json::from_value::<RoomSnapshot>(payload) {
                        Ok(snapshot) => {
                            // Apply lock state
                            if let Err(e) = state
                                .room_commands
                                .set_lock(state, room_id, snapshot.locked)
                                .await
                            {
                                warn!(
                                    "startup recovery: failed to set lock for room {room_id}: {e}"
                                );
                            }
                            // Apply cycle state
                            if let Err(e) = state
                                .room_commands
                                .set_cycle(state, room_id, snapshot.cycle)
                                .await
                            {
                                warn!(
                                    "startup recovery: failed to set cycle for room {room_id}: {e}"
                                );
                            }
                            // Apply hidden state
                            if let Err(e) = state
                                .room_commands
                                .set_hidden(state, room_id, snapshot.hidden)
                                .await
                            {
                                warn!(
                                    "startup recovery: failed to set hidden for room {room_id}: {e}"
                                );
                            }
                            // Apply chart state
                            if let Some(chart_id) = snapshot.chart {
                                let chart_name = snapshot
                                    .chart_name
                                    .clone()
                                    .unwrap_or_else(|| format!("#{chart_id}"));
                                if let Err(e) = state
                                    .room_commands
                                    .set_chart(state, room_id, chart_id, &chart_name, 0, None, None)
                                    .await
                                {
                                    warn!(
                                        "startup recovery: failed to set chart for room {room_id}: {e}"
                                    );
                                }
                            }
                            // Apply host state. DEC-05: the host must be a
                            // current online room member. Startup recreation
                            // happens before any client joins, so a persisted
                            // host is offline and must NOT be restored — the
                            // room falls back to the system host (-1) and the
                            // first ordinary player becomes host after joining.
                            // Keeping an offline host would also make SetHost<Some>
                            // fail its room-membership check.
                            if let Some(host_id) = snapshot.host {
                                let host_online = state.users.read().await.contains_key(&host_id);
                                let host_is_room_member = {
                                    let room = match RoomId::try_from(room_id.clone()) {
                                        Ok(rid) => {
                                            let rooms = state.rooms.read().await;
                                            rooms.get(&rid).map(Arc::clone)
                                        }
                                        Err(_) => None,
                                    };
                                    match room {
                                        Some(room) => {
                                            room.users().await.iter().any(|user| user.id == host_id)
                                        }
                                        None => false,
                                    }
                                };
                                let recovered_host = restored_room_host(
                                    Some(host_id),
                                    host_online,
                                    host_is_room_member,
                                );
                                if let Err(e) = state
                                    .room_commands
                                    .set_host(state, room_id, recovered_host)
                                    .await
                                {
                                    warn!(
                                        "startup recovery: failed to set host for room {room_id}: {e}"
                                    );
                                } else if recovered_host.is_none() {
                                    info!(
                                        "startup recovery: host {host_id} for room {room_id} \
                                         is offline or not a room member; keeping the system \
                                         host (-1)"
                                    );
                                }
                            }
                            info!(
                                "startup recovery: applied snapshot state to room {room_id} \
                                 (locked={}, cycle={}, hidden={}, chart={:?}, host={:?})",
                                snapshot.locked,
                                snapshot.cycle,
                                snapshot.hidden,
                                snapshot.chart,
                                snapshot.host,
                            );
                        }
                        Err(e) => {
                            warn!(
                                "startup recovery: failed to parse RoomSnapshot for room {room_id}: {e}"
                            );
                        }
                    }
                } else {
                    info!(
                        "startup recovery: no snapshot found for persistent room {room_id}, \
                         using defaults"
                    );
                }
            }
            Err(e) => {
                // Fail-closed when persistent rooms are required: a
                // misconfigured/missing persistent room then blocks startup
                // instead of silently disappearing.
                if state.config.runtime.persistent_rooms_required {
                    return Err(anyhow::anyhow!(
                        "startup recovery: failed to restore required persistent room \
                         {room_id}: {e}"
                    ));
                }
                warn!("startup recovery: failed to restore persistent room {room_id}: {e}");
            }
        }
    }
    Ok(())
}

/// Close all open playtime sessions from the previous server instance.
///
/// Every `session_start` that is still set at startup belongs to a previous
/// server instance (planned shutdown or crash).  The elapsed time is accrued
/// to `total_secs` (capped at `MAX_RECOVERY_SECS` per session) and
/// `session_start` is cleared so the row is ready for the next normal
/// online/offline cycle.
///
/// Returns `Err` on database failure so that recovery is not silently skipped.
const MAX_RECOVERY_SECS: i64 = 3600; // 1 hour cap per session
async fn close_all_stale_playtime_sessions(db: &DbManager) -> Result<()> {
    let affected = db
        .close_all_stale_sessions(MAX_RECOVERY_SECS)
        .await
        .map_err(|e| anyhow::anyhow!("startup recovery: close all stale playtime sessions: {e}"))?;
    if affected > 0 {
        info!(
            "startup recovery: closed {affected} stale playtime session(s) from previous instance"
        );
    } else {
        info!("startup recovery: no stale playtime sessions to close");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::restored_room_host;

    #[test]
    fn offline_or_non_member_host_is_not_restored() {
        // DEC-05: restarting must never restore a host that is not currently
        // online inside the room; the room falls back to the system host.
        assert_eq!(restored_room_host(Some(7), false, true), None);
        assert_eq!(restored_room_host(Some(7), true, false), None);
        assert_eq!(restored_room_host(Some(7), false, false), None);
        assert_eq!(
            restored_room_host(Some(7), true, true),
            Some(7),
            "an online room member may keep the persisted host"
        );
        assert_eq!(restored_room_host(None, true, true), None);
    }
}
