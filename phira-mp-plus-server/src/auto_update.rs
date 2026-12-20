//! 自动更新：检查 GitHub Release、下载新版本、替换可执行文件并尝试重启。
//!
//! 手动（`update schedule`）与自动更新统一走"预约"流程：有新版本时写入
//! `state.pending_update`（幂等，不重复预约），后台执行器在无在线玩家且
//! 下线满 `min_idle_minutes` 分钟后自动应用。`update apply` 保留立即尝试
//! 语义（空闲不满只返回原因，不预约）。检查失败只记 warn（静默降级），
//! 不影响服务器启动与运行。
//!
//! 资产选择优先 `pmpd-linux-musl`（纯静态、无 glibc 依赖，兼容旧版 Linux）；
//! 替换二进制后置 `restart_requested`，由 main 的统一优雅停机管线 drain
//! 完会话与持久化写入再以 `RESTART_EXIT_CODE` 退出。进程不会 spawn 新进程：自管
//! 进程需由操作者或自管 supervisor 重新拉起；容器、systemd 与只读目录在
//! 替换前即被拒绝（见 `self_replace_blocked_reason`）。

use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

use crate::server::config::LiveConfig;
use crate::server::PlusServerState;

/// 已成功应用过的 Release tag（进程级），避免同一版本反复下载替换。
static LAST_APPLIED_TAG: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// 更新替换成功后当前进程的退出码。非零用于区分"更新重启"与正常停机：
/// 进程已走完优雅停机，但没有服务管理器接管，需外部按此退出码重新拉起
/// （systemd/容器部署在替换前已被拒绝，不会走到这里）。优雅停机完成后由
/// main 使用。
pub const RESTART_EXIT_CODE: i32 = 10;

/// 更新完成标记文件：替换二进制后写入目标版本号；新进程启动时据此输出
/// "更新完成"一次性提示（校验一致后删除）。
const UPDATED_VERSION_MARKER: &str = "data/update/updated-version";

/// Set when an update has replaced the binary and the process should finish
/// the shared graceful-shutdown pipeline, then exit with `RESTART_EXIT_CODE`.
static RESTART_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True once `apply` has replaced the executable and asked for a restart.
pub fn restart_requested() -> bool {
    RESTART_REQUESTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Process-wide single-flight guard: concurrent `update apply` calls (CLI,
/// scheduled runner, plugin) must not download/replace the binary twice.
static APPLY_IN_FLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct ApplyFlightGuard;

impl ApplyFlightGuard {
    fn acquire() -> Option<Self> {
        APPLY_IN_FLIGHT
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .ok()
            .map(|_| Self)
    }
}

impl Drop for ApplyFlightGuard {
    fn drop(&mut self) {
        APPLY_IN_FLIGHT.store(false, std::sync::atomic::Ordering::Release);
    }
}

const MAX_UPDATE_BYTES: u64 = 128 * 1024 * 1024;

/// Release asset names must be plain file names: reject path separators,
/// `..`, and anything outside the safe alphabet before they reach a path.
fn sanitize_asset_name(name: &str) -> Option<&str> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return None;
    }
    Some(name)
}

/// Docker/systemd/read-only deployments cannot safely replace a running
/// binary in place; `apply` reports this instead of corrupting the container
/// layer or failing halfway through.
pub(crate) fn self_replace_blocked_reason() -> Option<&'static str> {
    let container_var = ["container", "CONTAINER"]
        .iter()
        .find_map(|name| std::env::var(name).ok())
        .map(|value| {
            let value = value.trim().to_ascii_lowercase();
            !(value.is_empty() || value == "false" || value == "0")
        })
        .unwrap_or(false);
    if std::path::Path::new("/.dockerenv").exists() || container_var {
        return Some("running inside a container");
    }
    if std::env::var_os("INVOCATION_ID").is_some() || std::env::var_os("JOURNAL_STREAM").is_some() {
        return Some("running under systemd");
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let readonly = std::fs::metadata(&exe)
        .map(|meta| meta.permissions().readonly())
        .unwrap_or(true)
        && std::fs::metadata(dir)
            .map(|meta| meta.permissions().readonly())
            .unwrap_or(true);
    if readonly {
        return Some("executable or its directory is read-only");
    }
    None
}

/// Redirect policy shared by both release clients: HTTPS is enforced by the
/// client, and a redirect may only stay on GitHub release hosts (max 5 hops).
fn release_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let allowed_host = attempt
            .url()
            .host_str()
            .map(|host| {
                host.eq_ignore_ascii_case("github.com")
                    || host.ends_with(".github.com")
                    || host.eq_ignore_ascii_case("objects.githubusercontent.com")
                    || host.ends_with(".githubusercontent.com")
            })
            .unwrap_or(false);
        if !allowed_host || attempt.previous().len() >= 5 {
            attempt.stop()
        } else {
            attempt.follow()
        }
    })
}

