import { For, Show, createEffect, createMemo, createSignal, onSettled } from "solid-js";

import { formatInteger, formatMsatAsSat, validateCreditAmountMsat } from "./amounts.ts";
import {
  type AdminIdentity,
  BOX_PAYMENT_STATES,
  type BoxPayment,
  type BoxPaymentState,
  type BoxPaymentsListResponse,
  type CreditBoxPaymentResponse,
  creditBoxPayment,
  getBoxPayments,
} from "./api.ts";
import { boxPaymentStateTone, htlcOffchainLabel, htlcResolutionTone } from "./badges.ts";
import {
  describeCheckedBoxPaymentState,
  getBoxPaymentCreditEligibility,
  reloadUnknownBoxListRow,
  sumSettledPartsMsat,
} from "./boxRules.ts";
import { describeLoadError, isNotFoundError } from "./loadError.ts";
import {
  boxPaymentsHash,
  boxUserDetailHash,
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

export interface BoxPaymentsViewProps {
  readonly actingAdmin: AdminIdentity;
  readonly unknownOutcomes: UnknownOutcomeStore;
  readonly onLoaded: () => void;
  readonly onActingAdminMismatch: () => void;
  readonly onNotFound?: () => void;
  readonly state: BoxPaymentState | null;
  readonly userId: number | null;
  readonly beforeId: number | null;
}

interface CreditDraft {
  readonly paymentId: number;
  readonly userId: number;
  readonly paymentHash: string;
  readonly invoiceAmountMsat: number;
  readonly settledSumMsat: number;
  readonly amountMsatInput: string;
  readonly note: string;
}

interface CreditPayload {
  readonly paymentId: number;
  readonly userId: number;
  readonly paymentHash: string;
  readonly settledSumMsat: number;
  readonly amountMsat: number;
  readonly note: string;
  readonly actingAdmin: AdminIdentity;
}

type CreditFormState = WriteFormState<CreditDraft, CreditPayload, CreditBoxPaymentResponse>;

export function BoxPaymentsView(props: BoxPaymentsViewProps) {
  const [data, setData] = createSignal<BoxPaymentsListResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);

  const [userIdDraft, setUserIdDraft] = createSignal(() =>
    props.userId !== null ? String(props.userId) : "",
  );
  const [userIdError, setUserIdError] = createSignal<string | null>(null);

  const unknownOutcomes = props.unknownOutcomes;
  const initialUnknown = unknownOutcomes.get({ page: "box-payments" });
  let currentForm: CreditFormState | null = null;
  const [formState, setFormStateSignal] = createSignal<CreditFormState | null>(null);
  const [amountError, setAmountError] = createSignal<string | null>(null);
  const [noteError, setNoteError] = createSignal<string | null>(null);
  const [writeNotice, setWriteNotice] = createSignal<PageWriteNotice | null>(initialUnknown);
  const [unknownLocked, setUnknownLocked] = createSignal(initialUnknown !== null);
  const [reloadingAfterUnknown, setReloadingAfterUnknown] = createSignal(false);

  const guard = new RequestGuard();
  const unknownCheckGuard = new RequestGuard();
  const confirmDelay = createConfirmDelay();
  const submissions = new SubmissionTracker();
  let lastLoadedKey: string | null = null;

  const setForm = (next: CreditFormState | null): void => {
    currentForm = next;
    setFormStateSignal(next);
  };

  onSettled(() => () => {
    guard.dispose();
    unknownCheckGuard.dispose();
    confirmDelay.dispose();
    submissions.dispose();
  });

  const closeFormSilently = (): void => {
    if (currentForm?.phase === "sending") {
      return;
    }
    submissions.invalidate();
    confirmDelay.clear();
    setAmountError(null);
    setNoteError(null);
    setForm(null);
  };

  const runLoad = async (
    key: string,
    state: BoxPaymentState | null,
    userId: number | null,
    beforeId: number | null,
  ): Promise<void> => {
    const { stamp, signal } = guard.begin(key);
    const keyChanged = key !== lastLoadedKey;
    if (keyChanged) {
      setData(null);
      setLoadedAt(null);
      closeFormSilently();
    }
    setError(null);
    setLoading(true);

    try {
      const resp = await getBoxPayments({ state, userId, beforeId }, signal);
      if (!guard.isCurrent(stamp)) {
        return;
      }
      lastLoadedKey = key;
      props.onLoaded();
      setData(resp);
      setError(null);
      setLoadedAt(formatClockTime(new Date()));
      setLoading(false);

      // If a credit form is open for a payment on this page, verify it is still eligible.
      if (
        currentForm !== null &&
        (currentForm.phase === "editing" ||
          currentForm.phase === "refused" ||
          currentForm.phase === "reviewing")
      ) {
        const targetId = currentForm.draft.paymentId;
        const fresh = resp.payments.find((p) => p.id === targetId);
        const elig = fresh !== undefined ? getBoxPaymentCreditEligibility(fresh) : null;
        if (
          fresh === undefined ||
          elig === null ||
          !elig.offered ||
          elig.settledSumMsat !== currentForm.draft.settledSumMsat
        ) {
          const duplicateDetail =
            currentForm.phase === "refused" &&
            refusalMayFollowRecordedCopy(currentForm.refusal)
              ? `Previous send was refused (${currentForm.refusal.code}). ${POSSIBLE_DUPLICATE_SEND_NOTE}`
              : null;
          submissions.invalidate();
          confirmDelay.clear();
          setAmountError(null);
          setNoteError(null);
          setForm(null);
          setWriteNotice({
            kind: "closed",
            badge: "Form closed",
            subject: `Payment #${targetId}`,
            summary:
              "This payment changed while the credit form was open. The form was closed and nothing more was sent.",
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
      if (isNotFoundError(err)) {
        props.onNotFound?.();
      }
      const message = describeLoadError(err, "Failed to load Lightning Box payments from Dunder.");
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
      const key = `box-payments:${params.state ?? ""}|${params.userId ?? ""}|${params.beforeId ?? ""}`;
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
    const nextState: BoxPaymentState | null =
      nextRaw === "" ? null : (nextRaw as BoxPaymentState);
    setUserIdError(null);
    navigate(boxPaymentsHash({ state: nextState, userId: props.userId, beforeId: null }));
  };

  const handleFilterSubmit = (ev: Event): void => {
    ev.preventDefault();
    const trimmed = userIdDraft().trim();
    if (trimmed === "") {
      setUserIdError(null);
      navigate(boxPaymentsHash({ state: props.state, userId: null, beforeId: null }));
      return;
    }
    const parsed = parsePositiveSafeInt(trimmed);
    if (parsed === null) {
      setUserIdError("User ID must be a positive integer.");
      return;
    }
    setUserIdError(null);
    navigate(boxPaymentsHash({ state: props.state, userId: parsed, beforeId: null }));
  };

  const handleClearFilters = (): void => {
    setUserIdDraft("");
    setUserIdError(null);
    navigate(boxPaymentsHash({}));
  };

  const openCreditForm = (payment: BoxPayment): void => {
    if (unknownLocked()) {
      return;
    }
    const elig = getBoxPaymentCreditEligibility(payment);
    if (!elig.offered) {
      return;
    }
    submissions.invalidate();
    confirmDelay.clear();
    setAmountError(null);
    setNoteError(null);
    setForm(
      createEditingState<CreditDraft>({
        paymentId: payment.id,
        userId: payment.userId,
        paymentHash: payment.paymentHash,
        invoiceAmountMsat: payment.amountMsat,
        settledSumMsat: elig.settledSumMsat,
        amountMsatInput: "",
        note: "",
      }),
    );
  };

  const handleAmountInput = (value: string): void => {
    if (currentForm === null) {
      return;
    }
    setAmountError(null);
    if (currentForm.phase === "editing" || currentForm.phase === "refused") {
      setForm(updateDraft(currentForm, { ...currentForm.draft, amountMsatInput: value }));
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

  const liveAmountPreview = createMemo(() => {
    const f = formState();
    if (f === null || (f.phase !== "editing" && f.phase !== "refused")) {
      return null;
    }
    if (f.draft.amountMsatInput.trim().length === 0) {
      return null;
    }
    return validateCreditAmountMsat(f.draft.amountMsatInput, f.draft.settledSumMsat);
  });

  const handleReviewCredit = (): void => {
    if (
      currentForm === null ||
      (currentForm.phase !== "editing" && currentForm.phase !== "refused")
    ) {
      return;
    }
    const draft = currentForm.draft;
    const amountCheck = validateCreditAmountMsat(draft.amountMsatInput, draft.settledSumMsat);
    const noteCheck = validateRequiredNote(draft.note);

    let hasError = false;
    if (!amountCheck.ok) {
      setAmountError(amountCheck.error);
      hasError = true;
    } else {
      setAmountError(null);
    }
    if (!noteCheck.ok) {
      setNoteError(noteCheck.error);
      hasError = true;
    } else {
      setNoteError(null);
    }
    if (hasError || !amountCheck.ok || !noteCheck.ok) {
      return;
    }

    confirmDelay.start();
    setForm(
      enterReview(currentForm, {
        paymentId: draft.paymentId,
        userId: draft.userId,
        paymentHash: draft.paymentHash,
        settledSumMsat: draft.settledSumMsat,
        amountMsat: amountCheck.msat,
        note: noteCheck.value,
        actingAdmin: props.actingAdmin,
      }),
    );
  };

  const handleConfirmCredit = async (event: MouseEvent): Promise<void> => {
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

    const outcome = await creditBoxPayment(
      payload.paymentId,
      payload.amountMsat,
      payload.note,
      payload.actingAdmin.pubkey,
      {
        userId: payload.userId,
        paymentHash: payload.paymentHash,
      },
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
        subject: `Payment #${payload.paymentId}`,
        summary: `Credited ${formatMsatAsSat(payload.amountMsat)} (${formatInteger(payload.amountMsat)} msat) to User #${payload.userId}. New balance: ${formatMsatAsSat(outcome.data.balanceMsat)}.`,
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
      if (refusalMayFollowRecordedCopy(outcome) || outcome.code === "PENDING_PAYMENT_PARTS") {
        setReloadTick((n) => n + 1);
      }
      return;
    }

    finishSendUnknown(currentForm!, outcome.message);
    setForm(null);
    const unknownNotice: PendingUnknownOutcome = {
      kind: "unknown",
      badge: "Outcome not known",
      subject: `Credit payment #${payload.paymentId}`,
      summary: formatUnknownOutcomeMessage("box-payments"),
      rowId: payload.paymentId,
    };
    unknownOutcomes.set({ page: "box-payments" }, unknownNotice);
    setUnknownLocked(true);
    setWriteNotice(unknownNotice);
    setReloadTick((n) => n + 1);
  };

  const handleLoadAgainAfterUnknown = (): void => {
    void reloadUnknownBoxListRow({
      page: "box-payments",
      rowLabel: "payment",
      unknownOutcomes,
      guard: unknownCheckGuard,
      fetchRows: async (beforeId, signal) =>
        (await getBoxPayments({ state: null, userId: null, beforeId }, signal)).payments,
      subjectForRow: (row) => `Payment #${row.id}`,
      describeRow: describeCheckedBoxPaymentState,
      onLoaded: props.onLoaded,
      onNotFound: props.onNotFound,
      setReloading: setReloadingAfterUnknown,
      setUnknownLocked,
      setWriteNotice,
      reloadCurrentList: () => setReloadTick((n) => n + 1),
    });
  };

  return (
    <div>
      <div class="toolbar">
        <div>
          <h2 class="page-title">Payments</h2>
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
            onLoadAgain={unknownLocked() ? handleLoadAgainAfterUnknown : undefined}
            loadingAgain={reloadingAfterUnknown()}
          />
        </div>
      </Show>

      {/* Credit payment form */}
      <Show when={formState()}>
        {(form) => (
          <section class="overview-action-wrap" aria-label="Credit custodial payment">
            <Show when={form().phase === "editing" || form().phase === "refused"}>
              {(() => {
                const editing = () =>
                  form() as Extract<CreditFormState, { phase: "editing" | "refused" }>;
                return (
                  <div
                    ref={focusOnMount}
                    tabindex={-1}
                    class="action-card focus-panel"
                    data-form="box-credit-payment"
                  >
                    <div class="action-card-header">
                      <h3 class="action-card-title">
                        Credit payment #{editing().draft.paymentId} (User #{editing().draft.userId})
                      </h3>
                      <button type="button" class="btn btn-xs" onClick={closeFormSilently}>
                        Cancel
                      </button>
                    </div>

                    <p class="form-hint">
                      Invoice amount: <strong>{formatMsatAsSat(editing().draft.invoiceAmountMsat)}</strong>{" "}
                      ({formatInteger(editing().draft.invoiceAmountMsat)} msat). Sum of settled
                      parts: <strong>{formatMsatAsSat(editing().draft.settledSumMsat)}</strong>{" "}
                      ({formatInteger(editing().draft.settledSumMsat)} msat). Enter an integer in
                      millisatoshi between 0 and {formatInteger(editing().draft.settledSumMsat)}.
                    </p>

                    <Show when={form().phase === "refused"}>
                      <RefusalAlert
                        refusal={
                          (form() as Extract<CreditFormState, { phase: "refused" }>).refusal
                        }
                      />
                    </Show>

                    <form
                      class="action-form"
                      onSubmit={(e) => {
                        e.preventDefault();
                        handleReviewCredit();
                      }}
                    >
                      <div class="form-field">
                        <label class="filter-label" for="box-credit-amount-msat">
                          Credit amount (millisatoshi)
                        </label>
                        <div class="amount-input-row">
                          <input
                            id="box-credit-amount-msat"
                            type="text"
                            inputmode="numeric"
                            class="input amount-input"
                            placeholder={`0 to ${editing().draft.settledSumMsat}`}
                            value={editing().draft.amountMsatInput}
                            aria-invalid={amountError() !== null ? "true" : undefined}
                            onInput={(e) => handleAmountInput(e.currentTarget.value)}
                          />
                          <button
                            type="button"
                            class="btn btn-sm"
                            onClick={() =>
                              handleAmountInput(String(editing().draft.settledSumMsat))
                            }
                          >
                            Fill settled sum ({formatInteger(editing().draft.settledSumMsat)} msat)
                          </button>
                          <Show when={liveAmountPreview()}>
                            {(preview) => (
                              <Show
                                when={preview().ok}
                                fallback={
                                  <span class="field-error">
                                    {(preview() as { readonly ok: false; readonly error: string }).error}
                                  </span>
                                }
                              >
                                <span class="amount-preview">
                                  ={" "}
                                  {formatMsatAsSat(
                                    (preview() as { readonly ok: true; readonly msat: number }).msat,
                                  )}
                                </span>
                              </Show>
                            )}
                          </Show>
                        </div>
                        <Show when={amountError()}>
                          {(err) => (
                            <p class="field-error" role="alert">
                              {err()}
                            </p>
                          )}
                        </Show>
                      </div>

                      <NoteField
                        id="box-credit-note"
                        label="Note (required)"
                        value={editing().draft.note}
                        required={true}
                        placeholder="Why this amount is being credited (e.g. on-chain claim depth and sweep fee)"
                        error={noteError()}
                        disabled={false}
                        onInput={handleNoteInput}
                        onEnter={handleReviewCredit}
                      />

                      <div class="form-actions">
                        <button type="button" class="btn btn-sm" onClick={closeFormSilently}>
                          Cancel
                        </button>
                        <button type="submit" class="btn btn-primary btn-sm">
                          Review credit…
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
                  (form() as Extract<CreditFormState, { phase: "reviewing" | "sending" }>).payload;
                const isSending = () => form().phase === "sending";
                return (
                  <div
                    ref={focusOnMount}
                    tabindex={-1}
                    class="review-box review-box-danger focus-panel"
                    data-review="box-credit-payment"
                  >
                    <h3 class="review-heading">
                      Confirm credit for payment #{payload().paymentId}
                    </h3>
                    <p class="review-consequence">
                      This will credit{" "}
                      <strong>
                        {formatMsatAsSat(payload().amountMsat)} (
                        {formatInteger(payload().amountMsat)} msat)
                      </strong>{" "}
                      to <strong>User #{payload().userId}</strong> and mark payment #
                      {payload().paymentId} as credited. The user can withdraw this amount
                      immediately. This cannot be undone.
                    </p>

                    <dl class="kv-list review-kv">
                      <dt>Payment</dt>
                      <dd class="mono">#{payload().paymentId}</dd>
                      <dt>User</dt>
                      <dd class="mono">
                        <a href={boxUserDetailHash(payload().userId)}>User #{payload().userId}</a>
                      </dd>
                      <dt>Payment hash</dt>
                      <dd class="mono">{payload().paymentHash}</dd>
                      <dt>Credit amount</dt>
                      <dd>
                        <strong>{formatMsatAsSat(payload().amountMsat)}</strong>{" "}
                        <span class="mono panel-meta">
                          ({formatInteger(payload().amountMsat)} msat)
                        </span>
                      </dd>
                      <dt>Settled parts sum</dt>
                      <dd class="mono">
                        {formatMsatAsSat(payload().settledSumMsat)} (
                        {formatInteger(payload().settledSumMsat)} msat)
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
                        data-confirm="box-credit-payment"
                        onClick={(e) => void handleConfirmCredit(e)}
                      >
                        {isSending() ? "Sending…" : "Credit payment"}
                      </button>
                    </div>
                  </div>
                );
              })()}
            </Show>
          </section>
        )}
      </Show>

      <section class="panel filter-panel" aria-label="Filter Lightning Box payments">
        <form class="filter-bar" onSubmit={handleFilterSubmit}>
          <label class="filter-field">
            <span class="filter-label">State</span>
            <select
              class="input"
              value={props.state ?? ""}
              onChange={(e) => handleStateChange(e.currentTarget.value)}
            >
              <option value="">All states</option>
              <For each={BOX_PAYMENT_STATES}>{(st) => <option value={st}>{st}</option>}</For>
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
            Showing older page (payment id &lt; {props.beforeId}).{" "}
            <a href={boxPaymentsHash({ state: props.state, userId: props.userId })}>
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
          <Show when={data()} fallback={<p class="muted">Loading payments…</p>}>
            {(page) => (
              <div>
                <Show
                  when={page().payments.length > 0}
                  fallback={<p class="muted">No payments match the current filter.</p>}
                >
                  <div class="table-wrap">
                    <table class="data-table data-table-dense">
                      <thead>
                        <tr>
                          <th>ID</th>
                          <th>User</th>
                          <th class="num">Amount</th>
                          <th class="num">Credited</th>
                          <th>State</th>
                          <th>Created</th>
                          <th>Updated</th>
                          <th>Action</th>
                        </tr>
                      </thead>
                      <tbody>
                        <For each={page().payments}>
                          {(payment) => {
                            const creditElig = () => getBoxPaymentCreditEligibility(payment);
                            const showParts = () =>
                              (payment.state === "settled" || payment.state === "review") &&
                              payment.parts !== null;
                            const settledSum = () =>
                              payment.parts !== null ? sumSettledPartsMsat(payment.parts) : null;
                            return (
                              <>
                                <tr
                                  class={{
                                    "row-danger": payment.state === "review",
                                    "row-warn": payment.state === "settled",
                                  }}
                                >
                                  <td class="mono nowrap">#{payment.id}</td>
                                  <td class="nowrap">
                                    <a
                                      class="mono strong-link"
                                      href={boxUserDetailHash(payment.userId)}
                                    >
                                      User #{payment.userId}
                                    </a>
                                  </td>
                                  <td class="num">{formatMsatAsSat(payment.amountMsat)}</td>
                                  <td class="num">
                                    {payment.creditedMsat !== null
                                      ? formatMsatAsSat(payment.creditedMsat)
                                      : "—"}
                                  </td>
                                  <td class="nowrap">
                                    <span
                                      class={["status-pill", boxPaymentStateTone(payment.state)]}
                                    >
                                      {payment.state}
                                    </span>
                                  </td>
                                  <td class="ts-cell">{formatLocalDateTime(payment.createdAt)}</td>
                                  <td class="ts-cell">{formatLocalDateTime(payment.updatedAt)}</td>
                                  <td class="nowrap">
                                    <Show
                                      when={creditElig().offered}
                                      fallback={
                                        <Show
                                          when={
                                            !creditElig().offered &&
                                            (
                                              creditElig() as {
                                                readonly offered: false;
                                                readonly reason: string | null;
                                              }
                                            ).reason !== null
                                          }
                                          fallback={<span class="muted">—</span>}
                                        >
                                          <span class="panel-meta">Pending parts</span>
                                        </Show>
                                      }
                                    >
                                      <button
                                        type="button"
                                        class="btn btn-primary btn-xs"
                                        disabled={formState() !== null || unknownLocked()}
                                        data-open-action={`box-credit-${payment.id}`}
                                        onClick={() => openCreditForm(payment)}
                                      >
                                        Credit…
                                      </button>
                                    </Show>
                                  </td>
                                </tr>

                                <Show when={showParts()}>
                                  <tr class="parts-subrow">
                                    <td colspan={8}>
                                      <div class="parts-subpanel">
                                        <div class="parts-subpanel-header">
                                          <strong>
                                            Payment #{payment.id} HTLC parts (
                                            {payment.parts!.length})
                                          </strong>
                                          <Show when={settledSum() !== null}>
                                            <span class="panel-meta">
                                              Sum of settled parts:{" "}
                                              <strong>{formatMsatAsSat(settledSum()!)}</strong> (
                                              <span class="mono">
                                                {formatInteger(settledSum()!)} msat
                                              </span>
                                              )
                                            </span>
                                          </Show>
                                        </div>
                                        <Show
                                          when={payment.parts!.length > 0}
                                          fallback={
                                            <p class="panel-meta">No HTLC parts recorded.</p>
                                          }
                                        >
                                          <table class="data-table data-table-dense">
                                            <thead>
                                              <tr>
                                                <th>Channel ID</th>
                                                <th>HTLC index</th>
                                                <th class="num">Amount</th>
                                                <th>Resolution</th>
                                                <th>Off-chain</th>
                                              </tr>
                                            </thead>
                                            <tbody>
                                              <For each={payment.parts!}>
                                                {(part) => (
                                                  <tr
                                                    class={{
                                                      "row-danger": part.resolution === "failed",
                                                      "row-warn":
                                                        part.resolution === "settled" &&
                                                        part.offchain === false,
                                                    }}
                                                  >
                                                    <td class="mono nowrap">{part.chanId}</td>
                                                    <td class="mono nowrap">{part.htlcIndex}</td>
                                                    <td class="num">
                                                      {formatMsatAsSat(part.amountMsat)}{" "}
                                                      <span class="panel-meta mono">
                                                        ({formatInteger(part.amountMsat)} msat)
                                                      </span>
                                                    </td>
                                                    <td class="nowrap">
                                                      <span
                                                        class={[
                                                          "status-pill",
                                                          htlcResolutionTone(
                                                            part.resolution,
                                                            part.offchain,
                                                          ),
                                                        ]}
                                                      >
                                                        {part.resolution}
                                                      </span>
                                                    </td>
                                                    <td class="nowrap">
                                                      {htlcOffchainLabel(part.offchain)}
                                                    </td>
                                                  </tr>
                                                )}
                                              </For>
                                            </tbody>
                                          </table>
                                        </Show>
                                      </div>
                                    </td>
                                  </tr>
                                </Show>
                              </>
                            );
                          }}
                        </For>
                      </tbody>
                    </table>
                  </div>
                </Show>

                <div class="pager">
                  <Show when={props.beforeId !== null}>
                    <a
                      class="btn btn-sm"
                      href={boxPaymentsHash({ state: props.state, userId: props.userId })}
                    >
                      Newest
                    </a>
                  </Show>
                  <Show when={page().nextBeforeId}>
                    {(nextId) => (
                      <a
                        class="btn btn-sm"
                        href={boxPaymentsHash({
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
