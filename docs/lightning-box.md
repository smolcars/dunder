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
- There is one database and one list of migrations, owned by `crates/dunder`. `lightning_box` exports its schema as SQL text and its database functions take a `rusqlite` connection or transaction; Dunder applies the schema as part of its own migration, whether or not Lightning Box is switched on, and runs the functions through `Db::call`. The Lightning Box tables refer to no LSP table: the pause flags are in `box_setting` and admin actions in `box_admin_action`. Until the first release the initial migration is edited in place, as for the LSP, so a database from an earlier development build has to be replaced.

The split is there so the Lightning Box rules can be read and tested without lnd, not to make a second product. Its dependencies are ones the workspace already has (`rusqlite`, `serde`, `serde_json`, `tokio`, `log`, `openssl`).

## Switches

- **`lightningBox` in the config file.** Absent or `"enabled": false`: no Lightning Box wallet or LNURL-pay route exists (they answer `404`) and no worker starts; under the admin API, `GET /admin/api/box/overview` answers `{"status":"OK","enabled":false}` and every other `/admin/api/box/` route answers `404 NOT_FOUND`. This is the start-up switch. Dunder refuses to start with it off while the database holds a balance, a payment that is `unpaid`, `settled` or `review`, or a withdrawal that is `reserved`, `sent` or `unknown`: with no worker, payments would not be credited, payouts would not be followed and balances could not be withdrawn. An operator who wants to wind Lightning Box down leaves it on and uses the runtime pause.
- **`lightningBox.custodial.enabled`.** Off: a payment to a wallet that is not connected is refused, and no custodial invoice is created. Balances that already exist can still be withdrawn, and payments already made are still credited.
- **`lightningBox.custodial.withdrawalsEnabled`** (default `true`). Off: no withdrawal is accepted and no payout is sent. This is the switch to set before starting Dunder on a restored database, because the runtime switch below is stored in the database and a restore can turn it off (see "Restoring a backup").
- **Runtime pause (admin dashboard), persisted in `box_setting.paused`.** While paused: no new address is registered, LNURL-pay answers with an error, wallets cannot connect and connected wallets are disconnected. Custodial payments already made are still credited.
- **Runtime pause of withdrawals, persisted in `box_setting.withdrawals_paused`.** While paused: no withdrawal is accepted and no payout is sent. A payout already marked as sent is still made and followed to its end (see "Withdrawals").

A runtime switch can only switch off what the config file switched on, as with channel opening.

## Addresses and accounts

