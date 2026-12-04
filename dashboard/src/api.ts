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

import { UNKNOWN_OUTCOME_MESSAGE, describeWriteErrorCode } from "./writeErrors.ts";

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

export interface AdminRecord {
  readonly pubkey: string;
  readonly name: string;
  readonly createdAt: number;
}

export interface AdminsListResponse {
  readonly status: "OK";
  readonly admins: readonly AdminRecord[];
}

export interface AddAdminResponse {
  readonly status: "OK";
  readonly admin: AdminRecord;
}

export interface DeleteAdminResponse {
  readonly status: "OK";
  readonly pubkey: string;
}

export interface SetChannelOpeningResponse {
  readonly status: "OK";
  readonly channelOpeningEnabled: boolean;
  readonly channelOpeningConfigEnabled: boolean;
  readonly channelOpeningPaused: boolean;
  readonly changed: boolean;
  readonly action: AdminAction | null;
}

export interface RefundRequestResponse {
  readonly status: "OK";
  readonly request: AdminRequest;
  readonly receivedMsat: number;
  readonly action: AdminAction;
}

export interface ReturnToSettledResponse {
  readonly status: "OK";
  readonly request: AdminRequest;
  readonly action: AdminAction;
}

export interface CancelSettlingResponse {
  readonly status: "OK";
  readonly request: AdminRequest;
  readonly action: AdminAction;
}

export interface AcknowledgeChannelResponse {
  readonly status: "OK";
  readonly attemptId: string;
  readonly channelPoint: string;
  readonly changed: boolean;
  readonly action: AdminAction | null;
}

export interface MarkAttemptOpenedResponse {
  readonly status: "OK";
  readonly openAttempt: AdminOpenAttempt;
  readonly request: AdminRequest;
  readonly action: AdminAction;
}

export class ApiError extends Error {
  readonly httpStatus: number;
  readonly code: string;
  readonly reason: string;
  readonly retryAfterSecs: number | null;
  /** True only when the response body matched Dunder's `{ status: "ERROR", code, reason }` shape. */
  readonly fromDunder: boolean;

