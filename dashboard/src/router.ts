/**
 * Hand-written hash router (`/admin/#/…`).
 *
 * Refused-input rule (applied uniformly across paths, detail ids, filters, cursors, and
 * query parameters): any malformed path, unknown/repeated query parameter, or invalid value
 * resolves to `{ view: "not-found", rawPath, reason }` rather than silently dropping the
 * filter or passing an unchecked string to the API.
 */

import {
  BOX_PAYMENT_STATES,
  type BoxPaymentState,
  BOX_WITHDRAWAL_STATES,
  type BoxWithdrawalState,
  OPEN_ATTEMPT_STATES,
  type OpenAttemptState,
  REQUEST_STATES,
  type RequestState,
} from "./api.ts";
import { classifyBoxUserSearch, isBoxAliasSearch } from "./boxRules.ts";

export const STATS_WINDOWS = [7, 30, 90] as const;
export type StatsWindowDays = (typeof STATS_WINDOWS)[number];

export type DashboardRoute =
  | { readonly view: "overview" }
  | {
      readonly view: "requests";
      readonly state: RequestState | null;
      readonly pubkey: string | null;
      readonly beforeId: number | null;
    }
  | { readonly view: "request-detail"; readonly id: number }
  | {
      readonly view: "open-attempts";
      readonly state: OpenAttemptState | null;
      readonly cursor: string | null;
    }
  | { readonly view: "open-attempt-detail"; readonly id: string }
  | { readonly view: "pending-channels" }
  | { readonly view: "actions"; readonly beforeId: number | null }
  | { readonly view: "statistics"; readonly days: StatsWindowDays }
  | { readonly view: "admins" }
  | { readonly view: "box-overview" }
  | {
      readonly view: "box-users";
      readonly q: string | null;
      readonly beforeId: number | null;
    }
  | { readonly view: "box-user-detail"; readonly id: number }
  | {
      readonly view: "box-payments";
      readonly state: BoxPaymentState | null;
      readonly userId: number | null;
      readonly beforeId: number | null;
    }
  | {
      readonly view: "box-withdrawals";
      readonly state: BoxWithdrawalState | null;
      readonly userId: number | null;
      readonly beforeId: number | null;
    }
  | { readonly view: "box-actions"; readonly beforeId: number | null }
  | { readonly view: "box-statistics"; readonly days: StatsWindowDays }
  | { readonly view: "not-found"; readonly rawPath: string; readonly reason: string };

export type BoxDashboardRoute = Extract<
  DashboardRoute,
  {
    readonly view:
      | "box-overview"
      | "box-users"
      | "box-user-detail"
      | "box-payments"
      | "box-withdrawals"
      | "box-actions"
      | "box-statistics";
  }
>;

export function isBoxRoute(route: DashboardRoute): route is BoxDashboardRoute {
  return (
    route.view === "box-overview" ||
    route.view === "box-users" ||
    route.view === "box-user-detail" ||
    route.view === "box-payments" ||
    route.view === "box-withdrawals" ||
    route.view === "box-actions" ||
    route.view === "box-statistics"
  );
}

const PUBKEY_RE = /^[0-9a-f]{66}$/;
const ATTEMPT_ID_RE = /^[0-9a-f]{32}$/;
const POSITIVE_INT_RE = /^[1-9]\d*$/;
const OPEN_ATTEMPT_CURSOR_RE = /^(-?\d+):([0-9a-f]{32})$/;

function notFound(rawPath: string, reason: string): DashboardRoute {
  return { view: "not-found", rawPath, reason };
}

export function isValidPubkeyHex(value: string): boolean {
  return PUBKEY_RE.test(value);
}

export function isValidAttemptIdHex(value: string): boolean {
  return ATTEMPT_ID_RE.test(value);
}

export function parsePositiveSafeInt(raw: string): number | null {
  if (!POSITIVE_INT_RE.test(raw)) {
    return null;
  }
  const n = Number.parseInt(raw, 10);
  return Number.isSafeInteger(n) && n >= 1 ? n : null;
}

