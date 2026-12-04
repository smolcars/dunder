import assert from "node:assert/strict";
import { describe, it } from "node:test";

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

describe("UnknownOutcomeStore", () => {
  it("keys entries distinctly by page and target id", () => {
    assert.equal(unknownOutcomeKey({ page: "overview" }), "overview");
    assert.equal(unknownOutcomeKey({ page: "request", id: 50 }), "request:50");
    assert.equal(unknownOutcomeKey({ page: "request", id: 51 }), "request:51");
    assert.equal(
      unknownOutcomeKey({ page: "open-attempt", id: "a".repeat(32) }),
      `open-attempt:${"a".repeat(32)}`,
    );
    assert.equal(unknownOutcomeKey({ page: "admins" }), "admins");
  });

  it("remembers and clears individual targets independently", () => {
    const store = new UnknownOutcomeStore();
    const req50 = { page: "request" as const, id: 50 };
    const req51 = { page: "request" as const, id: 51 };
    const overview = { page: "overview" as const };
    const attempt = { page: "open-attempt" as const, id: "b".repeat(32) };
    const admins = { page: "admins" as const };

    assert.equal(store.get(req50), null);
    assert.equal(store.has(req50), false);

    const n50 = notice("Request #50");
    const nOv = notice("Pause channel opening");
    const nAtt = notice("Open attempt bbbb…bbbb");
    const nAdm = notice("Add admin");

    store.set(req50, n50);
    store.set(overview, nOv);
    store.set(attempt, nAtt);
    store.set(admins, nAdm);

    assert.equal(store.size(), 4);
    assert.deepEqual(store.get(req50), n50);
    assert.equal(store.get(req51), null);
    assert.deepEqual(store.get(overview), nOv);
    assert.deepEqual(store.get(attempt), nAtt);
    assert.deepEqual(store.get(admins), nAdm);

    // Clearing one target leaves the rest intact.
    store.clear(req50);
    assert.equal(store.get(req50), null);
    assert.equal(store.size(), 3);
    assert.deepEqual(store.get(overview), nOv);
  });

  it("forgets all entries on clearAll (sign-out, new login, or session change)", () => {
    const store = new UnknownOutcomeStore();
    store.set({ page: "overview" }, notice("Overview"));
    store.set({ page: "request", id: 42 }, notice("Request #42"));
    store.set({ page: "admins" }, notice("Admins"));
    assert.equal(store.size(), 3);

    store.clearAll();
    assert.equal(store.size(), 0);
    assert.equal(store.get({ page: "overview" }), null);
    assert.equal(store.get({ page: "request", id: 42 }), null);
    assert.equal(store.get({ page: "admins" }), null);
  });
});
