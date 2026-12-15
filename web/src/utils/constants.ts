import { MAX_POLLS_MINUTES_COUNT } from "./config";

const MINUTES_TO_MS_MULTIPLIER: number = 60 * 1000;

const MAX_POLL_MS: number = MAX_POLLS_MINUTES_COUNT * MINUTES_TO_MS_MULTIPLIER;

const POLL_INTERVAL_SEC: number = 30;

const enum FaucetCoins {
    REV = "REV",
    ASI = "ASI",
}

enum DeployStatuses {
    DEPLOYING = "Deploying",
    FINALIZED = "Finalized",
    DEPLOY_ERROR = "DeployError",
    UNKNOWN = "Unknown",
}

export {
    MAX_POLL_MS,
    POLL_INTERVAL_SEC,
    MINUTES_TO_MS_MULTIPLIER,
    FaucetCoins,
    DeployStatuses,
};
