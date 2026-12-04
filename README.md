# Dunder

Dunder is a Lightning Service Provider (LSP) for [Blixt Wallet](https://blixtwallet.github.io), built on lnd. This repository is a rewrite in Rust of the original TypeScript version, [hsjoberg/dunder-lsp](https://github.com/hsjoberg/dunder-lsp).

**Status: in development (M1 foundations, M2 wallet API, M3 payment handling, M4 channel opening, M5 node policy, M6a admin auth & read-only API, and M6b admin pause/refund/review actions complete).** See [TODO.md](TODO.md) for the work list, [docs/design.md](docs/design.md) for the design, [docs/api.md](docs/api.md) for the wallet API, and [docs/admin-api.md](docs/admin-api.md) for the admin API.

## What it does

A new Lightning wallet has no channels, so it cannot receive payments. Dunder opens a channel to the wallet in exchange for a fee. It offers two products:

- **Receive on demand.** Someone pays the wallet user. Dunder takes its fee out of that payment and opens a channel to the wallet with the rest already on the wallet's side.
- **Buy a channel.** The wallet user pays Dunder a fee and gets an empty channel they can receive into.

In both cases Dunder creates the invoice and holds the payment until it has checked that it can open the channel. If it cannot, it cancels the invoice and the payer gets their money back.

## Goals

1. **Security.** Dunder must never lose funds.
2. **Few dependencies.** A crate is added only when it is really needed.
3. **Fast CI.** Good caching, and jobs that only run when relevant files change.

## What changes from the original

- Payments are received with a hold invoice instead of an HTLC interceptor.
- The database schema is new; this is not a drop-in replacement.
- The admin dashboard is rebuilt as a small SolidJS app.
- The wallet API changes, so Blixt Wallet needs a matching update.

## Run it

Copy [config.example.json](config.example.json) and adjust the lnd paths and policy values for your node. A relative `databasePath` is resolved against the config file's directory. The database file is created with mode `0600`.

What Dunder needs around it:

- lnd v0.21 or later. Dunder is tested against v0.21.8 and relies on how that version reports invoices, channel-open failures and intercepted forwards.
- lnd started with `store-final-htlc-resolutions=true`. Dunder refuses to start without it.
- Matching lnd protocol flags for the configured channel options (Dunder verifies `GetInfo.features` at startup and refuses to start if a required feature is missing):
  - When `channel.zeroConf` is `true`: start lnd with `--protocol.option-scid-alias` and `--protocol.zero-conf` (both are required; `zero-conf` depends on `option-scid-alias`).
  - When `channel.taproot` is `true`: start lnd with `--protocol.simple-taproot-chans`.
  - When `channel.taproot` is `false`: leave anchor commitments enabled (do not pass `--protocol.no-anchors`).
- Several confirmed UTXOs in lnd's `default` wallet account. Dunder opens channels with `min_confs = 1` and `spend_unconfirmed = false`, so the change output of one channel open cannot be spent again until it confirms. Keeping multiple confirmed coins prevents back-to-back channel opens from stalling on unconfirmed change.
- lnd must keep cancelled invoices: leave `gc-canceled-invoices-on-startup` and `gc-canceled-invoices-on-the-fly` off. Dunder learns that a payer was refunded by reading the cancelled invoice.
- lnd's clock and Dunder's in step (run them on the same host, or keep both synchronised). Dunder cancels a payment held longer than `invoice.maxHoldSecs`, measured from lnd's timestamp.
- One Dunder process per database. A running Dunder holds a lock on a `.lock` file beside the database (named after the database file's real path, if `databasePath` is a symlink), and a second one refuses to start.
- lnd's `max-commit-fee-rate-anchors` left at its default of 10 sat/vB. If you raise it, raise `receive.extraChannelCapacitySat` as well: allow 281 sat for each sat/vB, plus 2,000 sat.
- Do **not** run lnd with `--requireinterceptor`. When `nodePolicy.rejectPublicToPublicForwards` is `true`, Dunder registers a small HTLC interceptor solely to reject public-to-public forwards; with `--requireinterceptor`, every forward (including payments to wallet users' private channels) would stall or fail whenever Dunder is down or disconnected. Without it, lnd forwards normally while Dunder is away. Set `nodePolicy.rejectPublicToPublicForwards` to `false` to disable the interceptor altogether.
- A TLS-terminating reverse proxy in front, listed in `limits.trustedProxies`. Dunder serves plain HTTP. The proxy must set `X-Forwarded-Proto` itself on every request and must not pass a client's value through; every `/admin/api/` request (including the wallet callback) is refused without `X-Forwarded-Proto: https` from a trusted proxy. If `publicDomain` uses `http://`, the admin API is disabled (the wallet API keeps working).
- `publicDomain` written the way a URL parser prints it: no default port, no leading zeros in the port, an IP address in its usual full form.

```sh
cargo build --release
./target/release/dunder --config config.json
```

### Managing admins

The first admin can only be added from the command line. These commands work on the `databasePath` configured in `config.json` and can run safely beside a running Dunder process (they do not acquire Dunder's `.lock` file and rely on SQLite WAL locking). The database must already exist: start Dunder once first.

```sh
./target/release/dunder --config config.json admin add <66-hex-pubkey> "<name>"
./target/release/dunder --config config.json admin list
./target/release/dunder --config config.json admin remove <66-hex-pubkey>
```

To discover your wallet's LNURL-auth linking key for the first `admin add`, start a login and scan the QR code: Dunder rejects the unknown key, logs the verified public key at `info` level, and returns it to the wallet. Removing an admin deletes their active sessions immediately.
