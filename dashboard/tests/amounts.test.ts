import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  INVALID_AMOUNT,
  formatDurationSecs,
  formatInteger,
  formatMsatAsSat,
  formatSat,
  parseSatToMsat,
} from "../src/amounts.ts";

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

  it("never throws while rendering: a non-integer is shown as invalid", () => {
    assert.equal(formatSat(1.5), INVALID_AMOUNT);
    assert.equal(formatMsatAsSat(Number.NaN), INVALID_AMOUNT);
    assert.equal(formatInteger(Number.POSITIVE_INFINITY), INVALID_AMOUNT);
  });

  it("marks a JSON number above 2^53 - 1 as approximate instead of failing", () => {
    // What JSON.parse makes of 9007199254740993: the nearest double.
    const rounded = JSON.parse("9007199254740993") as number;
    assert.equal(formatSat(rounded), "≈ 9,007,199,254,740,992 sat");
    assert.equal(formatMsatAsSat(rounded), "≈ 9,007,199,254,740.992 sat");
    assert.equal(formatSat(Number.MAX_SAFE_INTEGER), "9,007,199,254,740,991 sat");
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

describe("parseSatToMsat (refund amount parser)", () => {
  it("parses valid satoshi inputs into exact millisatoshi integers", () => {
    const cases: readonly [string, number][] = [
      ["0", 0],
      ["0.0", 0],
      ["0.00", 0],
      ["0.000", 0],
      ["0.001", 1],
      ["0.01", 10],
      ["0.1", 100],
      ["1", 1_000],
      ["5000", 5_000_000],
      [" 5000.25 ", 5_000_250],
      ["1234567.891", 1_234_567_891],
      ["9007199254740.991", Number.MAX_SAFE_INTEGER],
    ];
    for (const [input, expected] of cases) {
      const parsed = parseSatToMsat(input);
      assert.equal(parsed.ok, true, `expected "${input}" to parse`);
      if (parsed.ok) {
        assert.equal(parsed.msat, expected);
        assert.equal(Number.isSafeInteger(parsed.msat), true);
      }
    }
  });

  it("serializes parsed amounts as exact JSON integers", () => {
    const parsed = parseSatToMsat("1234567.891");
    assert.equal(parsed.ok, true);
    if (parsed.ok) {
      const body = JSON.stringify({ note: "refund", amountMsat: parsed.msat });
      assert.equal(body, '{"note":"refund","amountMsat":1234567891}');
    }
  });

  it("refuses thousands separators, spaces, signs, exponents, too many decimals, and overflow", () => {
    const refused = [
      "",
      "   ",
      "5,000",
      "5,000.00",
      "5 000",
      "5\t000",
      "-1",
      "-0",
      "+5",
      "1e3",
      "1E3",
      "1.2.3",
      ".5",
      "5.",
      "0.1234",
      "1.0000",
      "100 sat",
      "1_000",
      "abc",
      "9007199254740.992",
      "9007199254741",
      "99999999999999999999",
    ];
    for (const input of refused) {
      const parsed = parseSatToMsat(input);
      assert.equal(parsed.ok, false, `expected "${input}" to be refused`);
    }
  });
});
