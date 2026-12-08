/**
 * Operator-facing error sentences for every documented Dunder admin API error code
 * (`docs/admin-api.md`, "Error codes"), plus the standard message for uncertain write outcomes.
 */

export type UnknownOutcomePage =
  | "overview"
  | "request"
  | "open-attempt"
  | "admins"
  | "box-overview"
  | "box-user"
  | "box-payments"
  | "box-withdrawals";

export const UNKNOWN_OUTCOME_MESSAGE =
  'It is not known whether this was recorded. Dunder stops answering after 45 seconds, but a write it had already begun can still complete later, so waiting never makes "not recorded" certain. Do not repeat the action before checking.';

const UNKNOWN_CHECK_WHERE: Readonly<Record<UnknownOutcomePage, string>> = {
  overview: "Check the channel opening status on the overview before doing anything else.",
  request: "Check the request's state and its recorded actions below before doing anything else.",
  "open-attempt": "Check the attempt's state and channels below before doing anything else.",
  admins: "Check the list of admins below before doing anything else.",
  "box-overview":
    "Check the Lightning Box switches and status on the Lightning Box overview before doing anything else.",
  "box-user":
    "Check this user's status and the Lightning Box actions log before doing anything else.",
  "box-payments":
    "Check the payment's state and the Lightning Box actions log before doing anything else.",
  "box-withdrawals":
    "Check the withdrawal's state and the Lightning Box actions log before doing anything else.",
};

export function formatUnknownOutcomeMessage(page: UnknownOutcomePage): string {
  return `${UNKNOWN_OUTCOME_MESSAGE} ${UNKNOWN_CHECK_WHERE[page]}`;
}

/**
 * Plain-language sentence for each error code documented in `docs/admin-api.md`.
 * If the server returns a code not in this table, the UI shows the raw code and the server's
 * `reason` text.
 */
