use anyhow::{Context, Result};
use std::time::{Duration, Instant};
use std::{net::SocketAddr, sync::Arc};
use tracing::info;

use crate::{
    api::{create_router, middleware::captcha::ClaimCaptcha},
    config::AppConfig,
    services::{
        alerts::AlertService,
        claims::ClaimStore,
        metrics::{spawn_log_reporter, Metrics},
        node_cli::NodeCliService,
    },
};

#[derive(Clone)]
pub struct AppState {
    pub(crate) captcha: Option<Arc<ClaimCaptcha>>,
    pub config: Arc<AppConfig>,
    pub start_time: Instant,
    pub node: Arc<NodeCliService>,
    pub claims: Arc<ClaimStore>,
}

pub struct Application {
    router: axum::Router,
    config: AppConfig,
    metrics: Arc<Metrics>,
}

impl Application {
    pub async fn build(config: AppConfig) -> Result<Self> {
        config
            .validate()
            .map_err(|e| anyhow::anyhow!("Configuration error: {}", e))?;

        let alerts = AlertService::new(&config);
        let metrics = Arc::new(Metrics::new());

        let claims = Arc::new(
            ClaimStore::open(&config.claims_directory, &config.network_id)
                .await?
                .with_observability(
                    Duration::from_secs(config.claim_overdue_sec.get()),
                    Some(alerts.clone()),
                    metrics.clone(),
                ),
        );

        let state = AppState {
            captcha: ClaimCaptcha::from_env()?.map(Arc::new),
            config: Arc::new(config.clone()),
            start_time: Instant::now(),
            node: Arc::new(NodeCliService::new(
                config.clone(),
                alerts,
                metrics.clone(),
            )?),
            claims,
        };

        let router = create_router(state);

        Ok(Self {
            router,
            config,
            metrics,
        })
    }

    pub async fn run(self) -> Result<()> {
        let addr = self.config.server_address();
        info!("Server starting on {}", addr);

        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .context("Failed to bind to address")?;

        info!("Listening on {}", addr);

        spawn_log_reporter(self.metrics);
        axum::serve(
            listener,
            self.router
                .into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .context("Server error")?;

        Ok(())
    }

    pub fn router(&self) -> &axum::Router {
        &self.router
    }
}
