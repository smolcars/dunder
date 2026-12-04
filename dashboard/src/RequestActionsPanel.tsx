import { For, Show, createEffect, createMemo, createSignal, onSettled } from "solid-js";

import { getRequestActionsAvailability } from "./actionRules.ts";
import {
  formatInteger,
  formatMsatAsSat,
  formatSat,
  parseSatToMsat,
} from "./amounts.ts";
import {
  type AdminIdentity,
  type CancelSettlingResponse,
  type RefundRequestResponse,
  type RequestDetailResponse,
  type RequestState,
  type ReturnToSettledResponse,
  cancelSettlingRequest,
  refundRequest,
  returnRequestToSettled,
} from "./api.ts";
import { requestStateTone } from "./badges.ts";
import type { ReceivedStatement } from "./received.ts";
import { SubmissionTracker } from "./submissionToken.ts";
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

export interface RequestActionsPanelProps {
  readonly detail: RequestDetailResponse;
  readonly receivedSummary: ReceivedStatement;
  readonly actingAdmin: AdminIdentity;
  readonly unknownLocked: boolean;
  readonly loading: boolean;
  readonly onActingAdminMismatch: () => void;
  readonly onSendingChange?: (sending: boolean) => void;
  readonly onOutcome: (notice: PageWriteNotice) => void;
  readonly onReload: () => void;
}

type RequestActionKind = "refund" | "return-to-settled" | "cancel-settling";

interface RequestActionDraft {
  readonly kind: RequestActionKind;
  readonly openedRequestState: RequestState;
  readonly amountSatInput: string;
  readonly note: string;
}

type RequestActionPayload =
  | {
      readonly kind: "refund";
      readonly requestId: number;
      readonly amountMsat: number;
      readonly note: string;
      readonly actingAdmin: AdminIdentity;
    }
  | {
      readonly kind: "return-to-settled";
      readonly requestId: number;
      readonly note: string;
      readonly actingAdmin: AdminIdentity;
    }
  | {
      readonly kind: "cancel-settling";
      readonly requestId: number;
      readonly note: string;
      readonly actingAdmin: AdminIdentity;
    };

type RequestActionResult =
  | RefundRequestResponse
  | ReturnToSettledResponse
  | CancelSettlingResponse;

type RequestActionFormState = WriteFormState<
  RequestActionDraft,
  RequestActionPayload,
  RequestActionResult
>;

