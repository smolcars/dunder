# Lightning Box

Lightning Box gives a wallet a [Lightning Address](https://lightningaddress.com) (`alias@domain`). It is a Rust rewrite of [hsjoberg/lightning-box](https://github.com/hsjoberg/lightning-box) (TypeScript) and runs inside Dunder: same process, same HTTP server, same database file, same lnd node. It is not a drop-in replacement, and Blixt Wallet needs a matching change.

This document records what has been decided. The LSP side of Dunder is described in [design.md](design.md).

## What it does

| | Forwarding | Custodial inbox |
| --- | --- | --- |
| When | The wallet is connected to Dunder | The wallet is not connected |
| Who makes the invoice | The wallet | Dunder's node |
| Who receives the payment | The wallet, directly | Dunder, which owes the amount to the wallet |
| Does Dunder hold money | No | Yes, until the wallet withdraws |
| Switch | `lightningBox.enabled` | `lightningBox.custodial.enabled` as well |

A payer's wallet resolves `alias@domain` with LNURL-pay (LUD-06, LUD-16): it asks Dunder for the payment terms, then for an invoice. If the address owner's wallet is connected, Dunder passes both questions to that wallet and returns its answers. If it is not connected and the custodial inbox is on, Dunder answers itself, takes the payment on its own node and credits the owner, who withdraws later.

## How it differs from the original

| Topic | Original | Here |
| --- | --- | --- |
| Wallet transport | lnd custom messages (type 33459) to a connected peer | A WebSocket the wallet opens to Dunder |
| Deployment | Its own server and database | Part of Dunder |
| Withdrawal | LNURL-withdraw with a code in the URL | A signed wallet request carrying the wallet's own invoice |
| Custodial payout | Paid from the request handler; the database is updated after the payment | One worker; the payout is recorded before lnd is called and an unknown result is resolved by asking lnd |
| Crediting a payment | When lnd reports the invoice settled | When lnd reports every part of the payment as final |
| Wallet answers | Passed to the payer as received | Checked against a fixed shape first |

No data is migrated and no old endpoint is kept.

## Code layout

- `crates/lightning-box` (library `lightning_box`) holds everything that does not need lnd or the HTTP server: alias rules, the wallet protocol and its checks, WebSocket framing, the table of connected wallets and waiting payers, the SQL schema and every database function, and the decisions of the custodial state machines as pure functions. It does not depend on the `dunder` crate.
- `crates/dunder` mounts it: routes, signed-request checks, rate limits, the calls to lnd, the two custodial workers, the admin API and the config section. The `dunder` binary is still the only binary.

The split is there so the Lightning Box rules can be read and tested without lnd, not to make a second product. Its dependencies are ones the workspace already has (`rusqlite`, `serde`, `serde_json`, `tokio`, `log`, `openssl`).

## Switches

- **`lightningBox` in the config file.** Absent or `"enabled": false`: no Lightning Box route exists (they answer `404`), no worker starts, nothing is read from its tables. This is the start-up switch.
- **`lightningBox.custodial.enabled`.** Off: a payment to a wallet that is not connected is refused, and no custodial invoice is created. Balances that already exist can still be withdrawn, and payments already made are still credited.
- **Runtime pause (admin dashboard), persisted in `runtime_setting.box_paused`.** While paused: no new address is registered, LNURL-pay answers with an error, wallets cannot connect and connected wallets are disconnected. Custodial payments already made are still credited.
- **Runtime pause of withdrawals, persisted in `runtime_setting.box_withdrawals_paused`.** While paused: no withdrawal is accepted and no payout is sent. A payout already sent to lnd is still followed to its end.

A runtime switch can only switch off what the config file switched on, as with channel opening.

## Addresses and accounts

- An alias is 4 to 16 characters of `a-z0-9`. Input is lower-cased before it is checked. An alias that is a valid node public key, or is listed in `lightningBox.reservedAliases`, is refused.
- One alias per wallet public key, one public key per alias. Neither can change. The database enforces both.
- Registration is a signed wallet request (the same signed-message format as the rest of the wallet API: endpoint, domain, timestamp, nonce, checked with lnd's `VerifyMessage`).
- The wallet must have an open channel with Dunder's node when it registers (`ListChannels` for that peer returns at least one channel). This ties addresses to Dunder's customers and makes taking many aliases cost a channel each.
- An admin can block a user (the address stops working and the wallet cannot connect; a withdrawal is still possible, because the balance is the user's) and unblock them, and can remove a user that has no custodial payment or withdrawal on record, which frees the alias.
- The address domain is `lightningBox.domain`, by default the host of `publicDomain`. The reverse proxy of that domain must route `/.well-known/lnurlp/` to Dunder.

## Wallet connection

`GET /api/v1/box/connect` upgrades to a WebSocket (RFC 6455). The server side is written by hand on hyper's upgrade: the handshake, text frames, ping, pong and close. A frame that is not one of those, an unmasked client frame, a fragmented message or a message over 16 KiB closes the connection.

- **Authentication is the first message.** Within 10 seconds of the upgrade the wallet sends one text frame holding a signed request for the endpoint `/api/v1/box/connect`. It is checked exactly as a signed `POST` is: domain, timestamp, nonce used once, signature, rate limit per public key. The public key must belong to a registered user that is not blocked. Anything else closes the connection. Nothing is sent to a connection before it has authenticated.
- **One connection per wallet.** A new authenticated connection for the same public key replaces the old one, which is closed.
- **Limits.** At most `lightningBox.maxConnections` authenticated connections (default 10,000) and at most 256 that have not authenticated yet. The per-IP rate limit applies to the upgrade request.
- **Liveness.** Dunder sends a ping every 30 seconds and closes a connection from which nothing has arrived for 70 seconds.
- **Shutdown and pause.** Every connection is closed.

Messages are JSON objects in text frames, with a `type` field. Unknown types, unknown fields and duplicate keys close the connection.

Dunder to the wallet:

| `type` | Fields | Meaning |
| --- | --- | --- |
| `ready` | `alias`, `address`, `balanceMsat` | Authentication succeeded. |
| `payRequest` | `id`, `address` | A payer asked for the payment terms (LNURL-pay step 1). |
| `invoiceRequest` | `id`, `address`, `amountMsat`, `comment`, `payerData` | A payer asked for an invoice (step 2). |
| `balance` | `balanceMsat` | The custodial balance changed. |

The wallet to Dunder:

| `type` | Fields | Meaning |
| --- | --- | --- |
| `payResponse` | `id`, `minSendableMsat`, `maxSendableMsat`, `metadata`, `commentAllowed`, `payerData` | The terms. |
| `invoiceResponse` | `id`, `paymentRequest`, `successMessage` | The invoice. |
| `error` | `id`, `reason` | The wallet refuses; the payer gets an LNURL error. |

An `id` is a number Dunder chose for that connection. An answer is matched against the questions waiting on the connection it arrived on, so a wallet can only answer questions that were put to it. An answer with an unknown `id`, or of the wrong kind for its question, is dropped and logged.

## LNURL-pay

Two public `GET` endpoints, with CORS as LNURL requires:

- `GET /.well-known/lnurlp/<name>`: the terms. `<name>` is an alias, or the 66-character public key of a registered wallet.
- `GET /api/v1/box/pay/<name>?amount=<msat>&comment=<text>&payerdata=<json>`: the invoice.

`amount` must be a positive decimal integer; `comment` and `payerdata` are bounded in size. An unknown name, a blocked user, a paused Lightning Box and an offline wallet without the custodial inbox all give an LNURL error (`{"status":"ERROR","reason":…}`).

### Forwarding

If the wallet is connected, Dunder sends it the question and waits up to 20 seconds for the answer. At most 16 questions wait on one wallet at a time; a payer beyond that gets an error at once. A wallet that does not answer in time, answers with `error`, or disconnects gives the payer an LNURL error. There is no fall-back to the custodial inbox for a wallet that is connected.

The wallet's answer is checked before anything reaches the payer, because a payer trusts what Dunder's domain serves:

- `payResponse`: `1 <= minSendableMsat <= maxSendableMsat`; `metadata` is a string of at most 4 KiB that parses as a JSON array of two-string arrays (the wallet writes it, because its invoice commits to it); `commentAllowed` is at most 1,000; `payerData`, if present, is a JSON object of at most 1 KiB. Dunder adds `tag` and `callback` itself, and the callback always points at Dunder.
- `invoiceResponse`: `paymentRequest` is at most 4 KiB of lower-case letters and digits starting with `ln`; `successMessage`, if present, is at most 144 characters and becomes a LUD-09 `message` action. Other success actions (a URL, encrypted data) are not passed on. Dunder adds `routes: []`.
- `error`: `reason` is at most 144 characters, with control characters refused.

Dunder does not decode the wallet's invoice or compare it with the request. The payer's wallet must do that itself under LUD-06 (amount and description hash), and a wallet that answers with a wrong invoice can only lose its own payment. Not decoding keeps a forwarded request free of lnd calls.

Forwarding keeps no record in the database. Counts since start-up (answered, refused by the wallet, timed out, wallet offline) are kept in memory for the dashboard.

### Custodial inbox

If the wallet is not connected and the custodial inbox is on, Dunder answers the terms itself: `minSendable` 1,000 msat, `maxSendable` the smaller of `custodial.maxPaymentSat` and the room left under the user's balance limit, a fixed metadata naming the address, `commentAllowed` 144. If no room is left, the payer gets an error.

For the invoice request Dunder:

1. Checks the amount against the same limits and the comment's length.
2. Generates a preimage and stores a `box_payment` row in state `unpaid` with the payment hash, the amount, the comment and the expiry. The same transaction checks the limits below. The preimage is not stored.
3. Calls lnd `AddInvoice` with that preimage, the amount, the hash of the metadata as description hash, and the expiry (`custodial.invoiceExpirySecs`, default 600).
4. Stores the payment request on the row and returns it.

The row comes first so that a crash can leave a row without an invoice (it expires, nobody could pay it) but never an invoice that can be paid without a row.

Limits checked in step 2, each counting unpaid invoices that have not expired as if they were paid:

- at most `custodial.maxUnpaidInvoicesPerUser` (default 5) unpaid invoices per user;
- the user's balance, payments not yet credited and unpaid invoices, plus this amount, stay within `custodial.maxBalanceSat`;
- the same sum over all users stays within `custodial.maxTotalBalanceSat`, which bounds what Dunder can owe in total.

Dunder takes no fee on a custodial payment.

## Custodial money rules

Dunder holds other people's money here, and pays it out. Two rules matter more than everything else in this document:

1. **A user's balance only counts money Dunder has finally received.**
2. **Dunder never pays out more than a user's balance, and never pays the same withdrawal twice.**

The database enforces both again, as it does for channel opening, so that a bug in one place cannot write a wrong record.

### Incoming payments

| State | Meaning | Counts in the balance |
| --- | --- | --- |
| `unpaid` | The row is stored. Its invoice normally exists in lnd. | No |
| `settled` | lnd reports the invoice settled. The parts of the payment are stored and not all are final yet. | No |
| `credited` | Every part is final and the amount is credited. | Yes, `credited_msat` |
| `review` | A part did not arrive, or was claimed on-chain. An admin decides. | No |
| `expired` | lnd reports the invoice cancelled, or has no such invoice once the expiry plus the lnd call timeout and a 5 second margin has passed. | No |

Allowed moves: `unpaid` → `settled`, `expired`; `settled` → `credited`, `review`; `review` → `credited` (admin). `credited` and `expired` are final.

One function advances a payment, as for a channel request: it reads the stored state and lnd's state and takes the next step, and it is safe to run at any time and any number of times. One worker runs it: at start-up, every 5 seconds while any payment is `unpaid` or `settled`, and not at all when none is. A pass learns which invoices are still open from `ListInvoices` with `pending_only = true`, and looks up the rows that list no longer has one by one.

- lnd's invoice state is the truth. A payment becomes `settled` only when lnd reports its invoice settled.
- When it does, the parts lnd lists on the invoice are stored with the move to `settled`, in one transaction.
- Each part is then looked up with `LookupHtlcResolution`, as in [design.md](design.md) under "Why wait for the payment to be final". When every part is final and was settled in the channel, the payment becomes `credited` with `credited_msat` equal to the sum of its parts. That is what arrived, which can be more than the invoice amount.
- If a part failed or was claimed on-chain, the payment goes to `review`. An admin credits it with an amount between 0 and the sum of the parts that settled (`credit-payment`), recorded in `admin_action`.
- lnd also settles a later payment to an invoice that is already settled, from anyone who knows the preimage. Such a payment is not credited: the parts are recorded once, when the payment becomes `settled`. Dunder gains what the payer chose to send twice.

`expired` rows are deleted after 24 hours; no other row of these tables can be deleted.

### Balance

A user's balance is

    the sum of credited_msat over their credited payments
    minus the sum of amount_msat over their withdrawals in reserved, sent, unknown or paid

It is always computed from those rows; no balance column exists that could drift from them.

### Withdrawals

`POST /api/v1/box/withdraw` is a signed wallet request carrying a BOLT 11 invoice the wallet made. Dunder decodes it with lnd (`DecodePayReq`) and refuses it unless:

- its destination is the user's own public key: a balance can only be paid to the node it belongs to;
- it has an amount, greater than zero and at most the balance (a part of the balance can be withdrawn);
- it expires no sooner than 2 minutes and no later than 24 hours from now;
- its payment hash has not been used for a withdrawal before;
- the user has no other withdrawal in progress, and withdrawals are not paused.

The handler stores a `box_withdrawal` row in state `reserved` and answers. It never pays. One worker owns every payout:

| State | Meaning |
| --- | --- |
| `reserved` | Stored. Nothing has been sent to lnd. |
| `sent` | Marked as sent just before the payment call. lnd may or may not have received it. |
| `unknown` | The call ended without a final answer from lnd. |
| `paid` | lnd reports the payment succeeded. |
| `failed` | lnd reports the payment failed for good, or it is certain that none was or will be made. The amount is back in the balance. |

Allowed moves: `reserved` → `sent`, `failed`; `sent` → `paid`, `failed`, `unknown`; `unknown` → `paid`, `failed`. `paid` and `failed` are final.

1. The worker moves the row `reserved` → `sent`. If that write fails, it does not call lnd.
2. It calls `SendPaymentV2` with the stored invoice, `fee_limit_msat = 0`, `allow_self_payment = false`, a 60 second payment timeout and no in-flight updates.
3. A final status on the stream decides: `SUCCEEDED` → `paid`, `FAILED` → `failed`. Anything else, a gRPC error of any kind included, → `unknown`. Dunder does not read meaning into error text.
4. An `unknown` row, and a `sent` row with no call in flight (after a restart), is resolved with `TrackPaymentV2` for its payment hash: `SUCCEEDED` → `paid`; `FAILED` → `failed`; in flight → wait. If lnd answers that it knows no such payment, the row becomes `failed` only once the invoice's expiry plus a 60 second margin has passed. lnd refuses to start paying an invoice that has expired, so from then on no payment for it can begin.
5. A `reserved` row with no call in flight (a crash before step 1 finished) becomes `failed`.

`SendPaymentV2` is never called twice for a withdrawal. Even if it were, lnd refuses a second payment for a payment hash that has succeeded or is in flight, and a payment hash is accepted for one withdrawal only.

**No routing fee.** With a fee limit of zero lnd only uses a route that costs nothing, which in practice is the direct channel between Dunder and the wallet. So a payout costs Dunder exactly the amount taken from the balance. A wallet whose channel with Dunder cannot carry the amount (closed, or no room on the wallet's side) gets `failed` and tries again, with a smaller amount or after getting a channel.

The wallet learns the result from its own node, which receives the payment, and from `POST /api/v1/box/status`.

### What the database enforces

- A user's alias and public key are unique and cannot change; a user with a payment or withdrawal row cannot be deleted.
- The allowed moves for payments and withdrawals. A payment's user, hash, amount, comment and expiry, and a withdrawal's user, hash, invoice, amount and expiry, cannot change.
- A payment part can only be recorded for a `settled` payment, starts `pending`, and only moves to `settled` or `failed`.
- `settled` → `credited` requires that no part is `pending`, every part is `settled` in the channel, and `credited_msat` equals their sum. `review` → `credited` requires a matching `box_credit_payment` row in `admin_action` whose amount is between 0 and the sum of the settled parts.
- `credited_msat` is set only on a `credited` row and never changes.
- A withdrawal starts as `reserved`, only while `box_withdrawals_paused = 0`, for an amount greater than zero and at most the user's balance at that moment.
- A user has at most one withdrawal in `reserved`, `sent` or `unknown`. A payment hash appears on at most one withdrawal and on at most one payment.
- Only `expired` payments can be deleted; withdrawals never.

### What an admin can do

- Pause and resume Lightning Box, and withdrawals.
- Block, unblock and remove users.
- Credit a payment in `review`.

There is no admin action on a withdrawal. lnd's record of the payment decides every case, and the worker reads it.

## lnd permissions

Forwarding needs nothing beyond what Dunder already uses. The custodial inbox adds `AddInvoice`, `DecodePayReq`, `SendPaymentV2` and `TrackPaymentV2`, kept in a second permissions file so that a Dunder without the custodial inbox still runs on a macaroon that cannot send a payment. `SendCustomMessage` and `SubscribeCustomMessages`, which the original needed, are not used.

## Known limits

- **A user can move Dunder's liquidity for free.** Someone who pays their own address while their wallet is offline, then withdraws, has moved the amount from Dunder's other channels into the channel with their wallet at no cost. The balance limits bound how much per round.
- **A wallet that is connected but slow costs the payer 20 seconds**, and gets no custodial fall-back.
- **Whether an alias exists is public.** LNURL-pay and registration both reveal it.
- **A payer who pays a settled custodial invoice a second time loses that payment** (see "Incoming payments").
- **A balance is paid only to the user's own node over a route without fees.** A user whose wallet has no usable channel with Dunder cannot withdraw until it has one.
- **After a restore of an old database** the same care is needed as for the LSP (see docs/deployment.md): balances would be those of the backup, and withdrawals made since would not be on record.
