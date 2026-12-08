import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { parseNonNegMsat, validateCreditAmountMsat } from "../src/amounts.ts";
import type {
  BoxPayment,
  BoxPaymentPart,
  BoxUserDetailResponse,
  BoxWithdrawal,
} from "../src/api.ts";
import {
  classifyBoxUserSearch,
  describeCheckedBoxPaymentState,
  describeCheckedBoxWithdrawalState,
  getBoxPaymentCreditEligibility,
  getBoxUserRemoveEligibility,
  getBoxWithdrawalFailEligibility,
  isBoxAliasSearch,
  reloadUnknownBoxListRow,
  resolveUnknownRowCheck,
  unknownRowLookupBeforeId,
} from "../src/boxRules.ts";
import { RequestGuard } from "../src/stale.ts";
import { UnknownOutcomeStore } from "../src/unknownOutcomes.ts";

const VALID_PUBKEY = "02" + "a".repeat(64);
const PAY_HASH = "1".repeat(64);

function makePayment(overrides: Partial<BoxPayment> = {}): BoxPayment {
  return {
    id: 15,
    userId: 7,
    paymentHash: PAY_HASH,
    amountMsat: 50_000,
    comment: null,
    state: "review",
    lndAddIndex: 42,
    expiresAt: 1_731_629_400,
    creditedMsat: null,
    createdAt: 1_731_628_800,
    updatedAt: 1_731_628_850,
    parts: [
      {
        chanId: "17592186044416000001",
        htlcIndex: "0",
        amountMsat: 50_000,
        resolution: "settled",
        offchain: false,
      },
    ],
    ...overrides,
  };
}

function makeWithdrawal(overrides: Partial<BoxWithdrawal> = {}): BoxWithdrawal {
  return {
    id: 9,
    userId: 7,
    paymentHash: PAY_HASH,
    amountMsat: 25_000,
    state: "unknown",
    failure: null,
    lndFailureReason: null,
    expiresAt: 1_731_629_400,
    unknownSince: 1_731_628_890,
    createdAt: 1_731_628_800,
    updatedAt: 1_731_628_890,
    ...overrides,
  };
}

function makeUserDetail(overrides: Partial<BoxUserDetailResponse> = {}): BoxUserDetailResponse {
  return {
    status: "OK",
    user: {
      id: 7,
      alias: "alice1",
      pubkey: VALID_PUBKEY,
      blocked: false,
      createdAt: 1_731_628_800,
      connected: false,
      balanceMsat: 0,
    },
    payments: [],
    paymentsTruncated: false,
    withdrawals: [],
    withdrawalsTruncated: false,
    ...overrides,
  };
}

describe("Lightning Box credit amount validation", () => {
  it("accepts 0 and the exact settled sum, and any integer between them", () => {
    assert.deepEqual(validateCreditAmountMsat("0", 50_000), { ok: true, msat: 0 });
    assert.deepEqual(validateCreditAmountMsat("0", 0), { ok: true, msat: 0 });
    assert.deepEqual(validateCreditAmountMsat("50000", 50_000), { ok: true, msat: 50_000 });
    assert.deepEqual(validateCreditAmountMsat(" 12345 ", 50_000), { ok: true, msat: 12_345 });
  });

  it("refuses one over, negative, fractional, empty, exponent, separator, and overflow forms", () => {
    assert.equal(validateCreditAmountMsat("50001", 50_000).ok, false);
    assert.equal(validateCreditAmountMsat("1", 0).ok, false);

    const invalidInputs = [
      "",
      "   ",
      "-1",
      "-0",
      "+10",
      "1.5",
      "10.0",
      "0.001",
      "1e3",
      "1E3",
      "1,000",
      "1 000",
      "abc",
      "9007199254740992",
    ];
    for (const raw of invalidInputs) {
      assert.equal(parseNonNegMsat(raw).ok, false, `expected "${raw}" to be refused`);
      assert.equal(
        validateCreditAmountMsat(raw, Number.MAX_SAFE_INTEGER).ok,
        false,
        `expected "${raw}" to be refused`,
      );
    }
  });
});

