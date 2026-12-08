/**
 * Pure Lightning Box dashboard rules:
 * - user search input classification (matching `parse_box_users_query` on the server);
 * - payment credit eligibility and exact BigInt sum of settled HTLC parts;
 * - withdrawal fail eligibility (`unknown` state only);
 * - user removal eligibility (no payment or withdrawal rows shown in detail).
 *
 * The server always enforces every precondition inside the write transaction.
 */

import type {
  BoxPayment,
  BoxPaymentPart,
  BoxUserDetailResponse,
  BoxWithdrawal,
} from "./api.ts";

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
