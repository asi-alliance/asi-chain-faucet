//! Durable admission control. A signed deploy is journaled before any submission.
//! Locks are advisory OS locks, shared by processes using the same local volume.
use super::metrics::Metrics;
use super::node_cli::{ConfirmedRefusals, QueueCause};
use crate::config::DEFAULT_CLAIM_OVERDUE_SEC;
use anyhow::{Context, Result};
use num_bigint::BigUint;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime},
};

const CLAIM_RESUBMISSION_DELAY: Duration = Duration::from_secs(30);

pub(crate) trait ClaimNode {
    /// Protocol 7 holds unresolved payments and caps the post-claim balance.
    fn native_claim_cooldown(&self) -> Option<Duration> {
        None
    }
    /// With a block, require current finalized state at or beyond its inclusion.
    async fn balance(&self, address: &str, block: Option<&str>) -> Result<String>;
    async fn prepare(&self, address: &str) -> Result<Vec<u8>>;
    fn deploy_id(&self, signed: &[u8]) -> Result<String>;
    async fn submit(&self, signed: &[u8]) -> Result<()>;
    async fn status(&self, id: &str, saved: &[u8]) -> Result<ClaimStatus>;
}

pub(crate) enum ClaimStatus {
    Pending,
    Finalized(String),
    Failed,
    Expired,
}

#[derive(Debug)]
pub enum ClaimError {
    Busy,
    Ineligible,
    AboveCeiling,
    Cooldown(Duration),
    Unavailable(anyhow::Error),
    WaitingForFreshDeploy {
        deploy_id: String,
        cause: QueueCause,
        retry_after: Duration,
    },
    RetryDeferred {
        deploy_id: String,
        retry_after: Duration,
    },
    Submission {
        prior_acceptance_possible: bool,
        deploy_id: String,
        error: anyhow::Error,
    },
}
impl From<anyhow::Error> for ClaimError {
    fn from(error: anyhow::Error) -> Self {
        Self::Unavailable(error)
    }
}

#[derive(Serialize, Deserialize)]
struct Reservation {
    amount: String,
    deploy_id: String,
    signed: Vec<u8>,
    /// When the deploy was first prepared. Journals written before issue #53
    /// omit this field; their age is derived from the journal file time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reserved_at: Option<SystemTime>,
    /// Earliest resend after the most recent submission attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_at: Option<SystemTime>,
}

/// Notification boundary for an overdue pending reservation. The production
/// sink is [`super::alerts::AlertService`], which throttles per event kind.
pub(crate) trait ReservationAlertSink: Send + Sync {
    fn pending_overdue(self: Arc<Self>, deploy_id: &str, age: Duration, threshold: Duration);
}

// The ordinary record is written before every send. A crash in flight or a
// legacy record therefore means "possibly submitted". The distinct refused
// shape also prevents an older binary from replaying a proven-unsent record
// while leaving its proof on disk for a newer binary.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum JournalEntry {
    Refused {
        refused: Reservation,
        refresh: Option<Refresh>,
        #[serde(default)]
        expired: bool,
    },
    PossiblySubmitted(Reservation),
}

#[derive(Serialize, Deserialize)]
struct Refresh {
    after: SystemTime,
    cause: QueueCause,
}

enum SubmissionHistory {
    NoPriorAcceptance,
    PossiblyAccepted,
}

impl JournalEntry {
    fn after_refusal(mut reservation: Reservation, error: &anyhow::Error) -> Option<Self> {
        let summary = error.downcast_ref::<ConfirmedRefusals>()?;
        reservation.retry_at = None;
        let refresh = summary.fresh_cause.and_then(|cause| {
            SystemTime::now()
                .checked_add(summary.wait)
                .map(|after| Refresh { after, cause })
        });
        Some(Self::Refused {
            refused: reservation,
            refresh,
            expired: summary.expired,
        })
    }
}

// Bound both active admissions and detached persistence work after cancellation.
// A permit stays with the OS lock until its final close on the blocking pool.
#[cfg(not(test))]
const MAX_ACTIVE_CLAIMS: usize = 16;

fn persistence_slots() -> Arc<tokio::sync::Semaphore> {
    // The suite runs many independent stores in parallel, so the production
    // process-wide budget would make unrelated tests fail admission.
    #[cfg(test)]
    const CAPACITY: usize = 256;
    #[cfg(not(test))]
    const CAPACITY: usize = MAX_ACTIVE_CLAIMS;

    static SLOTS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    SLOTS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(CAPACITY)))
        .clone()
}

struct Journal {
    _lock: File,
    _permit: tokio::sync::OwnedSemaphorePermit,
    path: PathBuf,
    #[cfg(test)]
    save_gate: Option<Arc<IoGate>>,
    #[cfg(test)]
    fail_directory_sync: bool,
}

impl Journal {
    fn sync_directory(&self) -> Result<()> {
        let directory = File::open(self.path.parent().context("Missing claim directory")?)?;
        #[cfg(test)]
        anyhow::ensure!(
            !self.fail_directory_sync,
            "Injected claim directory sync failure"
        );
        directory.sync_all()?;
        Ok(())
    }
}

struct ClaimGuard(Option<Journal>, tokio::runtime::Handle);

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        if let Some(journal) = self.0.take() {
            // Closing the locked file is filesystem I/O too. Do not release the
            // permit until the close has finished, including on cancellation.
            self.1.spawn_blocking(move || drop(journal));
        }
    }
}

impl ClaimGuard {
    async fn save<T: Serialize + Send + 'static>(&mut self, reservation: T) -> Result<T> {
        let journal = self.0.take().expect("claim owns its journal");
        let (guard, reservation) = tokio::task::spawn_blocking(move || {
            let temporary = journal.path.with_extension("tmp");
            let mut file = File::create(&temporary)?;
            file.write_all(&serde_json::to_vec(&reservation)?)?;
            #[cfg(test)]
            if let Some(gate) = &journal.save_gate {
                gate.pause();
            }
            file.sync_all().context("Unable to persist claim")?;
            fs::rename(temporary, &journal.path)?;
            journal.sync_directory()?;
            // Cancellation cannot drop the recipient lock while this write is
            // still running. Submission is possible only after both fsyncs.
            Ok::<_, anyhow::Error>((
                Self(Some(journal), tokio::runtime::Handle::current()),
                reservation,
            ))
        })
        .await
        .context("Claim persistence worker failed")??;
        *self = guard;
        Ok(reservation)
    }

    async fn release(mut self) -> Result<()> {
        if let Some(journal) = self.0.take() {
            tokio::task::spawn_blocking(move || drop(journal))
                .await
                .context("Claim close worker failed")?;
        }
        Ok(())
    }
}

pub struct ClaimStore {
    directory: PathBuf,
    slots: Arc<tokio::sync::Semaphore>,
    overdue_after: Duration,
    alerts: Option<Arc<dyn ReservationAlertSink>>,
    metrics: Arc<Metrics>,
    #[cfg(test)]
    read_gate: Option<Arc<IoGate>>,
    #[cfg(test)]
    save_gate: Option<Arc<IoGate>>,
    #[cfg(test)]
    fail_directory_sync: bool,
}

