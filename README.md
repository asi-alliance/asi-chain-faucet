<div align="center">

# ASI Chain: Faucet

[![Status](https://img.shields.io/badge/Status-BETA-FFA500?style=for-the-badge)](https://github.com/asi-alliance/asi-chain-faucet)
[![Version](https://img.shields.io/badge/Version-0.3.0-A8E6A3?style=for-the-badge)](https://github.com/asi-alliance/asi-chain-faucet/releases)
[![License](https://img.shields.io/badge/License-Apache%202.0-1A1A1A?style=for-the-badge)](LICENSE)
[![Docs](https://img.shields.io/badge/Docs-Available-C4F0C1?style=for-the-badge)](https://docs.asichain.io)

<h3>A web-based faucet service for distributing test ASI tokens on the ASI blockchain testnet</h3>

Part of the [**Artificial Superintelligence Alliance**](https://superintelligence.io) ecosystem

*Uniting Fetch.ai, SingularityNET and CUDOS*

</div>

---

ASI Chain Faucet is a production-ready service that enables developers and users to receive test ASI tokens for ASI blockchain testnet. The service provides a user-friendly web interface for requesting tokens and tracking transaction status, with built-in balance validation to ensure fair distribution.

---

## Table of Contents

1. [Overview](#overview)
2. [Key Features](#key-features)
3. [Quick Start](#quick-start)
4. [Project Structure](#project-structure)
5. [Architecture](#architecture)
6. [Documentation](#documentation)
7. [Contributing](#contributing)
8. [License](#license)

---

## Overview

The ASI Chain Faucet consists of two main components working together to provide a seamless token distribution experience:

**Backend Server** - A Rust-based REST API service built with Axum that handles token transfers, balance checks, and transaction status queries. The server interacts directly with ASI blockchain nodes via HTTP and gRPC APIs, providing reliable interaction with the blockchain network.

**Frontend Application** - A React-based web interface that allows users to request tokens by entering their ASI address, check their current balance, and track the status of their token transfer transactions in real-time.

---

## Key Features

- **Claim verification** - The Faucet requires AWS WAF CAPTCHA for transfers and retries. Balance and deploy status checks remain available without CAPTCHA.
- **Token Distribution** - Send a configured amount of test ASI tokens to valid testnet addresses
- **Balance Validation** - Requires the recipient's pre-claim balance to be strictly below the eligibility ceiling
- **Transaction Tracking** - Monitor the status of token transfers using deploy IDs
- **Durable Claim Recovery** - Saves each signed deploy before submission, reuses the original deploy ID on retry and reconciles never-observed claims with the observer before releasing a reservation
- **Rate Limiting** - Per-process transfer admission (one request per client IP every 15 seconds and per recipient every 30 seconds) and public balance read cooldown (one request per client IP every 60 seconds), with `Retry-After` responses and trusted reverse-proxy support
- **Address Validation** - Validates ASI vault address format, length, base58 encoding and checksum before processing requests
- **Multi-Node Support** - Selects a reachable validator for submission; balance and finalization queries use the observer
- **CORS Enabled** - Full CORS support for cross-origin requests from the web interface
- **Critical Error Alerts** - Optional Mattermost notifications for unreachable validators, submission errors, deploy failures and overdue pending claims, with per-event-type throttling
- **Claim Metrics** - Process-local pending-age and deploy-failure gauges/counters logged as changed snapshots; no public metrics endpoint

---

## Quick Start

### Prerequisites

**Backend:**
- Rust nightly selected by [server/rust-toolchain.toml](server/rust-toolchain.toml)
- Protocol Buffers Compiler
- Make and Perl

**Frontend:**
- Node.js 24.x
- npm 9.x or higher

### Running the Backend

For new installations and upgrades, complete the [WAF claim verification setup](server/CONFIGURATION.md#claim-verification)
before accepting transfers. The default local setup supports reads only.
Claims require an HTTPS site, a CAPTCHA rule on the transfer route, a trusted
proxy and a private `FAUCET_WAF_CAPTCHA_SECRET` shared by WAF and the backend.

The backend uses the [Rust client v0.3.3](https://github.com/F1R3FLY-io/rust-client/releases/tag/v0.3.3) library
with CLI features disabled. [Cargo.toml](server/Cargo.toml) pins the release commit
`9bf296a5b57a6f6e1fc0eec1782ccb8b200e5964`.
Cargo fetches the client automatically.
[Cargo.lock](server/Cargo.lock) records the exact client and node protocol revisions.
Phlo prices are positive uint256 values and are encoded as 32-byte protobuf values.

This revision supplies the exact-integer API decoding and phlo-price signing
required by the target node. It also reads queue capacity causes from gRPC metadata.

```bash
# Clone the repository
git clone https://github.com/asi-alliance/asi-chain-faucet.git
cd asi-chain-faucet

cd server

# Configure environment
cp .env.example .env
# Edit .env with your configuration

# Run the server
cargo run --release
```

Server starts on `http://0.0.0.0:40470` by default (from .env.example).

### Upgrading an existing backend

Before restarting, explicitly set `FAUCET_AMOUNT=10000` and
`FAUCET_MAX_BALANCE=20000` in the existing deployment configuration. Both now
use ASI tokens. The old atomic `FAUCET_AMOUNT=1000000000000` would request
one trillion ASI; the old example ceiling `2000000000000` also means whole
ASI. The default `FAUCET_TOKEN_DECIMALS` has changed from 8 to 18: explicitly
set it to the actual chain precision, even if the deployment previously set
only `FAUCET_AMOUNT`. Review all three settings together. Startup logs show
the effective amount and ceiling in ASI and atomic units.

The observer must serve `/api/balance/{address}` and
`/api/deploy-finalization-status/{id}`. For a deploy it has never observed, claim
recovery also uses `POST /api/deploy-finalization-status` with the saved signed
deploy. The faucet verifies a reconciled expiry against `/api/status`
(`deployLifespan`, `maxParentDepth` and `lastFinalizedBlockNumber`). These require
a node build with saved-deploy reconciliation (f1r3node-rust #1180); an observer
without the reconciliation endpoint keeps signature-only results, so a
never-observed deploy remains pending, and missing finalization support is
reported as an error when querying deploy status. Before accepting a terminal
verdict, the faucet checks the observer's network and shard against the saved
claim. Preserve `FAUCET_CLAIMS_DIR` and `FAUCET_NETWORK_ID` across upgrades. For
legacy reservations without an original network snapshot or claims that stay
pending, follow the
[reservation recovery procedure](server/CONFIGURATION.md#inspecting-and-recovering-a-stuck-reservation)
before changing any journal files. `FAUCET_CLAIM_OVERDUE_SEC` (default 1800
seconds) controls when a retried pending claim raises an alert. Journals that
predate `reserved_at` are aged from their file time. Observer endpoints used
for reconciliation must be served directly without redirects.

Pending claim retries persist a 30-second resubmission deadline. Before it
expires, the API returns HTTP 503 `deploy_submission_unknown` with the saved
`deploy_id` and `Retry-After` while observer reconciliation continues. Claim
and submission errors carry machine-readable codes in `error` and explanations
in `details`; see [server/API.md](server/API.md).

Each process enforces local transfer rate limits and public balance read limits.
Behind a reverse proxy, set `FAUCET_TRUSTED_PROXY_IPS` and
`FAUCET_X_FORWARDED_FOR_HOPS` and restrict direct access to the listener;
malformed forwarded headers return HTTP 400. Limits start empty on restart and
are not shared across processes. Request bodies are limited to 1 MiB, and
transfer recipients need a base58 vault address with the `1111` prefix, 40–54
characters and a valid checksum.

Startup validates `OBSERVER_HOST`, `OBSERVER_GRPC_HOST`, both observer ports and
`FAUCET_CLAIM_OVERDUE_SEC`; malformed values stop the service. The validator
inventory is captured at startup, so restart the service after changing
`NODE_HOSTS` or node ports.

### Running the Frontend

```bash
cd ../web

# Install dependencies
npm ci

# Configure environment
# Create .env file with:
# VITE_BASE_URL=http://localhost:40470  # Local reads. Defaults to http://localhost:3001.
# For claims, point VITE_BASE_URL at the WAF-protected API.
# VITE_JSAPI_URL=<AWS WAF CAPTCHA script URL>
# VITE_CAPTCHA_TOKEN=<public CAPTCHA API key for the website domain>
# VITE_USER_GUIDE_URL=https://docs.asichain.io/faucet/usage  # User guide link opened from the help icon
# Amount precision and eligibility come from the backend's GET /config endpoint.
# VITE_MAX_POLLS_MINUTES_COUNT=15  # How long the UI polls transfer status before giving up, in minutes (default is 15)

# Start development server
npm run dev
```

Frontend available at `http://localhost:5173`.

### Running the Frontend in Docker

The image builds with `VITE_BASE_URL=/api`, a build-time setting baked into the
static bundle. It takes precedence over a value in `web/.env`. Compose keeps the
same build argument fixed at `/api` so a developer's `web/.env` cannot bypass
the same-origin proxy; a different base path requires
`docker build --build-arg VITE_BASE_URL=...`. Nginx forwards `/api/` to the
runtime upstream `FAUCET_API_ORIGIN`.

The container defaults to `FAUCET_API_ORIGIN=http://host.docker.internal:40470`.
A container environment variable overrides that default without rebuilding the
image, so the backend can listen on any host and port:

```bash
# Export VITE_JSAPI_URL and VITE_CAPTCHA_TOKEN before building for claims.
docker build --build-arg VITE_JSAPI_URL --build-arg VITE_CAPTCHA_TOKEN \
  -t asi-chain-faucet-web web
docker run --rm -p 3000:80 \
  --add-host=host.docker.internal:host-gateway \
  -e FAUCET_API_ORIGIN=http://host.docker.internal:5055 \
  asi-chain-faucet-web
```

`FAUCET_API_ORIGIN` accepts an `http://` or `https://` origin with a host and
an optional port. Trailing slashes are removed, and an empty value falls back
to the default. A value with a path, query, fragment, or credentials stops
the container during startup. HTTPS upstreams must present a certificate
trusted by the container's CA bundle.
The official nginx entrypoint renders `nginx.conf.template` when the container
starts, so changing the upstream does not require a rebuild. Run the backend
with `SERVER_HOST=0.0.0.0` and a `SERVER_PORT` matching the configured upstream.

The web Compose service sets
`extra_hosts: ["host.docker.internal:host-gateway"]` so the container can reach
the host on Linux, and accepts `FAUCET_API_ORIGIN`, `WEB_PORT` and
`FAUCET_WEB_CONTAINER_NAME` overrides. From the `web/` directory:

```bash
FAUCET_API_ORIGIN=http://host.docker.internal:5055 docker compose up --build -d
```

The frontend is then available at `http://localhost:3000` (or `WEB_PORT`).
`web/tests/nginx-proxy-smoke.sh` builds the stack through Compose, serves a stub
`/config` response on a non-default port, configures the upstream with a
trailing slash and verifies that `/api/config` reaches it through Nginx.
It also checks the public CAPTCHA build settings and forwards simulated
verified and unverified `/api/transfer` requests to the stub.

---

## Project Structure

```
asi-chain-faucet/
├── server/                     # Rust backend service
│   ├── src/
│   │   ├── api/               # API layer (handlers, models, router)
│   │   ├── core/              # Application core
│   │   ├── services/          # Business logic (blockchain interaction)
│   │   ├── config.rs          # Configuration management
│   │   └── main.rs            # Application entry point
│   ├── Cargo.toml             # Rust dependencies
│   ├── Dockerfile             # Backend container image
│   ├── docker-compose.yml     # Backend deployment
│   ├── README.md              # Backend overview
│   ├── API.md                 # API reference
│   ├── CONFIGURATION.md       # Configuration guide
│   └── DEVELOPMENT.md         # Development guide
│
└── web/                        # React frontend application
    ├── src/
    │   ├── components/        # Reusable UI components
    │   ├── pages/             # Application pages
    │   ├── hooks/             # Custom React hooks
    │   ├── api/               # Backend API client
    │   └── utils/             # Utility functions
    ├── package.json           # Node.js dependencies
    └── vite.config.ts         # Build configuration
```

---

## Architecture

### System Components

```
┌──────────────────────────────────────────────────────────────────┐
│                         User Browser                             │
│                                                                  │
│  ┌─────────────────────────────────────────────────────────────┐ │
│  │         React Frontend (Vite + TypeScript)                  │ │
│  │  • Address Input & Validation                               │ │
│  │  • Balance Display                                          │ │
│  │  • Transaction Status Tracker                               │ │
│  └─────────────────────────────────────────────────────────────┘ │
│                              │                                   │
│                    HTTPS/CORS│                                   │
└──────────────────────────────┼───────────────────────────────────┘
                               │
                               ▼
┌──────────────────────────────────────────────────────────────────┐
│                    Backend Server (Rust)                         │
│                                                                  │
│  ┌─────────────────────────────────────────────────────────────┐ │
│  │                    API Layer (Axum)                         │ │
│  │  • POST /transfer        - Token distribution               │ │
│  │  • GET  /balance/:addr   - Balance queries                  │ │
│  │  • GET  /deploy/:id      - Transaction status               │ │
│  │                                                             │ │
│  │  Middleware: CORS, Compression, Request ID, Rate limits     │ │
│  └─────────────────────────────────────────────────────────────┘ │
│                              │                                   │
│  ┌─────────────────────────────────────────────────────────────┐ │
│  │              NodeCliService (Business Logic)                │ │
│  │  • Transfer funds with validation                           │ │
│  │  • Check recipient balance limits                           │ │
│  │  • Query transaction status                                 │ │
│  │  • Random node selection for load balancing                 │ │
│  └─────────────────────────────────────────────────────────────┘ │
│                              │                                   │
│                    gRPC/HTTP │                                   │
└──────────────────────────────┼───────────────────────────────────┘
                               │
                               ▼
┌──────────────────────────────────────────────────────────────────┐
│                    ASI Blockchain Network                        │
│                                                                  │
│  ┌──────────────┐  ┌──────────────┐  ┌──────────────┐            │
│  │  Validator   │  │  Validator   │  │  Validator   │            │
│  │    Node 1    │  │    Node 2    │  │    Node 3    │            │
│  │  (gRPC/HTTP) │  │  (gRPC/HTTP) │  │  (gRPC/HTTP) │            │
│  └──────────────┘  └──────────────┘  └──────────────┘            │
│                                                                  │
│  ┌──────────────┐                                                │
│  │  Read-Only   │                                                │
│  │   Observer   │  ← Used for balance & status queries           │
│  │  (gRPC/HTTP) │                                                │
│  └──────────────┘                                                │
└──────────────────────────────────────────────────────────────────┘
```

### Technology Stack

**Backend:**
- Rust - Repository-pinned nightly toolchain
- Axum 0.8 - Modern async web framework
- Tokio 1.0 - Asynchronous runtime
- Tower-HTTP 0.7 - HTTP middleware
- secp256k1 + blake2 - Cryptographic signing
- f1r3fly-models - Protobuf types for deploy signing

**Frontend:**
- React 19.3 - UI framework
- TypeScript 6.0 - Type-safe JavaScript
- Vite 8.4 - Fast build tool
- Redux Toolkit 2.14 - State management

**Infrastructure:**
- Docker - Containerization
- Docker Compose - Multi-container orchestration

See [server/Cargo.toml](server/Cargo.toml) and [web/package.json](web/package.json) for complete dependencies.

---

## Documentation

### Backend Documentation

**[server/README.md](server/README.md)** - Backend overview, quick start, architecture, and navigation

**[server/API.md](server/API.md)** - Complete API reference
- All endpoints (GET /config, POST /transfer, GET/HEAD /balance, GET /deploy)
- Request/response formats
- Error codes, rate limits and handling
- CORS configuration
- Usage examples with curl

**[server/CONFIGURATION.md](server/CONFIGURATION.md)** - Configuration guide
- All environment variables explained
- Required vs optional settings
- Validation rules
- Security best practices
- Docker deployment configuration

**[server/DEVELOPMENT.md](server/DEVELOPMENT.md)** - Development guide
- Development environment setup
- Running and debugging
- Code structure and patterns
- Building
- Troubleshooting common issues

### Manual deployments

In GitHub Actions, open the workflow for your target, choose **Run workflow**,
and select the corresponding branch.

| Frontend target | Branch | Workflow |
| --- | --- | --- |
| Testnet | `testnet` | [Testnet Faucet Frontend Deployment](.github/workflows/deploy-faucet-frontend-testnet.yml) |
| Internal Dev | `dev` | [Dev Faucet Frontend Deployment](.github/workflows/deploy-faucet-frontend-dev.yml) |

The frontend workflows reject other branches and tags before requesting AWS
credentials. The frontend deployment target for `main` is currently undefined.
Testnet uses the `asi-chain-faucet-prod-frontend` CodeBuild project in `us-east-1`.

GitHub requires the manual workflow files on the default branch (`main`).
Each run uses the workflow version on the selected branch, so the updated Dev
workflow must also reach `dev` before its branch check takes effect there.
[GitHub's manual workflow guide](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/manually-run-a-workflow)

For manual backend deployments, use
[Deploy Faucet Backend Dev](.github/workflows/deploy-faucet-server-dev.yml).

### Additional Resources

- **[ASI Alliance Documentation](https://docs.asichain.io)** - General ASI blockchain documentation
- **[GitHub Repository](https://github.com/asi-alliance/asi-chain-faucet)** - Source code and issue tracking

---

## Contributing

### Tests and continuous integration

The **Faucet tests** workflow runs for pull requests targeting `dev` or `main`,
pushes to either branch, and manual runs. It checks backend formatting and runs
`cargo test --locked --all-targets` with the toolchain in
`server/rust-toolchain.toml` and the committed Cargo git dependency.
**Faucet frontend tests** runs the amount and CAPTCHA tests, TypeScript/Vite build and lint
with Node.js 24, plus the Nginx proxy smoke test. On the same branches it runs
when files in `web/`, its own workflow or a frontend deployment workflow change.
Both test workflows also support manual runs.
Test logs are retained as workflow artifacts for seven days, including failed
test runs. Superseded runs for the same PR are cancelled.

To run the same checks locally after installing the prerequisites:

```bash
(cd server && cargo fmt --all -- --check && cargo test --locked --all-targets)
(cd web && npm ci --no-audit --no-fund && npm test && npm run build && npm run lint)
(cd web && ./tests/nginx-proxy-smoke.sh)  # requires Docker with Compose
```

The **Faucet dependency audit** workflow audits both lockfiles on the same
branches, weekly, and on manual runs. It runs the pinned `cargo-audit 0.23.0`
against `server/Cargo.lock` and `npm audit` against `web/package-lock.json`.
Backend vulnerabilities, unsound advisories and yanked versions fail; frontend
high and critical advisories fail. Informational findings are uploaded as
workflow artifacts. To reproduce the checks locally:

```bash
(cd server && cargo audit --deny unsound --deny yanked)
(cd web && npm audit --audit-level=high)
```

See [server/DEVELOPMENT.md](server/DEVELOPMENT.md#dependency-audits) for the
audit policy and current retention decisions.

The frontend dependency lockfile is committed and used by CI and Docker builds.
These tests use local fixtures, HTTP stubs and a stub proxy upstream; they
need no validator keys, live nodes, or deployment credentials.

The frontend uses Node.js 24, matching the Docker build image and the frontend
test workflow. It keeps TypeScript 6.0 within the supported `typescript-eslint`
range and uses Vite 8.4 together with `@vitejs/plugin-react` 6.3, which requires
Vite 8. ESLint 10 and `@eslint/js` 10 are supported by `typescript-eslint` 8.75.
React Router 7.18 is retained because Router 8 is a separate compatibility
decision. The React hooks configuration keeps the existing `rules-of-hooks` and
`exhaustive-deps` checks while the React Compiler rules added in
`eslint-plugin-react-hooks` 7.x are evaluated separately. The former scoped
`minimatch` override is no longer needed because
`@typescript-eslint/typescript-estree` 8.75 depends on `minimatch` 11 directly,
which includes the fix for
[GHSA-g3hv-75wg-m249](https://github.com/advisories/GHSA-g3hv-75wg-m249).

Known issues and bugs are tracked in the [Issues](https://github.com/asi-alliance/asi-chain-faucet/issues) section.  
If you encounter a problem that is not listed, please feel free to open a new issue and provide as much detail as possible.

---

## License

This project is licensed under the Apache License 2.0. See [LICENSE](LICENSE) file for details.

---

ASI Alliance founding members: Fetch.ai, SingularityNET, and CUDOS
