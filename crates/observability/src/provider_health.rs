//! Provider health tracking: consecutive-failure and latency-budget
//! enforcement for vision provider boundaries. Report-only — the tracker
//! classifies each provider mode `healthy` / `degraded` / `unhealthy` for
//! `/v1/runtime` and `bobby doctor`; it never changes escalation behavior.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub use types::{ProviderHealthSnapshot, ProviderHealthStatus};

use crate::ProviderMode;

const NO_LATENCY: u64 = u64::MAX;
const RECENT_WINDOW_SIZE: u32 = 16;
const RECENT_FAILURE_MIN_SAMPLES: u32 = 8;
const RECENT_WINDOW_MASK: u64 = (1 << RECENT_WINDOW_SIZE) - 1;

/// Outcome class of one provider round-trip. A below-floor or unverified
/// proposal is still a `Success` here: the provider answered; the verdict is
/// tracked by the verification metrics, not provider health.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderCallOutcome {
    Success,
    Failure,
}

/// Process-local health for each vision provider mode. Clone-cheap; every
/// clone shares the same counters, mirroring [`crate::OperationalMetrics`].
#[derive(Clone)]
pub struct ProviderHealthTracker {
    inner: Arc<ProviderHealthInner>,
}

struct ProviderHealthInner {
    latency_budget_ms: Option<u64>,
    failure_threshold: u64,
    successes: [AtomicU64; 3],
    failures: [AtomicU64; 3],
    consecutive_failures: [AtomicU64; 3],
    budget_violations: [AtomicU64; 3],
    consecutive_budget_violations: [AtomicU64; 3],
    last_latency_ms: [AtomicU64; 3],
    recent_outcomes: [AtomicU64; 3],
}

impl Default for ProviderHealthTracker {
    fn default() -> Self {
        Self::new(None, 3)
    }
}

impl ProviderHealthTracker {
    /// `failure_threshold` consecutive failures report `unhealthy`; the same
    /// count of consecutive latency-budget violations reports `degraded`.
    /// A threshold of 0 is clamped to 1 so health cannot trip on zero events.
    pub fn new(latency_budget_ms: Option<u64>, failure_threshold: u32) -> Self {
        Self {
            inner: Arc::new(ProviderHealthInner {
                latency_budget_ms,
                failure_threshold: u64::from(failure_threshold.max(1)),
                successes: atomic_array(),
                failures: atomic_array(),
                consecutive_failures: atomic_array(),
                budget_violations: atomic_array(),
                consecutive_budget_violations: atomic_array(),
                last_latency_ms: std::array::from_fn(|_| AtomicU64::new(NO_LATENCY)),
                recent_outcomes: atomic_array(),
            }),
        }
    }

    pub fn record(&self, mode: ProviderMode, outcome: ProviderCallOutcome, latency_ms: u64) {
        let index = mode as usize;
        self.inner.last_latency_ms[index].store(latency_ms, Ordering::Release);
        match outcome {
            ProviderCallOutcome::Success => {
                increment(&self.inner.successes[index]);
                self.inner.consecutive_failures[index].store(0, Ordering::Release);
                record_recent_outcome(&self.inner.recent_outcomes[index], false);
            }
            ProviderCallOutcome::Failure => {
                increment(&self.inner.failures[index]);
                increment(&self.inner.consecutive_failures[index]);
                record_recent_outcome(&self.inner.recent_outcomes[index], true);
            }
        }
        let over_budget = self
            .inner
            .latency_budget_ms
            .is_some_and(|budget| latency_ms > budget);
        if over_budget {
            increment(&self.inner.budget_violations[index]);
            increment(&self.inner.consecutive_budget_violations[index]);
        } else {
            self.inner.consecutive_budget_violations[index].store(0, Ordering::Release);
        }
    }

    /// One snapshot per provider mode with recorded activity, ordered by
    /// mode. Modes that never served a call are omitted.
    pub fn snapshot(&self) -> Vec<ProviderHealthSnapshot> {
        [
            ProviderMode::Http,
            ProviderMode::Acp,
            ProviderMode::DirectLocal,
        ]
        .into_iter()
        .filter_map(|mode| self.snapshot_mode(mode))
        .collect()
    }

