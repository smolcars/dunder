/**
 * Pure presentation helpers for status pills, action labels, and verdict explanations.
 *
 * Every explanation here is drawn directly from `docs/admin-api.md` and `docs/design.md`.
 */

import type {
  AdminActionKind,
  BoxAdminActionKind,
  BoxPaymentState,
  BoxWithdrawalState,
  ChannelJudgement,
  HtlcResolution,
  OpenAttemptState,
  RequestState,
  VerdictStatus,
} from "./api.ts";

export type PillTone = "status-ok" | "status-warn" | "status-danger" | "status-neutral";

export function requestStateTone(state: RequestState): PillTone {
  switch (state) {
    case "opened":
      return "status-ok";
    case "review":
      return "status-danger";
    case "settled":
    case "settling":
      return "status-warn";
    case "registered":
    case "cancelled":
    case "refunded":
      return "status-neutral";
  }
}

export function openAttemptStateTone(state: OpenAttemptState): PillTone {
  switch (state) {
    case "opened":
      return "status-ok";
    case "unknown":
      return "status-danger";
    case "reserved":
    case "sent":
      return "status-warn";
    case "cancelled":
      return "status-neutral";
  }
}

export function htlcResolutionTone(resolution: HtlcResolution, offchain: boolean | null): PillTone {
  if (resolution === "failed") {
    return "status-danger";
  }
  if (resolution === "pending") {
    return "status-warn";
  }
  // Settled on-chain sends a request to `review` and requires operator verification.
  return offchain === false ? "status-warn" : "status-ok";
}

export function htlcOffchainLabel(offchain: boolean | null): string {
  if (offchain === null) {
    return "Not yet final";
  }
  return offchain ? "In channel (off-chain)" : "On-chain";
}

export function judgementTone(judgement: ChannelJudgement): PillTone {
  switch (judgement) {
    case "attemptMemo":
      return "status-ok";
    case "unexplained":
      return "status-danger";
    case "otherAttemptMemo":
      return "status-warn";
    case "baseline":
    case "acknowledged":
    case "recordedElsewhere":
      return "status-neutral";
  }
}

export function judgementLabel(judgement: ChannelJudgement): string {
  switch (judgement) {
    case "attemptMemo":
      return "This attempt's memo";
    case "otherAttemptMemo":
      return "Other attempt's memo";
    case "baseline":
      return "In baseline";
    case "acknowledged":
      return "Acknowledged";
    case "recordedElsewhere":
      return "Recorded elsewhere";
    case "unexplained":
      return "Unexplained";
  }
}

/**
 * A channel carrying the attempt's memo is good news only for an attempt already recorded
 * as opened. For an `unknown` or cancelled attempt it means the attempt did open a channel
 * and an admin has to act.
 */
export function verdictTone(status: VerdictStatus, attemptState: OpenAttemptState): PillTone {
  switch (status) {
    case "clean":
      return "status-ok";
    case "matchingMemo":
      return attemptState === "opened" ? "status-ok" : "status-warn";
    case "matchingMemoInClosingChannel":
      return "status-warn";
    case "corruptBaseline":
    case "unidentifiedPeerChannel":
    case "unexpectedOpenChannel":
    case "unexpectedClosedChannel":
      return "status-danger";
  }
}

/**
 * Plain-language one-line explanation of each `verdict.status`, taken directly from
 * `docs/admin-api.md` and `docs/design.md`.
 */
export function verdictExplanation(status: VerdictStatus): string {
  switch (status) {
    case "clean":
      return "No channel carries this attempt's memo, and every channel with the wallet is explained by the attempt's baselines or acknowledged channels.";
    case "matchingMemo":
      return "An open or pending-open channel carries this attempt's memo (dunder-payout:<attempt id>).";
    case "matchingMemoInClosingChannel":
      return "A closing channel carries this attempt's memo (dunder-payout:<attempt id>); reconciliation will not release the attempt automatically.";
    case "corruptBaseline":
      return "One or both stored channel baselines could not be parsed cleanly, so reconciliation cannot release this attempt.";
    case "unidentifiedPeerChannel":
      return "lnd reported a channel with this wallet without a channel point, so reconciliation cannot verify it against the baselines.";
    case "unexpectedOpenChannel":
      return "An open or pending-open channel with this wallet is not in this attempt's open baseline or acknowledged channels.";
    case "unexpectedClosedChannel":
      return "A closing or closed channel with this wallet is not in this attempt's baselines or acknowledged channels (lnd does not return memos for closed channels).";
  }
}

export function actionKindLabel(action: AdminActionKind): string {
  switch (action) {
    case "pause_channel_opening":
      return "Pause channel opening";
    case "resume_channel_opening":
      return "Resume channel opening";
    case "refund_request":
      return "Record manual refund";
    case "return_to_settled":
      return "Return to settled";
    case "acknowledge_channel":
      return "Acknowledge channel";
    case "mark_attempt_opened":
      return "Mark attempt opened";
    case "cancel_settling_request":
      return "Cancel settling request";
  }
}

/**
 * Extracts a 32-character lower-case hex attempt id from a `dunder-payout:<id>` channel memo,
 * or returns `null` if the memo does not carry one.
 */
export function parsePayoutMemoAttemptId(memo: string): string | null {
  const prefix = "dunder-payout:";
  if (!memo.startsWith(prefix)) {
    return null;
  }
  const rest = memo.slice(prefix.length);
  return /^[0-9a-f]{32}$/.test(rest) ? rest : null;
}

export function boxPaymentStateTone(state: BoxPaymentState): PillTone {
  switch (state) {
    case "credited":
      return "status-ok";
    case "review":
      return "status-danger";
    case "settled":
      return "status-warn";
    case "unpaid":
    case "expired":
      return "status-neutral";
  }
}

export function boxWithdrawalStateTone(state: BoxWithdrawalState): PillTone {
  switch (state) {
    case "paid":
      return "status-ok";
    case "unknown":
      return "status-danger";
    case "reserved":
    case "sent":
      return "status-warn";
    case "failed":
      return "status-neutral";
  }
}

export function boxActionKindLabel(action: BoxAdminActionKind): string {
  switch (action) {
    case "pause":
      return "Pause Lightning Box";
    case "resume":
      return "Resume Lightning Box";
    case "pause_withdrawals":
      return "Pause withdrawals";
    case "resume_withdrawals":
      return "Resume withdrawals";
    case "block_user":
      return "Block user";
    case "unblock_user":
      return "Unblock user";
    case "remove_user":
      return "Remove user";
    case "credit_payment":
      return "Credit payment";
    case "fail_withdrawal":
      return "Record withdrawal failed";
  }
}
