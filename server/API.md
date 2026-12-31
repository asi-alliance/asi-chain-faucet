# API Reference

Complete API documentation for ASI Chain Faucet backend server.

---

## Base URL

```
http://localhost:40470
```

The examples use port 40470 from `server/.env.example`. The backend listens
on port 8000 when `SERVER_PORT` is unset.

---

## Native payment status

The optional [Protocol 7 profile](CONFIGURATION.md#protocol-7-native-wallets)
adds `claim_cooldown_sec` to `GET /config` and changes `eligibility_policy` to
`post_claim_ceiling`. Check the balance plus the full payout against the
inclusive ceiling using integer atomic units.

`POST /transfer` returns the saved deploy ID on an unresolved payment.
A confirmed claim within its cooldown returns HTTP 429 with `claim_cooldown`
and a `Retry-After` delay. A payout above the limit returns HTTP 400 with
`claim_ineligible`. The usual per-IP and recipient throttles also apply.

`GET /deploy/{id}` stays at `Deploying` while the order, execution receipt
or native reply is pending. A successful payout needs the same ID and order
hash in the receipt response, a finalized order and a positive reply on the
deploy ID channel in finalized state. The node can discard the execution
receipt after its retention window. For `notRetained`, the server still
requires the matching order and durable positive reply. A failed execution
or a negative wallet reply reports `DeployError`. Ambiguous claims stay
reserved for review.

## Common Response Format

### Success Response

Successful GET and POST requests return HTTP 200 with JSON. CORS preflight
responses return HTTP 200 with an empty body.

### Error Response

Application errors use the JSON format below. `details` is a string or `null`.
`timestamp` is formatted as an RFC 3339 UTC timestamp. Transfer submission
errors include `deploy_id` and may include a queue `cause`. The other
application errors omit both fields.

```json
{
  "error": "Brief error description",
  "details": "Additional error context (optional)",
  "timestamp": "2025-10-24T12:34:56.789Z"
}
```

Framework responses can use a different body. The API limits request bodies
to 1 MiB. For `POST /transfer`, malformed JSON returns 400, an unsupported
or missing JSON content type returns 415, and JSON with missing or
wrongly typed fields returns 422.

---

## Endpoints

### GET /config

Returns the active denomination and claim limits. This response uses the
defaults of 10,000 ASI per claim and a 20,000 ASI ceiling at 18 decimals.

```json
{
  "eligibility_policy": "strict_pre_claim_threshold",
  "native_token_decimals": 18,
  "faucet_amount": "10000000000000000000000",
  "eligibility_ceiling": "20000000000000000000000"
}
```

`faucet_amount` and `eligibility_ceiling` are decimal strings in atomic units.
The recipient's pre-claim balance must be strictly below the ceiling.

### POST /transfer

Submits a test ASI transfer for the recipient after checking claim eligibility
or retries the recipient's saved deploy. The route admits one attempt per
client IP every 15 seconds and one per recipient every 30 seconds. Each limit
applies across changes to the other key. See the [proxy configuration](CONFIGURATION.md#client-ip-behind-a-reverse-proxy)
for how the server determines the client IP.

**Request:**

```http
POST /transfer HTTP/1.1
Content-Type: application/json

{
  "to_address": "1111222222222222222222222222222222222222"
}
```

**Request Body:**

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| to_address | string | Yes | Base58 vault address, 40–54 characters, with a valid prefix and checksum |

**Success Response (200 OK):**

```json
{
  "deploy_id": "d1f2e3b4a5c6789012345678901234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12"
}
```

**Response Fields:**

| Field | Type | Description |
|-------|------|-------------|
| deploy_id | string | Signed deploy ID (100-160 characters); reused while a previous submission could still land |

**Error Responses:**

Claim and submission failures put a machine-readable code in `error` and a
human-readable explanation in `details`. An invalid address uses
`Validation Error` in `error`.

```json
{
  "error": "deploy_pool_busy",
  "details": "deploy_pool_busy: the deploy pool would exceed its configured limit. Retry later or submit to another validator.",
  "timestamp": "2025-10-29T12:34:56.789Z",
  "deploy_id": "d1f2e3b4a5c6789012345678901234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12"
}
```

Invalid address format (400 Bad Request):
```json
{
  "error": "Validation Error",
  "details": "invalid vault address: must start with '1111'",
  "timestamp": "2025-10-29T12:34:56.789Z"
}
```

Balance at or above the eligibility ceiling (400 Bad Request):
```json
{
  "error": "claim_ineligible",
  "details": "Address balance must be strictly below the pre-claim eligibility threshold.",
  "timestamp": "2025-10-29T12:34:56.789Z"
}
```

Another request holds the recipient's claim lock (409 Conflict):
```json
{
  "error": "claim_busy",
  "details": "A claim for this address is being processed. Retry shortly.",
  "timestamp": "2025-10-29T12:34:56.789Z"
}
```

Claim capacity exhausted or claim reconciliation, preparation or journal storage
unavailable (503 Service Unavailable):
```json
{
  "error": "claim_unavailable",
  "details": "Claim unavailable. Any existing reservation is retained; retry later.",
  "timestamp": "2025-10-29T12:34:56.789Z"
}
```

Each Faucet process has 16 claim-processing slots. `POST /transfer` reserves a
slot before attempting the recipient journal lock and holds it until that lock
closes. If all slots are occupied, the request returns HTTP 503 with
`claim_unavailable` even if a claim for the same recipient is already in progress.
With a slot available, a busy recipient lock returns HTTP 409 with
`claim_busy`.

Submission errors carry the affected `deploy_id` and keep its reservation.
When a retry hint is available, the API returns it in seconds in the
`Retry-After` header, including for cross-origin browser clients. The hint
respects the active transfer rate limit as well as the queue or claim backoff.

A rate-limited request returns HTTP 429 with `Retry-After` and omits
`deploy_id`. Clients can keep polling the status of an existing
`deploy_id` while waiting to submit another request.

| HTTP | Error code | Meaning |
|---|---|---|
| 400 | `claim_ineligible` | Balance is at or above the pre-claim eligibility ceiling |
| 400 | `invalid_forwarded_for` | A trusted proxy supplied an invalid forwarded IP header |
| 409 | `claim_busy` | Another request holds the recipient's claim lock |
| 429 | `ip_rate_limited` | Client IP request cadence or IP limit capacity |
| 429 | `recipient_rate_limited` | Recipient request cadence or recipient limit capacity |
| 503 | `claim_unavailable` | Claim capacity, balance, reconciliation, preparation or journal storage is unavailable |
| 503 | `deploy_pool_busy`, `deploy_admission_busy`, `invalid_deploy_window` | Temporary admission refusal |
| 503 | `deploy_queue_full` (queue full), `node_unavailable`, `deploy_queue_stopped` | Queue capacity or availability refusal |
| 503 | `deploy_queue_full` (deployer share full) | Queue holds too many of the faucet's deploys |
| 502 | `deploy_too_large`, `deploy_expired` | Admission refused for the signed deploy |
| 502 | `deploy_rejected` | Explicit untyped node rejection |
| 503 | `deploy_not_submitted` | No validator passed verification and earlier acceptance is ruled out |
| 502 | `deploy_submission_unknown` | No validator confirmed acceptance. Check the returned ID before retrying. |

Queue capacity and per-deployer capacity both return HTTP 503 with
`deploy_queue_full`. Both are temporary refusals and suppress the submission
failure alert. When the client recognizes the reason, the optional JSON field
`cause` is one of `validator`, `validator_idle`, `shard`, `storage`, or
`deployer_share`. For a capacity refusal, the client reads the gRPC `cause`
metadata first. A new, unrecognized value leaves the JSON cause absent.
Missing, empty or unreadable metadata falls back to the older queue messages.

When only the per-deployer limit is reached, the faucet retries the signed
bytes. If any queue reports one of the other four known causes, the faucet may
return a new ID after the longest wait from the refusing validators, provided
the journal proves that every attempt was refused or stopped before sending.
Early retries receive
503 with the remaining wait and original ID. The faucet checks eligibility
again before signing. Any uncertain submission retains the original bytes.

Within one request, an unknown submission takes precedence over a permanent
refusal, which takes precedence over a temporary one. Among refusals of equal
priority the faucet returns the first one encountered, including its retry hint.
A refusal describes the current attempt. If verification fails on every
validator while retrying a saved claim, the faucet returns
`deploy_submission_unknown` when an earlier submission may have succeeded.
On an unknown submission outcome, the web UI fills the TX status check with
the original `deploy_id` and shows the transfer error.
Elapsed time is not a deploy status. A reservation that remains `Pending`
continues to return its original `deploy_id` after `FAUCET_CLAIM_OVERDUE_SEC`;
the server only raises a throttled operator alert and records the overdue
observation. It never releases the reservation or admits a new claim based on
age. Follow the
[manual recovery guide](CONFIGURATION.md#inspecting-and-recovering-a-stuck-reservation)
when a pending claim is overdue.

**Validation Rules:**

1. **Address Format:**
   - Must start with "1111"
   - At least 40 characters
   - Must decode as base58

2. **Balance Check:**
   - Recipient balance must be strictly below `FAUCET_MAX_BALANCE`, configured as an ASI decimal string (default 20,000 ASI)
   - The check applies when preparing a new signed claim

3. **Amount:**
   - Transfer amount is configured via `FAUCET_AMOUNT` environment variable
   - Default: 10,000 ASI. `FAUCET_AMOUNT` and `FAUCET_MAX_BALANCE` both use ASI token strings; atomic conversion uses `FAUCET_TOKEN_DECIMALS`.

**Processing Flow:**

1. Check the client IP limit, parse the request, validate the address and check the recipient limit.
   Reserve a claim-processing slot and acquire the network/recipient journal lock.
2. Resolve a saved claim according to [claim reconciliation](#claim-reconciliation).
3. Before signing a new claim, require the recipient balance to be below the ceiling. If the saved claim finalized, use a finalized balance at or beyond its inclusion.
4. Shuffle the configured validators and select the first whose HTTP `/api/status` reports `isReady: true`. Each readiness check has a five-second timeout.
5. Verify the selected validator's native precision, use its minimum phlo price, and prepare and sign the transfer.
6. Persist the signed deploy, its ID and amount before submitting via gRPC. Prefer the original validator and try compatible validators if needed.
7. Return the deploy ID when a validator confirms submission. Use `GET /deploy/{deploy_id}` to check finalization.

The node client defaults to a ten-second connection timeout and a
30-second request timeout.
The observer's exploratory balance query uses `EXPLORATORY_RETRY_BUDGET_SEC`
for capacity retries. The seven-second route timeout applies to deploy-status
polling.

**Status Codes:**
- `200 OK` - A validator confirmed submission. The deploy can still fail before or during execution.
- `400 Bad Request` - Invalid address (`Validation Error`) or balance at or above the eligibility ceiling (`claim_ineligible`)
- `409 Conflict` - Another request holds this recipient's claim lock (`claim_busy`)
- `429 Too Many Requests` - The request hit the client IP or recipient limit. Retry after the indicated wait.
- `502 Bad Gateway` - Permanent submission refusal or unknown submission outcome
- `503 Service Unavailable` - Claim processing unavailable, temporary submission refusal, or verification failed before submission with no possible earlier acceptance

---

### GET /balance/{address}

Retrieves the balance of an ASI address from the read-only observer node.

**Request:**

```http
GET /balance/1111222222222222222222222222222222222222 HTTP/1.1
```

**Path Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| address | string | Yes | Base58 vault address starting with `1111` and at least 40 characters long |

**Success Response (200 OK):**

```json
{
  "balance": "1500000000000"
}
```

**Response Fields:**

| Field | Type | Description |
|-------|------|-------------|
| balance | string | Exact uint256 balance in atomic units. One ASI = 10^FAUCET_TOKEN_DECIMALS atomic units (default 18 decimals). |

**Error Responses:**

Invalid address format (400 Bad Request):
```json
{
  "error": "Validation Error",
  "details": "invalid vault address: must start with '1111'",
  "timestamp": "2025-10-29T12:34:56.789Z"
}
```

Public `GET` and `HEAD` balance requests share a per-client IP limit of one
request every 60 seconds. Successful balances can be reused for 60 seconds.
The faucet coalesces concurrent reads of the same vault address and bounds
independent reads to the observer. `OPTIONS` preflights do not consume the limit.

The public read uses the observer's gRPC exploratory API with a three-second
budget and no capacity retries. An explicit gRPC `Unimplemented` response can
fall back to the observer's HTTP `GET /api/balance/{address}` within the same
budget. The faucet verifies the address and finalized-block metadata returned
by that endpoint. `POST /transfer` performs its own fresh eligibility check
independently of the public balance cache and cooldown.

**Status Codes:**
- `200 OK` - Balance retrieved successfully
- `400 Bad Request` - Invalid vault address or forwarding header
- `429 Too Many Requests` - Client IP cooldown, with `Retry-After`
- `503 Service Unavailable` - Public read capacity or observer unavailable, with `Retry-After`

---

### GET /deploy/{deploy_id}

Retrieves the status and information about a deploy transaction.

**Request:**

```http
GET /deploy/<deploy_id-returned-by-transfer> HTTP/1.1
```

**Path Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| deploy_id | string | Yes | Deploy ID from /transfer endpoint (100-160 alphanumeric characters) |

**Success Response (200 OK):**

**Status: Finalized**
```json
{
  "status": "Finalized"
}
```

**Status: Deploying**
```json
{
  "status": "Deploying"
}
```

**Status: DeployError**
```json
{
  "status": "DeployError",
  "msg": "Deploy expired"
}
```


**Response Fields:**

| Field | Type | Required | Description |
|-------|------|----------|-----------|
| status | string | Yes | Deploy status (see below) |
| msg | string | No | Human-readable message for `DeployError` or `Unknown` |

**Deploy Status Values:**

| Status | Description |
|--------|-------------|
| Deploying | Observer reports `Pending` and the faucet found no queue rejection or execution error |
| Finalized | Observer reports canonical finalization and no execution or vault-transfer error was found in available detail |
| DeployError | Execution failure, expiry, vault transfer rejection or deploy queue rejection |
| Unknown | Observer returned an unrecognized finalization state |

When the observer reports `Pending` without an inclusion block, the faucet
also checks configured validators for queue-local rejections. A rejection can
appear as `DeployError` here. Reservations are handled on the next transfer
request as described in [claim reconciliation](#claim-reconciliation).

**Error Responses:**

Invalid deploy ID format (400 Bad Request):
```json
{
  "error": "Validation Error",
  "details": "FAUCET: Invalid deploy ID format (must be 100-160 alphanumeric chars)",
  "timestamp": "2025-10-29T12:34:56.789Z"
}
```

Query failed (500 Internal Server Error):
```json
{
  "error": "Internal Server Error",
  "details": "FAUCET: Failed to retrieve deploy info",
  "timestamp": "2025-10-29T12:34:56.789Z"
}
```

**Implementation Details:**
- Queries `/api/deploy-finalization-status/{id}` and enriches the result with `/api/deploy/{id}` detail when available
- Connects to the read-only observer via HTTP (default port 40453)
- Returns immediately on a terminal status. Otherwise, polls at `DEPLOY_CHECK_INTERVAL_SEC` intervals (default 2 seconds) for up to `max(1, DEPLOY_MAX_WAIT_SEC / DEPLOY_CHECK_INTERVAL_SEC)` attempts using integer division (`DEPLOY_MAX_WAIT_SEC` defaults to 6 seconds)
- Returns HTTP 500 if the observer's finalization endpoint returns HTTP 404
- Returns HTTP 408 if the seven-second route timeout expires

**Status Codes:**
- `200 OK` - Deploy status retrieved successfully (even if status is error)
- `400 Bad Request` - Invalid deploy ID format
- `408 Request Timeout` - Deploy status request exceeded its seven-second route timeout
- `500 Internal Server Error` - Error querying blockchain

---

## CORS Configuration

The API accepts requests from any origin with the following configuration:

**Allowed Origins:** `*` (any origin)

**Allowed Methods:**
- GET
- POST
- OPTIONS

**Allowed Headers:**
- Content-Type
- Authorization

**Max Age:** 3600 seconds

**Exposed Response Headers:** `Retry-After`

For production deployments, it's recommended to restrict allowed origins to your frontend domain.

---

## Rate Limiting

[Transfer rate limits](#post-transfer) apply independently per client IP and
per recipient. The backend also has 16 claim-processing slots per process.

An edge or reverse proxy can apply its own request budgets. See
[Transfer rate limits and proxy configuration](CONFIGURATION.md#transfer-rate-limits)
for the settings used by the backend.

---

## Request/Response Examples

### Complete Transfer Flow

Use your recipient's vault address in the balance and transfer requests.

**1. Check current balance:**
```bash
curl http://localhost:40470/balance/1111222222222222222222222222222222222222
```

**2. Request tokens:**
```bash
curl -X POST http://localhost:40470/transfer \
  -H "Content-Type: application/json" \
  -d '{"to_address":"1111222222222222222222222222222222222222"}'
```

**3. Check deploy status:**
```bash
curl "http://localhost:40470/deploy/<deploy_id-returned-by-transfer>"
```



## Error Codes Summary

| HTTP Status | Error Type | Description |
|-------------|------------|-------------|
| 400 | `Validation Error` / `claim_ineligible` | Invalid input or balance at or above the eligibility ceiling. Malformed JSON can also return 400. |
| 408 | Request Timeout | Deploy status query exceeded its 7 second route timeout |
| 409 | `claim_busy` | Another request holds the recipient's claim lock |
| 413 | Payload Too Large | Request body exceeds the 1 MiB limit |
| 415 | Unsupported Media Type | Missing or unsupported JSON content type on `POST /transfer` |
| 422 | Unprocessable Entity | Transfer JSON does not match the request schema |
| 429 | `ip_rate_limited`, `recipient_rate_limited`, or `balance_ip_rate_limited` | The request hit the transfer or public balance limit |
| 500 | `Internal Server Error` | Deploy status query failed |
| 502 | See [POST /transfer](#post-transfer) | Permanent submission refusal or unknown submission outcome |
| 503 | See [POST /transfer](#post-transfer) and [GET /balance](#get-balanceaddress) | Claim, submission, or public balance temporarily unavailable |

---

For configuration details, see [CONFIGURATION.md](CONFIGURATION.md).  
For development information, see [DEVELOPMENT.md](DEVELOPMENT.md).

## Claim reconciliation

The journal keeps one reservation per network and recipient across restarts.
On the next transfer request, the faucet reconstructs the signed deploy
request from the journal and makes an observer `POST /api/deploy-finalization-status`
call. If that endpoint returns 404 or 405, it falls back to the observer's
signature-only `GET /api/deploy-finalization-status/{id}`.

The observer's `/api/status` must match the saved claim network and shard
before a `Finalized`, `Failed` or `Expired` verdict can permit a new claim.
Missing original identity in a legacy journal, or an identity mismatch, returns
HTTP 503 and keeps the reservation.

- `Finalized` requires an updated finalized balance at or beyond the deploy's
  inclusion before a new claim can proceed.
- A canonical `Failed` or `Expired` allows a fresh eligibility check. An
  `Expired` without either basis field is the observer's terminal register
  verdict. For an `Expired` with basis evidence, `basis_block_hash` must be a
  valid block hash and `basis_block_height` must be past the expiry bound and
  at or below the observer's finalized tip. The faucet reads the finalized tip
  and expiry parameters from the observer's `/api/status`.
- `Pending` and incomplete expiry evidence keep the saved claim. A
  queue-local rejection is treated as pending for reconciliation and can
  alert the operator. Normally a retry resubmits the saved signed deploy
  after syncing the journal file and its parent directory. Recorded
  submission refusals can also permit a fresh deploy, subject to the
  eligibility check and any required queue wait described above.

Reconciliation or journal errors return HTTP 503 with `claim_unavailable`.
See [the claim storage and expiry rules](CONFIGURATION.md#durable-claim-reservations-issue-44)
for the observer checks and storage settings.

The backend does not poll reservations in the background or release them on a
timer. Closing the browser or ending a polling session does not cancel the
deploy. See the [manual recovery procedure](CONFIGURATION.md#inspecting-and-recovering-a-stuck-reservation)
for claims that remain pending.