    fn snapshot_mode(&self, mode: ProviderMode) -> Option<ProviderHealthSnapshot> {
        let index = mode as usize;
        let successes = self.inner.successes[index].load(Ordering::Acquire);
        let failures = self.inner.failures[index].load(Ordering::Acquire);
        if successes.saturating_add(failures) == 0 {
            return None;
        }
        let consecutive_failures = self.inner.consecutive_failures[index].load(Ordering::Acquire);
        let budget_violations = self.inner.budget_violations[index].load(Ordering::Acquire);
        let consecutive_budget_violations =
            self.inner.consecutive_budget_violations[index].load(Ordering::Acquire);
        let last_latency_ms = match self.inner.last_latency_ms[index].load(Ordering::Acquire) {
            NO_LATENCY => None,
            value => Some(value),
        };
        let (recent_samples, recent_failures) =
            read_recent_outcomes(&self.inner.recent_outcomes[index]);
        let high_failure_rate = recent_samples >= RECENT_FAILURE_MIN_SAMPLES
            && recent_failures.saturating_mul(2) >= recent_samples;
        let status = if consecutive_failures >= self.inner.failure_threshold {
            ProviderHealthStatus::Unhealthy
        } else if consecutive_budget_violations >= self.inner.failure_threshold || high_failure_rate
        {
            ProviderHealthStatus::Degraded
        } else {
            ProviderHealthStatus::Healthy
        };
        Some(ProviderHealthSnapshot {
            provider_mode: provider_mode_name(mode).to_string(),
            status,
            successes,
            failures,
            consecutive_failures,
            budget_violations,
            last_latency_ms,
            latency_budget_ms: self.inner.latency_budget_ms,
            failure_threshold: self.inner.failure_threshold,
        })
    }
}

pub fn provider_mode_name(mode: ProviderMode) -> &'static str {
    match mode {
        ProviderMode::Http => "http",
        ProviderMode::Acp => "acp",
        ProviderMode::DirectLocal => "directLocal",
    }
}

fn atomic_array<const N: usize>() -> [AtomicU64; N] {
    std::array::from_fn(|_| AtomicU64::new(0))
}

fn increment(counter: &AtomicU64) {
    let mut value = counter.load(Ordering::Acquire);
    loop {
        match counter.compare_exchange_weak(
            value,
            value.saturating_add(1),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return,
            Err(current) => value = current,
        }
    }
}

fn record_recent_outcome(slot: &AtomicU64, failed: bool) {
    let mut packed = slot.load(Ordering::Acquire);
    loop {
        let count = ((packed >> 32) as u32)
            .saturating_add(1)
            .min(RECENT_WINDOW_SIZE);
        let mask = ((packed << 1) | u64::from(failed)) & RECENT_WINDOW_MASK;
        let next = (u64::from(count) << 32) | mask;
        match slot.compare_exchange_weak(packed, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(current) => packed = current,
        }
    }
}

