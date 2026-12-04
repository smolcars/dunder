/**
 * Integer-only Bitcoin amount formatting helpers.
 *
 * Monetary values are always integers (satoshi or millisatoshi). No floating-point
 * arithmetic or `toFixed` on a quotient is used anywhere here.
 */

function toBigIntInteger(value: number | bigint, name: string): bigint {
  if (typeof value === "bigint") {
    return value;
  }
  if (!Number.isSafeInteger(value)) {
    throw new RangeError(`${name} must be a safe integer, got ${String(value)}`);
  }
  return BigInt(value);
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
  const n = toBigIntInteger(value, "value");
  if (n < 0n) {
    return "-" + formatUnsignedInteger(-n);
  }
  return formatUnsignedInteger(n);
}

/**
 * Formats an integer satoshi amount with thousands separators and the `sat` unit.
 */
export function formatSat(sat: number | bigint): string {
  return `${formatInteger(sat)} sat`;
}

/**
 * Formats an integer millisatoshi amount as satoshi with exactly three decimal places,
 * computed strictly with bigint division and remainder.
 */
export function formatMsatAsSat(msat: number | bigint): string {
  const n = toBigIntInteger(msat, "msat");
  const negative = n < 0n;
  const abs = negative ? -n : n;
  const wholeSat = abs / 1000n;
  const remMsat = abs % 1000n;
  const frac = remMsat.toString(10).padStart(3, "0");
  return `${negative ? "-" : ""}${formatUnsignedInteger(wholeSat)}.${frac} sat`;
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