pub fn check_updated_version_notice() -> Option<String> {
    let content = std::fs::read_to_string(UPDATED_VERSION_MARKER).ok()?;
    let _ = std::fs::remove_file(UPDATED_VERSION_MARKER);
    let marker_version = content.trim();
    if marker_version == env!("CARGO_PKG_VERSION") {
        Some(format!("更新完成：已更新到 v{marker_version}"))
    } else {
        warn!(
            target: "auto_update",
            marker = marker_version,
            current = env!("CARGO_PKG_VERSION"),
            "更新标记版本与当前版本不一致，已清除"
        );
        None
    }
}

pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_tag: String,
    pub release_url: String,
    pub published_at: String,
    /// 发布资产列表（apply 内部用于挑选当前平台资产）。
    pub(crate) assets: Vec<ReleaseAsset>,
}

/// GitHub Release 资产。
#[derive(Debug, Clone)]
pub(crate) struct ReleaseAsset {
    pub name: String,
    pub download_url: String,
}

/// 解析版本号：去掉 `v` 前缀，按 `.` 拆分为数字段。
/// 支持任意段数（如 `0.4.190`、`v0.5.2091`）；任何一段非纯数字返回 `None`
/// （调用方视为无更新，不崩溃）。
/// Split a tag into numeric core + prerelease flag.
///
/// `1.0.0-rc.1` parses as `([1,0,0], true)`: the numeric core is comparable and
/// the prerelease marker makes it older than the final `1.0.0`.
fn split_version(tag: &str) -> Option<(Vec<u64>, bool)> {
    let tag = tag.trim();
    let tag = tag
        .strip_prefix('v')
        .or_else(|| tag.strip_prefix('V'))
        .unwrap_or(tag);
    let (core, rest) = match tag.split_once('-') {
        Some((core, rest)) => (core, Some(rest)),
        None => (tag, None),
    };
    // Ignore build metadata (`+...`) in both forms.
    let core = core.split('+').next().unwrap_or(core);
    let segments: Vec<u64> = core
        .split('.')
        .map(|segment| segment.parse::<u64>().ok())
        .collect::<Option<_>>()?;
    if segments.is_empty() {
        return None;
    }
    let prerelease = rest.is_some() || tag.contains('-');
    Some((segments, prerelease))
}