describe("Lightning Box user search classification", () => {
  it("classifies empty input, 66-char lower-case hex pubkeys, and 1..16 ASCII alias prefixes", () => {
    assert.deepEqual(classifyBoxUserSearch(""), { ok: true, kind: "empty", query: null });
    assert.deepEqual(classifyBoxUserSearch("   "), { ok: true, kind: "empty", query: null });
    assert.deepEqual(classifyBoxUserSearch(VALID_PUBKEY), {
      ok: true,
      kind: "pubkey",
      query: VALID_PUBKEY,
    });
    assert.deepEqual(classifyBoxUserSearch("alice"), {
      ok: true,
      kind: "alias",
      query: "alice",
    });
    assert.deepEqual(classifyBoxUserSearch("Alice123"), {
      ok: true,
      kind: "alias",
      query: "alice123",
    });
    assert.deepEqual(classifyBoxUserSearch("a".repeat(16)), {
      ok: true,
      kind: "alias",
      query: "a".repeat(16),
    });
  });

  it("refuses uppercase pubkeys, wrong lengths, punctuation, spaces, and non-ASCII", () => {
    const refused = [
      VALID_PUBKEY.toUpperCase(),
      "g".repeat(66),
      "a".repeat(17),
      "a".repeat(65),
      "a".repeat(67),
      "alice_1",
      "alice-1",
      "alice@domain",
      "alice bob",
      "äpfel",
    ];
    for (const raw of refused) {
      const res = classifyBoxUserSearch(raw);
      assert.equal(res.ok, false, `expected "${raw}" to be refused`);
    }
  });

  it("identifies alias prefix searches as unpaged while keeping unfiltered and pubkey searches paged", () => {
    assert.equal(isBoxAliasSearch("alice"), true);
    assert.equal(isBoxAliasSearch("Alice123"), true);
    assert.equal(isBoxAliasSearch(null), false);
    assert.equal(isBoxAliasSearch(""), false);
    assert.equal(isBoxAliasSearch(VALID_PUBKEY), false);
    assert.equal(isBoxAliasSearch("bad_alias"), false);
  });
});

describe("Lightning Box action eligibility rules", () => {
  it("offers Credit only for review payments without any pending part", () => {
    // Review with one settled on-chain part -> offered with exact sum
    assert.deepEqual(getBoxPaymentCreditEligibility(makePayment()), {
      offered: true,
      settledSumMsat: 50_000,
    });

    // Review with mixed settled + failed parts -> sums settled parts only
    const mixedParts: readonly BoxPaymentPart[] = [
      { chanId: "1", htlcIndex: "0", amountMsat: 30_000, resolution: "settled", offchain: true },
      { chanId: "2", htlcIndex: "1", amountMsat: 15_000, resolution: "settled", offchain: false },
      { chanId: "3", htlcIndex: "2", amountMsat: 5_000, resolution: "failed", offchain: true },
    ];
    assert.deepEqual(getBoxPaymentCreditEligibility(makePayment({ parts: mixedParts })), {
      offered: true,
      settledSumMsat: 45_000,
    });

    // Review where all parts failed -> offered with max 0 msat so admin can close it
    assert.deepEqual(
      getBoxPaymentCreditEligibility(
        makePayment({
          parts: [
            { chanId: "1", htlcIndex: "0", amountMsat: 50_000, resolution: "failed", offchain: true },
          ],
        }),
      ),
      { offered: true, settledSumMsat: 0 },
    );

    // Review with any pending part -> NOT offered
    const pendingRes = getBoxPaymentCreditEligibility(
      makePayment({
        parts: [
          { chanId: "1", htlcIndex: "0", amountMsat: 25_000, resolution: "settled", offchain: false },
          { chanId: "2", htlcIndex: "1", amountMsat: 25_000, resolution: "pending", offchain: null },
        ],
      }),
    );
    assert.equal(pendingRes.offered, false);
    assert.ok(pendingRes.reason !== null);

    // Non-review states -> NOT offered
    for (const state of ["unpaid", "settled", "credited", "expired"] as const) {
      const res = getBoxPaymentCreditEligibility(
        makePayment({
          state,
          parts: state === "settled" ? makePayment().parts : null,
        }),
      );
      assert.equal(res.offered, false, `expected Credit not offered for state=${state}`);
    }
  });

  it("offers Record as failed only for unknown withdrawals with unknownSince", () => {
    const unknownRes = getBoxWithdrawalFailEligibility(makeWithdrawal({ state: "unknown" }));
    assert.equal(unknownRes.offered, true);
    assert.equal(unknownRes.eligibleAtUnix, 1_731_629_400 + 600);

    const missingUnknownSince = getBoxWithdrawalFailEligibility(
      makeWithdrawal({ state: "unknown", unknownSince: null }),
    );
    assert.equal(missingUnknownSince.offered, false);

    for (const state of ["reserved", "sent", "paid", "failed"] as const) {
      const res = getBoxWithdrawalFailEligibility(makeWithdrawal({ state }));
      assert.equal(res.offered, false, `expected fail not offered for state=${state}`);
    }
  });

  it("offers Remove user only when detail shows no payments and no withdrawals at all", () => {
    assert.equal(getBoxUserRemoveEligibility(makeUserDetail()).offered, true);
    // An expired payment row still counts
    assert.equal(
      getBoxUserRemoveEligibility(
        makeUserDetail({
          payments: [makePayment({ state: "expired", parts: null })],
        }),
      ).offered,
      false,
    );
    // Any withdrawal row blocks remove
    assert.equal(
      getBoxUserRemoveEligibility(
        makeUserDetail({
          withdrawals: [makeWithdrawal({ state: "failed", failure: "not_sent" })],
        }),
      ).offered,
      false,
    );
    // Truncated flag blocks remove
    assert.equal(
      getBoxUserRemoveEligibility(makeUserDetail({ paymentsTruncated: true })).offered,
      false,
    );
  });
});

