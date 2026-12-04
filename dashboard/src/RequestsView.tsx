import { For, Show, createEffect, createSignal, onSettled } from "solid-js";

import { formatMsatAsSat, formatSat } from "./amounts.ts";
import {
  REQUEST_STATES,
  type RequestState,
  type RequestsListResponse,
  getRequests,
} from "./api.ts";
import { requestStateTone } from "./badges.ts";
import { CopyButton } from "./CopyButton.tsx";
import { shortenChannelPoint, shortenMiddle } from "./ids.ts";
import { describeLoadError } from "./loadError.ts";
import { isValidPubkeyHex, requestDetailHash, requestsHash } from "./router.ts";
import { RequestGuard } from "./stale.ts";
import { formatClockTime, formatLocalDateTime } from "./time.ts";

export interface RequestsViewProps {
  /** Called after a load has succeeded: the server has counted it as activity. */
  readonly onLoaded: () => void;
  readonly state: RequestState | null;
  readonly pubkey: string | null;
  readonly beforeId: number | null;
}

export function RequestsView(props: RequestsViewProps) {
  const [data, setData] = createSignal<RequestsListResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);

  const [pubkeyDraft, setPubkeyDraft] = createSignal(() => props.pubkey ?? "");
  const [pubkeyError, setPubkeyError] = createSignal<string | null>(null);

  const guard = new RequestGuard();
  let lastLoadedKey: string | null = null;

  onSettled(() => () => guard.dispose());

  const runLoad = async (
    key: string,
    state: RequestState | null,
    pubkey: string | null,
    beforeId: number | null,
  ): Promise<void> => {
    const { stamp, signal } = guard.begin(key);
    if (key !== lastLoadedKey) {
      setData(null);
      setLoadedAt(null);
    }
    setError(null);
    setLoading(true);

    try {
      const resp = await getRequests({ state, pubkey, beforeId }, signal);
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
      const message = describeLoadError(err, "Failed to load requests from Dunder.");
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
    () => ({
      state: props.state,
      pubkey: props.pubkey,
      beforeId: props.beforeId,
      tick: reloadTick(),
    }),
    (params) => {
      const key = `${params.state ?? ""}|${params.pubkey ?? ""}|${params.beforeId ?? ""}`;
      void runLoad(key, params.state, params.pubkey, params.beforeId);
    },
  );

  const navigate = (nextHash: string): void => {
    if (window.location.hash === nextHash) {
      setReloadTick((n) => n + 1);
    } else {
      window.location.hash = nextHash;
    }
  };

  const handleStateChange = (nextRaw: string): void => {
    const nextState: RequestState | null =
      nextRaw === "" ? null : (nextRaw as RequestState);
    setPubkeyError(null);
    navigate(requestsHash({ state: nextState, pubkey: props.pubkey, beforeId: null }));
  };

  const handleFilterSubmit = (ev: Event): void => {
    ev.preventDefault();
    const trimmed = pubkeyDraft().trim();
    if (trimmed === "") {
      setPubkeyError(null);
      navigate(requestsHash({ state: props.state, pubkey: null, beforeId: null }));
      return;
    }
    if (!isValidPubkeyHex(trimmed)) {
      setPubkeyError("Wallet public key must be 66 lower-case hexadecimal characters.");
      return;
    }
    setPubkeyError(null);
    navigate(requestsHash({ state: props.state, pubkey: trimmed, beforeId: null }));
  };

  const handleClearFilters = (): void => {
    setPubkeyDraft("");
    setPubkeyError(null);
    navigate(requestsHash({}));
  };

  return (
    <div>
      <div class="toolbar">
        <div>
          <h2 class="page-title">Requests</h2>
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

      <section class="panel filter-panel" aria-label="Filter requests">
        <form class="filter-bar" onSubmit={handleFilterSubmit}>
          <label class="filter-field">
            <span class="filter-label">State</span>
            <select
              class="input"
              value={props.state ?? ""}
              onChange={(e) => handleStateChange(e.currentTarget.value)}
            >
              <option value="">All states</option>
              <For each={REQUEST_STATES}>
                {(st) => <option value={st}>{st}</option>}
              </For>
            </select>
          </label>

          <label class="filter-field filter-field-grow">
            <span class="filter-label">Wallet public key</span>
            <input
              type="text"
              class="input mono"
              placeholder="66 lower-case hex characters"
              value={pubkeyDraft()}
              onInput={(e) => {
                setPubkeyDraft(e.currentTarget.value);
                setPubkeyError(null);
              }}
            />
          </label>

          <div class="filter-actions">
            <button type="submit" class="btn btn-primary btn-sm">
              Apply
            </button>
            <Show when={props.state !== null || props.pubkey !== null || props.beforeId !== null}>
              <button type="button" class="btn btn-sm" onClick={handleClearFilters}>
                Clear
              </button>
            </Show>
          </div>
        </form>

        <Show when={pubkeyError()}>
          {(msg) => (
            <p class="field-error" role="alert">
              {msg()}
            </p>
          )}
        </Show>

        <Show when={props.beforeId !== null}>
          <p class="panel-meta filter-note">
            Showing older page (request id &lt; {props.beforeId}).{" "}
            <a href={requestsHash({ state: props.state, pubkey: props.pubkey })}>
              Back to newest
            </a>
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
          <Show
            when={data()}
            fallback={<p class="muted">Loading requests…</p>}
          >
            {(page) => (
              <div>
                <Show
                  when={page().requests.length > 0}
                  fallback={<p class="muted">No requests match the current filter.</p>}
                >
                  <div class="table-wrap">
                    <table class="data-table data-table-dense">
                      <thead>
                        <tr>
                          <th>ID</th>
                          <th>Kind</th>
                          <th>State</th>
                          <th>Wallet</th>
                          <th class="num">Invoice</th>
                          <th class="num">Fee</th>
                          <th class="num">Push</th>
                          <th class="num">Paid</th>
                          <th>Created</th>
                          <th>Channel point</th>
                        </tr>
                      </thead>
                      <tbody>
                        <For each={page().requests}>
                          {(req) => (
                            <tr
                              class={{
                                "row-danger": req.state === "review",
                                "row-warn": req.state === "settled",
                              }}
                            >
                              <td class="nowrap">
                                <a class="mono strong-link" href={requestDetailHash(req.id)}>
                                  #{req.id}
                                </a>
                              </td>
                              <td class="mono nowrap">{req.kind}</td>
                              <td class="nowrap">
                                <span class={["status-pill", requestStateTone(req.state)]}>
                                  {req.state}
                                </span>
                              </td>
                              <td>
                                <div class="id-cell">
                                  <span class="mono" title={req.pubkey}>
                                    {shortenMiddle(req.pubkey)}
                                  </span>
                                  <CopyButton value={req.pubkey} label={`Copy wallet key for request ${req.id}`} />
                                </div>
                              </td>
                              <td class="num">{formatMsatAsSat(req.invoiceAmountMsat)}</td>
                              <td class="num">{formatMsatAsSat(req.feeMsat)}</td>
                              <td class="num">{formatSat(req.pushSat)}</td>
                              <td class="num">
                                {req.amountPaidMsat !== null
                                  ? formatMsatAsSat(req.amountPaidMsat)
                                  : "—"}
                              </td>
                              <td class="ts-cell">{formatLocalDateTime(req.createdAt)}</td>
                              <td>
                                <Show
                                  when={req.channelPoint}
                                  fallback={<span class="muted">—</span>}
                                >
                                  {(cp) => (
                                    <div class="id-cell">
                                      <span class="mono" title={cp()}>
                                        {shortenChannelPoint(cp())}
                                      </span>
                                      <CopyButton value={cp()} label={`Copy channel point for request ${req.id}`} />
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
                  <Show when={props.beforeId !== null}>
                    <a
                      class="btn btn-sm"
                      href={requestsHash({ state: props.state, pubkey: props.pubkey })}
                    >
                      Newest
                    </a>
                  </Show>
                  <Show when={page().nextBeforeId}>
                    {(nextId) => (
                      <a
                        class="btn btn-sm"
                        href={requestsHash({
                          state: props.state,
                          pubkey: props.pubkey,
                          beforeId: nextId(),
                        })}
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
