import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { ACTIVITY_WINDOW_MS, decideAutoRefresh } from "../src/refresh.ts";

describe("auto-refresh idle policy", () => {
  it("refreshes when visible and user interacted within the 5-minute window", () => {
    const base = 1_000_000;
    assert.deepEqual(
      decideAutoRefresh({
        visible: true,
        nowMs: base + 15_000,
        lastActivityMs: base,
      }),
      { shouldRefresh: true, reason: "active" },
    );

    assert.deepEqual(
      decideAutoRefresh({
        visible: true,
        nowMs: base + ACTIVITY_WINDOW_MS - 1,
        lastActivityMs: base,
      }),
      { shouldRefresh: true, reason: "active" },
    );
  });

  it("stops refreshing once 5 minutes have passed without input", () => {
    const base = 1_000_000;
    assert.deepEqual(
      decideAutoRefresh({
        visible: true,
        nowMs: base + ACTIVITY_WINDOW_MS,
        lastActivityMs: base,
      }),
      { shouldRefresh: false, reason: "idle" },
    );
  });

  it("does not refresh when the last input appears to lie in the future", () => {
    assert.deepEqual(
      decideAutoRefresh({ visible: true, nowMs: 1_000_000, lastActivityMs: 4_600_000 }),
      { shouldRefresh: false, reason: "idle" },
    );
  });

  it("does not refresh before the first input, however recently the page was opened", () => {
    assert.deepEqual(
      decideAutoRefresh({ visible: true, nowMs: 1_000_000, lastActivityMs: null }),
      { shouldRefresh: false, reason: "idle" },
    );
  });

  it("stops refreshing whenever the tab is hidden", () => {
    const base = 1_000_000;
    assert.deepEqual(
      decideAutoRefresh({
        visible: false,
        nowMs: base + 1_000,
        lastActivityMs: base,
      }),
      { shouldRefresh: false, reason: "hidden" },
    );
  });

  it("resumes as soon as new user input updates lastActivityMs", () => {
    const base = 1_000_000;
    const afterIdle = base + ACTIVITY_WINDOW_MS + 60_000;
    assert.equal(
      decideAutoRefresh({ visible: true, nowMs: afterIdle, lastActivityMs: base }).shouldRefresh,
      false,
    );
    assert.deepEqual(
      decideAutoRefresh({ visible: true, nowMs: afterIdle, lastActivityMs: afterIdle }),
      { shouldRefresh: true, reason: "active" },
    );
  });
});
