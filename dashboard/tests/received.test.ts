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
  it("never calls an amount a shortfall or the full amount before that is known", () => {
    // In review with one part still pending: nobody knows yet what arrived.
    const review = describeReceived(
      input({ state: "review", receivedMsat: 60_000_000, htlcs: [onChainPart, pendingPart] }),
    );
    assert.equal(review.badge, "Not final");
    assert.equal(review.tone, "status-warn");
    assert.doesNotMatch(review.summary, /shortfall|less than/i);

    // Before the invoice is settled no part is recorded, whatever lnd already holds. A
    // cancelled request is not called "not paid": Dunder only knows nothing is recorded.
    for (const state of ["registered", "settling", "cancelled"] as const) {
      const s = describeReceived(input({ state, receivedMsat: 0, htlcs: [] }));
      assert.doesNotMatch(
        `${s.badge} ${s.summary}`,
        /shortfall|less than|full amount|not paid/i,
        state,
      );
      assert.notEqual(s.tone, "status-danger", state);
      assert.notEqual(s.tone, "status-ok", state);
    }

    // Parts are recorded in the same step as the settlement: none is a broken record,
    // not something to wait for.
    const none = describeReceived(input({ receivedMsat: 0, htlcs: [] }));
    assert.equal(none.badge, "Inconsistent record");
    assert.equal(none.tone, "status-danger");

    // A list cut off at 500 parts cannot show that no part is pending...
    const cut = describeReceived(
      input({ state: "review", receivedMsat: 60_000_000, htlcsTruncated: true }),
    );
    assert.equal(cut.badge, "Cannot tell");
    // ...but a channel is only opened once none is, so there the complete sum is compared,
    // with a warning that an on-chain claim beyond the list would not show.
    const opened = describeReceived(input({ state: "opened", htlcsTruncated: true }));
    assert.equal(opened.badge, "Full amount");
    assert.equal(opened.tone, "status-warn");
    assert.match(opened.summary, /beyond the list/);
  });

  it("says shortfall or full amount from exact numbers, and names an on-chain claim", () => {
    const short = describeReceived(
      input({ state: "review", receivedMsat: 70_000_000, htlcs: [settledPart, failedPart] }),
    );
    assert.equal(short.badge, "Shortfall");
    assert.equal(short.tone, "status-danger");
    assert.match(short.summary, /30,000\.000 sat less/);
    assert.doesNotMatch(short.summary, /on-chain/);

    // A shortfall whose settled sum includes an on-chain claim: the sum overstates what
    // Dunder received, and a refund is decided from it.
    const shortClaimed = describeReceived(
      input({
        state: "review",
        receivedMsat: 70_000_000,
        htlcs: [settledPart, onChainPart, failedPart],
      }),
    );
    assert.equal(shortClaimed.tone, "status-danger");
    assert.match(shortClaimed.badge, /^Shortfall, /);
    assert.match(shortClaimed.summary, /30,000\.000 sat less/);
    assert.match(shortClaimed.summary, /claimed on-chain.*received less than the part's amount/);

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
