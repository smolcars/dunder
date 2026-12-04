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
 * answer is reported as not having come from Dunder. A success answer is handed to the page
 * only if it has the fields its endpoint returns (`responseShapes`): the views read those
 * fields without checking again.
 *
 * Unknown enumeration values are refused as `INVALID_RESPONSE` ("not understood") everywhere,
 * rather than rendered as raw strings, so an operator never makes a money-affecting decision
 * from a state, judgement, or verdict that this dashboard build does not understand.
 */

export const REQUEST_KINDS = ["receive", "purchase"] as const;
export type RequestKind = (typeof REQUEST_KINDS)[number];

export const REQUEST_STATES = [
  "registered",
  "settling",
  "settled",
  "opened",
  "cancelled",
  "review",
  "refunded",
] as const;
export type RequestState = (typeof REQUEST_STATES)[number];

export const HTLC_RESOLUTIONS = ["pending", "settled", "failed"] as const;
export type HtlcResolution = (typeof HTLC_RESOLUTIONS)[number];

export const OPEN_ATTEMPT_STATES = [
  "reserved",
  "sent",
  "unknown",
  "opened",
  "cancelled",
] as const;
export type OpenAttemptState = (typeof OPEN_ATTEMPT_STATES)[number];

export const FAILURE_KINDS = ["rejected", "ambiguous"] as const;
export type FailureKind = (typeof FAILURE_KINDS)[number];

export const OBSERVED_CHANNEL_LISTS = [
  "open",
  "pendingOpen",
  "closing",
  "closed",
] as const;
export type ObservedChannelList = (typeof OBSERVED_CHANNEL_LISTS)[number];

export const CHANNEL_INITIATORS = ["dunder", "wallet", "unknown"] as const;
export type ChannelInitiator = (typeof CHANNEL_INITIATORS)[number];

export const CHANNEL_JUDGEMENTS = [
  "attemptMemo",
  "otherAttemptMemo",
  "baseline",
  "acknowledged",
  "recordedElsewhere",
  "unexplained",
] as const;
export type ChannelJudgement = (typeof CHANNEL_JUDGEMENTS)[number];

export const VERDICT_STATUSES = [
  "clean",
  "matchingMemo",
  "matchingMemoInClosingChannel",
  "corruptBaseline",
  "unidentifiedPeerChannel",
  "unexpectedOpenChannel",
  "unexpectedClosedChannel",
] as const;
export type VerdictStatus = (typeof VERDICT_STATUSES)[number];

export const ADMIN_ACTION_KINDS = [
  "pause_channel_opening",
  "resume_channel_opening",
  "refund_request",
  "return_to_settled",
  "acknowledge_channel",
  "mark_attempt_opened",
  "cancel_settling_request",
] as const;
export type AdminActionKind = (typeof ADMIN_ACTION_KINDS)[number];

export type BaselinePoints = readonly string[] | string;

export function isRawBaseline(value: BaselinePoints): value is string {
  return typeof value === "string";
}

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

export interface AdminRequest {
  readonly id: number;
  readonly kind: RequestKind;
  readonly pubkey: string;
  readonly paymentHash: string;
  readonly invoice: string | null;
  readonly lndAddIndex: number | null;
  readonly invoiceAmountMsat: number;
  readonly feeMsat: number;
  readonly capacitySat: number;
  readonly pushSat: number;
  readonly state: RequestState;
  readonly amountPaidMsat: number | null;
  readonly channelPoint: string | null;
  readonly note: string | null;
  readonly createdAt: number;
  readonly expiresAt: number;
  readonly updatedAt: number;
  readonly settledAt: number | null;
  readonly openedAt: number | null;
}

export interface AdminHtlc {
  /** Unsigned 64-bit decimal string (never converted to a JS number). */
  readonly chanId: string;
  /** Unsigned 64-bit decimal string (never converted to a JS number). */
  readonly htlcIndex: string;
  readonly amountMsat: number;
  readonly expiryHeight: number;
  readonly resolution: HtlcResolution;
  /** `null` while pending, `true` in channel, `false` on-chain. */
  readonly offchain: boolean | null;
}

