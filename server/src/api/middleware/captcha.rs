use super::transfer_limits::{Cooldown, MAX_KEYS_PER_LIMIT};
use crate::{config::Secret, AppConfig};
use reqwest::{redirect::Policy, Client};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const SITEVERIFY: &str = "https://challenges.cloudflare.com/turnstile/v0/siteverify";
const ACTION: &str = "faucet_claim";
const MAX_TOKEN_BYTES: usize = 2048;

pub(crate) struct ClaimCaptcha {
    site_key: String,
    secret: Secret,
    hostname: String,
    client: Client,
    slots: Semaphore,
    redeemed: Mutex<Cooldown<[u8; 32]>>,
    endpoint: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CaptchaError {
    Invalid,
    Unavailable,
}

#[derive(Deserialize)]
struct Verification {
    success: bool,
    hostname: Option<String>,
    action: Option<String>,
    cdata: Option<String>,
    #[serde(default, rename = "error-codes")]
    errors: Vec<String>,
}

impl ClaimCaptcha {
    pub(crate) fn from_env() -> anyhow::Result<Option<Self>> {
        let config = (
            AppConfig::parse_env_non_empty("FAUCET_TURNSTILE_SITE_KEY"),
            AppConfig::parse_env_secret("FAUCET_TURNSTILE_SECRET_KEY"),
            AppConfig::parse_env_non_empty("FAUCET_TURNSTILE_HOSTNAME"),
        );
        let (Some(site_key), Some(secret), Some(hostname)) = config else {
            tracing::warn!("Incomplete Turnstile configuration. Faucet transfers are disabled");
            return Ok(None);
        };
        Ok(Some(Self::new(site_key, secret, hostname)?))
    }

    fn new(site_key: String, secret: Secret, hostname: String) -> anyhow::Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(Policy::none())
            .build()?;
        Ok(Self {
            site_key,
            secret,
            hostname,
            client,
            slots: Semaphore::new(32),
            redeemed: Mutex::new(Cooldown::new(Duration::from_secs(300), MAX_KEYS_PER_LIMIT)),
            endpoint: SITEVERIFY.into(),
        })
    }

    #[cfg(test)]
    pub(crate) fn fixture(port: u16) -> Self {
        let mut verifier = Self::new(
            "public-fixture".into(),
            Secret::new("server-fixture".into()),
            "wallet.example".into(),
        )
        .unwrap();
        verifier.endpoint = format!("http://127.0.0.1:{port}/siteverify");
        verifier
    }

    pub(crate) fn site_key(&self) -> &str {
        &self.site_key
    }

    // Only a fingerprint of a successfully verified token enters the replay cache.
    pub(crate) async fn verify(
        &self,
        token: Option<&str>,
        recipient: &str,
        ip: IpAddr,
    ) -> Result<(), CaptchaError> {
        use CaptchaError::{Invalid, Unavailable};
        let token = token
            .filter(|t| {
                !t.is_empty()
                    && t.len() <= MAX_TOKEN_BYTES
                    && t.bytes().all(|b| b.is_ascii_graphic())
            })
            .ok_or(Invalid)?;
        let _slot = self.slots.try_acquire().map_err(|_| Unavailable)?;
        let response = self
            .client
            .post(&self.endpoint)
            .json(&serde_json::json!({
                "secret": self.secret.expose(),
                "response": token,
                "remoteip": ip.to_string(),
            }))
            .send()
            .await
            .map_err(|_| Unavailable)?;
        if !response.status().is_success() {
            return Err(Unavailable);
        }
        let verdict: Verification = response.json().await.map_err(|_| Unavailable)?;
        if !verdict.success {
            return Err(
                if verdict.errors.iter().any(|code| {
                    matches!(
                        code.as_str(),
                        "invalid-input-response"
                            | "missing-input-response"
                            | "timeout-or-duplicate"
                    )
                }) {
                    Invalid
                } else {
                    Unavailable
                },
            );
        }
        let binding = format!("{:x}", Sha256::digest(recipient.as_bytes()));
        if !verdict.errors.is_empty()
            || verdict.action.as_deref() != Some(ACTION)
            || verdict.cdata.as_deref() != Some(binding.as_str())
            || !verdict
                .hostname
                .as_deref()
                .is_some_and(|host| host.eq_ignore_ascii_case(&self.hostname))
        {
            return Err(Invalid);
        }
        // Cover simultaneous redemptions while the provider converges.
        // At capacity refuse new proofs without evicting any live entry.
        let digest = Sha256::digest(token.as_bytes()).into();
        let mut redeemed = self.redeemed.lock().map_err(|_| Unavailable)?;
        match redeemed.admit(digest, Instant::now()) {
            Ok(_) => Ok(()),
            Err(_) if redeemed.contains(&digest) => Err(Invalid),
            Err(_) => Err(Unavailable),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};
    use serde_json::{json, Value};

    #[tokio::test]
    async fn only_an_explicitly_verified_claim_can_pass() {
        let ip = "203.0.113.24".parse().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let captcha = ClaimCaptcha::fixture(listener.local_addr().unwrap().port());
        let provider = Router::new().route("/siteverify", post(|Json(input): Json<Value>| async move {
            assert_eq!(input["remoteip"], "203.0.113.24");
            let mut response = json!({
                "success": true, "hostname": "wallet.example",
                "action": "faucet_claim", "cdata": format!("{:x}", Sha256::digest(b"recipient")),
            });
            match input["response"].as_str().unwrap() {
                "other-host" => response["hostname"] = json!("elsewhere.example"),
                "other-action" => response["action"] = json!("feedback"),
                "no-binding" => response["cdata"] = Value::Null,
                "expired" => response = json!({"success": false, "error-codes": ["timeout-or-duplicate"]}),
                "misconfigured" => response = json!({"success": false, "error-codes": ["invalid-input-secret"]}),
                "malformed" => response = json!({}),
                "valid" => (),
                _ => panic!("a malformed token reached the provider"),
            }
            Json(response)
        }));
        let server = tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });
        let large = "x".repeat(2049);
        for token in [
            None,
            Some(""),
            Some("a b"),
            Some(large.as_str()),
            Some("other-host"),
            Some("other-action"),
            Some("no-binding"),
            Some("expired"),
        ] {
            assert_eq!(
                captcha.verify(token, "recipient", ip).await,
                Err(CaptchaError::Invalid)
            );
        }
        for token in ["misconfigured", "malformed"] {
            assert_eq!(
                captcha.verify(Some(token), "recipient", ip).await,
                Err(CaptchaError::Unavailable)
            );
        }
        let (first, second) = tokio::join!(
            captcha.verify(Some("valid"), "recipient", ip),
            captcha.verify(Some("valid"), "recipient", ip),
        );
        assert!(matches!(
            (first, second),
            (Ok(()), Err(CaptchaError::Invalid)) | (Err(CaptchaError::Invalid), Ok(()))
        ));
        server.abort();
    }
}
