import { type Connect, defineConfig, type Plugin } from "vite";
import solidPlugin from "@solidjs/vite-plugin";

const DASHBOARD_CSP =
  "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

const FIXTURE_LNURL =
  "lnurl1dp68gurn8ghj7ampd3kx2ar0veekzar0wd5xjtnrdakj7tnhv4kxctttdehhwm30d3h82unvwqhkxct5daezummwv3jhxar0wfjhg6twv4ezqctnw3ezu6t0daekxct5v96x2argv43k2en5w46k2cm9v96x2efjxy6k2cm9w46k2efjv43k2en5w46k2cm9v96x2efjxy6k2cm9w46k2efjv43k2en5q9z2k8";

const ADMIN_PUBKEY =
  "02c8f5e7a1b3d4e6f8091a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f70";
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

const CP_BASELINE = `${"1".repeat(64)}:0`;
const CP_ACKED = `${"2".repeat(64)}:1`;
const CP_UNEXPLAINED = `${"3".repeat(64)}:0`;
const CP_OPENED_A = `${"4".repeat(64)}:0`;
const CP_OPENED_B = `${"5".repeat(64)}:1`;
const CP_PENDING_OPEN = `${"6".repeat(64)}:0`;
const CP_WAITING_CLOSE = `${"7".repeat(64)}:0`;
const CP_FORCE_CLOSING = `${"8".repeat(64)}:1`;

