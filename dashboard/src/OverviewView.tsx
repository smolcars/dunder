import { For, Show, createMemo, createSignal, onSettled } from "solid-js";

import { formatInteger, formatSat } from "./amounts.ts";
import {
  type AdminIdentity,
  ApiError,
  type NodeResponse,
  type OverviewResponse,
  type RequestsByState,
  type SessionResponse,
  type SetChannelOpeningResponse,
  classifyApiError,
  getNode,
  getOverview,
  getSession,
  setChannelOpening,
} from "./api.ts";
import {
  type ClockReading,
  REFRESH_INTERVAL_MS,
  decideAutoRefresh,
  readClocks,
  windowPassed,
} from "./refresh.ts";
import { CopyButton } from "./CopyButton.tsx";
import { openAttemptsHash, requestsHash } from "./router.ts";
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

/**
 * Why the node panel has no data: Dunder asked lnd and got no usable answer (`lnd` is true:
 * lnd was unreachable, too slow, or refused the call), or the load itself failed.
 */
interface NodeLoadError {
  readonly lnd: boolean;
  readonly message: string;
}

export interface OverviewViewProps {
  readonly actingAdmin: AdminIdentity;
  readonly unknownOutcomes: UnknownOutcomeStore;
  readonly onSessionUpdated: (session: SessionResponse) => void;
  readonly onActingAdminMismatch: () => void;
}

interface SwitchDraft {
  readonly paused: boolean;
  readonly note: string;
}

interface SwitchPayload {
  readonly paused: boolean;
  readonly note: string | null;
  readonly actingAdmin: AdminIdentity;
}

type SwitchFormState = WriteFormState<SwitchDraft, SwitchPayload, SetChannelOpeningResponse>;

interface StateRow {
  readonly key: keyof RequestsByState;
  readonly label: string;
  readonly note: string;
}

const REQUEST_STATES: readonly StateRow[] = [
  { key: "registered", label: "registered", note: "Hold invoice open, unpaid" },
  { key: "settling", label: "settling", note: "Settle decision recorded" },
  { key: "settled", label: "settled", note: "Paid; waiting to open channel (owed)" },
  { key: "opened", label: "opened", note: "Channel opened" },
  { key: "cancelled", label: "cancelled", note: "Cancelled or expired" },
  { key: "review", label: "review", note: "Held for admin decision" },
  { key: "refunded", label: "refunded", note: "Manual refund recorded" },
];

