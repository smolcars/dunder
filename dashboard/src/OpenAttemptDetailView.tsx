import { For, Show, createEffect, createMemo, createSignal, onSettled } from "solid-js";

import {
  getChannelRowActions,
  getOpenAttemptActionsAvailability,
} from "./actionRules.ts";
import { formatSat } from "./amounts.ts";
import {
  type AcknowledgeChannelResponse,
  type AdminIdentity,
  type BaselinePoints,
  type MarkAttemptOpenedResponse,
  type ObservedChannelJudgement,
  type OpenAttemptDetailResponse,
  acknowledgeChannel,
  getOpenAttemptDetail,
  isRawBaseline,
  markAttemptOpened,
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

export interface OpenAttemptDetailViewProps {
  /** Called after a load has succeeded: the server has counted it as activity. */
  readonly onLoaded: () => void;
  readonly actingAdmin: AdminIdentity;
  readonly unknownOutcomes: UnknownOutcomeStore;
  readonly onActingAdminMismatch: () => void;
  readonly id: string;
}

type ChannelActionKind = "acknowledge" | "mark-opened";

interface ChannelActionDraft {
  readonly kind: ChannelActionKind;
  readonly channelPoint: string;
  readonly channel: ObservedChannelJudgement;
  readonly note: string;
}

interface ChannelActionPayload {
  readonly kind: ChannelActionKind;
  readonly attemptId: string;
  readonly requestId: number;
  readonly channelPoint: string;
  readonly channel: ObservedChannelJudgement;
  readonly note: string;
  readonly actingAdmin: AdminIdentity;
}

type ChannelActionResult = AcknowledgeChannelResponse | MarkAttemptOpenedResponse;

type ChannelActionFormState = WriteFormState<
  ChannelActionDraft,
  ChannelActionPayload,
  ChannelActionResult
>;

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
  // Capture the signed-in view's store once at creation so a late write answer can only
  // reach the store of the view tree it was sent from (which is retired on session change).
  const unknownOutcomes = props.unknownOutcomes;
  const initialUnknown = unknownOutcomes.get({ page: "open-attempt", id: props.id });
  const [data, setData] = createSignal<OpenAttemptDetailResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);
  const [writeNotice, setWriteNotice] = createSignal<PageWriteNotice | null>(initialUnknown);
  const [noteError, setNoteError] = createSignal<string | null>(null);
  const [unknownLocked, setUnknownLocked] = createSignal(initialUnknown !== null);
  const [reloadingAfterUnknown, setReloadingAfterUnknown] = createSignal(false);

  let activeAttemptId: string | null = null;
  let currentForm: ChannelActionFormState | null = null;
  let unlockNextLoad = false;
  const [formState, setFormStateSignal] = createSignal<ChannelActionFormState | null>(null);

  const confirmDelay = createConfirmDelay();
  const submissions = new SubmissionTracker();

  const setForm = (next: ChannelActionFormState | null): void => {
    currentForm = next;
    setFormStateSignal(next);
  };

  const guard = new RequestGuard();
  let lastLoadedKey: string | null = null;

  onSettled(() => () => {
    confirmDelay.dispose();
    submissions.dispose();
    guard.dispose();
  });

  // Drop form state and prior notices immediately whenever the attempt id changes, and
  // restore any pending unknown outcome for the target attempt from the session store.
  createEffect(
    () => props.id,
    (id) => {
      if (activeAttemptId !== null && id !== activeAttemptId) {
        submissions.invalidate();
        confirmDelay.clear();
        const pending = unknownOutcomes.get({ page: "open-attempt", id });
        setWriteNotice(pending);
        setNoteError(null);
        setUnknownLocked(pending !== null);
        setReloadingAfterUnknown(false);
        unlockNextLoad = false;
        setForm(null);
      }
      activeAttemptId = id;
    },
  );

  // Brings an open non-sending channel form in step with the latest loaded detail.
  // Used both after every reload and when a write ends as `refused`.
  const reconcileFormWithDetail = (
    resp: OpenAttemptDetailResponse,
    id: string,
    refusalDetail?: string,
  ): void => {
    if (currentForm === null || currentForm.phase === "sending") {
      return;
    }
    const target =
      currentForm.phase === "editing" || currentForm.phase === "refused"
        ? currentForm.draft
        : currentForm.phase === "reviewing"
          ? currentForm.payload
          : null;
    if (target === null) {
      return;
    }

    const effectiveRefusalDetail =
      refusalDetail ??
      (currentForm.phase === "refused" && refusalMayFollowRecordedCopy(currentForm.refusal)
        ? `Previous send was refused (${currentForm.refusal.code}). ${POSSIBLE_DUPLICATE_SEND_NOTE}`
        : undefined);

    if (!resp.lndAvailable) {
      submissions.invalidate();
      confirmDelay.clear();
      setNoteError(null);
      setForm(null);
      setWriteNotice({
        kind: "closed",
        badge: "Form closed",
        subject: `Open attempt ${shortenMiddle(id)}`,
        summary: `lnd could not be reached, so channel ${target.channelPoint} could not be checked again. The form for it was closed and nothing more was sent.`,
        detail: effectiveRefusalDetail ?? null,
      });
      return;
    }

    const fresh = resp.channels.find((c) => c.channelPoint === target.channelPoint);
    const offered =
      fresh === undefined
        ? false
        : target.kind === "acknowledge"
          ? getChannelRowActions(resp, fresh).acknowledge
          : getChannelRowActions(resp, fresh).markOpened;
    if (fresh === undefined || !offered) {
      submissions.invalidate();
      confirmDelay.clear();
      setNoteError(null);
      setForm(null);
      setWriteNotice({
        kind: "closed",
        badge: "Form closed",
        subject: `Open attempt ${shortenMiddle(id)}`,
        summary:
          fresh === undefined
            ? `lnd no longer lists channel ${target.channelPoint} for this wallet. The form for it was closed and nothing more was sent.`
            : `What Dunder and lnd report changed, and "${target.kind === "acknowledge" ? "Acknowledge channel" : "Mark opened"}" no longer applies to channel ${target.channelPoint}. The form for it was closed and nothing more was sent. See the current rows below.`,
        detail: effectiveRefusalDetail ?? null,
      });
      return;
    }

    if (currentForm.phase === "editing" || currentForm.phase === "refused") {
      setForm(updateDraft(currentForm, { ...currentForm.draft, channel: fresh }));
    } else if (currentForm.phase === "reviewing") {
      // Replacing the row shown in the review step restarts the 600 ms confirm delay.
      confirmDelay.start();
      setForm({
        phase: "reviewing",
        draft: { ...currentForm.draft, channel: fresh },
        payload: { ...currentForm.payload, channel: fresh },
      });
    }
  };

  const runLoad = async (id: string): Promise<void> => {
    const key = `attempt:${id}`;
    const { stamp, signal } = guard.begin(key);
    const unlockThisLoad = unlockNextLoad;
    unlockNextLoad = false;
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
      if (unlockThisLoad) {
        unknownOutcomes.clear({ page: "open-attempt", id: resp.openAttempt.id });
        setUnknownLocked(false);
        setReloadingAfterUnknown(false);
      }
      reconcileFormWithDetail(resp, resp.openAttempt.id);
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
        if (currentForm !== null && currentForm.phase !== "sending") {
          confirmDelay.clear();
          setNoteError(null);
          setForm(null);
        }
      }
      if (unlockThisLoad) {
        setReloadingAfterUnknown(false);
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

  const availability = createMemo(() => {
    const d = data();
    return d === null ? null : getOpenAttemptActionsAvailability(d);
  });

  const openChannelAction = (
    kind: ChannelActionKind,
    channel: ObservedChannelJudgement,
  ): void => {
    if (channel.channelPoint === null || currentForm?.phase === "sending" || unknownLocked()) {
      return;
    }
    submissions.invalidate();
    confirmDelay.clear();
    setNoteError(null);
    setForm(
      createEditingState<ChannelActionDraft>({
        kind,
        channelPoint: channel.channelPoint,
        channel,
        note: "",
      }),
    );
  };

  const closeChannelAction = (): void => {
    if (currentForm?.phase === "sending") {
      return;
    }
    submissions.invalidate();
    confirmDelay.clear();
    setNoteError(null);
    setForm(null);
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

  const handleReview = (): void => {
    const loaded = data();
    if (
      loaded === null ||
      currentForm === null ||
      (currentForm.phase !== "editing" && currentForm.phase !== "refused")
    ) {
      return;
    }
    const checked = validateRequiredNote(currentForm.draft.note);
    if (!checked.ok) {
      setNoteError(checked.error);
      return;
    }
    setNoteError(null);
    confirmDelay.start();
    setForm(
      enterReview(currentForm, {
        kind: currentForm.draft.kind,
        attemptId: loaded.openAttempt.id,
        requestId: loaded.openAttempt.requestId,
        channelPoint: currentForm.draft.channelPoint,
        channel: currentForm.draft.channel,
        note: checked.value,
        actingAdmin: props.actingAdmin,
      }),
    );
  };

  const handleConfirmSend = async (event: MouseEvent): Promise<void> => {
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
    const submittedAttemptId = payload.attemptId;
    const submittedRequestId = payload.requestId;

    const outcome =
      payload.kind === "acknowledge"
        ? await acknowledgeChannel(
            submittedAttemptId,
            payload.channelPoint,
            payload.note,
            payload.actingAdmin.pubkey,
            submittedRequestId,
          )
        : await markAttemptOpened(
            submittedAttemptId,
            payload.channelPoint,
            payload.note,
            payload.actingAdmin.pubkey,
            submittedRequestId,
          );

    if (!submissions.isCurrent(token) || activeAttemptId !== submittedAttemptId) {
      return;
    }
    if (outcome.kind === "unauthorized") {
      return;
    }
    if (outcome.kind === "done") {
      finishSendDone(currentForm!, outcome.data);
      setForm(null);
      if (payload.kind === "acknowledge") {
        const ackData = outcome.data as AcknowledgeChannelResponse;
        if (!ackData.changed) {
          setWriteNotice({
            kind: "done",
            badge: "Already so",
            subject: `Open attempt ${shortenMiddle(submittedAttemptId)}`,
            summary: `Channel ${payload.channelPoint} was already acknowledged for this attempt; nothing was recorded.`,
          });
        } else {
          setWriteNotice({
            kind: "done",
            badge: "Recorded",
            subject: `Open attempt ${shortenMiddle(submittedAttemptId)}`,
            summary: `Acknowledged channel ${payload.channelPoint} as not opened by this attempt. Dunder treats this channel as explained for this attempt; if the channel was opened by this attempt, Dunder may open another channel for the same payment.`,
            actionId: ackData.action?.id ?? null,
          });
        }
      } else {
        const markData = outcome.data as MarkAttemptOpenedResponse;
        setWriteNotice({
          kind: "done",
          badge: "Recorded",
          subject: `Open attempt ${shortenMiddle(submittedAttemptId)}`,
          summary: `Marked attempt and Request #${submittedRequestId} as opened with channel ${payload.channelPoint}. The payout is recorded as made and Dunder will not open another channel for this request.`,
          actionId: markData.action.id,
        });
      }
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
      const mayBeDuplicate = refusalMayFollowRecordedCopy(outcome);
      const latest = data();
      if (latest !== null) {
        reconcileFormWithDetail(
          latest,
          submittedAttemptId,
          mayBeDuplicate
            ? `Previous send was refused (${outcome.code}): ${outcome.reason} ${POSSIBLE_DUPLICATE_SEND_NOTE}`
            : `Previous send was refused (${outcome.code}): ${outcome.reason}`,
        );
      }
      if (mayBeDuplicate) {
        setReloadTick((n) => n + 1);
      }
      return;
    }
    // Unknown outcome: close form, lock forms until Load again succeeds, and reload.
    finishSendUnknown(currentForm!, outcome.message);
    setForm(null);
    const unknownNotice: PendingUnknownOutcome = {
      kind: "unknown",
      badge: "Outcome not known",
      subject: `Open attempt ${shortenMiddle(submittedAttemptId)}`,
      summary: formatUnknownOutcomeMessage("open-attempt"),
    };
    unknownOutcomes.set({ page: "open-attempt", id: submittedAttemptId }, unknownNotice);
    setUnknownLocked(true);
    setWriteNotice(unknownNotice);
    setReloadTick((n) => n + 1);
  };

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
            disabled={loading() || formState()?.phase === "sending"}
            onClick={() => setReloadTick((n) => n + 1)}
          >
            {loading() ? "Loading…" : "Refresh"}
          </button>
        </div>
      </div>

      <Show when={writeNotice()}>
        <WriteOutcomeBanner
          notice={writeNotice()}
          onDismiss={unknownLocked() ? undefined : () => setWriteNotice(null)}
          onLoadAgain={
            unknownLocked()
              ? () => {
                  unlockNextLoad = true;
                  setReloadingAfterUnknown(true);
                  setReloadTick((n) => n + 1);
                }
              : undefined
          }
          loadingAgain={reloadingAfterUnknown()}
        />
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

              {/* Operator actions slot */}
              <div class="detail-actions-slot" data-slot="open-attempt-actions">
                <section class="panel" aria-labelledby="attempt-actions-heading">
                  <div class="panel-header">
                    <h3 id="attempt-actions-heading" class="panel-title">
                      Channel resolution actions
                    </h3>
                  </div>

                  <Show when={formState() === null && availability() !== null}>
                    {(() => {
                      const avail = () => availability()!;
                      const ack = () => avail().acknowledge;
                      const mark = () => avail().markOpened;
                      return (
                        <div class="detail-stack">
                          <Show when={ack().offered || mark().offered}>
                            <p class="muted">
                              Channels are picked from the wallet channels table below (never
                              typed). Choose an action on a channel row from lnd&apos;s current
                              list.
                            </p>
                          </Show>
                          <Show when={!ack().offered && !mark().offered}>
                            <p class="muted">
                              {(!ack().offered ? (ack() as { readonly reason: string }).reason : "")}
                            </p>
                            <Show
                              when={
                                !ack().offered &&
                                !mark().offered &&
                                (ack() as { readonly reason: string }).reason !==
                                  (mark() as { readonly reason: string }).reason
                              }
                            >
                              <p class="muted">
                                {(mark() as { readonly reason: string }).reason}
                              </p>
                            </Show>
                          </Show>
                          <Show when={ack().offered && !mark().offered}>
                            <p class="muted">
                              {!mark().offered ? (mark() as { readonly reason: string }).reason : ""}
                            </p>
                          </Show>
                        </div>
                      );
                    })()}
                  </Show>

                  <Show when={formState()}>
                    {(form) => (
                      <div>
                        {/* Step 1: Editing / Refused */}
                        <Show when={form().phase === "editing" || form().phase === "refused"}>
                          {(() => {
                            const draft = () =>
                              (
                                form() as Extract<
                                  ChannelActionFormState,
                                  { phase: "editing" | "refused" }
                                >
                              ).draft;
                            return (
                              <div
                                ref={focusOnMount}
                                tabindex={-1}
                                class="action-card focus-panel"
                                data-form={draft().kind}
                              >
                                <div class="action-card-header">
                                  <h4 class="action-card-title">
                                    {draft().kind === "acknowledge"
                                      ? "Acknowledge unrelated channel"
                                      : "Mark attempt opened with channel"}
                                  </h4>
                                  <button
                                    type="button"
                                    class="btn btn-xs"
                                    onClick={closeChannelAction}
                                  >
                                    Cancel
                                  </button>
                                </div>

                                <dl class="kv-list kv-list-wide review-kv">
                                  <dt>Picked channel point</dt>
                                  <dd class="mono">{draft().channelPoint}</dd>
                                  <dt>lnd list</dt>
                                  <dd class="mono">{draft().channel.list}</dd>
                                  <dt>Capacity</dt>
                                  <dd>
                                    {formatSat(draft().channel.capacitySat)}{" "}
                                    <span class="panel-meta">
                                      (attempt capacity: {formatSat(detail().openAttempt.capacitySat)})
                                    </span>
                                  </dd>
                                  <dt>Opened by</dt>
                                  <dd class="mono">{draft().channel.initiator}</dd>
                                  <dt>Dunder judgement</dt>
                                  <dd>
                                    <span
                                      class={[
                                        "status-pill",
                                        judgementTone(draft().channel.judgement),
                                      ]}
                                    >
                                      {judgementLabel(draft().channel.judgement)}
                                    </span>{" "}
                                    <span class="mono panel-meta">{draft().channel.judgement}</span>
                                  </dd>
                                </dl>

                                <Show when={form().phase === "refused"}>
                                  <RefusalAlert
                                    refusal={
                                      (
                                        form() as Extract<
                                          ChannelActionFormState,
                                          { phase: "refused" }
                                        >
                                      ).refusal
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
                                  <NoteField
                                    id={`attempt-action-note-${draft().kind}`}
                                    label="Note (required)"
                                    value={draft().note}
                                    required={true}
                                    placeholder={
                                      draft().kind === "acknowledge"
                                        ? "Why this channel was not opened by this attempt"
                                        : "How you verified this attempt opened this channel"
                                    }
                                    error={noteError()}
                                    disabled={false}
                                    onInput={handleNoteInput}
                                    onEnter={handleReview}
                                  />

                                  <div class="form-actions">
                                    <button
                                      type="button"
                                      class="btn btn-sm"
                                      onClick={closeChannelAction}
                                    >
                                      Cancel
                                    </button>
                                    <button type="submit" class="btn btn-primary btn-sm">
                                      {draft().kind === "acknowledge"
                                        ? "Review acknowledgement…"
                                        : "Review mark opened…"}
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
                              (
                                form() as Extract<
                                  ChannelActionFormState,
                                  { phase: "reviewing" | "sending" }
                                >
                              ).payload;
                            const isSending = () => form().phase === "sending";
                            return (
                              <div
                                ref={focusOnMount}
                                tabindex={-1}
                                class="review-box review-box-danger focus-panel"
                                data-review={payload().kind}
                              >
                                <h4 class="review-heading">
                                  {payload().kind === "acknowledge"
                                    ? "Confirm channel acknowledgement"
                                    : "Confirm mark attempt opened"}
                                </h4>

                                <p class="review-consequence">
                                  {payload().kind === "acknowledge"
                                    ? "You are stating that this channel was not opened by this attempt. This cannot be undone. If the channel was opened by this attempt, Dunder may open another channel for the same payment."
                                    : "You are stating that this attempt opened this channel. This cannot be undone. Dunder will record the payout as made and will not open a channel for this request."}
                                </p>

                                <dl class="kv-list kv-list-wide review-kv">
                                  <dt>Attempt ID</dt>
                                  <dd class="mono">{payload().attemptId}</dd>
                                  <dt>Request</dt>
                                  <dd class="mono">
                                    #{payload().requestId} ({detail().requestState})
                                  </dd>
                                  <dt>Channel point</dt>
                                  <dd class="mono">{payload().channelPoint}</dd>
                                  <dt>lnd list</dt>
                                  <dd class="mono">{payload().channel.list}</dd>
                                  <dt>Capacity</dt>
                                  <dd>
                                    {formatSat(payload().channel.capacitySat)}{" "}
                                    <span class="panel-meta">
                                      (attempt capacity: {formatSat(detail().openAttempt.capacitySat)})
                                    </span>
                                  </dd>
                                  <dt>Opened by</dt>
                                  <dd class="mono">{payload().channel.initiator}</dd>
                                  <dt>Dunder judgement</dt>
                                  <dd>
                                    <span
                                      class={[
                                        "status-pill",
                                        judgementTone(payload().channel.judgement),
                                      ]}
                                    >
                                      {judgementLabel(payload().channel.judgement)}
                                    </span>{" "}
                                    <span class="mono panel-meta">
                                      {payload().channel.judgement}
                                    </span>
                                  </dd>
                                  <dt>Note as stored</dt>
                                  <dd class="wrap-text">{payload().note}</dd>
                                </dl>

                                <div class="action-trigger-row">
                                  <span class="panel-meta">
                                    lnd channel rows as of {loadedAt() ?? "—"}. Dunder checks lnd
                                    again when you confirm.
                                  </span>
                                  <button
                                    type="button"
                                    class="btn btn-xs"
                                    disabled={loading() || isSending()}
                                    onClick={() => setReloadTick((n) => n + 1)}
                                  >
                                    {loading() ? "Loading…" : "Load again"}
                                  </button>
                                </div>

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
                                    disabled={
                                      isSending() || loading() || confirmDelay.coolingDown()
                                    }
                                    data-confirm={payload().kind}
                                    onClick={(e) => void handleConfirmSend(e)}
                                  >
                                    {isSending()
                                      ? "Sending…"
                                      : payload().kind === "acknowledge"
                                        ? "Acknowledge channel"
                                        : "Mark attempt opened"}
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
              </div>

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
                                <th>Actions</th>
                              </tr>
                            </thead>
                            <tbody>
                              <For each={detail().channels}>
                                {(ch) => {
                                  const rowActions = () =>
                                    getChannelRowActions(
                                      detail(),
                                      ch,
                                      availability() ?? undefined,
                                    );
                                  return (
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
                                      <td>
                                        <div class="row-actions-cell">
                                          <Show when={rowActions().acknowledge}>
                                            <button
                                              type="button"
                                              class="btn btn-xs"
                                              disabled={
                                                formState()?.phase === "sending" || unknownLocked()
                                              }
                                              data-open-action="acknowledge"
                                              data-channel-point={ch.channelPoint ?? ""}
                                              onClick={() => openChannelAction("acknowledge", ch)}
                                            >
                                              Acknowledge…
                                            </button>
                                          </Show>
                                          <Show when={rowActions().markOpened}>
                                            <button
                                              type="button"
                                              class="btn btn-xs"
                                              disabled={
                                                formState()?.phase === "sending" || unknownLocked()
                                              }
                                              data-open-action="mark-opened"
                                              data-channel-point={ch.channelPoint ?? ""}
                                              onClick={() => openChannelAction("mark-opened", ch)}
                                            >
                                              Mark opened…
                                            </button>
                                          </Show>
                                          <Show
                                            when={
                                              !rowActions().acknowledge && !rowActions().markOpened
                                            }
                                          >
                                            <span class="panel-meta">
                                              {rowActions().note ?? "—"}
                                            </span>
                                          </Show>
                                        </div>
                                      </td>
                                    </tr>
                                  );
                                }}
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
