/**
 * What to do with an answer from `GET /admin/api/session` while a session is on screen.
 *
 * Several requests for the session can be under way at once (the overview asks on every
 * refresh, every other page asks once after it has loaded), and their answers can arrive
 * in any order. The session cookie is shared by all tabs of the browser, so an answer can
 * also be about a session this page has never shown.
 */

import type { SessionResponse } from "./api.ts";

export type SessionAnswer =
  /** The session on screen, as new as or newer than what is shown: show it. */
  | "current"
  /** The session on screen, but read before what is shown: drop it. */
  | "older"
  /** Another session (another tab signed in): the page must start again. */
  | "different";

export function judgeSessionAnswer(
  shown: SessionResponse,
  answer: SessionResponse,
): SessionAnswer {
  if (answer.admin.pubkey !== shown.admin.pubkey || answer.createdAt !== shown.createdAt) {
    return "different";
  }
  // Dunder only ever moves `last_seen_at` forward, so the smaller one was read earlier.
  return answer.lastSeenAt < shown.lastSeenAt ? "older" : "current";
}

/**
 * Where an admin can see whether a write was recorded. Adding and removing an admin are not
 * in the audit log (`GET /admin/api/actions`), only in the server log; the list of admins
 * shows who is an admin now, which a later change can have altered again.
 */
const WHERE_TO_CHECK =
  "The Admin actions page (and Lightning Box Actions) lists recorded actions; an admin added or removed is not listed there, only in Dunder's log (the Admins page shows the admins as they are now).";

export interface SessionRestartNoticeInput {
  /** Why the signed-in view is restarting. */
  readonly cause: "session-answer" | "acting-admin-mismatch";
  /** True when the browser's session now belongs to a different admin than the one shown. */
  readonly adminChanged: boolean;
  /** True when a write sent under the previous session epoch is still in flight. */
  readonly writeInFlight: boolean;
  /** Number of pending "outcome not known" entries dropped when retiring the previous store. */
  readonly droppedUnknownCount: number;
}

/**
 * Operator notice to show after restarting the signed-in view, covering both restart paths
 * (`judgeSessionAnswer` returning `"different"` and `ACTING_ADMIN_MISMATCH` refusals), any
 * write still in flight for the retiring epoch, and any pending "outcome not known" entries
 * dropped when the previous view's store was retired.
 */
export function describeSessionRestartNotice(input: SessionRestartNoticeInput): string | null {
  const parts: string[] = [];

  if (input.cause === "acting-admin-mismatch") {
    if (input.adminChanged) {
      parts.push(
        "This browser is now signed in as another admin. The action you confirmed was refused and not recorded.",
      );
    } else {
      parts.push("The action you confirmed was refused and not recorded.");
    }
  } else if (input.adminChanged) {
    parts.push("This browser is now signed in as another admin.");
  } else if (input.writeInFlight || input.droppedUnknownCount > 0) {
    parts.push("This browser started a new admin session.");
  } else {
    return null;
  }

  if (input.writeInFlight) {
    parts.push(
      `A write was in progress when the session changed; check whether it was recorded before doing anything else. ${WHERE_TO_CHECK}`,
    );
  }

  if (input.droppedUnknownCount > 0) {
    parts.push(
      input.droppedUnknownCount === 1
        ? `1 action had an unknown outcome and is no longer marked on its page; before repeating anything, check whether it was recorded.${input.writeInFlight ? "" : ` ${WHERE_TO_CHECK}`}`
        : `${input.droppedUnknownCount} actions had unknown outcomes and are no longer marked on their pages; before repeating anything, check whether they were recorded.${input.writeInFlight ? "" : ` ${WHERE_TO_CHECK}`}`,
    );
  }

  return parts.join(" ");
}

/**
 * Operator notice shown on the login view after logging out. When a write was in flight for
 * the session being ended, warns the admin to check after logging in again whether it was
 * recorded.
 */
export function describeLogoutNotice(writeInFlight: boolean): string {
  if (!writeInFlight) {
    return "Logged out.";
  }
  return `Logged out. An action was being sent; after logging in again, check whether it was recorded. ${WHERE_TO_CHECK}`;
}

/**
 * Login notice after the session ended (`401`) while a write other than the request that
 * got the `401` was still waiting for its answer: that answer will reach nobody.
 */
export function describeSessionEndedNotice(base: string, otherWriteInFlight: boolean): string {
  if (!otherWriteInFlight) {
    return base;
  }
  return `${base} An action was being sent when the session ended; after logging in again, check whether it was recorded. ${WHERE_TO_CHECK}`;
}
