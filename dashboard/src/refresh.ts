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
 * Neither browser clock measures "time since the last input" by itself. The wall clock
 * (`Date.now()`) can be set back, which makes old input look recent. The forward-only
 * clock (`performance.now()`) can stand still while the computer sleeps, which does the
 * same. So both are read, and the page counts as idle as soon as either shows the window
 * has passed, or shows input that appears to lie in the future.
 */

export const REFRESH_INTERVAL_MS = 15_000;
export const ACTIVITY_WINDOW_MS = 5 * 60_000;

/** One reading of both clocks, taken together. */
export interface ClockReading {
  /** `performance.now()`: only moves forward, may stand still during sleep. */
  readonly monoMs: number;
  /** `Date.now()`: keeps counting during sleep, may be set back or forward. */
  readonly wallMs: number;
}

export function readClocks(): ClockReading {
  return { monoMs: performance.now(), wallMs: Date.now() };
}

/**
 * True when `windowMs` or more have passed since `since` on either clock, or when `since`
 * appears to lie in the future on either.
 */
export function windowPassed(since: ClockReading, now: ClockReading, windowMs: number): boolean {
  const elapsed = [now.monoMs - since.monoMs, now.wallMs - since.wallMs];
  return elapsed.some((ms) => ms < 0 || ms >= windowMs);
}

export type RefreshDecision =
  | { readonly shouldRefresh: true; readonly reason: "active" }
  | { readonly shouldRefresh: false; readonly reason: "hidden" | "idle" };

export interface RefreshCheckInput {
  readonly visible: boolean;
  readonly now: ClockReading;
  /** When the last pointer, key or touch input on the page happened; `null` before any. */
  readonly lastActivity: ClockReading | null;
  readonly activityWindowMs?: number;
}

/**
 * Pure decision function: determines whether a scheduled overview poll should run now.
 */
export function decideAutoRefresh(input: RefreshCheckInput): RefreshDecision {
  if (!input.visible) {
    return { shouldRefresh: false, reason: "hidden" };
  }
  if (input.lastActivity === null) {
    return { shouldRefresh: false, reason: "idle" };
  }
  const windowMs = input.activityWindowMs ?? ACTIVITY_WINDOW_MS;
  if (windowPassed(input.lastActivity, input.now, windowMs)) {
    return { shouldRefresh: false, reason: "idle" };
  }
  return { shouldRefresh: true, reason: "active" };
}