fn read_recent_outcomes(slot: &AtomicU64) -> (u32, u32) {
    let packed = slot.load(Ordering::Acquire);
    let count = ((packed >> 32) as u32).min(RECENT_WINDOW_SIZE);
    let valid_mask = if count == 0 {
        0
    } else {
        (1u64 << count) - 1
    };
    let failures = (packed & valid_mask).count_ones();
    (count, failures)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn increments_are_atomic_and_saturating_under_contention() {
        for (initial, expected) in [(0, 4_000), (u64::MAX - 2_000, u64::MAX)] {
            let counter = AtomicU64::new(initial);
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        for _ in 0..1_000 {
                            increment(&counter);
                        }
                    });
                }
            });
            assert_eq!(counter.load(Ordering::Acquire), expected);
        }
    }

    #[test]
    fn inactive_modes_are_omitted_from_the_snapshot() {
        let tracker = ProviderHealthTracker::new(Some(1_000), 3);
        assert!(tracker.snapshot().is_empty());
        tracker.record(ProviderMode::Http, ProviderCallOutcome::Success, 100);
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].provider_mode, "http");
        assert_eq!(snapshot[0].status, ProviderHealthStatus::Healthy);
        assert_eq!(snapshot[0].successes, 1);
        assert_eq!(snapshot[0].last_latency_ms, Some(100));
        assert_eq!(snapshot[0].latency_budget_ms, Some(1_000));
        assert_eq!(snapshot[0].failure_threshold, 3);
    }

    #[test]
    fn consecutive_failures_trip_unhealthy_and_success_recovers() {
        let tracker = ProviderHealthTracker::new(None, 2);
        tracker.record(ProviderMode::Acp, ProviderCallOutcome::Failure, 10);
        assert_eq!(tracker.snapshot()[0].status, ProviderHealthStatus::Healthy);
        tracker.record(ProviderMode::Acp, ProviderCallOutcome::Failure, 10);
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot[0].status, ProviderHealthStatus::Unhealthy);
        assert_eq!(snapshot[0].consecutive_failures, 2);
        tracker.record(ProviderMode::Acp, ProviderCallOutcome::Success, 10);
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot[0].status, ProviderHealthStatus::Healthy);
        assert_eq!(snapshot[0].consecutive_failures, 0);
        assert_eq!(snapshot[0].failures, 2);
        assert_eq!(snapshot[0].successes, 1);
    }

    #[test]
    fn consecutive_budget_violations_trip_degraded() {
        let tracker = ProviderHealthTracker::new(Some(500), 2);
        tracker.record(ProviderMode::DirectLocal, ProviderCallOutcome::Success, 600);
        assert_eq!(tracker.snapshot()[0].status, ProviderHealthStatus::Healthy);
        tracker.record(ProviderMode::DirectLocal, ProviderCallOutcome::Success, 700);
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot[0].status, ProviderHealthStatus::Degraded);
        assert_eq!(snapshot[0].budget_violations, 2);
        tracker.record(ProviderMode::DirectLocal, ProviderCallOutcome::Success, 100);
        assert_eq!(tracker.snapshot()[0].status, ProviderHealthStatus::Healthy);
    }

    #[test]
    fn failures_outrank_budget_violations() {
        let tracker = ProviderHealthTracker::new(Some(500), 2);
        tracker.record(ProviderMode::Http, ProviderCallOutcome::Success, 900);
        tracker.record(ProviderMode::Http, ProviderCallOutcome::Failure, 900);
        tracker.record(ProviderMode::Http, ProviderCallOutcome::Failure, 900);
        assert_eq!(
            tracker.snapshot()[0].status,
            ProviderHealthStatus::Unhealthy
        );
    }

    #[test]
    fn zero_threshold_is_clamped() {
        let tracker = ProviderHealthTracker::new(None, 0);
        tracker.record(ProviderMode::Http, ProviderCallOutcome::Failure, 1);
        assert_eq!(
            tracker.snapshot()[0].status,
            ProviderHealthStatus::Unhealthy
        );
    }

    #[test]
    fn provider_mode_wire_names_are_stable() {
        assert_eq!(provider_mode_name(ProviderMode::Http), "http");
        assert_eq!(provider_mode_name(ProviderMode::Acp), "acp");
        assert_eq!(provider_mode_name(ProviderMode::DirectLocal), "directLocal");
    }

    #[test]
    fn high_recent_failure_rate_reports_degraded_until_window_recovers() {
        let tracker = ProviderHealthTracker::new(None, 3);
        for _ in 0..3 {
            tracker.record(ProviderMode::Http, ProviderCallOutcome::Failure, 50);
            tracker.record(ProviderMode::Http, ProviderCallOutcome::Failure, 50);
            tracker.record(ProviderMode::Http, ProviderCallOutcome::Success, 50);
        }
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot[0].consecutive_failures, 0);
        assert_eq!(snapshot[0].status, ProviderHealthStatus::Degraded);

        for _ in 0..10 {
            tracker.record(ProviderMode::Http, ProviderCallOutcome::Success, 50);
        }
        assert_eq!(tracker.snapshot()[0].status, ProviderHealthStatus::Healthy);
    }
}
