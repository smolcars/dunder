import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { CONFIRM_DELAY_MS, ConfirmStepGate, isConfirmClickAllowed } from "../src/confirmGuard.ts";

describe("confirm click guard", () => {
  it("refuses detail 2 and 3 even after the delay has elapsed", () => {
    assert.equal(
      isConfirmClickAllowed({ shownAtMs: 1000, nowMs: 2000, detail: 2 }),
      false,
    );
    assert.equal(
      isConfirmClickAllowed({ shownAtMs: 1000, nowMs: 2000, detail: 3 }),
      false,
    );
  });

  it("refuses clicks inside the 600 ms delay and accepts detail 0 and 1 once elapsed", () => {
    assert.equal(CONFIRM_DELAY_MS, 600);
    assert.equal(
      isConfirmClickAllowed({ shownAtMs: 1000, nowMs: 1000, detail: 1 }),
      false,
    );
    assert.equal(
      isConfirmClickAllowed({ shownAtMs: 1000, nowMs: 1599, detail: 1 }),
      false,
    );
    assert.equal(
      isConfirmClickAllowed({ shownAtMs: 1000, nowMs: 1599, detail: 0 }),
      false,
    );
    assert.equal(
      isConfirmClickAllowed({ shownAtMs: 1000, nowMs: 1600, detail: 1 }),
      true,
    );
    assert.equal(
      isConfirmClickAllowed({ shownAtMs: 1000, nowMs: 1600, detail: 0 }),
      true,
    );
  });

  it("restarts the delay whenever the review step is shown again and refuses when cleared", () => {
    let clock = 500;
    const gate = new ConfirmStepGate(() => clock);

    // Before shown
    assert.equal(gate.allowClick(1), false);

    // Shown at 500 ms
    gate.markShown();
    clock = 1099;
    assert.equal(gate.allowClick(1), false);
    clock = 1100;
    assert.equal(gate.allowClick(1), true);
    assert.equal(gate.allowClick(0), true);
    assert.equal(gate.allowClick(2), false);

    // Re-shown (after Back, refusal, or row replacement on reload) at 1200 ms -> delay restarts
    clock = 1200;
    gate.markShown();
    clock = 1799;
    assert.equal(gate.allowClick(1), false);
    clock = 1800;
    assert.equal(gate.allowClick(1), true);

    // Cleared -> refused again
    gate.clear();
    clock = 5000;
    assert.equal(gate.allowClick(1), false);
  });
});
