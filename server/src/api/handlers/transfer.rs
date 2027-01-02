use crate::{
    api::{
        middleware::{
            captcha::CaptchaError,
            transfer_limits::{
                extend_retry_after, TransferAdmission, TransferAudit, TransferClient,
            },
        },
        models::{ErrorResponse, TransferRequest, TransferResponse},
    },
    services::{
        claims::ClaimError,
        node_cli::{temporary_admission_refusal, NotSubmitted, QueueCause},
    },
    AppState,
};
use axum::{
    extract::State,
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Json, Response},
    Extension, Json as RequestJson,
};
use f1r3fly_rholang::rust::interpreter::util::vault_address::VaultAddress;
use std::time::Duration;
use tracing::Instrument;

// Four Base58 prefix characters plus at most 50 for the 36-byte hash
// and checksum. Bound the decode work and the stored recipient keys.
const MAX_VAULT_ADDRESS_LEN: usize = 54;

// Keep the audit outcome aligned with the API's error classification without
// logging free-form error details or parsing the response body.
#[derive(Clone)]
struct ClaimFailure(&'static str, Option<String>);

#[axum::debug_handler]
pub async fn transfer_handler(
    State(state): State<AppState>,
    Extension(admission): Extension<TransferAdmission>,
    Extension(client): Extension<TransferClient>,
    RequestJson(request): RequestJson<TransferRequest>,
) -> Response {
    if request.to_address.len() > MAX_VAULT_ADDRESS_LEN {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::validation_error(
                "Vault address is too long.",
            )),
        )
            .into_response();
    }
    if let Err(error) = VaultAddress::parse(&request.to_address) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::validation_error(&error)),
        )
            .into_response();
    }

    let wallet = request.to_address;
    let record = |outcome, deploy_id| TransferAudit {
        wallet: wallet.clone(),
        deploy_id,
        outcome,
    };
    // Keep verified wallet attribution for denials without reserving the
    // recipient, touching the journal or submitting a deploy.
    let failure = match client.captcha {
        Ok(()) => None,
        Err(CaptchaError::Invalid) => Some((
            StatusCode::FORBIDDEN,
            "captcha_invalid",
            "Complete CAPTCHA verification and try again.",
        )),
        Err(CaptchaError::Unavailable) => Some((
            StatusCode::SERVICE_UNAVAILABLE,
            "captcha_unavailable",
            "Verification is unavailable. Try again later.",
        )),
    };
    if let Some((status, code, details)) = failure {
        let response = (
            status,
            Json(ErrorResponse::new(code.into(), Some(details.into()))),
        )
            .into_response();
        return record(code, None).attach(response);
    }
    let retry_at = match admission.check_recipient(&wallet) {
        Ok(deadline) => deadline,
        Err(response) => return record("recipient_rate_limited", None).attach(response),
    };
    let claim = state
        .claims
        .claim(
            state.node.as_ref(),
            &wallet,
            &state.config.faucet_amount,
            &state.config.faucet_max_balance,
        )
        .instrument(tracing::info_span!(
            target: "asi_faucet::claim",
            "claim",
            request_id = %client.request_id,
            client_ip = %client.client_ip,
            wallet = %wallet,
        ))
        .await;
    match claim {
        Ok(id) => record("submitted", Some(id.clone())).attach(
            Json(TransferResponse {
                deploy_id: Some(id),
            })
            .into_response(),
        ),
        Err(error) => {
            let mut response = error.into_response();
            extend_retry_after(&mut response, retry_at);
            let ClaimFailure(code, id) = response
                .extensions_mut()
                .remove::<ClaimFailure>()
                .unwrap_or(ClaimFailure("claim_error", None));
            record(code, id).attach(response)
        }
    }
}

impl IntoResponse for ClaimError {
    fn into_response(self) -> Response {
        let (status, code, details, audit_deploy_id) = match self {
            ClaimError::Busy => (
                StatusCode::CONFLICT,
                "claim_busy",
                "A claim for this address is being processed. Retry shortly.",
                None,
            ),
            ClaimError::Ineligible => (
                StatusCode::BAD_REQUEST,
                "claim_ineligible",
                "Address balance must be strictly below the pre-claim eligibility threshold.",
                None,
            ),
            ClaimError::Unavailable { error, deploy_id } => {
                tracing::error!(%error, "Claim could not be reconciled or persisted");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "claim_unavailable",
                    "Claim unavailable. Any existing reservation is retained; retry later.",
                    deploy_id,
                )
            }
            ClaimError::WaitingForFreshDeploy {
                deploy_id,
                cause,
                retry_after,
            } => {
                return SubmissionError {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    code: "deploy_queue_full",
                    details:
                        "The queue refused the previous deploy. Retry after the indicated wait."
                            .into(),
                    cause: Some(cause),
                    retry_after: Some(retry_after),
                    deploy_id,
                }
                .into_response();
            }
            ClaimError::RetryDeferred {
                deploy_id,
                retry_after,
            } => {
                let seconds = retry_after
                    .as_secs()
                    .saturating_add(u64::from(retry_after.subsec_nanos() > 0));
                return SubmissionError {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    code: "deploy_submission_unknown",
                    details: "The saved claim is pending. Retry after the indicated wait.".into(),
                    cause: None,
                    retry_after: Some(Duration::from_secs(seconds)),
                    deploy_id,
                }
                .into_response();
            }
            ClaimError::Submission {
                deploy_id,
                error,
                prior_acceptance_possible,
            } => {
                return SubmissionError::classify(deploy_id, &error, prior_acceptance_possible)
                    .into_response()
            }
        };
        (
            status,
            Extension(ClaimFailure(code, audit_deploy_id)),
            Json(ErrorResponse::new(code.into(), Some(details.into()))),
        )
            .into_response()
    }
}

