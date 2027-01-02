# Configuration Reference

Complete configuration guide for ASI Chain Faucet backend server.

---

## Overview

### Exact amounts and native precision

`FAUCET_TOKEN_DECIMALS` is an integer in 0..18, default 18. The selected node
must report the same precision before the faucet signs a transfer. Its own
HTTP status supplies the minimum phlo price used for that submission. For a
new signed transfer, the faucet uses the lower of `DEPLOY_PHLO_LIMIT` and
the validator's advertised `maxPhloLimit`. It uses the configured limit if
the status provides no cap and rejects a nonpositive advertised cap.
`FAUCET_AMOUNT` and `FAUCET_MAX_BALANCE` both use ASI token decimal strings:
`10000` means 10,000 ASI, regardless of configured precision. Fractional ASI
values are accepted only when exactly representable at that precision. Both
values are scaled once at startup into exact uint256 atomic units. Eligibility
is strictly `balance < ceiling`; equality is ineligible.
The threshold applies to the balance before distribution, not the resulting
post-transfer balance. It is not a cumulative claim or rate limit.
The default eligibility ceiling is 20,000 whole ASI tokens. Review monetary
settings explicitly when changing network precision. Invalid or overflowing monetary configuration fails startup.
Effective amounts and ceilings are logged at
`info` level in both ASI and atomic units, with the configured precision.

`GET /config` exposes native precision, atomic distribution amount, atomic
eligibility ceiling and the eligibility policy. The frontend reads these
server settings together with the balance. Its legacy `VITE_TOKEN_DECIMALS`
and `VITE_FAUCET_BALANCE_LIMIT` settings are ignored; `/config` is authoritative.
Unavailable, malformed, negative, or inexact balance responses do not enable claims.
Balance reads retain the system-vault exploratory query and the configured
`EXPLORATORY_RETRY_BUDGET_SEC` for observer capacity refusals.

