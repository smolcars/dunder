/**
 * Tracks the currently active write submission for a form or view so a late answer from an
 * earlier submission (after resetting the form, leaving the object, navigating away, or
 * disposing the view) can never update state or throw.
 */
export class SubmissionTracker {
  private current: object | null = null;
  private disposed = false;

  /** Starts a new submission and returns its unique token, or `null` if disposed. */
  begin(): object | null {
    if (this.disposed) {
      return null;
    }
    const token = {};
    this.current = token;
    return token;
  }

  /** Returns true iff `token` is still the active submission and the tracker is live. */
  isCurrent(token: object | null): boolean {
    return !this.disposed && token !== null && this.current === token;
  }

  /** Clears the active submission token (on form reset, close, or switching objects). */
  invalidate(): void {
    this.current = null;
  }

  /** Permanently invalidates all submissions when the owning view is disposed. */
  dispose(): void {
    this.disposed = true;
    this.current = null;
  }
}