export const WRITE_ERROR_SENTENCES: Readonly<Record<string, string>> = {
  INVALID_REQUEST: "Dunder refused the request because one or more fields were invalid.",
  ACTING_ADMIN_REQUIRED:
    "The acting admin header was missing or malformed. Nothing was recorded.",
  ACTING_ADMIN_MISMATCH:
    "This browser is now signed in as another admin. The action you confirmed was refused and not recorded.",
  UNAUTHORIZED: "Your session has expired or was revoked. Log in again.",
  INVALID_LOGIN_TOKEN: "This login challenge expired or Dunder restarted.",
  ADMIN_API_DISABLED: "The admin API is disabled because publicDomain does not use https://.",
  FORBIDDEN: "Dunder refused the request due to origin or cross-site checks.",
  HTTPS_REQUIRED: "Dunder requires admin requests to arrive over HTTPS through a trusted proxy.",
  NOT_FOUND: "The requested record was not found on Dunder.",
  METHOD_NOT_ALLOWED: "This HTTP method is not allowed on that endpoint.",
  ADMIN_ALREADY_EXISTS: "An admin with that public key is already registered.",
  LAST_ADMIN: "Cannot remove the last remaining admin.",
  REQUEST_NOT_REFUNDABLE:
    "This request cannot be refunded in its current state (only requests in review, or settled purchase requests, may be refunded).",
  REQUEST_NOT_IN_REVIEW: "This request is no longer in review.",
  PENDING_PAYMENT_PARTS:
    "One or more payment parts are still pending; wait until every part is final.",
  ACTIVE_OPEN_ATTEMPT:
    "This request has an active or opened channel open attempt that blocks this action. Nothing was recorded.",
  CHANNEL_EXISTS_FOR_REQUEST:
    "A channel carrying an open attempt's memo for this request exists on lnd; nothing was recorded.",
  UNEXPLAINED_WALLET_CHANNEL:
    "Dunder could not rule out an earlier sent open attempt: either a channel with this wallet is not explained by its baselines or acknowledgements (or lacks a channel point), or a stored baseline could not be read. Nothing was recorded. Inspect the open attempt; acknowledging unrelated channels helps only when the channel is unexplained and the baselines are readable.",
  OPEN_ATTEMPTS_CHANGED:
    "The request's open attempts changed while Dunder checked lnd. Nothing was recorded; check the request and try again.",
  REFUND_AMOUNT_EXCEEDS_RECEIVED:
    "The refund amount exceeds the sum of payment parts recorded as settled.",
  INSUFFICIENT_SETTLED_AMOUNT:
    "The settled payment parts add up to less than the invoice amount; this request must be refunded instead.",
  ATTEMPT_STATE_NOT_ALLOWED:
    "This action is allowed only for an unknown attempt or a cancelled attempt that was sent to lnd.",
  REQUEST_ALREADY_FINAL:
    "The attempt's request is already in a final state (opened, refunded, or cancelled).",
  REQUEST_NOT_SETTLED:
    "The attempt's request is not in settled state; return a review request to settled first.",
  CORRUPT_BASELINE:
    "This attempt's stored channel baselines could not be parsed cleanly; nothing was recorded.",
  CHANNEL_NOT_FOUND_ON_LND:
    "That channel is not currently present in lnd's channel lists for this wallet.",
  CHANNEL_IN_BASELINE: "That channel is already in this attempt's stored baselines.",
  CHANNEL_CARRIES_ATTEMPT_MEMO:
    "That channel carries this attempt's memo; use Mark opened instead of Acknowledge channel.",
  CHANNEL_MATCHES_ATTEMPT:
    "That closing or closed channel has no attempt memo, matches this attempt's capacity, was opened by Dunder (or an unknown opener), and is not recorded on another attempt, so Dunder refused to acknowledge it as unrelated.",
  CHANNEL_ALREADY_ACKNOWLEDGED:
    "That channel was already acknowledged as not belonging to this attempt.",
  CHANNEL_POINT_ALREADY_RECORDED:
    "That channel point is already recorded as the opened channel of another attempt or request.",
  CHANNEL_LACKS_ATTEMPT_MEMO:
    "An open or pending-open channel must carry this attempt's memo to be marked opened.",
  CHANNEL_CAPACITY_MISMATCH:
    "That channel's capacity does not equal this attempt's capacity.",
  CHANNEL_OPENED_BY_WALLET:
    "lnd reports that the wallet, not Dunder, opened that channel.",
  ATTEMPT_MEMO_ON_DIFFERENT_CHANNEL:
    "A different channel with this wallet carries this attempt's memo; only that channel may be marked opened.",
  CHANNEL_CARRIES_OTHER_ATTEMPT_MEMO:
    "That channel carries the memo of a different open attempt.",
  REQUEST_NOT_SETTLING: "This request is no longer in settling state.",
  INVOICE_EXISTS_ON_LND:
    "lnd still has the invoice for this request; the payment worker handles it.",
  INVOICE_TOO_LARGE:
    "lnd has the invoice, but it is too large for Dunder to read. Nothing was written; see docs/design.md.",
  USER_HAS_RECORDS:
    "This user has custodial payments or withdrawals on record and cannot be removed. Expired payment rows count too; Dunder deletes them about a day after they expired once lnd no longer has the invoice.",
  PAYMENT_NOT_IN_REVIEW: "This payment is no longer in review.",
  CREDIT_AMOUNT_EXCEEDS_SETTLED:
    "The credit amount exceeds the sum of this payment's settled parts. Nothing was recorded.",
  WITHDRAWAL_NOT_UNKNOWN: "This withdrawal is no longer in unknown state.",
  WITHDRAWAL_NOT_EXPIRED_LONG_ENOUGH:
    "This withdrawal's invoice has not been expired for at least 10 minutes yet. Nothing was recorded.",
  LND_HAS_PAYMENT:
    "lnd has a payment on record for this withdrawal's payment hash. Nothing was recorded.",
  LND_UNAVAILABLE:
    "Dunder got no usable answer from lnd (unreachable, timed out, or refused). Nothing was recorded.",
  PAYLOAD_TOO_LARGE: "The request body exceeded Dunder's 16 KiB size limit.",
  UNSUPPORTED_MEDIA_TYPE: "Dunder refused the request's Content-Type header.",
  RATE_LIMITED: "Too many requests from this address. Wait and try again.",
  INTERNAL_ERROR: "Dunder encountered an internal error.",
  REQUEST_TIMEOUT: "The request timed out on Dunder.",
};

