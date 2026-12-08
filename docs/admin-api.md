# Admin API

All admin endpoints live under `/admin/api/`.

Dunder serves plain HTTP and must run behind a TLS-terminating reverse proxy listed in `limits.trustedProxies`.

- Routing matches the exact raw path and HTTP method. Trailing slashes and percent-encoded paths (including `%` in route parameters) return `404`.
- All responses are JSON (`Content-Type: application/json`) and carry `Cache-Control: no-store`.
- CORS is never enabled under `/admin/api/` (and `OPTIONS` is not allowed).
- Every non-`GET` endpoint requires:
  - Exactly one `Origin` header equal to the configured `publicDomain` origin (`https://<host>[:<port>]`, lower-case, no trailing slash).
  - Exactly one `Content-Type` header with media type `application/json` (optionally `; charset=utf-8`).
  - Missing or mismatched headers are refused (`403` / `415`) before checking sessions or reading the request body.
- Every authenticated endpoint checks `Sec-Fetch-Site` before looking up the session: if present and neither `same-origin` nor `none`, the request is refused (`403`).
- All endpoints under `/admin/api/` are covered by the per-IP rate limit (`limits.requestsPerIpPerMinute`, IPv6 bucketed by `/64`), applied before reading the body or verifying any signature.
- Except for `GET /admin/api/login` (which follows LUD-04), success responses include `"status": "OK"` and error responses include `"status": "ERROR"`, a machine `"code"`, and a `"reason"`.
- Monetary amounts are integers with unit-suffixed names (`Sat` / `Msat`). Timestamps are Unix seconds in UTC.
- Payment preimages are **never** returned by any admin endpoint.
- Errors never reveal whether a session cookie, a login token, or a `k1` challenge exists, with one deliberate exception: `GET /admin/api/login` names the caller's verified public key when the signature is valid but the key is not a configured admin, so an operator can bootstrap the first admin. Every other client-side refusal on `GET /admin/api/login` returns the same generic reason.

## Reverse proxy requirement

- `publicDomain` must use `https://`. If `publicDomain` is configured with `http://`, Dunder logs a warning once at startup and refuses every `/admin/api/` request with `403` (`ADMIN_API_DISABLED`). (The wallet API under `/api/v1/` keeps working with an `http://` origin.)
- **Every** `/admin/api/` request (including `GET /admin/api/login`, which arrives from wallets through the same proxy) is refused with `403` (`HTTPS_REQUIRED`) unless the direct TCP peer is in `limits.trustedProxies` and sends a single `X-Forwarded-Proto: https` header.
- The reverse proxy **must** set `X-Forwarded-Proto` itself on every request and must never pass a client-supplied value through.

## Sessions

- Cookie name: `__Host-dunder_session`
- Attributes: `Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=43200` (no `Domain` attribute; `Secure` is always on and cannot be disabled).
- Only the SHA-256 hash of the 32-byte random token is stored in SQLite (`admin_session.token_hash`).
- Idle timeout: **30 minutes** since `last_seen_at`. `last_seen_at` is refreshed only by requests known to come from Dunder's own origin: an authenticated non-`GET` request whose `Origin` and `Dunder-Acting-Admin` headers passed, or a `GET` request with `Sec-Fetch-Site: same-origin` (written at most once per minute so ordinary reads do not write to SQLite on every request). A write refused with `ACTING_ADMIN_REQUIRED` or `ACTING_ADMIN_MISMATCH` does not refresh `last_seen_at`. Authenticated `GET` requests with `Sec-Fetch-Site: none` or without `Sec-Fetch-Site` are served while the session is valid, but do not count as activity — a non-browser client must send `Sec-Fetch-Site: same-origin` on `GET` requests or it will be logged out after the 30-minute idle timeout.
- Absolute timeout: **12 hours** since `created_at` (`expires_at`).
- Both timeouts are judged at the moment Dunder handles the request in the database, not at the moment it arrived.
- Every authenticated request verifies that the session's admin still exists in the `admin` table, and every admin write re-verifies the session inside the same `BEGIN IMMEDIATE` write transaction, with the time read after the write lock is held, so a session that was revoked or timed out while the request was in flight commits nothing. Removing an admin deletes their sessions immediately (`ON DELETE CASCADE`).
- Because the session cookie belongs to the browser rather than to a single tab, every authenticated admin write also requires a `Dunder-Acting-Admin` header naming the 66-character lower-case hex public key of the admin the client believes it is acting as; if another tab signed in as a different admin, Dunder refuses the write with `409` (`ACTING_ADMIN_MISMATCH`) without refreshing `last_seen_at` or acting on the body.
- Expired session rows are swept whenever sessions are created, touched, expired, or logged out.

## Login endpoints

Starting a login keeps **no server state**. Dunder makes a random 32-byte secret at startup and holds it in memory only. `k1` carries its own expiry (**5 minutes** ahead) and a tag computed with that secret, and `token` is derived from `k1` with the same secret, so Dunder can recognise both later without having stored them. Only a wallet callback for a `k1` that Dunder issued and that has not expired, with a valid secp256k1 signature from a configured admin, adds an entry to the in-memory approval map (capped at **1,000** entries; an entry is dropped when its `k1` expires).

A restart of Dunder ends every login in progress: the new process has a new secret.

### `POST /admin/api/login/start`

Starts a new LNURL-auth (LUD-04) login challenge without allocating server state. Requires `Origin` and `Content-Type: application/json`.

Request body: `{}` (or empty body).

Response (`200 OK`):

```json
{
  "status": "OK",
  "lnurl": "lnurl1...",
  "k1": "64-char-lowercase-hex",
  "token": "64-char-lowercase-hex",
  "expiresInSecs": 300
}
```

- `lnurl` encodes `https://<publicDomain host>/admin/api/login?tag=login&k1=<k1>&action=login` using Bech32 (LUD-01).
- `token` is a 32-byte secret returned only here. The browser sends `token` and `k1` to `POST /admin/api/login/complete`.
- `expiresInSecs` is how long the challenge lives, for a countdown. The expiry inside `k1` is on Dunder's own clock and means nothing to a client. That clock does not run while a Linux host is suspended, so the countdown is approximate: after a suspend a challenge can live longer than the countdown shows.

### `GET /admin/api/login`

LUD-04 callback invoked by the admin's Lightning wallet through the reverse proxy (no cookie, no `Origin`; still requires `X-Forwarded-Proto: https` from `limits.trustedProxies`).

Query parameters:

- `tag`: must be `login`.
- `k1`: 64 hex characters.
- `sig`: DER-encoded secp256k1 ECDSA signature in hex (16 to 146 hex characters, even length).
- `key`: 66 hex characters (compressed secp256k1 public key).
- `action` (optional): if present, must be `login`.

`k1` must be one that this Dunder process issued and that has not expired. Each `k1` approves at most one login and cannot be approved again.

Response (`200 OK`):

```json
{
  "status": "OK"
}
```

Error response (`400 Bad Request`):

```json
{
  "status": "ERROR",
  "reason": "Public key 02... is not an admin."
}
```

When the signature is valid but `key` is not in the `admin` table, Dunder logs the key at `info` level and returns it in `reason`. Every other client-side refusal (malformed query, a `k1` that was not issued by this process or has expired, invalid signature, already-approved or used `k1`, approval map full) returns the same generic reason (`"Invalid LNURL-auth request."`). A `k1` that was not issued or has expired is refused before the signature is checked, so in that case a key that is not an admin gets the generic reason too.

### `POST /admin/api/login/complete`

Polled by the browser after `POST /admin/api/login/start`. Requires `Origin`, `Content-Type: application/json`, and `X-Forwarded-Proto: https` from a peer in `limits.trustedProxies`.

Request body:

```json
{
  "token": "64-char-lowercase-hex",
  "k1": "64-char-lowercase-hex"
}
```

Response (`200 OK`) while awaiting wallet approval:

```json
{
  "status": "OK",
  "state": "pending"
}
```

Response (`200 OK`) once approved (sets the `__Host-dunder_session` cookie with a fresh random token and marks `k1` used until it expires):

```json
{
  "status": "OK",
  "state": "authenticated",
  "admin": {
    "pubkey": "66-char-lowercase-hex",
    "name": "Alice"
  },
  "createdAt": 1731628800,
  "expiresAt": 1731672000,
  "idleExpiresAt": 1731630600
}
```

`401` (`INVALID_LOGIN_TOKEN`) is returned when `k1` was not issued by this Dunder process (this includes every login started before a restart), when `k1` has expired, when `token` does not belong to `k1`, and when the login was already completed. On `401` the client stops polling and starts a new login. `pending` is only ever returned for a live `k1` with its own token.

### `POST /admin/api/logout`

Deletes the current session (if any) and clears the `__Host-dunder_session` cookie (`Max-Age=0`). Requires `Origin` and `Content-Type: application/json`.

Request body: `{}` (or empty body).

Response (`200 OK`):

```json
{
  "status": "OK"
}
```

## Authenticated read-only endpoints

