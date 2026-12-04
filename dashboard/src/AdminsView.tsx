import { For, Show, createEffect, createSignal, onSettled } from "solid-js";

import {
  type AddAdminResponse,
  type AdminIdentity,
  type AdminRecord,
  type AdminsListResponse,
  type DeleteAdminResponse,
  addAdmin,
  getAdmins,
  removeAdmin,
} from "./api.ts";
import { CopyButton } from "./CopyButton.tsx";
import { shortenMiddle } from "./ids.ts";
import { describeLoadError } from "./loadError.ts";
import type { SelfRemovalOutcomeKind } from "./sessionGuard.ts";
import { RequestGuard } from "./stale.ts";
import { SubmissionTracker } from "./submissionToken.ts";
import { formatClockTime, formatLocalDateTime } from "./time.ts";
import type { PendingUnknownOutcome, UnknownOutcomeStore } from "./unknownOutcomes.ts";
import {
  MAX_ADMIN_NAME_BYTES,
  formatPubkeyGroups,
  trimLikeRust,
  utf8ByteLength,
  validateAdminName,
  validateAdminPubkey,
} from "./validation.ts";
import {
  formatUnknownOutcomeMessage,
  refusalMayFollowRecordedCopy,
} from "./writeErrors.ts";
import {
  ActingAdminLogLine,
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

export interface AdminsViewProps {
  readonly actingAdmin: AdminIdentity;
  readonly unknownOutcomes: UnknownOutcomeStore;
  /** Called after a load has succeeded: the server has counted it as activity. */
  readonly onLoaded: () => void;
  readonly onActingAdminMismatch: () => void;
  readonly onSelfRemovalStart: () => number;
  readonly onSelfRemovalFinish: (
    requestEpoch: number,
    outcomeKind: SelfRemovalOutcomeKind,
  ) => boolean;
}

interface AddAdminDraft {
  readonly pubkey: string;
  readonly name: string;
}

interface AddAdminPayload {
  readonly pubkey: string;
  readonly name: string;
  readonly actingAdmin: AdminIdentity;
}

interface RemoveAdminPayload {
  readonly target: AdminRecord;
  readonly actingAdmin: AdminIdentity;
}

type AddAdminFormState = WriteFormState<AddAdminDraft, AddAdminPayload, AddAdminResponse>;

type RemoveAdminFormState = WriteFormState<AdminRecord, RemoveAdminPayload, DeleteAdminResponse>;

export function AdminsView(props: AdminsViewProps) {
  // Capture the signed-in view's store once at creation so a late write answer can only
  // reach the store of the view tree it was sent from (which is retired on session change).
  const unknownOutcomes = props.unknownOutcomes;
  const initialUnknown = unknownOutcomes.get({ page: "admins" });
  const [data, setData] = createSignal<AdminsListResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);
  const [writeNotice, setWriteNotice] = createSignal<PageWriteNotice | null>(initialUnknown);
  const [unknownLocked, setUnknownLocked] = createSignal(initialUnknown !== null);
  const [reloadingAfterUnknown, setReloadingAfterUnknown] = createSignal(false);

  let unlockNextLoad = false;
  let currentAddForm: AddAdminFormState | null = null;
  const [addForm, setAddFormSignal] = createSignal<AddAdminFormState | null>(null);
  const [pubkeyError, setPubkeyError] = createSignal<string | null>(null);
  const [nameError, setNameError] = createSignal<string | null>(null);

  let currentRemoveForm: RemoveAdminFormState | null = null;
  const [removeForm, setRemoveFormSignal] = createSignal<RemoveAdminFormState | null>(null);

  const addConfirmDelay = createConfirmDelay();
  const removeConfirmDelay = createConfirmDelay();
  const addSubmissions = new SubmissionTracker();
  const removeSubmissions = new SubmissionTracker();

  const setAddForm = (next: AddAdminFormState | null): void => {
    currentAddForm = next;
    setAddFormSignal(next);
  };

  const setRemoveForm = (next: RemoveAdminFormState | null): void => {
    currentRemoveForm = next;
    setRemoveFormSignal(next);
  };

  const guard = new RequestGuard();

  onSettled(() => () => {
    addConfirmDelay.dispose();
    removeConfirmDelay.dispose();
    addSubmissions.dispose();
    removeSubmissions.dispose();
    guard.dispose();
  });

  const reconcileRemoveFormWithList = (resp: AdminsListResponse): void => {
    if (currentRemoveForm === null || currentRemoveForm.phase !== "reviewing") {
      return;
    }
    const target = currentRemoveForm.payload.target;
    const fresh = resp.admins.find((a) => a.pubkey === target.pubkey);
    if (fresh === undefined) {
      removeSubmissions.invalidate();
      removeConfirmDelay.clear();
      setRemoveForm(null);
      setWriteNotice({
        kind: "closed",
        badge: "Form closed",
        subject: "Admins",
        summary: `Admin "${target.name}" (${shortenMiddle(target.pubkey)}) is no longer in the list of admins. The removal review was closed and nothing was sent.`,
      });
      return;
    }
    if (fresh.name !== target.name || fresh.createdAt !== target.createdAt) {
      removeSubmissions.invalidate();
      removeConfirmDelay.clear();
      setRemoveForm(null);
      const renamedNote = fresh.name !== target.name ? ` (name is now "${fresh.name}")` : "";
      setWriteNotice({
        kind: "closed",
        badge: "Form closed",
        subject: "Admins",
        summary: `The record for admin "${target.name}" (${shortenMiddle(target.pubkey)}) changed while the removal review was open${renamedNote}. The review was closed and nothing was sent.`,
      });
      return;
    }
    // Unchanged after reload: restart the 600 ms confirm delay.
    removeConfirmDelay.start();
  };

  const runLoad = async (): Promise<void> => {
    const { stamp, signal } = guard.begin("admins");
    const unlockThisLoad = unlockNextLoad;
    unlockNextLoad = false;
    setError(null);
    setLoading(true);

    try {
      const resp = await getAdmins(signal);
      if (!guard.isCurrent(stamp)) {
        return;
      }
      props.onLoaded();
      setData(resp);
      setError(null);
      setLoadedAt(formatClockTime(new Date()));
      setLoading(false);
      if (unlockThisLoad) {
        unknownOutcomes.clear({ page: "admins" });
        setUnknownLocked(false);
        setReloadingAfterUnknown(false);
      }
      reconcileRemoveFormWithList(resp);
    } catch (err) {
      if (!guard.isCurrent(stamp)) {
        return;
      }
      const message = describeLoadError(err, "Failed to load admins from Dunder.");
      if (message !== null) {
        setData(null);
        setLoadedAt(null);
        setError(message);
        if (currentRemoveForm !== null && currentRemoveForm.phase !== "sending") {
          removeSubmissions.invalidate();
          removeConfirmDelay.clear();
          setRemoveForm(null);
        }
      }
      if (unlockThisLoad) {
        setReloadingAfterUnknown(false);
      }
      setLoading(false);
    }
  };

  createEffect(
    () => reloadTick(),
    () => {
      void runLoad();
    },
  );

  const isAnySending = (): boolean =>
    addForm()?.phase === "sending" || removeForm()?.phase === "sending";

  // --- Add admin flow ---

  const openAddForm = (): void => {
    if (isAnySending() || unknownLocked()) {
      return;
    }
    addSubmissions.invalidate();
    removeSubmissions.invalidate();
    addConfirmDelay.clear();
    removeConfirmDelay.clear();
    setRemoveForm(null);
    setPubkeyError(null);
    setNameError(null);
    setAddForm(createEditingState<AddAdminDraft>({ pubkey: "", name: "" }));
  };

  const closeAddForm = (): void => {
    if (currentAddForm?.phase === "sending") {
      return;
    }
    addSubmissions.invalidate();
    addConfirmDelay.clear();
    setPubkeyError(null);
    setNameError(null);
    setAddForm(null);
  };

  const handlePubkeyInput = (value: string): void => {
    if (currentAddForm === null) {
      return;
    }
    setPubkeyError(null);
    if (currentAddForm.phase === "editing" || currentAddForm.phase === "refused") {
      setAddForm(updateDraft(currentAddForm, { ...currentAddForm.draft, pubkey: value }));
    }
  };

  const handleNameInput = (value: string): void => {
    if (currentAddForm === null) {
      return;
    }
    setNameError(null);
    if (currentAddForm.phase === "editing" || currentAddForm.phase === "refused") {
      setAddForm(updateDraft(currentAddForm, { ...currentAddForm.draft, name: value }));
    }
  };

  const handleReviewAdd = (): void => {
    if (
      currentAddForm === null ||
      (currentAddForm.phase !== "editing" && currentAddForm.phase !== "refused")
    ) {
      return;
    }
    const pubkeyCheck = validateAdminPubkey(currentAddForm.draft.pubkey);
    const nameCheck = validateAdminName(currentAddForm.draft.name);

    setPubkeyError(pubkeyCheck.ok ? null : pubkeyCheck.error);
    setNameError(nameCheck.ok ? null : nameCheck.error);

    if (!pubkeyCheck.ok || !nameCheck.ok) {
      return;
    }

    addConfirmDelay.start();
    setAddForm(
      enterReview(currentAddForm, {
        pubkey: pubkeyCheck.value,
        name: nameCheck.value,
        actingAdmin: props.actingAdmin,
      }),
    );
  };

  const handleConfirmAdd = async (event: MouseEvent): Promise<void> => {
    if (currentAddForm === null || loading()) {
      return;
    }
    if (!addConfirmDelay.allowClick(event.detail)) {
      return;
    }
    const started = beginSend(currentAddForm);
    if (!started.accepted) {
      return;
    }
    const token = addSubmissions.begin();
    if (token === null) {
      return;
    }
    addConfirmDelay.clear();
    setAddForm(started.nextState);
    const payload = started.payload;

    const outcome = await addAdmin(payload.pubkey, payload.name, payload.actingAdmin.pubkey);
    if (!addSubmissions.isCurrent(token)) {
      return;
    }
    if (outcome.kind === "unauthorized") {
      return;
    }
    if (outcome.kind === "done") {
      finishSendDone(currentAddForm!, outcome.data);
      setAddForm(null);
      setWriteNotice({
        kind: "done",
        badge: "Added",
        subject: "Admins",
        summary: `Added admin "${outcome.data.admin.name}" (${shortenMiddle(outcome.data.admin.pubkey)}). Written to Dunder's server log.`,
      });
      setReloadTick((n) => n + 1);
      return;
    }
    if (outcome.kind === "refused") {
      if (outcome.code === "ACTING_ADMIN_MISMATCH") {
        setAddForm(null);
        props.onActingAdminMismatch();
        return;
      }
      setAddForm(
        finishSendRefused(currentAddForm!, {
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
    finishSendUnknown(currentAddForm!, outcome.message);
    setAddForm(null);
    const unknownNotice: PendingUnknownOutcome = {
      kind: "unknown",
      badge: "Outcome not known",
      subject: `Add admin "${payload.name}"`,
      summary: formatUnknownOutcomeMessage("admins"),
    };
    unknownOutcomes.set({ page: "admins" }, unknownNotice);
    setUnknownLocked(true);
    setWriteNotice(unknownNotice);
    setReloadTick((n) => n + 1);
  };

  // --- Remove admin flow ---

  const openRemoveReview = (admin: AdminRecord, clickDetail: number): void => {
    if (clickDetail > 1) {
      return;
    }
    if (isAnySending() || unknownLocked() || currentRemoveForm !== null) {
      return;
    }
    addSubmissions.invalidate();
    removeSubmissions.invalidate();
    addConfirmDelay.clear();
    setAddForm(null);
    setPubkeyError(null);
    setNameError(null);
    const editing = createEditingState<AdminRecord>(admin);
    removeConfirmDelay.start();
    setRemoveForm(enterReview(editing, { target: admin, actingAdmin: props.actingAdmin }));
  };

  const closeRemoveForm = (): void => {
    if (currentRemoveForm?.phase === "sending") {
      return;
    }
    removeSubmissions.invalidate();
    removeConfirmDelay.clear();
    setRemoveForm(null);
  };

  const handleConfirmRemove = async (event: MouseEvent): Promise<void> => {
    if (currentRemoveForm === null || loading()) {
      return;
    }
    if (!removeConfirmDelay.allowClick(event.detail)) {
      return;
    }
    const started = beginSend(currentRemoveForm);
    if (!started.accepted) {
      return;
    }
    const token = removeSubmissions.begin();
    if (token === null) {
      return;
    }
    removeConfirmDelay.clear();
    setRemoveForm(started.nextState);
    const { target, actingAdmin } = started.payload;
    const isSelf = target.pubkey === actingAdmin.pubkey;
    const selfRemovalEpoch = isSelf ? props.onSelfRemovalStart() : null;

    const outcome = await removeAdmin(target.pubkey, actingAdmin.pubkey, !isSelf);
    if (selfRemovalEpoch !== null) {
      // Always settle self-removal tracking even if the view was disposed while in flight.
      const transitioned = props.onSelfRemovalFinish(selfRemovalEpoch, outcome.kind);
      if (transitioned) {
        return;
      }
    }
    if (!removeSubmissions.isCurrent(token)) {
      return;
    }
    if (outcome.kind === "unauthorized") {
      return;
    }
    if (outcome.kind === "done") {
      finishSendDone(currentRemoveForm!, outcome.data);
      setRemoveForm(null);
      setWriteNotice({
        kind: "done",
        badge: "Removed",
        subject: "Admins",
        summary: `Removed admin "${target.name}" (${shortenMiddle(target.pubkey)}). All active sessions for that key were revoked and the change was written to Dunder's server log.`,
      });
      setReloadTick((n) => n + 1);
      return;
    }
    if (outcome.kind === "refused") {
      if (outcome.code === "ACTING_ADMIN_MISMATCH") {
        setRemoveForm(null);
        props.onActingAdminMismatch();
        return;
      }
      setRemoveForm(
        finishSendRefused(currentRemoveForm!, {
          httpStatus: outcome.httpStatus,
          code: outcome.code,
          explanation: outcome.explanation,
          reason: outcome.reason,
        }),
      );
      // `LAST_ADMIN` means the list on screen is out of date (another admin was removed
      // since it was loaded), so it is loaded again too, without the note.
      if (refusalMayFollowRecordedCopy(outcome) || outcome.code === "LAST_ADMIN") {
        setReloadTick((n) => n + 1);
      }
      return;
    }
    finishSendUnknown(currentRemoveForm!, outcome.message);
    setRemoveForm(null);
    const unknownNotice: PendingUnknownOutcome = {
      kind: "unknown",
      badge: "Outcome not known",
      subject: `Remove admin "${target.name}"`,
      summary: formatUnknownOutcomeMessage("admins"),
    };
    unknownOutcomes.set({ page: "admins" }, unknownNotice);
    setUnknownLocked(true);
    setWriteNotice(unknownNotice);
    setReloadTick((n) => n + 1);
  };

  return (
    <div class="detail-stack">
      <div class="toolbar">
        <div class="toolbar-heading">
          <h2 class="page-title">Admins</h2>
          <Show when={loadedAt()}>
            {(time) => <span class="panel-meta">As of {time()}</span>}
          </Show>
        </div>
        <div class="refresh-controls">
          <button
            type="button"
            class="btn btn-primary btn-sm"
            disabled={addForm() !== null || isAnySending() || unknownLocked()}
            data-open-action="add-admin"
            onClick={openAddForm}
          >
            Add admin…
          </button>
          <button
            type="button"
            class="btn btn-sm"
            disabled={loading() || isAnySending()}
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

      {/* Add admin form / review */}
      <Show when={addForm()}>
        {(form) => (
          <section aria-label="Add admin">
            <Show when={form().phase === "editing" || form().phase === "refused"}>
              {(() => {
                const draft = () =>
                  (form() as Extract<AddAdminFormState, { phase: "editing" | "refused" }>).draft;
                const nameBytes = () => utf8ByteLength(trimLikeRust(draft().name));
                return (
                  <div
                    ref={focusOnMount}
                    tabindex={-1}
                    class="action-card focus-panel"
                    data-form="add-admin"
                  >
                    <div class="action-card-header">
                      <h3 class="action-card-title">Add admin</h3>
                      <button type="button" class="btn btn-xs" onClick={closeAddForm}>
                        Cancel
                      </button>
                    </div>

                    <Show when={form().phase === "refused"}>
                      <RefusalAlert
                        refusal={
                          (form() as Extract<AddAdminFormState, { phase: "refused" }>).refusal
                        }
                      />
                    </Show>

                    <form
                      class="action-form"
                      onSubmit={(e) => {
                        e.preventDefault();
                        handleReviewAdd();
                      }}
                    >
                      <div class="form-field">
                        <label class="filter-label" for="admin-pubkey">
                          Public key (66 lower-case hex characters, starting with 02 or 03)
                        </label>
                        <input
                          id="admin-pubkey"
                          type="text"
                          autocomplete="off"
                          spellcheck={false}
                          class="input mono"
                          placeholder="02…"
                          value={draft().pubkey}
                          aria-invalid={pubkeyError() !== null ? "true" : undefined}
                          onInput={(e) => handlePubkeyInput(e.currentTarget.value)}
                        />
                        <Show when={pubkeyError()}>
                          {(err) => (
                            <p class="field-error" role="alert">
                              {err()}
                            </p>
                          )}
                        </Show>
                      </div>

                      <div class="form-field">
                        <div class="form-label-row">
                          <label class="filter-label" for="admin-name">
                            Name (required)
                          </label>
                          <span
                            class={[
                              "byte-count",
                              { "byte-count-over": nameBytes() > MAX_ADMIN_NAME_BYTES },
                            ]}
                          >
                            {nameBytes()} / {MAX_ADMIN_NAME_BYTES} UTF-8 bytes
                          </span>
                        </div>
                        <input
                          id="admin-name"
                          type="text"
                          autocomplete="off"
                          class="input"
                          placeholder="e.g. Bob"
                          value={draft().name}
                          aria-invalid={nameError() !== null ? "true" : undefined}
                          onInput={(e) => handleNameInput(e.currentTarget.value)}
                        />
                        <Show when={nameError()}>
                          {(err) => (
                            <p class="field-error" role="alert">
                              {err()}
                            </p>
                          )}
                        </Show>
                      </div>

                      <div class="form-actions">
                        <button type="button" class="btn btn-sm" onClick={closeAddForm}>
                          Cancel
                        </button>
                        <button type="submit" class="btn btn-primary btn-sm">
                          Review new admin…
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
                  (form() as Extract<AddAdminFormState, { phase: "reviewing" | "sending" }>)
                    .payload;
                const isSending = () => form().phase === "sending";
                return (
                  <div
                    ref={focusOnMount}
                    tabindex={-1}
                    class="review-box review-box-danger focus-panel"
                    data-review="add-admin"
                  >
                    <h3 class="review-heading">Confirm adding admin</h3>

                    <p class="review-consequence">
                      Whoever holds this key can sign in and take every action in this dashboard.
                    </p>

                    <dl class="kv-list kv-list-wide review-kv">
                      <dt>Name</dt>
                      <dd>{payload().name}</dd>
                      <dt>Public key (grouped)</dt>
                      <dd class="pubkey-grouped">{formatPubkeyGroups(payload().pubkey)}</dd>
                      <dt>Public key (full)</dt>
                      <dd class="mono">{payload().pubkey}</dd>
                    </dl>

                    <ActingAdminLogLine admin={payload().actingAdmin} />

                    <div class="form-actions">
                      <button
                        type="button"
                        class="btn btn-sm"
                        disabled={isSending()}
                        onClick={() => {
                          if (currentAddForm !== null) {
                            addConfirmDelay.clear();
                            setAddForm(backToEditing(currentAddForm));
                          }
                        }}
                      >
                        Back to edit
                      </button>
                      <button
                        type="button"
                        class="btn btn-sm btn-danger"
                        disabled={isSending() || loading() || addConfirmDelay.coolingDown()}
                        data-confirm="add-admin"
                        onClick={(e) => void handleConfirmAdd(e)}
                      >
                        {isSending() ? "Sending…" : `Add admin "${payload().name}"`}
                      </button>
                    </div>
                  </div>
                );
              })()}
            </Show>
          </section>
        )}
      </Show>

      {/* Remove admin review / refusal */}
      <Show when={removeForm()}>
        {(form) => (
          <section aria-label="Remove admin">
            <Show when={form().phase === "refused"}>
              {(() => {
                const target = () =>
                  (form() as Extract<RemoveAdminFormState, { phase: "refused" }>).draft;
                const refusal = () =>
                  (form() as Extract<RemoveAdminFormState, { phase: "refused" }>).refusal;
                return (
                  <div class="action-card" data-form="remove-admin-refused">
                    <div class="action-card-header">
                      <h3 class="action-card-title">
                        Could not remove admin &quot;{target().name}&quot;
                      </h3>
                      <button type="button" class="btn btn-xs" onClick={closeRemoveForm}>
                        Close
                      </button>
                    </div>
                    <RefusalAlert refusal={refusal()} />
                    <div class="form-actions">
                      <button type="button" class="btn btn-sm" onClick={closeRemoveForm}>
                        Close
                      </button>
                    </div>
                  </div>
                );
              })()}
            </Show>

            <Show when={form().phase === "reviewing" || form().phase === "sending"}>
              {(() => {
                const payload = () =>
                  (form() as Extract<RemoveAdminFormState, { phase: "reviewing" | "sending" }>)
                    .payload;
                const target = () => payload().target;
                const isSending = () => form().phase === "sending";
                const isSelf = () => target().pubkey === payload().actingAdmin.pubkey;
                return (
                  <div
                    ref={focusOnMount}
                    tabindex={-1}
                    class="review-box review-box-danger focus-panel"
                    data-review="remove-admin"
                  >
                    <h3 class="review-heading">
                      {isSelf()
                        ? "Confirm removing your own admin key"
                        : `Confirm removing admin "${target().name}"`}
                    </h3>

                    <p class="review-consequence">
                      {isSelf()
                        ? "You are removing your own admin key. You will be signed out at once and will not be able to sign back in unless another admin or the CLI adds your key again."
                        : "Removing this admin revokes all of their active sessions at once. Their past recorded actions stay in the audit log."}
                    </p>

                    <dl class="kv-list kv-list-wide review-kv">
                      <dt>Name</dt>
                      <dd>
                        {target().name}{" "}
                        <Show when={isSelf()}>
                          <span class="status-pill status-ok">you</span>
                        </Show>
                      </dd>
                      <dt>Public key (grouped)</dt>
                      <dd class="pubkey-grouped">{formatPubkeyGroups(target().pubkey)}</dd>
                      <dt>Public key (full)</dt>
                      <dd class="mono">{target().pubkey}</dd>
                    </dl>

                    <ActingAdminLogLine admin={payload().actingAdmin} />

                    <div class="form-actions">
                      <button
                        type="button"
                        class="btn btn-sm"
                        disabled={isSending()}
                        onClick={closeRemoveForm}
                      >
                        Cancel
                      </button>
                      <button
                        type="button"
                        class="btn btn-sm btn-danger"
                        disabled={isSending() || loading() || removeConfirmDelay.coolingDown()}
                        data-confirm="remove-admin"
                        onClick={(e) => void handleConfirmRemove(e)}
                      >
                        {isSending()
                          ? "Sending…"
                          : isSelf()
                            ? "Remove my admin key and sign out"
                            : `Remove admin "${target().name}"`}
                      </button>
                    </div>
                  </div>
                );
              })()}
            </Show>
          </section>
        )}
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
                disabled={loading() || isAnySending()}
                onClick={() => setReloadTick((n) => n + 1)}
              >
                Try again
              </button>
            </div>
          </section>
        )}
      </Show>

      <Show when={error() === null}>
        <section class="panel" aria-labelledby="admins-list-heading">
          <div class="panel-header">
            <h3 id="admins-list-heading" class="panel-title">
              Configured admins
              <Show when={data()}>{(d) => <> ({d().admins.length})</>}</Show>
            </h3>
          </div>

          <Show
            when={data()}
            fallback={<p class="muted">Loading admins…</p>}
          >
            {(d) => (
              <Show
                when={d().admins.length > 0}
                fallback={<p class="muted">No admins returned.</p>}
              >
                <div class="table-wrap">
                  <table class="data-table data-table-dense">
                    <thead>
                      <tr>
                        <th>Name</th>
                        <th>Public key</th>
                        <th>Added</th>
                        <th>Actions</th>
                      </tr>
                    </thead>
                    <tbody>
                      <For each={d().admins}>
                        {(adm) => {
                          const isSelf = () => adm.pubkey === props.actingAdmin.pubkey;
                          return (
                            <tr>
                              <td class="nowrap">
                                <strong>{adm.name}</strong>{" "}
                                <Show when={isSelf()}>
                                  <span class="status-pill status-ok">you</span>
                                </Show>
                              </td>
                              <td>
                                <div class="copy-row">
                                  <span class="mono-wrap">{adm.pubkey}</span>
                                  <CopyButton
                                    value={adm.pubkey}
                                    label={`Copy public key for ${adm.name}`}
                                  />
                                </div>
                              </td>
                              <td class="ts-cell">{formatLocalDateTime(adm.createdAt)}</td>
                              <td>
                                <button
                                  type="button"
                                  class="btn btn-xs"
                                  disabled={
                                    isAnySending() || unknownLocked() || removeForm() !== null
                                  }
                                  data-open-action="remove-admin"
                                  data-admin-pubkey={adm.pubkey}
                                  onClick={(e) => openRemoveReview(adm, e.detail)}
                                >
                                  Remove…
                                </button>
                              </td>
                            </tr>
                          );
                        }}
                      </For>
                    </tbody>
                  </table>
                </div>
              </Show>
            )}
          </Show>
        </section>
      </Show>
    </div>
  );
}
