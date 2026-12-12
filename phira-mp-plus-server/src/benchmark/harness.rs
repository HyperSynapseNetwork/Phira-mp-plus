//! 沙箱内基准测试 harness。
//!
//! 所有负载都写入 [`BenchmarkSandbox`] 的独立 `PlusServerState`（不跑 phira
//! 线协议）：
//! - 会话 = 沙箱内虚拟 User（负数 id）；
//! - 游玩房间 = 沙箱 `create_empty_room → set_chart → add_user → start_room`
//!   推到 Playing，房间按生命周期轮换（close + recreate）重置内存并产生真实负载；
//! - 触控/判定经沙箱 `room_commands.add_touches/add_judges`（telemetry 通道）
//!   制造 CPU 负载。
//!
//! 生产 `state.users` / `state.rooms` / PostgreSQL / 插件 / EventBus / SSE
//! 均不参与压测。支持两种模式：Fixed（维持会话/游玩房间上限）+ Ramp（加压
//! 直到 CPU/RAM 触顶）。实时进度经 `CliStatus` 上报（TUI 状态矩形 + 进度
//! 条），x 键取消。

use super::mode::{BenchmarkMode, ModeParams};
use super::report::{BenchmarkReport, RampReached};
use super::sampler::{read_rss_bytes, CpuSampler};
use super::sandbox::{BenchmarkSandbox, SANDBOX_MAX_ROOMS, SANDBOX_MAX_SESSIONS};
use crate::cli_status::CliStatus;
use crate::l10n::Language;
use crate::plugin::TouchEventPoint;
use crate::server::config::PlusConfig;
use crate::server::PlusServerState;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 每 tick 时长。
const TICK: Duration = Duration::from_millis(100);
/// 命令速率统计窗口：峰值取任意该长度滑动窗口内的真实最大速率，而不是
/// "总命令/总时长"的累计平均（后者会出现 peak < avg）。
const RATE_WINDOW: Duration = Duration::from_secs(1);
/// 统计窗口的最小跨度：启动最初的几百毫秒内不采样，避免短窗口把速率
/// 放大成噪声。
const RATE_MIN_SPAN: Duration = Duration::from_millis(500);
/// Ramp 模式房间数硬上限（防失控）。
const RAMP_MAX_ROOMS: usize = SANDBOX_MAX_ROOMS;
/// 每房间成员数（从会话池抽取）。
const MEMBERS_PER_ROOM: usize = 2;
/// 房间生命周期（到点 close + recreate 重置内存）。
const ROOM_LIFETIME: Duration = Duration::from_secs(30);
/// 每房间每 tick 触控点批大小。
const TOUCHES_PER_ROOM_PER_TICK: u32 = 20;
/// 每房间选曲 ID（benchmark 统一用，无 Phira API 校验）。
const BENCH_CHART_ID: i32 = 114_514;
/// 负数会话 id 基址（避开真实玩家 id>0 与远程玩家的小负数范围）。
const SESSION_ID_BASE: i32 = -100_000_000;

/// 会话池中一个虚拟会话。
struct SessionEntry {
    user_id: i32,
    name: String,
}

/// 滑动窗口命令速率统计。
///
/// 每次 tick 记录 `(elapsed, 累计命令数)`，只保留覆盖最后一个
/// [`RATE_WINDOW`] 的样本；由此得到的是窗口内真实速率，峰值 = 所有窗口
/// 速率的最大值。旧实现用"总命令/总时长"末尾累计平均当峰值，ramp 末尾
/// 降压时会出现 peak < avg。
#[derive(Debug, Default)]
struct CommandRateMeter {
    /// `(elapsed_since_start, total_commands)`，按时间递增。
    samples: VecDeque<(Duration, u64)>,
    peak_per_sec: f64,
    latest_per_sec: f64,
}

impl CommandRateMeter {
    fn new() -> Self {
        let mut meter = Self::default();
        // 起点样本：保证第一个窗口从 0 命令/0 秒开始计量。
        meter.samples.push_back((Duration::ZERO, 0));
        meter
    }

