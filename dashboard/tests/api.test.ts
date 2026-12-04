import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  ACTING_ADMIN_HEADER,
  ApiError,
  REQUEST_TIMEOUT_MS,
  WRITE_REQUEST_TIMEOUT_MS,
  acknowledgeChannel,
  apiRequest,
  apiWrite,
  classifyApiError,
  getOpenAttemptDetail,
  getRequestDetail,
  hasInFlightWriteForEpoch,
  isRawBaseline,
  markAttemptOpened,
  parseRetryAfterHeader,
  refundRequest,
  removeAdmin,
  responseShapes,
  setChannelOpening,
  setSessionEpochProvider,
  setUnauthorizedHandler,
  subscribeInFlightWrites,
} from "../src/api.ts";
import {
  POSSIBLE_DUPLICATE_SEND_NOTE,
  formatUnknownOutcomeMessage,
  refusalMayFollowRecordedCopy,
} from "../src/writeErrors.ts";

const PUBKEY = "02" + "a".repeat(64);
const ADMIN_PUBKEY = "03" + "b".repeat(64);
const PAY_HASH = "1".repeat(64);
const ATTEMPT_ID = "2".repeat(32);
const CHANNEL_POINT = "c".repeat(64) + ":0";

const SAMPLE_REQUEST = {
  id: 42,
  kind: "receive",
  pubkey: PUBKEY,
  paymentHash: PAY_HASH,
  invoice: "lnbc1...",
  lndAddIndex: 12,
  invoiceAmountMsat: 100_000_000,
  feeMsat: 1_200_000,
  capacitySat: 1_010_000,
  pushSat: 98_800,
  state: "opened",
  amountPaidMsat: 100_000_000,
  channelPoint: CHANNEL_POINT,
  note: null,
  createdAt: 1_731_628_800,
  expiresAt: 1_731_629_400,
  updatedAt: 1_731_628_810,
  settledAt: 1_731_628_805,
  openedAt: 1_731_628_810,
};

const SAMPLE_HTLC = {
  chanId: "17592186044416000001",
  htlcIndex: "0",
  amountMsat: 100_000_000,
  expiryHeight: 850_144,
  resolution: "settled",
  offchain: true,
};

const SAMPLE_ATTEMPT = {
  id: ATTEMPT_ID,
  requestId: 42,
  pubkey: PUBKEY,
  state: "unknown",
  capacitySat: 1_010_000,
  pushSat: 98_800,
  zeroConf: true,
  taproot: true,
  baselineOpenChannelPoints: [CHANNEL_POINT],
  baselineClosedChannelPoints: [],
  channelPoint: null,
  failureKind: "ambiguous",
  error: "lnd RPC OpenChannelSync timed out after 120s",
  createdAt: 1_731_628_805,
  updatedAt: 1_731_628_925,
};

const SAMPLE_ACTION = {
  id: 12,
  adminPubkey: ADMIN_PUBKEY,
  adminName: "Alice",
  action: "refund_request",
  requestId: 42,
  attemptId: null,
  channelPoint: null,
  amountMsat: 5_000_000,
  note: "Returned 5000 sat on-chain txid ...",
  createdAt: 1_731_628_900,
};