All endpoints below require a valid `__Host-dunder_session` cookie. Unauthenticated requests return `401` (`UNAUTHORIZED`).

### `GET /admin/api/session`

Returns the authenticated admin identity and session deadlines.

Response (`200 OK`):

```json
{
  "status": "OK",
  "admin": {
    "pubkey": "66-char-lowercase-hex",
    "name": "Alice"
  },
  "createdAt": 1731628800,
  "lastSeenAt": 1731628860,
  "expiresAt": 1731672000,
  "idleExpiresAt": 1731630660
}
```

### `GET /admin/api/overview`

Summary counts for the dashboard front page. Reads SQLite, config, and the in-memory runtime switch only (no lnd calls). The database counts are cached in memory for up to **5 seconds** (with single-flight coalescing) so repeated dashboard refreshes do not repeatedly scan `channel_request` on the SQLite connection shared with the payment worker. The three channel-opening switch booleans are read outside that cache, and admin actions that change request states invalidate the cache, so changes are visible immediately.

Response (`200 OK`):

```json
{
  "status": "OK",
  "channelOpeningEnabled": true,
  "channelOpeningConfigEnabled": true,
  "channelOpeningPaused": false,
  "requestsByState": {
    "registered": 2,
    "settling": 0,
    "settled": 1,
    "opened": 15,
    "cancelled": 4,
    "review": 1,
    "refunded": 0
  },
  "owed": {
    "count": 1,
    "receivePushSat": 98800
  },
  "reviewCount": 1,
  "unknownOpenAttemptCount": 0
}
```

- `channelOpeningConfigEnabled`: the `channel.openingEnabled` value from the config file.
- `channelOpeningPaused`: the persisted runtime pause switch (`runtime_setting.channel_opening_paused`).
- `channelOpeningEnabled`: the effective combined switch (`channelOpeningConfigEnabled && !channelOpeningPaused`). The API cannot switch opening on when the config says off.
- `owed.count` is the number of requests in `settled`; `owed.receivePushSat` is the sum of `pushSat` across `settled` `receive` requests.

### `GET /admin/api/node`

Returns the lnd node's identity, sync status, block height, and on-chain balance for the `default` account (the account channel opens spend from).

Calls lnd's `GetInfo` and `WalletBalance` RPCs with the same 20-second deadline used by admin action checks. Results are cached in memory via `SingleFlightCache` for **10 seconds** on success and **3 seconds** on error so a refreshing dashboard cannot hammer lnd. No preimage, macaroon, or filesystem path is ever returned.

Response (`200 OK`):

```json
{
  "status": "OK",
  "identityPubkey": "66-char-lowercase-hex",
  "alias": "dunder",
  "version": "0.21.8-beta ...",
  "blockHeight": 850144,
  "syncedToChain": true,
  "onChainBalance": {
    "confirmedSat": 14500000,
    "unconfirmedSat": 250000,
    "anchorReserveSat": 40000
  }
}
```

- `confirmedSat` is the confirmed balance of lnd's `default` account (the account channel opens spend from).
- `anchorReserveSat` is the amount lnd requires the wallet to keep for its anchor channels. It is not a balance of its own: Dunder subtracts it from `confirmedSat` when it checks whether a channel can be funded. lnd works it out from the number of anchor channels, not from what the wallet holds, so it can be larger than `confirmedSat`.
- `unconfirmedSat` is for display only. lnd works it out from two separate wallet reads, and a block arriving between them can make it negative for a moment; Dunder reports `0` then.

If lnd is unreachable, does not answer within 20 seconds, or refuses or fails either call (`GetInfo`, `WalletBalance`; for example a macaroon without the permission), returns `503` (`LND_UNAVAILABLE`). The code means "Dunder got no usable answer from lnd", not only "lnd is down".

### `GET /admin/api/requests`

Lists channel requests newest first (`id DESC`).

Query parameters (all optional):

- `state`: one of `registered`, `settling`, `settled`, `opened`, `cancelled`, `review`, `refunded`.
- `pubkey`: 66 lower-case hex characters.
- `beforeId`: positive integer cursor; returns rows with `id < beforeId`.
- `limit`: integer `1` to `100` (default `50`).

Response (`200 OK`):

```json
{
  "status": "OK",
  "requests": [
    {
      "id": 42,
      "kind": "receive",
      "pubkey": "02...",
      "paymentHash": "64-char-lowercase-hex",
      "invoice": "lnbc1...",
      "lndAddIndex": 12,
      "invoiceAmountMsat": 100000000,
      "feeMsat": 1200000,
      "capacitySat": 1010000,
      "pushSat": 98800,
      "state": "opened",
      "amountPaidMsat": 100000000,
      "channelPoint": "abcd...:0",
      "note": null,
      "createdAt": 1731628800,
      "expiresAt": 1731629400,
      "updatedAt": 1731628810,
      "settledAt": 1731628805,
      "openedAt": 1731628810
    }
  ],
  "nextBeforeId": null
}
```

### `GET /admin/api/requests/<id>`

Returns one channel request by positive integer `<id>`, together with `receivedMsat` (the integer sum of its `request_htlc` parts recorded as `settled`, independent of the 500-row display cap), its recorded payment parts (`request_htlc`, up to 500), open attempts (`channel_open_attempt`, newest first, up to 100), and recorded admin actions (`admin_action`, newest first, up to 100).

Response (`200 OK`):

```json
{
  "status": "OK",
  "request": { "...": "same shape as GET /admin/api/requests" },
  "receivedMsat": 100000000,
  "htlcs": [
    {
      "chanId": "17592186044416000001",
      "htlcIndex": "0",
      "amountMsat": 100000000,
      "expiryHeight": 850144,
      "resolution": "settled",
      "offchain": true
    }
  ],
  "htlcsTruncated": false,
  "openAttempts": [
    { "...": "same shape as GET /admin/api/open-attempts" }
  ],
  "openAttemptsTruncated": false,
  "actions": [
    { "...": "same shape as GET /admin/api/actions" }
  ],
  "actionsTruncated": false
}
```

`chanId` and `htlcIndex` are encoded as unsigned decimal strings because lnd alias short channel IDs exceed JavaScript's `Number.MAX_SAFE_INTEGER`. `offchain` is `null` while `resolution` is `"pending"`, `true` when resolved in the channel, and `false` when resolved on-chain. `htlcsTruncated`, `openAttemptsTruncated`, and `actionsTruncated` are `true` when more rows exist beyond the 500 / 100 / 100 caps.

### `GET /admin/api/open-attempts`

Lists channel open attempts newest first (`createdAt DESC, id DESC`).

Query parameters (all optional):

- `state`: one of `reserved`, `sent`, `unknown`, `opened`, `cancelled`.
- `cursor`: opaque `<createdAt>:<32-char-lowercase-hex-id>` from a previous response's `nextCursor`.
- `limit`: integer `1` to `100` (default `50`).

Response (`200 OK`):

```json
{
  "status": "OK",
  "openAttempts": [
    {
      "id": "32-char-lowercase-hex",
      "requestId": 42,
      "pubkey": "02...",
      "state": "unknown",
      "capacitySat": 1010000,
      "pushSat": 98800,
      "zeroConf": true,
      "taproot": true,
      "baselineOpenChannelPoints": ["txid:0"],
      "baselineClosedChannelPoints": [],
      "channelPoint": null,
      "failureKind": "ambiguous",
      "error": "lnd RPC OpenChannelSync timed out after 120s",
      "createdAt": 1731628805,
      "updatedAt": 1731628925
    }
  ],
  "nextCursor": null
}
```

`baselineOpenChannelPoints` and `baselineClosedChannelPoints` are returned as string arrays when the stored JSON parses cleanly, or as the raw stored string if corrupt so an operator can still inspect a stuck attempt.

### `GET /admin/api/open-attempts/<id>`

Returns one open attempt by its 32-character lower-case hex `<id>`, together with its request id and state, whether its stored baselines parse, every channel point an admin has acknowledged as not belonging to this attempt, and—when lnd answers within 20 seconds—the wallet's channels now with Dunder's judgement of each channel and the channel-list verdict computed by the same baseline comparison the worker and refund check use.

Response (`200 OK`) when lnd responds:

```json
{
  "status": "OK",
  "openAttempt": { "...": "same shape as GET /admin/api/open-attempts" },
  "requestId": 42,
  "requestState": "settled",
  "baselinesParse": true,
  "acknowledgedChannels": [
    {
      "channelPoint": "abcd...:0",
      "adminPubkey": "66-char-lowercase-hex",
      "adminName": "Alice",
      "note": "Wallet opened this channel itself",
      "createdAt": 1731628900
    }
  ],
  "lndAvailable": true,
  "error": null,
  "verdict": {
    "status": "unexpectedOpenChannel",
    "channelPoint": "ef01...:0",
    "reason": "Open or pending-open channel ef01...:0 is not in the attempt's open baseline or acknowledged channels."
  },
  "channels": [
    {
      "channelPoint": "ef01...:0",
      "list": "open",
      "capacitySat": 50000,
      "initiator": "wallet",
      "judgement": "unexplained",
      "otherAttemptId": null,
      "recordedRequestId": null
    }
  ]
}
```