  constructor(
    httpStatus: number,
    code: string,
    reason: string,
    retryAfterSecs: number | null = null,
    fromDunder = false,
  ) {
    super(reason);
    this.name = "ApiError";
    this.httpStatus = httpStatus;
    this.code = code;
    this.reason = reason;
    this.retryAfterSecs = retryAfterSecs;
    this.fromDunder = fromDunder;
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

export const ACTING_ADMIN_HEADER = "Dunder-Acting-Admin";

let sessionEpochProvider: () => number = () => 0;

export function setSessionEpochProvider(provider: (() => number) | null): void {
  sessionEpochProvider = provider ?? (() => 0);
}

/**
 * Called with the epoch of the request that was answered `401`, and whether that request
 * is itself counted among the writes in flight (it went through `apiWrite`).
 */
export type UnauthorizedHandler = (requestEpoch: number, answeredWrite: boolean) => void;

let unauthorizedHandler: UnauthorizedHandler | null = null;

export function setUnauthorizedHandler(handler: UnauthorizedHandler | null): void {
  unauthorizedHandler = handler;
}

const inFlightWritesByEpoch = new Map<number, number>();
type InFlightWriteListener = () => void;
const inFlightWriteListeners = new Set<InFlightWriteListener>();

function notifyInFlightWriteListeners(): void {
  for (const listener of inFlightWriteListeners) {
    listener();
  }
}

export function subscribeInFlightWrites(listener: InFlightWriteListener): () => void {
  inFlightWriteListeners.add(listener);
  return () => {
    inFlightWriteListeners.delete(listener);
  };
}

export function hasInFlightWriteForEpoch(epoch: number): boolean {
  return (inFlightWritesByEpoch.get(epoch) ?? 0) > 0;
}

export function inFlightWriteCountForEpoch(epoch: number): number {
  return inFlightWritesByEpoch.get(epoch) ?? 0;
}

export interface ApiRequestOptions<T = unknown> {
  readonly method?: "GET" | "POST" | "DELETE";
  readonly body?: Record<string, unknown>;
  readonly headers?: Readonly<Record<string, string>>;
  readonly signal?: AbortSignal;
  /** Override the default request timeout (defaults to `REQUEST_TIMEOUT_MS` for reads). */
  readonly timeoutMs?: number;
  /** When true, only HTTP 200 is accepted as success; any other 2xx throws `INVALID_RESPONSE`. */
  readonly requireHttp200?: boolean;
  /** Set by `apiWrite` only: this request is counted among the writes in flight. */
  readonly countedWrite?: boolean;
  /** Set false when probing session state on startup so it doesn't recursively notify. */
  readonly notifyUnauthorized?: boolean;
  /** Optional post-shape check (e.g. matching requested record id); returns an error reason if invalid. */
  readonly verifyBody?: (data: T) => string | null;
}

/**
 * How long a read request may take, answer body included. Dunder itself answers a slow lnd
 * with `503` after 20 seconds, so a read still open after this is stuck somewhere.
 */
export const REQUEST_TIMEOUT_MS = 30_000;

/**
 * How long a write request may take, answer body included. Set above Dunder's 45-second
 * overall `REQUEST_TIMEOUT` so the client does not give up while the server may still commit.
 */
export const WRITE_REQUEST_TIMEOUT_MS = 50_000;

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

function isAdminRecord(value: unknown): boolean {
  return (
    isRecord(value) &&
    isStr(value["pubkey"]) &&
    isStr(value["name"]) &&
    isInt(value["createdAt"])
  );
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
  setChannelOpening: (body: Body): boolean =>
    isBool(body["channelOpeningEnabled"]) &&
    isBool(body["channelOpeningConfigEnabled"]) &&
    isBool(body["channelOpeningPaused"]) &&
    isBool(body["changed"]) &&
    (body["changed"] ? isAdminAction(body["action"]) : body["action"] === null),
  refundRequest: (body: Body): boolean =>
    isAdminRequest(body["request"]) &&
    isInt(body["receivedMsat"]) &&
    isAdminAction(body["action"]),
  returnToSettled: (body: Body): boolean =>
    isAdminRequest(body["request"]) && isAdminAction(body["action"]),
  cancelSettling: (body: Body): boolean =>
    isAdminRequest(body["request"]) && isAdminAction(body["action"]),
  acknowledgeChannel: (body: Body): boolean =>
    isStr(body["attemptId"]) &&
    isStr(body["channelPoint"]) &&
    isBool(body["changed"]) &&
    (body["changed"] ? isAdminAction(body["action"]) : body["action"] === null),
  markAttemptOpened: (body: Body): boolean =>
    isAdminOpenAttempt(body["openAttempt"]) &&
    isAdminRequest(body["request"]) &&
    isAdminAction(body["action"]),
  adminsList: (body: Body): boolean => isArrayOf(body["admins"], isAdminRecord),
  addAdmin: (body: Body): boolean => isAdminRecord(body["admin"]),
  deleteAdmin: (body: Body): boolean => isStr(body["pubkey"]),
} as const;

function isAbort(err: unknown): boolean {
  return err instanceof DOMException && err.name === "AbortError";
}

export async function apiRequest<T>(
  path: string,
  hasShape: (body: Body) => boolean,
  options: ApiRequestOptions<T> = {},
): Promise<T> {
  const method = options.method ?? "GET";
  const timeoutMs = options.timeoutMs ?? REQUEST_TIMEOUT_MS;
  const requestEpoch = sessionEpochProvider();

  // The request's own deadline, joined with the caller's signal.
  const controller = new AbortController();
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, timeoutMs);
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
      `No answer within ${timeoutMs / 1000} seconds. Check that Dunder is running.`,
    );

  const init: RequestInit = {
    method,
    credentials: "same-origin",
    cache: "no-store",
    signal: controller.signal,
  };
  if (method !== "GET") {
    init.headers = {
      ...(options.headers ?? {}),
      "Content-Type": "application/json",
    };
    init.body = JSON.stringify(options.body ?? {});
  } else if (options.headers !== undefined) {
    init.headers = { ...options.headers };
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
    const error = new ApiError(
      response.status,
      code,
      reason,
      retryAfterSecs,
      dunderError !== null,
    );
    if (
      response.status === 401 &&
      code === "UNAUTHORIZED" &&
      options.notifyUnauthorized !== false &&
      unauthorizedHandler !== null
    ) {
      unauthorizedHandler(requestEpoch, options.countedWrite === true);
    }
    throw error;
  }

