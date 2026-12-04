import { For, Show, createEffect, createSignal, onSettled } from "solid-js";

import { formatSat } from "./amounts.ts";
import {
  OPEN_ATTEMPT_STATES,
  type OpenAttemptState,
  type OpenAttemptsListResponse,
  getOpenAttempts,
} from "./api.ts";
import { openAttemptStateTone } from "./badges.ts";
import { CopyButton } from "./CopyButton.tsx";
import { shortenChannelPoint, shortenMiddle } from "./ids.ts";
import { describeLoadError } from "./loadError.ts";
import { openAttemptDetailHash, openAttemptsHash, requestDetailHash } from "./router.ts";
import { RequestGuard } from "./stale.ts";
import { formatClockTime, formatLocalDateTime } from "./time.ts";

export interface OpenAttemptsViewProps {
  /** Called after a load has succeeded: the server has counted it as activity. */
  readonly onLoaded: () => void;
  readonly state: OpenAttemptState | null;
  readonly cursor: string | null;
}

export function OpenAttemptsView(props: OpenAttemptsViewProps) {
  const [data, setData] = createSignal<OpenAttemptsListResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);

  const guard = new RequestGuard();
  let lastLoadedKey: string | null = null;

  onSettled(() => () => guard.dispose());

  const runLoad = async (
    key: string,
    state: OpenAttemptState | null,
    cursor: string | null,
  ): Promise<void> => {
    const { stamp, signal } = guard.begin(key);
    if (key !== lastLoadedKey) {
      setData(null);
      setLoadedAt(null);
    }
    setError(null);
    setLoading(true);

    try {
      const resp = await getOpenAttempts({ state, cursor }, signal);
      if (!guard.isCurrent(stamp)) {
        return;
      }
      lastLoadedKey = key;
      props.onLoaded();
      setData(resp);
      setError(null);
      setLoadedAt(formatClockTime(new Date()));
      setLoading(false);
    } catch (err) {
      if (!guard.isCurrent(stamp)) {
        return;
      }
      const message = describeLoadError(err, "Failed to load open attempts from Dunder.");
      if (message !== null) {
        lastLoadedKey = null;
        setData(null);
        setLoadedAt(null);
        setError(message);
      }
      setLoading(false);
    }
  };

  createEffect(
    () => ({ state: props.state, cursor: props.cursor, tick: reloadTick() }),
    (params) => {
      const key = `${params.state ?? ""}|${params.cursor ?? ""}`;
      void runLoad(key, params.state, params.cursor);
    },
  );

  const handleStateChange = (nextRaw: string): void => {
    const nextState: OpenAttemptState | null =
      nextRaw === "" ? null : (nextRaw as OpenAttemptState);
    window.location.hash = openAttemptsHash({ state: nextState, cursor: null });
  };

  return (
    <div>
      <div class="toolbar">
        <div>
          <h2 class="page-title">Open attempts</h2>
          <Show when={loadedAt()}>
            {(time) => <span class="panel-meta">As of {time()}</span>}
          </Show>
        </div>
        <div class="refresh-controls">
          <button
            type="button"
            class="btn btn-sm"
            disabled={loading()}
            onClick={() => setReloadTick((n) => n + 1)}
          >
            {loading() ? "Loading…" : "Refresh"}
          </button>
        </div>
      </div>

      <section class="panel filter-panel" aria-label="Filter open attempts">
        <div class="filter-bar">
          <label class="filter-field">
            <span class="filter-label">State</span>
            <select
              class="input"
              value={props.state ?? ""}
              onChange={(e) => handleStateChange(e.currentTarget.value)}
            >
              <option value="">All states</option>
              <For each={OPEN_ATTEMPT_STATES}>
                {(st) => <option value={st}>{st}</option>}
              </For>
            </select>
          </label>
          <Show when={props.state !== null || props.cursor !== null}>
            <div class="filter-actions">
              <a class="btn btn-sm" href={openAttemptsHash({})}>
                Clear
              </a>
            </div>
          </Show>
        </div>
        <Show when={props.cursor !== null}>
          <p class="panel-meta filter-note">
            Showing older page.{" "}
            <a href={openAttemptsHash({ state: props.state })}>Back to newest</a>
          </p>
        </Show>
      </section>

      <Show when={error()}>
        {(msg) => (
          <section class="panel" role="alert">
            <div class="alert alert-danger">
              <span class="badge">Load failed</span>
              <span class="alert-body">{msg()}</span>
            </div>
            <div class="panel-actions">
              <button
                type="button"
                class="btn btn-primary btn-sm"
                onClick={() => setReloadTick((n) => n + 1)}
              >
                Try again
              </button>
            </div>
          </section>
        )}
      </Show>

      <Show when={error() === null}>
        <section class="panel">
          <Show when={data()} fallback={<p class="muted">Loading open attempts…</p>}>
            {(page) => (
              <div>
                <Show
                  when={page().openAttempts.length > 0}
                  fallback={<p class="muted">No open attempts match the current filter.</p>}
                >
                  <div class="table-wrap">
                    <table class="data-table data-table-dense">
                      <thead>
                        <tr>
                          <th>Attempt ID</th>
                          <th>Request</th>
                          <th>Wallet</th>
                          <th>State</th>
                          <th class="num">Capacity</th>
                          <th class="num">Push</th>
                          <th>Failure</th>
                          <th>Error</th>
                          <th>Created</th>
                          <th>Updated</th>
                          <th>Channel point</th>
                        </tr>
                      </thead>
                      <tbody>
                        <For each={page().openAttempts}>
                          {(att) => (
                            <tr class={{ "row-danger": att.state === "unknown" }}>
                              <td>
                                <div class="id-cell">
                                  <a
                                    class="mono strong-link"
                                    href={openAttemptDetailHash(att.id)}
                                    title={att.id}
                                  >
                                    {shortenMiddle(att.id)}
                                  </a>
                                  <CopyButton value={att.id} label={`Copy attempt id ${att.id}`} />
                                </div>
                              </td>
                              <td class="nowrap">
                                <a class="mono" href={requestDetailHash(att.requestId)}>
                                  #{att.requestId}
                                </a>
                              </td>
                              <td>
                                <div class="id-cell">
                                  <span class="mono" title={att.pubkey}>
                                    {shortenMiddle(att.pubkey)}
                                  </span>
                                  <CopyButton value={att.pubkey} label="Copy wallet public key" />
                                </div>
                              </td>
                              <td class="nowrap">
                                <span class={["status-pill", openAttemptStateTone(att.state)]}>
                                  {att.state}
                                </span>
                              </td>
                              <td class="num">{formatSat(att.capacitySat)}</td>
                              <td class="num">{formatSat(att.pushSat)}</td>
                              <td class="mono nowrap">{att.failureKind ?? "—"}</td>
                              <td class="wrap-cell">{att.error ?? "—"}</td>
                              <td class="ts-cell">{formatLocalDateTime(att.createdAt)}</td>
                              <td class="ts-cell">{formatLocalDateTime(att.updatedAt)}</td>
                              <td>
                                <Show
                                  when={att.channelPoint}
                                  fallback={<span class="muted">—</span>}
                                >
                                  {(cp) => (
                                    <div class="id-cell">
                                      <span class="mono" title={cp()}>
                                        {shortenChannelPoint(cp())}
                                      </span>
                                      <CopyButton value={cp()} label="Copy channel point" />
                                    </div>
                                  )}
                                </Show>
                              </td>
                            </tr>
                          )}
                        </For>
                      </tbody>
                    </table>
                  </div>
                </Show>

                <div class="pager">
                  <Show when={props.cursor !== null}>
                    <a class="btn btn-sm" href={openAttemptsHash({ state: props.state })}>
                      Newest
                    </a>
                  </Show>
                  <Show when={page().nextCursor}>
                    {(next) => (
                      <a
                        class="btn btn-sm"
                        href={openAttemptsHash({ state: props.state, cursor: next() })}
                      >
                        Older
                      </a>
                    )}
                  </Show>
                </div>
              </div>
            )}
          </Show>
        </section>
      </Show>
    </div>
  );
}
