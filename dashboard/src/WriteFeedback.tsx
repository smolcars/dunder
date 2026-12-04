import { Show, createEffect } from "solid-js";

import type { AdminIdentity } from "./api.ts";
import { shortenMiddle } from "./ids.ts";
import { MAX_ACTION_NOTE_BYTES, utf8ByteLength } from "./validation.ts";
import type { WriteRefusal } from "./writeState.ts";

/**
 * Moves keyboard focus to a newly mounted review panel or outcome notice once Solid has
 * attached it to the DOM.
 */
export function focusOnMount(el: HTMLElement): void {
  queueMicrotask(() => {
    if (el.isConnected) {
      el.focus();
    }
  });
}

export interface PageWriteNotice {
  /**
   * `done` and `unknown` are outcomes of a write. `closed` says that a form was closed
   * without anything being sent, because the data it was about changed.
   */
  readonly kind: "done" | "unknown" | "closed";
  readonly badge: string;
  readonly subject: string;
  readonly summary: string;
  readonly actionId?: number | null;
  readonly detail?: string | null;
}

export function WriteOutcomeBanner(props: {
  readonly notice: PageWriteNotice | null;
  readonly onDismiss?: () => void;
}) {
  let bannerEl: HTMLDivElement | undefined;

  createEffect(
    () => props.notice,
    (notice) => {
      if (notice !== null) {
        queueMicrotask(() => {
          if (bannerEl?.isConnected) {
            bannerEl.focus();
          }
        });
      }
    },
  );

  return (
    <Show when={props.notice}>
      {(n) => (
        <div
          ref={(el) => {
            bannerEl = el;
          }}
          tabindex={-1}
          role={n().kind === "unknown" ? "alert" : "status"}
          class={[
            "alert",
            "focus-panel",
            n().kind === "done"
              ? "alert-ok"
              : n().kind === "closed"
                ? "alert-warn"
                : "alert-danger",
          ]}
          data-outcome={n().kind}
        >
          <span class="badge">{n().badge}</span>
          <div class="alert-body">
            <div>
              <span class="alert-title">{n().subject}:</span> {n().summary}
              <Show when={n().actionId !== undefined && n().actionId !== null}>
                {" "}
                <span class="mono">(Action #{n().actionId})</span>
              </Show>
            </div>
            <Show when={n().detail}>
              {(detail) => <div class="outcome-detail">{detail()}</div>}
            </Show>
          </div>
          <Show when={props.onDismiss !== undefined}>
            <button
              type="button"
              class="btn btn-xs"
              onClick={() => props.onDismiss?.()}
            >
              Dismiss
            </button>
          </Show>
        </div>
      )}
    </Show>
  );
}

export function RefusalAlert(props: { readonly refusal: WriteRefusal }) {
  return (
    <div
      ref={focusOnMount}
      tabindex={-1}
      role="alert"
      class="alert alert-danger focus-panel"
      data-outcome="refused"
    >
      <span class="badge">Refused — nothing was recorded</span>
      <div class="alert-body">
        <div>
          <span class="alert-title mono">{props.refusal.code}</span>{" "}
          <span class="panel-meta">(HTTP {props.refusal.httpStatus})</span>
        </div>
        <Show when={props.refusal.explanation}>
          {(sentence) => <div>{sentence()}</div>}
        </Show>
        <div class="refusal-reason">
          <strong>Server message:</strong> {props.refusal.reason}
        </div>
      </div>
    </div>
  );
}

export function ActingAdminLine(props: { readonly admin: AdminIdentity }) {
  return (
    <p class="review-actor">
      Action will be recorded under <strong>{props.admin.name}</strong>{" "}
      <span class="mono panel-meta" title={props.admin.pubkey}>
        ({shortenMiddle(props.admin.pubkey)})
      </span>
    </p>
  );
}

export function NoteField(props: {
  readonly id: string;
  readonly label: string;
  readonly value: string;
  readonly required: boolean;
  readonly placeholder: string;
  readonly error: string | null;
  readonly disabled: boolean;
  readonly onInput: (value: string) => void;
  readonly onEnter: () => void;
}) {
  const bytes = () => utf8ByteLength(props.value.trim());
  const overLimit = () => bytes() > MAX_ACTION_NOTE_BYTES;

  return (
    <div class="form-field">
      <div class="form-label-row">
        <label class="filter-label" for={props.id}>
          {props.label}
        </label>
        <span class={["byte-count", { "byte-count-over": overLimit() }]}>
          {bytes()} / {MAX_ACTION_NOTE_BYTES} UTF-8 bytes
        </span>
      </div>
      <textarea
        id={props.id}
        class="input textarea-note"
        rows={3}
        value={props.value}
        placeholder={props.placeholder}
        disabled={props.disabled}
        aria-invalid={props.error !== null ? "true" : undefined}
        onInput={(e) => props.onInput(e.currentTarget.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter") {
            e.preventDefault();
            props.onEnter();
          }
        }}
      />
      <Show when={props.error}>
        {(err) => (
          <p class="field-error" role="alert">
            {err()}
          </p>
        )}
      </Show>
    </div>
  );
}
