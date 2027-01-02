#!/usr/bin/env bash
set -euo pipefail

# Smoke-test the container proxy without the Rust backend or chain access.
# A stub backend listens on a non-default port; the web image is built through
# Compose and must forward configuration reads and verified claim attempts.

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
web_dir="$(cd "$script_dir/.." && pwd)"

# Check that malformed origins are rejected before nginx renders the template.
entrypoint="$web_dir/docker-entrypoint.d/10-faucet-origin.envsh"
for invalid_origin in 'http://localhost:5055/base/' 'https://localhost?version=1' 'http://localhost:65536'; do
    if result=$(FAUCET_API_ORIGIN="$invalid_origin" sh -c '. "$1"' sh "$entrypoint" 2>&1) ||
        [[ "$result" != "FAUCET_API_ORIGIN must be "* ]]; then
        echo "Expected the nginx entrypoint to reject $invalid_origin: $result" >&2
        exit 1
    fi
done

backend_port="${SMOKE_BACKEND_PORT:-18080}"
frontend_port="${SMOKE_FRONTEND_PORT:-18081}"
project_name="faucet-web-smoke-$$"
container_name="faucet-web-smoke-$$"
stub_dir="$(mktemp -d)"
python_bin="${PYTHON:-}"
stub_pid=""

# Isolate Compose and export its inputs before anything can fail, so the
# cleanup trap can never target a developer's default Compose project.
export COMPOSE_PROJECT_NAME="$project_name"
export FAUCET_WEB_CONTAINER_NAME="$container_name"
export WEB_PORT="$frontend_port"
# Public SDK fixtures only. No real WAF token, rule or API credentials.
export VITE_JSAPI_URL="https://captcha.example.test/jsapi.js"
export VITE_CAPTCHA_TOKEN="smoke-public-api-key"
# Include a trailing slash to verify that the entrypoint normalizes it; nginx
# must still request /config from the stub, not //config.
export FAUCET_API_ORIGIN="http://host.docker.internal:${backend_port}/"

dump_logs() {
    echo "--- web Compose logs ---" >&2
    (cd "$web_dir" && docker compose logs --no-color --tail=200) >&2 || true
    if [[ -f "$stub_dir/backend.log" ]]; then
        echo "--- stub backend log ---" >&2
        cat "$stub_dir/backend.log" >&2
    fi
}

cleanup() {
    status=$?
    trap - EXIT INT TERM
    if [[ "$status" -ne 0 ]]; then
        dump_logs
    fi
    if [[ -n "$stub_pid" ]]; then
        kill "$stub_pid" >/dev/null 2>&1 || true
        wait "$stub_pid" >/dev/null 2>&1 || true
    fi
    (cd "$web_dir" && docker compose down --volumes --remove-orphans >/dev/null 2>&1) || true
    rm -rf "$stub_dir"
    exit "$status"
}
trap cleanup EXIT INT TERM

if [[ -z "$python_bin" ]]; then
    if command -v python3 >/dev/null 2>&1; then
        python_bin=python3
    elif command -v python >/dev/null 2>&1; then
        python_bin=python
    else
        echo "python3 or python is required for the stub backend" >&2
        exit 1
    fi
fi

expected='{"eligibility_policy":"strict_pre_claim_threshold","native_token_decimals":18,"faucet_amount":"10000000000000000000000","eligibility_ceiling":"20000000000000000000000"}'
printf '%s' "$expected" > "$stub_dir/config"
# Use a separate readiness path so the final /config assertion can only match
# the request forwarded by nginx, not this script's own probe.
printf 'ready' > "$stub_dir/ready"

# Bind to all host interfaces so the Docker Linux host gateway can reach it.
# Require the upstream Host on /config to exercise name-based backend routing.
"$python_bin" - "$backend_port" "$stub_dir" >"$stub_dir/backend.log" 2>&1 <<'PY' &
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import sys

port, directory = sys.argv[1:]
expected_host = f"host.docker.internal:{port}"