    /// 记录一次采样，并更新最近窗口速率与峰值。
    fn record(&mut self, elapsed: Duration, total_commands: u64) {
        // 同一时刻的重复采样直接覆盖，避免 0 跨度窗口。
        if let Some(last) = self.samples.back_mut() {
            if last.0 == elapsed {
                last.1 = total_commands;
                self.refresh(elapsed);
                return;
            }
        }
        self.samples.push_back((elapsed, total_commands));
        let cutoff = elapsed.saturating_sub(RATE_WINDOW);
        // 至少保留一个早于 cutoff 的样本，窗口跨度才能覆盖 RATE_WINDOW。
        while self.samples.len() > 2 {
            let second = self.samples[1].0;
            if second <= cutoff {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        self.refresh(elapsed);
    }

    fn refresh(&mut self, elapsed: Duration) {
        let Some(&(front_time, front_commands)) = self.samples.front() else {
            return;
        };
        let span = elapsed.saturating_sub(front_time);
        if span < RATE_MIN_SPAN {
            return;
        }
        let current = self.samples.back().map(|sample| sample.1).unwrap_or(0);
        let rate = current.saturating_sub(front_commands) as f64 / span.as_secs_f64();
        self.latest_per_sec = rate;
        self.peak_per_sec = self.peak_per_sec.max(rate);
    }

    /// 结束采样：补录最终样本，并把整段平均也作为一个候选窗口。
    ///
    /// 滚动窗口会裁掉早于窗口起点的样本；如果启动瞬间有一小段命令，之后长
    /// 时间低负载，窗口峰值可能略低于整段平均。整段本身就是合法窗口，取
    /// `max(窗口峰值, 整段平均)` 才能保证 `peak >= avg`；长跑时 avg 远低于
    /// 窗口峰值，不影响结果。
    fn finish(&mut self, elapsed: Duration, total_commands: u64) {
        self.record(elapsed, total_commands);
        if !elapsed.is_zero() {
            let average = total_commands as f64 / elapsed.as_secs_f64();
            self.peak_per_sec = self.peak_per_sec.max(average);
        }
    }

    fn latest(&self) -> Option<f64> {
        (self.latest_per_sec > 0.0).then_some(self.latest_per_sec)
    }
}

/// 一个游玩房间。
struct RoomEntry {
    room_id: String,
    /// 房间成员（取第一个用于 telemetry）。
    member_ids: Vec<i32>,
    created_at: Instant,
}

/// 沙箱内基准测试 harness。
pub struct BenchmarkHarness {
    /// 压测专用隔离状态；生产 `PlusServerState` 只提供不可变配置快照。
    sandbox: BenchmarkSandbox,
    params: ModeParams,
    status: Arc<CliStatus>,

    sessions: Vec<SessionEntry>,
    rooms: Vec<RoomEntry>,
    next_room_idx: u32,
    next_user_idx: u32,
    /// 已释放的沙箱成员（房间轮换时回收，保持会话数稳定）。
    free_members: Vec<i32>,
    started: Instant,

    // 指标累加
    total_commands: u64,
    errors: u64,
    peak_sessions: u32,
    peak_rooms: u32,
    peak_cpu: f64,
    peak_ram: u64,
    session_sum: u64,
    room_sum: u64,
    cpu_sum: f64,
    ram_sum: u64,
    sample_count: u64,
    ramp_reached: Option<RampReached>,
    /// 滑动窗口命令速率（峰值/瞬时）。
    rate_meter: CommandRateMeter,
    aborted: bool,
    abort_reason: Option<String>,
    /// 最近一次 add_room 错误（暴露到 TUI 状态，便于诊断卡住原因）。
    last_error: Option<String>,

    sampler: CpuSampler,
}

impl BenchmarkHarness {
    /// 读取生产配置快照并创建独立沙箱；不会持有或修改生产 `PlusServerState`。
    pub fn new(
        server: Arc<PlusServerState>,
        params: ModeParams,
        status: Arc<CliStatus>,
    ) -> Result<Self, String> {
        Self::from_config(server.config.clone(), params, status)
    }

    /// 只使用给定配置创建独立沙箱，不启动服务器、不读取生产状态。
    ///
    /// 供 `phira-mp-plus-server benchmark ...` 一次性入口使用：配置只作为
    /// 不可变快照，用户/房间/持久化句柄全部属于独立沙箱。
    pub fn from_config(
        config: PlusConfig,
        params: ModeParams,
        status: Arc<CliStatus>,
    ) -> Result<Self, String> {
        let sandbox = BenchmarkSandbox::from_config(config)?;
        Ok(Self {
            sandbox,
            params,
            status,
            sessions: Vec::new(),
            rooms: Vec::new(),
            next_room_idx: 0,
            next_user_idx: 0,
            free_members: Vec::new(),
            started: Instant::now(),
            total_commands: 0,
            errors: 0,
            peak_sessions: 0,
            peak_rooms: 0,
            peak_cpu: 0.0,
            peak_ram: 0,
            session_sum: 0,
            room_sum: 0,
            cpu_sum: 0.0,
            ram_sum: 0,
            sample_count: 0,
            ramp_reached: None,
            rate_meter: CommandRateMeter::new(),
            aborted: false,
            abort_reason: None,
            last_error: None,
            sampler: CpuSampler::new(),
        })
    }

    // ── 会话 ─────────────────────────────────────────────────────

    /// 创建一个虚拟会话（负数 id 的 User 只注册进沙箱 users）。
    async fn add_session(&mut self) -> Result<i32, String> {
        if self.sessions.len() >= SANDBOX_MAX_SESSIONS {
            return Err(format!(
                "benchmark sandbox session quota reached ({SANDBOX_MAX_SESSIONS})"
            ));
        }
        let id = SESSION_ID_BASE - self.next_user_idx as i32;
        self.next_user_idx += 1;
        let name = format!("bench-{}", self.next_user_idx);
        let state = Arc::clone(self.sandbox.state());
        let user = crate::session_lifecycle::User::new(
            id,
            name.clone(),
            Language::default(),
            Arc::clone(&state),
            None,
        );
        state.users.write().await.insert(id, Arc::new(user));
        self.sessions.push(SessionEntry { user_id: id, name });
        Ok(id)
    }

    /// 取出一个可用成员：优先复用已关闭房间释放的会话，否则创建新会话。
    async fn acquire_member(&mut self) -> Result<i32, String> {
        if let Some(id) = self.free_members.pop() {
            return Ok(id);
        }
        self.add_session().await
    }

    /// 房间关闭/创建失败时回收成员，避免会话数随轮换无限增长。
    fn release_members(&mut self, member_ids: &[i32]) {
        self.free_members.extend_from_slice(member_ids);
    }

    // ── 房间 ─────────────────────────────────────────────────────

    /// 在沙箱内创建一个房间并推到 Playing 状态。
    ///
    /// start_room 失败时关闭房间并返回 Err，保证只有真正进入 Playing 的
    /// 房间才计入"游玩房间"计数。
    async fn add_room(&mut self) -> Result<(), String> {
        if self.rooms.len() >= SANDBOX_MAX_ROOMS {
            return Err(format!(
                "benchmark sandbox room quota reached ({SANDBOX_MAX_ROOMS})"
            ));
        }
        let state = Arc::clone(self.sandbox.state());
        let idx = self.next_room_idx;
        self.next_room_idx += 1;
        let room_id = format!("{}{}", crate::benchmark::BENCHMARK_ROOM_PREFIX, idx);

        let mut member_ids = Vec::with_capacity(MEMBERS_PER_ROOM);
        for _ in 0..MEMBERS_PER_ROOM {
            match self.acquire_member().await {
                Ok(uid) => member_ids.push(uid),
                Err(e) => {
                    self.release_members(&member_ids);
                    return Err(e);
                }
            }
        }
        if let Err(e) = state.create_empty_room(&room_id, None, false).await {
            self.release_members(&member_ids);
            return Err(e);
        }

        for uid in &member_ids {
            let uid = *uid;
            let name = self
                .sessions
                .iter()
                .find(|s| s.user_id == uid)
                .map(|s| s.name.clone())
                .unwrap_or_else(|| uid.to_string());
            let deadline = Instant::now() + Duration::from_secs(30);
            let connection = {
                let users = state.users.read().await;
                users.get(&uid).cloned()
            };
            let Some(connection) = connection else {
                self.errors += 1;
                if self.close_room(&room_id).await {
                    self.release_members(&member_ids);
                }
                return Err("benchmark user disappeared before AddUser".to_string());
            };
            if let Err(e) = state
                .room_commands
                .add_user(
                    &state,
                    &room_id,
                    uid,
                    &name,
                    Some(connection),
                    false,
                    deadline,
                    None,
                )
                .await
            {
                self.errors += 1;
                tracing::warn!(room = &room_id, user = uid, %e, "bench add_user failed");
            }
        }

        if let Err(e) = state
            .room_commands
            .set_chart(
                &state,
                &room_id,
                BENCH_CHART_ID,
                "bench",
                member_ids.first().copied().unwrap_or(SESSION_ID_BASE),
                None,
                None,
            )
            .await
        {
            self.errors += 1;
            tracing::warn!(room = &room_id, %e, "bench set_chart failed");
        }
        // 大谱面时长：避免 lifecycle 维护在压测中自动结束 Playing。
        let _ = state
            .room_commands
            .set_chart_duration(&state, &room_id, Some(9_000_000.0), None)
            .await;

        if let Err(e) = state.room_commands.start_room(&state, &room_id).await {
            self.errors += 1;
            tracing::warn!(room = &room_id, %e, "bench start_room failed");
            if self.close_room(&room_id).await {
                self.release_members(&member_ids);
            }
            return Err(format!("start_room failed: {e}"));
        }

        self.total_commands += 1;
        self.rooms.push(RoomEntry {
            room_id,
            member_ids,
            created_at: Instant::now(),
        });
        Ok(())
    }

    /// 关闭一个沙箱房间（teardown / 轮换）。返回是否确认关闭。
    async fn close_room(&self, room_id: &str) -> bool {
        let state = Arc::clone(self.sandbox.state());
        match state.room_commands.close_room(&state, room_id).await {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(room = room_id, %e, "bench close_room failed");
                false
            }
        }
    }

    // ── 负载泵送 ─────────────────────────────────────────────────

    /// 给每个游玩房间发一批触控（CPU 负载）。
    async fn pump_touches(&mut self) {
        let touches: Vec<TouchEventPoint> = (0..TOUCHES_PER_ROOM_PER_TICK)
            .map(|i| TouchEventPoint::new(i as f32 * 0.016, 0, 0.5, 0.5))
            .collect();
        // 先收集目标（避免借住 &self.rooms 时再可变借 self 计数）。
        let targets: Vec<(String, i32)> = self
            .rooms
            .iter()
            .filter_map(|room| {
                room.member_ids
                    .first()
                    .map(|member| (room.room_id.clone(), *member))
            })
            .collect();
        let state = Arc::clone(self.sandbox.state());
        let mut ok = 0u64;
        let mut err = 0u64;
        for (room_id, member) in targets {
            match state
                .room_commands
                .add_touches(&room_id, member, &touches)
                .await
            {
                Ok(_) => ok += 1,
                Err(e) => {
                    // telemetry 通道拥塞等——计错误但继续。
                    err += 1;
                    tracing::trace!(room = &room_id, %e, "bench add_touches failed");
                }
            }
        }
        self.total_commands += ok;
        self.errors += err;
    }

    /// 轮换超龄房间：close + recreate，重置内存并产生真实生命周期负载。
    async fn recycle_rooms(&mut self) {
        let now = Instant::now();
        let mut to_recycle = Vec::new();
        for (i, room) in self.rooms.iter().enumerate() {
            if now.duration_since(room.created_at) >= ROOM_LIFETIME {
                to_recycle.push(i);
            }
        }
        // 逆序回收避免索引漂移。
        for i in to_recycle.into_iter().rev() {
            let room = self.rooms.remove(i);
            if self.close_room(&room.room_id).await {
                self.release_members(&room.member_ids);
            }
            if let Err(e) = self.add_room().await {
                self.errors += 1;
                self.last_error = Some(e.clone());
                tracing::warn!(%e, "bench recycle add_room failed");
            }
        }
    }

    // ── 负载管理 ─────────────────────────────────────────────────

    async fn manage_fixed(&mut self) {
        while self.rooms.len() < self.params.max_playing_rooms as usize {
            if let Err(e) = self.add_room().await {
                self.errors += 1;
                self.last_error = Some(e.clone());
                tracing::warn!(%e, "bench add_room failed");
                break;
            }
        }
    }

    async fn manage_ramp(&mut self, cpu: f64, ram: u64) {
        let at_cap = (self.params.max_cpu_pct > 0.0 && cpu >= self.params.max_cpu_pct)
            || (self.params.max_ram_bytes > 0 && ram >= self.params.max_ram_bytes);
        if at_cap {
            if self.ramp_reached.is_none() {
                self.ramp_reached = Some(RampReached {
                    cpu_pct: cpu,
                    ram_bytes: ram,
                    sessions: self.sessions.len() as u32,
                    playing_rooms: self.rooms.len() as u32,
                    commands_per_sec: self.current_rate(),
                });
            }
            return; // 触顶：维持当前负载
        }
        // 未触顶：几何加速加压（房间越多，每 tick 加得越多），成员自动创建会话。
        let step = (self.rooms.len() / 8 + 1).min(RAMP_MAX_ROOMS);
        for _ in 0..step {
            if self.rooms.len() >= RAMP_MAX_ROOMS {
                break;
            }
            if let Err(e) = self.add_room().await {
                self.errors += 1;
                self.last_error = Some(e.clone());
                tracing::warn!(%e, "bench ramp add_room failed");
                break;
            }
        }
    }

    /// 当前命令速率：优先最近一个滑动窗口，窗口尚未成形时退回累计平均。
    fn current_rate(&self) -> f64 {
        self.rate_meter
            .latest()
            .unwrap_or_else(|| self.cumulative_rate())
    }

    /// 累计平均速率（总命令/总时长）；仅用于启动早期与最终 avg。
    fn cumulative_rate(&self) -> f64 {
        let elapsed = self.started.elapsed().as_secs_f64();
        if elapsed <= 0.0 {
            0.0
        } else {
            self.total_commands as f64 / elapsed
        }
    }

    // ── 采样 / 状态 ──────────────────────────────────────────────

    fn record_sample(&mut self, cpu: f64, ram: u64) {
        self.sample_count += 1;
        self.session_sum += self.sessions.len() as u64;
        self.room_sum += self.rooms.len() as u64;
        self.cpu_sum += cpu;
        self.ram_sum += ram;
        self.peak_sessions = self.peak_sessions.max(self.sessions.len() as u32);
        self.peak_rooms = self.peak_rooms.max(self.rooms.len() as u32);
        self.peak_cpu = self.peak_cpu.max(cpu);
        self.peak_ram = self.peak_ram.max(ram);
    }

    // ── 主循环 ───────────────────────────────────────────────────

    /// 运行 harness，返回报告。
    pub async fn run(&mut self) -> BenchmarkReport {
        let started = self.started;
        let deadline = self.params.duration.map(|d| started + d);

        loop {
            let cpu = self.sampler.sample_pct();
            let ram = read_rss_bytes();
            self.record_sample(cpu, ram);

            match self.params.mode {
                BenchmarkMode::Fixed => self.manage_fixed().await,
                BenchmarkMode::Ramp => self.manage_ramp(cpu, ram).await,
            }
            self.pump_touches().await;
            self.recycle_rooms().await;
            self.rate_meter
                .record(started.elapsed(), self.total_commands);

            let elapsed = started.elapsed();
            let progress = match self.params.duration {
                Some(d) if !d.is_zero() => Some((elapsed.as_secs(), d.as_secs())),
                _ => None,
            };
            let mut status_text = format!(
                "会话 {} 游玩房间 {} CPU {:.1}% RAM {}MB 速率 {:.0} cmd/s",
                self.sessions.len(),
                self.rooms.len(),
                cpu,
                ram / 1024 / 1024,
                self.current_rate(),
            );
            if let Some(err) = &self.last_error {
                status_text.push_str(&format!(" 错误: {err}"));
            }
            self.status.update(status_text, progress);

            let cancelled = self.status.is_cancelled();
            let timed_out = deadline.map(|d| Instant::now() >= d).unwrap_or(false);
            if cancelled || timed_out {
                self.aborted = cancelled;
                self.abort_reason = if cancelled {
                    Some("x 键取消".to_string())
                } else {
                    None
                };
                break;
            }
            tokio::time::sleep(TICK).await;
        }

        self.teardown().await;
        let environment = crate::benchmark::environment::EnvironmentSnapshot::capture().await;
        self.build_report(started, environment)
    }

    // ── 收尾 ─────────────────────────────────────────────────────

    /// 清理沙箱：关闭全部房间、移除虚拟用户并停止 mailbox。
    ///
    /// 只触碰沙箱映射；生产 `PlusServerState` 从未被引用。room-id 前缀与
    /// 用户 id 范围双重兜底，清理路径在结构上不可能删除生产条目。
    async fn teardown(&mut self) {
        let state = Arc::clone(self.sandbox.state());
        let rooms: Vec<String> = self.rooms.drain(..).map(|r| r.room_id).collect();
        for id in rooms {
            self.close_room(&id).await;
        }
        // 关闭过程中 mailbox 可能已消失；清理剩余 benchmark 房间。
        let leftover: Vec<String> = {
            let rooms = state.rooms.read().await;
            rooms
                .keys()
                .filter(|id| {
                    id.to_string()
                        .starts_with(crate::benchmark::BENCHMARK_ROOM_PREFIX)
                })
                .map(|id| id.to_string())
                .collect()
        };
        for id in leftover {
            self.close_room(&id).await;
        }
        {
            let mut rooms = state.rooms.write().await;
            rooms.retain(|id, _| {
                !id.to_string()
                    .starts_with(crate::benchmark::BENCHMARK_ROOM_PREFIX)
            });
            debug_assert!(
                rooms.is_empty(),
                "benchmark sandbox unexpectedly owns non-benchmark rooms"
            );
        }

        let users: Vec<i32> = self.sessions.drain(..).map(|s| s.user_id).collect();
        {
            let mut guard = state.users.write().await;
            for id in users {
                guard.remove(&id);
            }
            // 兜底：只移除本模块保留的负数 id 区间。
            guard.retain(|id, _| *id > SESSION_ID_BASE);
            debug_assert!(
                guard.is_empty(),
                "benchmark sandbox unexpectedly owns non-benchmark users"
            );
        }
        self.free_members.clear();
        state.room_commands.close_all_mailboxes();
    }

    fn build_report(
        &mut self,
        started: Instant,
        environment: crate::benchmark::environment::EnvironmentSnapshot,
    ) -> BenchmarkReport {
        // avg 与 peak 使用同一 f64 时长，避免整数截断导致 peak < avg。
        let elapsed = started.elapsed();
        let elapsed_secs = elapsed.as_secs_f64();
        self.rate_meter.finish(elapsed, self.total_commands);
        let mut report = BenchmarkReport::new(
            format!("Phira-mp+ benchmark ({})", self.params.mode.as_str()),
            environment,
            self.params.clone(),
        );
        report.summary.duration_secs = elapsed.as_secs().max(1);
        report.summary.total_commands = self.total_commands;
        report.summary.avg_commands_per_sec = if elapsed_secs > 0.0 {
            self.total_commands as f64 / elapsed_secs
        } else {
            0.0
        };
        report.summary.peak_commands_per_sec = self.rate_meter.peak_per_sec;
        report.peak_sessions = self.peak_sessions;
        report.avg_sessions = if self.sample_count == 0 {
            0.0
        } else {
            self.session_sum as f64 / self.sample_count as f64
        };
        report.peak_playing_rooms = self.peak_rooms;
        report.avg_playing_rooms = if self.sample_count == 0 {
            0.0
        } else {
            self.room_sum as f64 / self.sample_count as f64
        };
        report.cpu_avg_pct = if self.sample_count == 0 {
            0.0
        } else {
            self.cpu_sum / self.sample_count as f64
        };
        report.cpu_peak_pct = self.peak_cpu;
        report.ram_avg_bytes = if self.sample_count == 0 {
            0
        } else {
            self.ram_sum / self.sample_count
        };
        report.ram_peak_bytes = self.peak_ram;
        report.ramp = self.ramp_reached.clone();
        report.errors_total = self.errors;
        report.aborted = self.aborted;
        report.abort_reason = self.abort_reason.clone();
        // Make the evidence boundary explicit: this is an in-process sandbox,
        // not a real external load generator.
        report
            .notes
            .push("沙箱压测结果（进程内虚拟会话/房间），对外容量请以真实外压为准。".to_string());
        if matches!(self.params.mode, BenchmarkMode::Ramp)
            && self.params.max_ram_bytes > 0
            && !crate::benchmark::sampler::rss_sampling_supported()
        {
            report.notes.push(
                "当前平台不支持 /proc RSS 采样：Ramp 模式的 RAM 上限未参与判定。".to_string(),
            );
        }
        report.mark_finished();
        report
    }
}

#[cfg(test)]
impl BenchmarkHarness {
    /// 测试专用：驱动一个最小真实负载周期（创建房间 + 成员 + telemetry），
    /// 不执行环境采样和完整计时循环。
    async fn run_minimal_cycle(&mut self, rooms: usize) -> Result<(), String> {
        while self.rooms.len() < rooms {
            self.add_room().await?;
        }
        self.pump_touches().await;
        Ok(())
    }
}

#[cfg(test)]
mod isolation_tests {
    use super::*;
    use crate::benchmark::sandbox::BenchmarkSandbox;
    use crate::server::PlusConfig;
    use phira_mp_common::RoomId;