#[cfg(test)]
struct IoGate {
    entered: tokio::sync::Notify,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

#[cfg(test)]
impl IoGate {
    fn new() -> (Arc<Self>, std::sync::mpsc::Sender<()>) {
        let (sender, receiver) = std::sync::mpsc::channel();
        (
            Arc::new(Self {
                entered: tokio::sync::Notify::new(),
                release: std::sync::Mutex::new(receiver),
            }),
            sender,
        )
    }

    fn pause(&self) {
        self.entered.notify_one();
        // A watchdog prevents a broken implementation from hanging the suite.
        self.release
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
    }
}

impl ClaimStore {
    pub async fn open(root: &Path, network: &str) -> Result<Self> {
        anyhow::ensure!(
            cfg!(unix),
            "Claim journals require a POSIX local filesystem; native Windows is unsupported"
        );
        let root = root.to_owned();
        let network = network.to_owned();
        let permit = persistence_slots().acquire_owned().await?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            Self::open_blocking(&root, &network)
        })
        .await
        .context("Claim directory worker failed")?
    }

    fn open_blocking(root: &Path, network: &str) -> Result<Self> {
        anyhow::ensure!(
            !network.is_empty() && network.len() <= 64,
            "FAUCET_NETWORK_ID must contain 1..64 bytes"
        );
        let namespace: String = network
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let directory = root.join(namespace);
        fs::create_dir_all(&directory)?;
        // Sync bottom-up through every ancestor: create_dir_all may have created
        // several levels, and syncing a directory does not persist its own entry
        // in its parent. A relative path's empty final ancestor means the cwd.
        // Include existing ancestors too, so concurrent openers cannot skip an
        // entry that another process has created but not yet made durable.
        for ancestor in directory.ancestors() {
            let ancestor = if ancestor.as_os_str().is_empty() {
                Path::new(".")
            } else {
                ancestor
            };
            File::open(ancestor)?.sync_all().with_context(|| {
                format!("Unable to persist claim directory {}", ancestor.display())
            })?;
        }
        Ok(Self {
            directory,
            slots: persistence_slots(),
            overdue_after: Duration::from_secs(DEFAULT_CLAIM_OVERDUE_SEC.get()),
            alerts: None,
            metrics: Arc::new(Metrics::new()),
            #[cfg(test)]
            read_gate: None,
            #[cfg(test)]
            save_gate: None,
            #[cfg(test)]
            fail_directory_sync: false,
        })
    }

    /// Attach the overdue threshold, alert sink and shared metrics. Called once
    /// during application startup; the defaults keep the store usable in tests.
    pub(crate) fn with_observability(
        mut self,
        overdue_after: Duration,
        alerts: Option<Arc<dyn ReservationAlertSink>>,
        metrics: Arc<Metrics>,
    ) -> Self {
        self.overdue_after = overdue_after;
        self.alerts = alerts;
        self.metrics = metrics;
        self
    }

    pub(crate) async fn claim(
        &self,
        node: &impl ClaimNode,
        address: &str,
        amount: &BigUint,
        ceiling: &BigUint,
    ) -> Result<String, ClaimError> {
        if address.is_empty() || !address.bytes().all(|c| c.is_ascii_alphanumeric()) {
            return Err(anyhow::anyhow!("Invalid reservation address").into());
        }
        let permit =
            self.slots.clone().try_acquire_owned().map_err(|_| {
                anyhow::anyhow!("Claim persistence capacity exhausted; retry later")
            })?;
        let path = self.directory.join(format!("{address}.json"));
        #[cfg(test)]
        let (read_gate, save_gate) = (self.read_gate.clone(), self.save_gate.clone());
        #[cfg(test)]
        let fail_directory_sync = self.fail_directory_sync;
        let (mut guard, existing, journal_modified) = tokio::task::spawn_blocking(move || {
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path.with_extension("lock"))
                .map_err(anyhow::Error::from)?;
            match lock.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => return Err(ClaimError::Busy),
                Err(error) => return Err(anyhow::anyhow!(error).into()),
            }
            let journal = Journal {
                _lock: lock,
                _permit: permit,
                path,
                #[cfg(test)]
                save_gate,
                #[cfg(test)]
                fail_directory_sync,
            };
            #[cfg(test)]
            if let Some(gate) = read_gate {
                gate.pause();
            }
            let existing = match fs::read(&journal.path) {
                Ok(bytes) => Some(
                    serde_json::from_slice::<JournalEntry>(&bytes).map_err(anyhow::Error::from)?,
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(anyhow::Error::from(error).into()),
            };
            // Legacy reservations predate `reserved_at`. Their last journal
            // write is the best available age origin.
            let journal_modified = existing
                .as_ref()
                .and_then(|_| fs::metadata(&journal.path).ok())
                .and_then(|metadata| metadata.modified().ok());
            Ok((
                ClaimGuard(Some(journal), tokio::runtime::Handle::current()),
                existing,
                journal_modified,
            ))
        })
        .await
        .context("Claim admission worker failed")??;
        let result = self
            .claim_locked(
                &mut guard,
                existing,
                journal_modified,
                node,
                address,
                amount,
                ceiling,
            )
            .await;
        guard.release().await?;
        result
    }

    async fn claim_locked(
        &self,
        guard: &mut ClaimGuard,
        existing: Option<JournalEntry>,
        journal_modified: Option<SystemTime>,
        node: &impl ClaimNode,
        address: &str,
        amount: &BigUint,
        ceiling: &BigUint,
    ) -> Result<String, ClaimError> {
        // The guard stays held across eligibility, preparation and submission.
        let mut finalized_balance = None;
        if let Some(entry) = existing {
            let (mut reservation, history, refresh, expired) = match entry {
                JournalEntry::PossiblySubmitted(reservation) => (
                    reservation,
                    SubmissionHistory::PossiblyAccepted,
                    None,
                    false,
                ),
                JournalEntry::Refused {
                    refused,
                    refresh,
                    expired,
                } => (
                    refused,
                    SubmissionHistory::NoPriorAcceptance,
                    refresh,
                    expired,
                ),
            };
            node_cli::vault::parse_amount(&reservation.amount).map_err(anyhow::Error::from)?;
            if node.deploy_id(&reservation.signed)? != reservation.deploy_id {
                return Err(anyhow::anyhow!("Corrupt claim journal").into());
            }
            match node
                .status(&reservation.deploy_id, &reservation.signed)
                .await?
            {
                ClaimStatus::Pending => {
                    // The Unix epoch is the oldest time the journal can
                    // serialize if a legacy timestamp is missing or older.
                    let epoch = SystemTime::UNIX_EPOCH;
                    let reserved_at = *reservation
                        .reserved_at
                        .get_or_insert_with(|| journal_modified.unwrap_or(epoch).max(epoch));
                    let age = SystemTime::now()
                        .duration_since(reserved_at)
                        .unwrap_or(Duration::ZERO);
                    let overdue = age >= self.overdue_after;
                    self.metrics.record_pending(age, overdue);
                    if overdue {
                        if let Some(alerts) = &self.alerts {
                            alerts.clone().pending_overdue(
                                &reservation.deploy_id,
                                age,
                                self.overdue_after,
                            );
                        }
                    }
                    if node.native_claim_cooldown().is_some()
                        && matches!(history, SubmissionHistory::PossiblyAccepted)
                    {
                        // Ordering can precede settlement by many heights. Never replay a
                        // native payment after a lost reply or an inconclusive receipt.
                        return Ok(reservation.deploy_id);
                    }
                    if let Some(refresh) = refresh {
                        if let Ok(remaining) = refresh.after.duration_since(SystemTime::now()) {
                            return Err(ClaimError::WaitingForFreshDeploy {
                                deploy_id: reservation.deploy_id,
                                cause: refresh.cause,
                                retry_after: Duration::from_secs(
                                    remaining
                                        .as_secs()
                                        .saturating_add(u64::from(remaining.subsec_nanos() > 0)),
                                ),
                            });
                        }
                        // All sends were refused. Recheck eligibility below
                        // before preparing and durably replacing the deploy.
                    } else if !expired {
                        if let Some(remaining) = reservation
                            .retry_at
                            .and_then(|at| at.duration_since(SystemTime::now()).ok())
                            .filter(|remaining| !remaining.is_zero())
                        {
                            return Err(ClaimError::RetryDeferred {
                                deploy_id: reservation.deploy_id,
                                retry_after: remaining,
                            });
                        }
                        return Self::submit_reserved(guard, node, reservation, history).await;
                    }
                }
                ClaimStatus::Finalized(block) => {
                    if let Some(cooldown) = node.native_claim_cooldown() {
                        let start = reservation
                            .reserved_at
                            .or(journal_modified)
                            .context("Missing claim timestamp")?;
                        let until = start
                            .checked_add(cooldown)
                            .context("Invalid claim cooldown")?;
                        if let Ok(remaining) = until.duration_since(SystemTime::now()) {
                            return Err(ClaimError::Cooldown(remaining));
                        }
                    }
                    // Read finalized state at or beyond the canonical inclusion. An observer
                    // lagging finalization must never reopen the old eligibility window.
                    finalized_balance = Some(node.balance(address, Some(&block)).await?);
                }
                ClaimStatus::Failed | ClaimStatus::Expired => {
                    self.metrics.record_deploy_failure();
                }
            }
        }
        let balance = match finalized_balance {
            Some(balance) => balance,
            None => node.balance(address, None).await?,
        };
        if node.native_claim_cooldown().is_some() {
            if node_cli::vault::parse_amount(&balance).map_err(anyhow::Error::from)? + amount
                > *ceiling
            {
                return Err(ClaimError::AboveCeiling);
            }
        } else if !crate::config::is_eligible(&balance, ceiling)? {
            return Err(ClaimError::Ineligible);
        }
        let signed = node.prepare(address).await?;
        let deploy_id = node.deploy_id(&signed)?;
        let reservation = Reservation {
            amount: amount.to_string(),
            deploy_id: deploy_id.clone(),
            signed,
            reserved_at: Some(SystemTime::now()),
            retry_at: None,
        };
        Self::submit_reserved(
            guard,
            node,
            reservation,
            SubmissionHistory::NoPriorAcceptance,
        )
        .await
    }

    async fn submit_reserved(
        guard: &mut ClaimGuard,
        node: &impl ClaimNode,
        mut reservation: Reservation,
        history: SubmissionHistory,
    ) -> Result<String, ClaimError> {
        let prior_acceptance_possible = matches!(history, SubmissionHistory::PossiblyAccepted);
        reservation.retry_at = Some(
            SystemTime::now()
                .checked_add(CLAIM_RESUBMISSION_DELAY)
                .context("Unable to set claim retry deadline")?,
        );
        // Persist the cooldown and clear any refusal proof before sending.
        let reservation = guard.save(reservation).await?;
        let deploy_id = reservation.deploy_id.clone();
        let Err(error) = node.submit(&reservation.signed).await else {
            return Ok(deploy_id);
        };

        if !prior_acceptance_possible {
            if let Some(entry) = JournalEntry::after_refusal(reservation, &error) {
                guard.save(entry).await?;
            }
        }
        Err(ClaimError::Submission {
            prior_acceptance_possible,
            deploy_id,
            error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::metrics::Metrics;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex,
    };
    use tokio::sync::Notify;

    struct FakeNode {
        native: bool,
        balance: Mutex<String>,
        finalized_balance: Mutex<String>,
        state: Mutex<String>,
        prepared: AtomicUsize,
        sent: Mutex<Vec<Vec<u8>>>,
        queue_refusal: Mutex<Option<(node_cli::DeployAdmissionReason, Duration)>>,
        verification_failed: AtomicBool,
        unknown: AtomicBool,
        unavailable: AtomicBool,
        delay: AtomicBool,
        entered: Notify,
        proceed: Notify,
    }
    impl FakeNode {
        fn new() -> Self {
            Self {
                native: false,
                balance: Mutex::new("0".into()),
                finalized_balance: Mutex::new("10".into()),
                state: Mutex::new("Pending".into()),
                prepared: AtomicUsize::new(0),
                sent: Mutex::new(vec![]),
                queue_refusal: Mutex::new(None),
                verification_failed: AtomicBool::new(false),
                unknown: AtomicBool::new(false),
                unavailable: AtomicBool::new(false),
                delay: AtomicBool::new(false),
                entered: Notify::new(),
                proceed: Notify::new(),
            }
        }
    }
    impl ClaimNode for FakeNode {
        fn native_claim_cooldown(&self) -> Option<Duration> {
            self.native.then(|| Duration::from_secs(86400))
        }
        async fn balance(&self, _: &str, block: Option<&str>) -> Result<String> {
            anyhow::ensure!(
                !self.unavailable.load(Ordering::SeqCst),
                "observer unavailable"
            );
            Ok(if block.is_some() {
                self.finalized_balance.lock().unwrap()
            } else {
                self.balance.lock().unwrap()
            }
            .clone())
        }
        async fn prepare(&self, _: &str) -> Result<Vec<u8>> {
            let count = self.prepared.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(vec![count as u8])
        }
        fn deploy_id(&self, signed: &[u8]) -> Result<String> {
            Ok(format!("deploy{}", signed[0]))
        }
        async fn submit(&self, signed: &[u8]) -> Result<()> {
            if self.verification_failed.load(Ordering::SeqCst) {
                return Err(
                    anyhow::Error::new(crate::services::node_cli::NotSubmitted::new(
                        anyhow::anyhow!("Validator unavailable during verification"),
                    ))
                    .context(ConfirmedRefusals::default()),
                );
            }
            self.sent.lock().unwrap().push(signed.to_vec());
            if let Some((reason, wait)) = *self.queue_refusal.lock().unwrap() {
                let error = node_cli::Error::DeployAdmissionRefused {
                    deploy_id: self.deploy_id(signed)?,
                    reason,
                    message: "Queue refused".into(),
                    retry_after: Some(wait),
                    congestion: Some(node_cli::QueueCongestion::Shard),
                };
                let mut summary = ConfirmedRefusals::default();
                summary.record(&error);
                return Err(anyhow::Error::new(error).context(summary));
            }
            if self.delay.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.proceed.notified().await;
            }
            anyhow::ensure!(!self.unknown.load(Ordering::SeqCst), "submission timed out");
            Ok(())
        }
        async fn status(&self, _: &str, _: &[u8]) -> Result<ClaimStatus> {
            anyhow::ensure!(
                !self.unavailable.load(Ordering::SeqCst),
                "observer unavailable"
            );
            Ok(match self.state.lock().unwrap().as_str() {
                "Finalized" => ClaimStatus::Finalized("canonical-block".into()),
                "Failed" => ClaimStatus::Failed,
                "Expired" => ClaimStatus::Expired,
                _ => ClaimStatus::Pending,
            })
        }
    }
    #[derive(Default)]
    struct TestAlerts {
        calls: Mutex<Vec<(String, Duration)>>,
    }

    impl ReservationAlertSink for TestAlerts {
        fn pending_overdue(self: Arc<Self>, deploy_id: &str, age: Duration, _: Duration) {
            self.calls
                .lock()
                .unwrap()
                .push((deploy_id.to_string(), age));
        }
    }

    fn observe(
        store: &mut ClaimStore,
        alerts: &Arc<TestAlerts>,
        metrics: &Arc<Metrics>,
        overdue_after: Duration,
    ) {
        store.overdue_after = overdue_after;
        store.alerts = Some(alerts.clone());
        store.metrics = metrics.clone();
    }

    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("faucet-claims-{}", uuid::Uuid::new_v4())))
        }
        async fn store(&self, network: &str) -> ClaimStore {
            ClaimStore::open(&self.0, network).await.unwrap()
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn amount() -> BigUint {
        BigUint::from(10u32)
    }

    #[tokio::test]
    async fn native_claim_ceiling_cooldown_and_no_retry_survive_reopening() {
        let directory = Directory::new();
        let store = directory.store("native").await;
        let mut node = FakeNode::new();
        node.native = true;
        let cap = BigUint::from(500u32);
        let payout = BigUint::from(100u32);
        *node.balance.lock().unwrap() = "401".into();
        assert!(matches!(
            store.claim(&node, "recipient", &payout, &cap).await,
            Err(ClaimError::AboveCeiling)
        ));
        *node.balance.lock().unwrap() = "400".into();
        let first = store
            .claim(&node, "recipient", &payout, &cap)
            .await
            .unwrap();
        let path = store.directory.join("recipient.json");
        allow_resubmission(&path);
        let reopened = directory.store("native").await;
        assert_eq!(
            reopened
                .claim(&node, "recipient", &payout, &cap)
                .await
                .unwrap(),
            first
        );
        assert_eq!(node.sent.lock().unwrap().len(), 1);
        *node.state.lock().unwrap() = "Finalized".into();
        assert!(matches!(
            reopened.claim(&node, "recipient", &payout, &cap).await,
            Err(ClaimError::Cooldown(_))
        ));
        let mut r: Reservation = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        r.reserved_at = Some(SystemTime::now() - Duration::from_secs(86401));
        fs::write(&path, serde_json::to_vec(&r).unwrap()).unwrap();
        *node.finalized_balance.lock().unwrap() = "500".into();
        assert!(matches!(
            reopened.claim(&node, "recipient", &payout, &cap).await,
            Err(ClaimError::AboveCeiling)
        ));
        *node.finalized_balance.lock().unwrap() = "400".into();
        assert_ne!(
            reopened
                .claim(&node, "recipient", &payout, &cap)
                .await
                .unwrap(),
            first
        );
        assert_eq!(node.sent.lock().unwrap().len(), 2);
    }

    fn allow_resubmission(path: &Path) {
        let mut reservation: Reservation =
            serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        reservation.retry_at = Some(SystemTime::UNIX_EPOCH);
        fs::write(path, serde_json::to_vec(&reservation).unwrap()).unwrap();
    }

    #[tokio::test]
    async fn opens_relative_and_nested_journal_roots() {
        let directory = Directory(PathBuf::from(format!(
            ".faucet-claims-test-{}",
            uuid::Uuid::new_v4()
        )));
        let store = directory.store("network").await;
        assert!(store.directory.is_dir());
        let nested = ClaimStore::open(&directory.0.join("new/parents/claims"), "network")
            .await
            .unwrap();
        assert!(nested.directory.is_dir());
        assert_eq!(directory.store("network").await.directory, store.directory);
    }

    #[tokio::test]
    async fn concurrent_requests_and_pending_retries_never_sign_twice() {
        let directory = Directory::new();
        let store = directory.store("network").await;
        let second_process = directory.store("network").await;
        let node = FakeNode::new();
        node.delay.store(true, Ordering::SeqCst);
        let value = amount();
        let first = store.claim(&node, "recipient", &value, &value);
        let concurrent = async {
            node.entered.notified().await;
            assert!(matches!(
                second_process
                    .claim(&node, "recipient", &value, &value)
                    .await,
                Err(ClaimError::Busy)
            ));
            node.proceed.notify_one();
        };
        let (result, ()) = tokio::join!(first, concurrent);
        assert_eq!(result.unwrap(), "deploy1");
        for _ in 0..3 {
            assert!(matches!(
                store.claim(&node, "recipient", &value, &value).await,
                Err(ClaimError::RetryDeferred { deploy_id, retry_after })
                    if deploy_id == "deploy1" && !retry_after.is_zero()
            ));
        }
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]]);
    }

    #[tokio::test]
    async fn restart_and_unknown_submission_retain_exact_wide_reservation() {
        let directory = Directory::new();
        let node = FakeNode::new();
        node.unknown.store(true, Ordering::SeqCst);
        let wide = crate::utils::tokens_to_units("10.000000000000000001", 18).unwrap();
        assert!(matches!(
            directory
                .store("network")
                .await
                .claim(&node, "recipient", &wide, &wide)
                .await,
            Err(ClaimError::Submission { deploy_id, .. }) if deploy_id == "deploy1"
        ));
        let reopened = directory.store("network").await;
        assert!(matches!(
            reopened
                .claim(&node, "recipient", &amount(), &wide)
                .await,
            Err(ClaimError::RetryDeferred { deploy_id, .. }) if deploy_id == "deploy1"
        ));
        let journal_path = reopened.directory.join("recipient.json");
        let saved_bytes = fs::read(&journal_path).unwrap();
        let saved: Reservation = serde_json::from_slice(&saved_bytes).unwrap();
        assert_eq!(saved.amount, "10000000000000000001");
        assert_eq!(saved.deploy_id, "deploy1");
        assert_eq!(saved.signed, vec![1]);
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        node.unavailable.store(true, Ordering::SeqCst);
        assert!(reopened
            .claim(&node, "recipient", &wide, &wide)
            .await
            .is_err());
        node.unavailable.store(false, Ordering::SeqCst);
        assert!(matches!(
            reopened
                .claim(&node, "recipient", &wide, &wide)
                .await,
            Err(ClaimError::RetryDeferred { deploy_id, .. }) if deploy_id == "deploy1"
        ));
        assert_eq!(fs::read(journal_path).unwrap(), saved_bytes);
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]]);
    }

    #[tokio::test]
    async fn expired_refusal_refreshes_a_legacy_claim_after_restart() {
        use node_cli::DeployAdmissionReason::Expired;

        let directory = Directory::new();
        let node = FakeNode::new();
        let value = amount();
        let store = directory.store("network").await;
        let path = store.directory.join("recipient.json");
        let signed = node.prepare("recipient").await.unwrap();
        let legacy = serde_json::json!({
            "refused": {"amount": value.to_string(), "deploy_id": "deploy1", "signed": signed},
            "refresh": null,
        });
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        *node.queue_refusal.lock().unwrap() = Some((Expired, Duration::ZERO));
        assert!(matches!(
            store.claim(&node, "recipient", &value, &value).await,
            Err(ClaimError::Submission { deploy_id, prior_acceptance_possible: false, .. })
                if deploy_id == "deploy1"
        ));

        let reopened = directory.store("network").await;
        *node.queue_refusal.lock().unwrap() = None;
        *node.balance.lock().unwrap() = value.to_string();
        assert!(matches!(
            reopened.claim(&node, "recipient", &value, &value).await,
            Err(ClaimError::Ineligible)
        ));
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]]);

        *node.balance.lock().unwrap() = "0".into();
        assert_eq!(
            reopened
                .claim(&node, "recipient", &value, &value)
                .await
                .unwrap(),
            "deploy2"
        );
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1], vec![2]]);
        let saved: Reservation = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(saved.deploy_id, "deploy2");
    }

    #[tokio::test]
    async fn expired_refusals_do_not_replace_a_claim_after_a_submission_timeout() {
        use node_cli::DeployAdmissionReason::Expired;

        let directory = Directory::new();
        let node = FakeNode::new();
        let value = amount();
        let store = directory.store("network").await;
        let path = store.directory.join("recipient.json");
        node.unknown.store(true, Ordering::SeqCst);
        assert!(matches!(
            store.claim(&node, "recipient", &value, &value).await,
            Err(ClaimError::Submission { deploy_id, .. }) if deploy_id == "deploy1"
        ));
        let saved: Reservation = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();

        node.unknown.store(false, Ordering::SeqCst);
        *node.queue_refusal.lock().unwrap() = Some((Expired, Duration::ZERO));
        let reopened = directory.store("network").await;
        for expected_sends in [1, 2] {
            assert!(matches!(
                reopened.claim(&node, "recipient", &value, &value).await,
                Err(ClaimError::RetryDeferred { deploy_id, retry_after })
                    if deploy_id == "deploy1" && retry_after <= CLAIM_RESUBMISSION_DELAY
            ));
            assert_eq!(node.sent.lock().unwrap().len(), expected_sends);
            allow_resubmission(&path);
            assert!(matches!(
                reopened.claim(&node, "recipient", &value, &value).await,
                Err(ClaimError::Submission { deploy_id, prior_acceptance_possible: true, .. })
                    if deploy_id == "deploy1"
            ));
        }
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]; 3]);
        let retried: Reservation = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(retried.signed, saved.signed);
        assert_eq!(retried.deploy_id, saved.deploy_id);
        assert_eq!(retried.reserved_at, saved.reserved_at);
        assert!(retried.retry_at > Some(SystemTime::now()));
    }

    #[tokio::test]
    async fn queue_recovery_after_restart_obeys_the_wait_and_rechecks_eligibility() {
        use node_cli::DeployAdmissionReason::QueueFull;

        let directory = Directory::new();
        let node = FakeNode::new();
        *node.queue_refusal.lock().unwrap() = Some((QueueFull, Duration::from_secs(60)));
        let value = amount();
        let store = directory.store("network").await;
        assert!(matches!(
            store.claim(&node, "recipient", &value, &value).await,
            Err(ClaimError::Submission { .. })
        ));
        let reopened = directory.store("network").await;
        assert!(
            matches!(reopened.claim(&node, "recipient", &value, &value).await,
            Err(ClaimError::WaitingForFreshDeploy { deploy_id, cause: QueueCause::Shard, retry_after })
                if deploy_id == "deploy1" && retry_after.as_secs() > 0)
        );
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]]);

        // Advance the persisted deadline without making the test sleep.
        let path = reopened.directory.join("recipient.json");
        let JournalEntry::Refused {
            refused,
            refresh: Some(mut refresh),
            expired,
        } = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap()
        else {
            panic!("expected proven refusal")
        };
        refresh.after = SystemTime::UNIX_EPOCH;
        fs::write(
            path,
            serde_json::to_vec(&JournalEntry::Refused {
                refused,
                refresh: Some(refresh),
                expired,
            })
            .unwrap(),
        )
        .unwrap();
        *node.queue_refusal.lock().unwrap() = None;
        *node.balance.lock().unwrap() = "10".into();
        assert!(matches!(
            reopened.claim(&node, "recipient", &value, &value).await,
            Err(ClaimError::Ineligible)
        ));
        *node.balance.lock().unwrap() = "0".into();
        assert_eq!(
            reopened
                .claim(&node, "recipient", &value, &value)
                .await
                .unwrap(),
            "deploy2"
        );
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1], vec![2]]);
    }

    #[tokio::test]
    async fn a_lost_reply_after_a_share_refusal_prevents_later_resigning() {
        use node_cli::DeployAdmissionReason::{DeployerShareFull, QueueFull};

        let directory = Directory::new();
        let node = FakeNode::new();
        let value = amount();
        let path = directory
            .store("network")
            .await
            .directory
            .join("recipient.json");
        for (refusal, lost) in [
            (Some(DeployerShareFull), false),
            (None, true),
            (Some(QueueFull), false),
        ] {
            if refusal == Some(QueueFull) {
                allow_resubmission(&path);
            }
            *node.queue_refusal.lock().unwrap() = refusal.map(|reason| (reason, Duration::ZERO));
            node.unknown.store(lost, Ordering::SeqCst);
            assert!(
                matches!(directory.store("network").await.claim(&node, "recipient", &value, &value).await,
                Err(ClaimError::Submission { deploy_id, .. }) if deploy_id == "deploy1")
            );
        }
        allow_resubmission(&path);
        *node.queue_refusal.lock().unwrap() = None;
        assert_eq!(
            directory
                .store("network")
                .await
                .claim(&node, "recipient", &value, &value)
                .await
                .unwrap(),
            "deploy1"
        );
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]; 4]);
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failed_verification_after_proven_refusal_remains_not_submitted() {
        use axum::response::IntoResponse;

        let directory = Directory::new();
        let node = FakeNode::new();
        *node.queue_refusal.lock().unwrap() = Some((
            node_cli::DeployAdmissionReason::DeployerShareFull,
            Duration::ZERO,
        ));
        let store = directory.store("network").await;
        assert!(matches!(
            store.claim(&node, "recipient", &amount(), &amount()).await,
            Err(ClaimError::Submission { .. })
        ));
        node.verification_failed.store(true, Ordering::SeqCst);
        for _ in 0..2 {
            let store = directory.store("network").await;
            let response = store
                .claim(&node, "recipient", &amount(), &amount())
                .await
                .unwrap_err()
                .into_response();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            );
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"], "deploy_not_submitted");
            assert_eq!(body["deploy_id"], "deploy1");
        }
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]]);
    }

    #[tokio::test]
    async fn failed_retry_verification_preserves_an_earlier_unknown_outcome() {
        use axum::response::IntoResponse;

        let directory = Directory::new();
        let node = FakeNode::new();
        node.unknown.store(true, Ordering::SeqCst);
        for retry in [false, true] {
            node.verification_failed.store(retry, Ordering::SeqCst);
            let store = directory.store("network").await;
            if retry {
                allow_resubmission(&store.directory.join("recipient.json"));
            }
            let error = store
                .claim(&node, "recipient", &amount(), &amount())
                .await
                .unwrap_err();
            let response = error.into_response();
            assert_eq!(response.status(), axum::http::StatusCode::BAD_GATEWAY);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"], "deploy_submission_unknown");
            assert_eq!(body["deploy_id"], "deploy1");
        }
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]]);
    }

    #[tokio::test]
    async fn finalization_requires_updated_balance_and_keeps_strict_boundary() {
        let directory = Directory::new();
        let mut store = directory.store("network").await;
        let node = FakeNode::new();
        store
            .claim(&node, "recipient", &amount(), &amount())
            .await
            .unwrap();
        *node.state.lock().unwrap() = "Finalized".into();
        store.fail_directory_sync = true;
        for balance in ["10", "11"] {
            *node.finalized_balance.lock().unwrap() = balance.into();
            assert!(matches!(
                store.claim(&node, "recipient", &amount(), &amount()).await,
                Err(ClaimError::Ineligible)
            ));
        }
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]]);
        store.fail_directory_sync = false;
        node.unavailable.store(true, Ordering::SeqCst);
        assert!(store
            .claim(&node, "recipient", &amount(), &amount())
            .await
            .is_err());
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        node.unavailable.store(false, Ordering::SeqCst);
        *node.finalized_balance.lock().unwrap() = "9".into();
        // A second balance read would reject the claim at the ceiling.
        *node.balance.lock().unwrap() = "10".into();
        assert_eq!(
            store
                .claim(&node, "recipient", &amount(), &amount())
                .await
                .unwrap(),
            "deploy2"
        );
    }

    #[tokio::test]
    async fn only_terminal_failure_or_expiration_allows_fresh_admission() {
        for terminal in ["Failed", "Expired"] {
            let directory = Directory::new();
            let store = directory.store("network").await;
            let node = FakeNode::new();
            store
                .claim(&node, "recipient", &amount(), &amount())
                .await
                .unwrap();
            *node.state.lock().unwrap() = terminal.into();
            *node.balance.lock().unwrap() = "10".into();
            assert!(matches!(
                store.claim(&node, "recipient", &amount(), &amount()).await,
                Err(ClaimError::Ineligible)
            ));
            *node.balance.lock().unwrap() = "9".into();
            assert_eq!(
                store
                    .claim(&node, "recipient", &amount(), &amount())
                    .await
                    .unwrap(),
                "deploy2"
            );
        }
    }

    #[tokio::test]
    async fn directory_sync_failure_after_replacement_recovers_the_new_deploy() {
        let directory = Directory::new();
        let mut store = directory.store("network").await;
        store.slots = Arc::new(tokio::sync::Semaphore::new(1));
        let node = FakeNode::new();
        let value = amount();
        assert_eq!(
            store
                .claim(&node, "recipient", &value, &value)
                .await
                .unwrap(),
            "deploy1"
        );

        let path = store.directory.join("recipient.json");
        let previous = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        *node.state.lock().unwrap() = "Expired".into();

        // Inject the failure after admission; syncing the old journal must not
        // prevent this test from reaching the replacement write.
        let lock = OpenOptions::new()
            .write(true)
            .open(path.with_extension("lock"))
            .unwrap();
        lock.try_lock().unwrap();
        let mut guard = ClaimGuard(
            Some(Journal {
                _lock: lock,
                _permit: store.slots.clone().try_acquire_owned().unwrap(),
                path: path.clone(),
                save_gate: None,
                fail_directory_sync: true,
            }),
            tokio::runtime::Handle::current(),
        );
        let replacement = store
            .claim_locked(
                &mut guard,
                Some(previous),
                None,
                &node,
                "recipient",
                &value,
                &value,
            )
            .await;
        assert!(matches!(
            replacement,
            Err(ClaimError::Unavailable(ref error))
                if error.to_string() == "Injected claim directory sync failure"
        ));
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]]);

        let saved_bytes = fs::read(&path).unwrap();
        let saved: Reservation = serde_json::from_slice(&saved_bytes).unwrap();
        assert_eq!(saved.deploy_id, "deploy2");
        assert_eq!(saved.signed, vec![2]);

        allow_resubmission(&path);
        *node.state.lock().unwrap() = "Pending".into();
        assert_eq!(
            store
                .claim(&node, "recipient", &value, &value)
                .await
                .unwrap(),
            saved.deploy_id
        );
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1], saved.signed]);
        assert_eq!(node.prepared.load(Ordering::SeqCst), 2);
        let retried: Reservation = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(retried.deploy_id, saved.deploy_id);
        assert_eq!(retried.reserved_at, saved.reserved_at);
    }

    #[tokio::test]
    async fn networks_and_recipients_are_independent_and_corruption_fails_closed() {
        let directory = Directory::new();
        let node = FakeNode::new();
        let store = directory.store("one").await;
        store
            .claim(&node, "recipient", &amount(), &amount())
            .await
            .unwrap();
        directory
            .store("two")
            .await
            .claim(&node, "recipient", &amount(), &amount())
            .await
            .unwrap();
        store
            .claim(&node, "another", &amount(), &amount())
            .await
            .unwrap();
        fs::write(store.directory.join("recipient.json"), "broken journal").unwrap();
        assert!(store
            .claim(&node, "recipient", &amount(), &amount())
            .await
            .is_err());
        assert_eq!(node.prepared.load(Ordering::SeqCst), 3);
    }
    #[tokio::test]
    async fn cancellation_during_submission_recovers_the_same_deploy() {
        let directory = Directory::new();
        let mut store = directory.store("network").await;
        store.slots = Arc::new(tokio::sync::Semaphore::new(1));
        let node = FakeNode::new();
        node.delay.store(true, Ordering::SeqCst);
        let amount = amount();
        {
            let claim = store.claim(&node, "recipient", &amount, &amount);
            tokio::pin!(claim);
            tokio::select! {
                result = &mut claim => panic!("submission should wait: {result:?}"),
                _ = node.entered.notified() => {},
            }
            // Dropping the request future simulates cancellation after journal commit.
        }
        let permit = tokio::time::timeout(std::time::Duration::from_secs(2), store.slots.acquire())
            .await
            .unwrap()
            .unwrap();
        drop(permit);
        allow_resubmission(&store.directory.join("recipient.json"));
        assert_eq!(
            directory
                .store("network")
                .await
                .claim(&node, "recipient", &amount, &amount)
                .await
                .unwrap(),
            "deploy1"
        );
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn journal_write_failure_never_submits() {
        let directory = Directory::new();
        let store = directory.store("network").await;
        let node = FakeNode::new();
        fs::create_dir(store.directory.join("recipient.tmp")).unwrap();
        assert!(store
            .claim(&node, "recipient", &amount(), &amount())
            .await
            .is_err());
        assert!(node.sent.lock().unwrap().is_empty());
    }
    #[tokio::test(flavor = "current_thread")]
    async fn delayed_journal_read_keeps_runtime_responsive_and_recipient_locked() {
        let directory = Directory::new();
        let mut store = directory.store("network").await;
        let other_process = directory.store("network").await;
        let (gate, release) = IoGate::new();
        store.read_gate = Some(gate.clone());
        let store = Arc::new(store);
        let node = Arc::new(FakeNode::new());
        let task = tokio::spawn({
            let store = store.clone();
            let node = node.clone();
            async move {
                store
                    .claim(node.as_ref(), "recipient", &amount(), &amount())
                    .await
            }
        });
        gate.entered.notified().await;
        tokio::time::timeout(std::time::Duration::from_millis(500), async {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            assert!(matches!(
                other_process
                    .claim(node.as_ref(), "recipient", &amount(), &amount())
                    .await,
                Err(ClaimError::Busy)
            ));
            assert_eq!(
                other_process
                    .claim(node.as_ref(), "another", &amount(), &amount())
                    .await
                    .unwrap(),
                "deploy1"
            );
        })
        .await
        .unwrap();
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        release.send(()).unwrap();
        assert_eq!(task.await.unwrap().unwrap(), "deploy2");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_during_fsync_keeps_lock_and_capacity_until_persisted() {
        let directory = Directory::new();
        let mut store = directory.store("network").await;
        let other_process = directory.store("network").await;
        // Isolate the capacity budget so other tests cannot influence saturation.
        store.slots = Arc::new(tokio::sync::Semaphore::new(1));
        let (gate, release) = IoGate::new();
        store.save_gate = Some(gate.clone());
        let store = Arc::new(store);
        let node = Arc::new(FakeNode::new());
        let task = tokio::spawn({
            let store = store.clone();
            let node = node.clone();
            async move {
                store
                    .claim(node.as_ref(), "recipient", &amount(), &amount())
                    .await
            }
        });
        gate.entered.notified().await;
        assert!(node.sent.lock().unwrap().is_empty());
        assert!(!store.directory.join("recipient.json").exists());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        for address in ["recipient", "another"] {
            assert!(matches!(
                store
                    .claim(node.as_ref(), address, &amount(), &amount())
                    .await,
                Err(ClaimError::Unavailable(_))
            ));
        }
        assert!(matches!(
            other_process
                .claim(node.as_ref(), "recipient", &amount(), &amount())
                .await,
            Err(ClaimError::Busy)
        ));
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        release.send(()).unwrap();
        // Capacity is released only after the detached writer has closed its lock.
        let permit = tokio::time::timeout(std::time::Duration::from_secs(2), store.slots.acquire())
            .await
            .unwrap()
            .unwrap();
        drop(permit);
        allow_resubmission(&store.directory.join("recipient.json"));
        assert!(node.sent.lock().unwrap().is_empty());
        assert_eq!(
            other_process
                .claim(node.as_ref(), "recipient", &amount(), &amount())
                .await
                .unwrap(),
            "deploy1"
        );
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]]);
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn submit_waits_for_journal_sync_completion() {
        let directory = Directory::new();
        let mut store = directory.store("network").await;
        let (gate, release) = IoGate::new();
        store.save_gate = Some(gate.clone());
        let node = FakeNode::new();
        let value = amount();
        let claim = store.claim(&node, "recipient", &value, &value);
        let check = async {
            gate.entered.notified().await;
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            assert!(node.sent.lock().unwrap().is_empty());
            release.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(claim, check);
        assert_eq!(result.unwrap(), "deploy1");
        let saved: Reservation =
            serde_json::from_slice(&fs::read(store.directory.join("recipient.json")).unwrap())
                .unwrap();
        assert_eq!(*node.sent.lock().unwrap(), vec![saved.signed]);
    }
    #[tokio::test]
    async fn directory_sync_failure_after_rename_retries_only_the_saved_deploy() {
        let directory = Directory::new();
        let mut store = directory.store("network").await;
        store.fail_directory_sync = true;
        let value = amount();
        let node = FakeNode::new();

        let first = store.claim(&node, "recipient", &value, &value).await;
        assert!(matches!(
            first,
            Err(ClaimError::Unavailable(ref error))
                if error.to_string().contains("Injected claim directory sync failure")
        ));
        assert!(node.sent.lock().unwrap().is_empty());
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        // The rename succeeded without a successful directory sync.
        let path = store.directory.join("recipient.json");
        assert!(!store.directory.join("recipient.tmp").exists());
        let saved_bytes = fs::read(&path).unwrap();
        let saved: Reservation = serde_json::from_slice(&saved_bytes).unwrap();
        assert_eq!(saved.deploy_id, "deploy1");
        assert_eq!(saved.signed, vec![1]);

        // Retry through the same store to exercise request recovery without
        // the directory sync that reopening the store would perform.
        allow_resubmission(&path);
        let retry = store.claim(&node, "recipient", &value, &value).await;
        assert!(matches!(
            retry,
            Err(ClaimError::Unavailable(ref error))
                if error.to_string().contains("Injected claim directory sync failure")
        ));
        assert!(node.sent.lock().unwrap().is_empty());
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        let retry_saved: Reservation = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(retry_saved.deploy_id, saved.deploy_id);
        assert_eq!(retry_saved.signed, saved.signed);
        assert!(retry_saved.retry_at > Some(SystemTime::now()));

        store.fail_directory_sync = false;
        allow_resubmission(&path);
        assert_eq!(
            store
                .claim(&node, "recipient", &value, &value)
                .await
                .unwrap(),
            saved.deploy_id
        );
        assert_eq!(*node.sent.lock().unwrap(), vec![saved.signed]);
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        let submitted: Reservation = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(submitted.deploy_id, saved.deploy_id);
        assert_eq!(submitted.reserved_at, saved.reserved_at);
    }

    #[tokio::test]
    async fn replacement_write_failure_preserves_previous_journal() {
        let directory = Directory::new();
        let store = directory.store("network").await;
        let node = FakeNode::new();
        store
            .claim(&node, "recipient", &amount(), &amount())
            .await
            .unwrap();
        let path = store.directory.join("recipient.json");
        let original = fs::read(&path).unwrap();
        *node.state.lock().unwrap() = "Expired".into();
        fs::create_dir(store.directory.join("recipient.tmp")).unwrap();
        assert!(store
            .claim(&node, "recipient", &amount(), &amount())
            .await
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]]);
    }

    fn rewrite_reserved_at(path: &Path, reserved_at: SystemTime) -> Vec<u8> {
        let mut entry: JournalEntry = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        match &mut entry {
            JournalEntry::PossiblySubmitted(reservation) => {
                reservation.reserved_at = Some(reserved_at)
            }
            JournalEntry::Refused { refused, .. } => refused.reserved_at = Some(reserved_at),
        }
        let bytes = serde_json::to_vec(&entry).unwrap();
        fs::write(path, &bytes).unwrap();
        bytes
    }

    #[tokio::test]
    async fn legacy_journal_age_comes_from_file_time_and_never_releases() {
        let directory = Directory::new();
        let node = FakeNode::new();
        let value = amount();
        let path = directory
            .store("network")
            .await
            .directory
            .join("recipient.json");
        // A journal written before `reserved_at` existed.
        let signed = node.prepare("recipient").await.unwrap();
        let legacy = serde_json::json!({
            "amount": value.to_string(),
            "deploy_id": "deploy1",
            "signed": signed,
        });
        let legacy_bytes = serde_json::to_vec(&legacy).unwrap();
        fs::write(&path, &legacy_bytes).unwrap();
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(7200))
            .unwrap();

        let alerts = Arc::new(TestAlerts::default());
        let metrics = Arc::new(Metrics::new());
        let mut store = directory.store("network").await;
        observe(&mut store, &alerts, &metrics, Duration::from_secs(60));

        assert_eq!(
            store
                .claim(&node, "recipient", &value, &value)
                .await
                .unwrap(),
            "deploy1"
        );
        // The legacy reservation was replayed, not replaced.
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]]);
        let saved: Reservation = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.deploy_id, "deploy1");
        assert_eq!(saved.signed, vec![1]);
        assert!(saved.retry_at > Some(SystemTime::now()));

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.pending_claim_observations_total, 1);
        assert_eq!(snapshot.overdue_pending_claim_observations_total, 1);
        assert!(snapshot.pending_claim_age_seconds >= 7000);
        let calls = alerts.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "deploy1");
        assert!(calls[0].1.as_secs() >= 7000);
    }

    #[tokio::test]
    async fn legacy_refusal_with_pre_epoch_file_time_can_be_replayed() {
        let directory = Directory::new();
        let node = FakeNode::new();
        let value = amount();
        let store = directory.store("network").await;
        let path = store.directory.join("recipient.json");
        let signed = node.prepare("recipient").await.unwrap();
        let legacy = serde_json::json!({
            "refused": {"amount": value.to_string(), "deploy_id": "deploy1", "signed": signed},
            "refresh": null,
        });
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH - Duration::from_secs(60))
            .unwrap();

        assert_eq!(
            store
                .claim(&node, "recipient", &value, &value)
                .await
                .unwrap(),
            "deploy1"
        );
        let reservation: Reservation = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(reservation.reserved_at, Some(SystemTime::UNIX_EPOCH));
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]]);
    }

    #[tokio::test]
    async fn reservation_age_survives_retries_and_restarts() {
        let directory = Directory::new();
        let node = FakeNode::new();
        node.unknown.store(true, Ordering::SeqCst);
        let value = amount();
        let store = directory.store("network").await;
        assert!(matches!(
            store
                .claim(&node, "recipient", &value, &value)
                .await,
            Err(ClaimError::Submission { deploy_id, .. }) if deploy_id == "deploy1"
        ));
        let path = store.directory.join("recipient.json");
        let first: Reservation = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(first.reserved_at.is_some());

        // Advance elapsed time without sleeping so the persisted age is observable.
        let older = SystemTime::now() - Duration::from_secs(3600);
        rewrite_reserved_at(&path, older);
        allow_resubmission(&path);
        node.unknown.store(false, Ordering::SeqCst);

        let alerts = Arc::new(TestAlerts::default());
        let metrics = Arc::new(Metrics::new());
        let mut reopened = directory.store("network").await;
        observe(&mut reopened, &alerts, &metrics, Duration::from_secs(60));
        assert_eq!(
            reopened
                .claim(&node, "recipient", &value, &value)
                .await
                .unwrap(),
            "deploy1"
        );
        let retried: Reservation = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(retried.reserved_at, Some(older));

        let mut restarted = directory.store("network").await;
        observe(&mut restarted, &alerts, &metrics, Duration::from_secs(60));
        assert!(matches!(
            restarted.claim(&node, "recipient", &value, &value).await,
            Err(ClaimError::RetryDeferred { deploy_id, .. }) if deploy_id == "deploy1"
        ));
        let restarted_reservation: Reservation =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(restarted_reservation.reserved_at, Some(older));

        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]; 2]);
        assert_eq!(alerts.calls.lock().unwrap().len(), 2);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.pending_claim_observations_total, 2);
        assert_eq!(snapshot.overdue_pending_claim_observations_total, 2);
        assert!(snapshot.pending_claim_max_age_seconds >= 3500);
    }

    #[tokio::test]
    async fn elapsed_age_alone_never_releases_a_pending_reservation() {
        let directory = Directory::new();
        let node = FakeNode::new();
        let value = amount();
        let store = directory.store("network").await;
        assert_eq!(
            store
                .claim(&node, "recipient", &value, &value)
                .await
                .unwrap(),
            "deploy1"
        );
        let path = store.directory.join("recipient.json");
        // Far beyond any configured threshold; only node status can release it.
        let journal_bytes = rewrite_reserved_at(&path, SystemTime::UNIX_EPOCH);

        let alerts = Arc::new(TestAlerts::default());
        let metrics = Arc::new(Metrics::new());
        let mut reopened = directory.store("network").await;
        observe(&mut reopened, &alerts, &metrics, Duration::from_secs(1));
        assert!(matches!(
            reopened.claim(&node, "recipient", &value, &value).await,
            Err(ClaimError::RetryDeferred { deploy_id, .. }) if deploy_id == "deploy1"
        ));

        assert_eq!(fs::read(&path).unwrap(), journal_bytes);
        assert_eq!(node.prepared.load(Ordering::SeqCst), 1);
        assert_eq!(*node.sent.lock().unwrap(), vec![vec![1]]);
        assert_eq!(alerts.calls.lock().unwrap().len(), 1);
        assert_eq!(
            metrics.snapshot().overdue_pending_claim_observations_total,
            1
        );
    }

    #[tokio::test]
    async fn terminal_failures_are_counted_as_deploy_failures() {
        let directory = Directory::new();
        let node = FakeNode::new();
        let metrics = Arc::new(Metrics::new());
        let mut store = directory.store("network").await;
        store.metrics = metrics.clone();
        store
            .claim(&node, "recipient", &amount(), &amount())
            .await
            .unwrap();
        *node.state.lock().unwrap() = "Failed".into();
        assert_eq!(
            store
                .claim(&node, "recipient", &amount(), &amount())
                .await
                .unwrap(),
            "deploy2"
        );
        assert_eq!(metrics.snapshot().deploy_failures_total, 1);
    }
}
