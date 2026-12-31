use crate::utils::{tokens_to_units, NodeSocket};
use anyhow::Context;
use std::env;
use std::error::Error;
use std::fmt;
use std::net::IpAddr;
use std::num::{NonZeroU32, NonZeroU64, NonZeroU8};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

pub(crate) const DEFAULT_CLAIM_OVERDUE_SEC: NonZeroU64 = NonZeroU64::new(1_800).unwrap();

/// Wrapper for values that must never reach logs. `Debug` prints `***`,
/// so secrets stay masked in `debug!("Server config = {:?}", config)`.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RequestCooldowns {
    pub transfer_ip: Duration,
    pub transfer_recipient: Duration,
    pub balance_ip: Duration,
}

impl RequestCooldowns {
    fn load(read: impl Fn(&str) -> Result<String, env::VarError>) -> anyhow::Result<Self> {
        let seconds = |name: &str, default: u64| -> anyhow::Result<Duration> {
            match read(name) {
                Ok(value) => {
                    let secs = value.trim().parse::<NonZeroU32>().with_context(|| {
                        format!("{name} must be a positive 32-bit integer in seconds")
                    })?;
                    Ok(Duration::from_secs(secs.get().into()))
                }
                Err(env::VarError::NotPresent) => Ok(Duration::from_secs(default)),
                Err(error) => Err(error).with_context(|| format!("Failed to read {name}")),
            }
        };
        Ok(Self {
            transfer_ip: seconds("FAUCET_TRANSFER_IP_COOLDOWN_SEC", 15)?,
            transfer_recipient: seconds("FAUCET_TRANSFER_RECIPIENT_COOLDOWN_SEC", 30)?,
            balance_ip: seconds("FAUCET_BALANCE_IP_COOLDOWN_SEC", 60)?,
        })
    }
}

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub faucet_amount: num_bigint::BigUint,
    pub faucet_max_balance: num_bigint::BigUint,
    pub native_token_decimals: u32,
    pub private_key: Option<Secret>,
    pub claims_directory: std::path::PathBuf,
    pub network_id: String,
    pub expected_shard_id: Option<String>,
    /// Age at which a pending reservation raises an overdue alert. Elapsed
    /// time never releases the reservation.
    pub claim_overdue_sec: NonZeroU64,

    pub node_sockets: Vec<NodeSocket>,
    /// `host:http_port` list, rendered once at startup for alert context.
    /// `Arc<str>` keeps the per-request config clone free of an allocation.
    pub node_hosts_display: Arc<str>,

    pub observer_host: String,
    pub observer_grpc_host: Option<String>,
    pub observer_grpc_port: u16,
    pub observer_http_port: u16,

    pub server_host: String,
    pub server_port: u16,
    pub(crate) trusted_proxy_ips: Vec<IpAddr>,
    pub(crate) forwarded_for_hops: NonZeroU8,
    pub(crate) cooldowns: RequestCooldowns,

    pub deploy_max_wait_sec: u32,
    pub deploy_check_interval_sec: u32,
    pub deploy_phlo_limit: i64,
    /// Max total time spent retrying exploratory queries that the observer
    /// rejected because its exploratory-query capacity was busy. The node
    /// advertises ~15 s, so the default leaves room for a retry past it.
    pub exploratory_retry_budget_sec: u64,

    pub alerts_enabled: bool,
    pub mattermost_webhook_url: Option<Secret>,
    pub mattermost_channel: Option<String>,
    pub mattermost_username: String,
    pub alert_throttle_sec: u64,
    pub alert_timeout_sec: u64,
    pub alert_environment: String,
}

/// Loads `.env` from the working directory or a parent when present.
/// Existing process environment variables keep precedence, and a missing
/// `.env` is expected when configuration is injected directly.
fn load_optional_dotenv() {
    let _ = dotenvy::dotenv();
}