- Each entry in `channels` is deduplicated across lnd's lists (`list` is one of `open`, `pendingOpen`, `closing`, `closed`), with `capacitySat`, `initiator` (`dunder`, `wallet`, or `unknown`), and `judgement` (evaluated in this order):
  - `attemptMemo`: carries `dunder-payout:<attempt id>`.
  - `otherAttemptMemo`: carries another attempt's memo (`otherAttemptId` names it).
  - `baseline`: explained by this attempt's stored baselines.
  - `acknowledged`: an admin acknowledged this channel point for this attempt.
  - `recordedElsewhere`: stored as the opened channel point of another attempt or request (`recordedRequestId` names it).
  - `unexplained`: none of the above.
- `verdict.status` is one of `clean`, `matchingMemo`, `matchingMemoInClosingChannel`, `corruptBaseline`, `unidentifiedPeerChannel`, `unexpectedOpenChannel`, `unexpectedClosedChannel`.
- If lnd is unreachable or does not answer within 20 seconds, the endpoint still returns `200 OK` with all stored fields, `"lndAvailable": false`, a generic `"error"`, `"verdict": null`, and `"channels": []`.

### `GET /admin/api/pending-channels`

Returns pending channels reported by lnd's `PendingChannels` RPC.

Response (`200 OK`) when lnd responds:

```json
{
  "status": "OK",
  "lndAvailable": true,
  "error": null,
  "totalLimboBalanceSat": 0,
  "pendingOpenChannels": [
    {
      "remoteNodePub": "02...",
      "channelPoint": "txid:0",
      "capacitySat": 1010000,
      "localBalanceSat": 910000,
      "remoteBalanceSat": 98800,
      "private": true,
      "memo": "dunder-payout:...",
      "commitFeeSat": 1200,
      "confirmationsUntilActive": 1,
      "confirmationHeight": 0,
      "fundingExpiryBlocks": 2016
    }
  ],
  "waitingCloseChannels": [
    {
      "remoteNodePub": "02...",
      "channelPoint": "txid:0",
      "capacitySat": 500000,
      "localBalanceSat": 400000,
      "remoteBalanceSat": 98000,
      "private": true,
      "memo": "",
      "limboBalanceSat": 400000,
      "closingTxid": "64-char-lowercase-hex"
    }
  ],
  "pendingForceClosingChannels": [
    {
      "remoteNodePub": "02...",
      "channelPoint": "txid:1",
      "capacitySat": 200000,
      "localBalanceSat": 150000,
      "remoteBalanceSat": 48000,
      "private": true,
      "memo": "",
      "limboBalanceSat": 150000,
      "closingTxid": "64-char-lowercase-hex",
      "maturityHeight": 891564,
      "blocksTilMaturity": 144,
      "recoveredBalanceSat": 0
    }
  ]
}
```

If lnd is unreachable or does not answer within this endpoint's 10-second RPC deadline, the endpoint still returns `200 OK` with `"lndAvailable": false`, a generic `"error"` message, `"totalLimboBalanceSat": null`, and empty channel lists so the rest of the dashboard remains usable.

### `GET /admin/api/actions`

Lists recorded money-affecting admin actions newest first (`id DESC`). Each row copies the acting admin's public key and name at the time of the action (so removing an admin later leaves the audit trail intact) and cannot be updated or deleted.

Query parameters (all optional):

- `beforeId`: positive integer cursor; returns rows with `id < beforeId`.
- `limit`: integer `1` to `100` (default `50`).

Response (`200 OK`):

```json
{
  "status": "OK",
  "actions": [
    {
      "id": 12,
      "adminPubkey": "66-char-lowercase-hex",
      "adminName": "Alice",
      "action": "refund_request",
      "requestId": 42,
      "attemptId": null,
      "channelPoint": null,
      "amountMsat": 5000000,
      "note": "Returned 5000 sat on-chain txid ...",
      "createdAt": 1731628900
    }
  ],
  "nextBeforeId": null
}
```

`action` is one of `pause_channel_opening`, `resume_channel_opening`, `refund_request`, `return_to_settled`, `acknowledge_channel`, `mark_attempt_opened`, `cancel_settling_request`. `requestId` is `null` for channel-opening switch changes and non-null for all other actions. `attemptId` and `channelPoint` are non-null for `acknowledge_channel` and `mark_attempt_opened` and `null` for all other actions. `amountMsat` is a non-negative integer for `refund_request` (`0` when closing a `review` request for which nothing arrived) and `null` for all other actions.

### `GET /admin/api/stats/daily`

Returns daily counts of requests created and channels opened, split by product kind (`receive`, `purchase`), over the last `days` UTC days ending with today (oldest first). Reads SQLite only (no lnd calls), scanning only rows inside the requested window via covering indexes on `(created_at, kind)` and `(opened_at, kind) WHERE opened_at IS NOT NULL`.

Query parameters (all optional):

- `days`: integer `1` to `90` (default `30`). Any non-integer, out-of-range value, unknown parameter, or repeated parameter returns `400` (`INVALID_REQUEST`).

A day is a UTC day computed in integer arithmetic (`unix_seconds / 86400`, no date functions and no floating point). Every day in the window is present in `daily`, with zeros on days where nothing happened, so clients never have to guess whether a gap means zero or missing data. The last element is the UTC day that was in progress at `generatedAt`; the `dayStartUnix` values are consecutive multiples of `86400`.

Counts only: no fee or amount totals are returned, because summing fees would read as profit while Dunder does not record actual on-chain channel-opening costs.

Results are cached in memory via `SingleFlightCache`, keyed by `days`, for **60 seconds** on success and **3 seconds** on error. Admin actions do not invalidate this cache; `generatedAt` reports the Unix time (UTC) when the cached counts were read from SQLite. An answer cached before the UTC day changed is not served after it: Dunder reads the counts again, so the last element is the current UTC day.

Response (`200 OK`):

```json
{
  "status": "OK",
  "days": 2,
  "generatedAt": 1731672000,
  "daily": [
    {
      "dayStartUnix": 1731542400,
      "requestsCreated": {
        "receive": 0,
        "purchase": 0
      },
      "channelsOpened": {
        "receive": 0,
        "purchase": 0
      }
    },
    {
      "dayStartUnix": 1731628800,
      "requestsCreated": {
        "receive": 4,
        "purchase": 2
      },
      "channelsOpened": {
        "receive": 3,
        "purchase": 1
      }
    }
  ]
}
```

- `dayStartUnix`: midnight UTC of the bucketed day (`day_number * 86400`).
- `requestsCreated`: counts of `channel_request` rows whose `created_at` falls in `[dayStartUnix, dayStartUnix + 86400)`, in any state.
- `channelsOpened`: counts of `channel_request` rows whose `opened_at` falls in `[dayStartUnix, dayStartUnix + 86400)`.

## Operator action endpoints

All endpoints below require a valid session, exact `Origin`, `Content-Type: application/json`, a single `Dunder-Acting-Admin: <66 lower-case hex characters>` header matching the authenticated session's admin public key (checked after session authentication and before acting on the body; missing, repeated, or malformed returns `400 ACTING_ADMIN_REQUIRED`, mismatch returns `409 ACTING_ADMIN_MISMATCH`), and a JSON object body (JSON arrays and primitives are refused with `400 INVALID_REQUEST`). Every write re-verifies the acting session inside the `BEGIN IMMEDIATE` transaction that performs the change and inserts the `admin_action` row. Post-commit side effects (in-memory switch update, cache invalidations, and worker wakes) run inside the database job immediately after SQLite commits, so a client disconnecting after dispatch cannot leave stale caches or un-woken workers. If the session has ended or any precondition fails, nothing is written and no `admin_action` row is recorded. Changes are logged at `info` level with the acting admin's public key.

### `POST /admin/api/channel-opening`

Sets the persisted runtime channel-opening pause flag (`runtime_setting.channel_opening_paused`), which survives restarts. Channel opening is on only when both `channel.openingEnabled` in the config file is `true` and the runtime switch is not paused; the API cannot turn opening on when the config says off.

While paused, behaviour matches `channel.openingEnabled = false`: new `/register` and `/purchase` requests are refused (`503 PRODUCT_DISABLED`), held payments are cancelled (including a `settling` payment whose settle has not yet been begun), already-settled requests wait (`/claim` reports `"paused"`), and the database refuses new `channel_open_attempt` reservations and returns no `settling` preimage while paused. No settle is begun once a pause has committed: the payment worker reads no preimage after that. A settle that the worker had begun just before the pause committed is not taken back, and the pause does not wait for it: its `SettleInvoice` call can reach lnd after the pause has answered, for instance while lnd is slow to answer or the connection to lnd is still being set up. At most one such call exists. If it settles its invoice, the request may still show as `settling` when the pause answers: the payment worker records `settled` on a later pass, after reading the invoice from lnd, and the request then waits for a resume. Attempts already reserved or sent continue to be reconciled as usual.

Request body:

