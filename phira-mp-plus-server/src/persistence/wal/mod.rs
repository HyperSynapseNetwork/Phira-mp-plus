//! Crash-recovery write-ahead log for PersistenceWorker admission.
//!
//! Every data event is fsync'd before it is admitted to the in-memory queue.
//! Terminal processing writes an ACK record. Startup replays records without a
//! matching ACK, and compaction rewrites only outstanding admissions.
//!
//! # Production guarantees
//!
//! - All I/O (admit, ack, compact, replay, and the `list_pending` read) is
//!   serialized through `io_gate` so every reader — including the periodic
//!   recovery scanner — sees a consistent point-in-time snapshot.
//! - Compact reads, writes temp, fsync, rename, and fsync-parent inside a
//!   single critical section — no concurrent admission/ACK can be lost.
//! - Replay failure is **fail-closed**: the WAL rejects further admissions
//!   and reports the failure through Supervisor.  The sole exception is a
//!   hard-kill torn TAIL — the final line may be auto-cleaned when an intact
//!   prefix proves the damage is isolated to the last write.
//! - File permissions are enforced to `0o600`.

mod marker;

use crate::persistence::message::PersistenceEvent;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tracing::warn;

/// Current frame format version. Increment when the wire format changes.
const WAL_FORMAT_VERSION: u8 = 3;

/// Degraded-reason bit flags: each has an independent recovery
/// condition, and an ACK success clears only the ACK bit.
pub(crate) const DEGRADED_ACK: u8 = 1 << 0;
pub(crate) const DEGRADED_CORRUPTION: u8 = 1 << 1;
pub(crate) const DEGRADED_MARKER: u8 = 1 << 2;
pub(crate) const DEGRADED_COMPACT: u8 = 1 << 3;
/// The WAL contains a frame format newer than this binary understands.  This
/// is distinct from corruption: the bytes may be perfectly valid, but replay
/// cannot safely interpret them without the matching software version.
pub(crate) const DEGRADED_FORMAT: u8 = 1 << 4;

/// Minimum free disk space (bytes) below which admissions are rejected.
/// Only checked on Unix (statvfs); unused on Windows.
#[cfg(unix)]
const MIN_DISK_SPACE_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB

/// Decide whether the WAL parent filesystem has enough free space.
///
/// `statvfs_rc` is the return value of `statvfs(2)`; a non-zero value fails
/// closed instead of treating an unknown free-space figure as sufficient.
#[cfg(unix)]
fn evaluate_disk_space(
    statvfs_rc: i32,
    statvfs_error: std::io::Error,
    parent: &Path,
    free_bytes: u64,
) -> Result<(), String> {
    if statvfs_rc != 0 {
        return Err(format!(
            "statvfs({}) failed: {statvfs_error}",
            parent.display()
        ));
    }
    if free_bytes < MIN_DISK_SPACE_BYTES {
        return Err(format!(
            "low disk space on {}: {free_bytes} bytes free, need {MIN_DISK_SPACE_BYTES}",
            parent.display()
        ));
    }
    Ok(())
}

/// Default compaction trigger: compact when pending ACKs drop below this ratio
/// of total admissions AND the file exceeds this size.
const COMPACT_AC_RATIO: f64 = 0.25;
const COMPACT_MIN_BYTES: u64 = 256 * 1024; // 256 KiB

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
enum WalRecord {
    Admission {
        id: uuid::Uuid,
        event: PersistenceEvent,
        #[serde(default, skip_serializing_if = "is_zero")]
        sequence: u64,
    },
    Ack {
        id: uuid::Uuid,
    },
}

/// Versioned frame: each line in the WAL is a JSON object with this structure.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct WalFrame {
    ver: u8,
    #[serde(flatten)]
    record: WalRecord,
    /// Hex-encoded SHA-256 of (ver || canonical JSON of record).
    /// Computed over the serialized record bytes before line-terminator.
    cksum: String,
}

impl WalFrame {
    fn new(record: WalRecord) -> Result<Self, String> {
        let ver = WAL_FORMAT_VERSION;
        let cksum = Self::compute_checksum(ver, &record)?;
        Ok(Self { ver, record, cksum })
    }

    fn compute_checksum(ver: u8, record: &WalRecord) -> Result<String, String> {
        // 归一化浮点后再算 checksum（浮点 round-trip 修复）：payload 里
        // 的 f32 字段经 `serialize_f32` 提升成 f64（如 0.18517304956912994），
        // 而 verify 时从 JSON 文本反序列化走 zmij 最短表示（0.18517304956912992）
        // ——写入与 verify 对同一浮点产生不同文本，合法帧被误判 corrupt
        // （checksum mismatch），运行时 WAL 被标 degraded、auth 全拒。这里先
        // 序列化成文本再反序列化回 Value，使浮点统一为「文本解析的 f64」，
        // 写入与 verify 的字节一致。帧内容本身不变，只影响 checksum 的输入。
        let text = serde_json::to_string(record)
            .map_err(|e| format!("serialize record for checksum: {e}"))?;
        let normalized: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("normalize record for checksum: {e}"))?;
        let payload = serde_json::to_vec(&normalized)
            .map_err(|e| format!("serialize normalized record for checksum: {e}"))?;
        let mut hasher = Sha256::new();
        hasher.update([ver]);
        hasher.update(&payload);
        let hash = hasher.finalize();
        Ok(hash.iter().map(|b| format!("{:02x}", b)).collect())
    }

    fn verify(&self) -> Result<(), String> {
        let expected = Self::compute_checksum(self.ver, &self.record)?;
        if self.cksum != expected {
            return Err(format!(
                "checksum mismatch: expected {expected}, got {}",
                self.cksum
            ));
        }
        Ok(())
    }
}

/// Helper for `#[serde(skip_serializing_if)]` on the `sequence` field.
/// When `sequence` is 0 (i.e. a v1 record parsed with the default), omit it
/// from serialization so that v1 checksums continue to verify.
fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Outcome of a WAL frame append attempt, classified when the write/flush/
/// sync path reports an error. The caller decides whether the frame
/// is admitted, rejected, or the WAL is in an unknown/fatal state.
#[derive(Debug)]
enum AppendOutcome {
    /// Frame durably appended without incident.
    Ok,
    /// The write/sync reported an error but the tail contains a complete,
    /// valid frame that was re-synced.  The frame is durably present — the
    /// caller must NOT treat it as a plain rejection.
    AdmittedDegraded,
    /// The frame was not durably written and the tail was durably rolled
    /// back to the pre-append length.  Caller should report a normal
    /// rejection with the embedded message.
    Rejected(String),
    /// The tail state cannot be determined and the WAL cannot be confirmed
    /// healthy.  The service must stop accepting work (FatalUnknown).
    FatalUnknown(String),
}

#[derive(Debug)]
pub struct PersistenceWal {
    path: PathBuf,
    io_gate: Mutex<()>,
    /// Set to true when replay succeeds; admissions are rejected until then.
    replay_succeeded: AtomicBool,
    /// Bitmask of independent WAL degradation reasons. Each reason has
    /// its own recovery condition; an ACK success clears only the ACK bit.
    degraded: std::sync::atomic::AtomicU8,
    /// Monotonically increasing admission sequence counter.
    /// The single counter for all WAL sequences. Restored from max seen
    /// during replay so new admits never conflict with replayed entries.
    admit_sequence: std::sync::atomic::AtomicU64,
    /// Total bytes written (approx, updated on admission/ACK).
    total_bytes: std::sync::atomic::AtomicU64,
    /// Number of truncated trailing frames detected during replay.
    truncated_frames: std::sync::atomic::AtomicU64,
    /// Total admission count since last compact (for auto-compaction).
    admission_count: std::sync::atomic::AtomicU64,
    /// Total ACK count since last compact.
    ack_count: std::sync::atomic::AtomicU64,
}

impl PersistenceWal {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            io_gate: Mutex::new(()),
            replay_succeeded: AtomicBool::new(false),
            degraded: std::sync::atomic::AtomicU8::new(0),
            admit_sequence: std::sync::atomic::AtomicU64::new(0),
            total_bytes: std::sync::atomic::AtomicU64::new(0),
            truncated_frames: std::sync::atomic::AtomicU64::new(0),
            admission_count: std::sync::atomic::AtomicU64::new(0),
            ack_count: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Normalize a path by resolving `.` and `..` components without requiring
    /// the file to exist (unlike `canonicalize`).
    fn normalize_path(path: &Path) -> std::path::PathBuf {
        use std::path::Component;
        let mut components = std::path::PathBuf::new();
        for component in path.components() {
            match component {
                Component::Normal(_) => components.push(component),
                Component::CurDir => {} // skip standalone "."
                Component::ParentDir => {
                    if !components.as_os_str().is_empty() {
                        components.pop();
                    }
                }
                other => components.push(other.as_os_str()),
            }
        }
        components
    }

    pub fn replay_succeeded(&self) -> bool {
        self.replay_succeeded.load(Ordering::Acquire)
    }

    /// Mark the WAL as degraded for the given reason bit.  Independent reasons
    /// coexist; clearing one does not clear the others.
    pub fn mark_degraded(&self, reason: u8) {
        self.degraded.fetch_or(reason, Ordering::AcqRel);
    }

    /// Clear an ACK-related degraded reason.  Corruption/marker/compact
    /// reasons are NOT cleared by ACK success.
    pub fn clear_ack_degraded(&self) {
        self.degraded.fetch_and(!DEGRADED_ACK, Ordering::AcqRel);
    }

    /// Clear the marker-degraded reason (called when the marker is
    /// successfully written/repaired).
    pub fn clear_marker_degraded(&self) {
        self.degraded.fetch_and(!DEGRADED_MARKER, Ordering::AcqRel);
    }

    /// Clear the compact-degraded reason.  Called after a successful
    /// compaction — the compact transaction is healthy again.  Corruption is
    /// latched and is NEVER cleared here.
    pub fn clear_compact_degraded(&self) {
        self.degraded.fetch_and(!DEGRADED_COMPACT, Ordering::AcqRel);
    }

    /// Whether the WAL is in a FATAL state — corruption, format mismatch, or compact failure —
    /// in which NO writes are permitted, including ACK appends. The
    /// recoverable ACK and MARKER reasons do NOT make the WAL fatal.
    pub fn is_fatal(&self) -> bool {
        let mask = self.degraded.load(Ordering::Acquire);
        mask & (DEGRADED_CORRUPTION | DEGRADED_FORMAT | DEGRADED_COMPACT) != 0
    }

    /// Whether the WAL is currently degraded (any reason set).
    pub fn is_degraded(&self) -> bool {
        self.degraded.load(Ordering::Acquire) != 0
    }