pub fn parse_version(tag: &str) -> Option<Vec<u64>> {
    let s = tag.trim();
    let s = s.strip_prefix('v').unwrap_or(s);
    let mut parts = Vec::new();
    for seg in s.split('.') {
        match seg.parse::<u64>() {
            Ok(n) => parts.push(n),
            Err(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts)
}

/// 按数字段逐段比较（非字典序）：`latest` 大于 `current` 才为真。
/// 段数不足时按 0 补齐（`0.5` == `0.5.0`）。
pub fn is_newer(latest: &[u64], current: &[u64]) -> bool {
    let max_len = latest.len().max(current.len());
    for i in 0..max_len {
        let l = latest.get(i).copied().unwrap_or(0);
        let c = current.get(i).copied().unwrap_or(0);
        if l != c {
            return l > c;
        }
    }
    false
}

/// 比较两个版本 tag（均支持 `v` 前缀）：`a` 严格比 `b` 新才为真。
/// 任一版本无法解析时返回 `false`（保守处理，不覆盖预约）。
pub fn is_newer_tag(a: &str, b: &str) -> bool {
    match (split_version(a), split_version(b)) {
        (Some((a, a_pre)), Some((b, b_pre))) => match a.cmp(&b) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            // Same numeric core: a final release is newer than its rc.
            std::cmp::Ordering::Equal => !a_pre && b_pre,
        },
        _ => false,
    }
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    published_at: String,
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

/// 查询 GitHub 最新 Release 并与当前版本（CARGO_PKG_VERSION）对比。
pub async fn check(repo: &str) -> Result<UpdateInfo> {
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .https_only(true)
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .redirect(release_redirect_policy())
        .build()?;
    let resp = client
        .get(&url)
        // GitHub API 要求显式 User-Agent，否则返回 403。
        .header(
            reqwest::header::USER_AGENT,
            format!("pmpd/{}", env!("CARGO_PKG_VERSION")),
        )
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!("GitHub API 返回 {}（{url}）", resp.status());
    }
    let release: GithubRelease = resp.json().await?;

    let current_tag = format!("v{}", env!("CARGO_PKG_VERSION"));
    let latest = parse_version(&release.tag_name);
    let current = parse_version(&current_tag);
    let update_available = match (latest.as_deref(), current.as_deref()) {
        (Some(_), Some(_)) => is_newer_tag(&release.tag_name, &current_tag),
        // 无法解析的 tag 视为无更新，仅告警，绝不崩溃。
        (None, _) => {
            warn!(
                tag = %release.tag_name,
                "无法解析最新 Release 版本号，跳过更新判定"
            );
            false
        }
        (Some(_), None) => {
            warn!(
                current = %current_tag,
                "无法解析当前版本号，跳过更新判定"
            );
            false
        }
    };

    Ok(UpdateInfo {
        current_version: env!("CARGO_PKG_VERSION").to_string(),
        latest_version: release.tag_name.clone(),
        update_available,
        release_tag: release.tag_name,
        release_url: release.html_url,
        published_at: release.published_at,
        assets: release
            .assets
            .into_iter()
            .map(|a| ReleaseAsset {
                name: a.name,
                download_url: a.browser_download_url,
            })
            .collect(),
    })
}

/// 选择匹配当前平台的发布资产。
///
/// Linux 产物统一为静态 musl（x86_64/aarch64 各一件，纯静态、无 glibc
/// 依赖，兼容任意 Linux 版本）；Release 不再发布 glibc 构建。按优先级逐个
/// needle 精确匹配。全部未命中返回 `None`，调用方给出明确错误、不下载
/// 错误资产。
fn pick_asset(assets: &[ReleaseAsset]) -> Option<&ReleaseAsset> {
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    let needles: &[&str] = &["pmpd-linux-musl", "pmpd-x86_64-musl", "pmpd-amd64-musl"];
    #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
    let needles: &[&str] = &[
        "pmpd-linux-arm64-musl",
        "pmpd-aarch64-musl",
        "pmpd-arm64-musl",
    ];
    #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
    let needles: &[&str] = &["pmpd-windows-x86_64", "pmpd-windows"];
    #[cfg(not(any(
        all(target_arch = "x86_64", target_os = "linux"),
        all(target_arch = "aarch64", target_os = "linux"),
        all(target_arch = "x86_64", target_os = "windows")
    )))]
    let needles: &[&str] = &["pmpd-"];
    // Only the daemon artifact is eligible: `pmp-*` / `pmp-admin-*` must never
    // be picked as a self-update payload.
    for needle in needles {
        if let Some(asset) = assets
            .iter()
            .find(|a| a.name.starts_with("pmpd-") && a.name.contains(needle))
        {
            return Some(asset);
        }
    }
    None
}

/// Download a release checksum manifest with a strict size cap.
async fn expected_asset_sha256(assets: &[ReleaseAsset], asset_name: &str) -> Result<String> {
    let manifest = assets
        .iter()
        .find(|asset| {
            asset.name.eq_ignore_ascii_case("SHA256SUMS")
                || asset.name.eq_ignore_ascii_case("SHA256SUMS.txt")
        })
        .ok_or_else(|| anyhow!("Release 缺少 SHA256SUMS，拒绝自动更新"))?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .https_only(true)
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .redirect(release_redirect_policy())
        .build()?;
    let mut resp = client
        .get(&manifest.download_url)
        .header(
            reqwest::header::USER_AGENT,
            format!("phira-mp-plus-server/{}", env!("CARGO_PKG_VERSION")),
        )
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!("下载 SHA256SUMS 失败: {}", resp.status());
    }
    if resp
        .content_length()
        .is_some_and(|length| length > 1024 * 1024)
    {
        bail!("SHA256SUMS 异常过大");
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if body.len() + chunk.len() > 1024 * 1024 {
            bail!("SHA256SUMS 异常过大");
        }
        body.extend_from_slice(&chunk);
    }
    let text = String::from_utf8(body).map_err(|_| anyhow!("SHA256SUMS 不是 UTF-8"))?;
    checksum_for_asset(&text, asset_name)
        .ok_or_else(|| anyhow!("SHA256SUMS 中没有资产 {asset_name}"))
}

/// Parse the start offset of a `Content-Range: bytes <start>-<end>/<total>`
/// header.
fn content_range_start(value: &str) -> Option<u64> {
    let rest = value.trim().strip_prefix("bytes ")?;
    rest.split('-').next()?.trim().parse().ok()
}