    const SENTINEL_USER_ID: i32 = 42_424_242;
    const SENTINEL_ROOM_ID: &str = "prod-sentinel-room";

    fn fixed_params(rooms: u32) -> ModeParams {
        ModeParams {
            mode: BenchmarkMode::Fixed,
            max_playing_rooms: rooms,
            max_cpu_pct: 0.0,
            max_ram_bytes: 0,
            duration: None,
        }
    }

    fn status() -> Arc<CliStatus> {
        Arc::new(CliStatus::new())
    }

    async fn registry_keys(state: &PlusServerState) -> (Vec<i32>, Vec<String>) {
        let mut users: Vec<i32> = state.users.read().await.keys().copied().collect();
        let mut rooms: Vec<String> = state
            .rooms
            .read()
            .await
            .keys()
            .map(ToString::to_string)
            .collect();
        users.sort_unstable();
        rooms.sort();
        (users, rooms)
    }

    /// 构造一个带哨兵用户/房间的“生产”状态。测试不会启动 PostgreSQL；
    /// 若 benchmark 误用生产 round store / persistence，本测试会失败而非写库。
    async fn production_with_sentinels() -> (BenchmarkSandbox, Arc<PlusServerState>) {
        let owner = BenchmarkSandbox::from_config(PlusConfig::default())
            .expect("build production-like state");
        let production = Arc::clone(owner.state());

        let user = Arc::new(crate::session_lifecycle::User::new(
            SENTINEL_USER_ID,
            "prod-sentinel".to_string(),
            Language::default(),
            Arc::clone(&production),
            None,
        ));
        production
            .users
            .write()
            .await
            .insert(SENTINEL_USER_ID, user);

        let room_id: RoomId = SENTINEL_ROOM_ID.to_string().try_into().unwrap();
        let room = Arc::new(crate::room::Room::new_empty(
            room_id.clone(),
            None,
            Arc::downgrade(&production),
            32,
            None,
            8,
            8,
        ));
        production.rooms.write().await.insert(room_id, room);

        (owner, production)
    }