impl AppConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        load_optional_dotenv();

        let node_sockets = Self::load_node_sockets().unwrap_or_default();
        let node_hosts_display = Self::render_node_hosts(&node_sockets);

        let native_token_decimals = env::var("FAUCET_TOKEN_DECIMALS")
            .unwrap_or_else(|_| "18".into())
            .parse::<u32>()?;
        anyhow::ensure!(
            native_token_decimals <= 18,
            "FAUCET_TOKEN_DECIMALS must be in 0..18"
        );
        let (faucet_amount, faucet_max_balance) = parse_faucet_amounts(
            &env::var("FAUCET_AMOUNT").unwrap_or_else(|_| "10000".into()),
            &env::var("FAUCET_MAX_BALANCE").unwrap_or_else(|_| "20000".into()),
            native_token_decimals,
        )?;

        Ok(Self {
            faucet_amount,
            faucet_max_balance,
            native_token_decimals,
            private_key: Self::parse_env_secret("PRIVATE_KEY"),
            claims_directory: env::var("FAUCET_CLAIMS_DIR")
                .unwrap_or_else(|_| ".faucet-claims".into())
                .into(),
            network_id: env::var("FAUCET_NETWORK_ID").unwrap_or_else(|_| "default".into()),
            expected_shard_id: Self::parse_env_non_empty("FAUCET_SHARD_ID"),
            claim_overdue_sec: parse_claim_overdue_sec(env::var("FAUCET_CLAIM_OVERDUE_SEC"))?,

            node_sockets,
            node_hosts_display,

            observer_host: env::var("OBSERVER_HOST").unwrap_or_else(|_| "localhost".to_string()),
            observer_grpc_host: Self::parse_env_non_empty("OBSERVER_GRPC_HOST"),
            observer_grpc_port: Self::parse_env_port("OBSERVER_GRPC_PORT", 40452)?,
            observer_http_port: Self::parse_env_port("OBSERVER_HTTP_PORT", 40453)?,

            server_host: env::var("SERVER_HOST").unwrap_or_else(|_| "0.0.0.0".to_string()),
            server_port: Self::parse_env_or("SERVER_PORT", 8000),
            trusted_proxy_ips: parse_trusted_proxy_ips(env::var("FAUCET_TRUSTED_PROXY_IPS"))?,
            forwarded_for_hops: parse_forwarded_for_hops(env::var("FAUCET_X_FORWARDED_FOR_HOPS"))?,
            cooldowns: RequestCooldowns::load(|name| env::var(name))?,

            deploy_max_wait_sec: Self::parse_env_or("DEPLOY_MAX_WAIT_SEC", 6),
            deploy_check_interval_sec: Self::parse_env_or("DEPLOY_CHECK_INTERVAL_SEC", 2),
            deploy_phlo_limit: Self::parse_env_or("DEPLOY_PHLO_LIMIT", 500_000),
            exploratory_retry_budget_sec: Self::parse_env_or("EXPLORATORY_RETRY_BUDGET_SEC", 20),

            alerts_enabled: Self::parse_env_or("ALERTS_ENABLED", false),
            mattermost_webhook_url: Self::parse_env_secret("MATTERMOST_WEBHOOK_URL"),
            mattermost_channel: Self::parse_env_non_empty("MATTERMOST_CHANNEL"),
            mattermost_username: Self::parse_env_non_empty("MATTERMOST_USERNAME")
                .unwrap_or_else(|| "asi-faucet".to_string()),
            alert_throttle_sec: Self::parse_env_or("ALERT_THROTTLE_SEC", 300),
            alert_timeout_sec: Self::parse_env_or("ALERT_TIMEOUT_SEC", 5),
            alert_environment: Self::parse_env_non_empty("ALERT_ENVIRONMENT")
                .unwrap_or_else(|| "unknown".to_string()),
        })
    }

    fn parse_env_non_empty(name: &str) -> Option<String> {
        env::var(name)
            .ok()
            .map(|val| val.trim().to_string())
            .filter(|val| !val.is_empty())
    }

    fn parse_env_secret(name: &str) -> Option<Secret> {
        Self::parse_env_non_empty(name).map(Secret::new)
    }

    fn render_node_hosts(sockets: &[NodeSocket]) -> Arc<str> {
        sockets
            .iter()
            .map(|node| format!("{}:{}", node.host, node.http_port))
            .collect::<Vec<_>>()
            .join(", ")
            .into()
    }

    fn load_node_sockets() -> Result<Vec<NodeSocket>, Box<dyn std::error::Error>> {
        let hosts: Vec<String> = Self::parse_str_array("NODE_HOSTS")?;
        let grpc_ports: Vec<u16> = Self::parse_str_array("NODE_GRPC_PORTS")?;
        let http_ports: Vec<u16> = Self::parse_str_array("NODE_HTTP_PORTS")?;

        if hosts.is_empty() || grpc_ports.is_empty() || http_ports.is_empty() {
            return Err(
                "NODE_HOSTS, NODE_GRPC_PORTS, and NODE_HTTP_PORTS must be set and non-empty".into(),
            );
        }

        if hosts.len() != grpc_ports.len() || hosts.len() != http_ports.len() {
            return Err(
                "NODE_HOSTS, NODE_GRPC_PORTS, and NODE_HTTP_PORTS must have the same length".into(),
            );
        }

        let sockets: Vec<NodeSocket> = hosts
            .into_iter()
            .zip(grpc_ports)
            .zip(http_ports)
            .map(|((host, grpc_port), http_port)| NodeSocket {
                host,
                grpc_port,
                http_port,
            })
            .collect();

        Ok(sockets)
    }

    fn parse_str_array<T>(name: &str) -> Result<Vec<T>, Box<dyn Error>>
    where
        T: FromStr,
        T::Err: Error + 'static,
    {
        let raw = env::var(name).map_err(|_| format!("{} not set", name))?;
        let trimmed = raw.trim();

        if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
            return Err(format!("{} must be an array", name).into());
        }

        let inner = &trimmed[1..trimmed.len() - 1];
        let items: Vec<T> = inner
            .split(',')
            .map(|s| s.trim().trim_matches('"').parse::<T>())
            .collect::<Result<_, _>>()?;

        Ok(items)
    }

    fn parse_env_or<T: std::str::FromStr>(name: &str, default: T) -> T {
        env::var(name)
            .ok()
            .and_then(|val| val.parse().ok())
            .unwrap_or(default)
    }

    /// A present but malformed port is an error; silently taking the default
    /// would hide a configuration mistake.
    fn parse_env_port(name: &str, default: u16) -> anyhow::Result<u16> {
        match env::var(name) {
            Ok(value) => value
                .trim()
                .parse::<u16>()
                .with_context(|| format!("{name}={value:?} must be a TCP port in 1..=65535")),
            Err(env::VarError::NotPresent) => Ok(default),
            Err(error) => Err(error.into()),
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.private_key.is_some(),
            "PRIVATE_KEY environment variable is required"
        );
        self.validate_observer_endpoints()?;
        validate_faucet_amounts(&self.faucet_amount, &self.faucet_max_balance)?;
        anyhow::ensure!(
            self.deploy_check_interval_sec > 0 && self.deploy_phlo_limit > 0,
            "Deploy check interval and phlo limit must be positive"
        );
        anyhow::ensure!(
            !self.alerts_enabled || self.mattermost_webhook_url.is_some(),
            "MATTERMOST_WEBHOOK_URL environment variable is required when ALERTS_ENABLED=true"
        );
        Ok(())
    }

    pub fn server_address(&self) -> String {
        format!("{}:{}", self.server_host, self.server_port)
    }

    /// The observer endpoints are built once at startup, so an invalid value
    /// must fail here with a configuration error instead of surfacing as a
    /// generic build failure or as per-request errors.
    fn validate_observer_endpoints(&self) -> anyhow::Result<()> {
        validate_node_endpoint(
            "OBSERVER_HOST",
            &self.observer_host,
            "OBSERVER_HTTP_PORT",
            self.observer_http_port,
        )?;
        let (host_name, grpc_host) = match &self.observer_grpc_host {
            Some(host) => ("OBSERVER_GRPC_HOST", host.as_str()),
            None => ("OBSERVER_HOST", self.observer_host.as_str()),
        };
        validate_node_endpoint(
            host_name,
            grpc_host,
            "OBSERVER_GRPC_PORT",
            self.observer_grpc_port,
        )
    }
}

