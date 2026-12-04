import { type Connect, defineConfig, type Plugin } from "vite";
import solidPlugin from "@solidjs/vite-plugin";

const DASHBOARD_CSP =
  "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

const FIXTURE_LNURL =
  "lnurl1dp68gurn8ghj7ampd3kx2ar0veekzar0wd5xjtnrdakj7tnhv4kxctttdehhwm30d3h82unvwqhkxct5daezummwv3jhxar0wfjhg6twv4ezqctnw3ezu6t0daekxct5v96x2argv43k2en5w46k2cm9v96x2efjxy6k2cm9w46k2efjv43k2en5w46k2cm9v96x2efjxy6k2cm9w46k2efjv43k2en5q9z2k8";

const ADMIN_PUBKEY =
  "02c8f5e7a1b3d4e6f8091a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f70";
const ADMIN_BOB_PUBKEY =
  "03d9e8f7a6b5c4d3e2f109182736455463728190a1b2c3d4e5f60718293a4b5c6d";
const WALLET_A =
  "02a1b2c3d4e5f60718293a4b5c6d7e8f90123456789abcdef0123456789abcdef0";
const WALLET_B =
  "03f0e1d2c3b4a5968778695a4b3c2d1e0f102132435465768798a9bacbdcedfe01";
const WALLET_C =
  "0299887766554433221100ffeeddccbbaa99887766554433221100ffeeddccbbaa";

const ATTEMPT_UNKNOWN_ID = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
const ATTEMPT_CORRUPT_ID = "b2c3d4e5f60718293a4b5c6d7e8f90a1";
const ATTEMPT_OPENED_ID = "c3d4e5f60718293a4b5c6d7e8f90a1b2";
const ATTEMPT_CANCELLED_ID = "d4e5f60718293a4b5c6d7e8f90a1b2c3";
const ATTEMPT_MEMO_ID = "e5f60718293a4b5c6d7e8f90a1b2c3d4";

const CP_BASELINE = `${"1".repeat(64)}:0`;
const CP_ACKED = `${"2".repeat(64)}:1`;
const CP_UNEXPLAINED = `${"3".repeat(64)}:0`;
const CP_OPENED_A = `${"4".repeat(64)}:0`;
const CP_OPENED_B = `${"5".repeat(64)}:1`;
const CP_PENDING_OPEN = `${"6".repeat(64)}:0`;
const CP_WAITING_CLOSE = `${"7".repeat(64)}:0`;
const CP_FORCE_CLOSING = `${"8".repeat(64)}:1`;
const CP_CLOSED_MATCH = `${"9".repeat(64)}:0`;
const CP_ATTEMPT_MEMO = `${"a".repeat(64)}:0`;

const MAX_BODY_BYTES = 16 * 1024;
const UTF8 = new TextEncoder();
const UTF8_DECODER = new TextDecoder();
const CONTROL_CHAR_RE = /\p{Cc}/u;
const CHANNEL_POINT_RE = /^[0-9a-f]{64}:(0|[1-9]\d*)$/;
const PUBKEY_RE = /^0[23][0-9a-f]{64}$/;
const LOWER_HEX_66_RE = /^[0-9a-f]{66}$/;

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

function trimLikeRust(value: string): string {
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

interface FixtureReq {
  readonly url?: string;
  readonly method?: string;
  readonly headers: Readonly<Record<string, string | string[] | undefined>>;
  readonly socket?: { destroy(): void };
  on(event: "data", listener: (chunk: Uint8Array | string) => void): void;
  on(event: "end", listener: () => void): void;
}

interface HeaderWriter {
  statusCode: number;
  setHeader(name: string, value: string): void;
  write?(chunk: string): void;
  end(chunk?: string): void;
}

function applyDashboardSecurityHeaders(res: HeaderWriter, urlPath: string): void {
  res.setHeader("Content-Security-Policy", DASHBOARD_CSP);
  res.setHeader("X-Content-Type-Options", "nosniff");
  res.setHeader("X-Frame-Options", "DENY");
  res.setHeader("Referrer-Policy", "no-referrer");
  res.setHeader("Cross-Origin-Opener-Policy", "same-origin");
  res.setHeader(
    "Cache-Control",
    urlPath.startsWith("/admin/assets/")
      ? "public, max-age=31536000, immutable"
      : "no-cache",
  );
}

function sendJson(res: HeaderWriter, status: number, payload: unknown): void {
  res.statusCode = status;
  res.setHeader("Content-Type", "application/json");
  res.setHeader("X-Content-Type-Options", "nosniff");
  res.setHeader("Cache-Control", "no-store");
  res.end(JSON.stringify(payload));
}

function sendError(res: HeaderWriter, status: number, code: string, reason: string): void {
  sendJson(res, status, { status: "ERROR", code, reason });
}

function parseFixtureQuery(rawUrl: string): URLSearchParams {
  const qIdx = rawUrl.indexOf("?");
  return new URLSearchParams(qIdx === -1 ? "" : rawUrl.slice(qIdx + 1));
}

function isJsonContentType(raw: string | string[] | undefined): boolean {
  if (typeof raw !== "string") {
    return false;
  }
  const semi = raw.indexOf(";");
  const media = (semi === -1 ? raw : raw.slice(0, semi)).trim().toLowerCase();
  if (media !== "application/json") {
    return false;
  }
  if (semi === -1) {
    return true;
  }
  const param = raw.slice(semi + 1).trim().toLowerCase();
  return param === "" || param === "charset=utf-8";
}

function readJsonObjectBody(
  req: FixtureReq,
  res: HeaderWriter,
  allowedKeys: readonly string[],
  allowEmpty = false,
): Promise<Record<string, unknown> | null> {
  return new Promise((resolve) => {
    if (!isJsonContentType(req.headers["content-type"])) {
      sendError(res, 415, "UNSUPPORTED_MEDIA_TYPE", "Content-Type must be application/json.");
      resolve(null);
      return;
    }

    const chunks: Uint8Array[] = [];
    let total = 0;
    let tooLarge = false;
    req.on("data", (chunk: Uint8Array | string) => {
      const bytes = typeof chunk === "string" ? UTF8.encode(chunk) : chunk;
      total += bytes.byteLength;
      if (total > MAX_BODY_BYTES) {
        tooLarge = true;
      } else {
        chunks.push(bytes);
      }
    });
    req.on("end", () => {
      if (tooLarge) {
        sendError(res, 413, "PAYLOAD_TOO_LARGE", "Request body exceeds 16 KiB limit.");
        resolve(null);
        return;
      }
      const joined = new Uint8Array(total);
      let offset = 0;
      for (const c of chunks) {
        joined.set(c, offset);
        offset += c.byteLength;
      }
      const raw = UTF8_DECODER.decode(joined).trim();
      if (raw.length === 0) {
        if (allowEmpty) {
          resolve({});
          return;
        }
        sendError(res, 400, "INVALID_REQUEST", "Request body must be a JSON object.");
        resolve(null);
        return;
      }
      let parsed: unknown;
      try {
        parsed = JSON.parse(raw);
      } catch {
        sendError(res, 400, "INVALID_REQUEST", "Malformed JSON body.");
        resolve(null);
        return;
      }
      if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
        sendError(res, 400, "INVALID_REQUEST", "Request body must be a JSON object.");
        resolve(null);
        return;
      }
      const obj = parsed as Record<string, unknown>;
      const allowed = new Set(allowedKeys);
      for (const key of Object.keys(obj)) {
        if (!allowed.has(key)) {
          sendError(res, 400, "INVALID_REQUEST", `Unknown field "${key}".`);
          resolve(null);
          return;
        }
      }
      resolve(obj);
    });
  });
}

function validateRequiredNoteServer(raw: unknown): string | null {
  if (typeof raw !== "string") {
    return null;
  }
  const trimmed = trimLikeRust(raw);
  if (trimmed.length === 0 || CONTROL_CHAR_RE.test(trimmed)) {
    return null;
  }
  if (UTF8.encode(trimmed).length > 500) {
    return null;
  }
  return trimmed;
}

function validateOptionalNoteServer(raw: unknown): { ok: true; value: string | null } | { ok: false } {
  if (raw === undefined || raw === null) {
    return { ok: true, value: null };
  }
  if (typeof raw !== "string" || CONTROL_CHAR_RE.test(raw)) {
    return { ok: false };
  }
  const trimmed = trimLikeRust(raw);
  if (trimmed.length === 0) {
    return { ok: true, value: null };
  }
  if (UTF8.encode(trimmed).length > 500) {
    return { ok: false };
  }
  return { ok: true, value: trimmed };
}

function validateAdminNameServer(raw: unknown): string | null {
  if (typeof raw !== "string") {
    return null;
  }
  const trimmed = trimLikeRust(raw);
  if (trimmed.length === 0 || CONTROL_CHAR_RE.test(trimmed)) {
    return null;
  }
  if (UTF8.encode(trimmed).length > 100) {
    return null;
  }
  return trimmed;
}

