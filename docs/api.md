# Wallet API

All wallet endpoints live under `/api/v1/`.

Dunder serves plain HTTP and must run behind a TLS-terminating reverse proxy listed in `limits.trustedProxies`.

- Routing matches the exact raw path and HTTP method. Trailing slashes and percent-encoded paths return `404`.
- All responses are JSON (`Content-Type: application/json`).
- Success responses include `"status": "OK"`.
- Error responses include `"status": "ERROR"`, a stable machine `"code"`, and a human-readable `"reason"`.
- CORS (`Access-Control-Allow-Origin: *`) and `OPTIONS` preflight responses are enabled only for paths starting with `/api/v1/` (and `/.well-known/lnurlp/` when Lightning Box is enabled).
- All monetary amounts are integers. Field names carry their unit (`Sat` for satoshi, `Msat` for millisatoshi). Timestamps are Unix seconds in UTC.

## Limits

| Limit | Value |
| --- | --- |
| Max request body size | 16 KiB (`413` if larger) |
| Max signed `message` size | 4 KiB |
| Max `signature` size | 1 KiB |
| Signed timestamp skew | ±30 seconds from server time, and not earlier than when Dunder started. A wallet refused with `TIMESTAMP_OUT_OF_RANGE` should check its clock and try again. |
| Signed `nonce` length | 16 to 128 printable ASCII characters (`0x20`–`0x7E`) |
| Replay protection window | Until `timestamp + 32` seconds per `(pubkey, message)` |
| Max `description` length (`/register`) | 200 UTF-8 bytes |
| Concurrent connections per peer | 16 per non-proxy peer (IPv6 bucketed by `/64`; peers in `limits.trustedProxies` are exempt) |
| Per-IP rate limit | Configured `limits.requestsPerIpPerMinute` per 60 s window (default 120). IPv6 is bucketed by `/64`; IPv4-mapped IPv6 counts as IPv4. Applies to every `/api/v1/` request. |
| Per-wallet signed rate limit | Configured `limits.signedRequestsPerPubkeyPerMinute` per 60 s window (default 30) |
| Unpaid requests per wallet | Configured `limits.maxUnpaidRequestsPerPubkey` active `registered` requests (default 5), counted until `expiresAt + lnd.callTimeoutSecs + 5 s` |
| Public `GET` cache | 30 seconds on success, 3 seconds on lnd error, per endpoint (and per `targetConf` on `/estimate-fee`) |

When a rate limit is exceeded, the response status is `429` with a `Retry-After` header in seconds.

## Signed requests

Every `POST` endpoint requires a request signed with the wallet's Lightning node key using lnd `SignMessage`.

### Request body

```json
{
  "message": "<JSON text that was signed>",
  "signature": "<zbase32 signature from lnd SignMessage>",
  "pubkey": "<66 lower-case hex compressed pubkey>"
}
```

The outer body, the inner `message` and `data` must each be a JSON object; an array or any other value is rejected. Unknown fields and duplicate JSON keys are rejected at every level.

### Inner `message` JSON

The `message` string is the exact UTF-8 JSON text passed to `SignMessage`:

```json
{
  "endpoint": "/api/v1/register",
  "domain": "dunder.example.com",
  "timestamp": 1731628800,
  "nonce": "f4a8c19e7b2d4013a6e59c0b18f3d2a4",
  "data": {
    "amountSat": 100000,
    "description": "Coffee"
  }
}
```