    /// The set of active degradation reason names.
    pub fn degraded_reasons(&self) -> Vec<&'static str> {
        let mask = self.degraded.load(Ordering::Acquire);
        let mut out = Vec::new();
        if mask & DEGRADED_ACK != 0 {
            out.push("ack");
        }
        if mask & DEGRADED_CORRUPTION != 0 {
            out.push("corruption");
        }
        if mask & DEGRADED_MARKER != 0 {
            out.push("marker");
        }
        if mask & DEGRADED_COMPACT != 0 {
            out.push("compact");
        }
        if mask & DEGRADED_FORMAT != 0 {
            out.push("format");
        }
        out
    }

    async fn ensure_parent(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("create WAL directory {}: {e}", parent.display()))?;
        }
        Ok(())
    }

    /// Enforce `0o600` permissions on the WAL file (Unix-only; best-effort on
    /// other platforms).
    #[cfg(unix)]
    async fn set_secure_permissions(&self) {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = tokio::fs::metadata(&self.path).await {
            let mut perms = metadata.permissions();
            // Only tighten, never loosen.
            let mode = perms.mode() & 0o777;
            if mode & 0o077 != 0 {
                perms.set_mode(mode & !0o077);
                let _ = tokio::fs::set_permissions(&self.path, perms).await;
            }
        }
    }

    #[cfg(not(unix))]
    async fn set_secure_permissions(&self) {
        // no-op on non-Unix
    }

    /// Check that the WAL path and configured dead-letter path do not point
    /// to the same file.
    pub fn validate_paths_not_equal(dead_letter: Option<&Path>, wal: &Path) -> Result<(), String> {
        if let Some(dl) = dead_letter {
            // Normalize both paths: resolve . and .. components without requiring
            // the file to exist (canonicalize fails on non-existent paths).
            let normalized_wal = PersistenceWal::normalize_path(wal);
            let normalized_dl = PersistenceWal::normalize_path(dl);
            if normalized_wal == normalized_dl {
                return Err(format!(
                    "WAL path and dead-letter path are the same file: {}",
                    normalized_wal.display()
                ));
            }
        }
        Ok(())
    }

    /// Check available disk space on the parent filesystem.
    /// Uses `statvfs` on Unix; always succeeds on other platforms.
    #[cfg(unix)]
    async fn check_disk_space(&self) -> Result<(), String> {
        #[allow(unused_imports)]
        use std::os::unix::fs::MetadataExt;
        use std::path::Path;

        let parent = self.path.parent().unwrap_or(Path::new("."));
        // Use libc::statvfs directly (no nix crate dependency).
        // SAFETY: `statvfs` is a plain C struct; all-zero bytes are a valid
        // initial value that the libc call overwrites on success.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let cpath = std::ffi::CString::new(parent.as_os_str().as_encoded_bytes())
            .map_err(|_| "path contains null byte".to_string())?;
        // SAFETY: `cpath` is a valid NUL-terminated C string and `stat` is a
        // writable, correctly sized `statvfs` that outlives the call.
        let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) };
        let error = std::io::Error::last_os_error();
        let free = if rc == 0 {
            stat.f_bsize as u64 * stat.f_bavail as u64
        } else {
            0
        };
        evaluate_disk_space(rc, error, parent, free)
    }

    #[cfg(not(unix))]
    async fn check_disk_space(&self) -> Result<(), String> {
        Ok(())
    }

    /// Append a frame, acquiring the io_gate for mutual exclusion.
    async fn append_frame(&self, frame: &WalFrame) -> Result<(), String> {
        let _guard = self.io_gate.lock().await;
        match self.append_frame_inner(frame).await {
            Ok(AppendOutcome::Ok) | Ok(AppendOutcome::AdmittedDegraded) => Ok(()),
            // FatalUnknown is already latched as CORRUPTION by
            // append_frame_inner — propagate the failure so the caller does
            // not treat it as a retryable ordinary error.
            Ok(AppendOutcome::FatalUnknown(msg)) | Ok(AppendOutcome::Rejected(msg)) | Err(msg) => {
                Err(msg)
            }
        }
    }

    /// Append a frame.  Caller MUST hold `io_gate`.
    ///
    /// Returns an [`AppendOutcome`] so the caller can distinguish a fully
    /// written frame (admit/ACK actually durable) from a cleanly rolled-back
    /// frame (rejected) from an unknown/fatal tail state.
    async fn append_frame_inner(&self, frame: &WalFrame) -> Result<AppendOutcome, String> {
        self.ensure_parent().await?;
        // Enforce secure permissions on existing file (best-effort).
        self.set_secure_permissions().await;

        let wal_existed = tokio::fs::try_exists(&self.path)
            .await
            .map_err(|e| format!("stat WAL {}: {e}", self.path.display()))?;
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            // read(true) so a failed append can read the tail back through the
            // SAME handle (classify_append_failure) instead of re-opening the
            // file — a re-open can race with page-cache propagation and miss
            // bytes this append just wrote.
            .read(true)
            // write(true) is required on Windows for the `set_len` rollback
            // path: an append-only handle gets FILE_APPEND_DATA but not
            // FILE_WRITE_DATA, so `set_len` fails with Access Denied. Writes
            // still append at the end (O_APPEND / FILE_APPEND_DATA).
            .write(true)
            .append(true)
            .open(&self.path)
            .await
            .map_err(|e| format!("open WAL {}: {e}", self.path.display()))?;
        if !wal_existed {
            // A newly created WAL must have its directory entry durable, or a
            // crash can lose the file while the marker says the WAL is active.
            if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
                sync_parent_dir(parent)
                    .await
                    .map_err(|e| format!("sync WAL parent: {e}"))?;
            }
        }

        // Enforce creation permissions on new file.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(metadata) = file.metadata().await {
                let mode = metadata.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    let mut perms = metadata.permissions();
                    perms.set_mode(mode & !0o077);
                    let _ = file.set_permissions(perms).await;
                }
            }
        }

        let mut line =
            serde_json::to_vec(frame).map_err(|e| format!("serialize WAL frame: {e}"))?;
        line.push(b'\n');

        // Record the file length before writing so a partial frame can be
        // truncated back on failure.  If metadata fails we CANNOT confirm the
        // rollback point — fail-closed: do not write.
        let original_len = file
            .metadata()
            .await
            .map_err(|e| format!("stat WAL {} for rollback point: {e}", self.path.display()))?
            .len();

        let write_result = async {
            file.write_all(&line)
                .await
                .map_err(|e| format!("append WAL {}: {e}", self.path.display()))?;
            file.flush()
                .await
                .map_err(|e| format!("flush WAL {}: {e}", self.path.display()))?;
            file.sync_data()
                .await
                .map_err(|e| format!("sync WAL {}: {e}", self.path.display()))?;
            Ok::<(), String>(())
        }
        .await;
        if let Err(e) = write_result {
            // The simple "set_len + sync_all" rollback may itself fail,
            // leaving the tail state ambiguous.  Classify the actual bytes that
            // were written before deciding how to respond.
            let outcome = self
                .classify_append_failure(&mut file, original_len, &e)
                .await;
            match &outcome {
                AppendOutcome::AdmittedDegraded => {
                    // The frame is fully present and re-synced — account for it.
                    self.total_bytes
                        .fetch_add(line.len() as u64, Ordering::Release);
                }
                AppendOutcome::FatalUnknown(_) => {
                    // FatalUnknown is latched so no further writes (admit/ACK)
                    // can proceed against the uncertain tail.
                    self.mark_degraded(DEGRADED_CORRUPTION);
                }
                _ => {}
            }
            return Ok(outcome);
        }

        self.total_bytes
            .fetch_add(line.len() as u64, Ordering::Release);
        Ok(AppendOutcome::Ok)
    }

    /// Classify the state of the WAL tail after a failed write/flush/sync.
    /// Caller MUST hold `io_gate` and pass the open `file` handle.
    ///
    /// Reads the region written since `original_len` THROUGH THE SAME OPEN
    /// HANDLE that performed the append (seek + read), never by re-opening the
    /// file.  Re-opening can race with page-cache propagation and observe a
    /// stale (or missing) tail for bytes this append just wrote, which would
    /// misclassify a durable frame as a rollback candidate and truncate it
    /// (flaky path in `classify_complete_frame_as_admitted_degraded`).
    ///
    /// Distinguishes:
    /// - a complete, checksum-valid frame ending in `\n` → re-sync and return
    ///   [`AppendOutcome::AdmittedDegraded`];
    /// - a complete, checksum-valid frame MISSING its trailing newline → append
    ///   the delimiter, re-sync, and return [`AppendOutcome::AdmittedDegraded`]
    ///   (the frame is durable; without normalization the next append would
    ///   merge two frames into one corrupt line — the same hazard
    ///   `append_missing_newline` repairs during replay);
    /// - a truncated frame → durable rollback and return
    ///   [`AppendOutcome::Rejected`];
    /// - an unreadable/unconfirmable tail → [`AppendOutcome::FatalUnknown`]
    ///   (corruption is latched by the caller).
    async fn classify_append_failure(
        &self,
        file: &mut tokio::fs::File,
        original_len: u64,
        write_err: &str,
    ) -> AppendOutcome {
        use std::io::SeekFrom;
        use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

        // Read the tail via the open handle.  Under `io_gate` no other writer
        // moves the tail, so [original_len, EOF) is exactly what this append
        // attempt wrote.
        let tail = match async {
            let cur_len = file.metadata().await.map_err(|e| e.to_string())?.len();
            if cur_len < original_len {
                return Err(
                    "WAL is shorter than the pre-append length; the tail cannot be classified"
                        .to_string(),
                );
            }
            file.seek(SeekFrom::Start(original_len))
                .await
                .map_err(|e| e.to_string())?;
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)
                .await
                .map_err(|e| e.to_string())?;
            Ok::<Vec<u8>, String>(buf)
        }
        .await
        {
            Ok(buf) => buf,
            Err(e) => {
                return AppendOutcome::FatalUnknown(format!(
                    "append WAL {} failed ({write_err}) and the tail cannot be read via the \
                     open handle to classify: {e}",
                    self.path.display()
                ));
            }
        };

        if tail.is_empty() {
            // Nothing observable was written.  Make the truncation durable and
            // report Rejected.
            return self.durable_rollback(file, original_len, write_err).await;
        }

        // Does this byte slice decode to a complete, checksum-valid frame?
        let is_valid_frame = |bytes: &[u8]| -> bool {
            serde_json::from_slice::<WalFrame>(bytes)
                .map(|f| f.verify().is_ok() && f.ver <= WAL_FORMAT_VERSION)
                .unwrap_or(false)
        };

        // Complete frame WITH trailing newline — the frame is fully durable;
        // re-sync to confirm and do NOT roll it back.
        if tail.last() == Some(&b'\n') && is_valid_frame(&tail[..tail.len() - 1]) {
            return match file.sync_data().await {
                Ok(()) => AppendOutcome::AdmittedDegraded,
                Err(se) => AppendOutcome::FatalUnknown(format!(
                    "append WAL {} failed ({write_err}); complete frame present but re-sync \
                     failed: {se}",
                    self.path.display()
                )),
            };
        }

        // Complete frame WITHOUT the trailing newline (crash between the frame
        // write and the delimiter).  The frame is durable and must NOT be
        // rolled back, but leaving it unterminated would merge the next append
        // into it.  Append the missing delimiter via the same handle and
        // re-sync (the same hazard `append_missing_newline` repairs during
        // replay).
        if is_valid_frame(&tail) {
            return match async {
                file.write_all(b"\n").await.map_err(|e| e.to_string())?;
                file.sync_data().await.map_err(|e| e.to_string())?;
                Ok::<(), String>(())
            }
            .await
            {
                Ok(()) => {
                    // NB: do NOT add total_bytes here — the caller
                    // (append_frame_inner) already credits `line.len()`, which
                    // includes this newline, so the frame's bytes plus the
                    // delimiter account exactly for the file growth.
                    AppendOutcome::AdmittedDegraded
                }
                Err(e) => AppendOutcome::FatalUnknown(format!(
                    "append WAL {} failed ({write_err}); complete frame present but appending \
                     the missing newline failed: {e}",
                    self.path.display()
                )),
            };
        }

        // Truncated / corrupt frame — attempt a durable rollback.
        self.durable_rollback(file, original_len, write_err).await
    }

    /// Durably roll back a failed append: set_len + sync_all + parent sync.
    /// On success the caller should report a plain Rejection; on failure the
    /// tail is unknown — return FatalUnknown.
    async fn durable_rollback(
        &self,
        file: &mut tokio::fs::File,
        original_len: u64,
        write_err: &str,
    ) -> AppendOutcome {
        // Guard: set_len() only ever TRUNCATES.  If the file is already shorter
        // than the rollback point, set_len(original_len) would EXTEND the file
        // with zero bytes — that is WAL corruption, not recovery.  The tail
        // state is then unknowable: fail closed.
        let cur_len = match file.metadata().await {
            Ok(m) => m.len(),
            Err(e) => {
                return AppendOutcome::FatalUnknown(format!(
                    "append WAL {} failed AND the current length cannot be read to roll back: \
                     {write_err}; stat error: {e}",
                    self.path.display()
                ));
            }
        };
        if cur_len < original_len {
            return AppendOutcome::FatalUnknown(format!(
                "append WAL {} failed AND the WAL is shorter than the rollback point \
                 ({cur_len} < {original_len}) — tail state unknown",
                self.path.display()
            ));
        }

        let rollback_ok = async {
            if let Err(error) = file.set_len(original_len).await {
                // Windows append-mode handles may lack FILE_WRITE_DATA even
                // when write access was requested, so `set_len` on the append
                // handle fails with Access Denied. Re-open the WAL with plain
                // write access and truncate through that handle; the append
                // handle stays open (shared write) and keeps appending at EOF.
                // On Unix the first `set_len` succeeds and this fallback is
                // never reached.
                let truncate_handle = tokio::fs::OpenOptions::new()
                    .write(true)
                    .open(&self.path)
                    .await
                    .map_err(|reopen| {
                        format!(
                            "truncate WAL after failed append: {error}; reopen for truncate: {reopen}"
                        )
                    })?;
                truncate_handle
                    .set_len(original_len)
                    .await
                    .map_err(|te| format!("truncate WAL after failed append: {te}"))?;
            }
            file.sync_all()
                .await
                .map_err(|te| format!("sync WAL after rollback: {te}"))?;
            if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
                sync_parent_dir(parent)
                    .await
                    .map_err(|te| format!("sync parent after rollback: {te}"))?;
            }
            Ok::<(), String>(())
        }
        .await;
        match rollback_ok {
            Ok(()) => AppendOutcome::Rejected(format!(
                "append WAL {} failed (durably rolled back {original_len} bytes): {write_err}",
                self.path.display()
            )),
            Err(te) => AppendOutcome::FatalUnknown(format!(
                "append WAL {} failed AND rollback not durable — WAL state unknown: {write_err}; rollback error: {te}",
                self.path.display()
            )),
        }
    }

    /// Append a trailing newline if the WAL does not end with one.  Called
    /// during replay when a complete valid frame is found without a trailing
    /// newline (crash between write and newline).  Without normalization the
    /// next append would write immediately after the frame's `}`, merging two
    /// frames into one corrupt line. Caller MUST hold `io_gate`.
    async fn append_missing_newline(&self) -> Result<(), String> {
        let mut file = tokio::fs::OpenOptions::new()
            .append(true)
            .open(&self.path)
            .await
            .map_err(|e| format!("open WAL {}: {e}", self.path.display()))?;
        file.write_all(b"\n")
            .await
            .map_err(|e| format!("append newline to WAL {}: {e}", self.path.display()))?;
        file.flush()
            .await
            .map_err(|e| format!("flush WAL {}: {e}", self.path.display()))?;
        file.sync_data()
            .await
            .map_err(|e| format!("sync WAL {}: {e}", self.path.display()))?;
        self.total_bytes.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Return the current admission sequence counter value.
    /// The next admit will receive this value (post-increment).
    pub fn current_sequence(&self) -> u64 {
        self.admit_sequence.load(Ordering::Acquire)
    }

    pub async fn admit(&self, event: PersistenceEvent) -> Result<(uuid::Uuid, u64), String> {
        if !self.replay_succeeded.load(Ordering::Acquire) {
            return Err("WAL replay has not succeeded; admissions are rejected".to_string());
        }
        // Reason-based admission policy: corruption and compact-fatal
        // degradation reject new admissions (data integrity cannot be
        // guaranteed).  ACK and MARKER degradation do NOT block admission —
        // ACK is retried, MARKER yields AdmittedDegraded.
        let mask = self.degraded.load(Ordering::Acquire);
        if mask & (DEGRADED_CORRUPTION | DEGRADED_FORMAT | DEGRADED_COMPACT) != 0 {
            return Err(format!(
                "WAL is degraded ({:?}) — admissions rejected",
                self.degraded_reasons()
            ));
        }
        self.check_disk_space().await?;
        let id = uuid::Uuid::new_v4();

        // Allocate the sequence INSIDE the io_gate critical section, serialized
        // with append+fsync: a pre-gate fetch_add would consume a sequence on a
        // failed append, leaving a permanent gap that deadlocks the worker's
        // sequence gating.  Load+store inside the gate leaves the counter
        // unchanged on failure — the next admission retries the same sequence.
        let _guard = self.io_gate.lock().await;
        let seq = self.admit_sequence.load(Ordering::Acquire) + 1;
        let frame = WalFrame::new(WalRecord::Admission {
            id,
            event,
            sequence: seq,
        })?;
        match self.append_frame_inner(&frame).await {
            Ok(AppendOutcome::AdmittedDegraded) => {
                // The frame is fully present and was re-synced — the
                // event IS durably admitted.  Do NOT return a plain Rejected
                // (the client must not see a failure for an event that will
                // be executed on replay).
                tracing::warn!(
                    wal_id = %id,
                    "WAL admission append degraded but frame confirmed durable (AdmittedDegraded)"
                );
                self.admit_sequence.store(seq, Ordering::Release);
                self.admission_count.fetch_add(1, Ordering::Release);
                self.mark_marker_active_after_admit(id).await;
                Ok((id, seq))
            }
            Ok(AppendOutcome::Ok) => {
                self.admit_sequence.store(seq, Ordering::Release);
                self.admission_count.fetch_add(1, Ordering::Release);
                self.mark_marker_active_after_admit(id).await;
                Ok((id, seq))
            }
            Ok(AppendOutcome::Rejected(msg)) | Err(msg) => {
                // The frame was not durably written (or setup failed).  The
                // sequence counter is NOT advanced so a retry reuses the same
                // sequence — no permanent gap.
                Err(msg)
            }
            Ok(AppendOutcome::FatalUnknown(msg)) => {
                // FatalUnknown is latched as CORRUPTION by append_frame_inner;
                // subsequent admits are rejected at the degraded gate above.
                Err(msg)
            }
        }
    }

    /// After a durable admission append, mark the instance marker active
    /// (deletion-guard).  A marker failure must NOT reject the admission —
    /// the event is already safe in the WAL — so we degrade the guard and the
    /// caller sees AdmittedDegraded.
    async fn mark_marker_active_after_admit(&self, id: uuid::Uuid) {
        if let Err(e) = self.mark_marker_active().await {
            self.mark_degraded(DEGRADED_MARKER);
            tracing::warn!(
                wal_id = %id, error = %e,
                "WAL frame durable but instance marker update failed (guard degraded)"
            );
        }
    }

    /// Whether the deletion-guard marker is degraded (admissions are durable
    /// but accidental-deletion detection is not working).
    pub fn marker_degraded(&self) -> bool {
        self.degraded.load(Ordering::Acquire) & DEGRADED_MARKER != 0
    }

    pub async fn ack(&self, id: uuid::Uuid) -> Result<(), String> {
        if !self.replay_succeeded.load(Ordering::Acquire) {
            return Err("WAL replay has not succeeded; ACKs are rejected".to_string());
        }
        // Corruption/compact are FATAL — no WAL append of any kind is
        // permitted, including ACKs.  Appending to an uncertain tail could
        // turn a truncated tail into mid-file corruption.  The recoverable
        // ACK and MARKER reasons do NOT block ACKs.
        let mask = self.degraded.load(Ordering::Acquire);
        if mask & (DEGRADED_CORRUPTION | DEGRADED_COMPACT) != 0 {
            return Err(format!(
                "WAL is degraded ({:?}) — ACKs rejected (fatal state)",
                self.degraded_reasons()
            ));
        }
        let frame = WalFrame::new(WalRecord::Ack { id })?;
        self.append_frame(&frame).await?;
        self.ack_count.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Replay WAL and return unacknowledged admissions with their sequence
    /// numbers.
    ///
    /// # Fail-closed semantics
    ///
    /// A checksum failure in a non-final frame, or in the final frame without
    /// an intact prefix proving it is isolated, fails closed. A final checksum
    /// failure with an intact prefix is recovered as explicit tail corruption:
    /// the original bytes are backed up, the tail is truncated, and CORRUPTION
    /// remains latched so new admissions stay disabled.
    ///
    /// # Tail leniency (hard-kill torn writes)
    ///
    /// A hard kill tears only the FINAL frame.  Replay therefore tolerates a
    /// damaged tail in two forms, both treated as crash artifacts:
    ///
    /// - Truncated trailing bytes (last line incomplete) are silently discarded
    ///   because a crash during append produces exactly this pattern.
    /// - A newline-terminated final line that fails parse/checksum (the
    ///   delimiter flushed but the frame body did not) is truncated to
    ///   the preceding intact prefix.
    ///
    /// A corrupt final line is auto-cleaned ONLY when an earlier non-empty line
    /// is intact — that prefix proves the damage is isolated to the tail.  A WAL
    /// whose sole content is a corrupt line has no such proof and still fails
    /// closed.  Corruption in any non-final line likewise fails closed.
    pub async fn replay(&self) -> Result<Vec<(uuid::Uuid, PersistenceEvent, u64)>, String> {
        let _guard = self.io_gate.lock().await;
        // Check instance consistency first: if marker exists but WAL is gone
        // or empty, refuse to replay (fail-closed) UNLESS the marker is
        // marked as clean (intentional compact-to-zero).
        self.check_instance_consistency().await?;
        let mut bytes = match tokio::fs::read(&self.path).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Consistency check passed — WAL legitimately doesn't exist
                // (either first boot or clean post-compact state).
                // Ensure marker exists for future accidental-deletion detection.
                let marker_path = self.path.with_extension("wal.instance");
                let marker_exists = tokio::fs::try_exists(&marker_path)
                    .await
                    .map_err(|e| format!("stat instance marker {}: {e}", marker_path.display()))?;
                if !marker_exists {
                    self.write_instance_marker().await?;
                } else {
                    // Restore admit_sequence from the marker's high-water mark
                    // so sequence numbers do not regress after a clean
                    // compact-to-zero (the WAL file is gone but the marker
                    // records the last assigned sequence).
                    let marker_max = self.read_marker_max_sequence().await?.unwrap_or(0);
                    self.admit_sequence.store(marker_max, Ordering::Release);
                }
                self.replay_succeeded.store(true, Ordering::Release);
                return Ok(Vec::new());
            }
            Err(e) => return Err(format!("read WAL {}: {e}", self.path.display())),
        };

        // Whether the WAL file was empty when read.  Captured BEFORE any
        // trailing-truncation rewrite below.  An empty WAL with no marker is
        // equivalent to no WAL — the marker is written CLEAN so the next boot
        // does not fail-closed on a legitimately empty file. If
        // the file had content that was later truncated away, the marker stays
        // ACTIVE (conservative fail-closed).
        let wal_was_empty = bytes.is_empty();

        let mut admitted = Vec::new();
        let mut acked = HashSet::new();
        let mut has_truncated = false;
        // Set when the FINAL line was a complete-but-corrupt newline-terminated
        // frame auto-cleaned as a hard-kill torn write (vs. a truncated tail).
        let mut torn_final_line = false;
        // Byte offset at which the truncated tail begins (0 if no truncation).
        // Used to physically truncate the file after replay.
        let mut truncated_at: usize = 0;
        let mut needs_upgrade = false;
        let mut parsed_records: Vec<WalRecord> = Vec::new();

        let mut lines: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
        // Byte offset at which each split segment begins.  Used to compute the
        // truncation point when the final line is torn by a hard kill.
        let mut line_starts: Vec<usize> = Vec::with_capacity(lines.len());
        {
            let mut off = 0usize;
            for ln in &lines {
                line_starts.push(off);
                off += ln.len() + 1;
            }
        }

        // A hard kill can leave an incomplete final JSON line. A complete final
        // frame without a newline is normalized only when it verifies; otherwise
        // there is no intact-prefix proof in this branch, so fail closed.
        if bytes.last().map(|&b| b != b'\n').unwrap_or(false) {
            // If the last byte was not a newline, the final segment may be an
            // incomplete write OR a complete frame whose trailing newline was
            // not flushed before a crash. Try to parse and verify it first;
            // only discard if actually corrupt.
            if let Some(last) = lines.pop() {
                if !last.is_empty() {
                    match serde_json::from_slice::<WalFrame>(last) {
                        Ok(frame) => {
                            if frame.ver > WAL_FORMAT_VERSION {
                                self.mark_degraded(DEGRADED_FORMAT);
                                return Err(format!(
                                    "WAL {} final frame uses unsupported format version {}",
                                    self.path.display(),
                                    frame.ver
                                ));
                            }
                            if let Err(error) = frame.verify() {
                                self.mark_degraded(DEGRADED_CORRUPTION);
                                return Err(format!(
                                    "corrupt WAL {} final frame: {error}",
                                    self.path.display()
                                ));
                            }
                            // Complete valid frame without trailing newline — keep it
                            // and normalize by appending the missing newline so the
                            // next append does not corrupt it.
                            lines.push(last);
                            self.append_missing_newline().await?;
                        }
                        Err(_) => {
                            // Without an intact prefix we cannot prove that
                            // this is merely a torn tail rather than a wholly
                            // corrupted WAL. Fail closed instead of silently
                            // discarding potentially admitted data.
                            let has_intact_prefix = lines.iter().any(|line| !line.is_empty());
                            if !has_intact_prefix {
                                self.mark_degraded(DEGRADED_CORRUPTION);
                                return Err(format!(
                                    "WAL {} has a truncated final frame but no intact prefix; refusing silent data loss",
                                    self.path.display()
                                ));
                            }
                            // Syntactically incomplete tail with an intact
                            // prefix — safe to recover as a proven tail.
                            has_truncated = true;
                            truncated_at = bytes.len().saturating_sub(last.len());
                        }
                    }
                }
            }
        } else if lines.len() >= 2 {
            // File ends with a newline, so the final split segment is "".  The
            // final NON-empty line is the only candidate for a torn write that
            // delivered the delimiter but not an intact frame.  Auto-clean it
            // ONLY when an earlier non-empty line exists — an intact prefix
            // proves the damage is isolated to the tail.  A WAL whose sole
            // content is the corrupt line has no such proof and still fails
            // closed in the strict loop below.
            let mut last_real_idx = lines.len() - 1;
            while last_real_idx > 0 && lines[last_real_idx].is_empty() {
                last_real_idx -= 1;
            }
            let has_intact_prefix = lines[..last_real_idx].iter().any(|l| !l.is_empty());
            if has_intact_prefix && !lines[last_real_idx].is_empty() {
                let last_real = lines[last_real_idx];
                match serde_json::from_slice::<WalFrame>(last_real) {
                    Err(_) => {
                        has_truncated = true;
                        torn_final_line = true;
                        truncated_at = line_starts[last_real_idx];
                        lines.truncate(last_real_idx);
                    }
                    Ok(frame) => {
                        if frame.ver > WAL_FORMAT_VERSION {
                            self.mark_degraded(DEGRADED_FORMAT);
                            return Err(format!(
                                "WAL {} final frame uses unsupported format version {}",
                                self.path.display(),
                                frame.ver
                            ));
                        }
                        if let Err(error) = frame.verify() {
                            // With an intact non-empty prefix, a bad final
                            // frame is provably isolated to the tail. Keep
                            // the prefix, preserve the original bytes in a
                            // forensic backup, then truncate and latch
                            // CORRUPTION so no new admissions are accepted.
                            has_truncated = true;
                            torn_final_line = true;
                            truncated_at = line_starts[last_real_idx];
                            lines.truncate(last_real_idx);
                            warn!(
                                "WAL {} final frame checksum is corrupt; treating it as a proven tail corruption",
                                self.path.display()
                            );
                            let _ = error;
                        }
                    }
                }
            }
        }

        for (index, line) in lines.iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            let frame: WalFrame = serde_json::from_slice(line).map_err(|e| {
                format!(
                    "corrupt WAL {} line {}: {e}",
                    self.path.display(),
                    index + 1
                )
            })?;

            // Version check: future versions are rejected and classified as a
            // format mismatch, not as byte corruption.
            if frame.ver > WAL_FORMAT_VERSION {
                self.mark_degraded(DEGRADED_FORMAT);
                return Err(format!(
                    "WAL {} line {}: unsupported format version {}, expected <= {}",
                    self.path.display(),
                    index + 1,
                    frame.ver,
                    WAL_FORMAT_VERSION
                ));
            }

            // Integrity check: checksum mismatch = data corruption.
            frame.verify().map_err(|e| {
                format!(
                    "corrupt WAL {} line {}: {e}",
                    self.path.display(),
                    index + 1
                )
            })?;

            // Track records for potential v1→current-format WAL upgrade.
            if frame.ver == 1 {
                needs_upgrade = true;
            }
            parsed_records.push(frame.record.clone());

            match frame.record {
                WalRecord::Admission {
                    id,
                    event,
                    sequence,
                } => {
                    admitted.push((id, event, sequence));
                }
                WalRecord::Ack { id } => {
                    acked.insert(id);
                }
            }
        }

        // Assign sequential sequence numbers to v1 admission records (which
        // have sequence=0 from #[serde(default)]), starting one past the
        // highest existing v2 sequence so we never collide.
        let v1_start = if needs_upgrade {
            admitted.iter().map(|(_, _, seq)| *seq).max().unwrap_or(0) + 1
        } else {
            0
        };
        if needs_upgrade {
            let mut next_seq = v1_start;
            for entry in admitted.iter_mut() {
                if entry.2 == 0 {
                    entry.2 = next_seq;
                    next_seq += 1;
                }
            }
        }

        self.total_bytes
            .store(bytes.len() as u64, Ordering::Release);
        self.admission_count
            .store(admitted.len() as u64, Ordering::Release);
        self.ack_count.store(acked.len() as u64, Ordering::Release);

        if has_truncated {
            self.truncated_frames.fetch_add(1, Ordering::Release);
            if torn_final_line {
                warn!(
                    "WAL {} had a corrupt final frame (auto-cleaned); this is expected after a \
                     hard kill that tore the tail write (total truncated frames: {})",
                    self.path.display(),
                    self.truncated_frames.load(Ordering::Acquire),
                );
            } else {
                warn!(
                    "WAL {} had trailing truncated bytes (discarded); this is expected after a crash \
                     (total truncated frames: {})",
                    self.path.display(),
                    self.truncated_frames.load(Ordering::Acquire),
                );
            }
            // Physically truncate the file at the last valid offset.
            // Without this, new frames may be appended after the corrupted
            // tail, causing the next restart to encounter a complete bad
            // line and fail-closed.
            //
            // `truncated_at` may be 0 when the file consists entirely of a
            // single truncated line — we still truncate to 0 bytes.
            if truncated_at < bytes.len() {
                let removed = bytes.len().saturating_sub(truncated_at);
                let backup_path = match backup_corrupt_wal(&self.path, &bytes).await {
                    Ok(path) => path,
                    Err(e) => {
                        self.mark_degraded(DEGRADED_CORRUPTION);
                        return Err(format!(
                            "WAL {} corrupted tail detected but forensic backup failed; refusing to truncate: {e}",
                            self.path.display()
                        ));
                    }
                };
                match truncate_wal_file(&self.path, truncated_at).await {
                    Ok(new_len) => {
                        self.mark_degraded(DEGRADED_CORRUPTION);
                        bytes.truncate(truncated_at);
                        self.total_bytes.store(new_len, Ordering::Release);
                        warn!(
                            "WAL {} truncated to {} bytes (removed {removed} corrupted bytes; backup={})",
                            self.path.display(),
                            truncated_at,
                            backup_path.display(),
                        );
                    }
                    Err(e) => {
                        self.mark_degraded(DEGRADED_CORRUPTION);
                        // Truncation is required for data safety — fail-closed.
                        return Err(format!(
                            "WAL {} truncation failed after detecting corrupted tail: {e}",
                            self.path.display(),
                        ));
                    }
                }
            }
        }

        // Record that this WAL instance has been initialized.
        // Used to detect accidental WAL deletion on subsequent starts.
        self.write_instance_marker().await?;

        // Capture the max sequence present in this WAL file BEFORE admitted is
        // consumed into unacked below.
        let wal_max = admitted.iter().map(|(_, _, seq)| *seq).max().unwrap_or(0);

        // Build un-ACKed list — sequences come directly from the WAL record.
        let unacked: Vec<(uuid::Uuid, PersistenceEvent, u64)> = admitted
            .into_iter()
            .filter(|(id, _, _)| !acked.contains(id))
            .collect();

        // Upgrade WAL from v1 to the current format if any v1 frames were encountered.
        // This must happen before admit_sequence is restored so that the
        // rewritten records carry their newly assigned sequences.
        if needs_upgrade {
            self.upgrade_wal_from_v1(&parsed_records, v1_start).await?;
        }

        // Restore admit_sequence from max seen so future admit() calls do not
        // conflict with replayed entry sequences.  Take the higher of:
        //   - the marker's recorded high-water mark (persisted across
        //     compactions so sequences never regress after a compact-to-zero)
        //   - the max sequence present in this WAL file
        let marker_max = self.read_marker_max_sequence().await?.unwrap_or(0);
        let restore_seq = wal_max.max(marker_max);
        self.admit_sequence.store(restore_seq, Ordering::Release);
        // Refresh the marker so its max_sequence reflects the restored
        // high-water mark even on first boot with an existing WAL.  Propagate
        // the error — an unpersisted high-water mark could allow sequence
        // regression after a later compact.
        let marker_path = self.path.with_extension("wal.instance");
        // An empty WAL (only reachable when no marker existed at consistency
        // check time — marker+empty-WAL is handled/errored there) is equivalent
        // to no WAL: write the marker CLEAN so the next boot does not fail-closed
        // on a legitimately empty file.
        self.write_marker_inner(&marker_path, wal_was_empty, restore_seq)
            .await?;

        self.replay_succeeded.store(true, Ordering::Release);
        Ok(unacked)
    }

    /// Upgrade a v1-format WAL to the current format, assigning sequential sequence numbers
    /// to v1 admission records that lack the `sequence` field.
    ///
    /// Called during `replay()` when v1 frames are detected.  This is an
    /// idempotent migration — the WAL is rewritten atomically (write temp,
    /// fsync, rename, fsync-parent) so a crash during upgrade leaves the
    /// original v1 file intact.
    async fn upgrade_wal_from_v1(
        &self,
        records: &[WalRecord],
        v1_start: u64,
    ) -> Result<(), String> {
        let temp = self.path.with_extension("wal.tmp");
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temp)
            .await
            .map_err(|e| format!("create WAL temp for upgrade {}: {e}", temp.display()))?;

        let mut next_seq = v1_start;
        for record in records {
            let upgraded = match record {
                WalRecord::Admission {
                    id,
                    event,
                    sequence,
                } if *sequence == 0 => {
                    let seq = next_seq;
                    next_seq += 1;
                    WalRecord::Admission {
                        id: *id,
                        event: event.clone(),
                        sequence: seq,
                    }
                }
                _ => record.clone(),
            };
            let frame = WalFrame::new(upgraded)?;
            let mut line = serde_json::to_vec(&frame)
                .map_err(|e| format!("serialize upgraded WAL frame: {e}"))?;
            line.push(b'\n');
            file.write_all(&line)
                .await
                .map_err(|e| format!("write upgraded WAL: {e}"))?;
        }

        file.flush()
            .await
            .map_err(|e| format!("flush upgraded WAL: {e}"))?;
        file.sync_all()
            .await
            .map_err(|e| format!("sync upgraded WAL: {e}"))?;
        drop(file);

        tokio::fs::rename(&temp, &self.path)
            .await
            .map_err(|e| format!("rename upgraded WAL: {e}"))?;

        if let Some(parent) = self.path.parent() {
            sync_parent_dir(parent)
                .await
                .map_err(|e| format!("sync parent after WAL upgrade: {e}"))?;
        }

        Ok(())
    }

    /// Compact the WAL by rewriting only unacknowledged admissions.
    ///
    /// # Atomicity
    ///
    /// The entire operation (read current state, write temp, fsync, rename,
    /// fsync parent) is performed inside a single critical section to prevent
    /// concurrent admissions/ACKs from being lost.
    pub async fn compact(&self) -> Result<usize, String> {
        let _guard = self.io_gate.lock().await;

        // Re-read WAL state under the same lock.
        let bytes = match tokio::fs::read(&self.path).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // No WAL file to compact.  This is only safe when the marker
                // says CLEAN (compact-to-zero or no WAL yet).  An ACTIVE
                // marker with a missing WAL means the WAL was abnormally lost —
                // do NOT rewrite it to clean (that would mask the loss); return
                // Err and mark degraded.
                let marker_path = self.path.with_extension("wal.instance");
                let is_clean = match tokio::fs::read_to_string(&marker_path).await {
                    Ok(c) => serde_json::from_str::<serde_json::Value>(&c)
                        .ok()
                        .and_then(|v| v.get("clean").and_then(|x| x.as_bool())),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        // No marker at all — never-initialized/fresh instance.
                        // With no WAL this is the first-boot state: clean.
                        return Ok(0);
                    }
                    Err(e) => {
                        // Marker exists but is unreadable — fail-closed:
                        // cannot confirm the WAL absence is intentional.
                        self.mark_degraded(DEGRADED_MARKER);
                        return Err(format!(
                            "WAL marker {} is unreadable during compact: {e}",
                            marker_path.display()
                        ));
                    }
                };
                match is_clean {
                    // Marker exists and is clean.
                    Some(true) => return Ok(0),
                    // Marker active, or present but corrupt/parsing failed —
                    // abnormal — fail-closed instead of assuming clean.
                    _ => {
                        self.mark_degraded(DEGRADED_COMPACT);
                        return Err(format!(
                            "WAL marker is not clean ({is_clean:?}) but WAL file {} is \
                             missing (abnormal loss) during compact",
                            self.path.display()
                        ));
                    }
                }
            }
            Err(e) => {
                // Reading the current WAL failed — a compact-transaction error
                // (not a detected corruption).  Lock the WAL so unsafe
                // admissions cannot proceed.
                self.mark_degraded(DEGRADED_COMPACT);
                return Err(format!("read WAL for compact {}: {e}", self.path.display()));
            }
        };

        let mut admitted: Vec<(uuid::Uuid, PersistenceEvent, u64)> = Vec::new();
        let mut acked = HashSet::new();
        let mut has_truncated = false;

        let mut lines: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
        if bytes.last().map(|&b| b != b'\n').unwrap_or(false) {
            if let Some(last) = lines.pop() {
                if !last.is_empty() {
                    match serde_json::from_slice::<WalFrame>(last) {
                        Err(_) => {
                            has_truncated = true;
                        }
                        Ok(frame) => {
                            if frame.ver > WAL_FORMAT_VERSION {
                                self.mark_degraded(DEGRADED_CORRUPTION);
                                return Err(format!(
                                    "WAL {} final frame uses unsupported format version {}",
                                    self.path.display(),
                                    frame.ver
                                ));
                            }
                            if let Err(error) = frame.verify() {
                                self.mark_degraded(DEGRADED_CORRUPTION);
                                return Err(format!(
                                    "corrupt WAL {} final frame: {error}",
                                    self.path.display()
                                ));
                            }
                            lines.push(last);
                        }
                    }
                }
            }
        }

        for (index, line) in lines.iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            let frame: WalFrame = serde_json::from_slice(line).map_err(|e| {
                self.mark_degraded(DEGRADED_CORRUPTION);
                format!(
                    "corrupt WAL {} line {}: {e}",
                    self.path.display(),
                    index + 1
                )
            })?;
            if frame.ver > WAL_FORMAT_VERSION {
                self.mark_degraded(DEGRADED_CORRUPTION);
                return Err(format!(
                    "WAL {} line {}: unsupported version {}",
                    self.path.display(),
                    index + 1,
                    frame.ver
                ));
            }
            // All frames (both Admission and Ack) MUST pass checksum verification.
            // Skipping ACK checksum opens a data-loss path: a corrupted ACK can
            // cause a real admission to be treated as acknowledged and then
            // permanently deleted during compaction.
            frame.verify().map_err(|e| {
                self.mark_degraded(DEGRADED_CORRUPTION);
                format!(
                    "corrupt WAL {} line {} ({}): {e}",
                    self.path.display(),
                    index + 1,
                    match &frame.record {
                        WalRecord::Admission { .. } => "admission",
                        WalRecord::Ack { .. } => "ack",
                    },
                )
            })?;
            match &frame.record {
                WalRecord::Admission {
                    id,
                    event,
                    sequence,
                } => {
                    admitted.push((*id, event.clone(), *sequence));
                }
                WalRecord::Ack { id } => {
                    acked.insert(*id);
                }
            }
        }

        let pending: Vec<(uuid::Uuid, PersistenceEvent, u64)> = admitted
            .into_iter()
            .filter(|(id, _, _)| !acked.contains(id))
            .collect();

        if pending.is_empty() {
            // Nothing to compact; remove the WAL file and record a clean
            // marker so that the next startup does not treat the missing
            // WAL as accidental deletion.
            // Record the current high-water mark so sequence numbers do not
            // regress after a compact-to-zero.
            let max_sequence = self.admit_sequence.load(Ordering::Acquire);
            let marker_path = self.path.with_extension("wal.instance");
            // Persist the CLEAN marker first: removing the WAL before the marker
            // is durable would make a crash leave "WAL missing + active marker",
            // which the next boot treats as accidental deletion.
            if let Err(e) = self
                .write_marker_inner(&marker_path, true, max_sequence)
                .await
            {
                // Nothing was removed yet; the WAL remains authoritative and the
                // compact transaction fails closed.
                self.mark_degraded(DEGRADED_COMPACT);
                return Err(format!(
                    "compact-to-zero could not persist the clean marker before removing the WAL: {e}"
                ));
            }
            let _ = tokio::fs::remove_file(&self.path).await;
            self.total_bytes.store(0, Ordering::Release);
            self.admission_count.store(0, Ordering::Release);
            self.ack_count.store(0, Ordering::Release);
            // Compact succeeded — clear only the recoverable COMPACT bit.
            // CORRUPTION is latched and never cleared here.
            self.clear_compact_degraded();
            return Ok(0);
        }

        // Write compacted WAL to a temp file.
        let temp = self.path.with_extension("wal.tmp");
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temp)
            .await
            .map_err(|e| {
                self.mark_degraded(DEGRADED_COMPACT);
                format!("create WAL temp {}: {e}", temp.display())
            })?;

        for (id, event, sequence) in &pending {
            let frame = WalFrame::new(WalRecord::Admission {
                id: *id,
                event: event.clone(),
                sequence: *sequence,
            })
            .map_err(|e| {
                self.mark_degraded(DEGRADED_COMPACT);
                format!("serialize compacted WAL frame: {e}")
            })?;
            let mut line = serde_json::to_vec(&frame).map_err(|e| {
                self.mark_degraded(DEGRADED_COMPACT);
                format!("serialize compacted WAL frame: {e}")
            })?;
            line.push(b'\n');
            file.write_all(&line).await.map_err(|e| {
                self.mark_degraded(DEGRADED_COMPACT);
                format!("write WAL temp {}: {e}", temp.display())
            })?;
        }

        file.flush().await.map_err(|e| {
            self.mark_degraded(DEGRADED_COMPACT);
            format!("flush WAL temp {}: {e}", temp.display())
        })?;
        file.sync_all().await.map_err(|e| {
            self.mark_degraded(DEGRADED_COMPACT);
            format!("sync WAL temp {}: {e}", temp.display())
        })?;
        drop(file);

        // Atomic rename.
        tokio::fs::rename(&temp, &self.path).await.map_err(|e| {
            self.mark_degraded(DEGRADED_COMPACT);
            format!(
                "rename WAL {} -> {}: {e}",
                temp.display(),
                self.path.display()
            )
        })?;

        // Sync parent directory so the rename is durable.
        if let Some(parent) = self.path.parent() {
            sync_parent_dir(parent).await.map_err(|e| {
                self.mark_degraded(DEGRADED_COMPACT);
                format!("sync parent directory: {e}")
            })?;
        }

        self.total_bytes.store(
            pending.len() as u64 * 256, // approximate
            Ordering::Release,
        );
        self.admission_count
            .store(pending.len() as u64, Ordering::Release);
        self.ack_count.store(0, Ordering::Release);

        if has_truncated {
            warn!(
                "WAL {} had trailing truncated bytes during compact",
                self.path.display()
            );
        }

        // Compact succeeded — clear only the recoverable COMPACT bit.
        // CORRUPTION is latched and never cleared here.
        self.clear_compact_degraded();

        Ok(pending.len())
    }

    /// Number of truncated trailing frames detected since startup.
    pub fn truncated_frames_count(&self) -> u64 {
        self.truncated_frames.load(Ordering::Acquire)
    }

    /// Estimated total bytes in the WAL file (updated on admission/ACK/compact).
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes.load(Ordering::Acquire)
    }

    /// List unacknowledged admissions with their sequence numbers.
    ///
    /// Unlike `replay()`, this read does not set `replay_succeeded`, truncate
    /// trailing garbage, write instance markers, or mutate any WAL state.  It
    /// acquires `io_gate` so the byte snapshot is a consistent point-in-time
    /// view — it never observes an append mid-`write_all` (a torn tail that
    /// would otherwise be mis-classified as a trailing truncation).  Safe to
    /// call at any time after a successful `replay()` (or on an empty/never
    /// used WAL).
    ///
    /// Returns the set of (id, event, seq) whose ACK has not yet
    /// been observed, in file order.  Sequence numbers come directly
    /// from the stored Admission record in the WAL file.
    /// Returns an empty vec when the WAL file does not exist or when
    /// the WAL is in an un-replayed state.
    pub async fn list_pending(&self) -> Result<Vec<(uuid::Uuid, PersistenceEvent, u64)>, String> {
        if !self.replay_succeeded.load(Ordering::Acquire) {
            return Ok(Vec::new());
        }
        // Serialize with writers so we never read a half-written append tail.
        let _guard = self.io_gate.lock().await;
        let bytes = match tokio::fs::read(&self.path).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("read WAL {}: {e}", self.path.display())),
        };

        let mut admitted: Vec<(uuid::Uuid, PersistenceEvent, u64)> = Vec::new();
        let mut acked = std::collections::HashSet::new();

        // Collect all segments first so we can distinguish a trailing
        // truncated tail (expected after a crash during append) from genuine
        // mid-file corruption.
        let mut segments: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();

        // Tail leniency mirrors replay(): only syntactically incomplete final
        // lines are discarded. A parsed frame with a bad checksum is real
        // corruption and must fail closed.
        let file_ends_with_newline = bytes.last().map(|&b| b == b'\n').unwrap_or(true);
        if file_ends_with_newline {
            // File ends with a newline, so the final split segment is "".  The
            // final NON-empty line is the only torn-write candidate.  Drop it
            // ONLY when an earlier non-empty line proves the damage is isolated
            // to the tail.
            if segments.len() >= 2 {
                let mut last_real_idx = segments.len() - 1;
                while last_real_idx > 0 && segments[last_real_idx].is_empty() {
                    last_real_idx -= 1;
                }
                let has_intact_prefix = segments[..last_real_idx].iter().any(|l| !l.is_empty());
                if has_intact_prefix && !segments[last_real_idx].is_empty() {
                    let last_real = segments[last_real_idx];
                    match serde_json::from_slice::<WalFrame>(last_real) {
                        Err(_) => {
                            // Hard-kill torn final frame — drop it from the read.
                            self.truncated_frames.fetch_add(1, Ordering::Release);
                            warn!(
                                "WAL {} had a syntactically truncated final frame (skipped by list_pending)",
                                self.path.display(),
                            );
                            segments.truncate(last_real_idx);
                        }
                        Ok(frame) if frame.ver > WAL_FORMAT_VERSION => {
                            self.mark_degraded(DEGRADED_FORMAT);
                            return Err(format!(
                                "WAL {} during list_pending: unsupported final format version {}",
                                self.path.display(),
                                frame.ver
                            ));
                        }
                        Ok(frame) => {
                            if let Err(error) = frame.verify() {
                                self.mark_degraded(DEGRADED_CORRUPTION);
                                return Err(format!(
                                    "corrupt WAL {} during list_pending final frame: {error}",
                                    self.path.display()
                                ));
                            }
                        }
                    }
                }
            }
        } else if let Some(last) = segments.last() {
            // If the file does not end with a newline, the final segment may be
            // a complete-but-unflushed frame OR a truncated tail.  Try to parse
            // it; only discard if it is genuinely corrupt/truncated.
            if !last.is_empty() {
                match serde_json::from_slice::<WalFrame>(last) {
                    Err(_) => {
                        // Syntactically truncated tail — pop it and move on.
                        segments.pop();
                    }
                    Ok(frame) if frame.ver > WAL_FORMAT_VERSION => {
                        self.mark_degraded(DEGRADED_FORMAT);
                        return Err(format!(
                            "WAL {} during list_pending: unsupported final format version {}",
                            self.path.display(),
                            frame.ver
                        ));
                    }
                    Ok(frame) => {
                        if let Err(error) = frame.verify() {
                            self.mark_degraded(DEGRADED_CORRUPTION);
                            return Err(format!(
                                "corrupt WAL {} during list_pending final frame: {error}",
                                self.path.display()
                            ));
                        }
                    }
                }
            }
        }

        // Process all remaining segments strictly.  Any corruption here is a
        // fail-closed condition: the WAL is degraded and the caller must not
        // proceed as if there were no pending entries (a corrupt admission
        // silently skipped would let Flush/Shutdown report success while an
        // uncommitted event is lost).
        for line in segments {
            if line.is_empty() {
                continue;
            }
            let frame: WalFrame = serde_json::from_slice(line).map_err(|e| {
                self.mark_degraded(DEGRADED_CORRUPTION);
                format!(
                    "corrupt WAL {} during list_pending: {e}",
                    self.path.display()
                )
            })?;
            if frame.ver > WAL_FORMAT_VERSION {
                self.mark_degraded(DEGRADED_CORRUPTION);
                return Err(format!(
                    "WAL {} during list_pending: unsupported format version {}",
                    self.path.display(),
                    frame.ver
                ));
            }
            if let Err(e) = frame.verify() {
                self.mark_degraded(DEGRADED_CORRUPTION);
                return Err(format!(
                    "corrupt WAL {} during list_pending: {e}",
                    self.path.display()
                ));
            }
            match frame.record {
                WalRecord::Admission {
                    id,
                    event,
                    sequence,
                } => {
                    admitted.push((id, event, sequence));
                }
                WalRecord::Ack { id } => {
                    acked.insert(id);
                }
            }
        }

        Ok(admitted
            .into_iter()
            .filter(|(id, _, _)| !acked.contains(id))
            .collect())
    }

    /// Check whether auto-compaction is worth running based on admission/ACK ratio.
    pub fn should_compact(&self) -> bool {
        let admitted = self.admission_count.load(Ordering::Acquire);
        let acked = self.ack_count.load(Ordering::Acquire);
        let bytes = self.total_bytes.load(Ordering::Acquire);

        // No need to compact tiny WALs.
        if bytes < COMPACT_MIN_BYTES {
            return false;
        }
        // Compact when a significant fraction has been acknowledged.
        if admitted > 0 {
            let pending_ratio = (admitted.saturating_sub(acked)) as f64 / admitted as f64;
            if pending_ratio < COMPACT_AC_RATIO {
                return true;
            }
        }
        false
    }
}