function isValidChannelPointServer(raw: unknown): raw is string {
  if (typeof raw !== "string") {
    return false;
  }
  const m = CHANNEL_POINT_RE.exec(raw);
  if (!m) {
    return false;
  }
  const vout = Number.parseInt(m[1]!, 10);
  return Number.isSafeInteger(vout) && vout >= 0 && vout <= 0xffffffff;
}

interface FixtureRequest {
  id: number;
  kind: "receive" | "purchase";
  pubkey: string;
  paymentHash: string;
  invoice: string | null;
  lndAddIndex: number | null;
  invoiceAmountMsat: number;
  feeMsat: number;
  capacitySat: number;
  pushSat: number;
  state: "registered" | "settling" | "settled" | "opened" | "cancelled" | "review" | "refunded";
  amountPaidMsat: number | null;
  channelPoint: string | null;
  note: string | null;
  createdAt: number;
  expiresAt: number;
  updatedAt: number;
  settledAt: number | null;
  openedAt: number | null;
}

interface FixtureHtlc {
  chanId: string;
  htlcIndex: string;
  amountMsat: number;
  expiryHeight: number;
  resolution: "pending" | "settled" | "failed";
  offchain: boolean | null;
}

interface FixtureAttempt {
  id: string;
  requestId: number;
  pubkey: string;
  state: "reserved" | "sent" | "unknown" | "opened" | "cancelled";
  capacitySat: number;
  pushSat: number;
  zeroConf: boolean;
  taproot: boolean;
  baselineOpenChannelPoints: string[] | string;
  baselineClosedChannelPoints: string[] | string;
  channelPoint: string | null;
  failureKind: "rejected" | "ambiguous" | null;
  error: string | null;
  createdAt: number;
  updatedAt: number;
}

interface FixtureAction {
  id: number;
  adminPubkey: string;
  adminName: string;
  action:
    | "pause_channel_opening"
    | "resume_channel_opening"
    | "refund_request"
    | "return_to_settled"
    | "acknowledge_channel"
    | "mark_attempt_opened"
    | "cancel_settling_request";
  requestId: number | null;
  attemptId: string | null;
  channelPoint: string | null;
  amountMsat: number | null;
  note: string | null;
  createdAt: number;
}

interface FixtureChannel {
  channelPoint: string | null;
  list: "open" | "pendingOpen" | "closing" | "closed";
  capacitySat: number;
  initiator: "dunder" | "wallet" | "unknown";
  judgement:
    | "attemptMemo"
    | "otherAttemptMemo"
    | "baseline"
    | "acknowledged"
    | "recordedElsewhere"
    | "unexplained";
  otherAttemptId: string | null;
  recordedRequestId: number | null;
}

interface FixtureAck {
  channelPoint: string;
  adminPubkey: string;
  adminName: string;
  note: string;
  createdAt: number;
}

interface FixtureAdmin {
  pubkey: string;
  name: string;
  createdAt: number;
}

