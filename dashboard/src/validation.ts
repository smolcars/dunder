/**
 * Client-side input validation matching Dunder's server-side checks (`crates/dunder/src/admin/auth.rs`
 * and `docs/admin-api.md`). The server remains the authority; these checks surface mistakes
 * before the review step.
 */

export const MAX_ACTION_NOTE_BYTES = 500;
export const MAX_ADMIN_NAME_BYTES = 100;

const utf8Encoder = new TextEncoder();

/** Matches Unicode General Category Control (Cc: U+0000–U+001F, U+007F–U+009F), same as Rust `char::is_control`. */
const CONTROL_CHAR_RE = /\p{Cc}/u;

/**
 * Returns true for every Unicode `White_Space` code point (all 25 are in the BMP), matching
 * Rust's `char::is_whitespace` / `str::trim`.
 *
 * Unlike JavaScript's `String.prototype.trim()`, this strips U+0085 (NEXT LINE) and keeps
 * U+FEFF (ZERO WIDTH NO-BREAK SPACE / BOM).
 */
function isRustWhitespaceCodeUnit(code: number): boolean {
  return (
    (code >= 0x0009 && code <= 0x000d) ||
    code === 0x0020 ||
    code === 0x0085 ||
    code === 0x00a0 ||
    code === 0x1680 ||
    (code >= 0x2000 && code <= 0x200a) ||
    code === 0x2028 ||
    code === 0x2029 ||
    code === 0x202f ||
    code === 0x205f ||
    code === 0x3000
  );
}

/** Trims leading and trailing Unicode `White_Space` characters exactly as Rust's `str::trim` does. */
export function trimLikeRust(value: string): string {
  let start = 0;
  let end = value.length;
  while (start < end && isRustWhitespaceCodeUnit(value.charCodeAt(start))) {
    start += 1;
  }
  while (end > start && isRustWhitespaceCodeUnit(value.charCodeAt(end - 1))) {
    end -= 1;
  }
  return start === 0 && end === value.length ? value : value.slice(start, end);
}

export function utf8ByteLength(value: string): number {
  return utf8Encoder.encode(value).length;
}

export function hasControlChars(value: string): boolean {
  return CONTROL_CHAR_RE.test(value);
}

export type NoteValidationResult =
  | { readonly ok: true; readonly value: string; readonly bytes: number }
  | { readonly ok: false; readonly error: string; readonly bytes: number };

export type OptionalNoteValidationResult =
  | { readonly ok: true; readonly value: string | null; readonly bytes: number }
  | { readonly ok: false; readonly error: string; readonly bytes: number };

export type NameValidationResult =
  | { readonly ok: true; readonly value: string; readonly bytes: number }
  | { readonly ok: false; readonly error: string; readonly bytes: number };

export type PubkeyValidationResult =
  | { readonly ok: true; readonly value: string }
  | { readonly ok: false; readonly error: string };

/**
 * Validates a required admin action note: after trimming, 1 to 500 UTF-8 bytes and no control
 * characters.
 */
export function validateRequiredNote(raw: string): NoteValidationResult {
  const trimmed = trimLikeRust(raw);
  const bytes = utf8ByteLength(trimmed);
  if (trimmed.length === 0) {
    return { ok: false, error: "Note is required.", bytes: 0 };
  }
  if (hasControlChars(trimmed)) {
    return {
      ok: false,
      error: "Note must not contain control characters (such as tabs or line breaks).",
      bytes,
    };
  }
  if (bytes > MAX_ACTION_NOTE_BYTES) {
    return {
      ok: false,
      error: `Note is ${bytes} UTF-8 bytes (maximum is ${MAX_ACTION_NOTE_BYTES} bytes).`,
      bytes,
    };
  }
  return { ok: true, value: trimmed, bytes };
}

/**
 * Validates an optional admin action note (for pause/resume channel opening). Blank input is
 * sent as absent (`null`). Control characters anywhere in the raw input are refused, matching
 * `validate_optional_action_note` on the server.
 */
export function validateOptionalNote(raw: string): OptionalNoteValidationResult {
  const trimmed = trimLikeRust(raw);
  const bytes = utf8ByteLength(trimmed);
  if (hasControlChars(raw)) {
    return {
      ok: false,
      error: "Note must not contain control characters (such as tabs or line breaks).",
      bytes,
    };
  }
  if (trimmed.length === 0) {
    return { ok: true, value: null, bytes: 0 };
  }
  if (bytes > MAX_ACTION_NOTE_BYTES) {
    return {
      ok: false,
      error: `Note is ${bytes} UTF-8 bytes (maximum is ${MAX_ACTION_NOTE_BYTES} bytes).`,
      bytes,
    };
  }
  return { ok: true, value: trimmed, bytes };
}

/**
 * Validates an admin display name: after trimming, 1 to 100 UTF-8 bytes and no control
 * characters.
 */
export function validateAdminName(raw: string): NameValidationResult {
  const trimmed = trimLikeRust(raw);
  const bytes = utf8ByteLength(trimmed);
  if (trimmed.length === 0) {
    return { ok: false, error: "Admin name is required.", bytes: 0 };
  }
  if (hasControlChars(trimmed)) {
    return {
      ok: false,
      error: "Admin name must not contain control characters.",
      bytes,
    };
  }
  if (bytes > MAX_ADMIN_NAME_BYTES) {
    return {
      ok: false,
      error: `Admin name is ${bytes} UTF-8 bytes (maximum is ${MAX_ADMIN_NAME_BYTES} bytes).`,
      bytes,
    };
  }
  return { ok: true, value: trimmed, bytes };
}

/**
 * Validates a compressed secp256k1 public key: 66 lower-case hexadecimal characters starting
 * with `02` or `03`. Refuses upper-case characters explicitly instead of lowercasing silently.
 */
export function validateAdminPubkey(raw: string): PubkeyValidationResult {
  if (raw.length === 0) {
    return { ok: false, error: "Public key is required." };
  }
  if (/\s/.test(raw)) {
    return { ok: false, error: "Public key must not contain spaces or whitespace." };
  }
  if (/[A-F]/.test(raw)) {
    return {
      ok: false,
      error:
        "Upper-case hexadecimal characters are not accepted. Enter the 66-character key in lower-case hex.",
    };
  }
  if (raw.length !== 66) {
    return {
      ok: false,
      error: `Public key must be 66 characters long (currently ${raw.length}).`,
    };
  }
  if (!/^[0-9a-f]{66}$/.test(raw)) {
    return {
      ok: false,
      error: "Public key must contain only lower-case hexadecimal characters (0–9, a–f).",
    };
  }
  if (!raw.startsWith("02") && !raw.startsWith("03")) {
    return {
      ok: false,
      error: "Compressed secp256k1 public key must start with 02 or 03.",
    };
  }
  return { ok: true, value: raw };
}

/**
 * Formats a 66-character public key in visual groups (`02 xxxx xxxx ...`) so an operator can
 * compare it character by character in the review step.
 */
export function formatPubkeyGroups(pubkey: string): string {
  if (pubkey.length <= 2) {
    return pubkey;
  }
  const prefix = pubkey.slice(0, 2);
  const body = pubkey.slice(2);
  const groups: string[] = [prefix];
  for (let i = 0; i < body.length; i += 4) {
    groups.push(body.slice(i, i + 4));
  }
  return groups.join(" ");
}
