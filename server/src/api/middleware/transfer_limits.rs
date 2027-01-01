use crate::{api::models::ErrorResponse, config::AppConfig};
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use std::{
    collections::{HashMap, VecDeque},
    hash::Hash,
    net::{IpAddr, SocketAddr},
    num::NonZeroU8,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const IP_INTERVAL: Duration = Duration::from_secs(15);
const RECIPIENT_INTERVAL: Duration = Duration::from_secs(30);
pub(super) const MAX_KEYS_PER_LIMIT: usize = 16_384;

pub(crate) struct TransferRateLimits {
    ips: Mutex<Cooldown<IpAddr>>,
    recipients: Mutex<Cooldown<String>>,
    redeemed: Mutex<Cooldown<[u8; 32]>>,
}

impl TransferRateLimits {
    pub(crate) fn new() -> Self {
        Self {
            ips: Mutex::new(Cooldown::new(IP_INTERVAL, MAX_KEYS_PER_LIMIT)),
            recipients: Mutex::new(Cooldown::new(RECIPIENT_INTERVAL, MAX_KEYS_PER_LIMIT)),
            redeemed: Mutex::new(Cooldown::new(Duration::from_secs(300), MAX_KEYS_PER_LIMIT)),
        }
    }
}

#[derive(Clone)]
pub(crate) struct TransferAdmission {
    pub(crate) client_ip: IpAddr,
    limits: Arc<TransferRateLimits>,
    ip_ready_at: Instant,
}

impl TransferAdmission {
    // Cover simultaneous redemptions while the provider converges. Reserve
    // only verified proofs and never evict a live entry to accept a new one.
    pub(crate) fn redeem(&self, fingerprint: [u8; 32]) -> bool {
        self.limits
            .redeemed
            .lock()
            .unwrap()
            .admit(fingerprint, Instant::now())
            .is_ok()
    }

    pub(crate) fn check_recipient(&self, address: &str) -> Result<Instant, Response> {
        self.limits
            .recipients
            .lock()
            .unwrap()
            .admit(address.to_owned(), Instant::now())
            .map_err(|retry_at| {
                rate_limited(
                    "recipient_rate_limited",
                    "Too many faucet requests for this recipient.",
                    retry_at.max(self.ip_ready_at),
                )
            })
    }
}

#[derive(Clone)]
pub(crate) struct TransferAudit {
    pub(crate) wallet: String,
    pub(crate) deploy_id: Option<String>,
    pub(crate) outcome: &'static str,
}

impl TransferAudit {
    pub(crate) fn attach(self, mut response: Response) -> Response {
        response.extensions_mut().insert(self);
        response
    }
}

fn audit(request_id: &str, ip: Option<IpAddr>, response: &Response, fallback: &'static str) {
    let fields = response.extensions().get::<TransferAudit>();
    tracing::info!(
        target: "asi_faucet::claim",
        request_id,
        client_ip = %ip.map(|ip| ip.to_string()).unwrap_or_default(),
        wallet = fields.map(|f| f.wallet.as_str()).unwrap_or_default(),
        deploy_id = fields.and_then(|f| f.deploy_id.as_deref()).unwrap_or_default(),
        outcome = fields.map(|f| f.outcome).unwrap_or(fallback),
        status = response.status().as_u16(),
        "Faucet transfer"
    );
}

pub(crate) async fn limit_transfer_ip(
    State((config, limits)): State<(Arc<AppConfig>, Arc<TransferRateLimits>)>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    // The outer RequestIdLayer replaces any client-provided request ID.
    let request_id = request
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let ip = match request_client_ip(peer, request.headers(), &config) {
        Ok(ip) => ip,
        Err(response) => {
            audit(&request_id, None, &response, "invalid_forwarded_for");
            return response;
        }
    };

    let admitted = limits.ips.lock().unwrap().admit(ip, Instant::now());
    match admitted {
        Ok(ip_ready_at) => {
            request.extensions_mut().insert(TransferAdmission {
                client_ip: ip,
                limits,
                ip_ready_at,
            });
            let response = next.run(request).await;
            audit(&request_id, Some(ip), &response, "invalid_request");
            response
        }
        Err(retry_at) => {
            let response = rate_limited(
                "ip_rate_limited",
                "Too many faucet requests from this IP address.",
                retry_at,
            );
            audit(&request_id, Some(ip), &response, "ip_rate_limited");
            response
        }
    }
}

pub(super) fn request_client_ip(
    peer: SocketAddr,
    headers: &HeaderMap,
    config: &AppConfig,
) -> Result<IpAddr, Response> {
    client_ip(
        peer.ip(),
        headers,
        &config.trusted_proxy_ips,
        config.forwarded_for_hops,
    )
    .ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(
                "invalid_forwarded_for".into(),
                Some("Invalid client IP information from the reverse proxy.".into()),
            )),
        )
            .into_response()
    })
}

