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

1. **lnd's invoice state is the truth.** A request becomes `settled` only when lnd reports the invoice settled, and `cancelled` only when lnd reports it cancelled. Dunder never infers either from its own actions or from an error. The one exception is a `registered` request whose invoice creation failed or was interrupted (see rule 3): if lnd has no invoice for a `registered` request once its expiry plus the lnd call timeout and a 5 second margin has passed, the request is `cancelled`. By then lnd would have the invoice if it had been created, and an invoice lnd does not have cannot be paid. A second exception is a `registered` request whose invoice has grown too large to read (an invoice keeps every HTLC ever sent to it, so whoever holds it can grow it): Dunder cancels the invoice unseen and records `cancelled` when lnd confirms the cancel, which lnd does only for an invoice that is not settled. Dunder settles only an invoice small enough (1 MiB) that it can be read back afterwards. One way to grow a settled invoice remains: lnd lets anyone who knows the preimage, which is the payer and every node on the payment's route once the invoice is settled, pay it again, and stores each such payment on the invoice. Each one must pay at least the full invoice amount and is settled to Dunder, and it would take thousands of them before Dunder records the settlement (normally about a second later; longer if lnd is slow or Dunder is stopped). The request would then stay `settling` for an admin to resolve; Dunder would have lost nothing. A third exception is a `settling` request for which lnd answers that it has no invoice: an admin, not Dunder, may record it `cancelled` (`cancel-settling`, see "Admin actions").
2. **One function advances a request.** It reads the stored state and lnd's state and takes the next step. It is safe to call at any time and any number of times: at startup, whenever woken, and on a timer, processing active requests one at a time. A pass learns open and accepted invoice states in bulk from `ListInvoices` with `pending_only = true` starting from the smallest active lnd add index, and looks up rows absent from that list (or every row, if the list call fails) one by one with `LookupInvoice`. There is no separate recovery code. For each active `registered` or `settling` request that has an invoice in lnd (capped at 32 concurrent streams), the payment worker maintains a `SubscribeSingleInvoice` stream that never inspects the invoice payload and never touches the database or changes state: every message, clean stream end, and error simply wakes the worker to run a pass, and a stream that ends or fails re-subscribes with backoff (1 s doubling to 30 s) for as long as the worker still needs it. lnd's global `SubscribeInvoices` is not used because it does not report a payment being held (`ACCEPTED`) or an invoice being cancelled (`CANCELED`), whereas `SubscribeSingleInvoice` sends the current state first and then every transition. `/register` and `/purchase` wake the worker as soon as the request row is stored, and again once the invoice exists, so the worker is already watching the request if the handler is cut short and the stream is opened at once. The streams use a connection to lnd of their own, so that they cannot take up the stream slots of the connection that settles payments and opens channels. Passes are separated by at least 100 ms regardless of wakes, and a wake arriving during a pass is never lost. Between wakes, the worker uses a **fast** timer (1 s) whenever anything in the pass will not announce itself through a live stream: a step was taken, any request is `settling`, any `settled` or `review` request has a `pending` part, a request was left as it is for any reason other than its invoice being open and unpaid (for example a held payment whose checks gave no answer), an lnd or database call failed, or any `registered` request does not have a live stream (not yet subscribed, failed, over the cap, or no invoice yet). It falls back to a **slow** timer (30 s, and never more than half of `invoice.maxHoldSecs`, counted from the start of the pass, so that a held payment a quiet stream did not report is still noticed well inside its hold limit) only when every active request is `registered` with a live stream (a stream counts as live once its first message has arrived and until it ends or fails). Only one Dunder process may use a database: it holds a lock on `<database>.lock` (named after the file's real path, so a symlink reaches the same lock) while it runs, and a second one refuses to start.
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
- `sent` → `opened`, `unknown`
- `unknown` → `opened`, `cancelled`
- `opened`: final
- `cancelled`: final, with one narrow admin exception: a sent `cancelled` attempt (`failure_kind IS NOT NULL`) may move `cancelled` → `opened` when an admin supplies its channel point via `mark_attempt_opened`.

An attempt can only be created for a `settled` request. A request has at most one attempt that is not `cancelled`, so a new attempt is possible only after the previous one is confirmed dead.

### What the database enforces

The rules above are checked in Rust and again by the database, so a bug in one place cannot write a wrong record:

- The allowed moves for requests and for open attempts.
- The preimage of a `settling` request is read with one statement that returns nothing while `runtime_setting.channel_opening_paused = 1`, so no settle can be prepared while paused.
- A request cannot move to `refunded` while any payment part is `pending`, nor without a matching `refund_request` row in `admin_action` whose `amount_msat` is `>= 0` and `<=` the sum of the request's `settled` payment parts (at most one `refund_request` row per request; inserting a `refund_request` row itself requires a refundable request with no pending parts, no active or opened attempt, and `amount_msat <=` settled sum). A request cannot move from `review` to `settled` while any part is `pending` or unless the parts recorded as `settled` sum to at least `invoice_amount_msat`.
- An attempt can only be created while the runtime pause switch (`runtime_setting.channel_opening_paused`) is `0`, for a `settled` request that has at least one recorded payment part (`request_htlc`), no `pending` part, and `settled` parts summing to at least `invoice_amount_msat`. It starts as `reserved`, and cannot be modified once `opened` or `cancelled`, with one narrow exception enforced by `trg_channel_open_attempt_before_update`: a sent `cancelled` attempt (`failure_kind IS NOT NULL`) may move `cancelled -> opened` when a channel point is set, nothing else on the row changes (other than `updated_at`), and a matching `mark_attempt_opened` row in `admin_action` for that `attempt_id` and `channel_point` already exists.
- An attempt in `unknown` carries a failure kind. Together with the rule that a failure kind never changes once set, a `cancelled` attempt without one was cancelled while `reserved` and never reached lnd; the backoff, the check before a refund, and the admin resolution actions rely on this.
- One attempt per request that is not `cancelled`, one active attempt per wallet, and unique non-null `channel_point` indexes on both `channel_open_attempt` and `channel_request` so a funding channel point can never be recorded on two attempts or two requests.
- `admin_action` carries nullable `attempt_id` (foreign key to `channel_open_attempt(id)`) and `channel_point` columns with a table `CHECK` specifying which actions carry which columns, a unique partial index (`attempt_id, channel_point` where `action = 'acknowledge_channel'`) so one channel point is acknowledged at most once per attempt, and insert trigger guards verifying attempt/request states for `refund_request`, `acknowledge_channel`, `mark_attempt_opened`, and `cancel_settling_request`.
- A wallet has at most one request in `settling`, `settled` or `review`.
- Every request has a positive invoice amount (`invoice_amount_msat > 0`), and the fee/push split is exact: `push_sat = 0` and `fee_msat = invoice_amount_msat` for `purchase`; `push_sat > 0` and `fee_msat = invoice_amount_msat - push_sat * 1000` for `receive`.
- A request's terms, and an attempt's request and terms, cannot change after they are stored.
- The created invoice, its lnd add index (stored together with the invoice and strictly positive), the paid amount, the channel point, and an attempt's failure kind (it sets the release delay) cannot change once recorded. The invoice cannot be blank, and a channel point is stored only on an `opened` row.
- A payment part (`request_htlc`) can only be recorded for a `settled` request, starts in `pending`, keeps its request, channel, HTLC index, amount and expiry, and its resolution only moves from `pending` to `settled` or `failed`. Whether lnd resolved it in the channel or on-chain is stored with the resolution.
- A request becomes `opened` only if it has an `opened` attempt with the same channel point.
- Request, payment-part, open-attempt, `admin_action`, and `runtime_setting` rows cannot be deleted, and `admin_action` rows cannot be updated.

At startup Dunder compares the database's tables, indexes and triggers with what its migrations create and refuses to run on any difference. Until the first release the initial migration is edited in place, so a database from an earlier development build has to be replaced.

The paid amount stored on a request is the sum of the settled parts stored with it, not lnd's own total, which can include parts of earlier attempts that were cancelled. A request is not recorded as `settled` unless those parts cover the invoice amount. If a part later fails to arrive, the shortfall is read from the stored parts, not from that amount.

### Checks while the payment is held

All must pass, or the invoice is cancelled and the payer refunded:

- Channel opening (both `channel.openingEnabled` in config and the persisted runtime pause switch) and the product (A or B) are switched on.
- The wallet is connected to Dunder's node.
- The current on-chain fee estimate, at the rate a channel open would use (one sat/vB above what lnd reports, see guard 5 under "Channel opening"), is within the configured ceilings.
- The on-chain balance of lnd's `default` account, minus lnd's anchor reserve and minus what is already committed to other unopened requests (`settling`, `settled`, or `review`, each budgeting its channel size, the configured on-chain fee ceiling, and lnd's 10,000 sat per-channel anchor reserve), covers this channel, its estimated fee, and another 10,000 sat anchor reserve.
- The wallet has no other request that is paid but not yet opened, and no pending channel with Dunder.
- Every part of the payment has enough blocks left before it expires for lnd to claim it on-chain if needed.

A payment that has been held longer than a configured time (`invoice.maxHoldSecs`) without a decision to settle is cancelled, whether the checks could not be completed (lnd is unreachable, for example) or Dunder was not running. The time counts from when lnd accepted the last part, which is when the payment became complete; lnd's own wait for the parts of a multi-part payment (up to two minutes) comes before it.

Dunder absorbs any rise in the on-chain fee between registration and payment. The rise is bounded by the fee ceiling and the invoice's 10 minute expiry.

## Channel opening

One background worker owns all channel opens. It is the only code in Dunder that calls `OpenChannelSync` and the only code that creates or cancels a `channel_open_attempt` row (an admin can only mark an `unknown` or sent `cancelled` attempt `opened` with a verified channel point on lnd, which closes a payout without moving funds). HTTP handlers never open a channel: `POST /api/v1/claim` only reads stored state, wakes the worker, and reports what is owed.

On startup the worker runs a reconcile pass before attempting any new open. On each pass it:

1. **Reconciles every active attempt** (`reserved`, `sent`, `unknown`), even when channel opening is disabled in config or paused at run time.
2. **Opens channels for openable requests**, oldest first, at most one active attempt per wallet and at most 4 `OpenChannelSync` calls in flight at once (each in its own spawned task so a slow peer does not stall other wallets). When there are no active attempts and no openable requests, the worker makes no lnd calls.

A request is openable only when it is in `settled`, has at least one stored `request_htlc` row, has no `pending` part, and has no attempt in `reserved`, `sent`, `unknown`, or `opened`. Both the worker query and a database insert trigger enforce this.

### Guards before reserving

All guards must pass in order; a failed guard creates no attempt and is retried on a later pass (logged once per request per reason while it lasts). A request held back by one of the guards that ask lnd about it alone (4 to 6) is not asked about again for 10 seconds. If an lnd call fails, the rest of the pass makes no further lnd calls:

1. **Channel opening is switched on (`channel.openingEnabled` is `true` and the runtime pause switch is not paused).** The runtime pause flag is persisted in `runtime_setting` (so a pause survives a restart), loaded before the workers and HTTP server start, and combined with `channel.openingEnabled` in one shared type (`ChannelOpeningSwitch`) so the API can never turn opening on when the config says off. When either switch disables opening, new registrations and purchases are refused, held payments are cancelled (including a payment whose decision to settle was stored but whose settle was not yet begun), and already-settled requests wait while reconciliation of existing attempts still runs. A pause holds from the moment it commits. `trg_channel_open_attempt_before_insert` refuses new attempt reservations. The decision to settle a held payment (`registered -> settling`) is written in a transaction that reads the flag first and writes nothing while paused. The preimage read (`get_settling_preimage`) returns nothing while paused, so a settle whose decision was stored earlier is not sent either; that request stays `settling` and its held payment is cancelled on the next pass. The read and the beginning of the `SettleInvoice` call that follows it are made under a gate (`ChannelOpeningSwitch::lock_settle_gate`) that a change of the pause flag also holds across its commit. A pause therefore commits either before the read, which then returns nothing, or after the call was begun: no settle is begun once a pause has committed. The gate is not held while the gRPC client connects or lnd answers, so a pause never waits for lnd and its request is answered within the usual time limit. The price is that a call begun just before a pause is not taken back and can reach lnd after the pause has answered (lnd slow to answer, or the connection still being set up); at most one such call exists. Holding the gate until lnd has answered would close that, at the cost of a pause that waits for lnd in exactly the moments an admin wants it to be quick; this was decided the other way. If that call settles its invoice (also when its answer was lost), the next pass records the request as `settled` and it waits for a resume; otherwise the held payment is cancelled. One write to `settling` is not held back by a pause: recording a payment that lnd shows as settled already (which can only come from outside Dunder), because it records what happened and takes no money.
2. **Wallet is connected as a peer, and has no active attempt.** `ListPeers` is read at most once per pass and only when a request needs it. There is no peer-event subscription: the worker's 1-second poll timer notices when a wallet reconnects, and the backoff rate-limits retries.
3. **No per-wallet backoff in force.** Backoff is computed solely from stored attempts: count the wallet's sent-then-cancelled attempts (`state = 'cancelled'` and `failure_kind IS NOT NULL`) with `updated_at` within the last 24 hours. With `n >= 1`, no new attempt is allowed before `latest updated_at + min(5 min * 2^(n - 1), 6 h)`.
4. **No pending-open channel with this peer, and no channel left by an earlier attempt of this request.** The peer's channels are read from lnd (this read is also the new attempt's baseline). If any of them carries the memo of an earlier attempt of the same request, that attempt was released wrongly and the request is not opened again: it is logged for a human. The memo is not enough by itself, because lnd reports no memo for a channel that has fully closed: so every earlier attempt of the request that reached lnd is also held to the comparison that released it (conditions 2 to 5 of reconciliation), on the lists as they are now. A channel with the wallet that such an attempt's baselines and acknowledgements do not explain may be that attempt's channel turning up late, even after it has closed again, and the request is not opened again until an admin has looked: `acknowledge-channel` on that attempt if the channel is unrelated, `mark-opened` if it is the attempt's. A wallet that opens a channel of its own to Dunder after one of its attempts was released therefore waits for an admin too. A channel Dunder opens for another request of the same wallet cannot cause this: a wallet has at most one request in `settling`, `settled` or `review`, so no other request of the wallet can be paid while this one waits.
5. **Fresh on-chain fee estimate within configured ceilings.** `EstimateFee` is called for the channel's `capacity_sat` (`target_conf = 1`). lnd reports the rate in whole sat/vB, rounded down, which can be below its own relay floor, so the open uses one sat/vB more than reported. That rate must pass `maxFeeRateSatPerVbyte`, and the estimated fee scaled up to it must pass `maxFeeSat`. Registration, the check on a held payment and `service-status` use the same adjusted estimate (`Lnd::estimate_open_fee`), so a fee accepted when the payment is settled is not refused at the open for the same estimate; this is also the fee the wallet's share is computed from. `maxFeeRateSatPerVbyte` must be at least 2. If lnd answers that it cannot estimate for this channel (for example its confirmed coins do not cover the channel's size), only this request is held back and the pass goes on to the next; a timeout or a broken connection ends the pass's lnd calls. **That exact checked `sat_per_vbyte` is passed to `OpenChannelSync`** (`target_conf = 0`), so a fee spike between the estimate and the open cannot exceed the rate ceiling. The rate is the hard limit. `maxFeeSat` is checked against the estimate: lnd selects the coins for the funding transaction itself, and if it needs more inputs than the estimate assumed (another open took the coin, or the wallet holds many small coins), the fee at the same rate is higher.
6. **Conservative balance check.** Confirmed balance of lnd's `default` account minus lnd's anchor reserve covers this channel's `capacity_sat`, its estimated fee, and a 10,000 sat anchor reserve, plus for every other active attempt (`reserved`, `sent`, `unknown`) its `capacity_sat`, the configured `maxFeeSat`, and 10,000 sat.

### Reserve, send, and record result

1. The peer's channel baseline was read from lnd in guard 4 as two sorted JSON arrays of `txid:index`: open + pending-open, and waiting-close + force-closing + closed. If any call failed or any channel lacked a channel point, nothing is stored. A channel only moves forward (pending-open, open, closing, closed), so the lists are read in that order: `PendingChannels`, `ListChannels` (including private and inactive), `PendingChannels` again for the closing lists, `ClosedChannels`. A channel that moves on during the read is then still seen in a later list.
2. Insert a `reserved` attempt with a random 16-byte hex id, the request's stored `capacity_sat` and `push_sat`, configured `zeroConf` and `taproot`, and the baselines.
3. Move the attempt `reserved -> sent`. If this fails, do not call lnd; the next reconcile pass cancels the unsent reservation.
4. Spawn `OpenChannelSync` with a 120-second client deadline (independent of `lnd.callTimeoutSecs`), reading all amounts and flags from the stored attempt row: `private = true`, `min_confs = 1`, `spend_unconfirmed = false`, the checked `sat_per_vbyte`, `memo = "dunder-payout:<attempt id>"`, `SIMPLE_TAPROOT` when `taproot` else `ANCHORS`, and `zero_conf` as configured.
5. Record the outcome:
   - `OK` with a usable channel point (`funding_txid_str`, or 32-byte `funding_txid_bytes` reversed to display order, plus `output_index`): in one database transaction set the attempt `opened` with `channel_point` and move the request `settled -> opened`.
   - lnd itself answered that the funding flow ended because of the peer: the gRPC status has no local cause attached (a broken connection has one), its code is `UNKNOWN` (2), and its message is one of lnd's own for this: the peer refused ("received funding error from"), the peer's connection ended ("peer disconnected"), the peer was not connected ("is not online"), or the flow timed out waiting for the peer ("reservation timed out waiting for peer"). Attempt `sent -> unknown` with `failure_kind = 'rejected'` and bounded error text. Matching lnd's words fails safe: if a later lnd words them differently the attempt is `ambiguous` and only waits longer. The end-to-end test asserts `rejected` for a wallet that refuses, so such a change shows when the lnd version is raised.
   - Anything else (any other code or message, a status made by the client, the client deadline, a missing or unusable channel point, or the task ending without a result): attempt `sent -> unknown` with `failure_kind = 'ambiguous'`. lnd does not stop a funding flow when the client goes away, so after any of these the channel may still open. The gRPC client also reports a response that ended without a status as `UNKNOWN` with no cause, which is why the code alone is not enough.
   - An attempt never moves directly from `sent` to `cancelled` (the database refuses it), and `OpenChannelSync` is never called a second time for the same attempt.

On shutdown, in-flight open tasks are dropped; their rows stay `sent` and are reconciled on the next start.

### Reconciliation and manual resolution

- `reserved` with no call in flight -> `cancelled` (`failure_kind` stays `NULL`, so pre-send cancellations do not trigger backoff).
- `sent` with a call in flight in this process -> leave it.
- `sent` with no call in flight -> `unknown` (`ambiguous`).
- `unknown`: read the peer's channels again (the four reads above). If any call fails, leave it `unknown` and retry later.
  - Exactly one distinct open or pending-open channel carries `dunder-payout:<attempt id>` -> finalize attempt and request as `opened` in one transaction. This needs nothing else and is checked first. (lnd stores the memo with the channel, so it survives an lnd restart; `ClosedChannels` does not return it.)
  - More than one distinct channel carries it -> log an error and leave `unknown`.
  - None carries it -> cancel (`unknown -> cancelled`, preserving `failure_kind` for backoff) **only** when every one of these holds:
    1. The release delay since entering `unknown` has passed: **60 seconds** for `rejected`, **30 minutes** for `ambiguous`. It must have passed twice over: by the stored time, and by this process's own monotonic clock since it first saw the attempt as `unknown` (so a clock set forward does not shorten it; after a restart the wait starts again).
    2. Both stored baselines parse cleanly.
    3. No peer channel in any list lacks a channel point, and no closing channel carries this attempt's memo.
    4. Every open or pending-open channel point with the peer is in the open baseline or has been acknowledged by an admin for this attempt (`acknowledge_channel`).
    5. Every waiting-close, force-closing, or closed channel point with the peer is in the closed baseline, the open baseline, or has been acknowledged by an admin for this attempt.
    6. **The wallet has been seen disconnected from lnd** after the delays passed, and at least 30 seconds before the channel lists used for conditions 3 to 5 were read.
  - If a channel-list check fails (for example, an unrelated channel was opened or a channel opened by Dunder closed before reconciliation saw it), the attempt stays `unknown` and is logged once per reason: **a human operator must inspect lnd and resolve it**. Such an attempt is re-checked every 5 minutes (or immediately when woken after a new acknowledgement); one that is waiting for its delay, every 10 seconds.

What a human operator can do through the admin API:

- **Inspect** an open attempt (`GET /admin/api/open-attempts/<id>`) with lnd's current channel lists for the wallet (list, capacity, who opened it) and Dunder's judgement of each channel (`attemptMemo`, `otherAttemptMemo`, `baseline`, `acknowledged`, `recordedElsewhere`, `unexplained`) plus the worker's channel-list verdict.
- **Acknowledge a channel** (`POST /admin/api/open-attempts/<id>/acknowledge-channel`): record that a specific channel with the wallet was not opened by this attempt (stored as an append-only `acknowledge_channel` action row). Dunder still refuses if the channel carries the attempt's memo, or if it looks like the attempt's own channel. What that means depends on what lnd can show. Dunder puts the attempt's memo on every channel it opens for a payout, and lnd reports the memo of open and pending-open channels, so for those the memo decides (the worker's guard 4 relies on the same fact). A channel carrying the memo of a different attempt was made by that attempt's open call, in any list; this matters when the channel of a released attempt turns up after the attempt that replaced it has become `unknown`: the late channel can be acknowledged on the newer attempt, the worker releases that one by its rules, guard 4 then holds the request because the late channel is not explained for the older attempt (it carries that attempt's memo, and once it has closed and shows no memo it is still not in that attempt's baselines), and the admin marks the older attempt opened with it. An acknowledgement counts for the attempt it was made on and for no other. What is left are closing and closed channels without an attempt memo (lnd does not report the memo of a closed channel): such a channel is refused when lnd says Dunder opened it or cannot say who did, its capacity equals the attempt's, and it is not recorded as the channel of another attempt. **An admin can never cancel an attempt directly**: once unrelated channels are acknowledged, the channel worker still applies every remaining rule (memo checks, both release-delay clocks, seeing the wallet disconnected) and releases the attempt itself. Acknowledged channels also count as explained in the pre-refund check.
- **Mark an attempt opened** (`POST /admin/api/open-attempts/<id>/mark-opened`): record that an `unknown` or sent `cancelled` attempt did open a specific channel currently in lnd's lists (matching capacity, not opened by the wallet, not in the attempt's baselines, not acknowledged, not carrying another attempt's memo, not recorded elsewhere, and matching this attempt's memo if any channel carries it). An open or pending-open channel must carry this attempt's memo; only a closing or closed channel, whose memo lnd may not show, is accepted on capacity and opener alone, so a channel an operator opened to the same wallet by hand cannot close a payout while it is open. This also resolves a `settled` request held back by guard 4 because a channel carries the memo of an earlier cancelled attempt, or because a channel that has closed, and so shows no memo, is not explained for that attempt. The attempt and its `settled` request move to `opened` in one transaction with the `mark_attempt_opened` action row.