fn checksum_for_asset(text: &str, asset_name: &str) -> Option<String> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        if name.trim_start_matches('*') == asset_name
            && hash.len() == 64
            && hash.chars().all(|ch| ch.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Stream an asset into a persistent `.part` file. Interrupted downloads are
/// resumed with Range; servers that ignore Range safely restart from byte 0.
async fn download_asset_to_part(download_url: &str, part_path: &std::path::Path) -> Result<()> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .https_only(true)
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .redirect(release_redirect_policy())
        .build()?;
    let mut last_error = None;
    for attempt in 0..3u64 {
        let existing = std::fs::metadata(part_path)
            .map(|meta| meta.len())
            .unwrap_or(0);
        let mut request = client.get(download_url).header(
            reqwest::header::USER_AGENT,
            format!("phira-mp-plus-server/{}", env!("CARGO_PKG_VERSION")),
        );
        if existing > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={existing}-"));
        }
        match request.send().await {
            Ok(mut response) if response.status().is_success() => {
                // Only resume when the server confirms the requested offset.
                // A 206 that starts anywhere else must not be spliced into the
                // existing bytes; `bytes 0-` means the server chose to send the
                // whole file, which is safe to write from scratch.
                let mut resumed = false;
                if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
                    let start = response
                        .headers()
                        .get(reqwest::header::CONTENT_RANGE)
                        .and_then(|value| value.to_str().ok())
                        .and_then(content_range_start);
                    match start {
                        Some(start) if existing > 0 && start == existing => resumed = true,
                        Some(0) => resumed = false,
                        _ => {
                            drop(response);
                            let _ = std::fs::remove_file(part_path);
                            last_error = Some(anyhow!(
                                "服务器返回非预期 Content-Range 起点，已清空临时文件"
                            ));
                            continue;
                        }
                    }
                }
                let stream_result: Result<()> = async {
                    let mut file = std::fs::OpenOptions::new()
                        .create(true)
                        .write(true)
                        .append(resumed)
                        .truncate(!resumed)
                        .open(part_path)?;
                    let mut wrote = 0u64;
                    while let Some(chunk) = response.chunk().await? {
                        wrote += chunk.len() as u64;
                        if existing + wrote > MAX_UPDATE_BYTES {
                            bail!(
                                "更新包超过 {} MiB 上限，拒绝下载",
                                MAX_UPDATE_BYTES / (1024 * 1024)
                            );
                        }
                        file.write_all(&chunk)?;
                    }
                    file.sync_all()?;
                    let final_size = std::fs::metadata(part_path)?.len();
                    if final_size == 0 || (wrote == 0 && !resumed) {
                        bail!("下载的更新包为空");
                    }
                    Ok(())
                }
                .await;
                match stream_result {
                    Ok(()) => return Ok(()),
                    Err(error) => last_error = Some(error),
                }
            }
            Ok(response) if response.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE => {
                let _ = std::fs::remove_file(part_path);
                last_error = Some(anyhow!("断点范围无效，已清空临时文件"));
            }
            Ok(response) => last_error = Some(anyhow!("下载更新包失败: {}", response.status())),
            Err(error) => last_error = Some(error.into()),
        }
        tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
    }
    Err(last_error.unwrap_or_else(|| anyhow!("下载更新包失败")))
}

fn verify_file_sha256(path: &std::path::Path, expected: &str) -> Result<()> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        bail!("更新包 SHA256 校验失败: expected {expected}, got {actual}");
    }
    Ok(())
}

/// 替换自身可执行文件，并保留上一份二进制为 `<exe>.bak`。
///
/// Linux 下运行中的二进制可通过 unlink+rename 替换。跨文件系统（EXDEV，
/// 如 data/ 为挂载卷而可执行文件在镜像层）时，先在同一目录创建一个
/// `create_new` 临时文件（拒绝跟随预置符号链接），写入、fsync 后再 rename。
fn replace_executable(tmp_path: &str, target: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let backup = target.with_extension("bak");
        match std::fs::copy(target, &backup) {
            Ok(_) => {
                let _ = std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o755));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => warn!(%error, "failed to back up the current executable"),
        }

        match std::fs::rename(tmp_path, target) {
            Ok(()) => Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                let target_dir = target
                    .parent()
                    .ok_or_else(|| anyhow!("可执行文件目录不可用"))?;
                let fallback = target_dir.join(format!(
                    ".pmp-update-{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0)
                ));
                let copy_result = (|| -> Result<()> {
                    let mut source = std::fs::File::open(tmp_path)?;
                    let mut destination = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&fallback)
                        .map_err(|e| {
                            anyhow!("创建临时更新文件失败（{}）: {e}", fallback.display())
                        })?;
                    std::io::copy(&mut source, &mut destination)?;
                    destination.flush()?;
                    destination.sync_all()?;
                    drop(destination);
                    std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o755))?;
                    std::fs::rename(&fallback, target)
                        .map_err(|e| anyhow!("替换可执行文件失败（{}）: {e}", target.display()))
                })();
                if copy_result.is_err() {
                    let _ = std::fs::remove_file(&fallback);
                }
                copy_result
            }
            Err(e) => Err(anyhow!("替换可执行文件失败（{}）: {e}", target.display())),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (tmp_path, target);
        Err(anyhow!("自动更新仅支持 Linux/Unix"))
    }
}

