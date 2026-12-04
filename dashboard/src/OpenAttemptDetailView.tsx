import { For, Show, createEffect, createSignal, onSettled } from "solid-js";

import { formatSat } from "./amounts.ts";
import {
  type BaselinePoints,
  type OpenAttemptDetailResponse,
  getOpenAttemptDetail,
  isRawBaseline,
} from "./api.ts";
import {
  judgementLabel,
  judgementTone,
  openAttemptStateTone,
  requestStateTone,
  verdictExplanation,
  verdictTone,
} from "./badges.ts";
import { CopyButton } from "./CopyButton.tsx";
import { shortenMiddle } from "./ids.ts";
import { describeLoadError } from "./loadError.ts";
import {
  openAttemptDetailHash,
  openAttemptsHash,
  requestDetailHash,
} from "./router.ts";
import { RequestGuard } from "./stale.ts";
import { formatClockTime, formatLocalDateTime } from "./time.ts";

export interface OpenAttemptDetailViewProps {
  /** Called after a load has succeeded: the server has counted it as activity. */
  readonly onLoaded: () => void;
  readonly id: string;
}

function BaselineSection(props: {
  readonly title: string;
  readonly emptyNote: string;
  readonly value: BaselinePoints;
}) {
  return (
    <div class="baseline-block">
      <div class="baseline-heading">
        <strong>{props.title}</strong>
        <Show
          when={isRawBaseline(props.value)}
          fallback={
            <span class="panel-meta">
              ({(props.value as readonly string[]).length}{" "}
              {(props.value as readonly string[]).length === 1 ? "channel" : "channels"})
            </span>
          }
        >
          <span class="status-pill status-danger">Unparseable (raw text)</span>
        </Show>
      </div>

      <Show
        when={!isRawBaseline(props.value)}
        fallback={
          <div>
            <p class="field-error">
              This stored baseline did not parse as a channel-point list. Showing raw stored text:
            </p>
            <div class="raw-box">
              <span class="mono">{props.value as string}</span>
              <CopyButton value={props.value as string} label={`Copy raw ${props.title}`} />
            </div>
          </div>
        }
      >
        <Show
          when={(props.value as readonly string[]).length > 0}
          fallback={<p class="muted">{props.emptyNote}</p>}
        >
          <ul class="cp-list">
            <For each={props.value as readonly string[]}>
              {(cp) => (
                <li class="copy-row">
                  <span class="mono">{cp}</span>
                  <CopyButton value={cp} label="Copy baseline channel point" />
                </li>
              )}
            </For>
          </ul>
        </Show>
      </Show>
    </div>
  );
}