export const POSSIBLE_DUPLICATE_SEND_NOTE =
  "If the page now shows the action as done, it had already been recorded when this request arrived. Before doing anything else, check what was recorded: the recorded actions give the admin, and the amount and note where there are any; an admin added or removed is only in the list of admins and in Dunder's log.";

/**
 * True for refusals (`409`, `404`, or `ADMIN_ALREADY_EXISTS`) that are what Dunder answers
 * when the action has already been recorded: by another admin, by the same admin in another
 * tab, from the command line, or by an earlier copy of the same request that a browser sent
 * again by itself after its connection dropped. The note therefore says nothing about who
 * recorded it or when.
 *
 * False for refusals that say nothing about a recorded copy (`400`, `403`, `413`, `415`,
 * `429`, `503 LND_UNAVAILABLE`), and for the `409` codes in `NON_DUPLICATE_CONFLICT_CODES`:
 * - `ACTING_ADMIN_MISMATCH` (wrong session in the browser);
 * - `LAST_ADMIN` (removing an already-gone admin is `404` or `401`, never `LAST_ADMIN`);
 * - `USER_HAS_RECORDS` (removing an already-gone user is `404`, never `USER_HAS_RECORDS`);
 * - `CREDIT_AMOUNT_EXCEEDS_SETTLED` (an already-credited payment is `PAYMENT_NOT_IN_REVIEW`);
 * - `WITHDRAWAL_NOT_EXPIRED_LONG_ENOUGH` and `LND_HAS_PAYMENT` (an already-failed withdrawal
 *   is `WITHDRAWAL_NOT_UNKNOWN`).
 *
 * Keep this function for the duplicate-send note only; use `refusalShouldReload` to decide
 * whether the page should reload after a refusal.
 */
const NON_DUPLICATE_CONFLICT_CODES = new Set([
  "ACTING_ADMIN_MISMATCH",
  "LAST_ADMIN",
  "USER_HAS_RECORDS",
  "CREDIT_AMOUNT_EXCEEDS_SETTLED",
  "WITHDRAWAL_NOT_EXPIRED_LONG_ENOUGH",
  "LND_HAS_PAYMENT",
]);

export function refusalMayFollowRecordedCopy(refusal: {
  readonly httpStatus: number;
  readonly code: string;
}): boolean {
  return (
    !NON_DUPLICATE_CONFLICT_CODES.has(refusal.code) &&
    (refusal.httpStatus === 409 ||
      refusal.httpStatus === 404 ||
      refusal.code === "ADMIN_ALREADY_EXISTS")
  );
}

/**
 * True for every `404` and `409` refusal other than `ACTING_ADMIN_MISMATCH` (which restarts
 * the signed-in view instead). The page reloads after all of these even when the duplicate
 * note is omitted (for example, after `409 LND_HAS_PAYMENT` the payout worker may have moved
 * the withdrawal to `paid`).
 */
export function refusalShouldReload(refusal: {
  readonly httpStatus: number;
  readonly code: string;
}): boolean {
  return (
    refusal.code !== "ACTING_ADMIN_MISMATCH" &&
    (refusal.httpStatus === 404 || refusal.httpStatus === 409)
  );
}

export function describeWriteErrorCode(code: string): string | null {
  return Object.prototype.hasOwnProperty.call(WRITE_ERROR_SENTENCES, code)
    ? WRITE_ERROR_SENTENCES[code]!
    : null;
}
