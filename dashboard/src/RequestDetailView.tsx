import { For, Show, createEffect, createMemo, createSignal, onSettled } from "solid-js";

import { formatInteger, formatMsatAsSat, formatSat } from "./amounts.ts";
import { type RequestDetailResponse, getRequestDetail } from "./api.ts";
import {
  actionKindLabel,
  htlcOffchainLabel,
  htlcResolutionTone,
  openAttemptStateTone,
  requestStateTone,
} from "./badges.ts";
import { CopyButton } from "./CopyButton.tsx";
import { shortenChannelPoint, shortenMiddle } from "./ids.ts";
import { describeLoadError } from "./loadError.ts";
import { openAttemptDetailHash, requestsHash } from "./router.ts";
import { RequestGuard } from "./stale.ts";
import { formatClockTime, formatLocalDateTime } from "./time.ts";

export interface RequestDetailViewProps {
  readonly id: number;
}

interface ReceivedStatement {
  readonly tone: "status-ok" | "status-warn" | "status-danger";
  readonly badge: string;
  readonly summary: string;
}

function describeReceivedVsInvoice(receivedMsat: number, invoiceAmountMsat: number): ReceivedStatement {
  if (!Number.isInteger(receivedMsat) || !Number.isInteger(invoiceAmountMsat)) {
    return {
      tone: "status-danger",
      badge: "Invalid",
      summary: "Amounts could not be compared.",
    };
  }
  const received = BigInt(receivedMsat);
  const invoiced = BigInt(invoiceAmountMsat);
  if (received === invoiced) {
    return {
      tone: "status-ok",
      badge: "Full amount",
      summary: "Full invoice amount was received across settled payment parts.",
    };
  }
  if (received > invoiced) {
    const extra = received - invoiced;
    return {
      tone: "status-ok",
      badge: "Full amount (overpaid)",
      summary: `Full invoice amount was received, plus ${formatMsatAsSat(extra)} overpayment (pushed amount stays fixed at registration terms).`,
    };
  }
  const shortfall = invoiced - received;
  if (received === 0n) {
    return {
      tone: "status-warn",
      badge: "None received",
      summary: `No settled payment parts recorded yet (shortfall ${formatMsatAsSat(shortfall)}).`,
    };
  }
  return {
    tone: "status-danger",
    badge: "Shortfall",
    summary: `Shortfall of ${formatMsatAsSat(shortfall)} (${formatInteger(shortfall)} msat) below the invoice amount.`,
  };
}

