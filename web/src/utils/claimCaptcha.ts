type WidgetOptions = {
    sitekey: string;
    action: string;
    cData: string;
    size: "flexible";
    retry: "never";
    "refresh-expired": "manual";
    callback(token: string): void;
    "expired-callback"(): void;
    "timeout-callback"(): void;
    "error-callback"(): boolean;
};

interface Turnstile {
    render(element: HTMLElement, options: WidgetOptions): string;
    remove(id: string): void;
}

declare global {
    interface Window {
        turnstile?: Turnstile;
    }
}

let scriptReady: Promise<Turnstile> | undefined;

export function loadTurnstile(): Promise<Turnstile> {
    if (window.turnstile) return Promise.resolve(window.turnstile);
    if (scriptReady) return scriptReady;

    scriptReady = new Promise((resolve, reject) => {
        const script = document.createElement("script");
        const fail = () => {
            window.clearTimeout(timer);
            script.remove();
            scriptReady = undefined;
            reject(new Error("Unable to load the verification widget."));
        };
        const timer = window.setTimeout(fail, 15000);
        script.src = "https://challenges.cloudflare.com/turnstile/v0/api.js?render=explicit";
        script.async = true;
        script.onerror = fail;
        script.onload = () => {
            window.clearTimeout(timer);
            if (window.turnstile) resolve(window.turnstile);
            else fail();
        };
        document.head.appendChild(script);
    });
    return scriptReady;
}

// Bind the challenge to one recipient without putting its raw address into the widget.
export async function recipientBinding(address: string): Promise<string> {
    const bytes = new TextEncoder().encode(address);
    const digest = await crypto.subtle.digest("SHA-256", bytes);
    return Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, "0")).join("");
}

export type ClaimProof =
    | { kind: "waiting" }
    | { kind: "ready"; token: string }
    | { kind: "failed"; message: string };

export function mountClaimWidget(
    turnstile: Turnstile,
    element: HTMLElement,
    sitekey: string,
    binding: string,
    update: (proof: ClaimProof) => void,
): () => void {
    let active = true;
    const fail = (message: string) => {
        if (active) update({ kind: "failed", message });
        active = false;
    };
    const id = turnstile.render(element, {
        sitekey,
        action: "faucet_claim",
        cData: binding,
        size: "flexible",
        retry: "never",
        "refresh-expired": "manual",
        callback: token => {
            if (active && token) update({ kind: "ready", token });
        },
        "expired-callback": () => fail("Verification expired."),
        "timeout-callback": () => fail("Verification timed out."),
        "error-callback": () => {
            fail("Verification failed.");
            return true;
        },
    });
    return () => {
        active = false;
        turnstile.remove(id);
    };
}
