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

/// Audio extensions considered when selecting a chart audio entry.
/// AAC/ADTS is intentionally excluded: there is no verified duration probe for
/// it, and ADTS sync words can look like MP3 frames to a heuristic scanner. An
/// `.aac`-only chart falls back to the 10000s + unavailable path instead of
/// risking a plausible-but-wrong MP3-scan duration. M4A (ftyp) stays lofty-only
/// and is not backed by a real fixture yet.
const CHART_AUDIO_EXTS: [&str; 7] = [".mp3", ".flac", ".wav", ".ogg", ".oga", ".opus", ".m4a"];

/// Default-language fallback for retry notices sent on a raw stream before a
/// user language is available. Must match the en-US `phira-retry-notice` text.
pub const PHIRA_RETRY_NOTICE: &str =
    "Phira server connection is unstable, retrying for a smooth experience";
pub const PHIRA_LEGACY_502_MARKER: &str = "认证失败 502错误";
pub const PHIRA_LEGACY_502_TEXT: &str =
    "认证失败 502错误 Phira服务器太烂了，我们正在重试以保证你的流畅体验 /拜谢";

/// zip 中央目录条目（只取谱面时长解析所需的字段）。
#[derive(Debug, Clone, Copy)]
struct ZipEntry {
    compression: u16,
    compressed_size: u32,
    uncompressed_size: u32,
    fn_len: u16,
    extra_len: u16,
    local_offset: u32,
}

/// Whether a zip entry name has one of the supported chart-audio extensions
/// (case-insensitive, matching `CHART_AUDIO_EXTS`; `.aac` is intentionally not
/// selected).
fn is_chart_audio_entry_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    CHART_AUDIO_EXTS.iter().any(|ext| lower.ends_with(ext))
}

/// Preview/demo entries are not the playable chart audio when a full entry
/// exists; names are matched case-insensitively.
fn is_preview_audio_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("preview") || lower.contains("demo")
}