export function isValidOpenAttemptCursor(raw: string): boolean {
  const match = OPEN_ATTEMPT_CURSOR_RE.exec(raw);
  if (match === null) {
    return false;
  }
  const tsStr = match[1];
  if (tsStr === undefined) {
    return false;
  }
  const ts = Number.parseInt(tsStr, 10);
  return Number.isSafeInteger(ts);
}

/**
 * Parses a raw query string strictly: no percent-encoding, no empty values, no duplicate
 * keys, and every pair must be `name=value`.
 */
function parseQueryStrict(query: string): Map<string, string> | string {
  const out = new Map<string, string>();
  if (query.length === 0) {
    return out;
  }
  if (query.includes("%")) {
    return "Percent-encoded query parameters are not allowed.";
  }
  for (const pair of query.split("&")) {
    const eq = pair.indexOf("=");
    if (eq <= 0) {
      return `Malformed query parameter "${pair}".`;
    }
    const name = pair.slice(0, eq);
    const value = pair.slice(eq + 1);
    if (value.length === 0) {
      return `Query parameter "${name}" cannot be empty.`;
    }
    if (out.has(name)) {
      return `Duplicate query parameter "${name}".`;
    }
    out.set(name, value);
  }
  return out;
}

export function parseHashRoute(hash: string): DashboardRoute {
  const cleaned = hash.startsWith("#") ? hash.slice(1) : hash;
  const qIdx = cleaned.indexOf("?");
  const pathname = qIdx === -1 ? cleaned : cleaned.slice(0, qIdx);
  const queryStr = qIdx === -1 ? null : cleaned.slice(qIdx + 1);

  if (pathname.includes("%")) {
    return notFound(cleaned, "Percent-encoded route paths are not allowed.");
  }

  // Overview
  if (pathname === "" || pathname === "/" || pathname === "/overview") {
    if (queryStr !== null && queryStr.length > 0) {
      return notFound(cleaned, "Overview does not accept query parameters.");
    }
    return { view: "overview" };
  }

  // Requests list
  if (pathname === "/requests") {
    const params = parseQueryStrict(queryStr ?? "");
    if (typeof params === "string") {
      return notFound(cleaned, params);
    }
    let state: RequestState | null = null;
    let pubkey: string | null = null;
    let beforeId: number | null = null;

    for (const [key, value] of params) {
      if (key === "state") {
        if (!(REQUEST_STATES as readonly string[]).includes(value)) {
          return notFound(cleaned, `Unknown request state "${value}".`);
        }
        state = value as RequestState;
      } else if (key === "pubkey") {
        if (!isValidPubkeyHex(value)) {
          return notFound(
            cleaned,
            "Wallet public key must be 66 lower-case hexadecimal characters.",
          );
        }
        pubkey = value;
      } else if (key === "beforeId") {
        const parsed = parsePositiveSafeInt(value);
        if (parsed === null) {
          return notFound(cleaned, `Invalid beforeId cursor "${value}".`);
        }
        beforeId = parsed;
      } else {
        return notFound(cleaned, `Unknown query parameter "${key}" for requests.`);
      }
    }
    return { view: "requests", state, pubkey, beforeId };
  }

  // Request detail
  if (pathname.startsWith("/requests/")) {
    if (queryStr !== null && queryStr.length > 0) {
      return notFound(cleaned, "Request detail does not accept query parameters.");
    }
    const idRaw = pathname.slice("/requests/".length);
    if (idRaw.includes("/")) {
      return notFound(cleaned, "Page not found.");
    }
    const id = parsePositiveSafeInt(idRaw);
    if (id === null) {
      return notFound(cleaned, `Invalid request id "${idRaw}". Must be a positive integer.`);
    }
    return { view: "request-detail", id };
  }

  // Open attempts list
  if (pathname === "/open-attempts") {
    const params = parseQueryStrict(queryStr ?? "");
    if (typeof params === "string") {
      return notFound(cleaned, params);
    }
    let state: OpenAttemptState | null = null;
    let cursor: string | null = null;

    for (const [key, value] of params) {
      if (key === "state") {
        if (!(OPEN_ATTEMPT_STATES as readonly string[]).includes(value)) {
          return notFound(cleaned, `Unknown open attempt state "${value}".`);
        }
        state = value as OpenAttemptState;
      } else if (key === "cursor") {
        if (!isValidOpenAttemptCursor(value)) {
          return notFound(cleaned, `Invalid open attempts cursor "${value}".`);
        }
        cursor = value;
      } else {
        return notFound(cleaned, `Unknown query parameter "${key}" for open attempts.`);
      }
    }
    return { view: "open-attempts", state, cursor };
  }

  // Open attempt detail
  if (pathname.startsWith("/open-attempts/")) {
    if (queryStr !== null && queryStr.length > 0) {
      return notFound(cleaned, "Open attempt detail does not accept query parameters.");
    }
    const idRaw = pathname.slice("/open-attempts/".length);
    if (idRaw.includes("/")) {
      return notFound(cleaned, "Page not found.");
    }
    if (!isValidAttemptIdHex(idRaw)) {
      return notFound(
        cleaned,
        `Invalid open attempt id "${idRaw}". Must be 32 lower-case hexadecimal characters.`,
      );
    }
    return { view: "open-attempt-detail", id: idRaw };
  }

  // Pending channels
  if (pathname === "/pending-channels") {
    if (queryStr !== null && queryStr.length > 0) {
      return notFound(cleaned, "Pending channels does not accept query parameters.");
    }
    return { view: "pending-channels" };
  }

  // Actions log
  if (pathname === "/actions") {
    const params = parseQueryStrict(queryStr ?? "");
    if (typeof params === "string") {
      return notFound(cleaned, params);
    }
    let beforeId: number | null = null;
    for (const [key, value] of params) {
      if (key === "beforeId") {
        const parsed = parsePositiveSafeInt(value);
        if (parsed === null) {
          return notFound(cleaned, `Invalid beforeId cursor "${value}".`);
        }
        beforeId = parsed;
      } else {
        return notFound(cleaned, `Unknown query parameter "${key}" for actions.`);
      }
    }
    return { view: "actions", beforeId };
  }

  // Statistics
  if (pathname === "/statistics") {
    const params = parseQueryStrict(queryStr ?? "");
    if (typeof params === "string") {
      return notFound(cleaned, params);
    }
    let days: StatsWindowDays = 30;
    for (const [key, value] of params) {
      if (key === "days") {
        if (value === "7") {
          days = 7;
        } else if (value === "30") {
          days = 30;
        } else if (value === "90") {
          days = 90;
        } else {
          return notFound(
            cleaned,
            `Invalid statistics window "${value}". Expected 7, 30, or 90 days.`,
          );
        }
      } else {
        return notFound(cleaned, `Unknown query parameter "${key}" for statistics.`);
      }
    }
    return { view: "statistics", days };
  }

  // Admins
  if (pathname === "/admins") {
    if (queryStr !== null && queryStr.length > 0) {
      return notFound(cleaned, "Admins does not accept query parameters.");
    }
    return { view: "admins" };
  }

  // Lightning Box overview
  if (pathname === "/box") {
    if (queryStr !== null && queryStr.length > 0) {
      return notFound(cleaned, "Lightning Box overview does not accept query parameters.");
    }
    return { view: "box-overview" };
  }

  // Lightning Box users list
  if (pathname === "/box/users") {
    const params = parseQueryStrict(queryStr ?? "");
    if (typeof params === "string") {
      return notFound(cleaned, params);
    }
    let q: string | null = null;
    let qKind: "pubkey" | "alias" | null = null;
    let beforeId: number | null = null;
    for (const [key, value] of params) {
      if (key === "q") {
        if (value !== value.trim()) {
          return notFound(cleaned, "Search query must not contain leading or trailing whitespace.");
        }
        const classified = classifyBoxUserSearch(value);
        if (!classified.ok || classified.kind === "empty") {
          return notFound(
            cleaned,
            classified.ok ? "Search query cannot be empty." : classified.error,
          );
        }
        q = classified.query;
        qKind = classified.kind;
      } else if (key === "beforeId") {
        const parsed = parsePositiveSafeInt(value);
        if (parsed === null) {
          return notFound(cleaned, `Invalid beforeId cursor "${value}".`);
        }
        beforeId = parsed;
      } else {
        return notFound(cleaned, `Unknown query parameter "${key}" for Lightning Box users.`);
      }
    }
    if (qKind === "alias" && beforeId !== null) {
      return notFound(
        cleaned,
        "Alias prefix search is not paged and cannot be combined with beforeId.",
      );
    }
    return { view: "box-users", q, beforeId };
  }

  // Lightning Box user detail
  if (pathname.startsWith("/box/users/")) {
    if (queryStr !== null && queryStr.length > 0) {
      return notFound(cleaned, "User detail does not accept query parameters.");
    }
    const idRaw = pathname.slice("/box/users/".length);
    if (idRaw.includes("/")) {
      return notFound(cleaned, "Page not found.");
    }
    const id = parsePositiveSafeInt(idRaw);
    if (id === null) {
      return notFound(cleaned, `Invalid user id "${idRaw}". Must be a positive integer.`);
    }
    return { view: "box-user-detail", id };
  }

  // Lightning Box payments list
  if (pathname === "/box/payments") {
    const params = parseQueryStrict(queryStr ?? "");
    if (typeof params === "string") {
      return notFound(cleaned, params);
    }
    let state: BoxPaymentState | null = null;
    let userId: number | null = null;
    let beforeId: number | null = null;
    for (const [key, value] of params) {
      if (key === "state") {
        if (!(BOX_PAYMENT_STATES as readonly string[]).includes(value)) {
          return notFound(cleaned, `Unknown payment state "${value}".`);
        }
        state = value as BoxPaymentState;
      } else if (key === "userId") {
        const parsed = parsePositiveSafeInt(value);
        if (parsed === null) {
          return notFound(cleaned, `Invalid userId filter "${value}".`);
        }
        userId = parsed;
      } else if (key === "beforeId") {
        const parsed = parsePositiveSafeInt(value);
        if (parsed === null) {
          return notFound(cleaned, `Invalid beforeId cursor "${value}".`);
        }
        beforeId = parsed;
      } else {
        return notFound(cleaned, `Unknown query parameter "${key}" for Lightning Box payments.`);
      }
    }
    return { view: "box-payments", state, userId, beforeId };
  }

  // Lightning Box withdrawals list
  if (pathname === "/box/withdrawals") {
    const params = parseQueryStrict(queryStr ?? "");
    if (typeof params === "string") {
      return notFound(cleaned, params);
    }
    let state: BoxWithdrawalState | null = null;
    let userId: number | null = null;
    let beforeId: number | null = null;
    for (const [key, value] of params) {
      if (key === "state") {
        if (!(BOX_WITHDRAWAL_STATES as readonly string[]).includes(value)) {
          return notFound(cleaned, `Unknown withdrawal state "${value}".`);
        }
        state = value as BoxWithdrawalState;
      } else if (key === "userId") {
        const parsed = parsePositiveSafeInt(value);
        if (parsed === null) {
          return notFound(cleaned, `Invalid userId filter "${value}".`);
        }
        userId = parsed;
      } else if (key === "beforeId") {
        const parsed = parsePositiveSafeInt(value);
        if (parsed === null) {
          return notFound(cleaned, `Invalid beforeId cursor "${value}".`);
        }
        beforeId = parsed;
      } else {
        return notFound(
          cleaned,
          `Unknown query parameter "${key}" for Lightning Box withdrawals.`,
        );
      }
    }
    return { view: "box-withdrawals", state, userId, beforeId };
  }

  // Lightning Box actions log
  if (pathname === "/box/actions") {
    const params = parseQueryStrict(queryStr ?? "");
    if (typeof params === "string") {
      return notFound(cleaned, params);
    }
    let beforeId: number | null = null;
    for (const [key, value] of params) {
      if (key === "beforeId") {
        const parsed = parsePositiveSafeInt(value);
        if (parsed === null) {
          return notFound(cleaned, `Invalid beforeId cursor "${value}".`);
        }
        beforeId = parsed;
      } else {
        return notFound(cleaned, `Unknown query parameter "${key}" for Lightning Box actions.`);
      }
    }
    return { view: "box-actions", beforeId };
  }

  // Lightning Box statistics
  if (pathname === "/box/statistics") {
    const params = parseQueryStrict(queryStr ?? "");
    if (typeof params === "string") {
      return notFound(cleaned, params);
    }
    let days: StatsWindowDays = 30;
    for (const [key, value] of params) {
      if (key === "days") {
        if (value === "7") {
          days = 7;
        } else if (value === "30") {
          days = 30;
        } else if (value === "90") {
          days = 90;
        } else {
          return notFound(
            cleaned,
            `Invalid statistics window "${value}". Expected 7, 30, or 90 days.`,
          );
        }
      } else {
        return notFound(
          cleaned,
          `Unknown query parameter "${key}" for Lightning Box statistics.`,
        );
      }
    }
    return { view: "box-statistics", days };
  }

  return notFound(cleaned, "That section is not available in this build.");
}

