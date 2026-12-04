/**
 * Stale- and foreign-response guard for dashboard views.
 *
 * Every view that loads data assigns each request a monotonically increasing sequence number
 * and a logical key describing the target view parameters (id, filter, cursor, window). When
 * leaving a view or changing its target, the previous in-flight request is aborted, and any
 * response that still arrives for an earlier sequence number or another key is dropped.
 */

export interface RequestStamp {
  readonly seq: number;
  readonly key: string;
}

export interface ViewRequestState {
  readonly disposed: boolean;
  readonly activeSeq: number;
  readonly activeKey: string;
}

/**
 * Pure decision: may a response carrying `stamp` land in a view currently in `current`?
 */
export function shouldAcceptResponse(
  stamp: RequestStamp,
  current: ViewRequestState,
): boolean {
  if (current.disposed) {
    return false;
  }
  return stamp.seq === current.activeSeq && stamp.key === current.activeKey;
}

export interface StartedRequest {
  readonly stamp: RequestStamp;
  readonly signal: AbortSignal;
}

/**
 * Per-view request lifecycle tracker built on `shouldAcceptResponse` and `AbortController`.
 */
export class RequestGuard {
  private disposed = false;
  private activeSeq = 0;
  private activeKey = "";
  private activeAbort: AbortController | null = null;

  /**
   * Starts a new request for `key`, aborting any previous in-flight request.
   */
  begin(key: string): StartedRequest {
    if (this.activeAbort !== null) {
      this.activeAbort.abort();
      this.activeAbort = null;
    }
    this.activeSeq += 1;
    this.activeKey = key;
    const controller = new AbortController();
    this.activeAbort = controller;
    if (this.disposed) {
      controller.abort();
    }
    return {
      stamp: { seq: this.activeSeq, key },
      signal: controller.signal,
    };
  }

  /**
   * Returns true only if `stamp` still belongs to the latest active request of a live view.
   */
  isCurrent(stamp: RequestStamp): boolean {
    return shouldAcceptResponse(stamp, {
      disposed: this.disposed,
      activeSeq: this.activeSeq,
      activeKey: this.activeKey,
    });
  }

  /**
   * Marks the view disposed and aborts any in-flight request.
   */
  dispose(): void {
    this.disposed = true;
    if (this.activeAbort !== null) {
      this.activeAbort.abort();
      this.activeAbort = null;
    }
  }
}
