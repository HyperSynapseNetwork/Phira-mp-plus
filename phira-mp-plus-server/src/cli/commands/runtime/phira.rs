//! Phira HTTP retry/circuit-breaker diagnostics.

use super::super::super::*;

impl CliHandler {
    pub(in crate::cli) fn print_runtime_phira(&self) {
        let stats = self.state.phira_client.stats();
        self.out(format!("  {} Phira HTTP RetryClient", c::green("◆")));
        self.out(format!(
            "  {} requests:       {}",
            c::dim("│"),
            stats.requests
        ));
        self.out(format!(
            "  {} successes:      {}",
            c::dim("│"),
            stats.successes
        ));
        self.out(format!(
            "  {} retry_attempts: {}",
            c::dim("│"),
            stats.retry_attempts
        ));
        self.out(format!(
            "  {} retry_notices:  {}",
            c::dim("│"),
            stats.retry_notices
        ));
        self.out(format!(
            "  {} failures:       {}",
            c::dim("│"),
            stats.failures
        ));
        self.out(format!(
            "  {} errors:         status={} retryable={} non_retryable={} transport={} decode={} circuit_open={}",
            c::dim("│"),
            stats.status_errors,
            stats.retryable_status_failures,
            stats.non_retryable_status_failures,
            stats.transport_errors,
            stats.decode_errors,
            stats.circuit_open_rejections
        ));
        self.out(format!(
            "  {} last_error:     {}",
            c::dim("│"),
            stats.last_error.unwrap_or_else(|| "-".to_string())
        ));
        self.out(format!(
            "  {} policy: timeout={}ms retries={} backoff={}..{}ms",
            c::dim("│"),
            stats.policy.timeout_ms,
            stats.policy.max_retries,
            stats.policy.base_backoff_ms,
            stats.policy.max_backoff_ms
        ));
        self.out(format!(
            "  {} breaker: {} enabled={} opened={} rejected={} threshold={} open={}ms remaining={}ms",
            c::dim("│"), stats.circuit_breaker.state, stats.circuit_breaker.enabled,
            stats.circuit_breaker.opened, stats.circuit_breaker.rejected,
            stats.circuit_breaker.failure_threshold, stats.circuit_breaker.open_duration_ms,
            stats.circuit_breaker.remaining_open_ms
        ));
        self.out(format!(
            "  {} Phira HTTP 策略来自 server_config.yml 的 runtime.phira_http",
            c::dim("▸")
        ));
    }
}