    #[tokio::test]
    async fn benchmark_cycle_is_fully_isolated_from_production_state() {
        let (_owner, production) = production_with_sentinels().await;
        let before = registry_keys(&production).await;
        assert_eq!(
            before,
            (vec![SENTINEL_USER_ID], vec![SENTINEL_ROOM_ID.to_string()])
        );

        let mut harness =
            BenchmarkHarness::new(Arc::clone(&production), fixed_params(2), status()).unwrap();
        let sandbox = Arc::clone(harness.sandbox.state());
        assert!(
            !Arc::ptr_eq(&sandbox, &production),
            "benchmark must not reuse the production state"
        );
        assert!(
            sandbox.round_store.is_in_memory(),
            "benchmark rounds must not be persisted to PostgreSQL"
        );

        harness.run_minimal_cycle(2).await.unwrap();

        // 虚拟会话/房间只出现在沙箱。
        assert_eq!(sandbox.users.read().await.len(), 4);
        assert_eq!(sandbox.rooms.read().await.len(), 2);
        assert!(sandbox
            .users
            .read()
            .await
            .keys()
            .all(|id| *id <= SESSION_ID_BASE));
        assert!(sandbox.rooms.read().await.keys().all(|id| id
            .to_string()
            .starts_with(crate::benchmark::BENCHMARK_ROOM_PREFIX)));
        for user in sandbox.users.read().await.values() {
            assert!(Arc::ptr_eq(&user.server, &sandbox));
        }
        for room in sandbox.rooms.read().await.values() {
            let owner = room.server.upgrade().expect("sandbox room weak owner");
            assert!(Arc::ptr_eq(&owner, &sandbox));
        }
        assert!(sandbox.plugin_manager.list_plugins().await.is_empty());
        assert!(!Arc::ptr_eq(
            &sandbox.plugin_manager,
            &production.plugin_manager
        ));

        // 运行期间生产注册表逐 key 不变。
        assert_eq!(registry_keys(&production).await, before);
        assert_eq!(production.users.read().await.len(), 1);
        assert_eq!(production.rooms.read().await.len(), 1);

        harness.teardown().await;
        assert!(sandbox.users.read().await.is_empty());
        assert!(sandbox.rooms.read().await.is_empty());
        assert_eq!(registry_keys(&production).await, before);
    }