export function requestsHash(params: {
  readonly state?: RequestState | null;
  readonly pubkey?: string | null;
  readonly beforeId?: number | null;
}): string {
  const parts: string[] = [];
  if (params.state) {
    parts.push(`state=${params.state}`);
  }
  if (params.pubkey) {
    parts.push(`pubkey=${params.pubkey}`);
  }
  if (params.beforeId !== undefined && params.beforeId !== null) {
    parts.push(`beforeId=${params.beforeId}`);
  }
  return parts.length > 0 ? `#/requests?${parts.join("&")}` : "#/requests";
}

export function requestDetailHash(id: number): string {
  return `#/requests/${id}`;
}

export function openAttemptsHash(params: {
  readonly state?: OpenAttemptState | null;
  readonly cursor?: string | null;
}): string {
  const parts: string[] = [];
  if (params.state) {
    parts.push(`state=${params.state}`);
  }
  if (params.cursor) {
    parts.push(`cursor=${params.cursor}`);
  }
  return parts.length > 0 ? `#/open-attempts?${parts.join("&")}` : "#/open-attempts";
}

export function openAttemptDetailHash(id: string): string {
  return `#/open-attempts/${id}`;
}

export function actionsHash(beforeId?: number | null): string {
  return beforeId !== undefined && beforeId !== null
    ? `#/actions?beforeId=${beforeId}`
    : "#/actions";
}