/// Pick the audio entry from the zip central directory: prefer non-preview
/// entries (largest wins), and fall back to preview entries only when nothing
/// else is present. `entries` are `(entry, filename)` pairs.
fn select_audio_entry(entries: &[(ZipEntry, String)]) -> Option<(ZipEntry, String)> {
    let full = entries
        .iter()
        .filter(|(_, name)| !is_preview_audio_name(name))
        .max_by_key(|(entry, _)| entry.uncompressed_size);
    full.or_else(|| {
        entries
            .iter()
            .max_by_key(|(entry, _)| entry.uncompressed_size)
    })
    .map(|(entry, name)| (*entry, name.clone()))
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

/// 跳过 ID3v2 标签头（10 字节 + synchsafe 声明长度）；非 ID3 返回 None。
fn id3v2_payload_end(data: &[u8]) -> Option<usize> {
    if data.len() < 10 || &data[..3] != b"ID3" {
        return None;
    }
    let tag_size = ((data[6] as usize & 0x7f) << 21)
        | ((data[7] as usize & 0x7f) << 14)
        | ((data[8] as usize & 0x7f) << 7)
        | (data[9] as usize & 0x7f);
    10usize.checked_add(tag_size)
}

/// 找 OGG 起点：允许前面有 ID3v2 标签或垃圾字节（首 4KB 内找 `OggS`）。
fn find_ogg_start(data: &[u8]) -> Option<usize> {
    if let Some(offset) = id3v2_payload_end(data) {
        if data.get(offset..offset + 4) == Some(b"OggS".as_slice()) {
            return Some(offset);
        }
    }
    let limit = data.len().min(4096);
    if limit < 4 {
        return None;
    }
    (0..=limit - 4).find(|&pos| data.get(pos..pos + 4) == Some(b"OggS".as_slice()))
}

/// OGG（Vorbis/Opus）扫描结果：结构校验通过后的原始时长与诊断信息。
/// 合理性闸门在 `resolve_ogg_audio_duration`/`SetChartDuration` 中执行；
/// 这里保留原始值，便于 scan 与 lofty 交叉校验与日志记录。
#[derive(Debug, Clone, Copy, PartialEq)]
struct OggScanInfo {
    duration_secs: f64,
    pages: u32,
    chains: u32,
    last_granule: u64,
    sample_rate: u32,
    pre_skip: u64,
    is_opus: bool,
    start_offset: usize,
}

#[derive(Debug, Default)]
struct OggStreamScan {
    pages: u32,
    last_granule: Option<u64>,
    sample_rate: Option<u32>,
    pre_skip: u64,
    is_opus: bool,
    first_packet: Vec<u8>,
    first_packet_done: bool,
    header_checked: bool,
}

/// 手动扫描 OGG（Vorbis/Opus）时长：按流（serial）重组首包识别编码头，
/// 取最后一条有效链的末页 granule / 采样率；Opus 减 pre_skip。
///
/// 结构要求（不满足返回 None，由调用方回落 lofty）：
/// - 允许开头有 ID3v2/垃圾字节（首 4KB 内定位 `OggS`）；
/// - 页面头/段表/body 边界必须完整，截断/越界直接拒绝；
/// - 每个候选流 `pages >= 2`（避免单页 header 误判）、`sample_rate > 0`、
///   `last_granule > 0`；Opus 要求 `last_granule > pre_skip` 且固定 48000Hz；
/// - 首包可跨页重组；Vorbis 采样率取首包 `\x01vorbis`，Opus 取 `OpusHead`；
/// - 链式流按 serial 分组，取最后一条有效链（不回退到旧链的 granule/采样率）。
fn ogg_scan(data: &[u8]) -> Option<OggScanInfo> {
    let start = find_ogg_start(data)?;
    let mut i = start;
    let mut order: Vec<u32> = Vec::new();
    let mut streams: HashMap<u32, OggStreamScan> = HashMap::new();
    let mut total_pages = 0usize;

    while i + 27 <= data.len() && data.get(i..i + 4) == Some(b"OggS".as_slice()) {
        let header_type = data[i + 5];
        let granule = u64::from_le_bytes(data[i + 6..i + 14].try_into().ok()?);
        let serial = u32::from_le_bytes(data[i + 14..i + 18].try_into().ok()?);
        let nsegs = data[i + 26] as usize;
        let seg_end = i.checked_add(27)?.checked_add(nsegs)?;
        if seg_end > data.len() {
            return None;
        }
        let lacing = &data[i + 27..seg_end];
        let mut body_len = 0usize;
        for &seg in lacing {
            body_len = body_len.checked_add(seg as usize)?;
        }
        let body_end = seg_end.checked_add(body_len)?;
        if body_end > data.len() {
            return None;
        }
        let body = &data[seg_end..body_end];

        let is_bos = header_type & 0x02 != 0;
        if is_bos {
            // A new BOS page on an existing serial starts a new chain generation.
            if streams.insert(serial, OggStreamScan::default()).is_none() {
                order.push(serial);
            }
        } else if let std::collections::hash_map::Entry::Vacant(slot) = streams.entry(serial) {
            order.push(serial);
            slot.insert(OggStreamScan::default());
        }
        let entry = streams.get_mut(&serial)?;

        // Reassemble the first packet (may span pages) to locate the codec
        // identification header. Lacing values < 255 terminate a packet.
        if !entry.first_packet_done {
            let mut seg_offset = 0usize;
            for &seg in lacing {
                let seg_len = seg as usize;
                if entry.first_packet.len() + seg_len <= 64 * 1024 {
                    entry
                        .first_packet
                        .extend_from_slice(&body[seg_offset..seg_offset + seg_len]);
                }
                seg_offset += seg_len;
                if seg < 255 {
                    entry.first_packet_done = true;
                    break;
                }
            }
            if entry.first_packet_done && !entry.header_checked {
                entry.header_checked = true;
                let packet = &entry.first_packet;
                if packet.starts_with(b"OpusHead") && packet.len() >= 12 {
                    entry.is_opus = true;
                    entry.pre_skip = u16::from_le_bytes([packet[10], packet[11]]) as u64;
                    entry.sample_rate = Some(48_000);
                } else if packet.starts_with(b"\x01vorbis") && packet.len() >= 16 {
                    entry.sample_rate = Some(u32::from_le_bytes([
                        packet[12], packet[13], packet[14], packet[15],
                    ]));
                }
            }
        }
        if granule != u64::MAX {
            entry.last_granule = Some(granule);
        }
        entry.pages += 1;
        total_pages += 1;
        i = body_end;
        if order.len() > 1024 {
            return None;
        }
        if total_pages > 200_000 {
            break;
        }
    }

    let chains = order
        .iter()
        .filter(|serial| {
            streams.get(serial).is_some_and(|state| {
                state.sample_rate.is_some_and(|rate| rate > 0)
                    && state.pages >= 2
                    && state.last_granule.is_some_and(|granule| granule > 0)
            })
        })
        .count() as u32;

    // Last valid chain wins (chained streams: use that chain's granule and
    // sample rate, never a mix of the first page's rate and the last granule).
    for serial in order.iter().rev() {
        let Some(state) = streams.get(serial) else {
            continue;
        };
        let Some(rate) = state.sample_rate.filter(|rate| *rate > 0) else {
            continue;
        };
        let Some(raw_granule) = state.last_granule else {
            continue;
        };
        if state.pages < 2 || raw_granule == 0 {
            continue;
        }
        let granule = if state.is_opus {
            if raw_granule <= state.pre_skip {
                continue;
            }
            raw_granule - state.pre_skip
        } else {
            raw_granule
        };
        return Some(OggScanInfo {
            duration_secs: granule as f64 / rate as f64,
            pages: state.pages,
            chains: chains.max(1),
            last_granule: raw_granule,
            sample_rate: rate,
            pre_skip: state.pre_skip,
            is_opus: state.is_opus,
            start_offset: start,
        });
    }
    None
}

/// OGG/Opus 交叉校验：scan 与 lofty 都先过合理性闸门（5s..=1h）。
/// - 两者都合理：扫描优先（lofty 对部分 OGG 估算不准）；
/// - 仅扫描合理：用扫描；
/// - 扫描缺失/不合理而 lofty 合理：回落 lofty（例如 CDN 错位导致极小扫描值）；
/// - 两者都不合理/缺失：None（走 10000s 兜底 + 解析失败提示）。
fn resolve_ogg_audio_duration(scan: Option<f64>, lofty: Option<f64>) -> Option<f64> {
    let scan_ok = scan.filter(|secs| crate::chart_duration::chart_duration_is_plausible(*secs));
    let lofty_ok = lofty.filter(|secs| crate::chart_duration::chart_duration_is_plausible(*secs));
    scan_ok.or(lofty_ok)
}

/// 音频容器识别：优先魔数（OggS / ID3+MP3 / OggS after ID3 / fLaC / RIFF-WAVE / ftyp），
/// 其次扩展名兜底，最后尝试 MP3 帧同步。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioContainer {
    Mp3,
    Ogg,
    Flac,
    Wav,
    Mp4,
    Unknown,
}