Why condition 6. The channel lists show channels that exist. A funding flow that is still in progress shows in no lnd call, and the delay does not bound it: lnd drops a flow that has made no progress for 10 minutes, but a peer can count as making progress for as long as it likes by repeating its `accept_channel` message (lnd refreshes the flow's timestamp before it looks at the message), and complete the flow later. A wallet could wait for Dunder to release the attempt and open again, then complete the first flow, and have two channels. What does end a flow for certain is the peer's connection ending: lnd then cancels every funding flow with that peer, and a cancelled flow cannot be completed by a later message. On an ordinary disconnect lnd cancels before the peer leaves the peer list. When a new connection from the same wallet replaces the old one, the peer leaves the list first and the cancellation follows once the old connection's tasks have stopped; the 30 seconds in condition 6 cover that gap, and a channel that still appeared later would be found by guard 4's memo check before any new attempt. A flow that completed before that left a channel in lnd's database, which the lists show. So when everything else allows a release, the worker looks at lnd's peer list. If the wallet is not connected, that is the evidence. If it is, the worker asks lnd to disconnect it (`DisconnectPeer`; the wallet reconnects by itself) and reads the peer list until the wallet is gone. If lnd will not disconnect it, or it is back before it was seen gone, the attempt stays `unknown`, the peer list is read every 10 seconds, lnd is asked to disconnect the wallet again every 5 minutes, and the attempt is released once the wallet has been seen offline. `DisconnectPeer` also makes lnd forget the peer as one to reconnect to; that matters only for a peer lnd dials itself, and wallets dial Dunder. The evidence is kept in memory only.

The release delay is still needed for one thing the disconnect does not cover: an open call that lnd has received but not yet started on.

### `POST /api/v1/claim`

A signed wallet endpoint (same signature, domain, timestamp, nonce, and rate-limit checks as `check-status`). It makes no lnd call beyond `VerifyMessage` and never opens a channel itself. It reads the wallet's `settled` or `review` request (if any), wakes the channel worker when the request is ready to open or already opening, and returns what is owed along with its status (`waitingForFinalPayment`, `opening`, `checking` for an attempt whose result is unknown, `retryAfter` with `retryAtUnix`, `paused`, or `underReview` for a request in `review`).

### Startup feature verification

If `channel.zeroConf` is enabled, Dunder verifies at startup that `GetInfo.features` advertises both `zero-conf` (bits 50/51) and `option-scid-alias` (bits 46/47). If `channel.taproot` is enabled, it verifies `simple-taproot-chans` staging bits (180/181); otherwise it verifies `anchors-zero-fee-htlc-tx` (bits 22/23). Dunder refuses to start with a clear error naming the needed lnd flags if a required feature is absent.

## Node policy

When `nodePolicy.rejectPublicToPublicForwards` is `true`, Dunder runs one background task that connects to lnd's `routerrpc.HtlcInterceptor` on the second gRPC connection (`stream_client`) so it does not compete with payment or channel-opening RPCs. When `false`, Dunder does not register an interceptor at all.

This is a liquidity policy, not a safety check: it must never cause a wallet user's payment to fail. It holds no persistent state, moves no money, and never sends `SETTLE`. For each forwarded HTLC (payments to Dunder's own hold invoices are not forwards and never reach the interceptor):

