# Design

This describes how the Rust version of Dunder works and how it differs from the original, [hsjoberg/dunder-lsp](https://github.com/hsjoberg/dunder-lsp). It records what has been decided and what is still open.

## Products

Dunder sells channels in two ways. Both use the same flow; a request has a `kind` that decides the invoice amount, the channel size and how much is pushed to the wallet.

| | A: receive on demand | B: buy a channel |
| --- | --- | --- |
| Who pays the invoice | Someone paying the wallet user | The wallet user, from another wallet |
| Invoice amount | What the user wants to receive | The fee only |
| Channel size | Maximum payment + 10,000 sat | Chosen by the user, within configured limits |
| Pushed to the wallet | Amount minus fee | Nothing |
| If the open fails after settling | Dunder owes the amount minus fee | Dunder owes a channel, or a refund of the fee |

A is what the original Dunder does. B is new.

## Flow

1. The wallet sends a signed request: `/register` for A, `/purchase` for B.
2. Dunder checks the request (signature, limits, on-chain fee ceiling, wallet connected, enough on-chain balance), fixes the fee, channel size and pushed amount, and stores them.
3. Dunder creates a hold invoice on its own node and returns it. Dunder generates the preimage.
4. The wallet shows the invoice to the payer.
5. The payment arrives and lnd holds it. Dunder runs the checks from step 2 again.
6. If a check fails, Dunder cancels the invoice. The payer gets their money back and nothing is owed.
7. If the checks pass, Dunder records the decision and settles the invoice.
8. Dunder waits until lnd reports every part of the payment as final, then opens the channel.

### Why settle before opening

Settling first means Dunder is never out of pocket: it only opens a channel after it has been paid. The cost is that the wallet user trusts Dunder between the settle and the channel open. That trust already exists in the original version.

The other order (open, then settle) would put Dunder's money at risk: if the settle failed after the channel was open, the pushed amount would be gone.

### Why wait for the payment to be final

A settled invoice is not yet money in hand. lnd reports an invoice as settled as soon as it has sent the preimage to the channel peer the payment came through. Until that peer acknowledges, the payment can still be taken back in part: if the peer stalls, lnd claims the payment on-chain, but parts too small to have their own on-chain output are lost.

A payer who is also Dunder's channel peer could use this. They send the payment as many tiny parts, let Dunder settle, stall, and keep the pushed amount while Dunder collects nothing.

So Dunder opens the channel only after lnd reports every part of the payment as finally settled. It asks lnd with `LookupHtlcResolution` for each part listed on the invoice. This needs `store-final-htlc-resolutions=true` in `lnd.conf`; Dunder checks for it at startup. For an honest payment this adds well under a second.

If a part ends up final but not settled, Dunder received less than the invoice amount. The request goes to `review` and nothing is paid out until an admin decides.

A part that lnd claimed on-chain also sends the request to `review`. lnd records such a part as settled when the claim confirms, and a chain reorganisation could still replace the claim with the payer's timeout. Dunder also paid the on-chain fees of the force close and the claim, so it received less than the part's amount. This only happens after a force close with the payer's side, so an admin checks the claim's depth and returns the request to `settled`. Dunder keeps looking up the pending parts of a request in `review`, so the stored parts show how each one ended.

If the channel open fails after settling, Dunder owes the user. The debt is stored and paid out by the single background channel-opening worker (which notices reconnecting wallets on its poll timer, is woken immediately when a payment becomes final or the wallet calls `/api/v1/claim`, and reconciles unknown outcomes before retrying).

## Request lifecycle

Every request has one state.

| State | Meaning | Does Dunder owe anything? |
| --- | --- | --- |
| `registered` | The request is stored. Its hold invoice normally exists; if creating it failed or was interrupted, lnd may not have it. Not paid. | No |
| `settling` | The checks passed and the decision to settle is stored. The settle call may or may not have reached lnd. | Not known until lnd is asked |
| `settled` | lnd reports the invoice settled. Waiting for the payment to become final, then for the channel to open. | Yes |
| `opened` | The channel exists and its channel point is stored. | No |
| `cancelled` | lnd reports the invoice cancelled (a check failed, it expired, or it was never paid), or lnd has no invoice for a `registered` request once its expiry plus the lnd call timeout and a 5 second margin has passed. | No |
| `review` | The payment was settled but a part did not arrive, or a part was claimed on-chain. An admin decides. | Held |
| `refunded` | An admin recorded that the money was returned by hand (B from `settled`; either product from `review`). | No |

Allowed moves between states:

- `registered` → `settling`, `cancelled`
- `settling` → `settled`, `cancelled`
- `settled` → `opened`, `review`, and `refunded` (B only)
- `review` → `settled`, `refunded` (both products)
- `opened`, `cancelled`, `refunded`: final

Rules that every change to this code must keep:

1. **lnd's invoice state is the truth.** A request becomes `settled` only when lnd reports the invoice settled, and `cancelled` only when lnd reports it cancelled. Dunder never infers either from its own actions or from an error. The one exception is a `registered` request whose invoice creation failed or was interrupted (see rule 3): if lnd has no invoice for a `registered` request once its expiry plus the lnd call timeout and a 5 second margin has passed, the request is `cancelled`. By then lnd would have the invoice if it had been created, and an invoice lnd does not have cannot be paid. A second exception is a `registered` request whose invoice has grown too large to read (an invoice keeps every HTLC ever sent to it, so whoever holds it can grow it): Dunder cancels the invoice unseen and records `cancelled` when lnd confirms the cancel, which lnd does only for an invoice that is not settled. Dunder settles only an invoice small enough (1 MiB) that it can be read back afterwards. One way to grow a settled invoice remains: lnd lets anyone who knows the preimage, which is the payer and every node on the payment's route once the invoice is settled, pay it again, and stores each such payment on the invoice. Each one must pay at least the full invoice amount and is settled to Dunder, and it would take thousands of them before Dunder records the settlement (normally about a second later; longer if lnd is slow or Dunder is stopped). The request would then stay `settling` for an admin to resolve; Dunder would have lost nothing.
2. **One function advances a request.** It reads the stored state and lnd's state and takes the next step. It is safe to call at any time and any number of times: at startup and on a one-second poll, processing active requests one at a time. A pass learns open and accepted invoice states in bulk from `ListInvoices` with `pending_only = true` starting from the smallest active lnd add index, and looks up rows absent from that list (or every row, if the list call fails) one by one with `LookupInvoice`. There is no invoice subscription and no separate recovery code. Only one Dunder process may use a database: it holds a lock on `<database>.lock` (named after the file's real path, so a symlink reaches the same lock) while it runs, and a second one refuses to start.
3. **Store first, then act.** The request row is stored before the invoice is created. The decision to settle is stored before the settle call. The open attempt is stored, and marked as sent, before the open call. A stored decision to settle is not carried out blindly later: before every settle call, including a retry after a restart, the payment must still be held in full and every part must still have enough blocks left. Otherwise the invoice is cancelled.
4. **The terms are fixed at registration.** Fee, channel size and pushed amount are stored with the request and never recomputed. Paying more than the invoice amount does not raise the pushed amount.
5. **A channel is opened only for a `settled` request whose payment is final,** and at most once per request.
6. **One open at a time per wallet.**
7. **While an open is in flight for a request, its state can only change to `opened`.**
8. **A refund is recorded first and paid second, so a late channel open cannot follow a refund.**

