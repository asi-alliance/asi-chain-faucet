import assert from 'node:assert/strict';
import test from 'node:test';
import { setImmediate } from 'node:timers/promises';
import { pollDeployStatus } from '../src/api/deploy.ts';

const url = '/api/deploy/' + 'ab'.repeat(70);
const interval = 30_000;

function start(t, responses, budget = 900_000) {
    t.mock.timers.enable({ apis: ['Date', 'setTimeout'] });
    const updates = [];
    const fetch = t.mock.method(globalThis, 'fetch', async () => {
        const response = responses.shift();
        if (response instanceof Error) throw response;
        return response;
    });
    const stop = pollDeployStatus(url, interval, budget, state => updates.push(state));
    t.after(stop);
    const tick = async (ms = 0) => {
        t.mock.timers.tick(ms);
        await setImmediate();
    };
    return { updates, fetch, stop, tick };
}

test('polling survives HTTP 408, network errors and HTTP 503 without resubmitting', async t => {
    const { updates, fetch, tick } = start(t, [
        Response.json({ status: 'Deploying' }),
        new Response(null, { status: 408 }),
        new TypeError('offline'),
        new Response(null, { status: 503 }),
        Response.json({ status: 'Finalized' }),
    ]);
    await tick();
    assert.equal(updates[0].status, 'Deploying');
    for (let i = 0; i < 3; i++) {
        await tick(interval);
        assert.equal(updates.at(-1).kind, 'waiting');
        assert.equal(updates.at(-1).status, 'Temporarily unavailable');
    }
    await tick(interval);
    assert.equal(updates.at(-1).kind, 'finalized');
    await tick(900_000);
    assert.equal(fetch.mock.callCount(), 5);
    assert.equal(updates.length, 5);
    for (const { arguments: [endpoint, options] } of fetch.mock.calls) {
        assert.equal(endpoint, url);
        assert.equal(options.method, 'GET');
    }
});

test('retry respects the observer cooldown', async t => {
    const { fetch, updates, tick } = start(t, [
        new Response(null, { status: 429, headers: { 'Retry-After': '65' } }),
        Response.json({ status: 'Finalized' }),
    ]);
    await tick();
    await tick(64_999);
    assert.equal(fetch.mock.callCount(), 1);
    await tick(1);
    assert.equal(updates.at(-1).kind, 'finalized');
});

test('finality survives a temporary failure while the transfer result is pending', async t => {
    const { updates, fetch, tick } = start(t, [
        Response.json({ status: 'FinalizedPendingDetails' }),
        new Response(null, { status: 408 }),
        Response.json({ status: 'DeployError', msg: 'Vault rejected' }),
    ]);
    await tick();
    await tick(interval);
    for (const check of updates) {
        assert.equal(check.kind, 'waiting');
        assert.equal(check.status, 'Finalized');
    }
    await tick(interval);
    assert.equal(updates.at(-1).kind, 'failed');
    assert.equal(updates.at(-1).message, 'Vault rejected');
    await tick(interval);
    assert.equal(fetch.mock.callCount(), 3);
});

test('invalid deploy IDs stop polling', async t => {
    const { updates, fetch, tick } = start(t, [new Response(null, { status: 400 })]);
    await tick();
    await tick(interval);
    assert.equal(fetch.mock.callCount(), 1);
    assert.equal(updates[0].kind, 'stopped');
    assert.match(updates[0].message, /400/);
});

test('a lagging observer cannot send a finalized deploy back to Deploying', async t => {
    const { updates, tick } = start(t, [
        Response.json({ status: 'FinalizedPendingDetails' }),
        Response.json({ status: 'Deploying' }),
        Response.json({ status: 'Finalized' }),
    ]);
    await tick();
    await tick(interval);
    await tick(interval);
    assert.deepEqual(updates.map(check => check.status), ['Finalized', 'Finalized', 'Finalized']);
    assert.deepEqual(updates.map(check => check.kind), ['waiting', 'waiting', 'finalized']);
});

for (const reason of ['deadline', 'replaced']) {
    test(`late responses cannot restart polling after ${reason}`, async t => {
        const { promise, resolve } = Promise.withResolvers();
        const { updates, fetch, stop, tick } = start(t, [promise], 5000);
        await tick();
        const signal = fetch.mock.calls[0].arguments[1].signal;
        if (reason === 'replaced') stop();
        await tick(5000);
        assert.ok(signal.aborted);
        resolve(Response.json({ status: 'Finalized' }));
        await tick(interval);
        assert.deepEqual(updates.map(check => check.kind), reason === 'replaced' ? [] : ['stopped']);
        assert.equal(fetch.mock.callCount(), 1);
    });
}