- An alias is 4 to 16 characters of `a-z0-9`. Input is lower-cased with ASCII rules before it is checked (non-ASCII characters are refused, never folded). An alias listed in `lightningBox.reservedAliases` is refused.
- One alias per wallet public key, one public key per alias. Neither can change. The database enforces both.
- Registration is a signed wallet request (the same signed-message format as the rest of the wallet API: endpoint, domain, timestamp, nonce, checked with lnd's `VerifyMessage`).
- The wallet must have an open channel with Dunder's node when it registers (`ListChannels` for that peer returns at least one channel). This ties addresses to Dunder's customers and makes taking many aliases cost a channel each.
- An admin can block and unblock a user, and can remove a user Dunder never owed anything.
  - **Blocked:** a blocked user stops receiving and keeps what is theirs. Their wallet cannot connect, an active connection is closed, and LNURL-pay for the address is refused in both `wallet` and `custodial` modes. `POST /api/v1/box/status` and `POST /api/v1/box/withdraw` remain allowed, and custodial payments already made are still credited. A custodial invoice handed out before the block can still be paid until it expires, and is then credited; the same holds for the runtime pause.
  - **Removed:** removing a user deletes the `box_user` row, freeing the alias, and closes any active connection. Removal is refused while the user has any `box_payment` or `box_withdrawal` row. An `expired` payment row counts too, because it is the record that its invoice is still to be deleted from lnd; the worker deletes such rows a day after they expired, so an admin who wants to remove a user that only has those blocks the user first and removes them later. The `remove_user` action row keeps the user's public key and alias as text. A payer who was quoted terms for a removed user cannot be answered for whoever takes the alias next, because the second LNURL-pay request names the user by a random id, not by alias (see "LNURL-pay").
- The address domain is `lightningBox.domain`, by default the host of `publicDomain`. The reverse proxy of that domain must route `/.well-known/lnurlp/` to Dunder.

## Wallet connection

`GET /api/v1/box/connect` upgrades to a WebSocket (RFC 6455). The server side is written by hand on hyper's upgrade: the handshake, text frames (a message may arrive in several fragments), ping, pong and close. A binary frame, an unmasked client frame, a reserved bit or opcode, or a message that is over 16 KiB once its fragments are put together closes the connection.

- **Authentication answers a challenge.** After the upgrade Dunder sends one message, `{"type":"challenge","challenge":"<64 hex characters>"}`, random for that connection. The wallet has 10 seconds to send one text frame holding a signed request for the endpoint `/api/v1/box/connect` whose `data` is `{"challenge":"<the same value>"}`. It is checked as a signed `POST` is (domain, timestamp, signature with lnd's `VerifyMessage`, rate limit per public key), and the challenge must be the one sent on this connection. A signed message copied from another connection therefore opens nothing, whatever the replay table remembers. The public key must belong to a registered user that is not blocked. Anything else closes the connection. Apart from the challenge, a pong and a closing frame, nothing is sent to a connection before it has authenticated.
- **One connection per wallet.** A new authenticated connection for the same public key replaces the old one, which is closed.
- **Limits.** An upgraded connection gives back its place among the HTTP server's 256 connections and takes one of Lightning Box's own: at most `lightningBox.maxConnections` authenticated (default 10,000) and at most 256 that have not authenticated yet. Of those 256, at most 4 may come from one client IP (the address the per-IP rate limit uses, taken from `X-Forwarded-For` behind a trusted proxy), so a few addresses cannot keep every place taken. A connection that cannot get one of those 256 places is refused before the upgrade; a connection that cannot get one of the `maxConnections` places after authentication (and is not replacing its own existing connection) is closed. The per-IP rate limit applies to the upgrade request. The time limit of an ordinary HTTP request does not apply to an upgraded connection.
- **Liveness.** Dunder sends a ping every 30 seconds and closes a connection from which nothing has arrived for 70 seconds. At most 32 messages wait to be written to one connection, and a write that does not complete within 10 seconds closes it.
- **Shutdown, pause, block and removal.** Shutdown and a pause close every connection, and shutdown waits for them. Blocking or removing a user closes that user's connection. The payers waiting on a closed connection get an LNURL error at once.
- **Transport security** is the reverse proxy's, as for the rest of the wallet API: the wallet connects with `wss://`.

Messages are JSON objects in text frames, with a `type` field. Unknown types, unknown fields and duplicate keys close the connection.

Dunder to the wallet:

| `type` | Fields | Meaning |
| --- | --- | --- |
| `challenge` | `challenge` | Sent once, first. |
| `ready` | `alias`, `address`, `balanceMsat` | Authentication succeeded. |
| `payRequest` | `id`, `address` | A payer asked for the payment terms (LNURL-pay step 1). |
| `invoiceRequest` | `id`, `address`, `amountMsat`, `comment`, `payerData` | A payer asked for an invoice (step 2). |
| `balance` | `balanceMsat` | The custodial balance changed. |

The wallet to Dunder:

| `type` | Fields | Meaning |
| --- | --- | --- |
| (signed request) | `message`, `signature`, `pubkey` | The answer to the challenge, in the signed-request format. Sent once, first. |
| `payResponse` | `id`, `minSendableMsat`, `maxSendableMsat`, `metadata`, `commentAllowed`, `payerData` | The terms. |
| `invoiceResponse` | `id`, `paymentRequest`, `successMessage` | The invoice. |
| `error` | `id`, `reason` | The wallet refuses; the payer gets an LNURL error. |

An `id` is a number Dunder chose for that connection. An answer is matched against the questions waiting on the connection it arrived on, so a wallet can only answer questions that were put to it. An answer with an unknown `id`, or of the wrong kind for its question, is dropped and logged.

## LNURL-pay

Two public `GET` endpoints. Both get the per-IP rate limit and the CORS headers of the wallet API, although the first is outside `/api/v1/`:

- `GET /.well-known/lnurlp/<name>`: the terms. `<name>` is an alias, or the 66-character public key of a registered wallet.
- `GET /api/v1/box/pay/<pay id>/<mode>?amount=<msat>&comment=<text>&payerdata=<json>`: the invoice. This is the `callback` of the terms.

The callback names the user by their pay id, 16 random bytes in hex made when the user registers and stored with the user, and carries the mode the terms were given in, `wallet` or `custodial`. A pay id is never given to a second user, whatever happens to row ids or aliases (a removed user's alias can be taken again, and a restored database can hand out row ids again). The second request is answered only for that user and in that mode: if the wallet answered the terms and has gone offline since, or Dunder answered them and the wallet has connected since, the payer gets an LNURL error and starts again. The two modes have different limits and different metadata, and an invoice made in the other mode would not match what the payer was told.

`amount` must be a positive decimal integer of at most 2^53 - 1 (the largest integer every JSON reader keeps exact); `comment` and `payerdata` are bounded in size. An unknown name or pay id, a blocked user, a paused Lightning Box and an offline wallet without the custodial inbox all give an LNURL error (`{"status":"ERROR","reason":…}`).

### Forwarding

If the wallet is connected, Dunder sends it the question and waits up to 20 seconds for the answer. At most 16 questions wait on one wallet at a time; a payer beyond that gets an error at once. A wallet that does not answer in time, answers with `error`, or disconnects gives the payer an LNURL error. There is no fall-back to the custodial inbox for a wallet that is connected.

The wallet's answer is checked before anything reaches the payer, because a payer trusts what Dunder's domain serves:

- `payResponse`: `1 <= minSendableMsat <= maxSendableMsat <= 2^53 - 1`; `metadata` is a string of at most 4 KiB that parses as a JSON array of two-string arrays with exactly one `text/plain` entry, as LUD-06 requires (the wallet writes it, because its invoice commits to it); `commentAllowed` is at most 1,000; `payerData`, if present, may ask for `name` and `identifier` only (LUD-18), each as `{"mandatory": true or false}`. Dunder adds `tag` and `callback` itself, and the callback always points at Dunder.
- `invoiceResponse`: `paymentRequest` is at most 4 KiB of lower-case letters and digits starting with `ln`; `successMessage`, if present, is 1 to 144 characters without control characters or bidirectional formatting characters (a payer's wallet shows it as coming from Dunder's domain) and becomes a LUD-09 `message` action. Other success actions (a URL, encrypted data) are not passed on. Dunder adds `routes: []`.
- `error`: `reason` is 1 to 144 characters, with the same characters refused.

Dunder does not decode the wallet's invoice or compare it with the request. LUD-06 has the payer's wallet check the amount (and, in most wallets, the description hash), and a wallet that answers with a wrong invoice can only lose its own payment or be paid a different amount than it asked for by a payer that does not check. Not decoding keeps a forwarded request free of lnd calls.

Forwarding keeps no record in the database. Counts since start-up (answered, refused by the wallet, timed out, wallet offline) are kept in memory for the dashboard.

### Custodial inbox

If the wallet is not connected and the custodial inbox is on, Dunder answers the terms itself: `minSendable` 1,000 msat, `maxSendable` the smaller of `custodial.maxPaymentSat` and the room left under the user's balance limit, a fixed metadata naming the address, `commentAllowed` 144. If less than 1,000 msat of room is left, the payer gets an error.

For the invoice request Dunder:

1. Checks the amount against the same limits and the comment's length.
2. Generates a preimage and stores a `box_payment` row in state `unpaid` with the payment hash, the amount, the comment and the expiry. The same transaction checks the limits below. The preimage is not stored.
3. Calls lnd `AddInvoice` with that preimage, the amount, the hash of the metadata as description hash, the expiry (`custodial.invoiceExpirySecs`, default 600), and the memo `lightning-box <the user's public key>`. With a description hash given, lnd keeps the memo in its own record of the invoice and does not put it in the payment request, so the payer never sees it. It is there so that lnd's record says which wallet an invoice was made for even when Dunder's database is lost or restored from a backup ("Restoring a backup").
4. Stores the payment request on the row and returns it. If Lightning Box is paused or the user is blocked at that moment, because an admin did so while lnd made the invoice, the invoice is stored (so that the worker expires and deletes it) and the payer gets an error instead of the invoice. What counts is the state when the invoice is stored: a pause that was also lifted again in that time, or a block followed by an unblock, does not hold the invoice back.

The row comes first so that a crash can leave a row without an invoice (it expires, nobody could pay it) but never an invoice that can be paid without a row. The expiry is counted from the moment the row is stored. The worker expires a row only if the row still is as the worker read it, with or without an invoice: a decision made before step 4 stored the invoice writes nothing, so a payer is never handed an invoice whose row has just been expired. And step 4 stores nothing on a row that is no longer `unpaid`; the payer then gets an error.

Limits checked in step 2. They decide whether a new invoice is made; they are not a ceiling on what can arrive, because lnd accepts a payment of more than the invoice amount and Dunder credits what it received.

- at most `custodial.maxUnpaidInvoicesPerUser` (default 20) payments in `unpaid` per user;
- what Dunder owes or may come to owe the user, plus this amount, stays within `custodial.maxBalanceSat`. That is: credited payments, minus withdrawals that are `paid`, plus the invoice amounts of the user's payments in `unpaid`, `settled` and `review`;
- what Dunder owes all users, plus this amount, stays within `custodial.maxTotalBalanceSat`. That is the same sum over all users, without the `unpaid` payments.

A withdrawal that is not yet `paid` does not make room, because it can still fail. An `unpaid` payment counts until lnd has shown that its invoice can no longer be paid, not until its expiry time, because lnd cancels an expired invoice a little after that time. Unpaid invoices are left out of the total over all users on purpose: the invoice request is public, and if they counted, a few requests could close the custodial inbox for everyone.

The invoice request is public and each one creates an invoice in lnd, so custodial invoice requests have a rate limit of their own per client IP, `custodial.invoicesPerIpPerMinute` (default 10), on top of the general one. lnd keeps cancelled invoices, and the LSP needs it to (see [deployment.md](deployment.md)), so Dunder deletes its own: when a payment becomes `expired` because lnd cancelled its invoice, Dunder asks lnd to delete that one invoice (`DeleteCanceledInvoice`, which refuses an invoice in any other state). The row is written first. If the deletion fails or Dunder stops before it, the `expired` row is the record that it is still to be done: the row is deleted after its 24 hours only once lnd has no invoice for it, and until then the worker comes back to it once an hour. That sweep stops starting on new rows after a second of each pass and gives each of its calls to lnd a second, so it does not hold up crediting.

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

One function advances a payment, as for a channel request: it reads the stored state and lnd's state and takes the next step, and it is safe to run at any time and any number of times. One worker runs it: at start-up, and every 5 seconds while any payment is `unpaid` or `settled` or a payment in `review` has a `pending` part. With no such payment it waits until a new row is stored, and wakes an hour after it last went through the old `expired` rows, to delete those whose time has come. A new row wakes a waiting worker and does not make a busy one run sooner: the invoice request is public, and it does not decide how often lnd is asked. A pass learns which invoices are still open from `ListInvoices` with `pending_only = true`, and looks up the rows that list no longer has one by one.

- lnd's invoice state is the truth. A payment becomes `settled` only when lnd reports its invoice settled.
- When it does, the parts are stored with the move to `settled`, in one transaction. The parts are the HTLCs lnd lists on the invoice in state `SETTLED`, as in the LSP: an invoice also lists the HTLCs of earlier attempts that were cancelled, and those are not parts of the payment.
- Each part is then looked up with `LookupHtlcResolution`, as in [design.md](design.md) under "Why wait for the payment to be final". When every part is final and was settled in the channel, the payment becomes `credited` with `credited_msat` equal to the sum of its parts. That is what arrived, which can be more than the invoice amount.
- If a part failed or was claimed on-chain, the payment goes to `review`. The worker keeps looking up the parts of a payment in `review` that are still `pending`. Once none is, an admin credits the payment with an amount between 0 and the sum of the parts that settled (`credit-payment`), recorded in `box_admin_action`. A part claimed on-chain brought in less than its amount (Dunder paid the fees of the force close and the claim) and a chain reorganisation could still undo the claim, so the admin checks the claim's depth and what it cost before choosing the amount; Dunder cannot verify either.
- The parts are recorded once, when Dunder first sees the invoice settled. lnd refuses a later payment to a settled invoice and sends it back, with one exception: an HTLC that carries the preimage itself (a keysend payment) can still be settled. Such a payment is not credited if it arrives after the parts were recorded.
- The row stores the invoice's lnd add index with the payment request, so the open invoices can be listed from the smallest one, as the LSP does. An invoice that has grown too large for Dunder to read (lnd keeps every HTLC ever sent to an invoice, and the read limit is 64 MiB) leaves its payment where it is and is logged; nothing is credited from an invoice Dunder cannot read.

`expired` rows are deleted after 24 hours, once lnd has no invoice for them; no other row of these tables can be deleted.

### Balance

A user's balance is

    the sum of credited_msat over their credited payments
    minus the sum of amount_msat over their withdrawals in reserved, sent, unknown or paid

It is always computed from those rows; no balance column exists that could drift from them. A withdrawal counts against the balance from the moment it is stored until it is `failed`: while its result is not known, the amount cannot be withdrawn a second time.

### Withdrawals

`POST /api/v1/box/withdraw` is a signed wallet request carrying a BOLT 11 invoice the wallet made (1 to 2,048 lower-case ASCII letters and digits). Dunder decodes it with lnd (`DecodePayReq`) and refuses it unless:

- its destination is the user's own public key: a balance can only be paid to the node it belongs to;
- it is an ordinary invoice: it has a payment address, no blinded path, is not an AMP invoice, and requires no feature unknown to lnd. For those, the destination lnd decodes is not where the money goes, the hash is not what lnd tracks the payment by, or lnd would refuse the payment before recording it;
- it has an amount, greater than zero and at most the balance (a part of the balance can be withdrawn);
- it expires no sooner than 2 minutes and no later than 24 hours from now;
- its final CLTV delta is at most 300 blocks. The wallet chooses it, and it decides how long the wallet can hold the payment without settling. lnd's own limit (`max-cltv-expiry`, 2016 blocks unless changed) must stay well above that, or lnd refuses the payment before recording it ([deployment.md](deployment.md));
- its payment hash has not been used for a withdrawal before, and lnd has no payment on record for it (`TrackPaymentV2` answers that it knows none). A payment lnd already has for that hash was not made for this withdrawal and must never be taken for it;
- the user has no other withdrawal in progress, and withdrawals are switched on and not paused.

The handler stores a `box_withdrawal` row in state `reserved`, wakes the payout worker and answers. It never pays. One worker owns every payout:

| State | Meaning |
| --- | --- |
| `reserved` | Stored. Nothing has been sent to lnd. |
| `sent` | Marked as sent just before the payment call. lnd may or may not have received it. |
| `unknown` | The call ended without a final answer from lnd. |
| `paid` | lnd reports the payment succeeded. |
| `failed` | lnd reported the payment failed for good, or nothing was ever sent to lnd, or an admin recorded that lnd has no such payment. The row says which. The amount is back in the balance. |

Allowed moves: `reserved` → `sent`, `failed`; `sent` → `paid`, `failed`, `unknown`; `unknown` → `paid`, `failed`. `paid` and `failed` are final.

A `failed` row records why, and each reason is allowed from certain states only:

| `failure` | Meaning | Allowed from |
| --- | --- | --- |
| `not_sent` | Nothing was sent to lnd for this withdrawal. | `reserved` |
| `lnd_failed` | lnd reported the payment's status as `FAILED`. lnd's failure reason is stored with it and must be one of lnd's own (`FAILURE_REASON_TIMEOUT`, `FAILURE_REASON_NO_ROUTE` and so on), never "none". | `sent`, `unknown` |
| `admin` | An admin recorded that lnd has no such payment. | `unknown`, with a `fail_withdrawal` action row |

So there is no way to write "failed" for a withdrawal that was sent without either lnd's final status or an admin's record, and the code that handles "lnd knows no such payment" has no reason it could give.

1. The worker takes `reserved` rows oldest first, each in its own task so that one slow wallet does not hold up the others, with at most 4 payment calls waiting for lnd's answer at once. A payment a wallet holds for longer than step 3 waits no longer takes one of the 4 places: its row is `unknown`, lnd still has the payment in flight, and step 5 follows it. That is on purpose. If such payments kept their places, four wallets holding their own payments could stop everyone else's withdrawals; what a held payment ties up is the amount of that wallet's own withdrawal.
2. It moves the row `reserved` → `sent`, unless the invoice now expires in less than 60 seconds, in which case the row becomes `failed`: nothing was sent. The database refuses the move to `sent` while withdrawals are paused, and the worker then moves the row to `failed` as well. If the write fails for another reason, it does not call lnd. This write is where a pause takes effect: a row already `sent` when a pause commits is still paid.
3. It calls `SendPaymentV2` with the stored invoice, `fee_limit_msat = 0`, `max_parts = 1`, `allow_self_payment = false`, a 60 second payment timeout and no in-flight updates, and waits up to 90 seconds for a final status. It sets nothing else: every extra field is one more reason for lnd to refuse the call before it records a payment, and such a refusal cannot be told apart from a lost call (step 6). For the same reason everything that can be checked on the invoice is checked when the withdrawal is accepted.
4. A final status on the stream decides: `SUCCEEDED` → `paid`, `FAILED` → `failed`. Anything else (a gRPC error of any kind, the 90 seconds passing, the stream ending) → `unknown`. Dunder does not read meaning into error text. A status counts, here and in step 5, only if the payment lnd reports is this withdrawal's: lnd reports the invoice and the amount of a payment with its status, and both must equal what the row stores. lnd knows a payment by its hash alone, and two different invoices can share a hash; a payment that does not match decides nothing: the row becomes or stays `unknown`, its amount still taken from the balance, and the mismatch is logged for a person to look at.
5. An `unknown` row, and a `sent` row with no call in flight (after a restart), is resolved with `TrackPaymentV2` for its payment hash: one row after the other, and the next round starts 10 seconds after the last ended. This runs beside step 1, not in turn with it, so a slow answer about an old payment never keeps a new withdrawal waiting. `TrackPaymentV2` is a stream: Dunder asks for in-flight updates so that lnd sends the current status at once, reads that one message within the lnd call timeout and closes the stream, so a payment that is being held never keeps the worker from the next row. `SUCCEEDED` → `paid`; `FAILED` → `failed`; `INITIATED` or `IN_FLIGHT` → wait. A wallet can hold a payment for a long time without settling it; that only keeps its own withdrawal waiting.
6. If lnd answers that it knows no such payment (the gRPC status `NOT_FOUND`, not a reading of the error text), the row becomes or stays `unknown`. It never becomes `failed` on that answer. Dunder does not release the amount by itself, because that answer is not proof: lnd checks an invoice's expiry before it records the payment, so a call that is still being processed can be missing from lnd's records for a moment, and a payment that succeeded is missing for good if someone deleted lnd's payment history. Once the invoice's expiry plus 10 minutes has passed, the row is shown to an admin, who can record it as `failed` (`fail-withdrawal`). Dunder allows that only while lnd still answers that it knows no such payment. Two things Dunder cannot check are the admin's part. The admin API refuses the action unless the request states both, and stores them with the action row; the dashboard asks for each separately: that lnd's payment history was not deleted or replaced since the withdrawal was made, and that lnd has been restarted since the row became `unknown`. The row stores when that was, and the dashboard shows it beside the two questions. The restart is what proves the original call is gone: a call lnd had received but not yet recorded ends when lnd stops, and after it no payment for an expired invoice can begin.
7. At start-up, before anything else, every `reserved` row becomes `failed`. The process that stored it is gone, and nothing was sent for it.

`SendPaymentV2` is called at most once for a withdrawal. Even if it were called again, lnd refuses a second payment for a payment hash that has succeeded or is in flight, and a payment hash is accepted for one withdrawal only.

**One part.** With `max_parts = 1` the payment is one HTLC for the full amount: it arrives whole or not at all, so `SUCCEEDED` always means the whole amount was paid.

**No routing fee.** With a fee limit of zero lnd only uses a route that costs nothing. In practice that is the direct channel between Dunder and the wallet; a longer route made of channels that charge nothing is also possible and costs Dunder the same. So a payout costs Dunder exactly the amount taken from the balance. A wallet whose channel with Dunder cannot carry the amount (closed, or no room on the wallet's side) gets `failed` and tries again, with a smaller amount or after getting a channel.

**lnd's payment history is part of the record.** Dunder relies on lnd to say what became of a payout whose answer was lost, and the procedure for a restored backup relies on lnd to say what was paid out after the backup was taken. Payment history must not be deleted on this node (`lncli deletepayments`) for as long as the custodial inbox is in use, also not for withdrawals that are `paid`: a payout that is deleted from lnd and missing from a restored database is in no record at all, and would be paid a second time.

**Only Dunder pays a withdrawal's invoice.** lnd knows a payment by its hash, not by who asked for it. If someone paid a wallet's withdrawal invoice by hand from the same node in the seconds between Dunder accepting it and sending it, Dunder's own call would be refused and Dunder would record the other payment's result. The invoice and the amount are the same (step 4 checks that), so the wallet would have been paid the amount once and its balance reduced once: no money is lost, but the hand-made payment would have served as the withdrawal. An operator who pays a user by hand asks for an invoice made for that purpose. If the hand-made payment was for a different invoice with the same hash, step 4 leaves the withdrawal `unknown` for good: lnd has a payment for the hash, so an admin cannot fail it, the amount stays taken from the balance and the user cannot withdraw again. Dunder has no action for that state; it is settled with the user outside Dunder.

The wallet learns the result from its own node, which receives the payment, and from `POST /api/v1/box/status`.

### What the database enforces

- A user's alias and public key are unique and cannot change; a user with a payment or withdrawal row cannot be deleted, nor replaced by another row under the same id; a user's pay id is unique and cannot change.
- The allowed moves for payments and withdrawals. A payment's user, hash, amount, comment and expiry, and a withdrawal's user, hash, invoice, amount and expiry, cannot change.
- A payment part can only be recorded for a `settled` payment, starts `pending`, and only moves to `settled` or `failed`. A part is known by its channel id and HTLC index, each stored in one spelling only, so the same HTLC cannot be recorded twice.
- `settled` → `credited` requires that no part is `pending`, every part is `settled` in the channel, and `credited_msat` equals their sum. `review` → `credited` requires that no part is `pending` and a matching `credit_payment` row in `box_admin_action` whose amount is between 0 and the sum of the settled parts.
- `credited_msat` is set only on a `credited` row and never changes.
- A withdrawal starts as `reserved`, only while `box_setting.withdrawals_paused = 0`, for an amount greater than zero and at most the user's balance at that moment. It moves to `sent` only while `withdrawals_paused = 0`. A `failed` withdrawal has a `failure` reason, which must be one allowed from the state it left: `not_sent` from `reserved` only, `lnd_failed` from `sent` or `unknown` only and only with one of lnd's failure reasons stored beside it, `admin` from `unknown` only and only with a matching `fail_withdrawal` row in `box_admin_action`, which can itself only be written for an `unknown` withdrawal whose invoice has been expired for 10 minutes.
- `box_admin_action` rows cannot be changed or deleted. Each copies the acting admin's public key and name as text (and for user actions, the user's public key and alias as text), as `admin_action` does, and a table-level `CHECK` enforces which columns each action kind must and must not carry.
- A user has at most one withdrawal in `reserved`, `sent` or `unknown`. A payment hash appears on at most one withdrawal and on at most one payment.
- Only `expired` payments can be deleted; withdrawals never.

### What an admin can do

- Pause and resume Lightning Box, and withdrawals.
- Block, unblock and remove users.
- Credit a payment in `review`, once none of its parts is pending.
- Record as `failed` a withdrawal that lnd has no payment for, once its invoice has been expired for 10 minutes, stating in the request that lnd was restarted since and that its payment history is intact.

The last two change what Dunder owes, so each needs a note saying why, as the LSP's refund does; the database refuses the action row without one. On the others the note is optional.

An admin can never mark a withdrawal `paid`, and cannot fail one that lnd has a payment for: lnd's record decides those, and the worker reads it. All Lightning Box admin routes are documented in [admin-api.md](admin-api.md#lightning-box).

## lnd permissions

Forwarding needs nothing beyond what Dunder already uses. The custodial inbox adds `AddInvoice` and `DeleteCanceledInvoice` (receiving), and `DecodePayReq`, `SendPaymentV2` and `TrackPaymentV2` (withdrawing), kept in a second permissions file (`deploy/lnd-macaroon-permissions-custodial.txt`) so that a Dunder without the custodial inbox still runs on a macaroon that cannot send a payment. Each milestone adds the permissions it uses to that file, and its end-to-end tests run on a macaroon baked from the two files. An operator who switches `custodial.enabled` off keeps the second file's permissions for as long as any balance or withdrawal is left. `SendCustomMessage` and `SubscribeCustomMessages`, which the original needed, are not used.

The read-only custodial audit command (`dunder box audit`) has its own permissions file, `deploy/lnd-macaroon-permissions-audit.txt` (`GetInfo`, `ListInvoices`, `ListPayments`, `LookupHtlcResolution`). Bake an audit macaroon on demand and pass it with `--macaroon`; never give `ListPayments` to the running Dunder process.

## Known limits

- **A user can move Dunder's liquidity for free.** Someone who pays their own address while their wallet is offline, then withdraws, has moved the amount from Dunder's other channels into the channel with their wallet at no cost. The limits bound the invoice amounts, not what is paid: lnd accepts more than an invoice asks for, so someone who overpays their own invoice moves more.
- **The balance limits are limits on new invoices.** A balance can end up above `custodial.maxBalanceSat`, and the total above `custodial.maxTotalBalanceSat`, by an overpayment or by several invoices being paid at once.
- **An invoice lnd creates after Dunder gave up on it has no row.** If lnd answers `AddInvoice` so late that the call timed out and the row has since expired (the expiry plus the lnd call timeout and 5 seconds), lnd can still create the invoice. No payer was given it: the request ended with an error. Someone who reads it from lnd and pays it pays Dunder's node, and Dunder credits nobody; the memo names the wallet it was meant for.
- **Anyone can keep one user's custodial inbox full.** The invoice request is public, so someone who keeps a user's unpaid invoices at the limit stops others from paying that user while their wallet is offline. Forwarding to a connected wallet is not affected.
- **A wallet that is connected but slow costs the payer 20 seconds**, and gets no custodial fall-back.
- **A wallet that connects or disconnects between a payer's two requests** makes that payer start again.
- **Whether an alias exists is public.** LNURL-pay and registration both reveal it.
- **A balance is paid only to the user's own node over a route without fees, in one part.** In practice that means a channel between Dunder and the wallet that can carry the whole amount; a user without one can withdraw less, or waits until there is one.
- **A withdrawal whose payment lnd has no record of waits for an admin**, and for a restart of lnd. That happens when Dunder crashes or loses its connection to lnd in the moment between marking the withdrawal as sent and lnd recording the payment, and also when lnd refuses the call before recording anything. An ordinary shutdown is made unlikely to cause it: a payment call that is waiting for lnd's answer is given three more seconds, which is ample for lnd to record the payment, and a payment that has not ended by then is followed after the next start. Dunder checks what it can before accepting a withdrawal so that lnd has no reason to refuse.

## Restoring a backup

An old copy of the database is as dangerous here as for the LSP ("What restoring an old backup means" in [deployment.md](deployment.md)), and for the same reason: Dunder's record goes back in time while lnd's does not.

- A balance withdrawn after the backup is in the restored database again, with no record of the withdrawal. A new invoice has a new payment hash, so nothing in lnd stops it being paid a second time.
- Payments credited after the backup are missing, and so are users registered after it.
- The runtime pause switches are stored in the database, so a restore can turn them off.

So a restored database must never pay out again. Before starting Dunder on one:

1. Stop every Dunder that uses this lnd, the one that ran on the lost or older database included, make sure it cannot start again, and then restart lnd. A payout Dunder asked for in its last moments can be in lnd without being in lnd's list of payments yet. The restart ends such a call; after it, every payout lnd made or is still making is in the list. Reading the list before that can miss one, which is then paid a second time by hand.
2. Keep an untouched copy of the restored file (`sqlite3 restored.db ".backup copy.db"`). At start-up Dunder marks `reserved` withdrawals as `failed`, although lnd may have paid one of them after the backup was taken, and the copy shows what the backup really held.
3. In the config file set `"withdrawalsEnabled": false` and `"enabled": false` under `lightningBox.custodial` (and `"openingEnabled": false` under `channel`, for the LSP), and leave them off for as long as that database is in use. Dunder then accepts no withdrawal, sends none and takes no new custodial payment. It still credits payments whose invoices the restored database knows.

What each user is really owed has to be worked out from lnd and not from the restored database, which lacks everything that happened after the backup. Rather than paging through `lncli listinvoices` and `lncli listpayments` by hand, run the read-only audit command against the untouched copy with an audit macaroon baked from `deploy/lnd-macaroon-permissions-audit.txt`:

```sh
dunder --config /etc/dunder/config.json box audit \
  --database /path/to/copy.db \
  --macaroon /path/to/audit.macaroon
```

The command writes nothing to the database or to lnd, and fails rather than printing a partial report if lnd cannot be read to the end. It is also safe to run while Dunder is running on the same lnd (numbers can move while it runs); after a restore, run it only after step 1 above (every Dunder stopped and lnd restarted).

- **Received:** the command pages through every invoice in lnd (`ListInvoices`), matches custodial invoices by their exact memo `lightning-box <66-lower-hex-pubkey>` (always by public key, never by alias, because a user registered after the backup is missing from the restored database and another wallet could have taken that alias since), and looks up `LookupHtlcResolution` for every settled HTLC part. Each part is bucketed into settled off-chain and final, not yet final, or on-chain / lost (needing a person).
- **Paid out:** the command pages through every payment in lnd (`ListPayments` with incomplete payments included) and groups succeeded and in-flight payments to each wallet's public key, matching withdrawals in the untouched copy by payment hash.
- **What it prints and exits with:** per-wallet totals (received final, not yet final, needing review, paid out, in flight, owed by lnd = received final minus paid out, database balance, and difference) plus every payment hash that does not match. Exit code `0` means nothing needs a person; `2` means something does; `1` means an error.
- **When the totals are not final:** lnd settles a custodial invoice by itself, also with Dunder stopped, so one that lnd still holds as open or accepted can be paid after the report was printed. Each is listed and makes the exit code `2`; nothing is settled while one is listed. With the custodial inbox off no new one is made and lnd cancels each at its expiry, so the audit is run again after `invoiceExpirySecs`.
- **What it cannot judge:** a payment to a wallet's public key with no withdrawal row is reported, not judged (it may be a withdrawal made after the backup, or a manual payment such as an LSP refund); a payment that is not failed, that no withdrawal row knows and whose destination cannot be read from its routes (not yet tried, or sent over a blinded path, whose last key names no node) is listed and counted for no wallet; on-chain or lost parts need the same manual judgement as a payment in `review`; non-final received parts and in-flight payments must reach a final state before paying anything to that wallet. This only works on a node whose payment history was never deleted ("Withdrawals"); if it was, lnd's list cannot show what was paid out, and nothing is paid from it without another record of the payouts.

The untouched copy is a cross-check for the time before the backup. Dunder has no action that records a payment or a withdrawal made outside its own record, so a difference cannot be corrected in the restored database. The operator settles what is owed by hand and starts again with a new database, as for the LSP. The settlement itself must leave a record, or a later recovery shows the same amounts as owed again: a payment from this lnd node to an ordinary invoice of the user's own wallet (its destination the wallet's public key, no blinded path) ends at the wallet's public key and is counted as paid out by every later audit; anything settled another way is written down (hash or transaction id, public key, amount) and kept with the backups. See [deployment.md](deployment.md#restoring-a-backup-with-the-lightning-box-custodial-inbox) for the full operational steps and [deployment.md](deployment.md#cutover-from-the-original-lightning-box) for cutover notes from the original `lightning-box`.
