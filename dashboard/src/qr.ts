/**
 * Minimal ISO/IEC 18004 QR Code encoder written from scratch.
 *
 * Scope:
 * - Byte mode (`0100`) for UTF-8 text up to 400 bytes (supports Versions 1–15, up to 412 bytes)
 * - Error Correction Level M
 * - Automatic mask selection using all four ISO/IEC 18004 penalty rules
 * - Optional explicit mask override for cross-encoder matrix verification
 */

export const MAX_QR_BYTES = 400;
export const QUIET_ZONE_MODULES = 4;

interface VersionSpec {
  readonly version: number;
  readonly totalDataCodewords: number;
  readonly eccPerBlock: number;
  readonly g1Blocks: number;
  readonly g1DataCodewords: number;
  readonly g2Blocks: number;
  readonly g2DataCodewords: number;
  readonly alignmentCenters: readonly number[];
}

// ISO/IEC 18004 Table 9 (Error Correction Level M) and Annex E (alignment patterns),
// Versions 1..15 (maximum byte payload: 412 bytes at Version 15).
const VERSION_SPECS: readonly VersionSpec[] = [
  { version: 1, totalDataCodewords: 16, eccPerBlock: 10, g1Blocks: 1, g1DataCodewords: 16, g2Blocks: 0, g2DataCodewords: 0, alignmentCenters: [] },
  { version: 2, totalDataCodewords: 28, eccPerBlock: 16, g1Blocks: 1, g1DataCodewords: 28, g2Blocks: 0, g2DataCodewords: 0, alignmentCenters: [6, 18] },
  { version: 3, totalDataCodewords: 44, eccPerBlock: 26, g1Blocks: 1, g1DataCodewords: 44, g2Blocks: 0, g2DataCodewords: 0, alignmentCenters: [6, 22] },
  { version: 4, totalDataCodewords: 64, eccPerBlock: 18, g1Blocks: 2, g1DataCodewords: 32, g2Blocks: 0, g2DataCodewords: 0, alignmentCenters: [6, 26] },
  { version: 5, totalDataCodewords: 86, eccPerBlock: 24, g1Blocks: 2, g1DataCodewords: 43, g2Blocks: 0, g2DataCodewords: 0, alignmentCenters: [6, 30] },
  { version: 6, totalDataCodewords: 108, eccPerBlock: 16, g1Blocks: 4, g1DataCodewords: 27, g2Blocks: 0, g2DataCodewords: 0, alignmentCenters: [6, 34] },
  { version: 7, totalDataCodewords: 124, eccPerBlock: 18, g1Blocks: 4, g1DataCodewords: 31, g2Blocks: 0, g2DataCodewords: 0, alignmentCenters: [6, 22, 38] },
  { version: 8, totalDataCodewords: 154, eccPerBlock: 22, g1Blocks: 2, g1DataCodewords: 38, g2Blocks: 2, g2DataCodewords: 39, alignmentCenters: [6, 24, 42] },
  { version: 9, totalDataCodewords: 182, eccPerBlock: 22, g1Blocks: 3, g1DataCodewords: 36, g2Blocks: 2, g2DataCodewords: 37, alignmentCenters: [6, 26, 46] },
  { version: 10, totalDataCodewords: 216, eccPerBlock: 26, g1Blocks: 4, g1DataCodewords: 43, g2Blocks: 1, g2DataCodewords: 44, alignmentCenters: [6, 28, 50] },
  { version: 11, totalDataCodewords: 254, eccPerBlock: 30, g1Blocks: 1, g1DataCodewords: 50, g2Blocks: 4, g2DataCodewords: 51, alignmentCenters: [6, 30, 54] },
  { version: 12, totalDataCodewords: 290, eccPerBlock: 22, g1Blocks: 6, g1DataCodewords: 36, g2Blocks: 2, g2DataCodewords: 37, alignmentCenters: [6, 32, 58] },
  { version: 13, totalDataCodewords: 334, eccPerBlock: 22, g1Blocks: 8, g1DataCodewords: 37, g2Blocks: 1, g2DataCodewords: 38, alignmentCenters: [6, 34, 62] },
  { version: 14, totalDataCodewords: 365, eccPerBlock: 24, g1Blocks: 4, g1DataCodewords: 40, g2Blocks: 5, g2DataCodewords: 41, alignmentCenters: [6, 26, 46, 66] },
  { version: 15, totalDataCodewords: 415, eccPerBlock: 24, g1Blocks: 5, g1DataCodewords: 41, g2Blocks: 5, g2DataCodewords: 42, alignmentCenters: [6, 26, 48, 70] },
];

