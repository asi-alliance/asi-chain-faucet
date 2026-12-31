use crate::{
    api::models::{ApiResult, BalanceResponse, ErrorResponse},
    AppState,
};
use axum::{
    extract::{Path, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Json, Response},
    Extension,
};
use f1r3fly_rholang::rust::interpreter::util::vault_address::VaultAddress;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
use tracing::warn;

const MAX_BALANCE_TTL: Duration = Duration::from_secs(60);
const MAX_CACHED_BALANCES: usize = 4096;
const MAX_WAITERS: usize = 32;
const BUSY_RETRY_AFTER_SECONDS: &str = "3";

type BalanceResult = Result<String, ()>;

#[derive(Default)]
pub(crate) struct BalanceReads(Mutex<BalanceReadState>);

#[derive(Default)]
struct BalanceReadState {
    balances: HashMap<String, CachedBalance>,
    expiration_order: VecDeque<String>,
    active: Option<InFlightBalance>,
}

struct CachedBalance {
    balance: String,
    expires_at: Instant,
}

struct InFlightBalance {
    address: String,
    waiters: Vec<oneshot::Sender<BalanceResult>>,
}

enum BalanceRead {
    Cached(String),
    Start(oneshot::Receiver<BalanceResult>),
    Join(oneshot::Receiver<BalanceResult>),
    Busy,
}

impl BalanceReadState {
    fn admit(&mut self, address: &str, now: Instant) -> BalanceRead {
        while let Some(oldest) = self.expiration_order.front() {
            if self.balances[oldest].expires_at > now {
                break;
            }
            let oldest = self.expiration_order.pop_front().unwrap();
            self.balances.remove(&oldest);
        }
        if let Some(cached) = self.balances.get(address) {
            return BalanceRead::Cached(cached.balance.clone());
        }

        // Bound misses across all client IPs. Repeated reads of the same address
        // can join the active operation without spending another Observer slot.
        if let Some(active) = &mut self.active {
            if active.address != address {
                return BalanceRead::Busy;
            }
            active.waiters.retain(|sender| !sender.is_closed());
            if active.waiters.len() == MAX_WAITERS {
                return BalanceRead::Busy;
            }
            let (sender, receiver) = oneshot::channel();
            active.waiters.push(sender);
            return BalanceRead::Join(receiver);
        }

        let (sender, receiver) = oneshot::channel();
        self.active = Some(InFlightBalance {
            address: address.to_owned(),
            waiters: vec![sender],
        });
        BalanceRead::Start(receiver)
    }

    fn complete(
        &mut self,
        result: &BalanceResult,
        now: Instant,
        cooldown: Duration,
    ) -> Vec<oneshot::Sender<BalanceResult>> {
        let active = self
            .active
            .take()
            .expect("an admitted balance read is active");
        if let Ok(balance) = result {
            if self.balances.len() == MAX_CACHED_BALANCES {
                let oldest = self.expiration_order.pop_front().unwrap();
                self.balances.remove(&oldest);
            }
            self.expiration_order.push_back(active.address.clone());
            self.balances.insert(
                active.address,
                CachedBalance {
                    balance: balance.clone(),
                    expires_at: now + cooldown.min(MAX_BALANCE_TTL),
                },
            );
        }
        active.waiters
    }
}

fn temporarily_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (
                header::RETRY_AFTER,
                HeaderValue::from_static(BUSY_RETRY_AFTER_SECONDS),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        Json(ErrorResponse::new(
            "balance_unavailable".into(),
            Some("The public balance is temporarily unavailable.".into()),
        )),
    )
        .into_response()
}