    #[tokio::test]
    async fn repeated_benchmark_runs_share_no_residue() {
        let (_owner, production) = production_with_sentinels().await;
        let before = registry_keys(&production).await;

        for _ in 0..2 {
            let mut harness =
                BenchmarkHarness::new(Arc::clone(&production), fixed_params(1), status()).unwrap();
            let sandbox = Arc::clone(harness.sandbox.state());
            harness.run_minimal_cycle(1).await.unwrap();
            assert_eq!(sandbox.rooms.read().await.len(), 1);
            assert_eq!(sandbox.users.read().await.len(), 2);
            assert_eq!(registry_keys(&production).await, before);

            harness.teardown().await;
            assert!(sandbox.rooms.read().await.is_empty());
            assert!(sandbox.users.read().await.is_empty());
            assert_eq!(registry_keys(&production).await, before);
        }
    }

    /// 取消/超时等价路径：不调用异步 `teardown`，直接 drop harness，RAII
    /// 仍必须清空沙箱映射并保持生产注册表不变。
    #[tokio::test]
    async fn dropping_harness_clears_sandbox_without_teardown() {
        let (_owner, production) = production_with_sentinels().await;
        let before = registry_keys(&production).await;

        let mut harness =
            BenchmarkHarness::new(Arc::clone(&production), fixed_params(1), status()).unwrap();
        let sandbox = Arc::clone(harness.sandbox.state());
        harness.run_minimal_cycle(1).await.unwrap();
        assert_eq!(sandbox.rooms.read().await.len(), 1);
        assert_eq!(sandbox.users.read().await.len(), 2);

        drop(harness);

        assert!(sandbox.rooms.read().await.is_empty());
        assert!(sandbox.users.read().await.is_empty());
        assert_eq!(registry_keys(&production).await, before);
    }