fn client_ip(
    peer: IpAddr,
    headers: &HeaderMap,
    trusted_proxies: &[IpAddr],
    hops: NonZeroU8,
) -> Option<IpAddr> {
    let peer = peer.to_canonical();
    if !trusted_proxies.contains(&peer) {
        return Some(peer);
    }

    let mut values = headers.get_all("x-forwarded-for").iter();
    let Some(value) = values.next() else {
        // Direct operator calls can reach the same local listener.
        return Some(peer);
    };
    if values.next().is_some() {
        return None;
    }
    // Proxies append from the right. Anything to the left of the selected
    // suffix can come from the original client.
    let mut addresses = value.to_str().ok()?.rsplit(',');
    let mut client = peer;
    for _ in 0..hops.get() {
        client = addresses.next()?.trim().parse::<IpAddr>().ok()?;
    }
    Some(client.to_canonical())
}

fn seconds_until(deadline: Instant) -> u64 {
    let wait = deadline.saturating_duration_since(Instant::now());
    wait.as_secs() + u64::from(wait.subsec_nanos() != 0)
}

pub(super) fn rate_limited(code: &str, details: &str, retry_at: Instant) -> Response {
    let seconds = seconds_until(retry_at).max(1);
    let error = ErrorResponse::new(
        code.into(),
        Some(format!("{details} Retry in {seconds} s.")),
    );
    (
        StatusCode::TOO_MANY_REQUESTS,
        [
            (header::RETRY_AFTER, HeaderValue::from(seconds)),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        Json(error),
    )
        .into_response()
}

/// Keep a queue or journal backoff, extending it when the local limit is later.
pub(crate) fn extend_retry_after(response: &mut Response, retry_at: Instant) {
    let headers = response.headers_mut();
    let Some(existing) = headers
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
    else {
        return;
    };
    let seconds = seconds_until(retry_at);
    if seconds > existing {
        headers.insert(header::RETRY_AFTER, HeaderValue::from(seconds));
    }
}

pub(super) struct Cooldown<K> {
    interval: Duration,
    capacity: usize,
    deadlines: HashMap<K, Instant>,
    expiration_order: VecDeque<(Instant, K)>,
}

impl<K: Clone + Eq + Hash> Cooldown<K> {
    pub(super) fn new(interval: Duration, capacity: usize) -> Self {
        Self {
            interval,
            capacity,
            deadlines: HashMap::new(),
            expiration_order: VecDeque::new(),
        }
    }

    pub(super) fn admit(&mut self, key: K, now: Instant) -> Result<Instant, Instant> {
        // Entries are inserted under the same lock with a fixed interval,
        // so expiration order matches admission order.
        while let Some((deadline, _)) = self.expiration_order.front() {
            if *deadline > now {
                break;
            }
            let (_, key) = self.expiration_order.pop_front().unwrap();
            self.deadlines.remove(&key);
        }

        if let Some(deadline) = self.deadlines.get(&key) {
            return Err(*deadline);
        }
        if self.deadlines.len() == self.capacity {
            return Err(self.expiration_order.front().unwrap().0);
        }

        let deadline = now + self.interval;
        self.deadlines.insert(key.clone(), deadline);
        self.expiration_order.push_back((deadline, key));
        Ok(deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_log_contains_only_selected_fields() {
        #[derive(Clone, Default)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buffer {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let output = Buffer::default();
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let response = TransferAudit {
            outcome: "submitted",
            wallet: "validated-wallet".into(),
            deploy_id: Some("saved-deploy".into()),
        }
        .attach("private-response-body".into_response());
        tracing::subscriber::with_default(subscriber, || {
            audit(
                "server-request-id",
                Some("203.0.113.9".parse().unwrap()),
                &response,
                "invalid_request",
            );
        });
        let log = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        for expected in [
            "server-request-id",
            "203.0.113.9",
            "validated-wallet",
            "saved-deploy",
            "submitted",
            "status=200",
        ] {
            assert!(log.contains(expected));
        }
        assert!(!log.contains("private-response-body"));
    }

    #[test]
    fn denied_attempts_do_not_extend_the_window_and_new_keys_wait_at_capacity() {
        let mut limiter = Cooldown::new(IP_INTERVAL, 2);
        let now = Instant::now();
        let first = now + IP_INTERVAL;
        let second = first + Duration::from_secs(2);
        assert_eq!(limiter.admit("first", now), Ok(first));
        assert_eq!(
            limiter.admit("second", now + Duration::from_secs(2)),
            Ok(second)
        );
        assert_eq!(
            limiter.admit("first", now + Duration::from_secs(6)),
            Err(first)
        );
        assert_eq!(
            limiter.admit("new", now + Duration::from_secs(7)),
            Err(first)
        );
        assert_eq!(limiter.admit("new", first), Ok(first + IP_INTERVAL));
        assert_eq!(limiter.admit("second", first), Err(second));
        assert_eq!(limiter.admit("first", second), Ok(second + IP_INTERVAL));
    }

    #[test]
    fn only_a_trusted_peer_can_supply_a_forwarded_client_ip() {
        let proxy = "192.0.2.1".parse::<IpAddr>().unwrap();
        let peer = "192.0.2.2".parse::<IpAddr>().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.1, ::ffff:198.51.100.3, 192.0.2.2"),
        );
        let hops = NonZeroU8::new(2).unwrap();
        assert_eq!(client_ip(peer, &headers, &[proxy], hops), Some(peer));
        assert_eq!(
            client_ip(proxy, &headers, &[proxy], hops),
            Some("198.51.100.3".parse().unwrap())
        );
        assert_eq!(
            client_ip(proxy, &HeaderMap::new(), &[proxy], hops),
            Some(proxy)
        );
        headers.append("x-forwarded-for", HeaderValue::from_static("203.0.113.2"));
        assert_eq!(client_ip(proxy, &headers, &[proxy], hops), None);
        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.2"));
        assert_eq!(client_ip(proxy, &headers, &[proxy], hops), None);
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.1, invalid"),
        );
        assert_eq!(client_ip(proxy, &headers, &[proxy], hops), None);
    }

    #[test]
    fn local_backoff_only_extends_an_existing_retry_hint() {
        let retry_at = Instant::now() + RECIPIENT_INTERVAL;
        let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
        extend_retry_after(&mut response, retry_at);
        assert!(!response.headers().contains_key(header::RETRY_AFTER));
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("7"));
        extend_retry_after(&mut response, retry_at);
        let seconds = response.headers()[header::RETRY_AFTER]
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!((8..=30).contains(&seconds));
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        extend_retry_after(&mut response, retry_at);
        assert_eq!(response.headers()[header::RETRY_AFTER], "60");
    }
}
