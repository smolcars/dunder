import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  getChannelRowActions,
  getOpenAttemptActionsAvailability,
  getRequestActionsAvailability,
} from "../src/actionRules.ts";
import type {
  ObservedChannelJudgement,
  OpenAttemptDetailResponse,
  RequestDetailResponse,
} from "../src/api.ts";

const PUBKEY = "02" + "a".repeat(64);
const ATTEMPT_ID = "1".repeat(32);
const OTHER_ATTEMPT_ID = "2".repeat(32);
const CP_A = "a".repeat(64) + ":0";
const CP_B = "b".repeat(64) + ":0";

function makeRequestDetail(
  overrides: Omit<Partial<RequestDetailResponse>, "request"> & {
    request?: Partial<RequestDetailResponse["request"]>;
  } = {},
): RequestDetailResponse {
  return {
    status: "OK",
    request: {
      id: 42,
      kind: "receive",
      pubkey: PUBKEY,
      paymentHash: "3".repeat(64),
      invoice: "lnbc1...",
      lndAddIndex: 10,
      invoiceAmountMsat: 100_000_000,
      feeMsat: 1_200_000,
      capacitySat: 1_010_000,
      pushSat: 98_800,
      state: "review",
      amountPaidMsat: 100_000_000,
      channelPoint: null,
      note: null,
      createdAt: 1_731_628_800,
      expiresAt: 1_731_629_400,
      updatedAt: 1_731_628_900,
      settledAt: 1_731_628_810,
      openedAt: null,
      ...(overrides.request ?? {}),
    },
    receivedMsat: overrides.receivedMsat ?? 100_000_000,
    htlcs: overrides.htlcs ?? [
      {
        chanId: "17592186044416000001",
        htlcIndex: "0",
        amountMsat: 100_000_000,
        expiryHeight: 850_000,
        resolution: "settled",
        offchain: false,
      },
    ],
    htlcsTruncated: overrides.htlcsTruncated ?? false,
    openAttempts: overrides.openAttempts ?? [],
    openAttemptsTruncated: overrides.openAttemptsTruncated ?? false,
    actions: overrides.actions ?? [],
    actionsTruncated: overrides.actionsTruncated ?? false,
  };
}

function makeAttemptDetail(
  overrides: Omit<Partial<OpenAttemptDetailResponse>, "openAttempt"> & {
    openAttempt?: Partial<OpenAttemptDetailResponse["openAttempt"]>;
  } = {},
): OpenAttemptDetailResponse {
  return {
    status: "OK",
    openAttempt: {
      id: ATTEMPT_ID,
      requestId: 42,
      pubkey: PUBKEY,
      state: "unknown",
      capacitySat: 1_010_000,
      pushSat: 98_800,
      zeroConf: true,
      taproot: true,
      baselineOpenChannelPoints: [],
      baselineClosedChannelPoints: [],
      channelPoint: null,
      failureKind: "ambiguous",
      error: "timed out",
      createdAt: 1_731_628_805,
      updatedAt: 1_731_628_925,
      ...(overrides.openAttempt ?? {}),
    },
    requestId: overrides.requestId ?? 42,
    requestState: overrides.requestState ?? "settled",
    baselinesParse: overrides.baselinesParse ?? true,
    acknowledgedChannels: overrides.acknowledgedChannels ?? [],
    lndAvailable: overrides.lndAvailable ?? true,
    error: overrides.error ?? null,
    verdict: overrides.verdict ?? null,
    channels: overrides.channels ?? [],
  };
}

function makeChannel(overrides: Partial<ObservedChannelJudgement> = {}): ObservedChannelJudgement {
  return {
    channelPoint: CP_A,
    list: "open",
    capacitySat: 1_010_000,
    initiator: "dunder",
    judgement: "unexplained",
    otherAttemptId: null,
    recordedRequestId: null,
    ...overrides,
  };
}

