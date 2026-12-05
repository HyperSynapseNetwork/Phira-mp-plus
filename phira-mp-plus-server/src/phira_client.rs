//! Unified Phira HTTP client for Runtime.
//!
//! The old code had retry/timeout handling embedded in session paths.  This
//! module is the first central seam for all Phira HTTP traffic: authentication,
//! chart lookup and record lookup converge here.

use anyhow::{bail, Result};
use phira_mp_common::{Message, ServerCommand, StreamSender};
use reqwest::header::{CONTENT_RANGE, RANGE};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::HashMap;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        RwLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time;
use tracing::warn;

/// Hard cap for a single chart audio payload decompressed into memory. The ZIP
/// central directory can claim 4 GiB uncompressed; preallocating that would OOM
/// the server before any validation.
const MAX_CHART_AUDIO_BYTES: usize = 32 * 1024 * 1024;

pub const PHIRA_RETRY_NOTICE: &str = "Phira服务器太烂了，我们正在重试以保证你的流畅体验";
pub const PHIRA_LEGACY_502_MARKER: &str = "认证失败 502错误";
pub const PHIRA_LEGACY_502_TEXT: &str =
    "认证失败 502错误 Phira服务器太烂了，我们正在重试以保证你的流畅体验 /拜谢";

/// zip 中央目录条目（只取谱面时长解析所需的字段）。
struct ZipEntry {
    compression: u16,
    compressed_size: u32,
    uncompressed_size: u32,
    fn_len: u16,
    extra_len: u16,
    local_offset: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZipAudioError {
    DeclaredSizeTooLarge { declared: u32 },
    StoredSizeMismatch { compressed: u32, uncompressed: u32 },
    Truncated { expected: usize, actual: usize },
    DeflateDecodeFailed,
    DeflateTooLarge,
    UnsupportedCompression(u16),
}

impl std::fmt::Display for ZipAudioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeclaredSizeTooLarge { declared } => {
                write!(
                    f,
                    "declared uncompressed size {declared} exceeds safety cap"
                )
            }
            Self::StoredSizeMismatch {
                compressed,
                uncompressed,
            } => write!(
                f,
                "stored entry size mismatch (compressed {compressed}, uncompressed {uncompressed})"
            ),
            Self::Truncated { expected, actual } => {
                write!(
                    f,
                    "entry payload truncated (expected {expected}, got {actual})"
                )
            }
            Self::DeflateDecodeFailed => write!(f, "deflate decode failed"),
            Self::DeflateTooLarge => write!(f, "deflate output exceeds safety cap"),
            Self::UnsupportedCompression(compression) => {
                write!(f, "unsupported compression method {compression}")
            }
        }
    }
}

/// Locate the payload of a ZIP local file entry in an in-memory range.  The
/// local header lengths are used, so callers can pass either a range that
/// starts at the entry or a whole-file buffer plus its base offset.
fn local_entry_payload<'a>(raw: &'a [u8], raw_base: usize, entry: &ZipEntry) -> Option<&'a [u8]> {
    let header = raw.get(raw_base..raw_base.checked_add(30)?)?;
    if header.get(..4)? != b"PK\x03\x04" {
        return None;
    }
    let name_len = u16::from_le_bytes([header[26], header[27]]) as usize;
    let extra_len = u16::from_le_bytes([header[28], header[29]]) as usize;
    let data_start = raw_base
        .checked_add(30)?
        .checked_add(name_len)?
        .checked_add(extra_len)?;
    let data_end = data_start.checked_add(entry.compressed_size as usize)?;
    raw.get(data_start..data_end)
}

/// Decode a stored or deflated audio entry with strict size checks.
///
/// A stored entry must have identical compressed and uncompressed sizes; a
/// mismatched central directory would otherwise silently truncate or extend
/// the payload.  Deflate output is capped at [`MAX_CHART_AUDIO_BYTES`] even
/// when the central directory claims a smaller size.
fn decode_chart_audio(entry: &ZipEntry, compressed: &[u8]) -> Result<Vec<u8>, ZipAudioError> {
    if entry.uncompressed_size as u64 > MAX_CHART_AUDIO_BYTES as u64 {
        return Err(ZipAudioError::DeclaredSizeTooLarge {
            declared: entry.uncompressed_size,
        });
    }

    match entry.compression {
        0 => {
            if entry.compressed_size != entry.uncompressed_size {
                return Err(ZipAudioError::StoredSizeMismatch {
                    compressed: entry.compressed_size,
                    uncompressed: entry.uncompressed_size,
                });
            }
            if compressed.len() != entry.compressed_size as usize {
                return Err(ZipAudioError::Truncated {
                    expected: entry.compressed_size as usize,
                    actual: compressed.len(),
                });
            }
            Ok(compressed.to_vec())
        }
        8 => {
            use std::io::Read;
            let mut decoder = flate2::read::DeflateDecoder::new(compressed);
            // Preallocate at most the cap and stop reading at cap+1 bytes so a
            // zip bomb cannot expand past the limit.
            let mut buf =
                Vec::with_capacity((entry.uncompressed_size as usize).min(MAX_CHART_AUDIO_BYTES));
            if decoder
                .by_ref()
                .take((MAX_CHART_AUDIO_BYTES + 1) as u64)
                .read_to_end(&mut buf)
                .is_err()
            {
                return Err(ZipAudioError::DeflateDecodeFailed);
            }
            if buf.len() > MAX_CHART_AUDIO_BYTES {
                return Err(ZipAudioError::DeflateTooLarge);
            }
            Ok(buf)
        }
        other => Err(ZipAudioError::UnsupportedCompression(other)),
    }
}

fn zip_eocd(tail: &[u8]) -> Option<&[u8]> {
    let position = tail
        .windows(4)
        .rposition(|window| window == b"PK\x05\x06")?;
    tail.get(position..)?.get(..22)
}

/// MPEG Layer III 比特率表（kbps）。index 0/15 = free/bad。
const MP3_BITRATES_V1: [u32; 16] = [
    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
];
const MP3_BITRATES_V2: [u32; 16] = [
    0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
];
const MP3_SAMPLES_V1: [u32; 4] = [44100, 48000, 32000, 0];
const MP3_SAMPLES_V2: [u32; 4] = [22050, 24000, 16000, 0];

/// 手动扫描 MPEG1/2 Layer III 帧计算时长（秒）。VBR 也准确——
/// 逐帧用实际比特率累加帧时长，不依赖 Xing/首帧估算。
/// 返回 None 表示不是（或无法解析为）MP3 帧流。
fn mp3_duration_scan(data: &[u8]) -> Option<f64> {
    let mut total = 0.0f64;
    let mut frames = 0u32;
    let mut i = 0usize;
    while i + 4 <= data.len() {
        // 帧同步：0xFF + 前 3 位 1。
        if data[i] != 0xFF || data[i + 1] & 0xE0 != 0xE0 {
            i += 1;
            continue;
        }
        let h = &data[i..i + 4];
        let version = (h[1] >> 3) & 3; // 3=MPEG1, 2=MPEG2
        let layer = (h[1] >> 1) & 3; // MPEG 头里 Layer III = 0b01
        if layer != 1 {
            i += 1;
            continue;
        }
        let bri = ((h[2] >> 4) & 0xF) as usize;
        let sri = ((h[2] >> 2) & 3) as usize;
        let padding = (h[2] >> 1) & 1;
        let (bitrate, sample) = if version == 3 {
            (MP3_BITRATES_V1[bri], MP3_SAMPLES_V1[sri])
        } else {
            (MP3_BITRATES_V2[bri], MP3_SAMPLES_V2[sri])
        };
        if bitrate == 0 || sample == 0 {
            i += 1;
            continue;
        }
        // MPEG1 Layer III：帧长 = 144 * bitrate / sample + padding；
        // MPEG2 Layer III 每帧半采样率，帧长减半（72 * bitrate / sample）。
        let frame_len = if version == 3 {
            144 * bitrate * 1000 / sample + padding as u32
        } else {
            72 * bitrate * 1000 / sample + padding as u32
        };
        if frame_len == 0 {
            i += 1;
            continue;
        }
        total += frame_len as f64 * 8.0 / (bitrate as f64 * 1000.0);
        frames += 1;
        i += frame_len as usize;
    }
    if frames > 0 {
        Some(total)
    } else {
        None
    }
}

