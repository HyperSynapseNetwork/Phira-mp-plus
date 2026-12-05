use anyhow::Result;
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use tokio::sync::mpsc;
use tracing::warn;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

/// Log-stream channel for OpenUDS external tools.
///
/// The sender is stored during `init()`; the OpenUDS server takes the
/// receiver via [`take_openuds_log_rx`] and forwards formatted log lines to
/// sessions subscribed to the `"logs"` stream.  Bounded (drop-oldest when the
/// broker is slow, matching the TUI channel) so the tracing subscriber never
/// blocks.
static OPENUDS_LOG_TX: OnceLock<mpsc::Sender<crate::history::LogHistoryEntry>> = OnceLock::new();
static OPENUDS_LOG_RX: OnceLock<Mutex<Option<mpsc::Receiver<crate::history::LogHistoryEntry>>>> =
    OnceLock::new();

enum ChannelWriter {
    Sink,
    Channel(mpsc::Sender<String>, Vec<u8>),
}

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Sink => Ok(buf.len()),
            Self::Channel(_, pending) => {
                pending.extend_from_slice(buf);
                Ok(buf.len())
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Self::Channel(tx, pending) = self {
            if !pending.is_empty() {
                let message = String::from_utf8_lossy(pending).into_owned();
                pending.clear();
                // 使用 try_send 避免 tracing subscriber 阻塞；channel 满时丢弃旧日志
                let _ = tx.try_send(message);
            }
        }
        Ok(())
    }
}

impl Drop for ChannelWriter {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

struct ChannelWriterFactory(Option<mpsc::Sender<String>>);

impl<'a> fmt::MakeWriter<'a> for ChannelWriterFactory {
    type Writer = ChannelWriter;

    fn make_writer(&'a self) -> Self::Writer {
        match &self.0 {
            Some(tx) => ChannelWriter::Channel(tx.clone(), Vec::new()),
            None => ChannelWriter::Sink,
        }
    }
}

/// OpenUDS 日志输出与 `logs.history` 共用同一个 occurrence 入口，
/// 因而 history 和 live stream 对同一日志使用完全相同的 `seq`。
struct OpenUdsHistoryWriterFactory(mpsc::Sender<crate::history::LogHistoryEntry>);

impl<'a> fmt::MakeWriter<'a> for OpenUdsHistoryWriterFactory {
    type Writer = OpenUdsHistorySink;

    fn make_writer(&'a self) -> Self::Writer {
        OpenUdsHistorySink {
            tx: self.0.clone(),
            pending: Vec::new(),
        }
    }
}

struct OpenUdsHistorySink {
    tx: mpsc::Sender<crate::history::LogHistoryEntry>,
    pending: Vec<u8>,
}

impl Write for OpenUdsHistorySink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            let line = String::from_utf8_lossy(&self.pending).into_owned();
            self.pending.clear();
            let entry = crate::history::push_log(line);
            let _ = self.tx.try_send(entry);
        }
        Ok(())
    }
}

impl Drop for OpenUdsHistorySink {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

struct StdoutWriter(bool);

impl<'a> fmt::MakeWriter<'a> for StdoutWriter {
    type Writer = Box<dyn Write + Send + Sync>;

    fn make_writer(&'a self) -> Self::Writer {
        if self.0 {
            Box::new(io::sink())
        } else {
            Box::new(io::stdout())
        }
    }
}

// ── Rate Limiting Layer ──

/// Limits log events per-module per-second to prevent log storms.
///
/// When a module exceeds `burst` events in a rolling 1-second window,
/// subsequent events are suppressed until the next window.  A summary
/// line is emitted once per suppressed batch.
#[derive(Clone)]
pub struct RateLimitLayer {
    burst: u32,
}

impl RateLimitLayer {
    pub fn new(burst: u32) -> Self {
        Self { burst }
    }
}

const RATE_LIMIT_BURST: u32 = 100;

impl<S> tracing_subscriber::Layer<S> for RateLimitLayer
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn enabled(
        &self,
        metadata: &tracing::Metadata<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        // Always allow errors and warnings through.
        if *metadata.level() <= tracing::Level::WARN {
            return true;
        }
        RATE_LIMITER.check(metadata.target(), self.burst)
    }
}

static RATE_LIMITER: std::sync::LazyLock<LogRateLimiter> =
    std::sync::LazyLock::new(LogRateLimiter::new);