describe("request page action eligibility", () => {
  it("offers refund and return-to-settled on a full-amount review request with no pending parts", () => {
    const avail = getRequestActionsAvailability(makeRequestDetail());
    assert.equal(avail.hasAnySection, true);
    assert.equal(avail.refund?.offered, true);
    assert.equal(avail.returnToSettled?.offered, true);
    assert.equal(avail.cancelSettling, null);
  });

  it("rules out return-to-settled on shortfall while still offering refund", () => {
    const avail = getRequestActionsAvailability(
      makeRequestDetail({ receivedMsat: 70_000_000 }),
    );
    assert.equal(avail.refund?.offered, true);
    assert.equal(avail.returnToSettled?.offered, false);
    if (avail.returnToSettled && !avail.returnToSettled.offered) {
      assert.match(avail.returnToSettled.reason, /shortfall|less than/i);
    }
  });

  it("rules out both refund and return-to-settled while a listed payment part is pending", () => {
    const avail = getRequestActionsAvailability(
      makeRequestDetail({
        htlcs: [
          {
            chanId: "1",
            htlcIndex: "0",
            amountMsat: 50_000_000,
            expiryHeight: 850_000,
            resolution: "pending",
            offchain: null,
          },
        ],
      }),
    );
    assert.equal(avail.refund?.offered, false);
    assert.equal(avail.returnToSettled?.offered, false);
  });

  it("rules out return-to-settled when htlcs are truncated, while still offering refund", () => {
    const avail = getRequestActionsAvailability(
      makeRequestDetail({ htlcsTruncated: true }),
    );
    assert.equal(avail.refund?.offered, true);
    assert.equal(avail.returnToSettled?.offered, false);
  });

  it("rules out refund and return-to-settled while a listed open attempt is active or opened", () => {
    for (const state of ["reserved", "sent", "unknown", "opened"] as const) {
      const avail = getRequestActionsAvailability(
        makeRequestDetail({
          openAttempts: [
            {
              id: ATTEMPT_ID,
              requestId: 42,
              pubkey: PUBKEY,
              state,
              capacitySat: 1_010_000,
              pushSat: 98_800,
              zeroConf: true,
              taproot: true,
              baselineOpenChannelPoints: [],
              baselineClosedChannelPoints: [],
              channelPoint: null,
              failureKind: null,
              error: null,
              createdAt: 1,
              updatedAt: 2,
            },
          ],
        }),
      );
      assert.equal(avail.refund?.offered, false, `refund should be blocked by ${state}`);
      assert.equal(avail.returnToSettled?.offered, false, `return should be blocked by ${state}`);
    }
  });

  it("offers refund for settled purchase, explains why not for settled receive", () => {
    const purchase = getRequestActionsAvailability(
      makeRequestDetail({ request: { state: "settled", kind: "purchase", pushSat: 0 } }),
    );
    assert.equal(purchase.refund?.offered, true);
    assert.equal(purchase.returnToSettled, null);

    const receive = getRequestActionsAvailability(
      makeRequestDetail({ request: { state: "settled", kind: "receive" } }),
    );
    assert.equal(receive.refund?.offered, false);
    assert.equal(receive.returnToSettled, null);
  });

  it("offers cancel-settling only on settling requests, and nothing on registered/final states", () => {
    const settling = getRequestActionsAvailability(
      makeRequestDetail({ request: { state: "settling" }, htlcs: [], receivedMsat: 0 }),
    );
    assert.equal(settling.cancelSettling?.offered, true);
    assert.equal(settling.refund, null);
    assert.equal(settling.returnToSettled, null);

    for (const state of ["registered", "opened", "cancelled", "refunded"] as const) {
      const avail = getRequestActionsAvailability(makeRequestDetail({ request: { state } }));
      assert.equal(avail.hasAnySection, false, `expected no actions for ${state}`);
    }
  });
});

