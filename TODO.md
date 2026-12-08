# To-do

The work list for the Rust rewrite. The design behind the LSP is in [docs/design.md](docs/design.md), and the design of Lightning Box in [docs/lightning-box.md](docs/lightning-box.md). "A" is receive on demand and "B" is buy a channel.

Each milestone below is one pull request. Tick items off in the pull request that lands them.

## M1. Foundations

- [x] Cargo workspace: `dunder` (library and binary) and a separate `e2e` crate, so `spawn-lnd`'s Docker and HTTP dependencies never compile in the normal test job
- [x] Pin the Rust toolchain
- [x] Use one version of `lnd_grpc_rust` everywhere
- [x] Minimal stack: tokio, `rusqlite` with bundled SQLite, serde and serde_json. Hex, logging, errors and time handling written by hand
- [x] Config: one JSON file, validated at startup, unknown keys rejected. Covers fee ceilings, fee subsidy, minimum payment multiplier, maximum payment, zero-conf, taproot, rate limits, trusted proxy, B's size limits and pricing, an on/off switch each for A and B
- [x] lnd client wrapper: connect, timeouts on every call
- [x] At startup, check that lnd has `store-final-htlc-resolutions` turned on
- [x] Database: `channel_request`, `request_htlc` (the parts of a payment), `channel_open_attempt`, `admin`, `admin_session`
- [x] Amounts as integers: millisatoshi for Lightning payment amounts, satoshi for on-chain values, channel sizes and pushed amounts, with unit-suffixed names
- [x] One active open attempt per wallet, enforced by a unique index
- [x] Request states and the allowed moves between them, enforced in one place (see docs/design.md)
- [x] Migrations embedded in the binary, with a test
- [x] CI: format, lint and unit tests in one job; end-to-end tests in another; cache keyed on `Cargo.lock`; trimmed debug info; jobs run only when relevant files change
- [x] End-to-end crate with one smoke test: Dunder starts against a `spawn-lnd` node

## M2. Wallet API

