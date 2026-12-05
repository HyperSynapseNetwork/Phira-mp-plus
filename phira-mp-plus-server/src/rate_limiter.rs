//! Phira-mp+ 速率限制器
//!
//! 提供两种速率限制策略：
//! - SlidingWindowRateLimiter: 滑动窗口计数器（用于连接速率限制）
//! - TokenBucketRateLimiter: 令牌桶（用于命令速率限制）

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex as SyncMutex;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

// ── 滑动窗口速率限制器 ──

const SHARD_COUNT: usize = 16;
const MAX_KEYS_PER_SHARD: usize = 4096;

struct WindowShard {
    buckets: HashMap<String, Vec<Instant>>,
}

/// 滑动窗口速率限制器
///
/// 在给定的时间窗口内限制操作次数。例如 10 秒内最多 30 次连接。
///
/// 使用固定分片的同步锁：单次检查只持有一个分片的短锁，不跨 await；
/// 每分片键数有上限，`cleanup` 也不会在一次调用里遍历全表卡住 accept。
pub struct SlidingWindowRateLimiter {
    shards: Vec<SyncMutex<WindowShard>>,
    max_count: AtomicU32,
    window_secs: AtomicU32,
}

impl SlidingWindowRateLimiter {
    pub fn new(max_count: u32, window_secs: u32) -> Self {
        let shards = (0..SHARD_COUNT)
            .map(|_| {
                SyncMutex::new(WindowShard {
                    buckets: HashMap::new(),
                })
            })
            .collect();
        Self {
            shards,
            max_count: AtomicU32::new(max_count.max(1)),
            window_secs: AtomicU32::new(window_secs.max(1)),
        }
    }

    /// Hot-update the limits from a reloaded config without dropping buckets.
    pub fn update(&self, max_count: u32, window_secs: u32) {
        self.max_count.store(max_count.max(1), Ordering::Relaxed);
        self.window_secs
            .store(window_secs.max(1), Ordering::Relaxed);
    }

    fn shard_for(&self, key: &str) -> &SyncMutex<WindowShard> {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hasher);
        &self.shards[(hasher.finish() as usize) % SHARD_COUNT]
    }

    fn prune(buckets: &mut HashMap<String, Vec<Instant>>, now: Instant, window: Duration) {
        buckets.retain(|_, timestamps| {
            timestamps.retain(|t| now.duration_since(*t) < window);
            !timestamps.is_empty()
        });
    }

    /// 检查 key 是否被允许操作（同步、短锁）。
    /// 返回 true 表示允许，false 表示被限流。
    pub fn check(&self, key: &str) -> bool {
        let now = Instant::now();
        let window = Duration::from_secs(self.window_secs.load(Ordering::Relaxed) as u64);
        let max_count = self.max_count.load(Ordering::Relaxed) as usize;
        let mut shard = self
            .shard_for(key)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let is_new_key = !shard.buckets.contains_key(key);
        if is_new_key && shard.buckets.len() >= MAX_KEYS_PER_SHARD {
            Self::prune(&mut shard.buckets, now, window);
            if shard.buckets.len() >= MAX_KEYS_PER_SHARD {
                // Bounded memory: fail closed for unseen keys instead of growing.
                return false;
            }
        }

        let timestamps = shard.buckets.entry(key.to_string()).or_default();
        timestamps.retain(|t| now.duration_since(*t) < window);
        if timestamps.len() >= max_count {
            false
        } else {
            timestamps.push(now);
            true
        }
    }

    /// 清理过期条目，防止内存泄漏（同步、逐分片，最多持有一个分片的锁）。
    pub fn cleanup(&self) {
        let now = Instant::now();
        let window = Duration::from_secs(self.window_secs.load(Ordering::Relaxed) as u64);
        for shard in &self.shards {
            let mut shard = shard
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Self::prune(&mut shard.buckets, now, window);
        }
    }
}

// ── 令牌桶速率限制器 ──

/// 令牌桶速率限制器
///
/// 以给定的速率填充令牌，每次操作消耗一个令牌。
/// burst: 最大突发大小（桶容量）
/// rate: 每秒填充的令牌数
pub struct TokenBucketRateLimiter {
    tokens: Mutex<Inner>,
    burst: u32,
    rate: f64,
}