### Open attempts

Each try at opening a channel is stored as an open attempt, tied to its request's wallet, channel size and pushed amount.

| State | Meaning |
| --- | --- |
| `reserved` | Stored. The open call has not been sent to lnd. |
| `sent` | Marked as sent just before the open call. lnd may or may not have received it. |
| `unknown` | The call failed or timed out, and lnd has not yet shown what happened. |
| `opened` | The channel exists and its channel point is stored. |
| `cancelled` | Dunder has confirmed with lnd that no channel was or will be opened. |

Allowed moves:

- `reserved` → `sent`, `cancelled`
- `sent` → `opened`, `unknown`, `cancelled`
- `unknown` → `opened`, `cancelled`
- `opened`, `cancelled`: final

An attempt can only be created for a `settled` request. A request has at most one attempt that is not `cancelled`, so a new attempt is possible only after the previous one is confirmed dead.

### What the database enforces

The rules above are checked in Rust and again by the database, so a bug in one place cannot write a wrong record:

- The allowed moves for requests and for open attempts.
- An attempt can only be created for a `settled` request that has at least one recorded payment part (`request_htlc`) and no `pending` part, starts as `reserved`, and cannot be modified once `opened` or `cancelled`.
- One attempt per request that is not `cancelled`, and one active attempt per wallet.
- A wallet has at most one request in `settling`, `settled` or `review`.
- Every request has a positive invoice amount (`invoice_amount_msat > 0`), and the fee/push split is exact: `push_sat = 0` and `fee_msat = invoice_amount_msat` for `purchase`; `push_sat > 0` and `fee_msat = invoice_amount_msat - push_sat * 1000` for `receive`.
- A request's terms, and an attempt's request and terms, cannot change after they are stored.
- The created invoice, its lnd add index (stored together with the invoice and strictly positive), the paid amount, and the channel point cannot change once recorded. The invoice cannot be blank, and a channel point is stored only on an `opened` row.
- A payment part (`request_htlc`) can only be recorded for a `settled` request, starts in `pending`, keeps its request, channel, HTLC index, amount and expiry, and its resolution only moves from `pending` to `settled` or `failed`. Whether lnd resolved it in the channel or on-chain is stored with the resolution.
- A request becomes `opened` only if it has an `opened` attempt with the same channel point.
- Request, payment-part and open-attempt rows cannot be deleted.

