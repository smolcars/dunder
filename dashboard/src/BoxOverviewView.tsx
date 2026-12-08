import { For, Show, createMemo, createSignal, onSettled } from "solid-js";

import { formatInteger, formatMsatAsSat } from "./amounts.ts";
import {
  type AdminIdentity,
  ApiError,
  type BoxOverviewEnabledResponse,
  type BoxOverviewPayments,
  type BoxOverviewResponse,
  type BoxOverviewWithdrawals,
  type SessionResponse,
  type SetBoxPausedResponse,
  type SetBoxWithdrawalsPausedResponse,
  classifyApiError,
  getBoxOverview,
  getSession,
  setBoxPaused,
  setBoxWithdrawalsPaused,
} from "./api.ts";
import {
  type ClockReading,
  REFRESH_INTERVAL_MS,
  decideAutoRefresh,
  readClocks,
  windowPassed,
} from "./refresh.ts";
import { boxPaymentsHash, boxUsersHash, boxWithdrawalsHash } from "./router.ts";
import { SubmissionTracker } from "./submissionToken.ts";
import { formatClockTime } from "./time.ts";
import type { PendingUnknownOutcome, UnknownOutcomeStore } from "./unknownOutcomes.ts";
import { validateOptionalNote } from "./validation.ts";
import {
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

export interface BoxOverviewViewProps {
  readonly actingAdmin: AdminIdentity;
  readonly unknownOutcomes: UnknownOutcomeStore;
  readonly onSessionUpdated: (session: SessionResponse) => void;
  readonly onActingAdminMismatch: () => void;
  readonly onOverviewLoaded?: (overview: BoxOverviewResponse) => void;
}

type BoxSwitchKind = "box" | "withdrawals";

interface BoxSwitchDraft {
  readonly kind: BoxSwitchKind;
  readonly paused: boolean;
  readonly note: string;
}

interface BoxSwitchPayload {
  readonly kind: BoxSwitchKind;
  readonly paused: boolean;
  readonly note: string | null;
  readonly actingAdmin: AdminIdentity;
}

type BoxSwitchResult = SetBoxPausedResponse | SetBoxWithdrawalsPausedResponse;
type BoxSwitchFormState = WriteFormState<BoxSwitchDraft, BoxSwitchPayload, BoxSwitchResult>;

interface PaymentStateRow {
  readonly key: keyof BoxOverviewPayments;
  readonly label: string;
  readonly note: string;
}

interface WithdrawalStateRow {
  readonly key: keyof BoxOverviewWithdrawals;
  readonly label: string;
  readonly note: string;
}

const PAYMENT_ROWS: readonly PaymentStateRow[] = [
  { key: "unpaid", label: "unpaid", note: "Custodial invoice open, unpaid" },
  { key: "settled", label: "settled", note: "Invoice settled; waiting for parts to be final" },
  { key: "review", label: "review", note: "A part failed or claimed on-chain; admin decides" },
];

const WITHDRAWAL_ROWS: readonly WithdrawalStateRow[] = [
  { key: "reserved", label: "reserved", note: "Queued; not yet sent to lnd" },
  { key: "sent", label: "sent", note: "Sent to lnd; waiting for result" },
  { key: "unknown", label: "unknown", note: "No final answer from lnd; admin may inspect" },
];

export function BoxOverviewView(props: BoxOverviewViewProps) {
  const [overview, setOverview] = createSignal<BoxOverviewResponse | null>(null);
  const [overviewError, setOverviewError] = createSignal<string | null>(null);
  const [rateLimitMessage, setRateLimitMessage] = createSignal<string | null>(null);
  const [refreshing, setRefreshing] = createSignal(false);
  const [pausedByIdle, setPausedByIdle] = createSignal(true);
  const [overviewUpdated, setOverviewUpdated] = createSignal<string | null>(null);

  const unknownOutcomes = props.unknownOutcomes;
  const initialUnknown = unknownOutcomes.get({ page: "box-overview" });
  let currentSwitchForm: BoxSwitchFormState | null = null;
  const [switchForm, setSwitchFormSignal] = createSignal<BoxSwitchFormState | null>(null);
  const [noteError, setNoteError] = createSignal<string | null>(null);
  const [writeNotice, setWriteNotice] = createSignal<PageWriteNotice | null>(initialUnknown);
  const [unknownLocked, setUnknownLocked] = createSignal(initialUnknown !== null);
  const [reloadingAfterUnknown, setReloadingAfterUnknown] = createSignal(false);

  const confirmDelay = createConfirmDelay();
  const submissions = new SubmissionTracker();

  const setSwitchForm = (next: BoxSwitchFormState | null): void => {
    currentSwitchForm = next;
    setSwitchFormSignal(next);
  };

  let lastActivity: ClockReading | null = null;
  let lastLoadStart: ClockReading | null = null;
  let loadSeq = 0;
  let pendingUnknownUnlockSeq: number | null = null;
  let inFlight = false;
  let disposed = false;
  let activeAbort: AbortController | null = null;

  const enabledOverview = createMemo<BoxOverviewEnabledResponse | null>(() => {
    const ov = overview();
    return ov !== null && ov.enabled ? ov : null;
  });

  const loadAll = async (force = false, unlockUnknownOnOk = false): Promise<void> => {
    if (disposed) {
      return;
    }
    if (inFlight && !force) {
      return;
    }
    if (activeAbort !== null) {
      activeAbort.abort();
      activeAbort = null;
    }
    const seq = ++loadSeq;
    if (unlockUnknownOnOk) {
      pendingUnknownUnlockSeq = seq;
      setReloadingAfterUnknown(true);
    }
    inFlight = true;
    lastLoadStart = readClocks();
    setRefreshing(true);

    const controller = new AbortController();
    activeAbort = controller;
    let rateLimitedMsg: string | null = null;

    const isCurrentLoad = (): boolean => !disposed && seq === loadSeq;

    const failure = (reason: unknown, fallback: string): string | null => {
      if (reason instanceof ApiError) {
        const action = classifyApiError(reason);
        if (action.kind === "rate_limited") {
          rateLimitedMsg = action.message;
          return null;
        }
        if (action.kind === "unauthorized") {
          return null;
        }
        return action.message;
      }
      if (reason instanceof DOMException && reason.name === "AbortError") {
        return null;
      }
      return fallback;
    };

    const sessionLoad = getSession(controller.signal).then(
      (session) => {
        if (isCurrentLoad()) {
          props.onSessionUpdated(session);
        }
      },
      (reason: unknown) => {
        failure(reason, "");
      },
    );

    const overviewLoad = getBoxOverview(controller.signal).then(
      (loaded) => {
        if (!isCurrentLoad()) {
          return;
        }
        setOverview(loaded);
        setOverviewError(null);
        setOverviewUpdated(formatClockTime(new Date()));
        props.onOverviewLoaded?.(loaded);
        if (currentSwitchForm?.phase === "reviewing") {
          confirmDelay.start();
        }
        if (pendingUnknownUnlockSeq === seq) {
          pendingUnknownUnlockSeq = null;
          unknownOutcomes.clear({ page: "box-overview" });
          setUnknownLocked(false);
          setReloadingAfterUnknown(false);
        }
      },
      (reason: unknown) => {
        const failed = failure(reason, "Failed to load Lightning Box overview from Dunder.");
        if (isCurrentLoad() && failed !== null) {
          setOverview(null);
          setOverviewError(failed);
        }
        if (isCurrentLoad() && pendingUnknownUnlockSeq === seq) {
          pendingUnknownUnlockSeq = null;
          setReloadingAfterUnknown(false);
        }
      },
    );

    await Promise.all([sessionLoad, overviewLoad]);

    if (!isCurrentLoad()) {
      return;
    }
    inFlight = false;
    setRefreshing(false);
    setRateLimitMessage(rateLimitedMsg);
  };

  const openSwitchForm = (kind: BoxSwitchKind, targetPaused: boolean): void => {
    if (unknownLocked()) {
      return;
    }
    submissions.invalidate();
    confirmDelay.clear();
    setNoteError(null);
    setSwitchForm(createEditingState<BoxSwitchDraft>({ kind, paused: targetPaused, note: "" }));
  };

  const closeSwitchForm = (): void => {
    if (currentSwitchForm?.phase === "sending") {
      return;
    }
    submissions.invalidate();
    confirmDelay.clear();
    setNoteError(null);
    setSwitchForm(null);
  };

  const handleNoteInput = (value: string): void => {
    if (currentSwitchForm === null) {
      return;
    }
    setNoteError(null);
    if (currentSwitchForm.phase === "editing" || currentSwitchForm.phase === "refused") {
      setSwitchForm(
        updateDraft(currentSwitchForm, { ...currentSwitchForm.draft, note: value }),
      );
    }
  };

  const handleReviewSwitch = (): void => {
    if (
      currentSwitchForm === null ||
      (currentSwitchForm.phase !== "editing" && currentSwitchForm.phase !== "refused")
    ) {
      return;
    }
    const checked = validateOptionalNote(currentSwitchForm.draft.note);
    if (!checked.ok) {
      setNoteError(checked.error);
      return;
    }
    setNoteError(null);
    confirmDelay.start();
    setSwitchForm(
      enterReview(currentSwitchForm, {
        kind: currentSwitchForm.draft.kind,
        paused: currentSwitchForm.draft.paused,
        note: checked.value,
        actingAdmin: props.actingAdmin,
      }),
    );
  };

  const handleConfirmSwitch = async (event: MouseEvent): Promise<void> => {
    if (currentSwitchForm === null) {
      return;
    }
    if (!confirmDelay.allowClick(event.detail)) {
      return;
    }
    const started = beginSend(currentSwitchForm);
    if (!started.accepted) {
      return;
    }
    const token = submissions.begin();
    if (token === null) {
      return;
    }
    confirmDelay.clear();
    setSwitchForm(started.nextState);
    const { kind, paused, note, actingAdmin } = started.payload;

    const outcome =
      kind === "box"
        ? await setBoxPaused(paused, note, actingAdmin.pubkey)
        : await setBoxWithdrawalsPaused(paused, note, actingAdmin.pubkey);

    if (!submissions.isCurrent(token)) {
      return;
    }
    if (outcome.kind === "unauthorized") {
      return;
    }
    if (outcome.kind === "done") {
      const doneState = finishSendDone(currentSwitchForm!, outcome.data);
      setSwitchForm(doneState.phase === "done" ? null : doneState);
      if (kind === "box") {
        const data = outcome.data as SetBoxPausedResponse;
        if (!data.changed) {
          setWriteNotice({
            kind: "done",
            badge: "Already so",
            subject: "Lightning Box",
            summary: data.paused
              ? "Lightning Box was already paused; this request changed nothing."
              : "Lightning Box was already active; this request changed nothing.",
          });
        } else {
          setWriteNotice({
            kind: "done",
            badge: "Recorded",
            subject: "Lightning Box",
            summary: data.paused
              ? "Lightning Box paused. Connected wallets have been disconnected and registration, forwarding and LNURL-pay are stopped."
              : "Lightning Box resumed. Wallets can connect and receive payments again.",
            actionId: data.action?.id ?? null,
          });
        }
      } else {
        const data = outcome.data as SetBoxWithdrawalsPausedResponse;
        if (!data.changed) {
          setWriteNotice({
            kind: "done",
            badge: "Already so",
            subject: "Withdrawals",
            summary: data.withdrawalsPaused
              ? "Withdrawals were already paused; this request changed nothing."
              : "Withdrawals runtime pause was already off; this request changed nothing.",
            detail: !data.withdrawalsEnabled
              ? "Withdrawals are disabled in the config file (lightningBox.custodial.withdrawalsEnabled = false)."
              : null,
          });
        } else {
          setWriteNotice({
            kind: "done",
            badge: "Recorded",
            subject: "Withdrawals",
            summary: data.withdrawalsPaused
              ? "Withdrawals paused. New withdrawals are refused; ones already sent are not affected."
              : "Withdrawals runtime pause turned off.",
            actionId: data.action?.id ?? null,
            detail:
              !data.withdrawalsPaused && !data.withdrawalsEnabled
                ? "Withdrawals stay off because the config file disables them (lightningBox.custodial.withdrawalsEnabled = false)."
                : null,
          });
        }
      }
      void loadAll(true);
      return;
    }
    if (outcome.kind === "refused") {
      if (outcome.code === "ACTING_ADMIN_MISMATCH") {
        setSwitchForm(null);
        props.onActingAdminMismatch();
        return;
      }
      setSwitchForm(
        finishSendRefused(currentSwitchForm!, {
          httpStatus: outcome.httpStatus,
          code: outcome.code,
          explanation: outcome.explanation,
          reason: outcome.reason,
        }),
      );
      if (refusalMayFollowRecordedCopy(outcome)) {
        void loadAll(true);
      }
      return;
    }

    finishSendUnknown(currentSwitchForm!, outcome.message);
    setSwitchForm(null);
    const subject =
      kind === "box"
        ? paused
          ? "Pause Lightning Box"
          : "Resume Lightning Box"
        : paused
          ? "Pause withdrawals"
          : "Resume withdrawals";
    const unknownNotice: PendingUnknownOutcome = {
      kind: "unknown",
      badge: "Outcome not known",
      subject,
      summary: formatUnknownOutcomeMessage("box-overview"),
    };
    unknownOutcomes.set({ page: "box-overview" }, unknownNotice);
    setUnknownLocked(true);
    setWriteNotice(unknownNotice);
    void loadAll(true);
  };

  const noteInput = (): boolean => {
    const wasPaused = pausedByIdle();
    lastActivity = readClocks();
    setPausedByIdle(false);
    return wasPaused;
  };

  onSettled(() => {
    void loadAll();

    const handleUserInput = (): void => {
      if (
        noteInput() &&
        (lastLoadStart === null ||
          windowPassed(lastLoadStart, readClocks(), REFRESH_INTERVAL_MS))
      ) {
        void loadAll();
      }
    };

    const handleVisibility = (): void => {
      if (document.visibilityState === "visible") {
        const decision = decideAutoRefresh({
          visible: true,
          now: readClocks(),
          lastActivity,
        });
        if (decision.reason === "idle") {
          setPausedByIdle(true);
        }
      }
    };

    const intervalId = setInterval(() => {
      const ov = overview();
      if (ov !== null && !ov.enabled) {
        return;
      }
      const decision = decideAutoRefresh({
        visible: document.visibilityState === "visible",
        now: readClocks(),
        lastActivity,
      });
      if (decision.shouldRefresh) {
        setPausedByIdle(false);
        void loadAll();
      } else if (decision.reason === "idle") {
        setPausedByIdle(true);
      }
    }, REFRESH_INTERVAL_MS);

    window.addEventListener("pointerdown", handleUserInput, { passive: true });
    window.addEventListener("keydown", handleUserInput);
    window.addEventListener("touchstart", handleUserInput, { passive: true });
    document.addEventListener("visibilitychange", handleVisibility);

    return () => {
      disposed = true;
      confirmDelay.dispose();
      submissions.dispose();
      clearInterval(intervalId);
      if (activeAbort !== null) {
        activeAbort.abort();
        activeAbort = null;
      }
      window.removeEventListener("pointerdown", handleUserInput);
      window.removeEventListener("keydown", handleUserInput);
      window.removeEventListener("touchstart", handleUserInput);
      document.removeEventListener("visibilitychange", handleVisibility);
    };
  });

  const hasAnyWarning = createMemo(() => {
    const ov = enabledOverview();
    if (ov === null) {
      return false;
    }
    if (ov.paused) {
      return true;
    }
    if (ov.custodialEnabled) {
      if (
        ov.payments.review > 0 ||
        ov.withdrawals.unknown > 0 ||
        !ov.withdrawalsEnabled ||
        ov.withdrawalsPaused
      ) {
        return true;
      }
    }
    return false;
  });

  const switchActionTitle = (kind: BoxSwitchKind, paused: boolean): string => {
    if (kind === "box") {
      return paused ? "Pause Lightning Box" : "Resume Lightning Box";
    }
    return paused ? "Pause withdrawals" : "Resume withdrawals";
  };

  const switchConsequence = (kind: BoxSwitchKind, paused: boolean): string => {
    if (kind === "box") {
      return paused
        ? "Pausing Lightning Box disconnects every wallet and stops registration, forwarding and LNURL-pay. Custodial payments already made are still credited, and the pause survives restarts."
        : "Resuming Lightning Box clears the runtime pause so wallets can connect, register addresses, and receive payments again.";
    }
    return paused
      ? "Pausing withdrawals stops new withdrawals and does not affect ones already sent. The pause survives restarts."
      : "Resuming withdrawals clears the runtime pause switch; when withdrawals are enabled in config, new withdrawals will be accepted and the payout worker will resume.";
  };

  return (
    <Show
      when={overview() === null || overview()!.enabled}
      fallback={
        <section class="panel">
          <p class="muted">Lightning Box is turned off in the configuration.</p>
        </section>
      }
    >
      <div>
        <div class="toolbar">
          <h2 class="page-title">Lightning Box</h2>
          <div class="refresh-controls">
            <Show
              when={!pausedByIdle()}
              fallback={
                <span class="refresh-paused" role="status">
                  Auto-refresh paused (no recent input)
                </span>
              }
            >
              <span>Auto-refresh every 15s</span>
            </Show>
            <button
              type="button"
              class="btn btn-sm"
              disabled={refreshing()}
              onClick={() => {
                noteInput();
                void loadAll();
              }}
            >
              {refreshing() ? "Refreshing…" : "Refresh now"}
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
                      noteInput();
                      void loadAll(true, true);
                    }
                  : undefined
              }
              loadingAgain={reloadingAfterUnknown()}
            />
          </div>
        </Show>

        <Show when={switchForm()}>
          {(form) => (
            <section class="overview-action-wrap" aria-label="Lightning Box switch control">
              <Show when={form().phase === "editing" || form().phase === "refused"}>
                {(() => {
                  const editing = () =>
                    form() as Extract<BoxSwitchFormState, { phase: "editing" | "refused" }>;
                  const ov = () => enabledOverview();
                  return (
                    <div class="action-card" data-form={`box-switch-${editing().draft.kind}`}>
                      <div class="action-card-header">
                        <h3 class="action-card-title">
                          {switchActionTitle(editing().draft.kind, editing().draft.paused)}
                        </h3>
                        <button type="button" class="btn btn-xs" onClick={closeSwitchForm}>
                          Cancel
                        </button>
                      </div>

                      <Show
                        when={
                          editing().draft.kind === "withdrawals" &&
                          !editing().draft.paused &&
                          ov() !== null &&
                          !ov()!.withdrawalsEnabled
                        }
                      >
                        <p class="inline-warning-box">
                          Withdrawals are disabled in config
                          (lightningBox.custodial.withdrawalsEnabled = false). Resuming the
                          runtime pause here cannot turn withdrawals on; change the config file
                          and restart Dunder.
                        </p>
                      </Show>

                      <Show when={form().phase === "refused"}>
                        <RefusalAlert
                          refusal={
                            (form() as Extract<BoxSwitchFormState, { phase: "refused" }>).refusal
                          }
                        />
                      </Show>

                      <form
                        class="action-form"
                        onSubmit={(e) => {
                          e.preventDefault();
                          handleReviewSwitch();
                        }}
                      >
                        <NoteField
                          id={`box-switch-${editing().draft.kind}-note`}
                          label="Note (optional)"
                          value={editing().draft.note}
                          required={false}
                          placeholder={
                            editing().draft.paused
                              ? "Optional reason for pausing"
                              : "Optional reason for resuming"
                          }
                          error={noteError()}
                          disabled={false}
                          onInput={handleNoteInput}
                          onEnter={handleReviewSwitch}
                        />
                        <div class="form-actions">
                          <button type="button" class="btn btn-sm" onClick={closeSwitchForm}>
                            Cancel
                          </button>
                          <button type="submit" class="btn btn-primary btn-sm">
                            {editing().draft.paused ? "Review pause…" : "Review resume…"}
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
                    (form() as Extract<BoxSwitchFormState, { phase: "reviewing" | "sending" }>)
                      .payload;
                  const isSending = () => form().phase === "sending";
                  const ov = () => enabledOverview();
                  return (
                    <div
                      ref={focusOnMount}
                      tabindex={-1}
                      class={[
                        "review-box",
                        "focus-panel",
                        { "review-box-danger": payload().paused },
                      ]}
                      data-review={`box-switch-${payload().kind}`}
                    >
                      <h3 class="review-heading">
                        Confirm {switchActionTitle(payload().kind, payload().paused).toLowerCase()}
                      </h3>

                      <p
                        class={[
                          "review-consequence",
                          { "review-consequence-warn": !payload().paused },
                        ]}
                      >
                        {switchConsequence(payload().kind, payload().paused)}
                      </p>

                      <Show
                        when={
                          payload().kind === "withdrawals" &&
                          !payload().paused &&
                          ov() !== null &&
                          !ov()!.withdrawalsEnabled
                        }
                      >
                        <p class="inline-warning-box">
                          Withdrawals are disabled in config
                          (lightningBox.custodial.withdrawalsEnabled = false). Resuming here
                          cannot turn them on until the config is changed and Dunder is
                          restarted.
                        </p>
                      </Show>

                      <dl class="kv-list review-kv">
                        <dt>Target</dt>
                        <dd>
                          {payload().kind === "box"
                            ? "Runtime Lightning Box pause switch"
                            : "Runtime Lightning Box withdrawals pause switch"}
                        </dd>
                        <dt>New setting</dt>
                        <dd class="mono">
                          {payload().paused ? "paused = true (pause)" : "paused = false (resume)"}
                        </dd>
                        <dt>Note</dt>
                        <dd class="wrap-text">
                          {payload().note !== null ? (
                            payload().note
                          ) : (
                            <span class="muted">(none)</span>
                          )}
                        </dd>
                      </dl>

                      <ActingAdminLine admin={payload().actingAdmin} />

                      <div class="form-actions">
                        <button
                          type="button"
                          class="btn btn-sm"
                          disabled={isSending()}
                          onClick={() => {
                            if (currentSwitchForm !== null) {
                              confirmDelay.clear();
                              setSwitchForm(backToEditing(currentSwitchForm));
                            }
                          }}
                        >
                          Back to edit
                        </button>
                        <button
                          type="button"
                          class={[
                            "btn",
                            "btn-sm",
                            payload().paused ? "btn-danger" : "btn-primary",
                          ]}
                          disabled={isSending() || confirmDelay.coolingDown()}
                          data-confirm={`box-switch-${payload().kind}`}
                          onClick={(e) => void handleConfirmSwitch(e)}
                        >
                          {isSending()
                            ? "Sending…"
                            : switchActionTitle(payload().kind, payload().paused)}
                        </button>
                      </div>
                    </div>
                  );
                })()}
              </Show>
            </section>
          )}
        </Show>

        <Show when={rateLimitMessage()}>
          {(msg) => (
            <div class="warnings-stack">
              <div class="alert alert-warn" role="alert">
                <span class="badge">Rate limit</span>
                <span class="alert-body">{msg()}</span>
              </div>
            </div>
          )}
        </Show>

        <Show when={overviewError()}>
          {(msg) => (
            <div class="warnings-stack">
              <div class="alert alert-danger" role="alert">
                <span class="badge">Overview error</span>
                <span class="alert-body">{msg()}</span>
              </div>
            </div>
          )}
        </Show>

        <Show when={hasAnyWarning()}>
          <section class="warnings-stack" aria-label="Lightning Box warnings">
            <Show
              when={
                enabledOverview() !== null &&
                enabledOverview()!.custodialEnabled &&
                enabledOverview()!.payments.review > 0
              }
            >
              <div class="alert alert-danger" role="alert">
                <span class="badge">Review needed</span>
                <span class="alert-body">
                  <span class="alert-title">
                    {formatInteger(enabledOverview()!.payments.review)}{" "}
                    {enabledOverview()!.payments.review === 1 ? "payment" : "payments"} in review
                  </span>{" "}
                  — a payment part failed or was claimed on-chain; an admin must decide the
                  credit amount.{" "}
                  <a class="alert-link" href={boxPaymentsHash({ state: "review" })}>
                    View payments in review →
                  </a>
                </span>
              </div>
            </Show>

            <Show
              when={
                enabledOverview() !== null &&
                enabledOverview()!.custodialEnabled &&
                enabledOverview()!.withdrawals.unknown > 0
              }
            >
              <div class="alert alert-danger" role="alert">
                <span class="badge">Unknown withdrawal</span>
                <span class="alert-body">
                  <span class="alert-title">
                    {formatInteger(enabledOverview()!.withdrawals.unknown)}{" "}
                    {enabledOverview()!.withdrawals.unknown === 1
                      ? "withdrawal"
                      : "withdrawals"}{" "}
                    with unknown result
                  </span>{" "}
                  — Dunder is checking lnd and keeps the amount reserved until lnd decides or
                  an admin confirms lnd has no payment for it.{" "}
                  <a class="alert-link" href={boxWithdrawalsHash({ state: "unknown" })}>
                    View unknown withdrawals →
                  </a>
                </span>
              </div>
            </Show>

            <Show when={enabledOverview() !== null && enabledOverview()!.paused}>
              <div class="alert alert-warn" role="alert">
                <span class="badge">Paused</span>
                <span class="alert-body">
                  <span class="alert-title">Lightning Box is paused at runtime</span> — wallets
                  cannot connect and registration, forwarding, and LNURL-pay are stopped until
                  resumed. Custodial payments already made are still credited.
                </span>
              </div>
            </Show>

            <Show
              when={
                enabledOverview() !== null &&
                enabledOverview()!.custodialEnabled &&
                !enabledOverview()!.withdrawalsEnabled
              }
            >
              <div class="alert alert-warn" role="alert">
                <span class="badge">Config off</span>
                <span class="alert-body">
                  <span class="alert-title">Withdrawals are disabled in config</span> (
                  <span class="mono">lightningBox.custodial.withdrawalsEnabled = false</span>).
                  No new withdrawals are accepted and no payouts are sent until the config is
                  changed and Dunder is restarted.
                </span>
              </div>
            </Show>

            <Show
              when={
                enabledOverview() !== null &&
                enabledOverview()!.custodialEnabled &&
                enabledOverview()!.withdrawalsPaused
              }
            >
              <div class="alert alert-warn" role="alert">
                <span class="badge">Withdrawals paused</span>
                <span class="alert-body">
                  <span class="alert-title">Withdrawals are paused at runtime</span> — new
                  withdrawals are stopped; withdrawals already sent are not affected.
                </span>
              </div>
            </Show>
          </section>
        </Show>

        <Show
          when={enabledOverview()}
          fallback={
            <section class="panel">
              <p class="muted">
                {overviewError() === null
                  ? "Loading Lightning Box summary…"
                  : "Lightning Box summary unavailable."}
              </p>
            </section>
          }
        >
          {(ov) => (
            <div class="detail-stack">
              <div class="panel-grid">
                {/* Users, connections, and Lightning Box switch */}
                <section class="panel" aria-labelledby="box-status-heading">
                  <div class="panel-header">
                    <h3 id="box-status-heading" class="panel-title">
                      Users &amp; connections
                    </h3>
                    <div class="channel-opening-bar">
                      <span
                        class={["status-pill", ov().paused ? "status-warn" : "status-ok"]}
                      >
                        {ov().paused ? "Paused" : "Active"}
                      </span>
                      <button
                        type="button"
                        class="btn btn-sm"
                        disabled={switchForm() !== null || unknownLocked()}
                        data-open-action="box-paused"
                        onClick={() => openSwitchForm("box", !ov().paused)}
                      >
                        {ov().paused ? "Resume Lightning Box" : "Pause Lightning Box"}
                      </button>
                    </div>
                  </div>

                  <Show when={overviewUpdated()}>
                    {(time) => <p class="muted">As of {time()}</p>}
                  </Show>

                  <div class="summary-grid-4">
                    <div class="stat-box">
                      <div class="stat-label">Total users</div>
                      <div class="stat-value">
                        <a href={boxUsersHash({})}>{formatInteger(ov().users.total)}</a>
                      </div>
                    </div>
                    <div class="stat-box">
                      <div class="stat-label">Blocked users</div>
                      <div class="stat-value">{formatInteger(ov().users.blocked)}</div>
                    </div>
                    <div class="stat-box">
                      <div class="stat-label">Authenticated</div>
                      <div class="stat-value">
                        {formatInteger(ov().connections.authenticated)}
                      </div>
                    </div>
                    <div class="stat-box">
                      <div class="stat-label">Not yet auth</div>
                      <div class="stat-value">
                        {formatInteger(ov().connections.unauthenticated)}
                      </div>
                    </div>
                  </div>

                  <dl class="kv-list panel-sublist">
                    <dt>Runtime pause</dt>
                    <dd>{ov().paused ? "On (paused)" : "Off"}</dd>
                    <dt>Custodial inbox</dt>
                    <dd>{ov().custodialEnabled ? "Enabled in config" : "Disabled in config"}</dd>
                  </dl>
                </section>

                {/* Forwarding counters since start */}
                <section class="panel" aria-labelledby="box-forwarding-heading">
                  <div class="panel-header">
                    <h3 id="box-forwarding-heading" class="panel-title">
                      Forwarding since start
                    </h3>
                  </div>

                  <Show when={overviewUpdated()}>
                    {(time) => <p class="muted">As of {time()}</p>}
                  </Show>

                  <div class="summary-grid-4">
                    <div class="stat-box">
                      <div class="stat-label">Answered</div>
                      <div class="stat-value">{formatInteger(ov().forwarding.answered)}</div>
                    </div>
                    <div class="stat-box">
                      <div class="stat-label">Refused</div>
                      <div class="stat-value">
                        {formatInteger(ov().forwarding.refusedByWallet)}
                      </div>
                    </div>
                    <div class="stat-box">
                      <div class="stat-label">Timed out</div>
                      <div class="stat-value">{formatInteger(ov().forwarding.timedOut)}</div>
                    </div>
                    <div class="stat-box">
                      <div class="stat-label">Wallet offline</div>
                      <div class="stat-value">
                        {formatInteger(ov().forwarding.walletOffline)}
                      </div>
                    </div>
                  </div>
                </section>
              </div>

              <Show when={ov().custodialEnabled}>
                <div class="panel-grid">
                  {/* Custodial balance & payments */}
                  <section class="panel" aria-labelledby="box-payments-heading">
                    <div class="panel-header">
                      <h3 id="box-payments-heading" class="panel-title">
                        Custodial payments
                      </h3>
                      <a class="btn btn-sm" href={boxPaymentsHash({})}>
                        View payments
                      </a>
                    </div>

                    <div class="stat-box">
                      <div class="stat-label">Total owed across users</div>
                      <div class="stat-value">{formatMsatAsSat(ov().totalOwedMsat)}</div>
                    </div>

                    <table class="data-table panel-sublist">
                      <thead>
                        <tr>
                          <th>State</th>
                          <th>Meaning</th>
                          <th class="num">Count</th>
                        </tr>
                      </thead>
                      <tbody>
                        <For each={PAYMENT_ROWS}>
                          {(row) => {
                            const count = () => ov().payments[row.key];
                            const attention = () => row.key === "review" && count() > 0;
                            return (
                              <tr class={{ "row-attention": attention() }}>
                                <td class="state-name">
                                  <a href={boxPaymentsHash({ state: row.key })}>{row.label}</a>
                                </td>
                                <td class="muted">{row.note}</td>
                                <td class="num">{formatInteger(count())}</td>
                              </tr>
                            );
                          }}
                        </For>
                      </tbody>
                    </table>
                  </section>

                  {/* Withdrawals & withdrawals switch */}
                  <section class="panel" aria-labelledby="box-withdrawals-heading">
                    <div class="panel-header">
                      <h3 id="box-withdrawals-heading" class="panel-title">
                        Withdrawals
                      </h3>
                      <div class="channel-opening-bar">
                        <span
                          class={[
                            "status-pill",
                            ov().withdrawalsEnabled && !ov().withdrawalsPaused
                              ? "status-ok"
                              : "status-warn",
                          ]}
                        >
                          {ov().withdrawalsEnabled && !ov().withdrawalsPaused
                            ? "Withdrawals active"
                            : "Withdrawals off"}
                        </span>
                        <button
                          type="button"
                          class="btn btn-sm"
                          disabled={switchForm() !== null || unknownLocked()}
                          data-open-action="box-withdrawals-paused"
                          onClick={() => openSwitchForm("withdrawals", !ov().withdrawalsPaused)}
                        >
                          {ov().withdrawalsPaused ? "Resume withdrawals" : "Pause withdrawals"}
                        </button>
                      </div>
                    </div>

                    <table class="data-table">
                      <thead>
                        <tr>
                          <th>State</th>
                          <th>Meaning</th>
                          <th class="num">Count</th>
                        </tr>
                      </thead>
                      <tbody>
                        <For each={WITHDRAWAL_ROWS}>
                          {(row) => {
                            const count = () => ov().withdrawals[row.key];
                            const attention = () => row.key === "unknown" && count() > 0;
                            return (
                              <tr class={{ "row-attention": attention() }}>
                                <td class="state-name">
                                  <a href={boxWithdrawalsHash({ state: row.key })}>{row.label}</a>
                                </td>
                                <td class="muted">{row.note}</td>
                                <td class="num">{formatInteger(count())}</td>
                              </tr>
                            );
                          }}
                        </For>
                      </tbody>
                    </table>

                    <dl class="kv-list panel-sublist">
                      <dt>Config switch</dt>
                      <dd>{ov().withdrawalsEnabled ? "Enabled" : "Disabled"}</dd>
                      <dt>Runtime pause</dt>
                      <dd>
                        {ov().withdrawalsPaused ? "On (paused)" : "Off"}
                        <Show when={!ov().withdrawalsEnabled && ov().withdrawalsPaused}>
                          {" "}
                          <span class="panel-meta">
                            (resuming here cannot turn withdrawals on while disabled in config)
                          </span>
                        </Show>
                      </dd>
                    </dl>
                  </section>
                </div>
              </Show>
            </div>
          )}
        </Show>
      </div>
    </Show>
  );
}
