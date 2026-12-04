/**
 * Integer-only Bitcoin amount formatting helpers.
 *
 * Monetary values are always integers (satoshi or millisatoshi). No floating-point
 * arithmetic or `toFixed` on a quotient is used anywhere here.
 */

/** Shown in place of a value that is not an integer at all (never expected from Dunder). */
export const INVALID_AMOUNT = "invalid amount";

/**
 * An amount ready to format: its integer value, and whether that value is exact.
 *
 * Dunder's API sends amounts as JSON numbers, and `JSON.parse` rounds an integer above
 * 2^53 - 1 to the nearest value a double can hold. Such a value is still shown, marked as
 * approximate, instead of failing the page: 2^53 millisatoshi is about 90,000 BTC.
 */
interface IntegerAmount {
  readonly value: bigint;
  readonly exact: boolean;
}

function toIntegerAmount(value: number | bigint): IntegerAmount | null {
  if (typeof value === "bigint") {
    return { value, exact: true };
  }
  if (!Number.isInteger(value)) {
    return null;
  }
  return { value: BigInt(value), exact: Number.isSafeInteger(value) };
}

function formatSignedInteger(amount: IntegerAmount): string {
  const negative = amount.value < 0n;
  const abs = negative ? -amount.value : amount.value;
  return `${amount.exact ? "" : "≈ "}${negative ? "-" : ""}${formatUnsignedInteger(abs)}`;
}

/**
 * Formats a non-negative bigint as a decimal string with comma thousands separators.
 */
function formatUnsignedInteger(abs: bigint): string {
  const digits = abs.toString(10);
  if (digits.length <= 3) {
    return digits;
  }
  let out = "";
  const firstGroupLen = digits.length % 3 || 3;
  out += digits.slice(0, firstGroupLen);
  for (let i = firstGroupLen; i < digits.length; i += 3) {
    out += "," + digits.slice(i, i + 3);
  }
  return out;
}

/**
 * Formats an integer count or block height with comma thousands separators.
 */
export function formatInteger(value: number | bigint): string {
  const amount = toIntegerAmount(value);
  return amount === null ? INVALID_AMOUNT : formatSignedInteger(amount);
}

/**
 * Formats an integer satoshi amount with thousands separators and the `sat` unit.
 */
export function formatSat(sat: number | bigint): string {
  const amount = toIntegerAmount(sat);
  return amount === null ? INVALID_AMOUNT : `${formatSignedInteger(amount)} sat`;
}

/**
 * Formats an integer millisatoshi amount as satoshi with exactly three decimal places,
 * computed strictly with bigint division and remainder.
 */
export function formatMsatAsSat(msat: number | bigint): string {
  const amount = toIntegerAmount(msat);
  if (amount === null) {
    return INVALID_AMOUNT;
  }
  const negative = amount.value < 0n;
  const abs = negative ? -amount.value : amount.value;
  const wholeSat = abs / 1000n;
  const remMsat = abs % 1000n;
  const frac = remMsat.toString(10).padStart(3, "0");
  const approx = amount.exact ? "" : "≈ ";
  return `${approx}${negative ? "-" : ""}${formatUnsignedInteger(wholeSat)}.${frac} sat`;
}

/**
 * Formats a remaining duration in integer seconds for countdowns and session timers.
 */
export function formatDurationSecs(totalSecs: number): string {
  const secs = Math.max(0, Math.floor(totalSecs));
  const hours = Math.floor(secs / 3600);
  const minutes = Math.floor((secs % 3600) / 60);
  const remSecs = secs % 60;
  if (hours > 0) {
    return `${hours}h ${minutes}m`;
  }
  if (minutes > 0) {
    return `${minutes}m ${remSecs.toString().padStart(2, "0")}s`;
  }
  return `${remSecs}s`;
}
