use crate::config::AppConfig;
use crate::services::alerts::{AlertEvent, AlertKind, AlertService};
use crate::services::metrics::Metrics;
use crate::utils::{choose_random_node, NodeSocket};
use anyhow::{Context, Result};
use f1r3fly_models::rust::casper::protocol::casper_message::DeployData;
use node_cli::f1r3fly_api::{DeployFinalizationStatus, NodeStatus};
use node_cli::vault::build_transfer_rholang;
use node_cli::{DeployAdmissionReason, DeployOptions, Endpoint, F1r3flyApi, NodeHttp, SigningKey};
use prost::Message as _;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, warn};

const PUBLIC_BALANCE_TIMEOUT: Duration = Duration::from_secs(3);
/// Leave the route time to return the latest verdict even if a retry or
/// the observer's execution report stalls.
pub(crate) const DEPLOY_POLL_BUDGET: Duration = Duration::from_secs(6);

pub struct NodeCliService {
    config: AppConfig,
    /// The validator inventory captured when the service starts.
    node_sockets: Vec<NodeSocket>,
    observer: NodeHttp,
    /// Read-only gRPC client for balance queries; shares one channel.
    observer_grpc: F1r3flyApi,
    /// One gRPC client per distinct validator endpoint; clones share channels.
    validator_apis: HashMap<String, F1r3flyApi>,
    queues: Vec<Endpoint>,
    status_client: reqwest::Client,
    readiness_client: reqwest::Client,
    /// Terminal deploy verdicts, answerable without another upstream lookup.
    deploy_cache: std::sync::Mutex<DeployStatusCache>,
    /// One shared lookup per deploy ID while it is in flight.
    deploy_flights: std::sync::Mutex<HashMap<String, DeployFlight>>,
    alerts: Arc<AlertService>,
    metrics: Arc<Metrics>,
}

/// Stable names used by the queue on its public API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueCause {
    Validator,
    ValidatorIdle,
    Shard,
    Storage,
    DeployerShare,
}

impl QueueCause {
    pub(crate) fn from_refusal(error: &node_cli::Error) -> Option<Self> {
        use node_cli::QueueCongestion;
        match error {
            node_cli::Error::DeployAdmissionRefused {
                reason: DeployAdmissionReason::DeployerShareFull,
                ..
            } => Some(Self::DeployerShare),
            node_cli::Error::DeployAdmissionRefused {
                reason: DeployAdmissionReason::QueueFull,
                congestion: Some(cause),
                ..
            } => match cause {
                QueueCongestion::Validator => Some(Self::Validator),
                QueueCongestion::ValidatorIdle => Some(Self::ValidatorIdle),
                QueueCongestion::Shard => Some(Self::Shard),
                QueueCongestion::Storage => Some(Self::Storage),
                _ => None,
            },
            _ => None,
        }
    }
}

/// Attached to the reported error only when every endpoint either refused
/// explicitly or was skipped before sending. Recovery considers every refusal,
/// even when the API reports a different validator's higher-priority reason.
#[derive(Debug, Default)]
pub(crate) struct ConfirmedRefusals {
    pub fresh_cause: Option<QueueCause>,
    pub wait: Duration,
    pub expired: bool,
}

impl ConfirmedRefusals {
    pub fn record(&mut self, error: &node_cli::Error) {
        if let node_cli::Error::DeployAdmissionRefused {
            reason,
            retry_after,
            ..
        } = error
        {
            self.expired |= *reason == DeployAdmissionReason::Expired;
            self.wait = self.wait.max(retry_after.unwrap_or_default());
            if let Some(cause) =
                QueueCause::from_refusal(error).filter(|c| *c != QueueCause::DeployerShare)
            {
                self.fresh_cause.get_or_insert(cause);
            }
        }
    }
}

impl std::fmt::Display for ConfirmedRefusals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("No endpoint accepted this submission attempt")
    }
}

/// Every validator failed verification before submission on this attempt.
/// A journaled deploy may have reached a validator on an earlier attempt.
#[derive(Debug)]
pub(crate) struct NotSubmitted(anyhow::Error);

impl NotSubmitted {
    pub(crate) fn new(cause: anyhow::Error) -> Self {
        Self(cause)
    }
}

impl std::fmt::Display for NotSubmitted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "No validator accepted the deploy for submission: {:#}",
            self.0
        )
    }
}

impl std::error::Error for NotSubmitted {}

// Prefer the validator used during preparation. Keep its chain/protocol identity
// as well, so a retired endpoint can be replaced without signing a new deploy.
#[derive(serde::Serialize, serde::Deserialize)]
struct PreparedTransfer {
    signed: Vec<u8>,
    endpoint: String,
    #[serde(default)]
    compatibility: Option<TransferCompatibility>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct TransferCompatibility {
    network_id: String,
    shard_id: String,
    api_version: String,
    native_token_decimals: u32,
}

impl TransferCompatibility {
    fn from_status(status: &NodeStatus) -> Result<Self> {
        anyhow::ensure!(
            !status.network_id.is_empty() && !status.shard_id.trim().is_empty(),
            "Missing node network or shard identity"
        );
        Ok(Self {
            network_id: status.network_id.clone(),
            shard_id: status.shard_id.clone(),
            api_version: status
                .version
                .get("api")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .context("Missing node API version")?
                .into(),
            native_token_decimals: status
                .native_token_decimals
                .context("Missing native token decimals")?,
        })
    }

