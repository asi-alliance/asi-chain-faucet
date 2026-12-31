import assert from 'node:assert/strict';
import test from 'node:test';
import { decimalToAtomic, formatDisplayAtomic, formatAtomic, parseAtomic, isEligible, UINT256_MAX } from '../src/utils/amounts.ts';

for (const decimals of [8, 18]) {
    test(`exact amounts and ceiling boundary at ${decimals} decimals`, () => {
        const unit = `0.${'0'.repeat(decimals - 1)}1`;
        assert.equal(formatAtomic('1', decimals), unit);
        assert.equal(decimalToAtomic(unit, decimals), 1n);
        assert.equal(decimalToAtomic(formatAtomic('9007199254740993', decimals), decimals), 9007199254740993n);
        const ceiling = decimalToAtomic('10', decimals);
        assert.equal(isEligible((ceiling - 1n).toString(), ceiling), true);
        assert.equal(isEligible(ceiling.toString(), ceiling), false);
        assert.equal(isEligible((ceiling + 1n).toString(), ceiling), false);
    });
}
test('a native payout can reach the limit but cannot exceed it by one atomic unit', () => {
    const amount = decimalToAtomic('100', 18);
    const cap = decimalToAtomic('500', 18);
    assert.equal(isEligible((cap - amount).toString(), cap, amount), true);
    assert.equal(isEligible((cap - amount + 1n).toString(), cap, amount), false);
    assert.equal(isEligible(cap.toString(), cap, amount), false);
});

test('wide amounts and invalid balance responses fail without rounding', () => {
    assert.equal(decimalToAtomic('10.000000000000000001', 18), 10000000000000000001n);
    assert.equal(parseAtomic(UINT256_MAX.toString()), UINT256_MAX);
    for (const value of [null, undefined, 9007199254740993, '-1', 'NaN', '1.0', '1e18', '01', (UINT256_MAX + 1n).toString()]) {
        assert.throws(() => parseAtomic(value));
    }
    for (const decimals of [-1, 19, 1.5, NaN]) assert.throws(() => formatAtomic('1', decimals));
    assert.throws(() => decimalToAtomic('0.000000001', 8));
});

for (const decimals of [8, 18]) {
    test(`20,000 ASI display and eligibility agree at ${decimals} decimals`, () => {
        const ceiling = decimalToAtomic('20000', decimals);
        assert.equal(formatDisplayAtomic(ceiling.toString(), decimals), '20,000');
        assert.equal(formatDisplayAtomic(decimalToAtomic('30000', decimals).toString(), decimals), '30,000');
        assert.equal(isEligible((ceiling - 1n).toString(), ceiling), true);
        assert.equal(isEligible(ceiling.toString(), ceiling), false);
        assert.equal(isEligible(decimalToAtomic('30000', decimals).toString(), ceiling), false);
        assert.equal(formatDisplayAtomic(decimalToAtomic('10000.00000001', decimals).toString(), decimals), '≈10,000');
    });
}

test('18-decimal balances use short display without changing exact eligibility', () => {
    const ceiling = decimalToAtomic('20000', 18);
    assert.equal(formatDisplayAtomic('10000000000000000000000', 18), '10,000');
    assert.equal(formatDisplayAtomic('20000000000000000000000', 18), '20,000');
    assert.equal(formatDisplayAtomic('1', 18), '<0.0001');
    assert.equal(formatDisplayAtomic(decimalToAtomic('1234.56789', 18).toString(), 18), '≈1,234.5678');
    assert.equal(formatDisplayAtomic((ceiling - 1n).toString(), 18), '≈19,999.9999');
    assert.equal(isEligible((ceiling - 1n).toString(), ceiling), true);
    assert.equal(isEligible(ceiling.toString(), ceiling), false);
});
