import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  ApiError,
  classifyApiError,
  parseRetryAfterHeader,
  responseShapes,
} from "../src/api.ts";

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
    // A reverse proxy can answer 401 or 503 by itself: that says nothing about the session
    // or about lnd.
    const proxy401 = classifyApiError(new ApiError(401, "HTTP_401", "Unexpected answer."));
    assert.equal(proxy401.kind, "other");
    const proxy503 = classifyApiError(new ApiError(503, "HTTP_503", "Unexpected answer."));
    assert.equal(proxy503.kind, "other");
    // Dunder sends UNAUTHORIZED with 401 only: the same code under another status is not it.
    const wrongStatus = classifyApiError(new ApiError(403, "UNAUTHORIZED", "Forbidden."));
    assert.equal(wrongStatus.kind, "other");
    // Likewise a configuration code that arrives under a status Dunder does not send it with.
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
  });

  it("refuses a bare OK and an answer with a field missing or of the wrong type", () => {
    // What a proxy's catch-all could send for any path.
    const bare = { status: "OK" };
    assert.equal(responseShapes.session(bare), false);
    assert.equal(responseShapes.overview(bare), false);
    assert.equal(responseShapes.node(bare), false);
    assert.equal(responseShapes.loginStart(bare), false);
    assert.equal(responseShapes.loginComplete(bare), false);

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
  });
});
