/**
 * Pure Lightning Box dashboard rules:
 * - user search input classification (matching `parse_box_users_query` on the server);
 * - payment credit eligibility and exact BigInt sum of settled HTLC parts;
 * - withdrawal fail eligibility (`unknown` state only);
 * - user removal eligibility (no payment or withdrawal rows shown in detail).
 *
 * The server always enforces every precondition inside the write transaction.
 */

import { formatInteger, formatMsatAsSat } from "./amounts.ts";
import type {
  BoxPayment,
  BoxPaymentPart,
  BoxUserDetailResponse,
  BoxWithdrawal,
} from "./api.ts";
import { describeLoadError, isNotFoundError } from "./loadError.ts";
import type { RequestGuard } from "./stale.ts";
import type { PendingUnknownOutcome, UnknownOutcomeStore } from "./unknownOutcomes.ts";

/** Maximum Lightning Box alias length, matching `MAX_ALIAS_LEN` in `crates/lightning-box`. */
export const MAX_BOX_ALIAS_LEN = 16;

/** Grace period after a withdrawal invoice expires before an admin may record it as failed. */
export const WITHDRAWAL_FAIL_EXPIRY_GRACE_SECS = 600;

export type BoxUserSearchClassification =
  | { readonly ok: true; readonly kind: "empty"; readonly query: null }
  | { readonly ok: true; readonly kind: "pubkey"; readonly query: string }
  | { readonly ok: true; readonly kind: "alias"; readonly query: string }
  | { readonly ok: false; readonly error: string };

/**
 * Classifies a Lightning Box user search query using the same rules as `GET /admin/api/box/users?q=`:
 * - empty / whitespace-only -> clears filter;
 * - 66 lower-case hex characters -> exact public key search;
 * - 1 to 16 ASCII letters and digits -> alias prefix search (folded to lower-case);
 * - anything else -> refused with a plain-language reason.
 */
export function classifyBoxUserSearch(raw: string): BoxUserSearchClassification {
  const trimmed = raw.trim();
  if (trimmed.length === 0) {
    return { ok: true, kind: "empty", query: null };
  }
  if (trimmed.length === 66) {
    if (/^[0-9a-f]{66}$/.test(trimmed)) {
      return { ok: true, kind: "pubkey", query: trimmed };
    }
    if (/^[0-9a-fA-F]{66}$/.test(trimmed)) {
      return {
        ok: false,
        error: "Public key search requires 66 lower-case hexadecimal characters (a–f, not A–F).",
      };
    }
    return {
      ok: false,
      error: "A 66-character search must be a lower-case hexadecimal public key (0–9, a–f).",
    };
  }
  if (trimmed.length <= MAX_BOX_ALIAS_LEN) {
    if (/^[A-Za-z0-9]+$/.test(trimmed)) {
      return { ok: true, kind: "alias", query: trimmed.toLowerCase() };
    }
    return {
      ok: false,
      error: "Alias prefix search may contain only ASCII letters and digits (a–z, 0–9).",
    };
  }
  return {
    ok: false,
    error: `Enter an alias prefix (1 to ${MAX_BOX_ALIAS_LEN} ASCII letters or digits) or a 66-character lower-case hex public key.`,
  };
}

/**
 * Returns true when `q` is a Lightning Box alias prefix search (alphabetical, unpaged)
 * rather than an unfiltered list or exact 66-character public key lookup.
 */
export function isBoxAliasSearch(q: string | null): boolean {
  if (q === null) {
    return false;
  }
  const classified = classifyBoxUserSearch(q);
  return classified.ok && classified.kind === "alias";
}

/**
 * Computes the exact sum of `amountMsat` across `settled` HTLC parts using BigInt arithmetic.
 * Returns `null` if any part amount is not an integer or the sum exceeds `Number.MAX_SAFE_INTEGER`.
 */
export function sumSettledPartsMsat(parts: readonly BoxPaymentPart[]): number | null {
  let total = 0n;
  for (const part of parts) {
    if (part.resolution !== "settled") {
      continue;
    }
    if (!Number.isSafeInteger(part.amountMsat) || part.amountMsat < 0) {
      return null;
    }
    total += BigInt(part.amountMsat);
  }
  if (total > BigInt(Number.MAX_SAFE_INTEGER)) {
    return null;
  }
  return Number(total);
}

export type BoxPaymentCreditEligibility =
  | { readonly offered: true; readonly settledSumMsat: number }
  | { readonly offered: false; readonly reason: string | null };