```json
{
  "paused": true,
  "note": "Pausing during fee spike"
}
```

`note` is optional; when provided and non-blank, it is trimmed and must be at most 500 UTF-8 bytes with no control characters (empty or whitespace-only values without control characters are stored as `null`). Setting `paused` to its current value is not an error (`200 OK` with `"changed": false`, `"action": null`) and writes no `admin_action` row. Resuming wakes both the channel worker and the payment worker.

Response (`200 OK`):

```json
{
  "status": "OK",
  "channelOpeningEnabled": false,
  "channelOpeningConfigEnabled": true,
  "channelOpeningPaused": true,
  "changed": true,
  "action": {
    "id": 11,
    "adminPubkey": "66-char-lowercase-hex",
    "adminName": "Alice",
    "action": "pause_channel_opening",
    "requestId": null,
    "attemptId": null,
    "channelPoint": null,
    "amountMsat": null,
    "note": "Pausing during fee spike",
    "createdAt": 1731628850
  }
}
```

### `POST /admin/api/requests/<id>/refund`

Records a manual refund for request `<id>`, inserting a `refund_request` `admin_action` row (carrying `amountMsat`) and moving its state to `refunded` in the same transaction.

**Dunder does not pay anything.** The admin must record the refund first via this endpoint and send the money back by hand second, so a late channel open cannot follow a refund.

Request body:

```json
{
  "note": "Returned 5000 sat to wallet via bolt11 payment hash ...",
  "amountMsat": 5000000
}
```

- `note` is required (what was paid back, where, and a reference), trimmed, 1 to 500 UTF-8 bytes, with no control characters.
- `amountMsat` is required: an integer in millisatoshi with `0 <= amountMsat <= receivedMsat`, where `receivedMsat` is the integer sum of the request's `request_htlc` parts recorded as `settled` (`SUM(amount_msat) WHERE resolution = 'settled'`). Values below `0` or non-integers return `400` (`INVALID_REQUEST`); values above `receivedMsat` return `409` (`REFUND_AMOUNT_EXCEEDS_RECEIVED`) with a reason stating `receivedMsat`.
- Passing `amountMsat: 0` is how an admin closes a `review` request for which nothing arrived (for example, every payment part failed): nothing is owed back, the state becomes `refunded`, and the action row records `0`.

Checked before asking lnd and against lnd before anything is written, in this order:

- The request must be refundable (see the first precondition below). Otherwise `409` (`REQUEST_NOT_REFUNDABLE`), without asking lnd.
- The request must have no `pending` payment part. Otherwise `409` (`PENDING_PAYMENT_PARTS`), without asking lnd.
- Every open attempt the request has ever had must already be `cancelled`. If any attempt is `reserved`, `sent`, `unknown`, or `opened`: `409` (`ACTIVE_OPEN_ATTEMPT`), without asking lnd.
- If the request has any sent attempt (`failure_kind IS NOT NULL`; attempts cancelled while `reserved` never reached lnd), Dunder reads the wallet's channels from lnd and runs the same memo and baseline check used by reconciliation (conditions 3 to 5): no channel may lack a channel point, no channel in any list may carry a sent attempt's memo, every open or pending-open channel point must be in the attempt's open baseline or acknowledged for that attempt, every closing or closed channel point must be in its closed baseline, open baseline, or acknowledged for that attempt, and both baselines must parse cleanly.
  - If a channel carries a sent attempt's memo: `409` (`CHANNEL_EXISTS_FOR_REQUEST`, the reason names the channel point).
  - If a channel appeared since the attempt and cannot be explained (including a closed channel whose memo lnd does not return), a channel lacks a channel point, or a baseline is unreadable: `409` (`UNEXPLAINED_WALLET_CHANNEL`, the reason names the channel point when applicable). Nothing is recorded; if the channel was not opened by that attempt, acknowledge it via `POST /admin/api/open-attempts/<attempt id>/acknowledge-channel` first.
  - If lnd cannot be asked within 20 seconds: `503` (`LND_UNAVAILABLE`); nothing is recorded.

Preconditions checked again inside the write transaction (and enforced by database triggers):

- The request is in `review` (either `receive` or `purchase`), or in `settled` with kind `purchase` (a `receive` request in `settled` is not refundable: its payout is the wallet's own money and the channel is how it is paid). Otherwise `409` (`REQUEST_NOT_REFUNDABLE`), including a second refund of an already-`refunded` request.
- The request has no `pending` payment part (`request_htlc.resolution = 'pending'`). Otherwise `409` (`PENDING_PAYMENT_PARTS`).
- The request has no open attempt in `reserved`, `sent`, `unknown`, or `opened`. Otherwise `409` (`ACTIVE_OPEN_ATTEMPT`).
- The request's open attempts are still the exact ones that were checked (all `cancelled`). Otherwise `409` (`OPEN_ATTEMPTS_CHANGED`); send the request again. This comparison is made by the transaction code only: the database enforces the states of the attempts, and has no record of which ones were checked.
- `amountMsat <= receivedMsat` (the settled HTLC sum). Otherwise `409` (`REFUND_AMOUNT_EXCEEDS_RECEIVED`).

Response (`200 OK`):

```json
{
  "status": "OK",
  "request": { "...": "updated request (state: \"refunded\")" },
  "receivedMsat": 5000000,
  "action": { "...": "recorded refund_request admin_action (amountMsat: 5000000)" }
}
```

### `POST /admin/api/requests/<id>/return-to-settled`

Returns a `review` request `<id>` to `settled`, records a `return_to_settled` `admin_action` row in the same transaction, and wakes the channel worker so it can open the channel.

Request body:

```json
{
  "note": "Verified on-chain HTLC claim confirmed 12 blocks deep"
}
```

`note` is required, trimmed, 1 to 500 UTF-8 bytes, with no control characters.

Preconditions checked inside the write transaction (and enforced by database triggers):

- The request is in `review`. Otherwise `409` (`REQUEST_NOT_IN_REVIEW`).
- The request has no `pending` payment part. Otherwise `409` (`PENDING_PAYMENT_PARTS`).
- The `request_htlc` parts recorded as `settled` (including parts claimed on-chain with `offchain = 0`) sum to at least `invoiceAmountMsat` in integer arithmetic. If a failed part left a shortfall, the request cannot return to `settled` and must be refunded instead (`409` `INSUFFICIENT_SETTLED_AMOUNT`).
- The request has no open attempt in `reserved`, `sent`, `unknown`, or `opened`. Otherwise `409` (`ACTIVE_OPEN_ATTEMPT`).

Response (`200 OK`):

```json
{
  "status": "OK",
  "request": { "...": "updated request (state: \"settled\")" },
  "action": { "...": "recorded return_to_settled admin_action" }
}
```

### `POST /admin/api/open-attempts/<id>/acknowledge-channel`

Records that an admin has confirmed a channel with the attempt's wallet was **not** opened by open attempt `<id>` (for example, the wallet opened a channel to Dunder itself while the attempt was unresolved). Stored as an append-only `acknowledge_channel` `admin_action` row carrying `requestId`, `attemptId`, and `channelPoint`; once stored it is never removed.

**This action does not cancel the attempt.** Everywhere a channel point is checked against an attempt's baselines (worker reconciliation, the worker's check before it opens again for a request with a released attempt, and the pre-refund check), acknowledged channel points count as explained. An acknowledgement counts for the attempt it was made on and for no other: a channel that several released attempts of a request do not explain is acknowledged on each. Every other rule (memo checks, both release-delay clocks, seeing the wallet disconnected, corrupt-baseline and missing-channel-point rules) still applies, and the channel worker still decides when to release the attempt. After commit, Dunder invalidates the overview cache and wakes the channel worker.

Request body:

```json
{
  "channelPoint": "64-char-lowercase-hex:0",
  "note": "Wallet opened a 50k sat channel to Dunder itself"
}
```

- `channelPoint` must be 64 lower-case hex characters, `:`, and a `u32` output index (no leading zeros except `0`). Otherwise `400` (`INVALID_REQUEST`).
- `note` is required, trimmed, 1 to 500 UTF-8 bytes, with no control characters.

Preconditions (checked against lnd with a 20-second timeout—`503` `LND_UNAVAILABLE` on failure—and re-checked inside the write transaction where the database can):