struct LogRateLimiter {
    buckets: std::sync::Mutex<HashMap<String, RateBucket>>,
}

struct RateBucket {
    count: u32,
    window_start: Instant,
    suppressed: bool,
}

impl LogRateLimiter {
    fn new() -> Self {
        Self {
            buckets: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn check(&self, target: &str, burst: u32) -> bool {
        let mut buckets = self.buckets.lock().unwrap();
        let now = Instant::now();
        let bucket = buckets.entry(target.to_string()).or_insert(RateBucket {
            count: 0,
            window_start: now,
            suppressed: false,
        });

        if now.duration_since(bucket.window_start).as_secs() >= 1 {
            // New window.
            bucket.count = 0;
            bucket.window_start = now;
            bucket.suppressed = false;
        }

        bucket.count += 1;
        if bucket.count <= burst {
            true
        } else {
            if !bucket.suppressed {
                bucket.suppressed = true;
                tracing::warn!(target, burst, "rate limit: suppressing excess logs");
            }
            false
        }
    }
}

// ── Sensitive Data Filter Layer ──

/// A secret-bearing key and the text substituted for the whole `key=value` run.
struct SecretPattern {
    key: &'static str,
    replacement: &'static str,
    /// Header-style values run to end of line; query-style values stop at the
    /// first delimiter.
    line_value: bool,
}

const SENSITIVE_REDACTIONS: &[SecretPattern] = &[
    // Query-param style
    SecretPattern {
        key: "token=",
        replacement: "token=[REDACTED]",
        line_value: false,
    },
    // JSON-escaped `token=` (`token\u003d`). Some JSON encoders escape `=` this
    // way, so the plain pattern above would miss the secret entirely.
    SecretPattern {
        key: "token\\u003d",
        replacement: "token=[REDACTED]",
        line_value: false,
    },
    SecretPattern {
        key: "password=",
        replacement: "password=[REDACTED]",
        line_value: false,
    },
    SecretPattern {
        key: "password\\u003d",
        replacement: "password=[REDACTED]",
        line_value: false,
    },
    SecretPattern {
        key: "admin_token=",
        replacement: "admin_token=[REDACTED]",
        line_value: false,
    },
    SecretPattern {
        key: "access_token=",
        replacement: "access_token=[REDACTED]",
        line_value: false,
    },
    SecretPattern {
        key: "refresh_token=",
        replacement: "refresh_token=[REDACTED]",
        line_value: false,
    },
    // Header style
    SecretPattern {
        key: "authorization:",
        replacement: "authorization: [REDACTED]",
        line_value: true,
    },
    SecretPattern {
        key: "x-phira-token:",
        replacement: "x-phira-token: [REDACTED]",
        line_value: true,
    },
    // JSON-escaped `authorization:` / `token:` (`authorization\u003a`,
    // `x-phira-token\u003a`). Keep this after the plain header patterns; the
    // cursor still picks the earliest match, but the order documents intent.
    SecretPattern {
        key: "authorization\\u003a",
        replacement: "authorization: [REDACTED]",
        line_value: true,
    },
    SecretPattern {
        key: "token\\u003a",
        replacement: "token: [REDACTED]",
        line_value: true,
    },
    // Bare scheme token
    SecretPattern {
        key: "bearer ",
        replacement: "bearer [REDACTED]",
        line_value: false,
    },
];

fn is_query_delimiter(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\t' | '"' | '\'' | '&' | ']' | ')' | ',' | ';' | '\r' | '\n'
    )
}

/// Redact sensitive patterns from a log message string.
///
/// Single pass with a monotonically advancing cursor over the original
/// message. The previous implementation searched a lowercased copy, replaced
/// in place, and looped until no match remained — but the replacement itself
/// (`token=[REDACTED]`) still contained `token=`, so it kept matching and
/// growing the buffer until OOM, and lowercasing could shift byte offsets.
///
/// ASCII-only case folding keeps byte offsets aligned with the original and
/// pattern matches always start on a UTF-8 character boundary.
pub fn redact_sensitive(message: &str) -> String {
    redact_sensitive_with(message, false)
}

/// `json_mode` stops a secret at the closing quote of the surrounding JSON
/// string instead of swallowing the rest of the line, so structured logs stay
/// parseable.
fn redact_sensitive_with(message: &str, json_mode: bool) -> String {
    let lower = message.to_ascii_lowercase();
    let mut out = String::with_capacity(message.len());
    let mut cursor = 0usize;
    while cursor < message.len() {
        let mut best: Option<(usize, &'static SecretPattern)> = None;
        for pattern in SENSITIVE_REDACTIONS {
            if let Some(relative) = lower[cursor..].find(pattern.key) {
                let position = cursor + relative;
                if best.is_none_or(|(current, _)| position < current) {
                    best = Some((position, pattern));
                }
            }
        }
        let Some((position, pattern)) = best else {
            out.push_str(&message[cursor..]);
            break;
        };
        out.push_str(&message[cursor..position]);
        out.push_str(pattern.replacement);

        // Skip the secret itself so the replacement cannot re-match.
        let mut value_start = position + pattern.key.len();
        while let Some(ch) = message[value_start..].chars().next() {
            if ch == ' ' || ch == '\t' {
                value_start += ch.len_utf8();
            } else {
                break;
            }
        }
        // Idempotency: an already-redacted value must be skipped as a whole,
        // otherwise the `]` would be re-scanned and duplicated.
        const MARKER: &str = "[REDACTED]";
        if message[value_start..].starts_with(MARKER) {
            cursor = value_start + MARKER.len();
            continue;
        }
        let value_end = scan_value_end(message, value_start, pattern.line_value, json_mode);
        cursor = value_end.max(value_start);
    }
    out
}

/// Find the end of a secret value, honouring backslash escapes.
fn scan_value_end(message: &str, start: usize, line_value: bool, json_mode: bool) -> usize {
    let mut escaped = false;
    for (offset, ch) in message[start..].char_indices() {
        let position = start + offset;
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '\n' || ch == '\r' {
            return position;
        }
        if json_mode && ch == '"' {
            // Closing quote of the JSON string that contains the secret.
            return position;
        }
        if !line_value && is_query_delimiter(ch) {
            return position;
        }
    }
    message.len()
}

/// Writer wrapper that redacts complete log lines before they reach the sink.
///
/// Formatting may call `write` more than once per line, so bytes are buffered
/// until a newline and only then redacted and forwarded; a secret split across
/// two writes therefore cannot leak half of itself.
struct RedactingWriter<W: Write> {
    inner: W,
    buffer: String,
}

impl<W: Write> RedactingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            buffer: String::new(),
        }
    }
}

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buffer.push_str(&String::from_utf8_lossy(buf));
        while let Some(index) = self.buffer.find('\n') {
            let line: String = self.buffer.drain(..=index).collect();
            self.inner.write_all(redact_line(&line).as_bytes())?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            self.inner.write_all(redact_line(&line).as_bytes())?;
        }
        self.inner.flush()
    }
}