// Precompute GF(256) exp and log tables for primitive polynomial x^8 + x^4 + x^3 + x^2 + 1 (0x11D).
const GF_EXP = new Uint8Array(512);
const GF_LOG = new Uint8Array(256);
{
  let x = 1;
  for (let i = 0; i < 255; i++) {
    GF_EXP[i] = x;
    GF_LOG[x] = i;
    x <<= 1;
    if ((x & 0x100) !== 0) {
      x ^= 0x11d;
    }
  }
  for (let i = 255; i < 512; i++) {
    GF_EXP[i] = GF_EXP[i - 255]!;
  }
}

function gfMul(a: number, b: number): number {
  if (a === 0 || b === 0) {
    return 0;
  }
  return GF_EXP[GF_LOG[a]! + GF_LOG[b]!]!;
}

function rsGeneratorPoly(degree: number): Uint8Array {
  let poly = new Uint8Array([1]);
  for (let i = 0; i < degree; i++) {
    const next = new Uint8Array(poly.length + 1);
    const factor = GF_EXP[i]!;
    for (let j = 0; j < poly.length; j++) {
      next[j] = next[j]! ^ poly[j]!;
      next[j + 1] = next[j + 1]! ^ gfMul(poly[j]!, factor);
    }
    poly = next;
  }
  return poly;
}

function rsComputeEcc(data: Uint8Array, eccLen: number): Uint8Array {
  const gen = rsGeneratorPoly(eccLen);
  const rem = new Uint8Array(eccLen);
  for (let i = 0; i < data.length; i++) {
    const factor = data[i]! ^ rem[0]!;
    rem.copyWithin(0, 1);
    rem[eccLen - 1] = 0;
    if (factor !== 0) {
      for (let j = 0; j < eccLen; j++) {
        rem[j] = rem[j]! ^ gfMul(gen[j + 1]!, factor);
      }
    }
  }
  return rem;
}

function byteCapacityForSpec(spec: VersionSpec): number {
  const countBits = spec.version <= 9 ? 8 : 16;
  const overheadBits = 4 + countBits;
  return Math.floor((spec.totalDataCodewords * 8 - overheadBits) / 8);
}

function chooseVersion(byteLen: number): VersionSpec {
  if (byteLen > MAX_QR_BYTES) {
    throw new RangeError(
      `QR payload length ${byteLen} bytes exceeds maximum of ${MAX_QR_BYTES} bytes`,
    );
  }
  for (const spec of VERSION_SPECS) {
    if (byteLen <= byteCapacityForSpec(spec)) {
      return spec;
    }
  }
  throw new RangeError(`QR payload length ${byteLen} bytes exceeds Version 15 Level M capacity`);
}

