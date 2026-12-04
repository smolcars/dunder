import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { ACTIVITY_WINDOW_MS, type ClockReading, decideAutoRefresh } from "../src/refresh.ts";

// The two clocks have unrelated origins: the forward-only one counts from page load, the
// wall clock from 1970.
const INPUT: ClockReading = { monoMs: 60_000, wallMs: 1_700_000_000_000 };

function after(monoMs: number, wallMs: number = monoMs): ClockReading {
  return { monoMs: INPUT.monoMs + monoMs, wallMs: INPUT.wallMs + wallMs };
}

describe("auto-refresh idle policy", () => {
  it("refreshes when visible and user interacted within the 5-minute window", () => {
    assert.deepEqual(
      decideAutoRefresh({ visible: true, now: after(15_000), lastActivity: INPUT }),
      { shouldRefresh: true, reason: "active" },
    );
    assert.deepEqual(
      decideAutoRefresh({
        visible: true,
        now: after(ACTIVITY_WINDOW_MS - 1),
        lastActivity: INPUT,
      }),
      { shouldRefresh: true, reason: "active" },
    );
  });

  it("stops refreshing once 5 minutes have passed without input", () => {
    assert.deepEqual(
      decideAutoRefresh({ visible: true, now: after(ACTIVITY_WINDOW_MS), lastActivity: INPUT }),
      { shouldRefresh: false, reason: "idle" },
    );
  });

  it("is idle when the wall clock was set back (old input must not look recent)", () => {
    // An hour without input, during which the wall clock was set back an hour.
    assert.deepEqual(
      decideAutoRefresh({ visible: true, now: after(3_600_000, 1_000), lastActivity: INPUT }),
      { shouldRefresh: false, reason: "idle" },
    );
    // The wall clock now reads earlier than at the input.
    assert.deepEqual(
      decideAutoRefresh({ visible: true, now: after(10_000, -5_000), lastActivity: INPUT }),
      { shouldRefresh: false, reason: "idle" },
    );
  });

  it("is idle when the forward-only clock stood still during sleep", () => {
    // Ten minutes of sleep: the forward-only clock shows 20 s, the wall clock 10 min 20 s.
    assert.deepEqual(
      decideAutoRefresh({ visible: true, now: after(20_000, 620_000), lastActivity: INPUT }),
      { shouldRefresh: false, reason: "idle" },
    );
  });

  it("is idle when the input was recorded on a different clock than the check uses", () => {
    // A wall-clock reading stored where a forward-only reading belongs lies far in the
    // future of that clock.
    const mixedUp: ClockReading = { monoMs: INPUT.wallMs, wallMs: INPUT.wallMs };
    assert.deepEqual(
      decideAutoRefresh({ visible: true, now: after(1_000), lastActivity: mixedUp }),
      { shouldRefresh: false, reason: "idle" },
    );
  });

  it("does not refresh before the first input, however recently the page was opened", () => {
    assert.deepEqual(
      decideAutoRefresh({ visible: true, now: after(0), lastActivity: null }),
      { shouldRefresh: false, reason: "idle" },
    );
  });

  it("stops refreshing whenever the tab is hidden", () => {
    assert.deepEqual(
      decideAutoRefresh({ visible: false, now: after(1_000), lastActivity: INPUT }),
      { shouldRefresh: false, reason: "hidden" },
    );
  });

  it("resumes as soon as new user input is recorded", () => {
    const afterIdle = after(ACTIVITY_WINDOW_MS + 60_000);
    assert.equal(
      decideAutoRefresh({ visible: true, now: afterIdle, lastActivity: INPUT }).shouldRefresh,
      false,
    );
    assert.deepEqual(
      decideAutoRefresh({ visible: true, now: afterIdle, lastActivity: afterIdle }),
      { shouldRefresh: true, reason: "active" },
    );
  });
});
