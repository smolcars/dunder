# Dunder: notes for coding agents

Dunder is a Lightning Service Provider for Blixt Wallet, built on lnd. This repository is a Rust rewrite of [hsjoberg/dunder-lsp](https://github.com/hsjoberg/dunder-lsp) (TypeScript). It is not a drop-in replacement.

There is no code yet. When the Cargo workspace is created, add the build, test and lint commands to this file.

## Read first

- [docs/design.md](docs/design.md): how the new version works, what was decided and what is still open.
- [TODO.md](TODO.md): the work list. Tick items off as they land.

## Priorities, in order

1. **Security.** Dunder must never lose funds. A code path where Dunder pays out (opens a channel with a pushed amount) before it is certain of being paid is a bug, whatever else it achieves.
2. **Few dependencies.** Add a crate only when it is really needed. Write small things by hand (hex, rate limiting, caches) instead of pulling in a crate. Say why in the commit message when you add one.
3. **Fast CI.** Before adding a CI step, check what it costs in time. Keep caching working.

## Rules for money-handling code

- Order of operations is fixed: check while the invoice is held, record the decision in the database, settle, then open the channel. See docs/design.md.
- Write the decision to the database before the lnd call that acts on it, so a crash at any point can be recovered from.
- Never retry a channel open whose result is unknown. Find out from lnd what happened first.
- Amounts are integers in millisatoshi. No floating point for money.
- Each money-handling change needs a test, and an end-to-end test where it involves lnd.

## Decided stack

- Rust, with `lnd_grpc_rust` as the lnd client.
- End-to-end tests use [`spawn-lnd`](https://github.com/niteshbalusu11/spawn-lnd), in a separate crate so its dependencies do not compile in the normal test job.
- SQLite for storage, with a new schema.
- Admin dashboard in SolidJS, built to static files.

Storage uses `rusqlite` with bundled SQLite. Config is one JSON file. For anything else, first check whether a crate already in the dependency tree does the job.

## Testing

The aim is correctness, not a coverage number.

- Write a unit test only when it covers something important: money maths, state transitions, parsing of untrusted input, a bug that was found. Do not write tests for the sake of having them.
- End-to-end scenarios against real lnd nodes are the most valuable tests here. Keep them few. Each scenario covers the correct case and a bad case: an attempt to steal money or to exploit a weakness.
- A test that only repeats the implementation, or checks that a mock was called, is not worth having.

## Working in this repository

- The default branch is `master`. Work lands through pull requests: one branch per milestone in TODO.md, reviewed, then squash-merged once CI passes.
- The original TypeScript code is the reference when porting behaviour. Clone https://github.com/hsjoberg/dunder-lsp outside this repository and read it; do not copy its structure.
- Keep the docs in step with the code: a change that makes docs/design.md or TODO.md wrong updates them in the same commit.