- `endpoint`: exact path being called (e.g. `"/api/v1/register"`).
- `domain`: lower-case host (with `:port`, if any) of Dunder's configured `publicDomain`, without scheme or path.
- `timestamp`: current Unix time in seconds (must be within ±30 seconds of Dunder's clock and not earlier than when Dunder started).
- `nonce`: fresh random string, 16 to 128 printable ASCII characters. Each `(pubkey, message)` pair is accepted only once.
- `data`: endpoint-specific payload object.

### Worked example

1. Build the inner JSON string (any valid whitespace is allowed as long as you sign and send the exact same bytes):

   ```text
   {"endpoint":"/api/v1/register","domain":"dunder.example.com","timestamp":1731628800,"nonce":"f4a8c19e7b2d4013a6e59c0b18f3d2a4","data":{"amountSat":100000,"description":"Coffee"}}
   ```

2. Call lnd `SignMessage` on those UTF-8 bytes (`single_hash = false`). lnd returns a zbase32 `signature`, for example `r1h7...`.

3. Send the HTTP request:

   ```http
   POST /api/v1/register HTTP/1.1
   Host: dunder.example.com
   Content-Type: application/json

   {
     "message": "{\"endpoint\":\"/api/v1/register\",\"domain\":\"dunder.example.com\",\"timestamp\":1731628800,\"nonce\":\"f4a8c19e7b2d4013a6e59c0b18f3d2a4\",\"data\":{\"amountSat\":100000,\"description\":\"Coffee\"}}",
     "signature": "r1h7...",
     "pubkey": "02a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90"
   }
   ```

Dunder calls lnd `VerifyMessage` on the exact UTF-8 bytes of `message` and checks that the recovered pubkey equals `pubkey`. It ignores lnd's `valid` flag because new wallets have no channels in the graph.

## Endpoints

### `GET /api/v1/info`

Returns public connection details for Dunder's Lightning node. Cached for 30 seconds on success, 3 seconds on lnd error.

Response (`200 OK`):

```json
{
  "status": "OK",
  "identityPubkey": "02...",
  "alias": "dunder",
  "uri": "02...@dunder.example.com:9735"
}
```

### `GET /api/v1/service-status`

Returns availability, limits, and fee quotes for both products. Cached for 30 seconds on success, 3 seconds when degraded by an lnd error.

Response (`200 OK`):

```json
{
  "status": "OK",
  "uri": "02...@dunder.example.com:9735",
  "receive": {
    "available": true,
    "feeSat": 1200,
    "minPaymentSat": 6000,
    "maxPaymentSat": 1000000
  },
  "purchase": {
    "available": true,
    "minChannelCapacitySat": 50000,
    "maxChannelCapacitySat": 5000000,
    "baseFeeSat": 1000,
    "feeRatePpm": 5000,
    "onChainFeeSat": 1200
  }
}
```

Notes:

- `receive.available` and `purchase.available` are both `false` when `channel.openingEnabled` is `false` or channel opening is paused by an admin.
- `receive.feeSat` and `receive.minPaymentSat` are `null` when receive-on-demand (or channel opening) is disabled/paused or fee estimation failed.
- `purchase.onChainFeeSat` is estimated for `purchase.minChannelCapacitySat` and is approximate (`null` when disabled or fee estimation failed). The exact fee for a chosen capacity is computed and returned by `POST /api/v1/purchase`.

### `GET /api/v1/estimate-fee`

Returns an on-chain fee estimate for a reference 100,000 sat Taproot output. Cached per `targetConf` for 30 seconds on success, 3 seconds on lnd error.

Query parameter:

- `targetConf` (optional): integer from `1` to `1008`, default `1`. Any other value or unknown query parameter returns `400`.

Response (`200 OK`):

```json
{
  "status": "OK",
  "feeSat": 1200,
  "feeRateSatPerVbyte": 8
}
```

### `POST /api/v1/register`

Signed request for **Product A (receive on demand)**. The wallet must already be connected to Dunder's node as a peer.

Signed `data`:

```json
{
  "amountSat": 100000,
  "description": "Optional invoice memo (at most 200 UTF-8 bytes)"
}
```

`description` is optional.

Response (`200 OK`):

```json
{
  "status": "OK",
  "paymentRequest": "lnbc1m1...",
  "paymentHash": "64-char-lowercase-hex",
  "invoiceAmountMsat": 100000000,
  "feeSat": 1200,
  "capacitySat": 1010000,
  "pushSat": 98800,
  "expiresAt": 1731629400
}
```

`expiresAt` is the earliest moment the invoice can expire (computed before lnd creates it); the BOLT11 `paymentRequest` itself carries the exact expiry.

### `POST /api/v1/purchase`

Signed request for **Product B (buy a channel)**. The wallet must already be connected to Dunder's node as a peer. The returned hold invoice charges only the fee (`pushSat` is `0`).

Signed `data`:

```json
{
  "capacitySat": 200000
}
```

Response (`200 OK`):

```json
{
  "status": "OK",
  "paymentRequest": "lnbc32u1...",
  "paymentHash": "64-char-lowercase-hex",
  "invoiceAmountMsat": 3200000,
  "feeSat": 3200,
  "capacitySat": 200000,
  "pushSat": 0,
  "expiresAt": 1731629400
}
```

`expiresAt` is the earliest moment the invoice can expire; the BOLT11 `paymentRequest` itself carries the exact expiry.

### `POST /api/v1/check-status`

Signed request returning the authenticated wallet's own channel requests, newest first, up to 20 rows. Never returns another wallet's rows or payment preimages.

Signed `data`:

```json
{}
```

Response (`200 OK`):

```json
{
  "status": "OK",
  "requests": [
    {
      "paymentHash": "64-char-lowercase-hex",
      "kind": "receive",
      "state": "registered",
      "invoiceAmountMsat": 100000000,
      "feeMsat": 1200000,
      "capacitySat": 1010000,
      "pushSat": 98800,
      "channelPoint": null,
      "createdAt": 1731628800,
      "expiresAt": 1731629400,
      "paymentRequest": "lnbc1m1..."
    }
  ]
}
```

`kind` is `"receive"` or `"purchase"`. `state` is one of `"registered"`, `"settling"`, `"settled"`, `"opened"`, `"cancelled"`, `"review"`, or `"refunded"`. `channelPoint` is `null` until the state is `"opened"`, when it contains `"<txid>:<output_index>"`. `paymentRequest` may be `null` if invoice creation did not complete.

### `POST /api/v1/claim`

Signed request checking whether the authenticated wallet has paid for a channel it does not have yet (a request in `settled` or `review` state) and waking the background channel opener if it is ready to open. Makes no lnd call beyond signature verification and never opens a channel synchronously.

Signed `data`:

```json
{}
```

Response (`200 OK`) when a channel is owed:

```json
{
  "status": "OK",
  "owed": {
    "requestId": 12,
    "paymentHash": "64-char-lowercase-hex",
    "kind": "receive",
    "channelCapacitySat": 1010000,
    "pushSat": 995000,
    "status": "retryAfter",
    "retryAtUnix": 1790000000
  }
}
```

Response (`200 OK`) when nothing is owed (no request in `settled` or `review`; unpaid, cancelled, opened and refunded requests are not owed anything):

```json
{
  "status": "OK",
  "owed": null
}
```

`owed.status` is one of:

- `"waitingForFinalPayment"`: the invoice is settled, but one or more incoming HTLC parts are not yet final.
- `"opening"`: the payment is final and either an open call is in progress or the channel opener has been woken to open it.
- `"checking"`: an open call ended without a clear answer, and Dunder is finding out from its node whether the channel exists before it tries again. Dunder only tries again once it has seen the wallet disconnected from its node, so a wallet that stays in this status should disconnect from Dunder's node and connect again. If that does not help, the request needs Dunder's operator.
- `"underReview"`: the payment was settled but a part of it did not arrive off-chain; Dunder's operator decides what happens. Nothing the wallet does changes this.
- `"retryAfter"`: a previous open attempt failed and the wallet is in exponential backoff until `retryAtUnix` (Unix seconds, UTC).
- `"paused"`: the payment is final, no attempt is active, and channel opening is disabled in config or paused by an admin.

`retryAtUnix` is non-null only when `owed.status` is `"retryAfter"`.

## Lightning Box

Lightning Box routes are served only when `lightningBox.enabled` is `true` in Dunder's config. When the `lightningBox` section is absent or `enabled` is `false`, every Lightning Box path (`/api/v1/box/status`, `/api/v1/box/register`, `/api/v1/box/withdraw`, `/api/v1/box/connect`, `/.well-known/lnurlp/<name>`, and `/api/v1/box/pay/<pay id>/<mode>`) is an unknown path and returns `404 NOT_FOUND` for every HTTP method including `OPTIONS` (paths under `/api/v1/` still pass through the per-IP rate limit first and can return `429 RATE_LIMITED`).

### `POST /api/v1/box/status`

Signed request checking whether the authenticated wallet has a registered Lightning Address and whether Lightning Box is currently paused. Makes no lnd call beyond signature verification for a wallet that is already registered.

Signed `data`:

```json
{}
```

Response (`200 OK`) when registered:

```json
{
  "status": "OK",
  "paused": false,
  "registered": true,
  "user": {
    "alias": "alice",
    "address": "alice@dunder.example.com",
    "pubkey": "02a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90",
    "blocked": false
  },
  "balanceMsat": 0,
  "latestWithdrawal": {
    "id": 1,
    "amountMsat": 50000,
    "state": "paid",
    "failure": null,
    "createdAt": 1731628800,
    "updatedAt": 1731628803
  }
}
```

`balanceMsat` is the wallet's current withdrawable custodial balance in millisatoshis: the sum of finally credited custodial payments minus withdrawals in `reserved`, `sent`, `unknown`, or `paid`.

`latestWithdrawal` is the wallet's most recent withdrawal (`null` if the wallet has never requested one). `state` is one of `"reserved"`, `"sent"`, `"unknown"`, `"paid"`, or `"failed"`. `failure` is `null` unless `state` is `"failed"`, when it is one of `"not_sent"`, `"lnd_failed"`, or `"admin"`.

Response (`200 OK`) when not registered:

```json
{
  "status": "OK",
  "paused": false,
  "registered": false,
  "hasChannel": true
}
```

`hasChannel` is `true` when Dunder's lnd node has at least one open channel (active or inactive, public or private) with the wallet; pending channels do not count.

### `POST /api/v1/box/register`

Signed request registering a Lightning Address (`alias@domain`) for the authenticated wallet. Each wallet public key may register at most one alias, and neither the alias nor the public key can change. The wallet must have at least one open channel with Dunder's node.

Alias rules: ASCII uppercase letters are lower-cased before validation; the result must be 4 to 16 characters of `a-z` and `0-9` (non-ASCII characters are refused, never folded) and must not be in `lightningBox.reservedAliases`.

Signed `data`:

```json
{
  "alias": "alice"
}
```

Response (`200 OK`):

```json
{
  "status": "OK",
  "user": {
    "alias": "alice",
    "address": "alice@dunder.example.com",
    "pubkey": "02a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90",
    "blocked": false
  }
}
```

When the wallet is already registered, Dunder returns `409 Conflict` with `"code": "ALREADY_REGISTERED"` and includes the existing `"user"` object in the error body.

### `POST /api/v1/box/withdraw`

Signed request withdrawing part or all of the authenticated wallet's custodial balance to a BOLT 11 invoice created by the wallet's own node. Available whenever `lightningBox.enabled` is `true` (existing balances remain withdrawable when `lightningBox.custodial.enabled` is `false` and even if the user is blocked).

Signed `data`:

```json
{
  "paymentRequest": "lnbc500n1..."
}
```

Validation rules (checked in order):

1. Standard signed-request verification; the wallet's public key must belong to a registered Lightning Box user (`403 NOT_REGISTERED` otherwise).
2. `lightningBox.custodial.withdrawalsEnabled` must be `true` (`503 WITHDRAWALS_DISABLED`) and withdrawals must not be paused at runtime (`503 WITHDRAWALS_PAUSED`).
3. The wallet must have a balance (`400 EXCEEDS_BALANCE` when it is zero; lnd is not asked anything).
4. `paymentRequest` must be 1 to 2,048 lower-case ASCII letters and digits (`a-z0-9`) and decode cleanly with lnd `DecodePayReq` (`400 INVALID_INVOICE`).
5. Decoded invoice checks:
   - destination equals the wallet's own public key (`400 WRONG_DESTINATION`);
   - payment address is present (`400 MISSING_PAYMENT_ADDRESS`);
   - no blinded paths (`400 BLINDED_PATH_NOT_SUPPORTED`);
   - no AMP feature bit 30 or 31 (`400 AMP_NOT_SUPPORTED`);
   - no required feature unknown to lnd (`400 UNSUPPORTED_FEATURE`);
   - amount is present and greater than zero (`400 MISSING_AMOUNT`) and at most the wallet's current withdrawable balance (`400 EXCEEDS_BALANCE`);
   - expiry (`timestamp + expiry`) is at least 2 minutes and at most 24 hours from now (`400 EXPIRY_OUT_OF_RANGE`);
   - final CLTV delta is between 1 and 300 blocks (`400 CLTV_DELTA_TOO_HIGH`).
6. The invoice's payment hash has not been used for a withdrawal before (`409 DUPLICATE_PAYMENT_HASH`), and lnd has no payment on record for that hash (`TrackPaymentV2` returns `NOT_FOUND`; an existing payment returns `409 PAYMENT_HASH_ALREADY_USED`, and any other lnd error returns `503 SERVICE_UNAVAILABLE`).
7. Atomically checks withdrawals pause, that no other withdrawal is in progress for this user (`409 WITHDRAWAL_IN_PROGRESS`), hash uniqueness, and balance, then stores the withdrawal in `reserved` state and wakes the background payout worker. The HTTP handler never calls `SendPaymentV2`.

Response (`200 OK`):

```json
{
  "status": "OK",
  "withdrawal": {
    "id": 1,
    "amountMsat": 50000,
    "state": "reserved"
  }
}
```

Payouts are sent asynchronously with a zero fee limit (`fee_limit_msat = 0`) and in a single part (`max_parts = 1`). Poll `POST /api/v1/box/status` (or watch the wallet's node and WebSocket `balance` messages) for completion.

### `GET /api/v1/box/connect` (WebSocket)

Upgrades to a WebSocket (RFC 6455) so a registered wallet can receive forwarded LNURL-pay requests while online.

#### Handshake

The upgrade request must be `HTTP/1.1` `GET /api/v1/box/connect` with:

- `Upgrade: websocket` (case-insensitive token)
- `Connection: Upgrade` (case-insensitive token; comma-separated values such as `keep-alive, Upgrade` are accepted)
- `Sec-WebSocket-Version: 13` (unsupported versions receive `426 Upgrade Required` with `Sec-WebSocket-Version: 13`)
- `Sec-WebSocket-Key`: canonical standard base64 of exactly 16 bytes (22 base64 characters followed by `==`, unused trailing 4 bits zero)

Dunder accepts no subprotocol and no extension (`Sec-WebSocket-Protocol` and `Sec-WebSocket-Extensions` are never sent in the `101` response).

Before upgrading, Dunder applies the per-IP rate limit (`429 RATE_LIMITED`), refuses while Lightning Box is paused (`503 BOX_PAUSED`), and reserves one unauthenticated connection slot (at most 256 total, at most 4 per client IP; exceeding those returns `429 RATE_LIMITED` or `503 SERVICE_UNAVAILABLE`). On success Dunder responds `101 Switching Protocols` with `Upgrade: websocket`, `Connection: Upgrade`, and `Sec-WebSocket-Accept`.

#### Framing and connection limits

| Rule / Limit | Value |
| --- | --- |
| Client masking | Every client frame must be masked; unmasked frames close the connection (`1002`). |
| RSV bits | Must be zero (`1002`). |
| Allowed opcodes | Continuation (`0x0`), Text (`0x1`), Close (`0x8`), Ping (`0x9`), Pong (`0xA`). Binary frames (`0x2`) close the connection (`1003`); reserved opcodes close (`1002`). |
| Control frames | At most 125 bytes and never fragmented (`FIN = 1`). May be interleaved between fragments of a text message. |
| Max message size | 16 KiB once all fragments of a text message are reassembled (`1009`, enforced from declared lengths before buffering). Valid UTF-8 required (`1007`). |
| Length encodings | Non-minimal 16-bit/64-bit encodings and 64-bit lengths with the top bit set close the connection (`1002`). |
| Authentication deadline | 10 seconds after upgrade to send the signed challenge response. |
| Unauthenticated capacity | At most 256 concurrent connections, at most 4 per client IP (IPv6 bucketed by `/64`). |
| Authenticated capacity | Configured `lightningBox.maxConnections` (default 10,000). One connection per wallet public key; a new authenticated connection replaces the old one, closing the old connection (`1001`) and failing its waiting payers immediately. |
| Keepalive & idle timeout | Dunder sends a Ping every 30 seconds and closes (`1001`) when no complete WebSocket frame has arrived for 70 seconds. A client Ping is answered with a Pong; when several Pings arrive together only the latest is answered. |
| Outbound queue & write timeout | At most 32 queued messages per connection; a full queue or a write taking longer than 10 seconds closes the connection. |
| Pending LNURL-pay questions | At most 16 concurrent questions per wallet; each times out after 20 seconds. |

#### Authentication

1. Immediately after the `101` upgrade, Dunder sends one `challenge` text frame:

   ```json
   {
     "type": "challenge",
     "challenge": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
   }
   ```

   `challenge` is 32 random bytes encoded as 64 lower-case hex characters, unique to this connection. Apart from a Pong answering a client Ping, nothing else is sent before authentication succeeds.

2. Within 10 seconds the wallet sends one text frame containing a standard [signed request](#signed-requests) with `endpoint: "/api/v1/box/connect"`, `domain` matching Dunder's configured `publicDomain`, a fresh `timestamp` and `nonce`, and `data`:

   ```json
   {
     "challenge": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
   }
   ```

   Dunder checks the challenge matches the one sent on this connection, verifies the signature via lnd `VerifyMessage`, enforces the replay table and per-pubkey rate limit, and requires the public key to belong to a registered, non-blocked user while Lightning Box is not paused and an authenticated slot is available (or replacing the wallet's existing connection).

3. On any failure Dunder sends a WebSocket Close frame and nothing else. On success Dunder sends `ready`:

   ```json
   {
     "type": "ready",
     "alias": "alice",
     "address": "alice@dunder.example.com",
     "balanceMsat": 0
   }
   ```

   `balanceMsat` is the wallet's current custodial balance in millisatoshis.

#### Messages: Dunder to wallet

Every server message is a JSON object with a `"type"` field:

- `challenge`:

  ```json
  {
    "type": "challenge",
    "challenge": "<64 lower-case hex characters>"
  }
  ```

- `ready`:

  ```json
  {
    "type": "ready",
    "alias": "alice",
    "address": "alice@dunder.example.com",
    "balanceMsat": 0
  }
  ```

- `payRequest` (LNURL-pay step 1):

  ```json
  {
    "type": "payRequest",
    "id": 1,
    "address": "alice@dunder.example.com"
  }
  ```

- `invoiceRequest` (LNURL-pay step 2; `comment` and `payerData` are omitted when the payer did not supply them):

  ```json
  {
    "type": "invoiceRequest",
    "id": 2,
    "address": "alice@dunder.example.com",
    "amountMsat": 50000,
    "comment": "Coffee",
    "payerData": {
      "name": "Bob"
    }
  }
  ```

  **The wallet must check an `invoiceRequest` itself.** The callback is public and Dunder keeps nothing between a payer's two requests, so an `invoiceRequest` can arrive without a `payRequest` before it, and Dunder does not compare it with the terms the wallet gave:
  - `amountMsat` is any integer from 1 to 2^53 - 1, whatever `minSendableMsat` and `maxSendableMsat` were;
  - `comment` is up to 1,000 characters, whatever `commentAllowed` was, and is `""` when the payer sent an empty `comment=`;
  - `payerData` is any JSON object of up to 2 KiB, not checked against the fields the wallet asked for.

  A wallet that does not accept the request answers with `error`.

- `balance` (sent when a custodial payment becomes finally credited, or when a custodial withdrawal becomes `paid` or `failed`, while the wallet is connected):

  ```json
  {
    "type": "balance",
    "balanceMsat": 100000
  }
  ```

#### Messages: wallet to Dunder (after `ready`)

Every post-authentication wallet message must be a JSON object with a `"type"` field. Unknown types, unknown fields, duplicate JSON keys (at any object level), wrong JSON types (including floats such as `1.0` or negative numbers), integers above `2^53 - 1` (`9007199254740991`), a second signed request, or any field failing validation below closes the connection (`1008`) and immediately fails waiting payers.

An otherwise valid response whose `id` is unknown on this connection, or whose kind does not match the pending question (for example `invoiceResponse` for a `payRequest`), is dropped and logged without closing the connection.

- `payResponse` (answering `payRequest`):

  ```json
  {
    "type": "payResponse",
    "id": 1,
    "minSendableMsat": 1000,
    "maxSendableMsat": 100000000,
    "metadata": "[[\"text/plain\",\"Pay alice@dunder.example.com\"],[\"text/identifier\",\"alice@dunder.example.com\"]]",
    "commentAllowed": 144,
    "payerData": {
      "name": { "mandatory": false },
      "identifier": { "mandatory": false }
    }
  }
  ```

  Validation rules:
  - `id`: integer `0..=2^53 - 1`.
  - `minSendableMsat`, `maxSendableMsat`: integers with `1 <= minSendableMsat <= maxSendableMsat <= 2^53 - 1`.
  - `metadata`: string of at most 4 KiB that parses as a JSON array of `[string, string]` pairs containing **exactly one** `"text/plain"` entry. Forwarded verbatim without re-serialization so the wallet's invoice `description_hash` matches.
  - `commentAllowed` (optional; defaults to `0` if omitted or `null`): integer `0..=1000`.
  - `payerData` (optional; omitted or `null` if none): JSON object containing only `"name"` and/or `"identifier"`, each an object `{"mandatory": true}` or `{"mandatory": false}`. An empty `{}` is treated as absent.

- `invoiceResponse` (answering `invoiceRequest`):

  ```json
  {
    "type": "invoiceResponse",
    "id": 2,
    "paymentRequest": "lnbc500n1...",
    "successMessage": "Thank you!"
  }
  ```

  Validation rules:
  - `id`: integer `0..=2^53 - 1`.
  - `paymentRequest`: string of 3 to 4,096 lower-case ASCII letters and digits (`a-z0-9`) starting with `"ln"`.
  - `successMessage` (optional; omitted or `null` if none): 1 to 144 characters, with no control character and no bidirectional formatting character (U+202A to U+202E, U+2066 to U+2069). Becomes a LUD-09 `"message"` `successAction`.

- `error` (refusing either `payRequest` or `invoiceRequest`):

  ```json
  {
    "type": "error",
    "id": 2,
    "reason": "Amount is outside allowed limits."
  }
  ```

  Validation rules:
  - `id`: integer `0..=2^53 - 1`.
  - `reason`: 1 to 144 characters, with no control character and no bidirectional formatting character (U+202A to U+202E, U+2066 to U+2069). Forwarded directly as the LNURL error `reason`.

### `GET /.well-known/lnurlp/<name>`

Public LNURL-pay step 1 (LUD-06 / LUD-16). Makes no lnd calls. Receives the per-IP rate limit and wallet API CORS headers (including `OPTIONS` preflight). Every LNURL answer, also `{"status":"ERROR"}`, carries `Cache-Control: no-store`. Exact raw path matching applies: no trailing slash and no percent-decoding.

`<name>` is either a Lightning Address alias (4–16 ASCII letters/digits, lower-cased with ASCII rules) or a 66-character lower-case hex public key of a registered wallet.

Response (`200 OK`) when the wallet is connected and answers within 20 seconds:

```json
{
  "tag": "payRequest",
  "callback": "https://dunder.example.com/api/v1/box/pay/0123456789abcdef0123456789abcdef/wallet",
  "minSendable": 1000,
  "maxSendable": 100000000,
  "metadata": "[[\"text/plain\",\"Pay alice@dunder.example.com\"]]",
  "commentAllowed": 144,
  "payerData": {
    "name": { "mandatory": false }
  }
}
```

- `callback` always points at `<publicDomain origin>/api/v1/box/pay/<pay id>/wallet`, where `<pay id>` is the user's immutable 32-character hex pay id (not exposed by `/api/v1/box/status` or `/register`).
- `commentAllowed` is omitted when `0`.
- `payerData` is omitted when the wallet requested none.
- `metadata` is the wallet's own string. Dunder checks its shape only (exactly one `text/plain` entry); LUD-16 also asks for a `text/identifier` entry holding the address, which the wallet should include (the `address` field of `payRequest`).

Response (`200 OK`) when the wallet is **not** connected and `lightningBox.custodial.enabled` is `true`:

```json
{
  "tag": "payRequest",
  "callback": "https://dunder.example.com/api/v1/box/pay/0123456789abcdef0123456789abcdef/custodial",
  "minSendable": 1000,
  "maxSendable": 100000000,
  "metadata": "[[\"text/plain\",\"Payment to alice@dunder.example.com\"],[\"text/identifier\",\"alice@dunder.example.com\"]]",
  "commentAllowed": 144
}
```

- `minSendable` is `1000` msat.
- `maxSendable` is the smaller of `lightningBox.custodial.maxPaymentSat * 1000` and the room left under the user's `lightningBox.custodial.maxBalanceSat` limit. If the room left is below `1000` msat, Dunder returns an LNURL error.
- `commentAllowed` is `144`; `payerData` is omitted.
- `callback` uses mode `custodial`.
- If `lightningBox.custodial` is absent or `enabled` is `false`, an offline wallet returns an LNURL error (`"Wallet is offline."`).

### `GET /api/v1/box/pay/<pay id>/<mode>`

Public LNURL-pay step 2 (LUD-06 / LUD-09 / LUD-12 / LUD-18). Receives the per-IP rate limit and wallet API CORS headers. Every LNURL answer, also `{"status":"ERROR"}`, carries `Cache-Control: no-store`: an invoice is for one payer.

- `<pay id>`: 32 lower-case hex characters (paths with any other shape return `404 NOT_FOUND`).
- `<mode>`: `"wallet"` or `"custodial"` (any other segment returns `404 NOT_FOUND`).

#### Mode `"wallet"` (forwarding)

Makes no lnd calls. Answered only while the wallet is connected; if the wallet went offline since step 1, Dunder returns an LNURL error.

Query parameters (unknown keys are ignored; repeating `amount`, `comment`, or `payerdata` is an error):

- `amount` (required): positive decimal integer in millisatoshis, digits only, no sign, no leading zero, `1..=2^53 - 1`.
- `comment` (optional): percent-decoded (`+` decoded as space), valid UTF-8, at most 1,000 characters.
- `payerdata` (optional): percent-decoded (`+` decoded as space), valid UTF-8, at most 2 KiB, must parse as a JSON object; forwarded to the wallet as a JSON value.

Response (`200 OK`) when the wallet answers within 20 seconds:

```json
{
  "pr": "lnbc500n1...",
  "routes": [],
  "successAction": {
    "tag": "message",
    "message": "Thank you!"
  }
}
```

`successAction` is omitted when the wallet sent no `successMessage`.

#### Mode `"custodial"` (custodial inbox)

Answered only when `lightningBox.custodial.enabled` is `true` and the wallet is **not** connected at that moment; if the wallet has connected since step 1, Dunder returns an LNURL error telling the payer to start again.

Enforces a dedicated per-IP rate limit (`lightningBox.custodial.invoicesPerIpPerMinute`, returning `429 RATE_LIMITED` with `Retry-After` and `Cache-Control: no-store`) on top of the general IP limit.

Query parameters are read as in mode `"wallet"` (unknown keys are ignored; repeating `amount`, `comment`, or `payerdata` is an error):

- `amount` (required): positive decimal integer in millisatoshis, digits only, no sign, no leading zero, between `1000` and the current maximum (`min(maxPaymentSat * 1000, user room)`).
- `comment` (optional): percent-decoded (`+` decoded as space), valid UTF-8, at most 144 characters, no NUL character.
- `payerdata` (optional): must have the shape mode `"wallet"` accepts, and is not used. The custodial terms ask for none.

Dunder checks the user's unpaid invoice cap (`maxUnpaidInvoicesPerUser`), user balance limit (`maxBalanceSat`), and total custodial balance limit (`maxTotalBalanceSat`) atomically before calling lnd `AddInvoice` with the SHA-256 of the step-1 metadata as `description_hash`.

Response (`200 OK`):

```json
{
  "pr": "lnbc500n1...",
  "routes": []
}
```

#### LNURL-pay errors

LNURL-pay errors on `/.well-known/lnurlp/<name>` and `/api/v1/box/pay/<pay id>/<mode>` return `HTTP 200 OK` so payer wallets read the error body:

```json
{
  "status": "ERROR",
  "reason": "Wallet is offline."
}
```

Returned for: unknown or blocked user, paused Lightning Box, offline wallet (with custodial off or in `wallet` mode), `custodial` mode when custodial is off or the wallet is currently online, custodial amount or balance/unpaid-invoice limits exceeded, wallet busy (> 16 pending questions), wallet disconnect or invalid answer, 20-second timeout, invalid query parameters, lnd unavailable when creating a custodial invoice, or a validated `error` from the wallet (whose `reason` is passed through).

HTTP-level errors keep their standard status codes: `429 RATE_LIMITED`, `405 METHOD_NOT_ALLOWED`, and `404 NOT_FOUND` (for unmatched routes or when Lightning Box is disabled).

## Error codes

All errors have the shape:

```json
{
  "status": "ERROR",
  "code": "PEER_NOT_CONNECTED",
  "reason": "Wallet is not connected to Dunder's Lightning node."
}
```

| HTTP status | `code` | Meaning |
| --- | --- | --- |
| `400` | `INVALID_REQUEST` | Malformed JSON, missing/unknown/duplicate field, invalid query parameter, oversize signed `message`/`signature`/`description`, invalid `pubkey`, or invalid `nonce`. |
| `400` | `INVALID_ENDPOINT` | `message.endpoint` does not match the called path. |
| `400` | `INVALID_DOMAIN` | `message.domain` does not match Dunder's configured `publicDomain`. |
| `400` | `TIMESTAMP_OUT_OF_RANGE` | `message.timestamp` differs from server time by more than 30 seconds or predates server start. |
| `400` | `AMOUNT_OUT_OF_RANGE` | Requested `amountSat` on `/register` is below the current minimum or above `receive.maxPaymentSat`. |
| `400` | `CAPACITY_OUT_OF_RANGE` | Requested `capacitySat` on `/purchase` is outside `[purchase.minChannelCapacitySat, purchase.maxChannelCapacitySat]`. |
| `400` | `PEER_NOT_CONNECTED` | Wallet is not currently connected to Dunder's Lightning node as a peer. |
| `400` | `INVALID_ALIAS` | Requested Lightning Box alias is not 4 to 16 ASCII letters/digits (`a-z0-9`). |
| `400` | `ALIAS_RESERVED` | Requested Lightning Box alias is listed in `lightningBox.reservedAliases`. |
| `400` | `INVALID_INVOICE` | Withdrawal `paymentRequest` is not 1 to 2,048 lower-case ASCII letters/digits or could not be decoded as a valid BOLT 11 invoice. |
| `400` | `WRONG_DESTINATION` | Withdrawal invoice destination does not match the authenticated wallet's public key. |
| `400` | `MISSING_PAYMENT_ADDRESS` | Withdrawal invoice does not carry a payment address. |
| `400` | `BLINDED_PATH_NOT_SUPPORTED` | Withdrawal invoice contains a blinded path. |
| `400` | `AMP_NOT_SUPPORTED` | Withdrawal invoice carries an AMP feature bit. |
| `400` | `UNSUPPORTED_FEATURE` | Withdrawal invoice requires a feature that lnd does not recognise. |
| `400` | `MISSING_AMOUNT` | Withdrawal invoice does not specify a positive amount. |
| `400` | `EXCEEDS_BALANCE` | Withdrawal invoice amount exceeds the user's withdrawable custodial balance. |
| `400` | `EXPIRY_OUT_OF_RANGE` | Withdrawal invoice expires sooner than 2 minutes or later than 24 hours from now. |
| `400` | `CLTV_DELTA_TOO_HIGH` | Withdrawal invoice final CLTV delta is not between 1 and 300 blocks. |
| `401` | `INVALID_SIGNATURE` | Signature is malformed or does not recover to `pubkey`. |
| `403` | `NO_CHANNEL` | Wallet has no open channel with Dunder's Lightning node (required for `/api/v1/box/register`). |
| `403` | `NOT_REGISTERED` | Wallet does not have a registered Lightning Box account (required for `/api/v1/box/withdraw`). |
| `404` | `NOT_FOUND` | Unknown path (including wrong casing, trailing slashes, percent-encoded paths, or Lightning Box routes when disabled). |
| `405` | `METHOD_NOT_ALLOWED` | Known path called with the wrong HTTP method (`Allow` header lists valid methods). |
| `408` | `REQUEST_TIMEOUT` | Client timed out while sending the request body. |
| `409` | `REPLAYED_REQUEST` | The same `(pubkey, message)` was already accepted within the replay window. |
| `409` | `INCOMPLETE_PAID_REQUEST` | Wallet already has a paid request in `settling`, `settled`, or `review`. |
| `409` | `ALREADY_REGISTERED` | Wallet already has a registered Lightning Box alias (error body also includes `"user"`). |
| `409` | `ALIAS_TAKEN` | Requested Lightning Box alias is already registered to another wallet. |
| `409` | `DUPLICATE_PAYMENT_HASH` | An invoice with this payment hash has already been used for a custodial withdrawal. |
| `409` | `PAYMENT_HASH_ALREADY_USED` | Dunder's lnd node already has a payment on record for this payment hash. |
| `409` | `WITHDRAWAL_IN_PROGRESS` | The user already has a custodial withdrawal in `reserved`, `sent`, or `unknown`. |
| `413` | `PAYLOAD_TOO_LARGE` | Request body exceeds 16 KiB. |
| `429` | `RATE_LIMITED` | Per-IP or per-wallet request rate limit exceeded (`Retry-After` header set). |
| `429` | `TOO_MANY_UNPAID_REQUESTS` | Wallet already has `limits.maxUnpaidRequestsPerPubkey` unexpired `registered` requests. |
| `500` | `INTERNAL_ERROR` | Unexpected internal error (details are logged on the server, never returned). |
| `503` | `PRODUCT_DISABLED` | Requested product (`receive` or `purchase`) or channel opening is switched off in config or paused by an admin. |
| `503` | `BOX_PAUSED` | Lightning Box is currently paused by an admin. |
| `503` | `WITHDRAWALS_DISABLED` | Custodial withdrawals are switched off in config (`lightningBox.custodial.withdrawalsEnabled: false`). |
| `503` | `WITHDRAWALS_PAUSED` | Custodial withdrawals are currently paused by an admin. |
| `503` | `FEE_TOO_HIGH` | Current on-chain fee estimate, at the rate a channel open would use (one sat/vB above lnd's estimate), exceeds `onChainFee.maxFeeSat` or `onChainFee.maxFeeRateSatPerVbyte`. |
| `503` | `INSUFFICIENT_BALANCE` | Dunder's confirmed on-chain balance (minus anchor reserve and committed capacity) does not cover the channel and its fee. |
| `503` | `SERVICE_UNAVAILABLE` | lnd call failed or timed out, product cannot quote a non-zero invoice, or the replay table is full (includes `Retry-After` when busy). |
| `504` | `REQUEST_TIMEOUT` | Overall request timeout exceeded. |
