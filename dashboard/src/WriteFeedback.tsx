import { Show, createEffect, createSignal } from "solid-js";

import type { AdminIdentity } from "./api.ts";
import { CONFIRM_DELAY_MS, ConfirmStepGate } from "./confirmGuard.ts";
import { shortenMiddle } from "./ids.ts";
import { MAX_ACTION_NOTE_BYTES, trimLikeRust, utf8ByteLength } from "./validation.ts";
import { POSSIBLE_DUPLICATE_SEND_NOTE, refusalMayFollowRecordedCopy } from "./writeErrors.ts";
import type { WriteFormState, WriteRefusal } from "./writeState.ts";

export interface ConfirmDelayController {
  readonly coolingDown: () => boolean;
  readonly start: () => void;
  readonly clear: () => void;
  readonly allowClick: (detail: number) => boolean;
  readonly dispose: () => void;
}

/**
 * Coordinates the shared 600 ms confirm guard (`ConfirmStepGate`) with a visual disabled timer.
 * The timestamp check in `allowClick` is the authority; the timer only drives the disabled look.
 */
export function createConfirmDelay(): ConfirmDelayController {
  const gate = new ConfirmStepGate();
  const [coolingDown, setCoolingDown] = createSignal(false);
  let timer: ReturnType<typeof setTimeout> | null = null;

  const clearTimer = (): void => {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  };

  const clear = (): void => {
    clearTimer();
    gate.clear();
    setCoolingDown(false);
  };

  const start = (): void => {
    clearTimer();
    gate.markShown();
    setCoolingDown(true);
    timer = setTimeout(() => {
      timer = null;
      setCoolingDown(false);
    }, CONFIRM_DELAY_MS);
  };

  return {
    coolingDown,
    start,
    clear,
    allowClick: (detail: number) => gate.allowClick(detail),
    dispose: clear,
  };
}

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
   * without sending anything more, because the data it was about changed.
   */
  readonly kind: "done" | "unknown" | "closed";
  readonly badge: string;
  readonly subject: string;
  readonly summary: string;
  readonly actionId?: number | null;
  readonly detail?: string | null;
}

export function isClosableFormPhase<TDraft, TPayload, TResult>(
  form: WriteFormState<TDraft, TPayload, TResult> | null,
): form is Extract<
  WriteFormState<TDraft, TPayload, TResult>,
  { readonly phase: "editing" | "refused" | "reviewing" }
> {
  return (
    form !== null &&
    (form.phase === "editing" || form.phase === "refused" || form.phase === "reviewing")
  );
}

export function buildFormClosedNotice<TDraft, TPayload, TResult>(
  form: Extract<
    WriteFormState<TDraft, TPayload, TResult>,
    { readonly phase: "editing" | "refused" | "reviewing" }
  >,
  subject: string,
  summary: string,
  pageReloaded = true,
): PageWriteNotice {
  // The form that showed why the send was refused is gone, so the notice has to say it. The
  // note about a copy recorded earlier speaks of what the page now shows, so it is left out
  // when the page could not be loaded.
  let detail: string | null = null;
  if (form.phase === "refused") {
    const { code, explanation, reason } = form.refusal;
    detail = `The previous send was refused (${code}): ${explanation ?? reason}`;
    if (pageReloaded && refusalMayFollowRecordedCopy(form.refusal)) {
      detail += ` ${POSSIBLE_DUPLICATE_SEND_NOTE}`;
    }
  }
  return {
    kind: "closed",
    badge: "Form closed",
    subject,
    summary,
    detail,
  };
}

export function WriteOutcomeBanner(props: {
  readonly notice: PageWriteNotice | null;
  readonly onDismiss?: () => void;
  readonly onLoadAgain?: () => void;
  readonly loadingAgain?: boolean;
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
          <Show when={props.onLoadAgain !== undefined}>
            <button
              type="button"
              class="btn btn-primary btn-xs"
              data-unknown-reload="true"
              disabled={props.loadingAgain === true}
              onClick={() => props.onLoadAgain?.()}
            >
              {props.loadingAgain === true ? "Loading…" : "Load again"}
            </button>
          </Show>
          <Show when={props.onDismiss !== undefined && props.onLoadAgain === undefined}>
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
  const mayBeDuplicate = () => refusalMayFollowRecordedCopy(props.refusal);
  return (
    <div
      ref={focusOnMount}
      tabindex={-1}
      role="alert"
      class="alert alert-danger focus-panel"
      data-outcome="refused"
    >
      <span class="badge">
        {mayBeDuplicate() ? "Refused" : "Refused — nothing was recorded"}
      </span>
      <div class="alert-body">
        <div>
          <span class="alert-title mono">{props.refusal.code}</span>{" "}
          <span class="panel-meta">(HTTP {props.refusal.httpStatus})</span>
        </div>
        <Show when={props.refusal.explanation}>
          {(sentence) => <div>{sentence()}</div>}
        </Show>
        <Show when={mayBeDuplicate()}>
          <div>{POSSIBLE_DUPLICATE_SEND_NOTE}</div>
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

export function ActingAdminLogLine(props: { readonly admin: AdminIdentity }) {
  return (
    <p class="review-actor">
      Acting as <strong>{props.admin.name}</strong>{" "}
      <span class="mono panel-meta" title={props.admin.pubkey}>
        ({shortenMiddle(props.admin.pubkey)})
      </span>
      . Admin changes are written to Dunder&apos;s server log with this key and do not appear on
      the Actions page.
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
  const bytes = () => utf8ByteLength(trimLikeRust(props.value));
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