impl AudioContainer {
    fn as_str(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Ogg => "ogg",
            Self::Flac => "flac",
            Self::Wav => "wav",
            Self::Mp4 => "mp4",
            Self::Unknown => "unknown",
        }
    }
}

fn detect_audio_container(audio: &[u8], ext_hint: Option<&str>) -> AudioContainer {
    if audio.starts_with(b"OggS") {
        return AudioContainer::Ogg;
    }
    if audio.starts_with(b"ID3") {
        if let Some(offset) = id3v2_payload_end(audio) {
            if audio.get(offset..offset + 4) == Some(b"OggS".as_slice()) {
                return AudioContainer::Ogg;
            }
            // ID3v2 tag + stray bytes + OggS within the first 4KB: tolerate the
            // same way as leading garbage. Do not scan inside the ID3 tag itself.
            let scan_limit = audio.len().min(4096);
            if offset < scan_limit
                && audio[offset..scan_limit]
                    .windows(4)
                    .any(|window| window == b"OggS")
            {
                return AudioContainer::Ogg;
            }
        }
        return AudioContainer::Mp3;
    }
    if find_ogg_start(audio).is_some() {
        return AudioContainer::Ogg;
    }
    if audio.starts_with(b"fLaC") {
        return AudioContainer::Flac;
    }
    if audio.starts_with(b"RIFF") && audio.get(8..12) == Some(b"WAVE".as_slice()) {
        return AudioContainer::Wav;
    }
    if audio.len() >= 12 && audio.get(4..8) == Some(b"ftyp".as_slice()) {
        return AudioContainer::Mp4;
    }
    if let Some(ext) = ext_hint {
        match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
            "mp3" => return AudioContainer::Mp3,
            "ogg" | "oga" | "opus" => return AudioContainer::Ogg,
            "flac" => return AudioContainer::Flac,
            "wav" => return AudioContainer::Wav,
            "m4a" | "mp4" => return AudioContainer::Mp4,
            // ADTS/AAC: never let a `.aac` hint fall through to the MP3 sync
            // heuristic; only the lofty fallback is attempted (currently
            // unverified, normally returning None -> 10000s fallback).
            "aac" => return AudioContainer::Unknown,
            _ => {}
        }
    }
    if audio
        .windows(4)
        .take(4096)
        .any(|window| window[0] == 0xFF && window[1] & 0xE0 == 0xE0)
    {
        return AudioContainer::Mp3;
    }
    AudioContainer::Unknown
}

