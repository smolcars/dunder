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
 * Operator notice to show after restarting the signed-in view because `judgeSessionAnswer`
 * returned `"different"`. When a write was in flight while the session changed, tells the
 * operator to check whether that write was recorded.
 */
export function describeSessionChangeNotice(
  shown: SessionResponse,
  answer: SessionResponse,
  writeInFlight: boolean,
): string | null {
  const adminChanged = answer.admin.pubkey !== shown.admin.pubkey;
  if (adminChanged) {
    return writeInFlight
      ? "This browser is now signed in as another admin. A write was in progress when the session changed; check whether it was recorded before doing anything else."
      : "This browser is now signed in as another admin.";
  }
  if (writeInFlight) {
    return "This browser started a new admin session. A write was in progress when the session changed; check whether it was recorded before doing anything else.";
  }
  return null;
}
