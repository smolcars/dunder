import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  ApiError,
  creditBoxPayment,
  failBoxWithdrawal,
  getBoxUserDetail,
  getBoxUsers,
  removeBoxUser,
  responseShapes,
  setBoxPaused,
  setBoxUserBlocked,
  setBoxWithdrawalsPaused,
} from "../src/api.ts";
import { describeWriteErrorCode, refusalMayFollowRecordedCopy } from "../src/writeErrors.ts";

const USER_PUBKEY = "02" + "a".repeat(64);
const ADMIN_PUBKEY = "03" + "b".repeat(64);
const PAY_HASH = "1".repeat(64);

const SAMPLE_BOX_OVERVIEW = {
  status: "OK",
  enabled: true,
  custodialEnabled: true,
  withdrawalsEnabled: true,
  paused: false,
  withdrawalsPaused: false,
  users: { total: 12, blocked: 1 },
  connections: { authenticated: 4, unauthenticated: 0 },
  totalOwedMsat: 500_000,
  payments: { unpaid: 2, settled: 0, review: 1 },
  withdrawals: { reserved: 0, sent: 0, unknown: 1 },
  forwarding: { answered: 42, refusedByWallet: 1, timedOut: 0, walletOffline: 5 },
};

const SAMPLE_BOX_USER = {
  id: 7,
  alias: "alice1",
  pubkey: USER_PUBKEY,
  blocked: false,
  createdAt: 1_731_628_800,
  connected: true,
  balanceMsat: 50_000,
};

const SAMPLE_BOX_PART = {
  chanId: "17592186044416000001",
  htlcIndex: "0",
  amountMsat: 50_000,
  resolution: "settled",
  offchain: false,
};

const SAMPLE_BOX_PAYMENT_REVIEW = {
  id: 15,
  userId: 7,
  paymentHash: PAY_HASH,
  amountMsat: 50_000,
  comment: "coffee",
  state: "review",
  lndAddIndex: 42,
  expiresAt: 1_731_629_400,
  creditedMsat: null,
  createdAt: 1_731_628_800,
  updatedAt: 1_731_628_850,
  parts: [SAMPLE_BOX_PART],
};

const SAMPLE_BOX_PAYMENT_CREDITED = {
  ...SAMPLE_BOX_PAYMENT_REVIEW,
  state: "credited",
  creditedMsat: 45_000,
  parts: null,
};

const SAMPLE_BOX_WITHDRAWAL_UNKNOWN = {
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
};

const SAMPLE_BOX_WITHDRAWAL_FAILED = {
  ...SAMPLE_BOX_WITHDRAWAL_UNKNOWN,
  state: "failed",
  failure: "admin",
};

const SAMPLE_BOX_ACTION = {
  id: 3,
  action: "fail_withdrawal",
  adminPubkey: ADMIN_PUBKEY,
  adminName: "Alice",
  userPubkey: null,
  userAlias: null,
  paymentId: null,
  withdrawalId: 9,
  amountMsat: null,
  lndRestarted: true,
  paymentHistoryIntact: true,
  note: "Restarted lnd at 12:00 UTC",
  createdAt: 1_731_630_100,
};

const SAMPLE_BOX_STATS = {
  status: "OK",
  days: 2,
  generatedAt: 1_731_672_000,
  daily: [
    {
      dayStartUnix: 1_731_542_400,
      usersRegistered: 0,
      paymentsCredited: { count: 0, creditedMsat: 0 },
      withdrawalsPaid: { count: 0, amountMsat: 0 },
    },
    {
      dayStartUnix: 1_731_628_800,
      usersRegistered: 3,
      paymentsCredited: { count: 5, creditedMsat: 250_000 },
      withdrawalsPaid: { count: 2, amountMsat: 100_000 },
    },
  ],
};

function mockFetchJson(status: number, body: unknown): () => void {
  const original = globalThis.fetch;
  globalThis.fetch = (async () =>
    new Response(JSON.stringify(body), {
      status,
      headers: { "Content-Type": "application/json" },
    })) as unknown as typeof fetch;
  return () => {
    globalThis.fetch = original;
  };
}