    #[tokio::test]
    async fn concurrent_benchmarks_use_separate_sandboxes() {
        let (_owner, production) = production_with_sentinels().await;
        let before = registry_keys(&production).await;

        let mut first =
            BenchmarkHarness::new(Arc::clone(&production), fixed_params(2), status()).unwrap();
        let mut second =
            BenchmarkHarness::new(Arc::clone(&production), fixed_params(2), status()).unwrap();
        let first_state = Arc::clone(first.sandbox.state());
        let second_state = Arc::clone(second.sandbox.state());
        assert!(!Arc::ptr_eq(&first_state, &second_state));

        let (a, b) = tokio::join!(first.run_minimal_cycle(2), second.run_minimal_cycle(2));
        a.unwrap();
        b.unwrap();

        for state in [&first_state, &second_state] {
            assert_eq!(state.rooms.read().await.len(), 2);
            assert_eq!(state.users.read().await.len(), 4);
        }
        assert_eq!(registry_keys(&production).await, before);

        first.teardown().await;
        second.teardown().await;
        assert!(first_state.rooms.read().await.is_empty());
        assert!(second_state.rooms.read().await.is_empty());
        assert_eq!(registry_keys(&production).await, before);
    }
}

#[cfg(test)]
mod rate_tests {
    use super::{CommandRateMeter, TICK};
    use std::time::Duration;

