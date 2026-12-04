/**
 * Shared pure guard for every confirm (send) button across the dashboard.
 *
 * A double click on "Review…" or "Remove…" can land its second click on the confirm button
 * that the first click just placed under the pointer. Accepting a confirm click only when
 * `event.detail <= 1` (0 for keyboard activation, 1 for a single pointer click; >= 2 for a
 * double or triple click) AND at least `CONFIRM_DELAY_MS` have elapsed since this review step
 * was shown blocks both double clicks and fast pairs of separate single clicks.
 */

export const CONFIRM_DELAY_MS = 600;

export interface ConfirmClickCheck {
  readonly shownAtMs: number | null;
  readonly nowMs: number;
  readonly detail: number;
  readonly delayMs?: number;
}

export function isConfirmClickAllowed(check: ConfirmClickCheck): boolean {
  if (check.shownAtMs === null) {
    return false;
  }
  if (!Number.isFinite(check.detail) || check.detail < 0 || check.detail > 1) {
    return false;
  }
  const required = check.delayMs ?? CONFIRM_DELAY_MS;
  return check.nowMs - check.shownAtMs >= required;
}

/**
 * Stateful timestamp gate backed by `isConfirmClickAllowed`. The timestamp comparison in
 * `allowClick` is the authority; any button `disabled` timer only drives the visual state.
 */
export class ConfirmStepGate {
  private shownAtMs: number | null = null;
  private readonly now: () => number;
  private readonly delayMs: number;

  constructor(now: () => number = () => performance.now(), delayMs = CONFIRM_DELAY_MS) {
    this.now = now;
    this.delayMs = delayMs;
  }

  /** Marks the review step as just shown (or shown again), restarting the delay. */
  markShown(): number {
    const t = this.now();
    this.shownAtMs = t;
    return t;
  }

  /** Clears the active review step timestamp (when leaving review or closing the form). */
  clear(): void {
    this.shownAtMs = null;
  }

  /** Returns true iff the click is accepted to confirm this review step. */
  allowClick(detail: number): boolean {
    return isConfirmClickAllowed({
      shownAtMs: this.shownAtMs,
      nowMs: this.now(),
      detail,
      delayMs: this.delayMs,
    });
  }
}