The backend uses the [Rust client v0.3.3](https://github.com/F1R3FLY-io/rust-client/releases/tag/v0.3.3) library
with CLI features disabled. [Cargo.toml](Cargo.toml) pins the release commit
`9bf296a5b57a6f6e1fc0eec1782ccb8b200e5964`.
Cargo fetches the client automatically.
[Cargo.lock](Cargo.lock) records the exact client and node protocol revisions.
Phlo prices are positive uint256 values and are encoded as 32-byte protobuf values.
The validator and observer must support the uint256 monetary wire protocol.
The ASI system-vault transfer ABI and exact balance query remain in use.
HTTP integer and Phlo price responses accept string and legacy numeric encodings.
Balances, transfer amounts and the validator's minimum Phlo price retain
uint256 precision. The client rejects a zero price or a maximum charge
that exceeds uint256 before signing.
Build with the committed `nightly-2026-02-09` toolchain and `Cargo.lock`.

The backend reads environment variables and a `.env` file at startup. Process
environment variables take precedence over values in `.env`, and a missing
`.env` file is ignored. Monetary settings, required secrets and deploy
parameters are validated before serving. Observer and validator connectivity is
checked by actual requests.

---

## Environment Variables

### Startup and Transfer Settings

`PRIVATE_KEY` is required at startup. Transfers require the validator arrays
below and [claim verification](#claim-verification), including trusted proxy settings.

#### PRIVATE_KEY

```bash
PRIVATE_KEY=<your_private_key_here>
```

**Description:** Private key of the faucet wallet used to sign all token transfer transactions.

**Format:** Hexadecimal string

**Security:**
- Never commit this to version control
- Store in secure secrets management system in production
- Rotate periodically
- Monitor faucet wallet balance

---

#### NODE_HOSTS

```bash
NODE_HOSTS=["192.168.1.10","192.168.1.11","192.168.1.12"]
```

**Description:** Array of validator node hostnames or IP addresses used for token transfers.

**Format:** Bracketed, comma-separated hostnames or IP addresses without a URL scheme or port

**Requirements:**
- Must have same length as `NODE_GRPC_PORTS` and `NODE_HTTP_PORTS`
- At least one node must be specified
- All nodes should be accessible from the server
- This is a REQUIRED variable with no default value

**Example:**
```bash
NODE_HOSTS=["validator1.example.com","validator2.example.com"]
# or with IP addresses:
NODE_HOSTS=["192.168.1.10","192.168.1.11","192.168.1.12"]
```

---

#### NODE_GRPC_PORTS

```bash
NODE_GRPC_PORTS=[40412,40422,40432]
```

**Description:** Array of gRPC port numbers for each validator node.

**Format:** JSON array of integers

**Requirements:**
- Must have same length as `NODE_HOSTS` and `NODE_HTTP_PORTS`
- Each port corresponds to the node at the same index in `NODE_HOSTS`
- This is a REQUIRED variable with no default value

**Example:**
```bash
NODE_GRPC_PORTS=[40412,40422,40432]
```

---

#### NODE_HTTP_PORTS

```bash
NODE_HTTP_PORTS=[40413,40423,40433]
```

**Description:** Array of HTTP port numbers for each validator node.

**Format:** JSON array of integers

**Requirements:**
- Must have same length as `NODE_HOSTS` and `NODE_GRPC_PORTS`
- Each port corresponds to the node at the same index in `NODE_HOSTS`
- This is a REQUIRED variable with no default value

**Example:**
```bash
NODE_HTTP_PORTS=[40413,40423,40433]
```

---

#### OBSERVER_HOST

```bash
OBSERVER_HOST=observer.example.com
```

**Description:** Hostname or IP address of the read-only observer node used for balance queries and deploy status checks.

**Format:** String (hostname or IP)

**Validation:** The value must be a bare hostname or IP address without a scheme, path or port. The service refuses to start when `OBSERVER_HOST` and `OBSERVER_HTTP_PORT` do not form a valid node endpoint; put the port in `OBSERVER_HTTP_PORT`.

**Default:** localhost

**Purpose:**
- Balance queries
- Transaction status checks
- Does not perform writes
- Reduces load on validator nodes

**Example:**
```bash
OBSERVER_HOST=localhost
# or with custom host:
OBSERVER_HOST=observer.example.com
# or with IP:
OBSERVER_HOST=192.168.1.20
```

---

### Optional Variables

These variables have default values and can be omitted:

#### FAUCET_AMOUNT

```bash
FAUCET_AMOUNT=10000
```

**Description:** Amount of ASI tokens to send per transfer request.

**Format:** Positive decimal ASI token string, exactly representable at configured precision.

**Unit:** ASI tokens, the same unit as `FAUCET_MAX_BALANCE`. Both are converted using `FAUCET_TOKEN_DECIMALS` (default 18).

**Default:** 10000

**Validation:** Must be greater than 0 and fit uint256 atomic units. The
distribution amount is independent of the pre-claim eligibility ceiling.

**Example:**
```bash
FAUCET_AMOUNT=10000  # Send 10,000 ASI per request
```

---

#### FAUCET_MAX_BALANCE

```bash
FAUCET_MAX_BALANCE=20000
```

**Description:** Pre-claim eligibility ceiling in whole ASI tokens. A balance equal to the ceiling is ineligible.

**Format:** Positive decimal token string, exactly representable at configured precision and within uint256 atomic units.

**Unit:** Whole ASI tokens. The server's historical whole-token interpretation is retained.

**Default:** 20000

**Purpose:** Checks the observed balance before a claim. Durable pending-claim reconciliation is separate (see the claim reservations section below), as is rate limiting.

**Example:**
```bash
FAUCET_MAX_BALANCE=20000  # Addresses with 20,000+ ASI are ineligible
```

---

#### OBSERVER_GRPC_HOST

Set the optional `OBSERVER_GRPC_HOST` to send exploratory reads to a different host.
It defaults to `OBSERVER_HOST`. For example, set `OBSERVER_HOST` to a trusted
HTTP observer pool, `OBSERVER_HTTP_PORT` to its listener port and
`OBSERVER_GRPC_HOST` to a direct observer. Every target must serve the same
chain and genesis. With a single host, both protocols depend on that host.

#### OBSERVER_GRPC_PORT

```bash
OBSERVER_GRPC_PORT=40452
```

**Description:** gRPC port of the read-only observer node.

**Format:** Integer (1-65535)

**Default:** 40452

**Used For:**
- Balance queries via gRPC

**Example:**
```bash
OBSERVER_GRPC_PORT=40452
```

---

#### OBSERVER_HTTP_PORT

```bash
OBSERVER_HTTP_PORT=40453
```

**Description:** HTTP port of the read-only observer node.

**Format:** Integer (1-65535)

**Default:** 40453

**Used For:**
- Deploy status queries via HTTP

**Example:**
```bash
OBSERVER_HTTP_PORT=40453
```

---

#### SERVER_HOST

```bash
SERVER_HOST=0.0.0.0
```

**Description:** IP address the server should bind to.

**Format:** IP address string

**Default:** 0.0.0.0

**Options:**
- `0.0.0.0` - Listen on all network interfaces (recommended for production)
- `127.0.0.1` - Listen only on localhost (for local development)
- Specific IP - Listen on specific network interface

**Example:**
```bash
SERVER_HOST=0.0.0.0  # Accept connections from any network
```

---

#### SERVER_PORT

```bash
SERVER_PORT=40470
```

**Description:** Port the server should listen on.

**Format:** Integer (1-65535)

**Default:** 8000

**Note:** The `.env.example` file uses 40470, but if this variable is not set, the server defaults to port 8000.

**Recommendation:** Use ports above 1024 to avoid requiring root privileges

**Example:**
```bash
SERVER_PORT=8080
```

---

#### DEPLOY_MAX_WAIT_SEC

```bash
DEPLOY_MAX_WAIT_SEC=6
```

**Description:** Controls the number of status attempts within one `/deploy/{id}` request.

**Format:** Integer (positive)

**Default:** 6

**Purpose:** Sets the polling budget together with `DEPLOY_CHECK_INTERVAL_SEC`.
It is not a wall-clock deadline: node requests add latency, and the `/deploy`
route has an independent seven-second timeout.

**Calculation:** Maximum attempts = `max(1, DEPLOY_MAX_WAIT_SEC / DEPLOY_CHECK_INTERVAL_SEC)` using integer division.

**Example:**
```bash
DEPLOY_MAX_WAIT_SEC=10  # Configure five attempts at the default two-second interval
```

---

#### DEPLOY_CHECK_INTERVAL_SEC

```bash
DEPLOY_CHECK_INTERVAL_SEC=2
```

**Description:** Interval (in seconds) between deploy status check attempts.

**Format:** Integer (positive)

**Default:** 2

**Purpose:** Controls polling frequency when checking deploy status

**Calculation:** Number of attempts = `max(1, DEPLOY_MAX_WAIT_SEC / DEPLOY_CHECK_INTERVAL_SEC)` using integer division.

**Example:**
```bash
DEPLOY_CHECK_INTERVAL_SEC=1  # Check every second
```

---

#### RUST_LOG

```bash
RUST_LOG=asi_faucet=info,tower_http=debug
```

**Description:** Logging level configuration for different components.

**Format:** Comma-separated list of `module=level` pairs

**Default:** `asi_faucet=info,tower_http=debug,axum=debug`

**Log Levels (from least to most verbose):**
- `error` - Critical errors only
- `warn` - Warnings and errors
- `info` - Informational messages
- `debug` - Detailed debugging information
- `trace` - Very detailed trace information

**Common Configurations:**

Production (minimal logging):
```bash
RUST_LOG=asi_faucet=info,tower_http=warn
```

Development (detailed logging):
```bash
RUST_LOG=asi_faucet=debug,tower_http=debug,axum=debug
```

Debugging (maximum verbosity):
```bash
RUST_LOG=asi_faucet=trace,tower_http=trace
```

---

#### ALERTS_ENABLED

```bash
ALERTS_ENABLED=false
```

**Description:** Master switch for critical-error alerts posted to a Mattermost channel.

**Default:** `false`

**Notes:** When `false`, the service behaves exactly as before and no outgoing webhook requests are made. When `true`, `MATTERMOST_WEBHOOK_URL` becomes required and the server refuses to start without it.

---

#### MATTERMOST_WEBHOOK_URL

```bash
MATTERMOST_WEBHOOK_URL=https://mattermost.example.com/hooks/xxxxxxxxxxxxxxxxx
```

**Description:** Mattermost incoming webhook URL that receives alert messages.

**Default:** none

**Required:** only when `ALERTS_ENABLED=true`

**Notes:** Treated as a secret — it is masked as `***` in debug logs and never included in alert message bodies.

---

#### MATTERMOST_CHANNEL

```bash
MATTERMOST_CHANNEL=asi-faucet-alerts
```

**Description:** Overrides the channel configured on the webhook itself.

**Default:** unset (the webhook's own default channel is used)

---

#### MATTERMOST_USERNAME

```bash
MATTERMOST_USERNAME=asi-faucet
```

**Description:** Display name the alert is posted under.

**Default:** `asi-faucet`

---

#### ALERT_THROTTLE_SEC

```bash
ALERT_THROTTLE_SEC=300
```

**Description:** Deduplication window, in seconds, applied per event type. Repeats of the same event type inside the window are suppressed; the next message sent after the window reports how many repeats were suppressed.

**Default:** `300`

---

#### ALERT_TIMEOUT_SEC

```bash
ALERT_TIMEOUT_SEC=5
```

**Description:** Timeout, in seconds, for a single webhook delivery attempt. Delivery runs off the request path, so this never delays an HTTP response.

**Default:** `5`

---

#### ALERT_ENVIRONMENT

```bash
ALERT_ENVIRONMENT=staging
```

**Description:** Environment label shown in the alert header, so messages from different deployments are distinguishable.

**Default:** `unknown`

---

#### FAUCET_CLAIM_OVERDUE_SEC

```bash
FAUCET_CLAIM_OVERDUE_SEC=1800
```

**Description:** Age, in seconds, at which a still-pending reservation raises a
`Pending claim overdue` alert and is counted in the overdue metric.

**Format:** Positive integer seconds. An invalid value prevents startup.

**Default:** `1800` (30 minutes)

**Validation:** Must be greater than 0. A value of `0` stops startup; an
unparseable value falls back to the documented default like other optional
integer settings.

**Behavior:** The threshold is evaluated only when an existing reservation is
reconciled during a claim retry; the backend has no background claim poller.
Alerts use the existing `ALERT_THROTTLE_SEC` window per event kind. The
threshold never releases the reservation and never admits a new claim. Follow
the [manual recovery guide](#inspecting-and-recovering-a-stuck-reservation)
when the alert fires.

---

## Critical Error Alerts

When enabled, the service posts these events to a Mattermost channel:

| Event | Raised when |
|-------|-------------|
| `No reachable nodes` | A transfer request is handled and none of the configured validator nodes reports readiness |
| `Transfer deploy failed` | The transfer deploy to a validator node returns an error |
| `Deploy failed` | Deploy polling reports execution failure, expiry, or a rejected vault transfer; finalized-claim reconciliation also reports execution or vault-transfer errors from available deploy detail |
| `Pending claim overdue` | A reservation is still `Pending` when retried after `FAUCET_CLAIM_OVERDUE_SEC`; the message includes the deploy ID, age, threshold and a link to the manual recovery guide |

Other failures stay in the logs, including balance query failures, deploy status failures, startup and configuration errors, and user validation errors.

Each message carries the environment label, service name, event type, error
text and event context. Signed deploy bytes are not included.


---

## Token Decimals and Frontend Integration

The backend validates `FAUCET_TOKEN_DECIMALS` in 0..18 and checks the selected
node's reported precision before signing. Monetary configuration errors fail startup.
The frontend reads `/config` for precision and atomic eligibility limits, so
claim decisions use the same units as the backend. Deploy this frontend with
the matching backend; an old backend without `/config` leaves claims unavailable.

For an isolated native18 configuration:

```bash
FAUCET_TOKEN_DECIMALS=18
FAUCET_AMOUNT=10.000000000000000001
FAUCET_MAX_BALANCE=100
```

This distributes `10.000000000000000001` ASI to an address whose observed
pre-claim balance is below 100 ASI. Transfer amounts and ceilings are bounded
by uint256. Fee prices use exactly 32 big-endian bytes at protobuf field 15
in signed deploys.

---

## Configuration File

### .env File Structure

Create a `.env` file in the `server/` directory:

```bash
# Faucet Configuration
FAUCET_TOKEN_DECIMALS=18
FAUCET_AMOUNT=10000
FAUCET_MAX_BALANCE=20000
FAUCET_CLAIMS_DIR=.faucet-claims
FAUCET_NETWORK_ID=default
FAUCET_CLAIM_OVERDUE_SEC=1800
PRIVATE_KEY=<your_private_key>

# Validator Nodes
NODE_HOSTS=["node1.asi.io","node2.asi.io","node3.asi.io"]
NODE_GRPC_PORTS=[40412,40422,40432]
NODE_HTTP_PORTS=[40413,40423,40433]

# Read-Only Observer Node
OBSERVER_HOST=observer.asi.io
OBSERVER_GRPC_PORT=40452
OBSERVER_HTTP_PORT=40453

# Server Configuration
SERVER_HOST=0.0.0.0
SERVER_PORT=40470

# Deploy Status Checking
DEPLOY_MAX_WAIT_SEC=6
DEPLOY_CHECK_INTERVAL_SEC=2
DEPLOY_PHLO_LIMIT=500000
EXPLORATORY_RETRY_BUDGET_SEC=20

# Logging
RUST_LOG=asi_faucet=info,tower_http=debug

# Alerts (Mattermost incoming webhook)
ALERTS_ENABLED=false
MATTERMOST_WEBHOOK_URL=
MATTERMOST_CHANNEL=
MATTERMOST_USERNAME=asi-faucet
ALERT_THROTTLE_SEC=300
ALERT_TIMEOUT_SEC=5
ALERT_ENVIRONMENT=unknown
```

### .env.example Template

The repository includes a `.env.example` template:

```bash
cp .env.example .env
# Edit .env with your actual values
```

---

## Configuration Validation

Startup validation covers the following settings:

### Validation Rules

1. **Required secret:** `PRIVATE_KEY` must be non-empty. The signing key's
   hexadecimal format is checked when preparing a transfer.
2. **Monetary values:** `FAUCET_TOKEN_DECIMALS` must be an integer in 0..18.
   `FAUCET_AMOUNT` and `FAUCET_MAX_BALANCE` must be positive ASI decimal
   strings, exactly representable at that precision and within uint256 atomic
   units. Payout size is independent of the pre-claim eligibility ceiling.
3. **Deploy parameters:** `DEPLOY_CHECK_INTERVAL_SEC` and `DEPLOY_PHLO_LIMIT`
   must be positive.
4. **Overdue threshold:** When set, `FAUCET_CLAIM_OVERDUE_SEC` must be a positive
   integer in seconds.
5. **Conditional secret:** `MATTERMOST_WEBHOOK_URL` must be non-empty when
   `ALERTS_ENABLED=true`.

The validator host and port arrays must be non-empty, parseable and have equal
lengths for transfers to work. The current loader falls back to an empty node
list when these arrays are missing or malformed, so this does not stop startup;
a claim that reaches validator selection then returns 503. Most optional
integer settings fall back to their documented defaults when parsing fails.
`FAUCET_NETWORK_ID` and journal storage are checked when opening the claim store.
No observer endpoint probe runs at startup or before signing; HTTP 404 is
reported when a real deploy status is queried.

### Validation Errors

If validation fails, the server will exit with a clear error message:

```
Error: PRIVATE_KEY environment variable is required
```

```
Error: FAUCET_AMOUNT must be greater than 0
```

```
Error: MATTERMOST_WEBHOOK_URL environment variable is required when ALERTS_ENABLED=true
```

```
Error: FAUCET_CLAIM_OVERDUE_SEC must be a positive integer in seconds
```

---

## Security Best Practices

### Private Key Management

**DO:**
- Store in environment variables or secrets manager
- Use separate keys for different environments (dev/staging/prod)
- Rotate keys periodically
- Monitor faucet wallet balance
- Set up alerts for low balance

**DON'T:**
- Commit to version control
- Share via unencrypted channels
- Use the same key across environments
- Store in plaintext files

---

## Environment-Specific Configuration

### Docker Deployment

When using Docker, pass environment variables through:

**docker-compose.yml:**
```yaml
services:
  faucet:
    env_file:
      - .env
```

**docker run:**
```bash
docker run --env-file .env asi-faucet-server
```



## Troubleshooting Configuration

### Common Issues

**"PRIVATE_KEY environment variable is required"**
- Ensure `.env` file exists in `server/` directory
- Check that `PRIVATE_KEY` is defined in `.env`
- Verify no typos in variable name

**No reachable validators / claim returns 503**
- Count elements in each array
- Ensure all arrays have identical lengths
- Check JSON array format: `["item1","item2"]`

**Malformed NODE_HOSTS configuration**
- Verify JSON array format
- Check for missing quotes around strings
- Ensure proper comma separation

**Server fails to start with an invalid observer endpoint**
- Keep `OBSERVER_HOST` to a bare hostname or IP address
- Put the port in `OBSERVER_HTTP_PORT`; do not include a scheme or path in `OBSERVER_HOST`

**Server fails to start with "Address already in use"**
- Another process is using `SERVER_PORT`
- Change `SERVER_PORT` to a different value
- Check for other faucet instances running

### Verification Commands

**Check if .env is loaded:**
```bash
cd server
cargo run 2>&1 | grep "Configuration loaded"
```

**Verify node connectivity:**
```bash
# Test gRPC port (replace with your node details)
nc -zv <your_node_host> <your_grpc_port>

# Test HTTP port (replace with your node details)
curl http://<your_node_host>:<your_http_port>
```

**Test configuration:**
```bash
# Set minimal config for testing
cat > .env << EOF
PRIVATE_KEY=test_key_for_validation
NODE_HOSTS=["localhost"]
NODE_GRPC_PORTS=[40451]
NODE_HTTP_PORTS=[40453]
OBSERVER_HOST=localhost
EOF

# Starts without a node connectivity probe; node operations fail when requested
cargo run
```

---

For API documentation, see [API.md](API.md).  
For development information, see [DEVELOPMENT.md](DEVELOPMENT.md).

## Claim verification

Configure all three parts before enabling claims on a new installation or
upgrade. A feedback CAPTCHA alone does not protect the transfer route.
The form opens a puzzle for each attempt. WAF checks the browser session
within its [immunity period](https://docs.aws.amazon.com/waf/latest/developerguide/waf-tokens-immunity-times.html).
This check does not bind a token to a specific wallet.

1. **API and proxy.** Generate 32 random bytes and encode them as 64 lowercase
   hexadecimal characters. Supply this value as `FAUCET_WAF_CAPTCHA_SECRET`
   to the API at startup and as the WAF rule value below. Keep it out of the
   browser, images, logs and source control. Restrict access to the WAF rule
   configuration. Set `FAUCET_TRUSTED_PROXY_IPS` to the immediate socket peers
   and [configure `FAUCET_X_FORWARDED_FOR_HOPS`](#client-ip-behind-a-reverse-proxy).
   Restrict the origin to the verified ingress path. Preserve the WAF marker
   unchanged. Forward one `X-Forwarded-For` chain and count each address
   appended by a trusted hop, including the bundled Nginx proxy.
2. **AWS WAF.** On the web ACL serving the transfer URL, first block incoming
   client headers with the `x-amzn-waf-` prefix. Before any terminating allow
   rule, match the Faucet host and `POST /api/transfer` (or `POST /transfer`
   if WAF sees the path after rewriting). Exclude reads and `OPTIONS`.
   Set the [CAPTCHA action](https://docs.aws.amazon.com/waf/latest/APIReference/API_CaptchaAction.html)
   and add a single entry to `Action.Captcha.CustomRequestHandling.InsertHeaders`
   with name `faucet-captcha` and the shared value. [WAF adds the prefix](https://docs.aws.amazon.com/waf/latest/developerguide/customizing-the-incoming-request.html)
   to produce `x-amzn-waf-faucet-captcha` on successful verification. Include
   that header in any origin forwarding allowlist. Never set a static marker
   on the proxy or a default allow action.
3. **Website.** Build with `VITE_JSAPI_URL` set to the AWS WAF CAPTCHA script
   URL and `VITE_CAPTCHA_TOKEN` set to the public encrypted API key for the
   website domain. Export both before `docker compose up --build` or
   `npm run build`. Serve over HTTPS. Allow the [WAF SDK origins](https://docs.aws.amazon.com/waf/latest/developerguide/waf-javascript-api-csp.html)
   in the site's content security policy. If the API uses a different domain,
   configure the web ACL token domain list and allow `X-Aws-Waf-Token` on
   preflight. Rebuild the website when these public settings change.

**Before rollout**, use a staging route with a test recipient and a stub
validator. Check that reads and preflights work without a puzzle. A fresh
session sending a transfer without a token should receive HTTP 405 from
WAF before the request reaches the API.
Complete the puzzle in the form and confirm one submission and the expected
client IP in the audit event. Exercise a pending retry and confirm the same
deploy ID. If the deploy finalizes during the puzzle, the form must close
it without another POST. The local proxy smoke test simulates the WAF marker
and cannot validate the deployed web ACL.

The API returns HTTP 503 `captcha_unavailable` for a missing or malformed
secret or an empty trusted proxy list. HTTP 403 `captcha_invalid` indicates
an untrusted peer, missing forwarding chain or invalid, absent or duplicate
marker. Read operations remain available.

The `asi_faucet::claim` tracing target records the request ID, client IP,
validated wallet, deploy ID when known, outcome and HTTP status. Early
rejections leave unavailable fields empty. A failed observer check retains
the verified journal ID in the audit event only. A `submitting` event records
the signed deploy ID before submission. It does not imply finalization.
Restrict access to these linked IP and wallet records.

## Transfer rate limits

Each Faucet process admits one `POST /transfer` every 15 seconds per client IP
and one every 30 seconds per valid recipient address. The IP limit applies
before body size and JSON checks. The recipient limit applies after vault
address and CAPTCHA validation and before any claim storage or node operation. Both are
independent of the balance ceiling.

A limited request returns HTTP 429 with `Retry-After` in whole seconds.
Read endpoints use separate admission from transfers. CORS preflights remain available during the cooldown.
Expired entries are reclaimed as requests arrive. Each limit keeps up to
16,384 active keys, and new keys wait for space when a table reaches capacity.
These limits are local to the process and start empty on restart. The signed
deploy and its retry deadline remain in the durable claim journal.

## Public balance read limits

Each Faucet process admits one `GET` or `HEAD /balance/{address}` request per
client IP every 60 seconds. This limit uses the same trusted-proxy settings as
transfers and has its own cooldown state. Responses that hit the cooldown
include HTTP 429 and `Retry-After`.

The process keeps a bounded 60-second cache of successful public balances and
shares in-flight lookups of the same address. It limits independent observer
reads and reports temporary unavailability with HTTP 503 and `Retry-After`.
Public reads have a three-second budget and skip capacity retries. An explicit
`Unimplemented` gRPC response can fall back to HTTP within that budget.
Transfer eligibility continues to use fresh reads with the claim policy below.

## Client IP behind a reverse proxy

Direct connections use the socket peer IP. IPv4-mapped IPv6 addresses use the
same limit as their IPv4 address.

When a private reverse proxy serves the Faucet, configure both settings
using the source address visible to the Faucet listener and the number of
addresses appended by the trusted ingress chain. Keep direct access to the
listener restricted to the configured peers.

| Setting | Default | Description |
|---|---|---|
| `FAUCET_TRUSTED_PROXY_IPS` | Empty | Comma-separated exact socket peer IPs allowed to supply `X-Forwarded-For`. |
| `FAUCET_X_FORWARDED_FOR_HOPS` | `1` | Position of the client IP counting from the right of a single `X-Forwarded-For` header. |

For a single reverse proxy, set the proxy to overwrite `X-Forwarded-For` with
the actual client IP and use one hop. For an ingress where a CDN appends the
client IP, a load balancer appends the CDN peer and the final proxy forwards
the header unchanged, use two hops. Count any address appended by the final
proxy as well. Enforce the configured path at each origin so every public
request reaching a trusted peer has the same trusted suffix length. If paths
vary, have the final proxy determine the client IP and send it as a single
value with one hop configured. [Proxy count and address selection](https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/X-Forwarded-For#selecting_an_ip_address)

Only headers from the configured socket peers are considered. A trusted
peer with no forwarding header uses its socket IP. If the header is present
but duplicated, too short, or malformed in the trusted suffix, transfer and
public balance requests return HTTP 400. Confirm that the public route preserves the expected
suffix before enabling proxy trust.

## Durable claim reservations (issue #44)

The ceiling is a strict **pre-claim eligibility threshold**, not a maximum
post-distribution balance. `/config` reports `eligibility_policy` as
`strict_pre_claim_threshold`; the UI displays the threshold. All monetary
values and journal amounts remain exact uint256 atomic-unit decimal strings.
See [Transfer rate limits](#transfer-rate-limits) for request admission before
claim reconciliation.

`FAUCET_CLAIMS_DIR` defaults to `.faucet-claims`. It must be a persistent local
filesystem with file locking, atomic rename and fsync support. Compose mounts
`/data/claims` on the `faucet-claims` named volume. Preserve this directory when
replacing a container or migrating the service. Do not run replicas with
independent journals; processes on the same host must share the same directory.
On opening the store, the namespace directory and every ancestor are fsynced
bottom-up, including the working directory for a relative root. This persists
all directory entries created for a new or nested journal root before serving
claims. A directory-sync failure prevents the store from opening.

Journal storage is supported on Linux/POSIX local filesystems that provide
advisory file locks, atomic replacement within one directory, file fsync and
directory fsync. The filesystem and underlying volume must honor those durability
guarantees. NFS, SMB and independent per-replica volumes are unsupported. Native
Windows is not supported; enabling it requires a separate storage/product decision.
Startup rejects non-Unix platforms instead of assuming POSIX directory semantics.

Directory creation, locking, reads, writes, fsync and lock-file close run on
Tokio's blocking pool. At most 16 admissions or detached journal operations are
active per process; capacity exhaustion returns HTTP 503 before acquiring a
recipient lock. The permit stays with the lock through reconciliation and
submission. A canceled request cannot release the lock while its persistence
operation is still running. A later retry resends only the saved deploy after
file and directory durability have been confirmed.

`FAUCET_NETWORK_ID` defaults to `default` and namespaces reservations. Set a
stable unique ID for each chain, and keep it unchanged when rotating observer
or validator endpoints, keys or monetary settings. Changing it bypasses the
old namespace and must only be done when switching chains.

Admission locks each network/recipient before reading balance. The exact signed
deploy, its ID and distribution amount are atomically journaled and fsynced
before submission. Concurrent requests return 409 while that lock is held.
Pending retries may resubmit the **same signed bytes**. Success or submission
failure includes the existing deploy ID for status polling. The journal
retains the reservation across submission failures, restart and cancellation.
Each newly journaled reservation also records `reserved_at`, the time its signed
deploy was first prepared. Retries and restarts keep that original value, so
the reported age cannot shrink. Journals written before the field existed omit
it: their age is measured from the journal file's last modification time, or
treated as the oldest possible origin if that time is unavailable. `reserved_at`
is advisory for alerting and metrics. It never changes admission, releases a
reservation or permits a fresh deploy.
The saved gRPC endpoint is tried first when the current `NODE_HOSTS`,
`NODE_GRPC_PORTS` and `NODE_HTTP_PORTS` inventory maps it to one HTTP port.
If the service cannot verify the saved endpoint or submit the deploy there,
it tries the remaining validators in inventory order.
Update that inventory and restart the faucet when retiring a validator;
pending claims can then use a replacement without deleting their reservations.

New claims use the shard reported by the selected validator in the same
`/api/status` response that supplies the signing fee. Set the optional
`FAUCET_SHARD_ID` to require an exact shard match before signing.

Before each submission, `/api/status` on the configured HTTP port must respond
directly and report a ready, writable validator with the same
`networkId`, `shardId`, `version.api` and
`nativeTokenDecimals` recorded during preparation. The node software version
may differ. For legacy journals without a saved identity snapshot, the faucet
uses the configured observer's `/api/status` only to verify validators for
resubmission. These deploys were signed for the default `root` shard. If the
observer status cannot be verified, the faucet stops the resubmission. A
terminal verdict on a legacy reservation requires
[operator recovery](#inspecting-and-recovering-a-stuck-reservation).
Keep the observer on the original chain when rotating validators.
`FAUCET_NETWORK_ID` is the faucet's local journal namespace. The compatibility
check uses the node's `networkId`.

Failover within a submission sends identical signed bytes to each validator.
Each validator applies its admission rules, including its minimum Phlo price
and maximum Phlo limit. A submission
error, including a gRPC error or node rejection, is not treated as a canonical
terminal verdict. If no replacement accepts the deploy, the existing
reservation remains intact. The API preserves typed admission and queue refusal
codes, and passes a queue's `retry-after` hint on as the `Retry-After` header.
An unknown outcome at any attempted validator takes precedence over a permanent
refusal, which takes precedence over a temporary one. Within the same priority
the first refusal determines the reported code and retry hint. Both queue-wide
and per-deployer capacity refusals return HTTP 503 and suppress the submission
failure alert. If every validator fails verification, the API returns
`deploy_not_submitted` on a first attempt or when the journal proves all
previous attempts were refused or stopped before sending. If a previous
attempt may have been accepted, the same failure returns `deploy_submission_unknown`.

A known queue-wide capacity cause can require a fresh validity window. After
all attempts were explicitly refused or skipped before transmission, the
faucet can persist a refusal record with the signed reservation under
`refused` and the earliest fresh-signing time under `refresh.after`. A retry
after that time checks the balance again and journals a newly prepared deploy
before sending. The per-deployer limit and an unknown cause keep the same bytes.
Before a resend, the faucet durably replaces the refusal record with the
ordinary reservation. A crash during sending, a lost response or an existing
legacy reservation therefore keeps the original ID across subsequent refusals.
Older faucet versions fail closed when reading the new refusal record.

Reservations that could have been submitted require a node-reported `Failed`,
`Expired` or `Finalized` to permit a new eligibility check. Elapsed time,
`Pending`, missing status, observer failures, incomplete expiry evidence and
malformed journals preserve such claims.
For `Finalized`, reconciliation uses the observer HTTP balance API to verify
the inclusion block and then read the current finalized balance at a height
at least as high as inclusion. This permits later claims after spending while
preventing stale pre-distribution balances from reopening eligibility.
Reconciliation also checks available deploy detail and raises the existing
`DeployFailed` alert for an execution or vault-transfer error. A rejected
transfer remains canonically `Finalized`, so the inclusion-block balance guard
still applies. This check runs on a claim retry and needs no background worker.
When such a retry observes the saved deploy as still `Pending` and the
reservation is at or beyond `FAUCET_CLAIM_OVERDUE_SEC`, the faucet raises the
`Pending claim overdue` alert. The message carries the deploy ID, current age,
threshold and the recovery guide link, and is throttled per event kind by
`ALERT_THROTTLE_SEC`. The reservation remains untouched: elapsed time is never
evidence that a deploy cannot execute, so age alone never releases a claim.

Claim reconciliation POSTs the persisted original signed deploy to
`/api/deploy-finalization-status`. A deploy the observer has never seen then
gets a fail-closed verdict judged against the observer's finalized floor,
instead of an unconditional `Pending`. Before accepting `Finalized`, `Failed`
or `Expired`, the faucet verifies the observer's `networkId` and `shardId`
against the saved compatibility snapshot and checks the signed deploy's shard
and `FAUCET_SHARD_ID` when configured. This applies to terminal verdicts from
both the reconciliation endpoint and the signature-only register lookup.
Missing or mismatched identity returns HTTP 503 and retains the reservation.
Legacy entries without the original network snapshot require
[operator recovery](#inspecting-and-recovering-a-stuck-reservation) to resolve a
terminal verdict.

`Expired` allows a fresh eligibility check only when the verified observer
establishes that the saved deploy can no longer execute:

- A recorded terminal register verdict answers without a basis. The register
  record is write-once canonical evidence; its display fields
  (`rejection_count` and inclusion block) may be empty when the recorded
  inclusion block is no longer DAG-visible, so they are not required to
  release the reservation.
- A reconciled verdict must include `basis_block_hash` (a full 64-character hex
  block hash) and `basis_block_height`. The observer's `/api/status` must report
  numeric `deployLifespan` and `maxParentDepth`, and a
  nonnegative `lastFinalizedBlockNumber` at or above the basis.
- The basis height must be strictly greater than
  `validAfterBlockNumber + deployLifespan + maxParentDepth + 256`. The
  `maxParentDepth` term is the node's citability horizon; `256` is its merge
  floor-distance allowance. Keep the constant aligned with the node's
  `MAX_FLOOR_DISTANCE_BLOCKS`: a larger value only delays release.
- `maxParentDepth` equal to `2147483647` (`i32::MAX`) means unlimited
  contestability and never proves expiry.

The basis hash is retained for operator diagnosis; the release gate checks its
shape, the finalized tip and the validity window against the node's shard
parameters.

Observer lag, delayed inclusion, and missing history can leave the reservation
pending. A partial or malformed expiry basis, a basis at or below the bound,
or unavailable expiry parameters also keep the reservation pending. The faucet
reuses the same journal and signed bytes while pending.

The observer must support these HTTP endpoints:

- `/api/balance/{address}` for finalized balance reconciliation.
- `GET /api/deploy-finalization-status/{id}` for signature-only deploy status.
- `POST /api/deploy-finalization-status` with the saved signed deploy for
  never-observed reconciliation.
- `/api/status` for network and shard verification on terminal verdicts and
  the chain parameters used to verify an expiry basis.

Configure the observer and any reverse proxy to serve both deploy finalization
status endpoints and `/api/status` directly. Claim reconciliation rejects HTTP
redirects from these endpoints, returns HTTP 503 and retains the reservation.

The POST endpoint and the `/api/status` chain parameters are served by
f1r3node-rust builds that include the saved-deploy reconciliation
([#1180](https://github.com/F1R3FLY-io/f1r3node-rust/pull/1180)); an older
observer keeps the signature-only fallback.

An unknown deploy returns HTTP 200 `Pending` from the signature-only endpoint;
HTTP 404 means that endpoint is unavailable or unsupported. A 404 is reported as
an error when querying deploy status and fails existing-claim reconciliation with
HTTP 503, keeping the reservation rather than masquerading as `Pending`. If the
POST reconciliation endpoint itself returns 404 or 405, the faucet falls back to
the signature-only lookup, so a never-observed deploy on an older observer stays
reserved until the observer is upgraded or an operator follows the recovery
procedure. Other reconciliation errors also keep the reservation.
Inability to verify finalized balances keeps the reservation.
Initial claim eligibility uses the exploratory API with its configured capacity
retry budget. A transport failure, unavailable service, deadline or
unimplemented RPC triggers one HTTP read at the latest finalized block. Other
gRPC errors and invalid amounts remain errors. If the HTTP response fails
validation or both endpoints are unavailable, the balance check fails and
admission stops.
New admission returns 400 if ineligible,
or 503 if reconciliation/storage is unavailable. Status is queried when a
client polls a deploy or retries a claim. There is no background polling,
and elapsed time never clears a reservation. A queue-local rejection remains
reserved because another validator may have accepted the same deploy. Observing
one while polling or reconciling raises the `DeployFailed` alert. When the
observer reports `Pending` without an inclusion block, the faucet probes
configured validator HTTP endpoints for `Rejected`, up to four concurrently
within a shared two-second budget. Failed probes leave the observer result
intact. Only the observer supplies canonical finality and balances.


When upgrading an existing installation, explicitly set `FAUCET_AMOUNT=10000`
and `FAUCET_MAX_BALANCE=20000` in its `.env` or deployment environment.
`FAUCET_AMOUNT` changed from atomic units to ASI tokens: the old documented
`1000000000000` now requests one trillion ASI. The old ceiling example
`2000000000000` also means two trillion whole ASI; `FAUCET_MAX_BALANCE`
continues to use whole tokens. Do not copy either old numeric value unchanged.

The `FAUCET_TOKEN_DECIMALS` default changed from 8 to 18. Explicitly set it to
the actual node runtime precision, including deployments that previously set
only `FAUCET_AMOUNT`; do not override precision only in the frontend. Review
all three monetary settings together and check their effective ASI and atomic
values in the startup info logs. Numeric validation cannot infer whether a
valid token amount was intended as atomic units. Existing journals retain their original atomic
amount and signed bytes after a configuration correction; inspect them using
the procedure below instead of assuming a restart changes the pending deploy.

### Claim metrics

The server records process-local metrics and writes a changed snapshot to the
`info` log no more often than once every 60 seconds:

| Log field | Type | Meaning |
|-----------|------|---------|
| `pending_claim_age_seconds` | gauge | Age of the most recently observed pending reservation |
| `pending_claim_max_age_seconds` | gauge | Highest pending-reservation age observed since process start |
| `pending_claim_observations_total` | counter | Pending reservations observed during reconciliation |
| `overdue_pending_claim_observations_total` | counter | Pending observations at or beyond `FAUCET_CLAIM_OVERDUE_SEC` |
| `deploy_failures_total` | counter | Execution failures, expiries and rejected vault transfers observed |
| `deploy_submission_failures_total` | counter | Submissions that no validator confirmed after failover, including temporary admission refusals |

Collect these fields from the existing structured log pipeline. There is no
HTTP metrics endpoint: the service has no authenticated administrative
listener, and claim state is not exposed anonymously. Metrics reset on process
restart and are not persisted; the journal is the durable source of truth.
The deploy-failure counter records observations, so repeated polls of the same
failed deploy can increment it. Queue-local rejections raise an alert while
the reservation remains pending.
Pending-age metrics and overdue alerts are evaluated only when a pending
reservation is reconciled during a retry, so a claim with no further traffic is
not reported until its next retry. Configure `FAUCET_CLAIM_OVERDUE_SEC` for the
operational age that should raise the `Pending claim overdue` alert.

### Inspecting and recovering a stuck reservation

A pending reservation keeps the recipient reserved. HTTP 200 from `/transfer`
confirms submission, and a submission error also includes the saved deploy ID.
Use the observer to establish whether the transfer finalized. Time alone,
`Pending`, or an unresolved expiry basis is never proof that a deploy cannot
execute.

A deploy queue's `Rejected` verdict is terminal for that queue only: the same
signed deploy may still be finalized elsewhere, so the reservation is not
released. Reconciliation raises the `DeployFailed` alert when it observes one.
Prepared deploys set no explicit expiration timestamp. The node checks the
deploy lifespan against `validAfterBlockNumber`. When the Faucet records a
typed `deploy_expired` refusal and can rule out acceptance of all submission
attempts, the next claim rechecks eligibility and signs a fresh deploy, even
if the observer still reports `Pending`. A previous uncertain submission
keeps the existing reservation until its outcome can be reconciled.

1. Identify the recipient and deploy ID from the claim response or error log.
   Files live at `FAUCET_CLAIMS_DIR/<hex-encoded FAUCET_NETWORK_ID>/<address>.json`.
   For refusal records, inspect the reservation under `refused`.
   Inspect `deploy_id` and `amount` (atomic units). `reserved_at` records when
   the deploy was first prepared. For legacy journals, age comes from the file
   modification time, with the Unix epoch as the fallback for an unavailable
   or earlier timestamp. `signed` holds
   the serialized prepared transfer, including the original validator endpoint
   and exact signed deploy bytes, plus a chain/protocol identity snapshot in
   newly prepared transfers. Keep journal backups access-restricted and
   avoid pasting `signed` into logs or tickets.
2. Query the configured observer's
   `GET /api/deploy-finalization-status/<deploy_id>`,
   `POST /api/deploy-finalization-status` with the saved signed deploy from the
   journal, and `/api/deploy/<deploy_id>`. Check observer synchronization,
   validator availability, deploy expiry and any execution or vault-transfer
   errors. For a reconciled `Expired`, inspect `basis_block_hash` and
   `basis_block_height` and compare them with `/api/status`. A 404 on signature-only
   finalization status means the observer is unsupported; HTTP 200 `Pending`
   also covers unknown deploys and does not prove a transfer was never sent.
3. Restore the observer as needed. Restore the original validator, or configure
   compatible replacements in the validator arrays and restart the faucet.
   Retry `/transfer` for the same recipient to resubmit the same signed bytes.
   The faucet checks terminal verdicts against the network and shard recorded
   in the reservation. With a matching identity, `Failed` or `Expired` allows
   a fresh eligibility check. For `Finalized`, the next claim verifies the
   inclusion block and current finalized balance at or beyond that height.
   If the journal has no original network snapshot, use the manual recovery
   procedure in the next step after establishing the original chain and outcome.
4. Only the designated faucet/chain operator may remove a recipient `.json`
   as exceptional manual recovery, after verifying the chain outcome and that
   the old deploy cannot execute again. Stop **all** faucet instances sharing
   the volume first and back up the network directory, preserving timestamps.
   Confirm terminal failure/expiry, or confirmed finalization and an observer
   caught up with the resulting balance. If status remains pending or unknown,
   retain the reservation unless the chain operator has independent proof
   that the signed deploy can no longer execute. Record that evidence and the
   recovery decision, then remove only the affected `.json`; preserve `.lock`
   files, other recipients, the volume and the network ID.
5. Removing a `.json` discards the service's memory of that claim. After restart,
   the next eligible request can sign a new deploy. Deletion cannot cancel a
   deploy already submitted: if it later executes, the recipient may receive
   both transfers. If the original outcome or observer freshness is uncertain,
   leave the journal in place and continue investigating.


### Current ASItestnet deployment (18 decimals)

```dotenv
FAUCET_TOKEN_DECIMALS=18
FAUCET_AMOUNT=10000
FAUCET_MAX_BALANCE=20000
FAUCET_NETWORK_ID=ASItestnet-native18-2026-11-11
FAUCET_CLAIM_OVERDUE_SEC=1800
```

This sends 10,000 ASI per claim. The 20,000 ASI eligibility threshold becomes
`20000000000000000000000` atomic units in `/config` and server comparisons.
`FAUCET_MAX_BALANCE` remains whole tokens; do not put its atomic value in `.env`.
This namespace identifies the recreated 18-decimal chain. Old-chain journals
are retained under their original namespace and are not replayed into this one.
Use a new namespace only when recreating/switching chains, never for an ordinary
precision setting correction on the same chain.
The frontend reads precision from `/config`, displays whole ASI or up to four
fractional digits, and marks truncated values with `≈` (dust with `<0.0001`).
Display shortening never changes exact integer eligibility comparisons.