describe("Lightning Box unknown-outcome row check", () => {
  it("releases the lock only when the answer contains the affected row id", () => {
    const p14 = makePayment({ id: 14, state: "review" });
    const p15 = makePayment({ id: 15, state: "credited", creditedMsat: 45_000, parts: null });

    assert.deepEqual(resolveUnknownRowCheck(15, [p15, p14]), { release: true, row: p15 });
    assert.deepEqual(resolveUnknownRowCheck(15, [p14]), { release: false });
    assert.deepEqual(resolveUnknownRowCheck(15, []), { release: false });
    assert.deepEqual(resolveUnknownRowCheck(undefined, [p15]), { release: false });
    assert.deepEqual(resolveUnknownRowCheck(0, [p15]), { release: false });
    assert.deepEqual(resolveUnknownRowCheck(Number.MAX_SAFE_INTEGER + 1, [p15]), {
      release: false,
    });

    assert.equal(unknownRowLookupBeforeId(15), 16);
    assert.equal(unknownRowLookupBeforeId(Number.MAX_SAFE_INTEGER), null);
    assert.equal(unknownRowLookupBeforeId(0), null);
  });

  it("queries beforeId = rowId + 1, keeps the lock if the row is absent, and unlocks with state when found", async () => {
    const store = new UnknownOutcomeStore();
    const guard = new RequestGuard();
    store.set(
      { page: "box-withdrawals" },
      {
        kind: "unknown",
        badge: "Outcome not known",
        subject: "Record withdrawal #9 as failed",
        summary: "Outcome not known.",
        rowId: 9,
      },
    );

    let locked = true;
    let reloadedListCount = 0;
    let lastBeforeId: number | null | undefined = undefined;
    let lastNotice: { kind: string; summary: string; detail?: string | null } | null = null;

    // 1. Answer without row #9 keeps the lock and reports it in detail
    await reloadUnknownBoxListRow({
      page: "box-withdrawals",
      rowLabel: "withdrawal",
      unknownOutcomes: store,
      guard,
      fetchRows: async (beforeId) => {
        lastBeforeId = beforeId;
        return [makeWithdrawal({ id: 8 })];
      },
      subjectForRow: (row) => `Withdrawal #${row.id}`,
      describeRow: describeCheckedBoxWithdrawalState,
      onLoaded: () => {},
      setReloading: () => {},
      setUnknownLocked: (v) => {
        locked = v;
      },
      setWriteNotice: (n) => {
        lastNotice = n;
      },
      reloadCurrentList: () => {
        reloadedListCount += 1;
      },
    });
    assert.equal(lastBeforeId, 10);
    assert.equal(locked, true);
    assert.equal(store.has({ page: "box-withdrawals" }), true);
    assert.equal(reloadedListCount, 0);
    assert.ok(lastNotice !== null);
    assert.match((lastNotice as { detail?: string | null }).detail ?? "", /withdrawal #9 was not/);

    // 2. Answer containing row #9 releases the lock, reports its current state, and reloads the list
    const failedRow = makeWithdrawal({ id: 9, state: "failed", failure: "admin" });
    await reloadUnknownBoxListRow({
      page: "box-withdrawals",
      rowLabel: "withdrawal",
      unknownOutcomes: store,
      guard,
      fetchRows: async (beforeId) => {
        lastBeforeId = beforeId;
        return [failedRow];
      },
      subjectForRow: (row) => `Withdrawal #${row.id}`,
      describeRow: describeCheckedBoxWithdrawalState,
      onLoaded: () => {},
      setReloading: () => {},
      setUnknownLocked: (v) => {
        locked = v;
      },
      setWriteNotice: (n) => {
        lastNotice = n;
      },
      reloadCurrentList: () => {
        reloadedListCount += 1;
      },
    });
    assert.equal(lastBeforeId, 10);
    assert.equal(locked, false);
    assert.equal(store.has({ page: "box-withdrawals" }), false);
    assert.equal(reloadedListCount, 1);
    assert.match((lastNotice as { summary: string }).summary, /state failed \(admin\)/);

    // Also verify payment state descriptions distinguish credited vs non-credited
    assert.match(
      describeCheckedBoxPaymentState(
        makePayment({ id: 15, state: "credited", creditedMsat: 45_000, parts: null }),
      ),
      /state credited/,
    );
    assert.match(
      describeCheckedBoxPaymentState(makePayment({ id: 15, state: "review" })),
      /state review \(not credited\)/,
    );
  });
});