- It rejects (`FAIL` with `TEMPORARY_CHANNEL_FAILURE`) **only** when both the incoming channel id and the requested outgoing channel id are present and non-zero, both appear in the channel map, and both channels count as public.
- A channel counts as public only when it is public **and its peer has no private channel with Dunder**. The outgoing id in a forward names the peer more than the channel: lnd sends the forward over any channel it has with the peer of the requested one. A forward that names a peer's public channel may therefore be carried by that peer's private channel, and refusing it could fail a wallet's payment. A peer with any private channel is treated as a wallet, in both directions.
- It lets the forward through (`RESUME`) in every other case: either channel private, either id missing or zero, an id not in the map, a forward addressed to a node instead of a channel (a blinded route; lnd reports the channel id as `u64::MAX`), or a failure to load the channel list.
- For an HTLC whose incoming channel has force-closed and moved on-chain (`auto_fail_height == incoming_expiry`), lnd accepts only `SETTLE` and terminates the stream on `RESUME` or `FAIL`, so Dunder leaves it unanswered.

The channel map lives in memory only and is built from `ListChannels` (all channels, active or inactive), indexing every channel by its `chan_id`, `zero_conf_confirmed_scid` and `alias_scids` (the ids our own lnd assigned and its switch accepts) so private zero-conf wallet channels are recognised under every alias. (lnd itself refuses a forward that names a private zero-conf channel by its confirmed id; the id is in the map so that such a forward is left for lnd to refuse.) `peer_scid_alias` is not used: the peer chooses it, lnd never looks a channel up by it for a forward, and a peer could set it to the id of another channel. The snapshot is reused for 30 seconds and dropped whenever the stream is opened again. If a forward names an id not in the map and neither side is already known to be private, Dunder reloads `ListChannels` once (with its own 3-second deadline, independent of `lnd.callTimeoutSecs`) and checks again; reloads are rate-limited to at most once per second so forwards naming nonexistent channels cannot load lnd.