function encodeDataCodewords(payload: Uint8Array, spec: VersionSpec): Uint8Array {
  const capacityBits = spec.totalDataCodewords * 8;
  const bits: number[] = [];

  const pushBits = (value: number, width: number): void => {
    for (let i = width - 1; i >= 0; i--) {
      bits.push((value >>> i) & 1);
    }
  };

  // Mode indicator: Byte mode = 0100.
  pushBits(0b0100, 4);
  // Character count indicator: 8 bits for versions 1..9, 16 bits for versions 10..26.
  pushBits(payload.length, spec.version <= 9 ? 8 : 16);
  for (let i = 0; i < payload.length; i++) {
    pushBits(payload[i]!, 8);
  }

  // Terminator (up to 4 zero bits).
  const terminatorLen = Math.min(4, capacityBits - bits.length);
  for (let i = 0; i < terminatorLen; i++) {
    bits.push(0);
  }
  // Pad to byte boundary.
  while (bits.length % 8 !== 0) {
    bits.push(0);
  }

  const codewords = new Uint8Array(spec.totalDataCodewords);
  const byteCount = bits.length / 8;
  for (let i = 0; i < byteCount; i++) {
    let b = 0;
    for (let j = 0; j < 8; j++) {
      b = (b << 1) | bits[i * 8 + j]!;
    }
    codewords[i] = b;
  }

  // Pad codewords alternating 0xEC and 0x11.
  let padToggle = 0;
  for (let i = byteCount; i < spec.totalDataCodewords; i++) {
    codewords[i] = padToggle === 0 ? 0xec : 0x11;
    padToggle ^= 1;
  }
  return codewords;
}

function buildFinalBitStream(dataCodewords: Uint8Array, spec: VersionSpec): number[] {
  const dataBlocks: Uint8Array[] = [];
  const eccBlocks: Uint8Array[] = [];
  let offset = 0;

  for (let i = 0; i < spec.g1Blocks; i++) {
    const block = dataCodewords.slice(offset, offset + spec.g1DataCodewords);
    offset += spec.g1DataCodewords;
    dataBlocks.push(block);
    eccBlocks.push(rsComputeEcc(block, spec.eccPerBlock));
  }
  for (let i = 0; i < spec.g2Blocks; i++) {
    const block = dataCodewords.slice(offset, offset + spec.g2DataCodewords);
    offset += spec.g2DataCodewords;
    dataBlocks.push(block);
    eccBlocks.push(rsComputeEcc(block, spec.eccPerBlock));
  }

  const maxDataLen = Math.max(spec.g1DataCodewords, spec.g2DataCodewords);
  const interleaved: number[] = [];

  for (let col = 0; col < maxDataLen; col++) {
    for (const block of dataBlocks) {
      if (col < block.length) {
        interleaved.push(block[col]!);
      }
    }
  }
  for (let col = 0; col < spec.eccPerBlock; col++) {
    for (const ecc of eccBlocks) {
      interleaved.push(ecc[col]!);
    }
  }

  const bits: number[] = [];
  for (const byte of interleaved) {
    for (let bit = 7; bit >= 0; bit--) {
      bits.push((byte >>> bit) & 1);
    }
  }
  return bits;
}

function makeBoolGrid(size: number): boolean[][] {
  const grid: boolean[][] = [];
  for (let r = 0; r < size; r++) {
    grid.push(new Array<boolean>(size).fill(false));
  }
  return grid;
}

function setFunctionModule(
  modules: boolean[][],
  isFunction: boolean[][],
  row: number,
  col: number,
  dark: boolean,
): void {
  modules[row]![col] = dark;
  isFunction[row]![col] = true;
}

function placeFinderPattern(
  modules: boolean[][],
  isFunction: boolean[][],
  top: number,
  left: number,
  size: number,
): void {
  for (let dr = -1; dr <= 7; dr++) {
    for (let dc = -1; dc <= 7; dc++) {
      const r = top + dr;
      const c = left + dc;
      if (r < 0 || r >= size || c < 0 || c >= size) {
        continue;
      }
      const inOuter = dr >= 0 && dr <= 6 && dc >= 0 && dc <= 6;
      const onBorder = dr === 0 || dr === 6 || dc === 0 || dc === 6;
      const inCenter = dr >= 2 && dr <= 4 && dc >= 2 && dc <= 4;
      setFunctionModule(modules, isFunction, r, c, inOuter && (onBorder || inCenter));
    }
  }
}

function placeAlignmentPattern(
  modules: boolean[][],
  isFunction: boolean[][],
  centerRow: number,
  centerCol: number,
): void {
  for (let dr = -2; dr <= 2; dr++) {
    for (let dc = -2; dc <= 2; dc++) {
      const dist = Math.max(Math.abs(dr), Math.abs(dc));
      setFunctionModule(modules, isFunction, centerRow + dr, centerCol + dc, dist !== 1);
    }
  }
}

