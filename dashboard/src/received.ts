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

  if (state === "registered") {
    return {
      tone: "status-neutral",
      badge: "Not paid",
      summary:
        "No payment has been settled for this request. Payment parts are recorded only after the invoice is settled.",
    };
  }
  if (state === "cancelled") {
    return {
      tone: "status-neutral",
      badge: "Not paid",
      summary: "This request was cancelled. No settled payment is recorded for it.",
    };
  }
  if (state === "settling") {
    return {
      tone: "status-warn",
      badge: "Settling",
      summary:
        "Dunder is settling this payment with lnd. Payment parts are recorded only after lnd reports the invoice settled, so what was received is not known yet.",
    };
  }

  // settled, opened, review, refunded: lnd reported the invoice settled.
  const pending = htlcs.filter((htlc) => htlc.resolution === "pending").length;
  if (pending > 0) {
    return {
      tone: "status-warn",
      badge: "Not final",
      summary: `${parts(pending)} still pending, so what was received is not final. Recorded as settled so far: ${formatMsatAsSat(receivedMsat)}.`,
    };
  }
  if (input.htlcsTruncated) {
    return {
      tone: "status-warn",
      badge: "Cannot tell",
      summary: `Only the first ${htlcs.length} payment parts are listed, so this page cannot tell whether every part is final. Recorded as settled so far: ${formatMsatAsSat(receivedMsat)}.`,
    };
  }
  if (htlcs.length === 0) {
    return {
      tone: "status-warn",
      badge: "Not recorded",
      summary:
        "No payment parts are recorded for this request. Dunder records them after the invoice settles; refresh to see them.",
    };
  }
  if (!Number.isSafeInteger(receivedMsat) || !Number.isSafeInteger(invoiceAmountMsat)) {
    return {
      tone: "status-warn",
      badge: "Cannot compare",
      summary: "These amounts are too large for this page to compare exactly.",
    };
  }

  if (receivedMsat < invoiceAmountMsat) {
    return {
      tone: "status-danger",
      badge: "Shortfall",
      summary: `Every payment part is final, and the settled parts add up to ${formatMsatAsSat(invoiceAmountMsat - receivedMsat)} less than the invoice amount.`,
    };
  }

  const over =
    receivedMsat > invoiceAmountMsat
      ? ` and ${formatMsatAsSat(receivedMsat - invoiceAmountMsat)} more`
      : "";
  const onChain = htlcs.filter(
    (htlc) => htlc.resolution === "settled" && htlc.offchain === false,
  ).length;
  if (onChain > 0) {
    return {
      tone: "status-warn",
      badge: "Full amount, claimed on-chain",
      summary: `Every payment part is final, and the settled parts add up to the invoice amount${over}. But ${parts(onChain)} ${onChain === 1 ? "was" : "were"} claimed on-chain: such a claim can still be replaced by a chain reorganisation, and Dunder paid the on-chain fees for it, so it received less than the part's amount. Check how deep the claim is confirmed.`,
    };
  }
  return {
    tone: "status-ok",
    badge: receivedMsat > invoiceAmountMsat ? "Full amount (overpaid)" : "Full amount",
    summary: `Every payment part is final, and the settled parts add up to the invoice amount${over}.`,
  };
}
