# Dunder: notes for coding agents

Dunder is a Lightning Service Provider for Blixt Wallet, built on lnd. This repository is a Rust rewrite of [hsjoberg/dunder-lsp](https://github.com/hsjoberg/dunder-lsp) (TypeScript). It is not a drop-in replacement.

The same process also runs Lightning Box, a Rust rewrite of [hsjoberg/lightning-box](https://github.com/hsjoberg/lightning-box): Lightning Addresses for wallets, with an optional custodial inbox. Its rules live in `crates/lightning-box`; `crates/dunder` mounts them.

## Commands

- Build: `cargo build`
- Format check: `cargo fmt --all --check`
- Lint (default crates `dunder` and `lightning-box`): `cargo clippy --all-targets -- -D warnings`
- Unit tests (default crates `dunder` and `lightning-box`; does not compile `dunder-e2e`): `cargo test`
- End-to-end lint: `cargo clippy -p dunder-e2e --all-targets -- -D warnings`
- End-to-end tests (requires Docker): `cargo test -p dunder-e2e`
- Check for leftover e2e containers and networks: `docker ps -a --filter label=spawn-lnd=true` and `docker network ls --filter label=spawn-lnd=true`
- Dashboard install (in `dashboard/`): `bun install --frozen-lockfile --ignore-scripts`
- Dashboard typecheck (in `dashboard/`): `bun run typecheck`
- Dashboard unit tests (in `dashboard/`): `bun test`
- Dashboard build (in `dashboard/`): `bun run build`

## Read first

- [docs/design.md](docs/design.md): how the new version works, what was decided and what is still open.
- [docs/lightning-box.md](docs/lightning-box.md): the same for Lightning Box.
- [TODO.md](TODO.md): the work list. Tick items off as they land.

## Priorities, in order

1. **Security.** Dunder must never lose funds. A code path where Dunder pays out (opens a channel with a pushed amount, or pays a Lightning Box withdrawal) before it is certain of being paid is a bug, whatever else it achieves.
2. **Few dependencies.** Add a crate only when it is really needed. Write small things by hand (hex, rate limiting, caches) instead of pulling in a crate. Say why in the commit message when you add one.
3. **Fast CI.** Before adding a CI step, check what it costs in time. Keep caching working.

## Rules for money-handling code

- Order of operations is fixed: check while the invoice is held, record the decision in the database, settle, then open the channel. See docs/design.md.
- Write the decision to the database before the lnd call that acts on it, so a crash at any point can be recovered from.
- Never retry a channel open or a payout whose result is unknown. Find out from lnd what happened first.
- Amounts are integers: millisatoshi for Lightning payment amounts, satoshi for on-chain values, channel sizes and pushed amounts; every column and field name carries its unit (`_msat`, `_sat`). No floating point for money.
- Each money-handling change needs a test, and an end-to-end test where it involves lnd.

## Decided stack

- Rust, with `lnd_grpc_rust` as the lnd client.
- End-to-end tests use [`spawn-lnd`](https://github.com/niteshbalusu11/spawn-lnd), in a separate crate so its dependencies do not compile in the normal test job.
- SQLite for storage, with a new schema.
- Admin dashboard in SolidJS, built to static files.

The dashboard pins only `solid-js`, `@solidjs/web`, `vite`, `@solidjs/vite-plugin`, and `typescript` (installed with `bun install --frozen-lockfile --ignore-scripts`; Bun is the package manager, script runner and test runner, at the version in `dashboard/.bun-version`, and npm is not used); adding another package needs a clear reason because the dashboard runs with the admin's session.

Storage uses `rusqlite` with bundled SQLite (`STRICT` tables, embedded migrations tracked with `PRAGMA user_version`). Config is one JSON file parsed with `serde`/`serde_json` (`deny_unknown_fields`, camelCase). The HTTP server is `hyper` used directly with a hand-written router, and SHA-256 comes from `openssl`; both were already in the dependency tree via `lnd_grpc_rust`. Logging uses `log` with a hand-written stderr logger; OS randomness uses `getrandom` (already in the dependency tree); hex, RFC 3339/Unix time, CLI parsing, and error enums are written by hand. `lnd_grpc_rust` bundles `protoc` via `protoc-bin-vendored`. For anything else, first check whether a crate already in the dependency tree does the job.

## Coding standards

### Unit tests

Add a unit test only when it adds high value: it guards real behavior or a regression that would otherwise go unnoticed. Don't add low-value or low-quality tests that assert nothing meaningful.

You may write tests while working to reproduce or prove an issue, but those don't automatically belong in the PR; drop them unless they meet the bar above.

## Testing

The aim is correctness, not a coverage number.

- Write a unit test only when it covers something important: money maths, state transitions, parsing of untrusted input, a bug that was found. Do not write tests for the sake of having them.
- End-to-end scenarios against real lnd nodes are the most valuable tests here. Keep them few. Each scenario covers the correct case and a bad case: an attempt to steal money or to exploit a weakness.
- A test that only repeats the implementation, or checks that a mock was called, is not worth having.

## Working in this repository

- The default branch is `master`. Work lands through pull requests: one branch per milestone in TODO.md, reviewed, then squash-merged once CI passes.
- The original TypeScript code is the reference when porting behaviour. Clone https://github.com/hsjoberg/dunder-lsp (or https://github.com/hsjoberg/lightning-box) outside this repository and read it; do not copy its structure.
- Keep the docs in step with the code: a change that makes docs/design.md, docs/lightning-box.md or TODO.md wrong updates them in the same commit.
