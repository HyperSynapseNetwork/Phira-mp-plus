//! Benchmark 模块 —— 进程内沙箱压测版。
//!
//! 压测全程只操作独立沙箱 `PlusServerState`（不跑 phira 线协议、不建子
//! 进程、不写生产 users/rooms、PostgreSQL、插件或事件流）。支持两种模式：
//! - Fixed：维持最大会话数 + 最大同时在线游玩房间数，持续到时长或取消；
//! - Ramp：自动加压直到 CPU / RAM 触顶后维持。
//!
//! - `mode`      — 模式与参数
//! - `sandbox`   — 独立内存状态与配额
//! - `harness`   — 沙箱内负载生成器
//! - `sampler`   — 进程内 CPU / RAM 采样
//! - `environment`— 运行环境快照（报告用）
//! - `report`    — 报告生成与格式化

/// Reserved room-id prefix for in-process benchmark rooms.
pub const BENCHMARK_ROOM_PREFIX: &str = "__pmp_bench_";

pub mod environment;
pub mod harness;
pub mod mode;
pub mod report;
pub mod sampler;
pub mod sandbox;

pub use harness::BenchmarkHarness;
pub use mode::{BenchmarkMode, ModeParams};
pub use report::{BenchmarkReport, RampReached};