export interface AdminOpenAttempt {
  readonly id: string;
  readonly requestId: number;
  readonly pubkey: string;
  readonly state: OpenAttemptState;
  readonly capacitySat: number;
  readonly pushSat: number;
  readonly zeroConf: boolean;
  readonly taproot: boolean;
  readonly baselineOpenChannelPoints: BaselinePoints;
  readonly baselineClosedChannelPoints: BaselinePoints;
  readonly channelPoint: string | null;
  readonly failureKind: FailureKind | null;
  readonly error: string | null;
  readonly createdAt: number;
  readonly updatedAt: number;
}

export interface AdminAction {
  readonly id: number;
  readonly adminPubkey: string;
  readonly adminName: string;
  readonly action: AdminActionKind;
  readonly requestId: number | null;
  readonly attemptId: string | null;
  readonly channelPoint: string | null;
  readonly amountMsat: number | null;
  readonly note: string | null;
  readonly createdAt: number;
}

export interface RequestsListResponse {
  readonly status: "OK";
  readonly requests: readonly AdminRequest[];
  readonly nextBeforeId: number | null;
}

export interface RequestDetailResponse {
  readonly status: "OK";
  readonly request: AdminRequest;
  readonly receivedMsat: number;
  readonly htlcs: readonly AdminHtlc[];
  readonly htlcsTruncated: boolean;
  readonly openAttempts: readonly AdminOpenAttempt[];
  readonly openAttemptsTruncated: boolean;
  readonly actions: readonly AdminAction[];
  readonly actionsTruncated: boolean;
}

export interface OpenAttemptsListResponse {
  readonly status: "OK";
  readonly openAttempts: readonly AdminOpenAttempt[];
  readonly nextCursor: string | null;
}

export interface AcknowledgedChannel {
  readonly channelPoint: string;
  readonly adminPubkey: string;
  readonly adminName: string;
  readonly note: string;
  readonly createdAt: number;
}

export interface ChannelListVerdict {
  readonly status: VerdictStatus;
  readonly channelPoint: string | null;
  readonly reason: string | null;
}

export interface ObservedChannelJudgement {
  readonly channelPoint: string | null;
  readonly list: ObservedChannelList;
  readonly capacitySat: number;
  readonly initiator: ChannelInitiator;
  readonly judgement: ChannelJudgement;
  readonly otherAttemptId: string | null;
  readonly recordedRequestId: number | null;
}

export interface OpenAttemptDetailResponse {
  readonly status: "OK";
  readonly openAttempt: AdminOpenAttempt;
  readonly requestId: number;
  readonly requestState: RequestState;
  readonly baselinesParse: boolean;
  readonly acknowledgedChannels: readonly AcknowledgedChannel[];
  readonly lndAvailable: boolean;
  readonly error: string | null;
  readonly verdict: ChannelListVerdict | null;
  readonly channels: readonly ObservedChannelJudgement[];
}

export interface PendingOpenChannel {
  readonly remoteNodePub: string;
  readonly channelPoint: string;
  readonly capacitySat: number;
  readonly localBalanceSat: number;
  readonly remoteBalanceSat: number;
  readonly private: boolean;
  readonly memo: string;
  readonly commitFeeSat: number;
  readonly confirmationsUntilActive: number;
  readonly confirmationHeight: number;
  readonly fundingExpiryBlocks: number;
}

export interface WaitingCloseChannel {
  readonly remoteNodePub: string;
  readonly channelPoint: string;
  readonly capacitySat: number;
  readonly localBalanceSat: number;
  readonly remoteBalanceSat: number;
  readonly private: boolean;
  readonly memo: string;
  readonly limboBalanceSat: number;
  readonly closingTxid: string;
}

export interface PendingForceClosingChannel {
  readonly remoteNodePub: string;
  readonly channelPoint: string;
  readonly capacitySat: number;
  readonly localBalanceSat: number;
  readonly remoteBalanceSat: number;
  readonly private: boolean;
  readonly memo: string;
  readonly limboBalanceSat: number;
  readonly closingTxid: string;
  readonly maturityHeight: number;
  readonly blocksTilMaturity: number;
  readonly recoveredBalanceSat: number;
}