impl<W: Write> Drop for RedactingWriter<W> {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

/// Structured JSON logs must stay valid JSON, so the closing quote of the
/// enclosing string terminates a redacted value.
fn redact_line(line: &str) -> String {
    let json_mode = line.trim_start().starts_with('{');
    redact_sensitive_with(line, json_mode)
}

struct RedactingMakeWriter<M>(M);

impl<'a, M: fmt::MakeWriter<'a>> fmt::MakeWriter<'a> for RedactingMakeWriter<M> {
    type Writer = RedactingWriter<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter::new(self.0.make_writer())
    }
}

/// Take the OpenUDS log-stream receiver.  Returns `None` on the first call
/// after the receiver was already claimed, or if `init()` has not run.
pub fn take_openuds_log_rx() -> Option<mpsc::Receiver<crate::history::LogHistoryEntry>> {
    let lock = OPENUDS_LOG_RX.get_or_init(|| Mutex::new(None));
    lock.lock().unwrap().take()
}

/// Result of one log retention pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LogCleanupReport {
    /// Files successfully archived or deleted.
    pub handled: usize,
    /// Archive or deletion operations that failed. Each failure is also logged
    /// with the affected path and the underlying error.
    pub failed: usize,
}

impl LogCleanupReport {
    pub fn is_clean(&self) -> bool {
        self.failed == 0
    }
}

