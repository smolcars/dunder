import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  actionsHash,
  boxActionsHash,
  boxOverviewHash,
  boxPaymentsHash,
  boxStatisticsHash,
  boxUserDetailHash,
  boxUsersHash,
  boxWithdrawalsHash,
  openAttemptDetailHash,
  openAttemptsHash,
  parseHashRoute,
  requestDetailHash,
  requestsHash,
  routeToHash,
  routesEqual,
  statisticsHash,
} from "../src/router.ts";

const VALID_PUBKEY = "02" + "a".repeat(64);
const VALID_ATTEMPT_ID = "0123456789abcdef0123456789abcdef";

describe("hash route parser", () => {
  it("parses every valid route and round-trips hash builders", () => {
    assert.deepEqual(parseHashRoute(""), { view: "overview" });
    assert.deepEqual(parseHashRoute("#"), { view: "overview" });
    assert.deepEqual(parseHashRoute("#/"), { view: "overview" });
    assert.deepEqual(parseHashRoute("#/overview"), { view: "overview" });

    assert.deepEqual(parseHashRoute("#/requests"), {
      view: "requests",
      state: null,
      pubkey: null,
      beforeId: null,
    });
    const reqUrl = requestsHash({ state: "review", pubkey: VALID_PUBKEY, beforeId: 42 });
    assert.deepEqual(parseHashRoute(reqUrl), {
      view: "requests",
      state: "review",
      pubkey: VALID_PUBKEY,
      beforeId: 42,
    });

    assert.deepEqual(parseHashRoute(requestDetailHash(99)), {
      view: "request-detail",
      id: 99,
    });

    assert.deepEqual(parseHashRoute("#/open-attempts"), {
      view: "open-attempts",
      state: null,
      cursor: null,
    });
    const attUrl = openAttemptsHash({
      state: "unknown",
      cursor: `1731628805:${VALID_ATTEMPT_ID}`,
    });
    assert.deepEqual(parseHashRoute(attUrl), {
      view: "open-attempts",
      state: "unknown",
      cursor: `1731628805:${VALID_ATTEMPT_ID}`,
    });

    assert.deepEqual(parseHashRoute(openAttemptDetailHash(VALID_ATTEMPT_ID)), {
      view: "open-attempt-detail",
      id: VALID_ATTEMPT_ID,
    });

    assert.deepEqual(parseHashRoute("#/pending-channels"), { view: "pending-channels" });

    assert.deepEqual(parseHashRoute("#/actions"), { view: "actions", beforeId: null });
    assert.deepEqual(parseHashRoute(actionsHash(15)), { view: "actions", beforeId: 15 });

    assert.deepEqual(parseHashRoute("#/statistics"), { view: "statistics", days: 30 });
    assert.deepEqual(parseHashRoute(statisticsHash(7)), { view: "statistics", days: 7 });
    assert.deepEqual(parseHashRoute(statisticsHash(30)), { view: "statistics", days: 30 });
    assert.deepEqual(parseHashRoute(statisticsHash(90)), { view: "statistics", days: 90 });

    assert.deepEqual(parseHashRoute("#/admins"), { view: "admins" });

    // Lightning Box routes
    assert.deepEqual(parseHashRoute(boxOverviewHash()), { view: "box-overview" });
    assert.deepEqual(parseHashRoute("#/box/users"), {
      view: "box-users",
      q: null,
      beforeId: null,
    });
    assert.deepEqual(parseHashRoute(boxUsersHash({ q: "alice" })), {
      view: "box-users",
      q: "alice",
      beforeId: null,
    });
    assert.equal(boxUsersHash({ q: "alice", beforeId: 10 }), "#/box/users?q=alice");
    assert.deepEqual(parseHashRoute(boxUsersHash({ beforeId: 10 })), {
      view: "box-users",
      q: null,
      beforeId: 10,
    });
    assert.deepEqual(parseHashRoute("#/box/users?q=Alice"), {
      view: "box-users",
      q: "alice",
      beforeId: null,
    });
    assert.deepEqual(parseHashRoute(boxUsersHash({ q: VALID_PUBKEY, beforeId: 10 })), {
      view: "box-users",
      q: VALID_PUBKEY,
      beforeId: 10,
    });
    assert.deepEqual(parseHashRoute(boxUserDetailHash(7)), {
      view: "box-user-detail",
      id: 7,
    });
    assert.deepEqual(parseHashRoute("#/box/payments"), {
      view: "box-payments",
      state: null,
      userId: null,
      beforeId: null,
    });
    assert.deepEqual(
      parseHashRoute(boxPaymentsHash({ state: "review", userId: 7, beforeId: 20 })),
      {
        view: "box-payments",
        state: "review",
        userId: 7,
        beforeId: 20,
      },
    );
    assert.deepEqual(parseHashRoute("#/box/withdrawals"), {
      view: "box-withdrawals",
      state: null,
      userId: null,
      beforeId: null,
    });
    assert.deepEqual(
      parseHashRoute(boxWithdrawalsHash({ state: "unknown", userId: 7, beforeId: 12 })),
      {
        view: "box-withdrawals",
        state: "unknown",
        userId: 7,
        beforeId: 12,
      },
    );
    assert.deepEqual(parseHashRoute("#/box/actions"), { view: "box-actions", beforeId: null });
    assert.deepEqual(parseHashRoute(boxActionsHash(5)), { view: "box-actions", beforeId: 5 });
    assert.deepEqual(parseHashRoute("#/box/statistics"), { view: "box-statistics", days: 30 });
    assert.deepEqual(parseHashRoute(boxStatisticsHash(7)), { view: "box-statistics", days: 7 });
    assert.deepEqual(parseHashRoute(boxStatisticsHash(30)), { view: "box-statistics", days: 30 });
    assert.deepEqual(parseHashRoute(boxStatisticsHash(90)), { view: "box-statistics", days: 90 });
  });

  it("refuses malformed ids, unknown filters, bad hex, duplicates, and unexpected queries", () => {
    const refused = [
      // Unknown paths & trailing slashes
      "#/admins/",
      "#/admins/extra",
      "#/requests/",
      "#/open-attempts/",
      "#/pending-channels/",
      "#/actions/",
      "#/statistics/",
      // Percent-encoding in path or query
      "#/requests/4%32",
      "#/requests?state=re%76iew",
      // Invalid request detail ids
      "#/requests/0",
      "#/requests/-1",
      "#/requests/01",
      "#/requests/abc",
      "#/requests/42/extra",
      "#/requests/9007199254740993",
      "#/requests/42?state=opened",
      // Invalid request list query params
      "#/requests?state=bogus",
      "#/requests?state=",
      "#/requests?state=review&state=opened",
      "#/requests?pubkey=02abc",
      `#/requests?pubkey=${VALID_PUBKEY.toUpperCase()}`,
      "#/requests?beforeId=0",
      "#/requests?beforeId=-5",
      "#/requests?beforeId=abc",
      "#/requests?unknown=1",
      // Invalid open-attempts list query params
      "#/open-attempts?state=bogus",
      "#/open-attempts?cursor=bad",
      `#/open-attempts?cursor=123:${VALID_ATTEMPT_ID.toUpperCase()}`,
      "#/open-attempts?cursor=123:short",
      "#/open-attempts?state=unknown&state=sent",
      "#/open-attempts?foo=bar",
      // Invalid open-attempt detail ids
      "#/open-attempts/abc",
      `#/open-attempts/${VALID_ATTEMPT_ID.toUpperCase()}`,
      `#/open-attempts/${VALID_ATTEMPT_ID}0`,
      `#/open-attempts/${VALID_ATTEMPT_ID}/extra`,
      `#/open-attempts/${VALID_ATTEMPT_ID}?x=1`,
      // Invalid actions / pending-channels / overview / statistics / admins queries
      // Also confirms no route can open a form, pre-fill a field, or pick a channel via URL.
      "#/overview?foo=1",
      "#/overview?pause=true",
      "#/pending-channels?foo=1",
      "#/actions?beforeId=0",
      "#/actions?foo=1",
      "#/statistics?days=0",
      "#/statistics?days=14",
      "#/statistics?days=91",
      "#/statistics?days=abc",
      "#/statistics?days=7&days=30",
      "#/statistics?foo=1",
      "#/admins?add=1",
      `#/admins?pubkey=${VALID_PUBKEY}`,
      "#/requests/42?action=refund&amount=5000",
      `#/open-attempts/${VALID_ATTEMPT_ID}?channel=${"a".repeat(64)}:0`,
      // Invalid Lightning Box routes, ids, queries, trailing slashes
      "#/box/",
      "#/box?paused=true",
      "#/box/unknown",
      "#/box/users/",
      "#/box/users/0",
      "#/box/users/-1",
      "#/box/users/01",
      "#/box/users/abc",
      "#/box/users/7/extra",
      "#/box/users/7?action=block",
      "#/box/users?q=",
      `#/box/users?q=${VALID_PUBKEY.toUpperCase()}`,
      "#/box/users?q=toolongaliasprefix",
      "#/box/users?q=bad_alias",
      "#/box/users?q=alice&beforeId=10",
      "#/box/users?beforeId=10&q=Alice",
      "#/box/users?beforeId=0",
      "#/box/users?foo=bar",
      "#/box/payments/",
      "#/box/payments/15",
      "#/box/payments?state=bogus",
      "#/box/payments?userId=0",
      "#/box/payments?userId=abc",
      "#/box/payments?beforeId=0",
      "#/box/payments?credit=1",
      "#/box/withdrawals/",
      "#/box/withdrawals/9",
      "#/box/withdrawals?state=bogus",
      "#/box/withdrawals?userId=0",
      "#/box/withdrawals?beforeId=0",
      "#/box/withdrawals?fail=1",
      "#/box/actions/",
      "#/box/actions?beforeId=0",
      "#/box/actions?foo=1",
      "#/box/statistics/",
      "#/box/statistics?days=14",
      "#/box/statistics?days=0",
      "#/box/statistics?foo=1",
    ];

    for (const hash of refused) {
      const route = parseHashRoute(hash);
      assert.equal(route.view, "not-found", `expected ${hash} to be refused`);
    }
  });

  it("compares routes by semantics and restores each route to its canonical hash", () => {
    assert.equal(routesEqual(parseHashRoute("#/"), parseHashRoute("#/overview")), true);
    assert.equal(routesEqual(parseHashRoute("#/requests/50"), parseHashRoute("#/requests/51")), false);
    assert.equal(routesEqual(parseHashRoute("#/requests/50"), parseHashRoute("#/requests")), false);
    assert.equal(
      routesEqual(
        parseHashRoute(requestsHash({ state: "review", pubkey: VALID_PUBKEY })),
        parseHashRoute(requestsHash({ state: "review", pubkey: VALID_PUBKEY })),
      ),
      true,
    );
    const roundTrips = [
      "#/",
      requestsHash({ state: "review", pubkey: VALID_PUBKEY, beforeId: 42 }),
      requestDetailHash(50),
      openAttemptsHash({ state: "unknown", cursor: `1731628805:${VALID_ATTEMPT_ID}` }),
      openAttemptDetailHash(VALID_ATTEMPT_ID),
      "#/pending-channels",
      actionsHash(12),
      statisticsHash(7),
      "#/admins",
      boxOverviewHash(),
      boxUsersHash({ q: "alice" }),
      boxUsersHash({ beforeId: 10 }),
      boxUsersHash({ q: VALID_PUBKEY, beforeId: 10 }),
      boxUserDetailHash(7),
      boxPaymentsHash({ state: "review", userId: 7, beforeId: 20 }),
      boxWithdrawalsHash({ state: "unknown", userId: 7, beforeId: 12 }),
      boxActionsHash(5),
      boxStatisticsHash(90),
    ];
    for (const hash of roundTrips) {
      const parsed = parseHashRoute(hash);
      assert.equal(routeToHash(parsed), hash);
      assert.equal(routesEqual(parseHashRoute(routeToHash(parsed)), parsed), true);
    }
  });
});
