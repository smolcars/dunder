import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { ApiError, classifyApiError, parseRetryAfterHeader } from "../src/api.ts";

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