/// 每日日志归档 + 保留清理。按文件名前缀过滤，只处理本服务产出的轮转文件
/// （`{file_name}.YYYY-MM-DD-HH` 与归档 `{file_name}.YYYY-MM-DD.tar.gz`）。
///
/// - 已完成日（日期早于今天）的轮转文件 → 打成 `{file_name}.YYYY-MM-DD.tar.gz`，
///   删除原文（当天文件保持明文可读）；
/// - 超过 `retention_days` 天的明文/归档文件 → 删除（0 = 不清理）。
///
/// 返回成功处理数与失败数，失败路径会单独 `warn!` 记录。
pub fn cleanup_old_logs(log_dir: &Path, file_name: &str, retention_days: u32) -> LogCleanupReport {
    if retention_days == 0 {
        return LogCleanupReport::default();
    }
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let delete_cutoff = now_secs.saturating_sub(retention_days as i64 * 86_400);
    let today = chrono::Local::now().date_naive();

    let entries = match std::fs::read_dir(log_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return LogCleanupReport::default();
        }
        Err(err) => {
            warn!(
                path = %log_dir.display(),
                %err,
                "failed to read log directory for retention cleanup"
            );
            return LogCleanupReport {
                handled: 0,
                failed: 1,
            };
        }
    };
    let prefix = format!("{file_name}.");
    let mut by_day: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut to_delete: Vec<PathBuf> = Vec::new();
    let mut failed = 0usize;

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                warn!(
                    path = %log_dir.display(),
                    %err,
                    "failed to read a log directory entry"
                );
                failed += 1;
                continue;
            }
        };
        let path = entry.path();
        let name_str = entry.file_name().to_string_lossy().to_string();
        if !name_str.starts_with(&prefix) {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(err) => {
                warn!(
                    path = %path.display(),
                    %err,
                    "failed to read log file metadata for retention cleanup"
                );
                failed += 1;
                continue;
            }
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta
            .modified()
            .map(|m| {
                m.duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0)
            })
            .unwrap_or(0);

        if mtime < delete_cutoff {
            to_delete.push(path);
            continue;
        }
        // 已完成日的明文轮转文件（`YYYY-MM-DD-HH`）按日期分组，待打包。
        if let Some(rest) = name_str.strip_prefix(&prefix) {
            if let Some(date) = rest.get(..10) {
                if let Ok(day) = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d") {
                    if day < today {
                        by_day.entry(date.to_string()).or_default().push(path);
                    }
                }
            }
        }
    }

    let mut handled = 0;
    for (day, files) in by_day {
        match bundle_day(log_dir, file_name, &day, &files) {
            Ok(()) => handled += 1,
            Err(err) => {
                failed += 1;
                warn!(
                    archive = %log_dir.join(format!("{file_name}.{day}.tar.gz")).display(),
                    day = %day,
                    %err,
                    "failed to archive completed log day"
                );
            }
        }
    }
    for path in to_delete {
        match std::fs::remove_file(&path) {
            Ok(()) => handled += 1,
            Err(err) => {
                failed += 1;
                warn!(
                    path = %path.display(),
                    %err,
                    "failed to delete expired log file"
                );
            }
        }
    }
    LogCleanupReport { handled, failed }
}

