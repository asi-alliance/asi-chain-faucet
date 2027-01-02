import AddressBalance from "@components/AddressBalance";
import LoaderWithLabel from "@components/LoaderWithLabel";
import { useFaucetTransactions } from "@context/FaucetTransactionsContext";
import {
    BalanceUnavailableError,
    faucetTokens,
    getBalance,
    getMonetaryConfig,
    SubmissionUnknownError,
} from "@api/index";
import { formatDisplayAtomic, isEligible } from "@utils/amounts";
import { CaptchaCancelledError, createPendingClaim } from "@utils/captchaFetch";
import ValidationMessagesList from "@components/ValidationMessagesList";
import { FaucetCoins } from "@utils/constants";
import { type ReactElement, useEffect, useLayoutEffect, useRef, useState } from "react";
import "./style.css";

export interface IFaucetProps {
    address: string;
}

type BalancePreview =
    | { kind: "ready"; balance: string; ceiling: string; amount: string; eligible: boolean }
    | { kind: "unavailable"; message: string; retryAt: number; retryAfterSeconds: number }
    | { kind: "error"; message: string };

interface BalanceResult {
    address: string;
    finalizedHash: string;
    attempt: number;
    preview: BalancePreview;
}

type ClaimResult = { address: string } & (
    | { kind: "submitting" }
    | { kind: "submitted"; deployId: string }
    | { kind: "error"; message: string; deployId?: string }
);

