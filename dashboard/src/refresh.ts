/**
 * Auto-refresh policy that avoids defeating the server's 30-minute idle timeout.
 *
 * Because same-origin GET requests carry `Sec-Fetch-Site: same-origin`, Dunder counts
 * them as session activity. Refreshing unconditionally would keep an unattended browser
 * tab logged in for the full 12-hour absolute timeout. We therefore refresh only while
 * the tab is visible AND the operator has interacted with the page within the last
 * 5 minutes. Opening the page is not an interaction: a browser that restores a tab with a
 * valid cookie loads the data once and then waits for real input.
 *
 * Times here are readings of a clock that only moves forward (`performance.now()`), not of
 * the wall clock: a wall clock set back an hour would make old input look recent for an
 * hour. As a second guard, input that appears to lie in the future counts as idle.
 */

export const REFRESH_INTERVAL_MS = 15_000;
export const ACTIVITY_WINDOW_MS = 5 * 60_000;

export type RefreshDecision =
  | { readonly shouldRefresh: true; readonly reason: "active" }
  | { readonly shouldRefresh: false; readonly reason: "hidden" | "idle" };

export interface RefreshCheckInput {
  readonly visible: boolean;
  /** Now, on the same forward-only clock as `lastActivityMs`. */
  readonly nowMs: number;
  /** Time of the last pointer, key or touch input on the page; `null` before any. */
  readonly lastActivityMs: number | null;
  readonly activityWindowMs?: number;
}

/**
 * Pure decision function: determines whether a scheduled overview poll should run now.
 */
export function decideAutoRefresh(input: RefreshCheckInput): RefreshDecision {
  if (!input.visible) {
    return { shouldRefresh: false, reason: "hidden" };
  }
  if (input.lastActivityMs === null) {
    return { shouldRefresh: false, reason: "idle" };
  }
  const windowMs = input.activityWindowMs ?? ACTIVITY_WINDOW_MS;
  const elapsed = input.nowMs - input.lastActivityMs;
  if (elapsed < 0 || elapsed >= windowMs) {
    return { shouldRefresh: false, reason: "idle" };
  }
  return { shouldRefresh: true, reason: "active" };
}
