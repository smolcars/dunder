import { For, Show, createMemo, createSignal, onSettled } from "solid-js";

import { formatInteger, formatSat } from "./amounts.ts";
import {
  ApiError,
  type NodeResponse,
  type OverviewResponse,
  type RequestsByState,
  type SessionResponse,
  classifyApiError,
  getNode,
  getOverview,
  getSession,
} from "./api.ts";
import { REFRESH_INTERVAL_MS, decideAutoRefresh } from "./refresh.ts";

export interface OverviewViewProps {
  readonly onSessionUpdated: (session: SessionResponse) => void;
}

interface StateRow {
  readonly key: keyof RequestsByState;
  readonly label: string;
  readonly note: string;
}

const REQUEST_STATES: readonly StateRow[] = [
  { key: "registered", label: "registered", note: "Hold invoice open, unpaid" },
  { key: "settling", label: "settling", note: "Settle decision recorded" },
  { key: "settled", label: "settled", note: "Paid; waiting to open channel (owed)" },
  { key: "opened", label: "opened", note: "Channel opened" },
  { key: "cancelled", label: "cancelled", note: "Cancelled or expired" },
  { key: "review", label: "review", note: "Held for admin decision" },
  { key: "refunded", label: "refunded", note: "Manual refund recorded" },
];

function formatClockTime(date: Date): string {
  const hh = date.getHours().toString().padStart(2, "0");
  const mm = date.getMinutes().toString().padStart(2, "0");
  const ss = date.getSeconds().toString().padStart(2, "0");
  return `${hh}:${mm}:${ss}`;
}