/// 把一天的轮转日志打包成 `{file_name}.{day}.tar.gz` 并删除原文。
fn bundle_day(
    log_dir: &Path,
    file_name: &str,
    day: &str,
    files: &[PathBuf],
) -> std::io::Result<()> {
    use flate2::write::GzEncoder;
    use flate2::Compression;

    let archive = log_dir.join(format!("{file_name}.{day}.tar.gz"));
    let gz = std::fs::File::create(&archive)?;
    let encoder = GzEncoder::new(gz, Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for file in files {
        let name = file
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        builder.append_path_with_name(file, &name)?;
    }
    let encoder = builder.into_inner()?;
    encoder.finish()?;
    for file in files {
        std::fs::remove_file(file).map_err(|err| {
            std::io::Error::new(
                err.kind(),
                format!("remove archived log '{}': {err}", file.display()),
            )
        })?;
    }
    Ok(())
}

/// Keeps the non-blocking file writer and (when enabled) the Sentry client
/// alive for the process lifetime.
pub struct LogGuard {
    _worker: WorkerGuard,
    #[cfg(feature = "sentry")]
    _sentry: Option<sentry::ClientInitGuard>,
}

/// Sentry's tracing layer. The `layer()` helper is marked deprecated in
/// newer sentry-tracing releases in favour of the split span/log layers, but
/// the pinned 0.49 line only ships this entry point; keep the narrow allow
/// instead of silently dropping the integration.
#[cfg(all(feature = "sentry", debug_assertions))]
#[allow(deprecated)]
fn sentry_tracing_layer() -> sentry::integrations::tracing::SentryLayer<tracing_subscriber::Registry>
{
    sentry::integrations::tracing::layer()
}

pub fn init(
    file_name: &str,
    tui_tx: Option<mpsc::Sender<String>>,
    sentry_dsn: Option<String>,
) -> Result<LogGuard> {
    let log_dir = Path::new("log");
    if log_dir.exists() && !log_dir.is_dir() {
        anyhow::bail!("'log' exists and is not a directory");
    }
    std::fs::create_dir_all(log_dir)?;

    // Initialise Sentry BEFORE the subscriber so its tracing layer is part of
    // the registry it will observe; the previous order installed logging first
    // and the integration never saw the emitted events.
    //
    // Sentry is debug-build-only. The caller (`main`) has already applied the
    // DSN/consent/TTY gate; release builds skip this block at compile time even
    // when the `sentry` feature is enabled, so no network side effects exist.
    #[cfg(all(feature = "sentry", debug_assertions))]
    let (sentry_guard, sentry_layer) = match sentry_dsn {
        Some(dsn) => {
            let mut opts = sentry::ClientOptions::default();
            // The six-axis `server` version is the authoritative release name.
            opts.release = Some(std::borrow::Cow::Owned(
                crate::version_info::server_version(),
            ));
            // Sentry only runs in debug builds, so this is always `debug`.
            opts.environment = Some(std::borrow::Cow::Borrowed("debug"));
            // Never ship user identifiers/IPs by default.
            opts.send_default_pii = false;
            let guard = sentry::init((dsn, opts));
            (Some(guard), Some(sentry_tracing_layer()))
        }
        None => (None, None),
    };
    #[cfg(all(feature = "sentry", not(debug_assertions)))]
    let (sentry_guard, sentry_layer): (
        Option<sentry::ClientInitGuard>,
        Option<sentry::integrations::tracing::SentryLayer<tracing_subscriber::Registry>>,
    ) = {
        let _ = sentry_dsn;
        (None, None)
    };
    #[cfg(not(feature = "sentry"))]
    let sentry_layer: Option<tracing_subscriber::layer::Identity> = {
        let _ = sentry_dsn;
        None
    };

    let (file_writer, guard) =
        tracing_appender::non_blocking(tracing_appender::rolling::hourly(log_dir, file_name));
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"))
        .add_directive("hyper=info".parse()?)
        .add_directive("rustls=info".parse()?)
        .add_directive("isahc=info".parse()?)
        .add_directive("h2=info".parse()?)
        .add_directive("reqwest=info".parse()?)
        .add_directive("wasmtime=info".parse()?);

    let has_tui = tui_tx.is_some();
    let log_format = std::env::var("RUST_LOG_FORMAT").unwrap_or_default();

    // Create the OpenUDS log-stream channel.  The broker task is started by
    // the OpenUDS server via take_openuds_log_rx(); if no OpenUDS server is
    // enabled, the sender's channel is never read and the broker never runs.
    let (openuds_log_tx, openuds_log_rx) = mpsc::channel::<crate::history::LogHistoryEntry>(1024);
    let _ = OPENUDS_LOG_TX.set(openuds_log_tx);
    *OPENUDS_LOG_RX
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap() = Some(openuds_log_rx);

    if log_format == "json" {
        // JSON structured output (machine-parseable, for production).
        // 文件层跟随 RUST_LOG（默认 info）；需要全量 trace 时设 RUST_LOG=trace。
        let json_file_layer = fmt::layer()
            .json()
            .with_writer(RedactingMakeWriter(file_writer))
            .with_ansi(false)
            .with_current_span(true)
            .with_span_list(true)
            .with_filter(filter.clone());
        let stdout_layer = fmt::layer()
            .json()
            .with_writer(RedactingMakeWriter(StdoutWriter(has_tui)))
            .with_ansi(false)
            .with_current_span(true)
            .with_span_list(true)
            .with_filter(filter.clone());
        let tui_layer = fmt::layer()
            .with_writer(RedactingMakeWriter(ChannelWriterFactory(tui_tx)))
            .with_ansi(false)
            .with_filter(filter.clone());
        // OpenUDS live + history share one occurrence sequence. Exclude benchmark
        // bursts so the bounded history/live channel remains operationally useful.
        let mut openuds_filter = filter.clone();
        if let Ok(directive) = "phira_mp_plus_server::benchmark=off".parse() {
            openuds_filter = openuds_filter.add_directive(directive);
        }
        let openuds_layer = fmt::layer()
            .with_writer(RedactingMakeWriter(OpenUdsHistoryWriterFactory(
                OPENUDS_LOG_TX.get().unwrap().clone(),
            )))
            .with_ansi(false)
            .with_filter(openuds_filter);
        tracing_subscriber::registry()
            .with(sentry_layer)
            .with(RateLimitLayer::new(RATE_LIMIT_BURST))
            .with(json_file_layer)
            .with(stdout_layer)
            .with(tui_layer)
            .with(openuds_layer)
            .init();
    } else {
        // Human-readable text output (default).
        // 文件层跟随 RUST_LOG（默认 info）；需要全量 trace 时设 RUST_LOG=trace。
        let file_layer = fmt::layer()
            .with_writer(RedactingMakeWriter(file_writer))
            .with_ansi(false)
            .with_filter(filter.clone());
        let stdout_layer = fmt::layer()
            .with_writer(RedactingMakeWriter(StdoutWriter(has_tui)))
            .with_ansi(false)
            .with_filter(filter.clone());
        let tui_layer = fmt::layer()
            .with_writer(RedactingMakeWriter(ChannelWriterFactory(tui_tx)))
            .with_ansi(false)
            .with_filter(filter.clone());
        let mut openuds_filter = filter.clone();
        if let Ok(directive) = "phira_mp_plus_server::benchmark=off".parse() {
            openuds_filter = openuds_filter.add_directive(directive);
        }
        let openuds_layer = fmt::layer()
            .with_writer(RedactingMakeWriter(OpenUdsHistoryWriterFactory(
                OPENUDS_LOG_TX.get().unwrap().clone(),
            )))
            .with_ansi(false)
            .with_filter(openuds_filter);
        tracing_subscriber::registry()
            .with(sentry_layer)
            .with(RateLimitLayer::new(RATE_LIMIT_BURST))
            .with(file_layer)
            .with(stdout_layer)
            .with(tui_layer)
            .with(openuds_layer)
            .init();
    }

    Ok(LogGuard {
        _worker: guard,
        #[cfg(feature = "sentry")]
        _sentry: sentry_guard,
    })
}

#[cfg(test)]
mod redaction_tests {
    use super::{redact_sensitive, RedactingWriter};
    use std::io::Write;

    #[test]
    fn query_secret_is_replaced_without_re_matching() {
        // Regression: the old loop re-matched its own replacement and grew the
        // string until OOM.
        assert_eq!(
            redact_sensitive("req token=abc123&next=1 done"),
            "req token=[REDACTED]&next=1 done"
        );
    }

    #[test]
    fn repeated_pattern_stays_bounded() {
        let input = "token=secret ".repeat(1000);
        let output = redact_sensitive(&input);
        assert!(output.len() < input.len() + 16 * 1000);
        assert!(!output.contains("secret"));
    }

    #[test]
    fn authorization_header_consumes_the_whole_line() {
        assert_eq!(
            redact_sensitive("authorization: Bearer abc.def\nnext line"),
            "authorization: [REDACTED]\nnext line"
        );
        assert_eq!(
            redact_sensitive("Authorization: Basic dXNlcjpwYXNz"),
            "authorization: [REDACTED]"
        );
    }

    #[test]
    fn multiple_secrets_are_all_redacted() {
        let output = redact_sensitive("password=hunter2 access_token=xyz bearer qqq");
        assert!(!output.contains("hunter2"));
        assert!(!output.contains("xyz"));
        assert!(!output.contains("qqq"));
    }

    #[test]
    fn redaction_is_idempotent() {
        let once = redact_sensitive("token=abc");
        assert_eq!(redact_sensitive(&once), once);
    }

    #[test]
    fn unicode_text_does_not_panic_or_shift() {
        assert_eq!(
            redact_sensitive("用户=测试 token=秘密 结束"),
            "用户=测试 token=[REDACTED] 结束"
        );
    }

    #[test]
    fn json_log_lines_stay_parseable() {
        let line =
            r#"{"level":"INFO","fields":{"message":"authorization: Bearer abc"},"target":"x"}"#;
        let redacted = super::redact_line(line);
        assert!(redacted.contains("authorization: [REDACTED]"));
        serde_json::from_str::<serde_json::Value>(&redacted).expect("valid JSON after redaction");

        let query = r#"{"fields":{"message":"token=abc&x=1"},"level":"INFO"}"#;
        let redacted = super::redact_line(query);
        assert!(redacted.contains("token=[REDACTED]&x=1"));
        serde_json::from_str::<serde_json::Value>(&redacted).expect("valid JSON after redaction");
    }

    #[test]
    fn json_escaped_equals_key_is_redacted() {
        // Negative control: raw JSON encodes `=` as `\u003d`, which the plain
        // `token=` pattern does not match. Without the escaped pattern the
        // secret below leaked verbatim.
        let line =
            r#"{"level":"INFO","fields":{"message":"token\u003dabc123&next\u003d1"},"target":"x"}"#;
        let redacted = super::redact_line(line);
        assert!(!redacted.contains("abc123"), "{redacted}");
        assert!(redacted.contains("token=[REDACTED]"), "{redacted}");
        serde_json::from_str::<serde_json::Value>(&redacted).expect("valid JSON after redaction");
    }

    #[test]
    fn json_escaped_colon_header_is_redacted() {
        // `authorization\u003a` is the JSON-escaped form of `authorization:`.
        let line = r#"{"level":"INFO","fields":{"message":"authorization\u003a Bearer abc.def"},"target":"x"}"#;
        let redacted = super::redact_line(line);
        assert!(!redacted.contains("abc.def"), "{redacted}");
        assert!(redacted.contains("authorization: [REDACTED]"), "{redacted}");
        serde_json::from_str::<serde_json::Value>(&redacted).expect("valid JSON after redaction");

        let token =
            r#"{"level":"INFO","fields":{"message":"x-phira-token\u003a qqq"},"target":"x"}"#;
        let redacted = super::redact_line(token);
        assert!(!redacted.contains("qqq"), "{redacted}");
        assert!(redacted.contains("token: [REDACTED]"), "{redacted}");
        serde_json::from_str::<serde_json::Value>(&redacted).expect("valid JSON after redaction");
    }

    #[test]
    fn escaped_patterns_stay_bounded_and_idempotent() {
        let input = r"token\u003dsecret ".repeat(1000);
        let output = redact_sensitive(&input);
        assert!(output.len() < input.len() + 16 * 1000);
        assert!(!output.contains("secret"));
        assert_eq!(redact_sensitive(&output), output);
    }

    #[test]
    fn writer_redacts_even_when_a_line_arrives_in_two_writes() {
        let mut sink = Vec::new();
        {
            let mut writer = RedactingWriter::new(&mut sink);
            writer.write_all(b"debug token=ab").unwrap();
            writer.write_all(b"c123\n").unwrap();
        }
        let text = String::from_utf8(sink).unwrap();
        assert_eq!(text, "debug token=[REDACTED]\n");
    }
}

#[cfg(test)]
mod retention_tests {
    use super::cleanup_old_logs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_log_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "pmp-log-retention-{tag}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temporary log directory");
        dir
    }

    fn cleanup(dir: &Path) {
        std::fs::remove_dir_all(dir).expect("remove temporary log directory");
    }

    #[test]
    fn completed_day_is_archived_and_counted() {
        let dir = temp_log_dir("success");
        let log_name = "pmp-test";
        let source = dir.join(format!("{log_name}.2020-01-01-00"));
        std::fs::write(&source, b"line\n").expect("write log fixture");

        let report = cleanup_old_logs(&dir, log_name, 7);
        assert_eq!(report.handled, 1);
        assert_eq!(report.failed, 0);
        assert!(report.is_clean());
        assert!(dir.join(format!("{log_name}.2020-01-01.tar.gz")).is_file());
        assert!(!source.exists());
        cleanup(&dir);
    }

    #[test]
    fn archive_failure_is_counted_and_reported() {
        let dir = temp_log_dir("failure");
        let log_name = "pmp-test";
        let source = dir.join(format!("{log_name}.2020-01-01-00"));
        std::fs::write(&source, b"line\n").expect("write log fixture");
        // A directory at the archive path makes `File::create` fail
        // deterministically, regardless of the test user's privileges.
        std::fs::create_dir(dir.join(format!("{log_name}.2020-01-01.tar.gz")))
            .expect("create blocking archive directory");

        let report = cleanup_old_logs(&dir, log_name, 7);
        assert_eq!(report.handled, 0);
        assert_eq!(report.failed, 1);
        assert!(!report.is_clean());
        assert!(source.exists(), "source must survive a failed archive");
        cleanup(&dir);
    }
}