/**
 * Offers the Credit action only for a payment in `review` that has no `pending` HTLC part.
 */
export function getBoxPaymentCreditEligibility(
  payment: BoxPayment,
): BoxPaymentCreditEligibility {
  if (payment.state !== "review") {
    return { offered: false, reason: null };
  }
  if (payment.parts === null) {
    return {
      offered: false,
      reason: "Payment parts are unavailable; reload before deciding.",
    };
  }
  if (payment.parts.some((p) => p.resolution === "pending")) {
    return {
      offered: false,
      reason: "One or more payment parts are still pending; wait until every part is final.",
    };
  }
  const settledSumMsat = sumSettledPartsMsat(payment.parts);
  if (settledSumMsat === null) {
    return {
      offered: false,
      reason: "Settled parts sum exceeds the safe integer range.",
    };
  }
  return { offered: true, settledSumMsat };
}

export interface BoxWithdrawalFailEligibility {
  readonly offered: boolean;
  /** Unix timestamp (seconds) when the 10-minute post-expiry grace period ends. */
  readonly eligibleAtUnix: number;
}

/**
 * Offers the "Record as failed" action only for withdrawals in `unknown` state that carry
 * an `unknownSince` timestamp. The server enforces the 10-minute post-expiry grace
 * (`expiresAt + 600`) and checks lnd.
 */
export function getBoxWithdrawalFailEligibility(
  withdrawal: BoxWithdrawal,
): BoxWithdrawalFailEligibility {
  return {
    offered:
      withdrawal.state === "unknown" &&
      withdrawal.unknownSince !== null &&
      Number.isSafeInteger(withdrawal.unknownSince),
    eligibleAtUnix: withdrawal.expiresAt + WITHDRAWAL_FAIL_EXPIRY_GRACE_SECS,
  };
}

export type BoxUserRemoveEligibility =
  | { readonly offered: true }
  | { readonly offered: false; readonly reason: string };

/**
 * Offers "Remove" only when the user detail reports no payments and no withdrawals at all.
 */
export function getBoxUserRemoveEligibility(
  detail: BoxUserDetailResponse,
): BoxUserRemoveEligibility {
  if (
    detail.payments.length > 0 ||
    detail.withdrawals.length > 0 ||
    detail.paymentsTruncated ||
    detail.withdrawalsTruncated
  ) {
    return {
      offered: false,
      reason:
        "Remove is not offered while the user has any payment or withdrawal rows on record. An expired payment row still counts; Dunder deletes those by itself about a day after they expired once lnd no longer has the invoice.",
    };
  }
  return { offered: true };
}

export type UnknownRowCheckResult<T> =
  | { readonly release: true; readonly row: T }
  | { readonly release: false };

/**
 * Computes the `beforeId` cursor for an unfiltered lookup that returns `rowId` first (`id < rowId + 1`).
 * Returns `null` when `rowId === Number.MAX_SAFE_INTEGER` (newest page starts at the highest id).
 */
export function unknownRowLookupBeforeId(rowId: number): number | null {
  return Number.isSafeInteger(rowId) && rowId >= 1 && rowId < Number.MAX_SAFE_INTEGER
    ? rowId + 1
    : null;
}

/**
 * Decides whether a list reload answer may release an unknown-outcome lock for a specific row id.
 * The lock may be released only when `expectedRowId` is a positive safe integer and the answer
 * contains a row with that exact `id`.
 */
export function resolveUnknownRowCheck<T extends { readonly id: number }>(
  expectedRowId: number | undefined,
  rows: readonly T[],
): UnknownRowCheckResult<T> {
  if (
    expectedRowId === undefined ||
    !Number.isSafeInteger(expectedRowId) ||
    expectedRowId < 1
  ) {
    return { release: false };
  }
  const match = rows.find((row) => row.id === expectedRowId);
  if (match === undefined) {
    return { release: false };
  }
  return { release: true, row: match };
}

export function describeCheckedBoxPaymentState(payment: BoxPayment): string {
  if (payment.state === "credited") {
    const amount =
      payment.creditedMsat !== null
        ? ` (${formatMsatAsSat(payment.creditedMsat)}, ${formatInteger(payment.creditedMsat)} msat)`
        : "";
    return `Payment #${payment.id} is now in state credited${amount}. Check the Lightning Box actions log to confirm what was recorded.`;
  }
  return `Payment #${payment.id} is currently in state ${payment.state} (not credited). Check the Lightning Box actions log before deciding what to do next.`;
}