/// A submission failure as the client sees it. Every variant returns the
/// journaled `deploy_id`, because the reservation survives the failure.
struct SubmissionError {
    status: StatusCode,
    code: &'static str,
    cause: Option<QueueCause>,
    details: String,
    deploy_id: String,
    retry_after: Option<Duration>,
}

impl SubmissionError {
    fn classify(deploy_id: String, error: &anyhow::Error, prior_acceptance_possible: bool) -> Self {
        let (status, code, details, retry_after) = match error.downcast_ref::<node_cli::Error>() {
            Some(node_cli::Error::DeployAdmissionRefused {
                reason,
                message,
                retry_after,
                ..
            }) => (
                if temporary_admission_refusal(*reason) {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::BAD_GATEWAY
                },
                reason.code(),
                message.clone(),
                *retry_after,
            ),
            Some(node_cli::Error::NodeRejected { message, .. }) if !message.trim().is_empty() => (
                // The faucet's own deploy was refused, not the client's request.
                StatusCode::BAD_GATEWAY,
                "deploy_rejected",
                message.clone(),
                None,
            ),
            // A pre-send failure is conclusive if every earlier attempt was also refused or unsent.
            _ if !prior_acceptance_possible && error.downcast_ref::<NotSubmitted>().is_some() => (
                StatusCode::SERVICE_UNAVAILABLE,
                "deploy_not_submitted",
                "No validator passed verification for this attempt. The saved claim remains reserved.".into(),
                None,
            ),
            _ => (
                StatusCode::BAD_GATEWAY,
                "deploy_submission_unknown",
                "Submission could not be confirmed. The saved claim remains reserved.".into(),
                None,
            ),
        };
        Self {
            status,
            code,
            cause: error
                .downcast_ref::<node_cli::Error>()
                .and_then(QueueCause::from_refusal),
            details,
            deploy_id,
            retry_after,
        }
    }