  if (options.requireHttp200 === true && response.status !== 200) {
    throw new ApiError(response.status, "INVALID_RESPONSE", notFromDunder(response));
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
  const typed = parsed as T;
  if (options.verifyBody !== undefined) {
    const mismatchReason = options.verifyBody(typed);
    if (mismatchReason !== null) {
      throw new ApiError(response.status, "INVALID_RESPONSE", mismatchReason);
    }
  }

  return typed;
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
      verifyBody: (detail) =>
        detail.request.id === id
          ? null
          : `Unexpected answer: asked for request #${id}, but received request #${detail.request.id}.`,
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
      verifyBody: (detail) => {
        if (detail.openAttempt.id !== id) {
          return `Unexpected answer: asked for open attempt ${id}, but received ${detail.openAttempt.id}.`;
        }
        if (detail.openAttempt.requestId !== detail.requestId) {
          return `Unexpected answer: open attempt ${id} reported mismatched request ids (#${detail.openAttempt.requestId} vs #${detail.requestId}).`;
        }
        return null;
      },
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

/**
 * Outcome of an operator write request. Every write lands in one of:
 * - `done`: `200 OK` matching the endpoint's documented shape.
 * - `refused`: a Dunder error response (`status: "ERROR"`, `code`, `reason`) for which
 *   `docs/admin-api.md` guarantees nothing was written (`400`, `403`, `404`, `409`, `413`,
 *   `415`, `429`, or `503 LND_UNAVAILABLE`).
 * - `unknown`: everything else (network error, timeout, abort, `500`, `504`, non-Dunder
 *   `502`/`503` or non-JSON body, or a `200` whose shape is not understood).
 * - `unauthorized`: `401 UNAUTHORIZED` from Dunder (the global unauthorized handler has
 *   already been triggered; the server verified the session inside the transaction so nothing
 *   was written).
 */
export type WriteOutcome<T> =
  | { readonly kind: "done"; readonly data: T }
  | {
      readonly kind: "refused";
      readonly httpStatus: number;
      readonly code: string;
      readonly explanation: string | null;
      readonly reason: string;
    }
  | { readonly kind: "unknown"; readonly message: string }
  | { readonly kind: "unauthorized" };

const REFUSED_WRITE_STATUSES = new Set([400, 403, 404, 409, 413, 415, 429]);

export function classifyWriteError(
  error: unknown,
): Exclude<WriteOutcome<never>, { readonly kind: "done" }> {
  if (error instanceof ApiError && error.fromDunder) {
    if (error.httpStatus === 401 && error.code === "UNAUTHORIZED") {
      return { kind: "unauthorized" };
    }
    if (
      REFUSED_WRITE_STATUSES.has(error.httpStatus) ||
      (error.httpStatus === 503 && error.code === "LND_UNAVAILABLE")
    ) {
      return {
        kind: "refused",
        httpStatus: error.httpStatus,
        code: error.code,
        explanation: describeWriteErrorCode(error.code),
        reason: error.reason,
      };
    }
  }
  return {
    kind: "unknown",
    message: UNKNOWN_OUTCOME_MESSAGE,
  };
}

export interface ApiWriteOptions<T = unknown> {
  readonly method: "POST" | "DELETE";
  readonly body?: Record<string, unknown>;
  /** 66-character lower-case hex pubkey of the admin shown in the review step. */
  readonly actingAdmin: string;
  /** Verifies that a 200 OK body matches the target and requested state of this write. */
  readonly matchesExpected?: (data: T) => boolean;
  /** Set false when the caller handles 401 itself (self-removal). */
  readonly notifyUnauthorized?: boolean;
}

/**
 * Sends a single operator write request and classifies its answer into `done`, `refused`,
 * `unknown`, or `unauthorized`. Never retries, accepts no caller abort signal (so navigating
 * away does not cancel an in-flight write that the server acts on anyway), requires HTTP 200
 * with the expected target/state, carries `Dunder-Acting-Admin`, and uses the 50 s write
 * timeout.
 */
export async function apiWrite<T>(
  path: string,
  hasShape: (body: Body) => boolean,
  options: ApiWriteOptions<T>,
): Promise<WriteOutcome<T>> {
  const writeEpoch = sessionEpochProvider();
  inFlightWritesByEpoch.set(writeEpoch, (inFlightWritesByEpoch.get(writeEpoch) ?? 0) + 1);
  notifyInFlightWriteListeners();
  try {
    const data = await apiRequest<T>(path, hasShape, {
      method: options.method,
      body: options.body ?? {},
      headers: { [ACTING_ADMIN_HEADER]: options.actingAdmin },
      timeoutMs: WRITE_REQUEST_TIMEOUT_MS,
      requireHttp200: true,
      countedWrite: true,
      notifyUnauthorized: options.notifyUnauthorized ?? true,
    });
    if (options.matchesExpected !== undefined && !options.matchesExpected(data)) {
      return {
        kind: "unknown",
        message: UNKNOWN_OUTCOME_MESSAGE,
      };
    }
    return { kind: "done", data };
  } catch (err) {
    return classifyWriteError(err);
  } finally {
    const remaining = (inFlightWritesByEpoch.get(writeEpoch) ?? 1) - 1;
    if (remaining <= 0) {
      inFlightWritesByEpoch.delete(writeEpoch);
    } else {
      inFlightWritesByEpoch.set(writeEpoch, remaining);
    }
    notifyInFlightWriteListeners();
  }
}

export function setChannelOpening(
  paused: boolean,
  note: string | null,
  actingAdmin: string,
): Promise<WriteOutcome<SetChannelOpeningResponse>> {
  const body: Record<string, unknown> = note === null ? { paused } : { paused, note };
  const expectedAction = paused ? "pause_channel_opening" : "resume_channel_opening";
  return apiWrite<SetChannelOpeningResponse>(
    "/admin/api/channel-opening",
    responseShapes.setChannelOpening,
    {
      method: "POST",
      body,
      actingAdmin,
      matchesExpected: (data) =>
        data.channelOpeningPaused === paused &&
        data.channelOpeningEnabled ===
          (data.channelOpeningConfigEnabled && !data.channelOpeningPaused) &&
        (!data.changed ||
          (data.action !== null &&
            data.action.action === expectedAction &&
            data.action.adminPubkey === actingAdmin)),
    },
  );
}

export function refundRequest(
  id: number,
  amountMsat: number,
  note: string,
  actingAdmin: string,
): Promise<WriteOutcome<RefundRequestResponse>> {
  if (!Number.isSafeInteger(id) || id < 1) {
    return Promise.resolve({
      kind: "refused",
      httpStatus: 400,
      code: "INVALID_REQUEST",
      explanation: describeWriteErrorCode("INVALID_REQUEST"),
      reason: "Invalid request id.",
    });
  }
  if (!Number.isSafeInteger(amountMsat) || amountMsat < 0) {
    return Promise.resolve({
      kind: "refused",
      httpStatus: 400,
      code: "INVALID_REQUEST",
      explanation: describeWriteErrorCode("INVALID_REQUEST"),
      reason: "Refund amount must be a non-negative integer in millisatoshi.",
    });
  }
  return apiWrite<RefundRequestResponse>(
    `/admin/api/requests/${id}/refund`,
    responseShapes.refundRequest,
    {
      method: "POST",
      body: { note, amountMsat },
      actingAdmin,
      matchesExpected: (data) =>
        data.request.id === id &&
        data.request.state === "refunded" &&
        data.action.action === "refund_request" &&
        data.action.requestId === id &&
        data.action.amountMsat === amountMsat &&
        data.action.adminPubkey === actingAdmin,
    },
  );
}

export function returnRequestToSettled(
  id: number,
  note: string,
  actingAdmin: string,
): Promise<WriteOutcome<ReturnToSettledResponse>> {
  if (!Number.isSafeInteger(id) || id < 1) {
    return Promise.resolve({
      kind: "refused",
      httpStatus: 400,
      code: "INVALID_REQUEST",
      explanation: describeWriteErrorCode("INVALID_REQUEST"),
      reason: "Invalid request id.",
    });
  }
  return apiWrite<ReturnToSettledResponse>(
    `/admin/api/requests/${id}/return-to-settled`,
    responseShapes.returnToSettled,
    {
      method: "POST",
      body: { note },
      actingAdmin,
      matchesExpected: (data) =>
        data.request.id === id &&
        data.request.state === "settled" &&
        data.action.action === "return_to_settled" &&
        data.action.requestId === id &&
        data.action.adminPubkey === actingAdmin,
    },
  );
}

export function cancelSettlingRequest(
  id: number,
  note: string,
  actingAdmin: string,
): Promise<WriteOutcome<CancelSettlingResponse>> {
  if (!Number.isSafeInteger(id) || id < 1) {
    return Promise.resolve({
      kind: "refused",
      httpStatus: 400,
      code: "INVALID_REQUEST",
      explanation: describeWriteErrorCode("INVALID_REQUEST"),
      reason: "Invalid request id.",
    });
  }
  return apiWrite<CancelSettlingResponse>(
    `/admin/api/requests/${id}/cancel-settling`,
    responseShapes.cancelSettling,
    {
      method: "POST",
      body: { note },
      actingAdmin,
      matchesExpected: (data) =>
        data.request.id === id &&
        data.request.state === "cancelled" &&
        data.action.action === "cancel_settling_request" &&
        data.action.requestId === id &&
        data.action.adminPubkey === actingAdmin,
    },
  );
}

export function acknowledgeChannel(
  attemptId: string,
  channelPoint: string,
  note: string,
  actingAdmin: string,
  expectedRequestId: number,
): Promise<WriteOutcome<AcknowledgeChannelResponse>> {
  if (!/^[0-9a-f]{32}$/.test(attemptId)) {
    return Promise.resolve({
      kind: "refused",
      httpStatus: 400,
      code: "INVALID_REQUEST",
      explanation: describeWriteErrorCode("INVALID_REQUEST"),
      reason: "Invalid open attempt id.",
    });
  }
  return apiWrite<AcknowledgeChannelResponse>(
    `/admin/api/open-attempts/${attemptId}/acknowledge-channel`,
    responseShapes.acknowledgeChannel,
    {
      method: "POST",
      body: { channelPoint, note },
      actingAdmin,
      matchesExpected: (data) =>
        data.attemptId === attemptId &&
        data.channelPoint === channelPoint &&
        (!data.changed ||
          (data.action !== null &&
            data.action.action === "acknowledge_channel" &&
            data.action.attemptId === attemptId &&
            data.action.requestId === expectedRequestId &&
            data.action.channelPoint === channelPoint &&
            data.action.adminPubkey === actingAdmin)),
    },
  );
}

export function markAttemptOpened(
  attemptId: string,
  channelPoint: string,
  note: string,
  actingAdmin: string,
  expectedRequestId?: number,
): Promise<WriteOutcome<MarkAttemptOpenedResponse>> {
  if (!/^[0-9a-f]{32}$/.test(attemptId)) {
    return Promise.resolve({
      kind: "refused",
      httpStatus: 400,
      code: "INVALID_REQUEST",
      explanation: describeWriteErrorCode("INVALID_REQUEST"),
      reason: "Invalid open attempt id.",
    });
  }
  return apiWrite<MarkAttemptOpenedResponse>(
    `/admin/api/open-attempts/${attemptId}/mark-opened`,
    responseShapes.markAttemptOpened,
    {
      method: "POST",
      body: { channelPoint, note },
      actingAdmin,
      matchesExpected: (data) =>
        data.openAttempt.id === attemptId &&
        data.openAttempt.state === "opened" &&
        data.openAttempt.channelPoint === channelPoint &&
        data.request.id === data.openAttempt.requestId &&
        (expectedRequestId === undefined || data.request.id === expectedRequestId) &&
        data.request.state === "opened" &&
        data.request.channelPoint === channelPoint &&
        data.action.action === "mark_attempt_opened" &&
        data.action.attemptId === attemptId &&
        data.action.requestId === data.openAttempt.requestId &&
        data.action.channelPoint === channelPoint &&
        data.action.adminPubkey === actingAdmin,
    },
  );
}

export function getAdmins(signal?: AbortSignal): Promise<AdminsListResponse> {
  return apiRequest<AdminsListResponse>("/admin/api/admins", responseShapes.adminsList, {
    method: "GET",
    signal,
  });
}

export function addAdmin(
  pubkey: string,
  name: string,
  actingAdmin: string,
): Promise<WriteOutcome<AddAdminResponse>> {
  return apiWrite<AddAdminResponse>("/admin/api/admins", responseShapes.addAdmin, {
    method: "POST",
    body: { pubkey, name },
    actingAdmin,
    matchesExpected: (data) => data.admin.pubkey === pubkey && data.admin.name === name,
  });
}

export function removeAdmin(
  pubkey: string,
  actingAdmin: string,
  notifyUnauthorized = true,
): Promise<WriteOutcome<DeleteAdminResponse>> {
  if (!/^[0-9a-f]{66}$/.test(pubkey)) {
    return Promise.resolve({
      kind: "refused",
      httpStatus: 400,
      code: "INVALID_REQUEST",
      explanation: describeWriteErrorCode("INVALID_REQUEST"),
      reason: "Invalid admin public key.",
    });
  }
  return apiWrite<DeleteAdminResponse>(
    `/admin/api/admins/${pubkey}`,
    responseShapes.deleteAdmin,
    {
      method: "DELETE",
      body: {},
      actingAdmin,
      notifyUnauthorized,
      matchesExpected: (data) => data.pubkey === pubkey,
    },
  );
}
