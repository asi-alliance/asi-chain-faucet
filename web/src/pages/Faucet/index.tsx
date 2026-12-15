import DefaultLayout from "@layouts/DefaultLayout";
import FaucetSection from "@sections/FaucetSection";
import FaucetTransactionsContext, {
    type TransactionPollOutcome,
} from "@context/FaucetTransactionsContext";
import TransactionStatusCheckSection from "@sections/TransactionStatusCheckSection";
import { useCallback, useState, type ReactElement } from "react";
import "./style.css";

const FaucetPage = (): ReactElement => {
    const [transaction, setTransaction] = useState({
        lastTransactionHash: "",
        finalizedTransactionHash: "",
        retryableTransactionHash: "",
        pollGeneration: 0,
    });

    const startTransactionPolling = useCallback((deployId: string) => {
        setTransaction((state) => ({
            ...state,
            lastTransactionHash: deployId,
            retryableTransactionHash: "",
            pollGeneration: state.pollGeneration + 1,
        }));
    }, []);

    const finishTransactionPolling = useCallback((generation: number, outcome: TransactionPollOutcome) => {
        setTransaction((state) => {
            if (state.pollGeneration !== generation) return state;

            return outcome === "finalized"
                ? { ...state, finalizedTransactionHash: state.lastTransactionHash }
                : { ...state, retryableTransactionHash: state.lastTransactionHash };
        });
    }, []);

    return (
        <DefaultLayout>
            <FaucetTransactionsContext.Provider
                value={{ ...transaction, startTransactionPolling, finishTransactionPolling }}
            >
                <div className="faucet-page">
                    <FaucetSection />
                    <TransactionStatusCheckSection />
                </div>
            </FaucetTransactionsContext.Provider>
        </DefaultLayout>
    );
};

export default FaucetPage;
