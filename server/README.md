# ASI Faucet Backend Server

Rust-based REST API service for distributing test ASI tokens on ASI blockchain. Built with Axum framework and interacts directly with ASI blockchain nodes via HTTP and gRPC APIs.

For complete project documentation, see the [main README](../README.md) in the root directory.

---

## Table of Contents

1. [Quick Start](#quick-start)
2. [Architecture](#architecture)
3. [Documentation](#documentation)
4. [License](#license)

---

## Quick Start

### Prerequisites

- Rust nightly selected by [rust-toolchain.toml](rust-toolchain.toml)
- Protocol Buffers Compiler: `apt install protobuf-compiler`

### Setup

1. **Fetch dependencies:**

   ```bash
   cargo fetch --locked
   ```

   The backend uses the [Rust client v0.3.3](https://github.com/F1R3FLY-io/rust-client/releases/tag/v0.3.3) library
   with CLI features disabled. [Cargo.toml](Cargo.toml) pins the release commit
   `9bf296a5b57a6f6e1fc0eec1782ccb8b200e5964`.
   Cargo fetches the client automatically.
   [Cargo.lock](Cargo.lock) records the exact client and node protocol revisions.
   Phlo prices are positive uint256 values and are encoded as 32-byte protobuf values.

2. **Configure environment:**

   ```bash
   cp .env.example .env
   # Edit .env with your configuration
   ```

3. **Run the server:**

   ```bash
   cargo run --release
   ```

The server starts on `http://0.0.0.0:40470` by default (from .env.example).

### Upgrading an existing installation

Upgrade the claim form and API together. Configure [claim verification](CONFIGURATION.md#claim-verification)
and review access and retention for the new transfer logs. Clients must send a
fresh `captcha_token` on every POST, including retries. Poll existing deploy IDs
as before. No journal migration is required for verification.

Set `FAUCET_AMOUNT=10000` and `FAUCET_MAX_BALANCE=20000` explicitly in the
deployment configuration. Both use ASI tokens: the former atomic example
`FAUCET_AMOUNT=1000000000000` now means one trillion ASI, and the old ceiling
example `2000000000000` also means whole ASI. Explicitly set
`FAUCET_TOKEN_DECIMALS` to the chain's actual precision; its default changed
from 8 to 18, affecting deployments that set only `FAUCET_AMOUNT` as well.
Review all three values together and check the effective ASI and atomic
amounts in startup logs.

The observer must serve `/api/balance/{address}` and
`/api/deploy-finalization-status/{id}`. Claim recovery additionally sends the
saved signed deploy to `POST /api/deploy-finalization-status` and verifies a
reconciled expiry against `/api/status` (`deployLifespan`, `maxParentDepth` and
`lastFinalizedBlockNumber`). These require a node build with saved-deploy
reconciliation (f1r3node-rust #1180); an observer without the reconciliation
endpoint keeps signature-only results, so a never-observed deploy remains
pending, and missing finalization support is reported as an error when querying
deploy status. The faucet checks the observer's network and shard against the
saved claim before accepting a terminal verdict. Keep `FAUCET_CLAIMS_DIR` and
`FAUCET_NETWORK_ID` stable across upgrades. See
[inspection and recovery](CONFIGURATION.md#inspecting-and-recovering-a-stuck-reservation)
for claims that remain pending and legacy reservations without an original
network snapshot. Entries written before `reserved_at` was added are aged from
the journal file time.
Review `FAUCET_CLAIM_OVERDUE_SEC` (default 1800 seconds) for the pending-claim
alert threshold. Observer endpoints used for reconciliation must be served
directly without redirects.

Each process enforces local `POST /transfer` limits (one attempt per client IP
every 15 seconds and per validated recipient every 30 seconds) and public
`GET`/`HEAD /balance/{address}` limits (one attempt per client IP every 60
seconds). Behind a reverse proxy, set `FAUCET_TRUSTED_PROXY_IPS` and
`FAUCET_X_FORWARDED_FOR_HOPS`; malformed forwarded headers return HTTP 400.
Limits reset on restart and are not shared across processes. Transfer bodies
are limited to 1 MiB, and transfer recipients must pass base58 vault address
validation with the `1111` prefix, 40–54 characters and a valid checksum.

Pending claim retries persist a 30-second resubmission deadline and return HTTP
503 `deploy_submission_unknown` with the original `deploy_id` and `Retry-After`
until it passes, while observer reconciliation continues. Claim and submission
errors use machine-readable `error` codes with explanations in `details`; see
[API.md](API.md). Startup validates observer hosts, ports and
`FAUCET_CLAIM_OVERDUE_SEC`; malformed values prevent startup. The validator
inventory is captured at startup, so restart after changing `NODE_HOSTS` or
node ports.

---

## Architecture

### Module Organization

```
src/
├── main.rs              # Entry point, logging setup
├── config.rs            # Configuration management
├── utils.rs             # Node selection, validation
│
├── core/                # Application core
│   ├── mod.rs
│   └── app.rs           # App state and lifecycle
│
├── api/                 # HTTP API layer
│   ├── mod.rs
│   ├── router.rs        # Route definitions
│   ├── models.rs        # Request/response models
│   ├── handlers/        # Endpoint handlers
│   │   ├── transfer.rs
│   │   ├── balance.rs
│   │   └── deploy.rs
│   └── middleware/      # Custom middleware
│       ├── balance_limits.rs
│       ├── mod.rs
│       ├── request_id.rs
│       └── transfer_limits.rs
│
└── services/            # Business logic
    ├── mod.rs
    ├── alerts.rs        # Mattermost notifications
    ├── claims.rs        # Durable per-recipient reservations
    ├── metrics.rs       # Process-local claim metrics and log snapshots
    └── node_cli.rs      # Blockchain interaction service
```

### Request Flow

1. **Middleware Chain** - Request ID, CORS, compression, 1 MiB body limit, client IP resolution, transfer and public balance rate limits, and a 7-second deploy-status timeout
2. **Handler** - Route-specific processing
3. **Service Layer** - Business logic and blockchain interaction
4. **Response** - JSON serialization and compression

### Node Communication

**Validator Nodes** (write operations):
- Multiple nodes for load balancing
- Random selection per request
- Configured via NODE_HOSTS, NODE_GRPC_PORTS, NODE_HTTP_PORTS
- Signed deploy submission via gRPC `do_deploy`

**Read-Only Observer Node** (read operations):
- Balance queries and status checks
- Default HTTP port: 40453
- Configure `OBSERVER_HOST`, `OBSERVER_GRPC_PORT` and `OBSERVER_HTTP_PORT`. Set `OBSERVER_GRPC_HOST` when the HTTP host is a load balancer and gRPC uses a direct observer.
- Initial balance reads use gRPC, with one finalized HTTP balance read on transport or service unavailability. Claim reconciliation verifies the inclusion block and finalized height over HTTP.
- Deploy status via `GET /api/deploy-finalization-status/{id}` (HTTP)
- Saved-deploy reconciliation via `POST /api/deploy-finalization-status` (HTTP), with expiry evidence checked against `/api/status`

---

## Documentation

### Detailed Documentation

- **[API.md](API.md)** - Complete API reference with all endpoints, request/response formats, error codes, and examples
- **[CONFIGURATION.md](CONFIGURATION.md)** - Detailed configuration guide with all environment variables, validation rules, and security best practices
- **[DEVELOPMENT.md](DEVELOPMENT.md)** - Development guide with setup instructions, code structure, building, testing, and troubleshooting

### Quick Reference

**API Endpoints:**
- `GET /config` - Public precision, atomic amounts and eligibility policy
- `POST /transfer` - Send tokens to address
- `GET`/`HEAD /balance/:address` - Query address balance
- `GET /deploy/:deploy_id` - Check transaction status

**Key Configuration:**
```bash
PRIVATE_KEY=<required>
NODE_HOSTS=["192.168.1.10","192.168.1.11"]  # IP/hostname without port
NODE_GRPC_PORTS=[40412,40422]
NODE_HTTP_PORTS=[40413,40423]
OBSERVER_HOST=localhost        # default: localhost
OBSERVER_GRPC_PORT=40452
OBSERVER_HTTP_PORT=40453       # default: 40453
ALERTS_ENABLED=false           # default: false
MATTERMOST_WEBHOOK_URL=        # required when ALERTS_ENABLED=true
ALERT_ENVIRONMENT=unknown      # environment label shown in alerts
FAUCET_CLAIM_OVERDUE_SEC=1800  # pending-claim alert threshold; never releases
FAUCET_TRUSTED_PROXY_IPS=      # exact socket peer IPs allowed to supply X-Forwarded-For
FAUCET_X_FORWARDED_FOR_HOPS=1  # client IP position from the right of X-Forwarded-For
```

**Rate limits:** Transfer requests are limited per client IP and per recipient;
public balance reads are limited per client IP. See
[CONFIGURATION.md](CONFIGURATION.md#transfer-rate-limits) for limits and trusted
proxy setup.

**Critical error alerts:** with `ALERTS_ENABLED=true`, the server posts to a Mattermost incoming webhook when no validator node is reachable, a transfer or deploy fails, or a pending reservation stays reserved past `FAUCET_CLAIM_OVERDUE_SEC`. See [CONFIGURATION.md](CONFIGURATION.md#critical-error-alerts) for the full variable list, webhook setup and the [manual recovery guide](CONFIGURATION.md#inspecting-and-recovering-a-stuck-reservation).

**Claim metrics:** pending-age and deploy-failure counters/gauges are process-local and logged as changed snapshots at most once per minute. There is no public metrics endpoint; see [CONFIGURATION.md](CONFIGURATION.md#claim-metrics).

**Token precision:** Set `FAUCET_TOKEN_DECIMALS` to the chain's actual precision (default 18). The frontend reads precision and exact atomic limits from the backend's `/config` endpoint.

**Development:**
```bash
# Auto-reload on changes
cargo watch -x run

# Debug logging
RUST_LOG=debug cargo run

# Format code
cargo fmt
```

**Docker:**
```bash
docker compose up -d
docker compose logs -f
docker compose down
```

---

## License

Licensed under the Apache License 2.0. See [LICENSE](../LICENSE) for details.

---

For complete project overview and frontend documentation, see the [main README](../README.md).