Dunder starts and runs normally whether or not the interceptor can be registered. If the stream ends or cannot be opened (for example while lnd is restarting or another interceptor is already registered), Dunder logs once per kind of failure and retries with backoff (1 second doubling to 30 seconds). While Dunder is down or disconnected, lnd forwards normally (and releases any forwards held when the stream closed), provided lnd is not run with `--requireinterceptor`. If the stream does not take an answer within 5 seconds, Dunder ends its side of the stream, logs it and tries again; lnd releases the forwards it holds when it unregisters the interceptor, which it does once it reads the end of the stream or the connection closes.

Refused forwards are logged at most once every 10 seconds, with a count of those left out, because anyone can send forwards that will be refused at no cost.

Known limits. None touches funds. Most only let a forward through that the rule would refuse, or switch the policy off for a while; the two that can refuse or delay a payment that should pass are marked.

- A forward addressed to a node instead of a channel (a blinded route) is always let through. The client's protos do not carry the requested node id, so Dunder cannot tell which peer is meant.
- A public channel opened since the last load is found by the reload on an unknown id. That reload happens at most once per second, so forwards naming unknown ids can use it up and get a forward over the new channel through until the next load, at most 30 seconds later.
- The test for forwards being resolved on-chain follows lnd v0.21. On an lnd that reports them differently, Dunder would answer `RESUME`, lnd would end the stream, and Dunder would reconnect with backoff; the same happens if a forward moves on-chain while Dunder is deciding.
- Any peer can take itself out of the rule by opening a private channel to Dunder: from the next load on, forwards to and from its public channels pass. The rule covers both directions on purpose, so that a wallet that also has a public channel is not refused (subject to the stale-map limit below).
- **Can refuse a payment that should pass.** The map can be up to 30 seconds old, and a forward whose two ids are both in it as public causes no reload. Two things can make that stale answer wrong. (1) A peer that had only public channels with Dunder gets its first private channel (it buys one, or opens one): for up to 30 seconds a forward naming its public channel is still refused, as it was before, although lnd could now carry it over the private channel. A payment that names the new private channel, as a wallet's invoice does, is not affected: that id is new to the map, and a forward naming an id the map does not have is let through, after a reload when the once-per-second limit allows one. (2) An operator moves an alias from a public channel to a private one with lnd's alias RPCs: until the next load a forward naming that alias is judged by the old channel; restart Dunder or wait 30 seconds. Closing this window needs lnd's channel event stream; it was left out because a peer that is both a public routing peer and a wallet is not a case Dunder is built for.
- **Can delay a payment that should pass.** If the connection to lnd goes quiet without closing (a network fault between Dunder and lnd, not something a peer can cause), lnd keeps offering forwards to an interceptor that no longer answers until its own keepalive notices, about 80 seconds with lnd's defaults; Dunder does not notice at all until the connection is closed. Run Dunder and lnd on the same host. A keepalive on Dunder's side needs a change in `lnd_grpc_rust` (see TODO.md).

