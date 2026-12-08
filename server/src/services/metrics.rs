//! Process-local claim metrics. The service has no metrics exporter and does
//! not expose a public metrics endpoint; snapshots are written to the
//! structured service log when they change, so an existing log pipeline can
//! collect them. All values reset when the process restarts.
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::Duration;
use tracing::info;

/// Minimum interval between changed metric snapshots in the service log.
pub const METRICS_LOG_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
pub struct Metrics {
    pending_age_seconds: AtomicU64,
    pending_max_age_seconds: AtomicU64,
    pending_observations: AtomicU64,
    overdue_pending_observations: AtomicU64,
    deploy_failures: AtomicU64,
    deploy_submission_failures: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetricsSnapshot {
    /// Age of the most recently observed pending reservation.
    pub pending_claim_age_seconds: u64,
    /// Highest pending-reservation age observed since process start.
    pub pending_claim_max_age_seconds: u64,
    pub pending_claim_observations_total: u64,
    pub overdue_pending_claim_observations_total: u64,
    pub deploy_failures_total: u64,
    pub deploy_submission_failures_total: u64,
}

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the age of a reservation whose deploy is still pending.
    pub fn record_pending_age(&self, age: Duration) {
        let seconds = age.as_secs();
        self.pending_age_seconds.store(seconds, Ordering::Relaxed);
        self.pending_max_age_seconds
            .fetch_max(seconds, Ordering::Relaxed);
        self.pending_observations.fetch_add(1, Ordering::Relaxed);
    }

    /// Record one pending observation at or beyond the overdue threshold.
    pub fn record_overdue_pending(&self) {
        self.overdue_pending_observations
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Record a deploy that ended in execution failure or expired.
    pub fn record_deploy_failure(&self) {
        self.deploy_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a submission attempt that no validator confirmed.
    pub fn record_deploy_submission_failure(&self) {
        self.deploy_submission_failures
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            pending_claim_age_seconds: self.pending_age_seconds.load(Ordering::Relaxed),
            pending_claim_max_age_seconds: self.pending_max_age_seconds.load(Ordering::Relaxed),
            pending_claim_observations_total: self.pending_observations.load(Ordering::Relaxed),
            overdue_pending_claim_observations_total: self
                .overdue_pending_observations
                .load(Ordering::Relaxed),
            deploy_failures_total: self.deploy_failures.load(Ordering::Relaxed),
            deploy_submission_failures_total: self
                .deploy_submission_failures
                .load(Ordering::Relaxed),
        }
    }
}

/// Log a changed snapshot at most once per [`METRICS_LOG_INTERVAL`]. The task
/// stops with the process; no HTTP listener is created.
pub fn spawn_log_reporter(metrics: Arc<Metrics>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(METRICS_LOG_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut previous = metrics.snapshot();
        loop {
            interval.tick().await;
            let snapshot = metrics.snapshot();
            if snapshot == previous {
                continue;
            }
            info!(
                pending_claim_age_seconds = snapshot.pending_claim_age_seconds,
                pending_claim_max_age_seconds = snapshot.pending_claim_max_age_seconds,
                pending_claim_observations_total = snapshot.pending_claim_observations_total,
                overdue_pending_claim_observations_total =
                    snapshot.overdue_pending_claim_observations_total,
                deploy_failures_total = snapshot.deploy_failures_total,
                deploy_submission_failures_total = snapshot.deploy_submission_failures_total,
                "FAUCET: claim metrics snapshot"
            );
            previous = snapshot;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_age_tracks_the_latest_and_highest_observations() {
        let metrics = Metrics::new();
        assert_eq!(metrics.snapshot(), MetricsSnapshot::default());

        metrics.record_pending_age(Duration::from_secs(90));
        metrics.record_pending_age(Duration::from_secs(15));
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.pending_claim_age_seconds, 15);
        assert_eq!(snapshot.pending_claim_max_age_seconds, 90);
        assert_eq!(snapshot.pending_claim_observations_total, 2);
        assert_eq!(snapshot.overdue_pending_claim_observations_total, 0);

        metrics.record_overdue_pending();
        assert_eq!(
            metrics.snapshot().overdue_pending_claim_observations_total,
            1
        );
    }

    #[test]
    fn failure_counters_are_monotonic_and_independent() {
        let metrics = Metrics::new();
        metrics.record_deploy_failure();
        metrics.record_deploy_failure();
        metrics.record_deploy_submission_failure();
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.deploy_failures_total, 2);
        assert_eq!(snapshot.deploy_submission_failures_total, 1);
        assert_eq!(snapshot.pending_claim_observations_total, 0);
    }

    #[test]
    fn concurrent_updates_do_not_lose_counts() {
        let metrics = Arc::new(Metrics::new());
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let metrics = metrics.clone();
                std::thread::spawn(move || {
                    for _ in 0..100 {
                        metrics.record_deploy_failure();
                        metrics.record_pending_age(Duration::from_secs(1));
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.deploy_failures_total, 400);
        assert_eq!(snapshot.pending_claim_observations_total, 400);
        assert_eq!(snapshot.pending_claim_max_age_seconds, 1);
    }
}