const Faucet = ({ address }: IFaucetProps): ReactElement => {
    const { finalizedTransactionHash, retryableTransactionHash, startTransactionPolling } =
        useFaucetTransactions();
    const [balanceResult, setBalanceResult] = useState<BalanceResult | null>(null);
    const [balanceAttempt, setBalanceAttempt] = useState(0);
    const [elapsedRetryAt, setElapsedRetryAt] = useState(0);
    const [claimResult, setClaimResult] = useState<ClaimResult | null>(null);
    const pendingClaim = useRef<ReturnType<typeof createPendingClaim> | null>(null);

    useLayoutEffect(() => () => pendingClaim.current?.cancel(), [address]);
    useLayoutEffect(() => {
        pendingClaim.current?.onFinalized(finalizedTransactionHash);
    }, [finalizedTransactionHash]);

    useEffect(() => {
        if (!address) return;

        const controller = new AbortController();
        const checkBalance = async () => {
            let preview: BalancePreview;
            try {
                const [balance, config] = await Promise.all([
                    getBalance(address, controller.signal),
                    getMonetaryConfig(),
                ]);
                preview = {
                    kind: "ready",
                    balance: formatDisplayAtomic(balance, config.decimals),
                    ceiling: formatDisplayAtomic(config.ceiling.toString(), config.decimals),
                    amount: formatDisplayAtomic(config.amount.toString(), config.decimals),
                    eligible: isEligible(balance, config.ceiling),
                };
            } catch (error) {
                if (controller.signal.aborted) return;

                if (error instanceof BalanceUnavailableError) {
                    const retryAfterSeconds = error.retryAfterSeconds ?? 0;
                    preview = {
                        kind: "unavailable",
                        message: `${error.message} The faucet still checks eligibility when you claim.`,
                        retryAt: Date.now() + retryAfterSeconds * 1000,
                        retryAfterSeconds,
                    };
                } else {
                    preview = {
                        kind: "error",
                        message: error instanceof Error ? error.message : "Unable to check your balance.",
                    };
                }
            }

            if (!controller.signal.aborted) {
                setBalanceResult({ address, finalizedHash: finalizedTransactionHash, attempt: balanceAttempt, preview });
            }
        };
        // An effect replay can clean up this request before it spends the cooldown.
        queueMicrotask(() => {
            if (!controller.signal.aborted) void checkBalance();
        });

        return () => controller.abort();
    }, [address, balanceAttempt, finalizedTransactionHash]);

    const preview = balanceResult?.address === address &&
        balanceResult.finalizedHash === finalizedTransactionHash && balanceResult.attempt === balanceAttempt
        ? balanceResult.preview
        : null;
    const retryAt = preview?.kind === "unavailable" ? preview.retryAt : 0;

    useEffect(() => {
        if (retryAt === 0) return;

        const timer = window.setTimeout(() => setElapsedRetryAt(retryAt), Math.max(0, retryAt - Date.now()));
        return () => window.clearTimeout(timer);
    }, [retryAt]);
    const claim = claimResult?.address === address ? claimResult : null;
    const claimDeployId = claim?.kind === "submitted" || claim?.kind === "error" ? claim.deployId : undefined;
    const canRetryClaim = !!claimDeployId && claimDeployId !== finalizedTransactionHash &&
        (claim?.kind === "error" || claimDeployId === retryableTransactionHash);
    const hasPendingClaim = claim?.kind === "submitted" &&
        claimDeployId !== finalizedTransactionHash && !canRetryClaim;
    const canClaim = !hasPendingClaim && (canRetryClaim || preview?.kind === "unavailable" ||
        (preview?.kind === "ready" && preview.eligible));

    const faucet = async (): Promise<void> => {
        if (!canClaim || pendingClaim.current) return;
        const attempt = createPendingClaim(canRetryClaim ? claimDeployId : undefined);
        pendingClaim.current = attempt;
        setClaimResult({ address, kind: "submitting" });

        try {
            const deployId = await faucetTokens(address, attempt.signal);
            if (!deployId) throw new Error("Unable to acquire a deploy ID. Please try again.");

            startTransactionPolling(deployId);
            setClaimResult({ address, kind: "submitted", deployId });
        } catch (error) {
            if (error instanceof CaptchaCancelledError) {
                setClaimResult(claimResult);
                return;
            }
            const unknownDeployId = error instanceof SubmissionUnknownError ? error.deployId : undefined;
            const deployId = unknownDeployId ?? (canRetryClaim ? claimDeployId : undefined);
            if (unknownDeployId) startTransactionPolling(unknownDeployId);

            setClaimResult({
                address,
                kind: "error",
                message: error instanceof Error ? error.message : "Request failed.",
                deployId,
            });
        } finally {
            pendingClaim.current = null;
        }
    };

    if (claimResult?.kind === "submitting") {
        return <LoaderWithLabel label="Initiating faucet..." aria-busy="true" />;
    }

    if (!preview) {
        return <LoaderWithLabel label="Fetching address balance..." aria-busy="true" />;
    }

    const messages = [];
    if (preview.kind === "ready" && !preview.eligible) {
        messages.push(`Your balance must be below ${preview.ceiling} ASI to claim tokens.`);
    } else if (preview.kind === "error") {
        messages.push(preview.message);
    }
    if (claim?.kind === "error" && claimDeployId !== finalizedTransactionHash) {
        messages.push(claim.message);
    }

    return (
        <div className="faucet">
            <div className="faucet-content">
                {(preview.kind !== "error" || canRetryClaim) && (
                    <div className="faucet-with-balance">
                        {preview.kind === "ready" && (
                            <div className="address-balance-block">
                                <AddressBalance value={preview.balance} coin={FaucetCoins.ASI} />
                            </div>
                        )}
                        <div className="faucet-initiator">
                            {preview.kind === "ready" ? (
                                <p>Receive {preview.amount} ASI when your balance is below {preview.ceiling} ASI.
                                    One claim at a time; retries resume a pending claim.</p>
                            ) : preview.kind === "unavailable" && (
                                <>
                                    <p role="status">
                                        {preview.message}
                                        {elapsedRetryAt !== preview.retryAt && preview.retryAfterSeconds > 0 &&
                                            ` The balance check is available after ${preview.retryAfterSeconds} seconds.`}
                                    </p>
                                    <button
                                        onClick={() => setBalanceAttempt((attempt) => attempt + 1)}
                                        disabled={elapsedRetryAt !== preview.retryAt}
                                    >
                                        CHECK BALANCE
                                    </button>
                                </>
                            )}
                            <button onClick={faucet} disabled={!canClaim} aria-disabled={!canClaim}>
                                {canRetryClaim ? "RETRY CLAIM" : "FAUCET"}
                            </button>
                        </div>
                    </div>
                )}

                {claim?.kind === "submitted" && hasPendingClaim && (
                    <div className="faucet-success" role="status">
                        Tokens requested successfully.
                    </div>
                )}

                <div className="faucet-errors">
                    <ValidationMessagesList validationMessages={messages} />
                </div>
            </div>
        </div>
    );
};

export default Faucet;
