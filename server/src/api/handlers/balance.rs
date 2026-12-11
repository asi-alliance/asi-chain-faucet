use crate::{
    api::models::{ApiResult, BalanceResponse, ErrorResponse},
    AppState,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Json},
};
use node_cli::vault::validate_address;
use tracing::{debug, error};

pub async fn balance_handler(
    State(state): State<AppState>,
    Path(address): Path<String>,
) -> ApiResult<BalanceResponse> {
    debug!("FAUCET: Balance request received for address: {}", address);

    validate_address(&address).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::validation_error(&e.to_string())),
        )
            .into_response()
    })?;

    match state.node.get_balance(&address).await {
        Ok(balance) => {
            debug!(
                "FAUCET: Balance retrieval successful for {}: {}",
                address, balance
            );
            Ok(Json(BalanceResponse { balance }))
        }
        Err(e) => {
            error!("FAUCET: Balance retrieval failed: {}", e);
            Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new(
                    "FAUCET: Balance retrieval failed".to_string(),
                    Some(e.to_string()),
                )),
            )
                .into_response())
        }
    }
}
