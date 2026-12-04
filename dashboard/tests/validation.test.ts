import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  formatPubkeyGroups,
  trimLikeRust,
  utf8ByteLength,
  validateAdminName,
  validateAdminPubkey,
  validateOptionalNote,
  validateRequiredNote,
} from "../src/validation.ts";

describe("note and admin name validation (UTF-8 bytes)", () => {
  it("counts UTF-8 bytes rather than JS string length for required notes", () => {
    // '€' is 3 UTF-8 bytes (1 UTF-16 code unit). 166 * 3 + 2 = 500 bytes.
    const exact500 = "€".repeat(166) + "ab";
    const ok = validateRequiredNote(exact500);
    assert.equal(ok.ok, true);
    if (ok.ok) {
      assert.equal(ok.bytes, 500);
      assert.equal(ok.value, exact500);
    }

    // 166 * 3 + 3 = 501 bytes -> refused
    const over501 = "€".repeat(166) + "abc";
    const bad = validateRequiredNote(over501);
    assert.equal(bad.ok, false);
    if (!bad.ok) {
      assert.equal(bad.bytes, 501);
    }

    // 4-byte emoji: 125 * 4 = 500 passes, 125 * 4 + 1 = 501 fails
    assert.equal(validateRequiredNote("⚡".repeat(125) + "a").ok, true); // ⚡ is 3 bytes (376)
    const exact500Emoji = "😀".repeat(125); // 125 * 4 = 500 bytes
    assert.equal(validateRequiredNote(exact500Emoji).ok, true);
    assert.equal(validateRequiredNote(exact500Emoji + "x").ok, false);
  });

  it("refuses blank required notes and control characters", () => {
    assert.equal(validateRequiredNote("").ok, false);
    assert.equal(validateRequiredNote("   ").ok, false);
    assert.equal(validateRequiredNote("line1\nline2").ok, false);
    assert.equal(validateRequiredNote("col1\tcol2").ok, false);
    assert.equal(validateRequiredNote("nul\u0000byte").ok, false);
    assert.equal(validateRequiredNote("del\u007fchar").ok, false);
    assert.equal(validateRequiredNote("c1\u0085ctrl").ok, false);

    // Leading/trailing spaces are trimmed
    const trimmed = validateRequiredNote("  refunded via txid abc  ");
    assert.equal(trimmed.ok, true);
    if (trimmed.ok) {
      assert.equal(trimmed.value, "refunded via txid abc");
    }
  });

  it("handles optional notes: blank becomes null, control chars fail, 500-byte limit applies", () => {
    const empty = validateOptionalNote("");
    assert.equal(empty.ok, true);
    if (empty.ok) {
      assert.equal(empty.value, null);
    }

    const spaces = validateOptionalNote("   ");
    assert.equal(spaces.ok, true);
    if (spaces.ok) {
      assert.equal(spaces.value, null);
    }

    // Control char in whitespace-only optional note is refused, matching Rust validate_optional_action_note
    assert.equal(validateOptionalNote("\n").ok, false);
    assert.equal(validateOptionalNote("ok\tno").ok, false);
    assert.equal(validateOptionalNote("€".repeat(166) + "ab").ok, true);
    assert.equal(validateOptionalNote("€".repeat(166) + "abc").ok, false);
  });

  it("validates admin names up to 100 UTF-8 bytes with no control characters", () => {
    // 33 * 3 + 1 = 100 bytes
    const exact100 = "€".repeat(33) + "a";
    assert.equal(validateAdminName(exact100).ok, true);
    assert.equal(validateAdminName(exact100 + "b").ok, false);
    assert.equal(validateAdminName("   ").ok, false);
    assert.equal(validateAdminName("Alice\nBob").ok, false);
  });

  it("trims exactly as Rust str::trim does (keeps U+FEFF, strips U+0085) and counts UTF-8 bytes on the result", () => {
    // U+FEFF (3 UTF-8 bytes) is NOT Rust White_Space, so Rust keeps it at both ends.
    const withBom = "\uFEFFAlice\uFEFF";
    assert.equal(trimLikeRust(withBom), withBom);
    assert.equal(utf8ByteLength(trimLikeRust(withBom)), 11);

    const nameBom = validateAdminName(withBom);
    assert.equal(nameBom.ok, true);
    if (nameBom.ok) {
      assert.equal(nameBom.value, withBom);
      assert.equal(nameBom.bytes, 11);
    }

    const noteBom = validateRequiredNote(withBom);
    assert.equal(noteBom.ok, true);
    if (noteBom.ok) {
      assert.equal(noteBom.value, withBom);
      assert.equal(noteBom.bytes, 11);
    }

    // U+0085 (NEL) IS Rust White_Space, so Rust str::trim strips it at both ends before
    // validate_action_note / validate_admin_name run their control-char check.
    const withNel = "\u0085Alice\u0085";
    assert.equal(trimLikeRust(withNel), "Alice");
    assert.equal(utf8ByteLength(trimLikeRust(withNel)), 5);

    const nameNel = validateAdminName(withNel);
    assert.equal(nameNel.ok, true);
    if (nameNel.ok) {
      assert.equal(nameNel.value, "Alice");
      assert.equal(nameNel.bytes, 5);
    }

    const noteNel = validateRequiredNote(withNel);
    assert.equal(noteNel.ok, true);
    if (noteNel.ok) {
      assert.equal(noteNel.value, "Alice");
      assert.equal(noteNel.bytes, 5);
    }

    // Optional note checks raw.chars().any(char::is_control) BEFORE trimming on the server,
    // and U+0085 is Cc (control), so validateOptionalNote refuses it at the ends too.
    assert.equal(validateOptionalNote(withNel).ok, false);
    // Optional note with U+FEFF (Cf, not Cc) keeps U+FEFF and counts its 3 UTF-8 bytes each.
    const optBom = validateOptionalNote(withBom);
    assert.equal(optBom.ok, true);
    if (optBom.ok) {
      assert.equal(optBom.value, withBom);
      assert.equal(optBom.bytes, 11);
    }

    // Boundary check: 498 ASCII bytes + U+FEFF at start = 501 UTF-8 bytes -> refused (unlike JS trim)
    const overWithBom = "\uFEFF" + "a".repeat(498);
    const overRes = validateRequiredNote(overWithBom);
    assert.equal(overRes.ok, false);
    if (!overRes.ok) {
      assert.equal(overRes.bytes, 501);
    }

    // Verify trimLikeRust agrees with Unicode White_Space across the full Unicode scalar range.
    for (let cp = 0; cp <= 0x10ffff; cp += 1) {
      if (cp >= 0xd800 && cp <= 0xdfff) {
        continue;
      }
      const ch = String.fromCodePoint(cp);
      const isUnicodeWhiteSpace = /^\p{White_Space}$/u.test(ch);
      assert.equal(
        trimLikeRust(ch) === "",
        isUnicodeWhiteSpace,
        `mismatch for U+${cp.toString(16).toUpperCase().padStart(4, "0")}`,
      );
    }
  });
});

