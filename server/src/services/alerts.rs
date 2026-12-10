use crate::config::AppConfig;
use crate::services::claims::ReservationAlertSink;
use reqwest::Client;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

const SERVICE_NAME: &str = "asi-faucet";
const RECOVERY_GUIDE: &str = concat!(
    "https://github.com/asi-alliance/asi-chain-faucet/blob/dev/",
    "server/CONFIGURATION.md#inspecting-and-recovering-a-stuck-reservation"
);

/// The only events that raise an alert. Throttling is keyed on this enum, so a
/// storm of failures of the same kind collapses into a single message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AlertKind {
    NoReachableNodes,
    TransferDeployFailed,
    DeployFailed,
    PendingClaimOverdue,
}

impl AlertKind {
    fn title(&self) -> &'static str {
        match self {
            AlertKind::NoReachableNodes => "No reachable nodes",
            AlertKind::TransferDeployFailed => "Transfer deploy failed",
            AlertKind::DeployFailed => "Deploy failed",
            AlertKind::PendingClaimOverdue => "Pending claim overdue",
        }
    }
}

/// A single alert occurrence. Carries no secret-bearing fields by construction.
#[derive(Debug)]
pub struct AlertEvent {
    kind: AlertKind,
    error: String,
    context: Vec<(&'static str, String)>,
}

impl AlertEvent {
    pub fn new(kind: AlertKind, error: impl Into<String>) -> Self {
        Self {
            kind,
            error: error.into(),
            context: Vec::new(),
        }
    }

    pub fn with_context(mut self, key: &'static str, value: impl Into<String>) -> Self {
        self.context.push((key, value.into()));
        self
    }
}

#[derive(Serialize)]
struct WebhookPayload {
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel: Option<String>,
}

struct ThrottleState {
    last_sent: Instant,
    suppressed: u32,
}

pub struct AlertService {
    enabled: bool,
    webhook_url: Option<String>,
    channel: Option<String>,
    username: Option<String>,
    environment: String,
    throttle_window: Duration,
    request_timeout: Duration,
    client: Client,
    throttle: Mutex<HashMap<AlertKind, ThrottleState>>,
}

impl AlertService {
    pub fn new(config: &AppConfig) -> Arc<Self> {
        let webhook_url = config
            .mattermost_webhook_url
            .as_ref()
            .map(|url| url.expose().to_string());

        let enabled = config.alerts_enabled && webhook_url.is_some();
        if enabled {
            info!(
                "FAUCET: Alerting enabled (environment={}, throttle={}s)",
                config.alert_environment, config.alert_throttle_sec
            );
        } else {
            info!("FAUCET: Alerting is disabled");
        }

        let request_timeout = Duration::from_secs(config.alert_timeout_sec);
        let client = Client::builder()
            .timeout(request_timeout)
            .build()
            .unwrap_or_else(|e| {
                warn!("FAUCET: Failed to build alert HTTP client: {}", e);
                Client::new()
            });

        Arc::new(Self {
            enabled,
            webhook_url,
            channel: config.mattermost_channel.clone(),
            username: Some(config.mattermost_username.clone()).filter(|name| !name.is_empty()),
            environment: config.alert_environment.clone(),
            throttle_window: Duration::from_secs(config.alert_throttle_sec),
            request_timeout,
            client,
            throttle: Mutex::new(HashMap::new()),
        })
    }

    /// Fire-and-forget: never blocks the caller, never returns an error.
    /// Delivery failures are logged and nothing else.
    pub fn notify(self: &Arc<Self>, event: AlertEvent) {
        if !self.enabled {
            return;
        }

        let Some(suppressed) = self.reserve_slot(event.kind) else {
            return;
        };

        let payload = WebhookPayload {
            text: self.format_message(&event, suppressed),
            username: self.username.clone(),
            channel: self.channel.clone(),
        };

        let service = Arc::clone(self);
        tokio::spawn(async move { service.deliver(payload).await });
    }

    /// Returns the number of repeats suppressed since the last delivery, or
    /// `None` when this alert falls inside the throttle window.
    fn reserve_slot(&self, kind: AlertKind) -> Option<u32> {
        self.reserve_slot_at(kind, Instant::now())
    }

    fn reserve_slot_at(&self, kind: AlertKind, now: Instant) -> Option<u32> {
        let mut throttle = self
            .throttle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        match throttle.get_mut(&kind) {
            Some(state)
                if now.saturating_duration_since(state.last_sent) < self.throttle_window =>
            {
                state.suppressed = state.suppressed.saturating_add(1);
                None
            }
            Some(state) => {
                let suppressed = state.suppressed;
                state.last_sent = now;
                state.suppressed = 0;
                Some(suppressed)
            }
            None => {
                throttle.insert(
                    kind,
                    ThrottleState {
                        last_sent: now,
                        suppressed: 0,
                    },
                );
                Some(0)
            }
        }
    }