/// An observer endpoint is `http://{host}:{port}` with a bare host and no
/// path; the service builds it once, so reject a malformed value at startup.
fn validate_node_endpoint(
    host_name: &str,
    host: &str,
    port_name: &str,
    port: u16,
) -> anyhow::Result<()> {
    anyhow::ensure!(port != 0, "{port_name} must be a TCP port in 1..=65535");
    let url = format!("http://{host}:{port}");
    let endpoint = node_cli::Endpoint::parse(&url).map_err(|error| {
        anyhow::anyhow!(
            "{host_name}={host:?} and {port_name}={port} do not form a valid node endpoint: {error}"
        )
    })?;
    anyhow::ensure!(
        !endpoint.has_path(),
        "{host_name} must be a bare hostname or IP address without a scheme, path or port"
    );
    Ok(())
}

// Both environment amounts use ASI tokens. Convert exactly once at startup;
// API responses, deploys and persisted reservations continue to use atomic units.
fn parse_faucet_amounts(
    amount: &str,
    ceiling: &str,
    decimals: u32,
) -> anyhow::Result<(num_bigint::BigUint, num_bigint::BigUint)> {
    let amount = tokens_to_units(amount, decimals)
        .map_err(|error| anyhow::anyhow!("Invalid FAUCET_AMOUNT (ASI tokens): {error}"))?;
    let ceiling = tokens_to_units(ceiling, decimals)
        .map_err(|error| anyhow::anyhow!("Invalid FAUCET_MAX_BALANCE (ASI tokens): {error}"))?;
    validate_faucet_amounts(&amount, &ceiling)?;
    Ok((amount, ceiling))
}