## Admin API and authentication

The admin API lives under `/admin/api/` and is documented in [docs/admin-api.md](admin-api.md). Because admin sessions will eventually authorize money-adjacent actions (resolving stuck opens, recording refunds, switching channel opening on/off), authentication and cross-site isolation fail closed by default.

### Login flow (LNURL-auth without a WebSocket)

Login uses LUD-04 over three HTTP endpoints without a WebSocket. Dunder keeps **no state for a login until an admin's wallet has approved it**, so a caller who is not an admin cannot fill a shared table and lock the admins out.

1. At startup Dunder makes a random 32-byte secret. It is held in memory only and is gone when the process ends.
2. `POST /admin/api/login/start` builds the challenge `k1` (32 bytes) from three parts: the expiry (8 bytes), a random nonce (8 bytes), and the first 16 bytes of `HMAC-SHA256(secret, "dunder-admin-login-k1" ‖ expiry ‖ nonce)`. The expiry is 300 seconds ahead. So `k1` carries its own expiry and a tag that only this process can compute. The browser token is `HMAC-SHA256(secret, "dunder-admin-login-token" ‖ k1)`. The response holds the Bech32 LNURL (`https://<publicDomain host>/admin/api/login?tag=login&k1=<k1>&action=login`), `k1`, `token` and `expiresInSecs`. Nothing is stored.
3. `GET /admin/api/login?tag=login&k1=…&sig=…&key=…` is called by the admin's Lightning wallet through the same reverse proxy (no cookie, no `Origin`). After the per-IP rate limit, the HTTPS check and strict shape checks, Dunder checks, in this order: `k1` has a valid tag and has not expired; the DER-encoded secp256k1 ECDSA signature over the 32 bytes of `k1` is valid for `key` (OpenSSL); `key` is in the `admin` table. Only then does it record the approval in an in-memory map keyed by `k1`, capped at 1,000 entries. Every refusal gives the same generic LUD-04 reason, with one exception: a valid signature from a key that is not an admin. Dunder logs that key at `info` level and names it in `reason`, so an operator can see which key to add as the first admin.
4. `POST /admin/api/login/complete` is polled by the browser with `{"token":"…","k1":"…"}`. It refuses (`401`) a `k1` whose tag is wrong or whose expiry has passed, and a `token` that is not the one derived from `k1`. Otherwise: no approval for `k1` gives `"state": "pending"`; an approval is replaced by a `used` mark, Dunder checks again that the key is still an admin, makes a fresh 32-byte random session token (it never promotes a cookie the browser already sent), stores only its SHA-256 hash in `admin_session` and sets the session cookie; a `used` mark gives `401`.