export function OverviewView(props: OverviewViewProps) {
  const [overview, setOverview] = createSignal<OverviewResponse | null>(null);
  const [node, setNode] = createSignal<NodeResponse | null>(null);
  const [overviewError, setOverviewError] = createSignal<string | null>(null);
  const [nodeError, setNodeError] = createSignal<NodeLoadError | null>(null);
  const [rateLimitMessage, setRateLimitMessage] = createSignal<string | null>(null);
  const [refreshing, setRefreshing] = createSignal(false);
  // Automatic refresh starts paused: it runs only after real input (see refresh.ts).
  const [pausedByIdle, setPausedByIdle] = createSignal(true);
  // Each panel carries the time its own data was loaded: one request can fail while the
  // other succeeds, and a shared time would then stand over data it does not belong to.
  const [overviewUpdated, setOverviewUpdated] = createSignal<string | null>(null);
  const [nodeUpdated, setNodeUpdated] = createSignal<string | null>(null);

  // Capture the signed-in view's store once at creation so a late write answer can only
  // reach the store of the view tree it was sent from (which is retired on session change).
  const unknownOutcomes = props.unknownOutcomes;
  // Pause/resume form state lives solely in memory and is independent of auto-refresh.
  const initialUnknown = unknownOutcomes.get({ page: "overview" });
  let currentSwitchForm: SwitchFormState | null = null;
  const [switchForm, setSwitchFormSignal] = createSignal<SwitchFormState | null>(null);
  const [noteError, setNoteError] = createSignal<string | null>(null);
  const [writeNotice, setWriteNotice] = createSignal<PageWriteNotice | null>(initialUnknown);
  const [unknownLocked, setUnknownLocked] = createSignal(initialUnknown !== null);
  const [reloadingAfterUnknown, setReloadingAfterUnknown] = createSignal(false);

  const confirmDelay = createConfirmDelay();
  const submissions = new SubmissionTracker();

  const setSwitchForm = (next: SwitchFormState | null): void => {
    currentSwitchForm = next;
    setSwitchFormSignal(next);
  };

  // When the last real input happened, on both clocks (see refresh.ts). It is written in
  // one place only, `noteInput`.
  let lastActivity: ClockReading | null = null;
  // When the last load started, on both clocks; `null` before the first.
  let lastLoadStart: ClockReading | null = null;
  let loadSeq = 0;
  let pendingUnknownUnlockSeq: number | null = null;
  let inFlight = false;
  let disposed = false;
  let activeAbort: AbortController | null = null;

  const loadAll = async (force = false, unlockUnknownOnOverviewOk = false): Promise<void> => {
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
    if (unlockUnknownOnOverviewOk) {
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

    // What a failed request means for its panel: the text to show, or `null` when the panel
    // is to be left as it is. A failed load removes what the panel showed (old counts or
    // balances must not stand next to the error as if current). Three cases leave it: a
    // rate limit (the data is only older, and the panel's own time says how old), Dunder's
    // own "no session" answer (the page is on its way to the login view), and an abort
    // (the view is gone).
    const failure = (reason: unknown, fallback: string): NodeLoadError | null => {
      if (reason instanceof ApiError) {
        const action = classifyApiError(reason);
        if (action.kind === "rate_limited") {
          rateLimitedMsg = action.message;
          return null;
        }
        if (action.kind === "unauthorized") {
          return null;
        }
        // Only Dunder's own `LND_UNAVAILABLE` answer (not a bare 503) is reported as a
        // failed query to lnd. Anything else (Dunder unreachable, a proxy error, a
        // timeout) is a failure to load, which says nothing about lnd.
        return { lnd: action.kind === "lnd_unavailable", message: action.message };
      }
      if (reason instanceof DOMException && reason.name === "AbortError") {
        return null;
      }
      return { lnd: false, message: fallback };
    };

    // Each answer is applied when it arrives, and each panel's time is the time of its own
    // answer. The node request can take 20 seconds when lnd is slow; the overview's counts
    // and warnings must not wait for it. None of these handlers throws.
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
    const overviewLoad = getOverview(controller.signal).then(
      (loaded) => {
        if (!isCurrentLoad()) {
          return;
        }
        setOverview(loaded);
        setOverviewError(null);
        setOverviewUpdated(formatClockTime(new Date()));
        if (currentSwitchForm?.phase === "reviewing") {
          confirmDelay.start();
        }
        if (pendingUnknownUnlockSeq === seq) {
          pendingUnknownUnlockSeq = null;
          unknownOutcomes.clear({ page: "overview" });
          setUnknownLocked(false);
          setReloadingAfterUnknown(false);
        }
      },
      (reason: unknown) => {
        const failed = failure(reason, "Failed to load overview from Dunder.");
        if (isCurrentLoad() && failed !== null) {
          setOverview(null);
          setOverviewError(failed.message);
        }
        if (isCurrentLoad() && pendingUnknownUnlockSeq === seq) {
          pendingUnknownUnlockSeq = null;
          setReloadingAfterUnknown(false);
        }
      },
    );
    const nodeLoad = getNode(controller.signal).then(
      (loaded) => {
        if (!isCurrentLoad()) {
          return;
        }
        setNode(loaded);
        setNodeError(null);
        setNodeUpdated(formatClockTime(new Date()));
      },
      (reason: unknown) => {
        const failed = failure(reason, "Failed to load node status from Dunder.");
        if (isCurrentLoad() && failed !== null) {
          setNode(null);
          setNodeError(failed);
        }
      },
    );
    await Promise.all([sessionLoad, overviewLoad, nodeLoad]);

    if (!isCurrentLoad()) {
      return;
    }
    inFlight = false;
    setRefreshing(false);
    setRateLimitMessage(rateLimitedMsg);
  };

  const openSwitchForm = (targetPaused: boolean): void => {
    if (unknownLocked()) {
      return;
    }
    submissions.invalidate();
    confirmDelay.clear();
    setNoteError(null);
    setSwitchForm(createEditingState<SwitchDraft>({ paused: targetPaused, note: "" }));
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
    const { paused, note, actingAdmin } = started.payload;

    const outcome = await setChannelOpening(paused, note, actingAdmin.pubkey);
    if (!submissions.isCurrent(token)) {
      return;
    }
    if (outcome.kind === "unauthorized") {
      return;
    }
    if (outcome.kind === "done") {
      const doneState = finishSendDone(currentSwitchForm!, outcome.data);
      setSwitchForm(doneState.phase === "done" ? null : doneState);
      const data = outcome.data;
      if (!data.changed) {
        setWriteNotice({
          kind: "done",
          badge: "Already so",
          subject: "Channel opening",
          summary: data.channelOpeningPaused
            ? "The runtime pause was already on; this request changed nothing."
            : "The runtime pause was already off; this request changed nothing.",
          detail: !data.channelOpeningConfigEnabled
            ? data.channelOpeningPaused
              ? "Channel opening is also disabled in the config file (channel.openingEnabled = false)."
              : "Channel opening stays off because the config file disables it (channel.openingEnabled = false)."
            : null,
        });
      } else {
        setWriteNotice({
          kind: "done",
          badge: "Recorded",
          subject: "Channel opening",
          summary: data.channelOpeningPaused
            ? "Runtime pause turned on. New requests will be refused and settled requests will wait until resumed."
            : "Runtime pause turned off.",
          actionId: data.action?.id ?? null,
          detail: !data.channelOpeningPaused
            ? !data.channelOpeningConfigEnabled
              ? "Channel opening stays off because the config file disables it (channel.openingEnabled = false)."
              : "Dunder can accept new requests and open channels for waiting settled requests."
            : null,
        });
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
    // Unknown outcome: close the form, lock forms until explicit Load again succeeds, and reload.
    finishSendUnknown(currentSwitchForm!, outcome.message);
    setSwitchForm(null);
    const unknownNotice: PendingUnknownOutcome = {
      kind: "unknown",
      badge: "Outcome not known",
      subject: paused ? "Pause channel opening" : "Resume channel opening",
      summary: formatUnknownOutcomeMessage("overview"),
    };
    unknownOutcomes.set({ page: "overview" }, unknownNotice);
    setUnknownLocked(true);
    setWriteNotice(unknownNotice);
    void loadAll(true);
  };

  /** Records real input and ends the idle pause. Returns whether the page was paused. */
  const noteInput = (): boolean => {
    const wasPaused = pausedByIdle();
    lastActivity = readClocks();
    setPausedByIdle(false);
    return wasPaused;
  };

  onSettled(() => {
    // The first load shows the page. It does not count as input: see refresh.ts.
    void loadAll();

    const handleUserInput = (): void => {
      // Catch up at once after a pause, unless the data was loaded a moment ago.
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

  const totalRequests = createMemo(() => {
    const ov = overview();
    if (ov === null) {
      return 0;
    }
    const r = ov.requestsByState;
    return (
      r.registered +
      r.settling +
      r.settled +
      r.opened +
      r.cancelled +
      r.review +
      r.refunded
    );
  });

  const hasAnyWarning = createMemo(() => {
    const ov = overview();
    const nd = node();
    if (nodeError() !== null) {
      return true;
    }
    if (nd !== null && !nd.syncedToChain) {
      return true;
    }
    if (ov !== null) {
      if (
        ov.owed.count > 0 ||
        ov.reviewCount > 0 ||
        ov.unknownOpenAttemptCount > 0 ||
        !ov.channelOpeningConfigEnabled ||
        ov.channelOpeningPaused
      ) {
        return true;
      }
    }
    return false;
  });

  return (
    <div>
      <div class="toolbar">
        <h2 class="page-title">Overview</h2>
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
          <section class="overview-action-wrap" aria-label="Channel opening control">
            <Show when={form().phase === "editing" || form().phase === "refused"}>
              <div class="action-card" data-form="channel-opening">
                <div class="action-card-header">
                  <h3 class="action-card-title">
                    {(form() as Extract<SwitchFormState, { phase: "editing" | "refused" }>).draft
                      .paused
                      ? "Pause channel opening"
                      : "Resume channel opening"}
                  </h3>
                  <button
                    type="button"
                    class="btn btn-xs"
                    onClick={closeSwitchForm}
                  >
                    Cancel
                  </button>
                </div>

                <Show
                  when={
                    overview() !== null &&
                    !overview()!.channelOpeningConfigEnabled &&
                    !(form() as Extract<SwitchFormState, { phase: "editing" | "refused" }>).draft
                      .paused
                  }
                >
                  <p class="inline-warning-box">
                    Channel opening is disabled in config (channel.openingEnabled = false).
                    Resuming the runtime pause here cannot turn channel opening on; change the
                    config file and restart Dunder.
                  </p>
                </Show>

                <Show when={form().phase === "refused"}>
                  <RefusalAlert
                    refusal={
                      (form() as Extract<SwitchFormState, { phase: "refused" }>).refusal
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
                    id="channel-opening-note"
                    label="Note (optional)"
                    value={
                      (form() as Extract<SwitchFormState, { phase: "editing" | "refused" }>).draft
                        .note
                    }
                    required={false}
                    placeholder={
                      (form() as Extract<SwitchFormState, { phase: "editing" | "refused" }>).draft
                        .paused
                        ? "Optional reason for pausing (e.g. on-chain fee spike)"
                        : "Optional reason for resuming"
                    }
                    error={noteError()}
                    disabled={false}
                    onInput={handleNoteInput}
                    onEnter={handleReviewSwitch}
                  />
                  <div class="form-actions">
                    <button
                      type="button"
                      class="btn btn-sm"
                      onClick={closeSwitchForm}
                    >
                      Cancel
                    </button>
                    <button type="submit" class="btn btn-primary btn-sm">
                      {(form() as Extract<SwitchFormState, { phase: "editing" | "refused" }>).draft
                        .paused
                        ? "Review pause…"
                        : "Review resume…"}
                    </button>
                  </div>
                </form>
              </div>
            </Show>

            <Show when={form().phase === "reviewing" || form().phase === "sending"}>
              {(() => {
                const payload = () =>
                  (form() as Extract<SwitchFormState, { phase: "reviewing" | "sending" }>).payload;
                const isSending = () => form().phase === "sending";
                return (
                  <div
                    ref={focusOnMount}
                    tabindex={-1}
                    class={["review-box", "focus-panel", { "review-box-danger": payload().paused }]}
                    data-review="channel-opening"
                  >
                    <h3 class="review-heading">
                      {payload().paused
                        ? "Confirm pause channel opening"
                        : "Confirm resume channel opening"}
                    </h3>

                    <p
                      class={[
                        "review-consequence",
                        { "review-consequence-warn": !payload().paused },
                      ]}
                    >
                      {payload().paused
                        ? "New register and purchase requests will be refused, held payments will be cancelled (including a settling payment whose settle has not yet begun), and already-settled requests will wait until resumed. A settle or channel open already under way can still finish. The pause survives restarts."
                        : "Resuming clears the runtime pause switch. When channel.openingEnabled is true in config, Dunder will accept new requests and open channels for waiting settled requests (subject to the channel worker's guards)."}
                    </p>

                    <Show
                      when={
                        !payload().paused &&
                        overview() !== null &&
                        !overview()!.channelOpeningConfigEnabled
                      }
                    >
                      <p class="inline-warning-box">
                        Channel opening is disabled in config (channel.openingEnabled = false).
                        Resuming here cannot turn it on until the config is changed and Dunder is
                        restarted.
                      </p>
                    </Show>

                    <dl class="kv-list review-kv">
                      <dt>Target</dt>
                      <dd>Runtime channel-opening pause switch</dd>
                      <dt>New setting</dt>
                      <dd class="mono">
                        {payload().paused ? "paused = true (pause)" : "paused = false (resume)"}
                      </dd>
                      <dt>Note</dt>
                      <dd class="wrap-text">
                        {payload().note !== null ? payload().note : <span class="muted">(none)</span>}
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
                        class={["btn", "btn-sm", payload().paused ? "btn-danger" : "btn-primary"]}
                        disabled={isSending() || confirmDelay.coolingDown()}
                        data-confirm="channel-opening"
                        onClick={(e) => void handleConfirmSwitch(e)}
                      >
                        {isSending()
                          ? "Sending…"
                          : payload().paused
                            ? "Pause channel opening"
                            : "Resume channel opening"}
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

      {/* Warnings section: shown first, each only when applicable, never colour alone. */}
      <Show when={hasAnyWarning()}>
        <section class="warnings-stack" aria-label="Operational warnings">
          <Show when={overview() !== null && overview()!.owed.count > 0}>
            <div class="alert alert-danger" role="alert">
              <span class="badge">Owed payout</span>
              <span class="alert-body">
                <span class="alert-title">
                  {formatInteger(overview()!.owed.count)}{" "}
                  {overview()!.owed.count === 1 ? "request" : "requests"} owed a channel
                </span>{" "}
                — receive-on-demand push owed:{" "}
                <strong>{formatSat(overview()!.owed.receivePushSat)}</strong>.{" "}
                <a class="alert-link" href={requestsHash({ state: "settled" })}>
                  View settled requests →
                </a>
              </span>
            </div>
          </Show>

          <Show when={overview() !== null && overview()!.reviewCount > 0}>
            <div class="alert alert-danger" role="alert">
              <span class="badge">Review needed</span>
              <span class="alert-body">
                <span class="alert-title">
                  {formatInteger(overview()!.reviewCount)}{" "}
                  {overview()!.reviewCount === 1 ? "request" : "requests"} in review
                </span>{" "}
                — a payment part failed or resolved on-chain; manual admin decision required.{" "}
                <a class="alert-link" href={requestsHash({ state: "review" })}>
                  View requests in review →
                </a>
              </span>
            </div>
          </Show>

          <Show when={overview() !== null && overview()!.unknownOpenAttemptCount > 0}>
            <div class="alert alert-danger" role="alert">
              <span class="badge">Unknown open</span>
              <span class="alert-body">
                <span class="alert-title">
                  {formatInteger(overview()!.unknownOpenAttemptCount)}{" "}
                  open {overview()!.unknownOpenAttemptCount === 1 ? "attempt" : "attempts"} in
                  unknown state
                </span>{" "}
                — Dunder is asking lnd what happened and will not open again for these
                requests until it knows. Do not open a channel for them by hand.{" "}
                <a class="alert-link" href={openAttemptsHash({ state: "unknown" })}>
                  View unknown open attempts →
                </a>
              </span>
            </div>
          </Show>

          <Show when={overview() !== null && !overview()!.channelOpeningConfigEnabled}>
            <div class="alert alert-warn" role="alert">
              <span class="badge">Config off</span>
              <span class="alert-body">
                <span class="alert-title">Channel opening is disabled in config</span>{" "}
                (<span class="mono">channel.openingEnabled = false</span>). New requests are
                refused, a payment that has arrived in full and is not yet being settled is
                cancelled, and paid requests wait for their channel, until the setting is
                changed and Dunder is restarted. A settle or an open that was already under
                way can still finish.
              </span>
            </div>
          </Show>

          <Show when={overview() !== null && overview()!.channelOpeningPaused}>
            <div class="alert alert-warn" role="alert">
              <span class="badge">Paused</span>
              <span class="alert-body">
                <span class="alert-title">Channel opening is paused at runtime</span> — new
                requests are refused, a payment that has arrived in full and is not yet being
                settled is cancelled, and paid requests wait for their channel, until it is
                resumed. A settle or an open that was already under way can still finish.
              </span>
            </div>
          </Show>

          <Show when={node() !== null && !node()!.syncedToChain}>
            <div class="alert alert-danger" role="alert">
              <span class="badge">Not synced</span>
              <span class="alert-body">
                <span class="alert-title">lnd is not synced to chain</span> (block height{" "}
                {formatInteger(node()!.blockHeight)}).
              </span>
            </div>
          </Show>

          <Show when={nodeError()}>
            {(err) => (
              <div class="alert alert-danger" role="alert">
                <span class="badge">{err().lnd ? "lnd query failed" : "Node status"}</span>
                <span class="alert-body">
                  <span class="alert-title">
                    {err().lnd ? "Dunder could not query lnd" : "Could not load node status"}
                  </span>{" "}
                  — {err().message}
                </span>
              </div>
            )}
          </Show>
        </section>
      </Show>

      <div class="panel-grid">
        {/* Requests by state */}
        <section class="panel" aria-labelledby="requests-heading">
          <div class="panel-header">
            <h3 id="requests-heading" class="panel-title">
              Requests by state
            </h3>
            <Show when={overview()}>
              {(ov) => (
                <div class="channel-opening-bar">
                  <span
                    class={[
                      "status-pill",
                      ov().channelOpeningEnabled ? "status-ok" : "status-warn",
                    ]}
                  >
                    {ov().channelOpeningEnabled ? "Opening active" : "Opening off"}
                  </span>
                  <button
                    type="button"
                    class="btn btn-sm"
                    disabled={switchForm() !== null || unknownLocked()}
                    data-open-action="channel-opening"
                    onClick={() => openSwitchForm(!ov().channelOpeningPaused)}
                  >
                    {ov().channelOpeningPaused
                      ? "Resume channel opening"
                      : "Pause channel opening"}
                  </button>
                </div>
              )}
            </Show>
          </div>

          <Show
            when={overview()}
            fallback={
              <p class="muted">
                {overviewError() === null
                  ? "Loading request summary…"
                  : "Request summary unavailable."}
              </p>
            }
          >
            {(ov) => (
              <div>
                <Show when={overviewUpdated()}>
                  {(time) => <p class="muted">As of {time()}</p>}
                </Show>
                <table class="data-table">
                  <thead>
                    <tr>
                      <th>State</th>
                      <th>Meaning</th>
                      <th class="num">Count</th>
                    </tr>
                  </thead>
                  <tbody>
                    <For each={REQUEST_STATES}>
                      {(row) => {
                        const count = () => ov().requestsByState[row.key];
                        const attention = () =>
                          (row.key === "settled" || row.key === "review") && count() > 0;
                        return (
                          <tr class={{ "row-attention": attention() }}>
                            <td class="state-name">
                              <a href={requestsHash({ state: row.key })}>{row.label}</a>
                            </td>
                            <td class="muted">{row.note}</td>
                            <td class="num">{formatInteger(count())}</td>
                          </tr>
                        );
                      }}
                    </For>
                  </tbody>
                  <tfoot>
                    <tr class="row-attention">
                      <td colspan={2}>Total requests</td>
                      <td class="num">{formatInteger(totalRequests())}</td>
                    </tr>
                  </tfoot>
                </table>

                <dl class="kv-list panel-sublist">
                  <dt>Owed push sum</dt>
                  <dd>{formatSat(ov().owed.receivePushSat)}</dd>
                  <dt>Unknown opens</dt>
                  <dd>
                    <a href={openAttemptsHash({ state: "unknown" })}>
                      {formatInteger(ov().unknownOpenAttemptCount)}
                    </a>
                  </dd>
                  <dt>Config switch</dt>
                  <dd>{ov().channelOpeningConfigEnabled ? "Enabled" : "Disabled"}</dd>
                  <dt>Runtime pause</dt>
                  <dd>
                    {ov().channelOpeningPaused ? "On (paused)" : "Off"}
                    <Show when={!ov().channelOpeningConfigEnabled && ov().channelOpeningPaused}>
                      {" "}
                      <span class="panel-meta">
                        (resuming here cannot turn channel opening on while disabled in config)
                      </span>
                    </Show>
                  </dd>
                </dl>
              </div>
            )}
          </Show>
        </section>

        {/* lnd node info and on-chain balance */}
        <section class="panel" aria-labelledby="node-heading">
          <div class="panel-header">
            <h3 id="node-heading" class="panel-title">
              lnd node
            </h3>
            <Show
              when={nodeError() === null}
              fallback={
                <span class="status-pill status-danger">
                  {nodeError()?.lnd ? "Query failed" : "Unavailable"}
                </span>
              }
            >
              <Show when={node()}>
                {(nd) => (
                  <span
                    class={[
                      "status-pill",
                      nd().syncedToChain ? "status-ok" : "status-danger",
                    ]}
                  >
                    {nd().syncedToChain ? "Synced to chain" : "Not synced"}
                  </span>
                )}
              </Show>
            </Show>
          </div>

          <Show
            when={node()}
            fallback={
              <Show
                when={nodeError()}
                fallback={<p class="muted">Loading node status…</p>}
              >
                {(err) => <p class="muted">Node details unavailable: {err().message}</p>}
              </Show>
            }
          >
            {(nd) => (
              <div>
                <Show when={nodeUpdated()}>
                  {(time) => <p class="muted">As of {time()}</p>}
                </Show>
                <div class="balance-grid" aria-label="On-chain balance (default account)">
                  <div class="stat-box">
                    <div class="stat-label">Confirmed</div>
                    <div class="stat-value">{formatSat(nd().onChainBalance.confirmedSat)}</div>
                  </div>
                  <div class="stat-box">
                    <div class="stat-label">Unconfirmed</div>
                    <div class="stat-value">{formatSat(nd().onChainBalance.unconfirmedSat)}</div>
                  </div>
                  <div class="stat-box">
                    <div class="stat-label">Required anchor reserve</div>
                    <div class="stat-value">
                      {formatSat(nd().onChainBalance.anchorReserveSat)}
                    </div>
                  </div>
                </div>

                <dl class="kv-list panel-sublist">
                  <dt>Alias</dt>
                  <dd>{nd().alias || "(none)"}</dd>
                  <dt>Public key</dt>
                  <dd>
                    <div class="copy-row">
                      <span class="mono">{nd().identityPubkey}</span>
                      <CopyButton value={nd().identityPubkey} label="Copy node public key" />
                    </div>
                  </dd>
                  <dt>lnd version</dt>
                  <dd class="mono">{nd().version}</dd>
                  <dt>Block height</dt>
                  <dd>{formatInteger(nd().blockHeight)}</dd>
                  <dt>Chain sync</dt>
                  <dd>{nd().syncedToChain ? "Synced" : "Not synced"}</dd>
                </dl>
              </div>
            )}
          </Show>
        </section>
      </div>
    </div>
  );
}
