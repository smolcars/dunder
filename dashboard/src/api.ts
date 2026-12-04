/**
 * Same-origin HTTP client and typed responses for Dunder's admin API (`docs/admin-api.md`).
 *
 * Every request goes through `apiRequest`, which sends JSON with `Content-Type: application/json`
 * on non-GET methods, turns error responses into `ApiError`, and triggers the unauthorized
 * callback on `401 UNAUTHORIZED`.
 *
 * An error answer need not come from Dunder: a reverse proxy in front of it can answer `401`,
 * `502` or `503` by itself. What such an answer says about the session or about lnd is
 * nothing, so conclusions ("the session is gone", "lnd could not be queried") are drawn only
 * from an answer that has the whole shape of Dunder's error body (`status: "ERROR"`, `code`,
 * `reason`) together with the HTTP status Dunder sends that code with. Any other error
 * answer is reported as not having come from Dunder.
 */

export interface AdminIdentity {
  readonly pubkey: string;
  readonly name: string;
}

export interface LoginStartResponse {
  readonly status: "OK";
  readonly lnurl: string;
  readonly k1: string;
  readonly token: string;
  readonly expiresInSecs: number;
}

export interface LoginCompletePendingResponse {
  readonly status: "OK";
  readonly state: "pending";
}

export interface LoginCompleteAuthenticatedResponse {
  readonly status: "OK";
  readonly state: "authenticated";
  readonly admin: AdminIdentity;
  readonly createdAt: number;
  readonly expiresAt: number;
  readonly idleExpiresAt: number;
}

export type LoginCompleteResponse =
  | LoginCompletePendingResponse
  | LoginCompleteAuthenticatedResponse;

export interface SessionResponse {
  readonly status: "OK";
  readonly admin: AdminIdentity;
  readonly createdAt: number;
  readonly lastSeenAt: number;
  readonly expiresAt: number;
  readonly idleExpiresAt: number;
}

export interface RequestsByState {
  readonly registered: number;
  readonly settling: number;
  readonly settled: number;
  readonly opened: number;
  readonly cancelled: number;
  readonly review: number;
  readonly refunded: number;
}

export interface OwedSummary {
  readonly count: number;
  readonly receivePushSat: number;
}

export interface OverviewResponse {
  readonly status: "OK";
  readonly channelOpeningEnabled: boolean;
  readonly channelOpeningConfigEnabled: boolean;
  readonly channelOpeningPaused: boolean;
  readonly requestsByState: RequestsByState;
  readonly owed: OwedSummary;
  readonly reviewCount: number;
  readonly unknownOpenAttemptCount: number;
}

export interface NodeOnChainBalance {
  readonly confirmedSat: number;
  readonly unconfirmedSat: number;
  readonly anchorReserveSat: number;
}

export interface NodeResponse {
  readonly status: "OK";
  readonly identityPubkey: string;
  readonly alias: string;
  readonly version: string;
  readonly blockHeight: number;
  readonly syncedToChain: boolean;
  readonly onChainBalance: NodeOnChainBalance;
}

export interface OkResponse {
  readonly status: "OK";
}

export class ApiError extends Error {
  readonly httpStatus: number;
  readonly code: string;
  readonly reason: string;
  readonly retryAfterSecs: number | null;

  constructor(
    httpStatus: number,
    code: string,
    reason: string,
    retryAfterSecs: number | null = null,
  ) {
    super(reason);
    this.name = "ApiError";
    this.httpStatus = httpStatus;
    this.code = code;
    this.reason = reason;
    this.retryAfterSecs = retryAfterSecs;
  }
}

export type ApiErrorAction =
  | {
      readonly kind: "unauthorized";
      readonly message: string;
    }
  | {
      readonly kind: "invalid_login_token";
      readonly message: string;
    }
  | {
      readonly kind: "rate_limited";
      readonly retryAfterSecs: number | null;
      readonly message: string;
    }
  | {
      readonly kind: "lnd_unavailable";
      readonly message: string;
    }
  | {
      readonly kind: "config_error";
      readonly code: "ADMIN_API_DISABLED" | "HTTPS_REQUIRED";
      readonly title: string;
      readonly message: string;
    }
  | {
      readonly kind: "other";
      readonly message: string;
    };

/**
 * Pure mapping from an `ApiError` to the action and operator-facing explanation the UI
 * should present.
 */
export function classifyApiError(error: ApiError): ApiErrorAction {
  if (error.httpStatus === 401 && error.code === "INVALID_LOGIN_TOKEN") {
    return {
      kind: "invalid_login_token",
      message: "This login challenge expired or Dunder restarted. Start a new login.",
    };
  }

  if (error.httpStatus === 401 && error.code === "UNAUTHORIZED") {
    return {
      kind: "unauthorized",
      message: "Your session has expired or was revoked. Log in again.",
    };
  }

  if (error.httpStatus === 429 || error.code === "RATE_LIMITED") {
    const secs = error.retryAfterSecs;
    const message =
      secs !== null && secs > 0
        ? `Too many requests. Try again in ${secs} ${secs === 1 ? "second" : "seconds"}.`
        : "Too many requests. Wait a moment and try again.";
    return {
      kind: "rate_limited",
      retryAfterSecs: secs,
      message,
    };
  }

  if (error.code === "ADMIN_API_DISABLED") {
    return {
      kind: "config_error",
      code: "ADMIN_API_DISABLED",
      title: "Admin API is disabled",
      message:
        "Dunder's publicDomain setting does not use https://. Set publicDomain to an https:// URL in Dunder's config file and restart Dunder.",
    };
  }

  if (error.code === "HTTPS_REQUIRED") {
    return {
      kind: "config_error",
      code: "HTTPS_REQUIRED",
      title: "HTTPS via trusted proxy required",
      message:
        "Dunder refused this request because it did not arrive over HTTPS through a trusted proxy. Put Dunder behind a TLS-terminating reverse proxy listed in limits.trustedProxies that sets X-Forwarded-Proto: https.",
    };
  }

  if (error.httpStatus === 503 && error.code === "LND_UNAVAILABLE") {
    return {
      kind: "lnd_unavailable",
      message: error.reason || "Dunder could not query lnd.",
    };
  }

  return {
    kind: "other",
    message: error.reason || `Request failed (HTTP ${error.httpStatus}).`,
  };
}