An approval and a `used` mark are both kept until their `k1` expires. After that nothing needs to be remembered, because the callback and `login/complete` both refuse an expired `k1` by the expiry it carries.

Time in the login code is seconds since Dunder started, read from a monotonic clock, not the system clock. The secret does not outlive the process, so no login has to be understood by another process, and setting the system clock back cannot bring an expired or completed login to life again. The expiry inside `k1` is on this clock and means nothing to a client; the browser shows a countdown from `expiresInSecs`. On Linux this clock stands still while the host is suspended, so a challenge shown just before a suspend (or a paused virtual machine) is still live for the rest of its five minutes after the host resumes. It still needs an admin's approval and its token.

The callback and `login/complete` read this clock after they hold the lock on the approval map. The times that changes to the map act on are therefore in the same order as the changes themselves, and an entry can be dropped at its expiry: no call that comes later can still be working with an earlier time.

Why two values instead of a cookie or `k1` alone:

- A page on a sibling subdomain (or a plain-HTTP response on the same registrable domain) can plant a non-`__Host-` cookie in the victim's browser; if a cookie linked the login start and completion, an attacker could pre-plant a cookie and hijack the approved login. Returning the browser `token` only in the same-origin JSON response (with no CORS on `/admin/api/`) prevents any other origin from reading it.
- `k1` is public: it is in the QR code, and in the proxy's access log once the wallet calls back. Someone who knows `k1` cannot compute its `token` without the secret, so they cannot call `login/complete` and take the session after the admin approves.

Why each of these cannot produce a session:

- **A token or `k1` that was never issued.** A `k1` without a valid tag is refused by the callback and by `login/complete`; making a valid tag needs the secret. A token that does not belong to the `k1` is refused, and computing the right one needs the secret too.
- **Completing twice.** The check of the approval and its replacement by the `used` mark happen under one lock, so of two simultaneous calls exactly one gets the approval. The mark stays until `k1` expires, and from then on the expiry refuses. Because the clock is read under the same lock, a call that was delayed across the expiry sees the later time and is refused too.
- **Replaying an old callback URL** (its signature stays valid for its `k1` for ever). Before the expiry: the entry for `k1` (approved or used) is still there, so the callback is refused. After the expiry: the callback refuses the `k1` itself, records nothing and does not tell the wallet that a login worked.
- **A valid admin signature over a `k1` that Dunder did not issue.** Refused by the tag check. So the only things that can take a slot in the approval map are live challenges that an admin signed, and filling the map takes 1,000 fresh approvals by admins within five minutes.
- **After a restart.** The new process has a new secret, so every earlier `k1` and token fails the tag check. A browser that was polling gets `401` at once and starts again.

The two HMAC uses share the secret. Their inputs cannot be confused: the labels differ before either ends, and what follows a label has a fixed length.

What the flow does not protect against: an admin who approves a login they did not start. Someone can start a login in their own browser, show its QR code to an admin (on a look-alike page, or in a message) and, if the admin scans and approves it, complete the login themselves. This is a property of LNURL-auth with a QR code, and the original had it too. The wallet shows the domain it is logging in to, which here is the real one, so that does not help. What limits it: a login challenge lives 5 minutes, and an admin should only scan a code on a page they opened themselves.

### Sessions

- The session cookie is `__Host-dunder_session` with `Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=43200` and no `Domain` attribute. `Secure` is always on with no switch to disable it.
- SQLite stores only `SHA-256(token)` (`admin_session.token_hash`), so a stolen copy of the database does not contain usable session cookies.
- Two timeouts are enforced on every authenticated request: **30 minutes** idle (`last_seen_at`) and **12 hours** absolute (`expires_at`). The time is read when the database job runs, not when the request arrived, and the write that refreshes `last_seen_at` reads it again once it holds the write lock, so a request that waited for the database past a timeout is refused and cannot renew the session. `last_seen_at` is written only for requests proven to come from Dunder's own origin (non-`GET` requests that passed the `Origin` check, or `GET` requests with `Sec-Fetch-Site: same-origin`), and at most once every 60 seconds so reads within that window perform no database writes. Expired rows are swept whenever sessions are created, touched, expired, or deleted on `POST /admin/api/logout`.
- Every authenticated request joins `admin_session` with `admin`, and `PRAGMA foreign_keys = ON` cascades admin removal (`ON DELETE CASCADE`) to `admin_session`, so removing an admin revokes their sessions immediately.
- Every admin write re-verifies the acting session (row exists, admin exists, within both timeouts) **inside the same `BEGIN IMMEDIATE` transaction as the write** through a single database helper (`with_authenticated_admin_tx`), in addition to the early check before reading the request body. The helper reads the clock after it holds the write lock, so time spent waiting for the database counts against the session. A slow write request held open while the acting admin is removed or logged out, or until the session times out, therefore commits nothing and returns `401`.

### Transport and cross-site rules

