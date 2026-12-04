import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { RequestGuard, shouldAcceptResponse } from "../src/stale.ts";

describe("stale and foreign response guard", () => {
  it("accepts only responses matching active sequence and key on a live view", () => {
    const live = { disposed: false, activeSeq: 3, activeKey: "requests:review:" };
    assert.equal(shouldAcceptResponse({ seq: 3, key: "requests:review:" }, live), true);

    // Earlier sequence number (e.g. a slower refresh or earlier page) is dropped.
    assert.equal(shouldAcceptResponse({ seq: 2, key: "requests:review:" }, live), false);
    // Foreign key (different filter, id, or cursor) is dropped even if seq matched.
    assert.equal(shouldAcceptResponse({ seq: 3, key: "requests:settled:" }, live), false);
    // Disposed view (user navigated away) drops everything.
    assert.equal(
      shouldAcceptResponse({ seq: 3, key: "requests:review:" }, { ...live, disposed: true }),
      false,
    );
  });

  it("aborts superseded requests and rejects stale stamps in RequestGuard", () => {
    const guard = new RequestGuard();
    const first = guard.begin("request:10");
    assert.equal(first.signal.aborted, false);
    assert.equal(guard.isCurrent(first.stamp), true);

    // Navigating to a new id aborts the first request and invalidates its stamp.
    const second = guard.begin("request:11");
    assert.equal(first.signal.aborted, true);
    assert.equal(second.signal.aborted, false);
    assert.equal(guard.isCurrent(first.stamp), false);
    assert.equal(guard.isCurrent(second.stamp), true);

    // Refreshing the same key bumps seq, aborting and superseding the in-flight request.
    const third = guard.begin("request:11");
    assert.equal(second.signal.aborted, true);
    assert.equal(guard.isCurrent(second.stamp), false);
    assert.equal(guard.isCurrent(third.stamp), true);

    // Leaving the view disposes the guard, aborts the active request, and rejects all stamps.
    guard.dispose();
    assert.equal(third.signal.aborted, true);
    assert.equal(guard.isCurrent(third.stamp), false);

    // Any request started after disposal is immediately aborted and never current.
    const afterDispose = guard.begin("request:12");
    assert.equal(afterDispose.signal.aborted, true);
    assert.equal(guard.isCurrent(afterDispose.stamp), false);
  });
});