describe("API error mapping", () => {
  it("maps 401 UNAUTHORIZED to unauthorized (redirect to login)", () => {
    const action = classifyApiError(new ApiError(401, "UNAUTHORIZED", "Authentication required."));
    assert.equal(action.kind, "unauthorized");
  });

  it("maps 401 INVALID_LOGIN_TOKEN distinctly for login challenge expiry", () => {
    const action = classifyApiError(
      new ApiError(401, "INVALID_LOGIN_TOKEN", "Login token is invalid or expired."),
    );
    assert.equal(action.kind, "invalid_login_token");
  });

  it("maps 429 RATE_LIMITED with Retry-After seconds", () => {
    const withRetry = classifyApiError(
      new ApiError(429, "RATE_LIMITED", "Too many requests.", 17),
    );
    assert.equal(withRetry.kind, "rate_limited");
    if (withRetry.kind === "rate_limited") {
      assert.equal(withRetry.retryAfterSecs, 17);
      assert.match(withRetry.message, /17 seconds/);
    }

    const withoutRetry = classifyApiError(
      new ApiError(429, "RATE_LIMITED", "Too many requests.", null),
    );
    assert.equal(withoutRetry.kind, "rate_limited");
  });

  it("draws no conclusion from a status code that carries no Dunder error code", () => {
    const proxy401 = classifyApiError(new ApiError(401, "HTTP_401", "Unexpected answer."));
    assert.equal(proxy401.kind, "other");
    const proxy503 = classifyApiError(new ApiError(503, "HTTP_503", "Unexpected answer."));
    assert.equal(proxy503.kind, "other");
    const wrongStatus = classifyApiError(new ApiError(403, "UNAUTHORIZED", "Forbidden."));
    assert.equal(wrongStatus.kind, "other");
    const config200 = classifyApiError(new ApiError(200, "HTTPS_REQUIRED", "x"));
    assert.equal(config200.kind, "other");
  });

  it("maps 503 LND_UNAVAILABLE cleanly", () => {
    const action = classifyApiError(
      new ApiError(503, "LND_UNAVAILABLE", "Unable to query node status from lnd."),
    );
    assert.equal(action.kind, "lnd_unavailable");
    assert.match(action.message, /lnd/i);
  });

  it("explains ADMIN_API_DISABLED and HTTPS_REQUIRED for operators", () => {
    const disabled = classifyApiError(
      new ApiError(403, "ADMIN_API_DISABLED", "Admin API is disabled."),
    );
    assert.equal(disabled.kind, "config_error");
    if (disabled.kind === "config_error") {
      assert.equal(disabled.code, "ADMIN_API_DISABLED");
      assert.match(disabled.message, /publicDomain/);
      assert.match(disabled.message, /https:\/\//);
    }

    const httpsReq = classifyApiError(
      new ApiError(403, "HTTPS_REQUIRED", "Admin API requires HTTPS."),
    );
    assert.equal(httpsReq.kind, "config_error");
    if (httpsReq.kind === "config_error") {
      assert.equal(httpsReq.code, "HTTPS_REQUIRED");
      assert.match(httpsReq.message, /trustedProxies/);
      assert.match(httpsReq.message, /X-Forwarded-Proto/);
    }
  });

  it("parses Retry-After integer headers strictly", () => {
    assert.equal(parseRetryAfterHeader("42"), 42);
    assert.equal(parseRetryAfterHeader(" 5 "), 5);
    assert.equal(parseRetryAfterHeader("0"), 0);
    assert.equal(parseRetryAfterHeader(null), null);
    assert.equal(parseRetryAfterHeader("-1"), null);
    assert.equal(parseRetryAfterHeader("abc"), null);
  });
});

describe("success answers must have the fields the page reads", () => {
  const session = {
    status: "OK",
    admin: { pubkey: "02ab", name: "Alice" },
    createdAt: 1,
    lastSeenAt: 2,
    expiresAt: 3,
    idleExpiresAt: 4,
  };
  const overview = {
    status: "OK",
    channelOpeningEnabled: true,
    channelOpeningConfigEnabled: true,
    channelOpeningPaused: false,
    requestsByState: {
      registered: 0,
      settling: 0,
      settled: 0,
      opened: 0,
      cancelled: 0,
      review: 0,
      refunded: 0,
    },
    owed: { count: 0, receivePushSat: 0 },
    reviewCount: 0,
    unknownOpenAttemptCount: 0,
  };
  const node = {
    status: "OK",
    identityPubkey: "02ab",
    alias: "dunder",
    version: "0.21.8",
    blockHeight: 1,
    syncedToChain: true,
    onChainBalance: { confirmedSat: 1, unconfirmedSat: 0, anchorReserveSat: 0 },
  };
  const loginStart = { status: "OK", lnurl: "lnurl1", k1: "ab", token: "cd", expiresInSecs: 300 };

  const requestsList = {
    status: "OK",
    requests: [SAMPLE_REQUEST],
    nextBeforeId: null,
  };

  const requestDetail = {
    status: "OK",
    request: SAMPLE_REQUEST,
    receivedMsat: 100_000_000,
    htlcs: [SAMPLE_HTLC],
    htlcsTruncated: false,
    openAttempts: [SAMPLE_ATTEMPT],
    openAttemptsTruncated: false,
    actions: [SAMPLE_ACTION],
    actionsTruncated: false,
  };

  const openAttemptsList = {
    status: "OK",
    openAttempts: [SAMPLE_ATTEMPT],
    nextCursor: `1731628805:${ATTEMPT_ID}`,
  };

  const openAttemptDetail = {
    status: "OK",
    openAttempt: SAMPLE_ATTEMPT,
    requestId: 42,
    requestState: "settled",
    baselinesParse: true,
    acknowledgedChannels: [
      {
        channelPoint: CHANNEL_POINT,
        adminPubkey: ADMIN_PUBKEY,
        adminName: "Alice",
        note: "Wallet opened this channel itself",
        createdAt: 1_731_628_900,
      },
    ],
    lndAvailable: true,
    error: null,
    verdict: {
      status: "unexpectedOpenChannel",
      channelPoint: CHANNEL_POINT,
      reason: "Open or pending-open channel is not in the attempt's open baseline.",
    },
    channels: [
      {
        channelPoint: CHANNEL_POINT,
        list: "open",
        capacitySat: 50_000,
        initiator: "wallet",
        judgement: "unexplained",
        otherAttemptId: null,
        recordedRequestId: null,
      },
    ],
  };

  const pendingChannels = {
    status: "OK",
    lndAvailable: true,
    error: null,
    totalLimboBalanceSat: 150_000,
    pendingOpenChannels: [
      {
        remoteNodePub: PUBKEY,
        channelPoint: CHANNEL_POINT,
        capacitySat: 1_010_000,
        localBalanceSat: 910_000,
        remoteBalanceSat: 98_800,
        private: true,
        memo: `dunder-payout:${ATTEMPT_ID}`,
        commitFeeSat: 1_200,
        confirmationsUntilActive: 1,
        confirmationHeight: 0,
        fundingExpiryBlocks: 2016,
      },
    ],
    waitingCloseChannels: [
      {
        remoteNodePub: PUBKEY,
        channelPoint: CHANNEL_POINT,
        capacitySat: 500_000,
        localBalanceSat: 400_000,
        remoteBalanceSat: 98_000,
        private: true,
        memo: "",
        limboBalanceSat: 400_000,
        closingTxid: "d".repeat(64),
      },
    ],
    pendingForceClosingChannels: [
      {
        remoteNodePub: PUBKEY,
        channelPoint: CHANNEL_POINT,
        capacitySat: 200_000,
        localBalanceSat: 150_000,
        remoteBalanceSat: 48_000,
        private: true,
        memo: "",
        limboBalanceSat: 150_000,
        closingTxid: "e".repeat(64),
        maturityHeight: 891_600,
        blocksTilMaturity: 144,
        recoveredBalanceSat: 0,
      },
    ],
  };

  const actionsList = {
    status: "OK",
    actions: [SAMPLE_ACTION],
    nextBeforeId: 11,
  };

  const dailyStats = {
    status: "OK",
    days: 2,
    generatedAt: 1_731_672_000,
    daily: [
      {
        dayStartUnix: 1_731_542_400,
        requestsCreated: { receive: 0, purchase: 0 },
        channelsOpened: { receive: 0, purchase: 0 },
      },
      {
        dayStartUnix: 1_731_628_800,
        requestsCreated: { receive: 3, purchase: 1 },
        channelsOpened: { receive: 2, purchase: 1 },
      },
    ],
  };

  it("accepts each endpoint's own answer", () => {
    assert.equal(responseShapes.session(session), true);
    assert.equal(responseShapes.overview(overview), true);
    assert.equal(responseShapes.node(node), true);
    assert.equal(responseShapes.loginStart(loginStart), true);
    assert.equal(responseShapes.loginComplete({ status: "OK", state: "pending" }), true);
    assert.equal(
      responseShapes.loginComplete({ ...session, state: "authenticated" }),
      true,
    );
    assert.equal(responseShapes.requestsList(requestsList), true);
    assert.equal(responseShapes.requestDetail(requestDetail), true);
    assert.equal(responseShapes.openAttemptsList(openAttemptsList), true);
    assert.equal(responseShapes.openAttemptDetail(openAttemptDetail), true);
    assert.equal(responseShapes.pendingChannels(pendingChannels), true);
    assert.equal(responseShapes.actionsList(actionsList), true);
    assert.equal(responseShapes.dailyStats(dailyStats), true);
  });

  it("accepts corrupt raw-string baselines and flags them with isRawBaseline", () => {
    const rawBaselineAttempt = {
      ...SAMPLE_ATTEMPT,
      baselineOpenChannelPoints: "{not-valid-json",
      baselineClosedChannelPoints: "corrupt-closed",
    };
    assert.equal(
      responseShapes.openAttemptsList({
        status: "OK",
        openAttempts: [rawBaselineAttempt],
        nextCursor: null,
      }),
      true,
    );
    assert.equal(
      responseShapes.openAttemptDetail({
        ...openAttemptDetail,
        openAttempt: rawBaselineAttempt,
        baselinesParse: false,
        verdict: {
          status: "corruptBaseline",
          channelPoint: null,
          reason: "Stored channel baselines could not be parsed.",
        },
      }),
      true,
    );
    assert.equal(isRawBaseline("{not-valid-json"), true);
    assert.equal(isRawBaseline([CHANNEL_POINT]), false);
    assert.equal(isRawBaseline([]), false);
  });

  it("accepts degraded lndAvailable=false shapes and enforces null totalLimboBalanceSat", () => {
    assert.equal(
      responseShapes.openAttemptDetail({
        ...openAttemptDetail,
        lndAvailable: false,
        error: "Unable to query wallet channels from lnd.",
        verdict: null,
        channels: [],
      }),
      true,
    );
    assert.equal(
      responseShapes.pendingChannels({
        status: "OK",
        lndAvailable: false,
        error: "Unable to query pending channels from lnd.",
        totalLimboBalanceSat: null,
        pendingOpenChannels: [],
        waitingCloseChannels: [],
        pendingForceClosingChannels: [],
      }),
      true,
    );
    // lndAvailable=false must not carry a numeric 0 limbo balance; lndAvailable=true must carry an integer.
    assert.equal(
      responseShapes.pendingChannels({
        status: "OK",
        lndAvailable: false,
        error: "down",
        totalLimboBalanceSat: 0,
        pendingOpenChannels: [],
        waitingCloseChannels: [],
        pendingForceClosingChannels: [],
      }),
      false,
    );
    assert.equal(
      responseShapes.pendingChannels({
        ...pendingChannels,
        lndAvailable: true,
        totalLimboBalanceSat: null,
      }),
      false,
    );
  });

  it("refuses a bare OK and an answer with a field missing or of the wrong type", () => {
    const bare = { status: "OK" };
    assert.equal(responseShapes.session(bare), false);
    assert.equal(responseShapes.overview(bare), false);
    assert.equal(responseShapes.node(bare), false);
    assert.equal(responseShapes.loginStart(bare), false);
    assert.equal(responseShapes.loginComplete(bare), false);
    assert.equal(responseShapes.requestsList(bare), false);
    assert.equal(responseShapes.requestDetail(bare), false);
    assert.equal(responseShapes.openAttemptsList(bare), false);
    assert.equal(responseShapes.openAttemptDetail(bare), false);
    assert.equal(responseShapes.pendingChannels(bare), false);
    assert.equal(responseShapes.actionsList(bare), false);
    assert.equal(responseShapes.dailyStats(bare), false);

    // Missing fields & wrong types
    assert.equal(responseShapes.session({ ...session, admin: { pubkey: "02ab" } }), false);
    assert.equal(
      responseShapes.overview({
        ...overview,
        requestsByState: { ...overview.requestsByState, review: undefined },
      }),
      false,
    );
    assert.equal(responseShapes.overview({ ...overview, owed: null }), false);
    assert.equal(
      responseShapes.node({ ...node, onChainBalance: { confirmedSat: "1" } }),
      false,
    );
    assert.equal(responseShapes.loginComplete({ status: "OK", state: "authenticated" }), false);

    // chanId / htlcIndex must be unsigned decimal strings, never JS numbers
    assert.equal(
      responseShapes.requestDetail({
        ...requestDetail,
        htlcs: [{ ...SAMPLE_HTLC, chanId: 12345 }],
      }),
      false,
    );
    assert.equal(
      responseShapes.requestDetail({
        ...requestDetail,
        htlcs: [{ ...SAMPLE_HTLC, htlcIndex: "abc" }],
      }),
      false,
    );
    assert.equal(
      responseShapes.requestDetail({ ...requestDetail, receivedMsat: "100000000" }),
      false,
    );
    assert.equal(
      responseShapes.requestDetail({ ...requestDetail, htlcsTruncated: undefined }),
      false,
    );
    assert.equal(
      responseShapes.openAttemptsList({
        ...openAttemptsList,
        openAttempts: [{ ...SAMPLE_ATTEMPT, baselineOpenChannelPoints: [123] }],
      }),
      false,
    );
    assert.equal(
      responseShapes.pendingChannels({
        ...pendingChannels,
        waitingCloseChannels: [{ ...pendingChannels.waitingCloseChannels[0], closingTxid: 99 }],
      }),
      false,
    );
    assert.equal(
      responseShapes.dailyStats({ ...dailyStats, days: 3 }),
      false,
    );
    assert.equal(
      responseShapes.dailyStats({ ...dailyStats, days: 0, daily: [] }),
      false,
    );
    assert.equal(
      responseShapes.dailyStats({
        ...dailyStats,
        daily: [
          dailyStats.daily[0],
          { ...dailyStats.daily[1], requestsCreated: { receive: -1, purchase: 0 } },
        ],
      }),
      false,
    );
    // The page draws the days side by side and marks the last as in progress: a gap, or
    // numbers read on a later day than the last one listed, must not pass.
    assert.equal(
      responseShapes.dailyStats({
        ...dailyStats,
        daily: [
          { ...dailyStats.daily[0], dayStartUnix: 1_731_456_000 },
          dailyStats.daily[1],
        ],
      }),
      false,
    );
    assert.equal(
      responseShapes.dailyStats({ ...dailyStats, generatedAt: 1_731_715_200 }),
      false,
    );
  });

  it("refuses unknown enumeration values everywhere", () => {
    assert.equal(
      responseShapes.requestsList({
        ...requestsList,
        requests: [{ ...SAMPLE_REQUEST, state: "pending_magic" }],
      }),
      false,
    );
    assert.equal(
      responseShapes.requestsList({
        ...requestsList,
        requests: [{ ...SAMPLE_REQUEST, kind: "splice" }],
      }),
      false,
    );
    assert.equal(
      responseShapes.requestDetail({
        ...requestDetail,
        htlcs: [{ ...SAMPLE_HTLC, resolution: "expired" }],
      }),
      false,
    );
    assert.equal(
      responseShapes.openAttemptsList({
        ...openAttemptsList,
        openAttempts: [{ ...SAMPLE_ATTEMPT, state: "retrying" }],
      }),
      false,
    );
    assert.equal(
      responseShapes.openAttemptsList({
        ...openAttemptsList,
        openAttempts: [{ ...SAMPLE_ATTEMPT, failureKind: "timeout" }],
      }),
      false,
    );
    assert.equal(
      responseShapes.openAttemptDetail({
        ...openAttemptDetail,
        requestState: "mystery",
      }),
      false,
    );
    assert.equal(
      responseShapes.openAttemptDetail({
        ...openAttemptDetail,
        verdict: { status: "newVerdict", channelPoint: null, reason: null },
      }),
      false,
    );
    assert.equal(
      responseShapes.openAttemptDetail({
        ...openAttemptDetail,
        channels: [{ ...openAttemptDetail.channels[0], list: "archived" }],
      }),
      false,
    );
    assert.equal(
      responseShapes.openAttemptDetail({
        ...openAttemptDetail,
        channels: [{ ...openAttemptDetail.channels[0], initiator: "peer" }],
      }),
      false,
    );
    assert.equal(
      responseShapes.openAttemptDetail({
        ...openAttemptDetail,
        channels: [{ ...openAttemptDetail.channels[0], judgement: "ignored" }],
      }),
      false,
    );
    assert.equal(
      responseShapes.actionsList({
        ...actionsList,
        actions: [{ ...SAMPLE_ACTION, action: "force_cancel" }],
      }),
      false,
    );
  });
});

describe("write endpoint response shapes", () => {
  const sampleAdmin = { pubkey: ADMIN_PUBKEY, name: "Alice", createdAt: 1_731_628_800 };

  it("accepts documented 200 shapes for every write and admin endpoint", () => {
    assert.equal(
      responseShapes.setChannelOpening({
        status: "OK",
        channelOpeningEnabled: false,
        channelOpeningConfigEnabled: true,
        channelOpeningPaused: true,
        changed: true,
        action: { ...SAMPLE_ACTION, action: "pause_channel_opening", requestId: null, amountMsat: null },
      }),
      true,
    );
    assert.equal(
      responseShapes.setChannelOpening({
        status: "OK",
        channelOpeningEnabled: false,
        channelOpeningConfigEnabled: true,
        channelOpeningPaused: true,
        changed: false,
        action: null,
      }),
      true,
    );
    assert.equal(
      responseShapes.refundRequest({
        status: "OK",
        request: { ...SAMPLE_REQUEST, state: "refunded" },
        receivedMsat: 5_000_000,
        action: SAMPLE_ACTION,
      }),
      true,
    );
    assert.equal(
      responseShapes.returnToSettled({
        status: "OK",
        request: { ...SAMPLE_REQUEST, state: "settled" },
        action: { ...SAMPLE_ACTION, action: "return_to_settled", amountMsat: null },
      }),
      true,
    );
    assert.equal(
      responseShapes.cancelSettling({
        status: "OK",
        request: { ...SAMPLE_REQUEST, state: "cancelled" },
        action: { ...SAMPLE_ACTION, action: "cancel_settling_request", amountMsat: null },
      }),
      true,
    );
    assert.equal(
      responseShapes.acknowledgeChannel({
        status: "OK",
        attemptId: ATTEMPT_ID,
        channelPoint: CHANNEL_POINT,
        changed: true,
        action: {
          ...SAMPLE_ACTION,
          action: "acknowledge_channel",
          attemptId: ATTEMPT_ID,
          channelPoint: CHANNEL_POINT,
          amountMsat: null,
        },
      }),
      true,
    );
    assert.equal(
      responseShapes.acknowledgeChannel({
        status: "OK",
        attemptId: ATTEMPT_ID,
        channelPoint: CHANNEL_POINT,
        changed: false,
        action: null,
      }),
      true,
    );
    assert.equal(
      responseShapes.markAttemptOpened({
        status: "OK",
        openAttempt: { ...SAMPLE_ATTEMPT, state: "opened", channelPoint: CHANNEL_POINT },
        request: { ...SAMPLE_REQUEST, state: "opened", channelPoint: CHANNEL_POINT },
        action: {
          ...SAMPLE_ACTION,
          action: "mark_attempt_opened",
          attemptId: ATTEMPT_ID,
          channelPoint: CHANNEL_POINT,
          amountMsat: null,
        },
      }),
      true,
    );
    assert.equal(responseShapes.adminsList({ status: "OK", admins: [sampleAdmin] }), true);
    assert.equal(responseShapes.addAdmin({ status: "OK", admin: sampleAdmin }), true);
    assert.equal(responseShapes.deleteAdmin({ status: "OK", pubkey: ADMIN_PUBKEY }), true);
  });

  it("refuses malformed write response shapes", () => {
    const bare = { status: "OK" };
    assert.equal(responseShapes.setChannelOpening(bare), false);
    assert.equal(
      responseShapes.setChannelOpening({
        status: "OK",
        channelOpeningEnabled: false,
        channelOpeningConfigEnabled: true,
        channelOpeningPaused: true,
        changed: true,
        action: null,
      }),
      false,
    );
    assert.equal(
      responseShapes.setChannelOpening({
        status: "OK",
        channelOpeningEnabled: false,
        channelOpeningConfigEnabled: true,
        channelOpeningPaused: true,
        changed: false,
        action: SAMPLE_ACTION,
      }),
      false,
    );
    assert.equal(responseShapes.refundRequest(bare), false);
    assert.equal(responseShapes.returnToSettled(bare), false);
    assert.equal(responseShapes.cancelSettling(bare), false);
    assert.equal(responseShapes.acknowledgeChannel(bare), false);
    assert.equal(
      responseShapes.acknowledgeChannel({
        status: "OK",
        attemptId: ATTEMPT_ID,
        channelPoint: CHANNEL_POINT,
        changed: true,
        action: null,
      }),
      false,
    );
    assert.equal(responseShapes.markAttemptOpened(bare), false);
    assert.equal(responseShapes.adminsList(bare), false);
    assert.equal(responseShapes.addAdmin(bare), false);
    assert.equal(responseShapes.deleteAdmin(bare), false);
  });
});

describe("apiWrite outcome classification", () => {
  async function withMockFetch(
    impl: typeof globalThis.fetch,
    fn: () => Promise<void>,
  ): Promise<void> {
    const orig = globalThis.fetch;
    globalThis.fetch = impl;
    try {
      await fn();
    } finally {
      globalThis.fetch = orig;
      setUnauthorizedHandler(null);
      setSessionEpochProvider(null);
    }
  }

  function jsonResponse(status: number, body: unknown): Response {
    return new Response(JSON.stringify(body), {
      status,
      headers: { "Content-Type": "application/json" },
    });
  }

  it("classifies 200 valid shape as done and sends Dunder-Acting-Admin header", async () => {
    let seenHeader: string | null = null;
    await withMockFetch(
      (async (_input: RequestInfo | URL, init?: RequestInit) => {
        const headers = init?.headers as Record<string, string> | undefined;
        seenHeader = headers?.[ACTING_ADMIN_HEADER] ?? null;
        return jsonResponse(200, { status: "OK", pubkey: ADMIN_PUBKEY });
      }) as typeof fetch,
      async () => {
        const out = await apiWrite("/admin/api/admins/" + ADMIN_PUBKEY, responseShapes.deleteAdmin, {
          method: "DELETE",
          body: {},
          actingAdmin: ADMIN_PUBKEY,
        });
        assert.equal(out.kind, "done");
        assert.equal(seenHeader, ADMIN_PUBKEY);
      },
    );
  });

  it("classifies Dunder 400, 403, 404, 409, 413, 415, 429 and 503 LND_UNAVAILABLE as refused", async () => {
    const cases: readonly [number, string, string][] = [
      [400, "INVALID_REQUEST", "Bad body"],
      [400, "ACTING_ADMIN_REQUIRED", "Missing header"],
      [403, "FORBIDDEN", "Origin mismatch"],
      [404, "NOT_FOUND", "Missing"],
      [409, "ACTING_ADMIN_MISMATCH", "Different admin"],
      [409, "LAST_ADMIN", "Cannot remove last admin"],
      [409, "UNKNOWN_FUTURE_CODE", "Something specific from a newer Dunder"],
      [413, "PAYLOAD_TOO_LARGE", "Too large"],
      [415, "UNSUPPORTED_MEDIA_TYPE", "JSON required"],
      [429, "RATE_LIMITED", "Slow down"],
      [503, "LND_UNAVAILABLE", "lnd timed out"],
    ];
    for (const [status, code, reason] of cases) {
      await withMockFetch(
        (async () => jsonResponse(status, { status: "ERROR", code, reason })) as typeof fetch,
        async () => {
          const out = await apiWrite("/admin/api/test", responseShapes.ok, {
            method: "POST",
            body: {},
            actingAdmin: ADMIN_PUBKEY,
          });
          assert.equal(out.kind, "refused", `expected ${status} ${code} to be refused`);
          if (out.kind === "refused") {
            assert.equal(out.httpStatus, status);
            assert.equal(out.code, code);
            assert.equal(out.reason, reason);
            if (code === "UNKNOWN_FUTURE_CODE") {
              assert.equal(out.explanation, null);
            } else {
              assert.equal(typeof out.explanation, "string");
            }
          }
        },
      );
    }
  });

  it("classifies 500, 502, 504, non-Dunder 503, non-JSON, wrong-shape 200, non-200 2xx, and network errors as unknown", async () => {
    const responses: readonly [string, () => Promise<Response>][] = [
      ["202 well-formed body", async () => jsonResponse(202, { status: "OK", pubkey: ADMIN_PUBKEY })],
      ["201 well-formed body", async () => jsonResponse(201, { status: "OK", pubkey: ADMIN_PUBKEY })],
      ["500 Dunder", async () => jsonResponse(500, { status: "ERROR", code: "INTERNAL_ERROR", reason: "boom" })],
      ["504 Dunder", async () => jsonResponse(504, { status: "ERROR", code: "REQUEST_TIMEOUT", reason: "timeout" })],
      ["502 proxy HTML", async () => new Response("<html>Bad Gateway</html>", { status: 502 })],
      ["503 proxy HTML", async () => new Response("Service Unavailable", { status: 503 })],
      [
        "503 non-LND_UNAVAILABLE",
        async () => jsonResponse(503, { status: "ERROR", code: "PRODUCT_DISABLED", reason: "off" }),
      ],
      ["409 non-JSON HTML", async () => new Response("Conflict", { status: 409 })],
      ["200 wrong shape", async () => jsonResponse(200, { status: "OK", unexpected: true })],
      ["200 non-JSON", async () => new Response("OK", { status: 200 })],
      ["network error", async () => Promise.reject(new TypeError("Failed to fetch"))],
      ["abort error", async () => Promise.reject(new DOMException("Aborted", "AbortError"))],
    ];
    for (const [label, fn] of responses) {
      await withMockFetch(fn as typeof fetch, async () => {
        const out = await apiWrite("/admin/api/test", responseShapes.deleteAdmin, {
          method: "POST",
          body: {},
          actingAdmin: ADMIN_PUBKEY,
        });
        assert.equal(out.kind, "unknown", `expected ${label} to be unknown`);
      });
    }
  });

  it("treats a 200 naming a different target or opposite state as unknown", async () => {
    const otherAdmin = "02" + "9".repeat(64);
    const otherAttempt = "9".repeat(32);

    // removeAdmin: 200 naming another admin key -> unknown
    await withMockFetch(
      (async () => jsonResponse(200, { status: "OK", pubkey: otherAdmin })) as typeof fetch,
      async () => {
        const out = await removeAdmin(ADMIN_PUBKEY, ADMIN_PUBKEY);
        assert.equal(out.kind, "unknown");
      },
    );

    // refundRequest: 200 naming a different request id -> unknown
    await withMockFetch(
      (async () =>
        jsonResponse(200, {
          status: "OK",
          request: { ...SAMPLE_REQUEST, id: 99, state: "refunded" },
          receivedMsat: 5_000_000,
          action: { ...SAMPLE_ACTION, requestId: 99, amountMsat: 5_000_000 },
        })) as typeof fetch,
      async () => {
        const out = await refundRequest(42, 5_000_000, "refunded", ADMIN_PUBKEY);
        assert.equal(out.kind, "unknown");
      },
    );

    // acknowledgeChannel: 200 naming a different attempt id -> unknown
    await withMockFetch(
      (async () =>
        jsonResponse(200, {
          status: "OK",
          attemptId: otherAttempt,
          channelPoint: CHANNEL_POINT,
          changed: false,
          action: null,
        })) as typeof fetch,
      async () => {
        const out = await acknowledgeChannel(ATTEMPT_ID, CHANNEL_POINT, "unrelated", ADMIN_PUBKEY, 42);
        assert.equal(out.kind, "unknown");
      },
    );

    // acknowledgeChannel: 200 with changed=true and action.requestId naming another request -> unknown
    await withMockFetch(
      (async () =>
        jsonResponse(200, {
          status: "OK",
          attemptId: ATTEMPT_ID,
          channelPoint: CHANNEL_POINT,
          changed: true,
          action: {
            ...SAMPLE_ACTION,
            action: "acknowledge_channel",
            requestId: 99,
            attemptId: ATTEMPT_ID,
            channelPoint: CHANNEL_POINT,
            amountMsat: null,
          },
        })) as typeof fetch,
      async () => {
        const out = await acknowledgeChannel(ATTEMPT_ID, CHANNEL_POINT, "unrelated", ADMIN_PUBKEY, 42);
        assert.equal(out.kind, "unknown");
      },
    );

    // acknowledgeChannel: 200 with changed=true and matching action.requestId -> done
    await withMockFetch(
      (async () =>
        jsonResponse(200, {
          status: "OK",
          attemptId: ATTEMPT_ID,
          channelPoint: CHANNEL_POINT,
          changed: true,
          action: {
            ...SAMPLE_ACTION,
            action: "acknowledge_channel",
            requestId: 42,
            attemptId: ATTEMPT_ID,
            channelPoint: CHANNEL_POINT,
            amountMsat: null,
          },
        })) as typeof fetch,
      async () => {
        const out = await acknowledgeChannel(ATTEMPT_ID, CHANNEL_POINT, "unrelated", ADMIN_PUBKEY, 42);
        assert.equal(out.kind, "done");
      },
    );

    // markAttemptOpened: 200 naming a different channel point -> unknown
    await withMockFetch(
      (async () =>
        jsonResponse(200, {
          status: "OK",
          openAttempt: { ...SAMPLE_ATTEMPT, state: "opened", channelPoint: "d".repeat(64) + ":0" },
          request: { ...SAMPLE_REQUEST, state: "opened", channelPoint: "d".repeat(64) + ":0" },
          action: {
            ...SAMPLE_ACTION,
            action: "mark_attempt_opened",
            attemptId: ATTEMPT_ID,
            channelPoint: "d".repeat(64) + ":0",
            amountMsat: null,
          },
        })) as typeof fetch,
      async () => {
        const out = await markAttemptOpened(ATTEMPT_ID, CHANNEL_POINT, "opened", ADMIN_PUBKEY, 42);
        assert.equal(out.kind, "unknown");
      },
    );

    // setChannelOpening: 200 returning the opposite paused state -> unknown
    await withMockFetch(
      (async () =>
        jsonResponse(200, {
          status: "OK",
          channelOpeningEnabled: true,
          channelOpeningConfigEnabled: true,
          channelOpeningPaused: false,
          changed: false,
          action: null,
        })) as typeof fetch,
      async () => {
        const out = await setChannelOpening(true, null, ADMIN_PUBKEY);
        assert.equal(out.kind, "unknown");
      },
    );
  });

  it("triggers unauthorized handler with the request's starting session epoch, and treats proxy 401 as unknown", async () => {
    const seenEpochs: number[] = [];
    let currentEpoch = 3;
    await withMockFetch(
      (async () => {
        // Epoch advances while the request is in flight.
        currentEpoch = 4;
        return jsonResponse(401, {
          status: "ERROR",
          code: "UNAUTHORIZED",
          reason: "Authentication required.",
        });
      }) as typeof fetch,
      async () => {
        setSessionEpochProvider(() => currentEpoch);
        setUnauthorizedHandler((reqEpoch) => {
          seenEpochs.push(reqEpoch);
        });
        const out = await apiWrite("/admin/api/test", responseShapes.ok, {
          method: "POST",
          body: {},
          actingAdmin: ADMIN_PUBKEY,
        });
        assert.equal(out.kind, "unauthorized");
        assert.deepEqual(seenEpochs, [3]);

        // Also check reads carry their starting epoch.
        currentEpoch = 7;
        let readFailed = false;
        try {
          await apiRequest("/admin/api/overview", responseShapes.overview, { method: "GET" });
        } catch (err) {
          readFailed = err instanceof ApiError;
        }
        assert.equal(readFailed, true);
        assert.deepEqual(seenEpochs, [3, 7]);
      },
    );

    seenEpochs.length = 0;
    await withMockFetch(
      (async () => new Response("Unauthorized", { status: 401 })) as typeof fetch,
      async () => {
        setUnauthorizedHandler((reqEpoch) => {
          seenEpochs.push(reqEpoch);
        });
        const out = await apiWrite("/admin/api/test", responseShapes.ok, {
          method: "POST",
          body: {},
          actingAdmin: ADMIN_PUBKEY,
        });
        assert.equal(out.kind, "unknown");
        assert.deepEqual(seenEpochs, []);
      },
    );
  });

  it("uses a 50 s write timeout (> 45 s server timeout) and 30 s read timeout, and page-specific unknown messages without promising a completion bound", () => {
    assert.equal(REQUEST_TIMEOUT_MS, 30_000);
    assert.equal(WRITE_REQUEST_TIMEOUT_MS, 50_000);
    assert.ok(WRITE_REQUEST_TIMEOUT_MS > 45_000);

    for (const page of ["overview", "open-attempt", "admins"] as const) {
      const msg = formatUnknownOutcomeMessage(page);
      assert.match(msg, /45 seconds/);
      assert.doesNotMatch(msg, /for up to about 45 seconds/i);
      assert.match(msg, /not recorded/i);
      assert.doesNotMatch(msg, /recorded actions below/i);
    }
    const reqMsg = formatUnknownOutcomeMessage("request");
    assert.match(reqMsg, /45 seconds/);
    assert.doesNotMatch(reqMsg, /for up to about 45 seconds/i);
    assert.match(reqMsg, /recorded actions below/i);
  });

  it("refuses detail GET answers whose record id differs from what was asked for", async () => {
    const otherAttempt = "9".repeat(32);

    async function expectInvalidResponse(fn: () => Promise<unknown>): Promise<void> {
      let caught: unknown = null;
      try {
        await fn();
      } catch (err) {
        caught = err;
      }
      assert.ok(caught instanceof ApiError, "expected ApiError");
      assert.equal(caught.code, "INVALID_RESPONSE");
    }

    // getRequestDetail: asked for #42, server answers #99 -> INVALID_RESPONSE
    await withMockFetch(
      (async () =>
        jsonResponse(200, {
          status: "OK",
          request: { ...SAMPLE_REQUEST, id: 99 },
          receivedMsat: 100_000_000,
          htlcs: [],
          htlcsTruncated: false,
          openAttempts: [],
          openAttemptsTruncated: false,
          actions: [],
          actionsTruncated: false,
        })) as typeof fetch,
      async () => {
        await expectInvalidResponse(() => getRequestDetail(42));
      },
    );

    // getOpenAttemptDetail: asked for ATTEMPT_ID, server answers otherAttempt -> INVALID_RESPONSE
    await withMockFetch(
      (async () =>
        jsonResponse(200, {
          status: "OK",
          openAttempt: { ...SAMPLE_ATTEMPT, id: otherAttempt },
          requestId: 42,
          requestState: "settled",
          baselinesParse: true,
          acknowledgedChannels: [],
          lndAvailable: true,
          error: null,
          verdict: { status: "clean", channelPoint: null, reason: null },
          channels: [],
        })) as typeof fetch,
      async () => {
        await expectInvalidResponse(() => getOpenAttemptDetail(ATTEMPT_ID));
      },
    );

    // getOpenAttemptDetail: matching attempt id, mismatched openAttempt.requestId vs requestId -> INVALID_RESPONSE
    await withMockFetch(
      (async () =>
        jsonResponse(200, {
          status: "OK",
          openAttempt: { ...SAMPLE_ATTEMPT, id: ATTEMPT_ID, requestId: 42 },
          requestId: 99,
          requestState: "settled",
          baselinesParse: true,
          acknowledgedChannels: [],
          lndAvailable: true,
          error: null,
          verdict: { status: "clean", channelPoint: null, reason: null },
          channels: [],
        })) as typeof fetch,
      async () => {
        await expectInvalidResponse(() => getOpenAttemptDetail(ATTEMPT_ID));
      },
    );

    // Matching detail answers succeed.
    await withMockFetch(
      (async () =>
        jsonResponse(200, {
          status: "OK",
          request: { ...SAMPLE_REQUEST, id: 42 },
          receivedMsat: 100_000_000,
          htlcs: [],
          htlcsTruncated: false,
          openAttempts: [],
          openAttemptsTruncated: false,
          actions: [],
          actionsTruncated: false,
        })) as typeof fetch,
      async () => {
        const detail = await getRequestDetail(42);
        assert.equal(detail.request.id, 42);
      },
    );
  });

  it("tracks in-flight writes per session epoch and notifies subscribers", async () => {
    let resolveFetch!: (resp: Response) => void;
    const states: boolean[] = [];
    await withMockFetch(
      (() =>
        new Promise<Response>((resolve) => {
          resolveFetch = resolve;
        })) as typeof fetch,
      async () => {
        setSessionEpochProvider(() => 11);
        const unsubscribe = subscribeInFlightWrites(() => {
          states.push(hasInFlightWriteForEpoch(11));
        });
        assert.equal(hasInFlightWriteForEpoch(11), false);
        const promise = apiWrite("/admin/api/test", responseShapes.ok, {
          method: "POST",
          body: {},
          actingAdmin: ADMIN_PUBKEY,
        });
        assert.equal(hasInFlightWriteForEpoch(11), true);
        assert.equal(hasInFlightWriteForEpoch(12), false);
        resolveFetch(jsonResponse(200, { status: "OK" }));
        const out = await promise;
        assert.equal(out.kind, "done");
        assert.equal(hasInFlightWriteForEpoch(11), false);
        assert.deepEqual(states, [true, false]);
        unsubscribe();
      },
    );
  });

  it("sends exact JSON bodies and Dunder-Acting-Admin for refundRequest and setChannelOpening", async () => {
    const captured: { url: string; method: string; body: string; actingAdmin: string | null }[] =
      [];
    await withMockFetch(
      (async (input: RequestInfo | URL, init?: RequestInit) => {
        const headers = init?.headers as Record<string, string> | undefined;
        captured.push({
          url: String(input),
          method: init?.method ?? "GET",
          body: String(init?.body ?? ""),
          actingAdmin: headers?.[ACTING_ADMIN_HEADER] ?? null,
        });
        if (String(input).endsWith("/refund")) {
          return jsonResponse(200, {
            status: "OK",
            request: { ...SAMPLE_REQUEST, state: "refunded" },
            receivedMsat: 2_000_000_000,
            action: { ...SAMPLE_ACTION, amountMsat: 1_234_567_891 },
          });
        }
        return jsonResponse(200, {
          status: "OK",
          channelOpeningEnabled: false,
          channelOpeningConfigEnabled: true,
          channelOpeningPaused: true,
          changed: true,
          action: {
            ...SAMPLE_ACTION,
            action: "pause_channel_opening",
            requestId: null,
            amountMsat: null,
            note: null,
          },
        });
      }) as typeof fetch,
      async () => {
        const refOut = await refundRequest(42, 1_234_567_891, "paid back", ADMIN_PUBKEY);
        assert.equal(refOut.kind, "done");
        assert.equal(captured[0]?.body, '{"note":"paid back","amountMsat":1234567891}');
        assert.equal(captured[0]?.actingAdmin, ADMIN_PUBKEY);

        const pauseOut = await setChannelOpening(true, null, ADMIN_PUBKEY);
        assert.equal(pauseOut.kind, "done");
        assert.equal(captured[1]?.body, '{"paused":true}');
        assert.equal(captured[1]?.actingAdmin, ADMIN_PUBKEY);
      },
    );
  });

  it("flags 409/404/ADMIN_ALREADY_EXISTS refusals as possibly following a recorded copy, and never 400/403/413/415/429/503/ACTING_ADMIN_MISMATCH", () => {
    assert.match(POSSIBLE_DUPLICATE_SEND_NOTE, /had already been recorded when this request arrived/i);
    // It must not say who recorded it: another admin, the same admin in another tab, the
    // command line and a copy the browser sent again all end in the same refusal.
    assert.doesNotMatch(POSSIBLE_DUPLICATE_SEND_NOTE, /earlier copy|another admin/i);
    assert.equal(refusalMayFollowRecordedCopy({ httpStatus: 409, code: "REQUEST_NOT_REFUNDABLE" }), true);
    assert.equal(refusalMayFollowRecordedCopy({ httpStatus: 409, code: "ADMIN_ALREADY_EXISTS" }), true);
    assert.equal(refusalMayFollowRecordedCopy({ httpStatus: 404, code: "NOT_FOUND" }), true);
    assert.equal(refusalMayFollowRecordedCopy({ httpStatus: 409, code: "ACTING_ADMIN_MISMATCH" }), false);
    assert.equal(refusalMayFollowRecordedCopy({ httpStatus: 409, code: "LAST_ADMIN" }), false);
    assert.equal(refusalMayFollowRecordedCopy({ httpStatus: 400, code: "INVALID_REQUEST" }), false);
    assert.equal(refusalMayFollowRecordedCopy({ httpStatus: 400, code: "ACTING_ADMIN_REQUIRED" }), false);
    assert.equal(refusalMayFollowRecordedCopy({ httpStatus: 403, code: "FORBIDDEN" }), false);
    assert.equal(refusalMayFollowRecordedCopy({ httpStatus: 413, code: "PAYLOAD_TOO_LARGE" }), false);
    assert.equal(refusalMayFollowRecordedCopy({ httpStatus: 415, code: "UNSUPPORTED_MEDIA_TYPE" }), false);
    assert.equal(refusalMayFollowRecordedCopy({ httpStatus: 429, code: "RATE_LIMITED" }), false);
    assert.equal(refusalMayFollowRecordedCopy({ httpStatus: 503, code: "LND_UNAVAILABLE" }), false);
  });
});