    fn format_message(&self, event: &AlertEvent, suppressed: u32) -> String {
        let mut text = format!(
            ":rotating_light: **[{}] {} — {}**\n",
            self.environment,
            SERVICE_NAME,
            event.kind.title()
        );

        text.push_str(&format!("- error: {}\n", event.error));

        for (key, value) in &event.context {
            text.push_str(&format!("- {key}: {value}\n"));
        }

        if suppressed > 0 {
            text.push_str(&format!(
                "- suppressed: {} repeat(s) in the previous {}s window\n",
                suppressed,
                self.throttle_window.as_secs()
            ));
        }

        text
    }

    async fn deliver(&self, payload: WebhookPayload) {
        let Some(url) = self.webhook_url.as_deref() else {
            return;
        };

        let request = self.client.post(url).json(&payload).send();

        match tokio::time::timeout(self.request_timeout, request).await {
            Err(_) => warn!("FAUCET: Alert delivery timed out"),
            Ok(Err(e)) => warn!("FAUCET: Alert delivery failed: {}", e),
            Ok(Ok(response)) if !response.status().is_success() => {
                warn!(
                    "FAUCET: Alert delivery rejected with status {}",
                    response.status()
                )
            }
            Ok(Ok(_)) => {}
        }
    }
}

impl ReservationAlertSink for AlertService {
    fn pending_overdue(self: Arc<Self>, deploy_id: &str, age: Duration, threshold: Duration) {
        // `notify` applies the per-kind throttle, so a retried claim that stays
        // overdue does not repeat the webhook message inside the window.
        self.notify(
            AlertEvent::new(
                AlertKind::PendingClaimOverdue,
                format!(
                    "Pending reservation reached the {}s overdue threshold and remains reserved",
                    threshold.as_secs()
                ),
            )
            .with_context("deploy_id", deploy_id)
            .with_context("age_seconds", age.as_secs().to_string())
            .with_context("overdue_threshold_seconds", threshold.as_secs().to_string())
            .with_context(
                "action",
                "Inspect the claim journal and follow the manual recovery guide",
            )
            .with_context(
                "recovery_guide",
                format!("[Manual recovery guide]({RECOVERY_GUIDE})"),
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};

    fn service(throttle_window: Duration) -> AlertService {
        AlertService {
            enabled: true,
            webhook_url: None,
            channel: None,
            username: None,
            environment: "test".into(),
            throttle_window,
            request_timeout: Duration::from_secs(1),
            client: Client::new(),
            throttle: Mutex::new(HashMap::new()),
        }
    }

    #[test]
    fn repeated_overdue_alerts_are_suppressed_per_kind_and_report_the_count() {
        let service = service(Duration::from_secs(300));
        let start = Instant::now();

        assert_eq!(
            service.reserve_slot_at(AlertKind::PendingClaimOverdue, start),
            Some(0)
        );
        assert_eq!(
            service.reserve_slot_at(
                AlertKind::PendingClaimOverdue,
                start + Duration::from_secs(10)
            ),
            None
        );
        assert_eq!(
            service.reserve_slot_at(
                AlertKind::PendingClaimOverdue,
                start + Duration::from_secs(20)
            ),
            None
        );
        // Another event kind is not suppressed by the overdue window.
        assert_eq!(
            service.reserve_slot_at(AlertKind::DeployFailed, start),
            Some(0)
        );
        // The first message after the window reports both suppressed repeats.
        assert_eq!(
            service.reserve_slot_at(
                AlertKind::PendingClaimOverdue,
                start + Duration::from_secs(301)
            ),
            Some(2)
        );
        assert_eq!(
            service.reserve_slot_at(
                AlertKind::PendingClaimOverdue,
                start + Duration::from_secs(302)
            ),
            None
        );
    }

    #[tokio::test]
    async fn overdue_alert_carries_a_clickable_recovery_guide() {
        let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().route(
            "/alerts",
            post(move |Json(payload): Json<serde_json::Value>| async move {
                sender.send(payload).unwrap();
                axum::http::StatusCode::OK
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut service = service(Duration::from_secs(300));
        service.webhook_url = Some(format!("http://127.0.0.1:{port}/alerts"));
        Arc::new(service).pending_overdue(
            "deploy1",
            Duration::from_secs(120),
            Duration::from_secs(90),
        );
        let payload = tokio::time::timeout(Duration::from_secs(5), received.recv())
            .await
            .unwrap()
            .unwrap();
        let message = payload["text"].as_str().unwrap();
        assert!(message.contains("Pending claim overdue"));
        assert!(message.contains("- deploy_id: deploy1\n"));
        assert!(message.contains("- age_seconds: 120\n"));
        assert!(message.contains("- overdue_threshold_seconds: 90\n"));
        assert!(message.contains("[Manual recovery guide](https://github.com/"));
        assert!(message.contains(&format!("({RECOVERY_GUIDE})")));
        server.abort();
    }
}
