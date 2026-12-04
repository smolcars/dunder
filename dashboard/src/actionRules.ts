/**
 * Pure rules deciding which operator actions are offered on the request detail page and on
 * each channel row of the open attempt detail page, together with plain reasons when an action
 * is ruled out by the state currently on screen.
 *
 * These checks are a convenience from data that may be stale; the server always checks every
 * precondition again inside the write transaction. Rules here must never hide an action the
 * server could accept.
 */

import type {
  ObservedChannelJudgement,
  OpenAttemptDetailResponse,
  RequestDetailResponse,
} from "./api.ts";

export type ActionEligibility =
  | { readonly offered: true }
  | { readonly offered: false; readonly reason: string };

export interface RequestActionsAvailability {
  /** Whether the request page should show an actions panel at all. */
  readonly hasAnySection: boolean;
  readonly refund: ActionEligibility | null;
  readonly returnToSettled: ActionEligibility | null;
  readonly cancelSettling: ActionEligibility | null;
}

const BLOCKING_ATTEMPT_STATES = new Set(["reserved", "sent", "unknown", "opened"]);

/**
 * Decides which operator actions apply to a request detail snapshot.
 *
 * Returns `null` for actions that do not apply to the request's state at all (for example,
 * cancel-settling on a `review` request), and `{ offered: false, reason }` when an action
 * conceptually belongs to this state (or settled receive) but is ruled out by current data.
 */
export function getRequestActionsAvailability(
  detail: RequestDetailResponse,
): RequestActionsAvailability {
  const { request, receivedMsat, htlcs, htlcsTruncated, openAttempts } = detail;
  const hasPendingPart = htlcs.some((h) => h.resolution === "pending");
  const blockingAttempt = openAttempts.find((a) => BLOCKING_ATTEMPT_STATES.has(a.state));

  // Record refund
  let refund: ActionEligibility | null = null;
  if (request.state === "review" || (request.state === "settled" && request.kind === "purchase")) {
    if (hasPendingPart) {
      refund = {
        offered: false,
        reason: "Refund: not possible while a payment part is pending.",
      };
    } else if (blockingAttempt !== undefined) {
      refund = {
        offered: false,
        reason: `Refund: not possible while an open attempt is in "${blockingAttempt.state}" state.`,
      };
    } else {
      refund = { offered: true };
    }
  } else if (request.state === "settled" && request.kind === "receive") {
    refund = {
      offered: false,
      reason:
        "Refund: not offered for a settled receive-on-demand request (the payout is the wallet's money and is paid via the channel).",
    };
  }

  // Return to settled
  let returnToSettled: ActionEligibility | null = null;
  if (request.state === "review") {
    if (hasPendingPart) {
      returnToSettled = {
        offered: false,
        reason: "Return to settled: not possible while a payment part is pending.",
      };
    } else if (htlcsTruncated) {
      returnToSettled = {
        offered: false,
        reason:
          "Return to settled: the list of payment parts is truncated, so this page cannot confirm that no part is pending.",
      };
    } else if (blockingAttempt !== undefined) {
      returnToSettled = {
        offered: false,
        reason: `Return to settled: not possible while an open attempt is in "${blockingAttempt.state}" state.`,
      };
    } else if (
      Number.isSafeInteger(receivedMsat) &&
      Number.isSafeInteger(request.invoiceAmountMsat) &&
      receivedMsat < request.invoiceAmountMsat
    ) {
      returnToSettled = {
        offered: false,
        reason:
          "Return to settled: settled payment parts are less than the invoice amount (shortfall); the request must be refunded instead.",
      };
    } else {
      returnToSettled = { offered: true };
    }
  }

  // Cancel settling
  let cancelSettling: ActionEligibility | null = null;
  if (request.state === "settling") {
    cancelSettling = { offered: true };
  }

  return {
    hasAnySection: refund !== null || returnToSettled !== null || cancelSettling !== null,
    refund,
    returnToSettled,
    cancelSettling,
  };
}

export interface OpenAttemptActionsAvailability {
  readonly acknowledge: ActionEligibility;
  readonly markOpened: ActionEligibility;
}

/**
 * Attempt-level preconditions for `acknowledge-channel` and `mark-opened`.
 */
