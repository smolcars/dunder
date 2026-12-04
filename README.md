# Dunder

Dunder is a Lightning Service Provider (LSP) for [Blixt Wallet](https://blixtwallet.github.io), built on lnd. This repository is a rewrite in Rust of the original TypeScript version, [hsjoberg/dunder-lsp](https://github.com/hsjoberg/dunder-lsp).

**Status: in development (M1 foundations and M2 wallet API complete).** See [TODO.md](TODO.md) for the work list, [docs/design.md](docs/design.md) for the design, and [docs/api.md](docs/api.md) for the wallet API.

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

Copy [config.example.json](config.example.json), adjust the lnd paths and policy values for your node, and ensure lnd is started with `store-final-htlc-resolutions=true`. A relative `databasePath` is resolved against the config file's directory (the database file is created with mode `0600`). Dunder serves plain HTTP and must run behind a TLS-terminating reverse proxy listed in `limits.trustedProxies`:

```sh
cargo build --release
./target/release/dunder --config config.json
```