    fn validate_validator(&self, status: &NodeStatus) -> Result<()> {
        let actual = Self::from_status(status)?;
        anyhow::ensure!(
            actual.network_id == self.network_id
                && actual.shard_id == self.shard_id
                && actual.api_version == self.api_version
                && actual.native_token_decimals == self.native_token_decimals,
            "Validator has incompatible network, shard, API version or token decimals"
        );
        anyhow::ensure!(
            status.is_ready == Some(true)
                && status.is_validator == Some(true)
                && status.is_read_only == Some(false),
            "Validator is not ready for submissions"
        );
        Ok(())
    }
}

async fn read_node_status(
    client: &reqwest::Client,
    host: &str,
    http_port: u16,
) -> Result<NodeStatus> {
    let endpoint = Endpoint::parse(&format!("http://{host}:{http_port}"))?;
    read_endpoint_status(client, &endpoint).await
}

async fn read_endpoint_status(client: &reqwest::Client, endpoint: &Endpoint) -> Result<NodeStatus> {
    // A redirect could supply a different node's identity.
    let response = client.get(format!("{endpoint}/api/status")).send().await?;
    anyhow::ensure!(
        response.status().is_success(),
        "Node status at {endpoint} returned HTTP {}",
        response.status()
    );
    response.json().await.context("Invalid node status")
}

/// The node bounds deploy reconciliation by the citability horizon
/// (`maxParentDepth`) plus its merge floor-distance allowance. This mirrors
/// `MAX_FLOOR_DISTANCE_BLOCKS` in f1r3node-rust
/// (`casper/src/rust/util/rholang/interpreter_util.rs`). A larger value can
/// only delay release; a smaller value weakens this independent check without
/// bypassing the node's own bound.
const MAX_FLOOR_DISTANCE_BLOCKS: i64 = 256;

/// A deploy-finalization answer from the observer's reconciled endpoint. The
/// basis names the finalized floor a never-observed verdict was judged against.
#[derive(Debug, Clone, serde::Deserialize)]
struct ReconciledFinalizationStatus {
    state: String,
    #[serde(default)]
    rejection_count: u32,
    #[serde(default)]
    latest_block_hash: Option<String>,
    #[serde(default)]
    basis_block_hash: Option<String>,
    #[serde(default)]
    basis_block_height: Option<i64>,
    #[serde(default)]
    detail: Option<String>,
}

impl ReconciledFinalizationStatus {
    fn into_parts(self) -> (DeployFinalizationStatus, Option<String>, Option<i64>) {
        (
            DeployFinalizationStatus {
                state: self.state,
                rejection_count: self.rejection_count,
                latest_block_hash: self.latest_block_hash,
                queue_state: None,
                detail: self.detail,
            },
            self.basis_block_hash,
            self.basis_block_height,
        )
    }
}

/// The observer identity and chain parameters used to reconcile a saved claim.
#[derive(Debug, serde::Deserialize)]
struct ReconciliationChainStatus {
    #[serde(rename = "networkId")]
    network_id: String,
    #[serde(rename = "shardId")]
    shard_id: String,
    #[serde(rename = "deployLifespan", default)]
    deploy_lifespan: Option<i64>,
    #[serde(rename = "maxParentDepth", default)]
    max_parent_depth: Option<i64>,
    #[serde(rename = "lastFinalizedBlockNumber", default)]
    last_finalized_block_number: Option<i64>,
}

/// Encode the persisted signed deploy as the node's own deploy request. The
/// node verifies these exact signed fields before it reconciles a signature it
/// has never observed.
fn observer_deploy(signed: &[u8]) -> Result<(DeployData, serde_json::Value)> {
    let proto = f1r3fly_models::casper::DeployDataProto::decode(signed)
        .context("Invalid stored deploy protobuf")?;
    let signed = DeployData::from_proto(proto)
        .map_err(|error| anyhow::anyhow!("Invalid stored deploy: {error}"))?;
    let request = f1r3fly_models::rust::deploy_request::DeployRequest::from_signed(&signed);
    let body = serde_json::to_value(request).context("Unable to encode observer deploy request")?;
    Ok((signed.data, body))
}

/// The node's strict expiry boundary: the saved deploy's post-validity
/// carrier, the merge floor-distance allowance and the citability horizon.
/// `None` means unlimited contestability or missing chain parameters, which
/// can never prove expiry.
fn expiry_bound(valid_after: i64, deploy_lifespan: i64, max_parent_depth: i64) -> Option<i64> {
    if deploy_lifespan < 0 || max_parent_depth < 0 || max_parent_depth == i64::from(i32::MAX) {
        return None;
    }
    Some(
        valid_after
            .saturating_add(deploy_lifespan)
            .saturating_add(max_parent_depth)
            .saturating_add(MAX_FLOOR_DISTANCE_BLOCKS),
    )
}

fn is_block_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn transfer_deploy_options(configured_limit: i64, status: NodeStatus) -> Result<DeployOptions> {
    let phlo_limit = match status.max_phlo_limit {
        Some(cap) => {
            anyhow::ensure!(cap > 0, "Validator reported a nonpositive maxPhloLimit");
            configured_limit.min(cap)
        }
        None => configured_limit,
    };
    Ok(DeployOptions {
        phlo_limit: u64::try_from(phlo_limit)?,
        phlo_price: status.min_phlo_price,
        ..DeployOptions::default()
    })
}

/// Deploy status enriched with the node's `/api/deploy/{id}` detail so callers
/// can surface a `systemDeployError` (e.g. insufficient funds) that the
/// finalization endpoint alone does not report.
#[derive(Clone)]
pub struct DeployInfo {
    pub finalization: DeployFinalizationStatus,
    pub system_deploy_error: Option<String>,
    pub errored: bool,
    pub detail_known: bool,
}

/// Terminal deploy statuses never change, so a bounded cache answers repeat
/// polls without another upstream lookup.
const DEPLOY_STATUS_CACHE_CAPACITY: usize = 1024;
/// In-flight lookups are shared per deploy ID. The cap bounds entries left
/// behind by cancelled requests.
const DEPLOY_FLIGHTS_CAPACITY: usize = 1024;

/// The shareable result of one lookup. `anyhow::Error` is not `Clone`, so a
/// failure is shared by its rendered message.
type DeployFlightResult = Result<DeployInfo, String>;
type DeployFlight = Arc<tokio::sync::Mutex<Option<DeployFlightResult>>>;

#[derive(Default)]
struct DeployStatusCache {
    entries: HashMap<String, DeployInfo>,
    order: VecDeque<String>,
}

fn shared_deploy_result(result: &DeployFlightResult) -> Result<DeployInfo> {
    match result {
        Ok(info) => Ok(info.clone()),
        Err(error) => Err(anyhow::anyhow!("{error}")),
    }
}

/// Cache only verdicts the observer can no longer change. A queue-local
/// `Rejected` is excluded: another validator may still accept the deploy.
fn cacheable_terminal(status: &DeployFinalizationStatus) -> bool {
    matches!(status.state.as_str(), "Finalized" | "Failed" | "Expired")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueCheck {
    PublicStatus,
    RejectionsOnly,
}

/// The observer's `/api/deploy/{id}` detail. `known` is false when the read
/// failed or the deploy had no detail, so a terminal verdict without confirmed
/// execution detail is not cached.
#[derive(Default)]
struct DeployDetail {
    system_deploy_error: Option<String>,
    errored: bool,
    known: bool,
}

impl NodeCliService {
    /// Build the service once per process. The observer endpoint, the client
    /// pools and the validator inventory are captured here; later changes to
    /// `config` do not affect them.
    pub fn new(
        config: AppConfig,
        alerts: Arc<AlertService>,
        metrics: Arc<Metrics>,
    ) -> Result<Self> {
        let endpoint = Endpoint::parse(&format!(
            "http://{}:{}",
            config.observer_host, config.observer_http_port
        ))?;
        let status_client = reqwest::Client::builder()
            .connect_timeout(endpoint.connect_timeout())
            .timeout(endpoint.request_timeout())
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let observer = NodeHttp::new(endpoint)?;
        let observer_grpc_host = config
            .observer_grpc_host
            .as_deref()
            .unwrap_or(&config.observer_host);
        let observer_grpc = F1r3flyApi::new(Endpoint::parse(&format!(
            "http://{observer_grpc_host}:{}",
            config.observer_grpc_port
        ))?)?
        .with_exploratory_retry_budget(Duration::from_secs(config.exploratory_retry_budget_sec));
        let mut validator_apis = HashMap::new();
        for node in &config.node_sockets {
            let grpc_endpoint = format!("http://{}:{}", node.host, node.grpc_port);
            // A bad inventory entry must not keep the remaining validators down.
            match Endpoint::parse(&grpc_endpoint).and_then(F1r3flyApi::new) {
                Ok(api) => {
                    validator_apis.insert(grpc_endpoint, api);
                }
                Err(error) => {
                    warn!(%grpc_endpoint, %error, "Cannot initialize validator gRPC client")
                }
            }
        }
        let readiness_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()?;
        let queue_endpoints = config
            .node_sockets
            .iter()
            .map(|node| (&node.host, node.http_port))
            .filter(|(host, port)| {
                **host != config.observer_host || *port != config.observer_http_port
            })
            .collect::<std::collections::BTreeSet<_>>();
        let mut queues = Vec::new();
        for (host, port) in queue_endpoints {
            // Queue probes are best effort. A bad queue must not hide the observer's verdict.
            match Endpoint::parse(&format!("http://{host}:{port}")) {
                Ok(queue) => queues.push(queue),
                Err(error) => warn!(%host, %port, %error, "Cannot initialize queue status client"),
            }
        }
        let node_sockets = config.node_sockets.clone();
        Ok(Self {
            config,
            node_sockets,
            observer,
            observer_grpc,
            validator_apis,
            queues,
            status_client,
            readiness_client,
            deploy_cache: std::sync::Mutex::new(DeployStatusCache::default()),
            deploy_flights: std::sync::Mutex::new(HashMap::new()),
            alerts,
            metrics,
        })
    }

    async fn finalization_status(&self, id: &str) -> Result<DeployFinalizationStatus> {
        self.observer
            .deploy_finalization_status(id)
            .await?
            .ok_or_else(|| self.missing_finalization_status())
    }

    fn missing_finalization_status(&self) -> anyhow::Error {
        anyhow::anyhow!(
            "Observer {}:{} does not serve /api/deploy-finalization-status/{{id}} (HTTP 404); configure an observer that supports this endpoint",
            self.config.observer_host,
            self.config.observer_http_port
        )
    }

    /// Reuse the bounded rejection probes when the observer has no inclusion.
    /// A validator can supply a finality hint for the UI, never a claim verdict.
    async fn queue_status(&self, id: &str, check: QueueCheck) -> Option<DeployFinalizationStatus> {
        let mut queues = self.queues.iter();
        let mut probes = tokio::task::JoinSet::new();
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut rejection = None;
            let mut finalized: Option<(Endpoint, DeployFinalizationStatus)> = None;
            loop {
                while probes.len() < 4 {
                    let Some(queue) = queues.next().cloned() else {
                        break;
                    };
                    let client = self.status_client.clone();
                    let url = format!("{queue}/api/deploy-finalization-status/{id}");
                    probes.spawn(async move {
                        let response = client
                            .get(url)
                            .timeout(Duration::from_secs(1))
                            .send()
                            .await
                            .ok()?;
                        if !response.status().is_success() {
                            return None;
                        }
                        let status = response.json::<DeployFinalizationStatus>().await.ok()?;
                        Some((queue, status))
                    });
                }
                let Some(answer) = probes.join_next().await else {
                    break;
                };
                let Ok(Some((queue, status))) = answer else {
                    continue;
                };
                match status.state.as_str() {
                    "Rejected" if check == QueueCheck::RejectionsOnly => return Some(status),
                    "Rejected" => rejection = Some(status),
                    _ if check == QueueCheck::RejectionsOnly => continue,
                    "Finalized" => {
                        let hash = status.latest_block_hash.as_deref()?;
                        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                            return None;
                        }
                        if finalized.as_ref().is_some_and(|(_, prev)| {
                            prev.latest_block_hash != status.latest_block_hash
                        }) {
                            return None;
                        }
                        finalized = Some((queue, status));
                    }
                    // Do not pick a winner among conflicting canonical reports.
                    "Failed" | "Expired" => return None,
                    _ => {}
                }
            }
            let Some((queue, status)) = finalized else {
                return rejection;
            };
            let (observer, validator) = tokio::try_join!(
                read_endpoint_status(&self.status_client, self.observer.endpoint()),
                read_endpoint_status(&self.status_client, &queue),
            )
            .ok()?;
            if self
                .config
                .expected_shard_id
                .as_ref()
                .is_some_and(|expected| *expected != observer.shard_id)
            {
                return None;
            }
            TransferCompatibility::from_status(&observer)
                .ok()?
                .validate_validator(&validator)
                .ok()?;
            Some(status)
        })
        .await
        .ok()
        .flatten()
    }

    async fn prepare_transfer(&self, to_address: &str) -> Result<Vec<u8>> {
        let private_key_hex = self
            .config
            .private_key
            .as_ref()
            .context("Missing signing key")?
            .expose();
        let node = match choose_random_node(&self.readiness_client, &self.node_sockets).await {
            Ok(node) => node,
            Err(e) => {
                self.alerts.notify(
                    AlertEvent::new(AlertKind::NoReachableNodes, e.to_string())
                        .with_context("nodes", self.config.node_hosts_display.as_ref()),
                );
                return Err(e);
            }
        };

        let key = SigningKey::from_hex(private_key_hex)?;
        let endpoint = format!("http://{}:{}", node.host, node.grpc_port);
        let api = self
            .validator_apis
            .get(&endpoint)
            .with_context(|| format!("No validator gRPC client for {endpoint}"))?
            .clone();
        let status = read_node_status(&self.status_client, &node.host, node.http_port).await?;
        let decimals = status
            .native_token_decimals
            .context("Missing native token decimals")?;
        anyhow::ensure!(
            decimals == self.config.native_token_decimals,
            "Configured decimals do not match node runtime"
        );
        let compatibility = TransferCompatibility::from_status(&status)?;
        anyhow::ensure!(
            self.config
                .expected_shard_id
                .as_ref()
                .is_none_or(|pin| pin == &compatibility.shard_id),
            "Validator shard does not match FAUCET_SHARD_ID"
        );
        let public_key =
            node_cli::utils::CryptoUtils::serialize_public_key(&key.public_key(), false);
        let from_address = node_cli::utils::CryptoUtils::generate_vault_address(&public_key)?;
        let rholang =
            build_transfer_rholang(&from_address, to_address, &self.config.faucet_amount)?;
        let options = transfer_deploy_options(self.config.deploy_phlo_limit, status)?;
        let signed = api
            .with_shard_id(compatibility.shard_id.clone())
            .prepare(&rholang, &options)
            .await?
            .sign(key.secret_key());
        Ok(serde_json::to_vec(&PreparedTransfer {
            signed: signed.to_bytes(),
            endpoint,
            compatibility: Some(compatibility),
        })?)
    }

    async fn submit_prepared(
        &self,
        prepared: &PreparedTransfer,
        deploy: &node_cli::SignedDeploy,
    ) -> Result<()> {
        let legacy_identity;
        let compatibility = match &prepared.compatibility {
            Some(compatibility) => compatibility,
            None => {
                // Legacy journals lack a saved identity snapshot, and their deploys
                // use the default shard. The observer supplies the identity for
                // resubmission only. Releasing a reservation after a terminal
                // verdict requires the saved snapshot or operator recovery.
                let status = read_node_status(
                    &self.status_client,
                    &self.config.observer_host,
                    self.config.observer_http_port,
                )
                .await
                .context("Invalid observer status for legacy claim recovery")?;
                legacy_identity = TransferCompatibility::from_status(&status)?;
                anyhow::ensure!(
                    legacy_identity.shard_id == node_cli::deploy::DEFAULT_SHARD_ID,
                    "Observer shard does not match the legacy signed deploy shard"
                );
                &legacy_identity
            }
        };
        // The journal stores only a gRPC address. Its HTTP port must come from
        // the startup inventory, just like the ports for replacement validators.
        let validators = self
            .node_sockets
            .iter()
            .map(|node| (format!("http://{}:{}", node.host, node.grpc_port), node));
        let original: Option<(String, &NodeSocket)> = validators
            .clone()
            .find(|(endpoint, _)| endpoint == &prepared.endpoint);
        let replacements = validators.filter(|(endpoint, _)| endpoint != &prepared.endpoint);
        let mut validation_error = None;
        let mut confirmed = Some(ConfirmedRefusals::default());
        let mut temporary_refusal = None;
        let mut permanent_refusal = None;
        let mut unknown = None;
        for (endpoint, node) in original.into_iter().chain(replacements) {
            let checked_api = async {
                anyhow::ensure!(
                    !self.node_sockets.iter().any(|other| {
                        other.host == node.host
                            && other.grpc_port == node.grpc_port
                            && other.http_port != node.http_port
                    }),
                    "Conflicting HTTP ports configured for {endpoint}"
                );
                let status =
                    read_node_status(&self.status_client, &node.host, node.http_port).await?;
                compatibility.validate_validator(&status)?;
                self.validator_apis
                    .get(&endpoint)
                    .ok_or_else(|| anyhow::anyhow!("No validator gRPC client for {endpoint}"))
            }
            .await;
            let api = match checked_api {
                Ok(api) => api,
                Err(error) => {
                    warn!(%endpoint, %error, deploy_id = %deploy.id(),
                        "Validator could not be verified");
                    validation_error.get_or_insert(error);
                    continue;
                }
            };
            let error = match api.submit(deploy).await {
                Ok(_) => return Ok(()),
                Err(error) => error,
            };
            warn!(%endpoint, %error, deploy_id = %deploy.id(),
                "Validator did not confirm the saved deploy");
            // Keep the most consequential verdict rather than the first, so the
            // configured order cannot turn a deploy that needs attention into a
            // temporary refusal, or hide a lost reply behind a refusal.
            match &error {
                node_cli::Error::DeployAdmissionRefused { reason, .. } => {
                    if let Some(summary) = &mut confirmed {
                        summary.record(&error);
                    }
                    let refusal = if temporary_admission_refusal(*reason) {
                        &mut temporary_refusal
                    } else {
                        &mut permanent_refusal
                    };
                    refusal.get_or_insert(error.into());
                }
                node_cli::Error::NodeRejected { message, .. } if !message.trim().is_empty() => {
                    confirmed = None;
                    permanent_refusal.get_or_insert(error.into());
                }
                _ => {
                    confirmed = None;
                    unknown.get_or_insert(error.into());
                }
            }
        }
        // A refusal at one validator cannot resolve another validator's lost reply,
        // and a permanent refusal matters more than a temporary one.
        let error = unknown
            .or(permanent_refusal)
            .or(temporary_refusal)
            .or_else(|| validation_error.map(|error| anyhow::Error::new(NotSubmitted::new(error))))
            .unwrap_or_else(|| {
                anyhow::Error::new(NotSubmitted::new(anyhow::anyhow!(
                    "No configured validators"
                )))
            })
            .context("No compatible validator confirmed the saved deploy");
        Err(match confirmed {
            Some(summary) => error.context(summary),
            None => error,
        })
    }

    pub async fn get_balance(&self, address: &str) -> Result<String> {
        self.read_balance(address, &self.observer_grpc, grpc_balance_unavailable)
            .await
    }

    pub async fn get_public_balance(&self, address: &str) -> Result<String> {
        let grpc = self
            .observer_grpc
            .clone()
            .with_exploratory_retry_budget(Duration::ZERO);
        tokio::time::timeout(
            PUBLIC_BALANCE_TIMEOUT,
            self.read_balance(address, &grpc, |error| {
                // HTTP balance reads share the same Observer execution capacity.
                matches!(error, node_cli::Error::Grpc { status, .. }
                    if status.code() == tonic::Code::Unimplemented)
            }),
        )
        .await
        .context("Observer public balance query timed out")?
    }

    async fn read_balance(
        &self,
        address: &str,
        grpc: &F1r3flyApi,
        use_http_fallback: fn(&node_cli::Error) -> bool,
    ) -> Result<String> {
        let rholang_query = build_balance_query(address)?;
        match grpc.exploratory_deploy(&rholang_query, None, false).await {
            Ok(result) => Ok(result.value()?.as_amount()?.to_string()),
            Err(error) if use_http_fallback(&error) => {
                warn!(%error, "Observer gRPC balance unavailable, reading finalized balance over HTTP");
                let balance = self
                    .observer
                    .balance(address, None)
                    .await
                    .context("Observer HTTP balance fallback failed")?;
                anyhow::ensure!(
                    balance.address == address,
                    "Observer returned another address"
                );
                anyhow::ensure!(
                    !balance.block.hash.is_empty() && balance.block.number >= 0,
                    "Observer returned invalid finalized block metadata"
                );
                Ok(balance.dust.to_string())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Return the deploy status, sharing one upstream lookup between
    /// concurrent requests for the same ID and caching terminal verdicts.
    pub async fn get_deploy_info(&self, id: String) -> Result<DeployInfo> {
        if let Some(cached) = self.cached_deploy_info(&id) {
            return Ok(cached);
        }
        let flight = self.deploy_flight(&id);
        let mut state = flight.lock().await;
        if let Some(result) = state.as_ref() {
            return shared_deploy_result(result);
        }
        // A lookup that finished while this task waited for the flight may
        // have cached a terminal verdict.
        if let Some(cached) = self.cached_deploy_info(&id) {
            return Ok(cached);
        }
        let result = self.poll_deploy_info(&id).await;
        *state = Some(result.as_ref().cloned().map_err(ToString::to_string));
        if let Ok(info) = &result {
            if info.detail_known && cacheable_terminal(&info.finalization) {
                self.cache_deploy_info(&id, info.clone());
            }
        }
        drop(state);
        self.finish_deploy_flight(&id, &flight);
        result
    }

    fn cached_deploy_info(&self, id: &str) -> Option<DeployInfo> {
        self.deploy_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .get(id)
            .cloned()
    }

    fn cache_deploy_info(&self, id: &str, info: DeployInfo) {
        let mut cache = self
            .deploy_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.entries.contains_key(id) {
            return;
        }
        while cache.entries.len() >= DEPLOY_STATUS_CACHE_CAPACITY {
            let Some(evicted) = cache.order.pop_front() else {
                break;
            };
            cache.entries.remove(&evicted);
        }
        cache.order.push_back(id.to_owned());
        cache.entries.insert(id.to_owned(), info);
    }

    fn deploy_flight(&self, id: &str) -> DeployFlight {
        let mut flights = self
            .deploy_flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if flights.len() >= DEPLOY_FLIGHTS_CAPACITY {
            // A cancelled leader leaves no waiter behind.
            flights.retain(|_, flight| Arc::strong_count(flight) > 1);
        }
        if flights.len() >= DEPLOY_FLIGHTS_CAPACITY {
            // Every flight has a waiter; run this lookup without sharing one.
            return Arc::new(tokio::sync::Mutex::new(None));
        }
        flights
            .entry(id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
            .clone()
    }

    fn finish_deploy_flight(&self, id: &str, flight: &DeployFlight) {
        let mut flights = self
            .deploy_flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if flights
            .get(id)
            .is_some_and(|current| Arc::ptr_eq(current, flight))
        {
            flights.remove(id);
        }
    }

    async fn poll_deploy_info(&self, id: &str) -> Result<DeployInfo> {
        use tokio::time::{sleep_until, timeout_at, Instant};

        let deadline = Instant::now() + DEPLOY_POLL_BUDGET;
        let max_wait = self.config.deploy_max_wait_sec;
        let check_interval = self.config.deploy_check_interval_sec;
        let mut attempts_left = (max_wait / check_interval).max(1);
        // Only the first status read is essential. The route timeout applies
        // if the observer never supplies a verdict.
        let mut lib_status = self.finalization_status(id).await?;
        loop {
            attempts_left -= 1;
            if lib_status.state == "Pending" && lib_status.latest_block_hash.is_none() {
                let probe = self.queue_status(id, QueueCheck::PublicStatus);
                if let Ok(Some(status)) = timeout_at(deadline, probe).await {
                    if status.state == "Finalized" {
                        // Only the observer can confirm execution and vault errors.
                        return Ok(DeployInfo {
                            finalization: status,
                            system_deploy_error: None,
                            errored: false,
                            detail_known: false,
                        });
                    }
                    lib_status = status;
                }
            }

            let DeployDetail {
                system_deploy_error,
                errored,
                known,
            } = timeout_at(deadline, self.fetch_deploy_error(id))
                .await
                .unwrap_or_default();

            if errored || system_deploy_error.is_some() {
                self.alert_deploy_error(id, &lib_status.state, &system_deploy_error);
            } else if lib_status.is_terminal() && lib_status.state != "Finalized" {
                self.report_deploy_failure(id, &lib_status);
            }

            let info = DeployInfo {
                finalization: lib_status,
                system_deploy_error,
                errored,
                detail_known: known,
            };

            let next_check = Instant::now() + Duration::from_secs(check_interval.into());
            if info.finalization.is_terminal() || attempts_left == 0 || next_check >= deadline {
                return Ok(info);
            }
            sleep_until(next_check).await;
            lib_status = match timeout_at(deadline, self.finalization_status(id)).await {
                Ok(Ok(status)) => status,
                Ok(Err(error)) => {
                    warn!(%id, %error, "Cannot refresh deploy status");
                    return Ok(info);
                }
                Err(_) => return Ok(info),
            };
        }
    }

    /// Ask the observer to reconcile a saved deploy. `None` means the observer
    /// does not serve the POST endpoint, so a signature-only lookup is the only
    /// option it supports.
    async fn reconciled_finalization_status(
        &self,
        client: &reqwest::Client,
        endpoint: &Endpoint,
        body: &serde_json::Value,
    ) -> Result<Option<ReconciledFinalizationStatus>> {
        let url = format!("{endpoint}/api/deploy-finalization-status");
        let response = client
            .post(&url)
            .json(body)
            .send()
            .await
            .with_context(|| format!("Observer reconciliation request to {url} failed"))?;
        if matches!(
            response.status(),
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
        ) {
            warn!(
                "FAUCET: Observer {}:{} does not serve POST /api/deploy-finalization-status; using signature-only status",
                self.config.observer_host, self.config.observer_http_port
            );
            return Ok(None);
        }
        anyhow::ensure!(
            response.status().is_success(),
            "Observer reconciliation at {url} returned HTTP {}",
            response.status()
        );
        response
            .json()
            .await
            .context("Invalid observer reconciliation status")
            .map(Some)
    }

    /// Fetch the register verdict through the same redirect-free client used
    /// to verify the observer's identity.
    async fn claim_register_status(
        &self,
        client: &reqwest::Client,
        endpoint: &Endpoint,
        id: &str,
    ) -> Result<DeployFinalizationStatus> {
        let url = format!("{endpoint}/api/deploy-finalization-status/{id}");
        let response = client
            .get(&url)
            .send()
            .await
            .with_context(|| format!("Observer finalization request to {url} failed"))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(self.missing_finalization_status());
        }
        anyhow::ensure!(
            response.status().is_success(),
            "Observer finalization status at {url} returned HTTP {}",
            response.status()
        );
        response
            .json()
            .await
            .context("Invalid observer finalization status")
    }

    async fn verified_claim_chain(
        &self,
        client: &reqwest::Client,
        endpoint: &Endpoint,
        deploy_shard: &str,
        compatibility: Option<&TransferCompatibility>,
    ) -> Result<ReconciliationChainStatus> {
        let original = compatibility
            .filter(|snapshot| !snapshot.network_id.trim().is_empty())
            .context("Saved claim is missing its original network identity")?;
        let url = format!("{endpoint}/api/status");
        let response = client
            .get(&url)
            .send()
            .await
            .with_context(|| format!("Observer status request to {url} failed"))?;
        anyhow::ensure!(
            response.status().is_success(),
            "Observer status at {url} returned HTTP {}",
            response.status()
        );
        let chain: ReconciliationChainStatus = response
            .json()
            .await
            .context("Invalid observer status for claim reconciliation")?;
        anyhow::ensure!(
            chain.network_id == original.network_id,
            "Observer network does not match the saved claim"
        );
        anyhow::ensure!(
            chain.shard_id == original.shard_id && chain.shard_id == deploy_shard,
            "Observer shard does not match the saved claim and deploy"
        );
        if let Some(expected) = &self.config.expected_shard_id {
            anyhow::ensure!(
                expected == &chain.shard_id,
                "Observer shard does not match FAUCET_SHARD_ID"
            );
        }
        Ok(chain)
    }

    /// A named basis is only evidence when the observer's own finalized tip is
    /// at or above it and the deploy's validity window has provably closed.
    /// Missing parameters, unlimited contestability and incomplete evidence all
    /// fail closed.
    fn basis_proves_expiry(
        hash: Option<&str>,
        height: Option<i64>,
        deploy: &DeployData,
        chain: &ReconciliationChainStatus,
    ) -> bool {
        let (Some(hash), Some(height)) = (hash, height) else {
            return false;
        };
        if !is_block_hash(hash) || height < 0 {
            return false;
        }
        let (Some(lifespan), Some(depth), Some(finalized)) = (
            chain.deploy_lifespan,
            chain.max_parent_depth,
            chain
                .last_finalized_block_number
                .filter(|height| *height >= 0),
        ) else {
            return false;
        };
        let Some(bound) = expiry_bound(deploy.valid_after_block_number, lifespan, depth) else {
            return false;
        };
        height <= finalized && height > bound
    }

    /// Reconcile a possibly submitted reservation with its saved signed deploy.
    /// Terminal verdicts require an observer on the original network and shard.
    async fn claim_status(
        &self,
        id: &str,
        saved: &[u8],
    ) -> Result<crate::services::claims::ClaimStatus> {
        use crate::services::claims::ClaimStatus;

        let prepared: PreparedTransfer = serde_json::from_slice(saved)?;
        let deploy = node_cli::SignedDeploy::from_bytes(&prepared.signed)?;
        anyhow::ensure!(
            deploy.id() == id,
            "Claim journal deploy ID does not match its signed bytes"
        );
        let (deploy_data, body) = observer_deploy(&prepared.signed)?;
        let endpoint = self.observer.endpoint();
        let client = &self.status_client;
        let (status, basis_hash, basis_height) = match self
            .reconciled_finalization_status(client, endpoint, &body)
            .await?
        {
            Some(status) => status.into_parts(),
            None => (
                self.claim_register_status(client, endpoint, id).await?,
                None,
                None,
            ),
        };

        if status.state == "Pending" && status.latest_block_hash.is_none() {
            if let Some(rejection) = self.queue_status(id, QueueCheck::RejectionsOnly).await {
                self.report_deploy_failure(id, &rejection);
            }
        }
        if matches!(status.state.as_str(), "Finalized" | "Failed" | "Expired") {
            let chain = self
                .verified_claim_chain(
                    client,
                    endpoint,
                    &deploy_data.shard_id,
                    prepared.compatibility.as_ref(),
                )
                .await?;
            // A register verdict has no basis. Either basis field on a
            // reconciled expiry requires the full independent proof.
            if status.state == "Expired"
                && (basis_hash.is_some() || basis_height.is_some())
                && !Self::basis_proves_expiry(
                    basis_hash.as_deref(),
                    basis_height,
                    &deploy_data,
                    &chain,
                )
            {
                return Ok(ClaimStatus::Pending);
            }
        }
        self.claim_status_from_finalization(id, status).await
    }

    async fn claim_status_from_finalization(
        &self,
        id: &str,
        status: DeployFinalizationStatus,
    ) -> Result<crate::services::claims::ClaimStatus> {
        use crate::services::claims::ClaimStatus;
        Ok(match status.state.as_str() {
            "Finalized" => {
                let block = status
                    .latest_block_hash
                    .as_ref()
                    .filter(|hash| !hash.is_empty())
                    .context("Missing finalized block hash")?;
                let detail = self.fetch_deploy_error(id).await;
                if detail.errored || detail.system_deploy_error.is_some() {
                    self.alert_deploy_error(id, &status.state, &detail.system_deploy_error);
                }
                // A vault rejection does not change canonical finality. Keep the
                // inclusion block so reconciliation still verifies the balance.
                ClaimStatus::Finalized(block.clone())
            }
            "Failed" => ClaimStatus::Failed,
            "Expired" => ClaimStatus::Expired,
            // A queue-local rejection cannot establish the outcome at another validator.
            // Nothing else reports it when the browser stops polling, so alert here
            // and leave the reservation for the recovery procedure.
            "Rejected" => {
                self.report_deploy_failure(id, &status);
                ClaimStatus::Pending
            }
            _ => ClaimStatus::Pending,
        })
    }

    /// Read `/api/deploy/{id}` and return its `systemDeployError`, `errored`
    /// flag and whether the detail was confirmed. A missing detail is not fatal
    /// for the response, but it is not a confirmed success either, so `known`
    /// stays false and the verdict is not cached.
    async fn fetch_deploy_error(&self, id: &str) -> DeployDetail {
        // The client detail type omits `transfers`. A vault can reject a
        // transfer even when the Rholang deploy itself finalized without error.
        match self.observer.get_deploy(id).await {
            Ok(Some(detail)) => {
                let (system_deploy_error, errored) = deploy_failure(&detail);
                // The observer omits transfers until it has a block report.
                // An absent report can still hide a vault rejection.
                let known = errored
                    || system_deploy_error.is_some()
                    || (detail["errored"] == false
                        && detail["transfers"].as_array().is_some_and(|transfers| {
                            transfers.iter().all(|transfer| transfer["success"] == true)
                        }));
                DeployDetail {
                    system_deploy_error,
                    errored,
                    known,
                }
            }
            Ok(None) => DeployDetail::default(),
            Err(e) => {
                warn!("FAUCET: Failed to fetch deploy detail for {}: {}", id, e);
                DeployDetail::default()
            }
        }
    }

    /// Surface a node-side `systemDeployError` as an error log and a Mattermost
    /// alert. The alert service throttles repeats of the same kind.
    fn alert_deploy_error(&self, id: &str, state: &str, system_deploy_error: &Option<String>) {
        let reason = system_deploy_error
            .clone()
            .unwrap_or_else(|| "Deploy execution errored".to_string());

        error!("FAUCET: Deploy {} failed: {}", id, reason);
        self.metrics.record_deploy_failure();
        self.alerts.notify(
            AlertEvent::new(AlertKind::DeployFailed, reason)
                .with_context("deploy_id", id)
                .with_context("state", state.to_string()),
        );
    }

    /// Raise a generic alert when finalization ends in a non-clean terminal
    /// state (`Failed`/`Expired`) and no `systemDeployError` was reported.
    fn report_deploy_failure(&self, id: &str, status: &DeployFinalizationStatus) {
        let reason = match status.state.as_str() {
            "Failed" => "Deploy execution failed".to_string(),
            "Expired" => "Deploy expired".to_string(),
            "Rejected" => status
                .detail
                .clone()
                .unwrap_or_else(|| "Deploy rejected".into()),
            other => format!("Deploy ended in state {other}"),
        };

        error!(
            "FAUCET: Deploy {} ended in state {}: {}",
            id, status.state, reason
        );
        // A queue-local rejection can be observed while the same deploy is
        // still pending elsewhere.
        if matches!(status.state.as_str(), "Failed" | "Expired") {
            self.metrics.record_deploy_failure();
        }
        self.alerts.notify(
            AlertEvent::new(AlertKind::DeployFailed, reason)
                .with_context("deploy_id", id)
                .with_context("state", status.state.clone()),
        );
    }
}

// Keep the system-vault ABI and exploratory-capacity retry behavior used by
// existing observers while decoding all integer kinds as exact uint256 amounts.
fn build_balance_query(address: &str) -> node_cli::Result<String> {
    node_cli::vault::validate_address(address)?;
    Ok(format!(
        r#"new return, rl(`rho:registry:lookup`), systemVaultCh, vaultCh, balanceCh in {{
 rl!(`rho:vault:system`, *systemVaultCh) |
 for (@(_, SystemVault) <- systemVaultCh) {{
 @SystemVault!("findOrCreate", "{address}", *vaultCh) |
 for (@either <- vaultCh) {{
 match either {{
 (true, vault) => {{
 @vault!("balance", *balanceCh) |
 for (@balance <- balanceCh) {{ return!(balance) }}
 }}
 (false, _) => return!(-1)
 }}
 }}
 }}
}}"#
    ))
}

