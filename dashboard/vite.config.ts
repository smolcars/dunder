import { type Connect, defineConfig, type Plugin } from "vite";
import solidPlugin from "@solidjs/vite-plugin";

const DASHBOARD_CSP =
  "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

const FIXTURE_LNURL =
  "lnurl1dp68gurn8ghj7ampd3kx2ar0veekzar0wd5xjtnrdakj7tnhv4kxctttdehhwm30d3h82unvwqhkxct5daezummwv3jhxar0wfjhg6twv4ezqctnw3ezu6t0daekxct5v96x2argv43k2en5w46k2cm9v96x2efjxy6k2cm9w46k2efjv43k2en5w46k2cm9v96x2efjxy6k2cm9w46k2efjv43k2en5q9z2k8";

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

function createFixtureMiddleware(mode: string): Connect.NextHandleFunction {
  let loggedOut = mode === "login";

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
          pubkey:
            "02c8f5e7a1b3d4e6f8091a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f70",
          name: "Alice",
        },
        createdAt: now - 1200,
        lastSeenAt: now,
        expiresAt: now + 42000,
        idleExpiresAt: now + 1800,
      });
      return;
    }

    if (pathname === "/admin/api/overview" && method === "GET") {
      const showWarnings = mode === "warnings" || mode === "warnings-lnd-down";
      sendJson(httpRes, 200, {
        status: "OK",
        channelOpeningEnabled: !showWarnings,
        channelOpeningConfigEnabled: !showWarnings,
        channelOpeningPaused: showWarnings,
        requestsByState: showWarnings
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
        unknownOpenAttemptCount: showWarnings ? 1 : 0,
      });
      return;
    }

    if (pathname === "/admin/api/node" && method === "GET") {
      if (mode === "warnings-lnd-down") {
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
