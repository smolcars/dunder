import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { computeChartLayout, computeIntegerYScale } from "../src/statsChart.ts";

const DAY0 = 1_731_628_800;

describe("statistics chart scaling", () => {
  it("handles empty data without throwing", () => {
    const layout = computeChartLayout([], 600, 220);
    assert.equal(layout.bars.length, 0);
    assert.equal(layout.xTicks.length, 0);
    assert.equal(layout.yMax, 1);
    assert.deepEqual(
      layout.yTicks.map((t) => t.value),
      [0, 1],
    );
  });

  it("handles all-zero data with integer y-axis ticks and zero-height bars on baseline", () => {
    const entries = Array.from({ length: 30 }, (_, i) => ({
      dayStartUnix: DAY0 + i * 86_400,
      receive: 0,
      purchase: 0,
    }));
    const layout = computeChartLayout(entries, 600, 220);
    assert.equal(layout.yMax, 1);
    assert.deepEqual(
      layout.yTicks.map((t) => t.value),
      [0, 1],
    );
    assert.equal(layout.bars.length, 30);
    for (const bar of layout.bars) {
      assert.equal(bar.receiveHeight, 0);
      assert.equal(bar.purchaseHeight, 0);
      assert.equal(bar.receiveY, layout.baselineY);
      assert.equal(bar.purchaseY, layout.baselineY);
    }
    assert.equal(layout.bars[29]?.isToday, true);
    assert.equal(layout.bars[28]?.isToday, false);
  });

  it("handles one very large day alongside small days with integer y-axis ticks", () => {
    const entries = [
      { dayStartUnix: DAY0, receive: 1, purchase: 0 },
      { dayStartUnix: DAY0 + 86_400, receive: 85_000, purchase: 15_000 },
      { dayStartUnix: DAY0 + 2 * 86_400, receive: 0, purchase: 2 },
    ];
    const layout = computeChartLayout(entries, 640, 240);
    assert.ok(layout.yMax >= 100_000);
    assert.equal(layout.yTicks[0]?.value, 0);
    assert.equal(layout.yTicks[0]?.y, layout.baselineY);
    for (const tick of layout.yTicks) {
      assert.equal(Number.isInteger(tick.value), true);
      assert.ok(tick.y >= layout.plotTop - 0.001 && tick.y <= layout.baselineY + 0.001);
    }
    const peak = layout.bars[1]!;
    assert.equal(peak.total, 100_000);
    assert.ok(peak.receiveHeight > 0 && peak.purchaseHeight > 0);
    assert.ok(Math.abs(peak.receiveY + peak.receiveHeight - layout.baselineY) < 1e-6);
    assert.ok(Math.abs(peak.purchaseY + peak.purchaseHeight - peak.receiveY) < 1e-6);
    assert.ok(peak.purchaseY >= layout.plotTop - 1e-6);
  });

  it("fits 90 days at 390 px width without bar overlap or overflow", () => {
    const entries = Array.from({ length: 90 }, (_, i) => ({
      dayStartUnix: DAY0 + i * 86_400,
      receive: i % 7 === 0 ? 12 : 0,
      purchase: i % 11 === 0 ? 5 : 0,
    }));
    const layout = computeChartLayout(entries, 340, 200);
    assert.equal(layout.bars.length, 90);
    assert.equal(layout.bars[89]?.isToday, true);
    for (let i = 0; i < layout.bars.length; i += 1) {
      const bar = layout.bars[i]!;
      assert.ok(bar.width > 0, `bar ${i} must have positive width`);
      assert.ok(bar.x >= layout.plotLeft - 1e-6, `bar ${i} must stay inside left bound`);
      assert.ok(
        bar.x + bar.width <= layout.plotLeft + layout.plotWidth + 1e-6,
        `bar ${i} must stay inside right bound`,
      );
      if (i > 0) {
        const prev = layout.bars[i - 1]!;
        assert.ok(
          prev.x + prev.width <= bar.x + 1e-6,
          `bar ${i - 1} overlaps bar ${i}`,
        );
      }
    }
    assert.ok(layout.xTicks.length >= 2 && layout.xTicks.length <= 7);
    assert.equal(layout.xTicks[0]?.index, 0);
    assert.equal(layout.xTicks[layout.xTicks.length - 1]?.index, 89);
  });

  it("always produces integer ticks for arbitrary positive maxima", () => {
    for (const max of [0, 1, 2, 3, 4, 5, 7, 13, 42, 99, 1000, 123_456]) {
      const scale = computeIntegerYScale(max);
      assert.ok(scale.yMax >= Math.max(1, max));
      assert.equal(scale.tickValues[0], 0);
      assert.equal(scale.tickValues[scale.tickValues.length - 1], scale.yMax);
      for (const v of scale.tickValues) {
        assert.equal(Number.isInteger(v), true, `non-integer tick ${v} for max=${max}`);
      }
    }
  });
});
