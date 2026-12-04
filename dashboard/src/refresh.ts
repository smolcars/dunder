/**
 * Auto-refresh policy that avoids defeating the server's 30-minute idle timeout.
 *
 * Because same-origin GET requests carry `Sec-Fetch-Site: same-origin`, Dunder counts
 * them as session activity. Refreshing unconditionally would keep an unattended browser
 * tab logged in for the full 12-hour absolute timeout. We therefore refresh only while
 * the tab is visible AND the operator has interacted with the page within the last
 * 5 minutes.
 */

export const REFRESH_INTERVAL_MS = 15_000;
export const ACTIVITY_WINDOW_MS = 5 * 60_000;

export type RefreshDecision =
  | { readonly shouldRefresh: true; readonly reason: "active" }
  | { readonly shouldRefresh: false; readonly reason: "hidden" | "idle" };

export interface RefreshCheckInput {
  readonly visible: boolean;
  readonly nowMs: number;
  readonly lastActivityMs: number;
  readonly activityWindowMs?: number;
}

/**
 * Pure decision function: determines whether a scheduled overview poll should run now.
 */
export function decideAutoRefresh(input: RefreshCheckInput): RefreshDecision {
  if (!input.visible) {
    return { shouldRefresh: false, reason: "hidden" };
  }
  const windowMs = input.activityWindowMs ?? ACTIVITY_WINDOW_MS;
  const elapsed = input.nowMs - input.lastActivityMs;
  if (elapsed >= windowMs) {
    return { shouldRefresh: false, reason: "idle" };
  }
  return { shouldRefresh: true, reason: "active" };
}