export interface PendingChannelsResponse {
  readonly status: "OK";
  readonly lndAvailable: boolean;
  readonly error: string | null;
  readonly totalLimboBalanceSat: number | null;
  readonly pendingOpenChannels: readonly PendingOpenChannel[];
  readonly waitingCloseChannels: readonly WaitingCloseChannel[];
  readonly pendingForceClosingChannels: readonly PendingForceClosingChannel[];
}

export interface ActionsListResponse {
  readonly status: "OK";
  readonly actions: readonly AdminAction[];
  readonly nextBeforeId: number | null;
}

export interface DailyKindCounts {
  readonly receive: number;
  readonly purchase: number;
}

export interface DailyStatsDay {
  readonly dayStartUnix: number;
  readonly requestsCreated: DailyKindCounts;
  readonly channelsOpened: DailyKindCounts;
}

export interface DailyStatsResponse {
  readonly status: "OK";
  readonly days: number;
  readonly generatedAt: number;
  readonly daily: readonly DailyStatsDay[];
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

  if (error.httpStatus === 403 && error.code === "ADMIN_API_DISABLED") {
    return {
      kind: "config_error",
      code: "ADMIN_API_DISABLED",
      title: "Admin API is disabled",
      message:
        "Dunder's publicDomain setting does not use https://. Set publicDomain to an https:// URL in Dunder's config file and restart Dunder.",
    };
  }