export function statisticsHash(days: StatsWindowDays): string {
  return days === 30 ? "#/statistics" : `#/statistics?days=${days}`;
}

export function boxOverviewHash(): string {
  return "#/box";
}

export function boxUsersHash(params: {
  readonly q?: string | null;
  readonly beforeId?: number | null;
}): string {
  const parts: string[] = [];
  if (params.q) {
    parts.push(`q=${params.q}`);
  }
  if (
    params.beforeId !== undefined &&
    params.beforeId !== null &&
    !isBoxAliasSearch(params.q ?? null)
  ) {
    parts.push(`beforeId=${params.beforeId}`);
  }
  return parts.length > 0 ? `#/box/users?${parts.join("&")}` : "#/box/users";
}

export function boxUserDetailHash(id: number): string {
  return `#/box/users/${id}`;
}

export function boxPaymentsHash(params: {
  readonly state?: BoxPaymentState | null;
  readonly userId?: number | null;
  readonly beforeId?: number | null;
}): string {
  const parts: string[] = [];
  if (params.state) {
    parts.push(`state=${params.state}`);
  }
  if (params.userId !== undefined && params.userId !== null) {
    parts.push(`userId=${params.userId}`);
  }
  if (params.beforeId !== undefined && params.beforeId !== null) {
    parts.push(`beforeId=${params.beforeId}`);
  }
  return parts.length > 0 ? `#/box/payments?${parts.join("&")}` : "#/box/payments";
}