    fn into_response(self) -> Response {
        let mut body =
            ErrorResponse::new(self.code.into(), Some(self.details)).with_deploy_id(self.deploy_id);
        body.cause = self.cause;
        let audit = ClaimFailure(self.code, body.deploy_id.clone());
        let mut response = (self.status, Extension(audit), Json(body)).into_response();
        if let Some(retry_after) = self.retry_after {
            if let Ok(seconds) = HeaderValue::from_str(&retry_after.as_secs().to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, seconds);
            }
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use node_cli::DeployAdmissionReason;

    /// Render a claim failure the way the handler does: status, headers, body.
    async fn render(error: ClaimError) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
        let response = error.into_response();
        let audit = response.extensions().get::<ClaimFailure>().unwrap().clone();
        let status = response.status();
        let headers = response.headers().clone();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], audit.0);
        assert_eq!(body["deploy_id"].as_str(), audit.1.as_deref());
        (status, headers, body)
    }

    #[tokio::test]
    async fn claim_failures_use_short_codes_and_safe_details() {
        for (error, expected_status, expected_code, expected_details) in [
            (
                ClaimError::Busy,
                StatusCode::CONFLICT,
                "claim_busy",
                "A claim for this address is being processed. Retry shortly.",
            ),
            (
                ClaimError::Ineligible,
                StatusCode::BAD_REQUEST,
                "claim_ineligible",
                "Address balance must be strictly below the pre-claim eligibility threshold.",
            ),
            (
                anyhow::anyhow!("journal fsync failed for /srv/faucet/claims").into(),
                StatusCode::SERVICE_UNAVAILABLE,
                "claim_unavailable",
                "Claim unavailable. Any existing reservation is retained; retry later.",
            ),
        ] {
            let (status, headers, body) = render(error).await;
            assert_eq!(status, expected_status);
            assert_eq!(body["error"], expected_code);
            assert_eq!(body["details"], expected_details);
            assert_ne!(body["error"], body["details"]);
            assert!(!body["details"]
                .as_str()
                .unwrap()
                .contains("journal fsync failed"));
            assert!(body.get("deploy_id").is_none());
            assert!(headers.get(header::RETRY_AFTER).is_none());
        }
    }

    #[tokio::test]
    async fn reconciliation_id_is_for_audit_only() {
        let response = ClaimError::Unavailable {
            error: anyhow::anyhow!("observer offline"),
            deploy_id: Some("saved-deploy".into()),
        }
        .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let audit = response.extensions().get::<ClaimFailure>().unwrap();
        assert_eq!(audit.0, "claim_unavailable");
        assert_eq!(audit.1.as_deref(), Some("saved-deploy"));
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "claim_unavailable");
        assert!(body.get("deploy_id").is_none());
    }

    #[tokio::test]
    async fn refusals_report_the_reason_and_original_id() {
        for (reason, expected) in [
            (
                DeployAdmissionReason::PoolBusy,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                DeployAdmissionReason::AdmissionBusy,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                DeployAdmissionReason::OutsideWindow,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (DeployAdmissionReason::TooLarge, StatusCode::BAD_GATEWAY),
            (DeployAdmissionReason::Expired, StatusCode::BAD_GATEWAY),
            (
                DeployAdmissionReason::QueueFull,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                DeployAdmissionReason::DeployerShareFull,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                DeployAdmissionReason::QueueNodeUnavailable,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                DeployAdmissionReason::QueueStopped,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let (status, headers, body) = render(ClaimError::Submission {
                prior_acceptance_possible: false,
                deploy_id: "original-id".into(),
                error: node_cli::Error::DeployAdmissionRefused {
                    deploy_id: "original-id".into(),
                    reason,
                    message: "Declined".into(),
                    retry_after: None,
                    congestion: None,
                }
                .into(),
            })
            .await;
            assert_eq!(status, expected, "{reason}");
            assert_eq!(body["error"], reason.code());
            assert_eq!(body["deploy_id"], "original-id");
            assert!(headers.get(header::RETRY_AFTER).is_none(), "{reason}");
        }
    }

    #[tokio::test]
    async fn queue_causes_are_optional_and_machine_readable() {
        use node_cli::QueueCongestion::*;
        use DeployAdmissionReason::{DeployerShareFull, QueueFull};
        for (reason, congestion, expected) in [
            (QueueFull, Some(Validator), Some("validator")),
            (QueueFull, Some(ValidatorIdle), Some("validator_idle")),
            (QueueFull, Some(Shard), Some("shard")),
            (QueueFull, Some(Storage), Some("storage")),
            (DeployerShareFull, None, Some("deployer_share")),
            (QueueFull, None, None),
        ] {
            let (_, _, body) = render(ClaimError::Submission {
                prior_acceptance_possible: false,
                deploy_id: "id".into(),
                error: node_cli::Error::DeployAdmissionRefused {
                    deploy_id: "id".into(),
                    reason,
                    congestion,
                    message: "full".into(),
                    retry_after: None,
                }
                .into(),
            })
            .await;
            assert_eq!(
                body.get("cause").map(|cause| cause.as_str().unwrap()),
                expected
            );
        }
    }

    #[tokio::test]
    async fn a_queue_retry_hint_becomes_a_retry_after_header() {
        let (status, headers, body) = render(ClaimError::Submission {
            prior_acceptance_possible: false,
            deploy_id: "original-id".into(),
            error: node_cli::Error::DeployAdmissionRefused {
                deploy_id: "original-id".into(),
                reason: DeployAdmissionReason::QueueFull,
                message: "Queue is full".into(),
                retry_after: Some(Duration::from_secs(7)),
                congestion: None,
            }
            .into(),
        })
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"], "deploy_queue_full");
        assert_eq!(headers[header::RETRY_AFTER], "7");
    }

    #[tokio::test]
    async fn pending_retry_returns_the_original_id_and_rounded_wait() {
        let (status, headers, body) = render(ClaimError::RetryDeferred {
            deploy_id: "saved-deploy".into(),
            retry_after: Duration::from_millis(1500),
        })
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(headers[header::RETRY_AFTER], "2");
        assert_eq!(body["error"], "deploy_submission_unknown");
        assert_eq!(body["deploy_id"], "saved-deploy");
    }

    #[tokio::test]
    async fn unknown_submission_returns_the_original_id() {
        let (status, _, body) = render(ClaimError::Submission {
            prior_acceptance_possible: false,
            deploy_id: "original-id".into(),
            error: anyhow::anyhow!("Transport error"),
        })
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"], "deploy_submission_unknown");
        assert_eq!(body["deploy_id"], "original-id");
    }

    #[tokio::test]
    async fn an_untyped_rejection_is_an_upstream_failure() {
        let (status, _, body) = render(ClaimError::Submission {
            prior_acceptance_possible: false,
            deploy_id: "original-id".into(),
            error: node_cli::Error::NodeRejected {
                operation: "doDeploy",
                message: "Phlo price below node minimum".into(),
            }
            .into(),
        })
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"], "deploy_rejected");
        assert_eq!(body["deploy_id"], "original-id");
    }

    #[tokio::test]
    async fn a_deploy_that_never_left_the_faucet_is_not_an_unknown_outcome() {
        let (status, _, body) = render(ClaimError::Submission {
            prior_acceptance_possible: false,
            deploy_id: "original-id".into(),
            error: anyhow::Error::new(NotSubmitted::new(anyhow::anyhow!(
                "Validator has incompatible network, shard, API version or token decimals"
            ))),
        })
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"], "deploy_not_submitted");
        assert_eq!(body["deploy_id"], "original-id");
    }
}