fn grpc_balance_unavailable(error: &node_cli::Error) -> bool {
    match error {
        node_cli::Error::Transport { .. } => true,
        node_cli::Error::Grpc { status, .. } => matches!(
            status.code(),
            tonic::Code::Unavailable | tonic::Code::DeadlineExceeded | tonic::Code::Unimplemented
        ),
        _ => false,
    }
}

fn deploy_failure(detail: &serde_json::Value) -> (Option<String>, bool) {
    let errored = detail
        .get("errored")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let system_error = detail
        .get("systemDeployError")
        .and_then(|v| v.as_str())
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned);
    let transfer_error = detail
        .get("transfers")
        .and_then(|v| v.as_array())
        .and_then(|transfers| {
            transfers
                .iter()
                .find(|transfer| transfer.get("success").and_then(|v| v.as_bool()) == Some(false))
        })
        .map(|transfer| {
            transfer
                .get("failReason")
                .and_then(|v| v.as_str())
                .filter(|reason| !reason.trim().is_empty())
                .unwrap_or("Vault rejected transfer")
                .to_owned()
        });
    (system_error.or(transfer_error), errored)
}

impl crate::services::claims::ClaimNode for NodeCliService {
    async fn balance(&self, address: &str, block: Option<&str>) -> Result<String> {
        if let Some(block) = block {
            let observer = &self.observer;
            let inclusion = observer.balance(address, Some(block)).await?;
            anyhow::ensure!(
                inclusion.block.hash == block && inclusion.address == address,
                "Observer returned another inclusion block"
            );
            let current = observer.balance(address, None).await?;
            anyhow::ensure!(
                current.block.number >= inclusion.block.number && current.address == address,
                "Observer finalized balance is behind claim inclusion"
            );
            return Ok(current.dust.to_string());
        }
        self.get_balance(address).await
    }
    async fn prepare(&self, address: &str) -> Result<Vec<u8>> {
        self.prepare_transfer(address).await
    }
    fn deploy_id(&self, signed: &[u8]) -> Result<String> {
        let prepared: PreparedTransfer = serde_json::from_slice(signed)?;
        Ok(node_cli::SignedDeploy::from_bytes(&prepared.signed)?.id())
    }
    async fn submit(&self, signed: &[u8]) -> Result<()> {
        let prepared: PreparedTransfer = serde_json::from_slice(signed)?;
        let deploy = node_cli::SignedDeploy::from_bytes(&prepared.signed)?;
        self.submit_prepared(&prepared, &deploy)
            .await
            .inspect_err(|error| {
                self.metrics.record_deploy_submission_failure();
                if !matches!(
                    error.downcast_ref::<node_cli::Error>(),
                    Some(node_cli::Error::DeployAdmissionRefused { reason, .. })
                        if temporary_admission_refusal(*reason)
                ) {
                    self.alerts.notify(
                        AlertEvent::new(AlertKind::TransferDeployFailed, format!("{error:#}"))
                            .with_context("deploy_id", deploy.id()),
                    );
                }
            })?;
        Ok(())
    }
    async fn status(&self, id: &str, saved: &[u8]) -> Result<crate::services::claims::ClaimStatus> {
        self.claim_status(id, saved).await
    }
}

pub(crate) fn temporary_admission_refusal(reason: DeployAdmissionReason) -> bool {
    // This class describes HTTP availability. The cause and the durable
    // submission history separately determine which bytes can be sent next.
    reason.is_retryable() || reason == DeployAdmissionReason::QueueFull
}

#[cfg(test)]
mod claim_tests {
    use super::*;
    use crate::services::claims::{ClaimNode, ClaimStatus};
    use axum::{
        extract::{Path, Query},
        routing::{get, post},
        Json, Router,
    };
    use std::{
        collections::HashMap,
        sync::{
            atomic::{AtomicI64, AtomicUsize, Ordering},
            Mutex,
        },
    };

    fn validator_status() -> serde_json::Value {
        serde_json::json!({
            "version": {"api": "1.0", "node": "test"}, "address": "test",
            "networkId": "test-chain", "shardId": "root", "peers": 1, "nodes": 2,
            "minPhloPrice": "1", "nativeTokenDecimals": 18,
            "isReady": true, "isValidator": true, "isReadOnly": false
        })
    }

    #[test]
    fn deploy_failure_alerts_increment_the_deploy_failure_metric() {
        let mut config = AppConfig::from_env().unwrap();
        config.alerts_enabled = false;
        let metrics = Arc::new(Metrics::new());
        let node = NodeCliService::new(config.clone(), AlertService::new(&config), metrics.clone())
            .unwrap();
        node.alert_deploy_error("deploy1", "Failed", &Some("out of phlo".into()));
        assert_eq!(metrics.snapshot().deploy_failures_total, 1);
    }

    #[test]
    fn new_transfers_use_the_validator_price_and_the_lower_limit() {
        let price = "340282366920938463463374607431768211457";
        for (advertised_cap, expected_limit) in [
            (Some(200_000), 200_000),
            (Some(900_000), 500_000),
            (None, 500_000),
        ] {
            let mut status = validator_status();
            status["minPhloPrice"] = serde_json::json!(price);
            if let Some(cap) = advertised_cap {
                status["maxPhloLimit"] = serde_json::json!(cap);
            }
            let options =
                transfer_deploy_options(500_000, serde_json::from_value(status).unwrap()).unwrap();
            assert_eq!(options.phlo_limit, expected_limit);
            assert_eq!(options.phlo_price.to_string(), price);
        }
    }

    #[test]
    fn a_nonpositive_advertised_limit_prevents_preparation() {
        for cap in [0, -1] {
            let mut status = validator_status();
            status["maxPhloLimit"] = serde_json::json!(cap);
            let error = transfer_deploy_options(500_000, serde_json::from_value(status).unwrap())
                .unwrap_err();
            assert!(error.to_string().contains("nonpositive maxPhloLimit"));
        }
    }

    #[test]
    fn expiry_bound_matches_the_node_contestability_rule() {
        // validAfter(10) + lifespan(30) + maxParentDepth(10) + 256.
        assert_eq!(expiry_bound(10, 30, 10), Some(306));
        assert_eq!(expiry_bound(-1, 30, 10), Some(295));
        assert_eq!(expiry_bound(10, 30, i64::from(i32::MAX)), None);
        assert_eq!(expiry_bound(10, -1, 10), None);
        assert_eq!(expiry_bound(10, 30, -1), None);
        assert_eq!(expiry_bound(i64::MAX, 1, 1), Some(i64::MAX));
    }

