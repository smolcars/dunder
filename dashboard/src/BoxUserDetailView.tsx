import { For, Show, createEffect, createMemo, createSignal, onSettled } from "solid-js";

import { formatInteger, formatMsatAsSat } from "./amounts.ts";
import {
  type AdminIdentity,
  ApiError,
  type BoxUserDetailResponse,
  type RemoveBoxUserResponse,
  type SetBoxUserBlockedResponse,
  getBoxUserDetail,
  removeBoxUser,
  setBoxUserBlocked,
} from "./api.ts";
import { boxPaymentStateTone, boxWithdrawalStateTone } from "./badges.ts";
import { getBoxUserRemoveEligibility } from "./boxRules.ts";
import { CopyButton } from "./CopyButton.tsx";
import { shortenMiddle } from "./ids.ts";
import { describeLoadError } from "./loadError.ts";
import {
  boxActionsHash,
  boxPaymentsHash,
  boxUsersHash,
  boxWithdrawalsHash,
} from "./router.ts";
import { RequestGuard } from "./stale.ts";
import { SubmissionTracker } from "./submissionToken.ts";
import { formatClockTime, formatLocalDateTime } from "./time.ts";
import type { PendingUnknownOutcome, UnknownOutcomeStore } from "./unknownOutcomes.ts";
import { formatPubkeyGroups, validateOptionalNote } from "./validation.ts";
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

export interface BoxUserDetailViewProps {
  readonly id: number;
  readonly custodialEnabled: boolean;
  readonly actingAdmin: AdminIdentity;
  readonly unknownOutcomes: UnknownOutcomeStore;
  readonly onLoaded: () => void;
  readonly onActingAdminMismatch: () => void;
}

type UserActionKind = "block" | "unblock" | "remove";

interface UserActionDraft {
  readonly kind: UserActionKind;
  readonly openedBlocked: boolean;
  readonly note: string;
}

interface UserActionPayload {
  readonly kind: UserActionKind;
  readonly userId: number;
  readonly alias: string;
  readonly pubkey: string;
  readonly note: string | null;
  readonly actingAdmin: AdminIdentity;
}

type UserActionResult = SetBoxUserBlockedResponse | RemoveBoxUserResponse;
type UserActionFormState = WriteFormState<UserActionDraft, UserActionPayload, UserActionResult>;