- The attempt exists (`404` `NOT_FOUND`) and is `unknown`, or `cancelled` and was sent (`failure_kind IS NOT NULL`). Otherwise `409` (`ATTEMPT_STATE_NOT_ALLOWED`).
- The attempt's request is in `settled` or `review` (not `opened`, `refunded` or `cancelled`). Otherwise `409` (`REQUEST_ALREADY_FINAL`).
- Acknowledging the same `channelPoint` on the same attempt again is idempotent: returns `200 OK` with `"changed": false`, `"action": null`, and writes nothing.
- Both stored baselines parse cleanly. Otherwise `409` (`CORRUPT_BASELINE`).
- The channel is present in lnd's channel lists for the attempt's wallet now. Otherwise `409` (`CHANNEL_NOT_FOUND_ON_LND`).
- The channel does not carry this attempt's memo. Otherwise `409` (`CHANNEL_CARRIES_ATTEMPT_MEMO`, telling the admin to use `mark-opened`).
- The channel is not already in the attempt's baselines. Otherwise `409` (`CHANNEL_IN_BASELINE`).
- The channel does not look like the attempt's own channel. Dunder puts the attempt's memo on every channel it opens for a payout, and lnd reports the memo of open and pending-open channels, so for those the memo decides: one without this attempt's memo can be acknowledged. A channel carrying the memo of a different attempt can be acknowledged in any list (that attempt's open call made it). A closing or closed channel without an attempt memo (lnd does not report the memo of a closed channel) is refused with `409` (`CHANNEL_MATCHES_ATTEMPT`) when lnd reports that Dunder opened it (or cannot say who opened it), its capacity equals the attempt's `capacitySat`, and it is not already stored as the `channelPoint` of another open attempt.

Response (`200 OK`):

```json
{
  "status": "OK",
  "attemptId": "32-char-lowercase-hex",
  "channelPoint": "64-char-lowercase-hex:0",
  "changed": true,
  "action": { "...": "recorded acknowledge_channel admin_action (or null when changed is false)" }
}
```

### `POST /admin/api/open-attempts/<id>/mark-opened`

Marks open attempt `<id>` as `opened` with `channelPoint` and moves its `settled` request to `opened`, inserting a `mark_attempt_opened` `admin_action` row in the same transaction. Used when the attempt did open a channel that lnd can no longer match automatically by memo (the channel closed before reconciliation saw it, or the attempt was cancelled before the channel showed up—including resolving a `settled` request held back by guard 4 because a channel carries the memo of an earlier cancelled attempt, or because a channel that has closed, and so shows no memo, is not explained for that attempt). Dunder pays nothing; this closes the payout. After commit, Dunder invalidates the overview cache.

Request body:

```json
{
  "channelPoint": "64-char-lowercase-hex:0",
  "note": "Verified channel opened by this attempt closed before reconciliation"
}
```

- `channelPoint` and `note` follow the same validation rules as `acknowledge-channel` (`400` `INVALID_REQUEST`).

Preconditions (checked against lnd with a 20-second timeout—`503` `LND_UNAVAILABLE` on failure—and re-checked inside the write transaction and by database triggers/indexes):

- The attempt exists (`404` `NOT_FOUND`) and is `unknown`, or `cancelled` and was sent (`failure_kind IS NOT NULL`). Never `reserved` or `sent`. Otherwise `409` (`ATTEMPT_STATE_NOT_ALLOWED`).
- Its request is in `settled` (a request in `review` must first be returned to `settled` via `return-to-settled`). Otherwise `409` (`REQUEST_NOT_SETTLED`).
- The request has no other attempt in `reserved`, `sent`, `unknown`, or `opened`. Otherwise `409` (`ACTIVE_OPEN_ATTEMPT`).
- Both stored baselines parse cleanly (`409` `CORRUPT_BASELINE`) and `channelPoint` is in neither baseline (`409` `CHANNEL_IN_BASELINE`).
- `channelPoint` has not been acknowledged for this attempt (`409` `CHANNEL_ALREADY_ACKNOWLEDGED`).
- `channelPoint` is not stored on any other open attempt or request (`409` `CHANNEL_POINT_ALREADY_RECORDED`).
- The channel is present in lnd's lists for the attempt's wallet now (`409` `CHANNEL_NOT_FOUND_ON_LND`).
- An open or pending-open channel must carry this attempt's memo (`409` `CHANNEL_LACKS_ATTEMPT_MEMO`): lnd reports the memo of such channels, so one without it was not opened by this attempt, whatever its size and whoever opened it. Only a closing or closed channel can be the attempt's without showing the memo.
- Its capacity equals the attempt's `capacitySat` (`409` `CHANNEL_CAPACITY_MISMATCH`), and lnd does not report that the wallet opened it (`409` `CHANNEL_OPENED_BY_WALLET`).
- If any channel with the wallet carries this attempt's memo, `channelPoint` must be that exact channel (`409` `ATTEMPT_MEMO_ON_DIFFERENT_CHANNEL`). If `channelPoint` carries another attempt's memo, it is refused (`409` `CHANNEL_CARRIES_OTHER_ATTEMPT_MEMO`).

Response (`200 OK`):

```json
{
  "status": "OK",
  "openAttempt": { "...": "updated open attempt (state: \"opened\", channelPoint set)" },
  "request": { "...": "updated request (state: \"opened\", channelPoint set)" },
  "action": { "...": "recorded mark_attempt_opened admin_action" }
}
```

### `POST /admin/api/requests/<id>/cancel-settling`

Cancels a `settling` request whose hold invoice lnd no longer has (for example, lnd deleted the cancelled invoice), inserting a `cancel_settling_request` `admin_action` row and moving the request `settling -> cancelled` in one transaction. After commit, Dunder invalidates the overview cache and wakes the payment worker.

Request body:

```json
{
  "note": "Confirmed lnd garbage-collected the cancelled hold invoice"
}
```

- `note` is required, trimmed, 1 to 500 UTF-8 bytes, with no control characters.

Preconditions:

- The request exists (`404` `NOT_FOUND`) and is in `settling` (checked before asking lnd and again inside the write transaction). Otherwise `409` (`REQUEST_NOT_SETTLING`).
- lnd is asked via `LookupInvoice` within 20 seconds (`503` `LND_UNAVAILABLE` on RPC error or timeout):
  - lnd answers `NotFound`: allowed. This proves that nothing was paid only if Dunder is connected to the lnd node that created the invoice, with that node's own database. Dunder cannot check this: before using the action after lnd was restored or replaced, the admin must make sure of it, because a payment the old node settled would be written off (the wallet's loss, not Dunder's).
  - lnd has the invoice in any state (`open`, `accepted`, `settled`, `cancelled`): `409` (`INVOICE_EXISTS_ON_LND`); nothing is written because the payment worker handles it.
  - lnd has the invoice, but it is too large for Dunder to read: `409` (`INVOICE_TOO_LARGE`); nothing is written (there is no cancel action for oversized `settling` invoices—see `docs/design.md`).

Response (`200 OK`):

```json
{
  "status": "OK",
  "request": { "...": "updated request (state: \"cancelled\")" },
  "action": { "...": "recorded cancel_settling_request admin_action" }
}
```

## Admin management endpoints

All endpoints below require a valid session. Non-`GET` endpoints (`POST /admin/api/admins`, `DELETE /admin/api/admins/<pubkey>`) also require `Origin`, `Content-Type: application/json`, and a single `Dunder-Acting-Admin: <66 lower-case hex characters>` header matching the authenticated session's admin public key (`400 ACTING_ADMIN_REQUIRED` or `409 ACTING_ADMIN_MISMATCH`). Changes are logged at `info` level with the acting admin's public key.

### `GET /admin/api/admins`

Lists configured admins ordered by creation time.

Response (`200 OK`):

```json
{
  "status": "OK",
  "admins": [
    {
      "pubkey": "66-char-lowercase-hex",
      "name": "Alice",
      "createdAt": 1731628800
    }
  ]
}
```

### `POST /admin/api/admins`

Adds a new admin.

Request body:

```json
{
  "pubkey": "66-char-lowercase-hex compressed secp256k1 key",
  "name": "Bob"
}
```

`name` is trimmed and must be 1 to 100 UTF-8 bytes with no control characters. Returns `409` (`ADMIN_ALREADY_EXISTS`) if the key is already registered.

Response (`200 OK`):

```json
{
  "status": "OK",
  "admin": {
    "pubkey": "66-char-lowercase-hex",
    "name": "Bob",
    "createdAt": 1731628900
  }
}
```

### `DELETE /admin/api/admins/<pubkey>`

Removes an admin by 66-character lower-case hex `<pubkey>`, immediately deleting all of their active sessions. Refuses with `409` (`LAST_ADMIN`) if removing `<pubkey>` would leave zero admins. Removing your own key does not send a clearing `Set-Cookie` header (so a late response cannot sign out a newer login in another tab); deleting the admin row ends the session immediately via `ON DELETE CASCADE`.

Request body: `{}` (or empty body).

Response (`200 OK`):

```json
{
  "status": "OK",
  "pubkey": "66-char-lowercase-hex"
}
```

## Lightning Box

All Lightning Box admin endpoints live under `/admin/api/box/` and follow the same session, HTTPS, `Origin`, `Content-Type`, `Sec-Fetch-Site`, `Dunder-Acting-Admin`, `Cache-Control: no-store`, and rate-limit rules as the LSP admin endpoints above.

When Lightning Box is absent or `"enabled": false` in the config file:

- `GET /admin/api/box/overview` (authenticated) answers `200 OK` with `{"status":"OK","enabled":false}`.
- Every other `/admin/api/box/` route answers `404` (`NOT_FOUND`).