- [x] HTTP server
- [x] Signed requests: endpoint, domain, timestamp within 30 seconds, nonce accepted once. Signature checked with lnd's `VerifyMessage`
- [x] Rate limits: per wallet pubkey, per client IP behind a trusted proxy, cap on unpaid requests per wallet
- [x] CORS on the wallet API only, never on admin
- [x] `info`, `service-status` (including B's price and size limits), `estimate-fee` (cached for 30 seconds)
- [x] Fee maths for A and B
- [x] `register` (A) and `purchase` (B): verify, check, store the request, create the hold invoice, return it
- [x] `check-status`
- [x] docs/api.md: the wallet API, for the Blixt Wallet change
- [x] End-to-end: a registered invoice can be paid and is held; a forged or replayed request is rejected

## M3. Payment handling

- [x] The one function that advances a request, driven by lnd's invoice state
- [x] Startup pass and a one-second poll both call it, one request at a time, using `ListInvoices` (`pending_only = true`) with `LookupInvoice` fallback (M4.1 changed when a pass runs)
- [x] Checks while the payment is held; cancel on failure
- [x] Add the two held-payment checks M2's shared check leaves out: no pending channel with the wallet, enough blocks left on every part
- [x] Cancel a `registered` request lnd has no invoice for once its expiry plus the lnd call timeout and a 5 s margin has passed; fill in the payment request and lnd add index of a row whose invoice lnd has but Dunder did not save
- [x] Record the decision, settle, confirm with lnd, store the payment's parts
- [x] Wait for every part to be final; send to `review` if a part is not settled
- [x] Watchdog: cancel any invoice held longer than the configured time without a decision to settle
- [x] End-to-end: paid and settled; wallet offline, so the payer is refunded; Dunder restarts while a payment is held

## M4. Channel opening

This is where funds move. Port the original's logic with care.

- [x] Reserve → mark as sent → `OpenChannelSync` → finalize, with a memo that names the attempt
- [x] Unknown results: never retry blind. Look for the memo, compare against the channel baseline, release only after the release delay and once the wallet has been seen disconnected, which is what ends a funding flow in lnd
- [x] Private channel. Size and pushed amount come from the request
- [x] Zero-conf and taproot options
- [x] Guards: on/off switch, fee ceiling, balance minus anchor reserve, no other pending channel to the peer, backoff after failures
- [x] Open only for a `settled` request with no `pending` part (a failed or on-chain part sent it to `review`; only an admin returns it to `settled`)
- [x] Owed payouts: `claim`, retry when the wallet reconnects (rate limited), background timer
- [x] End-to-end: A with a single payment at the maximum amount (the least Dunder can have left in the channel) and with a multi-part payment; B; the wallet rejects the channel; Dunder restarts mid-flow
- [x] End-to-end: Dunder's balance never drops without a matching settled, final payment

## M4.1. Invoice subscription

- [x] One `SubscribeSingleInvoice` stream per unpaid sale invoice (`registered` or `settling`), at most 32, on a connection of their own: opened when the invoice is created and at startup, closed when the request ends. An event only wakes the payment pass; the pass still reads lnd and decides
- [x] The timer is 30 seconds (and at most half of `invoice.maxHoldSecs`) when every active request is waiting on a live stream, and one second otherwise; a dropped stream is re-opened
- [x] End-to-end: a held payment is handled without waiting for the timer; handling still works after the streams drop

## M5. Node policy

- [x] Reject public-to-public forwards with a small interceptor: no state, no money, lets a forward through when it cannot tell
- [x] End-to-end: a public-to-public forward fails; a forward to a private channel succeeds
- [ ] Blixt users only: parked, see docs/design.md

## M6. Admin API

- [x] Login with LNURL-auth; sessions with idle and absolute timeouts; same-origin checks; Secure cookie
- [x] Command to create the first admin (`admin add`, `admin remove`, `admin list`)
- [x] Read-only API: session, overview (request counts by state, owed payouts, requests in review, unknown open attempts, on/off switch state), paged requests with HTLC parts and open attempts, paged open attempts, pending channels from lnd, and admin management (`GET`/`POST`/`DELETE /admin/api/admins`)
- [x] Safe cancel for stuck open attempts (admins acknowledge unrelated channels via `acknowledge-channel`; the channel worker still releases under all its own rules)
- [x] Resolve an `unknown` open attempt by hand, and a `settled` request held back because a channel carries the memo of one of its cancelled attempts (`mark-opened`)
- [x] A refund refused with `UNEXPLAINED_WALLET_CHANNEL` (a channel with the wallet that a cancelled attempt's baselines do not explain, for example one the wallet opened itself) can move forward once an admin acknowledges that channel on the attempt (`acknowledge-channel`, recorded with the channel point)
- [x] Switch channel opening on and off from the dashboard (API and persisted runtime switch done in M6b; dashboard UI in M7)
- [x] B: an admin can mark an owed request as refunded (also supports refunding A or B from `review`, recorded before manual payout)
- [x] Requests in review: show each part's outcome and whether it was resolved on-chain (read part done in M6a); returning a request to `settled` is an admin action only
- [x] A `settling` request whose invoice lnd no longer has (lnd deleted it after a cancel) can be cancelled via `cancel-settling`; an oversized `settling` invoice intentionally has no admin action (cancelling could discard a settled payment and recording it requires reading the invoice—see docs/design.md)

## M7. Admin dashboard

### M7a. Serving, login, and overview

- [x] Static dashboard serving from memory at startup (`dashboard.dir`, strict path/extension/symlink/size checks, CSP and security headers, per-IP rate limiting)
- [x] `GET /admin/api/node` endpoint (lnd `GetInfo` + `default`-account `WalletBalance`, cached with `SingleFlightCache`)
- [x] SolidJS 2 and Vite dashboard project (`dashboard/`), minimal pinned packages (`bun install --frozen-lockfile --ignore-scripts`), hand-written LNURL-auth QR encoder, login view, shell, overview page (warnings, requests by state, node status and on-chain balance), and idle-safe auto-refresh
- [x] CI workflow for the dashboard (`.github/workflows/dashboard.yml`), run only when its files change

### M7b. Lists, detail views, and statistics

- [x] Paged lists and detail pages for requests (with `receivedMsat` comparison, HTLC parts with on-chain/failed review highlights, open attempts, and actions), open attempts (with baseline parsing checks, acknowledged channels, and live lnd verdict and per-channel judgements), pending channels, and the admin action audit log
- [x] Daily statistics endpoint (`GET /admin/api/stats/daily`, UTC days, counts only, covering indexes, `SingleFlightCache`) and hand-drawn SVG stacked bar charts with exact tables

### M7c. Operator actions and admin management

- [x] Operator actions UI: pause/resume channel opening, record refund, return from review to settled, acknowledge channel, mark attempt opened, cancel settling request
- [x] Admin management UI (`GET`/`POST`/`DELETE /admin/api/admins`)

## M8. Operations and cutover

- [x] Restricted lnd macaroon: list the RPCs Dunder calls (`deploy/lnd-macaroon-permissions.txt`, proven by the end-to-end tests)
- [x] Update the protos in `lnd_grpc_rust` to lnd v0.21. Decided not to judge forwards addressed to a node (`outgoing_requested_node_id`): no channel list is certain at the moment lnd forwards, and the policy must never fail a wallet's payment; see the known limits under "Node policy" in docs/design.md
- [ ] If forwards addressed to a node are ever seen passing between public channels: decide whether to apply the rule to the named peer. Subscribing to lnd's channel events (drop the channel snapshot when a channel opens) shortens the interval in which a wallet's payment could be refused but does not close it, since the event can arrive after the forward. Testing it needs a blinded path with `next_node_id` built by hand in the end-to-end tests (BOLT 4 route blinding in Rust, sent with `SendToRouteV2`; lnd's own `testBlindedRouteNextNodeID` in `itest/lnd_route_blinding_test.go` is the model), because the invoices lnd creates itself name a channel for every hop to another node
- [x] HTTP/2 keepalive on both connections to lnd (an option in `lnd_grpc_rust`), so a connection that goes quiet without closing is noticed by Dunder; see "Node policy" in docs/design.md
- [x] Dockerfile, and a workflow that builds the image and publishes it to the GitHub Container Registry (`ghcr.io`)
- [x] Deployment guide: `lnd.conf` notes, reverse proxy notes, and how to run Dunder both with Docker (the published image) and without it (the binary under a service manager)
- [x] Dependency audit in CI on a schedule, not on every push; the same job reports when `dashboard/.bun-version` is behind the latest Bun release
- [ ] Move the end-to-end harness's cluster start-up (`crates/e2e/src/lib.rs`: concurrent node start, time limits, cleanup that waits for Docker creates under way) into `spawn-lnd`, then delete the copy here
- [x] Cutover notes: pay out everything owed on the original instance, and ship the Blixt Wallet change, before switching
- [ ] Recovery after restoring an old database: today a person must compare the restored database with lnd by hand, and there is no admin action that marks a `settled` request as already paid out (see "What restoring an old backup means" in docs/deployment.md). Decide what Dunder should offer: at least a start-up mode that reports where lnd and the database disagree

## Lightning Box

Lightning Addresses for wallets, in the same process as the LSP. The design is in [docs/lightning-box.md](docs/lightning-box.md). Each milestone is one pull request.

### LB1. Crate, accounts and switches

- [x] `crates/lightning-box` in the workspace and in the default members, so its unit tests run in the normal test job; no dependency the workspace does not already have
- [x] Config section `lightningBox` (`enabled`, `domain`, `reservedAliases`), validated at startup; absent or `enabled: false` means off and no route exists (connection and custodial settings are added by LB2–LB4)
- [x] Database: the Lightning Box schema is SQL text exported by the crate and applied by Dunder's migration; `box_user`, and `box_setting` with the runtime pause flag, loaded at startup into a switch like the one for channel opening
- [x] Alias rules, and registration as a signed request: one alias per public key, a channel with Dunder's node required
- [x] `POST /api/v1/box/status` and `POST /api/v1/box/register`, documented in docs/api.md
- [x] End-to-end: a wallet with a channel registers; a wallet without a channel, a taken alias, a second alias for the same wallet and a replayed request are refused

### LB2. Wallet connection and forwarding

- [x] WebSocket server side written by hand (handshake, text with fragments, ping, pong, close; size limit on the whole message; masked frames only), tested against the examples in RFC 6455
- [x] `GET /api/v1/box/connect`: authentication by a signed answer to a challenge sent on that connection, one connection per wallet, its own limits on authenticated and not yet authenticated connections (an upgraded connection gives back its HTTP connection place), bounded writes, ping and idle close, closed on shutdown
- [x] `GET /.well-known/lnurlp/<name>` and `GET /api/v1/box/pay/<pay id>/wallet` (a random id stored with the user): forwarded to the connected wallet, answers matched per connection, 20 second limit, at most 16 waiting per wallet
- [x] Wallet answers checked against a fixed shape before they reach the payer
- [x] docs/api.md: the connection, its messages and the LNURL-pay endpoints, for the Blixt Wallet change
- [x] End-to-end: a payer gets the wallet's terms and invoice and pays it; an unauthenticated connection gets nothing; a wallet cannot answer a question put to another wallet; an oversized or malformed answer never reaches the payer; an offline wallet gives an error

### LB3. Custodial inbox: receiving

- [x] `box_payment` and its parts, with the allowed moves and the crediting rules enforced by the database
- [x] Dunder answers LNURL-pay itself for a wallet that is not connected (`/api/v1/box/pay/<pay id>/custodial`): row first, then `AddInvoice` with a preimage Dunder made and the user's public key in the memo; limits per user and in total, and a rate limit per client IP on custodial invoices
- [x] Dunder refuses to start with Lightning Box switched off while a balance or an unfinished payment exists
- [x] Second lnd permissions file for the custodial inbox, starting with `AddInvoice` and `DeleteCanceledInvoice`; the custodial end-to-end tests run on a macaroon baked from both files
- [x] One worker advances payments from lnd's invoice state, records the settled parts, waits for each to be final, credits or sends to `review`, and keeps resolving the pending parts of a payment in `review`
- [x] Balance in `status` and in the `ready` and `balance` messages
- [x] End-to-end: a payment to an offline wallet is credited once final; an invoice over the balance limit is refused; Dunder restarts between payment and credit

### LB4. Custodial inbox: withdrawing

This is where funds leave. The rules are in docs/lightning-box.md under "Custodial money rules".

- [x] `box_withdrawal` with its allowed moves, one in progress per user, and the balance check enforced by the database
- [x] `POST /api/v1/box/withdraw`: the invoice must be an ordinary one that pays the user's own node, have an amount within the balance, expire within the accepted window, and have a payment hash lnd has no payment for
- [x] `lightningBox.custodial.withdrawalsEnabled` and the withdrawals pause flag in `box_setting`; `DecodePayReq`, `SendPaymentV2` and `TrackPaymentV2` in the custodial permissions file
- [x] One worker owns every payout: mark as sent, `SendPaymentV2` with a zero fee limit and one part, record the final status; an unknown result is resolved with `TrackPaymentV2` and never by sending again; a status counts only if lnd's payment carries the same invoice and amount; a payment lnd does not know leaves the withdrawal `unknown`, its amount still taken from the balance, for an admin
- [x] Deployment guide: the procedure in docs/lightning-box.md under "Restoring a backup" (a restored database must never pay out again), and lnd's payment history must be kept for as long as the custodial inbox is in use
- [x] End-to-end: a withdrawal is paid and the balance drops by exactly that amount; an invoice for another node, an amount over the balance, the same invoice twice, an invoice lnd has already paid and two withdrawals at once are refused; Dunder restarts between marking as sent and the result; a withdrawal marked as sent that lnd has no payment for stays `unknown` across restarts with its amount still taken from the balance
- [x] End-to-end: what Dunder pays out to a user never exceeds what it finally received for that user

### LB5. Admin API

- [x] Pause and resume Lightning Box and withdrawals, persisted, recorded in `box_admin_action`
- [x] Users: paged list with search, detail with payments and withdrawals, connected or not; block, unblock, remove
- [x] Custodial: paged payments and withdrawals, credit a payment in `review`, record as failed a withdrawal lnd has no payment for
- [x] End-to-end: `fail-withdrawal` is refused while lnd has the payment, while the invoice has not been expired long enough, and without the admin's two statements (lnd restarted, payment history intact), and returns the amount to the balance when allowed; a pause stops registration, forwarding and payouts
- [x] Overview: switch states, users, connected wallets, total owed, payments in review, withdrawals with an unknown result, forwarding counts since start
- [x] Daily statistics: registrations, custodial payments, withdrawals
- [x] docs/admin-api.md

### LB6. Admin dashboard

- [ ] Overview section with the two switches
- [ ] Users list and detail with block, unblock and remove
- [ ] Custodial payments and withdrawals, crediting a payment in review, and failing a withdrawal lnd has no payment for
- [ ] Daily statistics: registrations, custodial payments, withdrawals

### LB7. Operations

- [x] Deployment guide: the `lightningBox` config section, the reverse proxy route for `/.well-known/lnurlp/`, WebSocket pass-through, the open-file limit for many connections, the two macaroon permission files, backups now that Dunder holds balances
- [x] Read-only custodial audit command (`dunder box audit`) comparing a database copy with lnd's invoices, HTLC resolutions and payment history (correcting a restored database stays a manual settlement; see "Restoring a backup" in docs/lightning-box.md)
- [x] README and example config
- [x] Cutover notes: users of the original register again; nothing is migrated

## Open questions

- [ ] How to restrict the node to Blixt users
- [ ] The default numbers for B's pricing
