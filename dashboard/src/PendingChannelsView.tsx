import { For, Show, createEffect, createSignal, onSettled } from "solid-js";

import { formatInteger, formatSat } from "./amounts.ts";
import { type PendingChannelsResponse, getPendingChannels } from "./api.ts";
import { parsePayoutMemoAttemptId } from "./badges.ts";
import { CopyButton } from "./CopyButton.tsx";
import { shortenChannelPoint, shortenMiddle } from "./ids.ts";
import { describeLoadError } from "./loadError.ts";
import { openAttemptDetailHash } from "./router.ts";
import { RequestGuard } from "./stale.ts";
import { formatClockTime } from "./time.ts";

function ChannelMemoCell(props: { readonly memo: string }) {
  const attemptId = () => parsePayoutMemoAttemptId(props.memo);
  return (
    <Show
      when={props.memo.length > 0}
      fallback={<span class="muted">—</span>}
    >
      <Show
        when={attemptId()}
        fallback={<span class="mono wrap-cell">{props.memo}</span>}
      >
        {(id) => (
          <div class="id-cell">
            <a class="mono" href={openAttemptDetailHash(id())} title={props.memo}>
              dunder-payout:{shortenMiddle(id(), 6, 6)}
            </a>
            <CopyButton value={id()} label="Copy attempt ID from memo" />
          </div>
        )}
      </Show>
    </Show>
  );
}

export interface PendingChannelsViewProps {
  /** Called after a load has succeeded: the server has counted it as activity. */
  readonly onLoaded: () => void;
}