/// 立即执行更新流程（`update apply`/`update force` 与预约执行器共用）。
///
/// - 先查最新版本；无新版返回"已是最新"。
/// - `force=false` 是"立即"语义：检查在线玩家（id>0）与空闲时长
///   （min_idle_minutes），不满足只返回原因、不预约；满足则立即执行。
/// - `force=true` 跳过全部检查（预约执行器/`update force` 使用）。
/// - 下载匹配平台的资产 → 写到 `data/update/` → 替换当前可执行文件 →
///   置 `restart_requested`，由统一优雅停机管线 drain 后退出；不 spawn 新进程，
///   需操作者或自管 supervisor 重新启动。容器/systemd/只读部署在替换前返回原因。
pub async fn apply(state: &Arc<PlusServerState>, force: bool) -> Result<String> {
    // Single-flight: a scheduled runner, a CLI command and a plugin call can
    // all trigger an update; only one may download/replace at a time.
    let _flight =
        ApplyFlightGuard::acquire().ok_or_else(|| anyhow!("已有更新任务在进行中，请稍后再试"))?;
    if let Some(reason) = self_replace_blocked_reason() {
        return Ok(format!(
            "检测到当前部署方式（{reason}）不支持自替换；请通过镜像/包管理器更新"
        ));
    }
    let repo = state
        .live_config
        .read()
        .await
        .auto_update
        .github_repo
        .clone();
    let info = check(&repo).await?;
    if !info.update_available {
        return Ok(format!("已是最新版本（v{}）", info.current_version));
    }
    if !force {
        // 同一版本已应用过（本次进程内），等待重启生效即可，避免反复下载替换。
        // std MutexGuard 不能跨 await 存活（!Send），故用块作用域提前释放。
        {
            let last = LAST_APPLIED_TAG.lock().unwrap_or_else(|e| e.into_inner());
            if last.as_deref() == Some(info.release_tag.as_str()) {
                return Ok(format!("v{} 已应用，等待服务重启生效", info.latest_version));
            }
        }
        // 有在线玩家或最近下线未满 min_idle_minutes 时拒绝。
        let players_online = {
            let users = state.users.read().await;
            // 过滤玩家（测试 Bot 等）不计入在线，避免常驻账号阻塞自动更新。
            users
                .values()
                .filter(|u| u.id > 0 && !state.config.filtered_player_ids.contains(&u.id))
                .count()
        };
        if players_online > 0 {
            return Ok(format!("有玩家在线（{players_online} 人），暂不更新"));
        }
        let (idle_minutes, offline_elapsed) = {
            let lc = state.live_config.read().await;
            let idle_minutes = lc.auto_update.min_idle_minutes;
            let elapsed = state.last_all_offline_at.lock().await.elapsed();
            (idle_minutes, elapsed)
        };
        let idle = Duration::from_secs(idle_minutes * 60);
        if offline_elapsed < idle {
            let remain = (idle - offline_elapsed).as_secs();
            return Ok(format!(
                "最近下线未满 {idle_minutes} 分钟（还需约 {remain} 秒），暂不更新"
            ));
        }
    }

    // Defense in depth: never replace the binary with an older or equal
    // version even if the release API/mirror is compromised.
    if !info.update_available
        || !is_newer_tag(&info.release_tag, &format!("v{}", info.current_version))
    {
        bail!(
            "拒绝降级/重复更新：当前 v{}，目标 {}",
            info.current_version,
            info.release_tag
        );
    }

    let asset = pick_asset(&info.assets).ok_or_else(|| anyhow!("未找到匹配当前平台的发布资产"))?;
    let asset_name = sanitize_asset_name(&asset.name)
        .ok_or_else(|| anyhow!("发布资产名包含非法字符: {}", asset.name))?;

    std::fs::create_dir_all("data/update").map_err(|e| anyhow!("创建 data/update 失败: {e}"))?;
    let tmp_path = format!("data/update/{asset_name}");
    let part_path = format!("{tmp_path}.part");
    let expected_sha256 = expected_asset_sha256(&info.assets, asset_name).await?;
    download_asset_to_part(&asset.download_url, std::path::Path::new(&part_path)).await?;
    if let Err(error) = verify_file_sha256(std::path::Path::new(&part_path), &expected_sha256) {
        let _ = std::fs::remove_file(&part_path);
        return Err(error);
    }
    std::fs::rename(&part_path, &tmp_path)
        .map_err(|e| anyhow!("激活已校验更新文件失败（{tmp_path}）: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| anyhow!("设置更新文件权限失败: {e}"))?;
    }

    let current_exe =
        std::env::current_exe().map_err(|e| anyhow!("无法定位当前可执行文件: {e}"))?;
    replace_executable(&tmp_path, &current_exe)?;

    // 写入更新完成标记：重启后新进程据此输出"更新完成"提示（一次性）。
    // 写入失败不阻塞更新，仅丢失提示。
    let _ = std::fs::write(
        UPDATED_VERSION_MARKER,
        info.latest_version.trim_start_matches('v'),
    );

    *LAST_APPLIED_TAG.lock().unwrap_or_else(|e| e.into_inner()) = Some(info.release_tag.clone());

    // Hand off to the shared graceful-shutdown pipeline instead of spawning a
    // second process while the old one still owns the listener. The caller
    // returns, main drains sessions/persistence, then exits with RESTART_EXIT_CODE so
    // the operator (or a custom supervisor) can start the replaced binary.
    // systemd/container deployments never reach this point: they are refused
    // by `self_replace_blocked_reason` before any file is replaced.
    RESTART_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
    state
        .shutting_down
        .store(true, std::sync::atomic::Ordering::SeqCst);
    state.shutdown.notify_waiters();
    state.shutdown.notify_one();

    Ok(format!(
        "更新完成（v{} → {}），正在优雅停机以切换到新版本",
        info.current_version, info.latest_version
    ))
}

/// Settings the background checker reads from the live configuration.
///
/// The checker re-resolves these every cycle, so `config reload` changes to
/// `auto_update.enabled` / `check_interval_secs` take effect without a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CheckerSettings {
    pub enabled: bool,
    pub interval_secs: u64,
}