/// 用 lofty 探针解析音频时长（MP3/FLAC/WAV/OGG/M4A 等），返回秒。
/// lofty 的 Probe API 只接受文件路径，音频先落临时文件再解析。
fn lofty_duration(audio: &[u8]) -> Option<f64> {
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

/// 音频探测结果（日志/交叉校验用；`duration` 为最终采用值）。
#[derive(Debug, Clone, Default)]
struct AudioProbe {
    duration: Option<f64>,
    container: &'static str,
    method: &'static str,
    scan_secs: Option<f64>,
    lofty_secs: Option<f64>,
}

/// 详细探测：魔数分派 + 各格式扫描/lofty 回落。MP3 保持既有行为（手动
/// 帧扫描优先，VBR 更准；过短结果由 actor 合理性闸门拒绝）；OGG/Opus 做
/// 结构校验 + scan/lofty 交叉校验；其余容器走 lofty。
fn probe_audio_detailed(audio: &[u8], ext_hint: Option<&str>) -> AudioProbe {
    let container = detect_audio_container(audio, ext_hint);
    let mut probe = AudioProbe {
        container: container.as_str(),
        method: "none",
        ..Default::default()
    };
    match container {
        AudioContainer::Mp3 => {
            // MP3：跳过 ID3v2 标签头后手动扫描帧（VBR 准确）。
            let offset = id3v2_payload_end(audio).unwrap_or(0).min(audio.len());
            let scan = mp3_duration_scan(&audio[offset..]);
            probe.scan_secs = scan;
            if let Some(scan) = scan {
                probe.duration = Some(scan);
                probe.method = "mp3-scan";
                return probe;
            }
            let lofty = lofty_duration(audio);
            probe.lofty_secs = lofty;
            probe.duration = lofty;
            if lofty.is_some() {
                probe.method = "lofty";
            }
        }
        AudioContainer::Ogg => {
            let info = ogg_scan(audio);
            let scan = info.map(|info| info.duration_secs);
            probe.scan_secs = scan;
            let lofty = lofty_duration(audio);
            probe.lofty_secs = lofty;
            let resolved = resolve_ogg_audio_duration(scan, lofty);
            probe.duration = resolved;
            if resolved.is_some() {
                probe.method =
                    if scan.is_some_and(crate::chart_duration::chart_duration_is_plausible) {
                        "ogg-scan"
                    } else {
                        "ogg-lofty-fallback"
                    };
            }
            if let Some(info) = info {
                tracing::debug!(
                    pages = info.pages,
                    chains = info.chains,
                    last_granule = info.last_granule,
                    sample_rate = info.sample_rate,
                    pre_skip = info.pre_skip,
                    is_opus = info.is_opus,
                    start_offset = info.start_offset,
                    lofty_secs = ?lofty,
                    resolved = ?resolved,
                    "chart_duration: OGG scan result"
                );
            }
        }
        _ => {
            let lofty = lofty_duration(audio);
            probe.lofty_secs = lofty;
            probe.duration = lofty;
            if lofty.is_some() {
                probe.method = "lofty";
            }
        }
    }
    if probe.duration.is_none() {
        tracing::debug!(?probe, "chart_duration: probe produced no duration");
    }
    probe
}

/// 用 lofty/手动扫描解析音频时长（MP3/OGG/Opus/FLAC/WAV；M4A 经 lofty），
/// 返回秒；不暴露诊断信息，供既有测试/调用方使用。
#[cfg(test)]
fn probe_audio_duration(audio: &[u8]) -> Option<f64> {
    probe_audio_detailed(audio, None).duration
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
    /// .phira zip via HTTP Range requests and probing it by content magic
    /// (MP3/OGG/Opus/FLAC/WAV, with lofty fallback for other containers).
    /// OGG/Opus scans are structurally validated and cross-checked against
    /// lofty; only a plausible 5s..=1h result is returned. Returns seconds,
    /// or None if unavailable/implausible (caller falls back to 10000s).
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

        // 4. Walk central directory, collect audio entries, then prefer a
        // non-preview entry (largest wins) so `preview`/`demo` files cannot
        // shadow the playable chart audio.
        let mut candidates: Vec<(ZipEntry, String)> = Vec::new();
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
            if !is_chart_audio_entry_name(&filename) {
                continue;
            }
            candidates.push((entry, filename.into_owned()));
        }
        let Some((entry, best_name)) = select_audio_entry(&candidates) else {
            tracing::debug!(file_url, "chart_duration: no audio entry in central dir");
            return None;
        };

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

        // 7. Probe duration：魔数分派 + OGG/Opus 扫描/lofty 交叉校验 + 合理性闸门。
        // 具体格式由内容决定，扩展名仅作兜底；OGG/Opus 不再整类跳过。
        let ext = best_name
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let probe = probe_audio_detailed(&audio, Some(&ext));
        let dur = probe.duration;
        tracing::debug!(
            file_url,
            entry = %best_name,
            audio_len = audio.len(),
            container = probe.container,
            method = probe.method,
            scan_secs = ?probe.scan_secs,
            lofty_secs = ?probe.lofty_secs,
            ?dur,
            "chart_duration: computed"
        );
        if dur.is_none() {
            tracing::warn!(
                file_url,
                entry = %best_name,
                audio_len = audio.len(),
                scan_secs = ?probe.scan_secs,
                lofty_secs = ?probe.lofty_secs,
                "chart_duration: audio probe returned no plausible duration (fallback 10000s)"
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
                let lang = crate::l10n::Language::default();
                let body = crate::l10n::translate_system(
                    &lang,
                    "phira-retry-notice",
                    &fluent::FluentArgs::new(),
                );
                let cmd = ServerCommand::Message(Message::Chat {
                    user: 0,
                    content: crate::message_display::system_message(&lang, &body),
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
                let content = crate::message_display::system_message(&lang, &content);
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

    /// Build one OGG page. `complete=true` terminates the packet with a
    /// lacing value < 255 (a zero-length terminator when the body is a
    /// multiple of 255); `complete=false` is used for a first packet that
    /// continues on the next page and requires a 255-byte body.
    fn synth_ogg_page(
        serial: u32,
        seq: u32,
        header_type: u8,
        granule: u64,
        body: &[u8],
        complete: bool,
    ) -> Vec<u8> {
        let mut lacing = Vec::new();
        let mut remaining = body.len();
        while remaining >= 255 {
            lacing.push(255);
            remaining -= 255;
        }
        if complete {
            lacing.push(remaining as u8);
        } else {
            assert_eq!(
                remaining, 0,
                "incomplete page body must be a multiple of 255"
            );
        }
        let mut page = Vec::with_capacity(27 + lacing.len() + body.len());
        page.extend_from_slice(b"OggS");
        page.push(0); // version
        page.push(header_type);
        page.extend_from_slice(&granule.to_le_bytes());
        page.extend_from_slice(&serial.to_le_bytes());
        page.extend_from_slice(&seq.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes()); // crc（扫描/测试不校验）
        page.push(lacing.len() as u8);
        page.extend_from_slice(&lacing);
        page.extend_from_slice(body);
        page
    }

    fn vorbis_header(sample_rate: u32) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(b"\x01vorbis");
        body.extend_from_slice(&0u32.to_le_bytes()); // version
        body.push(2); // channels
        body.extend_from_slice(&sample_rate.to_le_bytes());
        body.extend(std::iter::repeat_n(0u8, 30 - body.len()));
        body
    }

    fn opus_header(pre_skip: u16) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(b"OpusHead");
        body.push(1); // version
        body.push(2); // channels
        body.extend_from_slice(&pre_skip.to_le_bytes());
        body.extend_from_slice(&48000u32.to_le_bytes()); // input sample rate
        body.extend(std::iter::repeat_n(0u8, 19 - body.len()));
        body
    }

    /// One Vorbis chain: BOS header page + `data_pages` data pages (EOS on the
    /// last one). Total duration = `total_granule / sample_rate`.
    fn synth_vorbis_chain(
        serial: u32,
        sample_rate: u32,
        total_granule: u64,
        data_pages: usize,
    ) -> Vec<u8> {
        let mut out = synth_ogg_page(serial, 0, 0x02, 0, &vorbis_header(sample_rate), true);
        for page in 1..=data_pages {
            let granule = total_granule * page as u64 / data_pages as u64;
            let header_type = if page == data_pages { 0x04 } else { 0x00 };
            out.extend_from_slice(&synth_ogg_page(
                serial,
                page as u32,
                header_type,
                granule,
                b"vorbis-data",
                true,
            ));
        }
        out
    }

    /// One Opus chain: BOS header page + `data_pages` data pages. Opus always
    /// reports 48000Hz and subtracts `pre_skip` from the final granule.
    fn synth_opus_chain(serial: u32, pre_skip: u16, total_granule: u64) -> Vec<u8> {
        let mut out = synth_ogg_page(serial, 0, 0x02, 0, &opus_header(pre_skip), true);
        out.extend_from_slice(&synth_ogg_page(
            serial,
            1,
            0x04,
            total_granule,
            b"opus-data",
            true,
        ));
        out
    }

    fn synth_ogg_vorbis(sample_rate: u32, granule: u64) -> Vec<u8> {
        synth_vorbis_chain(1, sample_rate, granule, 1)
    }

    #[test]
    fn ogg_scan_vorbis_duration_from_last_granule() {
        // 44100Hz, last granule 264600 = 6s (two pages: header + data).
        let ogg = synth_ogg_vorbis(44100, 264_600);
        let info = ogg_scan(&ogg).expect("valid two-page Vorbis");
        assert!((info.duration_secs - 6.0).abs() < 1e-9);
        assert_eq!(info.pages, 2);
        assert_eq!(info.chains, 1);
        assert_eq!(info.sample_rate, 44_100);
        assert!(!info.is_opus);
        assert_eq!(info.start_offset, 0);
        assert_eq!(ogg_scan(&ogg).map(|info| info.duration_secs), Some(6.0));
    }

    #[test]
    fn ogg_scan_uses_last_non_sentinel_granule() {
        // Header page, data page granule 441000 (10s), EOS page with the
        // sentinel granule (-1) that must be ignored.
        let mut ogg = synth_ogg_page(1, 0, 0x02, 0, &vorbis_header(44100), true);
        ogg.extend_from_slice(&synth_ogg_page(1, 1, 0, 441_000, b"data", true));
        ogg.extend_from_slice(&synth_ogg_page(1, 2, 0x04, u64::MAX, b"data", true));
        let info = ogg_scan(&ogg).expect("sentinel last granule");
        assert!((info.duration_secs - 10.0).abs() < 1e-9);
        assert_eq!(info.pages, 3);
        assert_eq!(info.last_granule, 441_000);
    }

    #[test]
    fn ogg_scan_opus_subtracts_pre_skip() {
        // Opus: 48000Hz, pre_skip 312, last granule 288312 ->
        // (288312 - 312) / 48000 = 6.0s.
        let ogg = synth_opus_chain(1, 312, 288_312);
        let info = ogg_scan(&ogg).expect("valid Opus");
        assert!((info.duration_secs - 6.0).abs() < 1e-9);
        assert!(info.is_opus);
        assert_eq!(info.pre_skip, 312);
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.pages, 2);
    }

    #[test]
    fn ogg_scan_requires_at_least_two_pages() {
        // A single page (even with a plausible granule) is not a playable
        // stream and must be rejected instead of producing a bogus duration.
        let single = synth_ogg_page(1, 0, 0x06, 264_600, &vorbis_header(44100), true);
        assert!(ogg_scan(&single).is_none());
    }

    #[test]
    fn ogg_scan_allows_leading_id3_and_garbage() {
        let ogg = synth_vorbis_chain(1, 44100, 264_600, 1);
        // ID3v2.3 header + 10 bytes payload, then 64 stray bytes, then OGG.
        let mut audio = vec![b'I', b'D', b'3', 3, 0, 0, 0, 0, 0, 10];
        audio.extend(std::iter::repeat_n(0u8, 10));
        audio.extend(std::iter::repeat_n(0xAAu8, 64));
        audio.extend_from_slice(&ogg);
        let info = ogg_scan(&audio).expect("OGG after ID3+garbage");
        assert_eq!(info.start_offset, 84);
        assert!((info.duration_secs - 6.0).abs() < 1e-9);
        assert_eq!(probe_audio_duration(&audio), Some(6.0));
    }

    #[test]
    fn ogg_scan_reassembles_first_packet_across_pages() {
        // The Vorbis identification packet starts on page 1 and ends on page 2.
        let mut header = vorbis_header(44100);
        header.resize(300, 0);
        let mut ogg = synth_ogg_page(1, 0, 0x02, 0, &header[..255], false);
        ogg.extend_from_slice(&synth_ogg_page(1, 1, 0x04, 264_600, &header[255..], true));
        let info = ogg_scan(&ogg).expect("header split across pages");
        assert_eq!(info.sample_rate, 44_100);
        assert!((info.duration_secs - 6.0).abs() < 1e-9);
    }

    #[test]
    fn ogg_scan_chained_streams_use_the_last_valid_chain() {
        // Chain A: 44100Hz, 6s. Chain B: 48000Hz, 10s. The last chain's sample
        // rate and granule must be used (never chain A's rate with B's granule).
        let mut ogg = synth_vorbis_chain(1, 44100, 264_600, 1);
        ogg.extend_from_slice(&synth_vorbis_chain(2, 48000, 480_000, 1));
        let info = ogg_scan(&ogg).expect("chained OGG");
        assert_eq!(info.chains, 2);
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.pages, 2);
        assert!((info.duration_secs - 10.0).abs() < 1e-9);
    }

    #[test]
    fn ogg_scan_skips_invalid_last_chain_and_uses_previous_valid_chain() {
        let mut ogg = synth_vorbis_chain(1, 44100, 264_600, 1);
        // Trailing stream with only a header page (pages < 2) must not win.
        ogg.extend_from_slice(&synth_ogg_page(9, 0, 0x02, 0, &vorbis_header(48000), true));
        let info = ogg_scan(&ogg).expect("fallback to previous valid chain");
        assert_eq!(info.sample_rate, 44_100);
        assert_eq!(info.chains, 1);
        assert!((info.duration_secs - 6.0).abs() < 1e-9);
    }

    #[test]
    fn ogg_scan_rejects_truncated_pages() {
        let ogg = synth_vorbis_chain(1, 44100, 264_600, 1);
        let truncated = &ogg[..ogg.len() - 3];
        assert!(ogg_scan(truncated).is_none());
        // Truncated segment table (body missing entirely).
        let short = &ogg[..30];
        assert!(ogg_scan(short).is_none());
    }

    #[test]
    fn ogg_scan_rejects_opus_pre_skip_not_below_granule() {
        // pre_skip == granule means zero playable samples: reject.
        let ogg = synth_opus_chain(1, 312, 312);
        assert!(ogg_scan(&ogg).is_none());
    }

    #[test]
    fn resolve_ogg_duration_cross_checks_scan_and_lofty() {
        // Both plausible: scan wins (lofty underestimates some OGG files).
        assert_eq!(
            resolve_ogg_audio_duration(Some(276.4), Some(275.9)),
            Some(276.4)
        );
        // Corrupt tiny scan + plausible lofty: fall back to lofty.
        assert_eq!(
            resolve_ogg_audio_duration(Some(0.05), Some(276.4)),
            Some(276.4)
        );
        // Plausible scan + tiny lofty: keep scan.
        assert_eq!(
            resolve_ogg_audio_duration(Some(276.4), Some(0.05)),
            Some(276.4)
        );
        // Both implausible: reject (actor falls back to 10000s).
        assert_eq!(resolve_ogg_audio_duration(Some(0.05), Some(0.1)), None);
        assert_eq!(resolve_ogg_audio_duration(Some(99_999.0), None), None);
        // Scan failed, lofty plausible: fall back to lofty.
        assert_eq!(resolve_ogg_audio_duration(None, Some(276.4)), Some(276.4));
        // Scan tiny, lofty missing: reject.
        assert_eq!(resolve_ogg_audio_duration(Some(0.05), None), None);
    }

    #[test]
    fn probe_rejects_implausible_ogg_value_before_actor_gate() {
        // Two pages but a tiny granule -> raw scan is 0.002s. With no plausible
        // lofty fallback the probe must return None (not a tiny duration).
        let mut ogg = synth_ogg_page(1, 0, 0x02, 0, &vorbis_header(44100), true);
        ogg.extend_from_slice(&synth_ogg_page(1, 1, 0x04, 100, b"data", true));
        let info = ogg_scan(&ogg).expect("structurally valid");
        assert!((info.duration_secs - 100.0 / 44100.0).abs() < 1e-9);
        let probe = probe_audio_detailed(&ogg, Some("ogg"));
        assert_eq!(probe.scan_secs, Some(info.duration_secs));
        assert_eq!(
            probe.duration, None,
            "tiny OGG must not be returned as a plausible duration: {probe:?}"
        );
    }

    #[test]
    fn probe_returns_plausible_ogg_duration() {
        let ogg = synth_vorbis_chain(1, 44100, 264_600, 2);
        let probe = probe_audio_detailed(&ogg, Some("ogg"));
        assert_eq!(probe.container, "ogg");
        assert_eq!(probe.method, "ogg-scan");
        assert_eq!(probe.duration, Some(6.0));
    }

    #[test]
    fn detect_audio_container_prefers_magic_and_falls_back_to_extension() {
        assert_eq!(
            detect_audio_container(b"OggS\x00\x00", None),
            AudioContainer::Ogg
        );
        assert_eq!(
            detect_audio_container(b"ID3\x03\x00\x00\x00\x00\x00\x00OggS", None),
            AudioContainer::Ogg
        );
        assert_eq!(
            detect_audio_container(b"ID3\x03\x00\x00\x00\x00\x00\x00\xff\xfb\x90\x00", None),
            AudioContainer::Mp3
        );
        assert_eq!(
            detect_audio_container(b"fLaC\x00\x00\x00\x00", None),
            AudioContainer::Flac
        );
        assert_eq!(
            detect_audio_container(b"RIFF\x00\x00\x00\x00WAVEfmt ", None),
            AudioContainer::Wav
        );
        assert_eq!(
            detect_audio_container(b"\x00\x00\x00\x18ftypM4A ", None),
            AudioContainer::Mp4
        );
        // Extension fallback when magic is absent/unknown.
        assert_eq!(
            detect_audio_container(b"plain bytes", Some("mp3")),
            AudioContainer::Mp3
        );
        assert_eq!(
            detect_audio_container(b"plain bytes", Some("oga")),
            AudioContainer::Ogg
        );
        assert_eq!(
            detect_audio_container(b"plain bytes", None),
            AudioContainer::Unknown
        );
    }

    #[test]
    fn aac_is_not_treated_as_mp3_or_selected_as_audio_entry() {
        // ADTS sync word (0xFFF1...) with an `.aac` hint must not enter the MP3
        // scan heuristic; only lofty fallback is possible.
        let adts = b"\xff\xf1\x50\x80\x00\x1f\xfc\x00\x00\x00";
        assert_eq!(
            detect_audio_container(adts, Some("aac")),
            AudioContainer::Unknown
        );
        let probe = probe_audio_detailed(adts, Some("aac"));
        assert_eq!(probe.container, "unknown");
        assert_eq!(
            probe.scan_secs, None,
            "AAC/ADTS must not be scanned as MP3 frames: {probe:?}"
        );
        // Entries: `.aac` is excluded by the selection predicate; M4A stays
        // lofty-only. (`select_audio_entry` only ranks already-filtered audio
        // candidates; an `.aac`-only chart yields no candidates and therefore
        // falls back to Unavailable/10000s.)
        assert!(!CHART_AUDIO_EXTS.contains(&".aac"));
        assert!(CHART_AUDIO_EXTS.contains(&".m4a"));
        assert!(!is_chart_audio_entry_name("chart.aac"));
        assert!(!is_chart_audio_entry_name("CHART.AAC"));
        assert!(is_chart_audio_entry_name("chart.mp3"));
        assert!(is_chart_audio_entry_name("audio/chart.M4A"));
    }

    fn zip_entry(uncompressed_size: u32, local_offset: u32) -> ZipEntry {
        ZipEntry {
            compression: 0,
            compressed_size: uncompressed_size,
            uncompressed_size,
            fn_len: 0,
            extra_len: 0,
            local_offset,
        }
    }

    #[test]
    fn select_audio_entry_prefers_non_preview_entries() {
        let entries = vec![
            (zip_entry(10_000, 0), "audio_preview.mp3".to_string()),
            (zip_entry(5_000, 100), "chart.mp3".to_string()),
        ];
        let selected = select_audio_entry(&entries).expect("audio entry");
        assert_eq!(selected.1, "chart.mp3");
        assert_eq!(selected.0.uncompressed_size, 5_000);

        // Only preview entries: fall back to the largest preview.
        let only_preview = vec![
            (zip_entry(100, 0), "DEMO.mp3".to_string()),
            (zip_entry(300, 100), "preview.ogg".to_string()),
        ];
        let selected = select_audio_entry(&only_preview).expect("preview fallback");
        assert_eq!(selected.1, "preview.ogg");

        // No audio entries at all.
        assert!(select_audio_entry(&[]).is_none());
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

    #[test]
    fn retry_notice_constant_matches_default_locale_text() {
        let lang = crate::l10n::Language::default();
        let translated = crate::l10n::translate_system(
            &lang,
            "phira-retry-notice",
            &fluent::FluentArgs::new(),
        );
        assert_eq!(PHIRA_RETRY_NOTICE, translated);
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
