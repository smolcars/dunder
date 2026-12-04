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
import { RequestGuard } from "./stale.ts";
import { formatClockTime, formatLocalDateTime } from "./time.ts";
import {
  MAX_ADMIN_NAME_BYTES,
  formatPubkeyGroups,
  utf8ByteLength,
  validateAdminName,
  validateAdminPubkey,
} from "./validation.ts";
import {
  ActingAdminLine,
  type PageWriteNotice,
  RefusalAlert,
  WriteOutcomeBanner,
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
  /** Called after a load has succeeded: the server has counted it as activity. */
  readonly onLoaded: () => void;
  /** Called when the signed-in admin removes their own key and Dunder returns 200 OK. */
  readonly onSelfRemoved: () => void;
}

interface AddAdminDraft {
  readonly pubkey: string;
  readonly name: string;
}

interface AddAdminPayload {
  readonly pubkey: string;
  readonly name: string;
}

type AddAdminFormState = WriteFormState<AddAdminDraft, AddAdminPayload, AddAdminResponse>;

type RemoveAdminFormState = WriteFormState<AdminRecord, AdminRecord, DeleteAdminResponse>;

export function AdminsView(props: AdminsViewProps) {
  const [data, setData] = createSignal<AdminsListResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);
  const [writeNotice, setWriteNotice] = createSignal<PageWriteNotice | null>(null);

  let disposed = false;
  let currentAddForm: AddAdminFormState | null = null;
  const [addForm, setAddFormSignal] = createSignal<AddAdminFormState | null>(null);
  const [pubkeyError, setPubkeyError] = createSignal<string | null>(null);
  const [nameError, setNameError] = createSignal<string | null>(null);

  let currentRemoveForm: RemoveAdminFormState | null = null;
  const [removeForm, setRemoveFormSignal] = createSignal<RemoveAdminFormState | null>(null);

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
    disposed = true;
    guard.dispose();
  });

  const runLoad = async (): Promise<void> => {
    const { stamp, signal } = guard.begin("admins");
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
    } catch (err) {
      if (!guard.isCurrent(stamp)) {
        return;
      }
      const message = describeLoadError(err, "Failed to load admins from Dunder.");
      if (message !== null) {
        setData(null);
        setLoadedAt(null);
        setError(message);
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
    if (isAnySending()) {
      return;
    }
    setRemoveForm(null);
    setPubkeyError(null);
    setNameError(null);
    setAddForm(createEditingState<AddAdminDraft>({ pubkey: "", name: "" }));
  };

  const closeAddForm = (): void => {
    if (currentAddForm?.phase === "sending") {
      return;
    }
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

    setAddForm(
      enterReview(currentAddForm, {
        pubkey: pubkeyCheck.value,
        name: nameCheck.value,
      }),
    );
  };

  const handleConfirmAdd = async (): Promise<void> => {
    if (currentAddForm === null) {
      return;
    }
    const started = beginSend(currentAddForm);
    if (!started.accepted) {
      return;
    }
    setAddForm(started.nextState);
    const payload = started.payload;

    const outcome = await addAdmin(payload.pubkey, payload.name);
    if (disposed) {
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
        badge: "Recorded",
        subject: "Admins",
        summary: `Added admin "${outcome.data.admin.name}" (${shortenMiddle(outcome.data.admin.pubkey)}).`,
      });
      setReloadTick((n) => n + 1);
      return;
    }
    if (outcome.kind === "refused") {
      setAddForm(
        finishSendRefused(currentAddForm!, {
          httpStatus: outcome.httpStatus,
          code: outcome.code,
          explanation: outcome.explanation,
          reason: outcome.reason,
        }),
      );
      return;
    }
    finishSendUnknown(currentAddForm!, outcome.message);
    setAddForm(null);
    setWriteNotice({
      kind: "unknown",
      badge: "Outcome not known",
      subject: `Add admin "${payload.name}"`,
      summary: outcome.message,
    });
    setReloadTick((n) => n + 1);
  };

  // --- Remove admin flow ---

  const openRemoveReview = (admin: AdminRecord): void => {
    if (isAnySending()) {
      return;
    }
    setAddForm(null);
    setPubkeyError(null);
    setNameError(null);
    const editing = createEditingState<AdminRecord>(admin);
    setRemoveForm(enterReview(editing, admin));
  };

  const closeRemoveForm = (): void => {
    if (currentRemoveForm?.phase === "sending") {
      return;
    }
    setRemoveForm(null);
  };

  const handleConfirmRemove = async (): Promise<void> => {
    if (currentRemoveForm === null) {
      return;
    }
    const started = beginSend(currentRemoveForm);
    if (!started.accepted) {
      return;
    }
    setRemoveForm(started.nextState);
    const target = started.payload;
    const isSelf = target.pubkey === props.actingAdmin.pubkey;

    const outcome = await removeAdmin(target.pubkey);
    if (disposed) {
      return;
    }
    if (outcome.kind === "unauthorized") {
      return;
    }
    if (outcome.kind === "done") {
      finishSendDone(currentRemoveForm!, outcome.data);
      setRemoveForm(null);
      if (isSelf) {
        props.onSelfRemoved();
        return;
      }
      setWriteNotice({
        kind: "done",
        badge: "Removed",
        subject: "Admins",
        summary: `Removed admin "${target.name}" (${shortenMiddle(target.pubkey)}). All active sessions for that key were revoked.`,
      });
      setReloadTick((n) => n + 1);
      return;
    }
    if (outcome.kind === "refused") {
      setRemoveForm(
        finishSendRefused(currentRemoveForm!, {
          httpStatus: outcome.httpStatus,
          code: outcome.code,
          explanation: outcome.explanation,
          reason: outcome.reason,
        }),
      );
      return;
    }
    finishSendUnknown(currentRemoveForm!, outcome.message);
    setRemoveForm(null);
    setWriteNotice({
      kind: "unknown",
      badge: "Outcome not known",
      subject: `Remove admin "${target.name}"`,
      summary: outcome.message,
    });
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
            disabled={addForm() !== null || isAnySending()}
            data-open-action="add-admin"
            onClick={openAddForm}
          >
            Add admin…
          </button>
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
        <WriteOutcomeBanner
          notice={writeNotice()}
          onDismiss={() => setWriteNotice(null)}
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
                const nameBytes = () => utf8ByteLength(draft().name.trim());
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

                    <ActingAdminLine admin={props.actingAdmin} />

                    <div class="form-actions">
                      <button
                        type="button"
                        class="btn btn-sm"
                        disabled={isSending()}
                        onClick={() => {
                          if (currentAddForm !== null) {
                            setAddForm(backToEditing(currentAddForm));
                          }
                        }}
                      >
                        Back to edit
                      </button>
                      <button
                        type="button"
                        class="btn btn-sm btn-danger"
                        disabled={isSending()}
                        data-confirm="add-admin"
                        onClick={() => void handleConfirmAdd()}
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
                const target = () =>
                  (form() as Extract<RemoveAdminFormState, { phase: "reviewing" | "sending" }>)
                    .payload;
                const isSending = () => form().phase === "sending";
                const isSelf = () => target().pubkey === props.actingAdmin.pubkey;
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

                    <ActingAdminLine admin={props.actingAdmin} />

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
                        disabled={isSending()}
                        data-confirm="remove-admin"
                        onClick={() => void handleConfirmRemove()}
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
                                  disabled={isAnySending()}
                                  data-open-action="remove-admin"
                                  data-admin-pubkey={adm.pubkey}
                                  onClick={() => openRemoveReview(adm)}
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
