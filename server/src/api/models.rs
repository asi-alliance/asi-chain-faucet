use axum::response::{Json, Response};
use serde::{Deserialize, Serialize};

/// Rendered handler failures. A response type lets an error carry headers such
/// as `Retry-After` in addition to the JSON body.
pub type ApiError = Response;
pub type ApiResult<T> = Result<Json<T>, ApiError>;

#[derive(Deserialize)]
pub struct TransferRequest {
    pub to_address: String,
    pub captcha_token: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct TransferResponse {
    pub deploy_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct BalanceResponse {
    pub balance: String,
}

#[derive(Debug, Serialize)]
pub struct DeployStatusResponse {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: String,
    pub details: Option<String>,
    pub timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deploy_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<crate::services::node_cli::QueueCause>,
}

impl ErrorResponse {
    pub fn new(error: String, details: Option<String>) -> Self {
        Self {
            error,
            details,
            timestamp: time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_else(|_| "unknown".to_string()),
            deploy_id: None,
            cause: None,
        }
    }

    pub fn with_deploy_id(mut self, deploy_id: String) -> Self {
        self.deploy_id = Some(deploy_id);
        self
    }

    pub fn validation_error(message: &str) -> Self {
        Self::new("Validation Error".to_string(), Some(message.to_string()))
    }

    pub fn internal_error(message: &str) -> Self {
        Self::new(
            "Internal Server Error".to_string(),
            Some(message.to_string()),
        )
    }
}
