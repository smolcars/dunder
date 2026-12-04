import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  apiRequest,
  responseShapes,
  setSessionEpochProvider,
  setUnauthorizedHandler,
} from "../src/api.ts";
import {
  SELF_REMOVAL_UNKNOWN_AFTER_401_NOTICE,
  SELF_REMOVAL_UNAUTHORIZED_NOTICE,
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

  it("says the removal may have been recorded when the self-removal DELETE itself gets 401", () => {
    const guard = new SessionAuthGuard();
    const epoch = guard.advanceEpoch();
    const selfEpoch = guard.beginSelfRemoval();

    assert.equal(
      guard.finishSelfRemoval(selfEpoch, "unauthorized"),
      SELF_REMOVAL_UNAUTHORIZED_NOTICE,
    );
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

  it("keeps the view open when self-removal is unknown or refused without a 401, and remembers the unknown removal for the rest of the epoch", () => {
    const guard = new SessionAuthGuard();
    const epoch = guard.advanceEpoch();

    // Unknown self-removal without a concurrent 401 stays on the view.
    const selfEpoch1 = guard.beginSelfRemoval();
    assert.equal(guard.finishSelfRemoval(selfEpoch1, "unknown"), null);
    assert.equal(guard.currentEpoch(), epoch);

    // Later activity in the same epoch (including another refused self-removal or reads,
    // which no longer clear the guard) does NOT erase the remembered uncertain self-removal.
    const selfEpoch2 = guard.beginSelfRemoval();
    assert.equal(guard.finishSelfRemoval(selfEpoch2, "refused"), null);
    assert.equal(guard.currentEpoch(), epoch);

    // Any 401 later in the same session epoch still mentions the earlier unknown self-removal.
    const notice = guard.handleUnauthorized(epoch);
    assert.equal(notice, SELF_REMOVAL_UNKNOWN_AFTER_401_NOTICE);
    assert.match(notice!, /expired or was revoked/i);
    assert.match(notice!, /earlier in this session/i);
    assert.match(notice!, /removal of your own admin key/i);
    assert.match(notice!, /cannot log in until an admin adds it again/i);
    assert.equal(guard.currentEpoch(), epoch + 1);
  });

  it("remembers an unknown self-removal even after a successful authenticated read, turning a later 401 into the may-have-been-recorded notice", async () => {
    const guard = new SessionAuthGuard();
    const epoch = guard.advanceEpoch();

    // DELETE fails without an answer; no 401 arrived yet.
    const selfEpoch = guard.beginSelfRemoval();
    assert.equal(guard.finishSelfRemoval(selfEpoch, "unknown"), null);
    assert.equal(guard.currentEpoch(), epoch);

    // A subsequent authenticated GET succeeds (e.g. sent before commit or before server finished).
    const origFetch = globalThis.fetch;
    let call = 0;
    const notices: string[] = [];
    globalThis.fetch = (async () => {
      call += 1;
      if (call === 1) {
        return new Response(JSON.stringify({ status: "OK", admins: [] }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response(
        JSON.stringify({ status: "ERROR", code: "UNAUTHORIZED", reason: "Session revoked." }),
        { status: 401, headers: { "Content-Type": "application/json" } },
      );
    }) as typeof fetch;
    setSessionEpochProvider(() => guard.currentEpoch());
    setUnauthorizedHandler((reqEpoch) => {
      const notice = guard.handleUnauthorized(reqEpoch);
      if (notice !== null) {
        notices.push(notice);
      }
    });
    try {
      const ok = await apiRequest("/admin/api/admins", responseShapes.adminsList, { method: "GET" });
      assert.ok(ok !== null);
      assert.deepEqual(notices, []);

      // A later 401 in the same epoch still mentions the earlier unknown self-removal.
      let failed = false;
      try {
        await apiRequest("/admin/api/admins", responseShapes.adminsList, { method: "GET" });
      } catch {
        failed = true;
      }
      assert.equal(failed, true);
      assert.deepEqual(notices, [SELF_REMOVAL_UNKNOWN_AFTER_401_NOTICE]);
      assert.equal(guard.currentEpoch(), epoch + 1);
    } finally {
      globalThis.fetch = origFetch;
      setSessionEpochProvider(null);
      setUnauthorizedHandler(null);
    }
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