- Every `/admin/api/` request (including `GET /admin/api/login`) must arrive from a peer in `limits.trustedProxies` with a single `X-Forwarded-Proto: https` header; otherwise it is refused (`403 HTTPS_REQUIRED`). The reverse proxy must set `X-Forwarded-Proto` itself on every request and never pass a client's value through.
- If `publicDomain` does not use `https://`, Dunder logs a warning once at startup and refuses every `/admin/api/` request (`403 ADMIN_API_DISABLED`). The wallet API under `/api/v1/` keeps working with an `http://` origin.
- CORS is never enabled on `/admin/api/`, and every `/admin/api/` response carries `Cache-Control: no-store`.
- Every non-`GET` admin endpoint (`POST`, `DELETE`) requires an exact `Origin` header matching the configured `publicDomain` origin and `Content-Type: application/json`, checked before reading the body or looking up any session. `SameSite=Strict` alone does not block requests from sibling subdomains of the same registrable site; the exact `Origin` check does.
- Every authenticated endpoint inspects `Sec-Fetch-Site` before looking up the session: if present and neither `same-origin` nor `none` (such as `same-site` from a sibling subdomain, or `cross-site`), the request is refused (`403`). Authenticated `GET` requests without `Sec-Fetch-Site: same-origin` (header absent, or `none`) are served if the session is valid, but do not refresh `last_seen_at`, so a sibling origin or passive client cannot keep an unattended session alive.
- `GET` admin endpoints never mutate application state, with the single unauthenticated exception of `GET /admin/api/login` (which is authenticated by the wallet's secp256k1 signature rather than a cookie).
- All `/admin/api/` endpoints share the per-IP rate limiter, enforced before reading the body or verifying signatures.

### Bootstrapping the first admin

The first admin can only be created from the command line on the host running Dunder: `dunder --config <path> admin add <pubkey> <name>` (alongside `admin remove <pubkey>` and `admin list`). These commands operate only on the `admin` table (and cascade to `admin_session`) and do **not** take Dunder's `.lock` file; SQLite WAL mode and `busy_timeout` serialize them safely alongside a running Dunder process so an operator can inspect the logged pubkey from a first login attempt and add or revoke admins without stopping live payment handling. They never create or migrate the database: only the daemon, holding the lock, does that, so the commands refuse a database that does not exist yet or is not at the current schema (start Dunder once first).

Via the HTTP API (`POST /admin/api/admins`, `DELETE /admin/api/admins/<pubkey>`), every change is logged at `info` level with the acting admin's key, and removing the last remaining admin is refused (`409 LAST_ADMIN`).

### Admin actions

Every money-affecting admin action runs inside `with_authenticated_admin_tx` (re-verifying the acting session inside the same `BEGIN IMMEDIATE` transaction) and inserts an append-only row into `admin_action` (copying the acting admin's public key and name as text with no foreign key, so removing an admin later preserves the audit trail). If a check fails, nothing is written and no action row is recorded.

What the admin API supports (M6a + M6b + M6c):

- **Authentication, admin management, and inspection (M6a):** LNURL-auth login, session inspection, dashboard overview (including config, runtime-paused, and combined channel-opening state), paged requests with HTLC parts, open attempts, and admin actions, paged open attempts, per-attempt channel inspection against lnd, paged `admin_action` audit log, lnd `PendingChannels`, and `GET`/`POST`/`DELETE /admin/api/admins`. No endpoint ever returns a payment preimage.
- **Runtime pause switch (`POST /admin/api/channel-opening`):** pauses or resumes channel opening in `runtime_setting`, applying the in-memory `ChannelOpeningSwitch` update, `service-status` cache invalidation, and worker wakes (channel and payment workers on resume) inside the database job immediately after SQLite commits so a dropped HTTP connection cannot lose them. Setting the value it already has is a no-op and writes no action row.
- **Recording a manual refund (`POST /admin/api/requests/<id>/refund`):** Dunder does not send money; the admin records the refund first (inserting a `refund_request` `admin_action` row with `amount_msat` and moving the request to `refunded` in one transaction) and returns funds by hand second, so a late channel open cannot follow a refund (rule 8). The refund takes a required integer `amountMsat` with `0 <= amountMsat <= receivedMsat` (where `receivedMsat` is `SUM(amount_msat)` across `request_htlc` parts with `resolution = 'settled'`, enforced in Rust and by SQLite triggers that refuse both an over-sized `refund_request` action and any `-> refunded` transition without a bounded `refund_request` action row). `amountMsat = 0` closes a `review` request for which nothing arrived. Allowed only for a `review` request (either product) or a `settled` `purchase` (a `settled` `receive` is the wallet's own money and is paid via the channel), with no `pending` payment part (until every part is final, nobody knows what arrived) and no `reserved`, `sent`, `unknown`, or `opened` open attempt (checked before asking lnd and again inside the write transaction; the attempt-insert trigger and request-transition trigger mutually exclude a refund and an open attempt in both orders). For every sent open attempt (`failure_kind IS NOT NULL`; attempts cancelled while `reserved` never reached lnd), Dunder reads the wallet's channels from lnd and runs the same memo, baseline, and acknowledged-channel comparison used by reconciliation (`check_snapshot_against_attempt_baselines`), catching both channels carrying an attempt's memo (`CHANNEL_EXISTS_FOR_REQUEST`) and unexplained open or closed channels whose memo lnd does not return (`UNEXPLAINED_WALLET_CHANNEL`). If lnd cannot be asked, nothing is recorded. The write is refused if the request's attempts are no longer the exact cancelled ones that were checked.
- **Returning a `review` request to `settled` (`POST /admin/api/requests/<id>/return-to-settled`):** allowed only for a `review` request with no `pending` part, no active or opened attempt, and `SUM(amount_msat) WHERE resolution = 'settled' >= invoice_amount_msat` in integer arithmetic (parts claimed on-chain count as `settled` with `offchain = 0`; a shortfall from a failed part cannot return to `settled` and must be refunded). Invalidates the overview cache and wakes the channel worker inside the database job immediately after commit; `apply_htlc_resolutions` only sends a request to `review` when a part transitions from `pending` in that call, so old parts never send a returned request back to `review`.
- **Inspecting and resolving stuck open attempts (`GET /admin/api/open-attempts/<id>`, `POST /admin/api/open-attempts/<id>/acknowledge-channel`, `POST /admin/api/open-attempts/<id>/mark-opened`):** lets an admin inspect the wallet's channels on lnd with Dunder's per-channel judgement and baseline verdict, acknowledge an unrelated channel so the channel worker (or a refund check) treats it as explained while the worker keeps sole control of releasing attempts, or mark an `unknown` or sent `cancelled` attempt `opened` with a verified channel on lnd (including adopting a channel carrying an earlier cancelled attempt's memo that guard 4 held back).
- **Cancelling a `settling` request whose invoice lnd no longer has (`POST /admin/api/requests/<id>/cancel-settling`):** moves `settling -> cancelled` with a `cancel_settling_request` action row only when lnd answers `NotFound` for the payment hash (lnd can garbage-collect cancelled invoices, never settled ones). That answer proves nothing was paid only if it comes from the lnd node that created the invoice, with that node's own database; Dunder cannot check this, so after lnd was restored or replaced the admin must make sure of it before using the action (a payment the old node settled would be written off: the wallet's loss, not Dunder's). If lnd still has the invoice in any state, the action is refused (`409 INVOICE_EXISTS_ON_LND`) because the payment worker handles it.
  - **Oversized `settling` invoices have no admin action.** If `LookupInvoice` returns `TooLarge` (`409 INVOICE_TOO_LARGE`), nothing is written and no endpoint cancels or overrides the request: Dunder only settles invoices up to 1 MiB (`MAX_SETTLE_INVOICE_BYTES`), so this cannot arise in normal operation, cancelling could discard a payment that was taken, and recording the settlement requires reading the invoice's settled HTLC list. If this ever occurs, the operator must stop Dunder, make the invoice readable—the client decode limit for `LookupInvoice` is the compile-time constant `MAX_INVOICE_MESSAGE_BYTES` in `crates/dunder/src/lnd.rs` (64 MiB; there is no config-file setting for it, so raise it and rebuild if the invoice exceeded 64 MiB)—and start Dunder again so the payment worker reads the invoice and advances the request normally.

### Admin dashboard

The admin dashboard is a static SolidJS 2 web application under `dashboard/`, built with Vite and served directly by Dunder when the optional `dashboard.dir` config setting is present.

- **Loaded once into memory at startup.** When `dashboard.dir` is configured, Dunder walks the directory once at startup (rejecting symbolic links, the configured directory itself included, however its path is written; hidden or non-`[A-Za-z0-9._-]+` path segments, unknown file extensions, missing top-level `index.html`, and directories over 256 files, 16 MiB total, or 8 levels deep) and stores the files in an exact-path in-memory map. At request time Dunder never touches the filesystem for a dashboard URL, so path traversal and percent-encoding tricks cannot happen. While loading, each file is checked again once it is open, and each directory once it has been listed: it must still be the object that was judged (same device and inode), so a name swapped for a symbolic link in between is refused. Picking up a new frontend build requires restarting Dunder.
- **Who may write the directory.** The directory must be writable only by the operator. Whoever can write it decides what code runs in an admin's browser, with the admin's session; no check in the loader changes that. The symbolic-link rule exists so that a mistake or a less privileged deploy user cannot make Dunder publish a file that only Dunder can read (its macaroon, its database). One narrow case is left: someone who can write the directory at the moment Dunder starts, and who swaps a directory for a link and back again between two checks. Closing it needs directory handles that the standard library does not offer; it is accepted because that person already controls the page.
- **`HEAD`.** On a dashboard path a `HEAD` request is answered exactly like `GET`; the HTTP library leaves the body out on the wire and reports its length. The API endpoints (`/api/v1/`, `/admin/api/`) do not take `HEAD`: a known endpoint answers it with `405` once the checks that come before the method have passed (a disabled admin API answers `403` first), and an unknown path answers `404` as for any method.
- **Routes and headers.** `/admin/api/` always takes precedence over dashboard paths. `GET`/`HEAD /admin` redirects `308` to `/admin/`; `GET`/`HEAD /admin/` serves `index.html`; `GET`/`HEAD /admin/<path>` looks up the exact raw path in the map (the dashboard uses hash routes `/admin/#/…`, so unknown paths return `404`, never `index.html`). Every dashboard response (files, redirects, `404`, `405`, `429`) carries a strict `Content-Security-Policy` (`default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'`), `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, `Cross-Origin-Opener-Policy: same-origin`, and `Cache-Control` (`public, max-age=31536000, immutable` under `assets/`, `no-cache` everywhere else). Dashboard routes share the per-IP rate limit. The files are public and contain no secrets; all sensitive data and actions remain guarded by `/admin/api/`'s HTTPS, `Origin`, `Sec-Fetch-Site`, and `__Host-` session cookie checks.
- **Minimal frontend dependency surface.** Because the dashboard runs in the browser with the admin's session, any third-party script or compromised dependency could invoke money-adjacent actions. The dashboard pins only the core build and SolidJS 2 runtime packages (`solid-js`, `@solidjs/web`, `vite`, `@solidjs/vite-plugin`, `typescript`), installed with Bun from a committed lockfile (`bun install --frozen-lockfile --ignore-scripts`: it installs the locked versions, fails if `package.json` asks for anything the lockfile does not provide, and runs no package's install script; CI also fails if `bun.lock` is missing, because Bun would then resolve packages afresh). Bun, at the version pinned in `dashboard/.bun-version`, is also what runs the type check, the tests and the build; Node.js and npm are not used. Routing (hash routes), API calls, integer amount formatting, and the QR code encoder (ISO/IEC 18004 byte mode, level M) are written by hand. The build produces no inline scripts or inline styles and makes zero third-party network requests.
- **Auto-refresh without defeating the idle timeout.** Same-origin `GET` requests carry `Sec-Fetch-Site: same-origin` and refresh `admin_session.last_seen_at`, so an unconditional polling loop would keep an unattended tab signed in for the full 12-hour absolute timeout instead of expiring after 30 minutes of inactivity. The overview page refreshes every 15 seconds only while the tab is visible and the operator has interacted with the page (pointer, keyboard, or touch) within the last 5 minutes; opening the page loads the data once and does not count as input (a browser that restores a tab must not start polling by itself); the 5 minutes are measured on both browser clocks, the wall clock and the forward-only one, and the page is idle as soon as either says so (the wall clock can be set back, the forward-only clock can stand still while the computer sleeps); after 5 minutes without input, polling pauses (displaying a paused indicator) until the next input, letting the server's 30-minute idle timeout work as intended while keeping request volume well below `limits.requestsPerIpPerMinute`.
- **M7a vs. M7b.** M7a delivers static serving, `GET /admin/api/node` (cached 10 s on success, 3 s on error via `SingleFlightCache`), LNURL-auth login with hand-written QR rendering, the shell, and the overview page (warnings, requests by state, lnd node status and on-chain balance). M7b will add the paged lists and detail views (requests, open attempts, pending channels, audit log), operator action flows (pause/resume, refund, return to settled, acknowledge channel, mark opened, cancel settling), daily statistics charts, and admin management.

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

- **Channel-open safety.** The open is reserved in the database, marked as sent, then sent to lnd. Each channel carries a memo naming its attempt. An open whose result is unknown is never retried blind: Dunder looks for the memo and compares the peer's channels against a baseline taken before the open, and releases the attempt only after a delay and after it has seen the wallet disconnected from lnd, which is when lnd drops a funding flow that is still in progress.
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
