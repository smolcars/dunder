import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { MAX_QR_BYTES, encodeQr, qrModulesToSvgPath } from "../src/qr.ts";
import { QR_FIXTURES } from "./qr-fixtures.ts";

function matrixToStrings(modules: readonly (readonly boolean[])[]): string[] {
  return modules.map((row) => row.map((dark) => (dark ? "#" : ".")).join(""));
}

describe("QR code encoder (byte mode, level M)", () => {
  it("matches independent reference matrices module-for-module across versions", () => {
    for (const fixture of QR_FIXTURES) {
      // First check with automatic mask selection (version and size must always match).
      const auto = encodeQr(fixture.text);
      assert.equal(auto.version, fixture.version, `${fixture.name}: version mismatch`);
      assert.equal(auto.size, fixture.size, `${fixture.name}: size mismatch`);

      // Compare full matrix with the reference mask pinned so every data, ECC, format,
      // version, finder, timing, and alignment module is verified bit-for-bit.
      const pinned = encodeQr(fixture.text, { mask: fixture.mask });
      assert.deepEqual(
        matrixToStrings(pinned.modules),
        fixture.rows,
        `${fixture.name}: matrix mismatch with mask ${fixture.mask}`,
      );

      // Also check whether automatic mask choice picked the exact same mask as qrcode@1.5.4.
      assert.equal(
        auto.mask,
        fixture.mask,
        `${fixture.name}: automatic mask choice differed (ours=${auto.mask}, ref=${fixture.mask})`,
      );
    }
  });

  it("refuses inputs longer than 400 UTF-8 bytes", () => {
    assert.doesNotThrow(() => encodeQr("a".repeat(MAX_QR_BYTES)));
    assert.throws(() => encodeQr("a".repeat(MAX_QR_BYTES + 1)), RangeError);
    // Multi-byte UTF-8 counts by bytes, not UTF-16 code units.
    assert.throws(() => encodeQr("€".repeat(134)), RangeError);
  });

  it("builds a non-empty SVG path offset by quiet zone", () => {
    const qr = encodeQr("hello dunder");
    const path = qrModulesToSvgPath(qr.modules, 4);
    assert.ok(path.startsWith("M4,4h7v1h-7z"), `unexpected finder top edge path: ${path.slice(0, 30)}`);
  });
});