/** Text for an answer that does not have the shape of any answer Dunder sends. */
function notFromDunder(response: Response): string {
  const statusLine = response.statusText
    ? `HTTP ${response.status} ${response.statusText}`
    : `HTTP ${response.status}`;
  return `Unexpected answer (${statusLine}); it did not come from Dunder.`;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function parseRetryAfterHeader(raw: string | null): number | null {
  if (raw === null) {
    return null;
  }
  const trimmed = raw.trim();
  if (!/^\d+$/.test(trimmed)) {
    return null;
  }
  const parsed = Number.parseInt(trimmed, 10);
  return Number.isSafeInteger(parsed) ? parsed : null;
}

let unauthorizedHandler: (() => void) | null = null;

export function setUnauthorizedHandler(handler: (() => void) | null): void {
  unauthorizedHandler = handler;
}

export interface ApiRequestOptions {
  readonly method?: "GET" | "POST" | "DELETE";
  readonly body?: Record<string, unknown>;
  readonly signal?: AbortSignal;
  /** Set false when probing session state on startup so it doesn't recursively notify. */
  readonly notifyUnauthorized?: boolean;
}

export async function apiRequest<T>(
  path: string,
  options: ApiRequestOptions = {},
): Promise<T> {
  const method = options.method ?? "GET";
  const init: RequestInit = {
    method,
    credentials: "same-origin",
    cache: "no-store",
    signal: options.signal,
  };
  if (method !== "GET") {
    init.headers = { "Content-Type": "application/json" };
    init.body = JSON.stringify(options.body ?? {});
  }

  let response: Response;
  try {
    response = await fetch(path, init);
  } catch (err) {
    if (err instanceof DOMException && err.name === "AbortError") {
      throw err;
    }
    throw new ApiError(0, "NETWORK_ERROR", "Could not reach Dunder. Check your connection.");
  }

  const retryAfterSecs = parseRetryAfterHeader(response.headers.get("Retry-After"));
  let parsed: unknown = null;
  const text = await response.text();
  if (text.length > 0) {
    try {
      parsed = JSON.parse(text) as unknown;
    } catch {
      parsed = null;
    }
  }

  if (!response.ok || (isRecord(parsed) && parsed["status"] === "ERROR")) {
    // Dunder's error body always has all three fields. A body with only some of them
    // (a proxy's own JSON error, say) is not taken for one.
    const dunderError =
      isRecord(parsed) &&
      parsed["status"] === "ERROR" &&
      typeof parsed["code"] === "string" &&
      typeof parsed["reason"] === "string"
        ? { code: parsed["code"], reason: parsed["reason"] }
        : null;
    const code = dunderError !== null ? dunderError.code : `HTTP_${response.status}`;
    const reason =
      dunderError !== null ? dunderError.reason : notFromDunder(response);
    const error = new ApiError(response.status, code, reason, retryAfterSecs);
    if (
      response.status === 401 &&
      code === "UNAUTHORIZED" &&
      options.notifyUnauthorized !== false &&
      unauthorizedHandler !== null
    ) {
      unauthorizedHandler();
    }
    throw error;
  }

  if (!isRecord(parsed) || parsed["status"] !== "OK") {
    throw new ApiError(
      response.status,
      "INVALID_RESPONSE",
      notFromDunder(response),
    );
  }

  return parsed as T;
}

export function startLogin(signal?: AbortSignal): Promise<LoginStartResponse> {
  return apiRequest<LoginStartResponse>("/admin/api/login/start", {
    method: "POST",
    body: {},
    signal,
    notifyUnauthorized: false,
  });
}

export function completeLogin(
  token: string,
  k1: string,
  signal?: AbortSignal,
): Promise<LoginCompleteResponse> {
  return apiRequest<LoginCompleteResponse>("/admin/api/login/complete", {
    method: "POST",
    body: { token, k1 },
    signal,
    notifyUnauthorized: false,
  });
}

export function logout(signal?: AbortSignal): Promise<OkResponse> {
  return apiRequest<OkResponse>("/admin/api/logout", {
    method: "POST",
    body: {},
    signal,
    notifyUnauthorized: false,
  });
}

export function getSession(
  signal?: AbortSignal,
  notifyUnauthorized = true,
): Promise<SessionResponse> {
  return apiRequest<SessionResponse>("/admin/api/session", {
    method: "GET",
    signal,
    notifyUnauthorized,
  });
}

export function getOverview(signal?: AbortSignal): Promise<OverviewResponse> {
  return apiRequest<OverviewResponse>("/admin/api/overview", {
    method: "GET",
    signal,
  });
}

export function getNode(signal?: AbortSignal): Promise<NodeResponse> {
  return apiRequest<NodeResponse>("/admin/api/node", {
    method: "GET",
    signal,
  });
}
