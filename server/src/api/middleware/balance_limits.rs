use super::transfer_limits::{
    extend_retry_after, rate_limited, request_client_ip, Cooldown, MAX_KEYS_PER_LIMIT,
};
use crate::config::AppConfig;
use axum::{
    extract::{ConnectInfo, Request, State},
    middleware::Next,
    response::Response,
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const BALANCE_IP_INTERVAL: Duration = Duration::from_secs(60);

pub(crate) struct BalanceRateLimit(Mutex<Cooldown<IpAddr>>);

impl BalanceRateLimit {
    pub(crate) fn new() -> Self {
        Self(Mutex::new(Cooldown::new(
            BALANCE_IP_INTERVAL,
            MAX_KEYS_PER_LIMIT,
        )))
    }
}

pub(crate) async fn limit_balance_ip(
    State((config, limit)): State<(Arc<AppConfig>, Arc<BalanceRateLimit>)>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let ip = match request_client_ip(peer, request.headers(), &config) {
        Ok(ip) => ip,
        Err(response) => return response,
    };

    let admitted = limit.0.lock().unwrap().admit(ip, Instant::now());
    match admitted {
        Ok(retry_at) => {
            let mut response = next.run(request).await;
            extend_retry_after(&mut response, retry_at);
            response
        }
        Err(retry_at) => rate_limited(
            "balance_ip_rate_limited",
            "Too many faucet balance requests from this IP address.",
            retry_at,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balance_cooldown_is_per_ip_and_lasts_sixty_seconds() {
        let limit = BalanceRateLimit::new();
        let mut ips = limit.0.lock().unwrap();
        let first = "192.0.2.1".parse().unwrap();
        let second = "192.0.2.2".parse().unwrap();
        let now = Instant::now();
        let deadline = now + Duration::from_secs(60);

        assert_eq!(ips.admit(first, now), Ok(deadline));
        assert_eq!(ips.admit(second, now), Ok(deadline));
        assert_eq!(
            ips.admit(first, now + Duration::from_secs(59)),
            Err(deadline)
        );
        assert_eq!(
            ips.admit(first, deadline),
            Ok(deadline + Duration::from_secs(60))
        );
    }
}
