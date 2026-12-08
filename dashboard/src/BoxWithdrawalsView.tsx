import { For, Show, createEffect, createSignal, onSettled } from "solid-js";

import { formatInteger, formatMsatAsSat } from "./amounts.ts";
import {
  type AdminIdentity,
  BOX_WITHDRAWAL_STATES,
  type BoxWithdrawal,
  type BoxWithdrawalState,
  type BoxWithdrawalsListResponse,
  type FailBoxWithdrawalResponse,
  failBoxWithdrawal,
  getBoxWithdrawals,
} from "./api.ts";
import { boxWithdrawalStateTone } from "./badges.ts";
import {
  WITHDRAWAL_FAIL_EXPIRY_GRACE_SECS,
  getBoxWithdrawalFailEligibility,
} from "./boxRules.ts";
import { CopyButton } from "./CopyButton.tsx";
import { shortenMiddle } from "./ids.ts";
import { describeLoadError, isNotFoundError } from "./loadError.ts";
import {
  boxUserDetailHash,
  boxWithdrawalsHash,
  parsePositiveSafeInt,
} from "./router.ts";
import { RequestGuard } from "./stale.ts";
import { SubmissionTracker } from "./submissionToken.ts";
import { formatClockTime, formatLocalDateTime } from "./time.ts";
import type { PendingUnknownOutcome, UnknownOutcomeStore } from "./unknownOutcomes.ts";
import { validateRequiredNote } from "./validation.ts";
import {
  POSSIBLE_DUPLICATE_SEND_NOTE,
  formatUnknownOutcomeMessage,
  refusalMayFollowRecordedCopy,
} from "./writeErrors.ts";
import {
  ActingAdminLine,
  NoteField,
  type PageWriteNotice,
  RefusalAlert,
  WriteOutcomeBanner,
  createConfirmDelay,
  focusOnMount,
} from "./WriteFeedback.tsx";
import {
  type WriteFormState,
  backToEditing,
  beginSend,
  createEditingState,
  enterReview,
  finishSendDone,
  finishSendRefused,
  finishSendUnknown,
  updateDraft,
} from "./writeState.ts";

export interface BoxWithdrawalsViewProps {
  readonly actingAdmin: AdminIdentity;
  readonly unknownOutcomes: UnknownOutcomeStore;
  readonly onLoaded: () => void;
  readonly onActingAdminMismatch: () => void;
  readonly onNotFound?: () => void;
  readonly state: BoxWithdrawalState | null;
  readonly userId: number | null;
  readonly beforeId: number | null;
}

interface FailWithdrawalDraft {
  readonly withdrawalId: number;
  readonly userId: number;
  readonly paymentHash: string;
  readonly amountMsat: number;
  readonly createdAt: number;
  readonly expiresAt: number;
  readonly unknownSince: number | null;
  readonly lndRestarted: boolean;
  readonly paymentHistoryIntact: boolean;
  readonly note: string;
}

interface FailWithdrawalPayload {
  readonly withdrawalId: number;
  readonly userId: number;
  readonly paymentHash: string;
  readonly amountMsat: number;
  readonly createdAt: number;
  readonly unknownSince: number | null;
  readonly lndRestarted: boolean;
  readonly paymentHistoryIntact: boolean;
  readonly note: string;
  readonly actingAdmin: AdminIdentity;
}

type FailWithdrawalFormState = WriteFormState<
  FailWithdrawalDraft,
  FailWithdrawalPayload,
  FailBoxWithdrawalResponse
>;

