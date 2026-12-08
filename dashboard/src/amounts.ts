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

export type ParseSatToMsatResult =
  | { readonly ok: true; readonly msat: number }
  | { readonly ok: false; readonly error: string };

const MAX_SAFE_MSAT_BIGINT = BigInt(Number.MAX_SAFE_INTEGER);

/**
 * Parses a user-typed satoshi amount (with up to 3 decimal places for millisatoshi) into an
 * exact non-negative safe integer in millisatoshi.
 *
 * Uses pure string + BigInt parsing — never floating point, `parseFloat`, or `Number()` on
 * user input. Rejects signs, scientific notation, internal spaces, and thousands separators
 * (a comma misread as a decimal point is a thousandfold error).
 */
export function parseSatToMsat(raw: string): ParseSatToMsatResult {
  const trimmed = raw.trim();
  if (trimmed.length === 0) {
    return {
      ok: false,
      error: "Enter an amount in satoshi (enter 0 to close a request when nothing arrived).",
    };
  }
  if (trimmed.includes(",")) {
    return {
      ok: false,
      error:
        "Do not use commas or thousands separators. Enter digits only, with '.' for millisatoshi.",
    };
  }
  if (/\s/.test(trimmed)) {
    return {
      ok: false,
      error:
        "Do not include spaces inside the amount. Enter digits only, with an optional '.' for millisatoshi.",
    };
  }
  if (trimmed.startsWith("+") || trimmed.startsWith("-")) {
    return {
      ok: false,
      error: "Do not include a + or - sign. Enter a non-negative amount.",
    };
  }
  if (/[eE]/.test(trimmed)) {
    return {
      ok: false,
      error: "Scientific notation is not accepted. Enter digits only.",
    };
  }
  const dotIdx = trimmed.indexOf(".");
  if (dotIdx !== -1 && trimmed.indexOf(".", dotIdx + 1) !== -1) {
    return {
      ok: false,
      error: "Enter at most one decimal point.",
    };
  }
  if (dotIdx === 0) {
    return {
      ok: false,
      error: "Enter at least one digit before the decimal point (for example, 0.5).",
    };
  }
  const wholeStr = dotIdx === -1 ? trimmed : trimmed.slice(0, dotIdx);
  const fracStr = dotIdx === -1 ? "" : trimmed.slice(dotIdx + 1);
  if (dotIdx !== -1 && fracStr.length === 0) {
    return {
      ok: false,
      error: "Enter 1 to 3 digits after the decimal point, or remove the trailing decimal point.",
    };
  }
  if (!/^\d+$/.test(wholeStr) || (fracStr.length > 0 && !/^\d+$/.test(fracStr))) {
    return {
      ok: false,
      error: "Use digits 0–9 and at most one decimal point '.' only.",
    };
  }
  if (fracStr.length > 3) {
    return {
      ok: false,
      error: "Enter at most 3 decimal places (1 sat = 1,000 msat).",
    };
  }

  const whole = BigInt(wholeStr);
  const frac = BigInt(fracStr.padEnd(3, "0"));
  const totalMsat = whole * 1000n + frac;
  if (totalMsat > MAX_SAFE_MSAT_BIGINT) {
    return {
      ok: false,
      error: "Amount is too large (exceeds the maximum exact integer value in millisatoshi).",
    };
  }

  // `totalMsat` is verified to be in [0, Number.MAX_SAFE_INTEGER], so conversion to number is exact.
  return { ok: true, msat: Number(totalMsat) };
}

/**
 * Parses a user-typed non-negative integer millisatoshi amount using pure string + BigInt
 * arithmetic — never floating point, `parseFloat`, or `Number()` on user input.
 * Trims leading and trailing whitespace, and rejects empty input, fractional values, signs,
 * exponents, internal spaces, commas, and values above `Number.MAX_SAFE_INTEGER`.
 */
export function parseNonNegMsat(raw: string): ParseSatToMsatResult {
  const trimmed = raw.trim();
  if (trimmed.length === 0) {
    return {
      ok: false,
      error: "Enter an integer amount in millisatoshi (enter 0 to credit nothing).",
    };
  }
  if (trimmed.includes(",")) {
    return {
      ok: false,
      error: "Do not use commas or thousands separators. Enter integer digits only.",
    };
  }
  if (/\s/.test(trimmed)) {
    return {
      ok: false,
      error: "Do not include spaces inside the amount. Enter integer digits only.",
    };
  }
  if (trimmed.startsWith("+") || trimmed.startsWith("-")) {
    return {
      ok: false,
      error: "Do not include a + or - sign. Enter a non-negative integer in millisatoshi.",
    };
  }
  if (/[eE]/.test(trimmed)) {
    return {
      ok: false,
      error: "Scientific notation is not accepted. Enter integer digits only.",
    };
  }
  if (trimmed.includes(".")) {
    return {
      ok: false,
      error: "Fractional millisatoshi are not allowed. Enter a whole integer in millisatoshi.",
    };
  }
  if (!/^\d+$/.test(trimmed)) {
    return {
      ok: false,
      error: "Use digits 0–9 only.",
    };
  }

  const totalMsat = BigInt(trimmed);
  if (totalMsat > MAX_SAFE_MSAT_BIGINT) {
    return {
      ok: false,
      error: "Amount is too large (exceeds the maximum exact integer value in millisatoshi).",
    };
  }

  return { ok: true, msat: Number(totalMsat) };
}

/**
 * Validates a credit amount in millisatoshi against `[0, maxSettledMsat]`.
 */
export function validateCreditAmountMsat(
  raw: string,
  maxSettledMsat: number,
): ParseSatToMsatResult {
  const parsed = parseNonNegMsat(raw);
  if (!parsed.ok) {
    return parsed;
  }
  if (!Number.isSafeInteger(maxSettledMsat) || maxSettledMsat < 0) {
    return {
      ok: false,
      error: "Settled parts sum is not a valid safe integer.",
    };
  }
  if (parsed.msat > maxSettledMsat) {
    return {
      ok: false,
      error: `Amount (${formatInteger(parsed.msat)} msat) exceeds the sum of settled parts (${formatInteger(maxSettledMsat)} msat).`,
    };
  }
  return parsed;
}