export function describeCheckedBoxWithdrawalState(withdrawal: BoxWithdrawal): string {
  if (withdrawal.state === "failed") {
    const failure = withdrawal.failure !== null ? ` (${withdrawal.failure})` : "";
    return `Withdrawal #${withdrawal.id} is now in state failed${failure}. Check the Lightning Box actions log to confirm what was recorded.`;
  }
  return `Withdrawal #${withdrawal.id} is currently in state ${withdrawal.state} (not failed). Check the Lightning Box actions log before deciding what to do next.`;
}

export interface UnknownBoxRowReloadOptions<T extends { readonly id: number }> {
  readonly page: "box-payments" | "box-withdrawals";
  readonly rowLabel: "payment" | "withdrawal";
  readonly unknownOutcomes: UnknownOutcomeStore;
  readonly guard: RequestGuard;
  readonly fetchRows: (beforeId: number | null, signal: AbortSignal) => Promise<readonly T[]>;
  readonly subjectForRow: (row: T) => string;
  readonly describeRow: (row: T) => string;
  readonly onLoaded: () => void;
  readonly onNotFound?: () => void;
  readonly setReloading: (loading: boolean) => void;
  readonly setUnknownLocked: (locked: boolean) => void;
  readonly setWriteNotice: (
    notice:
      | PendingUnknownOutcome
      | {
          readonly kind: "closed";
          readonly badge: string;
          readonly subject: string;
          readonly summary: string;
        },
  ) => void;
  readonly reloadCurrentList: () => void;
}

/**
 * Shared "Load again" handler for Lightning Box list views (`BoxPaymentsView` and
 * `BoxWithdrawalsView`): queries the unfiltered list starting at `beforeId = rowId + 1`,
 * releases the unknown-outcome lock only when the answer contains that row, reports the
 * row's current state, and triggers a reload of the current filtered list. If the row is
 * absent or the lookup fails, the lock stays active and the banner explains why.
 */
export async function reloadUnknownBoxListRow<T extends { readonly id: number }>(
  opts: UnknownBoxRowReloadOptions<T>,
): Promise<void> {
  const target = { page: opts.page } as const;
  const pending = opts.unknownOutcomes.get(target);
  if (pending === null) {
    opts.setReloading(false);
    return;
  }
  if (pending.rowId === undefined || !Number.isSafeInteger(pending.rowId) || pending.rowId < 1) {
    const updated: PendingUnknownOutcome = {
      ...pending,
      detail: `Cannot identify which ${opts.rowLabel} to check. The lock remains active; check the Lightning Box actions log before taking further action.`,
    };
    opts.unknownOutcomes.set(target, updated);
    opts.setWriteNotice(updated);
    opts.setReloading(false);
    return;
  }

  const rowId = pending.rowId;
  const beforeId = unknownRowLookupBeforeId(rowId);
  const { stamp, signal } = opts.guard.begin(`${opts.page}:unknown-check:${rowId}`);
  opts.setReloading(true);

  try {
    const rows = await opts.fetchRows(beforeId, signal);
    if (!opts.guard.isCurrent(stamp)) {
      return;
    }
    opts.onLoaded();
    opts.setReloading(false);

    const check = resolveUnknownRowCheck(rowId, rows);
    if (!check.release) {
      const updated: PendingUnknownOutcome = {
        ...pending,
        detail: `Reload succeeded, but ${opts.rowLabel} #${rowId} was not in the response. The lock remains active; check the Lightning Box actions log before taking further action.`,
      };
      opts.unknownOutcomes.set(target, updated);
      opts.setWriteNotice(updated);
      return;
    }

    opts.unknownOutcomes.clear(target);
    opts.setUnknownLocked(false);
    opts.setWriteNotice({
      kind: "closed",
      badge: "State reloaded",
      subject: opts.subjectForRow(check.row),
      summary: opts.describeRow(check.row),
    });
    opts.reloadCurrentList();
  } catch (err) {
    if (!opts.guard.isCurrent(stamp)) {
      return;
    }
    opts.setReloading(false);
    if (isNotFoundError(err)) {
      opts.onNotFound?.();
    }
    const message = describeLoadError(err, `Failed to check ${opts.rowLabel} #${rowId} on Dunder.`);
    if (message !== null) {
      const updated: PendingUnknownOutcome = {
        ...pending,
        detail: `Could not verify ${opts.rowLabel} #${rowId}: ${message} The lock remains active.`,
      };
      opts.unknownOutcomes.set(target, updated);
      opts.setWriteNotice(updated);
    }
  }
}