export function BoxWithdrawalsView(props: BoxWithdrawalsViewProps) {
  const [data, setData] = createSignal<BoxWithdrawalsListResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);

  const [userIdDraft, setUserIdDraft] = createSignal(() =>
    props.userId !== null ? String(props.userId) : "",
  );
  const [userIdError, setUserIdError] = createSignal<string | null>(null);

  const unknownOutcomes = props.unknownOutcomes;
  const initialUnknown = unknownOutcomes.get({ page: "box-withdrawals" });
  let currentForm: FailWithdrawalFormState | null = null;
  const [formState, setFormStateSignal] = createSignal<FailWithdrawalFormState | null>(null);
  const [noteError, setNoteError] = createSignal<string | null>(null);
  const [writeNotice, setWriteNotice] = createSignal<PageWriteNotice | null>(initialUnknown);
  const [unknownLocked, setUnknownLocked] = createSignal(initialUnknown !== null);
  const [reloadingAfterUnknown, setReloadingAfterUnknown] = createSignal(false);

  const guard = new RequestGuard();
  const confirmDelay = createConfirmDelay();
  const submissions = new SubmissionTracker();
  let lastLoadedKey: string | null = null;
  let pendingUnknownUnlock = false;

  const setForm = (next: FailWithdrawalFormState | null): void => {
    currentForm = next;
    setFormStateSignal(next);
  };

  onSettled(() => () => {
    guard.dispose();
    confirmDelay.dispose();
    submissions.dispose();
  });

  const closeFormSilently = (): void => {
    if (currentForm?.phase === "sending") {
      return;
    }
    submissions.invalidate();
    confirmDelay.clear();
    setNoteError(null);
    setForm(null);
  };

  const runLoad = async (
    key: string,
    state: BoxWithdrawalState | null,
    userId: number | null,
    beforeId: number | null,
    unlockUnknown = false,
  ): Promise<void> => {
    const { stamp, signal } = guard.begin(key);
    const keyChanged = key !== lastLoadedKey;
    if (keyChanged) {
      setData(null);
      setLoadedAt(null);
      closeFormSilently();
    }
    if (unlockUnknown) {
      pendingUnknownUnlock = true;
      setReloadingAfterUnknown(true);
    }
    setError(null);
    setLoading(true);

    try {
      const resp = await getBoxWithdrawals({ state, userId, beforeId }, signal);
      if (!guard.isCurrent(stamp)) {
        return;
      }
      lastLoadedKey = key;
      props.onLoaded();
      setData(resp);
      setError(null);
      setLoadedAt(formatClockTime(new Date()));
      setLoading(false);

      if (pendingUnknownUnlock) {
        pendingUnknownUnlock = false;
        unknownOutcomes.clear({ page: "box-withdrawals" });
        setUnknownLocked(false);
        setReloadingAfterUnknown(false);
      }

      // Close open form if the withdrawal is no longer in `unknown` state on reload.
      if (
        currentForm !== null &&
        (currentForm.phase === "editing" ||
          currentForm.phase === "refused" ||
          currentForm.phase === "reviewing")
      ) {
        const targetId = currentForm.draft.withdrawalId;
        const fresh = resp.withdrawals.find((w) => w.id === targetId);
        if (fresh === undefined || !getBoxWithdrawalFailEligibility(fresh).offered) {
          const duplicateDetail =
            currentForm.phase === "refused" &&
            refusalMayFollowRecordedCopy(currentForm.refusal)
              ? `Previous send was refused (${currentForm.refusal.code}). ${POSSIBLE_DUPLICATE_SEND_NOTE}`
              : null;
          submissions.invalidate();
          confirmDelay.clear();
          setNoteError(null);
          setForm(null);
          setWriteNotice({
            kind: "closed",
            badge: "Form closed",
            subject: `Withdrawal #${targetId}`,
            summary:
              "This withdrawal is no longer in unknown state. The form was closed and nothing more was sent.",
            detail: duplicateDetail,
          });
        } else if (currentForm.phase === "reviewing") {
          confirmDelay.start();
        }
      }
    } catch (err) {
      if (!guard.isCurrent(stamp)) {
        return;
      }
      if (pendingUnknownUnlock) {
        pendingUnknownUnlock = false;
        setReloadingAfterUnknown(false);
      }
      if (isNotFoundError(err)) {
        props.onNotFound?.();
      }
      const message = describeLoadError(
        err,
        "Failed to load Lightning Box withdrawals from Dunder.",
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
    () => ({
      state: props.state,
      userId: props.userId,
      beforeId: props.beforeId,
      tick: reloadTick(),
    }),
    (params) => {
      const key = `box-withdrawals:${params.state ?? ""}|${params.userId ?? ""}|${params.beforeId ?? ""}`;
      void runLoad(key, params.state, params.userId, params.beforeId);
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
    const nextState: BoxWithdrawalState | null =
      nextRaw === "" ? null : (nextRaw as BoxWithdrawalState);
    setUserIdError(null);
    navigate(boxWithdrawalsHash({ state: nextState, userId: props.userId, beforeId: null }));
  };

  const handleFilterSubmit = (ev: Event): void => {
    ev.preventDefault();
    const trimmed = userIdDraft().trim();
    if (trimmed === "") {
      setUserIdError(null);
      navigate(boxWithdrawalsHash({ state: props.state, userId: null, beforeId: null }));
      return;
    }
    const parsed = parsePositiveSafeInt(trimmed);
    if (parsed === null) {
      setUserIdError("User ID must be a positive integer.");
      return;
    }
    setUserIdError(null);
    navigate(boxWithdrawalsHash({ state: props.state, userId: parsed, beforeId: null }));
  };

  const handleClearFilters = (): void => {
    setUserIdDraft("");
    setUserIdError(null);
    navigate(boxWithdrawalsHash({}));
  };

  /**
   * Opens the "Record as failed" form with both checkboxes strictly unticked every time.
   */
  const openFailForm = (w: BoxWithdrawal): void => {
    if (unknownLocked() || !getBoxWithdrawalFailEligibility(w).offered) {
      return;
    }
    submissions.invalidate();
    confirmDelay.clear();
    setNoteError(null);
    setForm(
      createEditingState<FailWithdrawalDraft>({
        withdrawalId: w.id,
        userId: w.userId,
        paymentHash: w.paymentHash,
        amountMsat: w.amountMsat,
        createdAt: w.createdAt,
        expiresAt: w.expiresAt,
        unknownSince: w.unknownSince,
        lndRestarted: false,
        paymentHistoryIntact: false,
        note: "",
      }),
    );
  };

  const handleToggleLndRestarted = (checked: boolean): void => {
    if (
      currentForm !== null &&
      (currentForm.phase === "editing" || currentForm.phase === "refused")
    ) {
      setForm(updateDraft(currentForm, { ...currentForm.draft, lndRestarted: checked }));
    }
  };

  const handleToggleHistoryIntact = (checked: boolean): void => {
    if (
      currentForm !== null &&
      (currentForm.phase === "editing" || currentForm.phase === "refused")
    ) {
      setForm(
        updateDraft(currentForm, { ...currentForm.draft, paymentHistoryIntact: checked }),
      );
    }
  };

  const handleNoteInput = (value: string): void => {
    if (currentForm === null) {
      return;
    }
    setNoteError(null);
    if (currentForm.phase === "editing" || currentForm.phase === "refused") {
      setForm(updateDraft(currentForm, { ...currentForm.draft, note: value }));
    }
  };

  const handleReviewFail = (): void => {
    if (
      currentForm === null ||
      (currentForm.phase !== "editing" && currentForm.phase !== "refused")
    ) {
      return;
    }
    const draft = currentForm.draft;
    if (!draft.lndRestarted || !draft.paymentHistoryIntact) {
      return;
    }
    const noteCheck = validateRequiredNote(draft.note);
    if (!noteCheck.ok) {
      setNoteError(noteCheck.error);
      return;
    }
    setNoteError(null);
    confirmDelay.start();
    setForm(
      enterReview(currentForm, {
        withdrawalId: draft.withdrawalId,
        userId: draft.userId,
        paymentHash: draft.paymentHash,
        amountMsat: draft.amountMsat,
        createdAt: draft.createdAt,
        unknownSince: draft.unknownSince,
        lndRestarted: draft.lndRestarted,
        paymentHistoryIntact: draft.paymentHistoryIntact,
        note: noteCheck.value,
        actingAdmin: props.actingAdmin,
      }),
    );
  };

  const handleConfirmFail = async (event: MouseEvent): Promise<void> => {
    if (currentForm === null || loading()) {
      return;
    }
    if (!confirmDelay.allowClick(event.detail)) {
      return;
    }
    const started = beginSend(currentForm);
    if (!started.accepted) {
      return;
    }
    const token = submissions.begin();
    if (token === null) {
      return;
    }
    confirmDelay.clear();
    setForm(started.nextState);
    const payload = started.payload;

    const outcome = await failBoxWithdrawal(
      payload.withdrawalId,
      payload.lndRestarted,
      payload.paymentHistoryIntact,
      payload.note,
      payload.actingAdmin.pubkey,
    );

    if (!submissions.isCurrent(token)) {
      return;
    }
    if (outcome.kind === "unauthorized") {
      return;
    }
    if (outcome.kind === "done") {
      finishSendDone(currentForm!, outcome.data);
      setForm(null);
      setWriteNotice({
        kind: "done",
        badge: "Recorded",
        subject: `Withdrawal #${payload.withdrawalId}`,
        summary: `Recorded as failed (admin). ${formatMsatAsSat(payload.amountMsat)} (${formatInteger(payload.amountMsat)} msat) returned to User #${payload.userId}'s balance (new balance: ${formatMsatAsSat(outcome.data.balanceMsat)}).`,
        actionId: outcome.data.action.id,
      });
      setReloadTick((n) => n + 1);
      return;
    }
    if (outcome.kind === "refused") {
      if (outcome.code === "ACTING_ADMIN_MISMATCH") {
        setForm(null);
        props.onActingAdminMismatch();
        return;
      }
      setForm(
        finishSendRefused(currentForm!, {
          httpStatus: outcome.httpStatus,
          code: outcome.code,
          explanation: outcome.explanation,
          reason: outcome.reason,
        }),
      );
      if (refusalMayFollowRecordedCopy(outcome)) {
        setReloadTick((n) => n + 1);
      }
      return;
    }

    finishSendUnknown(currentForm!, outcome.message);
    setForm(null);
    const unknownNotice: PendingUnknownOutcome = {
      kind: "unknown",
      badge: "Outcome not known",
      subject: `Record withdrawal #${payload.withdrawalId} as failed`,
      summary: formatUnknownOutcomeMessage("box-withdrawals"),
    };
    unknownOutcomes.set({ page: "box-withdrawals" }, unknownNotice);
    setUnknownLocked(true);
    setWriteNotice(unknownNotice);
    setReloadTick((n) => n + 1);
  };

  return (
    <div>
      <div class="toolbar">
        <div>
          <h2 class="page-title">Withdrawals</h2>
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

      <Show when={writeNotice()}>
        <div class="warnings-stack">
          <WriteOutcomeBanner
            notice={writeNotice()}
            onDismiss={unknownLocked() ? undefined : () => setWriteNotice(null)}
            onLoadAgain={
              unknownLocked()
                ? () => {
                    const key = `box-withdrawals:${props.state ?? ""}|${props.userId ?? ""}|${props.beforeId ?? ""}`;
                    void runLoad(key, props.state, props.userId, props.beforeId, true);
                  }
                : undefined
            }
            loadingAgain={reloadingAfterUnknown()}
          />
        </div>
      </Show>

      {/* Record withdrawal as failed form */}
      <Show when={formState()}>
        {(form) => (
          <section class="overview-action-wrap" aria-label="Record withdrawal as failed">
            <Show when={form().phase === "editing" || form().phase === "refused"}>
              {(() => {
                const editing = () =>
                  form() as Extract<FailWithdrawalFormState, { phase: "editing" | "refused" }>;
                const bothTicked = () =>
                  editing().draft.lndRestarted && editing().draft.paymentHistoryIntact;
                return (
                  <div
                    ref={focusOnMount}
                    tabindex={-1}
                    class="action-card focus-panel"
                    data-form="box-fail-withdrawal"
                  >
                    <div class="action-card-header">
                      <h3 class="action-card-title">
                        Record withdrawal #{editing().draft.withdrawalId} as failed (User #
                        {editing().draft.userId})
                      </h3>
                      <button type="button" class="btn btn-xs" onClick={closeFormSilently}>
                        Cancel
                      </button>
                    </div>

                    <p class="review-consequence">
                      Recording as failed a withdrawal that lnd later pays gives the user the
                      money twice. Recording as failed returns{" "}
                      <strong>
                        {formatMsatAsSat(editing().draft.amountMsat)} (
                        {formatInteger(editing().draft.amountMsat)} msat)
                      </strong>{" "}
                      to User #{editing().draft.userId}&apos;s withdrawable balance.
                    </p>

                    <p class="form-hint">
                      Dunder will refuse (and record nothing) if lnd still has any payment for
                      this hash, if lnd cannot be queried, or if the invoice has not been expired
                      for at least 10 minutes.
                    </p>

                    <dl class="kv-list review-kv">
                      <dt>Withdrawal</dt>
                      <dd class="mono">#{editing().draft.withdrawalId}</dd>
                      <dt>User</dt>
                      <dd class="mono">
                        <a href={boxUserDetailHash(editing().draft.userId)}>
                          User #{editing().draft.userId}
                        </a>
                      </dd>
                      <dt>Amount</dt>
                      <dd>
                        <strong>{formatMsatAsSat(editing().draft.amountMsat)}</strong>{" "}
                        <span class="mono panel-meta">
                          ({formatInteger(editing().draft.amountMsat)} msat)
                        </span>
                      </dd>
                      <dt>Payment hash</dt>
                      <dd>
                        <div class="copy-row">
                          <span class="mono">{editing().draft.paymentHash}</span>
                          <CopyButton
                            value={editing().draft.paymentHash}
                            label="Copy withdrawal payment hash"
                          />
                        </div>
                      </dd>
                      <dt>Created</dt>
                      <dd>{formatLocalDateTime(editing().draft.createdAt)}</dd>
                      <dt>Unknown since</dt>
                      <dd>
                        {editing().draft.unknownSince !== null
                          ? formatLocalDateTime(editing().draft.unknownSince!)
                          : "—"}
                      </dd>
                      <dt>Invoice expires</dt>
                      <dd>{formatLocalDateTime(editing().draft.expiresAt)}</dd>
                      <dt>10-minute grace ends</dt>
                      <dd>
                        {formatLocalDateTime(
                          editing().draft.expiresAt + WITHDRAWAL_FAIL_EXPIRY_GRACE_SECS,
                        )}
                      </dd>
                    </dl>

                    <Show when={form().phase === "refused"}>
                      <RefusalAlert
                        refusal={
                          (form() as Extract<FailWithdrawalFormState, { phase: "refused" }>).refusal
                        }
                      />
                    </Show>

                    <form
                      class="action-form"
                      onSubmit={(e) => {
                        e.preventDefault();
                        handleReviewFail();
                      }}
                    >
                      <div class="checkbox-group" role="group" aria-label="Required statements">
                        <label class="checkbox-row">
                          <input
                            type="checkbox"
                            checked={editing().draft.lndRestarted}
                            onChange={(e) => handleToggleLndRestarted(e.currentTarget.checked)}
                          />
                          <span>
                            lnd has been stopped and started again <strong>after</strong>{" "}
                            <Show
                              when={editing().draft.unknownSince !== null}
                              fallback="this withdrawal became unknown"
                            >
                              <span class="mono">
                                {formatLocalDateTime(editing().draft.unknownSince!)}
                              </span>{" "}
                              (unknown since)
                            </Show>
                          </span>
                        </label>

                        <label class="checkbox-row">
                          <input
                            type="checkbox"
                            checked={editing().draft.paymentHistoryIntact}
                            onChange={(e) => handleToggleHistoryIntact(e.currentTarget.checked)}
                          />
                          <span>
                            lnd&apos;s payment history has not been deleted, reset, or replaced
                            since this withdrawal was created (
                            <span class="mono">
                              {formatLocalDateTime(editing().draft.createdAt)}
                            </span>
                            )
                          </span>
                        </label>
                      </div>

                      <NoteField
                        id="box-fail-withdrawal-note"
                        label="Note (required)"
                        value={editing().draft.note}
                        required={true}
                        placeholder="When lnd was restarted and how the payment history was checked"
                        error={noteError()}
                        disabled={false}
                        onInput={handleNoteInput}
                        onEnter={handleReviewFail}
                      />

                      <div class="form-actions">
                        <button type="button" class="btn btn-sm" onClick={closeFormSilently}>
                          Cancel
                        </button>
                        <button
                          type="submit"
                          class="btn btn-danger btn-sm"
                          disabled={!bothTicked()}
                          data-review-submit="box-fail-withdrawal"
                        >
                          Review record as failed…
                        </button>
                      </div>
                    </form>
                  </div>
                );
              })()}
            </Show>

            <Show when={form().phase === "reviewing" || form().phase === "sending"}>
              {(() => {
                const payload = () =>
                  (form() as Extract<FailWithdrawalFormState, { phase: "reviewing" | "sending" }>)
                    .payload;
                const isSending = () => form().phase === "sending";
                return (
                  <div
                    ref={focusOnMount}
                    tabindex={-1}
                    class="review-box review-box-danger focus-panel"
                    data-review="box-fail-withdrawal"
                  >
                    <h3 class="review-heading">
                      Confirm record withdrawal #{payload().withdrawalId} as failed
                    </h3>
                    <p class="review-consequence">
                      Recording as failed a withdrawal that lnd later pays gives the user the
                      money twice. Confirming will ask lnd via TrackPaymentV2, and if lnd knows
                      no payment and the invoice has been expired for at least 10 minutes, return{" "}
                      <strong>
                        {formatMsatAsSat(payload().amountMsat)} (
                        {formatInteger(payload().amountMsat)} msat)
                      </strong>{" "}
                      to <strong>User #{payload().userId}</strong>. This cannot be undone.
                    </p>

                    <dl class="kv-list review-kv">
                      <dt>Withdrawal</dt>
                      <dd class="mono">#{payload().withdrawalId}</dd>
                      <dt>User</dt>
                      <dd class="mono">
                        <a href={boxUserDetailHash(payload().userId)}>User #{payload().userId}</a>
                      </dd>
                      <dt>Amount</dt>
                      <dd>
                        <strong>{formatMsatAsSat(payload().amountMsat)}</strong>{" "}
                        <span class="mono panel-meta">
                          ({formatInteger(payload().amountMsat)} msat)
                        </span>
                      </dd>
                      <dt>Payment hash</dt>
                      <dd class="mono">{payload().paymentHash}</dd>
                      <dt>Created</dt>
                      <dd>{formatLocalDateTime(payload().createdAt)}</dd>
                      <dt>Unknown since</dt>
                      <dd>
                        {payload().unknownSince !== null
                          ? formatLocalDateTime(payload().unknownSince!)
                          : "—"}
                      </dd>
                      <dt>Statements</dt>
                      <dd>
                        <div>
                          lnd stopped and started again after{" "}
                          {payload().unknownSince !== null
                            ? formatLocalDateTime(payload().unknownSince!)
                            : "withdrawal became unknown"}
                          : <strong>{payload().lndRestarted ? "Yes" : "No"}</strong>
                        </div>
                        <div>
                          lnd payment history not deleted, reset, or replaced since{" "}
                          {formatLocalDateTime(payload().createdAt)}:{" "}
                          <strong>{payload().paymentHistoryIntact ? "Yes" : "No"}</strong>
                        </div>
                      </dd>
                      <dt>Note</dt>
                      <dd class="wrap-text">{payload().note}</dd>
                    </dl>

                    <ActingAdminLine admin={payload().actingAdmin} />

                    <div class="form-actions">
                      <button
                        type="button"
                        class="btn btn-sm"
                        disabled={isSending()}
                        onClick={() => {
                          if (currentForm !== null) {
                            confirmDelay.clear();
                            setForm(backToEditing(currentForm));
                          }
                        }}
                      >
                        Back to edit
                      </button>
                      <button
                        type="button"
                        class="btn btn-danger btn-sm"
                        disabled={isSending() || confirmDelay.coolingDown() || loading()}
                        data-confirm="box-fail-withdrawal"
                        onClick={(e) => void handleConfirmFail(e)}
                      >
                        {isSending() ? "Sending…" : "Record as failed"}
                      </button>
                    </div>
                  </div>
                );
              })()}
            </Show>
          </section>
        )}
      </Show>

      <section class="panel filter-panel" aria-label="Filter Lightning Box withdrawals">
        <form class="filter-bar" onSubmit={handleFilterSubmit}>
          <label class="filter-field">
            <span class="filter-label">State</span>
            <select
              class="input"
              value={props.state ?? ""}
              onChange={(e) => handleStateChange(e.currentTarget.value)}
            >
              <option value="">All states</option>
              <For each={BOX_WITHDRAWAL_STATES}>{(st) => <option value={st}>{st}</option>}</For>
            </select>
          </label>

          <label class="filter-field">
            <span class="filter-label">User ID</span>
            <input
              type="text"
              inputmode="numeric"
              class="input mono"
              placeholder="Positive integer"
              value={userIdDraft()}
              onInput={(e) => {
                setUserIdDraft(e.currentTarget.value);
                setUserIdError(null);
              }}
            />
          </label>

          <div class="filter-actions">
            <button type="submit" class="btn btn-primary btn-sm">
              Apply
            </button>
            <Show
              when={props.state !== null || props.userId !== null || props.beforeId !== null}
            >
              <button type="button" class="btn btn-sm" onClick={handleClearFilters}>
                Clear
              </button>
            </Show>
          </div>
        </form>

        <Show when={userIdError()}>
          {(msg) => (
            <p class="field-error" role="alert">
              {msg()}
            </p>
          )}
        </Show>

        <Show when={props.userId !== null}>
          <p class="panel-meta filter-note">
            Filtered to{" "}
            <a href={boxUserDetailHash(props.userId!)}>User #{props.userId}</a>.
          </p>
        </Show>

        <Show when={props.beforeId !== null}>
          <p class="panel-meta filter-note">
            Showing older page (withdrawal id &lt; {props.beforeId}).{" "}
            <a href={boxWithdrawalsHash({ state: props.state, userId: props.userId })}>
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
          <Show when={data()} fallback={<p class="muted">Loading withdrawals…</p>}>
            {(page) => (
              <div>
                <Show
                  when={page().withdrawals.length > 0}
                  fallback={<p class="muted">No withdrawals match the current filter.</p>}
                >
                  <div class="table-wrap">
                    <table class="data-table data-table-dense">
                      <thead>
                        <tr>
                          <th>ID</th>
                          <th>User</th>
                          <th>Payment hash</th>
                          <th class="num">Amount</th>
                          <th>State</th>
                          <th>Failure</th>
                          <th>lnd failure reason</th>
                          <th>Expires</th>
                          <th>Unknown since</th>
                          <th>Created</th>
                          <th>Action</th>
                        </tr>
                      </thead>
                      <tbody>
                        <For each={page().withdrawals}>
                          {(w) => (
                            <tr
                              class={{
                                "row-danger": w.state === "unknown",
                                "row-warn": w.state === "reserved" || w.state === "sent",
                              }}
                            >
                              <td class="mono nowrap">#{w.id}</td>
                              <td class="nowrap">
                                <a class="mono strong-link" href={boxUserDetailHash(w.userId)}>
                                  User #{w.userId}
                                </a>
                              </td>
                              <td>
                                <div class="id-cell">
                                  <span class="mono" title={w.paymentHash}>
                                    {shortenMiddle(w.paymentHash)}
                                  </span>
                                  <CopyButton
                                    value={w.paymentHash}
                                    label={`Copy payment hash for withdrawal ${w.id}`}
                                  />
                                </div>
                              </td>
                              <td class="num">{formatMsatAsSat(w.amountMsat)}</td>
                              <td class="nowrap">
                                <span class={["status-pill", boxWithdrawalStateTone(w.state)]}>
                                  {w.state}
                                </span>
                              </td>
                              <td class="mono nowrap">
                                {w.failure ?? <span class="muted">—</span>}
                              </td>
                              <td class="mono wrap-cell">
                                {w.lndFailureReason ?? <span class="muted">—</span>}
                              </td>
                              <td class="ts-cell">{formatLocalDateTime(w.expiresAt)}</td>
                              <td class="ts-cell">
                                {w.unknownSince !== null
                                  ? formatLocalDateTime(w.unknownSince)
                                  : "—"}
                              </td>
                              <td class="ts-cell">{formatLocalDateTime(w.createdAt)}</td>
                              <td class="nowrap">
                                <Show
                                  when={getBoxWithdrawalFailEligibility(w).offered}
                                  fallback={<span class="muted">—</span>}
                                >
                                  <button
                                    type="button"
                                    class="btn btn-danger btn-xs"
                                    disabled={formState() !== null || unknownLocked()}
                                    data-open-action={`box-fail-withdrawal-${w.id}`}
                                    onClick={() => openFailForm(w)}
                                  >
                                    Record as failed…
                                  </button>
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
                      href={boxWithdrawalsHash({ state: props.state, userId: props.userId })}
                    >
                      Newest
                    </a>
                  </Show>
                  <Show when={page().nextBeforeId}>
                    {(nextId) => (
                      <a
                        class="btn btn-sm"
                        href={boxWithdrawalsHash({
                          state: props.state,
                          userId: props.userId,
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
