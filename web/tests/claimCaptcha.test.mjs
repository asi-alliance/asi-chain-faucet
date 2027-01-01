import test from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mountClaimWidget, recipientBinding } from "../src/utils/claimCaptcha.ts";

test("the claim widget binds one wallet to one action", async () => {
    const wallet = "wallet-fixture";
    const digest = await recipientBinding(wallet);
    assert.equal(digest, createHash("sha256").update(wallet).digest("hex"));
    assert.notEqual(digest, await recipientBinding("another-wallet"));
    let options;
    let removed = false;
    const widget = {
        render(_, config) { options = config; return "widget"; },
        remove(id) { assert.equal(id, "widget"); removed = true; },
    };
    const seen = [];
    const dispose = mountClaimWidget(widget, {}, "site-key", digest, proof => seen.push(proof));
    assert.equal(options.action, "faucet_claim");
    assert.equal(options.cData, digest);
    assert.equal(options.sitekey, "site-key");
    options.callback("");
    assert.equal(seen.length, 0);
    options.callback("proof");
    dispose();
    assert.equal(removed, true);
    options.callback("stale");
    options["expired-callback"]();
    assert.deepEqual(seen, [{ kind: "ready", token: "proof" }]);
});

for (const event of ["expired-callback", "timeout-callback", "error-callback"]) {
    test(event + " invalidates a proof and ignores later callbacks", () => {
        let options;
        const widget = {
            render(_, config) { options = config; return "widget"; },
            remove() {},
        };
        const seen = [];
        const dispose = mountClaimWidget(widget, {}, "site-key", "digest", state => seen.push(state));
        options.callback("proof");
        options[event]();
        options.callback("stale");
        assert.deepEqual(seen.map(result => result.kind), ["ready", "failed"]);
        assert.equal(seen.at(-1).token, undefined);
        dispose();
    });
}
