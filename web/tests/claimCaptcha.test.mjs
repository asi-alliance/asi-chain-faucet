import test from "node:test";
import assert from "node:assert/strict";
import { CaptchaCancelledError, createPendingClaim, fetchClaim } from "../src/utils/captchaFetch.ts";

const keys = { API_KEY: "fixture", JSAPI_URL: "https://captcha.example/jsapi.js" };
const post = {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ to_address: "wallet" }),
};

function browser(t, { result = Response.json({ deploy_id: "saved" }), retryDeployId } = {}) {
    const attempt = createPendingClaim(retryDeployId);
    const requests = [];
    let dialog;
    let puzzle;
    class Element extends EventTarget {
        style = {};
        isConnected = true;
        setAttribute() {}
        append() {}
        showModal() { this.open = true; }
        close() { this.open = false; }
        remove() { this.isConnected = false; }
    }
    globalThis.document = {
        createElement(tag) {
            const element = new Element();
            if (tag === "dialog") dialog = element;
            return element;
        },
        body: new Element(),
    };
    globalThis.window = {
        AwsWafCaptcha: {
            renderCaptcha(_, options) {
                puzzle = options;
                options.onLoad();
            },
        },
        AwsWafIntegration: {
            async fetch(path, init) {
                requests.push({ path, init });
                return result;
            },
        },
    };
    const plainFetch = t.mock.method(globalThis, "fetch", () => assert.fail("Unverified request"));
    t.after(() => {
        delete globalThis.window;
        delete globalThis.document;
        assert.equal(plainFetch.mock.callCount(), 0);
        assert.ok(!dialog?.isConnected);
    });
    return {
        requests, attempt,
        claim: (settings = keys) => fetchClaim("/transfer", post, attempt.signal, settings),
        get puzzle() { return puzzle; },
        get dialog() { return dialog; },
    };
}

test("missing settings disable claims", async (t) => {
    const app = browser(t);
    for (const settings of [{}, { ...keys, API_KEY: " " }, { ...keys, JSAPI_URL: "" }]) {
        await assert.rejects(app.claim(settings), /unavailable/);
    }
    assert.equal(app.dialog, undefined);
    assert.deepEqual(app.requests, []);
});

test("each attempt waits for CAPTCHA and submits the wallet exactly once", async (t) => {
    const app = browser(t);
    for (let count = 0; count < 2; count++) {
        const previous = app.puzzle;
        const request = app.claim();
        await Promise.resolve();
        assert.notEqual(app.puzzle, previous);
        assert.equal(app.puzzle.apiKey, keys.API_KEY);
        assert.equal(app.requests.length, count);
        app.puzzle.onSuccess("token");
        app.puzzle.onSuccess("duplicate");
        assert.equal((await request).status, 200);
        assert.equal(app.requests.length, count + 1);
        const { path, init } = app.requests[count];
        assert.equal(path, "/transfer");
        assert.deepEqual(init, post);
    }
});

for (const [name, stop, expected] of [
    ["cancel", app => app.dialog.dispatchEvent(new Event("cancel")), CaptchaCancelledError],
    ["wallet change", app => app.attempt.cancel(), CaptchaCancelledError],
    ["empty token", app => app.puzzle.onSuccess(""), /verification failed/],
    ["SDK error", app => app.puzzle.onError(new Error("private")), /verification failed/],
    ["timeout", app => app.puzzle.onPuzzleTimeout(), /timeout/],
]) {
    test(name + " prevents submission even with a late success callback", async (t) => {
        const app = browser(t);
        const request = app.claim();
        await Promise.resolve();
        stop(app);
        app.puzzle.onSuccess("stale");
        await assert.rejects(request, expected);
        assert.deepEqual(app.requests, []);
    });
}

test("finalization cancels a retry awaiting CAPTCHA even with a late success", async (t) => {
    const app = browser(t, { retryDeployId: "original" });
    const request = app.claim();
    await Promise.resolve();
    app.attempt.onFinalized("original");
    app.puzzle.onSuccess("stale");
    await assert.rejects(request, CaptchaCancelledError);
    assert.deepEqual(app.requests, []);
});

test("finalization between puzzle success and dispatch prevents a fresh payout", async (t) => {
    const app = browser(t, { retryDeployId: "original" });
    const request = app.claim();
    await Promise.resolve();
    app.puzzle.onSuccess("token");
    app.attempt.onFinalized("original");
    await assert.rejects(request, CaptchaCancelledError);
    assert.deepEqual(app.requests, []);
});

for (const retryId of [undefined, "original"]) {
    test(`unrelated finalization leaves a ${retryId ? "retry" : "new claim"} active`, async (t) => {
        const app = browser(t, { retryDeployId: retryId });
        const request = app.claim();
        await Promise.resolve();
        app.attempt.onFinalized("other");
        app.puzzle.onSuccess("token");
        assert.equal((await request).status, 200);
        assert.equal(app.requests.length, 1);
    });
}

test("an expired verification never triggers an automatic transfer retry", async (t) => {
    const app = browser(t, { result: new Response(null, { status: 405 }) });
    const request = app.claim();
    await Promise.resolve();
    app.puzzle.onSuccess("token");
    await assert.rejects(request, /CAPTCHA expired/);
    assert.equal(app.requests.length, 1);
});