pub(crate) fn checker_settings(live: &LiveConfig) -> CheckerSettings {
    CheckerSettings {
        enabled: live.auto_update.enabled,
        // Never spin: clamp a too-small YAML value to one minute.
        interval_secs: live.auto_update.check_interval_secs.max(60),
    }
}

/// Flip the runtime auto-update switch.
///
/// Both the `LiveConfig` value (what the checker actually reads) and the
/// `AtomicBool` mirror (used by the CLI status view and narrow handles) are
/// updated together so they cannot drift.
pub async fn set_enabled(state: &PlusServerState, enabled: bool) {
    state
        .auto_update_enabled
        .store(enabled, std::sync::atomic::Ordering::Release);
    state.live_config.write().await.auto_update.enabled = enabled;
}

/// 后台检查器：启动时检查一次，之后按配置间隔定期检查。
///
/// `enabled`/`check_interval_secs` 每次循环重新读取 `live_config`，
/// 支持 `update auto on|off` 与 `config reload` 运行时切换。
///
/// 检测到新版本时只做预约（写入 `pending_update`，幂等），不立即更新；
/// 同一循环内调用 `try_execute_pending`，满足空闲条件时执行预约更新。
pub async fn run_checker(state: Arc<PlusServerState>) {
    let initial = {
        let lc = state.live_config.read().await;
        checker_settings(&*lc)
    };
    check_once(&state, initial.enabled).await;
    try_execute_pending(&state).await;
    loop {
        let interval_secs = {
            let lc = state.live_config.read().await;
            checker_settings(&*lc).interval_secs
        };
        tokio::time::sleep(Duration::from_secs(interval_secs)).await;
        // Re-read after sleeping: a reload that flips `enabled` mid-interval
        // must affect the very next check (UDS-04).
        let enabled = {
            let lc = state.live_config.read().await;
            checker_settings(&*lc).enabled
        };
        check_once(&state, enabled).await;
        try_execute_pending(&state).await;
    }
}