Every Lightning Box write route records its `box_admin_action` row in the same `BEGIN IMMEDIATE` transaction as the change it describes (re-verifying the acting session inside the transaction) and applies post-commit side effects (in-memory switches, hub disconnects, wallet `balance` notifications, overview cache invalidation, and payout worker wakes) immediately after SQLite commits. On the two money actions (`credit` and `fail`) a `note` is required, as described with each. On the other write routes `note` is optional; when provided and non-blank, it is trimmed and must be 1 to 500 UTF-8 bytes with no control characters (empty or whitespace-only values without control characters are stored as `null`).

### `GET /admin/api/box/overview`

Summary counts, switches, connection counts, and forwarding counters for Lightning Box. Reads SQLite, config, runtime switches, and the in-memory `Hub` only (no lnd calls). Database numbers are cached in memory for up to **5 seconds** (with single-flight coalescing) and invalidated by admin writes that change users, balances, or states; switches, connections, and forwarding counters are read live outside the cache.

Response (`200 OK`) when Lightning Box is disabled:

```json
{
  "status": "OK",
  "enabled": false
}
```

Response (`200 OK`) when Lightning Box is enabled:

```json
{
  "status": "OK",
  "enabled": true,
  "custodialEnabled": true,
  "withdrawalsEnabled": true,
  "paused": false,
  "withdrawalsPaused": false,
  "users": {
    "total": 12,
    "blocked": 1
  },
  "connections": {
    "authenticated": 4,
    "unauthenticated": 0
  },
  "totalOwedMsat": 500000,
  "payments": {
    "unpaid": 2,
    "settled": 0,
    "review": 1
  },
  "withdrawals": {
    "reserved": 0,
    "sent": 0,
    "unknown": 1
  },
  "forwarding": {
    "answered": 42,
    "refusedByWallet": 1,
    "timedOut": 0,
    "walletOffline": 5
  }
}
```

- `enabled`, `custodialEnabled`, and `withdrawalsEnabled` reflect the config file (`lightningBox.enabled`, `lightningBox.custodial.enabled`, and `lightningBox.custodial.withdrawalsEnabled`).
- `paused` and `withdrawalsPaused` reflect the persisted runtime pause switches (`box_setting.paused`, `box_setting.withdrawals_paused`).
- `totalOwedMsat` is the sum of all users' current withdrawable balances (`SUM(credited_msat)` over `credited` payments minus `SUM(amount_msat)` over withdrawals in `reserved`, `sent`, `unknown`, or `paid`).
- `forwarding` reports the in-memory forwarding counters since process start-up.

### `GET /admin/api/box/users`

Lists registered Lightning Box users newest first (`id DESC`), with live connection state and computed withdrawable balance. An alias search is the exception: it returns the first `limit` users in alphabetical order whose alias starts with the prefix, and has no further page (`nextBeforeId` is `null`). An answer with exactly `limit` users may have left others out, and nothing in it says whether it did: to see them, give a longer prefix. A user is always found by their whole alias, which sorts first among the aliases that start with it.

Query parameters (all optional):

- `q`: search filter — either an exact 66-character lower-case hex public key, or an alias prefix of 1 to 16 ASCII letters and digits (folded to lower-case). Any other value returns `400` (`INVALID_REQUEST`).
- `beforeId`: positive integer cursor; returns rows with `id < beforeId`. Not allowed together with an alias prefix (`400`, `INVALID_REQUEST`).
- `limit`: integer `1` to `100` (default `50`).

Response (`200 OK`):

```json
{
  "status": "OK",
  "users": [
    {
      "id": 7,
      "alias": "alice1",
      "pubkey": "66-char-lowercase-hex",
      "blocked": false,
      "createdAt": 1731628800,
      "connected": true,
      "balanceMsat": 50000
    }
  ],
  "nextBeforeId": null
}
```

### `GET /admin/api/box/users/<id>`

Returns one Lightning Box user by positive integer `<id>`, together with their live `connected` status, `balanceMsat`, 20 newest custodial payments (including HTLC parts on `settled` and `review` payments), and 20 newest withdrawals (without `paymentRequest`).

Response (`200 OK`):

```json
{
  "status": "OK",
  "user": { "...": "same shape as GET /admin/api/box/users" },
  "payments": [
    { "...": "same shape as GET /admin/api/box/payments" }
  ],
  "paymentsTruncated": false,
  "withdrawals": [
    { "...": "same shape as GET /admin/api/box/withdrawals" }
  ],
  "withdrawalsTruncated": false
}
```

### `GET /admin/api/box/payments`

Lists custodial incoming payments newest first (`id DESC`). For each payment in state `settled` or `review`, includes its recorded HTLC parts (`box_payment_htlc`) so an admin can inspect them before choosing a credit amount; for `unpaid`, `credited`, and `expired` payments, `parts` is `null`.

Query parameters (all optional):

- `state`: one of `unpaid`, `settled`, `credited`, `review`, `expired`.
- `userId`: positive integer user id.
- `beforeId`: positive integer cursor; returns rows with `id < beforeId`.
- `limit`: integer `1` to `100` (default `50`).

Response (`200 OK`):

```json
{
  "status": "OK",
  "payments": [
    {
      "id": 15,
      "userId": 7,
      "paymentHash": "64-char-lowercase-hex",
      "amountMsat": 50000,
      "comment": "coffee",
      "state": "review",
      "lndAddIndex": 42,
      "expiresAt": 1731629400,
      "creditedMsat": null,
      "createdAt": 1731628800,
      "updatedAt": 1731628850,
      "parts": [
        {
          "chanId": "17592186044416000001",
          "htlcIndex": "0",
          "amountMsat": 50000,
          "resolution": "settled",
          "offchain": false
        }
      ]
    }
  ],
  "nextBeforeId": null
}
```

`chanId` and `htlcIndex` are unsigned decimal strings (same reason as `GET /admin/api/requests/<id>`). `offchain` is `null` while `resolution` is `"pending"`, `true` when resolved in the channel, and `false` when resolved on-chain.

### `GET /admin/api/box/withdrawals`

Lists custodial withdrawals newest first (`id DESC`). The full BOLT 11 `paymentRequest` is never returned.

Query parameters (all optional):

- `state`: one of `reserved`, `sent`, `unknown`, `paid`, `failed`.
- `userId`: positive integer user id.
- `beforeId`: positive integer cursor; returns rows with `id < beforeId`.
- `limit`: integer `1` to `100` (default `50`).

Response (`200 OK`):

```json
{
  "status": "OK",
  "withdrawals": [
    {
      "id": 9,
      "userId": 7,
      "paymentHash": "64-char-lowercase-hex",
      "amountMsat": 25000,
      "state": "unknown",
      "failure": null,
      "lndFailureReason": null,
      "expiresAt": 1731629400,
      "unknownSince": 1731628890,
      "createdAt": 1731628800,
      "updatedAt": 1731628890
    }
  ],
  "nextBeforeId": null
}
```

`failure` is `null` unless `state` is `"failed"`, when it is one of `"not_sent"`, `"lnd_failed"`, or `"admin"`. `lndFailureReason` is non-null only when `failure` is `"lnd_failed"`.

### `GET /admin/api/box/actions`

Lists recorded Lightning Box admin actions (`box_admin_action`) newest first (`id DESC`). Each row copies the acting admin's public key and name (and for user actions, the user's public key and alias) as text and cannot be updated or deleted.

Query parameters (all optional):

- `beforeId`: positive integer cursor; returns rows with `id < beforeId`.
- `limit`: integer `1` to `100` (default `50`).

Response (`200 OK`):

```json
{
  "status": "OK",
  "actions": [
    {
      "id": 3,
      "action": "fail_withdrawal",
      "adminPubkey": "66-char-lowercase-hex",
      "adminName": "Alice",
      "userPubkey": null,
      "userAlias": null,
      "paymentId": null,
      "withdrawalId": 9,
      "amountMsat": null,
      "lndRestarted": true,
      "paymentHistoryIntact": true,
      "note": "Restarted lnd at 12:00 UTC",
      "createdAt": 1731630100
    }
  ],
  "nextBeforeId": null
}
```

`action` is one of `pause`, `resume`, `pause_withdrawals`, `resume_withdrawals`, `block_user`, `unblock_user`, `remove_user`, `credit_payment`, `fail_withdrawal`.

### `GET /admin/api/box/stats/daily`

Returns per-UTC-day Lightning Box statistics over the last `days` UTC days ending with today (oldest first), with zeros on days with no activity. `usersRegistered` counts the users registered that day who still exist: removing a user lowers the number for the day they registered. `paymentsCredited` and `withdrawalsPaid` count by the day the payment was credited and the withdrawal was paid. Cached in memory via `SingleFlightCache`, keyed by `days`, for **60 seconds** on success and **3 seconds** on error, with the same UTC day-rollover eviction as `GET /admin/api/stats/daily`.

Query parameters (all optional):

- `days`: integer `1` to `90` (default `30`).

Response (`200 OK`):