class BackendHandler(SimpleHTTPRequestHandler):
    def do_POST(self):
        if self.path != "/transfer":
            self.send_error(404)
            return
        forwarded = self.headers.get_all("X-Forwarded-For", [])
        if len(forwarded) != 1 or not forwarded[0].startswith("192.0.2.10, "):
            self.send_error(400)
            return
        if self.headers.get_all("X-Amzn-Waf-Faucet-Captcha") != ["ab" * 32]:
            self.send_error(403)
            return
        self.send_response(204)
        self.end_headers()

    def do_GET(self):
        if self.path == "/config" and self.headers.get("Host") != expected_host:
            self.send_error(421, f"Expected upstream Host: {expected_host}")
            return
        super().do_GET()


handler = partial(BackendHandler, directory=directory)
with ThreadingHTTPServer(("0.0.0.0", int(port)), handler) as server:
    server.serve_forever()
PY
stub_pid=$!

stub_url="http://127.0.0.1:${backend_port}/ready"
for _ in $(seq 1 50); do
    if curl -fsS --max-time 2 "$stub_url" >/dev/null 2>&1; then
        break
    fi
    if ! kill -0 "$stub_pid" >/dev/null 2>&1; then
        echo "Stub backend exited; port ${backend_port} is likely in use" >&2
        exit 1
    fi
    sleep 0.2
done

if ! kill -0 "$stub_pid" >/dev/null 2>&1; then
    echo "Stub backend exited; port ${backend_port} is likely in use" >&2
    exit 1
fi

stub_response=""
if ! stub_response="$(curl -fsS --max-time 2 "$stub_url")"; then
    echo "Stub backend did not become reachable on port ${backend_port}" >&2
    exit 1
fi
if [[ "$stub_response" != "ready" ]]; then
    echo "Stub backend on port ${backend_port} did not return the expected readiness payload" >&2
    exit 1
fi

echo "Starting web Compose stack with FAUCET_API_ORIGIN=${FAUCET_API_ORIGIN}"
(cd "$web_dir" && docker compose up --build -d)

proxy_url="http://127.0.0.1:${frontend_port}"

for _ in $(seq 1 60); do
    if curl -fsS --max-time 2 "${proxy_url}/health" >/dev/null 2>&1; then
        break
    fi
    sleep 1
done

if ! curl -fsS --max-time 2 "${proxy_url}/health" >/dev/null 2>&1; then
    echo "Web container did not become reachable on port ${frontend_port}" >&2
    exit 1
fi

actual=""
if ! actual="$(curl -fsS --max-time 10 "${proxy_url}/api/config")"; then
    echo "GET /api/config through nginx failed" >&2
    exit 1
fi
if [[ "$actual" != "$expected" ]]; then
    echo "Unexpected /api/config response through nginx:" >&2
    printf '%s\n' "$actual" >&2
    exit 1
fi

if ! grep -Fq '"GET /config HTTP/1.1" 200' "$stub_dir/backend.log"; then
    echo "Nginx did not forward /api/config to the backend /config path" >&2
    exit 1
fi

# Check the actual bundle produced by Compose, including both public build args.
for setting in "$VITE_JSAPI_URL" "$VITE_CAPTCHA_TOKEN"; do
    (cd "$web_dir" && docker compose exec -T asi-chain-faucet sh -c \
        'grep -Fq "$1" assets/*.js' sh "$setting")
done

# Simulate ingress immediately upstream of Nginx. The proxy must preserve the
# verified marker and append its peer to XFF, and never supply a missing marker.
transfer_status() {
    curl -sS --max-time 10 -o /dev/null -w '%{http_code}' \
        -H 'X-Forwarded-For: 192.0.2.10' -H 'Content-Type: application/json' \
        --data '{"to_address":"fixture"}' "$@" "${proxy_url}/api/transfer"
}
marker="$(printf 'ab%.0s' {1..32})"
if [[ "$(transfer_status -H 'X-Aws-Waf-Token: browser-token')" != 403 ]] ||
   [[ "$(transfer_status -H "X-Amzn-Waf-Faucet-Captcha: $marker")" != 204 ]]; then
    echo "Unexpected CAPTCHA marker or forwarding chain at the stub backend" >&2
    exit 1
fi

echo "Nginx proxy smoke test passed for /api/config and /api/transfer"
