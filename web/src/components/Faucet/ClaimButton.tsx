import { useEffect, useRef, useState } from "react";
import { getMonetaryConfig } from "@api/index";
import { type ClaimProof, loadTurnstile, mountClaimWidget, recipientBinding } from "@utils/claimCaptcha";

interface Props {
    address: string;
    label: string;
    submit: (token: string) => Promise<void>;
}

// The parent keys this component by address and unmounts it during submission.
// Each attempt, including a retry of an existing claim, requires a fresh proof.
export default function ClaimButton({ address, label, submit }: Props) {
    const container = useRef<HTMLDivElement>(null);
    const submitted = useRef(false);
    const [attempt, setAttempt] = useState(0);
    const [proof, setProof] = useState<ClaimProof>({ kind: "waiting" });

    useEffect(() => {
        let cancelled = false;
        let dispose: (() => void) | undefined;
        const show = async () => {
            const { siteKey } = await getMonetaryConfig();
            if (cancelled) return;
            if (!siteKey) {
                setProof({ kind: "failed", message: "Faucet verification is not configured." });
                return;
            }
            const [widget, binding] = await Promise.all([loadTurnstile(), recipientBinding(address)]);
            if (!cancelled && container.current) {
                dispose = mountClaimWidget(widget, container.current, siteKey, binding, setProof);
            }
        };
        void show().catch(() => {
            if (!cancelled) setProof({ kind: "failed", message: "Verification is unavailable." });
        });
        return () => {
            cancelled = true;
            dispose?.();
        };
    }, [address, attempt]);

    const claim = () => {
        if (proof.kind !== "ready" || submitted.current) return;
        submitted.current = true;
        void submit(proof.token);
    };

    return (
        <div className="claim-verification">
            <div ref={container} hidden={proof.kind === "failed"} />
            {proof.kind === "failed" && (
                <div role="alert">
                    <p>{proof.message}</p>
                    <button type="button" onClick={() => {
                        setProof({ kind: "waiting" });
                        setAttempt(current => current + 1);
                    }}>RETRY VERIFICATION</button>
                </div>
            )}
            <button type="button" onClick={claim} disabled={proof.kind !== "ready"}>{label}</button>
        </div>
    );
}