```json
{
  "status": "OK",
  "days": 2,
  "generatedAt": 1731672000,
  "daily": [
    {
      "dayStartUnix": 1731542400,
      "usersRegistered": 0,
      "paymentsCredited": {
        "count": 0,
        "creditedMsat": 0
      },
      "withdrawalsPaid": {
        "count": 0,
        "amountMsat": 0
      }
    },
    {
      "dayStartUnix": 1731628800,
      "usersRegistered": 3,
      "paymentsCredited": {
        "count": 5,
        "creditedMsat": 250000
      },
      "withdrawalsPaid": {
        "count": 2,
        "amountMsat": 100000
      }
    }
  ]
}
```

### `POST /admin/api/box/paused`

Sets the persisted runtime Lightning Box pause flag (`box_setting.paused`), which survives restarts. Setting `paused` to its current value is a no-op (`"changed": false`, `"action": null`) and writes no `box_admin_action` row. After commit, updates the in-memory switch; when pausing, closes every connected and not-yet-authenticated wallet WebSocket.

Request body:

```json
{
  "paused": true,
  "note": "Planned maintenance"
}
```

Response (`200 OK`):

```json
{
  "status": "OK",
  "paused": true,
  "changed": true,
  "action": { "...": "recorded pause/resume box_admin_action or null" }
}
```

### `POST /admin/api/box/withdrawals-paused`

Sets the persisted runtime withdrawals pause flag (`box_setting.withdrawals_paused`), which survives restarts. Setting `paused` to its current value is a no-op (`"changed": false`, `"action": null`) and writes no `box_admin_action` row. After commit, updates the in-memory switch; when resuming, wakes the payout worker.

Request body:

```json
{
  "paused": true,
  "note": "Holding payouts during channel rebalance"
}
```

Response (`200 OK`):

```json
{
  "status": "OK",
  "withdrawalsEnabled": true,
  "withdrawalsPaused": true,
  "changed": true,
  "action": { "...": "recorded pause_withdrawals/resume_withdrawals box_admin_action or null" }
}
```

### `POST /admin/api/box/users/<id>/block` and `POST /admin/api/box/users/<id>/unblock`

Blocks or unblocks user `<id>`. A blocked user cannot connect, is disconnected immediately after commit, and receives LNURL-pay errors in both `wallet` and `custodial` modes, while `POST /api/v1/box/status` and `POST /api/v1/box/withdraw` remain allowed and already-paid custodial payments are still credited. Setting the flag to its current value is a no-op (`"changed": false`, `"action": null`) and writes no action row.

Request body:

```json
{
  "note": "Optional reason"
}
```

Response (`200 OK`):

```json
{
  "status": "OK",
  "user": { "...": "updated user object (same shape as GET /admin/api/box/users)" },
  "changed": true,
  "action": { "...": "recorded block_user/unblock_user box_admin_action or null" }
}
```

Returns `404` (`NOT_FOUND`) if user `<id>` does not exist.

### `POST /admin/api/box/users/<id>/remove`

Removes user `<id>` from `box_user`, freeing their alias, and closes any active WebSocket connection after commit. Refused with `409` (`USER_HAS_RECORDS`) while the user has any `box_payment` or `box_withdrawal` row. An `expired` payment row counts too; Dunder deletes those by itself a day after they expired, once `lnd` no longer has the invoice, so block the user first and remove them when the rows are gone. The `remove_user` action row records text copies of the user's public key and alias.

Request body:

```json
{
  "note": "Optional reason"
}
```

Response (`200 OK`):

```json
{
  "status": "OK",
  "userId": 7,
  "alias": "alice1",
  "pubkey": "66-char-lowercase-hex",
  "action": { "...": "recorded remove_user box_admin_action" }
}
```

Returns `404` (`NOT_FOUND`) if user `<id>` does not exist, or `409` (`USER_HAS_RECORDS`) if the user has any payment or withdrawal row.

### `POST /admin/api/box/payments/<id>/credit`

Credits a custodial payment `<id>` in `review` with `amountMsat` (`0 <= amountMsat <=` sum of its `settled` HTLC parts), inserting a `credit_payment` `box_admin_action` row first and moving the payment `review -> credited` in the same transaction. After commit, pushes a `balance` message to the user's wallet if connected.

Request body:

```json
{
  "amountMsat": 45000,
  "note": "On-chain claim confirmed 12 blocks deep minus sweep fee"
}
```

- `amountMsat` is required and must be a non-negative integer (`400 INVALID_REQUEST` otherwise).
- `note` is required: the reason for the amount, kept with the action row. It is checked as the LSP's refund note is: white space at both ends is removed first (a line break there is dropped, not refused), and what is left must be non-empty, at most 500 bytes and free of control characters (`400 INVALID_REQUEST` otherwise).

Preconditions checked inside the write transaction (and enforced by database triggers):

- Payment exists (`404 NOT_FOUND`) and is in `review` (`409 PAYMENT_NOT_IN_REVIEW`).
- No HTLC part of the payment is `pending` (`409 PENDING_PAYMENT_PARTS`).
- `amountMsat` is at most the sum of its `settled` HTLC parts (`409 CREDIT_AMOUNT_EXCEEDS_SETTLED`).

Response (`200 OK`):

```json
{
  "status": "OK",
  "payment": { "...": "updated payment (state: \"credited\", creditedMsat set)" },
  "balanceMsat": 45000,
  "action": { "...": "recorded credit_payment box_admin_action" }
}
```

### `POST /admin/api/box/withdrawals/<id>/fail`

Records an `unknown` custodial withdrawal `<id>` as `failed` (`failure: "admin"`), returning its amount to the user's balance. Inserts the `fail_withdrawal` `box_admin_action` row (carrying both admin statements) first and moves the withdrawal `unknown -> failed` in the same transaction. After commit, pushes a `balance` message to the user's wallet if connected.

An admin can never mark a withdrawal `paid`, and cannot fail a withdrawal lnd has any payment on record for.

Request body:

```json
{
  "lndRestarted": true,
  "paymentHistoryIntact": true,
  "note": "Restarted lnd at 12:00 UTC and verified payment history"
}
```

The two statements are the admin's word for what Dunder cannot check. Each has one exact meaning:

- `lndRestarted`: lnd has been stopped and started again **after** the withdrawal's `unknownSince` time. A restart before that time does not count. The restart is what ends a `SendPaymentV2` call that lnd had received but not yet recorded; after it, no payment for the expired invoice can begin.
- `paymentHistoryIntact`: lnd's payment history has not been deleted, reset or replaced (`DeleteAllPayments`, `DeletePayment`, a restored or new lnd database) at any time since the withdrawal was created (`createdAt`). If it has, lnd's answer "no such payment" proves nothing and the withdrawal must stay `unknown`.

Checked in this order:

1. Both `lndRestarted` and `paymentHistoryIntact` must be `true`, and `note` must be given (checked as for `credit` above). Otherwise `400` (`INVALID_REQUEST`) without looking at the database or lnd.
2. The withdrawal must exist (`404 NOT_FOUND`), be in state `unknown` (`409 WITHDRAWAL_NOT_UNKNOWN`), and its invoice must have been expired for at least 10 minutes (`expiresAt + 600 <= now`, otherwise `409 WITHDRAWAL_NOT_EXPIRED_LONG_ENOUGH`).
3. Dunder asks lnd via `TrackPaymentV2` within 20 seconds:
   - lnd answers `NOT_FOUND` (no such payment): allowed to proceed.
   - lnd has any payment for the payment hash (whatever its status): `409` (`LND_HAS_PAYMENT`); nothing is recorded.
   - lnd is unreachable, times out, or returns any other error: `503` (`LND_UNAVAILABLE`, `"Nothing was recorded"`); nothing is recorded.
4. Inside the authenticated write transaction, state (`unknown`) and expiry (`expiresAt + 600 <= now`) are checked again before writing the action row and failing the withdrawal.

Response (`200 OK`):

```json
{
  "status": "OK",
  "withdrawal": { "...": "updated withdrawal (state: \"failed\", failure: \"admin\", no paymentRequest)" },
  "balanceMsat": 50000,
  "action": { "...": "recorded fail_withdrawal box_admin_action" }
}
```

## Error codes