function formatBitsForLevelM(mask: number): number {
  // Error correction level M has format indicator bits `00`.
  const data = (0b00 << 3) | (mask & 0b111);
  let rem = data << 10;
  for (let i = 14; i >= 10; i--) {
    if (((rem >>> i) & 1) !== 0) {
      rem ^= 0x537 << (i - 10);
    }
  }
  return ((data << 10) | rem) ^ 0x5412;
}

function versionInfoBits(version: number): number {
  let rem = version << 12;
  for (let i = 17; i >= 12; i--) {
    if (((rem >>> i) & 1) !== 0) {
      rem ^= 0x1f25 << (i - 12);
    }
  }
  return (version << 12) | rem;
}

function drawFormatBits(
  modules: boolean[][],
  isFunction: boolean[][],
  mask: number,
): void {
  const size = modules.length;
  const bits = formatBitsForLevelM(mask);

  // Copy 1: around top-left finder pattern (bit 14 at (8,0) .. bit 0 at (0,8)).
  const copy1: readonly (readonly [number, number])[] = [
    [8, 0], [8, 1], [8, 2], [8, 3], [8, 4], [8, 5], [8, 7], [8, 8],
    [7, 8], [5, 8], [4, 8], [3, 8], [2, 8], [1, 8], [0, 8],
  ];
  for (let i = 0; i < 15; i++) {
    const dark = ((bits >>> (14 - i)) & 1) !== 0;
    const [r, c] = copy1[i]!;
    setFunctionModule(modules, isFunction, r, c, dark);
  }

  // Copy 2: bottom-left (bits 14..8) and top-right (bits 7..0).
  for (let i = 0; i < 7; i++) {
    const dark = ((bits >>> (14 - i)) & 1) !== 0;
    setFunctionModule(modules, isFunction, size - 1 - i, 8, dark);
  }
  for (let i = 0; i < 8; i++) {
    const dark = ((bits >>> (7 - i)) & 1) !== 0;
    setFunctionModule(modules, isFunction, 8, size - 8 + i, dark);
  }
}

function drawVersionBits(
  modules: boolean[][],
  isFunction: boolean[][],
  version: number,
): void {
  if (version < 7) {
    return;
  }
  const size = modules.length;
  const bits = versionInfoBits(version);
  for (let i = 0; i < 18; i++) {
    const dark = ((bits >>> i) & 1) !== 0;
    const a = Math.floor(i / 3);
    const b = size - 11 + (i % 3);
    setFunctionModule(modules, isFunction, a, b, dark);
    setFunctionModule(modules, isFunction, b, a, dark);
  }
}

function setupFunctionPatterns(spec: VersionSpec): {
  modules: boolean[][];
  isFunction: boolean[][];
} {
  const size = 17 + 4 * spec.version;
  const modules = makeBoolGrid(size);
  const isFunction = makeBoolGrid(size);

  // Finder patterns and separators.
  placeFinderPattern(modules, isFunction, 0, 0, size);
  placeFinderPattern(modules, isFunction, 0, size - 7, size);
  placeFinderPattern(modules, isFunction, size - 7, 0, size);

  // Timing patterns (row 6 and column 6).
  for (let i = 8; i < size - 8; i++) {
    const dark = i % 2 === 0;
    setFunctionModule(modules, isFunction, 6, i, dark);
    setFunctionModule(modules, isFunction, i, 6, dark);
  }

  // Alignment patterns (skip corners overlapping finder patterns).
  const centers = spec.alignmentCenters;
  for (let i = 0; i < centers.length; i++) {
    for (let j = 0; j < centers.length; j++) {
      const isCorner =
        (i === 0 && j === 0) ||
        (i === 0 && j === centers.length - 1) ||
        (i === centers.length - 1 && j === 0);
      if (isCorner) {
        continue;
      }
      placeAlignmentPattern(modules, isFunction, centers[i]!, centers[j]!);
    }
  }

  // Fixed dark module.
  setFunctionModule(modules, isFunction, 4 * spec.version + 9, 8, true);

  // Reserve format info (placeholder mask 0) and version info areas.
  drawFormatBits(modules, isFunction, 0);
  drawVersionBits(modules, isFunction, spec.version);

  return { modules, isFunction };
}