struct Inner {
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucketRateLimiter {
    pub fn new(burst: u32, rate: f64) -> Self {
        Self {
            tokens: Mutex::new(Inner {
                tokens: burst as f64,
                last_refill: Instant::now(),
            }),
            burst,
            rate,
        }
    }

    /// 尝试消耗一个令牌。
    /// 返回 true 表示允许操作，false 表示被限流。
    pub async fn try_consume(&self) -> bool {
        self.try_consume_amount(1.0).await
    }

    /// 批量消耗 `amount` 个令牌（Touches/Judges 一次携带多帧/多点）。
    pub async fn try_consume_amount(&self, amount: f64) -> bool {
        if amount <= 0.0 {
            return true;
        }
        let mut inner = self.tokens.lock().await;
        let now = Instant::now();
        let elapsed = now.duration_since(inner.last_refill).as_secs_f64();
        inner.tokens = (inner.tokens + elapsed * self.rate).min(self.burst as f64);
        inner.last_refill = now;

        if inner.tokens >= amount {
            inner.tokens -= amount;
            true
        } else {
            false
        }
    }
}

// ── 高频遥测限流器（Touches / Judges） ──

/// Touches/Judges 的帧率与点数窗口。官方客户端以 60fps 发送，单包可能携带
/// 多帧；这里同时限制帧数与点数，防止恶意客户端用超长数组放大 CPU/内存。
pub struct TelemetryRateLimiter {
    frames: TokenBucketRateLimiter,
    points: TokenBucketRateLimiter,
}

impl Default for TelemetryRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryRateLimiter {
    pub fn new() -> Self {
        Self {
            // 240 帧突发，120 帧/s；4096 点突发，2000 点/s。
            frames: TokenBucketRateLimiter::new(240, 120.0),
            points: TokenBucketRateLimiter::new(4096, 2000.0),
        }
    }

    /// 拒绝单包超限，再按帧/点数在同一临界区一次性扣减；任一预算不足时
    /// 两个桶都不变，避免失败路径白吃另一类预算。
    pub async fn allow(&self, frames: usize, points: usize) -> bool {
        if frames > 240 || points > 4096 {
            return false;
        }
        let mut frame_inner = self.frames.tokens.lock().await;
        let mut point_inner = self.points.tokens.lock().await;
        Self::refill(&mut frame_inner, self.frames.rate, self.frames.burst);
        Self::refill(&mut point_inner, self.points.rate, self.points.burst);
        let frames_needed = frames as f64;
        let points_needed = points as f64;
        if frame_inner.tokens >= frames_needed && point_inner.tokens >= points_needed {
            frame_inner.tokens -= frames_needed;
            point_inner.tokens -= points_needed;
            true
        } else {
            false
        }
    }

    fn refill(inner: &mut Inner, rate: f64, burst: u32) {
        let now = Instant::now();
        let elapsed = now.duration_since(inner.last_refill).as_secs_f64();
        inner.tokens = (inner.tokens + elapsed * rate).min(burst as f64);
        inner.last_refill = now;
    }
}

// ── 复合命令速率限制器（按类别） ──

/// 命令类别
pub enum CommandCategory {
    Chat,
    RoomOp,
    Api,
}

/// 多类别令牌桶限制器
pub struct CommandRateLimiter {
    chat: TokenBucketRateLimiter,
    room_op: TokenBucketRateLimiter,
    api: TokenBucketRateLimiter,
}

impl Default for CommandRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandRateLimiter {
    pub fn new() -> Self {
        Self {
            // 聊天消息: 10 突发, 3/s
            chat: TokenBucketRateLimiter::new(10, 3.0),
            // 房间操作: 20 突发, 6/s
            room_op: TokenBucketRateLimiter::new(20, 6.0),
            // API 调用: 12 突发, 3/s
            api: TokenBucketRateLimiter::new(12, 3.0),
        }
    }

    pub async fn check(&self, category: CommandCategory) -> bool {
        match category {
            CommandCategory::Chat => self.chat.try_consume().await,
            CommandCategory::RoomOp => self.room_op.try_consume().await,
            CommandCategory::Api => self.api.try_consume().await,
        }
    }
}

// ── 连接速率限制器 ──

/// 每个 IP 的连接速率限制器
pub type ConnectionRateLimiter = SlidingWindowRateLimiter;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn test_sliding_window() {
        let limiter = SlidingWindowRateLimiter::new(3, 10);
        assert!(limiter.check("test"));
        assert!(limiter.check("test"));
        assert!(limiter.check("test"));
        assert!(!limiter.check("test")); // 第4次应被限流
    }

    #[tokio::test]
    async fn test_token_bucket() {
        let limiter = TokenBucketRateLimiter::new(5, 10.0);
        for _ in 0..5 {
            assert!(limiter.try_consume().await);
        }
        assert!(!limiter.try_consume().await); // 桶空
    }

    #[tokio::test]
    async fn test_token_bucket_refill() {
        let limiter = TokenBucketRateLimiter::new(1, 100.0); // 100/s
        assert!(limiter.try_consume().await);
        assert!(!limiter.try_consume().await);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(limiter.try_consume().await); // 应已补充
    }

    #[tokio::test]
    async fn telemetry_limiter_caps_frames_and_points() {
        let limiter = TelemetryRateLimiter::new();
        assert!(limiter.allow(1, 10).await);
        // Single-packet caps reject before consuming tokens.
        assert!(!limiter.allow(241, 0).await);
        assert!(!limiter.allow(0, 4097).await);
    }

    #[tokio::test]
    async fn telemetry_limiter_does_not_partially_consume() {
        let limiter = TelemetryRateLimiter::new();
        assert!(limiter.allow(1, 4096).await);
        assert!(!limiter.allow(1, 4096).await); // points budget exhausted
                                                // The failed attempt must not have consumed the frame budget.
        assert!(limiter.allow(1, 0).await);
    }
}