describe("admin pubkey validation", () => {
  const valid02 = "02" + "a1".repeat(32);
  const valid03 = "03" + "0f".repeat(32);

  it("accepts 66 lower-case hex characters starting with 02 or 03", () => {
    assert.equal(validateAdminPubkey(valid02).ok, true);
    assert.equal(validateAdminPubkey(valid03).ok, true);
  });

  it("refuses upper-case hex explicitly rather than converting silently", () => {
    const upper = validateAdminPubkey("02" + "A1".repeat(32));
    assert.equal(upper.ok, false);
    if (!upper.ok) {
      assert.match(upper.error, /upper-case/i);
    }
  });

  it("refuses wrong prefix, wrong length, whitespace, and non-hex characters", () => {
    assert.equal(validateAdminPubkey("").ok, false);
    assert.equal(validateAdminPubkey("04" + "a1".repeat(32)).ok, false);
    assert.equal(validateAdminPubkey("01" + "a1".repeat(32)).ok, false);
    assert.equal(validateAdminPubkey("02" + "a1".repeat(31)).ok, false);
    assert.equal(validateAdminPubkey("02" + "a1".repeat(33)).ok, false);
    assert.equal(validateAdminPubkey(` ${valid02}`).ok, false);
    assert.equal(validateAdminPubkey("02" + "zz".repeat(32)).ok, false);
  });

  it("groups public keys cleanly for visual comparison", () => {
    const grouped = formatPubkeyGroups(valid02);
    assert.equal(grouped.replace(/ /g, ""), valid02);
    assert.equal(grouped.startsWith("02 a1a1 a1a1"), true);
  });
});