export function OverviewView(props: OverviewViewProps) {
  const [overview, setOverview] = createSignal<OverviewResponse | null>(null);
  const [node, setNode] = createSignal<NodeResponse | null>(null);
  const [overviewError, setOverviewError] = createSignal<string | null>(null);
  const [nodeError, setNodeError] = createSignal<string | null>(null);
  const [rateLimitMessage, setRateLimitMessage] = createSignal<string | null>(null);
  const [refreshing, setRefreshing] = createSignal(false);
  const [pausedByIdle, setPausedByIdle] = createSignal(false);
  const [lastUpdated, setLastUpdated] = createSignal<string | null>(null);
  const [copiedPubkey, setCopiedPubkey] = createSignal(false);

  let lastActivityMs = Date.now();
  let inFlight = false;
  let disposed = false;
  let copyTimer: ReturnType<typeof setTimeout> | null = null;
  let activeAbort: AbortController | null = null;

  const loadAll = async (): Promise<void> => {
    if (disposed || inFlight) {
      return;
    }
    inFlight = true;
    setRefreshing(true);

    const controller = new AbortController();
    activeAbort = controller;

    const [sessionRes, overviewRes, nodeRes] = await Promise.allSettled([
      getSession(controller.signal),
      getOverview(controller.signal),
      getNode(controller.signal),
    ]);

    inFlight = false;
    if (disposed) {
      return;
    }
    setRefreshing(false);

    let rateLimitedMsg: string | null = null;

    if (sessionRes.status === "fulfilled") {
      props.onSessionUpdated(sessionRes.value);
    } else if (sessionRes.reason instanceof ApiError) {
      const action = classifyApiError(sessionRes.reason);
      if (action.kind === "rate_limited") {
        rateLimitedMsg = action.message;
      }
    }

    if (overviewRes.status === "fulfilled") {
      setOverview(overviewRes.value);
      setOverviewError(null);
    } else if (overviewRes.reason instanceof ApiError) {
      const action = classifyApiError(overviewRes.reason);
      if (action.kind === "rate_limited") {
        rateLimitedMsg = action.message;
      } else if (action.kind !== "unauthorized") {
        setOverviewError(action.message);
      }
    } else if (
      !(overviewRes.reason instanceof DOMException && overviewRes.reason.name === "AbortError")
    ) {
      setOverviewError("Failed to load overview from Dunder.");
    }

    if (nodeRes.status === "fulfilled") {
      setNode(nodeRes.value);
      setNodeError(null);
    } else if (nodeRes.reason instanceof ApiError) {
      const action = classifyApiError(nodeRes.reason);
      if (action.kind === "rate_limited") {
        rateLimitedMsg = action.message;
      } else if (action.kind !== "unauthorized") {
        setNodeError(action.message);
      }
    } else if (
      !(nodeRes.reason instanceof DOMException && nodeRes.reason.name === "AbortError")
    ) {
      setNodeError("Unable to reach lnd.");
    }

    setRateLimitMessage(rateLimitedMsg);
    if (overviewRes.status === "fulfilled" || nodeRes.status === "fulfilled") {
      setLastUpdated(formatClockTime(new Date()));
    }
  };

  onSettled(() => {
    lastActivityMs = Date.now();
    void loadAll();

    const handleUserInput = (): void => {
      const wasPaused = pausedByIdle();
      lastActivityMs = Date.now();
      if (wasPaused) {
        setPausedByIdle(false);
        void loadAll();
      }
    };

    const handleVisibility = (): void => {
      if (document.visibilityState === "visible") {
        const decision = decideAutoRefresh({
          visible: true,
          nowMs: Date.now(),
          lastActivityMs,
        });
        if (decision.reason === "idle") {
          setPausedByIdle(true);
        }
      }
    };

    const intervalId = setInterval(() => {
      const decision = decideAutoRefresh({
        visible: document.visibilityState === "visible",
        nowMs: Date.now(),
        lastActivityMs,
      });
      if (decision.shouldRefresh) {
        setPausedByIdle(false);
        void loadAll();
      } else if (decision.reason === "idle") {
        setPausedByIdle(true);
      }
    }, REFRESH_INTERVAL_MS);

    window.addEventListener("pointerdown", handleUserInput, { passive: true });
    window.addEventListener("keydown", handleUserInput);
    window.addEventListener("touchstart", handleUserInput, { passive: true });
    document.addEventListener("visibilitychange", handleVisibility);

    return () => {
      disposed = true;
      clearInterval(intervalId);
      if (activeAbort !== null) {
        activeAbort.abort();
        activeAbort = null;
      }
      if (copyTimer !== null) {
        clearTimeout(copyTimer);
        copyTimer = null;
      }
      window.removeEventListener("pointerdown", handleUserInput);
      window.removeEventListener("keydown", handleUserInput);
      window.removeEventListener("touchstart", handleUserInput);
      document.removeEventListener("visibilitychange", handleVisibility);
    };
  });

  const totalRequests = createMemo(() => {
    const ov = overview();
    if (ov === null) {
      return 0;
    }
    const r = ov.requestsByState;
    return (
      r.registered +
      r.settling +
      r.settled +
      r.opened +
      r.cancelled +
      r.review +
      r.refunded
    );
  });

  const hasAnyWarning = createMemo(() => {
    const ov = overview();
    const nd = node();
    if (nodeError() !== null) {
      return true;
    }
    if (nd !== null && !nd.syncedToChain) {
      return true;
    }
    if (ov !== null) {
      if (
        ov.owed.count > 0 ||
        ov.reviewCount > 0 ||
        ov.unknownOpenAttemptCount > 0 ||
        !ov.channelOpeningConfigEnabled ||
        ov.channelOpeningPaused
      ) {
        return true;
      }
    }
    return false;
  });

  const handleCopyPubkey = async (): Promise<void> => {
    const nd = node();
    if (nd === null) {
      return;
    }
    if (copyTimer !== null) {
      clearTimeout(copyTimer);
      copyTimer = null;
    }
    try {
      await navigator.clipboard.writeText(nd.identityPubkey);
      setCopiedPubkey(true);
      copyTimer = setTimeout(() => setCopiedPubkey(false), 2500);
    } catch {
      setCopiedPubkey(false);
    }
  };

  return (
    <div>
      <div class="toolbar">
        <h2 class="page-title">Overview</h2>
        <div class="refresh-controls">
          <Show
            when={!pausedByIdle()}
            fallback={
              <span class="refresh-paused" role="status">
                Auto-refresh paused (inactive)
              </span>
            }
          >
            <span>Auto-refresh every 15s</span>
          </Show>
          <Show when={lastUpdated()}>
            {(time) => <span>Updated {time()}</span>}
          </Show>
          <button
            type="button"
            class="btn btn-sm"
            disabled={refreshing()}
            onClick={() => {
              lastActivityMs = Date.now();
              setPausedByIdle(false);
              void loadAll();
            }}
          >
            {refreshing() ? "Refreshing…" : "Refresh now"}
          </button>
        </div>
      </div>

      <Show when={rateLimitMessage()}>
        {(msg) => (
          <div class="warnings-stack">
            <div class="alert alert-warn" role="alert">
              <span class="badge">Rate limit</span>
              <span class="alert-body">{msg()}</span>
            </div>
          </div>
        )}
      </Show>

      <Show when={overviewError()}>
        {(msg) => (
          <div class="warnings-stack">
            <div class="alert alert-danger" role="alert">
              <span class="badge">Overview error</span>
              <span class="alert-body">{msg()}</span>
            </div>
          </div>
        )}
      </Show>

      {/* Warnings section: shown first, each only when applicable, never colour alone. */}
      <Show when={hasAnyWarning()}>
        <section class="warnings-stack" aria-label="Operational warnings">
          <Show when={overview() !== null && overview()!.owed.count > 0}>
            <div class="alert alert-danger" role="alert">
              <span class="badge">Owed payout</span>
              <span class="alert-body">
                <span class="alert-title">
                  {formatInteger(overview()!.owed.count)}{" "}
                  {overview()!.owed.count === 1 ? "request" : "requests"} owed a channel
                </span>{" "}
                — receive-on-demand push owed:{" "}
                <strong>{formatSat(overview()!.owed.receivePushSat)}</strong>.
              </span>
            </div>
          </Show>

          <Show when={overview() !== null && overview()!.reviewCount > 0}>
            <div class="alert alert-danger" role="alert">
              <span class="badge">Review needed</span>
              <span class="alert-body">
                <span class="alert-title">
                  {formatInteger(overview()!.reviewCount)}{" "}
                  {overview()!.reviewCount === 1 ? "request" : "requests"} in review
                </span>{" "}
                — a payment part failed or resolved on-chain; manual admin decision required.
              </span>
            </div>
          </Show>

          <Show when={overview() !== null && overview()!.unknownOpenAttemptCount > 0}>
            <div class="alert alert-danger" role="alert">
              <span class="badge">Unknown open</span>
              <span class="alert-body">
                <span class="alert-title">
                  {formatInteger(overview()!.unknownOpenAttemptCount)}{" "}
                  open {overview()!.unknownOpenAttemptCount === 1 ? "attempt" : "attempts"} in
                  unknown state
                </span>{" "}
                — verify against lnd before retrying or refunding.
              </span>
            </div>
          </Show>

          <Show when={overview() !== null && !overview()!.channelOpeningConfigEnabled}>
            <div class="alert alert-warn" role="alert">
              <span class="badge">Config off</span>
              <span class="alert-body">
                <span class="alert-title">Channel opening is disabled in config</span>{" "}
                (<span class="mono">channel.openingEnabled = false</span>). New requests and
                settles are refused until changed in config and restarted.
              </span>
            </div>
          </Show>

          <Show when={overview() !== null && overview()!.channelOpeningPaused}>
            <div class="alert alert-warn" role="alert">
              <span class="badge">Paused</span>
              <span class="alert-body">
                <span class="alert-title">Channel opening is paused at runtime</span> — new
                requests are refused, held payments are cancelled, and settled requests wait
                until resumed.
              </span>
            </div>
          </Show>

          <Show when={node() !== null && !node()!.syncedToChain}>
            <div class="alert alert-danger" role="alert">
              <span class="badge">Not synced</span>
              <span class="alert-body">
                <span class="alert-title">lnd is not synced to chain</span> (block height{" "}
                {formatInteger(node()!.blockHeight)}).
              </span>
            </div>
          </Show>

          <Show when={nodeError()}>
            {(err) => (
              <div class="alert alert-danger" role="alert">
                <span class="badge">lnd unreachable</span>
                <span class="alert-body">
                  <span class="alert-title">Could not reach lnd</span> — {err()}
                </span>
              </div>
            )}
          </Show>
        </section>
      </Show>

      <div class="panel-grid">
        {/* Requests by state */}
        <section class="panel" aria-labelledby="requests-heading">
          <div class="panel-header">
            <h3 id="requests-heading" class="panel-title">
              Requests by state
            </h3>
            <Show when={overview()}>
              {(ov) => (
                <span
                  class={[
                    "status-pill",
                    ov().channelOpeningEnabled ? "status-ok" : "status-warn",
                  ]}
                >
                  {ov().channelOpeningEnabled ? "Opening active" : "Opening off"}
                </span>
              )}
            </Show>
          </div>

          <Show
            when={overview()}
            fallback={<p class="muted">Loading request summary…</p>}
          >
            {(ov) => (
              <div>
                <table class="data-table">
                  <thead>
                    <tr>
                      <th>State</th>
                      <th>Meaning</th>
                      <th class="num">Count</th>
                    </tr>
                  </thead>
                  <tbody>
                    <For each={REQUEST_STATES}>
                      {(row) => {
                        const count = () => ov().requestsByState[row.key];
                        const attention = () =>
                          (row.key === "settled" || row.key === "review") && count() > 0;
                        return (
                          <tr class={{ "row-attention": attention() }}>
                            <td class="state-name">{row.label}</td>
                            <td class="muted">{row.note}</td>
                            <td class="num">{formatInteger(count())}</td>
                          </tr>
                        );
                      }}
                    </For>
                  </tbody>
                  <tfoot>
                    <tr class="row-attention">
                      <td colspan={2}>Total requests</td>
                      <td class="num">{formatInteger(totalRequests())}</td>
                    </tr>
                  </tfoot>
                </table>

                <dl class="kv-list panel-sublist">
                  <dt>Owed push sum</dt>
                  <dd>{formatSat(ov().owed.receivePushSat)}</dd>
                  <dt>Unknown opens</dt>
                  <dd>{formatInteger(ov().unknownOpenAttemptCount)}</dd>
                  <dt>Config switch</dt>
                  <dd>{ov().channelOpeningConfigEnabled ? "Enabled" : "Disabled"}</dd>
                  <dt>Runtime pause</dt>
                  <dd>{ov().channelOpeningPaused ? "Paused" : "Running"}</dd>
                </dl>
              </div>
            )}
          </Show>
        </section>

        {/* lnd node info and on-chain balance */}
        <section class="panel" aria-labelledby="node-heading">
          <div class="panel-header">
            <h3 id="node-heading" class="panel-title">
              lnd node
            </h3>
            <Show
              when={nodeError() === null}
              fallback={<span class="status-pill status-danger">Unreachable</span>}
            >
              <Show when={node()}>
                {(nd) => (
                  <span
                    class={[
                      "status-pill",
                      nd().syncedToChain ? "status-ok" : "status-danger",
                    ]}
                  >
                    {nd().syncedToChain ? "Synced to chain" : "Not synced"}
                  </span>
                )}
              </Show>
            </Show>
          </div>

          <Show
            when={node()}
            fallback={
              <Show
                when={nodeError()}
                fallback={<p class="muted">Loading node status…</p>}
              >
                {(err) => <p class="muted">Node details unavailable: {err()}</p>}
              </Show>
            }
          >
            {(nd) => (
              <div>
                <div class="balance-grid" aria-label="On-chain balance (default account)">
                  <div class="stat-box">
                    <div class="stat-label">Confirmed</div>
                    <div class="stat-value">{formatSat(nd().onChainBalance.confirmedSat)}</div>
                  </div>
                  <div class="stat-box">
                    <div class="stat-label">Unconfirmed</div>
                    <div class="stat-value">{formatSat(nd().onChainBalance.unconfirmedSat)}</div>
                  </div>
                  <div class="stat-box">
                    <div class="stat-label">Anchor reserve</div>
                    <div class="stat-value">
                      {formatSat(nd().onChainBalance.anchorReserveSat)}
                    </div>
                  </div>
                </div>

                <dl class="kv-list panel-sublist">
                  <dt>Alias</dt>
                  <dd>{nd().alias || "(none)"}</dd>
                  <dt>Public key</dt>
                  <dd>
                    <div class="copy-row">
                      <span class="mono">{nd().identityPubkey}</span>
                      <button
                        type="button"
                        class="btn btn-sm"
                        onClick={() => void handleCopyPubkey()}
                      >
                        {copiedPubkey() ? "Copied" : "Copy"}
                      </button>
                    </div>
                  </dd>
                  <dt>lnd version</dt>
                  <dd class="mono">{nd().version}</dd>
                  <dt>Block height</dt>
                  <dd>{formatInteger(nd().blockHeight)}</dd>
                  <dt>Chain sync</dt>
                  <dd>{nd().syncedToChain ? "Synced" : "Not synced"}</dd>
                </dl>
              </div>
            )}
          </Show>
        </section>
      </div>
    </div>
  );
}
