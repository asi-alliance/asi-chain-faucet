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

pub(super) const MAX_KEYS_PER_LIMIT: usize = 16_384;

pub(crate) struct TransferRateLimits {
    ips: Mutex<Cooldown<IpAddr>>,
    recipients: Mutex<Cooldown<String>>,
}

impl TransferRateLimits {
    pub(crate) fn new(ip: Duration, recipient: Duration) -> Self {
        Self {
            ips: Mutex::new(Cooldown::new(ip, MAX_KEYS_PER_LIMIT)),
            recipients: Mutex::new(Cooldown::new(recipient, MAX_KEYS_PER_LIMIT)),
        }
    }
}

#[derive(Clone)]
pub(crate) struct TransferAdmission {
    limits: Arc<TransferRateLimits>,
    ip_ready_at: Instant,
}

impl TransferAdmission {
    pub(crate) fn check_recipient(&self, address: &str) -> Result<Instant, Response> {
        self.limits
            .recipients
            .lock()
            .unwrap()
            .admit(address.to_owned(), Instant::now())
            .map(|ready_at| ready_at.max(self.ip_ready_at))
            .map_err(|retry_at| {
                rate_limited(
                    "recipient_rate_limited",
                    "Too many faucet requests for this recipient.",
                    retry_at.max(self.ip_ready_at),
                )
            })
    }
}

pub(crate) async fn limit_transfer_ip(
    State((config, limits)): State<(Arc<AppConfig>, Arc<TransferRateLimits>)>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    let ip = match request_client_ip(peer, request.headers(), &config) {
        Ok(ip) => ip,
        Err(response) => return response,
    };

    let admitted = limits.ips.lock().unwrap().admit(ip, Instant::now());
    match admitted {
        Ok(ip_ready_at) => {
            request.extensions_mut().insert(TransferAdmission {
                limits,
                ip_ready_at,
            });
            next.run(request).await
        }
        Err(retry_at) => rate_limited(
            "ip_rate_limited",
            "Too many faucet requests from this IP address.",
            retry_at,
        ),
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
    fn admitted_recipient_keeps_a_longer_ip_deadline_for_retry_hints() {
        let ip = Duration::from_secs(60);
        let admission = TransferAdmission {
            limits: Arc::new(TransferRateLimits::new(ip, Duration::from_secs(5))),
            ip_ready_at: Instant::now() + ip,
        };
        let retry_at = admission.check_recipient("a").unwrap();
        assert_eq!(retry_at, admission.ip_ready_at);
    }

    #[test]
    fn transfer_keys_have_independent_configured_deadlines() {
        let ip = Duration::from_secs(5);
        let recipient = Duration::from_secs(10);
        let limits = TransferRateLimits::new(ip, recipient);
        let now = Instant::now();
        let mut ips = limits.ips.lock().unwrap();
        let mut recipients = limits.recipients.lock().unwrap();
        let peer = "192.0.2.1".parse().unwrap();
        assert_eq!(ips.admit(peer, now), Ok(now + ip));
        assert_eq!(recipients.admit("a".into(), now), Ok(now + recipient));
        assert!(ips.admit(peer, now + ip).is_ok());
        assert_eq!(recipients.admit("a".into(), now + ip), Err(now + recipient));
        assert!(recipients.admit("a".into(), now + recipient).is_ok());
    }

    #[test]
    fn denied_attempts_do_not_extend_the_window_and_new_keys_wait_at_capacity() {
        const IP_INTERVAL: Duration = Duration::from_secs(15);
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
        let retry_at = Instant::now() + Duration::from_secs(30);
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
