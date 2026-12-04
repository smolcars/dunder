import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  INVALID_TIME,
  formatDateTimeWithOffset,
  formatLocalDateTime,
  formatUtcDate,
  formatUtcOffset,
  formatUtcShortDate,
} from "../src/time.ts";

describe("time formatting", () => {
  it("formats UTC dates across day boundaries", () => {
    // 2024-11-15 00:00:00 UTC = 1731628800
    assert.equal(formatUtcDate(1_731_628_800), "2024-11-15");
    assert.equal(formatUtcDate(1_731_628_799), "2024-11-14");
    assert.equal(formatUtcShortDate(1_731_628_800), "11-15");
    assert.equal(formatUtcDate(0), "1970-01-01");
  });

  it("formats date-times with explicit UTC offsets", () => {
    const ts = 1_731_628_800; // 2024-11-15 00:00:00 UTC
    assert.equal(formatUtcOffset(0), "UTC+00:00");
    assert.equal(formatUtcOffset(-300), "UTC-05:00");
    assert.equal(formatUtcOffset(330), "UTC+05:30");

    assert.equal(formatDateTimeWithOffset(ts, 0), "2024-11-15 00:00:00 UTC+00:00");
    assert.equal(formatDateTimeWithOffset(ts, -300), "2024-11-14 19:00:00 UTC-05:00");
    assert.equal(formatDateTimeWithOffset(ts, 330), "2024-11-15 05:30:00 UTC+05:30");
    assert.equal(formatDateTimeWithOffset(ts, 540), "2024-11-15 09:00:00 UTC+09:00");
  });

  it("formats local date-time with a visible UTC offset", () => {
    const local = formatLocalDateTime(1_731_628_800);
    assert.match(local, /^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2} UTC[+-]\d{2}:\d{2}$/);
  });

  it("never throws on invalid or non-safe-integer timestamps", () => {
    const badValues = [
      Number.NaN,
      Number.POSITIVE_INFINITY,
      Number.NEGATIVE_INFINITY,
      1_731_628_800.5,
      Number.MAX_SAFE_INTEGER,
      Number.MAX_SAFE_INTEGER + 1,
      -Number.MAX_SAFE_INTEGER,
      1e20,
      -1e20,
    ];
    for (const bad of badValues) {
      assert.equal(formatLocalDateTime(bad), INVALID_TIME, `local failed for ${bad}`);
      assert.equal(formatUtcDate(bad), INVALID_TIME, `utc failed for ${bad}`);
      assert.equal(formatUtcShortDate(bad), INVALID_TIME, `short failed for ${bad}`);
    }
  });
});