export function OpenAttemptDetailView(props: OpenAttemptDetailViewProps) {
  const [data, setData] = createSignal<OpenAttemptDetailResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);

  const guard = new RequestGuard();
  let lastLoadedKey: string | null = null;

  onSettled(() => () => guard.dispose());

  const runLoad = async (id: string): Promise<void> => {
    const key = `attempt:${id}`;
    const { stamp, signal } = guard.begin(key);
    if (key !== lastLoadedKey) {
      setData(null);
      setLoadedAt(null);
    }
    setError(null);
    setLoading(true);

    try {
      const resp = await getOpenAttemptDetail(id, signal);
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
      const message = describeLoadError(err, "Failed to load open attempt from Dunder.");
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
    () => ({ id: props.id, tick: reloadTick() }),
    (params) => {
      void runLoad(params.id);
    },
  );

  return (
    <div class="detail-stack">
      <div class="breadcrumb">
        <a href={openAttemptsHash({})}>← Open attempts</a>
      </div>

      <div class="toolbar">
        <div class="toolbar-heading">
          <h2 class="page-title">
            Open attempt <span class="mono">{shortenMiddle(props.id)}</span>
          </h2>
          <Show when={data()}>
            {(d) => (
              <span class={["status-pill", openAttemptStateTone(d().openAttempt.state)]}>
                {d().openAttempt.state}
              </span>
            )}
          </Show>
          <Show when={loadedAt()}>
            {(time) => (
              <span class="panel-meta">
                As of {time()} (queries lnd on each load)
              </span>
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
              <p class="muted">Loading open attempt and querying lnd…</p>
            </section>
          }
        >
          {(detail) => (
            <div class="detail-stack">
              {/* Stored open attempt fields */}
              <section class="panel" aria-labelledby="attempt-fields-heading">
                <div class="panel-header">
                  <h3 id="attempt-fields-heading" class="panel-title">
                    Stored attempt
                  </h3>
                </div>
                <dl class="kv-list kv-list-wide">
                  <dt>Attempt ID</dt>
                  <dd>
                    <div class="copy-row">
                      <span class="mono">{detail().openAttempt.id}</span>
                      <CopyButton value={detail().openAttempt.id} label="Copy attempt ID" />
                    </div>
                  </dd>
                  <dt>Request</dt>
                  <dd>
                    <div class="copy-row">
                      <a class="mono strong-link" href={requestDetailHash(detail().requestId)}>
                        #{detail().requestId}
                      </a>
                      <span class={["status-pill", requestStateTone(detail().requestState)]}>
                        {detail().requestState}
                      </span>
                    </div>
                  </dd>
                  <dt>Wallet public key</dt>
                  <dd>
                    <div class="copy-row">
                      <span class="mono">{detail().openAttempt.pubkey}</span>
                      <CopyButton value={detail().openAttempt.pubkey} label="Copy wallet public key" />
                    </div>
                  </dd>
                  <dt>State</dt>
                  <dd>
                    <span class={["status-pill", openAttemptStateTone(detail().openAttempt.state)]}>
                      {detail().openAttempt.state}
                    </span>
                  </dd>
                  <dt>Capacity</dt>
                  <dd>{formatSat(detail().openAttempt.capacitySat)}</dd>
                  <dt>Push amount</dt>
                  <dd>{formatSat(detail().openAttempt.pushSat)}</dd>
                  <dt>Channel options</dt>
                  <dd>
                    Zero-conf: <strong>{detail().openAttempt.zeroConf ? "Yes" : "No"}</strong> ·
                    Taproot: <strong>{detail().openAttempt.taproot ? "Yes" : "No"}</strong>
                  </dd>
                  <dt>Channel point</dt>
                  <dd>
                    <Show
                      when={detail().openAttempt.channelPoint}
                      fallback={<span class="muted">—</span>}
                    >
                      {(cp) => (
                        <div class="copy-row">
                          <span class="mono">{cp()}</span>
                          <CopyButton value={cp()} label="Copy channel point" />
                        </div>
                      )}
                    </Show>
                  </dd>
                  <dt>Failure kind</dt>
                  <dd class="mono">{detail().openAttempt.failureKind ?? "—"}</dd>
                  <dt>Error</dt>
                  <dd class="wrap-cell">{detail().openAttempt.error ?? <span class="muted">—</span>}</dd>
                  <dt>Created</dt>
                  <dd>{formatLocalDateTime(detail().openAttempt.createdAt)}</dd>
                  <dt>Updated</dt>
                  <dd>{formatLocalDateTime(detail().openAttempt.updatedAt)}</dd>
                </dl>
              </section>

              {/* Reserved structural slot for M7c operator actions (acknowledge-channel, mark-opened). */}
              <div class="detail-actions-slot" data-slot="open-attempt-actions" />

              {/* Stored baselines */}
              <section class="panel" aria-labelledby="baselines-heading">
                <div class="panel-header">
                  <h3 id="baselines-heading" class="panel-title">
                    Stored baselines
                  </h3>
                  <span
                    class={[
                      "status-pill",
                      detail().baselinesParse ? "status-ok" : "status-danger",
                    ]}
                  >
                    {detail().baselinesParse ? "Baselines parsed" : "Corrupt baseline"}
                  </span>
                </div>

                <Show when={!detail().baselinesParse}>
                  <div class="alert alert-danger section-alert" role="alert">
                    <span class="badge">Corrupt baseline</span>
                    <span class="alert-body">
                      One or both stored channel baselines could not be parsed cleanly. Dunder will
                      not release this attempt automatically while its baseline is unreadable.
                    </span>
                  </div>
                </Show>

                <div class="baseline-grid">
                  <BaselineSection
                    title="Open / pending-open baseline"
                    emptyNote="Empty (no open or pending-open channels with this wallet before this attempt)."
                    value={detail().openAttempt.baselineOpenChannelPoints}
                  />
                  <BaselineSection
                    title="Closing / closed baseline"
                    emptyNote="Empty (no closing or closed channels with this wallet before this attempt)."
                    value={detail().openAttempt.baselineClosedChannelPoints}
                  />
                </div>
              </section>

              {/* Acknowledged channels */}
              <section class="panel" aria-labelledby="ack-heading">
                <div class="panel-header">
                  <h3 id="ack-heading" class="panel-title">
                    Acknowledged channels ({detail().acknowledgedChannels.length})
                  </h3>
                </div>
                <Show
                  when={detail().acknowledgedChannels.length > 0}
                  fallback={
                    <p class="muted">No channels have been acknowledged for this attempt.</p>
                  }
                >
                  <div class="table-wrap">
                    <table class="data-table data-table-dense">
                      <thead>
                        <tr>
                          <th>Channel point</th>
                          <th>Acknowledged by</th>
                          <th>Reason (note)</th>
                          <th>When</th>
                        </tr>
                      </thead>
                      <tbody>
                        <For each={detail().acknowledgedChannels}>
                          {(ack) => (
                            <tr>
                              <td>
                                <div class="copy-row">
                                  <span class="mono-wrap">{ack.channelPoint}</span>
                                  <CopyButton value={ack.channelPoint} label="Copy channel point" />
                                </div>
                              </td>
                              <td>
                                <div>{ack.adminName}</div>
                                <div class="id-cell">
                                  <span class="mono panel-meta" title={ack.adminPubkey}>
                                    {shortenMiddle(ack.adminPubkey)}
                                  </span>
                                  <CopyButton value={ack.adminPubkey} label="Copy admin key" />
                                </div>
                              </td>
                              <td class="wrap-cell">{ack.note}</td>
                              <td class="nowrap">{formatLocalDateTime(ack.createdAt)}</td>
                            </tr>
                          )}
                        </For>
                      </tbody>
                    </table>
                  </div>
                </Show>
              </section>

              {/* Live lnd view: verdict and current wallet channels */}
              <section class="panel" aria-labelledby="lnd-inspection-heading">
                <div class="panel-header">
                  <h3 id="lnd-inspection-heading" class="panel-title">
                    What lnd reports now
                  </h3>
                  <span
                    class={[
                      "status-pill",
                      detail().lndAvailable ? "status-ok" : "status-danger",
                    ]}
                  >
                    {detail().lndAvailable ? "lnd answered" : "lnd unavailable"}
                  </span>
                </div>

                <Show
                  when={detail().lndAvailable}
                  fallback={
                    <div class="alert alert-danger" role="alert">
                      <span class="badge">lnd unavailable</span>
                      <span class="alert-body">
                        <span class="alert-title">
                          lnd did not answer; the channels and the verdict are not known.
                        </span>
                        <Show when={detail().error}>
                          {(errMsg) => <span> {errMsg()}</span>}
                        </Show>
                      </span>
                    </div>
                  }
                >
                  <div class="detail-stack">
                    {/* Verdict */}
                    <div class="verdict-box">
                      <div class="verdict-header">
                        <strong>Channel-list verdict:</strong>
                        <Show
                          when={detail().verdict}
                          fallback={
                            <span class="status-pill status-warn">No verdict returned</span>
                          }
                        >
                          {(v) => (
                            <span class={["status-pill", verdictTone(v().status, detail().openAttempt.state)]}>
                              {v().status}
                            </span>
                          )}
                        </Show>
                      </div>
                      <Show
                        when={detail().verdict}
                        fallback={
                          <p class="muted">
                            Dunder returned a null verdict for this attempt; inspect the channel
                            list below carefully before taking action.
                          </p>
                        }
                      >
                        {(v) => (
                          <div class="verdict-body">
                            <p class="verdict-explain">{verdictExplanation(v().status)}</p>
                            <Show when={v().reason}>
                              {(reason) => <p class="verdict-reason">{reason()}</p>}
                            </Show>
                            <Show when={v().channelPoint}>
                              {(cp) => (
                                <div class="copy-row">
                                  <span class="panel-meta">Channel point:</span>
                                  <span class="mono">{cp()}</span>
                                  <CopyButton value={cp()} label="Copy verdict channel point" />
                                </div>
                              )}
                            </Show>
                          </div>
                        )}
                      </Show>
                    </div>

                    {/* Wallet channels */}
                    <div>
                      <h4 class="sub-heading">
                        Wallet channels on lnd ({detail().channels.length})
                      </h4>
                      <Show
                        when={detail().channels.length > 0}
                        fallback={
                          <p class="muted">
                            lnd reports no open, pending-open, closing, or closed channels with
                            this wallet.
                          </p>
                        }
                      >
                        <div class="table-wrap">
                          <table class="data-table data-table-dense">
                            <thead>
                              <tr>
                                <th>Dunder judgement</th>
                                <th>Channel point</th>
                                <th>List</th>
                                <th class="num">Capacity</th>
                                <th>Opened by</th>
                              </tr>
                            </thead>
                            <tbody>
                              <For each={detail().channels}>
                                {(ch) => (
                                  <tr
                                    class={{
                                      "row-danger":
                                        ch.judgement === "unexplained" || ch.channelPoint === null,
                                    }}
                                  >
                                    <td>
                                      <div class="judgement-cell">
                                        <span
                                          class={["status-pill", judgementTone(ch.judgement)]}
                                        >
                                          {judgementLabel(ch.judgement)}
                                        </span>
                                        <span class="mono panel-meta">{ch.judgement}</span>
                                        <Show when={ch.otherAttemptId}>
                                          {(otherId) => (
                                            <span class="panel-meta">
                                              Attempt{" "}
                                              <a
                                                class="mono"
                                                href={openAttemptDetailHash(otherId())}
                                                title={otherId()}
                                              >
                                                {shortenMiddle(otherId())}
                                              </a>
                                            </span>
                                          )}
                                        </Show>
                                        <Show when={ch.recordedRequestId !== null}>
                                          <span class="panel-meta">
                                            Request{" "}
                                            <a
                                              class="mono"
                                              href={requestDetailHash(ch.recordedRequestId!)}
                                            >
                                              #{ch.recordedRequestId}
                                            </a>
                                          </span>
                                        </Show>
                                      </div>
                                    </td>
                                    <td>
                                      <Show
                                        when={ch.channelPoint}
                                        fallback={
                                          <span class="status-pill status-danger">
                                            Missing channel point
                                          </span>
                                        }
                                      >
                                        {(cp) => (
                                          <div class="copy-row">
                                            <span class="mono-wrap">{cp()}</span>
                                            <CopyButton value={cp()} label="Copy channel point" />
                                          </div>
                                        )}
                                      </Show>
                                    </td>
                                    <td class="mono nowrap">{ch.list}</td>
                                    <td class="num">{formatSat(ch.capacitySat)}</td>
                                    <td class="mono nowrap">{ch.initiator}</td>
                                  </tr>
                                )}
                              </For>
                            </tbody>
                          </table>
                        </div>
                      </Show>
                    </div>
                  </div>
                </Show>
              </section>
            </div>
          )}
        </Show>
      </Show>
    </div>
  );
}