export function RequestDetailView(props: RequestDetailViewProps) {
  const [data, setData] = createSignal<RequestDetailResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);

  const guard = new RequestGuard();
  let lastLoadedKey: string | null = null;

  onSettled(() => () => guard.dispose());

  const runLoad = async (id: number): Promise<void> => {
    const key = `request:${id}`;
    const { stamp, signal } = guard.begin(key);
    if (key !== lastLoadedKey) {
      setData(null);
      setLoadedAt(null);
    }
    setError(null);
    setLoading(true);

    try {
      const resp = await getRequestDetail(id, signal);
      if (!guard.isCurrent(stamp)) {
        return;
      }
      lastLoadedKey = key;
      setData(resp);
      setError(null);
      setLoadedAt(formatClockTime(new Date()));
      setLoading(false);
    } catch (err) {
      if (!guard.isCurrent(stamp)) {
        return;
      }
      const message = describeLoadError(err, `Failed to load request #${id} from Dunder.`);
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

  const receivedSummary = createMemo(() => {
    const d = data();
    if (d === null) {
      return null;
    }
    return describeReceivedVsInvoice(d.receivedMsat, d.request.invoiceAmountMsat);
  });

  return (
    <div class="detail-stack">
      <div class="breadcrumb">
        <a href={requestsHash({})}>← Requests</a>
      </div>

      <div class="toolbar">
        <div class="toolbar-heading">
          <h2 class="page-title">Request #{props.id}</h2>
          <Show when={data()}>
            {(d) => (
              <div class="inline-badges">
                <span class={["status-pill", requestStateTone(d().request.state)]}>
                  {d().request.state}
                </span>
                <span class="status-pill status-neutral mono">{d().request.kind}</span>
              </div>
            )}
          </Show>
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
        <Show when={data()} fallback={<section class="panel"><p class="muted">Loading request…</p></section>}>
          {(detail) => (
            <div class="detail-stack">
              <Show when={detail().request.state === "review"}>
                <div class="alert alert-danger" role="alert">
                  <span class="badge">In review</span>
                  <span class="alert-body">
                    <span class="alert-title">Manual admin decision required.</span>{" "}
                    One or more payment parts below failed or resolved on-chain. Highlighted parts
                    show why this request entered review.
                  </span>
                </div>
              </Show>

              {/* Payment received vs invoice amount */}
              <section class="panel" aria-labelledby="received-heading">
                <div class="panel-header">
                  <h3 id="received-heading" class="panel-title">
                    Payment received
                  </h3>
                  <Show when={receivedSummary()}>
                    {(summary) => (
                      <span class={["status-pill", summary().tone]}>{summary().badge}</span>
                    )}
                  </Show>
                </div>

                <div class="compare-grid">
                  <div class="stat-box">
                    <div class="stat-label">Received (settled parts sum)</div>
                    <div class="stat-value">{formatMsatAsSat(detail().receivedMsat)}</div>
                    <div class="panel-meta mono">
                      {formatInteger(detail().receivedMsat)} msat
                    </div>
                  </div>
                  <div class="stat-box">
                    <div class="stat-label">Invoice amount</div>
                    <div class="stat-value">
                      {formatMsatAsSat(detail().request.invoiceAmountMsat)}
                    </div>
                    <div class="panel-meta mono">
                      {formatInteger(detail().request.invoiceAmountMsat)} msat
                    </div>
                  </div>
                  <div class="stat-box">
                    <div class="stat-label">Amount paid (lnd at settle)</div>
                    <div class="stat-value">
                      <Show
                        when={detail().request.amountPaidMsat !== null}
                        fallback="—"
                      >
                        {formatMsatAsSat(detail().request.amountPaidMsat!)}
                      </Show>
                    </div>
                    <Show when={detail().request.amountPaidMsat !== null}>
                      <div class="panel-meta mono">
                        {formatInteger(detail().request.amountPaidMsat!)} msat
                      </div>
                    </Show>
                  </div>
                </div>

                <Show when={receivedSummary()}>
                  {(summary) => <p class="compare-note">{summary().summary}</p>}
                </Show>
              </section>

              {/* Reserved structural slot for M7c operator actions (no writes in M7b). */}
              <div class="detail-actions-slot" data-slot="request-actions" />

              {/* Request terms and identifiers */}
              <section class="panel" aria-labelledby="request-fields-heading">
                <div class="panel-header">
                  <h3 id="request-fields-heading" class="panel-title">
                    Request details
                  </h3>
                </div>
                <dl class="kv-list kv-list-wide">
                  <dt>Request ID</dt>
                  <dd class="mono">{detail().request.id}</dd>
                  <dt>Kind</dt>
                  <dd class="mono">{detail().request.kind}</dd>
                  <dt>State</dt>
                  <dd>
                    <span class={["status-pill", requestStateTone(detail().request.state)]}>
                      {detail().request.state}
                    </span>
                  </dd>
                  <dt>Wallet public key</dt>
                  <dd>
                    <div class="copy-row">
                      <span class="mono">{detail().request.pubkey}</span>
                      <CopyButton value={detail().request.pubkey} label="Copy wallet public key" />
                      <a
                        class="btn btn-xs"
                        href={requestsHash({ pubkey: detail().request.pubkey })}
                      >
                        All for wallet
                      </a>
                    </div>
                  </dd>
                  <dt>Payment hash</dt>
                  <dd>
                    <div class="copy-row">
                      <span class="mono">{detail().request.paymentHash}</span>
                      <CopyButton value={detail().request.paymentHash} label="Copy payment hash" />
                    </div>
                  </dd>
                  <dt>Hold invoice</dt>
                  <dd>
                    <Show
                      when={detail().request.invoice}
                      fallback={<span class="muted">Not created</span>}
                    >
                      {(inv) => (
                        <div class="copy-row">
                          <span class="mono">{inv()}</span>
                          <CopyButton value={inv()} label="Copy hold invoice" />
                        </div>
                      )}
                    </Show>
                  </dd>
                  <dt>lnd add index</dt>
                  <dd class="mono">
                    <Show when={detail().request.lndAddIndex !== null} fallback="—">
                      {formatInteger(detail().request.lndAddIndex!)}
                    </Show>
                  </dd>
                  <dt>Invoice amount</dt>
                  <dd>
                    {formatMsatAsSat(detail().request.invoiceAmountMsat)}{" "}
                    <span class="muted mono">
                      ({formatInteger(detail().request.invoiceAmountMsat)} msat)
                    </span>
                  </dd>
                  <dt>Fee</dt>
                  <dd>
                    {formatMsatAsSat(detail().request.feeMsat)}{" "}
                    <span class="muted mono">
                      ({formatInteger(detail().request.feeMsat)} msat)
                    </span>
                  </dd>
                  <dt>Channel capacity</dt>
                  <dd>{formatSat(detail().request.capacitySat)}</dd>
                  <dt>Push amount</dt>
                  <dd>{formatSat(detail().request.pushSat)}</dd>
                  <dt>Channel point</dt>
                  <dd>
                    <Show
                      when={detail().request.channelPoint}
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
                  <dt>Note</dt>
                  <dd>{detail().request.note ?? <span class="muted">—</span>}</dd>
                  <dt>Created</dt>
                  <dd>{formatLocalDateTime(detail().request.createdAt)}</dd>
                  <dt>Expires</dt>
                  <dd>{formatLocalDateTime(detail().request.expiresAt)}</dd>
                  <dt>Updated</dt>
                  <dd>{formatLocalDateTime(detail().request.updatedAt)}</dd>
                  <dt>Settled</dt>
                  <dd>
                    <Show when={detail().request.settledAt !== null} fallback="—">
                      {formatLocalDateTime(detail().request.settledAt!)}
                    </Show>
                  </dd>
                  <dt>Opened</dt>
                  <dd>
                    <Show when={detail().request.openedAt !== null} fallback="—">
                      {formatLocalDateTime(detail().request.openedAt!)}
                    </Show>
                  </dd>
                </dl>
              </section>

              {/* Payment parts (HTLCs) */}
              <section class="panel" aria-labelledby="htlcs-heading">
                <div class="panel-header">
                  <h3 id="htlcs-heading" class="panel-title">
                    Payment parts ({detail().htlcs.length}
                    {detail().htlcsTruncated ? ", truncated" : ""})
                  </h3>
                </div>

                <Show when={detail().htlcsTruncated}>
                  <div class="alert alert-warn section-alert" role="alert">
                    <span class="badge">Truncated</span>
                    <span class="alert-body">
                      Only the first {detail().htlcs.length} payment parts are shown. More parts
                      exist in Dunder. The received amount shown above comes from Dunder's complete
                      sum, not from this list.
                    </span>
                  </div>
                </Show>

                <Show
                  when={detail().htlcs.length > 0}
                  fallback={<p class="muted">No payment parts recorded.</p>}
                >
                  <div class="table-wrap">
                    <table class="data-table data-table-dense">
                      <thead>
                        <tr>
                          <th>Channel ID</th>
                          <th>HTLC index</th>
                          <th class="num">Amount</th>
                          <th class="num">Expiry height</th>
                          <th>Resolution</th>
                          <th>Resolved where</th>
                        </tr>
                      </thead>
                      <tbody>
                        <For each={detail().htlcs}>
                          {(htlc) => {
                            const isReviewCause = () =>
                              detail().request.state === "review" &&
                              (htlc.resolution === "failed" || htlc.offchain === false);
                            return (
                              <tr
                                class={{
                                  "row-danger":
                                    htlc.resolution === "failed" &&
                                    detail().request.state === "review",
                                  "row-warn":
                                    htlc.resolution !== "failed" &&
                                    htlc.offchain === false &&
                                    detail().request.state === "review",
                                }}
                              >
                                <td>
                                  <div class="id-cell">
                                    <span class="mono">{htlc.chanId}</span>
                                    <CopyButton value={htlc.chanId} label="Copy channel ID" />
                                  </div>
                                </td>
                                <td class="mono">{htlc.htlcIndex}</td>
                                <td class="num">
                                  {formatMsatAsSat(htlc.amountMsat)}{" "}
                                  <span class="muted mono">({formatInteger(htlc.amountMsat)} msat)</span>
                                </td>
                                <td class="num">{formatInteger(htlc.expiryHeight)}</td>
                                <td>
                                  <span
                                    class={[
                                      "status-pill",
                                      htlcResolutionTone(htlc.resolution, htlc.offchain),
                                    ]}
                                  >
                                    {htlc.resolution}
                                  </span>
                                  <Show when={isReviewCause()}>
                                    <span class="review-cause-tag">
                                      {htlc.resolution === "failed"
                                        ? "Review cause: failed part"
                                        : "Review cause: resolved on-chain"}
                                    </span>
                                  </Show>
                                </td>
                                <td>
                                  <span
                                    class={{
                                      "text-warn-strong": htlc.offchain === false,
                                    }}
                                  >
                                    {htlcOffchainLabel(htlc.offchain)}
                                  </span>
                                </td>
                              </tr>
                            );
                          }}
                        </For>
                      </tbody>
                    </table>
                  </div>
                </Show>
              </section>

              {/* Open attempts */}
              <section class="panel" aria-labelledby="attempts-heading">
                <div class="panel-header">
                  <h3 id="attempts-heading" class="panel-title">
                    Open attempts ({detail().openAttempts.length}
                    {detail().openAttemptsTruncated ? ", truncated" : ""})
                  </h3>
                </div>

                <Show when={detail().openAttemptsTruncated}>
                  <div class="alert alert-warn section-alert" role="alert">
                    <span class="badge">Truncated</span>
                    <span class="alert-body">
                      Only the newest {detail().openAttempts.length} open attempts are shown; older
                      attempts exist in Dunder.
                    </span>
                  </div>
                </Show>

                <Show
                  when={detail().openAttempts.length > 0}
                  fallback={<p class="muted">No channel open attempts recorded.</p>}
                >
                  <div class="table-wrap">
                    <table class="data-table data-table-dense">
                      <thead>
                        <tr>
                          <th>Attempt ID</th>
                          <th>State</th>
                          <th class="num">Capacity</th>
                          <th class="num">Push</th>
                          <th>Failure</th>
                          <th>Error</th>
                          <th>Channel point</th>
                          <th>Updated</th>
                        </tr>
                      </thead>
                      <tbody>
                        <For each={detail().openAttempts}>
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
                                  <CopyButton value={att.id} label="Copy attempt ID" />
                                </div>
                              </td>
                              <td>
                                <span class={["status-pill", openAttemptStateTone(att.state)]}>
                                  {att.state}
                                </span>
                              </td>
                              <td class="num">{formatSat(att.capacitySat)}</td>
                              <td class="num">{formatSat(att.pushSat)}</td>
                              <td class="mono nowrap">{att.failureKind ?? "—"}</td>
                              <td class="wrap-cell">{att.error ?? "—"}</td>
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
                              <td class="nowrap">{formatLocalDateTime(att.updatedAt)}</td>
                            </tr>
                          )}
                        </For>
                      </tbody>
                    </table>
                  </div>
                </Show>
              </section>

              {/* Recorded admin actions */}
              <section class="panel" aria-labelledby="actions-heading">
                <div class="panel-header">
                  <h3 id="actions-heading" class="panel-title">
                    Recorded actions ({detail().actions.length}
                    {detail().actionsTruncated ? ", truncated" : ""})
                  </h3>
                </div>

                <Show when={detail().actionsTruncated}>
                  <div class="alert alert-warn section-alert" role="alert">
                    <span class="badge">Truncated</span>
                    <span class="alert-body">
                      Only the newest {detail().actions.length} actions are shown; older actions
                      exist in Dunder.
                    </span>
                  </div>
                </Show>

                <Show
                  when={detail().actions.length > 0}
                  fallback={<p class="muted">No admin actions recorded for this request.</p>}
                >
                  <div class="table-wrap">
                    <table class="data-table data-table-dense">
                      <thead>
                        <tr>
                          <th>ID</th>
                          <th>When</th>
                          <th>Admin</th>
                          <th>Action</th>
                          <th>Attempt / Channel</th>
                          <th class="num">Refund amount</th>
                          <th>Note</th>
                        </tr>
                      </thead>
                      <tbody>
                        <For each={detail().actions}>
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
                              <td>
                                <div>{actionKindLabel(act.action)}</div>
                                <div class="mono panel-meta">{act.action}</div>
                              </td>
                              <td>
                                <Show when={act.attemptId}>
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
                                <Show when={act.channelPoint}>
                                  {(cp) => (
                                    <div class="id-cell">
                                      <span class="mono" title={cp()}>
                                        {shortenChannelPoint(cp())}
                                      </span>
                                      <CopyButton value={cp()} label="Copy channel point" />
                                    </div>
                                  )}
                                </Show>
                                <Show when={act.attemptId === null && act.channelPoint === null}>
                                  <span class="muted">—</span>
                                </Show>
                              </td>
                              <td class="num">
                                {act.amountMsat !== null ? formatMsatAsSat(act.amountMsat) : "—"}
                              </td>
                              <td class="wrap-cell">{act.note ?? "—"}</td>
                            </tr>
                          )}
                        </For>
                      </tbody>
                    </table>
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