| HTTP status | `code` | Meaning |
| --- | --- | --- |
| `400` | `INVALID_REQUEST` | Malformed JSON, non-object JSON body, unknown or duplicate fields, invalid query parameter, negative/non-integer `amountMsat`, invalid pubkey/name/note/id. |
| `400` | `ACTING_ADMIN_REQUIRED` | Missing, repeated, or malformed `Dunder-Acting-Admin` header on an authenticated admin write (must be 66 lower-case hex characters). Nothing was written. |
| `401` | `UNAUTHORIZED` | Missing, invalid, expired, or revoked admin session cookie. |
| `401` | `INVALID_LOGIN_TOKEN` | `k1` not issued by this process or expired, `token` not belonging to `k1`, or login already completed, on `/admin/api/login/complete`. |
| `403` | `ADMIN_API_DISABLED` | `publicDomain` is not configured with `https://`, so the admin API is off. |
| `403` | `FORBIDDEN` | Missing or mismatched `Origin` header on a non-`GET` admin endpoint, or disallowed `Sec-Fetch-Site` on an authenticated endpoint. |
| `403` | `HTTPS_REQUIRED` | `/admin/api/` request did not arrive from a trusted proxy with `X-Forwarded-Proto: https`. |
| `404` | `NOT_FOUND` | Unknown path (including `/admin/api/box/` routes other than `overview` when Lightning Box is disabled), request id, open attempt id, admin pubkey, or Lightning Box user/payment/withdrawal id. |
| `405` | `METHOD_NOT_ALLOWED` | Known path called with a disallowed HTTP method. |
| `409` | `ACTING_ADMIN_MISMATCH` | `Dunder-Acting-Admin` header on an authenticated admin write named a different admin than the authenticated session (for example, another tab signed in as a different admin). Nothing was written. |
| `409` | `ADMIN_ALREADY_EXISTS` | `POST /admin/api/admins` for a pubkey that is already an admin. |
| `409` | `LAST_ADMIN` | `DELETE /admin/api/admins/<pubkey>` would remove the last remaining admin. |
| `409` | `REQUEST_NOT_REFUNDABLE` | `POST /admin/api/requests/<id>/refund` for a request not in `review` and not a `settled` `purchase` (including already-`refunded` requests and `settled` `receive` requests). |
| `409` | `REQUEST_NOT_IN_REVIEW` | `POST /admin/api/requests/<id>/return-to-settled` for a request whose state is not `review`. |
| `409` | `PENDING_PAYMENT_PARTS` | Refund, return-to-settled, or Lightning Box `credit` attempted while one or more HTLC payment parts are still `pending`. |
| `409` | `ACTIVE_OPEN_ATTEMPT` | Refund, return-to-settled, or mark-opened attempted while the request has another `channel_open_attempt` in `reserved`, `sent`, `unknown`, or `opened`. |
| `409` | `CHANNEL_EXISTS_FOR_REQUEST` | Refund attempted for a request one of whose sent open attempts left a channel carrying its memo. |
| `409` | `UNEXPLAINED_WALLET_CHANNEL` | Refund attempted for a request with a sent open attempt, and a channel with that wallet appeared since the attempt (open or closed) and cannot be explained by its baselines or acknowledged channels (or a channel lacked a channel point or a baseline was unreadable). Nothing was recorded. |
| `409` | `OPEN_ATTEMPTS_CHANGED` | The request's open attempts changed between the check with lnd and the refund write. Nothing was recorded; try again. |
| `409` | `REFUND_AMOUNT_EXCEEDS_RECEIVED` | Refund attempted with `amountMsat` greater than the sum of `settled` `request_htlc` parts (`receivedMsat`). |
| `409` | `INSUFFICIENT_SETTLED_AMOUNT` | Return-to-settled attempted when the sum of `settled` `request_htlc` parts is less than `invoiceAmountMsat`. |
| `409` | `ATTEMPT_STATE_NOT_ALLOWED` | `acknowledge-channel` or `mark-opened` attempted on an attempt that is neither `unknown` nor a sent `cancelled` attempt (`failureKind` set). |
| `409` | `REQUEST_ALREADY_FINAL` | `acknowledge-channel` attempted on an attempt whose request is already in a final state (`opened`, `refunded`, or `cancelled`). |
| `409` | `REQUEST_NOT_SETTLED` | `mark-opened` attempted on an attempt whose request is not in `settled` state (return a `review` request to `settled` first). |
| `409` | `CORRUPT_BASELINE` | `acknowledge-channel` or `mark-opened` attempted on an attempt whose stored baselines do not parse cleanly. |
| `409` | `CHANNEL_NOT_FOUND_ON_LND` | `acknowledge-channel` or `mark-opened` named a `channelPoint` not present in lnd's channel lists for the attempt's wallet. |
| `409` | `CHANNEL_IN_BASELINE` | `acknowledge-channel` or `mark-opened` named a `channelPoint` already present in the attempt's stored baselines. |
| `409` | `CHANNEL_CARRIES_ATTEMPT_MEMO` | `acknowledge-channel` named a channel carrying this attempt's memo (use `mark-opened` instead). |
| `409` | `CHANNEL_MATCHES_ATTEMPT` | `acknowledge-channel` refused because the channel is closing or closed without an attempt memo, lnd reports Dunder (or unknown) opened it, its capacity matches the attempt's `capacitySat`, and it is not stored on another attempt. |
| `409` | `CHANNEL_ALREADY_ACKNOWLEDGED` | `mark-opened` named a `channelPoint` already acknowledged as not belonging to this attempt. |
| `409` | `CHANNEL_POINT_ALREADY_RECORDED` | `mark-opened` named a `channelPoint` already stored on another open attempt or request. |
| `409` | `CHANNEL_LACKS_ATTEMPT_MEMO` | `mark-opened` named an open or pending-open channel that does not carry this attempt's memo. |
| `409` | `CHANNEL_CAPACITY_MISMATCH` | `mark-opened` named a channel whose capacity does not equal the attempt's `capacitySat`. |
| `409` | `CHANNEL_OPENED_BY_WALLET` | `mark-opened` named a channel that lnd reports was opened by the wallet rather than Dunder. |
| `409` | `ATTEMPT_MEMO_ON_DIFFERENT_CHANNEL` | `mark-opened` refused because a channel with the wallet carries this attempt's memo, so only that channel may be marked opened. |
| `409` | `CHANNEL_CARRIES_OTHER_ATTEMPT_MEMO` | `mark-opened` named a channel carrying the memo of a different open attempt. |
| `409` | `REQUEST_NOT_SETTLING` | `cancel-settling` attempted on a request whose state is not `settling`. |
| `409` | `INVOICE_EXISTS_ON_LND` | `cancel-settling` refused because lnd still has the request's invoice (the payment worker handles it). |
| `409` | `INVOICE_TOO_LARGE` | `cancel-settling` refused because lnd has the request's invoice but it is too large for Dunder to read. Nothing was written. |
| `409` | `USER_HAS_RECORDS` | `POST /admin/api/box/users/<id>/remove` refused because the user has a custodial payment or a withdrawal on record. |
| `409` | `PAYMENT_NOT_IN_REVIEW` | `POST /admin/api/box/payments/<id>/credit` attempted on a custodial payment whose state is not `review`. |
| `409` | `CREDIT_AMOUNT_EXCEEDS_SETTLED` | `POST /admin/api/box/payments/<id>/credit` attempted with `amountMsat` greater than the sum of the payment's `settled` HTLC parts. |
| `409` | `WITHDRAWAL_NOT_UNKNOWN` | `POST /admin/api/box/withdrawals/<id>/fail` attempted on a withdrawal whose state is not `unknown`. |
| `409` | `WITHDRAWAL_NOT_EXPIRED_LONG_ENOUGH` | `POST /admin/api/box/withdrawals/<id>/fail` attempted before the withdrawal invoice has been expired for 10 minutes (`expiresAt + 600`). |
| `409` | `LND_HAS_PAYMENT` | `POST /admin/api/box/withdrawals/<id>/fail` refused because lnd has a payment on record for the withdrawal's payment hash. Nothing was recorded. |
| `503` | `LND_UNAVAILABLE` | Node query (`GET /admin/api/node`) or admin action (`refund`, `acknowledge-channel`, `mark-opened`, `cancel-settling`, or Lightning Box `withdrawals/<id>/fail`) refused because Dunder got no usable answer from lnd: lnd was unreachable, did not answer within 20 seconds, or refused or failed the call. Nothing was recorded. |
| `413` | `PAYLOAD_TOO_LARGE` | Request body exceeds 16 KiB. |
| `415` | `UNSUPPORTED_MEDIA_TYPE` | Missing or non-JSON `Content-Type` on a non-`GET` admin endpoint. |
| `429` | `RATE_LIMITED` | Per-IP rate limit exceeded (`Retry-After` header set). |
| `500` | `INTERNAL_ERROR` | Unexpected internal error. |
| `504` | `REQUEST_TIMEOUT` | Overall request timeout exceeded. |

## Dashboard static files

When the optional `dashboard.dir` setting is configured, Dunder serves the built web dashboard on the same origin under `/admin` and `/admin/…` (outside `/admin/api/`, which always takes precedence). These paths are not part of the JSON API:

- Files are loaded once into memory at startup and matched by exact raw path (no decoding, no normalisation, no filesystem access per request, no SPA fallback to `index.html` — the dashboard uses hash routes `/admin/#/…`).
- `GET`/`HEAD /admin` responds with `308 Permanent Redirect` to `/admin/`; `GET`/`HEAD /admin/` serves `index.html`; `GET`/`HEAD /admin/<path>` serves `<path>` or `404`; any other method on an existing path responds with `405` (`Allow: GET, HEAD`). A `HEAD` response has the headers of the `GET` response and no body.
- Responses are public (no session cookie required; the static assets hold no secrets), covered by the per-IP rate limit, and carry strict security headers (`Content-Security-Policy`, `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, `Cross-Origin-Opener-Policy: same-origin`, and `Cache-Control`).
- When `dashboard` is absent from the config file, all non-API `/admin` paths return `404`.