export function BoxUserDetailView(props: BoxUserDetailViewProps) {
  const [data, setData] = createSignal<BoxUserDetailResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [notFoundAfterRemove, setNotFoundAfterRemove] = createSignal(false);
  const [removed, setRemoved] = createSignal<RemoveBoxUserResponse | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);

  const unknownOutcomes = props.unknownOutcomes;
  const target = () => ({ page: "box-user" as const, id: props.id });
  const initialUnknown = unknownOutcomes.get(target());

  let currentForm: UserActionFormState | null = null;
  const [formState, setFormStateSignal] = createSignal<UserActionFormState | null>(null);
  const [noteError, setNoteError] = createSignal<string | null>(null);
  const [writeNotice, setWriteNotice] = createSignal<PageWriteNotice | null>(initialUnknown);
  const [unknownLocked, setUnknownLocked] = createSignal(initialUnknown !== null);
  const [reloadingAfterUnknown, setReloadingAfterUnknown] = createSignal(false);

  const guard = new RequestGuard();
  const confirmDelay = createConfirmDelay();
  const submissions = new SubmissionTracker();
  let pendingUnknownUnlock = false;

  const setForm = (next: UserActionFormState | null): void => {
    currentForm = next;
    setFormStateSignal(next);
  };

  onSettled(() => () => {
    guard.dispose();
    confirmDelay.dispose();
    submissions.dispose();
  });

  const runLoad = async (id: number, unlockUnknown = false): Promise<void> => {
    const key = `box-user:${id}`;
    const { stamp, signal } = guard.begin(key);
    if (unlockUnknown) {
      pendingUnknownUnlock = true;
      setReloadingAfterUnknown(true);
    }
    setError(null);
    setNotFoundAfterRemove(false);
    setLoading(true);

    try {
      const resp = await getBoxUserDetail(id, signal);
      if (!guard.isCurrent(stamp)) {
        return;
      }
      props.onLoaded();
      setData(resp);
      setError(null);
      setLoadedAt(formatClockTime(new Date()));
      setLoading(false);

      if (pendingUnknownUnlock) {
        pendingUnknownUnlock = false;
        unknownOutcomes.clear({ page: "box-user", id });
        setUnknownLocked(false);
        setReloadingAfterUnknown(false);
      }

      // Close any open form if the user's state changed so the action no longer applies.
      if (
        currentForm !== null &&
        (currentForm.phase === "editing" ||
          currentForm.phase === "refused" ||
          currentForm.phase === "reviewing")
      ) {
        const { kind, openedBlocked } = currentForm.draft;
        const removeElig = getBoxUserRemoveEligibility(resp);
        const stillApplicable =
          kind === "block"
            ? !resp.user.blocked && !openedBlocked
            : kind === "unblock"
              ? resp.user.blocked && openedBlocked
              : removeElig.offered;
        if (!stillApplicable) {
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
            subject: `User #${id}`,
            summary:
              "This user changed while the form was open. The form was closed and nothing more was sent.",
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
      const is404 = err instanceof ApiError && err.httpStatus === 404 && err.code === "NOT_FOUND";
      if (pendingUnknownUnlock) {
        pendingUnknownUnlock = false;
        setReloadingAfterUnknown(false);
        if (is404) {
          unknownOutcomes.clear({ page: "box-user", id });
          setUnknownLocked(false);
          setNotFoundAfterRemove(true);
        }
      }
      const message = describeLoadError(err, `Failed to load user #${id} from Dunder.`);
      if (message !== null) {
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
      if (removed() !== null) {
        return;
      }
      void runLoad(params.id);
    },
  );

  const removeEligibility = createMemo(() => {
    const d = data();
    return d !== null ? getBoxUserRemoveEligibility(d) : null;
  });

  const openAction = (kind: UserActionKind): void => {
    const d = data();
    if (d === null || unknownLocked()) {
      return;
    }
    submissions.invalidate();
    confirmDelay.clear();
    setNoteError(null);
    setForm(
      createEditingState<UserActionDraft>({
        kind,
        openedBlocked: d.user.blocked,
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
    const d = data();
    if (
      d === null ||
      currentForm === null ||
      (currentForm.phase !== "editing" && currentForm.phase !== "refused")
    ) {
      return;
    }
    const noteCheck = validateOptionalNote(currentForm.draft.note);
    if (!noteCheck.ok) {
      setNoteError(noteCheck.error);
      return;
    }
    setNoteError(null);
    confirmDelay.start();
    setForm(
      enterReview(currentForm, {
        kind: currentForm.draft.kind,
        userId: d.user.id,
        alias: d.user.alias,
        pubkey: d.user.pubkey,
        note: noteCheck.value,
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

    const outcome =
      payload.kind === "remove"
        ? await removeBoxUser(payload.userId, payload.note, payload.actingAdmin.pubkey)
        : await setBoxUserBlocked(
            payload.userId,
            payload.kind === "block",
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
      if (payload.kind === "remove") {
        const removedResp = outcome.data as RemoveBoxUserResponse;
        setRemoved(removedResp);
        setWriteNotice({
          kind: "done",
          badge: "Recorded",
          subject: `User #${removedResp.userId} (${removedResp.alias})`,
          summary: "User removed. Any active connection was closed and the alias is now free.",
          actionId: removedResp.action.id,
        });
        return;
      }
      const blockedResp = outcome.data as SetBoxUserBlockedResponse;
      if (!blockedResp.changed) {
        setWriteNotice({
          kind: "done",
          badge: "Already so",
          subject: `User #${payload.userId} (${payload.alias})`,
          summary: blockedResp.user.blocked
            ? "User was already blocked; this request changed nothing."
            : "User was already unblocked; this request changed nothing.",
        });
      } else {
        setWriteNotice({
          kind: "done",
          badge: "Recorded",
          subject: `User #${payload.userId} (${payload.alias})`,
          summary: blockedResp.user.blocked
            ? "User blocked. Any active connection was closed; they cannot connect or receive payments, and can still check their balance and withdraw."
            : "User unblocked. They can connect and receive payments again.",
          actionId: blockedResp.action?.id ?? null,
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
      if (refusalMayFollowRecordedCopy(outcome) || outcome.code === "USER_HAS_RECORDS") {
        setReloadTick((n) => n + 1);
      }
      return;
    }

    finishSendUnknown(currentForm!, outcome.message);
    setForm(null);
    const unknownNotice: PendingUnknownOutcome = {
      kind: "unknown",
      badge: "Outcome not known",
      subject: `User #${payload.userId} (${payload.alias})`,
      summary: formatUnknownOutcomeMessage("box-user"),
    };
    unknownOutcomes.set({ page: "box-user", id: payload.userId }, unknownNotice);
    setUnknownLocked(true);
    setWriteNotice(unknownNotice);
    setReloadTick((n) => n + 1);
  };

  const actionHeading = (kind: UserActionKind): string => {
    switch (kind) {
      case "block":
        return "Block user";
      case "unblock":
        return "Unblock user";
      case "remove":
        return "Remove user";
    }
  };

  const actionConsequence = (kind: UserActionKind): string => {
    switch (kind) {
      case "block":
        return "A blocked user cannot connect (any active connection is closed immediately) and cannot receive payments via LNURL-pay in wallet or custodial mode. They can still check their balance and withdraw, and custodial payments already made are still credited.";
      case "unblock":
        return "Unblocking allows this user to connect their wallet and receive payments via LNURL-pay again.";
      case "remove":
        return "Removing deletes this user record, closes any active connection, and frees their alias for future registration. This cannot be undone.";
    }
  };

  return (
    <div class="detail-stack">
      <div class="breadcrumb">
        <a href={boxUsersHash({})}>← Users</a>
      </div>

      <div class="toolbar">
        <div class="toolbar-heading">
          <h2 class="page-title">
            User #{props.id}
            <Show when={data()}>
              {(d) => (
                <>
                  {" "}
                  <span class="mono">({d().user.alias})</span>
                </>
              )}
            </Show>
          </h2>
          <Show when={data()}>
            {(d) => (
              <span class="inline-badges">
                <span
                  class={[
                    "status-pill",
                    d().user.blocked ? "status-danger" : "status-neutral",
                  ]}
                >
                  {d().user.blocked ? "Blocked" : "Active"}
                </span>
                <span
                  class={[
                    "status-pill",
                    d().user.connected ? "status-ok" : "status-neutral",
                  ]}
                >
                  {d().user.connected ? "Connected" : "Offline"}
                </span>
              </span>
            )}
          </Show>
          <Show when={loadedAt() && removed() === null}>
            {(time) => <span class="panel-meta">As of {time()}</span>}
          </Show>
        </div>
        <Show when={removed() === null}>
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
        </Show>
      </div>

      <Show when={writeNotice()}>
        <WriteOutcomeBanner
          notice={writeNotice()}
          onDismiss={unknownLocked() ? undefined : () => setWriteNotice(null)}
          onLoadAgain={
            unknownLocked() ? () => void runLoad(props.id, true) : undefined
          }
          loadingAgain={reloadingAfterUnknown()}
        />
      </Show>

      <Show when={removed()}>
        {(rem) => (
          <section class="panel">
            <p>
              User <span class="mono">#{rem().userId}</span> (
              <span class="mono">{rem().alias}</span>) has been removed.
            </p>
            <p>
              <a href={boxUsersHash({})}>Return to Users</a> ·{" "}
              <a href={boxActionsHash(null)}>View Lightning Box actions</a>
            </p>
          </section>
        )}
      </Show>

      <Show when={removed() === null && error()}>
        {(msg) => (
          <section class="panel" role="alert">
            <div class="alert alert-danger">
              <span class="badge">Load failed</span>
              <span class="alert-body">
                {msg()}
                <Show when={notFoundAfterRemove()}>
                  {" "}
                  If you had just tried to remove this user, check{" "}
                  <a class="alert-link" href={boxActionsHash(null)}>
                    Lightning Box actions
                  </a>{" "}
                  to confirm whether the removal was recorded.
                </Show>
              </span>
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

      <Show when={removed() === null && error() === null}>
        <Show
          when={data()}
          fallback={
            <section class="panel">
              <p class="muted">Loading user #{props.id}…</p>
            </section>
          }
        >
          {(detail) => (
            <div class="detail-stack">
              {/* User fields */}
              <section class="panel" aria-labelledby="box-user-details-heading">
                <div class="panel-header">
                  <h3 id="box-user-details-heading" class="panel-title">
                    Account details
                  </h3>
                </div>
                <dl class="kv-list kv-list-wide">
                  <dt>User ID</dt>
                  <dd class="mono">#{detail().user.id}</dd>
                  <dt>Alias</dt>
                  <dd class="mono">{detail().user.alias}</dd>
                  <dt>Public key</dt>
                  <dd>
                    <div class="copy-row">
                      <span class="mono">{detail().user.pubkey}</span>
                      <CopyButton value={detail().user.pubkey} label="Copy user public key" />
                    </div>
                  </dd>
                  <dt>Blocked</dt>
                  <dd>{detail().user.blocked ? "Yes (blocked)" : "No"}</dd>
                  <dt>Connected</dt>
                  <dd>{detail().user.connected ? "Connected now" : "Offline"}</dd>
                  <dt>Balance</dt>
                  <dd>
                    <strong>{formatMsatAsSat(detail().user.balanceMsat)}</strong>{" "}
                    <span class="panel-meta mono">
                      ({formatInteger(detail().user.balanceMsat)} msat)
                    </span>
                  </dd>
                  <dt>Created</dt>
                  <dd>{formatLocalDateTime(detail().user.createdAt)}</dd>
                </dl>
              </section>

              {/* Operator actions: Block / Unblock / Remove */}
              <section class="panel" aria-labelledby="box-user-actions-heading">
                <div class="panel-header">
                  <h3 id="box-user-actions-heading" class="panel-title">
                    Operator actions
                  </h3>
                </div>

                <Show when={formState() === null}>
                  <div class="detail-stack">
                    <div class="action-trigger-row">
                      <Show
                        when={detail().user.blocked}
                        fallback={
                          <button
                            type="button"
                            class="btn btn-sm"
                            disabled={unknownLocked()}
                            data-open-action="box-user-block"
                            onClick={() => openAction("block")}
                          >
                            Block user…
                          </button>
                        }
                      >
                        <button
                          type="button"
                          class="btn btn-sm"
                          disabled={unknownLocked()}
                          data-open-action="box-user-unblock"
                          onClick={() => openAction("unblock")}
                        >
                          Unblock user…
                        </button>
                      </Show>

                      <Show when={removeEligibility()?.offered === true}>
                        <button
                          type="button"
                          class="btn btn-danger btn-sm"
                          disabled={unknownLocked()}
                          data-open-action="box-user-remove"
                          onClick={() => openAction("remove")}
                        >
                          Remove user…
                        </button>
                      </Show>
                    </div>

                    <Show when={removeEligibility() !== null && !removeEligibility()!.offered}>
                      <ul class="action-unavailable-list">
                        <li>
                          {(
                            removeEligibility() as {
                              readonly offered: false;
                              readonly reason: string;
                            }
                          ).reason}
                        </li>
                      </ul>
                    </Show>
                  </div>
                </Show>

                <Show when={formState()}>
                  {(form) => (
                    <div>
                      <Show when={form().phase === "editing" || form().phase === "refused"}>
                        {(() => {
                          const editing = () =>
                            form() as Extract<
                              UserActionFormState,
                              { phase: "editing" | "refused" }
                            >;
                          return (
                            <div
                              class="action-card"
                              data-form={`box-user-${editing().draft.kind}`}
                            >
                              <div class="action-card-header">
                                <h4 class="action-card-title">
                                  {actionHeading(editing().draft.kind)}
                                </h4>
                                <button
                                  type="button"
                                  class="btn btn-xs"
                                  onClick={closeAction}
                                >
                                  Cancel
                                </button>
                              </div>

                              <p class="form-hint">{actionConsequence(editing().draft.kind)}</p>

                              <Show when={form().phase === "refused"}>
                                <RefusalAlert
                                  refusal={
                                    (form() as Extract<UserActionFormState, { phase: "refused" }>)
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
                                <NoteField
                                  id="box-user-action-note"
                                  label="Note (optional)"
                                  value={editing().draft.note}
                                  required={false}
                                  placeholder="Optional reason for this action"
                                  error={noteError()}
                                  disabled={false}
                                  onInput={handleNoteInput}
                                  onEnter={handleReview}
                                />
                                <div class="form-actions">
                                  <button
                                    type="button"
                                    class="btn btn-sm"
                                    onClick={closeAction}
                                  >
                                    Cancel
                                  </button>
                                  <button type="submit" class="btn btn-primary btn-sm">
                                    Review {actionHeading(editing().draft.kind).toLowerCase()}…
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
                            (
                              form() as Extract<
                                UserActionFormState,
                                { phase: "reviewing" | "sending" }
                              >
                            ).payload;
                          const isSending = () => form().phase === "sending";
                          const isDanger = () =>
                            payload().kind === "remove" || payload().kind === "block";
                          return (
                            <div
                              ref={focusOnMount}
                              tabindex={-1}
                              class={[
                                "review-box",
                                "focus-panel",
                                { "review-box-danger": isDanger() },
                              ]}
                              data-review={`box-user-${payload().kind}`}
                            >
                              <h4 class="review-heading">
                                Confirm {actionHeading(payload().kind).toLowerCase()}
                              </h4>
                              <p
                                class={[
                                  "review-consequence",
                                  { "review-consequence-warn": payload().kind === "unblock" },
                                ]}
                              >
                                {actionConsequence(payload().kind)}
                              </p>

                              <dl class="kv-list review-kv">
                                <dt>User</dt>
                                <dd class="mono">
                                  #{payload().userId} ({payload().alias})
                                </dd>
                                <dt>Public key</dt>
                                <dd class="pubkey-grouped">
                                  {formatPubkeyGroups(payload().pubkey)}
                                </dd>
                                <dt>Action</dt>
                                <dd>{actionHeading(payload().kind)}</dd>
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
                                  class={[
                                    "btn",
                                    "btn-sm",
                                    isDanger() ? "btn-danger" : "btn-primary",
                                  ]}
                                  disabled={isSending() || confirmDelay.coolingDown() || loading()}
                                  data-confirm={`box-user-${payload().kind}`}
                                  onClick={(e) => void handleConfirmSend(e)}
                                >
                                  {isSending() ? "Sending…" : actionHeading(payload().kind)}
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

              {/* Newest payments (shown when custodial is enabled) */}
              <Show when={props.custodialEnabled}>
                <section class="panel" aria-labelledby="box-user-payments-heading">
                  <div class="panel-header">
                    <h3 id="box-user-payments-heading" class="panel-title">
                      Newest payments
                    </h3>
                    <a
                      class="btn btn-sm"
                      href={boxPaymentsHash({ userId: detail().user.id })}
                    >
                      All payments for user →
                    </a>
                  </div>

                  <Show when={detail().paymentsTruncated}>
                    <div class="alert alert-warn section-alert" role="status">
                      <span class="badge">Truncated</span>
                      <span class="alert-body">
                        Only the 20 newest payments are shown here.{" "}
                        <a
                          class="alert-link"
                          href={boxPaymentsHash({ userId: detail().user.id })}
                        >
                          View all payments for this user →
                        </a>
                      </span>
                    </div>
                  </Show>

                  <Show
                    when={detail().payments.length > 0}
                    fallback={<p class="muted">No custodial payments on record for this user.</p>}
                  >
                    <div class="table-wrap">
                      <table class="data-table data-table-dense">
                        <thead>
                          <tr>
                            <th>ID</th>
                            <th>State</th>
                            <th class="num">Amount</th>
                            <th class="num">Credited</th>
                            <th>Created</th>
                            <th>Updated</th>
                            <th>Action</th>
                          </tr>
                        </thead>
                        <tbody>
                          <For each={detail().payments}>
                            {(p) => (
                              <tr
                                class={{
                                  "row-danger": p.state === "review",
                                  "row-warn": p.state === "settled",
                                }}
                              >
                                <td class="mono nowrap">#{p.id}</td>
                                <td class="nowrap">
                                  <span class={["status-pill", boxPaymentStateTone(p.state)]}>
                                    {p.state}
                                  </span>
                                </td>
                                <td class="num">{formatMsatAsSat(p.amountMsat)}</td>
                                <td class="num">
                                  {p.creditedMsat !== null
                                    ? formatMsatAsSat(p.creditedMsat)
                                    : "—"}
                                </td>
                                <td class="ts-cell">{formatLocalDateTime(p.createdAt)}</td>
                                <td class="ts-cell">{formatLocalDateTime(p.updatedAt)}</td>
                                <td class="nowrap">
                                  <Show
                                    when={p.state === "review"}
                                    fallback={<span class="muted">—</span>}
                                  >
                                    <a
                                      href={boxPaymentsHash({
                                        state: "review",
                                        userId: detail().user.id,
                                      })}
                                    >
                                      Review in Payments →
                                    </a>
                                  </Show>
                                </td>
                              </tr>
                            )}
                          </For>
                        </tbody>
                      </table>
                    </div>
                  </Show>
                </section>

                {/* Newest withdrawals */}
                <section class="panel" aria-labelledby="box-user-withdrawals-heading">
                  <div class="panel-header">
                    <h3 id="box-user-withdrawals-heading" class="panel-title">
                      Newest withdrawals
                    </h3>
                    <a
                      class="btn btn-sm"
                      href={boxWithdrawalsHash({ userId: detail().user.id })}
                    >
                      All withdrawals for user →
                    </a>
                  </div>

                  <Show when={detail().withdrawalsTruncated}>
                    <div class="alert alert-warn section-alert" role="status">
                      <span class="badge">Truncated</span>
                      <span class="alert-body">
                        Only the 20 newest withdrawals are shown here.{" "}
                        <a
                          class="alert-link"
                          href={boxWithdrawalsHash({ userId: detail().user.id })}
                        >
                          View all withdrawals for this user →
                        </a>
                      </span>
                    </div>
                  </Show>

                  <Show
                    when={detail().withdrawals.length > 0}
                    fallback={<p class="muted">No withdrawals on record for this user.</p>}
                  >
                    <div class="table-wrap">
                      <table class="data-table data-table-dense">
                        <thead>
                          <tr>
                            <th>ID</th>
                            <th>State</th>
                            <th class="num">Amount</th>
                            <th>Payment hash</th>
                            <th>Failure</th>
                            <th>Unknown since</th>
                            <th>Created</th>
                            <th>Action</th>
                          </tr>
                        </thead>
                        <tbody>
                          <For each={detail().withdrawals}>
                            {(w) => (
                              <tr
                                class={{
                                  "row-danger": w.state === "unknown",
                                  "row-warn": w.state === "reserved" || w.state === "sent",
                                }}
                              >
                                <td class="mono nowrap">#{w.id}</td>
                                <td class="nowrap">
                                  <span class={["status-pill", boxWithdrawalStateTone(w.state)]}>
                                    {w.state}
                                  </span>
                                </td>
                                <td class="num">{formatMsatAsSat(w.amountMsat)}</td>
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
                                <td class="mono nowrap">
                                  {w.failure ?? <span class="muted">—</span>}
                                </td>
                                <td class="ts-cell">
                                  {w.unknownSince !== null
                                    ? formatLocalDateTime(w.unknownSince)
                                    : "—"}
                                </td>
                                <td class="ts-cell">{formatLocalDateTime(w.createdAt)}</td>
                                <td class="nowrap">
                                  <Show
                                    when={w.state === "unknown"}
                                    fallback={<span class="muted">—</span>}
                                  >
                                    <a
                                      href={boxWithdrawalsHash({
                                        state: "unknown",
                                        userId: detail().user.id,
                                      })}
                                    >
                                      Inspect in Withdrawals →
                                    </a>
                                  </Show>
                                </td>
                              </tr>
                            )}
                          </For>
                        </tbody>
                      </table>
                    </div>
                  </Show>
                </section>
              </Show>
            </div>
          )}
        </Show>
      </Show>
    </div>
  );
}
