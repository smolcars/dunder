import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  type WriteFormState,
  backToEditing,
  beginSend,
  createEditingState,
  enterReview,
  finishSendDone,
  finishSendRefused,
  finishSendUnknown,
  resetWriteForm,
  updateDraft,
} from "../src/writeState.ts";

describe("write form state machine", () => {
  it("cannot enter sending directly from editing, refused, done, or unknown", () => {
    const editing: WriteFormState<string, string, number> = createEditingState("draft");
    assert.equal(beginSend(editing).accepted, false);

    const reviewing = enterReview(editing, "payload");
    assert.equal(reviewing.phase, "reviewing");

    const started = beginSend(reviewing);
    assert.equal(started.accepted, true);
    if (!started.accepted) {
      return;
    }

    // Second send while already sending is impossible
    const second = beginSend(started.nextState);
    assert.equal(second.accepted, false);
    assert.equal(second.nextState.phase, "sending");

    // Refused cannot send directly without returning through review
    const refused = finishSendRefused(started.nextState, {
      httpStatus: 409,
      code: "ACTIVE_OPEN_ATTEMPT",
      explanation: "Active attempt.",
      reason: "Active attempt.",
    });
    assert.equal(refused.phase, "refused");
    assert.equal(beginSend(refused).accepted, false);

    // Done cannot send again
    const done = finishSendDone(started.nextState, 42);
    assert.equal(done.phase, "done");
    assert.equal(beginSend(done).accepted, false);

    // Unknown cannot send or re-enter review without resetting from scratch
    const unknown = finishSendUnknown(started.nextState, "It is not known.");
    assert.equal(unknown.phase, "unknown");
    assert.equal(beginSend(unknown).accepted, false);
    assert.equal(enterReview(unknown, "payload").phase, "unknown");
    assert.equal(backToEditing(unknown).phase, "unknown");
    assert.equal(updateDraft(unknown, "changed").phase, "unknown");
  });

  it("preserves the draft on refusal so the admin can edit and confirm again", () => {
    const editing: WriteFormState<string, string, number> = createEditingState("initial");
    const reviewing = enterReview(editing, "initial");
    const started = beginSend(reviewing);
    assert.equal(started.accepted, true);
    if (!started.accepted) {
      return;
    }

    const refused = finishSendRefused(started.nextState, {
      httpStatus: 409,
      code: "REFUND_AMOUNT_EXCEEDS_RECEIVED",
      explanation: "Too high.",
      reason: "Exceeds receivedMsat.",
    });
    assert.equal(refused.phase, "refused");
    if (refused.phase === "refused") {
      assert.equal(refused.draft, "initial");
    }

    const edited = updateDraft(refused, "corrected");
    assert.equal(edited.phase, "refused");
    if (edited.phase === "refused") {
      assert.equal(edited.draft, "corrected");
    }

    const reviewedAgain = enterReview(edited, "corrected");
    assert.equal(reviewedAgain.phase, "reviewing");
    const startedAgain = beginSend(reviewedAgain);
    assert.equal(startedAgain.accepted, true);
    if (startedAgain.accepted) {
      assert.equal(startedAgain.payload, "corrected");
    }
  });

  it("allows backing out of review without sending and resetting cleanly", () => {
    const editing: WriteFormState<string, string, number> = createEditingState("typed");
    const reviewing = enterReview(editing, "typed");
    const back = backToEditing(reviewing);
    assert.equal(back.phase, "editing");
    if (back.phase === "editing") {
      assert.equal(back.draft, "typed");
    }

    const reset = resetWriteForm<string, string, number>("");
    assert.equal(reset.phase, "editing");
    if (reset.phase === "editing") {
      assert.equal(reset.draft, "");
    }
  });
});