interface HeaderWriter {
  statusCode: number;
  setHeader(name: string, value: string): void;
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

function parseFixtureQuery(rawUrl: string): URLSearchParams {
  const qIdx = rawUrl.indexOf("?");
  return new URLSearchParams(qIdx === -1 ? "" : rawUrl.slice(qIdx + 1));
}

function buildFixtureData(now: number, mode: string) {
  const isEmpty = mode === "empty";
  const lndDown = mode === "warnings-lnd-down";

  const requests = isEmpty
    ? []
    : [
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

  const openAttempts = isEmpty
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

  const actions = isEmpty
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

  return { requests, openAttempts, actions, isEmpty, lndDown };
}

function buildDailyStats(now: number, days: number, isEmpty: boolean) {
  const secsPerDay = 86_400;
  const todayDay = Math.floor(now / secsPerDay);
  const startDay = todayDay - (days - 1);

  // Sparse busy days across a 90-day window (many empty zero days, a few busy spikes,
  // and non-zero activity today so the "in progress" marker is clearly visible).
  const busyOffsets = new Map<number, { cr: number; cp: number; or: number; op: number }>([
    [0, { cr: 4, cp: 2, or: 3, op: 1 }], // today (in progress)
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
  // A session keeps its start for as long as it lives: the page takes an answer with
  // another start for another session and starts again.
  const sessionCreatedAt = Math.floor(Date.now() / 1000) - 1200;

  return (req, res, next): void => {
    const httpReq = req as { readonly url?: string; readonly method?: string };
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

    if (pathname === "/admin/api/login/start" && method === "POST") {
      sendJson(httpRes, 200, {
        status: "OK",
        lnurl: FIXTURE_LNURL,
        k1: "a".repeat(64),
        token: "b".repeat(64),
        expiresInSecs: 300,
      });
      return;
    }

    if (pathname === "/admin/api/login/complete" && method === "POST") {
      sendJson(httpRes, 200, {
        status: "OK",
        state: "pending",
      });
      return;
    }

    if (pathname === "/admin/api/logout" && method === "POST") {
      loggedOut = true;
      sendJson(httpRes, 200, { status: "OK" });
      return;
    }

    if (loggedOut) {
      sendJson(httpRes, 401, {
        status: "ERROR",
        code: "UNAUTHORIZED",
        reason: "Authentication required.",
      });
      return;
    }

    if (pathname === "/admin/api/session" && method === "GET") {
      sendJson(httpRes, 200, {
        status: "OK",
        admin: {
          pubkey: ADMIN_PUBKEY,
          name: "Alice",
        },
        createdAt: sessionCreatedAt,
        lastSeenAt: now,
        expiresAt: sessionCreatedAt + 43200,
        idleExpiresAt: now + 1800,
      });
      return;
    }

    const fx = buildFixtureData(now, mode);

    if (pathname === "/admin/api/overview" && method === "GET") {
      const showWarnings = mode === "warnings" || mode === "warnings-lnd-down";
      sendJson(httpRes, 200, {
        status: "OK",
        channelOpeningEnabled: !showWarnings,
        channelOpeningConfigEnabled: !showWarnings,
        channelOpeningPaused: showWarnings,
        requestsByState: fx.isEmpty
          ? {
              registered: 0,
              settling: 0,
              settled: 0,
              opened: 0,
              cancelled: 0,
              review: 0,
              refunded: 0,
            }
          : showWarnings
            ? {
                registered: 4,
                settling: 1,
                settled: 3,
                opened: 142,
                cancelled: 19,
                review: 2,
                refunded: 1,
              }
            : {
                registered: 2,
                settling: 0,
                settled: 0,
                opened: 142,
                cancelled: 19,
                review: 0,
                refunded: 1,
              },
        owed: showWarnings
          ? { count: 3, receivePushSat: 296400 }
          : { count: 0, receivePushSat: 0 },
        reviewCount: showWarnings ? 2 : 0,
        unknownOpenAttemptCount: showWarnings ? 2 : 0,
      });
      return;
    }

    if (pathname === "/admin/api/node" && method === "GET") {
      if (fx.lndDown) {
        sendJson(httpRes, 503, {
          status: "ERROR",
          code: "LND_UNAVAILABLE",
          reason: "Unable to query node status from lnd.",
        });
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

    if (pathname === "/admin/api/requests" && method === "GET") {
      const qs = parseFixtureQuery(rawUrl);
      const stateFilter = qs.get("state");
      const pubkeyFilter = qs.get("pubkey");
      const beforeIdRaw = qs.get("beforeId");
      const limitRaw = qs.get("limit");
      const limit = limitRaw ? Number.parseInt(limitRaw, 10) : 4;
      const beforeId = beforeIdRaw ? Number.parseInt(beforeIdRaw, 10) : null;

      let filtered = fx.requests.slice();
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
      const reqRow = fx.requests.find((r) => r.id === id);
      if (!reqRow) {
        sendJson(httpRes, 404, {
          status: "ERROR",
          code: "NOT_FOUND",
          reason: "Request not found.",
        });
        return;
      }

      if (id === 48) {
        // Hard case: review request with one part settled on-chain and one part failed.
        sendJson(httpRes, 200, {
          status: "OK",
          request: reqRow,
          receivedMsat: 70_000_000,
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
          htlcsTruncated: false,
          openAttempts: fx.openAttempts.filter((a) => a.requestId === 48),
          openAttemptsTruncated: false,
          actions: [],
          actionsTruncated: false,
        });
        return;
      }

      if (id === 47) {
        // Hard case: request with all three lists truncated.
        sendJson(httpRes, 200, {
          status: "OK",
          request: reqRow,
          receivedMsat: 200_000_000,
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
          htlcsTruncated: true,
          openAttempts: fx.openAttempts.filter((a) => a.requestId === 47),
          openAttemptsTruncated: true,
          actions: fx.actions.filter((a) => a.requestId === 47),
          actionsTruncated: true,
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
        openAttempts: fx.openAttempts.filter((a) => a.requestId === id),
        openAttemptsTruncated: false,
        actions: fx.actions.filter((a) => a.requestId === id),
        actionsTruncated: false,
      });
      return;
    }

    if (pathname === "/admin/api/open-attempts" && method === "GET") {
      const qs = parseFixtureQuery(rawUrl);
      const stateFilter = qs.get("state");
      const cursor = qs.get("cursor");
      const limitRaw = qs.get("limit");
      const limit = limitRaw ? Number.parseInt(limitRaw, 10) : 3;

      let filtered = fx.openAttempts.slice();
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
      const attempt = fx.openAttempts.find((a) => a.id === id);
      if (!attempt) {
        sendJson(httpRes, 404, {
          status: "ERROR",
          code: "NOT_FOUND",
          reason: "Open attempt not found.",
        });
        return;
      }
      const parentReq = fx.requests.find((r) => r.id === attempt.requestId);
      const requestState = parentReq ? parentReq.state : "settled";

      if (id === ATTEMPT_UNKNOWN_ID) {
        // Hard case: unknown attempt with unexplained channel, acknowledged channel, and lnd-down mode.
        sendJson(httpRes, 200, {
          status: "OK",
          openAttempt: attempt,
          requestId: attempt.requestId,
          requestState,
          baselinesParse: true,
          acknowledgedChannels: [
            {
              channelPoint: CP_ACKED,
              adminPubkey: ADMIN_PUBKEY,
              adminName: "Alice",
              note: "Wallet opened a 50k sat channel to Dunder itself while attempt was unresolved",
              createdAt: now - 900,
            },
          ],
          lndAvailable: !fx.lndDown,
          error: fx.lndDown ? "Unable to query wallet channels from lnd." : null,
          verdict: fx.lndDown
            ? null
            : {
                status: "unexpectedOpenChannel",
                channelPoint: CP_UNEXPLAINED,
                reason: `Open or pending-open channel ${CP_UNEXPLAINED} is not in the attempt's open baseline or acknowledged channels.`,
              },
          channels: fx.lndDown
            ? []
            : [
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
        });
        return;
      }

      if (id === ATTEMPT_CORRUPT_ID) {
        // Hard case: baseline that does not parse (raw string).
        sendJson(httpRes, 200, {
          status: "OK",
          openAttempt: attempt,
          requestId: attempt.requestId,
          requestState,
          baselinesParse: false,
          acknowledgedChannels: [],
          lndAvailable: !fx.lndDown,
          error: fx.lndDown ? "Unable to query wallet channels from lnd." : null,
          verdict: fx.lndDown
            ? null
            : {
                status: "corruptBaseline",
                channelPoint: null,
                reason: "Stored channel baselines could not be parsed.",
              },
          channels: fx.lndDown
            ? []
            : [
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
        });
        return;
      }

      sendJson(httpRes, 200, {
        status: "OK",
        openAttempt: attempt,
        requestId: attempt.requestId,
        requestState,
        baselinesParse: true,
        acknowledgedChannels: [],
        lndAvailable: !fx.lndDown,
        error: fx.lndDown ? "Unable to query wallet channels from lnd." : null,
        verdict: fx.lndDown
          ? null
          : {
              status: attempt.state === "opened" ? "matchingMemo" : "clean",
              channelPoint: attempt.channelPoint,
              reason:
                attempt.state === "opened" && attempt.channelPoint
                  ? `Open or pending-open channel ${attempt.channelPoint} carries this attempt's memo.`
                  : null,
            },
        channels:
          fx.lndDown || !attempt.channelPoint
            ? []
            : [
                {
                  channelPoint: attempt.channelPoint,
                  list: "open",
                  capacitySat: attempt.capacitySat,
                  initiator: "dunder",
                  judgement: "attemptMemo",
                  otherAttemptId: null,
                  recordedRequestId: null,
                },
              ],
      });
      return;
    }

    if (pathname === "/admin/api/pending-channels" && method === "GET") {
      if (fx.lndDown) {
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
      if (fx.isEmpty) {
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
      const limit = limitRaw ? Number.parseInt(limitRaw, 10) : 4;
      const beforeId = beforeIdRaw ? Number.parseInt(beforeIdRaw, 10) : null;

      let filtered = fx.actions.slice();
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
        sendJson(httpRes, 400, {
          status: "ERROR",
          code: "INVALID_REQUEST",
          reason: "Query parameter days must be an integer between 1 and 90.",
        });
        return;
      }
      sendJson(httpRes, 200, buildDailyStats(now, days, fx.isEmpty));
      return;
    }

    sendJson(httpRes, 404, {
      status: "ERROR",
      code: "NOT_FOUND",
      reason: "Not found.",
    });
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
