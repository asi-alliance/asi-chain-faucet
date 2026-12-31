import { BASE_URL } from "@utils/config";
import { parseAtomic, validateDecimals } from "@utils/amounts";

async function fetchMonetaryConfig() {
    const response = await fetch(`${BASE_URL}/config`, { credentials: "same-origin" });
    if (!response.ok) throw new Error("Faucet amount configuration is unavailable");
    const config = await response.json();
    const postClaim = config.eligibility_policy === "post_claim_ceiling";
    const cooldown = postClaim ? config.claim_cooldown_sec : 0;
    if (!Number.isSafeInteger(cooldown) || cooldown < 0) throw new Error("Invalid claim cooldown");
    return {
        postClaim,
        cooldown: cooldown as number,
        decimals: validateDecimals(config.native_token_decimals),
        amount: parseAtomic(config.faucet_amount),
        ceiling: parseAtomic(config.eligibility_ceiling),
    };
}

const CONFIG_TTL_MS = 60_000;
let monetaryConfig: { expiresAt: number; request: ReturnType<typeof fetchMonetaryConfig> } | undefined;

export function getMonetaryConfig() {
    if (!monetaryConfig || monetaryConfig.expiresAt <= Date.now()) {
        const request = fetchMonetaryConfig();
        monetaryConfig = { expiresAt: Date.now() + CONFIG_TTL_MS, request };
        void request.catch(() => {
            if (monetaryConfig?.request === request) monetaryConfig = undefined;
        });
    }
    return monetaryConfig.request;
}

export interface IStatusResponse {
    status: string;
    msg?: string;
}

export class BalanceUnavailableError extends Error {
    readonly retryAfterSeconds: number | null;

    constructor(retryAfter: string | null) {
        super("The balance preview is temporarily unavailable.");
        const seconds = retryAfter !== null && /^\d+$/.test(retryAfter) ? Number(retryAfter) : NaN;
        this.retryAfterSeconds = Number.isSafeInteger(seconds) ? seconds : null;
    }
}

export const getBalance = async (walletAddress: string, signal?: AbortSignal): Promise<string> => {
    const response = await fetch(`${BASE_URL}/balance/${encodeURIComponent(walletAddress)}`, {
        method: "GET",
        mode: "cors",
        credentials: "same-origin",
        headers: { Accept: "application/json" },
        signal,
    });

    if (response.status === 429 || response.status === 503) {
        throw new BalanceUnavailableError(response.headers.get("Retry-After"));
    }
    if (!response.ok) {
        throw new Error(`Error fetching balance: ${response.statusText}`);
    }

    const data = await response.json();

    return data?.balance;
};

export class SubmissionUnknownError extends Error {
    readonly deployId: string;

    constructor(message: string, deployId: string) {
        super(message);
        this.deployId = deployId;
    }
}

export const faucetTokens = async (walletAddress: string): Promise<string> => {
    const response = await fetch(`${BASE_URL}/transfer`, {
        method: "POST",
        mode: "cors",
        credentials: "same-origin",
        headers: {
            "Content-Type": "application/json",
            Accept: "application/json",
        },
        body: JSON.stringify({ to_address: walletAddress }),
    });

    const data = await response.json();

    if (!response.ok) {
        const message = data?.details || response.statusText;
        if (data?.error === "deploy_submission_unknown" &&
            typeof data.deploy_id === "string" && data.deploy_id.trim()) {
            throw new SubmissionUnknownError(message, data.deploy_id);
        }
        throw new Error(`Error on faucet: ${message}`);
    }

    return data?.deploy_id;
};

export const getTransactionStatus = async (
    deployId: string
): Promise<IStatusResponse> => {
    const response = await fetch(`${BASE_URL}/deploy/${deployId}`, {
        method: "GET",
        mode: "cors",
        credentials: "same-origin",
        headers: { Accept: "application/json" },
    });

    if (!response.ok) {
        throw new Error(`Error on check deploy_id: ${response.statusText}`);
    }

    const data = await response.json();

    return data;
};
