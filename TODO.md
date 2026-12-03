# To-do

The work list for the Rust rewrite. The design behind it is in [docs/design.md](docs/design.md). "A" is receive on demand and "B" is buy a channel.

## 0. Foundations

- [ ] Cargo workspace: `dunder` (binary) and a separate `e2e` crate, so `spawn-lnd`'s Docker and HTTP dependencies never compile in the normal test job
- [ ] Pin the Rust toolchain
- [ ] Use one version of `lnd_grpc_rust` everywhere (`spawn-lnd` depends on 2.15; the latest is 2.16.0)
- [ ] Choose the minimal stack. Proposed: tokio, axum, `rusqlite` with bundled SQLite, serde and serde_json. Hex, rate limiting and caches written by hand
- [ ] Config file, validated at startup: fee ceilings, fee subsidy, minimum payment multiplier, maximum payment, zero-conf, taproot, rate limits, trusted proxy, B's size limits and pricing, an on/off switch each for A and B
- [ ] lnd client wrapper: connect, timeouts, streams that reconnect

## 1. Database

- [ ] `channel_request`: kind (A or B), wallet pubkey, invoice hash, invoice amount, fee, channel size, pushed amount, state, timestamps. Fee, size and pushed amount are fixed at registration
- [ ] `channel_open_attempt`, `admin`, `admin_session`
- [ ] Amounts as integers in millisatoshi
- [ ] One active open attempt per wallet, enforced by a unique index
- [ ] Request states: registered → accepted → settled → opening → opened, or cancelled, or owed
- [ ] Migrations embedded in the binary, with a test

## 2. Hold-invoice flow

- [ ] `/register` (A) and `/purchase` (B): verify the signature, limits, fee ceiling, wallet connected, on-chain balance; create the hold invoice; return it
- [ ] Invoice subscription: when a payment is held, run the checks again; cancel on failure, otherwise record, settle and open
- [ ] Watchdog: cancel any invoice held longer than a set time without a recorded decision to settle
- [ ] On restart, compare every unfinished request with lnd's invoice state
- [ ] Confirm by end-to-end test that lnd handles multi-part payments, cancels a held payment before it expires, and claims a settled payment on-chain if the payer stalls

## 3. Channel opening

This is where funds move. Port the original's logic with care.

- [ ] Reserve → mark as sent → `OpenChannelSync` → finalize, with a memo that names the attempt
- [ ] Unknown results: never retry blind. Look for the memo, compare against the channel baseline, release only after lnd's funding timeout
- [ ] Private channel. Size and pushed amount come from the request
- [ ] Zero-conf and taproot options
- [ ] Guards: on/off switch, fee ceiling, balance minus anchor reserve, no other pending channel to the peer, backoff after failures
- [ ] Owed payouts: `/claim`, retry when the wallet reconnects (rate limited), background loop
- [ ] B: an admin can mark an owed channel as refunded

## 4. Wallet API

- [ ] `service-status` (including B's price and size limits), `register`, `purchase`, `check-status`, `claim`, `getInfo`, `estimateFee` (cached for 30 seconds)
- [ ] Signed requests: endpoint, domain, timestamp within 30 seconds, nonce accepted once
- [ ] Rate limits: per wallet pubkey, per client IP behind a trusted proxy, cap on unpaid requests per wallet
- [ ] CORS on the wallet API only, never on admin

## 5. Node policy

- [ ] Reject public-to-public forwards with a small interceptor: no state, no money, lets a forward through when it cannot tell
- [ ] Blixt users only: parked, see docs/design.md

## 6. Admin

- [ ] Login with LNURL-auth; sessions with idle and absolute timeouts; same-origin checks; Secure cookie
- [ ] Command to create the first admin
- [ ] API: requests, open attempts (with a safe cancel for stuck ones), pending channels, owed payouts, admins, on/off switch state
- [ ] Dashboard in SolidJS and Vite, built to static files and served by Dunder. Confirm SolidJS 2.0 is a stable release before pinning it
- [ ] Views: owed-payout warning, charts of requests and opens by kind, on-chain balance, the lists above

## 7. Tests

- [ ] Unit: request state machine, fee maths, signed-request parsing, rate limits
- [ ] End-to-end with `spawn-lnd` (payer → Dunder → wallet):
  - [ ] A: single payment, multi-part payment
  - [ ] B: purchase paid and channel opened
  - [ ] Refunds: wallet offline, fee above the ceiling, underpayment, expired invoice
  - [ ] Failures: wallet rejects the channel, Dunder restarts mid-flow, lnd restarts mid-flow
- [ ] A test that Dunder's balance never drops without a matching settled invoice

## 8. CI

- [ ] Separate jobs for format and lint, unit tests, end-to-end tests and frontend, each run only when relevant files change
- [ ] Cache keyed on `Cargo.lock`, a fast linker, trimmed debug info, `cargo-nextest`
- [ ] Cache the bitcoind and lnd Docker images for end-to-end tests
- [ ] Dependency audit on a schedule, not on every push

## 9. Operations and cutover

- [ ] Restricted lnd macaroon: list the RPCs Dunder calls
- [ ] `lnd.conf` notes, reverse proxy notes, Dockerfile
- [ ] Cutover: pay out everything owed on the original instance, and ship the Blixt Wallet change, before switching

## Open questions

- [ ] Pricing for B
- [ ] Refund process for B
- [ ] How to restrict the node to Blixt users