export function boxWithdrawalsHash(params: {
  readonly state?: BoxWithdrawalState | null;
  readonly userId?: number | null;
  readonly beforeId?: number | null;
}): string {
  const parts: string[] = [];
  if (params.state) {
    parts.push(`state=${params.state}`);
  }
  if (params.userId !== undefined && params.userId !== null) {
    parts.push(`userId=${params.userId}`);
  }
  if (params.beforeId !== undefined && params.beforeId !== null) {
    parts.push(`beforeId=${params.beforeId}`);
  }
  return parts.length > 0 ? `#/box/withdrawals?${parts.join("&")}` : "#/box/withdrawals";
}

export function boxActionsHash(beforeId?: number | null): string {
  return beforeId !== undefined && beforeId !== null
    ? `#/box/actions?beforeId=${beforeId}`
    : "#/box/actions";
}

export function boxStatisticsHash(days: StatsWindowDays): string {
  return days === 30 ? "#/box/statistics" : `#/box/statistics?days=${days}`;
}

export function routeToHash(route: DashboardRoute): string {
  switch (route.view) {
    case "overview":
      return "#/";
    case "requests":
      return requestsHash({
        state: route.state,
        pubkey: route.pubkey,
        beforeId: route.beforeId,
      });
    case "request-detail":
      return requestDetailHash(route.id);
    case "open-attempts":
      return openAttemptsHash({
        state: route.state,
        cursor: route.cursor,
      });
    case "open-attempt-detail":
      return openAttemptDetailHash(route.id);
    case "pending-channels":
      return "#/pending-channels";
    case "actions":
      return actionsHash(route.beforeId);
    case "statistics":
      return statisticsHash(route.days);
    case "admins":
      return "#/admins";
    case "box-overview":
      return boxOverviewHash();
    case "box-users":
      return boxUsersHash({ q: route.q, beforeId: route.beforeId });
    case "box-user-detail":
      return boxUserDetailHash(route.id);
    case "box-payments":
      return boxPaymentsHash({
        state: route.state,
        userId: route.userId,
        beforeId: route.beforeId,
      });
    case "box-withdrawals":
      return boxWithdrawalsHash({
        state: route.state,
        userId: route.userId,
        beforeId: route.beforeId,
      });
    case "box-actions":
      return boxActionsHash(route.beforeId);
    case "box-statistics":
      return boxStatisticsHash(route.days);
    case "not-found":
      return `#${route.rawPath}`;
  }
}

