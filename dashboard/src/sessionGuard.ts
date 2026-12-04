/**
 * Pure session-epoch and self-removal coordinator for global `401 UNAUTHORIZED` handling.
 *
 * Rules:
 * 1. Every request captures `currentEpoch()` when it starts. A `401` from an older epoch is
 *    ignored so a late `401` can never sign out a newer session.
 * 2. While the `DELETE /admin/api/admins/<self>` request that removes the signed-in admin's
 *    own key is in flight, a `401` on any other request (admins list, session deadline
 *    refresh, overview refresh) is recorded but does not replace the self-removal's outcome.
 * 3. When that self-removal DELETE settles:
 *    - `done` -> login view with the self-removal notice.
 *    - `unauthorized` (`401` on the DELETE itself) -> `SELF_REMOVAL_UNAUTHORIZED_NOTICE`:
 *      the removal may have been recorded by a first copy of the request that the browser
 *      then sent again by itself.
 *    - `refused` together with a `401` seen meanwhile -> session has ended; go to the login
 *      view with the session-ended notice (or `SELF_REMOVAL_UNKNOWN_AFTER_401_NOTICE` if an
 *      earlier self-removal in this epoch already ended `unknown`) instead of staying on the
 *      admins page.
 *    - `refused` without a `401` -> stay on the admins view (`null`).
 *    - `unknown` together with a `401` seen meanwhile -> login view with
 *      `SELF_REMOVAL_UNKNOWN_AFTER_401_NOTICE`.
 *    - `unknown` without a `401` seen meanwhile -> stay on the admins view (`null`) and
 *      remember the uncertain self-removal for the rest of the current session epoch (never
 *      cleared by later reads, because a removal Dunder had begun can still commit after
 *      successful reads). Any `401` arriving before the epoch advances transitions to the
 *      login view with `SELF_REMOVAL_UNKNOWN_AFTER_401_NOTICE`.
 */

export const SESSION_ENDED_NOTICE = "Your session expired or was revoked. Log in again.";
export const SELF_REMOVED_NOTICE = "You removed your own admin key and have been signed out.";
export const SELF_REMOVAL_UNKNOWN_AFTER_401_NOTICE =
  "Your session expired or was revoked. Earlier in this session, a removal of your own admin key ended without a known outcome and may have been recorded; if it was, this key cannot log in until an admin adds it again.";
/**
 * The `DELETE` of the admin's own key was itself answered `401`. Either the session had
 * ended before it arrived (nothing recorded), or a removal was recorded, which ends the
 * session: a first copy of this request that the browser then sent again by itself, or an
 * earlier removal in this session whose outcome was not known. The notice covers all of
 * these and does not say when the session ended.
 */
export const SELF_REMOVAL_UNAUTHORIZED_NOTICE =
  "Your session expired or was revoked. A removal of your own admin key that was sent in this session may have been recorded; if it was, this key cannot log in until an admin adds it again.";

export type SelfRemovalOutcomeKind = "done" | "refused" | "unknown" | "unauthorized";

interface InFlightSelfRemoval {
  readonly epoch: number;
  sawOtherUnauthorized: boolean;
}

export class SessionAuthGuard {
  private epoch = 0;
  private selfRemoval: InFlightSelfRemoval | null = null;
  private pendingUnknownSelfRemovalEpoch: number | null = null;

  currentEpoch(): number {
    return this.epoch;
  }

  /** Advances the session epoch (whenever the session on screen ends or is replaced). */
  advanceEpoch(): number {
    this.epoch += 1;
    this.selfRemoval = null;
    this.pendingUnknownSelfRemovalEpoch = null;
    return this.epoch;
  }

  /**
   * Records that a self-removal DELETE is starting under the current session epoch and
   * returns that epoch so `finishSelfRemoval` can match it.
   */
  beginSelfRemoval(): number {
    const epoch = this.epoch;
    this.selfRemoval = { epoch, sawOtherUnauthorized: false };
    return epoch;
  }

  /**
   * Handles a `401 UNAUTHORIZED` from a request that started under `requestEpoch`.
   * Returns the login notice if the UI should switch to the login view now, or `null` if
   * the `401` must be ignored (stale epoch) or deferred (self-removal in flight).
   */
  handleUnauthorized(requestEpoch: number): string | null {
    if (requestEpoch !== this.epoch) {
      return null;
    }
    if (this.selfRemoval !== null && this.selfRemoval.epoch === this.epoch) {
      this.selfRemoval.sawOtherUnauthorized = true;
      return null;
    }
    const notice =
      this.pendingUnknownSelfRemovalEpoch === this.epoch
        ? SELF_REMOVAL_UNKNOWN_AFTER_401_NOTICE
        : SESSION_ENDED_NOTICE;
    this.advanceEpoch();
    return notice;
  }

  /**
   * Resolves an in-flight self-removal DELETE that started under `requestEpoch`.
   * Returns the login notice if the UI should switch to the login view, or `null` if the
   * current view should keep handling the outcome (e.g. `refused` with no `401`, `unknown`
   * with no `401`, or a stale epoch).
   */
  finishSelfRemoval(requestEpoch: number, outcomeKind: SelfRemovalOutcomeKind): string | null {
    if (requestEpoch !== this.epoch) {
      return null;
    }
    const sawOther401 =
      this.selfRemoval !== null &&
      this.selfRemoval.epoch === this.epoch &&
      this.selfRemoval.sawOtherUnauthorized;
    const hadPendingUnknown = this.pendingUnknownSelfRemovalEpoch === this.epoch;
    const sessionEndedNotice = hadPendingUnknown
      ? SELF_REMOVAL_UNKNOWN_AFTER_401_NOTICE
      : SESSION_ENDED_NOTICE;
    this.selfRemoval = null;

    if (outcomeKind === "done") {
      this.advanceEpoch();
      return SELF_REMOVED_NOTICE;
    }
    if (outcomeKind === "unauthorized") {
      this.advanceEpoch();
      return SELF_REMOVAL_UNAUTHORIZED_NOTICE;
    }
    if (outcomeKind === "unknown") {
      if (sawOther401) {
        this.advanceEpoch();
        return SELF_REMOVAL_UNKNOWN_AFTER_401_NOTICE;
      }
      this.pendingUnknownSelfRemovalEpoch = this.epoch;
      return null;
    }
    if (outcomeKind === "refused" && sawOther401) {
      this.advanceEpoch();
      return sessionEndedNotice;
    }
    return null;
  }
}