    /// 复现旧实现的自相矛盾：ramp 前段高速、末段降压，旧 `current_rate()`
    /// 返回整段累计平均（~167/s），会被当成"峰值"写进 README，出现
    /// peak < avg。滑动窗口峰值应保留前段的真实最大速率。
    #[test]
    fn peak_tracks_window_max_not_final_cumulative_average() {
        let mut meter = CommandRateMeter::new();
        let mut total = 0u64;
        let mut elapsed = Duration::ZERO;
        for _ in 0..100 {
            total += 100; // 1000 cmd/s
            elapsed += TICK;
            meter.record(elapsed, total);
        }
        for _ in 0..500 {
            total += 1; // 10 cmd/s
            elapsed += TICK;
            meter.record(elapsed, total);
        }
        meter.finish(elapsed, total);

        let avg = total as f64 / elapsed.as_secs_f64();
        assert!(avg < 200.0, "fixture average should be low, got {avg}");
        assert!(
            meter.peak_per_sec > 900.0,
            "window peak should retain the fast phase, got {}",
            meter.peak_per_sec
        );
        assert!(
            meter.peak_per_sec >= avg,
            "peak {} must not fall below average {avg}",
            meter.peak_per_sec
        );
    }

    #[test]
    fn constant_rate_reports_peak_equal_to_average() {
        let mut meter = CommandRateMeter::new();
        let mut total = 0u64;
        let mut elapsed = Duration::ZERO;
        for _ in 0..50 {
            total += 25; // 250 cmd/s
            elapsed += TICK;
            meter.record(elapsed, total);
        }
        meter.finish(elapsed, total);

        let avg = total as f64 / elapsed.as_secs_f64();
        assert!(
            (meter.peak_per_sec - avg).abs() < 1e-6,
            "peak {} != avg {avg}",
            meter.peak_per_sec
        );
        assert!(meter.peak_per_sec >= avg);
    }

