import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { SubmissionTracker } from "../src/submissionToken.ts";

describe("SubmissionTracker", () => {
  it("drops a late answer after leaving attempt A -> B -> A before the answer arrives", async () => {
    // Simulates the exact sequence from S-1004:
    // 1. Mount view for attempt A and start a write.
    const viewA1 = new SubmissionTracker();
    let resolveWrite!: () => void;
    const writePromise = new Promise<void>((resolve) => {
      resolveWrite = resolve;
    });
    const applied: string[] = [];

    const token1 = viewA1.begin();
    assert.notEqual(token1, null);
    const pendingTask = writePromise.then(() => {
      if (!viewA1.isCurrent(token1)) {
        return;
      }
      applied.push("A1-done");
    });

    // 2. Navigate to attempt B (disposes A1).
    viewA1.dispose();

    // 3. Navigate back to attempt A (fresh view instance with its own tracker).
    const viewA2 = new SubmissionTracker();
    assert.equal(viewA2.isCurrent(token1), false);
    assert.equal(viewA1.isCurrent(token1), false);

    // 4. Earlier write settles: changes nothing and throws nothing.
    resolveWrite();
    await pendingTask;
    assert.deepEqual(applied, []);
  });

  it("invalidates prior submissions on reset or when a newer submission starts", () => {
    const tracker = new SubmissionTracker();
    const first = tracker.begin();
    assert.equal(tracker.isCurrent(first), true);

    tracker.invalidate();
    assert.equal(tracker.isCurrent(first), false);

    const second = tracker.begin();
    assert.equal(tracker.isCurrent(second), true);
    const third = tracker.begin();
    assert.equal(tracker.isCurrent(second), false);
    assert.equal(tracker.isCurrent(third), true);

    tracker.dispose();
    assert.equal(tracker.isCurrent(third), false);
    assert.equal(tracker.begin(), null);
  });
});
