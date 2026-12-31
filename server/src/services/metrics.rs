//! Process-local claim metrics. The service has no metrics exporter and does
//! not expose a public metrics endpoint; snapshots are written to the
//! structured service log when they change, so an existing log pipeline can
//! collect them. All values reset when the process restarts.
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tracing::info;

/// Minimum interval between changed metric snapshots in the service log.
pub const METRICS_LOG_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
pub struct Metrics {
    snapshot: Mutex<MetricsSnapshot>,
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
    pub fn record_pending(&self, age: Duration, overdue: bool) {
        let seconds = age.as_secs();
        let mut snapshot = self.lock_snapshot();
        snapshot.pending_claim_age_seconds = seconds;
        snapshot.pending_claim_max_age_seconds =
            snapshot.pending_claim_max_age_seconds.max(seconds);
        snapshot.pending_claim_observations_total =
            snapshot.pending_claim_observations_total.saturating_add(1);
        if overdue {
            snapshot.overdue_pending_claim_observations_total = snapshot
                .overdue_pending_claim_observations_total
                .saturating_add(1);
        }
    }

    /// Record a deploy that ended in execution failure or expired.
    pub fn record_deploy_failure(&self) {
        let mut snapshot = self.lock_snapshot();
        snapshot.deploy_failures_total = snapshot.deploy_failures_total.saturating_add(1);
    }

    /// Record a submission attempt that no validator confirmed.
    pub fn record_deploy_submission_failure(&self) {
        let mut snapshot = self.lock_snapshot();
        snapshot.deploy_submission_failures_total =
            snapshot.deploy_submission_failures_total.saturating_add(1);
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        *self.lock_snapshot()
    }

    fn lock_snapshot(&self) -> MutexGuard<'_, MetricsSnapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Log a changed snapshot at most once per [`METRICS_LOG_INTERVAL`]. The task
/// stops with the process; no HTTP listener is created.
pub fn spawn_log_reporter(metrics: Arc<Metrics>) {
    tokio::spawn(async move {
        let mut previous = MetricsSnapshot::default();
        loop {
            let snapshot = metrics.snapshot();
            if snapshot != previous {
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
            tokio::time::sleep(METRICS_LOG_INTERVAL).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;
    use tracing_subscriber::{layer::Context, prelude::*, Layer};

    #[test]
    fn pending_age_tracks_the_latest_and_highest_observations() {
        let metrics = Metrics::new();
        assert_eq!(metrics.snapshot(), MetricsSnapshot::default());

        metrics.record_pending(Duration::from_secs(90), true);
        metrics.record_pending(Duration::from_secs(15), false);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.pending_claim_age_seconds, 15);
        assert_eq!(snapshot.pending_claim_max_age_seconds, 90);
        assert_eq!(snapshot.pending_claim_observations_total, 2);
        assert_eq!(snapshot.overdue_pending_claim_observations_total, 1);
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
                        metrics.record_pending(Duration::from_secs(1), true);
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
        assert_eq!(snapshot.overdue_pending_claim_observations_total, 400);
        assert_eq!(snapshot.pending_claim_max_age_seconds, 1);
    }

    struct MetricEvents(mpsc::UnboundedSender<()>);

    impl<S: tracing::Subscriber> Layer<S> for MetricEvents {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            if event
                .metadata()
                .fields()
                .field("deploy_failures_total")
                .is_some()
            {
                self.0.send(()).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn reporter_logs_metrics_recorded_before_its_first_poll() {
        let (sender, mut events) = mpsc::unbounded_channel();
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(MetricEvents(sender)),
        );
        let metrics = Arc::new(Metrics::new());
        metrics.record_deploy_failure();
        spawn_log_reporter(metrics);

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), events.recv())
                .await
                .unwrap(),
            Some(())
        );
    }
}
