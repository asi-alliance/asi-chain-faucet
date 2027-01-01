use crate::{
    api::handlers::{
        balance::BalanceReads, balance_handler, deploy_info_handler, transfer_handler,
    },
    api::middleware::{
        balance_limits::{limit_balance_ip, BalanceRateLimit},
        request_id::RequestIdLayer,
        transfer_limits::{limit_transfer_ip, TransferRateLimits},
    },
    AppState,
};
use axum::http::{
    header::{AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER},
    Method, StatusCode,
};
use axum::{
    middleware::from_fn_with_state,
    response::IntoResponse,
    routing::{get, post},
    Extension, Router,
};
use std::{sync::Arc, time::Duration};
use tower_http::cors::Any;
use tower_http::{
    compression::predicate::SizeAbove, compression::CompressionLayer, cors::CorsLayer,
    limit::RequestBodyLimitLayer, timeout::TimeoutLayer,
};

async fn preflight() -> impl IntoResponse {
    StatusCode::NO_CONTENT
}

async fn monetary_config(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({
        "eligibility_policy": "strict_pre_claim_threshold",
        "native_token_decimals": state.config.native_token_decimals,
        "turnstile_site_key": state.captcha.as_ref().map(|captcha| captcha.site_key()),
        "faucet_amount": state.config.faucet_amount.to_string(),
        "eligibility_ceiling": state.config.faucet_max_balance.to_string(),
    }))
}

pub fn create_router(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([CONTENT_TYPE, AUTHORIZATION])
        .expose_headers([RETRY_AFTER])
        .max_age(Duration::from_secs(60 * 60));

    let body_limit = RequestBodyLimitLayer::new(1024 * 1024);
    let limits = Arc::new(TransferRateLimits::new());
    // Charge the IP before rejecting an oversized transfer body.
    let transfer = post(transfer_handler)
        .route_layer(body_limit)
        .route_layer(from_fn_with_state(
            (state.config.clone(), limits),
            limit_transfer_ip,
        ))
        .options(preflight);
    let balance = get(balance_handler)
        .head(balance_handler)
        .route_layer(Extension(Arc::new(BalanceReads::default())))
        .route_layer(from_fn_with_state(
            (state.config.clone(), Arc::new(BalanceRateLimit::new())),
            limit_balance_ip,
        ))
        .options(preflight);
    let api_routes = Router::new()
        .route("/config", get(monetary_config).options(preflight))
        .route(
            "/deploy/{deploy_id}",
            get(deploy_info_handler)
                .options(preflight)
                .layer(TimeoutLayer::with_status_code(
                    StatusCode::REQUEST_TIMEOUT,
                    Duration::from_secs(7),
                )),
        )
        .route("/balance/{address}", balance)
        .layer(body_limit)
        .route("/transfer", transfer);

    // Transfer uses bounded node-client requests. An outer deadline could
    // cancel submission before an unknown outcome can return the signed ID.
    api_routes
        .layer(cors)
        .layer(RequestIdLayer::new())
        .layer(CompressionLayer::new().compress_when(SizeAbove::new(1024)))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::AppConfig,
        services::{
            alerts::AlertService, claims::ClaimStore, metrics::Metrics, node_cli::NodeCliService,
        },
    };
    use axum::{body::Body, extract::ConnectInfo, http::Request};
    use std::{net::SocketAddr, time::Instant};
    use tower::ServiceExt;

    #[tokio::test]
    async fn balance_limits_and_read_only_access_without_captcha_configuration() {
        let mut config = AppConfig::from_env().unwrap();
        config.observer_host = "127.0.0.1".into();
        config.observer_grpc_host = None;
        config.trusted_proxy_ips = vec!["127.0.0.1".parse().unwrap()];
        config.forwarded_for_hops = std::num::NonZeroU8::new(1).unwrap();
        let node = NodeCliService::new(
            config.clone(),
            AlertService::new(&config),
            Arc::new(Metrics::new()),
        )
        .unwrap();
        let dir =
            std::env::temp_dir().join(format!("faucet-balance-limits-{}", uuid::Uuid::new_v4()));
        let claims = ClaimStore::open(&dir, "balance-test").await.unwrap();
        let router = create_router(AppState {
            captcha: None,
            config: Arc::new(config),
            node: Arc::new(node),
            claims: Arc::new(claims),
            start_time: Instant::now(),
        });
        let request = |method, path: &str, ip| {
            router.clone().oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("x-forwarded-for", ip)
                    .extension(ConnectInfo::<SocketAddr>("127.0.0.1:8080".parse().unwrap()))
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let ip = "198.51.100.1";
        let response = request(Method::OPTIONS, "/balance/invalid", ip)
            .await
            .unwrap();
        assert!(response.status().is_success());
        let response = request(Method::GET, "/balance/invalid", ip).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = request(Method::HEAD, "/balance/another-invalid", ip)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(response.headers().contains_key(RETRY_AFTER));
        let response = request(Method::GET, "/balance/invalid", "198.51.100.2")
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = request(Method::GET, "/config", ip).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let config: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(config.get("turnstile_site_key").unwrap().is_null());

        let key = node_cli::utils::CryptoUtils::serialize_public_key(
            &node_cli::SigningKey::from_hex(&"01".repeat(32))
                .unwrap()
                .public_key(),
            false,
        );
        let wallet = node_cli::utils::CryptoUtils::generate_vault_address(&key).unwrap();
        let payload = serde_json::json!({"to_address": wallet, "captcha_token": "unverified"});
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/transfer")
                    .header("content-type", "application/json")
                    .extension(ConnectInfo::<SocketAddr>("127.0.0.1:8080".parse().unwrap()))
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let log = response
            .extensions()
            .get::<crate::api::middleware::transfer_limits::TransferAudit>()
            .unwrap();
        assert_eq!(log.outcome, "captcha_unavailable");
        assert_eq!(log.wallet, wallet);
        assert!(log.deploy_id.is_none());
        drop(router);
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }
}
