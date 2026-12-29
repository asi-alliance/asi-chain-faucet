import { isErrorStatus } from "../utils/methods.ts";

interface DeployStatus {
    status: string;
    msg?: string;
}

export type StatusCheck =
    | { kind: "waiting"; status: string; message?: string; retryAt: number }
    | { kind: "stopped" | "failed"; status: string; message: string }
    | { kind: "finalized"; status: "Finalized" };

function retryDelay(value: string | null): number {
    if (!value) return 0;
    if (/^\d+$/.test(value)) return Number(value) * 1000;
    return Date.parse(value) - Date.now() || 0;
}

// Each generation owns its request and timers. Retrying a status read must
// never submit a transfer, even if the previous response was lost.
export function pollDeployStatus(
    url: string,
    intervalMs: number,
    maxPollMs: number,
    update: (check: StatusCheck) => void,
): () => void {
    const deadline = Date.now() + maxPollMs;
    const controller = new AbortController();
    let retryTimer: ReturnType<typeof setTimeout>;
    let awaitingDetail = false;

    function stop() {
        controller.abort();
        clearTimeout(retryTimer);
        clearTimeout(deadlineTimer);
    }

    function finish(check: StatusCheck) {
        stop();
        update(check);
    }

    function timedOut() {
        finish({
            kind: "stopped",
            status: awaitingDetail ? "Finalized" : "Unconfirmed",
            message: awaitingDetail
                ? "The transfer result is still unavailable."
                : "Automatic checks ended before the result was available.",
        });
    }

    function schedule(status: string, message?: string, delayMs = 0) {
        const delay = Math.max(intervalMs, delayMs);
        const retryAt = Date.now() + delay;
        if (retryAt >= deadline) return timedOut();
        retryTimer = setTimeout(check, delay);
        update(awaitingDetail
            ? { kind: "waiting", status: "Finalized", message: "Transfer result pending.", retryAt }
            : { kind: "waiting", status, message, retryAt });
    }

    async function check() {
        if (controller.signal.aborted) return;
        if (Date.now() >= deadline) return timedOut();

        let data: DeployStatus;
        try {
            const response = await fetch(url, {
                method: "GET",
                credentials: "omit",
                cache: "no-store",
                headers: { Accept: "application/json" },
                signal: AbortSignal.any([controller.signal, AbortSignal.timeout(12_000)]),
            });
            if (controller.signal.aborted) return;
            if (!response.ok) {
                if (response.status === 408 || response.status === 429 || response.status >= 500) {
                    return schedule("Temporarily unavailable", undefined,
                        retryDelay(response.headers.get("Retry-After")));
                }
                return finish({
                    kind: "stopped",
                    status: "Unavailable",
                    message: `Cannot check this deploy ID (HTTP ${response.status}).`,
                });
            }
            data = await response.json();
        } catch {
            if (!controller.signal.aborted) schedule("Temporarily unavailable");
            return;
        }

        if (controller.signal.aborted) return;
        if (Date.now() >= deadline) return timedOut();
        if (typeof data?.status !== "string" || (data.msg != null && typeof data.msg !== "string")) {
            return schedule("Temporarily unavailable");
        }
        if (isErrorStatus(data.status)) {
            return finish({ kind: "failed", status: data.status, message: data.msg || "Deploy failed." });
        }
        if (data.status === "Finalized") return finish({ kind: "finalized", status: "Finalized" });
        if (data.status === "FinalizedPendingDetails") awaitingDetail = true;
        schedule(data.status, data.msg);
    }

    const deadlineTimer = setTimeout(timedOut, maxPollMs);
    // StrictMode can dispose of the first effect before it spends a request.
    queueMicrotask(check);
    return stop;
}