export function routesEqual(a: DashboardRoute, b: DashboardRoute): boolean {
  if (a.view !== b.view) {
    return false;
  }
  switch (a.view) {
    case "overview":
    case "pending-channels":
    case "admins":
    case "box-overview":
      return true;
    case "requests": {
      const other = b as Extract<DashboardRoute, { readonly view: "requests" }>;
      return (
        a.state === other.state &&
        a.pubkey === other.pubkey &&
        a.beforeId === other.beforeId
      );
    }
    case "request-detail": {
      const other = b as Extract<DashboardRoute, { readonly view: "request-detail" }>;
      return a.id === other.id;
    }
    case "open-attempts": {
      const other = b as Extract<DashboardRoute, { readonly view: "open-attempts" }>;
      return a.state === other.state && a.cursor === other.cursor;
    }
    case "open-attempt-detail": {
      const other = b as Extract<DashboardRoute, { readonly view: "open-attempt-detail" }>;
      return a.id === other.id;
    }
    case "actions": {
      const other = b as Extract<DashboardRoute, { readonly view: "actions" }>;
      return a.beforeId === other.beforeId;
    }
    case "statistics": {
      const other = b as Extract<DashboardRoute, { readonly view: "statistics" }>;
      return a.days === other.days;
    }
    case "box-users": {
      const other = b as Extract<DashboardRoute, { readonly view: "box-users" }>;
      return a.q === other.q && a.beforeId === other.beforeId;
    }
    case "box-user-detail": {
      const other = b as Extract<DashboardRoute, { readonly view: "box-user-detail" }>;
      return a.id === other.id;
    }
    case "box-payments": {
      const other = b as Extract<DashboardRoute, { readonly view: "box-payments" }>;
      return (
        a.state === other.state &&
        a.userId === other.userId &&
        a.beforeId === other.beforeId
      );
    }
    case "box-withdrawals": {
      const other = b as Extract<DashboardRoute, { readonly view: "box-withdrawals" }>;
      return (
        a.state === other.state &&
        a.userId === other.userId &&
        a.beforeId === other.beforeId
      );
    }
    case "box-actions": {
      const other = b as Extract<DashboardRoute, { readonly view: "box-actions" }>;
      return a.beforeId === other.beforeId;
    }
    case "box-statistics": {
      const other = b as Extract<DashboardRoute, { readonly view: "box-statistics" }>;
      return a.days === other.days;
    }
    case "not-found": {
      const other = b as Extract<DashboardRoute, { readonly view: "not-found" }>;
      return a.rawPath === other.rawPath;
    }
  }
}