async fn check_once(state: &Arc<PlusServerState>, enabled: bool) {
    let repo = state
        .live_config
        .read()
        .await
        .auto_update
        .github_repo
        .clone();
    match check(&repo).await {
        Ok(info) if info.update_available => {
            if enabled {
                // 该版本已应用过（进程内，等待服务重启生效），不重复预约。
                let applied = {
                    let last = LAST_APPLIED_TAG.lock().unwrap_or_else(|e| e.into_inner());
                    last.as_deref() == Some(info.release_tag.as_str())
                };
                if applied {
                    info!(
                        target: "auto_update",
                        "版本 {} 已应用，等待服务重启生效",
                        info.latest_version
                    );
                    return;
                }
                // 自动更新统一走预约流程：写入 pending_update，不立即更新；
                // 空闲满后由 try_execute_pending 执行。幂等：仅当无预约或
                // 新版本高于已预约版本时才更新预约，否则跳过（不覆盖不重置）。
                let min_idle = state.live_config.read().await.auto_update.min_idle_minutes;
                let mut pending = state.pending_update.lock().await;
                let newer = pending
                    .as_deref()
                    .map(|cur| is_newer_tag(&info.latest_version, cur))
                    .unwrap_or(true);
                if newer {
                    info!(
                        target: "auto_update",
                        "检测到新版本 v{} → {}，已预约更新（下线满 {} 分钟后自动执行）",
                        info.current_version,
                        info.latest_version,
                        min_idle
                    );
                    *pending = Some(info.latest_version);
                } else {
                    info!(
                        target: "auto_update",
                        "检测到新版本 v{} → {}，已有预约（{}），不重复预约",
                        info.current_version,
                        info.latest_version,
                        pending.as_deref().unwrap_or("")
                    );
                }
            } else {
                info!(
                    target: "auto_update",
                    "发现新版本 v{} → {}，可执行 `update schedule` 预约或 `update apply` 立即更新",
                    info.current_version,
                    info.latest_version
                );
            }
        }
        Ok(_) => debug!(target: "auto_update", "已是最新版本"),
        Err(e) => warn!(target: "auto_update", "检查更新失败（静默降级）: {e}"),
    }
}