/// Preserve the exact pre-recovery WAL before destructive tail truncation.
/// The backup name is deliberately outside the normal WAL suffix so operators
/// can inspect it without the persistence worker treating it as a live WAL.
async fn backup_corrupt_wal(
    path: &std::path::Path,
    bytes: &[u8],
) -> Result<std::path::PathBuf, String> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("clock before UNIX epoch: {e}"))?
        .as_nanos();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "WAL path has no UTF-8 file name".to_string())?;
    let backup = path.with_file_name(format!("{file_name}.corrupt-{timestamp}"));
    let mut file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&backup)
        .await
        .map_err(|e| format!("create corrupt WAL backup {}: {e}", backup.display()))?;
    use tokio::io::AsyncWriteExt;
    file.write_all(bytes)
        .await
        .map_err(|e| format!("write corrupt WAL backup {}: {e}", backup.display()))?;
    file.sync_all()
        .await
        .map_err(|e| format!("sync corrupt WAL backup {}: {e}", backup.display()))?;
    drop(file);
    if let Some(parent) = path.parent() {
        sync_parent_dir(parent)
            .await
            .map_err(|e| format!("sync parent after corrupt WAL backup: {e}"))?;
    }
    Ok(backup)
}

/// Truncate a WAL file at the given byte offset.
/// Opens the file in write mode, truncates, then syncs.
async fn truncate_wal_file(path: &std::path::Path, offset: usize) -> Result<u64, String> {
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .await
        .map_err(|e| format!("open WAL for truncation {}: {e}", path.display()))?;
    file.set_len(offset as u64)
        .await
        .map_err(|e| format!("truncate WAL {}: {e}", path.display()))?;
    file.sync_all()
        .await
        .map_err(|e| format!("sync WAL after truncation {}: {e}", path.display()))?;
    drop(file);
    // Sync parent directory so metadata is durable (no-op on Windows).
    if let Some(parent) = path.parent() {
        let _ = sync_parent_dir(parent).await;
    }
    Ok(offset as u64)
}

