# Dunder

Dunder is a Lightning Service Provider (LSP) for [Blixt Wallet](https://blixtwallet.github.io). It runs next to an [lnd](https://github.com/lightningnetwork/lnd) node and opens channels to wallets in exchange for a fee. The same process can also run **Lightning Box**, giving wallets Lightning Addresses (`alias@domain`) via WebSocket forwarding and an optional custodial inbox.

- [What it does](#what-it-does)
- [How a sale works](#how-a-sale-works)
- [Status](#status)
- [Requirements](#requirements)
- [Quick start](#quick-start)
- [Configuration](#configuration)
- [Setting up lnd](#setting-up-lnd)
- [Reverse proxy](#reverse-proxy)
- [Admins](#admins)
- [Development](#development)
- [Documentation](#documentation)

## What it does

A new Lightning wallet has no channels, so it cannot receive payments. Dunder opens a channel to the wallet for a fee. It sells two things:

- **Receive on demand.** Someone pays the wallet user. Dunder keeps its fee from that payment and opens a channel to the wallet with the rest already on the wallet's side.
- **Buy a channel.** The wallet user pays Dunder a fee and gets an empty channel to receive into.
- **Lightning Box (optional).** Gives wallets with a channel a Lightning Address (`alias@domain`). When the wallet is connected over WebSocket, Dunder forwards LNURL-pay requests directly to it; when offline and the custodial inbox is enabled, Dunder receives the payment once final and holds the balance until the wallet withdraws to its own node. See [docs/lightning-box.md](docs/lightning-box.md).

## How a sale works

1. The wallet asks Dunder for an invoice. Dunder creates it, as a hold invoice on its own lnd node.
2. The payer pays the invoice. lnd holds the payment; nobody has been paid yet.
3. While the payment is held, Dunder checks that it can open the channel: the on-chain fee is within limits, the node has enough funds, and the payment leaves enough time.
4. If a check fails, Dunder cancels the invoice and the payer gets the money back.
5. If the checks pass, Dunder records its decision, takes the payment, and then opens the channel as soon as the wallet is connected.

Dunder always takes the payment before it opens the channel, and it never opens a channel twice for one payment. If it cannot tell whether a channel open went through, it asks lnd and waits; it does not try again blindly. [docs/design.md](docs/design.md) explains each step and why.

## Status

Dunder is in development and has not been released.

| Part | State |
| --- | --- |
| Wallet API (register, purchase, status, claim) | Done |
| Payment handling with hold invoices | Done |
| Channel opening and recovery after a crash | Done |
| Node policy (reject public-to-public forwards) | Done |
| Admin login and read-only admin API | Done |
| Admin actions: pause channel opening, record a refund, return a request from review | Done |
| Admin actions for channel opens and payments that need a person to decide | Done |
| Admin dashboard (web page) | Done |
| Deployment guide, container image, and restricted macaroon | Done (see [docs/deployment.md](docs/deployment.md)) |
| Lightning Box (accounts, WebSocket forwarding, custodial inbox, audit CLI) | Done (see [docs/lightning-box.md](docs/lightning-box.md)) |
| Lightning Box admin API and dashboard | In progress (see [TODO.md](TODO.md)) |

[TODO.md](TODO.md) has the full work list.

## Requirements

- **Rust** 1.99.0. `rustup` installs it from [rust-toolchain.toml](rust-toolchain.toml).
- **lnd** v0.21 or later, set up as described in [Setting up lnd](#setting-up-lnd). Dunder is tested against v0.21.8.
- **A reverse proxy** that terminates TLS. Dunder itself serves plain HTTP.
- **Docker**, to run the published container image or the end-to-end tests.
- **Bun** 1.4.4 or later (CI uses the version in [dashboard/.bun-version](dashboard/.bun-version)), only if you want to build the admin dashboard. Node.js and npm are not needed.

SQLite is built in; there is no database server to install.

## Quick start

```sh
# 1. Build
cargo build --release

# 2. Write your config
cp config.example.json config.json
# edit config.json: lnd paths, publicDomain, fees and limits

# 3. Run
./target/release/dunder --config config.json

# 4. Add the first admin (Dunder must have been started once)
./target/release/dunder --config config.json admin add <66-hex-pubkey> "<name>"
```

Dunder checks its lnd node at startup and refuses to start if something it depends on is missing. The log says what.

## Configuration

Dunder reads one JSON file. [config.example.json](config.example.json) lists every setting. A setting Dunder does not know is an error, so a typo cannot go unnoticed.

| Section | What it controls |
| --- | --- |
| `listenAddr` | Address and port Dunder listens on. |
| `publicDomain` | The public URL of this Dunder, as wallets and admins reach it. Write it the way a URL parser prints it: no default port, no leading zeros in the port. With an `http://` URL the admin API is switched off. |
| `databasePath` | The SQLite file. A relative path is taken from the config file's directory. The file is created readable by its owner only. |
| `logLevel` | How much is logged. |
| `lnd` | How to reach lnd: address, TLS certificate, macaroon, call timeout, and the node address given to wallets. |
| `onChainFee` | The highest on-chain fee and fee rate Dunder will pay to open a channel, and how much of that fee the user pays. |
| `receive` | The receive-on-demand product: on or off, payment size limits, and extra channel capacity. |
| `purchase` | The buy-a-channel product: on or off, channel size limits, and the price. |
| `channel` | Whether channels are opened at all, and whether they are zero-conf and taproot. |
| `invoice` | Invoice expiry, and how long and under what conditions a payment may be held. |
| `limits` | Rate limits per wallet and per IP address, the cap on unpaid requests, and the list of trusted proxies. |
| `nodePolicy` | Whether Dunder rejects forwards between two public channels. |
| `dashboard` | Optional. Directory of built static files (`dir`) served at `/admin/`. Omit to disable serving the web dashboard. |
| `lightningBox` | Optional. Lightning Addresses (`enabled`, optional bare `domain` defaulting to `publicDomain`'s host, `reservedAliases`, `maxConnections`, default 10,000, and optional `custodial` inbox limits, `withdrawalsEnabled`, expiry, and rate limit). Omit or set `enabled: false` to disable. |

Run one Dunder per database. A running Dunder locks its database, and a second one refuses to start.

## Setting up lnd

Dunder needs lnd configured in a certain way. It checks what it can at startup.

**Required**

- `store-final-htlc-resolutions=true`. Dunder refuses to start without it.
- If `channel.zeroConf` is `true`: `--protocol.option-scid-alias` and `--protocol.zero-conf`.
- If `channel.taproot` is `true`: `--protocol.simple-taproot-chans`. If it is `false`, leave anchor channels on (do not pass `--protocol.no-anchors`).

**Leave off**

- `gc-canceled-invoices-on-startup` and `gc-canceled-invoices-on-the-fly`. Dunder reads a cancelled invoice to learn that the payer was refunded.
- `--requireinterceptor`. With it, every forward stalls or fails whenever Dunder is down, including payments to wallets' own channels. Without it, lnd forwards normally while Dunder is away.

**Also**

- Keep several confirmed coins in lnd's wallet. Dunder only spends confirmed coins, so the change from one channel open cannot fund the next until it confirms.
- Keep lnd's clock and Dunder's clock in step. Running both on the same host is enough.
- Leave `max-commit-fee-rate-anchors` at its default of 10 sat/vB. If you raise it, raise `receive.extraChannelCapacitySat` too: 281 sat for each sat/vB, plus 2,000 sat.
- Run Dunder with a restricted macaroon baked from [deploy/lnd-macaroon-permissions.txt](deploy/lnd-macaroon-permissions.txt) (plus [deploy/lnd-macaroon-permissions-custodial.txt](deploy/lnd-macaroon-permissions-custodial.txt) if `lightningBox.custodial.enabled` is true) rather than `admin.macaroon`. For read-only custodial audits (`dunder box audit`), bake a separate macaroon on demand from [deploy/lnd-macaroon-permissions-audit.txt](deploy/lnd-macaroon-permissions-audit.txt). See [docs/deployment.md](docs/deployment.md) for the exact `lncli bakemacaroon` commands and full setup instructions.

## Reverse proxy

Put a TLS-terminating reverse proxy in front of Dunder and list its address in `limits.trustedProxies`.

The proxy must set `X-Forwarded-Proto` itself on every request and must not pass on a value sent by the client. Dunder refuses every admin request that did not arrive over HTTPS through a trusted proxy.

## Admins

Admins are identified by a Lightning wallet key. They log in by scanning a QR code with their wallet (LNURL-auth); there are no passwords.

Manage admins from the command line. These commands can be run while Dunder is running:

```sh
./target/release/dunder --config config.json admin add <66-hex-pubkey> "<name>"
./target/release/dunder --config config.json admin list
./target/release/dunder --config config.json admin remove <66-hex-pubkey>
./target/release/dunder --config config.json box audit [--database <path>] [--macaroon <path>]
```

To find the key your wallet uses, start a login and scan the code before you are an admin. Dunder refuses the login and prints the key in its log; add that key with `admin add`. Removing an admin ends their sessions at once.

What an admin can do today, through the admin API:

- see requests, payments, channel opens and what Dunder owes;
- pause and resume channel opening (a pause survives a restart);
- record a refund that was paid by hand;
- return a request that was set aside for review, once the money is confirmed to be there.

Every action is written to a log that cannot be changed, with who did it and when. The HTTP API is described in [docs/admin-api.md](docs/admin-api.md).

### Admin dashboard

To build the web dashboard and serve it from Dunder at `/admin/`:

```sh
cd dashboard
bun install --frozen-lockfile --ignore-scripts
bun run build
```

Then add `"dashboard": { "dir": "./dashboard/dist" }` (or the absolute path to `dist`) to `config.json` and start Dunder. The example config leaves it out, so Dunder runs without the dashboard until you add it. Dunder loads the directory into memory once at startup; restart Dunder after rebuilding the dashboard.

Keep that directory writable only by you: whoever can change its files decides what runs in an admin's browser.

## Development

```sh
cargo build                                   # build
cargo fmt --all --check                       # formatting
cargo clippy --all-targets -- -D warnings     # lints
cargo test                                    # unit tests
cargo test -p dunder-e2e                      # end-to-end tests, needs Docker

# Dashboard (in dashboard/)
bun install --frozen-lockfile --ignore-scripts  # install pinned packages
bun run typecheck                             # TypeScript type check
bun test                                      # unit tests
bun run build                                 # production static build
```

The end-to-end tests start real `bitcoind` and `lnd` nodes in Docker and run whole sales against them, including attempts to get paid twice or to get a channel without paying.

Layout:

| Path | Contents |
| --- | --- |
| `crates/dunder` | The service. |
| `crates/dunder/migrations` | The database schema. |
| `crates/lightning-box` | Lightning Box rules, protocol, WebSocket, and SQLite schema. |
| `crates/e2e` | End-to-end tests. |
| `dashboard` | Admin web dashboard (SolidJS 2 and Vite). |
| `deploy` | Restricted lnd macaroon permissions, Compose file, and systemd unit. |
| `docs` | Design notes, API references, and deployment guide. |

Changes land through pull requests against `master`. [AGENTS.md](AGENTS.md) has the rules for working on the code, in particular for anything that handles money.

## Documentation

- [docs/design.md](docs/design.md): how Dunder works and why.
- [docs/lightning-box.md](docs/lightning-box.md): how Lightning Box (Lightning Addresses and custodial inbox) works and why.
- [docs/deployment.md](docs/deployment.md): how to deploy Dunder (with or without Docker), bake the restricted macaroons, audit custodial balances, and cut over from the originals.
- [docs/api.md](docs/api.md): the API wallets use.
- [docs/admin-api.md](docs/admin-api.md): the API admins use.
- [TODO.md](TODO.md): what is done and what is left.