function placeDataBits(
  modules: boolean[][],
  isFunction: boolean[][],
  bits: readonly number[],
): void {
  const size = modules.length;
  let bitIdx = 0;
  let upward = true;

  for (let right = size - 1; right >= 1; right -= 2) {
    if (right === 6) {
      right = 5;
    }
    for (let step = 0; step < size; step++) {
      const row = upward ? size - 1 - step : step;
      for (let dx = 0; dx < 2; dx++) {
        const col = right - dx;
        if (!isFunction[row]![col]) {
          const dark = bitIdx < bits.length ? bits[bitIdx]! === 1 : false;
          bitIdx++;
          modules[row]![col] = dark;
        }
      }
    }
    upward = !upward;
  }
}

function maskMatches(mask: number, r: number, c: number): boolean {
  switch (mask) {
    case 0:
      return (r + c) % 2 === 0;
    case 1:
      return r % 2 === 0;
    case 2:
      return c % 3 === 0;
    case 3:
      return (r + c) % 3 === 0;
    case 4:
      return (Math.floor(r / 2) + Math.floor(c / 3)) % 2 === 0;
    case 5:
      return ((r * c) % 2) + ((r * c) % 3) === 0;
    case 6:
      return (((r * c) % 2) + ((r * c) % 3)) % 2 === 0;
    case 7:
      return (((r + c) % 2) + ((r * c) % 3)) % 2 === 0;
    default:
      throw new RangeError(`Invalid QR mask ${mask}`);
  }
}

function applyMask(
  baseModules: readonly (readonly boolean[])[],
  isFunction: readonly (readonly boolean[])[],
  mask: number,
): boolean[][] {
  const size = baseModules.length;
  const out = makeBoolGrid(size);
  for (let r = 0; r < size; r++) {
    for (let c = 0; c < size; c++) {
      const base = baseModules[r]![c]!;
      out[r]![c] = !isFunction[r]![c] && maskMatches(mask, r, c) ? !base : base;
    }
  }
  const dummyFn = makeBoolGrid(size);
  drawFormatBits(out, dummyFn, mask);
  return out;
}

function penaltyLine(line: readonly boolean[]): number {
  let score = 0;
  // Rule 1: runs of 5 or more consecutive modules of the same colour.
  let runColor = line[0]!;
  let runLen = 1;
  for (let i = 1; i < line.length; i++) {
    if (line[i] === runColor) {
      runLen++;
    } else {
      if (runLen >= 5) {
        score += 3 + (runLen - 5);
      }
      runColor = line[i]!;
      runLen = 1;
    }
  }
  if (runLen >= 5) {
    score += 3 + (runLen - 5);
  }

  // Rule 3: 1:1:3:1:1 dark:light:dark:light:dark preceded or followed by 4 light modules.
  // Patterns: 10111010000 or 00001011101 (length 11).
  for (let i = 0; i + 10 < line.length; i++) {
    const patA =
      line[i]! &&
      !line[i + 1]! &&
      line[i + 2]! &&
      line[i + 3]! &&
      line[i + 4]! &&
      !line[i + 5]! &&
      line[i + 6]! &&
      !line[i + 7]! &&
      !line[i + 8]! &&
      !line[i + 9]! &&
      !line[i + 10]!;
    const patB =
      !line[i]! &&
      !line[i + 1]! &&
      !line[i + 2]! &&
      !line[i + 3]! &&
      line[i + 4]! &&
      !line[i + 5]! &&
      line[i + 6]! &&
      line[i + 7]! &&
      line[i + 8]! &&
      !line[i + 9]! &&
      line[i + 10]!;
    if (patA || patB) {
      score += 40;
    }
  }

  return score;
}