describe("open attempt and channel row action eligibility", () => {
  it("checks attempt state, failureKind, baselinesParse, lndAvailable, and requestState", () => {
    // Unknown + settled -> both offered
    const ok = getOpenAttemptActionsAvailability(makeAttemptDetail());
    assert.equal(ok.acknowledge.offered, true);
    assert.equal(ok.markOpened.offered, true);

    // Cancelled with failureKind -> both offered
    const sentCancelled = getOpenAttemptActionsAvailability(
      makeAttemptDetail({ openAttempt: { state: "cancelled", failureKind: "rejected" } }),
    );
    assert.equal(sentCancelled.acknowledge.offered, true);
    assert.equal(sentCancelled.markOpened.offered, true);

    // Cancelled without failureKind (never sent) -> neither offered
    const unsentCancelled = getOpenAttemptActionsAvailability(
      makeAttemptDetail({ openAttempt: { state: "cancelled", failureKind: null } }),
    );
    assert.equal(unsentCancelled.acknowledge.offered, false);
    assert.equal(unsentCancelled.markOpened.offered, false);

    // Reserved, sent, opened -> neither offered
    for (const state of ["reserved", "sent", "opened"] as const) {
      const blocked = getOpenAttemptActionsAvailability(
        makeAttemptDetail({ openAttempt: { state } }),
      );
      assert.equal(blocked.acknowledge.offered, false);
      assert.equal(blocked.markOpened.offered, false);
    }

    // Request in review -> acknowledge allowed, mark-opened says return to settled first
    const review = getOpenAttemptActionsAvailability(
      makeAttemptDetail({ requestState: "review" }),
    );
    assert.equal(review.acknowledge.offered, true);
    assert.equal(review.markOpened.offered, false);
    if (!review.markOpened.offered) {
      assert.match(review.markOpened.reason, /return.*settled/i);
    }

    // Corrupt baseline -> neither offered
    const corrupt = getOpenAttemptActionsAvailability(
      makeAttemptDetail({ baselinesParse: false }),
    );
    assert.equal(corrupt.acknowledge.offered, false);
    assert.equal(corrupt.markOpened.offered, false);

    // lnd unavailable -> neither offered
    const lndDown = getOpenAttemptActionsAvailability(
      makeAttemptDetail({ lndAvailable: false }),
    );
    assert.equal(lndDown.acknowledge.offered, false);
    assert.equal(lndDown.markOpened.offered, false);
  });

  it("decides per-row acknowledge and mark-opened accurately for each judgement and list", () => {
    const attemptMemoOpen = makeChannel({ judgement: "attemptMemo", list: "open" });
    const unexplainedOpen = makeChannel({ judgement: "unexplained", list: "open" });
    const unexplainedPending = makeChannel({ judgement: "unexplained", list: "pendingOpen" });
    const unexplainedClosedMatch = makeChannel({
      judgement: "unexplained",
      list: "closed",
      capacitySat: 1_010_000,
      initiator: "dunder",
    });
    const unexplainedClosedUnknownInit = makeChannel({
      judgement: "unexplained",
      list: "closing",
      capacitySat: 1_010_000,
      initiator: "unknown",
    });
    const unexplainedClosedDiffCap = makeChannel({
      judgement: "unexplained",
      list: "closed",
      capacitySat: 500_000,
      initiator: "dunder",
    });
    const unexplainedClosedWalletInit = makeChannel({
      judgement: "unexplained",
      list: "closed",
      capacitySat: 1_010_000,
      initiator: "wallet",
    });
    const baseline = makeChannel({ judgement: "baseline", list: "open" });
    const acked = makeChannel({ judgement: "acknowledged", list: "open" });
    const otherMemo = makeChannel({
      judgement: "otherAttemptMemo",
      list: "closed",
      otherAttemptId: OTHER_ATTEMPT_ID,
    });
    const recorded = makeChannel({
      judgement: "recordedElsewhere",
      list: "closed",
      recordedRequestId: 99,
    });
    const noCp = makeChannel({ channelPoint: null, judgement: "unexplained", list: "open" });

    // Attempt memo on open row -> Mark opened only (never Acknowledge)
    let r = getChannelRowActions(makeAttemptDetail({ channels: [attemptMemoOpen] }), attemptMemoOpen);
    assert.deepEqual({ ack: r.acknowledge, mark: r.markOpened }, { ack: false, mark: true });

    // Unexplained open/pendingOpen -> Acknowledge only (never Mark opened without attemptMemo)
    r = getChannelRowActions(makeAttemptDetail({ channels: [unexplainedOpen] }), unexplainedOpen);
    assert.deepEqual({ ack: r.acknowledge, mark: r.markOpened }, { ack: true, mark: false });
    r = getChannelRowActions(
      makeAttemptDetail({ channels: [unexplainedPending] }),
      unexplainedPending,
    );
    assert.deepEqual({ ack: r.acknowledge, mark: r.markOpened }, { ack: true, mark: false });

    // Unexplained closed/closing matching capacity & dunder/unknown initiator -> Mark opened only
    // (server refuses Acknowledge with CHANNEL_MATCHES_ATTEMPT)
    r = getChannelRowActions(
      makeAttemptDetail({ channels: [unexplainedClosedMatch] }),
      unexplainedClosedMatch,
    );
    assert.deepEqual({ ack: r.acknowledge, mark: r.markOpened }, { ack: false, mark: true });
    r = getChannelRowActions(
      makeAttemptDetail({ channels: [unexplainedClosedUnknownInit] }),
      unexplainedClosedUnknownInit,
    );
    assert.deepEqual({ ack: r.acknowledge, mark: r.markOpened }, { ack: false, mark: true });

    // If another row carries attemptMemo, the unexplained closed row cannot be marked opened
    r = getChannelRowActions(
      makeAttemptDetail({
        channels: [
          { ...attemptMemoOpen, channelPoint: CP_B },
          unexplainedClosedMatch,
        ],
      }),
      unexplainedClosedMatch,
    );
    assert.deepEqual({ ack: r.acknowledge, mark: r.markOpened }, { ack: false, mark: false });

    // Unexplained closed with wrong capacity or wallet initiator -> Acknowledge only
    r = getChannelRowActions(
      makeAttemptDetail({ channels: [unexplainedClosedDiffCap] }),
      unexplainedClosedDiffCap,
    );
    assert.deepEqual({ ack: r.acknowledge, mark: r.markOpened }, { ack: true, mark: false });
    r = getChannelRowActions(
      makeAttemptDetail({ channels: [unexplainedClosedWalletInit] }),
      unexplainedClosedWalletInit,
    );
    assert.deepEqual({ ack: r.acknowledge, mark: r.markOpened }, { ack: true, mark: false });

    // Baseline and already acknowledged -> neither
    r = getChannelRowActions(makeAttemptDetail({ channels: [baseline] }), baseline);
    assert.deepEqual({ ack: r.acknowledge, mark: r.markOpened }, { ack: false, mark: false });
    r = getChannelRowActions(makeAttemptDetail({ channels: [acked] }), acked);
    assert.deepEqual({ ack: r.acknowledge, mark: r.markOpened }, { ack: false, mark: false });

    // Other attempt's memo and recorded elsewhere -> Acknowledge only (never Mark opened)
    r = getChannelRowActions(makeAttemptDetail({ channels: [otherMemo] }), otherMemo);
    assert.deepEqual({ ack: r.acknowledge, mark: r.markOpened }, { ack: true, mark: false });
    r = getChannelRowActions(makeAttemptDetail({ channels: [recorded] }), recorded);
    assert.deepEqual({ ack: r.acknowledge, mark: r.markOpened }, { ack: true, mark: false });

    // Missing channel point -> neither
    r = getChannelRowActions(makeAttemptDetail({ channels: [noCp] }), noCp);
    assert.deepEqual({ ack: r.acknowledge, mark: r.markOpened }, { ack: false, mark: false });
  });
});