export function PendingChannelsView(props: PendingChannelsViewProps) {
  const [data, setData] = createSignal<PendingChannelsResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);

  const guard = new RequestGuard();
  onSettled(() => () => guard.dispose());

  const runLoad = async (): Promise<void> => {
    const { stamp, signal } = guard.begin("pending-channels");
    setError(null);
    setLoading(true);

    try {
      const resp = await getPendingChannels(signal);
      if (!guard.isCurrent(stamp)) {
        return;
      }
      setData(resp);
      props.onLoaded();
      setError(null);
      setLoadedAt(formatClockTime(new Date()));
      setLoading(false);
    } catch (err) {
      if (!guard.isCurrent(stamp)) {
        return;
      }
      const message = describeLoadError(err, "Failed to load pending channels from Dunder.");
      if (message !== null) {
        setData(null);
        setLoadedAt(null);
        setError(message);
      }
      setLoading(false);
    }
  };

  createEffect(
    () => reloadTick(),
    () => {
      void runLoad();
    },
  );

  return (
    <div class="detail-stack">
      <div class="toolbar">
        <div>
          <h2 class="page-title">Pending channels</h2>
          <Show when={loadedAt()}>
            {(time) => (
              <span class="panel-meta">As of {time()} (queries lnd on each load)</span>
            )}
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
        <Show
          when={data()}
          fallback={
            <section class="panel">
              <p class="muted">Querying lnd for pending channels…</p>
            </section>
          }
        >
          {(summary) => (
            <Show
              when={summary().lndAvailable}
              fallback={
                <section class="panel" role="alert">
                  <div class="alert alert-danger">
                    <span class="badge">lnd unavailable</span>
                    <span class="alert-body">
                      <span class="alert-title">
                        lnd did not answer; pending channels and limbo balance are not known.
                      </span>
                      <Show when={summary().error}>
                        {(errMsg) => <span> {errMsg()}</span>}
                      </Show>
                    </span>
                  </div>
                  <dl class="kv-list panel-sublist">
                    <dt>Total limbo balance</dt>
                    <dd class="muted">Unknown (lnd unavailable)</dd>
                  </dl>
                </section>
              }
            >
              <div class="detail-stack">
                <section class="panel" aria-label="Pending channels summary">
                  <div class="summary-grid-4">
                    <div class="stat-box">
                      <div class="stat-label">Total limbo balance</div>
                      <div class="stat-value">
                        {summary().totalLimboBalanceSat !== null
                          ? formatSat(summary().totalLimboBalanceSat!)
                          : "Unknown"}
                      </div>
                    </div>
                    <div class="stat-box">
                      <div class="stat-label">Pending open</div>
                      <div class="stat-value">
                        {formatInteger(summary().pendingOpenChannels.length)}
                      </div>
                    </div>
                    <div class="stat-box">
                      <div class="stat-label">Waiting close</div>
                      <div class="stat-value">
                        {formatInteger(summary().waitingCloseChannels.length)}
                      </div>
                    </div>
                    <div class="stat-box">
                      <div class="stat-label">Force closing</div>
                      <div class="stat-value">
                        {formatInteger(summary().pendingForceClosingChannels.length)}
                      </div>
                    </div>
                  </div>
                </section>

                {/* Pending open channels */}
                <section class="panel" aria-labelledby="pending-open-heading">
                  <div class="panel-header">
                    <h3 id="pending-open-heading" class="panel-title">
                      Pending open ({summary().pendingOpenChannels.length})
                    </h3>
                  </div>
                  <Show
                    when={summary().pendingOpenChannels.length > 0}
                    fallback={<p class="muted">No pending-open channels.</p>}
                  >
                    <div class="table-wrap">
                      <table class="data-table data-table-dense">
                        <thead>
                          <tr>
                            <th>Channel point</th>
                            <th>Peer</th>
                            <th class="num">Capacity</th>
                            <th class="num">Local / Remote</th>
                            <th class="num">Commit fee</th>
                            <th class="num">Confs / Height / Expiry</th>
                            <th>Visibility</th>
                            <th>Memo</th>
                          </tr>
                        </thead>
                        <tbody>
                          <For each={summary().pendingOpenChannels}>
                            {(ch) => (
                              <tr>
                                <td>
                                  <div class="id-cell">
                                    <span class="mono" title={ch.channelPoint}>
                                      {shortenChannelPoint(ch.channelPoint)}
                                    </span>
                                    <CopyButton value={ch.channelPoint} label="Copy channel point" />
                                  </div>
                                </td>
                                <td>
                                  <div class="id-cell">
                                    <span class="mono" title={ch.remoteNodePub}>
                                      {shortenMiddle(ch.remoteNodePub)}
                                    </span>
                                    <CopyButton value={ch.remoteNodePub} label="Copy peer key" />
                                  </div>
                                </td>
                                <td class="num">{formatSat(ch.capacitySat)}</td>
                                <td class="num">
                                  <div class="cell-stack">
                                    <span>Local: {formatSat(ch.localBalanceSat)}</span>
                                    <span class="muted">Remote: {formatSat(ch.remoteBalanceSat)}</span>
                                  </div>
                                </td>
                                <td class="num">{formatSat(ch.commitFeeSat)}</td>
                                <td class="num">
                                  <div class="cell-stack">
                                    <span>{formatInteger(ch.confirmationsUntilActive)} confs left</span>
                                    <span class="muted">
                                      Height {formatInteger(ch.confirmationHeight)} · Expiry{" "}
                                      {formatInteger(ch.fundingExpiryBlocks)} blk
                                    </span>
                                  </div>
                                </td>
                                <td class="nowrap">{ch.private ? "Private" : "Public"}</td>
                                <td>
                                  <ChannelMemoCell memo={ch.memo} />
                                </td>
                              </tr>
                            )}
                          </For>
                        </tbody>
                      </table>
                    </div>
                  </Show>
                </section>

                {/* Waiting close channels */}
                <section class="panel" aria-labelledby="waiting-close-heading">
                  <div class="panel-header">
                    <h3 id="waiting-close-heading" class="panel-title">
                      Waiting close ({summary().waitingCloseChannels.length})
                    </h3>
                  </div>
                  <Show
                    when={summary().waitingCloseChannels.length > 0}
                    fallback={<p class="muted">No channels waiting to close.</p>}
                  >
                    <div class="table-wrap">
                      <table class="data-table data-table-dense">
                        <thead>
                          <tr>
                            <th>Channel point</th>
                            <th>Peer</th>
                            <th class="num">Capacity</th>
                            <th class="num">Local / Remote</th>
                            <th class="num">Limbo</th>
                            <th>Closing txid</th>
                            <th>Visibility</th>
                            <th>Memo</th>
                          </tr>
                        </thead>
                        <tbody>
                          <For each={summary().waitingCloseChannels}>
                            {(ch) => (
                              <tr>
                                <td>
                                  <div class="id-cell">
                                    <span class="mono" title={ch.channelPoint}>
                                      {shortenChannelPoint(ch.channelPoint)}
                                    </span>
                                    <CopyButton value={ch.channelPoint} label="Copy channel point" />
                                  </div>
                                </td>
                                <td>
                                  <div class="id-cell">
                                    <span class="mono" title={ch.remoteNodePub}>
                                      {shortenMiddle(ch.remoteNodePub)}
                                    </span>
                                    <CopyButton value={ch.remoteNodePub} label="Copy peer key" />
                                  </div>
                                </td>
                                <td class="num">{formatSat(ch.capacitySat)}</td>
                                <td class="num">
                                  <div class="cell-stack">
                                    <span>Local: {formatSat(ch.localBalanceSat)}</span>
                                    <span class="muted">Remote: {formatSat(ch.remoteBalanceSat)}</span>
                                  </div>
                                </td>
                                <td class="num">{formatSat(ch.limboBalanceSat)}</td>
                                <td>
                                  <Show
                                    when={ch.closingTxid.length > 0}
                                    fallback={<span class="muted">—</span>}
                                  >
                                    <div class="id-cell">
                                      <span class="mono" title={ch.closingTxid}>
                                        {shortenMiddle(ch.closingTxid)}
                                      </span>
                                      <CopyButton value={ch.closingTxid} label="Copy closing txid" />
                                    </div>
                                  </Show>
                                </td>
                                <td class="nowrap">{ch.private ? "Private" : "Public"}</td>
                                <td>
                                  <ChannelMemoCell memo={ch.memo} />
                                </td>
                              </tr>
                            )}
                          </For>
                        </tbody>
                      </table>
                    </div>
                  </Show>
                </section>

                {/* Pending force-closing channels */}
                <section class="panel" aria-labelledby="force-closing-heading">
                  <div class="panel-header">
                    <h3 id="force-closing-heading" class="panel-title">
                      Pending force-closing ({summary().pendingForceClosingChannels.length})
                    </h3>
                  </div>
                  <Show
                    when={summary().pendingForceClosingChannels.length > 0}
                    fallback={<p class="muted">No pending force-closing channels.</p>}
                  >
                    <div class="table-wrap">
                      <table class="data-table data-table-dense">
                        <thead>
                          <tr>
                            <th>Channel point</th>
                            <th>Peer</th>
                            <th class="num">Capacity</th>
                            <th class="num">Local / Remote</th>
                            <th class="num">Limbo / Recovered</th>
                            <th>Closing txid</th>
                            <th class="num">Maturity</th>
                            <th>Visibility</th>
                            <th>Memo</th>
                          </tr>
                        </thead>
                        <tbody>
                          <For each={summary().pendingForceClosingChannels}>
                            {(ch) => (
                              <tr class="row-warn">
                                <td>
                                  <div class="id-cell">
                                    <span class="mono" title={ch.channelPoint}>
                                      {shortenChannelPoint(ch.channelPoint)}
                                    </span>
                                    <CopyButton value={ch.channelPoint} label="Copy channel point" />
                                  </div>
                                </td>
                                <td>
                                  <div class="id-cell">
                                    <span class="mono" title={ch.remoteNodePub}>
                                      {shortenMiddle(ch.remoteNodePub)}
                                    </span>
                                    <CopyButton value={ch.remoteNodePub} label="Copy peer key" />
                                  </div>
                                </td>
                                <td class="num">{formatSat(ch.capacitySat)}</td>
                                <td class="num">
                                  <div class="cell-stack">
                                    <span>Local: {formatSat(ch.localBalanceSat)}</span>
                                    <span class="muted">Remote: {formatSat(ch.remoteBalanceSat)}</span>
                                  </div>
                                </td>
                                <td class="num">
                                  <div class="cell-stack">
                                    <span>Limbo: {formatSat(ch.limboBalanceSat)}</span>
                                    <span class="muted">Recov: {formatSat(ch.recoveredBalanceSat)}</span>
                                  </div>
                                </td>
                                <td>
                                  <Show
                                    when={ch.closingTxid.length > 0}
                                    fallback={<span class="muted">—</span>}
                                  >
                                    <div class="id-cell">
                                      <span class="mono" title={ch.closingTxid}>
                                        {shortenMiddle(ch.closingTxid)}
                                      </span>
                                      <CopyButton value={ch.closingTxid} label="Copy closing txid" />
                                    </div>
                                  </Show>
                                </td>
                                <td class="num">
                                  <div class="cell-stack">
                                    <span>{formatInteger(ch.blocksTilMaturity)} blk left</span>
                                    <span class="muted">Height {formatInteger(ch.maturityHeight)}</span>
                                  </div>
                                </td>
                                <td class="nowrap">{ch.private ? "Private" : "Public"}</td>
                                <td>
                                  <ChannelMemoCell memo={ch.memo} />
                                </td>
                              </tr>
                            )}
                          </For>
                        </tbody>
                      </table>
                    </div>
                  </Show>
                </section>
              </div>
            </Show>
          )}
        </Show>
      </Show>
    </div>
  );
}