describe("Lightning Box response shapes", () => {
  it("accepts well-formed answers for every Lightning Box read and write route", () => {
    assert.equal(responseShapes.boxOverview({ status: "OK", enabled: false }), true);
    assert.equal(responseShapes.boxOverview(SAMPLE_BOX_OVERVIEW), true);
    assert.equal(
      responseShapes.boxUsersList({ status: "OK", users: [SAMPLE_BOX_USER], nextBeforeId: 6 }),
      true,
    );
    assert.equal(
      responseShapes.boxUserDetail({
        status: "OK",
        user: SAMPLE_BOX_USER,
        payments: [SAMPLE_BOX_PAYMENT_REVIEW],
        paymentsTruncated: false,
        withdrawals: [SAMPLE_BOX_WITHDRAWAL_UNKNOWN],
        withdrawalsTruncated: false,
      }),
      true,
    );
    assert.equal(
      responseShapes.boxPaymentsList({
        status: "OK",
        payments: [SAMPLE_BOX_PAYMENT_REVIEW, SAMPLE_BOX_PAYMENT_CREDITED],
        nextBeforeId: null,
      }),
      true,
    );
    assert.equal(
      responseShapes.boxWithdrawalsList({
        status: "OK",
        withdrawals: [SAMPLE_BOX_WITHDRAWAL_UNKNOWN, SAMPLE_BOX_WITHDRAWAL_FAILED],
        nextBeforeId: null,
      }),
      true,
    );
    assert.equal(
      responseShapes.boxActionsList({
        status: "OK",
        actions: [SAMPLE_BOX_ACTION],
        nextBeforeId: null,
      }),
      true,
    );
    assert.equal(responseShapes.boxDailyStats(SAMPLE_BOX_STATS), true);
    assert.equal(
      responseShapes.setBoxPaused({
        status: "OK",
        paused: true,
        changed: true,
        action: { ...SAMPLE_BOX_ACTION, action: "pause", withdrawalId: null },
      }),
      true,
    );
    assert.equal(
      responseShapes.setBoxPaused({
        status: "OK",
        paused: true,
        changed: false,
        action: null,
      }),
      true,
    );
    assert.equal(
      responseShapes.setBoxWithdrawalsPaused({
        status: "OK",
        withdrawalsEnabled: true,
        withdrawalsPaused: true,
        changed: true,
        action: { ...SAMPLE_BOX_ACTION, action: "pause_withdrawals", withdrawalId: null },
      }),
      true,
    );
    assert.equal(
      responseShapes.setBoxUserBlocked({
        status: "OK",
        user: { ...SAMPLE_BOX_USER, blocked: true },
        changed: true,
        action: {
          ...SAMPLE_BOX_ACTION,
          action: "block_user",
          userPubkey: USER_PUBKEY,
          userAlias: "alice1",
          withdrawalId: null,
        },
      }),
      true,
    );
    assert.equal(
      responseShapes.removeBoxUser({
        status: "OK",
        userId: 7,
        alias: "alice1",
        pubkey: USER_PUBKEY,
        action: {
          ...SAMPLE_BOX_ACTION,
          action: "remove_user",
          userPubkey: USER_PUBKEY,
          userAlias: "alice1",
          withdrawalId: null,
        },
      }),
      true,
    );
    assert.equal(
      responseShapes.creditBoxPayment({
        status: "OK",
        payment: SAMPLE_BOX_PAYMENT_CREDITED,
        balanceMsat: 45_000,
        action: {
          ...SAMPLE_BOX_ACTION,
          action: "credit_payment",
          paymentId: 15,
          withdrawalId: null,
          amountMsat: 45_000,
          lndRestarted: null,
          paymentHistoryIntact: null,
        },
      }),
      true,
    );
    assert.equal(
      responseShapes.failBoxWithdrawal({
        status: "OK",
        withdrawal: SAMPLE_BOX_WITHDRAWAL_FAILED,
        balanceMsat: 50_000,
        action: SAMPLE_BOX_ACTION,
      }),
      true,
    );
  });

  it("refuses missing fields, wrong types, unknown enums, and non-integer amounts", () => {
    // Missing field on overview
    const { forwarding: _f, ...missingForwarding } = SAMPLE_BOX_OVERVIEW;
    assert.equal(responseShapes.boxOverview(missingForwarding), false);
    // Wrong type for enabled
    assert.equal(responseShapes.boxOverview({ status: "OK", enabled: "yes" }), false);
    // Non-integer totalOwedMsat
    assert.equal(
      responseShapes.boxOverview({ ...SAMPLE_BOX_OVERVIEW, totalOwedMsat: 12.5 }),
      false,
    );
    // Negative count
    assert.equal(
      responseShapes.boxOverview({
        ...SAMPLE_BOX_OVERVIEW,
        users: { total: -1, blocked: 0 },
      }),
      false,
    );

    // Non-integer user balanceMsat
    assert.equal(
      responseShapes.boxUsersList({
        status: "OK",
        users: [{ ...SAMPLE_BOX_USER, balanceMsat: 10.25 }],
        nextBeforeId: null,
      }),
      false,
    );
    // String amount on payment
    assert.equal(
      responseShapes.boxPaymentsList({
        status: "OK",
        payments: [{ ...SAMPLE_BOX_PAYMENT_REVIEW, amountMsat: "50000" }],
        nextBeforeId: null,
      }),
      false,
    );
    // Unknown payment state
    assert.equal(
      responseShapes.boxPaymentsList({
        status: "OK",
        payments: [{ ...SAMPLE_BOX_PAYMENT_REVIEW, state: "bogus" }],
        nextBeforeId: null,
      }),
      false,
    );
    // Review payment with null parts refused, credited payment with array parts refused
    assert.equal(
      responseShapes.boxPaymentsList({
        status: "OK",
        payments: [{ ...SAMPLE_BOX_PAYMENT_REVIEW, parts: null }],
        nextBeforeId: null,
      }),
      false,
    );
    assert.equal(
      responseShapes.boxPaymentsList({
        status: "OK",
        payments: [{ ...SAMPLE_BOX_PAYMENT_CREDITED, parts: [] }],
        nextBeforeId: null,
      }),
      false,
    );
    // Numeric chanId refused (must remain unsigned decimal string)
    assert.equal(
      responseShapes.boxPaymentsList({
        status: "OK",
        payments: [
          {
            ...SAMPLE_BOX_PAYMENT_REVIEW,
            parts: [{ ...SAMPLE_BOX_PART, chanId: 12345 }],
          },
        ],
        nextBeforeId: null,
      }),
      false,
    );

    // Withdrawal non-integer amount and unknown failure enum
    assert.equal(
      responseShapes.boxWithdrawalsList({
        status: "OK",
        withdrawals: [{ ...SAMPLE_BOX_WITHDRAWAL_UNKNOWN, amountMsat: 1.1 }],
        nextBeforeId: null,
      }),
      false,
    );
    assert.equal(
      responseShapes.boxWithdrawalsList({
        status: "OK",
        withdrawals: [{ ...SAMPLE_BOX_WITHDRAWAL_FAILED, failure: "manual" }],
        nextBeforeId: null,
      }),
      false,
    );

    // Unknown box action kind
    assert.equal(
      responseShapes.boxActionsList({
        status: "OK",
        actions: [{ ...SAMPLE_BOX_ACTION, action: "delete_everything" }],
        nextBeforeId: null,
      }),
      false,
    );

    // Stats with non-integer msat or non-consecutive days
    assert.equal(
      responseShapes.boxDailyStats({
        ...SAMPLE_BOX_STATS,
        daily: [
          SAMPLE_BOX_STATS.daily[0],
          {
            ...SAMPLE_BOX_STATS.daily[1],
            paymentsCredited: { count: 1, creditedMsat: 12.5 },
          },
        ],
      }),
      false,
    );
    assert.equal(
      responseShapes.boxDailyStats({
        ...SAMPLE_BOX_STATS,
        days: 3,
      }),
      false,
    );

    // Write changed/action inconsistency refused
    assert.equal(
      responseShapes.setBoxPaused({ status: "OK", paused: true, changed: true, action: null }),
      false,
    );
    assert.equal(
      responseShapes.creditBoxPayment({
        status: "OK",
        payment: SAMPLE_BOX_PAYMENT_CREDITED,
        balanceMsat: 45.5,
        action: SAMPLE_BOX_ACTION,
      }),
      false,
    );
  });
});

