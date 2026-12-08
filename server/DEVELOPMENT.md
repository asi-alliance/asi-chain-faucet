# Development Guide

Complete development guide for ASI Chain Faucet backend server.

---

## Table of Contents

1. [Getting Started](#getting-started)
2. [Development Environment](#development-environment)
3. [Running the Server](#running-the-server)
4. [Code Structure](#code-structure)
5. [Building](#building)
6. [Troubleshooting](#troubleshooting)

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

The backend uses [F1R3FLY-io/rust-client](https://github.com/F1R3FLY-io/rust-client)
at the revision in [Cargo.toml](Cargo.toml); `asi-alliance/asi-chain-client` `rust-dev` mirrors that commit.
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

# Request tokens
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
3. Implement connection pooling for nodes
4. Monitor with:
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
# Using curl with verbose output (adjust port if needed)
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
