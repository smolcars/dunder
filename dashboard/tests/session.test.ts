import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { SessionResponse } from "../src/api.ts";
import { describeSessionChangeNotice, judgeSessionAnswer } from "../src/session.ts";

const alice = "02".padEnd(66, "a");
const bob = "03".padEnd(66, "b");

function session(over: Partial<SessionResponse>): SessionResponse {
  return {
    status: "OK",
    admin: { pubkey: alice, name: "Alice" },
    createdAt: 1_731_628_800,
    lastSeenAt: 1_731_628_860,
    expiresAt: 1_731_672_000,
    idleExpiresAt: 1_731_630_660,
    ...over,
  };
}

describe("an answer about the session, while one is on screen", () => {
  it("never moves the idle deadline back, and never adopts another session in place", () => {
    const shown = session({});

    // Two requests crossed: the one sent first arrives last, with the deadline the server
    // had a minute earlier.
    assert.equal(judgeSessionAnswer(shown, session({ lastSeenAt: 1_731_628_800 })), "older");
    assert.equal(judgeSessionAnswer(shown, session({})), "current");
    assert.equal(judgeSessionAnswer(shown, session({ lastSeenAt: 1_731_628_920 })), "current");

    // Another tab signed in: as someone else, or as the same admin again. Its deadlines
    // must not be shown over a page loaded under the first session, however new they are.
    assert.equal(
      judgeSessionAnswer(shown, session({ admin: { pubkey: bob, name: "Alice" } })),
      "different",
    );
    assert.equal(
      judgeSessionAnswer(shown, session({ createdAt: 1_731_628_900, lastSeenAt: 1_731_628_900 })),
      "different",
    );
  });

  it("warns about an in-flight write when restarting due to a session change", () => {
    const aliceSession = session({});
    const bobSession = session({ admin: { pubkey: bob, name: "Bob" }, createdAt: 1_731_628_900 });
    const aliceNewSession = session({ createdAt: 1_731_628_900 });

    const adminChangedNoWrite = describeSessionChangeNotice(aliceSession, bobSession, false);
    assert.ok(adminChangedNoWrite !== null);
    assert.match(adminChangedNoWrite, /another admin/i);
    assert.doesNotMatch(adminChangedNoWrite, /write was in progress/i);

    const adminChangedWithWrite = describeSessionChangeNotice(aliceSession, bobSession, true);
    assert.ok(adminChangedWithWrite !== null);
    assert.match(adminChangedWithWrite, /another admin/i);
    assert.match(adminChangedWithWrite, /write was in progress/i);
    assert.match(adminChangedWithWrite, /check whether it was recorded/i);

    assert.equal(describeSessionChangeNotice(aliceSession, aliceNewSession, false), null);
    const sameAdminWithWrite = describeSessionChangeNotice(aliceSession, aliceNewSession, true);
    assert.ok(sameAdminWithWrite !== null);
    assert.match(sameAdminWithWrite, /write was in progress/i);
    assert.match(sameAdminWithWrite, /check whether it was recorded/i);
  });
});