function createFixtureStore(now: number, mode: string) {
  const isEmpty = mode === "empty";
  const lndDown = mode === "warnings-lnd-down";
  const showWarnings = mode === "warnings" || mode === "warnings-lnd-down";

  const requests: FixtureRequest[] = isEmpty
    ? []
    : [
        {
          id: 51,
          kind: "purchase",
          pubkey: WALLET_C,
          paymentHash: "77".repeat(32),
          invoice: "lnbc80u1pjqsettledpurchaseexampleinvoice00000000000000000000000000000000",
          lndAddIndex: 510,
          invoiceAmountMsat: 8_000_000,
          feeMsat: 8_000_000,
          capacitySat: 800_000,
          pushSat: 0,
          state: "settled",
          amountPaidMsat: 8_000_000,
          channelPoint: null,
          note: null,
          createdAt: now - 1_500,
          expiresAt: now - 900,
          updatedAt: now - 1_200,
          settledAt: now - 1_400,
          openedAt: null,
        },
        {
          id: 50,
          kind: "receive",
          pubkey: WALLET_A,
          paymentHash: "88".repeat(32),
          invoice: "lnbc1000u1pjqreviewfullonchaininvoice00000000000000000000000000000000000",
          lndAddIndex: 500,
          invoiceAmountMsat: 100_000_000,
          feeMsat: 1_200_000,
          capacitySat: 1_010_000,
          pushSat: 98_800,
          state: "review",
          amountPaidMsat: 100_000_000,
          channelPoint: null,
          note: null,
          createdAt: now - 2_400,
          expiresAt: now - 1_800,
          updatedAt: now - 700,
          settledAt: now - 2_300,
          openedAt: null,
        },
        {
          id: 49,
          kind: "receive",
          pubkey: WALLET_B,
          paymentHash: "99".repeat(32),
          invoice: "lnbc500u1pjqsettlingexampleinvoice00000000000000000000000000000000000000",
          lndAddIndex: 490,
          invoiceAmountMsat: 50_000_000,
          feeMsat: 1_000_000,
          capacitySat: 1_010_000,
          pushSat: 49_000,
          state: "settling",
          amountPaidMsat: null,
          channelPoint: null,
          note: null,
          createdAt: now - 3_000,
          expiresAt: now - 2_400,
          updatedAt: now - 2_900,
          settledAt: null,
          openedAt: null,
        },
        {
          id: 48,
          kind: "receive",
          pubkey: WALLET_A,
          paymentHash: "11".repeat(32),
          invoice: "lnbc1000u1pjqreviewexampleinvoice00000000000000000000000000000000000000",
          lndAddIndex: 480,
          invoiceAmountMsat: 100_000_000,
          feeMsat: 1_200_000,
          capacitySat: 1_010_000,
          pushSat: 98_800,
          state: "review",
          amountPaidMsat: 100_000_000,
          channelPoint: null,
          note: null,
          createdAt: now - 3_600,
          expiresAt: now - 3_000,
          updatedAt: now - 900,
          settledAt: now - 3_400,
          openedAt: null,
        },
        {
          id: 47,
          kind: "receive",
          pubkey: WALLET_B,
          paymentHash: "22".repeat(32),
          invoice: "lnbc2000u1pjqtruncatedexampleinvoice000000000000000000000000000000000000",
          lndAddIndex: 470,
          invoiceAmountMsat: 200_000_000,
          feeMsat: 2_400_000,
          capacitySat: 1_010_000,
          pushSat: 197_600,
          state: "settled",
          amountPaidMsat: 200_000_000,
          channelPoint: null,
          note: null,
          createdAt: now - 7_200,
          expiresAt: now - 6_600,
          updatedAt: now - 1_200,
          settledAt: now - 7_000,
          openedAt: null,
        },
        {
          id: 46,
          kind: "receive",
          pubkey: WALLET_A,
          paymentHash: "33".repeat(32),
          invoice: "lnbc500u1pjqopenedexampleinvoice000000000000000000000000000000000000000",
          lndAddIndex: 460,
          invoiceAmountMsat: 50_000_000,
          feeMsat: 1_000_000,
          capacitySat: 1_010_000,
          pushSat: 49_000,
          state: "opened",
          amountPaidMsat: 50_000_000,
          channelPoint: CP_OPENED_A,
          note: null,
          createdAt: now - 86_400,
          expiresAt: now - 85_800,
          updatedAt: now - 86_200,
          settledAt: now - 86_300,
          openedAt: now - 86_200,
        },
        {
          id: 45,
          kind: "purchase",
          pubkey: WALLET_C,
          paymentHash: "44".repeat(32),
          invoice: "lnbc50u1pjqpurchaseopenedexampleinvoice00000000000000000000000000000000",
          lndAddIndex: 450,
          invoiceAmountMsat: 5_000_000,
          feeMsat: 5_000_000,
          capacitySat: 500_000,
          pushSat: 0,
          state: "opened",
          amountPaidMsat: 5_000_000,
          channelPoint: CP_OPENED_B,
          note: null,
          createdAt: now - 2 * 86_400,
          expiresAt: now - 2 * 86_400 + 600,
          updatedAt: now - 2 * 86_400 + 120,
          settledAt: now - 2 * 86_400 + 60,
          openedAt: now - 2 * 86_400 + 120,
        },
        {
          id: 44,
          kind: "purchase",
          pubkey: WALLET_C,
          paymentHash: "55".repeat(32),
          invoice: "lnbc60u1pjqrefundedexampleinvoice00000000000000000000000000000000000000",
          lndAddIndex: 440,
          invoiceAmountMsat: 6_000_000,
          feeMsat: 6_000_000,
          capacitySat: 600_000,
          pushSat: 0,
          state: "refunded",
          amountPaidMsat: 6_000_000,
          channelPoint: null,
          note: "Returned fee manually after wallet closed",
          createdAt: now - 5 * 86_400,
          expiresAt: now - 5 * 86_400 + 600,
          updatedAt: now - 4 * 86_400,
          settledAt: now - 5 * 86_400 + 30,
          openedAt: null,
        },
        {
          id: 43,
          kind: "receive",
          pubkey: WALLET_B,
          paymentHash: "66".repeat(32),
          invoice: "lnbc1500u1pjqregisteredexampleinvoice0000000000000000000000000000000000",
          lndAddIndex: 430,
          invoiceAmountMsat: 150_000_000,
          feeMsat: 1_500_000,
          capacitySat: 1_010_000,
          pushSat: 148_500,
          state: "registered",
          amountPaidMsat: null,
          channelPoint: null,
          note: null,
          createdAt: now - 120,
          expiresAt: now + 480,
          updatedAt: now - 120,
          settledAt: null,
          openedAt: null,
        },
      ];

  const htlcsByRequestId = new Map<number, { receivedMsat: number; htlcs: FixtureHtlc[]; truncated: boolean }>([
    [
      50,
      {
        receivedMsat: 100_000_000,
        truncated: false,
        htlcs: [
          {
            chanId: "17592186044416000501",
            htlcIndex: "0",
            amountMsat: 60_000_000,
            expiryHeight: 891_510,
            resolution: "settled",
            offchain: true,
          },
          {
            chanId: "17592186044416000502",
            htlcIndex: "3",
            amountMsat: 40_000_000,
            expiryHeight: 891_512,
            resolution: "settled",
            offchain: false,
          },
        ],
      },
    ],
    [
      48,
      {
        receivedMsat: 70_000_000,
        truncated: false,
        htlcs: [
          {
            chanId: "17592186044416000001",
            htlcIndex: "0",
            amountMsat: 40_000_000,
            expiryHeight: 891_510,
            resolution: "settled",
            offchain: true,
          },
          {
            chanId: "17592186044416000002",
            htlcIndex: "14",
            amountMsat: 30_000_000,
            expiryHeight: 891_512,
            resolution: "settled",
            offchain: false,
          },
          {
            chanId: "17592186044416000003",
            htlcIndex: "7",
            amountMsat: 30_000_000,
            expiryHeight: 891_512,
            resolution: "failed",
            offchain: true,
          },
        ],
      },
    ],
    [
      47,
      {
        receivedMsat: 200_000_000,
        truncated: true,
        htlcs: [
          {
            chanId: "17592186044416000101",
            htlcIndex: "0",
            amountMsat: 50_000_000,
            expiryHeight: 891_500,
            resolution: "settled",
            offchain: true,
          },
          {
            chanId: "17592186044416000102",
            htlcIndex: "1",
            amountMsat: 50_000_000,
            expiryHeight: 891_500,
            resolution: "pending",
            offchain: null,
          },
        ],
      },
    ],
  ]);

  const openAttempts: FixtureAttempt[] = isEmpty
    ? []
    : [
        {
          id: ATTEMPT_UNKNOWN_ID,
          requestId: 47,
          pubkey: WALLET_B,
          state: "unknown",
          capacitySat: 1_010_000,
          pushSat: 197_600,
          zeroConf: true,
          taproot: true,
          baselineOpenChannelPoints: [CP_BASELINE],
          baselineClosedChannelPoints: [],
          channelPoint: null,
          failureKind: "ambiguous",
          error: "lnd RPC OpenChannelSync timed out after 120s",
          createdAt: now - 2_400,
          updatedAt: now - 1_200,
        },
        {
          id: ATTEMPT_MEMO_ID,
          requestId: 47,
          pubkey: WALLET_B,
          state: "cancelled",
          capacitySat: 1_010_000,
          pushSat: 197_600,
          zeroConf: true,
          taproot: true,
          baselineOpenChannelPoints: [CP_BASELINE],
          baselineClosedChannelPoints: [],
          channelPoint: null,
          failureKind: "ambiguous",
          error: "released after timeout; late channel carries this attempt's memo",
          createdAt: now - 2_900,
          updatedAt: now - 2_500,
        },
        {
          id: ATTEMPT_CORRUPT_ID,
          requestId: 48,
          pubkey: WALLET_A,
          state: "unknown",
          capacitySat: 1_010_000,
          pushSat: 98_800,
          zeroConf: true,
          taproot: false,
          baselineOpenChannelPoints: "{not-valid-json-baseline",
          baselineClosedChannelPoints: [],
          channelPoint: null,
          failureKind: "rejected",
          error: "received funding error from peer: channel size rejected",
          createdAt: now - 3_100,
          updatedAt: now - 2_800,
        },
        {
          id: ATTEMPT_OPENED_ID,
          requestId: 46,
          pubkey: WALLET_A,
          state: "opened",
          capacitySat: 1_010_000,
          pushSat: 49_000,
          zeroConf: true,
          taproot: true,
          baselineOpenChannelPoints: [],
          baselineClosedChannelPoints: [],
          channelPoint: CP_OPENED_A,
          failureKind: null,
          error: null,
          createdAt: now - 86_250,
          updatedAt: now - 86_200,
        },
        {
          id: ATTEMPT_CANCELLED_ID,
          requestId: 45,
          pubkey: WALLET_C,
          state: "cancelled",
          capacitySat: 500_000,
          pushSat: 0,
          zeroConf: false,
          taproot: true,
          baselineOpenChannelPoints: [],
          baselineClosedChannelPoints: [],
          channelPoint: null,
          failureKind: "rejected",
          error: "peer disconnected during funding negotiation",
          createdAt: now - 2 * 86_400 + 70,
          updatedAt: now - 2 * 86_400 + 140,
        },
      ];

  const actions: FixtureAction[] = isEmpty
    ? []
    : [
        {
          id: 18,
          adminPubkey: ADMIN_PUBKEY,
          adminName: "Alice",
          action: "acknowledge_channel",
          requestId: 47,
          attemptId: ATTEMPT_UNKNOWN_ID,
          channelPoint: CP_ACKED,
          amountMsat: null,
          note: "Wallet opened a 50k sat channel to Dunder itself while attempt was unresolved",
          createdAt: now - 900,
        },
        {
          id: 17,
          adminPubkey: ADMIN_PUBKEY,
          adminName: "Alice",
          action: "pause_channel_opening",
          requestId: null,
          attemptId: null,
          channelPoint: null,
          amountMsat: null,
          note: "Pausing during on-chain fee spike (> 120 sat/vB)",
          createdAt: now - 1_800,
        },
        {
          id: 16,
          adminPubkey: ADMIN_PUBKEY,
          adminName: "Alice",
          action: "refund_request",
          requestId: 44,
          attemptId: null,
          channelPoint: null,
          amountMsat: 6_000_000,
          note: "Returned 6,000 sat via bolt11 payment hash 99aa... after user cancelled",
          createdAt: now - 4 * 86_400,
        },
        {
          id: 15,
          adminPubkey: ADMIN_PUBKEY,
          adminName: "Alice",
          action: "return_to_settled",
          requestId: 46,
          attemptId: null,
          channelPoint: null,
          amountMsat: null,
          note: "Verified on-chain HTLC claim confirmed 12 blocks deep",
          createdAt: now - 86_280,
        },
        {
          id: 14,
          adminPubkey: ADMIN_PUBKEY,
          adminName: "Alice",
          action: "mark_attempt_opened",
          requestId: 45,
          attemptId: ATTEMPT_CANCELLED_ID,
          channelPoint: CP_OPENED_B,
          amountMsat: null,
          note: "Late channel confirmed on-chain after attempt had been released",
          createdAt: now - 2 * 86_400 + 200,
        },
        {
          id: 13,
          adminPubkey: ADMIN_PUBKEY,
          adminName: "Alice",
          action: "resume_channel_opening",
          requestId: null,
          attemptId: null,
          channelPoint: null,
          amountMsat: null,
          note: "Fees returned below 20 sat/vB",
          createdAt: now - 6 * 86_400,
        },
      ];

  const acknowledgedByAttemptId = new Map<string, FixtureAck[]>([
    [
      ATTEMPT_UNKNOWN_ID,
      [
        {
          channelPoint: CP_ACKED,
          adminPubkey: ADMIN_PUBKEY,
          adminName: "Alice",
          note: "Wallet opened a 50k sat channel to Dunder itself while attempt was unresolved",
          createdAt: now - 900,
        },
      ],
    ],
  ]);

  const channelsByAttemptId = new Map<string, FixtureChannel[]>([
    [
      ATTEMPT_UNKNOWN_ID,
      [
        {
          channelPoint: CP_UNEXPLAINED,
          list: "open",
          capacitySat: 1_010_000,
          initiator: "dunder",
          judgement: "unexplained",
          otherAttemptId: null,
          recordedRequestId: null,
        },
        {
          channelPoint: CP_CLOSED_MATCH,
          list: "closed",
          capacitySat: 1_010_000,
          initiator: "dunder",
          judgement: "unexplained",
          otherAttemptId: null,
          recordedRequestId: null,
        },
        {
          channelPoint: CP_ACKED,
          list: "open",
          capacitySat: 50_000,
          initiator: "wallet",
          judgement: "acknowledged",
          otherAttemptId: null,
          recordedRequestId: null,
        },
        {
          channelPoint: CP_BASELINE,
          list: "open",
          capacitySat: 400_000,
          initiator: "wallet",
          judgement: "baseline",
          otherAttemptId: null,
          recordedRequestId: null,
        },
      ],
    ],
    [
      ATTEMPT_MEMO_ID,
      [
        {
          channelPoint: CP_ATTEMPT_MEMO,
          list: "open",
          capacitySat: 1_010_000,
          initiator: "dunder",
          judgement: "attemptMemo",
          otherAttemptId: null,
          recordedRequestId: null,
        },
        {
          channelPoint: CP_BASELINE,
          list: "open",
          capacitySat: 400_000,
          initiator: "wallet",
          judgement: "baseline",
          otherAttemptId: null,
          recordedRequestId: null,
        },
      ],
    ],
    [
      ATTEMPT_CORRUPT_ID,
      [
        {
          channelPoint: CP_OPENED_A,
          list: "open",
          capacitySat: 1_010_000,
          initiator: "dunder",
          judgement: "recordedElsewhere",
          otherAttemptId: null,
          recordedRequestId: 46,
        },
      ],
    ],
  ]);

  const admins: FixtureAdmin[] = [
    { pubkey: ADMIN_PUBKEY, name: "Alice", createdAt: now - 30 * 86_400 },
    { pubkey: ADMIN_BOB_PUBKEY, name: "Bob", createdAt: now - 7 * 86_400 },
  ];

  return {
    isEmpty,
    lndDown,
    showWarnings,
    channelOpeningConfigEnabled: !showWarnings,
    channelOpeningPaused: showWarnings,
    requests,
    htlcsByRequestId,
    openAttempts,
    actions,
    acknowledgedByAttemptId,
    channelsByAttemptId,
    admins,
    nextActionId: 19,
  };
}