export function getOpenAttemptActionsAvailability(
  detail: OpenAttemptDetailResponse,
): OpenAttemptActionsAvailability {
  const { openAttempt, requestId, requestState, baselinesParse, lndAvailable } = detail;

  const attemptEligible =
    openAttempt.state === "unknown" ||
    (openAttempt.state === "cancelled" && openAttempt.failureKind !== null);

  if (!attemptEligible) {
    const reason =
      openAttempt.state === "cancelled" && openAttempt.failureKind === null
        ? "This attempt was cancelled before it was sent to lnd; channel resolution actions do not apply."
        : `Channel resolution actions are only available when an attempt is "unknown" or was sent before being cancelled (current state: "${openAttempt.state}").`;
    return {
      acknowledge: { offered: false, reason },
      markOpened: { offered: false, reason },
    };
  }

  if (!baselinesParse) {
    const reason =
      "Neither action is possible while this attempt's stored baselines do not parse (CORRUPT_BASELINE).";
    return {
      acknowledge: { offered: false, reason },
      markOpened: { offered: false, reason },
    };
  }

  if (!lndAvailable) {
    const reason =
      "Channel actions require lnd's current channel list. Refresh once lnd is available.";
    return {
      acknowledge: { offered: false, reason },
      markOpened: { offered: false, reason },
    };
  }

  const acknowledge: ActionEligibility =
    requestState === "settled" || requestState === "review"
      ? { offered: true }
      : {
          offered: false,
          reason: `Acknowledge channel: request #${requestId} is already in "${requestState}" state.`,
        };

  let markOpened: ActionEligibility;
  if (requestState === "settled") {
    markOpened = { offered: true };
  } else if (requestState === "review") {
    markOpened = {
      offered: false,
      reason: `Mark opened: request #${requestId} is in review; return the request to settled first.`,
    };
  } else {
    markOpened = {
      offered: false,
      reason: `Mark opened: request #${requestId} is in "${requestState}" state (must be settled).`,
    };
  }

  return { acknowledge, markOpened };
}

export interface ChannelRowActions {
  readonly acknowledge: boolean;
  readonly markOpened: boolean;
  /** Short muted note when neither action is offered on this row (e.g. "In baseline"). */
  readonly note: string | null;
}

/**
 * Decides which actions to offer on a single row of the wallet channels table on the open
 * attempt detail page.
 */
export function getChannelRowActions(
  detail: OpenAttemptDetailResponse,
  channel: ObservedChannelJudgement,
  attemptAvailability: OpenAttemptActionsAvailability = getOpenAttemptActionsAvailability(detail),
): ChannelRowActions {
  if (channel.channelPoint === null) {
    return { acknowledge: false, markOpened: false, note: "No channel point" };
  }

  const isOpenSide = channel.list === "open" || channel.list === "pendingOpen";
  const hasAnyAttemptMemoChannel = detail.channels.some((c) => c.judgement === "attemptMemo");

  let acknowledge = false;
  if (attemptAvailability.acknowledge.offered) {
    if (
      channel.judgement === "baseline" ||
      channel.judgement === "acknowledged" ||
      channel.judgement === "attemptMemo"
    ) {
      acknowledge = false;
    } else if (
      channel.judgement === "unexplained" &&
      !isOpenSide &&
      channel.capacitySat === detail.openAttempt.capacitySat &&
      channel.initiator !== "wallet"
    ) {
      // Server refuses with CHANNEL_MATCHES_ATTEMPT for closing/closed unexplained channels
      // whose capacity and opener match this attempt.
      acknowledge = false;
    } else {
      acknowledge = true;
    }
  }

  let markOpened = false;
  if (attemptAvailability.markOpened.offered) {
    if (
      channel.judgement === "baseline" ||
      channel.judgement === "acknowledged" ||
      channel.judgement === "recordedElsewhere" ||
      channel.judgement === "otherAttemptMemo"
    ) {
      markOpened = false;
    } else if (isOpenSide && channel.judgement !== "attemptMemo") {
      // Open/pending-open channels carry memos in lnd; without this attempt's memo, server
      // refuses with CHANNEL_LACKS_ATTEMPT_MEMO.
      markOpened = false;
    } else if (channel.capacitySat !== detail.openAttempt.capacitySat) {
      markOpened = false;
    } else if (channel.initiator === "wallet") {
      markOpened = false;
    } else if (hasAnyAttemptMemoChannel && channel.judgement !== "attemptMemo") {
      markOpened = false;
    } else {
      markOpened = true;
    }
  }

  let note: string | null = null;
  if (!acknowledge && !markOpened) {
    if (channel.judgement === "baseline") {
      note = "In baseline";
    } else if (channel.judgement === "acknowledged") {
      note = "Already acknowledged";
    } else if (channel.judgement === "attemptMemo" && !attemptAvailability.markOpened.offered) {
      note = detail.requestState === "review" ? "Return request to settled first" : null;
    }
  }

  return { acknowledge, markOpened, note };
}
