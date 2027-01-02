# Development Guide

Complete development guide for ASI Chain Faucet backend server.

---

## Table of Contents

1. [Getting Started](#getting-started)
2. [Development Environment](#development-environment)
3. [Running the Server](#running-the-server)
4. [Code Structure](#code-structure)
5. [Building](#building)
6. [Dependency Audits](#dependency-audits)
7. [Troubleshooting](#troubleshooting)

---

## Getting Started

### Prerequisites

Install required tools before starting development:

**Rust Toolchain:**
```bash
# Install Rust (includes cargo)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Verify installation
rustc --version
cargo --version
```

The backend uses `nightly-2026-02-09`, selected automatically by
`server/rust-toolchain.toml`. Install it with
`rustup toolchain install nightly-2026-02-09` if needed.

**System Dependencies:**
```bash
# Ubuntu/Debian
sudo apt update
sudo apt install -y protobuf-compiler make perl

# macOS
brew install protobuf make
```

**Optional Development Tools:**
```bash
# Auto-reload on file changes
cargo install cargo-watch

# Code formatting
rustup component add rustfmt

# Linting
rustup component add clippy
```

### Initial Setup

1. **Clone the repository:**

```bash
git clone https://github.com/asi-alliance/asi-chain-faucet.git
cd asi-chain-faucet/server
```

The backend uses the [Rust client v0.3.3](https://github.com/F1R3FLY-io/rust-client/releases/tag/v0.3.3) library
with CLI features disabled. [Cargo.toml](Cargo.toml) pins the release commit
`9bf296a5b57a6f6e1fc0eec1782ccb8b200e5964`.
Cargo fetches the client automatically.
[Cargo.lock](Cargo.lock) records the exact client and node protocol revisions.
Phlo prices are positive uint256 values and are encoded as 32-byte protobuf values.

2. **Create configuration file:**

```bash
cp .env.example .env
```

3. **Edit `.env` with your development settings:**

```bash
# Minimal development config
PRIVATE_KEY=<your_test_private_key>
NODE_HOSTS=["<your_testnet_node_host>"]
NODE_GRPC_PORTS=[<your_node_grpc_port>]
NODE_HTTP_PORTS=[<your_node_http_port>]
OBSERVER_HOST=<your_observer_host>
RUST_LOG=asi_faucet=debug,tower_http=debug
```

---

## Development Environment

### Environment Variables for Development

Create a `.env` file with development-specific settings:

```bash
# Development Configuration
FAUCET_TOKEN_DECIMALS=18  # Must match the development chain
FAUCET_AMOUNT=10000      # ASI tokens
FAUCET_MAX_BALANCE=20000 # ASI tokens
PRIVATE_KEY=<dev_private_key>

# Local or testnet nodes
NODE_HOSTS=["<your_node_host>"]  # Host without port (e.g., "192.168.1.1" or "node.example.com")
NODE_GRPC_PORTS=[<your_node_grpc_port>]
NODE_HTTP_PORTS=[<your_node_http_port>]
OBSERVER_HOST=localhost
OBSERVER_GRPC_PORT=40452
OBSERVER_HTTP_PORT=40453

# Development server settings
SERVER_HOST=127.0.0.1
SERVER_PORT=8000

# Verbose logging
RUST_LOG=asi_faucet=debug,tower_http=debug,axum=debug

# Relaxed deploy checking
DEPLOY_MAX_WAIT_SEC=10
DEPLOY_CHECK_INTERVAL_SEC=2
```

---

## Running the Server

### Development Mode

**Basic run:**
```bash
cargo run
```

**With release optimizations:**
```bash
cargo run --release
```

**With auto-reload (requires cargo-watch):**
```bash
cargo watch -x run
```

**With specific log level:**
```bash
RUST_LOG=debug cargo run
```

**With custom port:**
```bash
SERVER_PORT=8080 cargo run
```

### Development Workflow

1. **Start the server:**
```bash
cargo watch -x run
```

2. **In another terminal, test endpoints:**
```bash
# Balance check (adjust port if needed)
curl http://localhost:40470/balance/11114GuXVLzHJqUqDUJGLJJsn8c1ASIhztKZtG1KN1jV48XPBUdVzKBD3R

# Check that a direct request without CAPTCHA cannot submit a transfer.
curl -X POST http://localhost:40470/transfer \
  -H "Content-Type: application/json" \
  -d '{"to_address":"11114GuXVLzHJqUqDUJGLJJsn8c1ASIhztKZtG1KN1jV48XPBUdVzKBD3R"}'
```

3. **Make code changes** - server auto-reloads with cargo-watch

---

## Code Structure

### Module Organization

```
src/
├── main.rs              # Entry point, logging setup
├── config.rs            # Configuration loading and validation
├── utils.rs             # Token conversion alias, node selection, validation
│
├── core/                # Application core
│   ├── mod.rs
│   └── app.rs           # App state and lifecycle
│
├── api/                 # HTTP API layer
│   ├── mod.rs
│   ├── router.rs        # Route definitions
│   ├── models.rs        # Request/response types
│   ├── handlers/        # Endpoint handlers
│   │   ├── mod.rs
│   │   ├── transfer.rs
│   │   ├── balance.rs
│   │   └── deploy.rs
│   └── middleware/      # Custom middleware
│       ├── mod.rs
│       └── request_id.rs
│
└── services/            # Business logic
    ├── mod.rs
    ├── alerts.rs        # Mattermost notifications
    ├── claims.rs        # Durable per-recipient reservations
    ├── metrics.rs       # Process-local claim metrics and log snapshots
    └── node_cli.rs      # Blockchain interaction service
```

The faucet's `utils::tokens_to_units` is a local alias for
`node_cli::vault::tokens_to_dust`. The Rust-client API keeps its original name.
Reservations are persisted before submission and reconciled on a later claim;
the backend does not poll them in the background. Overdue alerts and
pending-age metrics are therefore evaluated on that reconciliation. Metrics are
process-local, logged as changed snapshots at most once per minute, and never
served from an HTTP endpoint.

### Adding New Endpoints

1. **Define request/response models in `api/models.rs`:**

```rust
#[derive(Debug, Deserialize)]
pub struct MyRequest {
    pub field: String,
}

#[derive(Debug, Serialize)]
pub struct MyResponse {
    pub result: String,
}
```

2. **Create handler in `api/handlers/`:**

```rust
use crate::api::models::{ApiResult, MyRequest, MyResponse};
use axum::{extract::State, Json};

pub async fn my_handler(
    State(state): State<AppState>,
    Json(request): Json<MyRequest>,
) -> ApiResult<MyResponse> {
    // Implementation
    Ok(Json(MyResponse {
        result: "success".to_string(),
    }))
}
```

3. **Register route in `api/router.rs`:**

```rust
use crate::api::handlers::my_handler;

pub fn create_router(app_state: AppState) -> Router {
    Router::new()
        .route("/my-endpoint", post(my_handler))
        // ... existing routes
        .with_state(app_state)
}
```

### Adding New Services

1. **Create service module in `services/`:**

```rust
// services/my_service.rs
pub struct MyService {
    config: AppConfig,
}

impl MyService {
    pub fn new(config: AppConfig) -> Self {
        Self { config }
    }
    
    pub async fn do_something(&self) -> Result<String> {
        // Implementation
        Ok("result".to_string())
    }
}
```

2. **Export in `services/mod.rs`:**

```rust
pub mod my_service;
pub use my_service::MyService;
```

3. **Use in handlers:**

```rust
let service = MyService::new(state.config.clone());
let result = service.do_something().await?;
```

---

## Building

### Development Build

```bash
cargo build
```

Output: `target/debug/asi-faucet`

### Release Build

```bash
cargo build --release
```

Output: `target/release/asi-faucet`

**Optimizations:**
- Smaller binary size
- Faster execution
- Longer compile time
- No debug symbols

### Build for Specific Target

```bash
# List available targets
rustc --print target-list

# Build for specific target
cargo build --release --target x86_64-unknown-linux-musl
```

### Docker Build

```bash
docker build -t asi-faucet-server:latest .
```

---

## Dependency Audits

The workflow [.github/workflows/audit.yml](../.github/workflows/audit.yml) runs
two jobs on pull requests and pushes to `dev` and `main`, weekly on a schedule,
and on manual dispatch.

The backend audit checks the committed [Cargo.lock](Cargo.lock) against the
[RustSec Advisory Database](https://rustsec.org/).

The frontend audit checks [web/package-lock.json](../web/package-lock.json) with
`npm audit`. High and critical advisories fail. Moderate, low and informational
findings are non-blocking and uploaded as the `frontend-dependency-audit`
artifact. The job reads the committed lockfile and does not install
`node_modules` or run the frontend build.

### Audit policy

- **Vulnerabilities** always fail the backend audit. Do not add `--ignore`
  entries for vulnerabilities.
- **Unsound** advisories and **yanked** versions fail the backend audit through
  `--deny unsound --deny yanked`.
- **Unmaintained**, **notice** and other informational advisory kinds are
  non-blocking. They are printed in CI and the JSON report is uploaded as the
  `backend-dependency-audit` artifact. Every such finding must be listed below
  with a retention rationale and an owner follow-up before the change that
  introduces it is merged.
- The backend audit scans the full committed lockfile, including build
  dependencies, without filtering by target or features. This is intentionally
  conservative.
- The RustSec database is fetched at run time, so new advisories are reported
  without waiting for a dependency update. `cargo-audit` itself is pinned to
  `0.23.0` in CI.
- The frontend audit fails on high and critical npm advisories. Lower-severity
  findings are recorded in the artifact and reviewed on the weekly run.

The workflow does not run compiled-binary scanning (`cargo audit bin`),
license/source policy (`cargo-deny`) or source code review. The backend job
covers Rust dependency advisories only; the frontend job covers npm dependency
advisories only.

Run the same checks locally from the repository root:

```bash
(cd server && cargo install cargo-audit --version 0.23.0 --locked)
(cd server && cargo audit --deny unsound --deny yanked)
(cd server && cargo audit --format json > backend-audit.json)  # optional record
(cd web && npm audit --audit-level=high)
```

### Reviewed baseline

Last reviewed on 2026-12-09 with the CI audit workflow against the current
RustSec advisory database: **0 vulnerabilities, 0 unsound and 0 yanked
dependencies** after updating `serde` to `1.0.230`. The following unmaintained
warnings remain and are retained deliberately.

| Dependency | Relationship | Advisory | Retention rationale and owner |
| --- | --- | --- | --- |
| `bincode 1.3.3` | Transitive through `crypto`, `heed-types`, `rholang`, `rspace_plus_plus` and `shared` in the node graph | [RUSTSEC-2025-0141](https://rustsec.org/advisories/RUSTSEC-2025-0141) | `bincode` 1.x defines serialized node state and protocol payloads; 2.x and 3.x are incompatible format changes. Retain until `F1R3FLY-io/f1r3node-rust` migrates and node compatibility is verified. A faucet-side override would break shared serialization. |
| `chrono 0.4.45` | Transitive through `node_cli`, `rspace_plus_plus` and `x509-certificate`; direct faucet use was replaced by `time` | [RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543) | No patched release exists. The remaining copy belongs to the client/node graph. Follow up with `F1R3FLY-io/rust-client` and `F1R3FLY-io/f1r3node-rust`; the faucet no longer imports `chrono`. |
| `dotenv 0.15.0` | Transitive through `rholang`; direct faucet use was replaced by `dotenvy 0.15.7` | [RUSTSEC-2021-0141](https://rustsec.org/advisories/RUSTSEC-2021-0141) | `rholang` still loads it. Follow up with `F1R3FLY-io/f1r3node-rust`. Optional `.env` loading, environment precedence and a missing file are covered by tests in `src/config.rs`. |
| `paste 1.0.15` | Transitive through `rholang` | [RUSTSEC-2024-0436](https://rustsec.org/advisories/RUSTSEC-2024-0436) | The proc macro is used by `rholang`; no patched release exists. Follow up with `F1R3FLY-io/f1r3node-rust`; do not replace it with an unverified fork in the faucet lockfile. |

### Adopted maintenance changes

| Change | Reason |
| --- | --- |
| `dotenv 0.15.0` to `dotenvy 0.15.7` | Removes the direct unmaintained dependency. Existing process environment variables keep precedence and a missing `.env` remains optional. |
| `serde_json 1.0.154` to `1.0.157` | Fixes [RUSTSEC-2026-0649](https://rustsec.org/advisories/RUSTSEC-2026-0649), [RUSTSEC-2026-0650](https://rustsec.org/advisories/RUSTSEC-2026-0650) and [RUSTSEC-2026-0659](https://rustsec.org/advisories/RUSTSEC-2026-0659). |
| `serde 1.0.229` to `1.0.230` | `serde`, `serde_core` and `serde_derive` 1.0.229 were yanked. `1.0.230` is the non-yanked patch and clears the `--deny yanked` audit gate. |
| Direct `chrono` use to `time 0.3.55` | Removes direct use of an unmaintained crate (RUSTSEC-2026-0543) without adding a package that is not already in the dependency graph. Error timestamps remain RFC 3339. |

### Reviewed but retained upgrade lines

| Crate | Current | Newer line | Decision |
| --- | --- | --- | --- |
| `reqwest` | `0.12.28` | `0.13.5` | Retain. `node_cli 0.3.3` uses `reqwest 0.12`; upgrading only the direct line would link two HTTP/TLS stacks and change the default rustls provider and root handling. Revisit when the pinned client moves to a newer `reqwest` line. |
| `rand` | `0.9.5` | `0.10.4` | Retain. The client/node graph shares `rand 0.9.5`, and the faucet only uses it to select a validator. `0.10` renames APIs without a security benefit here. Revisit with the client. |
| `num-bigint` | `0.4.8` | `0.5.1` | Retain. `node_cli::vault::parse_amount` returns `num-bigint 0.4` values; `0.5` would create two incompatible `BigUint` types and force string conversion. Revisit with the client so exact uint256 amounts stay covered. |

Formatting, locked tests and the release build continue to cover exact amounts,
eligibility ceilings, transfer signing and the client protocol path.

---

## Troubleshooting

### Common Development Issues

#### "error: linker `cc` not found"

**Solution:**
```bash
# Ubuntu/Debian
sudo apt install build-essential

# macOS
xcode-select --install
```

#### "protoc not found"

**Solution:**
```bash
# Ubuntu/Debian
sudo apt install protobuf-compiler

# macOS
brew install protobuf
```

#### Client dependency fetch fails

Cargo downloads the pinned client revision from GitHub. Verify network access,
then retry from `server`:

```bash
cargo fetch --locked
```

To change the client revision, update `rev` in `server/Cargo.toml`, refresh
`server/Cargo.lock`, and run the backend checks before committing both files.

#### "error: failed to compile openssl-sys"

**Solution:**
```bash
# Ubuntu/Debian
sudo apt install pkg-config libssl-dev

# macOS
brew install openssl
export OPENSSL_DIR=$(brew --prefix openssl)
```

#### Server starts but endpoints return 404

**Check:**
1. Routes are registered in `api/router.rs`
2. Server is listening on expected port
3. Request path matches route definition
4. HTTP method (GET/POST) matches

#### "Address already in use" error

**Solution:**
```bash
# Find process using port (adjust port number)
lsof -i :40470

# Kill process
kill -9 <PID>

# Or change SERVER_PORT in .env
SERVER_PORT=8080
```

#### "Failed to connect to node"

**Check:**
1. Node is running and accessible
2. Firewall allows connection
3. Correct host and port in `.env`
4. Network connectivity

```bash
# Test connection
nc -zv <node_host> <port>

# Or use curl for HTTP
curl http://<node_host>:<http_port>
```

#### "PRIVATE_KEY environment variable is required"

**Solution:**
```bash
# Ensure .env file exists
ls -la .env

# Check PRIVATE_KEY is defined
grep PRIVATE_KEY .env

# Verify .env is in correct directory (server/)
pwd  # Should be .../asi-chain-faucet/server
```

### Performance Issues

#### Slow compilation

**Solutions:**
1. Use incremental compilation (enabled by default in dev)
2. Reduce optimization level in dev
3. Use `cargo-chef` for Docker builds
4. Add to `~/.cargo/config.toml`:
```toml
[build]
incremental = true
```

#### High memory usage

**Solutions:**
1. Build with `--release` flag
2. Reduce `DEPLOY_MAX_WAIT_SEC` to decrease concurrent operations
3. Monitor with:
```bash
cargo build --release
/usr/bin/time -v target/release/asi-faucet
```

### Debugging Network Issues

**Test node connectivity:**
```bash
# gRPC port
grpcurl -plaintext <node_host>:<grpc_port> list

# HTTP port
curl -v http://<node_host>:<http_port>
```

**Capture HTTP traffic:**
```bash
# Using tcpdump (adjust port if SERVER_PORT changed)
sudo tcpdump -i any -A 'tcp port 40470'

# Using wireshark
wireshark
```

**Test API endpoints:**
```bash
# Expect captcha_invalid or captcha_unavailable for a direct, unverified claim.
curl -v -X POST http://localhost:40470/transfer \
  -H "Content-Type: application/json" \
  -d '{"to_address":"11114GuXVLzHJqUqDUJGLJJsn8c1ASIhztKZtG1KN1jV48XPBUdVzKBD3R"}'
```

### Getting Help

If issues persist:

1. Check logs with `RUST_LOG=debug`
2. Review [API.md](API.md) for endpoint details
3. Review [CONFIGURATION.md](CONFIGURATION.md) for config details
4. Search existing GitHub issues
5. Create new issue with:
   - Rust version (`rustc --version`)
   - OS and version
   - Configuration (with sensitive data removed)
   - Full error message
   - Steps to reproduce

---

For API documentation, see [API.md](API.md).  
For configuration details, see [CONFIGURATION.md](CONFIGURATION.md).