function buildDailyStats(now: number, days: number, isEmpty: boolean) {
  const secsPerDay = 86_400;
  const todayDay = Math.floor(now / secsPerDay);
  const startDay = todayDay - (days - 1);

  const busyOffsets = new Map<number, { cr: number; cp: number; or: number; op: number }>([
    [0, { cr: 4, cp: 2, or: 3, op: 1 }],
    [1, { cr: 11, cp: 4, or: 10, op: 3 }],
    [3, { cr: 6, cp: 1, or: 6, op: 1 }],
    [6, { cr: 18, cp: 7, or: 16, op: 6 }],
    [12, { cr: 9, cp: 3, or: 8, op: 3 }],
    [19, { cr: 24, cp: 8, or: 21, op: 7 }],
    [28, { cr: 5, cp: 2, or: 5, op: 2 }],
    [41, { cr: 31, cp: 11, or: 28, op: 9 }],
    [55, { cr: 14, cp: 5, or: 12, op: 4 }],
    [73, { cr: 8, cp: 0, or: 7, op: 0 }],
    [88, { cr: 15, cp: 6, or: 14, op: 5 }],
  ]);

  const daily = [];
  for (let i = 0; i < days; i += 1) {
    const dayNum = startDay + i;
    const daysAgo = todayDay - dayNum;
    const entry = isEmpty ? undefined : busyOffsets.get(daysAgo);
    daily.push({
      dayStartUnix: dayNum * secsPerDay,
      requestsCreated: {
        receive: entry?.cr ?? 0,
        purchase: entry?.cp ?? 0,
      },
      channelsOpened: {
        receive: entry?.or ?? 0,
        purchase: entry?.op ?? 0,
      },
    });
  }

  return {
    status: "OK",
    days,
    generatedAt: now,
    daily,
  };
}

