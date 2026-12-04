/**
 * Pure state machine for every write action in the dashboard:
 *
 *   editing → reviewing → sending → done | refused | unknown
 *
 * Rules enforced structurally:
 * - `sending` is reachable ONLY from `reviewing` (never from `editing`, `refused`, `done`,
 *   or `unknown`).
 * - While in `sending`, a second `beginSend` is impossible (returns `accepted: false`).
 * - After `refused`, the draft is preserved so the admin can edit and confirm again through
 *   the review step.
 * - After `unknown`, neither `enterReview` nor `beginSend` is allowed: the form closes and
 *   nothing can be sent without explicitly resetting from scratch.
 */

export interface WriteRefusal {
  readonly httpStatus: number;
  readonly code: string;
  readonly explanation: string | null;
  readonly reason: string;
}

export type WriteFormState<TDraft, TPayload, TResult> =
  | { readonly phase: "editing"; readonly draft: TDraft }
  | { readonly phase: "reviewing"; readonly draft: TDraft; readonly payload: TPayload }
  | { readonly phase: "sending"; readonly draft: TDraft; readonly payload: TPayload }
  | { readonly phase: "done"; readonly result: TResult }
  | { readonly phase: "refused"; readonly draft: TDraft; readonly refusal: WriteRefusal }
  | { readonly phase: "unknown"; readonly message: string };

export function createEditingState<TDraft>(
  draft: TDraft,
): WriteFormState<TDraft, never, never> {
  return { phase: "editing", draft };
}

/**
 * Updates the draft while editing or after a refusal (keeping the refusal visible until the
 * admin enters review again). Ignored in `reviewing`, `sending`, `done`, and `unknown`.
 */
export function updateDraft<TDraft, TPayload, TResult>(
  state: WriteFormState<TDraft, TPayload, TResult>,
  draft: TDraft,
): WriteFormState<TDraft, TPayload, TResult> {
  if (state.phase === "editing") {
    return { phase: "editing", draft };
  }
  if (state.phase === "refused") {
    return { phase: "refused", draft, refusal: state.refusal };
  }
  return state;
}

/**
 * Moves from `editing` or `refused` into the review step with the exact payload that will be
 * shown to the admin and sent if confirmed. Ignored from every other phase (including `unknown`
 * and `sending`).
 */
export function enterReview<TDraft, TPayload, TResult>(
  state: WriteFormState<TDraft, TPayload, TResult>,
  payload: TPayload,
): WriteFormState<TDraft, TPayload, TResult> {
  if (state.phase === "editing" || state.phase === "refused") {
    return { phase: "reviewing", draft: state.draft, payload };
  }
  return state;
}

/**
 * Returns from `reviewing` back to `editing`, preserving what the admin typed. Ignored in
 * every other phase.
 */
export function backToEditing<TDraft, TPayload, TResult>(
  state: WriteFormState<TDraft, TPayload, TResult>,
): WriteFormState<TDraft, TPayload, TResult> {
  if (state.phase === "reviewing") {
    return { phase: "editing", draft: state.draft };
  }
  return state;
}

export type BeginSendResult<TDraft, TPayload, TResult> =
  | {
      readonly accepted: true;
      readonly nextState: WriteFormState<TDraft, TPayload, TResult>;
      readonly payload: TPayload;
    }
  | {
      readonly accepted: false;
      readonly nextState: WriteFormState<TDraft, TPayload, TResult>;
    };

/**
 * Transitions `reviewing -> sending`. This is the ONLY way to enter `sending`, so:
 * - `editing` cannot jump straight to `sending`,
 * - a second click while `sending` returns `accepted: false`,
 * - `refused`, `done`, and `unknown` cannot send without going through review (and `unknown`
 *   cannot enter review without an explicit reset).
 */
export function beginSend<TDraft, TPayload, TResult>(
  state: WriteFormState<TDraft, TPayload, TResult>,
): BeginSendResult<TDraft, TPayload, TResult> {
  if (state.phase !== "reviewing") {
    return { accepted: false, nextState: state };
  }
  return {
    accepted: true,
    nextState: { phase: "sending", draft: state.draft, payload: state.payload },
    payload: state.payload,
  };
}

export function finishSendDone<TDraft, TPayload, TResult>(
  state: WriteFormState<TDraft, TPayload, TResult>,
  result: TResult,
): WriteFormState<TDraft, TPayload, TResult> {
  if (state.phase !== "sending") {
    return state;
  }
  return { phase: "done", result };
}

export function finishSendRefused<TDraft, TPayload, TResult>(
  state: WriteFormState<TDraft, TPayload, TResult>,
  refusal: WriteRefusal,
): WriteFormState<TDraft, TPayload, TResult> {
  if (state.phase !== "sending") {
    return state;
  }
  return { phase: "refused", draft: state.draft, refusal };
}

export function finishSendUnknown<TDraft, TPayload, TResult>(
  state: WriteFormState<TDraft, TPayload, TResult>,
  message: string,
): WriteFormState<TDraft, TPayload, TResult> {
  if (state.phase !== "sending") {
    return state;
  }
  return { phase: "unknown", message };
}

export function resetWriteForm<TDraft, TPayload, TResult>(
  initialDraft: TDraft,
): WriteFormState<TDraft, TPayload, TResult> {
  return { phase: "editing", draft: initialDraft };
}