describe("Lightning Box API target verification and error classification", () => {
  it("refuses getBoxUsers with beforeId combined with an alias prefix without calling fetch", async () => {
    const original = globalThis.fetch;
    let called = false;
    globalThis.fetch = (async () => {
      called = true;
      return new Response("{}", { status: 200 });
    }) as unknown as typeof fetch;
    try {
      let caught: unknown = null;
      try {
        await getBoxUsers({ q: "alice", beforeId: 10 });
      } catch (err) {
        caught = err;
      }
      assert.equal(called, false);
      assert.ok(caught instanceof ApiError);
      assert.equal(caught.httpStatus, 400);
      assert.equal(caught.code, "INVALID_REQUEST");
    } finally {
      globalThis.fetch = original;
    }
  });

  it("refuses user detail response naming a different user id", async () => {
    const restore = mockFetchJson(200, {
      status: "OK",
      user: { ...SAMPLE_BOX_USER, id: 99 },
      payments: [],
      paymentsTruncated: false,
      withdrawals: [],
      withdrawalsTruncated: false,
    });
    try {
      let caught: unknown = null;
      try {
        await getBoxUserDetail(7);
      } catch (err) {
        caught = err;
      }
      assert.ok(caught instanceof Error);
      assert.match(caught.message, /asked for user #7/);
    } finally {
      restore();
    }
  });

  it("classifies mismatched 200 write targets as unknown", async () => {
    const restore1 = mockFetchJson(200, {
      status: "OK",
      payment: { ...SAMPLE_BOX_PAYMENT_CREDITED, id: 999 },
      balanceMsat: 45_000,
      action: { ...SAMPLE_BOX_ACTION, action: "credit_payment", paymentId: 15, amountMsat: 45_000 },
    });
    try {
      const outcome = await creditBoxPayment(15, 45_000, "on-chain sweep minus fee", ADMIN_PUBKEY);
      assert.equal(outcome.kind, "unknown");
    } finally {
      restore1();
    }

    const restore2 = mockFetchJson(200, {
      status: "OK",
      withdrawal: { ...SAMPLE_BOX_WITHDRAWAL_FAILED, failure: "lnd_failed" },
      balanceMsat: 50_000,
      action: SAMPLE_BOX_ACTION,
    });
    try {
      const outcome = await failBoxWithdrawal(
        9,
        true,
        true,
        "restarted lnd and checked history",
        ADMIN_PUBKEY,
      );
      assert.equal(outcome.kind, "unknown");
    } finally {
      restore2();
    }

    const restore3 = mockFetchJson(200, {
      status: "OK",
      paused: false,
      changed: true,
      action: { ...SAMPLE_BOX_ACTION, action: "resume", withdrawalId: null },
    });
    try {
      const outcome = await setBoxPaused(true, null, ADMIN_PUBKEY);
      assert.equal(outcome.kind, "unknown");
    } finally {
      restore3();
    }

    const restore4 = mockFetchJson(200, {
      status: "OK",
      withdrawalsEnabled: true,
      withdrawalsPaused: false,
      changed: false,
      action: null,
    });
    try {
      const outcome = await setBoxWithdrawalsPaused(true, null, ADMIN_PUBKEY);
      assert.equal(outcome.kind, "unknown");
    } finally {
      restore4();
    }

    const restore5 = mockFetchJson(200, {
      status: "OK",
      user: { ...SAMPLE_BOX_USER, blocked: false },
      changed: false,
      action: null,
    });
    try {
      const outcome = await setBoxUserBlocked(7, true, null, ADMIN_PUBKEY);
      assert.equal(outcome.kind, "unknown");
    } finally {
      restore5();
    }

    const restore6 = mockFetchJson(200, {
      status: "OK",
      userId: 8,
      alias: "alice1",
      pubkey: USER_PUBKEY,
      action: { ...SAMPLE_BOX_ACTION, action: "remove_user", withdrawalId: null },
    });
    try {
      const outcome = await removeBoxUser(7, null, ADMIN_PUBKEY);
      assert.equal(outcome.kind, "unknown");
    } finally {
      restore6();
    }
  });

  it("sends exact JSON body for creditBoxPayment", async () => {
    const original = globalThis.fetch;
    let capturedUrl = "";
    let capturedBody: unknown = null;
    let capturedAdmin: string | null = null;
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      capturedUrl = String(input);
      capturedBody = init?.body ? JSON.parse(String(init.body)) : null;
      const headers = new Headers(init?.headers);
      capturedAdmin = headers.get("Dunder-Acting-Admin");
      return new Response(
        JSON.stringify({
          status: "OK",
          payment: SAMPLE_BOX_PAYMENT_CREDITED,
          balanceMsat: 45_000,
          action: {
            ...SAMPLE_BOX_ACTION,
            action: "credit_payment",
            paymentId: 15,
            withdrawalId: null,
            amountMsat: 45_000,
            lndRestarted: null,
            paymentHistoryIntact: null,
            note: "On-chain claim confirmed 12 blocks deep minus sweep fee",
          },
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      );
    }) as unknown as typeof fetch;
    try {
      const outcome = await creditBoxPayment(
        15,
        45_000,
        "On-chain claim confirmed 12 blocks deep minus sweep fee",
        ADMIN_PUBKEY,
      );
      assert.equal(outcome.kind, "done");
      assert.equal(capturedUrl, "/admin/api/box/payments/15/credit");
      assert.equal(capturedAdmin, ADMIN_PUBKEY);
      assert.deepEqual(capturedBody, {
        amountMsat: 45_000,
        note: "On-chain claim confirmed 12 blocks deep minus sweep fee",
      });
    } finally {
      globalThis.fetch = original;
    }
  });

  it("sends exact JSON body for failBoxWithdrawal as given and rejects mismatched answers", async () => {
    const original = globalThis.fetch;
    let capturedUrl = "";
    let capturedBody: unknown = null;
    let capturedAdmin: string | null = null;
    const captureFetch = (status: number, body: unknown) => {
      globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
        capturedUrl = String(input);
        capturedBody = init?.body ? JSON.parse(String(init.body)) : null;
        const headers = new Headers(init?.headers);
        capturedAdmin = headers.get("Dunder-Acting-Admin");
        return new Response(JSON.stringify(body), {
          status,
          headers: { "Content-Type": "application/json" },
        });
      }) as unknown as typeof fetch;
    };

    try {
      // Sends exact statements and note when both are true
      captureFetch(200, {
        status: "OK",
        withdrawal: SAMPLE_BOX_WITHDRAWAL_FAILED,
        balanceMsat: 50_000,
        action: SAMPLE_BOX_ACTION,
      });
      const ok = await failBoxWithdrawal(
        9,
        true,
        true,
        "Restarted lnd at 12:00 UTC",
        ADMIN_PUBKEY,
      );
      assert.equal(ok.kind, "done");
      assert.equal(capturedUrl, "/admin/api/box/withdrawals/9/fail");
      assert.equal(capturedAdmin, ADMIN_PUBKEY);
      assert.deepEqual(capturedBody, {
        lndRestarted: true,
        paymentHistoryIntact: true,
        note: "Restarted lnd at 12:00 UTC",
      });

      // Sends false as given instead of fabricating true
      captureFetch(400, {
        status: "ERROR",
        code: "INVALID_REQUEST",
        reason: "Both statements must be true.",
      });
      const refused = await failBoxWithdrawal(
        9,
        false,
        true,
        "Not restarted yet",
        ADMIN_PUBKEY,
      );
      assert.equal(refused.kind, "refused");
      assert.deepEqual(capturedBody, {
        lndRestarted: false,
        paymentHistoryIntact: true,
        note: "Not restarted yet",
      });

      // Rejects 200 answer for another withdrawal or with a statement not recorded as true
      const badAnswers = [
        {
          status: "OK",
          withdrawal: { ...SAMPLE_BOX_WITHDRAWAL_FAILED, id: 99 },
          balanceMsat: 50_000,
          action: SAMPLE_BOX_ACTION,
        },
        {
          status: "OK",
          withdrawal: SAMPLE_BOX_WITHDRAWAL_FAILED,
          balanceMsat: 50_000,
          action: { ...SAMPLE_BOX_ACTION, withdrawalId: 99 },
        },
        {
          status: "OK",
          withdrawal: SAMPLE_BOX_WITHDRAWAL_FAILED,
          balanceMsat: 50_000,
          action: { ...SAMPLE_BOX_ACTION, lndRestarted: false },
        },
        {
          status: "OK",
          withdrawal: SAMPLE_BOX_WITHDRAWAL_FAILED,
          balanceMsat: 50_000,
          action: { ...SAMPLE_BOX_ACTION, paymentHistoryIntact: false },
        },
        {
          status: "OK",
          withdrawal: SAMPLE_BOX_WITHDRAWAL_FAILED,
          balanceMsat: 50_000,
          action: { ...SAMPLE_BOX_ACTION, lndRestarted: null },
        },
      ];
      for (const bad of badAnswers) {
        captureFetch(200, bad);
        const outcome = await failBoxWithdrawal(
          9,
          true,
          true,
          "Restarted lnd at 12:00 UTC",
          ADMIN_PUBKEY,
        );
        assert.equal(outcome.kind, "unknown");
      }
    } finally {
      globalThis.fetch = original;
    }
  });

  it("explains Lightning Box refusal codes and marks LND_HAS_PAYMENT as nothing recorded", () => {
    for (const code of [
      "USER_HAS_RECORDS",
      "PAYMENT_NOT_IN_REVIEW",
      "CREDIT_AMOUNT_EXCEEDS_SETTLED",
      "WITHDRAWAL_NOT_UNKNOWN",
      "WITHDRAWAL_NOT_EXPIRED_LONG_ENOUGH",
      "LND_HAS_PAYMENT",
      "LND_UNAVAILABLE",
    ]) {
      const sentence = describeWriteErrorCode(code);
      assert.ok(sentence !== null && sentence.length > 0, `missing sentence for ${code}`);
    }
    assert.match(describeWriteErrorCode("LND_HAS_PAYMENT")!, /Nothing was recorded/);
    assert.match(describeWriteErrorCode("LND_UNAVAILABLE")!, /Nothing was recorded/);
    assert.equal(
      refusalMayFollowRecordedCopy({ httpStatus: 409, code: "LND_HAS_PAYMENT" }),
      false,
    );
    assert.equal(
      refusalMayFollowRecordedCopy({ httpStatus: 409, code: "WITHDRAWAL_NOT_EXPIRED_LONG_ENOUGH" }),
      false,
    );
    assert.equal(
      refusalMayFollowRecordedCopy({ httpStatus: 409, code: "USER_HAS_RECORDS" }),
      false,
    );
    assert.equal(
      refusalMayFollowRecordedCopy({ httpStatus: 409, code: "WITHDRAWAL_NOT_UNKNOWN" }),
      true,
    );
    assert.equal(
      refusalMayFollowRecordedCopy({ httpStatus: 409, code: "PAYMENT_NOT_IN_REVIEW" }),
      true,
    );
  });
});