/// 后台执行器：每次检查周期处理预约更新。
///
/// `pending_update` 非空时：
/// - 无在线玩家（id>0）且离线满 `min_idle_minutes` → 以 force 模式调用
///   `apply`（预约到了就直接更新，跳过空闲再次判定），成功后清除预约。
/// - 不满足 → 记录日志，等下个周期再判。
/// - 执行前校验：最新版本已应用过（`LAST_APPLIED_TAG`）或已无更新
///   （预约期间手动更新过）→ 直接清除预约，避免重复下载同一版本。
async fn try_execute_pending(state: &Arc<PlusServerState>) {
    // 克隆后锁随即释放（临时 guard 在语句结束处 drop）。
    let target = state.pending_update.lock().await.clone();
    let Some(target) = target else {
        return;
    };

    // 空闲判定：无在线玩家（id>0）且离线满 min_idle_minutes。
    let players_online = {
        let users = state.users.read().await;
        users.values().filter(|u| u.id > 0).count()
    };
    if players_online > 0 {
        info!(
            target: "auto_update",
            "预约更新待执行：有玩家在线（{players_online} 人），等待空闲"
        );
        return;
    }
    let (idle_minutes, offline_elapsed) = {
        let lc = state.live_config.read().await;
        let idle_minutes = lc.auto_update.min_idle_minutes;
        let elapsed = state.last_all_offline_at.lock().await.elapsed();
        (idle_minutes, elapsed)
    };
    let idle = Duration::from_secs(idle_minutes * 60);
    if offline_elapsed < idle {
        let remain = (idle - offline_elapsed).as_secs();
        info!(
            target: "auto_update",
            "预约更新待执行：无玩家满 {idle_minutes} 分钟后将更新（还需约 {remain} 秒）"
        );
        return;
    }

    // 执行前校验：重新查最新版本，避免重复下载已应用过的版本。
    let repo = state
        .live_config
        .read()
        .await
        .auto_update
        .github_repo
        .clone();
    match check(&repo).await {
        Ok(info) if info.update_available => {
            // 最新版本已应用过（进程内）→ 清除预约，不重复下载。
            let applied = {
                let last = LAST_APPLIED_TAG.lock().unwrap_or_else(|e| e.into_inner());
                last.as_deref() == Some(info.release_tag.as_str())
            };
            if applied {
                info!(
                    target: "auto_update",
                    "最新版本 {} 已应用过，清除预约",
                    info.latest_version
                );
                *state.pending_update.lock().await = None;
                return;
            }
        }
        Ok(_) => {
            info!(target: "auto_update", "已是最新版本，清除预约");
            *state.pending_update.lock().await = None;
            return;
        }
        Err(e) => {
            warn!(target: "auto_update", "预约更新前检查失败（保留预约待重试）: {e}");
            return;
        }
    }

    info!(
        target: "auto_update",
        "预约更新条件满足（目标 v{target}），开始更新"
    );
    match apply(state, true).await {
        Ok(msg) => {
            info!(target: "auto_update", "{msg}");
            *state.pending_update.lock().await = None;
        }
        Err(e) => warn!(target: "auto_update", "预约更新执行失败（保留预约待重试）: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{checksum_for_asset, is_newer, parse_version};

    #[test]
    fn parse_handles_v_prefix_and_variable_segments() {
        assert_eq!(parse_version("v0.5.2091"), Some(vec![0, 5, 2091]));
        assert_eq!(parse_version("0.4.190"), Some(vec![0, 4, 190]));
        assert_eq!(parse_version("v0.5.2091.1"), Some(vec![0, 5, 2091, 1]));
        assert_eq!(parse_version("v1"), Some(vec![1]));
    }

    #[test]
    fn parse_rejects_malformed_tags() {
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("v"), None);
        assert_eq!(parse_version("release-0.5.1"), None);
        assert_eq!(parse_version("0.5.beta"), None);
        assert_eq!(parse_version("v0..1"), None);
    }

    #[test]
    fn newer_compares_numerically_not_lexicographically() {
        // 字典序 "2091" < "2092" 在此也成立，关键用例是 10 vs 9：
        assert!(is_newer(&[0, 5, 10], &[0, 5, 9]));
        // 段数不等时按 0 补齐：
        assert!(is_newer(&[0, 5, 1], &[0, 5]));
        assert!(!is_newer(&[0, 5], &[0, 5, 1]));
        assert!(!is_newer(&[0, 5, 1], &[0, 5, 1]));
        assert!(!is_newer(&[0, 4, 190], &[0, 5, 2091]));
    }

    #[test]
    fn checksum_manifest_requires_exact_asset_name_and_sha256() {
        let hash = "A".repeat(64);
        let manifest = format!("{hash}  pmp-linux-musl\ninvalid other\n");
        assert_eq!(
            checksum_for_asset(&manifest, "pmp-linux-musl"),
            Some(hash.to_ascii_lowercase())
        );
        assert_eq!(checksum_for_asset(&manifest, "pmp-linux"), None);
    }

    #[test]
    fn asset_names_must_be_plain_file_names() {
        for bad in ["", ".", "..", "../evil", "a/b", "a b", "x;y", "naïve"] {
            assert_eq!(super::sanitize_asset_name(bad), None, "{bad:?}");
        }
        for good in ["pmpd-linux-musl", "pmp.v1.2.3_linux", "SHA256SUMS"] {
            assert_eq!(super::sanitize_asset_name(good), Some(good));
        }
    }

    #[test]
    fn prerelease_is_older_than_the_final_release() {
        assert!(super::is_newer_tag("v1.0.0", "v1.0.0-rc.1"));
        assert!(!super::is_newer_tag("v1.0.0-rc.1", "v1.0.0"));
        assert!(!super::is_newer_tag("v1.0.0-rc.1", "v1.0.0-rc.1"));
        assert!(super::is_newer_tag("v1.0.1", "v1.0.0-rc.1"));
    }

    #[test]
    fn content_range_start_parses_only_well_formed_headers() {
        assert_eq!(super::content_range_start("bytes 0-99/100"), Some(0));
        assert_eq!(super::content_range_start("bytes 128-255/256"), Some(128));
        assert_eq!(super::content_range_start("items 0-1/2"), None);
        assert_eq!(super::content_range_start("bytes -/1"), None);
    }

    #[test]
    fn executable_replacement_keeps_a_backup() {
        let dir = std::env::temp_dir().join(format!("pmp-update-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("server");
        let staged = dir.join("staged");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&staged, b"new").unwrap();

        super::replace_executable(staged.to_str().unwrap(), &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(
            std::fs::read(dir.join("server.bak")).unwrap(),
            b"old",
            "the previous executable must stay available for rollback"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn asset_selection_never_picks_client_or_admin_binaries() {
        let assets = vec![
            super::ReleaseAsset {
                name: "pmp-admin-linux-musl".to_string(),
                download_url: "https://example.invalid/admin".to_string(),
            },
            super::ReleaseAsset {
                name: "pmp-linux-musl".to_string(),
                download_url: "https://example.invalid/client".to_string(),
            },
            super::ReleaseAsset {
                name: "pmpd-linux-musl".to_string(),
                download_url: "https://example.invalid/daemon".to_string(),
            },
        ];
        let picked = super::pick_asset(&assets).expect("daemon asset");
        assert_eq!(picked.name, "pmpd-linux-musl");
        let only_client = assets[..2].to_vec();
        assert!(super::pick_asset(&only_client).is_none());
    }

    #[test]
    fn downgrade_and_equal_versions_are_rejected() {
        assert!(super::is_newer_tag("v1.0.2", "v1.0.1"));
        assert!(!super::is_newer_tag("v1.0.1", "v1.0.1"));
        assert!(!super::is_newer_tag("v1.0.0", "v1.0.1"));
    }
}
