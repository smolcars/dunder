import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { type ReceivedInput, describeReceived } from "../src/received.ts";

const settledPart = { resolution: "settled", offchain: true } as const;
const onChainPart = { resolution: "settled", offchain: false } as const;
const failedPart = { resolution: "failed", offchain: true } as const;
const pendingPart = { resolution: "pending", offchain: null } as const;

function input(over: Partial<ReceivedInput>): ReceivedInput {
  return {
    state: "settled",
    receivedMsat: 100_000_000,
    invoiceAmountMsat: 100_000_000,
    htlcs: [settledPart],
    htlcsTruncated: false,
    ...over,
  };
}

describe("statement about the amount received", () => {
  it("never calls an amount a shortfall before every part is final", () => {
    // In review with one part still pending: nobody knows yet what arrived.
    const review = describeReceived(
      input({ state: "review", receivedMsat: 60_000_000, htlcs: [onChainPart, pendingPart] }),
    );
    assert.equal(review.badge, "Not final");
    assert.equal(review.tone, "status-warn");
    assert.doesNotMatch(review.summary, /shortfall|less than/i);

    // Before the invoice is settled no part is recorded, whatever lnd already holds.
    for (const state of ["registered", "settling", "cancelled"] as const) {
      const s = describeReceived(input({ state, receivedMsat: 0, htlcs: [] }));
      assert.doesNotMatch(`${s.badge} ${s.summary}`, /shortfall|less than|full amount/i, state);
      assert.notEqual(s.tone, "status-danger", state);
      assert.notEqual(s.tone, "status-ok", state);
    }

    // Settled a moment ago, parts not recorded yet.
    const fresh = describeReceived(input({ receivedMsat: 0, htlcs: [] }));
    assert.equal(fresh.badge, "Not recorded");

    // A list cut off at 500 parts cannot show that every part is final.
    const cut = describeReceived(
      input({ state: "review", receivedMsat: 60_000_000, htlcsTruncated: true }),
    );
    assert.equal(cut.badge, "Cannot tell");
  });

  it("says shortfall or full amount only from final parts and exact numbers", () => {
    const short = describeReceived(
      input({ state: "review", receivedMsat: 70_000_000, htlcs: [settledPart, failedPart] }),
    );
    assert.equal(short.badge, "Shortfall");
    assert.equal(short.tone, "status-danger");
    assert.match(short.summary, /30,000\.000 sat less/);

    assert.equal(describeReceived(input({})).badge, "Full amount");
    assert.equal(describeReceived(input({})).tone, "status-ok");
    assert.equal(
      describeReceived(input({ receivedMsat: 100_000_001 })).badge,
      "Full amount (overpaid)",
    );

    // The full amount arrived, but one part was claimed on-chain: not a plain "ok".
    const claimed = describeReceived(input({ state: "review", htlcs: [settledPart, onChainPart] }));
    assert.equal(claimed.tone, "status-warn");
    assert.match(claimed.summary, /claimed on-chain/);

    // 9,007,199,254,742,000 and one less are the same JavaScript number: no verdict.
    const huge = describeReceived(
      input({ receivedMsat: 9_007_199_254_741_999, invoiceAmountMsat: 9_007_199_254_742_000 }),
    );
    assert.equal(huge.badge, "Cannot compare");
  });
});
