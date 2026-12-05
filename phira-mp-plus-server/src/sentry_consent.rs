//! Sentry startup consent gate.
//!
//! Sentry is opt-in and debug-build-only. A debug build initialises it only
//! when a DSN is configured and the operator explicitly answered "yes" at an
//! interactive prompt. Release builds never read the consent file, never
//! prompt, and never initialise Sentry.
//!
//! The module is only compiled into debug builds (`#[cfg(debug_assertions)]`
//! in `lib.rs`), so release binaries do not contain the consent file I/O or
//! prompt logic at all.

use std::io;
use std::path::{Path, PathBuf};

/// File name (under the data directory) that records the operator's answer.
pub const SENTRY_CONSENT_FILE: &str = "sentry_consent";

/// Exact prompt shown once when a DSN is configured and no decision exists.
pub const SENTRY_CONSENT_PROMPT: &str = "是否同意将您的实例运行中的错误信息与我们共享，共同改进 Phira-mp-plus？我们保证不会向第三方共享相关信息。";

/// Persisted consent state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SentryConsent {
    Undecided,
    Granted,
    Denied,
}

impl SentryConsent {
    /// Parse the consent file contents. Anything that is not an explicit
    /// yes/no is treated as undecided (fail closed: no reporting).
    pub fn from_file_contents(contents: &str) -> Self {
        match contents.trim().to_ascii_lowercase().as_str() {
            "yes" | "y" => Self::Granted,
            "no" | "n" => Self::Denied,
            _ => Self::Undecided,
        }
    }

    /// Contents persisted to disk. `Undecided` is never written.
    pub fn as_file_contents(self) -> Option<&'static str> {
        match self {
            Self::Granted => Some("yes"),
            Self::Denied => Some("no"),
            Self::Undecided => None,
        }
    }
}

/// Resolve the effective DSN. The environment variable wins over the config
/// file (matching the previous behaviour); empty values are ignored.
pub fn resolve_dsn(config_dsn: Option<&str>, env_dsn: Option<&str>) -> Option<String> {
    env_dsn
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            config_dsn
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
}

/// The pure consent gate: debug build + DSN + explicit "yes".
///
/// Kept separate from terminal/JSON concerns so the release-build matrix can
/// be unit-tested (`build_is_debug = false` must always disable Sentry).
pub fn sentry_enabled(build_is_debug: bool, dsn_present: bool, consent: SentryConsent) -> bool {
    build_is_debug && dsn_present && consent == SentryConsent::Granted
}

/// Result of the full startup decision, including when to ask the operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SentryStartupDecision {
    Disabled,
    Prompt,
    Enabled,
}

/// Decide what to do at startup.
///
/// Non-interactive and JSON output modes never prompt and never initialise
/// Sentry, even when a previous interactive run recorded consent. This keeps
/// automated/structured-log starts free of consent prompts and Sentry network
/// side effects.
pub fn startup_decision(
    build_is_debug: bool,
    dsn_present: bool,
    consent: SentryConsent,
    interactive_tty: bool,
    json_mode: bool,
) -> SentryStartupDecision {
    if !build_is_debug || !dsn_present || !interactive_tty || json_mode {
        return SentryStartupDecision::Disabled;
    }

    match consent {
        SentryConsent::Granted => SentryStartupDecision::Enabled,
        SentryConsent::Denied => SentryStartupDecision::Disabled,
        SentryConsent::Undecided => SentryStartupDecision::Prompt,
    }
}

/// Path of the consent file under the server data directory.
pub fn consent_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SENTRY_CONSENT_FILE)
}

/// Read the persisted consent state. Missing or unreadable files are
/// undecided; an invalid file never grants consent.
pub fn read_consent(path: &Path) -> SentryConsent {
    std::fs::read_to_string(path)
        .map(|contents| SentryConsent::from_file_contents(&contents))
        .unwrap_or(SentryConsent::Undecided)
}