/// 手动扫描 OGG（Vorbis/Opus）时长：末页 granule 位置 / 采样率。
/// lofty 对部分 OGG 时长估算不准，故优先手动扫描，失败回落 lofty。
fn ogg_duration_scan(data: &[u8]) -> Option<f64> {
    let mut i = 0usize;
    let mut last_granule: Option<u64> = None;
    let mut sample_rate: Option<u32> = None;
    let mut opus_pre_skip: u64 = 0;
    let mut is_opus = false;
    let mut pages = 0u32;
    while i + 27 <= data.len() && &data[i..i + 4] == b"OggS" {
        let granule = u64::from_le_bytes(data[i + 6..i + 14].try_into().ok()?);
        let nsegs = data[i + 26] as usize;
        let seg_end = i + 27 + nsegs;
        if seg_end > data.len() {
            break;
        }
        let body_len: usize = data[i + 27..seg_end].iter().map(|&s| s as usize).sum();
        let body_start = seg_end;
        let body_end = body_start.saturating_add(body_len);
        let body = data.get(body_start..body_end)?;
        if pages == 0 {
            if body.starts_with(b"\x01vorbis") && body.len() >= 16 {
                sample_rate = Some(u32::from_le_bytes(body[12..16].try_into().ok()?));
            } else if body.starts_with(b"OpusHead") && body.len() >= 12 {
                is_opus = true;
                opus_pre_skip = u16::from_le_bytes(body[10..12].try_into().ok()?) as u64;
                sample_rate = Some(48_000);
            }
        }
        if granule != u64::MAX {
            last_granule = Some(granule);
        }
        pages += 1;
        i = body_end;
        if pages > 200_000 {
            break;
        }
    }
    let granule = last_granule?;
    let rate = sample_rate?;
    let granule = if is_opus {
        granule.saturating_sub(opus_pre_skip)
    } else {
        granule
    };
    Some(granule as f64 / rate as f64)
}

