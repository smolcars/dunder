import { For, Show, createEffect, createSignal, onSettled } from "solid-js";

import { formatMsatAsSat } from "./amounts.ts";
import { type BoxActionsListResponse, type BoxAdminAction, getBoxActions } from "./api.ts";
import { boxActionKindLabel } from "./badges.ts";
import { CopyButton } from "./CopyButton.tsx";
import { shortenMiddle } from "./ids.ts";
import { describeLoadError } from "./loadError.ts";
import {
  boxActionsHash,
  boxOverviewHash,
  boxPaymentsHash,
  boxUsersHash,
  boxWithdrawalsHash,
  isValidPubkeyHex,
} from "./router.ts";
import { RequestGuard } from "./stale.ts";
import { formatClockTime, formatLocalDateTime } from "./time.ts";

export interface BoxActionsViewProps {
  readonly onLoaded: () => void;
  readonly beforeId: number | null;
  readonly custodialEnabled: boolean;
}

function nextBeforeIdForExactRow(id: number): number | null {
  return Number.isSafeInteger(id + 1) ? id + 1 : null;
}

export function BoxActionsView(props: BoxActionsViewProps) {
  const [data, setData] = createSignal<BoxActionsListResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);

  const guard = new RequestGuard();
  let lastLoadedKey: string | null = null;

  onSettled(() => () => guard.dispose());

  const runLoad = async (beforeId: number | null): Promise<void> => {
    const key = `box-actions:${beforeId ?? ""}`;
    const { stamp, signal } = guard.begin(key);
    if (key !== lastLoadedKey) {
      setData(null);
      setLoadedAt(null);
    }
    setError(null);
    setLoading(true);

    try {
      const resp = await getBoxActions({ beforeId }, signal);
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
      const message = describeLoadError(
        err,
        "Failed to load Lightning Box admin actions from Dunder.",
      );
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

  const renderAbout = (act: BoxAdminAction) => {
    if (act.action === "pause" || act.action === "resume") {
      return <a href={boxOverviewHash()}>Lightning Box switch</a>;
    }
    if (act.action === "pause_withdrawals" || act.action === "resume_withdrawals") {
      return <a href={boxOverviewHash()}>Withdrawals switch</a>;
    }
    if (act.action === "block_user" || act.action === "unblock_user") {
      return (
        <div class="cell-stack">
          <Show
            when={act.userPubkey !== null && isValidPubkeyHex(act.userPubkey)}
            fallback={
              <span class="mono">{act.userAlias ?? act.userPubkey ?? "Unknown user"}</span>
            }
          >
            <a class="mono" href={boxUsersHash({ q: act.userPubkey! })}>
              {act.userAlias ?? shortenMiddle(act.userPubkey!)}
            </a>
          </Show>
          <Show when={act.userPubkey}>
            {(pk) => (
              <div class="id-cell">
                <span class="mono panel-meta" title={pk()}>
                  {shortenMiddle(pk())}
                </span>
                <CopyButton value={pk()} label="Copy user public key" />
              </div>
            )}
          </Show>
        </div>
      );
    }
    if (act.action === "remove_user") {
      // User row no longer exists; render as plain text without a link.
      return (
        <div class="cell-stack">
          <span class="mono">
            {act.userAlias ?? "Removed user"}{" "}
            <span class="panel-meta">(removed)</span>
          </span>
          <Show when={act.userPubkey}>
            {(pk) => (
              <div class="id-cell">
                <span class="mono panel-meta" title={pk()}>
                  {shortenMiddle(pk())}
                </span>
                <CopyButton value={pk()} label="Copy removed user public key" />
              </div>
            )}
          </Show>
        </div>
      );
    }
    if (act.action === "credit_payment" && act.paymentId !== null) {
      return (
        <Show
          when={props.custodialEnabled}
          fallback={<span class="mono">Payment #{act.paymentId}</span>}
        >
          <a
            class="mono"
            href={boxPaymentsHash({ beforeId: nextBeforeIdForExactRow(act.paymentId) })}
          >
            Payment #{act.paymentId}
          </a>
        </Show>
      );
    }
    if (act.action === "fail_withdrawal" && act.withdrawalId !== null) {
      return (
        <div class="cell-stack">
          <Show
            when={props.custodialEnabled}
            fallback={<span class="mono">Withdrawal #{act.withdrawalId}</span>}
          >
            <a
              class="mono"
              href={boxWithdrawalsHash({ beforeId: nextBeforeIdForExactRow(act.withdrawalId) })}
            >
              Withdrawal #{act.withdrawalId}
            </a>
          </Show>
          <Show when={act.lndRestarted !== null || act.paymentHistoryIntact !== null}>
            <span class="panel-meta">
              lnd restarted: {act.lndRestarted ? "yes" : "no"} · history intact:{" "}
              {act.paymentHistoryIntact ? "yes" : "no"}
            </span>
          </Show>
        </div>
      );
    }
    return <span class="muted">—</span>;
  };

  return (
    <div class="detail-stack">
      <div class="toolbar">
        <div>
          <h2 class="page-title">Actions</h2>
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
          <a href={boxActionsHash(null)}>Back to newest</a>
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
          <Show when={data()} fallback={<p class="muted">Loading Lightning Box actions…</p>}>
            {(page) => (
              <div>
                <Show
                  when={page().actions.length > 0}
                  fallback={<p class="muted">No Lightning Box admin actions have been recorded.</p>}
                >
                  <div class="table-wrap">
                    <table class="data-table data-table-dense">
                      <thead>
                        <tr>
                          <th>ID</th>
                          <th>Time</th>
                          <th>Admin</th>
                          <th>Kind</th>
                          <th>About</th>
                          <th class="num">Amount</th>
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
                                <div>{boxActionKindLabel(act.action)}</div>
                                <div class="mono panel-meta">{act.action}</div>
                              </td>
                              <td>{renderAbout(act)}</td>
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
                    <a class="btn btn-sm" href={boxActionsHash(null)}>
                      Newest
                    </a>
                  </Show>
                  <Show when={page().nextBeforeId}>
                    {(nextId) => (
                      <a class="btn btn-sm" href={boxActionsHash(nextId())}>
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
