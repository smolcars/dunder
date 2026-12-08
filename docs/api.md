# Wallet API

All wallet endpoints live under `/api/v1/`.

Dunder serves plain HTTP and must run behind a TLS-terminating reverse proxy listed in `limits.trustedProxies`.

- Routing matches the exact raw path and HTTP method. Trailing slashes and percent-encoded paths return `404`.
- All responses are JSON (`Content-Type: application/json`).
- Success responses include `"status": "OK"`.
- Error responses include `"status": "ERROR"`, a stable machine `"code"`, and a human-readable `"reason"`.
- CORS (`Access-Control-Allow-Origin: *`) and `OPTIONS` preflight responses are enabled only for paths starting with `/api/v1/`.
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

Lightning Box routes are served only when `lightningBox.enabled` is `true` in Dunder's config. When the `lightningBox` section is absent or `enabled` is `false`, both paths are unknown paths: they return `404 NOT_FOUND` for every HTTP method including `OPTIONS` (or `429 RATE_LIMITED`, which comes before routing, as for any path under `/api/v1/`).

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
  }
}
```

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
| `401` | `INVALID_SIGNATURE` | Signature is malformed or does not recover to `pubkey`. |
| `403` | `NO_CHANNEL` | Wallet has no open channel with Dunder's Lightning node (required for `/api/v1/box/register`). |
| `404` | `NOT_FOUND` | Unknown path (including wrong casing, trailing slashes, percent-encoded paths, or Lightning Box routes when disabled). |
| `405` | `METHOD_NOT_ALLOWED` | Known path called with the wrong HTTP method (`Allow` header lists valid methods). |
| `408` | `REQUEST_TIMEOUT` | Client timed out while sending the request body. |
| `409` | `REPLAYED_REQUEST` | The same `(pubkey, message)` was already accepted within the replay window. |
| `409` | `INCOMPLETE_PAID_REQUEST` | Wallet already has a paid request in `settling`, `settled`, or `review`. |
| `409` | `ALREADY_REGISTERED` | Wallet already has a registered Lightning Box alias (error body also includes `"user"`). |
| `409` | `ALIAS_TAKEN` | Requested Lightning Box alias is already registered to another wallet. |
| `413` | `PAYLOAD_TOO_LARGE` | Request body exceeds 16 KiB. |
| `429` | `RATE_LIMITED` | Per-IP or per-wallet request rate limit exceeded (`Retry-After` header set). |
| `429` | `TOO_MANY_UNPAID_REQUESTS` | Wallet already has `limits.maxUnpaidRequestsPerPubkey` unexpired `registered` requests. |
| `500` | `INTERNAL_ERROR` | Unexpected internal error (details are logged on the server, never returned). |
| `503` | `PRODUCT_DISABLED` | Requested product (`receive` or `purchase`) or channel opening is switched off in config or paused by an admin. |
| `503` | `BOX_PAUSED` | Lightning Box is currently paused by an admin. |
| `503` | `FEE_TOO_HIGH` | Current on-chain fee estimate, at the rate a channel open would use (one sat/vB above lnd's estimate), exceeds `onChainFee.maxFeeSat` or `onChainFee.maxFeeRateSatPerVbyte`. |
| `503` | `INSUFFICIENT_BALANCE` | Dunder's confirmed on-chain balance (minus anchor reserve and committed capacity) does not cover the channel and its fee. |
| `503` | `SERVICE_UNAVAILABLE` | lnd call failed or timed out, product cannot quote a non-zero invoice, or the replay table is full (includes `Retry-After` when busy). |
| `504` | `REQUEST_TIMEOUT` | Overall request timeout exceeded. |