    fn prepared_transfer(endpoint: String) -> PreparedTransfer {
        let key = SigningKey::from_hex(&"01".repeat(32)).unwrap();
        let deploy = node_cli::UnsignedDeploy::new(
            "Nil",
            &DeployOptions::default(),
            10,
            node_cli::deploy::DEFAULT_SHARD_ID,
        )
        .unwrap()
        .sign(key.secret_key());
        PreparedTransfer {
            signed: deploy.to_bytes(),
            endpoint,
            compatibility: Some(
                TransferCompatibility::from_status(
                    &serde_json::from_value(validator_status()).unwrap(),
                )
                .unwrap(),
            ),
        }
    }

    fn legacy_transfer(prepared: &PreparedTransfer) -> Vec<u8> {
        // The previous journal format contains only these two fields.
        serde_json::to_vec(&serde_json::json!({
            "signed": prepared.signed, "endpoint": prepared.endpoint
        }))
        .unwrap()
    }

    struct TestValidator {
        socket: crate::utils::NodeSocket,
        submitted: Arc<Mutex<Vec<Vec<u8>>>>,
        servers: [tokio::task::JoinHandle<()>; 2],
    }

    async fn serve(app: Router) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap()
        });
        (port, server)
    }

    fn protobuf_bytes(field: u8, bytes: &[u8]) -> Vec<u8> {
        let mut message = vec![(field << 3) | 2];
        let mut length = bytes.len();
        while length >= 128 {
            message.push((length as u8) | 0x80);
            length >>= 7;
        }
        message.push(length as u8);
        message.extend_from_slice(bytes);
        message
    }

    fn grpc_response(message: Vec<u8>) -> axum::response::Response {
        let mut frame = vec![0];
        frame.extend_from_slice(&(message.len() as u32).to_be_bytes());
        frame.extend(message);
        axum::http::Response::builder()
            .header("content-type", "application/grpc")
            .header("grpc-status", "0")
            .body(axum::body::Body::from(frame))
            .unwrap()
    }

    impl TestValidator {
        async fn start(status: serde_json::Value, answer: Result<String, tonic::Code>) -> Self {
            // DeployResponse.result is protobuf field 2 (a string).
            Self::start_with_response(status, answer.map(|id| protobuf_bytes(2, id.as_bytes())))
                .await
        }

        async fn start_with_response(
            status: serde_json::Value,
            answer: Result<Vec<u8>, tonic::Code>,
        ) -> Self {
            Self::start_with_grpc(
                status,
                answer.map_err(|code| tonic::Status::new(code, "test validator response")),
            )
            .await
        }

        async fn start_with_grpc(
            status: serde_json::Value,
            answer: Result<Vec<u8>, tonic::Status>,
        ) -> Self {
            let submitted = Arc::new(Mutex::new(Vec::new()));
            let requests = submitted.clone();
            let http = Router::new().route(
                "/api/status",
                get(move || {
                    let status = status.clone();
                    async move { Json(status) }
                }),
            );
            let grpc = Router::new().route(
                "/casper.v1.DeployService/doDeploy",
                post(move |body: axum::body::Bytes| {
                    let requests = requests.clone();
                    let answer = answer.clone();
                    async move {
                        // Capture the actual uncompressed protobuf received over gRPC.
                        assert_eq!(body[0], 0);
                        assert_eq!(
                            u32::from_be_bytes(body[1..5].try_into().unwrap()) as usize,
                            body.len() - 5
                        );
                        requests.lock().unwrap().push(body[5..].to_vec());
                        match answer {
                            Ok(message) => grpc_response(message),
                            Err(status) => status.into_http(),
                        }
                    }
                }),
            );
            let grpc = grpc.route(
                "/casper.v1.DeployService/showMainChain",
                post(|| async { grpc_response(protobuf_bytes(2, &[])) }),
            );
            let (http_port, http_server) = serve(http).await;
            let (grpc_port, grpc_server) = serve(grpc).await;
            Self {
                socket: crate::utils::NodeSocket {
                    host: "127.0.0.1".into(),
                    grpc_port,
                    http_port,
                },
                submitted,
                servers: [http_server, grpc_server],
            }
        }

        fn endpoint(&self) -> String {
            format!("http://127.0.0.1:{}", self.socket.grpc_port)
        }
    }

    impl Drop for TestValidator {
        fn drop(&mut self) {
            for server in &self.servers {
                server.abort();
            }
        }
    }

    fn test_service(config: AppConfig) -> NodeCliService {
        let alerts = AlertService::new(&config);
        NodeCliService::new(config, alerts, Arc::new(Metrics::new())).unwrap()
    }

    fn submission_service(nodes: &[&TestValidator]) -> NodeCliService {
        test_service(submission_config(nodes))
    }

    fn submission_config(nodes: &[&TestValidator]) -> AppConfig {
        let mut config = AppConfig::from_env().unwrap();
        config.node_sockets = nodes.iter().map(|node| node.socket.clone()).collect();
        config.alerts_enabled = false;
        config
    }

    fn observer_service(port: u16) -> NodeCliService {
        let mut config = AppConfig::from_env().unwrap();
        config.observer_host = "127.0.0.1".into();
        config.observer_http_port = port;
        config.alerts_enabled = false;
        test_service(config)
    }

    fn chain_status(
        deploy_lifespan: Option<i64>,
        max_parent_depth: Option<i64>,
        last_finalized_block_number: Option<i64>,
    ) -> serde_json::Value {
        serde_json::json!({
            "networkId": "test-chain",
            "shardId": "root",
            "deployLifespan": deploy_lifespan,
            "maxParentDepth": max_parent_depth,
            "lastFinalizedBlockNumber": last_finalized_block_number
        })
    }

    fn finalization(
        state: &str,
        rejection_count: u32,
        latest_block_hash: Option<&str>,
        basis: Option<(&str, i64)>,
    ) -> serde_json::Value {
        serde_json::json!({
            "state": state,
            "rejection_count": rejection_count,
            "latest_block_hash": latest_block_hash,
            "basis_block_hash": basis.map(|(hash, _)| hash),
            "basis_block_height": basis.map(|(_, height)| height)
        })
    }

    async fn reconciliation_observer(
        reply: Arc<Mutex<serde_json::Value>>,
        chain: Arc<Mutex<serde_json::Value>>,
        captured: Arc<Mutex<Option<serde_json::Value>>>,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route(
                "/api/deploy-finalization-status",
                post(move |Json(body): Json<serde_json::Value>| {
                    let reply = reply.clone();
                    let captured = captured.clone();
                    async move {
                        *captured.lock().unwrap() = Some(body);
                        Json(reply.lock().unwrap().clone())
                    }
                }),
            )
            .route(
                "/api/status",
                get(move || {
                    let chain = chain.clone();
                    async move { Json(chain.lock().unwrap().clone()) }
                }),
            );
        serve(app).await
    }

    async fn claim_status(
        node: &NodeCliService,
        prepared: &PreparedTransfer,
    ) -> anyhow::Result<ClaimStatus> {
        let saved = serde_json::to_vec(prepared).unwrap();
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        ClaimNode::status(node, &id, &saved).await
    }

    #[tokio::test]
    async fn new_claim_signs_for_the_discovered_shard_and_honors_the_optional_pin() {
        // The signed deploy must preserve the validator's shard ID exactly.
        let shard = "claim-test-shard ";
        let mut status = validator_status();
        status["shardId"] = shard.into();
        let validator = TestValidator::start(status, Ok(String::new())).await;
        let mut node = submission_service(&[&validator]);
        let key = SigningKey::from_hex(&"01".repeat(32)).unwrap();
        let public = node_cli::utils::CryptoUtils::serialize_public_key(&key.public_key(), false);
        let address = node_cli::utils::CryptoUtils::generate_vault_address(&public).unwrap();
        node.config.private_key = Some(crate::config::Secret::new("01".repeat(32)));
        node.config.native_token_decimals = 18;
        node.config.expected_shard_id = None;
        let payload = node.prepare_transfer(&address).await.unwrap();
        let prepared: PreparedTransfer = serde_json::from_slice(&payload).unwrap();
        assert_eq!(prepared.compatibility.unwrap().shard_id, shard);
        let signed = node_cli::SignedDeploy::from_bytes(&prepared.signed).unwrap();
        // Field 11 of the verified deploy protobuf is its signed shard ID.
        let field = protobuf_bytes(11, shard.as_bytes());
        assert!(signed
            .to_bytes()
            .windows(field.len())
            .any(|bytes| bytes == field));

        node.config.expected_shard_id = Some("root".into());
        let error = node.prepare_transfer(&address).await.unwrap_err();
        assert!(error.to_string().contains("FAUCET_SHARD_ID"));
        assert!(validator.submitted.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn prepared_transfer_signs_from_the_configured_vault_address() {
        let validator = TestValidator::start(validator_status(), Ok(String::new())).await;
        let mut config = submission_config(&[&validator]);
        config.private_key = Some(crate::config::Secret::new("01".repeat(32)));
        let node = test_service(config);

        let key = SigningKey::from_hex(&"01".repeat(32)).unwrap();
        let public = node_cli::utils::CryptoUtils::serialize_public_key(&key.public_key(), false);
        let from_address = node_cli::utils::CryptoUtils::generate_vault_address(&public).unwrap();
        let to_address = "1111222222222222222222222222222222222222";

        let payload = node.prepare_transfer(to_address).await.unwrap();
        let prepared: PreparedTransfer = serde_json::from_slice(&payload).unwrap();
        let signed = node_cli::SignedDeploy::from_bytes(&prepared.signed).unwrap();
        let bytes = signed.to_bytes();
        for address in [from_address.as_str(), to_address] {
            assert!(
                bytes
                    .windows(address.len())
                    .any(|window| window == address.as_bytes()),
                "deploy term does not carry {address}"
            );
        }
        assert!(validator.submitted.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn matching_original_validator_is_preferred_over_configured_replacements() {
        let mut prepared = prepared_transfer(String::new());
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        let original = TestValidator::start(validator_status(), Ok(id.clone())).await;
        let replacement = TestValidator::start(validator_status(), Ok(id)).await;
        prepared.endpoint = original.endpoint();
        let node = submission_service(&[&replacement, &original]);
        ClaimNode::submit(&node, &serde_json::to_vec(&prepared).unwrap())
            .await
            .unwrap();
        assert_eq!(*original.submitted.lock().unwrap(), vec![prepared.signed]);
        assert!(replacement.submitted.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn original_on_another_network_fails_over_with_the_saved_bytes() {
        let mut status = validator_status();
        status["networkId"] = serde_json::json!("another-chain");
        let mut prepared = prepared_transfer(String::new());
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        let original = TestValidator::start(status, Ok(id.clone())).await;
        let replacement = TestValidator::start(validator_status(), Ok(id.clone())).await;
        prepared.endpoint = original.endpoint();
        let mut config = submission_config(&[&original, &replacement]);
        config.observer_host = replacement.socket.host.clone();
        config.observer_http_port = replacement.socket.http_port;
        let node = test_service(config);

        for saved in [
            serde_json::to_vec(&prepared).unwrap(),
            legacy_transfer(&prepared),
        ] {
            ClaimNode::submit(&node, &saved).await.unwrap();
            assert_eq!(ClaimNode::deploy_id(&node, &saved).unwrap(), id);
        }
        assert!(original.submitted.lock().unwrap().is_empty());
        assert_eq!(
            *replacement.submitted.lock().unwrap(),
            vec![prepared.signed.clone(), prepared.signed]
        );
    }

    #[tokio::test]
    async fn grpc_errors_resubmit_identical_bytes_and_id_to_compatible_replacement() {
        for code in [
            tonic::Code::Unavailable,
            tonic::Code::DeadlineExceeded,
            tonic::Code::Internal,
            tonic::Code::ResourceExhausted,
            tonic::Code::Unimplemented,
            tonic::Code::Unknown,
            tonic::Code::InvalidArgument,
        ] {
            let mut prepared = prepared_transfer(String::new());
            let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
                .unwrap()
                .id();
            let original = TestValidator::start(validator_status(), Err(code)).await;
            let replacement = TestValidator::start(validator_status(), Ok(id.clone())).await;
            prepared.endpoint = original.endpoint();
            let node = submission_service(&[&original, &replacement]);
            let saved = serde_json::to_vec(&prepared).unwrap();
            ClaimNode::submit(&node, &saved).await.unwrap();
            assert_eq!(ClaimNode::deploy_id(&node, &saved).unwrap(), id);
            for validator in [&original, &replacement] {
                assert_eq!(
                    *validator.submitted.lock().unwrap(),
                    vec![prepared.signed.clone()],
                    "{code:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn node_rejections_and_invalid_replies_try_compatible_replacement() {
        // DeployResponse.error is field 1; ServiceError.messages is also field 1.
        let rejection = protobuf_bytes(1, &protobuf_bytes(1, b"Phlo price below node minimum"));
        for response in [
            rejection,
            protobuf_bytes(2, b"unexpected deploy ID"),
            Vec::new(),
        ] {
            let original =
                TestValidator::start_with_response(validator_status(), Ok(response)).await;
            let prepared = prepared_transfer(original.endpoint());
            let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
                .unwrap()
                .id();
            let replacement = TestValidator::start(validator_status(), Ok(id.clone())).await;
            let node = submission_service(&[&original, &replacement]);
            let saved = serde_json::to_vec(&prepared).unwrap();
            ClaimNode::submit(&node, &saved).await.unwrap();
            assert_eq!(ClaimNode::deploy_id(&node, &saved).unwrap(), id);
            for validator in [&original, &replacement] {
                assert_eq!(
                    *validator.submitted.lock().unwrap(),
                    vec![prepared.signed.clone()]
                );
            }
        }
    }

    #[tokio::test]
    async fn a_later_refusal_does_not_hide_an_unknown_submission() {
        let refusal = protobuf_bytes(1, &protobuf_bytes(1, b"deploy_pool_busy: full"));
        let original =
            TestValidator::start(validator_status(), Err(tonic::Code::Unavailable)).await;
        let replacement = TestValidator::start_with_response(validator_status(), Ok(refusal)).await;
        let prepared = prepared_transfer(original.endpoint());
        let saved = serde_json::to_vec(&prepared).unwrap();

        let node = submission_service(&[&original, &replacement]);
        let error = ClaimNode::submit(&node, &saved).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<node_cli::Error>(),
            Some(node_cli::Error::Grpc { .. })
        ));
        assert_eq!(node.metrics.snapshot().deploy_submission_failures_total, 1);

        let node = submission_service(&[&replacement]);
        let error = ClaimNode::submit(&node, &saved).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<node_cli::Error>(),
            Some(node_cli::Error::DeployAdmissionRefused {
                reason: DeployAdmissionReason::PoolBusy,
                ..
            })
        ));
        assert_eq!(node.metrics.snapshot().deploy_submission_failures_total, 1);
        assert_eq!(
            *original.submitted.lock().unwrap(),
            vec![prepared.signed.clone()]
        );
        assert_eq!(
            *replacement.submitted.lock().unwrap(),
            vec![prepared.signed.clone(), prepared.signed]
        );
    }

    #[tokio::test]
    async fn deploy_requests_reuse_observer_and_queue_connections_across_polls() {
        use axum::extract::ConnectInfo;
        use std::net::SocketAddr;

        async fn pending_node(
            peers: Arc<Mutex<Vec<SocketAddr>>>,
        ) -> (u16, tokio::task::JoinHandle<()>) {
            let app = Router::new().fallback(
                move |ConnectInfo(peer): ConnectInfo<SocketAddr>, uri: axum::http::Uri| {
                    peers.lock().unwrap().push(peer);
                    async move {
                        if uri.path().starts_with("/api/deploy-finalization-status/") {
                            Json(serde_json::json!({"state": "Pending", "rejection_count": 0}))
                        } else {
                            Json(serde_json::json!({"errored": false}))
                        }
                    }
                },
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let task = tokio::spawn(async move {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                .unwrap()
            });
            (port, task)
        }

        let observer_peers = Arc::new(Mutex::new(Vec::new()));
        let queue_peers = Arc::new(Mutex::new(Vec::new()));
        let (observer_port, observer) = pending_node(observer_peers.clone()).await;
        let (queue_port, queue) = pending_node(queue_peers.clone()).await;
        let mut config = AppConfig::from_env().unwrap();
        config.observer_host = "127.0.0.1".into();
        config.observer_http_port = observer_port;
        config.node_sockets = vec![crate::utils::NodeSocket {
            host: "127.0.0.1".into(),
            grpc_port: queue_port,
            http_port: queue_port,
        }];
        config.deploy_check_interval_sec = 1;
        config.deploy_max_wait_sec = 2;
        config.alerts_enabled = false;
        config.private_key = Some(crate::config::Secret::new("01".repeat(32)));
        let root = std::env::temp_dir().join(format!("faucet-poll-{}", uuid::Uuid::new_v4()));
        config.claims_directory = root.clone();
        let application = crate::Application::build(config).await.unwrap();
        let (port, faucet) = serve(application.router().clone()).await;
        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/deploy/{}", "ab".repeat(64));
        // A 1 s check interval and a 2 s budget make each request poll twice.
        // Every poll reads finalization and detail from the observer and probes
        // the one configured queue: two requests make 8 observer reads and 4
        // queue probes.
        for _ in 0..2 {
            let body: serde_json::Value = client
                .get(&url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(body["status"], "Deploying");
        }
        for (peers, requests) in [(observer_peers, 8), (queue_peers, 4)] {
            let peers = peers.lock().unwrap();
            assert_eq!(peers.len(), requests);
            assert!(peers.iter().all(|peer| peer == &peers[0]), "{peers:?}");
        }
        faucet.abort();
        observer.abort();
        queue.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    async fn counting_observer(
        state: &str,
        requests: Arc<Mutex<usize>>,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let finalization = serde_json::json!({
            "state": state,
            "rejection_count": 0,
            "latest_block_hash": "ab".repeat(32),
        });
        let app = Router::new().fallback(move |uri: axum::http::Uri| {
            let requests = requests.clone();
            let finalization = finalization.clone();
            async move {
                *requests.lock().unwrap() += 1;
                if uri.path().starts_with("/api/deploy-finalization-status/") {
                    Json(finalization)
                } else {
                    Json(serde_json::json!({"errored": false, "transfers": []}))
                }
            }
        });
        serve(app).await
    }

    fn deploy_status_config(port: u16) -> AppConfig {
        let mut config = AppConfig::from_env().unwrap();
        config.observer_host = "127.0.0.1".into();
        config.observer_http_port = port;
        config.node_sockets = Vec::new();
        config.deploy_check_interval_sec = 1;
        config.deploy_max_wait_sec = 2;
        config.alerts_enabled = false;
        config
    }

    async fn assert_deploy_responses(observer: Router, expected: &[serde_json::Value]) {
        let (port, observer) = serve(observer).await;
        let mut config = deploy_status_config(port);
        let root = std::env::temp_dir().join(format!("faucet-status-{}", uuid::Uuid::new_v4()));
        config.claims_directory = root.clone();
        config.private_key = Some(crate::config::Secret::new("01".repeat(32)));
        let application = crate::Application::build(config).await.unwrap();
        let (port, faucet) = serve(application.router().clone()).await;
        let url = format!("http://127.0.0.1:{port}/deploy/{}", "ab".repeat(64));
        let client = reqwest::Client::new();
        for expected_body in expected {
            let response = client.get(&url).send().await.unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            assert_eq!(
                &response.json::<serde_json::Value>().await.unwrap(),
                expected_body
            );
        }
        faucet.abort();
        observer.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn stalled_detail_returns_finality_without_caching_a_success() {
        use serde_json::json;

        let details = Arc::new(AtomicUsize::new(0));
        let observer = Router::new().fallback(move |uri: axum::http::Uri| {
            let details = details.clone();
            async move {
                if uri.path().starts_with("/api/deploy-finalization-status/") {
                    return Json(json!({
                        "state": "Finalized", "rejection_count": 0, "latest_block_hash": "cd".repeat(32)
                    }));
                }
                if details.fetch_add(1, Ordering::SeqCst) == 0 {
                    std::future::pending::<()>().await;
                }
                Json(json!({"transfers": [{"success": false, "failReason": "Vault rejected"}]}))
            }
        });
        assert_deploy_responses(
            observer,
            &[
                json!({"status": "FinalizedPendingDetails"}),
                json!({"status": "DeployError", "msg": "Vault rejected"}),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn stalled_status_retry_returns_the_previous_pending_result() {
        use serde_json::json;

        let checks = Arc::new(AtomicUsize::new(0));
        let requests = checks.clone();
        let observer = Router::new().fallback(move |uri: axum::http::Uri| {
            let requests = requests.clone();
            async move {
                if !uri.path().starts_with("/api/deploy-finalization-status/") {
                    return Json(json!({"errored": false}));
                }
                if requests.fetch_add(1, Ordering::SeqCst) > 0 {
                    std::future::pending::<()>().await;
                }
                Json(json!({"state": "Pending", "rejection_count": 0}))
            }
        });
        assert_deploy_responses(observer, &[json!({"status": "Deploying"})]).await;
        assert_eq!(checks.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn validator_finality_is_provisional_until_the_observer_has_the_transfer_report() {
        use serde_json::json;

        let mut validator = validator_status();
        validator["isValidator"] = json!(true);
        validator["isReadOnly"] = json!(false);
        validator["isReady"] = json!(true);
        let finalized = json!({
            "state": "Finalized", "rejection_count": 0, "latest_block_hash": "ab".repeat(32)
        });
        let receipt = finalized.clone();
        let identity = Arc::new(Mutex::new(validator));
        let current = identity.clone();
        let (port, queue) = serve(Router::new().fallback(move |uri: axum::http::Uri| {
            let response = if uri.path() == "/api/status" {
                current.lock().unwrap().clone()
            } else {
                receipt.clone()
            };
            async move { Json(response) }
        }))
        .await;
        let stage = Arc::new(AtomicUsize::new(0));
        let observed = stage.clone();
        let (observer_port, observer) =
            serve(Router::new().fallback(move |uri: axum::http::Uri| {
                let stage = observed.load(Ordering::SeqCst);
                let response = if uri.path() == "/api/status" {
                    validator_status()
                } else if uri.path().starts_with("/api/deploy-finalization-status/") {
                    if stage == 0 {
                        json!({"state": "Pending", "rejection_count": 0})
                    } else {
                        finalized.clone()
                    }
                } else if stage == 1 {
                    json!({"errored": false})
                } else if stage == 2 {
                    json!({"errored": false, "transfers": [{"success": null}]})
                } else {
                    json!({"errored": false, "transfers": [{"success": true}]})
                };
                async move { Json(response) }
            }))
            .await;
        let mut config = deploy_status_config(observer_port);
        config.deploy_max_wait_sec = 1;
        config.node_sockets = vec![NodeSocket {
            host: "127.0.0.1".into(),
            grpc_port: port,
            http_port: port,
        }];
        let node = test_service(config);
        let id = "ab".repeat(64);

        identity.lock().unwrap()["networkId"] = json!("another-chain");
        let pending = node.get_deploy_info(id.clone()).await.unwrap();
        assert_eq!(pending.finalization.state, "Pending");
        identity.lock().unwrap()["networkId"] = json!("test-chain");
        assert!(node
            .queue_status(&id, QueueCheck::RejectionsOnly)
            .await
            .is_none());
        for step in 0..=3 {
            stage.store(step, Ordering::SeqCst);
            let result = node.get_deploy_info(id.clone()).await.unwrap();
            assert_eq!(result.finalization.state, "Finalized");
            assert_eq!(result.detail_known, step == 3);
            assert_eq!(node.cached_deploy_info(&id).is_some(), step == 3);
        }
        queue.abort();
        observer.abort();
    }

    #[tokio::test]
    async fn concurrent_deploy_lookups_share_one_upstream_poll() {
        let requests = Arc::new(Mutex::new(0usize));
        let (port, observer) = counting_observer("Pending", requests.clone()).await;
        let node = test_service(deploy_status_config(port));
        let id = "ab".repeat(64);

        let (first, second) = tokio::join!(
            node.get_deploy_info(id.clone()),
            node.get_deploy_info(id.clone())
        );
        assert_eq!(first.unwrap().finalization.state, "Pending");
        assert_eq!(second.unwrap().finalization.state, "Pending");
        // Two polls, each reading finalization and detail, for both callers.
        assert_eq!(*requests.lock().unwrap(), 4);
        observer.abort();
    }

    #[tokio::test]
    async fn terminal_deploy_status_is_cached_across_requests() {
        let requests = Arc::new(Mutex::new(0usize));
        let (port, observer) = counting_observer("Finalized", requests.clone()).await;
        let node = test_service(deploy_status_config(port));
        let id = "ab".repeat(64);

        assert_eq!(
            node.get_deploy_info(id.clone())
                .await
                .unwrap()
                .finalization
                .state,
            "Finalized"
        );
        assert_eq!(
            node.get_deploy_info(id).await.unwrap().finalization.state,
            "Finalized"
        );
        // The first call reads finalization and detail once; the second is cached.
        assert_eq!(*requests.lock().unwrap(), 2);
        observer.abort();
    }

    #[tokio::test]
    async fn queue_rejection_is_not_cached_as_a_terminal_verdict() {
        let observer_state = Arc::new(Mutex::new(serde_json::json!({
            "state": "Pending",
            "rejection_count": 0,
        })));
        let state = observer_state.clone();
        let observer = Router::new().fallback(move |uri: axum::http::Uri| {
            let state = state.clone();
            async move {
                if uri.path().starts_with("/api/deploy-finalization-status/") {
                    Json(state.lock().unwrap().clone())
                } else {
                    Json(serde_json::json!({"errored": false}))
                }
            }
        });
        let (observer_port, observer_task) = serve(observer).await;
        let queue = Router::new().fallback(|| async {
            Json(serde_json::json!({
                "state": "Rejected",
                "rejection_count": 1,
                "detail": "Term failed validation",
            }))
        });
        let (queue_port, queue_task) = serve(queue).await;
        let mut config = deploy_status_config(observer_port);
        config.node_sockets = vec![crate::utils::NodeSocket {
            host: "127.0.0.1".into(),
            grpc_port: queue_port,
            http_port: queue_port,
        }];
        let node = test_service(config);
        let id = "ab".repeat(64);

        let first = node.get_deploy_info(id.clone()).await.unwrap();
        assert_eq!(first.finalization.state, "Rejected");

        *observer_state.lock().unwrap() = serde_json::json!({
            "state": "Finalized",
            "rejection_count": 0,
            "latest_block_hash": "cd".repeat(32),
        });
        let second = node.get_deploy_info(id).await.unwrap();
        assert_eq!(second.finalization.state, "Finalized");
        observer_task.abort();
        queue_task.abort();
    }

    #[tokio::test]
    async fn transient_detail_failure_does_not_cache_finalized_success() {
        use axum::response::IntoResponse;

        let detail_requests = Arc::new(Mutex::new(0usize));
        let counter = detail_requests.clone();
        let observer = Router::new().fallback(move |uri: axum::http::Uri| {
            let counter = counter.clone();
            async move {
                if uri.path().starts_with("/api/deploy-finalization-status/") {
                    Json(serde_json::json!({
                        "state": "Finalized",
                        "rejection_count": 0,
                        "latest_block_hash": "cd".repeat(32),
                    }))
                    .into_response()
                } else {
                    let mut count = counter.lock().unwrap();
                    *count += 1;
                    if *count == 1 {
                        (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            "detail unavailable",
                        )
                            .into_response()
                    } else {
                        Json(serde_json::json!({"errored": true})).into_response()
                    }
                }
            }
        });
        let (port, observer_task) = serve(observer).await;
        let node = test_service(deploy_status_config(port));
        let id = "ab".repeat(64);

        let first = node.get_deploy_info(id.clone()).await.unwrap();
        assert_eq!(first.finalization.state, "Finalized");
        assert!(!first.errored);

        let second = node.get_deploy_info(id).await.unwrap();
        assert_eq!(second.finalization.state, "Finalized");
        assert!(second.errored);
        observer_task.abort();
    }

    #[test]
    fn deploy_flight_map_is_bounded() {
        let node = test_service(deploy_status_config(1));
        let held: Vec<DeployFlight> = {
            let mut flights = node.deploy_flights.lock().unwrap();
            (0..DEPLOY_FLIGHTS_CAPACITY)
                .map(|index| {
                    let flight = Arc::new(tokio::sync::Mutex::new(None));
                    flights.insert(format!("held-{index}"), flight.clone());
                    flight
                })
                .collect()
        };

        let overflow = node.deploy_flight("overflow");
        assert_eq!(Arc::strong_count(&overflow), 1);
        let flights = node.deploy_flights.lock().unwrap();
        assert_eq!(flights.len(), DEPLOY_FLIGHTS_CAPACITY);
        assert!(!flights.contains_key("overflow"));
        drop(flights);
        drop(held);
    }

    #[tokio::test]
    async fn queue_rejection_keeps_the_claim_and_alerts() {
        let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new()
            .route(
                "/api/deploy-finalization-status/{id}",
                get(|| async {
                    Json(serde_json::json!({
                        "state": "Rejected", "rejection_count": 1,
                        "detail": "Term failed validation"
                    }))
                }),
            )
            .route(
                "/alerts",
                post(move |Json(payload): Json<serde_json::Value>| {
                    let sender = sender.clone();
                    async move {
                        sender.send(payload).unwrap();
                        axum::http::StatusCode::OK
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut config = AppConfig::from_env().unwrap();
        let (observer_port, observer) = serve(Router::new().route(
            "/api/deploy-finalization-status/{id}",
            get(|| async { Json(serde_json::json!({"state":"Pending", "rejection_count":0})) }),
        ))
        .await;
        config.observer_host = "127.0.0.1".into();
        config.observer_http_port = observer_port;
        config.node_sockets = vec![crate::utils::NodeSocket {
            host: "127.0.0.1".into(),
            http_port: port,
            grpc_port: port,
        }];
        config.alerts_enabled = true;
        config.mattermost_webhook_url = Some(crate::config::Secret::new(format!(
            "http://127.0.0.1:{port}/alerts"
        )));
        let node = test_service(config);
        let prepared = prepared_transfer(String::new());
        let saved = serde_json::to_vec(&prepared).unwrap();
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        assert!(matches!(
            ClaimNode::status(&node, &id, &saved).await.unwrap(),
            ClaimStatus::Pending
        ));
        let payload = tokio::time::timeout(Duration::from_secs(5), received.recv())
            .await
            .unwrap()
            .unwrap();
        let text = payload["text"].as_str().unwrap();
        assert!(text.contains("Term failed validation"), "{text}");
        assert!(text.contains(&id), "{text}");
        let info = node.get_deploy_info(id).await.unwrap();
        assert_eq!(info.finalization.state, "Rejected");
        assert_eq!(node.metrics.snapshot().deploy_failures_total, 0);
        assert_eq!(
            info.finalization.detail.as_deref(),
            Some("Term failed validation")
        );
        observer.abort();
        server.abort();
    }

    #[tokio::test]
    async fn cross_origin_claim_preserves_queue_refusal_and_limits_repeated_posts() {
        // Metadata takes precedence even if the message suggests a per-deployer limit.
        let mut refusal = tonic::Status::resource_exhausted(
            "deploy queue is full for this deployer: limit reached",
        );
        refusal
            .metadata_mut()
            .insert("cause", "storage".parse().unwrap());
        refusal
            .metadata_mut()
            .insert("retry-after", "7".parse().unwrap());
        let queue = TestValidator::start_with_grpc(validator_status(), Err(refusal)).await;
        let mut config = submission_config(&[&queue]);
        let (observer_port, observer) = serve(Router::new().route(
            "/api/deploy-finalization-status/{id}",
            get(|| async { Json(serde_json::json!({"state":"Pending", "rejection_count":0})) }),
        ))
        .await;
        config.observer_host = "127.0.0.1".into();
        config.observer_http_port = observer_port;
        config.trusted_proxy_ips = vec!["127.0.0.1".parse().unwrap()];
        config.forwarded_for_hops = std::num::NonZeroU8::new(2).unwrap();
        let node = test_service(config);
        let prepared = prepared_transfer(queue.endpoint());
        let signed = serde_json::to_vec(&prepared).unwrap();
        let id = ClaimNode::deploy_id(&node, &signed).unwrap();
        let fixture_address = |key_byte: &str| {
            let key = SigningKey::from_hex(&key_byte.repeat(32)).unwrap();
            let public =
                node_cli::utils::CryptoUtils::serialize_public_key(&key.public_key(), false);
            node_cli::utils::CryptoUtils::generate_vault_address(&public).unwrap()
        };
        let address = fixture_address("01");
        let other_address = fixture_address("02");
        let root = std::env::temp_dir().join(format!("faucet-claims-{}", uuid::Uuid::new_v4()));
        let claims = crate::services::claims::ClaimStore::open(&root, "A")
            .await
            .unwrap();
        let path = root.join("41").join(format!("{address}.json"));
        let legacy = serde_json::to_vec(
            &serde_json::json!({"amount":"10", "deploy_id":id, "signed":signed}),
        )
        .unwrap();
        std::fs::write(&path, &legacy).unwrap();
        let (port, faucet) = serve(crate::api::create_router(crate::AppState {
            config: Arc::new(node.config.clone()),
            node: Arc::new(node),
            claims: Arc::new(claims),
            start_time: std::time::Instant::now(),
        }))
        .await;
        let client = reqwest::Client::new();
        let server_url = format!("http://127.0.0.1:{port}");
        let transfer_url = format!("{server_url}/transfer");
        let transfer = |forwarded_for: &str| {
            client
                .post(&transfer_url)
                .header("origin", "https://wallet.example")
                .header("x-forwarded-for", forwarded_for)
        };
        let response = transfer("198.51.100.1, 192.0.2.1")
            .json(&serde_json::json!({"to_address":address}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 503);
        let retry_after: u64 = response.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((8..=30).contains(&retry_after));
        assert_eq!(
            response.headers()["access-control-expose-headers"],
            "retry-after"
        );
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["deploy_id"], id);
        assert_eq!(body["cause"], "storage");
        assert_eq!(body["error"], "deploy_queue_full");
        let mut persisted: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(persisted
            .as_object_mut()
            .unwrap()
            .remove("retry_at")
            .is_some());
        assert!(persisted
            .as_object_mut()
            .unwrap()
            .remove("reserved_at")
            .is_some());
        assert_eq!(
            persisted,
            serde_json::from_slice::<serde_json::Value>(&legacy).unwrap()
        );
        let response = transfer("203.0.113.1, 198.51.100.1, 192.0.2.1")
            .json(&serde_json::json!({"to_address":other_address}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 429);
        assert_eq!(
            response.headers()["access-control-expose-headers"],
            "retry-after"
        );
        assert_eq!(response.headers()["cache-control"], "no-store");
        let retry_after: u64 = response.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=15).contains(&retry_after));
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"], "ip_rate_limited");

        let response = transfer("198.51.100.2, 192.0.2.1")
            .json(&serde_json::json!({"to_address":address}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 429);
        let retry_after: u64 = response.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=30).contains(&retry_after));
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"], "recipient_rate_limited");
        let mut invalid_recipient = other_address.clone();
        let trailing_char = invalid_recipient.pop().unwrap();
        invalid_recipient.push(if trailing_char == '1' { '2' } else { '1' });
        let response = transfer("198.51.100.3, 192.0.2.1")
            .json(&serde_json::json!({"to_address":invalid_recipient}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"], "Validation Error");
        assert_eq!(body["details"], "Invalid checksum");

        for recipient in [other_address, invalid_recipient] {
            assert!(!root.join("41").join(format!("{recipient}.lock")).exists());
        }
        assert_eq!(queue.submitted.lock().unwrap().len(), 1);

        for (forwarded_for, body, expected) in [
            ("198.51.100.4, 192.0.2.1", "{".to_owned(), 400),
            ("198.51.100.5, 192.0.2.1", " ".repeat(1024 * 1024 + 1), 413),
        ] {
            let response = transfer(forwarded_for)
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
            let response = transfer(forwarded_for)
                .header("content-type", "application/json")
                .body("{")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 429);
        }

        for _ in 0..2 {
            let response = client
                .get(format!("{server_url}/config"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let response = client
                .request(reqwest::Method::OPTIONS, &transfer_url)
                .header("origin", "https://wallet.example")
                .header("access-control-request-method", "POST")
                .send()
                .await
                .unwrap();
            assert!(response.status().is_success());
        }
        faucet.abort();
        observer.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn recovery_uses_all_refusals_but_never_overrides_a_lost_reply() {
        let mut share = tonic::Status::resource_exhausted(
            "deploy queue is full for this deployer: limit reached",
        );
        share
            .metadata_mut()
            .insert("retry-after", "12".parse().unwrap());
        let original = TestValidator::start_with_grpc(validator_status(), Err(share)).await;
        let mut full = tonic::Status::resource_exhausted(
            "deploy queue is full: the validator has created no block while the shard moved on",
        );
        full.metadata_mut()
            .insert("retry-after", "7".parse().unwrap());
        let replacement = TestValidator::start_with_grpc(validator_status(), Err(full)).await;
        let prepared = prepared_transfer(original.endpoint());
        let saved = serde_json::to_vec(&prepared).unwrap();
        let error = ClaimNode::submit(&submission_service(&[&original, &replacement]), &saved)
            .await
            .unwrap_err();
        let summary = error.downcast_ref::<ConfirmedRefusals>().unwrap();
        assert_eq!(summary.fresh_cause, Some(QueueCause::ValidatorIdle));
        assert_eq!(summary.wait, Duration::from_secs(12));
        assert_eq!(
            QueueCause::from_refusal(error.downcast_ref::<node_cli::Error>().unwrap()),
            Some(QueueCause::DeployerShare)
        );

        let lost = TestValidator::start(validator_status(), Err(tonic::Code::Unavailable)).await;
        let error = ClaimNode::submit(
            &submission_service(&[&original, &replacement, &lost]),
            &saved,
        )
        .await
        .unwrap_err();
        assert!(error.downcast_ref::<ConfirmedRefusals>().is_none());
        assert!(matches!(
            error.downcast_ref::<node_cli::Error>(),
            Some(node_cli::Error::Grpc { .. })
        ));
    }

    #[tokio::test]
    async fn the_worst_refusal_does_not_depend_on_validator_order() {
        // A queue-local refusal clears on a later request; a permanent refusal
        // needs attention. The reported code must not follow the inventory order.
        let temporary = protobuf_bytes(1, &protobuf_bytes(1, b"deploy_pool_busy: full"));
        let permanent = protobuf_bytes(1, &protobuf_bytes(1, b"deploy_too_large: over limit"));
        for (first, second) in [
            (temporary.clone(), permanent.clone()),
            (permanent.clone(), temporary.clone()),
        ] {
            let original = TestValidator::start_with_response(validator_status(), Ok(first)).await;
            let replacement =
                TestValidator::start_with_response(validator_status(), Ok(second)).await;
            let prepared = prepared_transfer(original.endpoint());
            let node = submission_service(&[&original, &replacement]);
            let error = ClaimNode::submit(&node, &serde_json::to_vec(&prepared).unwrap())
                .await
                .unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref::<node_cli::Error>(),
                    Some(node_cli::Error::DeployAdmissionRefused {
                        reason: DeployAdmissionReason::TooLarge,
                        ..
                    })
                ),
                "{error:#}"
            );
        }
    }

    #[tokio::test]
    async fn unverifiable_validators_report_that_nothing_was_submitted() {
        let mut status = validator_status();
        status["networkId"] = serde_json::json!("another-chain");
        let original = TestValidator::start(status.clone(), Ok("unused".into())).await;
        let replacement = TestValidator::start(status, Ok("unused".into())).await;
        let prepared = prepared_transfer(original.endpoint());
        let node = submission_service(&[&original, &replacement]);
        let error = ClaimNode::submit(&node, &serde_json::to_vec(&prepared).unwrap())
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<NotSubmitted>().is_some(), "{error:#}");
        assert!(
            format!("{error:#}").contains("No validator accepted the deploy for submission"),
            "{error:#}"
        );
        for validator in [&original, &replacement] {
            assert!(validator.submitted.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn unconfigured_legacy_endpoint_is_skipped_even_when_reachable() {
        let mut prepared = prepared_transfer(String::new());
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        let retired = TestValidator::start(validator_status(), Ok(id.clone())).await;
        prepared.endpoint = retired.endpoint();
        let replacement = TestValidator::start(validator_status(), Ok(id)).await;
        let mut config = submission_config(&[&replacement]);
        config.observer_host = "127.0.0.1".into();
        config.observer_http_port = replacement.socket.http_port;
        let node = test_service(config);
        ClaimNode::submit(&node, &legacy_transfer(&prepared))
            .await
            .unwrap();
        assert!(retired.submitted.lock().unwrap().is_empty());
        assert_eq!(
            *replacement.submitted.lock().unwrap(),
            vec![prepared.signed]
        );
    }

    #[tokio::test]
    async fn legacy_recovery_without_verified_observer_identity_never_submits() {
        let observer = TestValidator::start(serde_json::Value::Null, Ok("unused".into())).await;
        let original = TestValidator::start(validator_status(), Ok("unused".into())).await;
        let replacement = TestValidator::start(validator_status(), Ok("unused".into())).await;
        let prepared = prepared_transfer(original.endpoint());
        let mut config = submission_config(&[&original, &replacement]);
        config.observer_host = observer.socket.host.clone();
        config.observer_http_port = observer.socket.http_port;
        let node = test_service(config);
        let saved = legacy_transfer(&prepared);
        let error = ClaimNode::submit(&node, &saved).await.unwrap_err();
        assert!(error
            .to_string()
            .contains("Invalid observer status for legacy claim recovery"));
        assert!(original.submitted.lock().unwrap().is_empty());
        assert!(replacement.submitted.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn incompatible_or_unready_validators_never_receive_the_saved_deploy() {
        for (field, value) in [
            ("networkId", serde_json::json!("another-chain")),
            ("shardId", serde_json::json!("another-shard")),
            ("version", serde_json::json!({"api": "2.0", "node": "test"})),
            ("nativeTokenDecimals", serde_json::json!(8)),
            ("isReady", serde_json::json!(false)),
            ("isValidator", serde_json::json!(false)),
            ("isReadOnly", serde_json::json!(true)),
            ("isReady", serde_json::Value::Null),
            ("nativeTokenDecimals", serde_json::Value::Null),
        ] {
            let mut status = validator_status();
            status[field] = value;
            let original = TestValidator::start(status.clone(), Ok("unused".into())).await;
            let replacement = TestValidator::start(status, Ok("unused".into())).await;
            let node = submission_service(&[&original, &replacement]);
            let saved = serde_json::to_vec(&prepared_transfer(original.endpoint())).unwrap();
            assert!(ClaimNode::submit(&node, &saved).await.is_err(), "{field}");
            assert!(original.submitted.lock().unwrap().is_empty(), "{field}");
            assert!(replacement.submitted.lock().unwrap().is_empty(), "{field}");
        }
    }

    #[tokio::test]
    async fn redirected_or_ambiguous_status_cannot_vouch_for_the_original_validator() {
        let mut prepared = prepared_transfer(String::new());
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        let mut original = TestValidator::start(serde_json::Value::Null, Ok(id.clone())).await;
        let replacement = TestValidator::start(validator_status(), Ok(id)).await;
        prepared.endpoint = original.endpoint();
        let saved = serde_json::to_vec(&prepared).unwrap();
        let location = format!(
            "http://127.0.0.1:{}/api/status",
            replacement.socket.http_port
        );
        let (port, redirect) = serve(Router::new().route(
            "/api/status",
            get(move || {
                let redirect = axum::response::Redirect::temporary(&location);
                async move { redirect }
            }),
        ))
        .await;
        original.socket.http_port = port;
        let node = submission_service(&[&original, &replacement]);
        ClaimNode::submit(&node, &saved).await.unwrap();

        // The inventory is fixed when the service starts, so the ambiguous
        // entry needs its own service. Appending it keeps the original first
        // in the lookup.
        let mut ambiguous = submission_config(&[&original, &replacement]);
        let mut conflicting = original.socket.clone();
        conflicting.http_port = replacement.socket.http_port;
        ambiguous.node_sockets.push(conflicting);
        let node = test_service(ambiguous);
        ClaimNode::submit(&node, &saved).await.unwrap();
        assert!(original.submitted.lock().unwrap().is_empty());
        assert_eq!(
            *replacement.submitted.lock().unwrap(),
            vec![prepared.signed.clone(), prepared.signed]
        );
        redirect.abort();
    }

    #[tokio::test]
    async fn inventory_changes_after_startup_are_ignored() {
        let mut prepared = prepared_transfer(String::new());
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        let original = TestValidator::start(validator_status(), Ok(id)).await;
        prepared.endpoint = original.endpoint();
        let saved = serde_json::to_vec(&prepared).unwrap();
        let mut node = test_service(submission_config(&[&original]));

        // A conflicting entry added after startup would reject the only
        // validator if the inventory were read at call time.
        let mut conflicting = original.socket.clone();
        conflicting.http_port = 1;
        node.config.node_sockets.push(conflicting);

        ClaimNode::submit(&node, &saved).await.unwrap();
        assert_eq!(
            *original.submitted.lock().unwrap(),
            vec![prepared.signed.clone()]
        );
    }

    #[tokio::test]
    async fn unverifiable_validators_leave_the_pending_reservation_intact() {
        let mut prepared = prepared_transfer(String::new());
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        let original = TestValidator::start(serde_json::Value::Null, Ok(id.clone())).await;
        let mut status = validator_status();
        status["isReadOnly"] = serde_json::json!(true);
        let replacement = TestValidator::start(status, Ok(id.clone())).await;
        prepared.endpoint = original.endpoint();
        let saved = serde_json::to_vec(&prepared).unwrap();
        let mut config = submission_config(&[&original, &replacement]);
        let (port, observer) = serve(Router::new().route(
            "/api/deploy-finalization-status/{id}",
            get(|| async { Json(serde_json::json!({"state": "Pending", "rejection_count": 0})) }),
        ))
        .await;
        config.observer_host = "127.0.0.1".into();
        config.observer_http_port = port;
        let node = test_service(config);

        let root = std::env::temp_dir().join(format!("faucet-claims-{}", uuid::Uuid::new_v4()));
        let store = crate::services::claims::ClaimStore::open(&root, "A")
            .await
            .unwrap();
        let path = root.join("41/recipient.json"); // Hex-encoded network namespace "A".
        let journal = serde_json::to_vec(&serde_json::json!({
            "amount": "10", "deploy_id": id, "signed": saved
        }))
        .unwrap();
        std::fs::write(&path, &journal).unwrap();

        assert!(ClaimNode::submit(&node, &saved).await.is_err());
        let amount = 10u32.into();
        assert!(matches!(
            store.claim(&node, "recipient", &amount, &amount).await,
            Err(crate::services::claims::ClaimError::Submission { deploy_id, .. }) if deploy_id == id
        ));
        assert!(matches!(
            store.claim(&node, "recipient", &amount, &amount).await,
            Err(crate::services::claims::ClaimError::RetryDeferred { deploy_id, .. })
                if deploy_id == id
        ));
        let mut persisted: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(persisted
            .as_object_mut()
            .unwrap()
            .remove("retry_at")
            .is_some());
        assert!(persisted
            .as_object_mut()
            .unwrap()
            .remove("reserved_at")
            .is_some());
        assert_eq!(
            persisted,
            serde_json::from_slice::<serde_json::Value>(&journal).unwrap()
        );
        assert!(original.submitted.lock().unwrap().is_empty());
        assert!(replacement.submitted.lock().unwrap().is_empty());
        std::fs::remove_dir_all(root).unwrap();
        observer.abort();
    }

    #[tokio::test]
    async fn replacement_search_continues_after_metadata_and_submission_errors() {
        let original = TestValidator::start(serde_json::Value::Null, Ok("unused".into())).await;
        let prepared = prepared_transfer(original.endpoint());
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        let invalid = TestValidator::start(serde_json::Value::Null, Ok("unused".into())).await;
        let overloaded =
            TestValidator::start(validator_status(), Err(tonic::Code::ResourceExhausted)).await;
        let replacement = TestValidator::start(validator_status(), Ok(id)).await;
        let node = submission_service(&[&original, &invalid, &overloaded, &replacement]);
        ClaimNode::submit(&node, &serde_json::to_vec(&prepared).unwrap())
            .await
            .unwrap();
        assert!(original.submitted.lock().unwrap().is_empty());
        assert!(invalid.submitted.lock().unwrap().is_empty());
        assert_eq!(
            *overloaded.submitted.lock().unwrap(),
            vec![prepared.signed.clone()]
        );
        assert_eq!(
            *replacement.submitted.lock().unwrap(),
            vec![prepared.signed]
        );
    }

    #[tokio::test]
    async fn all_failed_submissions_return_an_error_and_keep_the_original_deploy() {
        let original =
            TestValidator::start(validator_status(), Err(tonic::Code::InvalidArgument)).await;
        let replacement =
            TestValidator::start(validator_status(), Err(tonic::Code::Internal)).await;
        let prepared = prepared_transfer(original.endpoint());
        let node = submission_service(&[&original, &replacement]);
        let saved = serde_json::to_vec(&prepared).unwrap();
        let id = ClaimNode::deploy_id(&node, &saved).unwrap();
        assert!(ClaimNode::submit(&node, &saved).await.is_err());
        assert_eq!(ClaimNode::deploy_id(&node, &saved).unwrap(), id);
        for validator in [&original, &replacement] {
            assert_eq!(
                *validator.submitted.lock().unwrap(),
                vec![prepared.signed.clone()]
            );
        }
    }

    #[test]
    fn finalized_deploy_with_rejected_transfer_is_an_error() {
        let failed = serde_json::json!({
            "errored": false, "isFinalized": true, "systemDeployError": "",
            "transfers": [{"amount": "10000000000000000000000", "success": false, "failReason": "Insufficient funds"}]
        });
        assert_eq!(
            deploy_failure(&failed),
            (Some("Insufficient funds".into()), false)
        );
        let success = serde_json::json!({
            "errored": false, "isFinalized": true, "systemDeployError": "",
            "transfers": [{"amount": "10000000000000000000000", "success": true, "failReason": ""}]
        });
        assert_eq!(deploy_failure(&success), (None, false));
    }

    #[tokio::test]
    async fn reconciliation_alerts_on_vault_rejection_without_deploy_polling() {
        let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new()
            .route("/api/status", get(|| async { Json(validator_status()) }))
            .route("/api/deploy-finalization-status/{id}", get(|| async {
                Json(serde_json::json!({"state": "Finalized", "rejection_count": 0, "latest_block_hash": "abcd"}))
            }))
            .route("/api/deploy/{id}", get(|| async {
                Json(serde_json::json!({
                    "errored": false, "systemDeployError": "",
                    "transfers": [{"success": false, "failReason": "Insufficient funds"}]
                }))
            }))
            .route("/alerts", post(move |Json(payload): Json<serde_json::Value>| {
                let sender = sender.clone();
                async move {
                    sender.send(payload).unwrap();
                    axum::http::StatusCode::OK
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut config = AppConfig::from_env().unwrap();
        config.observer_host = "127.0.0.1".into();
        config.observer_http_port = port;
        config.alerts_enabled = true;
        config.mattermost_webhook_url = Some(crate::config::Secret::new(format!(
            "http://127.0.0.1:{port}/alerts"
        )));
        let node = test_service(config);
        let prepared = prepared_transfer(String::new());
        let saved = serde_json::to_vec(&prepared).unwrap();
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        assert!(
            matches!(ClaimNode::status(&node, &id, &saved).await.unwrap(), ClaimStatus::Finalized(block) if block == "abcd")
        );
        let payload = tokio::time::timeout(Duration::from_secs(5), received.recv())
            .await
            .unwrap()
            .unwrap();
        let text = payload["text"].as_str().unwrap();
        assert!(text.contains("Deploy failed"));
        assert!(text.contains("Insufficient funds"));
        assert!(text.contains(&id));
        assert_eq!(node.metrics.snapshot().deploy_failures_total, 1);
        server.abort();
    }

    #[tokio::test]
    async fn missing_deploy_detail_does_not_override_finalized_status() {
        let app = Router::new()
            .route("/api/status", get(|| async { Json(validator_status()) }))
            .route("/api/deploy-finalization-status/{id}", get(|| async {
                Json(serde_json::json!({"state": "Finalized", "rejection_count": 0, "latest_block_hash": "abcd"}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut config = AppConfig::from_env().unwrap();
        config.observer_host = "127.0.0.1".into();
        config.observer_http_port = port;
        config.alerts_enabled = false;
        let node = test_service(config);
        let prepared = prepared_transfer(String::new());
        let saved = serde_json::to_vec(&prepared).unwrap();
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        assert!(
            matches!(ClaimNode::status(&node, &id, &saved).await.unwrap(), ClaimStatus::Finalized(block) if block == "abcd")
        );
        server.abort();
    }

    #[tokio::test]
    async fn direct_grpc_balance_succeeds_while_http_pool_is_offline() {
        // Return one Par containing Expr.g_int = 42 (sint64 zigzag encoding).
        let par = protobuf_bytes(5, &[0x10, 84]);
        let mut result = protobuf_bytes(1, &par);
        result.extend(protobuf_bytes(2, &protobuf_bytes(1, b"abcd")));
        let message = protobuf_bytes(2, &result);
        let grpc = Router::new().fallback(move || async move { grpc_response(message) });
        let (port, server) = serve(grpc).await;
        let mut config = AppConfig::from_env().unwrap();
        config.observer_host = "127.0.0.2".into();
        config.observer_http_port = port;
        config.observer_grpc_host = Some("127.0.0.1".into());
        config.observer_grpc_port = port;
        let node = test_service(config);
        assert_eq!(
            node.get_balance("1111222222222222222222222222222222222222")
                .await
                .unwrap(),
            "42"
        );
        server.abort();
    }

    #[tokio::test]
    async fn unavailable_grpc_uses_exact_http_balance_for_lookup_and_admission() {
        const ADDRESS: &str = "1111222222222222222222222222222222222222";
        const WIDE: &str = "340282366920938463463374607431768211456";
        let body = |address: &str, balance: &str| {
            serde_json::json!({
                "address": address, "balance": balance, "blockHash": "abcd", "blockNumber": 12
            })
        };
        for (reply, expected) in [
            (body(ADDRESS, WIDE), Some(WIDE)),
            (body(ADDRESS, "0"), Some("0")),
            (body("another-address", "0"), None),
            (body(ADDRESS, "-1"), None),
            (
                serde_json::json!({"address": ADDRESS, "balance": "0"}),
                None,
            ),
        ] {
            let app = Router::new().route(
                "/api/balance/{address}",
                get(move || async move { Json(reply) }),
            );
            let (port, http) = serve(app).await;
            let mut config = AppConfig::from_env().unwrap();
            config.observer_host = "127.0.0.1".into();
            config.observer_http_port = port;
            // The HTTP listener is bound only to 127.0.0.1.
            config.observer_grpc_host = Some("127.0.0.2".into());
            config.observer_grpc_port = port;
            let node = test_service(config);
            assert_eq!(node.get_balance(ADDRESS).await.ok().as_deref(), expected);
            assert_eq!(
                ClaimNode::balance(&node, ADDRESS, None)
                    .await
                    .ok()
                    .as_deref(),
                expected
            );
            http.abort();
            http.await.unwrap_err();
            assert!(node.get_balance(ADDRESS).await.is_err());
        }
    }

    #[tokio::test]
    async fn only_availability_statuses_trigger_http_balance_fallback() {
        let address = "1111222222222222222222222222222222222222";
        let app = Router::new().route(
            "/api/balance/{address}",
            get(move || async move {
                Json(serde_json::json!({
                    "address": address, "balance": "7", "blockHash": "abcd", "blockNumber": 12
                }))
            }),
        );
        let (http_port, http) = serve(app).await;
        for (status, fallback) in [
            (tonic::Code::Unavailable, true),
            (tonic::Code::DeadlineExceeded, true),
            (tonic::Code::Unimplemented, true),
            (tonic::Code::PermissionDenied, false),
            (tonic::Code::InvalidArgument, false),
        ] {
            let grpc = Router::new().fallback(move || async move {
                tonic::Status::new(status, "test status").into_http::<axum::body::Body>()
            });
            let (grpc_port, grpc) = serve(grpc).await;
            let mut config = AppConfig::from_env().unwrap();
            config.observer_host = "127.0.0.1".into();
            config.observer_grpc_host = None;
            config.observer_http_port = http_port;
            config.observer_grpc_port = grpc_port;
            let node = test_service(config);
            let result = node.get_balance(address).await;
            if fallback {
                assert_eq!(result.unwrap(), "7");
            } else {
                assert!(
                    matches!(result.unwrap_err().downcast_ref::<node_cli::Error>(),
                    Some(node_cli::Error::Grpc { status: response, .. }) if response.code() == status)
                );
            }
            grpc.abort();
        }
        http.abort();
    }

    #[tokio::test]
    async fn public_balance_only_falls_back_when_grpc_is_unsupported() {
        let address = "1111222222222222222222222222222222222222";
        let http_requests = Arc::new(AtomicUsize::new(0));
        let requests = http_requests.clone();
        let app = Router::new().route(
            "/api/balance/{address}",
            get(move || {
                let requests = requests.clone();
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({
                        "address": address, "balance": "7", "blockHash": "abcd", "blockNumber": 12
                    }))
                }
            }),
        );
        let (http_port, http) = serve(app).await;
        for (code, message) in [
            (
                tonic::Code::Unavailable,
                "exploratory query capacity is busy",
            ),
            (tonic::Code::Unavailable, "node unavailable"),
            (tonic::Code::DeadlineExceeded, "deadline exceeded"),
            (tonic::Code::Unimplemented, "method unimplemented"),
        ] {
            let grpc_requests = Arc::new(AtomicUsize::new(0));
            let requests = grpc_requests.clone();
            let app = Router::new().fallback(move || {
                let requests = requests.clone();
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    tonic::Status::new(code, message).into_http::<axum::body::Body>()
                }
            });
            let (grpc_port, grpc) = serve(app).await;
            let mut config = AppConfig::from_env().unwrap();
            config.observer_host = "127.0.0.1".into();
            config.observer_grpc_host = None;
            config.observer_http_port = http_port;
            config.observer_grpc_port = grpc_port;
            config.exploratory_retry_budget_sec = 20;
            let node = test_service(config);
            let before = http_requests.load(Ordering::SeqCst);
            let result = node.get_public_balance(address).await;
            assert_eq!(grpc_requests.load(Ordering::SeqCst), 1, "{message}");
            if code == tonic::Code::Unimplemented {
                assert_eq!(result.unwrap(), "7");
                assert_eq!(http_requests.load(Ordering::SeqCst), before + 1);
            } else {
                assert!(matches!(
                    result.unwrap_err().downcast_ref::<node_cli::Error>(),
                    Some(node_cli::Error::Grpc { status, .. }) if status.code() == code
                ));
                assert_eq!(http_requests.load(Ordering::SeqCst), before, "{message}");
            }
            grpc.abort();
        }
        http.abort();
    }

    #[tokio::test]
    async fn finalized_claim_rejects_lagging_observer_and_reads_later_spending() {
        let height = Arc::new(AtomicI64::new(19));
        let response_height = height.clone();
        let app = Router::new().route("/api/balance/{address}", get(
            move |Query(query): Query<HashMap<String, String>>| {
                let response_height = response_height.clone();
                async move {
                    let pinned = query.contains_key("block_hash");
                    Json(serde_json::json!({
                        "address": "1111222222222222222222222222222222222222",
                        "balance": if pinned { "10" } else { "9" },
                        "blockHash": if pinned { "abcd" } else { "ef01" },
                        "blockNumber": if pinned { 20 } else { response_height.load(Ordering::SeqCst) }
                    }))
                }
            }
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut config = AppConfig::from_env().unwrap();
        config.observer_host = "127.0.0.1".into();
        config.observer_http_port = port;
        let node = test_service(config);
        let address = "1111222222222222222222222222222222222222";
        assert!(ClaimNode::balance(&node, address, Some("abcd"))
            .await
            .is_err());
        height.store(21, Ordering::SeqCst);
        assert_eq!(
            ClaimNode::balance(&node, address, Some("abcd"))
                .await
                .unwrap(),
            "9"
        );
        server.abort();
    }

    #[tokio::test]
    async fn unsupported_observer_is_an_error_instead_of_pending() {
        let app = Router::new().route(
            "/api/deploy-finalization-status/{id}",
            get(|| async { axum::http::StatusCode::NOT_FOUND }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut config = AppConfig::from_env().unwrap();
        config.observer_host = "127.0.0.1".into();
        config.observer_http_port = port;
        let node = test_service(config);
        let prepared = prepared_transfer(String::new());
        let saved = serde_json::to_vec(&prepared).unwrap();
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        let error = ClaimNode::status(&node, &id, &saved).await.err().unwrap();
        assert!(error.to_string().contains("HTTP 404"));
        assert!(error
            .to_string()
            .contains("/api/deploy-finalization-status/{id}"));
        assert!(node.get_deploy_info("abcd".into()).await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn unknown_deploy_with_http_200_pending_remains_recoverable() {
        let app = Router::new().route(
            "/api/deploy-finalization-status/{id}",
            get(|Path(id): Path<String>| async move {
                assert!(!id.is_empty());
                assert!(id.bytes().all(|c| c.is_ascii_hexdigit()));
                Json(serde_json::json!({"state": "Pending", "rejection_count": 0, "latest_block_hash": null}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut config = AppConfig::from_env().unwrap();
        config.observer_host = "127.0.0.1".into();
        config.observer_http_port = port;
        let node = test_service(config);
        let prepared = prepared_transfer(String::new());
        let saved = serde_json::to_vec(&prepared).unwrap();
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        assert!(matches!(
            ClaimNode::status(&node, &id, &saved).await.unwrap(),
            ClaimStatus::Pending
        ));
        server.abort();
    }

    #[tokio::test]
    async fn deploy_status_rejects_errors_and_malformed_responses() {
        for (code, body) in [
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "observer unavailable",
            ),
            (axum::http::StatusCode::OK, "not JSON"),
        ] {
            let app = Router::new().route(
                "/api/deploy-finalization-status/{id}",
                get(move || async move { (code, body) }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut config = AppConfig::from_env().unwrap();
            config.observer_host = "127.0.0.1".into();
            config.observer_http_port = port;
            let node = test_service(config);
            let prepared = prepared_transfer(String::new());
            let saved = serde_json::to_vec(&prepared).unwrap();
            let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
                .unwrap()
                .id();
            assert!(ClaimNode::status(&node, &id, &saved).await.is_err());
            server.abort();
        }
    }

    #[tokio::test]
    async fn reconciliation_posts_the_exact_saved_deploy_and_keeps_pending() {
        let reply = Arc::new(Mutex::new(finalization("Pending", 0, None, None)));
        let chain = Arc::new(Mutex::new(chain_status(Some(30), Some(10), Some(400))));
        let captured = Arc::new(Mutex::new(None));
        let (port, observer) = reconciliation_observer(reply, chain, captured.clone()).await;
        let node = observer_service(port);
        let prepared = prepared_transfer(String::new());
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        assert!(matches!(
            claim_status(&node, &prepared).await.unwrap(),
            ClaimStatus::Pending
        ));

        let body = captured.lock().unwrap().clone().unwrap();
        assert_eq!(body["data"]["term"], "Nil");
        assert_eq!(body["data"]["phloPrice"], "1");
        assert_eq!(body["data"]["phloLimit"], 50_000);
        assert_eq!(body["data"]["validAfterBlockNumber"], 10);
        assert_eq!(body["data"]["shardId"], "root");
        assert_eq!(
            body["data"]["expiration_timestamp"],
            serde_json::Value::Null
        );
        assert_eq!(body["signature"], id);
        assert_eq!(body["sigAlgorithm"], "secp256k1");
        let deployer = body["deployer"].as_str().unwrap();
        assert_eq!(deployer.len(), 130);
        assert!(deployer.bytes().all(|byte| byte.is_ascii_hexdigit()));

        // The observer decodes and verifies these fields; the round trip must
        // keep the original signature and every signed value.
        let request: f1r3fly_models::rust::deploy_request::DeployRequest =
            serde_json::from_value(body.clone()).unwrap();
        let signed = request.to_signed().unwrap();
        assert_eq!(
            signed
                .sig
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
            id
        );
        assert_eq!(signed.data.term, "Nil");
        assert_eq!(signed.data.phlo_limit, 50_000);
        assert_eq!(signed.data.valid_after_block_number, 10);
        assert_eq!(signed.data.shard_id, "root");
        observer.abort();
    }

    #[tokio::test]
    async fn reconciliation_forwards_signed_parameters_exactly() {
        use f1r3fly_crypto::rust::private_key::PrivateKey;
        use f1r3fly_crypto::rust::signatures::secp256k1::Secp256k1;
        use f1r3fly_crypto::rust::signatures::signed::Signed;
        use f1r3fly_models::rust::deploy_parameters::{DeployParameter, RholangValue};
        use prost::Message as _;

        let parameters = vec![
            DeployParameter {
                name: "input".into(),
                value: RholangValue::List(vec![RholangValue::Int(-42), RholangValue::Nil]),
            },
            DeployParameter {
                name: "label".into(),
                value: RholangValue::String("faucet".into()),
            },
        ];
        let signed = Signed::create(
            DeployData {
                term: "Nil".into(),
                time_stamp: 1,
                phlo_price: 1.into(),
                phlo_limit: 50_000,
                valid_after_block_number: 10,
                shard_id: node_cli::deploy::DEFAULT_SHARD_ID.into(),
                expiration_timestamp: None,
                parameters: parameters.clone(),
            },
            Box::new(Secp256k1),
            PrivateKey::from_bytes(&[1; 32]),
        )
        .unwrap();
        let proto = DeployData::to_proto(signed);
        let prepared = PreparedTransfer {
            signed: proto.encode_to_vec(),
            endpoint: String::new(),
            compatibility: Some(
                TransferCompatibility::from_status(
                    &serde_json::from_value(validator_status()).unwrap(),
                )
                .unwrap(),
            ),
        };

        let reply = Arc::new(Mutex::new(finalization("Pending", 0, None, None)));
        let chain = Arc::new(Mutex::new(chain_status(Some(30), Some(10), Some(400))));
        let captured = Arc::new(Mutex::new(None));
        let (port, observer) = reconciliation_observer(reply, chain, captured.clone()).await;
        let node = observer_service(port);
        assert!(matches!(
            claim_status(&node, &prepared).await.unwrap(),
            ClaimStatus::Pending
        ));

        let body = captured.lock().unwrap().clone().unwrap();
        assert_eq!(
            body["data"]["parameters"],
            serde_json::to_value(&parameters).unwrap()
        );
        let request: f1r3fly_models::rust::deploy_request::DeployRequest =
            serde_json::from_value(body).unwrap();
        assert_eq!(request.to_signed().unwrap().data.parameters, parameters);
        observer.abort();
    }

    #[tokio::test]
    async fn observer_lag_and_delayed_inclusion_stay_pending_until_finalized() {
        let reply = Arc::new(Mutex::new(finalization("Pending", 0, None, None)));
        let chain = Arc::new(Mutex::new(chain_status(Some(30), Some(10), Some(400))));
        let captured = Arc::new(Mutex::new(None));
        let (port, observer) = reconciliation_observer(reply.clone(), chain, captured).await;
        let node = observer_service(port);
        let prepared = prepared_transfer(String::new());

        // A resolved floor below the expiry bound does not prove anything:
        // delayed inclusion is still possible.
        let basis_hash = "ab".repeat(32);
        *reply.lock().unwrap() = finalization("Pending", 0, None, Some((&basis_hash, 306)));
        assert!(matches!(
            claim_status(&node, &prepared).await.unwrap(),
            ClaimStatus::Pending
        ));

        // Missing history leaves the basis unresolved.
        *reply.lock().unwrap() = finalization("Pending", 0, None, None);
        assert!(matches!(
            claim_status(&node, &prepared).await.unwrap(),
            ClaimStatus::Pending
        ));

        // A delayed inclusion answers Finalized and keeps the inclusion block.
        let block = "cd".repeat(32);
        *reply.lock().unwrap() = finalization("Finalized", 0, Some(&block), None);
        assert!(matches!(
            claim_status(&node, &prepared).await.unwrap(),
            ClaimStatus::Finalized(hash) if hash == block
        ));
        observer.abort();
    }

    #[tokio::test]
    async fn expiry_boundary_and_evidence_are_verified() {
        let reply = Arc::new(Mutex::new(finalization("Expired", 0, None, None)));
        let chain = Arc::new(Mutex::new(chain_status(Some(30), Some(10), Some(400))));
        let captured = Arc::new(Mutex::new(None));
        let (port, observer) =
            reconciliation_observer(reply.clone(), chain.clone(), captured).await;
        let node = observer_service(port);
        let prepared = prepared_transfer(String::new());
        let hash = "ab".repeat(32);

        // validAfter(10) + lifespan(30) + maxParentDepth(10) + 256 = 306.
        *reply.lock().unwrap() = finalization("Expired", 0, None, Some((&hash, 306)));
        assert!(matches!(
            claim_status(&node, &prepared).await.unwrap(),
            ClaimStatus::Pending
        ));

        // A basis ahead of this observer's own finalized tip is not canonical
        // evidence yet.
        *reply.lock().unwrap() = finalization("Expired", 0, None, Some((&hash, 307)));
        *chain.lock().unwrap() = chain_status(Some(30), Some(10), Some(306));
        assert!(matches!(
            claim_status(&node, &prepared).await.unwrap(),
            ClaimStatus::Pending
        ));

        // bound + 1 with a finalized basis releases the reservation.
        *chain.lock().unwrap() = chain_status(Some(30), Some(10), Some(307));
        assert!(matches!(
            claim_status(&node, &prepared).await.unwrap(),
            ClaimStatus::Expired
        ));

        // Unlimited contestability never proves expiry.
        *chain.lock().unwrap() = chain_status(Some(30), Some(i64::from(i32::MAX)), Some(400));
        assert!(matches!(
            claim_status(&node, &prepared).await.unwrap(),
            ClaimStatus::Pending
        ));

        // Missing chain parameters keep the reservation until they are known.
        for chain_status in [
            chain_status(None, Some(10), Some(400)),
            chain_status(Some(30), None, Some(400)),
            chain_status(Some(30), Some(10), None),
            chain_status(Some(30), Some(10), Some(-1)),
        ] {
            *chain.lock().unwrap() = chain_status;
            assert!(matches!(
                claim_status(&node, &prepared).await.unwrap(),
                ClaimStatus::Pending
            ));
        }

        // An incomplete or malformed basis is unresolved, not proof.
        *chain.lock().unwrap() = chain_status(Some(30), Some(10), Some(400));
        for basis in [
            serde_json::json!({"basis_block_hash": hash, "basis_block_height": null}),
            serde_json::json!({"basis_block_hash": null, "basis_block_height": 307}),
            serde_json::json!({"basis_block_hash": "abcd", "basis_block_height": 307}),
        ] {
            *reply.lock().unwrap() = finalization("Expired", 0, None, None);
            reply
                .lock()
                .unwrap()
                .as_object_mut()
                .unwrap()
                .extend(basis.as_object().unwrap().clone());
            assert!(matches!(
                claim_status(&node, &prepared).await.unwrap(),
                ClaimStatus::Pending
            ));
        }

        // The observer must not reconcile a deploy for another network or shard.
        *reply.lock().unwrap() = finalization("Expired", 0, None, Some((&hash, 307)));
        for (field, value, expected) in [
            ("networkId", "another-chain", "network"),
            ("shardId", "another-shard", "shard"),
        ] {
            let mut foreign = chain_status(Some(30), Some(10), Some(400));
            foreign[field] = serde_json::json!(value);
            *chain.lock().unwrap() = foreign;
            let error = claim_status(&node, &prepared).await.err().unwrap();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
        observer.abort();
    }

    #[tokio::test]
    async fn register_expired_without_display_fields_is_terminal() {
        let reply = Arc::new(Mutex::new(finalization("Expired", 0, None, None)));
        let chain = Arc::new(Mutex::new(chain_status(Some(30), Some(10), Some(400))));
        let captured = Arc::new(Mutex::new(None));
        let (port, observer) = reconciliation_observer(reply.clone(), chain, captured).await;
        let node = observer_service(port);
        let prepared = prepared_transfer(String::new());

        // A basis-less Expired is the node's write-once terminal register
        // verdict. Its display fields may be empty when the recorded inclusion
        // block is no longer DAG-visible, so they are not proof conditions.
        assert!(matches!(
            claim_status(&node, &prepared).await.unwrap(),
            ClaimStatus::Expired
        ));

        // The display fields do not change the terminal verdict.
        *reply.lock().unwrap() = finalization("Expired", 1, None, None);
        assert!(matches!(
            claim_status(&node, &prepared).await.unwrap(),
            ClaimStatus::Expired
        ));
        let block = "ef".repeat(32);
        *reply.lock().unwrap() = finalization("Expired", 0, Some(&block), None);
        assert!(matches!(
            claim_status(&node, &prepared).await.unwrap(),
            ClaimStatus::Expired
        ));
        observer.abort();
    }

    #[tokio::test]
    async fn observers_without_reconciliation_keep_the_register_lookup() {
        let chain = Arc::new(Mutex::new(validator_status()));
        let app = Router::new()
            .route(
                "/api/status",
                get({
                    let chain = chain.clone();
                    move || {
                        let status = chain.lock().unwrap().clone();
                        async move { Json(status) }
                    }
                }),
            )
            .route(
                "/api/deploy-finalization-status/{id}",
                get(|| async {
                    Json(serde_json::json!({"state": "Expired", "rejection_count": 0}))
                }),
            );
        let (port, observer) = serve(app).await;
        let node = observer_service(port);
        let prepared = prepared_transfer(String::new());
        assert!(matches!(
            claim_status(&node, &prepared).await.unwrap(),
            ClaimStatus::Expired
        ));

        chain.lock().unwrap()["networkId"] = "another-chain".into();
        let error = claim_status(&node, &prepared)
            .await
            .err()
            .expect("expected reconciliation error");
        assert!(error.to_string().contains("Observer network"), "{error:#}");

        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        let saved = legacy_transfer(&prepared);
        let error = ClaimNode::status(&node, &id, &saved)
            .await
            .err()
            .expect("expected reconciliation error");
        assert!(
            error.to_string().contains("original network identity"),
            "{error:#}"
        );
        observer.abort();
    }

    #[tokio::test]
    async fn reconciliation_405_falls_back_to_the_register_lookup() {
        let app = Router::new()
            .route("/api/status", get(|| async { Json(validator_status()) }))
            .route(
                "/api/deploy-finalization-status",
                get(|| async { Json(serde_json::json!({"state": "Pending"})) }),
            )
            .route(
                "/api/deploy-finalization-status/{id}",
                get(|| async {
                    Json(serde_json::json!({"state": "Expired", "rejection_count": 0}))
                }),
            );
        let (port, observer) = serve(app).await;
        let node = observer_service(port);
        let prepared = prepared_transfer(String::new());
        assert!(matches!(
            claim_status(&node, &prepared).await.unwrap(),
            ClaimStatus::Expired
        ));
        observer.abort();
    }

    #[tokio::test]
    async fn signature_only_claim_status_rejects_redirects() {
        let app = Router::new()
            .route("/api/status", get(|| async { Json(validator_status()) }))
            .route(
                "/api/deploy-finalization-status/{id}",
                get(|| async { axum::response::Redirect::temporary("/other-status") }),
            )
            .route(
                "/other-status",
                get(|| async { Json(serde_json::json!({"state":"Expired","rejection_count":0})) }),
            );
        let (port, observer) = serve(app).await;
        let node = observer_service(port);
        let prepared = prepared_transfer(String::new());
        let error = claim_status(&node, &prepared)
            .await
            .err()
            .expect("expected reconciliation error");
        assert!(error.to_string().contains("HTTP 307"), "{error:#}");
        observer.abort();
    }

    #[tokio::test]
    async fn reconciliation_server_error_keeps_the_reservation() {
        let app = Router::new().route(
            "/api/deploy-finalization-status",
            post(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
        );
        let (port, observer) = serve(app).await;
        let node = observer_service(port);
        let prepared = prepared_transfer(String::new());
        let error = claim_status(&node, &prepared).await.err().unwrap();
        assert!(error.to_string().contains("HTTP 500"), "{error:#}");
        observer.abort();
    }

    #[tokio::test]
    async fn legacy_journal_rejects_terminal_verdicts_without_original_network_identity() {
        let reply = Arc::new(Mutex::new(finalization("Pending", 0, None, None)));
        let mut foreign_network = chain_status(Some(30), Some(10), Some(400));
        foreign_network["networkId"] = "another-chain".into();
        let chain = Arc::new(Mutex::new(foreign_network));
        let captured = Arc::new(Mutex::new(None));
        let (port, observer) = reconciliation_observer(reply.clone(), chain, captured).await;
        let mut node = observer_service(port);
        node.config.expected_shard_id = Some("root".into());
        let prepared = prepared_transfer(String::new());
        let id = node_cli::SignedDeploy::from_bytes(&prepared.signed)
            .unwrap()
            .id();
        let saved = legacy_transfer(&prepared);

        // An unresolved observation can still keep the legacy claim pending.
        assert!(matches!(
            ClaimNode::status(&node, &id, &saved).await.unwrap(),
            ClaimStatus::Pending
        ));

        let basis_hash = "ab".repeat(32);
        let inclusion = "ef".repeat(32);
        for (state, block, basis) in [
            ("Expired", None, Some((basis_hash.as_str(), 307))),
            ("Expired", None, None),
            ("Failed", None, None),
            ("Finalized", Some(inclusion.as_str()), None),
        ] {
            *reply.lock().unwrap() = finalization(state, 0, block, basis);
            let error = ClaimNode::status(&node, &id, &saved)
                .await
                .err()
                .expect("expected reconciliation error");
            assert!(
                error.to_string().contains("original network identity"),
                "{state}: {error:#}"
            );
        }

        *reply.lock().unwrap() = finalization("Expired", 0, None, Some((&basis_hash, 307)));
        let root = std::env::temp_dir().join(format!("faucet-claims-{}", uuid::Uuid::new_v4()));
        let claims = crate::services::claims::ClaimStore::open(&root, "A")
            .await
            .unwrap();
        let path = root.join("41").join("recipient.json");
        let journal =
            serde_json::to_vec(&serde_json::json!({"amount":"10", "deploy_id":id, "signed":saved}))
                .unwrap();
        std::fs::write(&path, &journal).unwrap();
        let amount = num_bigint::BigUint::from(10_u8);
        assert!(matches!(
            claims.claim(&node, "recipient", &amount, &amount).await,
            Err(crate::services::claims::ClaimError::Unavailable(error))
                if error.to_string().contains("original network identity")
        ));
        assert_eq!(std::fs::read(path).unwrap(), journal);
        observer.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn faucet_shard_pin_rejects_foreign_reconciled_expiry() {
        let basis_hash = "ab".repeat(32);
        let reply = Arc::new(Mutex::new(finalization(
            "Expired",
            0,
            None,
            Some((&basis_hash, 307)),
        )));
        let chain = Arc::new(Mutex::new(chain_status(Some(30), Some(10), Some(400))));
        let captured = Arc::new(Mutex::new(None));
        let (port, observer) = reconciliation_observer(reply, chain, captured).await;
        let mut node = observer_service(port);
        node.config.expected_shard_id = Some("another-shard".into());
        let prepared = prepared_transfer(String::new());
        let error = claim_status(&node, &prepared).await.err().unwrap();
        assert!(error.to_string().contains("FAUCET_SHARD_ID"), "{error:#}");
        observer.abort();
    }
}
