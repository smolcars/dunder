import { For, Show, createEffect, createSignal, onSettled } from "solid-js";

import { formatMsatAsSat } from "./amounts.ts";
import { type ActionsListResponse, getActions } from "./api.ts";
import { actionKindLabel } from "./badges.ts";
import { CopyButton } from "./CopyButton.tsx";
import { shortenChannelPoint, shortenMiddle } from "./ids.ts";
import { describeLoadError } from "./loadError.ts";
import { actionsHash, openAttemptDetailHash, requestDetailHash } from "./router.ts";
import { RequestGuard } from "./stale.ts";
import { formatClockTime, formatLocalDateTime } from "./time.ts";

export interface ActionsViewProps {
  /** Called after a load has succeeded: the server has counted it as activity. */
  readonly onLoaded: () => void;
  readonly beforeId: number | null;
}

export function ActionsView(props: ActionsViewProps) {
  const [data, setData] = createSignal<ActionsListResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);

  const guard = new RequestGuard();
  let lastLoadedKey: string | null = null;

  onSettled(() => () => guard.dispose());

  const runLoad = async (beforeId: number | null): Promise<void> => {
    const key = `actions:${beforeId ?? ""}`;
    const { stamp, signal } = guard.begin(key);
    if (key !== lastLoadedKey) {
      setData(null);
      setLoadedAt(null);
    }
    setError(null);
    setLoading(true);

    try {
      const resp = await getActions({ beforeId }, signal);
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
      const message = describeLoadError(err, "Failed to load admin actions from Dunder.");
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
    () => ({ beforeId: props.beforeId, tick: reloadTick() }),
    (params) => {
      void runLoad(params.beforeId);
    },
  );

  return (
    <div class="detail-stack">
      <div class="toolbar">
        <div>
          <h2 class="page-title">Action log</h2>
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

      <Show when={props.beforeId !== null}>
        <p class="panel-meta">
          Showing older page (action id &lt; {props.beforeId}).{" "}
          <a href={actionsHash(null)}>Back to newest</a>
        </p>
      </Show>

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
          <Show when={data()} fallback={<p class="muted">Loading action log…</p>}>
            {(page) => (
              <div>
                <Show
                  when={page().actions.length > 0}
                  fallback={<p class="muted">No admin actions have been recorded.</p>}
                >
                  <div class="table-wrap">
                    <table class="data-table data-table-dense">
                      <thead>
                        <tr>
                          <th>ID</th>
                          <th>When</th>
                          <th>Admin</th>
                          <th>Action</th>
                          <th>Request</th>
                          <th>Attempt</th>
                          <th>Channel point</th>
                          <th class="num">Refund amount</th>
                          <th>Note</th>
                        </tr>
                      </thead>
                      <tbody>
                        <For each={page().actions}>
                          {(act) => (
                            <tr>
                              <td class="mono nowrap">#{act.id}</td>
                              <td class="ts-cell">{formatLocalDateTime(act.createdAt)}</td>
                              <td>
                                <div>{act.adminName}</div>
                                <div class="id-cell">
                                  <span class="mono panel-meta" title={act.adminPubkey}>
                                    {shortenMiddle(act.adminPubkey)}
                                  </span>
                                  <CopyButton value={act.adminPubkey} label="Copy admin key" />
                                </div>
                              </td>
                              <td class="nowrap">
                                <div>{actionKindLabel(act.action)}</div>
                                <div class="mono panel-meta">{act.action}</div>
                              </td>
                              <td class="nowrap">
                                <Show
                                  when={act.requestId !== null}
                                  fallback={<span class="muted">—</span>}
                                >
                                  <a class="mono" href={requestDetailHash(act.requestId!)}>
                                    #{act.requestId}
                                  </a>
                                </Show>
                              </td>
                              <td>
                                <Show
                                  when={act.attemptId}
                                  fallback={<span class="muted">—</span>}
                                >
                                  {(aid) => (
                                    <div class="id-cell">
                                      <a
                                        class="mono"
                                        href={openAttemptDetailHash(aid())}
                                        title={aid()}
                                      >
                                        {shortenMiddle(aid())}
                                      </a>
                                      <CopyButton value={aid()} label="Copy attempt ID" />
                                    </div>
                                  )}
                                </Show>
                              </td>
                              <td>
                                <Show
                                  when={act.channelPoint}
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
                              <td class="num">
                                {act.amountMsat !== null ? formatMsatAsSat(act.amountMsat) : "—"}
                              </td>
                              <td class="wrap-cell">{act.note ?? <span class="muted">—</span>}</td>
                            </tr>
                          )}
                        </For>
                      </tbody>
                    </table>
                  </div>
                </Show>

                <div class="pager">
                  <Show when={props.beforeId !== null}>
                    <a class="btn btn-sm" href={actionsHash(null)}>
                      Newest
                    </a>
                  </Show>
                  <Show when={page().nextBeforeId}>
                    {(nextId) => (
                      <a class="btn btn-sm" href={actionsHash(nextId())}>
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