/// Persist a yes/no answer atomically.
///
/// The value is written to a unique temporary file in the same directory,
/// flushed and fsynced, then renamed over the target. Readers therefore see
/// either the old complete value or the new complete value, never a partial
/// file. Concurrent instances race at the rename level (last writer wins);
/// each write is still atomic.
pub fn write_consent(path: &Path, consent: SentryConsent) -> io::Result<()> {
    let contents = consent.as_file_contents().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot persist an undecided Sentry consent",
        )
    })?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "consent path has no parent"))?;
    std::fs::create_dir_all(parent)?;

    let temp = parent.join(format!(
        ".{}.{}.{}.tmp",
        SENTRY_CONSENT_FILE,
        std::process::id(),
        uuid::Uuid::new_v4()
    ));

    let result = (|| -> io::Result<()> {
        use std::io::Write;

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(contents.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)?;
        #[cfg(unix)]
        {
            // Best-effort durability of the directory entry; the rename
            // itself is the atomicity boundary.
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{
        consent_path, read_consent, resolve_dsn, sentry_enabled, startup_decision, write_consent,
        SentryConsent, SentryStartupDecision,
    };
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "pmp-sentry-consent-{label}-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn consent_file_contents_are_strict() {
        assert_eq!(
            SentryConsent::from_file_contents("yes\n"),
            SentryConsent::Granted
        );
        assert_eq!(
            SentryConsent::from_file_contents(" NO "),
            SentryConsent::Denied
        );
        assert_eq!(
            SentryConsent::from_file_contents("maybe"),
            SentryConsent::Undecided
        );
        assert_eq!(
            SentryConsent::from_file_contents(""),
            SentryConsent::Undecided
        );
    }

    #[test]
    fn environment_dsn_wins_and_empty_values_are_ignored() {
        assert_eq!(
            resolve_dsn(Some("https://config/1"), Some(" https://env/1 ")).as_deref(),
            Some("https://env/1")
        );
        assert_eq!(
            resolve_dsn(Some(" https://config/1 "), Some("   ")).as_deref(),
            Some("https://config/1")
        );
        assert_eq!(resolve_dsn(None, None), None);
        assert_eq!(resolve_dsn(Some(""), Some("")), None);
    }

    #[test]
    fn release_build_never_enables_sentry() {
        // Correction to DEC-14: Sentry is debug-build-only. A recorded "yes"
        // must not enable reporting in a release build.
        assert!(!sentry_enabled(false, true, SentryConsent::Granted));
        assert_eq!(
            startup_decision(false, true, SentryConsent::Granted, true, false),
            SentryStartupDecision::Disabled
        );
    }

    #[test]
    fn sentry_enabled_requires_dsn_and_explicit_consent() {
        assert!(sentry_enabled(true, true, SentryConsent::Granted));
        assert!(!sentry_enabled(true, false, SentryConsent::Granted));
        assert!(!sentry_enabled(true, true, SentryConsent::Undecided));
        assert!(!sentry_enabled(true, true, SentryConsent::Denied));
    }

    #[test]
    fn startup_decision_matrix() {
        // Debug + DSN + interactive => ask exactly when undecided.
        assert_eq!(
            startup_decision(true, true, SentryConsent::Undecided, true, false),
            SentryStartupDecision::Prompt
        );
        assert_eq!(
            startup_decision(true, true, SentryConsent::Granted, true, false),
            SentryStartupDecision::Enabled
        );
        assert_eq!(
            startup_decision(true, true, SentryConsent::Denied, true, false),
            SentryStartupDecision::Disabled
        );

        // No DSN => never prompt / never enable.
        assert_eq!(
            startup_decision(true, false, SentryConsent::Undecided, true, false),
            SentryStartupDecision::Disabled
        );

        // Non-TTY => never prompt / never enable, even with recorded consent.
        for consent in [
            SentryConsent::Undecided,
            SentryConsent::Granted,
            SentryConsent::Denied,
        ] {
            assert_eq!(
                startup_decision(true, true, consent, false, false),
                SentryStartupDecision::Disabled
            );
        }

        // JSON output mode behaves like non-TTY.
        for consent in [
            SentryConsent::Undecided,
            SentryConsent::Granted,
            SentryConsent::Denied,
        ] {
            assert_eq!(
                startup_decision(true, true, consent, true, true),
                SentryStartupDecision::Disabled
            );
        }
    }

    #[test]
    fn consent_file_roundtrip_is_atomic_and_overwrites() {
        let dir = TempDir::new("roundtrip");
        let path = consent_path(&dir.0);

        assert_eq!(read_consent(&path), SentryConsent::Undecided);

        write_consent(&path, SentryConsent::Granted).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "yes",
            "consent file must contain exactly the persisted answer"
        );
        assert_eq!(read_consent(&path), SentryConsent::Granted);

        write_consent(&path, SentryConsent::Denied).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "no");
        assert_eq!(read_consent(&path), SentryConsent::Denied);

        // No temporary files are left behind after a successful rename.
        let leftovers: Vec<_> = std::fs::read_dir(&dir.0)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != super::SENTRY_CONSENT_FILE)
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }

    #[test]
    fn invalid_consent_file_fails_closed() {
        let dir = TempDir::new("invalid");
        let path = consent_path(&dir.0);
        std::fs::write(&path, "definitely").unwrap();
        assert_eq!(read_consent(&path), SentryConsent::Undecided);
    }

    #[test]
    fn undecided_cannot_be_persisted() {
        let dir = TempDir::new("undecided");
        let path = consent_path(&dir.0);
        assert!(write_consent(&path, SentryConsent::Undecided).is_err());
        assert!(!path.exists());
    }
}
