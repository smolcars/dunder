import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  ApiError,
  classifyApiError,
  isRawBaseline,
  parseRetryAfterHeader,
  responseShapes,
} from "../src/api.ts";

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