fn validate_faucet_amounts(
    amount: &num_bigint::BigUint,
    ceiling: &num_bigint::BigUint,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        *amount != num_bigint::BigUint::default(),
        "FAUCET_AMOUNT must be greater than 0"
    );
    anyhow::ensure!(
        *ceiling != num_bigint::BigUint::default(),
        "FAUCET_MAX_BALANCE must be greater than 0"
    );
    Ok(())
}

fn parse_trusted_proxy_ips(value: Result<String, env::VarError>) -> anyhow::Result<Vec<IpAddr>> {
    let value = match value {
        Ok(value) => value,
        Err(env::VarError::NotPresent) => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    if value.trim().is_empty() {
        return Ok(Vec::new());
    }
    value
        .split(',')
        .map(|part| {
            part.trim()
                .parse::<IpAddr>()
                .map(|ip| ip.to_canonical())
                .context("FAUCET_TRUSTED_PROXY_IPS must contain comma-separated IP addresses")
        })
        .collect()
}

fn parse_forwarded_for_hops(value: Result<String, env::VarError>) -> anyhow::Result<NonZeroU8> {
    match value {
        Ok(value) => value
            .trim()
            .parse()
            .context("FAUCET_X_FORWARDED_FOR_HOPS must be an integer in 1..=255"),
        Err(env::VarError::NotPresent) => Ok(NonZeroU8::MIN),
        Err(error) => Err(error.into()),
    }
}

fn parse_claim_overdue_sec(value: Result<String, env::VarError>) -> anyhow::Result<NonZeroU64> {
    match value {
        Ok(value) => value
            .trim()
            .parse()
            .context("FAUCET_CLAIM_OVERDUE_SEC must be a positive integer in seconds"),
        Err(env::VarError::NotPresent) => Ok(DEFAULT_CLAIM_OVERDUE_SEC),
        Err(error) => Err(error).context("Failed to read FAUCET_CLAIM_OVERDUE_SEC"),
    }
}

pub fn is_eligible(balance: &str, ceiling: &num_bigint::BigUint) -> anyhow::Result<bool> {
    let raw = node_cli::vault::parse_amount(balance)?;
    anyhow::ensure!(raw.to_string() == balance, "Noncanonical balance");
    Ok(&raw < ceiling)
}

#[cfg(test)]
mod cooldown_tests {
    use super::*;

    #[test]
    fn cooldowns_default_independently_and_reject_invalid_values() {
        let defaults = RequestCooldowns::load(|_| Err(env::VarError::NotPresent)).unwrap();
        assert_eq!(defaults.transfer_ip.as_secs(), 15);
        assert_eq!(defaults.transfer_recipient.as_secs(), 30);
        assert_eq!(defaults.balance_ip.as_secs(), 60);

        let custom = RequestCooldowns::load(|name| match name {
            "FAUCET_TRANSFER_IP_COOLDOWN_SEC" => Ok("5".into()),
            "FAUCET_TRANSFER_RECIPIENT_COOLDOWN_SEC" => Ok("10".into()),
            "FAUCET_BALANCE_IP_COOLDOWN_SEC" => Ok(" 12 ".into()),
            _ => Err(env::VarError::NotPresent),
        })
        .unwrap();
        assert_eq!(custom.transfer_ip.as_secs(), 5);
        assert_eq!(custom.transfer_recipient.as_secs(), 10);
        assert_eq!(custom.balance_ip.as_secs(), 12);

        for value in ["", "0", "-1", "1.5", "4294967296"] {
            let error = RequestCooldowns::load(|_| Ok(value.into())).unwrap_err();
            assert!(error
                .to_string()
                .contains("FAUCET_TRANSFER_IP_COOLDOWN_SEC"));
        }
    }
}

#[cfg(test)]
mod amount_tests {
    use super::{is_eligible, tokens_to_units};
    use node_cli::vault::parse_amount;

    #[test]
    fn distribution_amount_is_independent_of_eligibility_ceiling() {
        for decimals in [8, 18] {
            assert!(super::parse_faucet_amounts("200000.00000001", "20000", decimals).is_ok());
            assert!(super::parse_faucet_amounts("0", "20000", decimals).is_err());
            assert!(super::parse_faucet_amounts("10000", "0", decimals).is_err());
        }
    }

    #[test]
    fn environment_amounts_share_token_units_at_both_precisions() {
        for decimals in [8, 18] {
            let (amount, ceiling) =
                super::parse_faucet_amounts("10000", "20000", decimals).unwrap();
            let scale = num_bigint::BigUint::from(10u32).pow(decimals);
            assert_eq!(amount, &scale * 10000u32);
            assert_eq!(ceiling, &scale * 20000u32);
        }
        let (amount, ceiling) =
            super::parse_faucet_amounts("10.000000000000000001", "20", 18).unwrap();
        assert_eq!(amount.to_string(), "10000000000000000001");
        assert_eq!(ceiling.to_string(), "20000000000000000000");
        for invalid in ["-1", "1e4", "10000 ASI", "0.0000000000000000001"] {
            assert!(super::parse_faucet_amounts(invalid, "20000", 18).is_err());
            assert!(super::parse_faucet_amounts("10000", invalid, 18).is_err());
        }
        let overflow = (num_bigint::BigUint::from(1u32) << 256usize).to_string();
        assert!(super::parse_faucet_amounts(&overflow, "20000", 18).is_err());
    }

    #[test]
    fn overdue_threshold_defaults_only_when_unset() {
        use super::parse_claim_overdue_sec;

        assert_eq!(
            parse_claim_overdue_sec(Err(std::env::VarError::NotPresent))
                .unwrap()
                .get(),
            1800
        );
        assert_eq!(
            parse_claim_overdue_sec(Ok(" 90 ".into())).unwrap().get(),
            90
        );
        for value in ["0", "-1", "", "2m", "18446744073709551616"] {
            let error = parse_claim_overdue_sec(Ok(value.into())).unwrap_err();
            assert!(error.to_string().contains("FAUCET_CLAIM_OVERDUE_SEC"));
        }
    }

    #[test]
    fn eligibility_is_exact_at_both_precisions() {
        for decimals in [8, 18] {
            let ceiling = tokens_to_units("10", decimals).unwrap();
            assert!(is_eligible(&(&ceiling - 1u32).to_string(), &ceiling).unwrap());
            assert!(!is_eligible(&ceiling.to_string(), &ceiling).unwrap());
            assert!(!is_eligible(&(&ceiling + 1u32).to_string(), &ceiling).unwrap());
        }
    }

    #[test]
    fn twenty_thousand_token_threshold_rejects_thirty_thousand() {
        for decimals in [8, 18] {
            let ceiling = tokens_to_units("20000", decimals).unwrap();
            assert!(is_eligible(&(&ceiling - 1u32).to_string(), &ceiling).unwrap());
            for tokens in ["20000", "30000"] {
                assert!(!is_eligible(
                    &tokens_to_units(tokens, decimals).unwrap().to_string(),
                    &ceiling
                )
                .unwrap());
            }
        }
    }

    #[test]
    fn wide_amounts_and_invalid_balances() {
        let wide = tokens_to_units("10.000000000000000001", 18).unwrap();
        assert_eq!(wide.to_string(), "10000000000000000001");
        assert!(is_eligible("9007199254740993", &wide).unwrap());
        let maximum = (num_bigint::BigUint::from(1u32) << 256usize) - 1u32;
        assert!(parse_amount(&maximum.to_string()).is_ok());
        assert!(parse_amount(&(maximum + 1u32).to_string()).is_err());
        for invalid in ["", "-1", "1.0", "1e18", "01", "unavailable"] {
            assert!(is_eligible(invalid, &wide).is_err());
        }
    }
}

#[cfg(test)]
mod endpoint_tests {
    use super::{AppConfig, Secret};

    fn base_config() -> AppConfig {
        let mut config = AppConfig::from_env().unwrap();
        config.private_key = Some(Secret::new("01".repeat(32)));
        config.alerts_enabled = false;
        config.observer_host = "127.0.0.1".into();
        config.observer_http_port = 40453;
        config
    }

    #[test]
    fn observer_host_must_form_a_bare_endpoint() {
        let mut config = base_config();
        assert!(config.validate().is_ok());

        for (host, expected) in [
            ("", "do not form a valid node endpoint"),
            ("http://observer.example.com", "bare hostname or IP address"),
            ("observer.example.com/node1", "bare hostname or IP address"),
        ] {
            config.observer_host = host.into();
            let error = config.validate().unwrap_err().to_string();
            assert!(error.contains(expected), "{host:?}: {error}");
        }

        config.observer_host = "127.0.0.1".into();
        for bad in ["http://observer.example.com", "observer.example.com/grpc"] {
            config.observer_grpc_host = Some(bad.into());
            let error = config.validate().unwrap_err().to_string();
            assert!(error.contains("OBSERVER_GRPC_HOST"), "{bad:?}: {error}");
        }

        config.observer_grpc_host = None;
        config.observer_http_port = 0;
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("OBSERVER_HTTP_PORT"), "{error}");

        config.observer_http_port = 40453;
        config.observer_grpc_port = 0;
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("OBSERVER_GRPC_PORT"), "{error}");
    }
}

