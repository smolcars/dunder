import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  SELF_REMOVAL_UNKNOWN_AFTER_401_NOTICE,
  SELF_REMOVED_NOTICE,
  SESSION_ENDED_NOTICE,
  SessionAuthGuard,
} from "../src/sessionGuard.ts";

describe("SessionAuthGuard (epoch and self-removal ordering)", () => {
  it("ignores a late 401 from an earlier session epoch", () => {
    const guard = new SessionAuthGuard();
    const oldEpoch = guard.currentEpoch();
    const newEpoch = guard.advanceEpoch();

    assert.equal(guard.handleUnauthorized(oldEpoch), null);
    assert.equal(guard.currentEpoch(), newEpoch);

    // A 401 from the current epoch transitions to session-ended and advances the epoch.
    assert.equal(guard.handleUnauthorized(newEpoch), SESSION_ENDED_NOTICE);
    assert.equal(guard.currentEpoch(), newEpoch + 1);
  });

  it("prevents a concurrent 401 from replacing a self-removal done outcome", () => {
    const guard = new SessionAuthGuard();
    const epoch = guard.advanceEpoch();

    const selfEpoch = guard.beginSelfRemoval();
    assert.equal(selfEpoch, epoch);

    // Admins list / session deadline refresh answers 401 before the DELETE settles.
    assert.equal(guard.handleUnauthorized(epoch), null);
    assert.equal(guard.currentEpoch(), epoch);

    // DELETE settles as done -> self-removed notice, not session-ended.
    assert.equal(guard.finishSelfRemoval(selfEpoch, "done"), SELF_REMOVED_NOTICE);
    assert.equal(guard.currentEpoch(), epoch + 1);
  });

  it("shows the ordinary session-ended notice when the self-removal DELETE itself gets 401", () => {
    const guard = new SessionAuthGuard();
    const epoch = guard.advanceEpoch();
    const selfEpoch = guard.beginSelfRemoval();

    assert.equal(guard.finishSelfRemoval(selfEpoch, "unauthorized"), SESSION_ENDED_NOTICE);
    assert.equal(guard.currentEpoch(), epoch + 1);
  });

  it("combines session-ended with may-have-been-recorded when self-removal is unknown after a concurrent 401", () => {
    const guard = new SessionAuthGuard();
    const epoch = guard.advanceEpoch();
    const selfEpoch = guard.beginSelfRemoval();

    assert.equal(guard.handleUnauthorized(epoch), null);
    assert.equal(
      guard.finishSelfRemoval(selfEpoch, "unknown"),
      SELF_REMOVAL_UNKNOWN_AFTER_401_NOTICE,
    );
    assert.equal(guard.currentEpoch(), epoch + 1);
  });

  it("keeps the view open when self-removal is unknown without any concurrent 401, or when refused without a 401", () => {
    const guard = new SessionAuthGuard();
    const epoch = guard.advanceEpoch();

    const selfEpoch1 = guard.beginSelfRemoval();
    assert.equal(guard.finishSelfRemoval(selfEpoch1, "unknown"), null);
    assert.equal(guard.currentEpoch(), epoch);

    // An authenticated read succeeding clears the remembered uncertain self-removal.
    guard.noteAuthenticatedRead(epoch);

    const selfEpoch2 = guard.beginSelfRemoval();
    assert.equal(guard.finishSelfRemoval(selfEpoch2, "refused"), null);
    assert.equal(guard.currentEpoch(), epoch);

    // Subsequent normal 401 gets the plain session-ended notice because the read proved the session lived.
    assert.equal(guard.handleUnauthorized(epoch), SESSION_ENDED_NOTICE);
  });

  it("remembers an unknown self-removal until an authenticated read succeeds, turning a following 401 into the may-have-been-recorded notice", () => {
    const guard = new SessionAuthGuard();
    const epoch = guard.advanceEpoch();

    // DELETE fails without an answer after committing on the server; no 401 arrived yet.
    const selfEpoch = guard.beginSelfRemoval();
    assert.equal(guard.finishSelfRemoval(selfEpoch, "unknown"), null);
    assert.equal(guard.currentEpoch(), epoch);

    // The subsequent admins-list reload gets 401 -> must show may-have-been-recorded notice.
    assert.equal(guard.handleUnauthorized(epoch), SELF_REMOVAL_UNKNOWN_AFTER_401_NOTICE);
    assert.equal(guard.currentEpoch(), epoch + 1);
  });

  it("does not carry a remembered unknown self-removal across an epoch change", () => {
    const guard = new SessionAuthGuard();
    guard.advanceEpoch();

    const selfEpoch = guard.beginSelfRemoval();
    assert.equal(guard.finishSelfRemoval(selfEpoch, "unknown"), null);

    // Session replaced (new login / restart) clears the remembered state.
    const epoch2 = guard.advanceEpoch();
    assert.equal(guard.handleUnauthorized(epoch2), SESSION_ENDED_NOTICE);
  });

  it("ends the session when self-removal is refused after another request saw 401 meanwhile", () => {
    const guard = new SessionAuthGuard();
    const epoch = guard.advanceEpoch();
    const selfEpoch = guard.beginSelfRemoval();

    // Another request gets 401 while the self-removal DELETE is in flight.
    assert.equal(guard.handleUnauthorized(epoch), null);
    assert.equal(guard.currentEpoch(), epoch);

    // DELETE returns refused (e.g. LAST_ADMIN or conflict): the session has ended, so go to login.
    assert.equal(guard.finishSelfRemoval(selfEpoch, "refused"), SESSION_ENDED_NOTICE);
    assert.equal(guard.currentEpoch(), epoch + 1);
  });
});
