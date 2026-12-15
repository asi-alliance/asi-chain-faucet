import { createContext, useContext } from "react";

export type TransactionPollOutcome = "finalized" | "retryable";

export interface IFaucetTransactionsContextValue {
    lastTransactionHash: string;
    finalizedTransactionHash: string;
    retryableTransactionHash: string;
    pollGeneration: number;
    startTransactionPolling: (deployId: string) => void;
    finishTransactionPolling: (generation: number, outcome: TransactionPollOutcome) => void;
}

const FaucetTransactionsContext = createContext(
    {} as IFaucetTransactionsContextValue
);

export const useFaucetTransactions = () => useContext(FaucetTransactionsContext);
export default FaucetTransactionsContext;