#[cfg(test)]
mod dotenv_tests {
    use std::env;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;

    // These tests mutate process environment variables, so they must not run
    // concurrently with each other.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    // dotenvy::dotenv() uses the same loader as from_path, so these tests
    // exercise the startup precedence and missing-file behavior.
    fn dotenv_file(name: &str, contents: &str) -> PathBuf {
        let directory =
            env::temp_dir().join(format!("asi-faucet-dotenv-{name}-{}", std::process::id()));
        fs::create_dir_all(&directory).expect("create dotenv test directory");
        let path = directory.join(".env");
        fs::write(&path, contents).expect("write dotenv test file");
        path
    }

    #[test]
    fn process_environment_takes_precedence_over_dotenv() {
        let _guard = ENV_LOCK.lock().expect("lock dotenv tests");
        let key = "ASI_FAUCET_TEST_DOTENV_PRECEDENCE";
        let path = dotenv_file("precedence", &format!("{key}=from-file\n"));

        env::set_var(key, "from-process");
        dotenvy::from_path(&path).expect("load dotenv file");
        assert_eq!(env::var(key).as_deref(), Ok("from-process"));

        env::remove_var(key);
        fs::remove_dir_all(path.parent().expect("test directory")).expect("remove test directory");
    }

    #[test]
    fn dotenv_supplies_values_when_environment_is_unset() {
        let _guard = ENV_LOCK.lock().expect("lock dotenv tests");
        let key = "ASI_FAUCET_TEST_DOTENV_FILE_VALUE";
        let path = dotenv_file("value", &format!("{key}=from-file\n"));

        env::remove_var(key);
        dotenvy::from_path(&path).expect("load dotenv file");
        assert_eq!(env::var(key).as_deref(), Ok("from-file"));

        env::remove_var(key);
        fs::remove_dir_all(path.parent().expect("test directory")).expect("remove test directory");
    }

    #[test]
    fn missing_dotenv_file_is_optional() {
        let _guard = ENV_LOCK.lock().expect("lock dotenv tests");
        let path = env::temp_dir().join("asi-faucet-dotenv-does-not-exist");
        let _ = fs::remove_file(&path);

        assert!(dotenvy::from_path(&path).is_err());
        // Startup ignores the missing file instead of aborting.
        super::load_optional_dotenv();
    }

    #[test]
    fn observer_ports_reject_malformed_values() {
        let _guard = ENV_LOCK.lock().expect("lock dotenv tests");
        let key = "ASI_FAUCET_TEST_OBSERVER_PORT";

        env::set_var(key, "not-a-port");
        let error = super::AppConfig::parse_env_port(key, 40453)
            .unwrap_err()
            .to_string();
        assert!(error.contains(key), "{error}");

        env::set_var(key, "40453");
        assert_eq!(super::AppConfig::parse_env_port(key, 40452).unwrap(), 40453);

        env::remove_var(key);
        assert_eq!(super::AppConfig::parse_env_port(key, 40452).unwrap(), 40452);
    }
}
