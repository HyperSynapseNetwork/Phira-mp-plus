//! Shared plausibility bounds for chart-duration probes.
//!
//! Both the network probe (`phira_client`) and the room actor command path
//! (`SetChartDuration` with an expected chart id) use the same bounds so a
//! tiny/corrupt OGG/Opus scan cannot bypass the actor gate and a plausible
//! fallback cannot be rejected by a different threshold.

/// Durations below this are treated as corrupt/truncated probe results.
pub const MIN_PLAUSIBLE_CHART_DURATION_SECS: f64 = 5.0;
/// Durations above this are treated as corrupt/absurd probe results (one hour).
pub const MAX_PLAUSIBLE_CHART_DURATION_SECS: f64 = 3600.0;

/// Whether a probed chart duration is safe to use.
pub fn chart_duration_is_plausible(seconds: f64) -> bool {
    seconds.is_finite()
        && (MIN_PLAUSIBLE_CHART_DURATION_SECS..=MAX_PLAUSIBLE_CHART_DURATION_SECS)
            .contains(&seconds)
}