export function RequestActionsPanel(props: RequestActionsPanelProps) {
  let activeRequestId: number | null = null;
  let currentForm: RequestActionFormState | null = null;

  const confirmDelay = createConfirmDelay();
  const submissions = new SubmissionTracker();

  const [formState, setFormStateSignal] = createSignal<RequestActionFormState | null>(null);
  const [amountError, setAmountError] = createSignal<string | null>(null);
  const [noteError, setNoteError] = createSignal<string | null>(null);

  const setForm = (next: RequestActionFormState | null): void => {
    currentForm = next;
    setFormStateSignal(next);
    props.onSendingChange?.(next?.phase === "sending");
  };

  onSettled(() => () => {
    confirmDelay.dispose();
    submissions.dispose();
    props.onSendingChange?.(false);
  });

  // Throw away any open form immediately when switching to another request id, and close an
  // open form with a notice when a reload of the same request changes its state or makes the
  // action no longer offered.
  createEffect(
    () => props.detail,
    (detail) => {
      const id = detail.request.id;
      if (activeRequestId !== null && id !== activeRequestId) {
        submissions.invalidate();
        confirmDelay.clear();
        setAmountError(null);
        setNoteError(null);
        setForm(null);
        activeRequestId = id;
        return;
      }
      activeRequestId = id;

      if (
        currentForm !== null &&
        (currentForm.phase === "editing" ||
          currentForm.phase === "refused" ||
          currentForm.phase === "reviewing")
      ) {
        const { kind, openedRequestState } = currentForm.draft;
        const avail = getRequestActionsAvailability(detail);
        const stillOffered =
          kind === "refund"
            ? avail.refund?.offered === true
            : kind === "return-to-settled"
              ? avail.returnToSettled?.offered === true
              : avail.cancelSettling?.offered === true;
        if (detail.request.state !== openedRequestState || !stillOffered) {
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
          props.onOutcome({
            kind: "closed",
            badge: "Form closed",
            subject: `Request #${id}`,
            summary:
              "The request changed while the form was open. The form was closed and nothing more was sent.",
            detail: duplicateDetail,
          });
        } else if (currentForm.phase === "reviewing") {
          // A reload finished while the review step remained open: restart the 600 ms delay.
          confirmDelay.start();
        }
      }
    },
  );

  const availability = createMemo(() => getRequestActionsAvailability(props.detail));

  const openAction = (kind: RequestActionKind): void => {
    if (props.unknownLocked) {
      return;
    }
    submissions.invalidate();
    confirmDelay.clear();
    setAmountError(null);
    setNoteError(null);
    setForm(
      createEditingState<RequestActionDraft>({
        kind,
        openedRequestState: props.detail.request.state,
        amountSatInput: "",
        note: "",
      }),
    );
  };

  const closeAction = (): void => {
    if (currentForm?.phase === "sending") {
      return;
    }
    submissions.invalidate();
    confirmDelay.clear();
    setAmountError(null);
    setNoteError(null);
    setForm(null);
  };

  const handleAmountInput = (value: string): void => {
    if (currentForm === null) {
      return;
    }
    setAmountError(null);
    if (currentForm.phase === "editing" || currentForm.phase === "refused") {
      setForm(updateDraft(currentForm, { ...currentForm.draft, amountSatInput: value }));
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

  const refundAmountLive = createMemo(() => {
    const f = formState();
    if (f === null || (f.phase !== "editing" && f.phase !== "refused")) {
      return null;
    }
    if (f.draft.kind !== "refund") {
      return null;
    }
    const raw = f.draft.amountSatInput;
    if (raw.trim().length === 0) {
      return null;
    }
    const parsed = parseSatToMsat(raw);
    if (!parsed.ok) {
      return { ok: false as const, error: parsed.error };
    }
    const receivedMsat = props.detail.receivedMsat;
    if (Number.isSafeInteger(receivedMsat) && parsed.msat > receivedMsat) {
      return {
        ok: false as const,
        msat: parsed.msat,
        error: `Amount (${formatMsatAsSat(parsed.msat)}) exceeds recorded settled amount (${formatMsatAsSat(receivedMsat)}).`,
      };
    }
    return { ok: true as const, msat: parsed.msat };
  });

  const handleReview = (): void => {
    if (
      currentForm === null ||
      (currentForm.phase !== "editing" && currentForm.phase !== "refused")
    ) {
      return;
    }
    const draft = currentForm.draft;
    let hasError = false;
    let parsedAmountMsat = 0;

    if (draft.kind === "refund") {
      const parsed = parseSatToMsat(draft.amountSatInput);
      if (!parsed.ok) {
        setAmountError(parsed.error);
        hasError = true;
      } else if (
        Number.isSafeInteger(props.detail.receivedMsat) &&
        parsed.msat > props.detail.receivedMsat
      ) {
        setAmountError(
          `Amount (${formatMsatAsSat(parsed.msat)}) exceeds recorded settled amount (${formatMsatAsSat(props.detail.receivedMsat)}).`,
        );
        hasError = true;
      } else {
        setAmountError(null);
        parsedAmountMsat = parsed.msat;
      }
    }

    const noteCheck = validateRequiredNote(draft.note);
    if (!noteCheck.ok) {
      setNoteError(noteCheck.error);
      hasError = true;
    } else {
      setNoteError(null);
    }

    if (hasError || !noteCheck.ok) {
      return;
    }

    const requestId = props.detail.request.id;
    let payload: RequestActionPayload;
    if (draft.kind === "refund") {
      payload = {
        kind: "refund",
        requestId,
        amountMsat: parsedAmountMsat,
        note: noteCheck.value,
        actingAdmin: props.actingAdmin,
      };
    } else if (draft.kind === "return-to-settled") {
      payload = {
        kind: "return-to-settled",
        requestId,
        note: noteCheck.value,
        actingAdmin: props.actingAdmin,
      };
    } else {
      payload = {
        kind: "cancel-settling",
        requestId,
        note: noteCheck.value,
        actingAdmin: props.actingAdmin,
      };
    }

    confirmDelay.start();
    setForm(enterReview(currentForm, payload));
  };

  const handleConfirmSend = async (event: MouseEvent): Promise<void> => {
    if (currentForm === null || props.loading) {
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
    const submittedRequestId = payload.requestId;

    let outcome;
    if (payload.kind === "refund") {
      outcome = await refundRequest(
        submittedRequestId,
        payload.amountMsat,
        payload.note,
        payload.actingAdmin.pubkey,
      );
    } else if (payload.kind === "return-to-settled") {
      outcome = await returnRequestToSettled(
        submittedRequestId,
        payload.note,
        payload.actingAdmin.pubkey,
      );
    } else {
      outcome = await cancelSettlingRequest(
        submittedRequestId,
        payload.note,
        payload.actingAdmin.pubkey,
      );
    }

    if (!submissions.isCurrent(token) || activeRequestId !== submittedRequestId) {
      return;
    }
    if (outcome.kind === "unauthorized") {
      return;
    }
    if (outcome.kind === "done") {
      finishSendDone(currentForm!, outcome.data);
      setForm(null);
      if (payload.kind === "refund") {
        props.onOutcome({
          kind: "done",
          badge: "Recorded",
          subject: `Request #${submittedRequestId}`,
          summary: `Refund of ${formatMsatAsSat(payload.amountMsat)} (${formatInteger(payload.amountMsat)} msat) recorded. Request is now refunded.`,
          actionId: outcome.data.action.id,
          detail:
            payload.amountMsat > 0
              ? "Dunder did not pay anything. Send the refund back by hand now."
              : "Closed with 0 sat refunded.",
        });
      } else if (payload.kind === "return-to-settled") {
        props.onOutcome({
          kind: "done",
          badge: "Recorded",
          subject: `Request #${submittedRequestId}`,
          summary:
            "Returned from review to settled. The request is released for payout; Dunder will open the channel when the channel worker next runs and its guards allow it (not while channel opening is paused or disabled in config).",
          actionId: outcome.data.action.id,
        });
      } else {
        props.onOutcome({
          kind: "done",
          badge: "Recorded",
          subject: `Request #${submittedRequestId}`,
          summary: "Settling request cancelled. No channel will be opened for this request.",
          actionId: outcome.data.action.id,
        });
      }
      props.onReload();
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
        props.onReload();
      }
      return;
    }
    // Unknown outcome: close the form, show page-specific notice and lock forms until Load again.
    finishSendUnknown(currentForm!, outcome.message);
    setForm(null);
    props.onOutcome({
      kind: "unknown",
      badge: "Outcome not known",
      subject: `Request #${submittedRequestId}`,
      summary: formatUnknownOutcomeMessage("request"),
    });
    props.onReload();
  };

  const unavailableReasons = createMemo(() => {
    const a = availability();
    const out: string[] = [];
    if (a.refund !== null && !a.refund.offered) {
      out.push(a.refund.reason);
    }
    if (a.returnToSettled !== null && !a.returnToSettled.offered) {
      out.push(a.returnToSettled.reason);
    }
    if (a.cancelSettling !== null && !a.cancelSettling.offered) {
      out.push(a.cancelSettling.reason);
    }
    return out;
  });

  const hasAnyOffered = createMemo(() => {
    const a = availability();
    return (
      a.refund?.offered === true ||
      a.returnToSettled?.offered === true ||
      a.cancelSettling?.offered === true
    );
  });

  return (
    <Show when={availability().hasAnySection || formState() !== null}>
      <section class="panel" aria-labelledby="request-actions-heading">
        <div class="panel-header">
          <h3 id="request-actions-heading" class="panel-title">
            Operator actions
          </h3>
        </div>

        <Show when={formState() === null}>
          <div class="detail-stack">
            <Show when={hasAnyOffered()}>
              <div class="action-trigger-row">
                <Show when={availability().refund?.offered}>
                  <button
                    type="button"
                    class="btn btn-sm"
                    disabled={props.unknownLocked}
                    data-open-action="refund"
                    onClick={() => openAction("refund")}
                  >
                    Record refund…
                  </button>
                </Show>
                <Show when={availability().returnToSettled?.offered}>
                  <button
                    type="button"
                    class="btn btn-sm"
                    disabled={props.unknownLocked}
                    data-open-action="return-to-settled"
                    onClick={() => openAction("return-to-settled")}
                  >
                    Return to settled…
                  </button>
                </Show>
                <Show when={availability().cancelSettling?.offered}>
                  <button
                    type="button"
                    class="btn btn-sm"
                    disabled={props.unknownLocked}
                    data-open-action="cancel-settling"
                    onClick={() => openAction("cancel-settling")}
                  >
                    Cancel settling…
                  </button>
                </Show>
              </div>
            </Show>

            <Show when={unavailableReasons().length > 0}>
              <ul class="action-unavailable-list">
                <For each={unavailableReasons()}>
                  {(reason) => <li>{reason}</li>}
                </For>
              </ul>
            </Show>
          </div>
        </Show>

        <Show when={formState()}>
          {(form) => (
            <div>
              {/* Step 1: Editing / Refused */}
              <Show when={form().phase === "editing" || form().phase === "refused"}>
                {(() => {
                  const draft = () =>
                    (form() as Extract<RequestActionFormState, { phase: "editing" | "refused" }>)
                      .draft;
                  return (
                    <div class="action-card" data-form={draft().kind}>
                      <div class="action-card-header">
                        <h4 class="action-card-title">
                          {draft().kind === "refund"
                            ? `Record manual refund — Request #${props.detail.request.id}`
                            : draft().kind === "return-to-settled"
                              ? `Return to settled — Request #${props.detail.request.id}`
                              : `Cancel settling — Request #${props.detail.request.id}`}
                        </h4>
                        <button type="button" class="btn btn-xs" onClick={closeAction}>
                          Cancel
                        </button>
                      </div>

                      <Show when={draft().kind === "refund"}>
                        <p class="inline-warning-box">
                          Dunder does not pay anything. Record the refund here first, then send
                          the money back by hand.
                        </p>
                        <div class="review-kv">
                          <div>
                            <strong>Recorded as settled:</strong>{" "}
                            {formatMsatAsSat(props.detail.receivedMsat)}{" "}
                            <span class="mono panel-meta">
                              ({formatInteger(props.detail.receivedMsat)} msat)
                            </span>
                          </div>
                          <div class="form-hint">{props.receivedSummary.summary}</div>
                        </div>
                      </Show>

                      <Show when={draft().kind === "return-to-settled"}>
                        <div class="review-kv">
                          <div>
                            <strong>Payment received ({props.receivedSummary.badge}):</strong>{" "}
                            {formatMsatAsSat(props.detail.receivedMsat)}{" "}
                            <span class="mono panel-meta">
                              ({formatInteger(props.detail.receivedMsat)} msat)
                            </span>
                          </div>
                          <div class="form-hint">{props.receivedSummary.summary}</div>
                        </div>
                      </Show>

                      <Show when={form().phase === "refused"}>
                        <RefusalAlert
                          refusal={
                            (form() as Extract<RequestActionFormState, { phase: "refused" }>)
                              .refusal
                          }
                        />
                      </Show>

                      <form
                        class="action-form"
                        onSubmit={(e) => {
                          e.preventDefault();
                          handleReview();
                        }}
                      >
                        <Show when={draft().kind === "refund"}>
                          <div class="form-field">
                            <label class="filter-label" for="refund-amount-sat">
                              Refund amount (satoshi, up to 3 decimal places)
                            </label>
                            <div class="amount-input-row">
                              <input
                                id="refund-amount-sat"
                                type="text"
                                inputmode="decimal"
                                autocomplete="off"
                                spellcheck={false}
                                class="input amount-input"
                                placeholder="e.g. 5000 or 5000.250"
                                value={draft().amountSatInput}
                                aria-invalid={
                                  amountError() !== null ||
                                  (refundAmountLive() !== null && !refundAmountLive()!.ok)
                                    ? "true"
                                    : undefined
                                }
                                onInput={(e) => handleAmountInput(e.currentTarget.value)}
                              />
                              <Show when={refundAmountLive()?.ok}>
                                <span class="amount-preview mono" data-testid="amount-preview">
                                  = {formatMsatAsSat(refundAmountLive()!.msat!)}{" "}
                                  = {formatInteger(refundAmountLive()!.msat!)} msat
                                </span>
                              </Show>
                            </div>
                            <p class="form-hint">
                              Never pre-filled. Enter 0 to close a request for which nothing
                              arrived. Do not use commas or spaces as thousands separators.
                            </p>
                            <Show
                              when={
                                amountError() ??
                                (refundAmountLive() !== null && !refundAmountLive()!.ok
                                  ? refundAmountLive()!.error
                                  : null)
                              }
                            >
                              {(err) => (
                                <p class="field-error" role="alert">
                                  {err()}
                                </p>
                              )}
                            </Show>
                          </div>
                        </Show>

                        <NoteField
                          id={`request-action-note-${draft().kind}`}
                          label="Note (required)"
                          value={draft().note}
                          required={true}
                          placeholder={
                            draft().kind === "refund"
                              ? "What was paid back, where, and a reference (txid or payment hash)"
                              : draft().kind === "return-to-settled"
                                ? "Why it is safe to open the channel (e.g. on-chain claim depth verified)"
                                : "Confirmation that lnd lost the cancelled invoice on the same node"
                          }
                          error={noteError()}
                          disabled={false}
                          onInput={handleNoteInput}
                          onEnter={handleReview}
                        />

                        <div class="form-actions">
                          <button type="button" class="btn btn-sm" onClick={closeAction}>
                            Cancel
                          </button>
                          <button type="submit" class="btn btn-primary btn-sm">
                            {draft().kind === "refund"
                              ? "Review refund…"
                              : draft().kind === "return-to-settled"
                                ? "Review return to settled…"
                                : "Review cancel settling…"}
                          </button>
                        </div>
                      </form>
                    </div>
                  );
                })()}
              </Show>

              {/* Step 2: Review / Sending */}
              <Show when={form().phase === "reviewing" || form().phase === "sending"}>
                {(() => {
                  const payload = () =>
                    (form() as Extract<RequestActionFormState, { phase: "reviewing" | "sending" }>)
                      .payload;
                  const isSending = () => form().phase === "sending";
                  return (
                    <div
                      ref={focusOnMount}
                      tabindex={-1}
                      class="review-box review-box-danger focus-panel"
                      data-review={payload().kind}
                    >
                      <h4 class="review-heading">
                        {payload().kind === "refund"
                          ? `Confirm manual refund for Request #${payload().requestId}`
                          : payload().kind === "return-to-settled"
                            ? `Confirm return of Request #${payload().requestId} to settled`
                            : `Confirm cancellation of settling Request #${payload().requestId}`}
                      </h4>

                      <Show when={payload().kind === "refund"}>
                        <p class="review-consequence">
                          Dunder does not pay anything. Recording this refund closes Request #
                          {payload().requestId} as refunded so no channel can open later; send
                          the money back by hand afterwards. This cannot be undone.
                        </p>
                      </Show>

                      <Show when={payload().kind === "return-to-settled"}>
                        <p class="review-consequence">
                          This releases the request for payout. Dunder will open a channel when
                          the channel worker next runs and its guards allow it (not while channel
                          opening is paused or disabled in config). This cannot be undone.
                        </p>
                        <div class="inline-warning-box">
                          <div>
                            <strong>Payment received ({props.receivedSummary.badge}):</strong>{" "}
                            {props.receivedSummary.summary}
                          </div>
                        </div>
                      </Show>

                      <Show when={payload().kind === "cancel-settling"}>
                        <p class="review-consequence">
                          lnd answering &quot;not found&quot; proves nothing was paid only if
                          Dunder is connected to the lnd node that created the invoice, with that
                          node&apos;s own database. After lnd was restored or replaced, a payment
                          the old node settled would be written off (the wallet&apos;s loss). This
                          cannot be undone.
                        </p>
                      </Show>

                      <dl class="kv-list kv-list-wide review-kv">
                        <dt>Request ID</dt>
                        <dd class="mono">
                          #{payload().requestId} ({props.detail.request.kind})
                        </dd>
                        <dt>Current state</dt>
                        <dd>
                          <span class={["status-pill", requestStateTone(props.detail.request.state)]}>
                            {props.detail.request.state}
                          </span>
                        </dd>
                        <dt>Wallet public key</dt>
                        <dd class="mono">{props.detail.request.pubkey}</dd>
                        <Show when={payload().kind === "refund"}>
                          <dt>Refund amount</dt>
                          <dd>
                            <strong>
                              {formatMsatAsSat(
                                (payload() as Extract<RequestActionPayload, { kind: "refund" }>)
                                  .amountMsat,
                              )}
                            </strong>{" "}
                            <span class="mono panel-meta">
                              (
                              {formatInteger(
                                (payload() as Extract<RequestActionPayload, { kind: "refund" }>)
                                  .amountMsat,
                              )}{" "}
                              msat)
                            </span>
                          </dd>
                          <dt>Recorded as settled</dt>
                          <dd>
                            {formatMsatAsSat(props.detail.receivedMsat)}{" "}
                            <span class="mono panel-meta">
                              ({formatInteger(props.detail.receivedMsat)} msat)
                            </span>
                          </dd>
                        </Show>
                        <Show when={payload().kind === "return-to-settled"}>
                          <dt>Recorded as settled</dt>
                          <dd>
                            {formatMsatAsSat(props.detail.receivedMsat)}{" "}
                            <span class="mono panel-meta">
                              ({formatInteger(props.detail.receivedMsat)} msat)
                            </span>
                          </dd>
                          <dt>Channel / Push</dt>
                          <dd>
                            {formatSat(props.detail.request.capacitySat)} capacity ·{" "}
                            {formatSat(props.detail.request.pushSat)} push
                          </dd>
                        </Show>
                        <Show when={payload().kind === "cancel-settling"}>
                          <dt>Payment hash</dt>
                          <dd class="mono">{props.detail.request.paymentHash}</dd>
                          <dt>Invoice amount</dt>
                          <dd>
                            {formatMsatAsSat(props.detail.request.invoiceAmountMsat)}{" "}
                            <span class="mono panel-meta">
                              ({formatInteger(props.detail.request.invoiceAmountMsat)} msat)
                            </span>
                          </dd>
                        </Show>
                        <dt>Note as stored</dt>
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
                          class="btn btn-sm btn-danger"
                          disabled={isSending() || props.loading || confirmDelay.coolingDown()}
                          data-confirm={payload().kind}
                          onClick={(e) => void handleConfirmSend(e)}
                        >
                          {isSending()
                            ? "Sending…"
                            : payload().kind === "refund"
                              ? `Record refund of ${formatMsatAsSat(
                                  (payload() as Extract<RequestActionPayload, { kind: "refund" }>)
                                    .amountMsat,
                                )}`
                              : payload().kind === "return-to-settled"
                                ? `Return request #${payload().requestId} to settled`
                                : `Cancel settling request #${payload().requestId}`}
                        </button>
                      </div>
                    </div>
                  );
                })()}
              </Show>
            </div>
          )}
        </Show>
      </section>
    </Show>
  );
}