function computePenalty(modules: readonly (readonly boolean[])[]): number {
  const size = modules.length;
  let score = 0;

  // Rules 1 and 3 on rows.
  for (let r = 0; r < size; r++) {
    score += penaltyLine(modules[r]!);
  }

  // Rules 1 and 3 on columns.
  const colBuf = new Array<boolean>(size);
  for (let c = 0; c < size; c++) {
    for (let r = 0; r < size; r++) {
      colBuf[r] = modules[r]![c]!;
    }
    score += penaltyLine(colBuf);
  }

  // Rule 2: 2x2 blocks of modules of the same colour.
  for (let r = 0; r < size - 1; r++) {
    for (let c = 0; c < size - 1; c++) {
      const color = modules[r]![c]!;
      if (
        modules[r]![c + 1] === color &&
        modules[r + 1]![c] === color &&
        modules[r + 1]![c + 1] === color
      ) {
        score += 3;
      }
    }
  }

  // Rule 4: balance of dark vs light modules (5% steps away from 50%).
  let darkCount = 0;
  for (let r = 0; r < size; r++) {
    for (let c = 0; c < size; c++) {
      if (modules[r]![c]) {
        darkCount++;
      }
    }
  }
  const total = size * size;
  const k = Math.floor(Math.abs(darkCount * 20 - total * 10) / total);
  score += k * 10;

  return score;
}

export interface QrCode {
  readonly version: number;
  readonly size: number;
  readonly mask: number;
  readonly modules: readonly (readonly boolean[])[];
}

export interface EncodeQrOptions {
  /** Pin a specific mask (0..7) instead of automatic penalty selection. */
  readonly mask?: number;
}

/**
 * Encodes UTF-8 `text` as a QR code (Byte mode, Error Correction Level M).
 */
export function encodeQr(text: string, options: EncodeQrOptions = {}): QrCode {
  const payload = new TextEncoder().encode(text);
  const spec = chooseVersion(payload.length);
  const dataCodewords = encodeDataCodewords(payload, spec);
  const bitStream = buildFinalBitStream(dataCodewords, spec);
  const { modules: baseModules, isFunction } = setupFunctionPatterns(spec);
  placeDataBits(baseModules, isFunction, bitStream);

  if (options.mask !== undefined) {
    if (!Number.isInteger(options.mask) || options.mask < 0 || options.mask > 7) {
      throw new RangeError(`QR mask must be an integer 0..7, got ${String(options.mask)}`);
    }
    const masked = applyMask(baseModules, isFunction, options.mask);
    return {
      version: spec.version,
      size: masked.length,
      mask: options.mask,
      modules: masked,
    };
  }

  let bestMask = 0;
  let bestScore = Number.POSITIVE_INFINITY;
  let bestModules: boolean[][] | null = null;

  for (let mask = 0; mask < 8; mask++) {
    const candidate = applyMask(baseModules, isFunction, mask);
    const score = computePenalty(candidate);
    if (score < bestScore) {
      bestScore = score;
      bestMask = mask;
      bestModules = candidate;
    }
  }

  return {
    version: spec.version,
    size: bestModules!.length,
    mask: bestMask,
    modules: bestModules!,
  };
}

/**
 * Converts a QR matrix into a single SVG path `d` string (each dark module as a 1x1
 * square, offset by `quietZone` modules). Keeps the DOM tiny (one `<path>` element).
 */
export function qrModulesToSvgPath(
  modules: readonly (readonly boolean[])[],
  quietZone = QUIET_ZONE_MODULES,
): string {
  const parts: string[] = [];
  for (let r = 0; r < modules.length; r++) {
    const row = modules[r]!;
    let c = 0;
    while (c < row.length) {
      if (!row[c]) {
        c++;
        continue;
      }
      // Coalesce horizontal runs of dark modules into one rectangle sub-path.
      const start = c;
      while (c < row.length && row[c]) {
        c++;
      }
      const width = c - start;
      parts.push(`M${start + quietZone},${r + quietZone}h${width}v1h-${width}z`);
    }
  }
  return parts.join("");
}
