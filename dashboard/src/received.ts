/**
 * What the request page may say about the amount received.
 *
 * `receivedMsat` is the sum of the payment parts Dunder has recorded as settled. It is the
 * amount received only once every part is final, and parts are recorded only after lnd has
 * reported the invoice settled. An operator decides between a refund and a payout from this
 * statement, so it says "shortfall" or "full amount" only when that is known, and says what
 * is missing otherwise.
 */

import { formatMsatAsSat } from "./amounts.ts";
import type { HtlcResolution, RequestState } from "./api.ts";

export interface ReceivedInput {
  readonly state: RequestState;
  readonly receivedMsat: number;
  readonly invoiceAmountMsat: number;
  /** The parts the page lists (at most the first 500). */
  readonly htlcs: readonly {
    readonly resolution: HtlcResolution;
    readonly offchain: boolean | null;
  }[];
  readonly htlcsTruncated: boolean;
}

export interface ReceivedStatement {
  readonly tone: "status-ok" | "status-warn" | "status-danger" | "status-neutral";
  readonly badge: string;
  readonly summary: string;
}

function parts(count: number): string {
  return count === 1 ? "1 payment part" : `${count} payment parts`;
}

export function describeReceived(input: ReceivedInput): ReceivedStatement {
  const { state, receivedMsat, invoiceAmountMsat, htlcs } = input;

  // "Not paid" would say more than Dunder knows: a request can be recorded as cancelled
  // after lnd lost an invoice it had settled (see cancel-settling in docs/admin-api.md).
  if (state === "registered") {
    return {
      tone: "status-neutral",
      badge: "No settled payment recorded",
      summary:
        "No settled payment is recorded for this request. Dunder records the payment and its parts when it sees the invoice settled on lnd.",
    };
  }
  if (state === "cancelled") {
    return {
      tone: "status-neutral",
      badge: "No settled payment recorded",
      summary: "This request was cancelled. No settled payment is recorded for it.",
    };
  }
  if (state === "settling") {
    return {
      tone: "status-warn",
      badge: "Settling",
      summary:
        "Dunder is settling this payment with lnd. Payment parts are recorded only when lnd reports the invoice settled, so what was received is not known yet.",
    };
  }

  // settled, opened, review, refunded: lnd reported the invoice settled, and Dunder
  // recorded the parts in the same step.
  if (htlcs.length === 0 && !input.htlcsTruncated) {
    return {
      tone: "status-danger",
      badge: "Inconsistent record",
      summary:
        "No payment parts are recorded, although lnd settled this request's invoice and Dunder records the parts in the same step. Find out why before acting on this request.",
    };
  }
  const pending = htlcs.filter((htlc) => htlc.resolution === "pending").length;
  if (pending > 0) {
    return {
      tone: "status-warn",
      badge: "Not final",
      summary: `${parts(pending)} still pending, so what was received is not final. Recorded as settled so far: ${formatMsatAsSat(receivedMsat)}.`,
    };
  }
  // A channel is only opened, and a refund only recorded, once no part is pending. For the
  // other states a list cut off at 500 parts cannot show that.
  const finalByState = state === "opened" || state === "refunded";
  if (input.htlcsTruncated && !finalByState) {
    return {
      tone: "status-warn",
      badge: "Cannot tell",
      summary: `Only the first ${htlcs.length} payment parts are listed, so this page cannot tell whether a part is still pending. Recorded as settled so far: ${formatMsatAsSat(receivedMsat)}.`,
    };
  }
  if (!Number.isSafeInteger(receivedMsat) || !Number.isSafeInteger(invoiceAmountMsat)) {
    return {
      tone: "status-warn",
      badge: "Cannot compare",
      summary: "These amounts are too large for this page to compare exactly.",
    };
  }

  // What the sum of settled parts does not show.
  const onChain = htlcs.filter(
    (htlc) => htlc.resolution === "settled" && htlc.offchain === false,
  ).length;
  let caveat = "";
  if (onChain > 0) {
    caveat += ` ${parts(onChain)} of that sum ${onChain === 1 ? "was" : "were"} claimed on-chain: such a claim can still be replaced by a chain reorganisation, and Dunder paid the on-chain fees for it, so it received less than the part's amount. Check how deep the claim is confirmed.`;
  }
  if (input.htlcsTruncated) {
    caveat += ` Only the first ${htlcs.length} payment parts are listed, so a part claimed on-chain beyond the list would not show here.`;
  }

  if (receivedMsat < invoiceAmountMsat) {
    return {
      tone: "status-danger",
      badge: onChain > 0 ? "Shortfall, part claimed on-chain" : "Shortfall",
      summary: `No payment part is pending, and the settled parts add up to ${formatMsatAsSat(invoiceAmountMsat - receivedMsat)} less than the invoice amount.${caveat}`,
    };
  }

  const over =
    receivedMsat > invoiceAmountMsat
      ? ` and ${formatMsatAsSat(receivedMsat - invoiceAmountMsat)} more`
      : "";
  const full = receivedMsat > invoiceAmountMsat ? "Full amount (overpaid)" : "Full amount";
  return {
    tone: caveat === "" ? "status-ok" : "status-warn",
    badge: onChain > 0 ? `${full}, part claimed on-chain` : full,
    summary: `No payment part is pending, and the settled parts add up to the invoice amount${over}.${caveat}`,
  };
}