pub(crate) async fn balance_handler(
    State(state): State<AppState>,
    Extension(reads): Extension<Arc<BalanceReads>>,
    Path(address): Path<String>,
) -> ApiResult<BalanceResponse> {
    let address = VaultAddress::parse(&address)
        .map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::validation_error(&error.to_string())),
            )
                .into_response()
        })?
        .to_base58();

    let read = reads.0.lock().unwrap().admit(&address, Instant::now());
    let receiver = match read {
        BalanceRead::Cached(balance) => return Ok(Json(BalanceResponse { balance })),
        BalanceRead::Busy => return Err(temporarily_unavailable()),
        BalanceRead::Join(receiver) => receiver,
        BalanceRead::Start(receiver) => {
            // Keep the Observer operation accounted for even if the request
            // that started it disconnects before it completes.
            tokio::spawn(async move {
                let result = state
                    .node
                    .get_public_balance(&address)
                    .await
                    .map_err(|error| {
                        warn!(%error, "Public balance read failed");
                    });
                let waiters = reads.0.lock().unwrap().complete(
                    &result,
                    Instant::now(),
                    state.config.cooldowns.balance_ip,
                );
                for waiter in waiters {
                    let _ = waiter.send(result.clone());
                }
            });
            receiver
        }
    };
    receiver
        .await
        .ok()
        .and_then(Result::ok)
        .map(|balance| Json(BalanceResponse { balance }))
        .ok_or_else(temporarily_unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_miss_runs_and_only_matching_reads_can_join() {
        let mut state = BalanceReadState::default();
        let now = Instant::now();
        let BalanceRead::Start(mut first) = state.admit("a", now) else {
            panic!("expected a miss")
        };
        let BalanceRead::Join(mut second) = state.admit("a", now) else {
            panic!("expected a join")
        };
        assert!(matches!(state.admit("b", now), BalanceRead::Busy));
        let result = Ok("10".into());
        for waiter in state.complete(&result, now, Duration::from_secs(120)) {
            waiter.send(result.clone()).unwrap();
        }
        assert_eq!(first.try_recv(), Ok(Ok("10".into())));
        assert_eq!(second.try_recv(), Ok(Ok("10".into())));
        assert!(matches!(state.admit("a", now), BalanceRead::Cached(value) if value == "10"));
        assert!(matches!(
            state.admit("a", now + MAX_BALANCE_TTL),
            BalanceRead::Start(_)
        ));
    }

    #[test]
    fn shorter_cooldown_expires_the_cached_preview_sooner() {
        let mut state = BalanceReadState::default();
        let now = Instant::now();
        let cooldown = Duration::from_secs(10);
        assert!(matches!(state.admit("a", now), BalanceRead::Start(_)));
        state.complete(&Ok("10".into()), now, cooldown);
        assert!(matches!(
            state.admit("a", now + cooldown),
            BalanceRead::Start(_)
        ));
    }

    #[test]
    fn errors_are_not_cached_and_disconnected_waiters_free_slots() {
        let mut state = BalanceReadState::default();
        let now = Instant::now();
        let BalanceRead::Start(first) = state.admit("a", now) else {
            panic!("expected a miss")
        };
        let waiters: Vec<_> = (1..MAX_WAITERS)
            .map(|_| match state.admit("a", now) {
                BalanceRead::Join(receiver) => receiver,
                _ => panic!("expected a join"),
            })
            .collect();
        assert!(matches!(state.admit("a", now), BalanceRead::Busy));
        drop(first);
        assert!(matches!(state.admit("a", now), BalanceRead::Join(_)));
        drop(waiters);
        state.complete(&Err(()), now, MAX_BALANCE_TTL);
        assert!(matches!(state.admit("a", now), BalanceRead::Start(_)));
    }

    #[test]
    fn a_full_cache_evicts_the_oldest_balance() {
        let mut state = BalanceReadState::default();
        let now = Instant::now();
        for index in 0..=MAX_CACHED_BALANCES {
            assert!(matches!(
                state.admit(&index.to_string(), now),
                BalanceRead::Start(_)
            ));
            state.complete(&Ok(index.to_string()), now, MAX_BALANCE_TTL);
        }
        assert_eq!(state.balances.len(), MAX_CACHED_BALANCES);
        assert!(!state.balances.contains_key("0"));
        assert!(matches!(state.admit("1", now), BalanceRead::Cached(value) if value == "1"));
    }
}
