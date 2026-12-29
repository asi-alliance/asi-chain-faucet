import LoaderWithLabel from "@components/LoaderWithLabel";
import { type ReactElement, useEffect, useState } from "react";
import { useFaucetTransactions } from "@context/FaucetTransactionsContext";
import { pollDeployStatus, type StatusCheck } from "@api/deploy";
import { BASE_URL } from "@utils/config";
import { MAX_POLL_MS, POLL_INTERVAL_SEC } from "@utils/constants";
import "./style.css";

const TransactionStatusChecker = (): ReactElement | null => {
    const { lastTransactionHash, pollGeneration, startTransactionPolling, finishTransactionPolling } =
        useFaucetTransactions();
    const [check, setCheck] = useState<StatusCheck | null>(null);
    const [now, setNow] = useState(Date.now);

    useEffect(() => {
        if (!lastTransactionHash) return;
        return pollDeployStatus(
            `${BASE_URL}/deploy/${encodeURIComponent(lastTransactionHash)}`,
            POLL_INTERVAL_SEC * 1000,
            MAX_POLL_MS,
            (result) => {
                setCheck(result);
                setNow(Date.now());
                if (result.kind === "finalized" || result.kind === "failed") {
                    finishTransactionPolling(
                        pollGeneration,
                        result.kind === "finalized" ? "finalized" : "retryable",
                    );
                }
            },
        );
    }, [lastTransactionHash, pollGeneration, finishTransactionPolling]);

    const retryAt = check?.kind === "waiting" ? check.retryAt : null;
    useEffect(() => {
        if (!retryAt) return;
        const timer = window.setInterval(() => setNow(Date.now()), 1000);
        return () => window.clearInterval(timer);
    }, [retryAt]);

    if (!lastTransactionHash) return null;
    if (!check) return <LoaderWithLabel label="Checking status…" />;

    const seconds = retryAt === null ? null : Math.ceil((retryAt - now) / 1000);
    return (
        <div className="status-checker-container">
            <div role="status" data-state={check.kind}>
                <div>
                    <strong>Status:</strong> {check.status}
                </div>
                {check.kind !== "finalized" && check.message && (
                    <div>{check.message}</div>
                )}
            </div>
            {seconds !== null && (
                <div>{seconds > 0 ? `Next check in ${seconds} sec` : "Checking status…"}</div>
            )}
            {check.kind === "stopped" && (
                <button type="button" onClick={() => startTransactionPolling(lastTransactionHash)}>
                    CHECK AGAIN
                </button>
            )}
        </div>
    );
};

export default TransactionStatusChecker;
