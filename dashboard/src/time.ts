/**
 * Unix-second timestamp formatting helpers.
 *
 * All timestamps from Dunder's admin API are Unix seconds in UTC.
 * Functions here never throw, including for NaN, Infinity, non-integers, or out-of-range values.
 */

export const INVALID_TIME = "invalid time";

/** JavaScript `Date` supports ±8.64e15 ms (±8.64e12 s). */
const MAX_DATE_UNIX_SECS = 8_640_000_000_000;

function pad2(n: number): string {
  return n.toString(10).padStart(2, "0");
}

function pad4(n: number): string {
  const negative = n < 0;
  const abs = Math.abs(n).toString(10).padStart(4, "0");
  return negative ? `-${abs}` : abs;
}

export function isValidUnixSecs(value: unknown): value is number {
  return (
    typeof value === "number" &&
    Number.isSafeInteger(value) &&
    value >= -MAX_DATE_UNIX_SECS &&
    value <= MAX_DATE_UNIX_SECS
  );
}

/**
 * Formats a UTC offset in minutes east of UTC (e.g. +60 -> "UTC+01:00", -300 -> "UTC-05:00",
 * +330 -> "UTC+05:30", 0 -> "UTC+00:00").
 */
export function formatUtcOffset(offsetMinutesEast: number): string {
  if (!Number.isSafeInteger(offsetMinutesEast)) {
    return "UTC";
  }
  const sign = offsetMinutesEast >= 0 ? "+" : "-";
  const abs = Math.abs(offsetMinutesEast);
  const hours = Math.floor(abs / 60);
  const mins = abs % 60;
  return `UTC${sign}${pad2(hours)}:${pad2(mins)}`;
}

/**
 * Formats Unix seconds as `YYYY-MM-DD HH:MM:SS UTC±HH:MM` using an explicit offset in
 * minutes east of UTC. Exposed for deterministic tests across time zones.
 */
export function formatDateTimeWithOffset(
  unixSecs: number,
  offsetMinutesEast: number,
): string {
  if (!isValidUnixSecs(unixSecs) || !Number.isSafeInteger(offsetMinutesEast)) {
    return INVALID_TIME;
  }
  const shiftedSecs = unixSecs + offsetMinutesEast * 60;
  if (!isValidUnixSecs(shiftedSecs)) {
    return INVALID_TIME;
  }
  const shifted = new Date(shiftedSecs * 1000);
  if (Number.isNaN(shifted.getTime())) {
    return INVALID_TIME;
  }
  const y = pad4(shifted.getUTCFullYear());
  const mo = pad2(shifted.getUTCMonth() + 1);
  const d = pad2(shifted.getUTCDate());
  const hh = pad2(shifted.getUTCHours());
  const mm = pad2(shifted.getUTCMinutes());
  const ss = pad2(shifted.getUTCSeconds());
  return `${y}-${mo}-${d} ${hh}:${mm}:${ss} ${formatUtcOffset(offsetMinutesEast)}`;
}

/**
 * Formats Unix seconds to the browser's local date and time with the UTC offset shown,
 * e.g. `2024-11-15 14:30:00 UTC-05:00`. Never throws.
 */
export function formatLocalDateTime(unixSecs: number): string {
  if (!isValidUnixSecs(unixSecs)) {
    return INVALID_TIME;
  }
  const date = new Date(unixSecs * 1000);
  if (Number.isNaN(date.getTime())) {
    return INVALID_TIME;
  }
  // `getTimezoneOffset()` returns minutes west of UTC; negate for minutes east of UTC.
  const offsetMinutesEast = -date.getTimezoneOffset();
  const normalizedOffset = offsetMinutesEast === 0 ? 0 : offsetMinutesEast;
  return formatDateTimeWithOffset(unixSecs, normalizedOffset);
}

/**
 * Formats Unix seconds as a UTC calendar date `YYYY-MM-DD` (for daily statistics).
 * Never throws.
 */
export function formatUtcDate(unixSecs: number): string {
  if (!isValidUnixSecs(unixSecs)) {
    return INVALID_TIME;
  }
  const date = new Date(unixSecs * 1000);
  if (Number.isNaN(date.getTime())) {
    return INVALID_TIME;
  }
  return `${pad4(date.getUTCFullYear())}-${pad2(date.getUTCMonth() + 1)}-${pad2(date.getUTCDate())}`;
}

/**
 * Formats Unix seconds as a compact UTC `MM-DD` label for chart x-axis ticks.
 * Never throws.
 */
export function formatUtcShortDate(unixSecs: number): string {
  if (!isValidUnixSecs(unixSecs)) {
    return INVALID_TIME;
  }
  const date = new Date(unixSecs * 1000);
  if (Number.isNaN(date.getTime())) {
    return INVALID_TIME;
  }
  return `${pad2(date.getUTCMonth() + 1)}-${pad2(date.getUTCDate())}`;
}

/**
 * Formats a `Date` as local `HH:MM:SS` for "As of hh:mm:ss" load timestamps.
 */
export function formatClockTime(date: Date): string {
  if (Number.isNaN(date.getTime())) {
    return INVALID_TIME;
  }
  return `${pad2(date.getHours())}:${pad2(date.getMinutes())}:${pad2(date.getSeconds())}`;
}