  if (error.httpStatus === 403 && error.code === "HTTPS_REQUIRED") {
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

/**
 * How long one request may take, answer body included. Dunder itself answers a slow lnd
 * with `503` after 20 seconds, so a request still open after this is stuck somewhere.
 */
export const REQUEST_TIMEOUT_MS = 30_000;

type Body = Record<string, unknown>;

function isStr(value: unknown): value is string {
  return typeof value === "string";
}

function isOptStr(value: unknown): boolean {
  return value === null || typeof value === "string";
}

function isNum(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

function isInt(value: unknown): value is number {
  return typeof value === "number" && Number.isInteger(value);
}

function isNonNegInt(value: unknown): value is number {
  return isInt(value) && value >= 0;
}

function isOptInt(value: unknown): boolean {
  return value === null || isInt(value);
}

function isBool(value: unknown): value is boolean {
  return typeof value === "boolean";
}

function isOptBool(value: unknown): boolean {
  return value === null || typeof value === "boolean";
}

function isUnsignedDecimalString(value: unknown): boolean {
  return typeof value === "string" && /^\d+$/.test(value);
}

function isOneOf<T extends string>(allowed: readonly T[], value: unknown): value is T {
  return typeof value === "string" && (allowed as readonly string[]).includes(value);
}

function isArrayOf(value: unknown, check: (item: unknown) => boolean): boolean {
  return Array.isArray(value) && value.every(check);
}

function isAdminIdentity(value: unknown): boolean {
  return isRecord(value) && isStr(value["pubkey"]) && isStr(value["name"]);
}

function isBaselinePoints(value: unknown): boolean {
  return isStr(value) || isArrayOf(value, isStr);
}

function isAdminRequest(value: unknown): boolean {
  return (
    isRecord(value) &&
    isInt(value["id"]) &&
    value["id"] >= 1 &&
    isOneOf(REQUEST_KINDS, value["kind"]) &&
    isStr(value["pubkey"]) &&
    isStr(value["paymentHash"]) &&
    isOptStr(value["invoice"]) &&
    isOptInt(value["lndAddIndex"]) &&
    isInt(value["invoiceAmountMsat"]) &&
    isInt(value["feeMsat"]) &&
    isInt(value["capacitySat"]) &&
    isInt(value["pushSat"]) &&
    isOneOf(REQUEST_STATES, value["state"]) &&
    isOptInt(value["amountPaidMsat"]) &&
    isOptStr(value["channelPoint"]) &&
    isOptStr(value["note"]) &&
    isInt(value["createdAt"]) &&
    isInt(value["expiresAt"]) &&
    isInt(value["updatedAt"]) &&
    isOptInt(value["settledAt"]) &&
    isOptInt(value["openedAt"])
  );
}

function isAdminHtlc(value: unknown): boolean {
  return (
    isRecord(value) &&
    isUnsignedDecimalString(value["chanId"]) &&
    isUnsignedDecimalString(value["htlcIndex"]) &&
    isInt(value["amountMsat"]) &&
    isNonNegInt(value["expiryHeight"]) &&
    isOneOf(HTLC_RESOLUTIONS, value["resolution"]) &&
    isOptBool(value["offchain"])
  );
}

function isAdminOpenAttempt(value: unknown): boolean {
  return (
    isRecord(value) &&
    isStr(value["id"]) &&
    isInt(value["requestId"]) &&
    value["requestId"] >= 1 &&
    isStr(value["pubkey"]) &&
    isOneOf(OPEN_ATTEMPT_STATES, value["state"]) &&
    isInt(value["capacitySat"]) &&
    isInt(value["pushSat"]) &&
    isBool(value["zeroConf"]) &&
    isBool(value["taproot"]) &&
    isBaselinePoints(value["baselineOpenChannelPoints"]) &&
    isBaselinePoints(value["baselineClosedChannelPoints"]) &&
    isOptStr(value["channelPoint"]) &&
    (value["failureKind"] === null || isOneOf(FAILURE_KINDS, value["failureKind"])) &&
    isOptStr(value["error"]) &&
    isInt(value["createdAt"]) &&
    isInt(value["updatedAt"])
  );
}

function isAdminAction(value: unknown): boolean {
  return (
    isRecord(value) &&
    isInt(value["id"]) &&
    value["id"] >= 1 &&
    isStr(value["adminPubkey"]) &&
    isStr(value["adminName"]) &&
    isOneOf(ADMIN_ACTION_KINDS, value["action"]) &&
    isOptInt(value["requestId"]) &&
    isOptStr(value["attemptId"]) &&
    isOptStr(value["channelPoint"]) &&
    isOptInt(value["amountMsat"]) &&
    isOptStr(value["note"]) &&
    isInt(value["createdAt"])
  );
}

function isAcknowledgedChannel(value: unknown): boolean {
  return (
    isRecord(value) &&
    isStr(value["channelPoint"]) &&
    isStr(value["adminPubkey"]) &&
    isStr(value["adminName"]) &&
    isStr(value["note"]) &&
    isInt(value["createdAt"])
  );
}

function isChannelListVerdict(value: unknown): boolean {
  return (
    isRecord(value) &&
    isOneOf(VERDICT_STATUSES, value["status"]) &&
    isOptStr(value["channelPoint"]) &&
    isOptStr(value["reason"])
  );
}

function isObservedChannelJudgement(value: unknown): boolean {
  return (
    isRecord(value) &&
    isOptStr(value["channelPoint"]) &&
    isOneOf(OBSERVED_CHANNEL_LISTS, value["list"]) &&
    isInt(value["capacitySat"]) &&
    isOneOf(CHANNEL_INITIATORS, value["initiator"]) &&
    isOneOf(CHANNEL_JUDGEMENTS, value["judgement"]) &&
    isOptStr(value["otherAttemptId"]) &&
    isOptInt(value["recordedRequestId"])
  );
}

function isPendingChannelBase(value: Record<string, unknown>): boolean {
  return (
    isStr(value["remoteNodePub"]) &&
    isStr(value["channelPoint"]) &&
    isInt(value["capacitySat"]) &&
    isInt(value["localBalanceSat"]) &&
    isInt(value["remoteBalanceSat"]) &&
    isBool(value["private"]) &&
    isStr(value["memo"])
  );
}

function isPendingOpenChannel(value: unknown): boolean {
  return (
    isRecord(value) &&
    isPendingChannelBase(value) &&
    isInt(value["commitFeeSat"]) &&
    isInt(value["confirmationsUntilActive"]) &&
    isInt(value["confirmationHeight"]) &&
    isInt(value["fundingExpiryBlocks"])
  );
}

function isWaitingCloseChannel(value: unknown): boolean {
  return (
    isRecord(value) &&
    isPendingChannelBase(value) &&
    isInt(value["limboBalanceSat"]) &&
    isStr(value["closingTxid"])
  );
}

function isPendingForceClosingChannel(value: unknown): boolean {
  return (
    isRecord(value) &&
    isPendingChannelBase(value) &&
    isInt(value["limboBalanceSat"]) &&
    isStr(value["closingTxid"]) &&
    isInt(value["maturityHeight"]) &&
    isInt(value["blocksTilMaturity"]) &&
    isInt(value["recoveredBalanceSat"])
  );
}

function isDailyKindCounts(value: unknown): boolean {
  return isRecord(value) && isNonNegInt(value["receive"]) && isNonNegInt(value["purchase"]);
}

/**
 * The statistics page marks the last day as the one in progress and draws the days side by
 * side: that is only true of `days` consecutive UTC days, oldest first, the last of which
 * holds the moment the numbers were read.
 */
function isConsecutiveUtcDaysEndingAt(
  daily: readonly { readonly dayStartUnix: number }[],
  days: number,
  generatedAt: number,
): boolean {
  const first = daily[0];
  const last = daily[daily.length - 1];
  return (
    daily.length === days &&
    first !== undefined &&
    last !== undefined &&
    daily.every(
      (day, index) =>
        day.dayStartUnix % 86_400 === 0 && day.dayStartUnix === first.dayStartUnix + index * 86_400,
    ) &&
    generatedAt >= last.dayStartUnix &&
    generatedAt < last.dayStartUnix + 86_400
  );
}

function isDailyStatsDay(value: unknown): boolean {
  return (
    isRecord(value) &&
    isInt(value["dayStartUnix"]) &&
    isDailyKindCounts(value["requestsCreated"]) &&
    isDailyKindCounts(value["channelsOpened"])
  );
}

/**
 * For each endpoint the page uses: does a `status: "OK"` body have the fields the page
 * reads? A body without them is not that endpoint's answer (something in front of Dunder
 * answered, or this dashboard build does not match the running Dunder), and showing it
 * would break the view that reads it.
 */
export const responseShapes = {
  ok: (_body: Body): boolean => true,
  loginStart: (body: Body): boolean =>
    isStr(body["lnurl"]) &&
    isStr(body["k1"]) &&
    isStr(body["token"]) &&
    isNum(body["expiresInSecs"]),
  loginComplete: (body: Body): boolean =>
    body["state"] === "pending" ||
    (body["state"] === "authenticated" &&
      isAdminIdentity(body["admin"]) &&
      isNum(body["createdAt"]) &&
      isNum(body["expiresAt"]) &&
      isNum(body["idleExpiresAt"])),
  session: (body: Body): boolean =>
    isAdminIdentity(body["admin"]) &&
    isNum(body["createdAt"]) &&
    isNum(body["lastSeenAt"]) &&
    isNum(body["expiresAt"]) &&
    isNum(body["idleExpiresAt"]),
  overview: (body: Body): boolean => {
    const states = body["requestsByState"];
    const owed = body["owed"];
    return (
      isBool(body["channelOpeningEnabled"]) &&
      isBool(body["channelOpeningConfigEnabled"]) &&
      isBool(body["channelOpeningPaused"]) &&
      isRecord(states) &&
      REQUEST_STATES.every((state) => isNum(states[state])) &&
      isRecord(owed) &&
      isNum(owed["count"]) &&
      isNum(owed["receivePushSat"]) &&
      isNum(body["reviewCount"]) &&
      isNum(body["unknownOpenAttemptCount"])
    );
  },
  node: (body: Body): boolean => {
    const balance = body["onChainBalance"];
    return (
      isStr(body["identityPubkey"]) &&
      isStr(body["alias"]) &&
      isStr(body["version"]) &&
      isNum(body["blockHeight"]) &&
      isBool(body["syncedToChain"]) &&
      isRecord(balance) &&
      isNum(balance["confirmedSat"]) &&
      isNum(balance["unconfirmedSat"]) &&
      isNum(balance["anchorReserveSat"])
    );
  },
  requestsList: (body: Body): boolean =>
    isArrayOf(body["requests"], isAdminRequest) &&
    (body["nextBeforeId"] === null || (isInt(body["nextBeforeId"]) && body["nextBeforeId"] >= 1)),
  requestDetail: (body: Body): boolean =>
    isAdminRequest(body["request"]) &&
    isInt(body["receivedMsat"]) &&
    isArrayOf(body["htlcs"], isAdminHtlc) &&
    isBool(body["htlcsTruncated"]) &&
    isArrayOf(body["openAttempts"], isAdminOpenAttempt) &&
    isBool(body["openAttemptsTruncated"]) &&
    isArrayOf(body["actions"], isAdminAction) &&
    isBool(body["actionsTruncated"]),
  openAttemptsList: (body: Body): boolean =>
    isArrayOf(body["openAttempts"], isAdminOpenAttempt) && isOptStr(body["nextCursor"]),
  openAttemptDetail: (body: Body): boolean =>
    isAdminOpenAttempt(body["openAttempt"]) &&
    isInt(body["requestId"]) &&
    body["requestId"] >= 1 &&
    isOneOf(REQUEST_STATES, body["requestState"]) &&
    isBool(body["baselinesParse"]) &&
    isArrayOf(body["acknowledgedChannels"], isAcknowledgedChannel) &&
    isBool(body["lndAvailable"]) &&
    isOptStr(body["error"]) &&
    (body["verdict"] === null || isChannelListVerdict(body["verdict"])) &&
    isArrayOf(body["channels"], isObservedChannelJudgement),
  pendingChannels: (body: Body): boolean =>
    isBool(body["lndAvailable"]) &&
    isOptStr(body["error"]) &&
    (body["lndAvailable"]
      ? isInt(body["totalLimboBalanceSat"])
      : body["totalLimboBalanceSat"] === null) &&
    isArrayOf(body["pendingOpenChannels"], isPendingOpenChannel) &&
    isArrayOf(body["waitingCloseChannels"], isWaitingCloseChannel) &&
    isArrayOf(body["pendingForceClosingChannels"], isPendingForceClosingChannel),
  actionsList: (body: Body): boolean =>
    isArrayOf(body["actions"], isAdminAction) &&
    (body["nextBeforeId"] === null || (isInt(body["nextBeforeId"]) && body["nextBeforeId"] >= 1)),
  dailyStats: (body: Body): boolean =>
    isInt(body["days"]) &&
    body["days"] >= 1 &&
    body["days"] <= 90 &&
    isInt(body["generatedAt"]) &&
    isArrayOf(body["daily"], isDailyStatsDay) &&
    isConsecutiveUtcDaysEndingAt(
      body["daily"] as readonly { readonly dayStartUnix: number }[],
      body["days"],
      body["generatedAt"],
    ),
} as const;

function isAbort(err: unknown): boolean {
  return err instanceof DOMException && err.name === "AbortError";
}

export async function apiRequest<T>(
  path: string,
  hasShape: (body: Body) => boolean,
  options: ApiRequestOptions = {},
): Promise<T> {
  const method = options.method ?? "GET";

  // The request's own deadline, joined with the caller's signal.
  const controller = new AbortController();
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, REQUEST_TIMEOUT_MS);
  const callerSignal = options.signal;
  const onCallerAbort = (): void => controller.abort();
  if (callerSignal !== undefined) {
    if (callerSignal.aborted) {
      controller.abort();
    } else {
      callerSignal.addEventListener("abort", onCallerAbort, { once: true });
    }
  }
  const timeoutError = (): ApiError =>
    new ApiError(
      0,
      "TIMEOUT",
      `No answer within ${REQUEST_TIMEOUT_MS / 1000} seconds. Check that Dunder is running.`,
    );

  const init: RequestInit = {
    method,
    credentials: "same-origin",
    cache: "no-store",
    signal: controller.signal,
  };
  if (method !== "GET") {
    init.headers = { "Content-Type": "application/json" };
    init.body = JSON.stringify(options.body ?? {});
  }

  let response: Response;
  let text = "";
  try {
    try {
      response = await fetch(path, init);
    } catch (err) {
      if (timedOut) {
        throw timeoutError();
      }
      if (isAbort(err)) {
        throw err;
      }
      throw new ApiError(0, "NETWORK_ERROR", "Could not reach Dunder. Check your connection.");
    }
    try {
      text = await response.text();
    } catch (err) {
      if (timedOut) {
        throw timeoutError();
      }
      if (isAbort(err)) {
        throw err;
      }
      // The connection was cut after the headers. The status that arrived still counts:
      // the answer is treated as one without a body.
      text = "";
    }
  } finally {
    clearTimeout(timer);
    if (callerSignal !== undefined) {
      callerSignal.removeEventListener("abort", onCallerAbort);
    }
  }

  const retryAfterSecs = parseRetryAfterHeader(response.headers.get("Retry-After"));
  let parsed: unknown = null;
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
    const reason = dunderError !== null ? dunderError.reason : notFromDunder(response);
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
    throw new ApiError(response.status, "INVALID_RESPONSE", notFromDunder(response));
  }
  if (!hasShape(parsed)) {
    throw new ApiError(
      response.status,
      "INVALID_RESPONSE",
      "Unexpected answer: it lacks the fields this page reads. It did not come from Dunder, or this dashboard build does not match the running Dunder.",
    );
  }

  return parsed as T;
}

export function startLogin(signal?: AbortSignal): Promise<LoginStartResponse> {
  return apiRequest<LoginStartResponse>("/admin/api/login/start", responseShapes.loginStart, {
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
  return apiRequest<LoginCompleteResponse>(
    "/admin/api/login/complete",
    responseShapes.loginComplete,
    {
      method: "POST",
      body: { token, k1 },
      signal,
      notifyUnauthorized: false,
    },
  );
}

export function logout(signal?: AbortSignal): Promise<OkResponse> {
  return apiRequest<OkResponse>("/admin/api/logout", responseShapes.ok, {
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
  return apiRequest<SessionResponse>("/admin/api/session", responseShapes.session, {
    method: "GET",
    signal,
    notifyUnauthorized,
  });
}

export function getOverview(signal?: AbortSignal): Promise<OverviewResponse> {
  return apiRequest<OverviewResponse>("/admin/api/overview", responseShapes.overview, {
    method: "GET",
    signal,
  });
}

export function getNode(signal?: AbortSignal): Promise<NodeResponse> {
  return apiRequest<NodeResponse>("/admin/api/node", responseShapes.node, {
    method: "GET",
    signal,
  });
}

export interface RequestsQueryParams {
  readonly state?: RequestState | null;
  readonly pubkey?: string | null;
  readonly beforeId?: number | null;
  readonly limit?: number;
}

export function getRequests(
  params: RequestsQueryParams,
  signal?: AbortSignal,
): Promise<RequestsListResponse> {
  const parts: string[] = [];
  if (params.state !== undefined && params.state !== null) {
    parts.push(`state=${params.state}`);
  }
  if (params.pubkey !== undefined && params.pubkey !== null) {
    if (!/^[0-9a-f]{66}$/.test(params.pubkey)) {
      return Promise.reject(
        new ApiError(400, "INVALID_REQUEST", "Invalid wallet public key filter."),
      );
    }
    parts.push(`pubkey=${params.pubkey}`);
  }
  if (params.beforeId !== undefined && params.beforeId !== null) {
    if (!Number.isSafeInteger(params.beforeId) || params.beforeId < 1) {
      return Promise.reject(new ApiError(400, "INVALID_REQUEST", "Invalid beforeId cursor."));
    }
    parts.push(`beforeId=${params.beforeId}`);
  }
  if (params.limit !== undefined) {
    if (!Number.isSafeInteger(params.limit) || params.limit < 1 || params.limit > 100) {
      return Promise.reject(new ApiError(400, "INVALID_REQUEST", "Invalid page limit."));
    }
    parts.push(`limit=${params.limit}`);
  }
  const path = parts.length > 0 ? `/admin/api/requests?${parts.join("&")}` : "/admin/api/requests";
  return apiRequest<RequestsListResponse>(path, responseShapes.requestsList, {
    method: "GET",
    signal,
  });
}

export function getRequestDetail(
  id: number,
  signal?: AbortSignal,
): Promise<RequestDetailResponse> {
  if (!Number.isSafeInteger(id) || id < 1) {
    return Promise.reject(new ApiError(400, "INVALID_REQUEST", "Invalid request id."));
  }
  return apiRequest<RequestDetailResponse>(
    `/admin/api/requests/${id}`,
    responseShapes.requestDetail,
    {
      method: "GET",
      signal,
    },
  );
}

export interface OpenAttemptsQueryParams {
  readonly state?: OpenAttemptState | null;
  readonly cursor?: string | null;
  readonly limit?: number;
}

export function getOpenAttempts(
  params: OpenAttemptsQueryParams,
  signal?: AbortSignal,
): Promise<OpenAttemptsListResponse> {
  const parts: string[] = [];
  if (params.state !== undefined && params.state !== null) {
    parts.push(`state=${params.state}`);
  }
  if (params.cursor !== undefined && params.cursor !== null) {
    if (!/^-?\d+:[0-9a-f]{32}$/.test(params.cursor)) {
      return Promise.reject(new ApiError(400, "INVALID_REQUEST", "Invalid open-attempts cursor."));
    }
    parts.push(`cursor=${params.cursor}`);
  }
  if (params.limit !== undefined) {
    if (!Number.isSafeInteger(params.limit) || params.limit < 1 || params.limit > 100) {
      return Promise.reject(new ApiError(400, "INVALID_REQUEST", "Invalid page limit."));
    }
    parts.push(`limit=${params.limit}`);
  }
  const path =
    parts.length > 0
      ? `/admin/api/open-attempts?${parts.join("&")}`
      : "/admin/api/open-attempts";
  return apiRequest<OpenAttemptsListResponse>(path, responseShapes.openAttemptsList, {
    method: "GET",
    signal,
  });
}

export function getOpenAttemptDetail(
  id: string,
  signal?: AbortSignal,
): Promise<OpenAttemptDetailResponse> {
  if (!/^[0-9a-f]{32}$/.test(id)) {
    return Promise.reject(new ApiError(400, "INVALID_REQUEST", "Invalid open attempt id."));
  }
  return apiRequest<OpenAttemptDetailResponse>(
    `/admin/api/open-attempts/${id}`,
    responseShapes.openAttemptDetail,
    {
      method: "GET",
      signal,
    },
  );
}

export function getPendingChannels(signal?: AbortSignal): Promise<PendingChannelsResponse> {
  return apiRequest<PendingChannelsResponse>(
    "/admin/api/pending-channels",
    responseShapes.pendingChannels,
    {
      method: "GET",
      signal,
    },
  );
}

export interface ActionsQueryParams {
  readonly beforeId?: number | null;
  readonly limit?: number;
}

export function getActions(
  params: ActionsQueryParams,
  signal?: AbortSignal,
): Promise<ActionsListResponse> {
  const parts: string[] = [];
  if (params.beforeId !== undefined && params.beforeId !== null) {
    if (!Number.isSafeInteger(params.beforeId) || params.beforeId < 1) {
      return Promise.reject(new ApiError(400, "INVALID_REQUEST", "Invalid beforeId cursor."));
    }
    parts.push(`beforeId=${params.beforeId}`);
  }
  if (params.limit !== undefined) {
    if (!Number.isSafeInteger(params.limit) || params.limit < 1 || params.limit > 100) {
      return Promise.reject(new ApiError(400, "INVALID_REQUEST", "Invalid page limit."));
    }
    parts.push(`limit=${params.limit}`);
  }
  const path = parts.length > 0 ? `/admin/api/actions?${parts.join("&")}` : "/admin/api/actions";
  return apiRequest<ActionsListResponse>(path, responseShapes.actionsList, {
    method: "GET",
    signal,
  });
}

export function getDailyStats(
  days: number,
  signal?: AbortSignal,
): Promise<DailyStatsResponse> {
  if (!Number.isSafeInteger(days) || days < 1 || days > 90) {
    return Promise.reject(
      new ApiError(400, "INVALID_REQUEST", "days must be an integer between 1 and 90."),
    );
  }
  return apiRequest<DailyStatsResponse>(
    `/admin/api/stats/daily?days=${days}`,
    responseShapes.dailyStats,
    {
      method: "GET",
      signal,
    },
  );
}