function createFixtureMiddleware(mode: string): Connect.NextHandleFunction {
  let loggedOut = mode === "login";
  const initialNow = Math.floor(Date.now() / 1000);
  let sessionCreatedAt = initialNow - 1200;
  const store = createFixtureStore(initialNow, mode);
  let sessionAdmin = { pubkey: ADMIN_PUBKEY, name: "Alice" };
  let attemptGetCount = 0;
  let request51GetCount = 0;
  let adminsGetCount = 0;
  let postUnknownSelfRemoveAdminsGets = 0;
  let selfRemoveUnknownTriggered = false;

  const checkActingAdminHeader = (req: FixtureReq, res: HeaderWriter): boolean => {
    // In `acting-admin-mismatch` mode, another tab signed in as Bob after this tab loaded Alice.
    if (mode === "acting-admin-mismatch" && sessionAdmin.pubkey === ADMIN_PUBKEY) {
      sessionAdmin = { pubkey: ADMIN_BOB_PUBKEY, name: "Bob" };
    }
    const raw = req.headers["dunder-acting-admin"];
    if (typeof raw !== "string" || !LOWER_HEX_66_RE.test(raw)) {
      sendError(
        res,
        400,
        "ACTING_ADMIN_REQUIRED",
        "Header Dunder-Acting-Admin must be present once with 66 lower-case hexadecimal characters.",
      );
      return false;
    }
    if (raw !== sessionAdmin.pubkey) {
      sendError(
        res,
        409,
        "ACTING_ADMIN_MISMATCH",
        "Acting admin does not match the authenticated session.",
      );
      return false;
    }
    return true;
  };

  const maybeInjectWriteFault = async (
    req: FixtureReq,
    res: HeaderWriter,
    conflictCode: string,
    conflictReason: string,
  ): Promise<boolean> => {
    if (mode === "write-slow") {
      await new Promise((r) => setTimeout(r, 400));
      return false;
    }
    if (mode === "write-delayed-ok") {
      await new Promise((r) => setTimeout(r, 900));
      return false;
    }
    if (mode === "write-delayed-500") {
      await new Promise((r) => setTimeout(r, 900));
      sendError(res, 500, "INTERNAL_ERROR", "Injected delayed fixture internal error.");
      return true;
    }
    if (mode === "write-hang") {
      return true;
    }
    if (mode === "write-drop") {
      req.socket?.destroy();
      return true;
    }
    if (mode === "write-500") {
      sendError(res, 500, "INTERNAL_ERROR", "Injected fixture internal error.");
      return true;
    }
    if (mode === "write-lnd-down") {
      sendError(
        res,
        503,
        "LND_UNAVAILABLE",
        "lnd did not answer within 20 seconds. Nothing was recorded.",
      );
      return true;
    }
    if (mode === "write-bad-shape") {
      sendJson(res, 200, { status: "OK", unexpected: "missing-fields" });
      return true;
    }
    if (mode === "write-401") {
      loggedOut = true;
      sendError(res, 401, "UNAUTHORIZED", "Authentication required.");
      return true;
    }
    if (mode === "write-conflict") {
      sendError(res, 409, conflictCode, conflictReason);
      return true;
    }
    return false;
  };

  return (req, res, next): void => {
    const httpReq = req as unknown as FixtureReq;
    const httpRes = res as HeaderWriter;
    const rawUrl = httpReq.url ?? "/";
    const pathname = rawUrl.split("?")[0] ?? "/";

    if (!pathname.startsWith("/admin/api/")) {
      if (pathname === "/admin" || pathname.startsWith("/admin/")) {
        applyDashboardSecurityHeaders(httpRes, pathname);
      }
      next();
      return;
    }

    const now = Math.floor(Date.now() / 1000);
    const method = httpReq.method ?? "GET";

    if (pathname === "/admin/api/login/start") {
      if (method !== "POST") {
        sendError(httpRes, 405, "METHOD_NOT_ALLOWED", "Method not allowed.");
        return;
      }
      sendJson(httpRes, 200, {
        status: "OK",
        lnurl: FIXTURE_LNURL,
        k1: "a".repeat(64),
        token: "b".repeat(64),
        expiresInSecs: 300,
      });
      return;
    }

    if (pathname === "/admin/api/login/complete") {
      if (method !== "POST") {
        sendError(httpRes, 405, "METHOD_NOT_ALLOWED", "Method not allowed.");
        return;
      }
      sendJson(httpRes, 200, { status: "OK", state: "pending" });
      return;
    }

    if (pathname === "/admin/api/logout") {
      if (method !== "POST") {
        sendError(httpRes, 405, "METHOD_NOT_ALLOWED", "Method not allowed.");
        return;
      }
      loggedOut = true;
      sendJson(httpRes, 200, { status: "OK" });
      return;
    }

    if (loggedOut) {
      sendError(httpRes, 401, "UNAUTHORIZED", "Authentication required.");
      return;
    }

    if (pathname === "/admin/api/session" && method === "GET") {
      sendJson(httpRes, 200, {
        status: "OK",
        admin: {
          pubkey: sessionAdmin.pubkey,
          name: sessionAdmin.name,
        },
        createdAt: sessionCreatedAt,
        lastSeenAt: now,
        expiresAt: sessionCreatedAt + 43200,
        idleExpiresAt: now + 1800,
      });
      return;
    }

    if (pathname === "/admin/api/overview" && method === "GET") {
      const counts = {
        registered: 0,
        settling: 0,
        settled: 0,
        opened: 0,
        cancelled: 0,
        review: 0,
        refunded: 0,
      };
      let owedPushSat = 0;
      for (const r of store.requests) {
        counts[r.state] += 1;
        if (r.state === "settled" && r.kind === "receive") {
          owedPushSat += r.pushSat;
        }
      }
      const unknownCount = store.openAttempts.filter((a) => a.state === "unknown").length;
      sendJson(httpRes, 200, {
        status: "OK",
        channelOpeningEnabled:
          store.channelOpeningConfigEnabled && !store.channelOpeningPaused,
        channelOpeningConfigEnabled: store.channelOpeningConfigEnabled,
        channelOpeningPaused: store.channelOpeningPaused,
        requestsByState: counts,
        owed: { count: counts.settled, receivePushSat: owedPushSat },
        reviewCount: counts.review,
        unknownOpenAttemptCount: unknownCount,
      });
      return;
    }

    if (pathname === "/admin/api/node" && method === "GET") {
      if (store.lndDown) {
        sendError(httpRes, 503, "LND_UNAVAILABLE", "Unable to query node status from lnd.");
        return;
      }
      sendJson(httpRes, 200, {
        status: "OK",
        identityPubkey:
          "0390a2d8f4c1b7e5a6d3c2b1a09f8e7d6c5b4a3928172635445362718091a2b3c4",
        alias: "dunder-lsp-mainnet",
        version: "0.21.8-beta commit=v0.21.8-beta",
        blockHeight: 891420,
        syncedToChain: mode !== "warnings",
        onChainBalance: {
          confirmedSat: 14500000,
          unconfirmedSat: 250000,
          anchorReserveSat: 40000,
        },
      });
      return;
    }

    // POST /admin/api/channel-opening
    if (pathname === "/admin/api/channel-opening") {
      if (method !== "POST") {
        sendError(httpRes, 405, "METHOD_NOT_ALLOWED", "Method not allowed.");
        return;
      }
      if (!checkActingAdminHeader(httpReq, httpRes)) {
        return;
      }
      void (async () => {
        const body = await readJsonObjectBody(httpReq, httpRes, ["paused", "note"]);
        if (!body) {
          return;
        }
        if (typeof body["paused"] !== "boolean") {
          sendError(httpRes, 400, "INVALID_REQUEST", "Field paused must be a boolean.");
          return;
        }
        const noteRes = validateOptionalNoteServer(body["note"]);
        if (!noteRes.ok) {
          sendError(httpRes, 400, "INVALID_REQUEST", "Invalid note.");
          return;
        }
        if (
          await maybeInjectWriteFault(
            httpReq,
            httpRes,
            "RATE_LIMITED",
            "Injected conflict/refusal for channel-opening.",
          )
        ) {
          return;
        }
        if (mode === "session-change-during-write") {
          // Another tab signs in as Bob while Alice's write is in flight.
          sessionAdmin = { pubkey: ADMIN_BOB_PUBKEY, name: "Bob" };
          sessionCreatedAt = now;
          await new Promise((r) => setTimeout(r, 600));
        }
        const targetPaused = body["paused"];
        if (mode === "write-unchanged" || store.channelOpeningPaused === targetPaused) {
          const effectivePaused = mode === "write-unchanged" ? targetPaused : store.channelOpeningPaused;
          sendJson(httpRes, 200, {
            status: "OK",
            channelOpeningEnabled:
              store.channelOpeningConfigEnabled && !effectivePaused,
            channelOpeningConfigEnabled: store.channelOpeningConfigEnabled,
            channelOpeningPaused: effectivePaused,
            changed: false,
            action: null,
          });
          return;
        }
        store.channelOpeningPaused = targetPaused;
        const action: FixtureAction = {
          id: store.nextActionId++,
          adminPubkey: sessionAdmin.pubkey,
          adminName: sessionAdmin.name,
          action: targetPaused ? "pause_channel_opening" : "resume_channel_opening",
          requestId: null,
          attemptId: null,
          channelPoint: null,
          amountMsat: null,
          note: noteRes.value,
          createdAt: now,
        };
        store.actions.unshift(action);
        sendJson(httpRes, 200, {
          status: "OK",
          channelOpeningEnabled:
            store.channelOpeningConfigEnabled && !store.channelOpeningPaused,
          channelOpeningConfigEnabled: store.channelOpeningConfigEnabled,
          channelOpeningPaused: store.channelOpeningPaused,
          changed: true,
          action,
        });
      })();
      return;
    }

    // Request write endpoints
    const reqActionMatch = /^\/admin\/api\/requests\/([1-9]\d*)\/(refund|return-to-settled|cancel-settling)$/.exec(
      pathname,
    );
    if (reqActionMatch) {
      if (method !== "POST") {
        sendError(httpRes, 405, "METHOD_NOT_ALLOWED", "Method not allowed.");
        return;
      }
      if (!checkActingAdminHeader(httpReq, httpRes)) {
        return;
      }
      const id = Number.parseInt(reqActionMatch[1]!, 10);
      const kind = reqActionMatch[2]!;
      void (async () => {
        const allowed = kind === "refund" ? ["note", "amountMsat"] : ["note"];
        const body = await readJsonObjectBody(httpReq, httpRes, allowed);
        if (!body) {
          return;
        }
        const note = validateRequiredNoteServer(body["note"]);
        if (note === null) {
          sendError(httpRes, 400, "INVALID_REQUEST", "Note must be 1 to 500 UTF-8 bytes without control characters.");
          return;
        }
        if (kind === "refund") {
          const amt = body["amountMsat"];
          if (typeof amt !== "number" || !Number.isSafeInteger(amt) || amt < 0) {
            sendError(httpRes, 400, "INVALID_REQUEST", "amountMsat must be a non-negative integer.");
            return;
          }
        }
        const conflictMap: Record<string, [string, string]> = {
          refund: [
            "UNEXPLAINED_WALLET_CHANNEL",
            `Wallet has an unexplained channel ${CP_UNEXPLAINED} since a sent open attempt. Acknowledge it first.`,
          ],
          "return-to-settled": [
            "INSUFFICIENT_SETTLED_AMOUNT",
            "Settled payment parts (70000000 msat) are less than invoiceAmountMsat (100000000 msat).",
          ],
          "cancel-settling": [
            "INVOICE_EXISTS_ON_LND",
            "lnd still has the invoice for this request in state ACCEPTED.",
          ],
        };
        const [code, reason] = conflictMap[kind]!;
        if (await maybeInjectWriteFault(httpReq, httpRes, code, reason)) {
          return;
        }

        const reqRow = store.requests.find((r) => r.id === id);
        if (!reqRow) {
          sendError(httpRes, 404, "NOT_FOUND", "Request not found.");
          return;
        }
        const htlcInfo = store.htlcsByRequestId.get(id);
        const receivedMsat = htlcInfo ? htlcInfo.receivedMsat : (reqRow.amountPaidMsat ?? 0);
        const htlcs = htlcInfo ? htlcInfo.htlcs : [];
        const hasPending = htlcs.some((h) => h.resolution === "pending");
        const hasBlockingAttempt = store.openAttempts.some(
          (a) =>
            a.requestId === id &&
            (a.state === "reserved" || a.state === "sent" || a.state === "unknown" || a.state === "opened"),
        );

        if (kind === "refund") {
          const amountMsat = body["amountMsat"] as number;
          if (!(reqRow.state === "review" || (reqRow.state === "settled" && reqRow.kind === "purchase"))) {
            sendError(httpRes, 409, "REQUEST_NOT_REFUNDABLE", "Request is not refundable in its current state.");
            return;
          }
          if (hasPending) {
            sendError(httpRes, 409, "PENDING_PAYMENT_PARTS", "One or more payment parts are still pending.");
            return;
          }
          if (hasBlockingAttempt) {
            sendError(httpRes, 409, "ACTIVE_OPEN_ATTEMPT", "Request has an active or opened channel open attempt.");
            return;
          }
          if (amountMsat > receivedMsat) {
            sendError(
              httpRes,
              409,
              "REFUND_AMOUNT_EXCEEDS_RECEIVED",
              `Refund amount (${amountMsat} msat) exceeds receivedMsat (${receivedMsat} msat).`,
            );
            return;
          }
          reqRow.state = "refunded";
          reqRow.note = note;
          reqRow.updatedAt = now;
          const action: FixtureAction = {
            id: store.nextActionId++,
            adminPubkey: sessionAdmin.pubkey,
            adminName: sessionAdmin.name,
            action: "refund_request",
            requestId: id,
            attemptId: null,
            channelPoint: null,
            amountMsat,
            note,
            createdAt: now,
          };
          store.actions.unshift(action);
          sendJson(httpRes, 200, { status: "OK", request: reqRow, receivedMsat, action });
          return;
        }

        if (kind === "return-to-settled") {
          if (reqRow.state !== "review") {
            sendError(httpRes, 409, "REQUEST_NOT_IN_REVIEW", "Request is not in review.");
            return;
          }
          if (hasPending) {
            sendError(httpRes, 409, "PENDING_PAYMENT_PARTS", "One or more payment parts are still pending.");
            return;
          }
          if (hasBlockingAttempt) {
            sendError(httpRes, 409, "ACTIVE_OPEN_ATTEMPT", "Request has an active or opened channel open attempt.");
            return;
          }
          if (receivedMsat < reqRow.invoiceAmountMsat) {
            sendError(
              httpRes,
              409,
              "INSUFFICIENT_SETTLED_AMOUNT",
              `Settled parts (${receivedMsat} msat) are less than invoice amount (${reqRow.invoiceAmountMsat} msat).`,
            );
            return;
          }
          reqRow.state = "settled";
          reqRow.updatedAt = now;
          const action: FixtureAction = {
            id: store.nextActionId++,
            adminPubkey: sessionAdmin.pubkey,
            adminName: sessionAdmin.name,
            action: "return_to_settled",
            requestId: id,
            attemptId: null,
            channelPoint: null,
            amountMsat: null,
            note,
            createdAt: now,
          };
          store.actions.unshift(action);
          sendJson(httpRes, 200, { status: "OK", request: reqRow, action });
          return;
        }

        // cancel-settling
        if (reqRow.state !== "settling") {
          sendError(httpRes, 409, "REQUEST_NOT_SETTLING", "Request is not in settling state.");
          return;
        }
        reqRow.state = "cancelled";
        reqRow.updatedAt = now;
        const action: FixtureAction = {
          id: store.nextActionId++,
          adminPubkey: sessionAdmin.pubkey,
          adminName: sessionAdmin.name,
          action: "cancel_settling_request",
          requestId: id,
          attemptId: null,
          channelPoint: null,
          amountMsat: null,
          note,
          createdAt: now,
        };
        store.actions.unshift(action);
        sendJson(httpRes, 200, { status: "OK", request: reqRow, action });
      })();
      return;
    }

    // Open-attempt write endpoints
    const attemptActionMatch = /^\/admin\/api\/open-attempts\/([0-9a-f]{32})\/(acknowledge-channel|mark-opened)$/.exec(
      pathname,
    );
    if (attemptActionMatch) {
      if (method !== "POST") {
        sendError(httpRes, 405, "METHOD_NOT_ALLOWED", "Method not allowed.");
        return;
      }
      if (!checkActingAdminHeader(httpReq, httpRes)) {
        return;
      }
      const attemptId = attemptActionMatch[1]!;
      const kind = attemptActionMatch[2]!;
      void (async () => {
        const body = await readJsonObjectBody(httpReq, httpRes, ["channelPoint", "note"]);
        if (!body) {
          return;
        }
        if (!isValidChannelPointServer(body["channelPoint"])) {
          sendError(httpRes, 400, "INVALID_REQUEST", "Invalid channelPoint.");
          return;
        }
        const note = validateRequiredNoteServer(body["note"]);
        if (note === null) {
          sendError(httpRes, 400, "INVALID_REQUEST", "Note must be 1 to 500 UTF-8 bytes without control characters.");
          return;
        }
        const channelPoint = body["channelPoint"];
        if (
          await maybeInjectWriteFault(
            httpReq,
            httpRes,
            kind === "acknowledge-channel" ? "CHANNEL_MATCHES_ATTEMPT" : "CHANNEL_LACKS_ATTEMPT_MEMO",
            kind === "acknowledge-channel"
              ? `Channel ${channelPoint} looks like this attempt's own channel.`
              : `Channel ${channelPoint} is open and does not carry this attempt's memo.`,
          )
        ) {
          return;
        }

        const attempt = store.openAttempts.find((a) => a.id === attemptId);
        if (!attempt) {
          sendError(httpRes, 404, "NOT_FOUND", "Open attempt not found.");
          return;
        }
        const parentReq = store.requests.find((r) => r.id === attempt.requestId);
        if (!parentReq) {
          sendError(httpRes, 404, "NOT_FOUND", "Parent request not found.");
          return;
        }
        const attemptAllowed =
          attempt.state === "unknown" || (attempt.state === "cancelled" && attempt.failureKind !== null);
        if (!attemptAllowed) {
          sendError(httpRes, 409, "ATTEMPT_STATE_NOT_ALLOWED", "Attempt state does not allow this action.");
          return;
        }
        if (
          typeof attempt.baselineOpenChannelPoints === "string" ||
          typeof attempt.baselineClosedChannelPoints === "string"
        ) {
          sendError(httpRes, 409, "CORRUPT_BASELINE", "Stored baselines could not be parsed.");
          return;
        }
        const channels = store.channelsByAttemptId.get(attemptId) ?? [];
        const ch = channels.find((c) => c.channelPoint === channelPoint);
        if (!ch) {
          sendError(httpRes, 409, "CHANNEL_NOT_FOUND_ON_LND", `Channel ${channelPoint} was not found on lnd.`);
          return;
        }

        if (kind === "acknowledge-channel") {
          if (parentReq.state !== "settled" && parentReq.state !== "review") {
            sendError(httpRes, 409, "REQUEST_ALREADY_FINAL", "Request is already in a final state.");
            return;
          }
          const acks = store.acknowledgedByAttemptId.get(attemptId) ?? [];
          if (mode === "write-unchanged" || acks.some((a) => a.channelPoint === channelPoint)) {
            sendJson(httpRes, 200, {
              status: "OK",
              attemptId,
              channelPoint,
              changed: false,
              action: null,
            });
            return;
          }
          if (ch.judgement === "attemptMemo") {
            sendError(httpRes, 409, "CHANNEL_CARRIES_ATTEMPT_MEMO", "Channel carries this attempt's memo.");
            return;
          }
          if (ch.judgement === "baseline") {
            sendError(httpRes, 409, "CHANNEL_IN_BASELINE", "Channel is already in this attempt's baseline.");
            return;
          }
          acks.push({
            channelPoint,
            adminPubkey: sessionAdmin.pubkey,
            adminName: sessionAdmin.name,
            note,
            createdAt: now,
          });
          store.acknowledgedByAttemptId.set(attemptId, acks);
          ch.judgement = "acknowledged";
          const action: FixtureAction = {
            id: store.nextActionId++,
            adminPubkey: sessionAdmin.pubkey,
            adminName: sessionAdmin.name,
            action: "acknowledge_channel",
            requestId: attempt.requestId,
            attemptId,
            channelPoint,
            amountMsat: null,
            note,
            createdAt: now,
          };
          store.actions.unshift(action);
          sendJson(httpRes, 200, {
            status: "OK",
            attemptId,
            channelPoint,
            changed: true,
            action,
          });
          return;
        }

        // mark-opened
        if (parentReq.state !== "settled") {
          sendError(httpRes, 409, "REQUEST_NOT_SETTLED", "Request is not in settled state.");
          return;
        }
        if (ch.judgement === "baseline") {
          sendError(httpRes, 409, "CHANNEL_IN_BASELINE", "Channel is in baseline.");
          return;
        }
        if (ch.judgement === "acknowledged") {
          sendError(httpRes, 409, "CHANNEL_ALREADY_ACKNOWLEDGED", "Channel was already acknowledged.");
          return;
        }
        if ((ch.list === "open" || ch.list === "pendingOpen") && ch.judgement !== "attemptMemo") {
          sendError(httpRes, 409, "CHANNEL_LACKS_ATTEMPT_MEMO", "Open channel lacks this attempt's memo.");
          return;
        }
        if (ch.capacitySat !== attempt.capacitySat) {
          sendError(httpRes, 409, "CHANNEL_CAPACITY_MISMATCH", "Channel capacity mismatch.");
          return;
        }
        if (ch.initiator === "wallet") {
          sendError(httpRes, 409, "CHANNEL_OPENED_BY_WALLET", "Channel was opened by the wallet.");
          return;
        }
        attempt.state = "opened";
        attempt.channelPoint = channelPoint;
        attempt.updatedAt = now;
        parentReq.state = "opened";
        parentReq.channelPoint = channelPoint;
        parentReq.openedAt = now;
        parentReq.updatedAt = now;
        const action: FixtureAction = {
          id: store.nextActionId++,
          adminPubkey: sessionAdmin.pubkey,
          adminName: sessionAdmin.name,
          action: "mark_attempt_opened",
          requestId: attempt.requestId,
          attemptId,
          channelPoint,
          amountMsat: null,
          note,
          createdAt: now,
        };
        store.actions.unshift(action);
        sendJson(httpRes, 200, {
          status: "OK",
          openAttempt: attempt,
          request: parentReq,
          action,
        });
      })();
      return;
    }

    // Admins list & add
    if (pathname === "/admin/api/admins") {
      if (method === "GET") {
        if (mode === "self-remove-unknown-read-then-401" && selfRemoveUnknownTriggered) {
          postUnknownSelfRemoveAdminsGets += 1;
          if (postUnknownSelfRemoveAdminsGets >= 2) {
            loggedOut = true;
            sendError(httpRes, 401, "UNAUTHORIZED", "Authentication required.");
            return;
          }
        }
        if (mode === "admins-slow-reload") {
          adminsGetCount += 1;
          if (adminsGetCount >= 2) {
            void (async () => {
              await new Promise((r) => setTimeout(r, 800));
              sendJson(httpRes, 200, { status: "OK", admins: store.admins });
            })();
            return;
          }
        }
        if (mode === "admins-reload-changed") {
          adminsGetCount += 1;
          if (adminsGetCount >= 2) {
            const bob = store.admins.find((a) => a.pubkey === ADMIN_BOB_PUBKEY);
            if (bob) {
              bob.name = "Bob (renamed)";
            }
          }
        }
        sendJson(httpRes, 200, { status: "OK", admins: store.admins });
        return;
      }
      if (method === "POST") {
        if (!checkActingAdminHeader(httpReq, httpRes)) {
          return;
        }
        void (async () => {
          const body = await readJsonObjectBody(httpReq, httpRes, ["pubkey", "name"]);
          if (!body) {
            return;
          }
          const pubkey = body["pubkey"];
          if (typeof pubkey !== "string" || !PUBKEY_RE.test(pubkey)) {
            sendError(
              httpRes,
              400,
              "INVALID_REQUEST",
              "Public key must be 66 lower-case hexadecimal characters starting with 02 or 03.",
            );
            return;
          }
          const name = validateAdminNameServer(body["name"]);
          if (name === null) {
            sendError(
              httpRes,
              400,
              "INVALID_REQUEST",
              "Admin name must be 1 to 100 UTF-8 bytes with no control characters.",
            );
            return;
          }
          if (
            await maybeInjectWriteFault(
              httpReq,
              httpRes,
              "ADMIN_ALREADY_EXISTS",
              "An admin with this public key already exists.",
            )
          ) {
            return;
          }
          if (store.admins.some((a) => a.pubkey === pubkey)) {
            sendError(
              httpRes,
              409,
              "ADMIN_ALREADY_EXISTS",
              "An admin with this public key already exists.",
            );
            return;
          }
          const created: FixtureAdmin = { pubkey, name, createdAt: now };
          store.admins.push(created);
          sendJson(httpRes, 200, { status: "OK", admin: created });
        })();
        return;
      }
      sendError(httpRes, 405, "METHOD_NOT_ALLOWED", "Method not allowed.");
      return;
    }

    // DELETE /admin/api/admins/<pubkey>
    if (pathname.startsWith("/admin/api/admins/")) {
      if (method !== "DELETE") {
        sendError(httpRes, 405, "METHOD_NOT_ALLOWED", "Method not allowed.");
        return;
      }
      if (!checkActingAdminHeader(httpReq, httpRes)) {
        return;
      }
      const targetPubkey = pathname.slice("/admin/api/admins/".length);
      void (async () => {
        const body = await readJsonObjectBody(httpReq, httpRes, [], true);
        if (!body) {
          return;
        }
        if (!/^[0-9a-f]{66}$/.test(targetPubkey)) {
          sendError(httpRes, 400, "INVALID_REQUEST", "Invalid admin public key.");
          return;
        }
        if (
          await maybeInjectWriteFault(
            httpReq,
            httpRes,
            "LAST_ADMIN",
            "Cannot remove the last admin.",
          )
        ) {
          return;
        }
        const idx = store.admins.findIndex((a) => a.pubkey === targetPubkey);
        if (idx === -1) {
          sendError(httpRes, 404, "NOT_FOUND", "Admin not found.");
          return;
        }
        if (store.admins.length <= 1) {
          sendError(httpRes, 409, "LAST_ADMIN", "Cannot remove the last admin.");
          return;
        }
        if (targetPubkey === sessionAdmin.pubkey && mode === "self-remove-unknown-read-then-401") {
          selfRemoveUnknownTriggered = true;
          sendError(httpRes, 500, "INTERNAL_ERROR", "Injected uncertain self-removal error.");
          return;
        }
        store.admins.splice(idx, 1);
        if (targetPubkey === sessionAdmin.pubkey) {
          loggedOut = true;
          // In `self-remove-unknown-401`, commit the self-removal (revoking the session)
          // and cut the connection mid-response (after writing headers and a partial body so
          // the browser does not transparently retry a 0-byte EOF on a reused keep-alive
          // socket). The client sees an unknown outcome followed by 401 on the list reload.
          if (mode === "self-remove-unknown-401") {
            httpRes.statusCode = 200;
            httpRes.setHeader("Content-Type", "application/json");
            httpRes.setHeader("Content-Length", "100");
            httpRes.write?.('{"status":');
            httpReq.socket?.destroy();
            return;
          }
          // In `self-remove-401-race`, hold the DELETE answer briefly after revoking the
          // session so a concurrent GET (admins list or session deadline) answers 401 first.
          if (mode === "self-remove-401-race") {
            await new Promise((r) => setTimeout(r, 450));
          }
        }
        sendJson(httpRes, 200, { status: "OK", pubkey: targetPubkey });
      })();
      return;
    }

    if (pathname === "/admin/api/requests" && method === "GET") {
      const qs = parseFixtureQuery(rawUrl);
      const stateFilter = qs.get("state");
      const pubkeyFilter = qs.get("pubkey");
      const beforeIdRaw = qs.get("beforeId");
      const limitRaw = qs.get("limit");
      const limit = limitRaw ? Number.parseInt(limitRaw, 10) : 50;
      const beforeId = beforeIdRaw ? Number.parseInt(beforeIdRaw, 10) : null;

      let filtered = store.requests.slice();
      if (stateFilter) {
        filtered = filtered.filter((r) => r.state === stateFilter);
      }
      if (pubkeyFilter) {
        filtered = filtered.filter((r) => r.pubkey === pubkeyFilter);
      }
      if (beforeId !== null) {
        filtered = filtered.filter((r) => r.id < beforeId);
      }
      const page = filtered.slice(0, limit);
      const nextBeforeId =
        filtered.length > limit && page.length > 0 ? page[page.length - 1]!.id : null;
      sendJson(httpRes, 200, {
        status: "OK",
        requests: page,
        nextBeforeId,
      });
      return;
    }

    if (pathname.startsWith("/admin/api/requests/") && method === "GET") {
      const idStr = pathname.slice("/admin/api/requests/".length);
      const id = Number.parseInt(idStr, 10);
      const reqRow = store.requests.find((r) => r.id === id);
      if (!reqRow) {
        sendError(httpRes, 404, "NOT_FOUND", "Request not found.");
        return;
      }
      if (mode === "request-reload-changed" && id === 51) {
        request51GetCount += 1;
        if (request51GetCount >= 2) {
          reqRow.state = "opened";
          reqRow.channelPoint = CP_OPENED_B;
          reqRow.openedAt = now;
        }
      }

      const custom = store.htlcsByRequestId.get(id);
      if (custom) {
        sendJson(httpRes, 200, {
          status: "OK",
          request: reqRow,
          receivedMsat: custom.receivedMsat,
          htlcs: custom.htlcs,
          htlcsTruncated: custom.truncated,
          openAttempts: store.openAttempts.filter((a) => a.requestId === id),
          openAttemptsTruncated: id === 47,
          actions: store.actions.filter((a) => a.requestId === id),
          actionsTruncated: id === 47,
        });
        return;
      }

      sendJson(httpRes, 200, {
        status: "OK",
        request: reqRow,
        receivedMsat: reqRow.amountPaidMsat ?? 0,
        htlcs:
          reqRow.amountPaidMsat !== null
            ? [
                {
                  chanId: "17592186044416000201",
                  htlcIndex: "0",
                  amountMsat: reqRow.amountPaidMsat,
                  expiryHeight: 891_400,
                  resolution: "settled",
                  offchain: true,
                },
              ]
            : [],
        htlcsTruncated: false,
        openAttempts: store.openAttempts.filter((a) => a.requestId === id),
        openAttemptsTruncated: false,
        actions: store.actions.filter((a) => a.requestId === id),
        actionsTruncated: false,
      });
      return;
    }

    if (pathname === "/admin/api/open-attempts" && method === "GET") {
      const qs = parseFixtureQuery(rawUrl);
      const stateFilter = qs.get("state");
      const cursor = qs.get("cursor");
      const limitRaw = qs.get("limit");
      const limit = limitRaw ? Number.parseInt(limitRaw, 10) : 50;

      let filtered = store.openAttempts.slice();
      if (stateFilter) {
        filtered = filtered.filter((a) => a.state === stateFilter);
      }
      if (cursor) {
        const [tsStr, idStr] = cursor.split(":");
        const ts = Number.parseInt(tsStr ?? "0", 10);
        filtered = filtered.filter(
          (a) => a.createdAt < ts || (a.createdAt === ts && a.id < (idStr ?? "")),
        );
      }
      const page = filtered.slice(0, limit);
      const last = page[page.length - 1];
      const nextCursor =
        filtered.length > limit && last ? `${last.createdAt}:${last.id}` : null;
      sendJson(httpRes, 200, {
        status: "OK",
        openAttempts: page,
        nextCursor,
      });
      return;
    }

    if (pathname.startsWith("/admin/api/open-attempts/") && method === "GET") {
      const id = pathname.slice("/admin/api/open-attempts/".length);
      const attempt = store.openAttempts.find((a) => a.id === id);
      if (!attempt) {
        sendError(httpRes, 404, "NOT_FOUND", "Open attempt not found.");
        return;
      }
      if (mode === "attempt-reload-lnd-down" && id === ATTEMPT_UNKNOWN_ID) {
        attemptGetCount += 1;
        store.lndDown = attemptGetCount >= 2;
      }
      const parentReq = store.requests.find((r) => r.id === attempt.requestId);
      const requestState = parentReq ? parentReq.state : "settled";
      const baselinesParse =
        typeof attempt.baselineOpenChannelPoints !== "string" &&
        typeof attempt.baselineClosedChannelPoints !== "string";
      const acks = store.acknowledgedByAttemptId.get(id) ?? [];
      const channels = store.channelsByAttemptId.get(id) ?? (
        attempt.channelPoint
          ? [
              {
                channelPoint: attempt.channelPoint,
                list: "open" as const,
                capacitySat: attempt.capacitySat,
                initiator: "dunder" as const,
                judgement: "attemptMemo" as const,
                otherAttemptId: null,
                recordedRequestId: null,
              },
            ]
          : []
      );

      let verdict: { status: string; channelPoint: string | null; reason: string | null } | null = null;
      if (!store.lndDown) {
        if (!baselinesParse) {
          verdict = {
            status: "corruptBaseline",
            channelPoint: null,
            reason: "Stored channel baselines could not be parsed.",
          };
        } else {
          const memoCh = channels.find((c) => c.judgement === "attemptMemo");
          const unexpOpen = channels.find(
            (c) => c.judgement === "unexplained" && (c.list === "open" || c.list === "pendingOpen"),
          );
          const unexpClosed = channels.find(
            (c) => c.judgement === "unexplained" && (c.list === "closing" || c.list === "closed"),
          );
          if (memoCh) {
            verdict = {
              status: "matchingMemo",
              channelPoint: memoCh.channelPoint,
              reason: `Channel ${memoCh.channelPoint} carries this attempt's memo.`,
            };
          } else if (unexpOpen) {
            verdict = {
              status: "unexpectedOpenChannel",
              channelPoint: unexpOpen.channelPoint,
              reason: `Open or pending-open channel ${unexpOpen.channelPoint} is not in the attempt's open baseline or acknowledged channels.`,
            };
          } else if (unexpClosed) {
            verdict = {
              status: "unexpectedClosedChannel",
              channelPoint: unexpClosed.channelPoint,
              reason: `Closing or closed channel ${unexpClosed.channelPoint} is not in the attempt's baselines or acknowledged channels.`,
            };
          } else {
            verdict = { status: "clean", channelPoint: null, reason: null };
          }
        }
      }

      sendJson(httpRes, 200, {
        status: "OK",
        openAttempt: attempt,
        requestId: attempt.requestId,
        requestState,
        baselinesParse,
        acknowledgedChannels: acks,
        lndAvailable: !store.lndDown,
        error: store.lndDown ? "Unable to query wallet channels from lnd." : null,
        verdict,
        channels: store.lndDown ? [] : channels,
      });
      return;
    }

    if (pathname === "/admin/api/pending-channels" && method === "GET") {
      if (store.lndDown) {
        sendJson(httpRes, 200, {
          status: "OK",
          lndAvailable: false,
          error: "Unable to query pending channels from lnd.",
          totalLimboBalanceSat: null,
          pendingOpenChannels: [],
          waitingCloseChannels: [],
          pendingForceClosingChannels: [],
        });
        return;
      }
      if (store.isEmpty) {
        sendJson(httpRes, 200, {
          status: "OK",
          lndAvailable: true,
          error: null,
          totalLimboBalanceSat: 0,
          pendingOpenChannels: [],
          waitingCloseChannels: [],
          pendingForceClosingChannels: [],
        });
        return;
      }
      sendJson(httpRes, 200, {
        status: "OK",
        lndAvailable: true,
        error: null,
        totalLimboBalanceSat: 550_000,
        pendingOpenChannels: [
          {
            remoteNodePub: WALLET_B,
            channelPoint: CP_PENDING_OPEN,
            capacitySat: 1_010_000,
            localBalanceSat: 811_200,
            remoteBalanceSat: 197_600,
            private: true,
            memo: `dunder-payout:${ATTEMPT_UNKNOWN_ID}`,
            commitFeeSat: 1_200,
            confirmationsUntilActive: 1,
            confirmationHeight: 0,
            fundingExpiryBlocks: 2016,
          },
        ],
        waitingCloseChannels: [
          {
            remoteNodePub: WALLET_A,
            channelPoint: CP_WAITING_CLOSE,
            capacitySat: 500_000,
            localBalanceSat: 400_000,
            remoteBalanceSat: 98_000,
            private: true,
            memo: "",
            limboBalanceSat: 400_000,
            closingTxid: "a".repeat(64),
          },
        ],
        pendingForceClosingChannels: [
          {
            remoteNodePub: WALLET_C,
            channelPoint: CP_FORCE_CLOSING,
            capacitySat: 200_000,
            localBalanceSat: 150_000,
            remoteBalanceSat: 48_000,
            private: true,
            memo: "",
            limboBalanceSat: 150_000,
            closingTxid: "b".repeat(64),
            maturityHeight: 891_564,
            blocksTilMaturity: 144,
            recoveredBalanceSat: 0,
          },
        ],
      });
      return;
    }

    if (pathname === "/admin/api/actions" && method === "GET") {
      const qs = parseFixtureQuery(rawUrl);
      const beforeIdRaw = qs.get("beforeId");
      const limitRaw = qs.get("limit");
      const limit = limitRaw ? Number.parseInt(limitRaw, 10) : 50;
      const beforeId = beforeIdRaw ? Number.parseInt(beforeIdRaw, 10) : null;

      let filtered = store.actions.slice();
      if (beforeId !== null) {
        filtered = filtered.filter((a) => a.id < beforeId);
      }
      const page = filtered.slice(0, limit);
      const nextBeforeId =
        filtered.length > limit && page.length > 0 ? page[page.length - 1]!.id : null;
      sendJson(httpRes, 200, {
        status: "OK",
        actions: page,
        nextBeforeId,
      });
      return;
    }

    if (pathname === "/admin/api/stats/daily" && method === "GET") {
      const qs = parseFixtureQuery(rawUrl);
      const daysRaw = qs.get("days");
      const days = daysRaw === null ? 30 : Number.parseInt(daysRaw, 10);
      if (!Number.isInteger(days) || days < 1 || days > 90) {
        sendError(httpRes, 400, "INVALID_REQUEST", "Query parameter days must be an integer between 1 and 90.");
        return;
      }
      sendJson(httpRes, 200, buildDailyStats(now, days, store.isEmpty));
      return;
    }

    sendError(httpRes, 404, "NOT_FOUND", "Not found.");
  };
}

function dunderFixturePlugin(): Plugin {
  const mode = process.env["DUNDER_FIXTURE_MODE"];
  return {
    name: "dunder-fixture-mode",
    configureServer(server) {
      if (mode) {
        server.middlewares.use(createFixtureMiddleware(mode));
      }
    },
    configurePreviewServer(server) {
      if (mode) {
        server.middlewares.use(createFixtureMiddleware(mode));
      }
    },
  };
}

export default defineConfig({
  base: "/admin/",
  plugins: [solidPlugin(), dunderFixturePlugin()],
  build: {
    target: "es2022",
    sourcemap: false,
    assetsInlineLimit: 0,
  },
});