/// 用 lofty 探针解析音频时长（MP3/FLAC/WAV/OGG），返回秒。
/// lofty 对 VBR MP3 的时长估算不可靠（按首帧比特率），故 MP3 优先用手动
/// 帧扫描（`mp3_duration_scan`）；其它格式回落 lofty。
/// lofty 的 Probe API 只接受文件路径，音频先落临时文件再解析。
fn probe_audio_duration(audio: &[u8]) -> Option<f64> {
    // MP3：跳过 ID3v2 标签头后手动扫描帧（VBR 准确）。
    let mut offset = 0usize;
    if audio.len() >= 10 && &audio[0..3] == b"ID3" {
        let tag_size = ((audio[6] as usize & 0x7f) << 21)
            | ((audio[7] as usize & 0x7f) << 14)
            | ((audio[8] as usize & 0x7f) << 7)
            | (audio[9] as usize & 0x7f);
        offset = 10usize.checked_add(tag_size)?;
    }
    if let Some(dur) = mp3_duration_scan(&audio[offset.min(audio.len())..]) {
        return Some(dur);
    }

    // OGG（Vorbis/Opus）：手动末页 granule 扫描（lofty 对部分 OGG 时长估算不准）。
    if let Some(dur) = ogg_duration_scan(audio) {
        return Some(dur);
    }

    use lofty::prelude::*;
    use lofty::probe::Probe;

    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // pid + 自增序号保证并发房间同时解析时不冲突
    let path = std::env::temp_dir().join(format!(
        "pmp-audio-{}-{}.bin",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::write(&path, audio).ok()?;
    let result = Probe::open(&path)
        .ok()
        .and_then(|p| p.read().ok())
        .map(|t| t.properties().duration().as_secs_f64());
    let _ = std::fs::remove_file(&path);
    result
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct PhiraHttpPolicyConfig {
    /// Per-request timeout in milliseconds.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Number of retry attempts after the first failed attempt.
    #[serde(default)]
    pub max_retries: Option<usize>,
    /// Initial retry backoff in milliseconds.
    #[serde(default)]
    pub base_backoff_ms: Option<u64>,
    /// Maximum retry backoff in milliseconds.
    #[serde(default)]
    pub max_backoff_ms: Option<u64>,
    /// Circuit breaker settings for fragile Phira upstreams.
    #[serde(default)]
    pub circuit_breaker: PhiraCircuitBreakerConfig,
}

impl PhiraHttpPolicyConfig {
    pub fn into_policy(self) -> PhiraHttpPolicy {
        let defaults = PhiraHttpPolicy::default();
        let timeout_ms = self
            .timeout_ms
            .unwrap_or(defaults.timeout.as_millis() as u64)
            .clamp(500, 60_000);
        let max_retries = self.max_retries.unwrap_or(defaults.max_retries).min(10);
        let base_ms = self
            .base_backoff_ms
            .unwrap_or(defaults.base_backoff.as_millis() as u64)
            .clamp(50, 30_000);
        let max_ms = self
            .max_backoff_ms
            .unwrap_or(defaults.max_backoff.as_millis() as u64)
            .clamp(base_ms, 120_000);
        PhiraHttpPolicy {
            timeout: Duration::from_millis(timeout_ms),
            max_retries,
            base_backoff: Duration::from_millis(base_ms),
            max_backoff: Duration::from_millis(max_ms),
            circuit_breaker: self.circuit_breaker.into_policy(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct PhiraCircuitBreakerConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub failure_threshold: Option<u64>,
    #[serde(default)]
    pub open_duration_ms: Option<u64>,
}

impl PhiraCircuitBreakerConfig {
    fn into_policy(self) -> PhiraCircuitBreakerPolicy {
        let defaults = PhiraCircuitBreakerPolicy::default();
        PhiraCircuitBreakerPolicy {
            enabled: self.enabled.unwrap_or(defaults.enabled),
            failure_threshold: self
                .failure_threshold
                .unwrap_or(defaults.failure_threshold)
                .clamp(2, 100),
            open_duration: Duration::from_millis(
                self.open_duration_ms
                    .unwrap_or(defaults.open_duration.as_millis() as u64)
                    .clamp(1_000, 300_000),
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PhiraHttpPolicySnapshot {
    pub timeout_ms: u64,
    pub max_retries: usize,
    pub base_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub circuit_breaker_enabled: bool,
    pub circuit_breaker_failure_threshold: u64,
    pub circuit_breaker_open_ms: u64,
}

#[derive(Debug, Clone)]
pub struct PhiraHttpPolicy {
    pub timeout: Duration,
    pub max_retries: usize,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
    pub circuit_breaker: PhiraCircuitBreakerPolicy,
}

impl Default for PhiraHttpPolicy {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(5),
            max_retries: 3,
            base_backoff: Duration::from_millis(200),
            max_backoff: Duration::from_secs(3),
            circuit_breaker: PhiraCircuitBreakerPolicy::default(),
        }
    }
}

impl PhiraHttpPolicy {
    pub fn snapshot(&self) -> PhiraHttpPolicySnapshot {
        PhiraHttpPolicySnapshot {
            timeout_ms: self.timeout.as_millis() as u64,
            max_retries: self.max_retries,
            base_backoff_ms: self.base_backoff.as_millis() as u64,
            max_backoff_ms: self.max_backoff.as_millis() as u64,
            circuit_breaker_enabled: self.circuit_breaker.enabled,
            circuit_breaker_failure_threshold: self.circuit_breaker.failure_threshold,
            circuit_breaker_open_ms: self.circuit_breaker.open_duration.as_millis() as u64,
        }
    }

    fn backoff_delay(&self, attempt: usize) -> Duration {
        let base_ms = self.base_backoff.as_millis().max(1) as u64;
        let max_ms = self.max_backoff.as_millis().max(1) as u64;
        // Deterministic jitter: enough to avoid perfectly synchronized retries
        // without adding another randomness dependency to hot paths.
        let jitter_ms = ((attempt as u64 * 37) + 11) % 50;
        let delay_ms = base_ms
            .saturating_mul(attempt as u64 + 1)
            .saturating_add(jitter_ms)
            .min(max_ms);
        Duration::from_millis(delay_ms)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PhiraCircuitBreakerStats {
    pub enabled: bool,
    pub state: String,
    pub failure_threshold: u64,
    pub open_duration_ms: u64,
    pub consecutive_failures: u64,
    pub opened: u64,
    pub rejected: u64,
    pub open_until_ms: u64,
    pub remaining_open_ms: u64,
}

#[derive(Debug, Clone)]
pub struct PhiraCircuitBreakerPolicy {
    pub enabled: bool,
    pub failure_threshold: u64,
    pub open_duration: Duration,
}

impl Default for PhiraCircuitBreakerPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            failure_threshold: 8,
            open_duration: Duration::from_secs(20),
        }
    }
}

#[derive(Debug)]
struct PhiraCircuitBreaker {
    policy: PhiraCircuitBreakerPolicy,
    consecutive_failures: AtomicU64,
    opened: AtomicU64,
    rejected: AtomicU64,
    open_until_ms: AtomicU64,
}

impl PhiraCircuitBreaker {
    fn new(policy: PhiraCircuitBreakerPolicy) -> Self {
        Self {
            policy,
            consecutive_failures: AtomicU64::new(0),
            opened: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            open_until_ms: AtomicU64::new(0),
        }
    }

    fn allow_request(&self) -> bool {
        if !self.policy.enabled {
            return true;
        }
        let now = now_ms();
        let open_until = self.open_until_ms.load(Ordering::Relaxed);
        if open_until > now {
            self.rejected.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    fn record_success(&self) {
        self.consecutive_failures.store(0, Ordering::Relaxed);
        self.open_until_ms.store(0, Ordering::Relaxed);
    }

    fn record_failure(&self) {
        if !self.policy.enabled {
            return;
        }
        let now = now_ms();
        let open_until = self.open_until_ms.load(Ordering::Relaxed);
        let half_open_probe_failed = open_until > 0 && open_until <= now;
        let failures = if half_open_probe_failed {
            self.policy.failure_threshold
        } else {
            self.consecutive_failures.fetch_add(1, Ordering::Relaxed) + 1
        };
        if failures >= self.policy.failure_threshold {
            let until = now.saturating_add(self.policy.open_duration.as_millis() as u64);
            self.open_until_ms.store(until, Ordering::Relaxed);
            self.consecutive_failures.store(0, Ordering::Relaxed);
            self.opened.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn stats(&self) -> PhiraCircuitBreakerStats {
        let now = now_ms();
        let open_until = self.open_until_ms.load(Ordering::Relaxed);
        let remaining_open_ms = open_until.saturating_sub(now);
        let state = if !self.policy.enabled {
            "disabled"
        } else if open_until > now {
            "open"
        } else if open_until > 0 {
            "half_open"
        } else if self.consecutive_failures.load(Ordering::Relaxed) > 0 {
            "closed_with_failures"
        } else {
            "closed"
        };
        PhiraCircuitBreakerStats {
            enabled: self.policy.enabled,
            state: state.to_string(),
            failure_threshold: self.policy.failure_threshold,
            open_duration_ms: self.policy.open_duration.as_millis() as u64,
            consecutive_failures: self.consecutive_failures.load(Ordering::Relaxed),
            opened: self.opened.load(Ordering::Relaxed),
            rejected: self.rejected.load(Ordering::Relaxed),
            open_until_ms: open_until,
            remaining_open_ms,
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Debug, Clone, Serialize)]
pub struct PhiraHttpStats {
    pub requests: u64,
    pub successes: u64,
    pub retry_attempts: u64,
    pub failures: u64,
    pub retry_notices: u64,
    pub circuit_open_rejections: u64,
    pub transport_errors: u64,
    pub status_errors: u64,
    pub retryable_status_failures: u64,
    pub non_retryable_status_failures: u64,
    pub decode_errors: u64,
    pub last_error: Option<String>,
    pub policy: PhiraHttpPolicySnapshot,
    pub circuit_breaker: PhiraCircuitBreakerStats,
    /// Per-endpoint breakdown for observability.
    pub endpoints: Vec<PhiraEndpointStats>,
}

/// Per-endpoint health statistics.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PhiraEndpointStats {
    pub endpoint: String,
    pub requests: u64,
    pub successes: u64,
    pub failures: u64,
    pub last_status: Option<u16>,
}

impl PhiraHttpCounters {
    fn record_endpoint_success(&self, path: &str, status: u16) {
        if let Ok(mut ec) = self.endpoint_counters.write() {
            let e = ec.entry(path.to_string()).or_default();
            e.requests += 1;
            e.successes += 1;
            e.last_status = Some(status);
        }
    }
    fn endpoint_stats(&self) -> Vec<PhiraEndpointStats> {
        self.endpoint_counters
            .read()
            .ok()
            .map(|ec| {
                let mut v: Vec<PhiraEndpointStats> = ec
                    .iter()
                    .map(|(path, c)| PhiraEndpointStats {
                        endpoint: path.clone(),
                        requests: c.requests,
                        successes: c.successes,
                        failures: c.failures,
                        last_status: c.last_status,
                    })
                    .collect();
                v.sort_by(|a, b| b.requests.cmp(&a.requests));
                v
            })
            .unwrap_or_default()
    }
}

#[derive(Debug, Default)]
struct PhiraHttpCounters {
    requests: AtomicU64,
    successes: AtomicU64,
    retry_attempts: AtomicU64,
    failures: AtomicU64,
    retry_notices: AtomicU64,
    circuit_open_rejections: AtomicU64,
    transport_errors: AtomicU64,
    status_errors: AtomicU64,
    retryable_status_failures: AtomicU64,
    non_retryable_status_failures: AtomicU64,
    decode_errors: AtomicU64,
    last_error: RwLock<Option<String>>,
    /// Per-endpoint counters keyed by URL path.
    endpoint_counters: RwLock<HashMap<String, EndpointCounters>>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
struct EndpointCounters {
    requests: u64,
    successes: u64,
    failures: u64,
    last_status: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PhiraHttpFailureKind {
    CircuitOpen,
    Transport,
    RetryableStatus,
    NonRetryableStatus,
    Decode,
    /// 认证/命令绝对预算耗尽——重试与退避不得把总耗时
    /// 推到官方客户端约 7 秒 deadline 之后。
    Timeout,
}

pub enum PhiraRetryNoticeTarget<'a> {
    /// No user-facing retry notice target. Used by diagnostic benchmark
    /// probes where retry behavior should be measured without
    /// sending chat messages to real players.
    Silent,
    Stream(&'a StreamSender<ServerCommand>),
    /// 官方客户端认证序列隔离。认证握手窗口内（Authenticate(Ok)
    /// 送达前）绝不向客户端发送 PMP 扩展 Chat 包，只记录重试计数与日志。
    /// 无字段的单元变体：`StreamSender` 在 phira_mp_common 内部构造，
    /// 测试无法获得实例；且该变体本就不发送任何包，携带 sender 无意义。
    StreamLogOnly,
    User(&'a crate::session::User),
}

#[derive(Debug)]
pub struct PhiraRetryClient {
    client: reqwest::Client,
    policy: PhiraHttpPolicy,
    counters: PhiraHttpCounters,
    circuit_breaker: PhiraCircuitBreaker,
}

impl PhiraRetryClient {
    pub fn new(policy: PhiraHttpPolicy) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(policy.timeout)
            .connect_timeout(Duration::from_secs(5))
            // Never follow redirects blindly: an upstream/CDN response must not
            // be able to redirect the server to an internal/private address.
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let circuit_breaker = PhiraCircuitBreaker::new(policy.circuit_breaker.clone());
        Ok(Self {
            client,
            policy,
            counters: PhiraHttpCounters::default(),
            circuit_breaker,
        })
    }

    pub fn stats(&self) -> PhiraHttpStats {
        PhiraHttpStats {
            requests: self.counters.requests.load(Ordering::Relaxed),
            successes: self.counters.successes.load(Ordering::Relaxed),
            retry_attempts: self.counters.retry_attempts.load(Ordering::Relaxed),
            failures: self.counters.failures.load(Ordering::Relaxed),
            retry_notices: self.counters.retry_notices.load(Ordering::Relaxed),
            circuit_open_rejections: self
                .counters
                .circuit_open_rejections
                .load(Ordering::Relaxed),
            transport_errors: self.counters.transport_errors.load(Ordering::Relaxed),
            status_errors: self.counters.status_errors.load(Ordering::Relaxed),
            retryable_status_failures: self
                .counters
                .retryable_status_failures
                .load(Ordering::Relaxed),
            non_retryable_status_failures: self
                .counters
                .non_retryable_status_failures
                .load(Ordering::Relaxed),
            decode_errors: self.counters.decode_errors.load(Ordering::Relaxed),
            last_error: self
                .counters
                .last_error
                .read()
                .ok()
                .and_then(|value| value.clone()),
            policy: self.policy.snapshot(),
            circuit_breaker: self.circuit_breaker.stats(),
            endpoints: self.counters.endpoint_stats(),
        }
    }

    pub async fn get_json<T>(
        &self,
        default_endpoint: &str,
        endpoint_override: Option<&str>,
        path: &str,
        bearer: Option<&str>,
        target: PhiraRetryNoticeTarget<'_>,
        deadline: Option<std::time::Instant>,
    ) -> Result<T>
    where
        T: DeserializeOwned,
    {
        self.counters.requests.fetch_add(1, Ordering::Relaxed);
        if !self.circuit_breaker.allow_request() {
            let msg = "Phira API circuit breaker is open".to_string();
            self.record_failure_kind(PhiraHttpFailureKind::CircuitOpen, msg.clone());
            bail!(msg);
        }

        let endpoint = endpoint_override
            .unwrap_or(default_endpoint)
            .trim_end_matches('/');
        let path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        let url = format!("{endpoint}{path}");
        let endpoint_key = path.clone();

        for attempt in 0..=self.policy.max_retries {
            // 认证绝对预算内的每一次请求发送前都检查剩余预算；
            // 预算耗尽立即失败，而不是让重试把总耗时推到官方客户端 deadline 之后。
            if let Some(d) = deadline {
                let remaining = d.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    self.record_failure_kind(
                        PhiraHttpFailureKind::Timeout,
                        "deadline elapsed".to_string(),
                    );
                    bail!("Phira API deadline elapsed");
                }
            }
            let mut request = self.client.get(&url);
            if let Some(token) = bearer {
                request = request.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
            }

            match request.send().await {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        self.counters
                            .record_endpoint_success(&endpoint_key, status.as_u16());
                        match response.json::<T>().await {
                            Ok(value) => {
                                self.counters.successes.fetch_add(1, Ordering::Relaxed);
                                self.circuit_breaker.record_success();
                                return Ok(value);
                            }
                            Err(err) => {
                                self.circuit_breaker.record_failure();
                                self.record_failure_kind(
                                    PhiraHttpFailureKind::Decode,
                                    err.to_string(),
                                );
                                return Err(err.into());
                            }
                        }
                    }
                    let body = response.text().await.unwrap_or_default();
                    let retryable = phira_status_retryable(status, &body);
                    if retryable && attempt < self.policy.max_retries {
                        self.counters.retry_attempts.fetch_add(1, Ordering::Relaxed);
                        self.send_retry_notice(&target).await;
                        self.bounded_backoff_sleep(deadline, attempt).await;
                        continue;
                    }
                    if retryable {
                        self.circuit_breaker.record_failure();
                        self.record_failure_kind(
                            PhiraHttpFailureKind::RetryableStatus,
                            format!("Phira API request failed: {status}"),
                        );
                    } else {
                        // Client-side/non-retryable statuses are real failures for the caller,
                        // but they should not open the upstream circuit breaker.
                        self.record_failure_kind(
                            PhiraHttpFailureKind::NonRetryableStatus,
                            format!("Phira API request failed: {status}"),
                        );
                    }
                    if status == reqwest::StatusCode::BAD_GATEWAY
                        || body.contains(PHIRA_LEGACY_502_MARKER)
                    {
                        bail!(PHIRA_LEGACY_502_TEXT);
                    }
                    bail!("Phira API request failed: {status}");
                }
                Err(err) if phira_error_retryable(&err) && attempt < self.policy.max_retries => {
                    self.counters.retry_attempts.fetch_add(1, Ordering::Relaxed);
                    self.send_retry_notice(&target).await;
                    self.bounded_backoff_sleep(deadline, attempt).await;
                }
                Err(err) => {
                    self.circuit_breaker.record_failure();
                    self.record_failure_kind(PhiraHttpFailureKind::Transport, err.to_string());
                    return Err(err.into());
                }
            }
        }

        self.circuit_breaker.record_failure();
        self.record_failure_kind(
            PhiraHttpFailureKind::RetryableStatus,
            "Phira API request failed after retries".to_string(),
        );
        bail!("Phira API request failed after retries")
    }

    /// Fetch Phira user name/id by bearer token.
    /// Returns `(user_id, user_name)` on success.
    pub async fn fetch_user_by_token(
        &self,
        default_endpoint: &str,
        endpoint_override: Option<&str>,
        bearer: &str,
    ) -> Option<(i32, String)> {
        #[derive(Deserialize)]
        struct PhiraUserInfo {
            id: i32,
            name: String,
        }
        self.get_json::<PhiraUserInfo>(
            default_endpoint,
            endpoint_override,
            "/me",
            Some(bearer),
            PhiraRetryNoticeTarget::Silent,
            None,
        )
        .await
        .ok()
        .map(|info| (info.id, info.name))
    }

    /// Fetch chart name by chart ID.
    pub async fn fetch_chart_by_id(
        &self,
        endpoint: &str,
        chart_id: i32,
    ) -> Option<crate::server::Chart> {
        self.get_json::<crate::server::Chart>(
            endpoint,
            None,
            &format!("/chart/{chart_id}"),
            None,
            PhiraRetryNoticeTarget::Silent,
            None,
        )
        .await
        .ok()
    }

    /// Reject URL literals that point at loopback/private/link-local/metadata
    /// addresses. Domain names are allowed (the configured endpoint is
    /// operator-controlled); redirects are already disabled.
    fn url_is_denied(url: &str) -> bool {
        let Ok(parsed) = reqwest::Url::parse(url) else {
            return true;
        };
        let Some(host) = parsed.host_str() else {
            return true;
        };
        // `Url::host_str()` keeps IPv6 brackets: [::1] -> ::1.
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.eq_ignore_ascii_case("localhost") {
            return true;
        }
        host.parse::<std::net::IpAddr>()
            .map(Self::ip_is_denied)
            .unwrap_or(false)
    }

    fn ip_is_denied(ip: std::net::IpAddr) -> bool {
        match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_private()
                    || v4.is_loopback()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_broadcast()
            }
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_unique_local()
                    || v6.is_unicast_link_local()
            }
        }
    }

    /// Resolve a hostname and fail closed if any A/AAAA answer is private.
    /// The request itself re-resolves, so a rebinding attacker still has a
    /// narrow window; full IP pinning would require a custom connector.
    async fn host_resolves_to_denied(url: &str) -> bool {
        let Ok(parsed) = reqwest::Url::parse(url) else {
            return true;
        };
        let Some(host) = parsed.host_str() else {
            return true;
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.parse::<std::net::IpAddr>().is_ok() {
            return false; // literal already checked by url_is_denied
        }
        let port = parsed.port_or_known_default().unwrap_or(443);
        let resolved = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::net::lookup_host((host, port)),
        )
        .await;
        match resolved {
            Ok(Ok(addrs)) => addrs.into_iter().any(|addr| Self::ip_is_denied(addr.ip())),
            // DNS failure/timeout is fail-closed for an untrusted chart URL.
            _ => true,
        }
    }

    /// Read a response body with a hard byte cap. `Response::bytes()` buffers
    /// the entire body, so a server that ignores Range and returns the whole
    /// .phira file could OOM the process.
    async fn read_body_limited(resp: reqwest::Response, max: usize) -> Option<Vec<u8>> {
        let mut body = Vec::new();
        let mut resp = resp;
        while let Some(chunk) = resp.chunk().await.ok()? {
            if body.len().saturating_add(chunk.len()) > max {
                tracing::warn!(max, received = body.len(), "HTTP body exceeds safety cap");
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        Some(body)
    }

    /// Fetch chart duration by downloading just the audio file from the
    /// .phira zip via HTTP Range requests and probing it with lofty
    /// (MP3/FLAC/WAV/OGG). Returns seconds, or None if unavailable.
    ///
    /// 在后台任务运行（选谱后异步解析），音频 RANGE 下载可达数 MB——覆盖客户端
    /// 全局 5s 超时用宽松值，避免慢链路掐断下载导致时长回退 120s。
    pub async fn fetch_chart_duration(&self, file_url: &str) -> Option<f64> {
        const CHART_AUDIO_FETCH_TIMEOUT: Duration = Duration::from_secs(100);
        if Self::url_is_denied(file_url) {
            tracing::warn!(
                file_url,
                "chart_duration: refusing private/loopback chart URL"
            );
            return None;
        }
        if Self::host_resolves_to_denied(file_url).await {
            tracing::warn!(
                file_url,
                "chart_duration: host resolves to a private/denied address"
            );
            return None;
        }

        // 1. Download last 64KB to find EOCD + central directory offset
        let tail_resp = self
            .client
            .get(file_url)
            .timeout(CHART_AUDIO_FETCH_TIMEOUT)
            .header(RANGE, "bytes=-65536")
            .send()
            .await
            .ok()?;
        let tail_status = tail_resp.status().as_u16();
        if tail_status != 206 {
            tracing::debug!(
                file_url,
                tail_status,
                "chart_duration: server ignored tail Range"
            );
            return None;
        }
        // 从 Content-Range 的 `/total` 解析文件总大小，用于钳制音频请求的 range_end
        //（避免超过 EOF 的非法 Range 在部分 CDN 节点上触发 416/错乱）。
        let file_total = tail_resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.rsplit('/').next())
            .and_then(|s| s.parse::<u64>().ok());
        let tail = Self::read_body_limited(tail_resp, 1024 * 1024).await?;
        tracing::debug!(
            file_url,
            tail_status,
            tail_len = tail.len(),
            "chart_duration: tail downloaded"
        );

        // 2. Find EOCD signature (PK\x05\x06) from the end
        let Some(eocd) = zip_eocd(&tail) else {
            tracing::debug!(
                file_url,
                tail_len = tail.len(),
                "chart_duration: EOCD not found in tail"
            );
            return None;
        };

        let central_offset =
            u64::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19], 0, 0, 0, 0]);
        let central_size = u64::from_le_bytes([eocd[12], eocd[13], eocd[14], eocd[15], 0, 0, 0, 0]);
        if central_size == 0 {
            tracing::debug!(file_url, "chart_duration: central_size==0");
            return None;
        }

        // 3. Download central directory
        let central_resp = self
            .client
            .get(file_url)
            .timeout(CHART_AUDIO_FETCH_TIMEOUT)
            .header(
                RANGE,
                format!(
                    "bytes={}-{}",
                    central_offset,
                    central_offset.checked_add(central_size)?.checked_sub(1)?
                ),
            )
            .send()
            .await
            .ok()?;
        let central_status = central_resp.status().as_u16();
        if central_status != 206 {
            tracing::debug!(
                file_url,
                central_status,
                "chart_duration: server ignored central Range"
            );
            return None;
        }
        let central_bytes = Self::read_body_limited(central_resp, 8 * 1024 * 1024).await?;
        // Range 被忽略（200 全文件）时裁出中央目录区段再遍历
        let central_end = central_offset.checked_add(central_size)?;
        let central: &[u8] = if central_status != 206 && central_end <= central_bytes.len() as u64 {
            central_bytes.get(central_offset as usize..central_end as usize)?
        } else {
            &central_bytes
        };
        tracing::debug!(
            file_url,
            central_status,
            central_len = central.len(),
            "chart_duration: central downloaded"
        );

        // 4. Walk central directory, pick the largest audio entry (正曲，排除 preview)
        const AUDIO_EXTS: [&str; 8] = [
            ".mp3", ".flac", ".wav", ".ogg", ".oga", ".opus", ".m4a", ".aac",
        ];
        let mut best: Option<ZipEntry> = None;
        let mut best_name = String::new();
        let mut pos = 0usize;
        while let Some(header) = pos.checked_add(46).and_then(|end| central.get(pos..end)) {
            if header.get(..4)? != b"PK\x01\x02" {
                break;
            }
            let entry = ZipEntry {
                compression: u16::from_le_bytes([header[10], header[11]]),
                compressed_size: u32::from_le_bytes([
                    header[20], header[21], header[22], header[23],
                ]),
                uncompressed_size: u32::from_le_bytes([
                    header[24], header[25], header[26], header[27],
                ]),
                fn_len: u16::from_le_bytes([header[28], header[29]]),
                extra_len: u16::from_le_bytes([header[30], header[31]]),
                local_offset: u32::from_le_bytes([header[42], header[43], header[44], header[45]]),
            };
            let name_start = pos.checked_add(46)?;
            let name_end = name_start.checked_add(entry.fn_len as usize)?;
            let filename = String::from_utf8_lossy(central.get(name_start..name_end)?);
            pos = name_end
                .checked_add(entry.extra_len as usize)?
                .checked_add(u16::from_le_bytes([header[32], header[33]]) as usize)?;
            if !AUDIO_EXTS
                .iter()
                .any(|e| filename.to_ascii_lowercase().ends_with(e))
            {
                continue;
            }
            if best
                .as_ref()
                .map(|b| entry.uncompressed_size > b.uncompressed_size)
                .unwrap_or(true)
            {
                best = Some(entry);
                best_name = filename.into_owned();
            }
        }
        let Some(entry) = best else {
            tracing::debug!(file_url, "chart_duration: no audio entry in central dir");
            return None;
        };

        // OGG/Opus：暂不解析时长——部分部署 CDN 下载音频错位，扫描值不可信
        //（会算成极小值误导进度/超时）。直接失败走 10000s 兜底 + 「解析失败」提示；
        // MP3/FLAC/WAV 照常解析。
        let ext = best_name
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(ext.as_str(), "ogg" | "oga" | "opus") {
            tracing::debug!(file_url, entry = %best_name, "chart_duration: OGG/Opus skipped, returning None");
            return None;
        }

        // 5. Download local file header + compressed audio（4KB 缓冲覆盖文件名/extra）
        let range_end = entry.local_offset as u64
            + 30
            + std::cmp::max(4096u64, entry.fn_len as u64 + entry.extra_len as u64 + 64)
            + entry.compressed_size as u64;
        // 钳制到文件末尾，避免超过 EOF 的非法 Range
        let range_end = file_total.map(|t| range_end.min(t)).unwrap_or(range_end);
        let resp = match self
            .client
            .get(file_url)
            .timeout(CHART_AUDIO_FETCH_TIMEOUT)
            .header(RANGE, format!("bytes={}-{}", entry.local_offset, range_end))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!(file_url, %e, "chart_duration: audio download send failed");
                return None;
            }
        };
        let audio_status = resp.status().as_u16();
        let raw = match Self::read_body_limited(resp, MAX_CHART_AUDIO_BYTES + 4 * 1024 * 1024).await
        {
            Some(body) => body,
            None => {
                tracing::debug!(
                    file_url,
                    "chart_duration: audio download exceeded safety cap or failed"
                );
                return None;
            }
        };
        // 206 时 raw 从条目 local_header 起；200（Range 被忽略）时从文件头起，偏移到条目
        let raw_base = if audio_status == 206 {
            0usize
        } else {
            entry.local_offset as usize
        };
        let Some(compressed) = local_entry_payload(&raw, raw_base, &entry) else {
            tracing::debug!(
                file_url,
                raw_len = raw.len(),
                raw_base,
                compressed = entry.compressed_size,
                audio_status,
                "chart_duration: audio download truncated"
            );
            return None;
        };

        // 6. Decompress（stored 直读 / deflate 解压），严格限制解压体积。
        let audio = match decode_chart_audio(&entry, compressed) {
            Ok(audio) => audio,
            Err(err) => {
                tracing::warn!(
                    file_url,
                    entry = %best_name,
                    %err,
                    "chart_duration: audio entry rejected"
                );
                return None;
            }
        };

        tracing::debug!(file_url, entry = %best_name, audio_status, raw_len = raw.len(), audio_len = audio.len(), expected = entry.uncompressed_size, "chart_duration: audio decompressed");

        // 7. Probe duration（lofty 支持 MP3/FLAC/WAV/OGG）
        let dur = probe_audio_duration(&audio);
        tracing::debug!(file_url, ?dur, "chart_duration: computed");
        if dur.is_none() {
            tracing::debug!(
                file_url,
                audio_len = audio.len(),
                "chart_duration: audio probe returned None"
            );
        }
        dur
    }

    /// Fetch user name by Phira user ID (unauthenticated).
    pub async fn fetch_user_by_id(&self, endpoint: &str, user_id: i32) -> Option<String> {
        #[derive(serde::Deserialize)]
        struct UserInfo {
            name: String,
        }
        self.get_json::<UserInfo>(
            endpoint,
            None,
            &format!("/user/{user_id}"),
            None,
            PhiraRetryNoticeTarget::Silent,
            None,
        )
        .await
        .ok()
        .map(|info| info.name)
    }

    /// 重试退避 sleep 受绝对预算约束——绝不睡过 deadline。
    /// 预算已耗尽时本轮直接跳过退避（下一次循环的请求前检查会拒绝请求）。
    async fn bounded_backoff_sleep(&self, deadline: Option<std::time::Instant>, attempt: usize) {
        if let Some(d) = deadline {
            let remaining = d.saturating_duration_since(std::time::Instant::now());
            if !remaining.is_zero() {
                tokio::time::sleep(remaining.min(self.policy.backoff_delay(attempt))).await;
            }
        } else {
            time::sleep(self.policy.backoff_delay(attempt)).await;
        }
    }

    async fn send_retry_notice(&self, target: &PhiraRetryNoticeTarget<'_>) {
        match target {
            PhiraRetryNoticeTarget::Silent => {}
            // 认证预授权窗口内只记录重试计数与日志，绝不向官方
            // 客户端发送非 Authenticate 包（否则会破坏官方认证序列）。
            PhiraRetryNoticeTarget::StreamLogOnly => {
                self.counters.retry_notices.fetch_add(1, Ordering::Relaxed);
                warn!("Phira API retry (pre-auth): no client notice sent");
            }
            PhiraRetryNoticeTarget::Stream(sender) => {
                self.counters.retry_notices.fetch_add(1, Ordering::Relaxed);
                let cmd = ServerCommand::Message(Message::Chat {
                    user: 0,
                    content: PHIRA_RETRY_NOTICE.to_string(),
                });
                if let Err(err) = sender.send(cmd).await {
                    warn!("failed to send Phira retry notice: {err:?}");
                }
            }
            PhiraRetryNoticeTarget::User(user) => {
                self.counters.retry_notices.fetch_add(1, Ordering::Relaxed);
                let lang = user.lang.clone();
                let content = crate::l10n::translate_system(
                    &lang,
                    "phira-retry-notice",
                    &fluent::FluentArgs::new(),
                );
                let cmd = ServerCommand::Message(Message::Chat { user: 0, content });
                // 重试通知非房间状态事件，cutover 不适用。
                user.try_send(cmd, None).await;
            }
        }
    }

    fn record_failure_kind(&self, kind: PhiraHttpFailureKind, error: String) {
        self.counters.failures.fetch_add(1, Ordering::Relaxed);
        match kind {
            PhiraHttpFailureKind::CircuitOpen => {
                self.counters
                    .circuit_open_rejections
                    .fetch_add(1, Ordering::Relaxed);
            }
            PhiraHttpFailureKind::Transport => {
                self.counters
                    .transport_errors
                    .fetch_add(1, Ordering::Relaxed);
            }
            PhiraHttpFailureKind::RetryableStatus => {
                self.counters.status_errors.fetch_add(1, Ordering::Relaxed);
                self.counters
                    .retryable_status_failures
                    .fetch_add(1, Ordering::Relaxed);
            }
            PhiraHttpFailureKind::NonRetryableStatus => {
                self.counters.status_errors.fetch_add(1, Ordering::Relaxed);
                self.counters
                    .non_retryable_status_failures
                    .fetch_add(1, Ordering::Relaxed);
            }
            PhiraHttpFailureKind::Decode => {
                self.counters.decode_errors.fetch_add(1, Ordering::Relaxed);
            }
            PhiraHttpFailureKind::Timeout => {
                self.counters.status_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
        if let Ok(mut last) = self.counters.last_error.write() {
            *last = Some(error);
        }
    }
}

fn phira_status_retryable(status: reqwest::StatusCode, body: &str) -> bool {
    status == reqwest::StatusCode::BAD_GATEWAY
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
        || body.contains(PHIRA_LEGACY_502_MARKER)
        || body.contains(PHIRA_LEGACY_502_TEXT)
}

fn phira_error_retryable(err: &reqwest::Error) -> bool {
    err.is_timeout()
        || err.is_connect()
        || err
            .status()
            .is_some_and(|status| phira_status_retryable(status, ""))
        || err.to_string().contains(PHIRA_LEGACY_502_MARKER)
        || err.to_string().contains(PHIRA_LEGACY_502_TEXT)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a ZIP local file header plus payload for a stored audio entry.
    /// The local header size fields stay zero because streaming writers may
    /// defer them; the central-directory `ZipEntry` is authoritative here.
    fn stored_local_entry(payload: &[u8], declared_uncompressed: u32) -> (Vec<u8>, ZipEntry) {
        let name = b"audio.wav";
        let extra = b"EXTRA";
        let mut raw = vec![0u8; 30 + name.len() + extra.len()];
        raw[..4].copy_from_slice(b"PK\x03\x04");
        raw[26..28].copy_from_slice(&(name.len() as u16).to_le_bytes());
        raw[28..30].copy_from_slice(&(extra.len() as u16).to_le_bytes());
        raw[30..30 + name.len()].copy_from_slice(name);
        raw[30 + name.len()..30 + name.len() + extra.len()].copy_from_slice(extra);
        raw.extend_from_slice(payload);
        let entry = ZipEntry {
            compression: 0,
            compressed_size: payload.len() as u32,
            uncompressed_size: declared_uncompressed,
            fn_len: name.len() as u16,
            extra_len: extra.len() as u16,
            local_offset: 0,
        };
        (raw, entry)
    }

    #[test]
    fn stored_zip_entry_with_matching_sizes_decodes() {
        let payload = b"RIFF\x24\x00\x00\x00WAVEfmt ";
        let (raw, entry) = stored_local_entry(payload, payload.len() as u32);

        let compressed = local_entry_payload(&raw, 0, &entry).expect("local payload");
        assert_eq!(compressed, payload.as_slice());
        assert_eq!(
            decode_chart_audio(&entry, compressed).unwrap(),
            payload.as_slice()
        );
    }

    #[test]
    fn stored_zip_entry_rejects_compressed_uncompressed_mismatch() {
        // Central directory claims 8 compressed bytes but only 4 uncompressed.
        // The old stored branch returned the first 4 bytes without noticing.
        let payload = b"01234567";
        let (raw, entry) = stored_local_entry(payload, 4);
        assert_eq!(entry.compressed_size, 8);
        let compressed = local_entry_payload(&raw, 0, &entry).expect("local payload");
        assert_eq!(
            decode_chart_audio(&entry, compressed),
            Err(ZipAudioError::StoredSizeMismatch {
                compressed: 8,
                uncompressed: 4,
            })
        );

        // The opposite direction (declared uncompressed larger than actual)
        // must be rejected explicitly too.
        let payload = b"0123";
        let (raw, entry) = stored_local_entry(payload, 8);
        let compressed = local_entry_payload(&raw, 0, &entry).expect("local payload");
        assert_eq!(
            decode_chart_audio(&entry, compressed),
            Err(ZipAudioError::StoredSizeMismatch {
                compressed: 4,
                uncompressed: 8,
            })
        );
    }

    #[test]
    fn stored_zip_entry_above_cap_is_rejected() {
        let (raw, mut entry) = stored_local_entry(b"x", 1);
        entry.uncompressed_size = MAX_CHART_AUDIO_BYTES as u32 + 1;
        let compressed = local_entry_payload(&raw, 0, &entry).expect("local payload");
        assert_eq!(
            decode_chart_audio(&entry, compressed),
            Err(ZipAudioError::DeclaredSizeTooLarge {
                declared: MAX_CHART_AUDIO_BYTES as u32 + 1,
            })
        );
    }

    #[test]
    fn local_entry_payload_honors_nonzero_raw_base() {
        let payload = b"abcd";
        let (entry_bytes, entry) = stored_local_entry(payload, 4);
        let mut raw = vec![0xAAu8; 123];
        raw.extend_from_slice(&entry_bytes);

        let compressed = local_entry_payload(&raw, 123, &entry).expect("local payload");
        assert_eq!(compressed, payload.as_slice());
    }

    #[test]
    fn local_entry_payload_requires_local_header_signature() {
        let payload = b"abcd";
        let (mut raw, entry) = stored_local_entry(payload, 4);
        raw[..4].copy_from_slice(b"NOPE");

        assert!(local_entry_payload(&raw, 0, &entry).is_none());
    }

    /// 构造 N 个 MPEG1 Layer III 128kbps/44100Hz CBR 帧。
    /// 帧长 = 144 * 128000 / 44100 ≈ 417（无 padding），单帧时长 = 1152/44100 ≈ 26.12ms。
    fn synth_mp3_frames(n: usize) -> Vec<u8> {
        let frame_len = 417usize;
        let mut out = Vec::with_capacity(n * frame_len);
        for _ in 0..n {
            // 0xFF 0xFB: MPEG1 / Layer III / 无 CRC；0x90: 128kbps + 44100Hz
            out.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
            out.extend(std::iter::repeat_n(0u8, frame_len - 4));
        }
        out
    }

    #[test]
    fn mp3_scan_duration_is_accurate() {
        let n = 100;
        let dur = mp3_duration_scan(&synth_mp3_frames(n)).expect("should parse MP3 frames");
        let expected = n as f64 * 1152.0 / 44100.0; // ≈ 2.61s
        assert!(
            (dur - expected).abs() < 0.01,
            "mp3 scan duration {dur} vs expected {expected}"
        );
    }

    #[test]
    fn mp3_scan_handles_id3_tag_prefix() {
        // ID3v2.3 头（10 字节）+ 声明 10 字节 payload → 音频从 offset 20 开始。
        let mut audio = vec![b'I', b'D', b'3', 3, 0, 0, 0, 0, 0, 10];
        audio.extend(std::iter::repeat_n(0u8, 10)); // tag payload
        audio.extend(synth_mp3_frames(10));
        let dur = probe_audio_duration(&audio).expect("should parse after ID3");
        let expected = 10.0 * 1152.0 / 44100.0;
        assert!(
            (dur - expected).abs() < 0.01,
            "id3 duration {dur} vs {expected}"
        );
    }

    #[test]
    fn mp3_duration_skips_large_id3_tag_using_synchsafe_size() {
        let payload_size = 2048usize;
        let mut audio = b"ID3\x04\x00\x00".to_vec();
        audio.extend_from_slice(&[
            ((payload_size >> 21) & 0x7f) as u8,
            ((payload_size >> 14) & 0x7f) as u8,
            ((payload_size >> 7) & 0x7f) as u8,
            (payload_size & 0x7f) as u8,
        ]);
        audio.extend(std::iter::repeat_n(0u8, payload_size));
        audio.extend(synth_mp3_frames(40));
        let duration = probe_audio_duration(&audio).expect("should parse after large ID3 tag");
        let expected = 40.0 * 1152.0 / 44100.0;
        assert!((duration - expected).abs() < 0.01);
    }

    #[test]
    fn truncated_zip_eocd_returns_none() {
        assert!(zip_eocd(b"PK\x05\x06\x00\x00").is_none());
    }

    /// 构造单页 OGG：Vorbis 标识头 + 给定 granule 位置。
    fn synth_ogg_vorbis(sample_rate: u32, granule: u64) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(b"\x01vorbis");
        body.extend_from_slice(&0u32.to_le_bytes()); // version
        body.push(2); // channels
        body.extend_from_slice(&sample_rate.to_le_bytes());
        body.extend(std::iter::repeat_n(0u8, 30 - body.len()));
        let mut page = Vec::new();
        page.extend_from_slice(b"OggS");
        page.push(0);
        page.push(0);
        page.extend_from_slice(&granule.to_le_bytes());
        page.extend_from_slice(&1u32.to_le_bytes()); // serial
        page.extend_from_slice(&0u32.to_le_bytes()); // page seq
        page.extend_from_slice(&0u32.to_le_bytes()); // crc（扫描不校验）
        page.push(1); // nsegs
        page.push(body.len() as u8);
        page.extend_from_slice(&body);
        page
    }

    #[test]
    fn ogg_scan_vorbis_duration_from_last_granule() {
        // 44100Hz，末页 granule 44100 → 1.0s。
        let ogg = synth_ogg_vorbis(44100, 44100);
        assert_eq!(ogg_duration_scan(&ogg), Some(1.0));
    }

    #[test]
    fn ogg_scan_uses_last_non_sentinel_granule() {
        // 首页 granule=0（Vorbis 头页），第二页 granule=88200 → 2.0s。
        let mut a = synth_ogg_vorbis(44100, 0);
        let mut b = synth_ogg_vorbis(44100, 88200);
        b[5] = 1; // 标记第二页（扫描不依赖，仅区分）
        a.extend_from_slice(&b);
        assert_eq!(ogg_duration_scan(&a), Some(2.0));
    }

    #[test]
    fn ogg_scan_opus_subtracts_pre_skip() {
        // Opus：固定 48000Hz，pre_skip 312，末页 granule 48312 → (48312-312)/48000 = 1.0s。
        let mut body = Vec::new();
        body.extend_from_slice(b"OpusHead");
        body.push(1); // version
        body.push(2); // channels
        body.extend_from_slice(&312u16.to_le_bytes()); // pre_skip
        body.extend_from_slice(&48000u32.to_le_bytes()); // input sample rate
        body.extend(std::iter::repeat_n(0u8, 19 - body.len()));
        let mut page = Vec::new();
        page.extend_from_slice(b"OggS");
        page.push(0);
        page.push(0);
        page.extend_from_slice(&48_312u64.to_le_bytes());
        page.extend_from_slice(&1u32.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes());
        page.push(1);
        page.push(body.len() as u8);
        page.extend_from_slice(&body);
        assert_eq!(ogg_duration_scan(&page), Some(1.0));
    }

    #[test]
    fn phira_502_marker_is_retryable_without_full_notice_text() {
        assert!(phira_status_retryable(
            reqwest::StatusCode::BAD_GATEWAY,
            PHIRA_LEGACY_502_MARKER
        ));
        assert!(phira_status_retryable(
            reqwest::StatusCode::OK,
            "认证失败 502错误"
        ));
    }

    #[test]
    fn client_side_status_is_not_retryable() {
        assert!(!phira_status_retryable(
            reqwest::StatusCode::BAD_REQUEST,
            "bad request"
        ));
        assert!(!phira_status_retryable(
            reqwest::StatusCode::UNAUTHORIZED,
            "unauthorized"
        ));
    }

    #[test]
    fn circuit_breaker_reopens_after_half_open_probe_failure() {
        let breaker = PhiraCircuitBreaker::new(PhiraCircuitBreakerPolicy {
            enabled: true,
            failure_threshold: 2,
            open_duration: Duration::from_millis(1),
        });
        breaker.record_failure();
        assert_eq!(breaker.stats().state, "closed_with_failures");
        breaker.record_failure();
        assert_eq!(breaker.stats().state, "open");

        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(breaker.stats().state, "half_open");
        breaker.record_failure();
        assert_eq!(breaker.stats().state, "open");
    }

    #[test]
    fn policy_config_clamps_extreme_values() {
        let policy = PhiraHttpPolicyConfig {
            timeout_ms: Some(1),
            max_retries: Some(usize::MAX),
            base_backoff_ms: Some(1),
            max_backoff_ms: Some(1),
            circuit_breaker: PhiraCircuitBreakerConfig {
                enabled: Some(true),
                failure_threshold: Some(1),
                open_duration_ms: Some(1),
            },
        }
        .into_policy();

        assert_eq!(policy.timeout, Duration::from_millis(500));
        assert_eq!(policy.max_retries, 10);
        assert_eq!(policy.base_backoff, Duration::from_millis(50));
        assert_eq!(policy.max_backoff, Duration::from_millis(50));
        assert_eq!(policy.circuit_breaker.failure_threshold, 2);
        assert_eq!(
            policy.circuit_breaker.open_duration,
            Duration::from_millis(1_000)
        );
    }

    #[test]
    fn circuit_breaker_recovers_after_half_open_probe_success() {
        let breaker = PhiraCircuitBreaker::new(PhiraCircuitBreakerPolicy {
            enabled: true,
            failure_threshold: 2,
            open_duration: Duration::from_millis(1),
        });
        // Trip breaker
        breaker.record_failure();
        breaker.record_failure();
        assert_eq!(breaker.stats().state, "open");

        // Wait for half-open
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(breaker.stats().state, "half_open");

        // Successful probe resets breaker
        breaker.record_success();
        assert_eq!(breaker.stats().state, "closed");
        assert_eq!(breaker.stats().consecutive_failures, 0);
    }

    #[test]
    fn circuit_breaker_probation_accumulates_failures() {
        let breaker = PhiraCircuitBreaker::new(PhiraCircuitBreakerPolicy {
            enabled: true,
            failure_threshold: 3,
            open_duration: Duration::from_millis(50),
        });
        // One failure should not trip
        breaker.record_failure();
        assert_eq!(breaker.stats().state, "closed_with_failures");
        assert!(breaker.allow_request());

        // Reset with success
        breaker.record_success();
        assert_eq!(breaker.stats().state, "closed");
        assert_eq!(breaker.stats().consecutive_failures, 0);
    }

    #[test]
    fn fetch_user_by_token_method_signature_compiles() {
        let _ = PhiraRetryClient::fetch_user_by_token;
    }

    #[test]
    fn fetch_chart_by_id_method_signature_compiles() {
        let _ = PhiraRetryClient::fetch_chart_by_id;
    }

    #[test]
    fn default_policy_has_safe_timeout_and_retries() {
        let cfg = PhiraHttpPolicyConfig::default();
        let policy = cfg.into_policy();
        assert!(policy.timeout.as_millis() >= 5000, "default timeout >= 5s");
        assert!(policy.max_retries >= 1, "default retries >= 1");
    }

    /// `StreamLogOnly` 只递增重试计数并记录日志，绝不向任何
    /// 传输发送包（官方客户端在认证握手窗口内不得收到 PMP 扩展 Chat）。
    /// 该变体不携带 sender，因此无需构造 `StreamSender` 即可验证。
    #[tokio::test]
    async fn stream_log_only_notice_counts_without_sending() {
        let client = PhiraRetryClient::new(PhiraHttpPolicy::default()).unwrap();
        let before = client.counters.retry_notices.load(Ordering::Relaxed);
        client
            .send_retry_notice(&PhiraRetryNoticeTarget::StreamLogOnly)
            .await;
        assert_eq!(
            client.counters.retry_notices.load(Ordering::Relaxed),
            before + 1,
            "StreamLogOnly must still count the retry for operator observability"
        );
    }

    #[test]
    fn denies_private_loopback_and_metadata_chart_urls() {
        for url in [
            "http://127.0.0.1/chart.zip",
            "http://10.0.0.1/chart.zip",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]/chart.zip",
            "http://localhost/chart.zip",
        ] {
            assert!(PhiraRetryClient::url_is_denied(url), "{url} must be denied");
        }
        assert!(!PhiraRetryClient::url_is_denied(
            "https://example.com/chart.zip"
        ));
        assert!(!PhiraRetryClient::url_is_denied(
            "https://files.example.com/a.phi"
        ));
    }
}