At startup Dunder compares the database's tables, indexes and triggers with what its migrations create and refuses to run on any difference. Until the first release the initial migration is edited in place, so a database from an earlier development build has to be replaced.

The paid amount stored on a request is the sum of the settled parts stored with it, not lnd's own total, which can include parts of earlier attempts that were cancelled. A request is not recorded as `settled` unless those parts cover the invoice amount. If a part later fails to arrive, the shortfall is read from the stored parts, not from that amount.

### Checks while the payment is held

All must pass, or the invoice is cancelled and the payer refunded:

- Channel opening (`channel.openingEnabled`) and the product (A or B) are switched on.
- The wallet is connected to Dunder's node.
- The current on-chain fee estimate is within the configured ceilings.
- The on-chain balance of lnd's `default` account, minus lnd's anchor reserve and minus what is already committed to other unopened requests (`settling`, `settled`, or `review`, each budgeting its channel size, the configured on-chain fee ceiling, and lnd's 10,000 sat per-channel anchor reserve), covers this channel, its estimated fee, and another 10,000 sat anchor reserve.
- The wallet has no other request that is paid but not yet opened, and no pending channel with Dunder.
- Every part of the payment has enough blocks left before it expires for lnd to claim it on-chain if needed.

A payment that has been held longer than a configured time (`invoice.maxHoldSecs`) without a decision to settle is cancelled, whether the checks could not be completed (lnd is unreachable, for example) or Dunder was not running. The time counts from when lnd accepted the last part, which is when the payment became complete; lnd's own wait for the parts of a multi-part payment (up to two minutes) comes before it.

Dunder absorbs any rise in the on-chain fee between registration and payment. The rise is bounded by the fee ceiling and the invoice's 10 minute expiry.

## Channel opening

One background worker owns all channel opens. It is the only code in Dunder that calls `OpenChannelSync` and the only code that changes a `channel_open_attempt` row. HTTP handlers never open a channel: `POST /api/v1/claim` only reads stored state, wakes the worker, and reports what is owed.

On startup the worker runs a reconcile pass before attempting any new open. On each pass it:

1. **Reconciles every active attempt** (`reserved`, `sent`, `unknown`), even when `channel.openingEnabled` is `false`.
2. **Opens channels for openable requests**, oldest first, at most one active attempt per wallet and at most 4 `OpenChannelSync` calls in flight at once (each in its own spawned task so a slow peer does not stall other wallets). When there are no active attempts and no openable requests, the worker makes no lnd calls.

A request is openable only when it is in `settled`, has at least one stored `request_htlc` row, has no `pending` part, and has no attempt in `reserved`, `sent`, `unknown`, or `opened`. Both the worker query and a database insert trigger enforce this.

### Guards before reserving

All guards must pass in order; a failed guard creates no attempt and is retried on a later pass (logged once per request per reason while it lasts). A request held back by one of the guards that ask lnd (4 to 6, or a failed baseline) is not asked about again for 10 seconds:

1. **`channel.openingEnabled` is true.** When `false`, new registrations are also refused and held payments are cancelled; already-settled requests wait, while reconciliation of existing attempts still runs.
2. **No per-wallet backoff in force.** Backoff is computed solely from stored attempts: count the wallet's sent-then-cancelled attempts (`state = 'cancelled'` and `failure_kind IS NOT NULL`) with `updated_at` within the last 24 hours. With `n >= 1`, no new attempt is allowed before `latest updated_at + min(5 min * 2^(n - 1), 6 h)`.
3. **Wallet is connected as a peer.** `ListPeers` is read at most once per pass and only when a request needs it. There is no peer-event subscription: the worker's 1-second poll timer notices when a wallet reconnects, and the backoff rate-limits retries.
4. **No pending-open channel with this peer and no active attempt for the wallet.**
5. **Fresh on-chain fee estimate within configured ceilings.** `EstimateFee` is called for the channel's `capacity_sat` (`target_conf = 1`). It must pass `maxFeeSat`, `maxFeeRateSatPerVbyte`, and have a rate of at least `1 sat/vB`. **That exact checked `sat_per_vbyte` is passed to `OpenChannelSync`** (`target_conf = 0`), so a fee spike between the estimate and the open cannot exceed the ceiling.
6. **Conservative balance check.** Confirmed balance of lnd's `default` account minus lnd's anchor reserve covers this channel's `capacity_sat`, its estimated fee, and a 10,000 sat anchor reserve, plus for every other active attempt (`reserved`, `sent`, `unknown`) its `capacity_sat`, the configured `maxFeeSat`, and 10,000 sat.

### Reserve, send, and record result

1. Capture the peer's channel baseline from lnd (`PendingChannels`, `ListChannels` including private/inactive, `ClosedChannels`) as two sorted JSON arrays of `txid:index`: open + pending-open, and waiting-close + force-closing + closed. If any call fails or any channel lacks a channel point, stop with nothing stored.
2. Insert a `reserved` attempt with a random 16-byte hex id, the request's stored `capacity_sat` and `push_sat`, configured `zeroConf` and `taproot`, and the baselines.
3. Move the attempt `reserved -> sent`. If this fails, do not call lnd; the next reconcile pass cancels the unsent reservation.
4. Spawn `OpenChannelSync` with a 120-second client deadline (independent of `lnd.callTimeoutSecs`), reading all amounts and flags from the stored attempt row: `private = true`, `min_confs = 1`, `spend_unconfirmed = false`, the checked `sat_per_vbyte`, `memo = "dunder-payout:<attempt id>"`, `SIMPLE_TAPROOT` when `taproot` else `ANCHORS`, and `zero_conf` as configured.
5. Record the outcome:
   - `OK` with a usable channel point (`funding_txid_str`, or 32-byte `funding_txid_bytes` reversed to display order, plus `output_index`): in one database transaction set the attempt `opened` with `channel_point` and move the request `settled -> opened`.
   - lnd itself answered that the open failed: the gRPC status was read from lnd's response (not made by the gRPC client from a broken connection or another local failure) and its code is one lnd's handler uses for a failed open, `UNKNOWN` (2), `INVALID_ARGUMENT` (3) or `FAILED_PRECONDITION` (9). Attempt `sent -> unknown` with `failure_kind = 'rejected'` and bounded error text.
   - Anything else (any other code, a status made by the client, the client deadline, a missing or unusable channel point, or the task ending without a result): attempt `sent -> unknown` with `failure_kind = 'ambiguous'`. lnd does not stop a funding flow when the client goes away, so after any of these the channel may still open.
   - An attempt never moves directly from `sent` to `cancelled`, and `OpenChannelSync` is never called a second time for the same attempt.

On shutdown, in-flight open tasks are dropped; their rows stay `sent` and are reconciled on the next start.

### Reconciliation and manual resolution

- `reserved` with no call in flight -> `cancelled` (`failure_kind` stays `NULL`, so pre-send cancellations do not trigger backoff).
- `sent` with a call in flight in this process -> leave it.
- `sent` with no call in flight -> `unknown` (`ambiguous`).
- `unknown` (re-checked at least every 10 seconds, and immediately on first sighting or when the release delay elapses): read the peer's channels again (same three calls). If any call fails, leave it `unknown` and retry later.
  - Exactly one distinct open or pending-open channel carries `dunder-payout:<attempt id>` -> finalize attempt and request as `opened` in one transaction. (lnd persists `memo` on open and pending-open channels in `channeldb`, surviving lnd restarts; `ClosedChannels` does not return `memo`.)
  - More than one distinct channel carries it -> log an error and leave `unknown`.
  - None carries it -> cancel (`unknown -> cancelled`, preserving `failure_kind` for backoff) **only** when every one of these holds:
    1. The release delay since entering `unknown` has elapsed: **60 seconds** for `rejected`, or **30 minutes** for `ambiguous` (longer than lnd v0.21's funding-flow timeout: 10-minute `DefaultReservationTimeout` swept every 1 minute across up to two peer waits, ~22 minutes worst case).
    2. Both stored baselines parse cleanly.
    3. No peer channel in any list lacks a channel point, and no closing channel carries this attempt's memo.
    4. Every open or pending-open channel point with the peer is in the open baseline.
    5. Every waiting-close, force-closing, or closed channel point with the peer is in the closed baseline or the open baseline.
  - If any evidence check fails (for example, an unrelated channel was opened or a channel opened by Dunder closed before reconciliation saw it), the attempt stays `unknown` and is logged once per reason: **a human operator must inspect lnd and resolve it**.

### `POST /api/v1/claim`

A signed wallet endpoint (same signature, domain, timestamp, nonce, and rate-limit checks as `check-status`). It makes no lnd call beyond `VerifyMessage` and never opens a channel itself. It reads the wallet's `settled` request (if any), wakes the channel worker when the request is ready to open or already opening, and returns what is owed along with its status (`waitingForFinalPayment`, `opening`, `retryAfter` with `retryAtUnix`, or `paused`).

### Startup feature verification

If `channel.zeroConf` is enabled, Dunder verifies at startup that `GetInfo.features` advertises both `zero-conf` (bits 50/51) and `option-scid-alias` (bits 46/47). If `channel.taproot` is enabled, it verifies `simple-taproot-chans` staging bits (180/181); otherwise it verifies `anchors-zero-fee-htlc-tx` (bits 22/23). Dunder refuses to start with a clear error naming the needed lnd flags if a required feature is absent.

## Consequences for the wallet

- The invoice names Dunder's node as the payee, not the wallet's node.
- The wallet never sees an incoming Lightning payment. The money appears as its starting balance in the new channel. This is the same as in the original.
- The wallet API changes, so Blixt Wallet needs a matching update before cutover.

## What goes away

The original settled payments through lnd's HTLC interceptor, with a preimage supplied by the wallet. lnd did not know about these payments, so Dunder had to do lnd's job for them. With a hold invoice lnd does that work itself, and the following is not ported:

- Collecting the parts of a multi-part payment and timing them out.
- Checking each HTLC's amount, expiry and dust limit.
- The event stream that tracked each HTLC's outcome, and the code that recovered missed events. Dunder now asks lnd for the outcome of the parts listed on the invoice.
- Force-closing a channel and bumping its fee when a payer stalls a settled payment.

Each of these is an assumption about lnd's behaviour with hold invoices and is confirmed by an end-to-end test before the old logic is dropped.

Dunder's lnd macaroon also gets smaller: `CloseChannel` and `BumpForceCloseFee` are no longer needed.

## What is kept

- **Channel-open safety.** The open is reserved in the database, marked as sent, then sent to lnd. Each channel carries a memo naming its attempt. An open whose result is unknown is never retried blind: Dunder looks for the memo and compares the peer's channels against a baseline taken before the open, and only releases the attempt after lnd's own funding timeout has passed.
- **Guards before an open.** Kill switch, on-chain fee ceiling, on-chain balance minus lnd's anchor reserve, no other pending channel to the same peer, backoff after failures, one active attempt per wallet.
- **Signed wallet requests.** The signed message covers the endpoint, Dunder's domain, a timestamp (accepted within 30 seconds) and a nonce. Each signed message is accepted once per run of Dunder: the table of used messages lives in memory. To cover a restart, a message dated before the second in which Dunder started is refused, so a wallet whose clock runs behind is refused for that many seconds after a restart and has to try again. Three cases are left. A message used in the same second as the restart, just before it, could be used once more just after it. A message dated in the future (a wallet clock that runs ahead), used in the seconds before a restart, could be used once more after it. So could a message used before a restart if Dunder's clock is set back soon after it. In each, the result is one more unpaid request for the same wallet, bounded by the unpaid-request cap.
- **Rate limits.** Per wallet pubkey, per client IP (behind a trusted proxy), and a cap on unpaid requests per wallet.
- **Admin dashboard.** Login with LNURL-auth, lists of requests and open attempts, a warning for owed payouts.

## Decisions

| Topic | Decision |
| --- | --- |
| Receiving payments | Hold invoice, created by Dunder. No interceptor for payments. |
| Order of operations | Check while held, record, settle, then open. Cancel if a check fails. |
| Preimage | Generated by Dunder. |
| When to open | Only after lnd reports every part of the payment as finally settled. |
| Overpayment | The pushed amount is fixed at registration. Anything paid above the invoice amount is not pushed. |
| Pricing for B | On-chain fee + a flat base + a rate per sat of channel size. All three are configurable. |
| Refunds | Dunder keeps retrying the open. An admin can record a refund first (B from `settled`; either product from `review`) and return the money by hand second. |
| Wallet API paths | Under `/api/v1/`. Documented in docs/api.md. |
| Config format | One JSON file, checked at startup. Unknown keys are an error. |
| Products | Both A and B. |
| Largest channel | 16,777,215 sat. lnd opens a larger channel only when both peers have large channels switched on, and Dunder cannot see whether a wallet has. |
| Extra capacity for A | At least 10,000 sat on top of the maximum payment. When the wallet receives the maximum with the fee fully subsidised, this is all Dunder has left in the channel to pay the commitment fee and the anchors. 10,000 sat covers lnd's default commitment fee ceiling for anchor channels (`max-commit-fee-rate-anchors=10`); an operator who raises that ceiling must raise the extra capacity too. |
| Public-to-public forwards | Still rejected. lnd can only reject a forward through the interceptor, so a small one is kept for this alone. It holds no state, touches no money, and lets a forward through when it cannot tell. |
| Old signature format | Dropped. Only signed messages are accepted. |
| Database | New SQLite schema. No migration from the original. |
| Admin frontend | SolidJS, built to static files and served by Dunder. |

## Open questions

- **Blixt users only.** The node should serve only Blixt Wallet users. The original has no such check, and how to identify a Blixt user is undecided. Parked.
- **The numbers for B's pricing.** The formula is decided; the defaults in the example config are placeholders until the operator sets them.
