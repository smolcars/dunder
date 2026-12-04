import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  describeLogoutNotice,
  describeSessionEndedNotice,
  describeSessionRestartNotice,
} from "../src/session.ts";
import {
  type PendingUnknownOutcome,
  UnknownOutcomeStore,
  unknownOutcomeKey,
} from "../src/unknownOutcomes.ts";

function notice(subject: string): PendingUnknownOutcome {
  return {
    kind: "unknown",
    badge: "Outcome not known",
    subject,
    summary: "Check state before doing anything else.",
  };
}

describe("UnknownOutcomeStore retirement and target keys", () => {
  it("retires a store permanently so a late set or clear from the previous view is ignored", () => {
    const oldStore = new UnknownOutcomeStore();
    const target = { page: "request" as const, id: 50 };
    oldStore.set(target, notice("Request #50"));
    oldStore.set({ page: "overview" }, notice("Overview"));

    assert.equal(oldStore.isRetired(), false);
    assert.equal(oldStore.retire(), 2);
    assert.equal(oldStore.isRetired(), true);
    assert.equal(oldStore.retire(), 0);
    assert.equal(oldStore.size(), 0);
    assert.equal(oldStore.get(target), null);
    assert.equal(oldStore.has(target), false);

    // Late write handler from the previous view tries to record an unknown outcome.
    oldStore.set(target, notice("Late Request #50"));
    oldStore.clear(target);
    assert.equal(oldStore.size(), 0);
    assert.equal(oldStore.get(target), null);
    assert.equal(oldStore.has(target), false);

    // A fresh store created for the next signed-in view starts clean and stays independent.
    const nextStore = new UnknownOutcomeStore();
    assert.equal(nextStore.isRetired(), false);
    assert.equal(nextStore.get(target), null);
    assert.equal(nextStore.size(), 0);
  });

  it("never collides keys across target kinds or same-suffix ids", () => {
    const keys = [
      unknownOutcomeKey({ page: "overview" }),
      unknownOutcomeKey({ page: "admins" }),
      unknownOutcomeKey({ page: "request", id: 1 }),
      unknownOutcomeKey({ page: "open-attempt", id: "1" }),
      unknownOutcomeKey({ page: "request", id: 2 }),
      unknownOutcomeKey({ page: "open-attempt", id: "2" }),
    ];
    assert.equal(new Set(keys).size, keys.length);
    assert.notEqual(
      unknownOutcomeKey({ page: "request", id: 1 }),
      unknownOutcomeKey({ page: "open-attempt", id: "1" }),
    );
  });
});

describe("describeSessionRestartNotice (all restart combinations)", () => {
  const causes = ["session-answer", "acting-admin-mismatch"] as const;
  const booleans = [false, true] as const;
  const droppedCounts = [0, 1, 2] as const;

  it("produces an accurate notice for every combination of cause, admin change, in-flight write, and dropped entries", () => {
    for (const cause of causes) {
      for (const adminChanged of booleans) {
        for (const writeInFlight of booleans) {
          for (const droppedUnknownCount of droppedCounts) {
            const msg = describeSessionRestartNotice({
              cause,
              adminChanged,
              writeInFlight,
              droppedUnknownCount,
            });
            const label = `cause=${cause} adminChanged=${adminChanged} writeInFlight=${writeInFlight} dropped=${droppedUnknownCount}`;

            // Only session-answer with unchanged admin, no in-flight write, and 0 dropped entries returns null.
            if (
              cause === "session-answer" &&
              !adminChanged &&
              !writeInFlight &&
              droppedUnknownCount === 0
            ) {
              assert.equal(msg, null, label);
              continue;
            }

            assert.ok(msg !== null, `expected non-null notice for ${label}`);

            if (cause === "acting-admin-mismatch") {
              assert.match(msg, /The action you confirmed was refused and not recorded\./, label);
              assert.doesNotMatch(msg, /Nothing was recorded\./, label);
            } else {
              assert.doesNotMatch(msg, /The action you confirmed was refused/, label);
            }

            if (adminChanged) {
              assert.match(msg, /This browser is now signed in as another admin\./, label);
            } else {
              assert.doesNotMatch(msg, /another admin/, label);
              if (cause === "session-answer") {
                assert.match(msg, /This browser started a new admin session\./, label);
              }
            }

            if (writeInFlight) {
              assert.match(msg, /A write was in progress when the session changed/, label);
              assert.match(msg, /check whether it was recorded/, label);
            } else {
              assert.doesNotMatch(msg, /write was in progress/, label);
            }

            // Where to check is said once whenever there is something to check: admin
            // changes are only in Dunder's log, not on the Admin actions page.
            const whereCount = msg.split("only in Dunder's log").length - 1;
            assert.equal(whereCount, writeInFlight || droppedUnknownCount > 0 ? 1 : 0, label);

            if (droppedUnknownCount === 0) {
              assert.doesNotMatch(msg, /unknown outcome/, label);
            } else if (droppedUnknownCount === 1) {
              assert.match(
                msg,
                /1 action had an unknown outcome and is no longer marked on its page; before repeating anything, check whether it was recorded\./,
                label,
              );
            } else {
              assert.match(
                msg,
                new RegExp(
                  `${droppedUnknownCount} actions had unknown outcomes and are no longer marked on their pages; before repeating anything, check whether they were recorded\\.`,
                ),
                label,
              );
            }
          }
        }
      }
    }
  });

  it("adds an in-flight action warning to the logout notice only when a write was in flight", () => {
    assert.equal(describeLogoutNotice(false), "Logged out.");
    const withWrite = describeLogoutNotice(true);
    assert.ok(withWrite.startsWith("Logged out. "));
    assert.match(withWrite, /action was being sent/i);
    assert.match(withWrite, /after logging in again/i);
    assert.match(withWrite, /Admin actions page/);
    // Adding and removing an admin are not in the audit log.
    assert.match(withWrite, /not listed there, only in Dunder's log/);
  });

  it("adds the in-flight warning to a session-ended notice only when another write was in flight", () => {
    assert.equal(describeSessionEndedNotice("Session ended.", false), "Session ended.");
    const withWrite = describeSessionEndedNotice("Session ended.", true);
    assert.ok(withWrite.startsWith("Session ended. "));
    assert.match(withWrite, /action was being sent when the session ended/i);
    assert.match(withWrite, /not listed there, only in Dunder's log/);
  });
});
