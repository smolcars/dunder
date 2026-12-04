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
- Idle timeout: **30 minutes** since `last_seen_at`. `last_seen_at` is refreshed only by requests known to come from Dunder's own origin: a non-`GET` request (which passed the `Origin` check) or a `GET` request with `Sec-Fetch-Site: same-origin` (written at most once per minute so ordinary reads do not write to SQLite on every request). Authenticated `GET` requests with `Sec-Fetch-Site: none` or without `Sec-Fetch-Site` are served while the session is valid, but do not count as activity — a non-browser client must send `Sec-Fetch-Site: same-origin` on `GET` requests or it will be logged out after the 30-minute idle timeout.
- Absolute timeout: **12 hours** since `created_at` (`expires_at`).
- Both timeouts are judged at the moment Dunder handles the request in the database, not at the moment it arrived.
- Every authenticated request verifies that the session's admin still exists in the `admin` table, and every admin write re-verifies the session inside the same `BEGIN IMMEDIATE` write transaction, with the time read after the write lock is held, so a session that was revoked or timed out while the request was in flight commits nothing. Removing an admin deletes their sessions immediately (`ON DELETE CASCADE`).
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

Summary counts for the dashboard front page. Reads SQLite and config only (no lnd calls). Results are cached in memory for up to **5 seconds** (with single-flight coalescing) so repeated dashboard refreshes do not repeatedly scan `channel_request` on the SQLite connection shared with the payment worker.

Response (`200 OK`):

```json
{
  "status": "OK",
  "channelOpeningEnabled": true,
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

`owed.count` is the number of requests in `settled`; `owed.receivePushSat` is the sum of `pushSat` across `settled` `receive` requests.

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

Returns one channel request by positive integer `<id>`, together with its recorded payment parts (`request_htlc`, up to 500) and open attempts (`channel_open_attempt`, newest first, up to 100).

Response (`200 OK`):

```json
{
  "status": "OK",
  "request": { "...": "same shape as GET /admin/api/requests" },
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
  "openAttemptsTruncated": false
}
```

`chanId` and `htlcIndex` are encoded as unsigned decimal strings because lnd alias short channel IDs exceed JavaScript's `Number.MAX_SAFE_INTEGER`. `offchain` is `null` while `resolution` is `"pending"`, `true` when resolved in the channel, and `false` when resolved on-chain. `htlcsTruncated` and `openAttemptsTruncated` are `true` when more rows exist beyond the 500 / 100 caps.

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

Returns one open attempt by its 32-character lower-case hex `<id>`.

Response (`200 OK`):

```json
{
  "status": "OK",
  "openAttempt": { "...": "same shape as GET /admin/api/open-attempts" }
}
```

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
  "waitingCloseChannels": [],
  "pendingForceClosingChannels": []
}
```

If lnd is unreachable or does not answer within this endpoint's 10-second RPC deadline, the endpoint still returns `200 OK` with `"lndAvailable": false`, a generic `"error"` message, `"totalLimboBalanceSat": null`, and empty channel lists so the rest of the dashboard remains usable.

## Admin management endpoints

All endpoints below require a valid session. Non-`GET` endpoints also require `Origin` and `Content-Type: application/json`. Changes are logged at `info` level with the acting admin's public key.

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

Removes an admin by 66-character lower-case hex `<pubkey>`, immediately deleting all of their active sessions. Refuses with `409` (`LAST_ADMIN`) if removing `<pubkey>` would leave zero admins.

Request body: `{}` (or empty body).

Response (`200 OK`):

```json
{
  "status": "OK",
  "pubkey": "66-char-lowercase-hex"
}
```

## Error codes

| HTTP status | `code` | Meaning |
| --- | --- | --- |
| `400` | `INVALID_REQUEST` | Malformed JSON, unknown or duplicate fields, invalid query parameter, invalid pubkey/name/id. |
| `401` | `UNAUTHORIZED` | Missing, invalid, expired, or revoked admin session cookie. |
| `401` | `INVALID_LOGIN_TOKEN` | `k1` not issued by this process or expired, `token` not belonging to `k1`, or login already completed, on `/admin/api/login/complete`. |
| `403` | `ADMIN_API_DISABLED` | `publicDomain` is not configured with `https://`, so the admin API is off. |
| `403` | `FORBIDDEN` | Missing or mismatched `Origin` header on a non-`GET` admin endpoint, or disallowed `Sec-Fetch-Site` on an authenticated endpoint. |
| `403` | `HTTPS_REQUIRED` | `/admin/api/` request did not arrive from a trusted proxy with `X-Forwarded-Proto: https`. |
| `404` | `NOT_FOUND` | Unknown path, request id, open attempt id, or admin pubkey. |
| `405` | `METHOD_NOT_ALLOWED` | Known path called with a disallowed HTTP method. |
| `409` | `ADMIN_ALREADY_EXISTS` | `POST /admin/api/admins` for a pubkey that is already an admin. |
| `409` | `LAST_ADMIN` | `DELETE /admin/api/admins/<pubkey>` would remove the last remaining admin. |
| `413` | `PAYLOAD_TOO_LARGE` | Request body exceeds 16 KiB. |
| `415` | `UNSUPPORTED_MEDIA_TYPE` | Missing or non-JSON `Content-Type` on a non-`GET` admin endpoint. |
| `429` | `RATE_LIMITED` | Per-IP rate limit exceeded (`Retry-After` header set). |
| `500` | `INTERNAL_ERROR` | Unexpected internal error. |
| `504` | `REQUEST_TIMEOUT` | Overall request timeout exceeded. |
