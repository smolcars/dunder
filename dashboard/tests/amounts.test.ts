import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { formatDurationSecs, formatInteger, formatMsatAsSat, formatSat } from "../src/amounts.ts";

describe("integer amount formatting", () => {
  it("formats satoshi with thousands separators and unit", () => {
    assert.equal(formatSat(0), "0 sat");
    assert.equal(formatSat(1), "1 sat");
    assert.equal(formatSat(999), "999 sat");
    assert.equal(formatSat(1_000), "1,000 sat");
    assert.equal(formatSat(98_800), "98,800 sat");
    assert.equal(formatSat(1_000_000), "1,000,000 sat");
    assert.equal(formatSat(2_100_000_000_000_000n), "2,100,000,000,000,000 sat");
    assert.equal(formatSat(-10_000), "-10,000 sat");
  });

  it("formats millisatoshi as satoshi with three decimals using integer math", () => {
    assert.equal(formatMsatAsSat(0), "0.000 sat");
    assert.equal(formatMsatAsSat(1), "0.001 sat");
    assert.equal(formatMsatAsSat(42), "0.042 sat");
    assert.equal(formatMsatAsSat(999), "0.999 sat");
    assert.equal(formatMsatAsSat(1_000), "1.000 sat");
    assert.equal(formatMsatAsSat(1_000_000), "1,000.000 sat");
    assert.equal(formatMsatAsSat(1_234_567_890), "1,234,567.890 sat");
    assert.equal(formatMsatAsSat(9_007_199_254_740_991n), "9,007,199,254,740.991 sat");
    assert.equal(formatMsatAsSat(-5), "-0.005 sat");
  });

  it("rejects non-integer numbers", () => {
    assert.throws(() => formatSat(1.5), RangeError);
    assert.throws(() => formatMsatAsSat(Number.NaN), RangeError);
    assert.throws(() => formatInteger(Number.POSITIVE_INFINITY), RangeError);
  });

  it("formats durations cleanly", () => {
    assert.equal(formatDurationSecs(0), "0s");
    assert.equal(formatDurationSecs(-5), "0s");
    assert.equal(formatDurationSecs(59), "59s");
    assert.equal(formatDurationSecs(60), "1m 00s");
    assert.equal(formatDurationSecs(299), "4m 59s");
    assert.equal(formatDurationSecs(3600), "1h 0m");
    assert.equal(formatDurationSecs(43_140), "11h 59m");
  });
});