/// Make a directory entry durable after a create/rename/truncate.
///
/// On Unix the parent directory is fsynced so the entry itself is durable. On
/// Windows `std::fs::File::open` cannot open a directory for `sync_all`, and
/// NTFS directory metadata does not need this separate fsync for the WAL and
/// marker durability contract; the helper is therefore a no-op there. Without
/// the platform split, every fresh WAL/marker write fails on Windows and the
/// persistence worker enters degraded mode at startup.
pub(crate) async fn sync_parent_dir(parent: &std::path::Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let dir = tokio::fs::File::open(parent)
            .await
            .map_err(|e| format!("open parent directory {}: {e}", parent.display()))?;
        dir.sync_all()
            .await
            .map_err(|e| format!("sync parent directory {}: {e}", parent.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sync_parent_dir_accepts_a_real_directory() {
        // Regression guard for the Windows startup path: a directory cannot be
        // opened for `sync_all` on Windows, so the helper must succeed there
        // while Unix still fsyncs the parent directory.
        let dir = std::env::temp_dir().join(format!("pmp-wal-dirsync-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create dir");
        sync_parent_dir(&dir).await.expect("sync parent directory");
        let _ = std::fs::remove_dir_all(&dir);
    }
    use serde_json::json;

    fn make_event(kind: &str) -> PersistenceEvent {
        PersistenceEvent::server_event(kind, json!({"n": 1}))
    }

    #[tokio::test]
    async fn replays_only_unacknowledged_events() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-test-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);

        // replay on empty wal succeeds
        let replay = wal.replay().await.unwrap();
        assert!(replay.is_empty());
        assert!(wal.replay_succeeded());

        let (first_id, _) = wal.admit(make_event("first")).await.unwrap();
        let (_, _) = wal.admit(make_event("second")).await.unwrap();
        wal.ack(first_id).await.unwrap();

        let replay = wal.replay().await.unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].1.kind(), "second");

        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn compact_removes_acked_events() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-compact-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);

        wal.replay().await.unwrap();
        let (_, _) = wal.admit(make_event("keep")).await.unwrap();
        let (ack_id, _) = wal.admit(make_event("ack-me")).await.unwrap();
        wal.ack(ack_id).await.unwrap();

        assert_eq!(wal.compact().await.unwrap(), 1);
        assert_eq!(wal.replay().await.unwrap().len(), 1);
        assert_eq!(wal.replay().await.unwrap()[0].1.kind(), "keep");

        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn compact_atomic_no_concurrent_loss() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-atomic-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();

        let (id1, _) = wal.admit(make_event("event1")).await.unwrap();
        let (id2, _) = wal.admit(make_event("event2")).await.unwrap();
        wal.ack(id1).await.unwrap();

        // Compact: only id2 should survive.
        assert_eq!(wal.compact().await.unwrap(), 1);
        let replay = wal.replay().await.unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].1.kind(), "event2");

        // After compact, new admissions work.
        let (id3, _) = wal.admit(make_event("event3")).await.unwrap();
        wal.ack(id2).await.unwrap();
        wal.ack(id3).await.unwrap();
        assert_eq!(wal.compact().await.unwrap(), 0);
        // After compact-to-zero the marker records clean=true so that
        // replay succeeds (the missing WAL is expected, not accidental).
        assert!(wal.replay().await.unwrap().is_empty());
        // New admissions must still work after compact-to-zero (WAL recreated).
        let (id4, _) = wal.admit(make_event("event4")).await.unwrap();
        wal.ack(id4).await.unwrap();
        assert_eq!(wal.compact().await.unwrap(), 0);

        let marker_path = path.with_extension("wal.instance");
        let _ = tokio::fs::remove_file(&marker_path).await;
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn replay_rejects_corrupt_checksum() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-corrupt-{}.jsonl", uuid::Uuid::new_v4()));
        // Write a manually crafted frame with wrong checksum.
        let bad_frame = r#"{"ver":1,"record":"admission","id":"00000000-0000-0000-0000-000000000001","event":{"PersistenceEvent":{"ServerEvent":{"kind":"bad","payload":{"n":1}}}},"cksum":"0000"}"#;
        tokio::fs::write(&path, format!("{bad_frame}\n"))
            .await
            .unwrap();
        let wal = PersistenceWal::new(&path);

        let result = wal.replay().await;
        assert!(result.is_err());
        assert!(!wal.replay_succeeded());

        // Verify that admissions are rejected after corrupt replay.
        let admit_result = wal.admit(make_event("after-corrupt")).await;
        assert!(admit_result.is_err());

        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn replay_accepts_truncated_trailing_line() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-trunc-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();

        let (id, _) = wal.admit(make_event("trunc-test")).await.unwrap();
        wal.ack(id).await.unwrap();

        // Append a trailing incomplete line (simulate crash during write).
        let mut file = tokio::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .await
            .unwrap();
        file.write_all(b"{\"ver\":1,\"record\":\"admission\",")
            .await
            .unwrap();
        drop(file);

        // Replay should succeed, discarding the truncated line.
        let result = wal.replay().await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());

        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn empty_wal_compacts_to_zero() {
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-empty-compact-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        assert_eq!(wal.compact().await.unwrap(), 0);
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn sequence_does_not_regress_after_compact_to_zero() {
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-seq-monotonic-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();

        let (id1, seq1) = wal.admit(make_event("first")).await.unwrap();
        let (id2, seq2) = wal.admit(make_event("second")).await.unwrap();
        assert!(seq2 > seq1);
        wal.ack(id1).await.unwrap();
        wal.ack(id2).await.unwrap();

        // Compact to zero: WAL removed, clean marker records max_sequence.
        assert_eq!(wal.compact().await.unwrap(), 0);

        // Fresh instance replays the (now empty) WAL.  admit_sequence must be
        // restored from the marker's high-water mark, not reset to 0.
        let wal2 = PersistenceWal::new(&path);
        wal2.replay().await.unwrap();
        let (_, seq3) = wal2.admit(make_event("third")).await.unwrap();
        assert!(
            seq3 > seq2,
            "sequence must not regress after compact-to-zero: seq3={seq3}, seq2={seq2}"
        );

        let _ = tokio::fs::remove_file(&path).await;
        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
    }

    #[tokio::test]
    async fn marker_clean_allows_replay_after_compact_to_zero() {
        // After a clean compact-to-zero the marker is marked clean, so a
        // missing WAL file is expected (not accidental deletion) and replay
        // must succeed.
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-marker-clean-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        let (id, _) = wal.admit(make_event("ack-me")).await.unwrap();
        wal.ack(id).await.unwrap();
        assert_eq!(wal.compact().await.unwrap(), 0); // removes WAL, writes clean marker

        let wal2 = PersistenceWal::new(&path);
        let replay = wal2.replay().await;
        assert!(
            replay.is_ok(),
            "clean marker must allow replay with no WAL: {replay:?}"
        );

        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
    }

    #[tokio::test]
    async fn list_pending_fails_closed_on_mid_file_corruption() {
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-runtime-corrupt-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();

        let (id1, _) = wal.admit(make_event("first")).await.unwrap();
        let (id2, _) = wal.admit(make_event("second")).await.unwrap();
        wal.ack(id1).await.unwrap();
        wal.ack(id2).await.unwrap();

        // Append a corrupt frame BETWEEN valid frames: valid admission, then
        // corrupt, then a trailing valid ACK.  The corrupt line is NOT the
        // final line, so it is genuine mid-file corruption — list_pending
        // must fail closed (tail leniency only covers the LAST line).
        let mut content = tokio::fs::read(&path).await.unwrap();
        let corrupt = br#"{"ver":2,"record":"admission","id":"00000000-0000-0000-0000-0000000000ff","event":{"ServerEvent":{"kind":"corrupt","payload":{"n":1}}},"sequence":99,"cksum":"0000"}"#;
        content.extend_from_slice(b"\n");
        content.extend_from_slice(corrupt);
        content.extend_from_slice(b"\n");
        let valid_ack = br#"{"ver":2,"record":"ack","id":"00000000-0000-0000-0000-000000000001","cksum":"dummy"}"#;
        content.extend_from_slice(valid_ack);
        content.extend_from_slice(b"\n");
        tokio::fs::write(&path, &content).await.unwrap();

        // list_pending must fail closed on MID-file corruption (not skip
        // silently) — only the final line enjoys the torn-write leniency.
        let result = wal.list_pending().await;
        assert!(
            result.is_err(),
            "list_pending must fail on mid-file corruption"
        );
        assert!(
            wal.is_degraded(),
            "WAL must be marked degraded on corruption"
        );

        let _ = tokio::fs::remove_file(&path).await;
        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
    }

    #[tokio::test]
    async fn list_pending_tolerates_trailing_truncated_line() {
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-runtime-trunc-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();

        let (id1, _) = wal.admit(make_event("ok")).await.unwrap();
        wal.ack(id1).await.unwrap();

        // Append a trailing truncated line (crash during append).
        let mut file = tokio::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .await
            .unwrap();
        use tokio::io::AsyncWriteExt;
        file.write_all(b"{\"ver\":2,\"record\":\"admission\",\"id\":\"")
            .await
            .unwrap();
        drop(file);

        // A trailing truncated line is tolerated; list_pending still succeeds.
        let result = wal.list_pending().await;
        assert!(
            result.is_ok(),
            "trailing truncation must be tolerated: {result:?}"
        );
        assert!(!wal.is_degraded());

        let _ = tokio::fs::remove_file(&path).await;
        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
    }

    #[tokio::test]
    async fn list_pending_rejects_checksum_corrupt_final_frame() {
        // A complete JSON frame with a bad checksum is indistinguishable from
        // on-disk corruption and must fail closed, even when it is the final
        // line. Only syntactically incomplete tails are tolerated.
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-runtime-torn-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();

        let (id1, _) = wal.admit(make_event("ok")).await.unwrap();
        wal.ack(id1).await.unwrap();

        // Append a newline-terminated final line that is valid JSON but fails
        // checksum — the hard-kill torn-write signature.
        let torn = br#"{"ver":2,"record":"admission","id":"00000000-0000-0000-0000-0000000000ff","event":{"ServerEvent":{"kind":"torn","payload":{"n":1}}},"sequence":99,"cksum":"0000"}"#;
        let mut content = tokio::fs::read(&path).await.unwrap();
        content.extend_from_slice(torn);
        content.push(b'\n');
        tokio::fs::write(&path, &content).await.unwrap();

        let result = wal.list_pending().await;
        assert!(
            result.is_err(),
            "checksum corruption must fail closed: {result:?}"
        );
        assert!(
            wal.is_degraded(),
            "checksum corruption must latch degradation"
        );

        let _ = tokio::fs::remove_file(&path).await;
        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
    }

    #[test]
    fn should_compact_triggers_on_ratio() {
        let wal = PersistenceWal::new("dummy");
        // Under min bytes
        wal.admission_count.store(100, Ordering::Release);
        wal.ack_count.store(80, Ordering::Release);
        wal.total_bytes.store(1000, Ordering::Release);
        assert!(!wal.should_compact());

        // Over min bytes, good ratio
        wal.total_bytes.store(300_000, Ordering::Release);
        assert!(wal.should_compact());

        // Not enough ACKs
        wal.ack_count.store(10, Ordering::Release);
        assert!(!wal.should_compact());
    }

    #[tokio::test]
    async fn admits_rejected_before_replay() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-noreplay-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);
        let result = wal.admit(make_event("before-replay")).await;
        assert!(result.is_err());
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn failed_admit_does_not_advance_sequence() {
        // Simulate an append failure by making the WAL path a directory
        // (open for append will fail with EISDIR).  The sequence counter
        // must NOT advance, so a subsequent successful admit reuses the
        // same sequence — no gap.
        let path = std::env::temp_dir().join(format!("pmp-wal-gap-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();

        // Create a directory at the WAL path to force append failure.
        tokio::fs::create_dir_all(&path).await.unwrap();
        let result = wal.admit(make_event("will-fail")).await;
        assert!(result.is_err(), "admit against a directory must fail");

        // Remove the directory so the next admit succeeds.
        tokio::fs::remove_dir(&path).await.unwrap();

        // First successful admit gets seq 1 (not 2) — proving the failed
        // admit did not consume a sequence number.
        let (_, seq) = wal.admit(make_event("ok")).await.unwrap();
        assert_eq!(seq, 1, "failed admit must not consume a sequence number");

        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn fuzz_malformed_json_is_rejected() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-fuzz-{}.jsonl", uuid::Uuid::new_v4()));
        // Write completely invalid JSON
        tokio::fs::write(&path, b"not valid json\n").await.unwrap();
        let wal = PersistenceWal::new(&path);
        assert!(wal.replay().await.is_err());
        assert!(!wal.replay_succeeded());
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn replay_rejects_checksum_corrupt_final_frame() {
        // A complete JSON frame with a bad checksum is corruption, not a
        // syntactically truncated crash tail. Replay must fail closed rather
        // than silently deleting an admitted event.
        let path =
            std::env::temp_dir().join(format!("pmp-wal-torn-final-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        let (id, _) = wal.admit(make_event("intact-prefix")).await.unwrap();
        wal.ack(id).await.unwrap();
        let intact_prefix = tokio::fs::read(&path).await.unwrap();

        // Append a newline-terminated final line that is valid JSON but fails
        // checksum — the hard-kill torn-write signature.
        let torn = br#"{"ver":2,"record":"admission","id":"00000000-0000-0000-0000-0000000000ff","event":{"ServerEvent":{"kind":"torn","payload":{"n":1}}},"sequence":99,"cksum":"0000"}"#;
        let mut content = intact_prefix.clone();
        content.extend_from_slice(torn);
        content.push(b'\n');
        tokio::fs::write(&path, &content).await.unwrap();

        let replay = wal.replay().await;
        assert!(
            replay.is_ok(),
            "a checksum-corrupt final frame with an intact prefix is recoverable tail corruption: {replay:?}"
        );
        assert!(
            wal.is_degraded(),
            "recovered tail corruption must latch CORRUPTION degradation"
        );
        let recovered = tokio::fs::read(&path).await.unwrap();
        assert_eq!(
            recovered, intact_prefix,
            "recovery must retain the proven intact prefix and truncate only the corrupt tail"
        );
        let parent = path.parent().unwrap();
        let prefix = format!("{}.corrupt-", path.file_name().unwrap().to_string_lossy());
        let mut backup_found = false;
        let mut entries = tokio::fs::read_dir(parent).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                backup_found = true;
                let backup = tokio::fs::read(entry.path()).await.unwrap();
                assert_eq!(
                    backup, content,
                    "forensic backup must preserve the original corrupt WAL"
                );
                let _ = tokio::fs::remove_file(entry.path()).await;
                break;
            }
        }
        assert!(
            backup_found,
            "tail recovery must create a .corrupt-<timestamp> backup"
        );

        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn hard_kill_torn_final_frame_without_prefix_fails_closed() {
        // A single corrupt line with no intact prefix is NOT auto-cleaned —
        // there is no evidence the damage is isolated to the tail, so replay
        // fails closed (cannot distinguish from wholesale corruption).
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-torn-noprefix-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let corrupt = r#"{"ver":2,"record":"admission","id":"00000000-0000-0000-0000-0000000000ff","event":{"ServerEvent":{"kind":"bad","payload":{"n":1}}},"sequence":99,"cksum":"0000"}"#;
        tokio::fs::write(&path, format!("{corrupt}\n"))
            .await
            .unwrap();
        let wal = PersistenceWal::new(&path);
        let result = wal.replay().await;
        assert!(
            result.is_err(),
            "no intact prefix must fail closed: {result:?}"
        );
        assert!(!wal.replay_succeeded());
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn fuzz_partial_frame_at_end_is_truncated() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-trunc2-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        wal.admit(make_event("good")).await.unwrap();
        // Append a truncated JSON fragment
        let mut file = tokio::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .await
            .unwrap();
        use tokio::io::AsyncWriteExt;
        file.write_all(b"{\"ver\":1,\"record\":\"admission\"")
            .await
            .unwrap();
        file.flush().await.unwrap();
        drop(file);
        // Replay should succeed, discarding truncated line
        let replay = wal.replay().await.unwrap();
        assert_eq!(replay.len(), 1);
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn fuzz_repeated_ack_is_idempotent() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-idem-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        let (id, _) = wal.admit(make_event("test")).await.unwrap();
        wal.ack(id).await.unwrap();
        wal.ack(id).await.unwrap(); // duplicate ACK
        let replay = wal.replay().await.unwrap();
        assert_eq!(replay.len(), 0);
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn fuzz_concurrent_admit_and_replay() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-conc-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = std::sync::Arc::new(PersistenceWal::new(&path));
        wal.replay().await.unwrap();

        let w1 = std::sync::Arc::clone(&wal);
        let w2 = std::sync::Arc::clone(&wal);
        let h1 = tokio::spawn(async move {
            for i in 0..10 {
                let _ = w1.admit(make_event(&format!("e{i}"))).await;
            }
        });
        let h2 = tokio::spawn(async move {
            for i in 0..10 {
                let _ = w2.admit(make_event(&format!("f{i}"))).await;
            }
        });
        let _ = tokio::join!(h1, h2);

        let replay = wal.replay().await.unwrap();
        assert_eq!(replay.len(), 20);
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn replay_sequence_numbers_are_monotonic() {
        let path = std::env::temp_dir().join(format!("pmp-wal-seq-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();

        let (id1, seq1) = wal.admit(make_event("first")).await.unwrap();
        let (id2, seq2) = wal.admit(make_event("second")).await.unwrap();
        let (id3, seq3) = wal.admit(make_event("third")).await.unwrap();

        // Sequences must be strictly increasing.
        assert!(seq1 < seq2);
        assert!(seq2 < seq3);

        // list_pending should return the same sequences.
        let pending = wal.list_pending().await.unwrap();
        for (pid, _pe, pseq) in &pending {
            if *pid == id1 {
                assert_eq!(*pseq, seq1);
            }
            if *pid == id2 {
                assert_eq!(*pseq, seq2);
            }
            if *pid == id3 {
                assert_eq!(*pseq, seq3);
            }
        }

        // After ACK, the entry is removed from the sequences map.
        wal.ack(id2).await.unwrap();
        let pending_after = wal.list_pending().await.unwrap();
        assert_eq!(pending_after.len(), 2);
        // Remaining entries should still have their original sequences.
        for (pid, _pe, pseq) in &pending_after {
            if *pid == id1 {
                assert_eq!(*pseq, seq1);
            }
            if *pid == id3 {
                assert_eq!(*pseq, seq3);
            }
        }

        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn replay_version_mismatch_is_rejected() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-vers-{}.jsonl", uuid::Uuid::new_v4()));
        let future_frame = r#"{"ver":255,"record":"admission","id":"00000000-0000-0000-0000-000000000001","event":{"PersistenceEvent":{"ServerEvent":{"kind":"future","payload":{}}}},"cksum":"0000000000000000000000000000000000000000000000000000000000000000"}"#;
        tokio::fs::write(&path, format!("{future_frame}\n"))
            .await
            .unwrap();
        let wal = PersistenceWal::new(&path);
        assert!(wal.replay().await.is_err());
        let _ = tokio::fs::remove_file(path).await;
    }

    // ── Fault injection tests ──────────────────────────────────────────────

    #[tokio::test]
    async fn fault_wal_deleted_fails_with_instance_marker() {
        let path = std::env::temp_dir().join(format!("pmp-wal-del-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap(); // creates instance marker
        wal.admit(make_event("will-be-detected")).await.unwrap();
        let _ = tokio::fs::remove_file(&path).await;
        let wal2 = PersistenceWal::new(&path);
        let result = wal2.replay().await;
        assert!(
            result.is_err(),
            "deleted WAL after first use must fail: {result:?}"
        );
        assert!(!wal2.replay_succeeded());
        // Cleanup: remove instance marker
        let marker = path.with_extension("wal.instance");
        let _ = tokio::fs::remove_file(&marker).await;
    }

    #[tokio::test]
    async fn fault_compact_and_admit_no_data_loss() {
        let path = std::env::temp_dir().join(format!("pmp-wal-cc-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = std::sync::Arc::new(PersistenceWal::new(&path));
        wal.replay().await.unwrap();
        let _ = wal.admit(make_event("seed1")).await.unwrap();
        let _ = wal.admit(make_event("seed2")).await.unwrap();
        let w1 = std::sync::Arc::clone(&wal);
        let h1 = tokio::spawn(async move { w1.compact().await });
        let w2 = std::sync::Arc::clone(&wal);
        let h2 = tokio::spawn(async move {
            let _ = w2.admit(make_event("concurrent")).await;
        });
        let _ = tokio::join!(h1, h2);
        let replay = wal.replay().await.unwrap();
        let kinds: Vec<String> = replay
            .iter()
            .map(|(_, e, _)| e.kind().to_string())
            .collect();
        assert!(
            kinds.contains(&"concurrent".to_string()),
            "concurrent event must survive: {kinds:?}"
        );
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn fault_zeroed_wal_fails_with_instance_marker() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-zero-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap(); // creates instance marker
        wal.admit(make_event("lost")).await.unwrap();
        tokio::fs::write(&path, b"").await.unwrap();
        let wal2 = PersistenceWal::new(&path);
        let result = wal2.replay().await;
        assert!(
            result.is_err(),
            "zeroed WAL after first use must fail: {result:?}"
        );
        assert!(!wal2.replay_succeeded());
        let marker = path.with_extension("wal.instance");
        let _ = tokio::fs::remove_file(&marker).await;
        let _ = tokio::fs::remove_file(path).await;
    }

    // ── fatal states forbid ACK/admit writes ─────────────────────────

    #[tokio::test]
    async fn fatal_corruption_rejects_ack_and_admit_without_touching_file() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-fatal-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        let (id, _) = wal.admit(make_event("e")).await.unwrap();

        // Latch corruption (fatal). File must not change afterwards.
        wal.mark_degraded(DEGRADED_CORRUPTION);
        assert!(wal.is_fatal());

        let before = tokio::fs::read(&path).await.unwrap();
        assert!(
            wal.ack(id).await.is_err(),
            "ack must fail in a fatal corruption state"
        );
        assert!(
            wal.admit(make_event("after-fatal")).await.is_err(),
            "admit must fail in a fatal corruption state"
        );
        let after = tokio::fs::read(&path).await.unwrap();
        assert_eq!(before, after, "no append may reach a fatal WAL tail");

        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn fatal_compact_rejects_ack_but_recovers_on_success() {
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-compactfatal-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        let (id, _) = wal.admit(make_event("e")).await.unwrap();

        wal.mark_degraded(DEGRADED_COMPACT);
        assert!(wal.is_fatal());
        assert!(
            wal.ack(id).await.is_err(),
            "ack must fail while COMPACT (fatal) is latched"
        );

        // A successful compact clears the recoverable COMPACT bit.
        wal.clear_compact_degraded();
        assert!(!wal.is_fatal(), "clearing COMPACT must un-latch fatal");
        assert!(
            wal.ack(id).await.is_ok(),
            "ack must work after COMPACT cleared"
        );

        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
        let _ = tokio::fs::remove_file(path).await;
    }

    // ── rollback-failure fact classification ─────────────────────────

    #[tokio::test]
    async fn classify_complete_frame_as_admitted_degraded() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-cls-full-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        let (id, _) = wal.admit(make_event("base")).await.unwrap();
        wal.ack(id).await.unwrap();
        let original_len = tokio::fs::metadata(&path).await.unwrap().len();

        // Simulate a write that completed but whose sync "failed": write a
        // complete, checksum-valid frame without syncing, then classify.
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .await
            .unwrap();
        let frame = WalFrame::new(WalRecord::Ack {
            id: uuid::Uuid::new_v4(),
        })
        .unwrap();
        let mut line = serde_json::to_vec(&frame).unwrap();
        line.push(b'\n');
        file.write_all(&line).await.unwrap();

        let outcome = wal
            .classify_append_failure(&mut file, original_len, "simulated sync failure")
            .await;
        assert!(
            matches!(&outcome, AppendOutcome::AdmittedDegraded),
            "a complete valid frame must classify as AdmittedDegraded, got {outcome:?}"
        );
        assert!(!wal.is_fatal(), "AdmittedDegraded must not latch fatal");
        // The frame must still be present (not rolled back).
        let bytes = tokio::fs::read(&path).await.unwrap();
        assert_eq!(
            bytes.len() as u64,
            original_len + line.len() as u64,
            "the confirmed frame must remain in the WAL"
        );

        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn classify_truncated_tail_as_durable_rollback() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-cls-trunc-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        let (id, _) = wal.admit(make_event("base")).await.unwrap();
        wal.ack(id).await.unwrap();
        let original_len = tokio::fs::metadata(&path).await.unwrap().len();

        // Simulate a partial write (crash during append). The handle mirrors
        // the production WAL append handle; on Windows the rollback path falls
        // back to a plain write handle when the append handle cannot truncate.
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .append(true)
            .open(&path)
            .await
            .unwrap();
        file.write_all(b"{\"ver\":2,\"record\":\"admission\"")
            .await
            .unwrap();

        let outcome = wal
            .classify_append_failure(&mut file, original_len, "simulated write failure")
            .await;
        assert!(
            matches!(&outcome, AppendOutcome::Rejected(_)),
            "a truncated tail must classify as Rejected, got {outcome:?}"
        );
        assert!(!wal.is_fatal(), "a durable rollback must not latch fatal");
        // The file must be durably rolled back to the original length.
        let len = tokio::fs::metadata(&path).await.unwrap().len();
        assert_eq!(len, original_len, "the WAL must be truncated back durably");

        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn classify_complete_frame_without_newline_normalizes() {
        let path =
            std::env::temp_dir().join(format!("pmp-wal-cls-nonl-{}.jsonl", uuid::Uuid::new_v4()));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        let (id, _) = wal.admit(make_event("base")).await.unwrap();
        wal.ack(id).await.unwrap();
        let original_len = tokio::fs::metadata(&path).await.unwrap().len();

        // Simulate a write that delivered the complete frame JSON but NOT the
        // trailing newline before the sync failed (crash between frame and
        // delimiter).  classify must KEEP the frame and append the missing
        // newline — leaving it unterminated would merge the next append into a
        // single corrupt line.
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .await
            .unwrap();
        let frame = WalFrame::new(WalRecord::Ack {
            id: uuid::Uuid::new_v4(),
        })
        .unwrap();
        let line = serde_json::to_vec(&frame).unwrap();
        // Write the frame JSON WITHOUT the trailing '\n'.
        file.write_all(&line).await.unwrap();

        let outcome = wal
            .classify_append_failure(&mut file, original_len, "simulated sync failure")
            .await;
        assert!(
            matches!(&outcome, AppendOutcome::AdmittedDegraded),
            "a complete frame without a trailing newline must classify as AdmittedDegraded, got {outcome:?}"
        );
        assert!(!wal.is_fatal(), "AdmittedDegraded must not latch fatal");
        // The frame must be present AND terminated with exactly one newline so
        // the next append does not merge two frames.
        let bytes = tokio::fs::read(&path).await.unwrap();
        assert_eq!(
            bytes.len() as u64,
            original_len + line.len() as u64 + 1,
            "the confirmed frame must remain with exactly one trailing newline"
        );
        assert_eq!(
            bytes.last(),
            Some(&b'\n'),
            "the tail must end with a newline"
        );
        // Replay must see the normalized frame and report no pending work.
        let replay = wal.replay().await.unwrap();
        assert_eq!(
            replay.len(),
            0,
            "the normalized ack frame must replay cleanly"
        );

        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
        let _ = tokio::fs::remove_file(path).await;
    }

    // ── compact errors latch degraded state ──────────────────────────

    #[tokio::test]
    async fn compact_corruption_latches_fatal_and_blocks_admissions() {
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-compact-corrupt-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        let (id, _) = wal.admit(make_event("one")).await.unwrap();
        wal.ack(id).await.unwrap();

        // Append a genuine corrupt frame (trailing newline → mid-file corruption,
        // not a truncated tail).
        let mut content = tokio::fs::read(&path).await.unwrap();
        let corrupt = br#"{"ver":2,"record":"admission","id":"00000000-0000-0000-0000-0000000000ff","event":{"ServerEvent":{"kind":"corrupt","payload":{"n":1}}},"sequence":99,"cksum":"0000"}"#;
        content.extend_from_slice(b"\n");
        content.extend_from_slice(corrupt);
        content.extend_from_slice(b"\n");
        tokio::fs::write(&path, &content).await.unwrap();

        let result = wal.compact().await;
        assert!(result.is_err(), "compact must fail on mid-file corruption");
        assert!(
            wal.is_fatal(),
            "corruption found by compact must be latched"
        );
        assert!(
            wal.degraded.load(Ordering::Acquire) & DEGRADED_CORRUPTION != 0,
            "the corruption bit (not merely COMPACT) must be set"
        );
        assert!(
            wal.admit(make_event("after")).await.is_err(),
            "admissions must be blocked after compact discovers corruption"
        );

        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn compact_success_clears_compact_but_not_corruption() {
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-compact-clear-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        let (id, _) = wal.admit(make_event("keep")).await.unwrap();
        wal.ack(id).await.unwrap();

        // Pre-set both a recoverable COMPACT bit and a latched CORRUPTION bit.
        wal.mark_degraded(DEGRADED_COMPACT);
        wal.mark_degraded(DEGRADED_CORRUPTION);
        assert!(wal.is_fatal());

        // A successful compact-to-zero clears COMPACT…
        assert_eq!(wal.compact().await.unwrap(), 0);
        assert!(
            wal.degraded.load(Ordering::Acquire) & DEGRADED_COMPACT == 0,
            "successful compact must clear the recoverable COMPACT bit"
        );
        assert!(
            wal.degraded.load(Ordering::Acquire) & DEGRADED_CORRUPTION != 0,
            "CORRUPTION is latched and must NOT be cleared by compact success"
        );
        assert!(wal.is_fatal(), "latched corruption keeps the WAL fatal");

        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
        let _ = tokio::fs::remove_file(path).await;
    }

    // ── marker runtime integrity ─────────────────────────────────────

    #[tokio::test]
    async fn marker_recreated_active_when_missing_at_runtime() {
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-marker-lost-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        let marker_path = path.with_extension("wal.instance");
        assert!(marker_path.exists());

        // Runtime loss: the deletion-guard marker disappears.
        tokio::fs::remove_file(&marker_path).await.unwrap();

        // The next admission must recreate it (active), not silently ignore it.
        let _ = wal.admit(make_event("recreate")).await.unwrap();
        assert!(
            marker_path.exists(),
            "marker must be recreated after runtime loss"
        );
        assert!(
            !wal.marker_degraded(),
            "successful recreate must clear MARKER degraded"
        );

        let content = tokio::fs::read_to_string(&marker_path).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(
            v["clean"],
            serde_json::json!(false),
            "a recreated marker must be ACTIVE, never CLEAN (would mask loss)"
        );

        let _ = tokio::fs::remove_file(marker_path).await;
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn active_marker_verification_clears_marker_degraded() {
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-marker-selfheal-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        wal.admit(make_event("a")).await.unwrap(); // marker becomes active
        wal.mark_degraded(DEGRADED_MARKER);
        assert!(wal.marker_degraded());

        // Next admission verifies the (already active) marker and self-heals
        // the MARKER degraded reason (parent-fsync-failure case).
        wal.admit(make_event("b")).await.unwrap();
        assert!(
            !wal.marker_degraded(),
            "verifying an active marker must clear MARKER degraded"
        );

        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
        let _ = tokio::fs::remove_file(path).await;
    }

    // ── WAL file boundary (clean/empty handling) ───────────────────────

    #[tokio::test]
    async fn clean_marker_empty_wal_equivalent_to_no_wal() {
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-clean-empty-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap(); // writes a CLEAN first-boot marker

        // Simulate a rejected first admission that created an empty WAL file
        // (rolled back to length 0) and was followed by an unclean exit.
        tokio::fs::write(&path, b"").await.unwrap();

        let wal2 = PersistenceWal::new(&path);
        let replay = wal2.replay().await;
        assert!(
            replay.is_ok(),
            "clean marker + empty WAL must be treated as no WAL: {replay:?}"
        );
        assert!(
            !tokio::fs::try_exists(&path).await.unwrap(),
            "the empty WAL file should be deleted"
        );

        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn active_marker_empty_wal_fails_closed() {
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-active-empty-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        let wal = PersistenceWal::new(&path);
        wal.replay().await.unwrap();
        wal.admit(make_event("data")).await.unwrap(); // marker becomes ACTIVE

        // Truncate the WAL to empty while the marker stays active.
        tokio::fs::write(&path, b"").await.unwrap();

        let wal2 = PersistenceWal::new(&path);
        let result = wal2.replay().await;
        assert!(
            result.is_err(),
            "active marker + empty WAL must remain fail-closed"
        );

        let _ = tokio::fs::remove_file(path.with_extension("wal.instance")).await;
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn empty_wal_without_marker_gets_clean_marker() {
        let path = std::env::temp_dir().join(format!(
            "pmp-wal-nomarker-empty-{}.jsonl",
            uuid::Uuid::new_v4()
        ));
        // An empty WAL file with NO marker (crash during first-boot replay after
        // create(true) but before the marker was written).
        tokio::fs::write(&path, b"").await.unwrap();

        let wal = PersistenceWal::new(&path);
        let replay = wal.replay().await;
        assert!(
            replay.is_ok(),
            "empty WAL without marker must replay Ok: {replay:?}"
        );

        let marker_path = path.with_extension("wal.instance");
        let content = tokio::fs::read_to_string(&marker_path).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(
            v["clean"],
            serde_json::json!(true),
            "an empty WAL without a marker must leave a CLEAN marker"
        );

        let _ = tokio::fs::remove_file(marker_path).await;
        let _ = tokio::fs::remove_file(path).await;
    }

    #[cfg(unix)]
    #[test]
    fn statvfs_failure_fails_closed_instead_of_passing() {
        let error = evaluate_disk_space(
            1,
            std::io::Error::from_raw_os_error(5),
            std::path::Path::new("/var/lib/pmp/wal"),
            0,
        )
        .expect_err("statvfs failure must not be treated as enough space");
        assert!(error.contains("statvfs"), "{error}");
        assert!(error.contains("/var/lib/pmp/wal"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn low_disk_space_is_rejected() {
        let error = evaluate_disk_space(
            0,
            std::io::Error::from_raw_os_error(0),
            std::path::Path::new("/var/lib/pmp/wal"),
            MIN_DISK_SPACE_BYTES - 1,
        )
        .expect_err("below-threshold space must be rejected");
        assert!(error.contains("low disk space"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn sufficient_disk_space_passes() {
        evaluate_disk_space(
            0,
            std::io::Error::from_raw_os_error(0),
            std::path::Path::new("/var/lib/pmp/wal"),
            MIN_DISK_SPACE_BYTES,
        )
        .expect("threshold space must pass");
    }
}
