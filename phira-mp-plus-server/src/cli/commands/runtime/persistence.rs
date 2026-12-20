//! PersistenceWorker diagnostics.

use super::super::super::*;

impl CliHandler {
    pub(in crate::cli) async fn print_runtime_persistence(&self) {
        let stats = self.state.persistence_worker.stats().await;
        self.out(format!(
            "  {} Persistence Writer (PostgreSQL authority)",
            c::green("◆")
        ));
        self.out(format!("  {} capacity:  {}", c::dim("│"), stats.capacity));
        self.out(format!("  {} queued:    {}", c::dim("│"), stats.queued));
        self.out(format!("  {} processed: {}", c::dim("│"), stats.processed));
        self.out(format!("  {} pending:   {}", c::dim("│"), stats.pending));
        self.out(format!(
            "  {} health:    {} (pending={}%)",
            c::dim("│"),
            stats.queue_health,
            stats.pending_ratio_percent
        ));
        self.out(format!(
            "  {} advice:    {}",
            c::dim("│"),
            stats.backpressure_advice
        ));
        self.out(format!("  {} dropped:   {}", c::dim("│"), stats.dropped));
        self.out(format!(
            "  {} authoritative_failures: {}",
            c::dim("│"),
            stats.authoritative_persist_failures
        ));
        self.out(format!(
            "  {} last_err:  {}",
            c::dim("│"),
            stats.last_error.clone().unwrap_or_else(|| "-".to_string())
        ));
        if !stats.db_dispatch.is_empty() {
            self.out(format!("  {} db ack latency by pipeline", c::cyan("▸")));
            for (pipeline, latency) in &stats.db_dispatch {
                let failures = stats
                    .db_dispatch_failures
                    .get(pipeline)
                    .copied()
                    .unwrap_or(0);
                self.out(format!(
                    "    {:<22} samples={} avg={}ms max={}ms last={}ms failures={}",
                    pipeline,
                    latency.samples,
                    latency.avg_ms,
                    latency.max_ms,
                    latency.last_ms,
                    failures
                ));
            }
        }
        if !stats.by_kind.is_empty() {
            self.out(format!("  {} by kind", c::cyan("▸")));
            for (kind, count) in stats.by_kind.iter().rev().take(16) {
                self.out(format!("    {:<28} {}", kind, count));
            }
        }
        if !stats.recent.is_empty() {
            self.out(format!("  {} recent", c::cyan("▸")));
            for event in stats.recent.iter().rev().take(12) {
                self.out(format!(
                    "    #{:<4} {:<9} {:<24} {}",
                    event.seq, event.action, event.kind, event.summary
                ));
            }
        }
        self.out(format!(
            "  {} 权威事件在 PostgreSQL 事务提交成功后才向调用方确认；失败返回错误并使就绪探针降级",
            c::dim("▸")
        ));
        self.out(format!(
            "  {} 非权威审计/统计事件 best-effort 写入；队列满或写入失败时丢弃并计入 dropped",
            c::dim("▸")
        ));
        self.out(format!(
            "  {} Touch/Judge 用户数据统一通过 HighFrequencyWriter 批量写入 PostgreSQL",
            c::dim("▸")
        ));
        self.out(format!(
            "  {} Touch/Judge 持久化不依赖 active monitor；active monitor 只控制实时 monitor 广播",
            c::dim("▸")
        ));
        self.out(format!("  {} BenchmarkReport 通过 PersistenceWorker 幂等写入 mp_runtime_benchmark_reports，供 CLI 内部查询读取", c::dim("▸")));
        self.out(format!(
            "  {} HighFrequencyWriter 的 Flush/Shutdown 返回真实数据库结果",
            c::dim("▸")
        ));
    }
}