    #[test]
    fn short_run_falls_back_to_average_instead_of_zero() {
        let mut meter = CommandRateMeter::new();
        meter.record(Duration::from_millis(200), 50);
        assert!(meter.latest().is_none(), "no window before RATE_MIN_SPAN");
        meter.finish(Duration::from_millis(200), 50);
        assert!(
            (meter.peak_per_sec - 250.0).abs() < 1e-6,
            "short run peak should be total/elapsed, got {}",
            meter.peak_per_sec
        );
    }

    /// 1s smoke 跑出的真实形状：启动瞬间有少量命令，随后低负载，末尾一批
    /// 命令。裁剪会丢掉 `(0,0)` 样本，窗口峰值（~80.9/s）略低于整段平均
    /// （~81.3/s）。`finish` 必须把整段平均纳入候选，保证 peak >= avg。
    #[test]
    fn startup_burst_does_not_leave_peak_below_average() {
        let mut meter = CommandRateMeter::new();
        meter.record(Duration::from_millis(19), 2);
        meter.record(Duration::from_millis(950), 2);
        meter.record(Duration::from_millis(1057), 86);
        let elapsed = Duration::from_micros(1_057_720);
        meter.finish(elapsed, 86);

        let average = 86.0 / elapsed.as_secs_f64();
        assert!(
            meter.peak_per_sec >= average,
            "peak {} must not be below average {average}",
            meter.peak_per_sec
        );
    }
}
