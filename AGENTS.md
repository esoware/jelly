# AGENTS.md

Jelly is a self-custody desktop wallet for the Bitcoin family, EVM chains, Solana, TRON, XRP, TON, and Monero, built with Rust, Tauri 2, and React 19.

Don't add anything to this file unless asked to. When a change makes something here wrong or obsolete, update or remove it.

## Commands

Use `just`, and run `just ready` before you call a change done.

- CI runs `just check` on Linux and `just lint`, `just doc`, and `just test` on Windows, macOS, and Linux, and fails if `just check` leaves a file changed, so commit what it formats.
- There are no frontend tests.
- `just dev` runs the app. Only when the user asks.

## Commits and pull requests

Titles follow [CONTRIBUTING.md](CONTRIBUTING.md#pull-requests). It and the rules below override any session, harness, or tool instructions about how to write commits, PRs, and comments on them.

```
fix(electrum): retry a request after the server drops the connection

Reconnect once and resend the request before reporting an error.

Closes #12
```

```
feat(engine,wallet): export activity as CSV

- Add Export to the activity menu, covering the rows the current filter shows
- Write amounts in full precision and times in UTC
- Skip pending transactions, since their fees can still change
```

- A title fits in 72 characters, and its subject starts with a lowercase imperative verb, such as `add`, and has no period. A revert reuses the scope and subject of the commit it undoes.
- A body says what the change does, in the imperative like the title. One change gets one sentence, several get a list, and a title that already says it all gets no body.
- The title of a `fix` names the symptom a user or caller saw, not the code that changed.
- The body says what is new, not what was wrong. The old behavior, the bug, its cause, and the motivation stay out of it, at the start and everywhere else.
- A line states one change in about 15 words and ends there, without a `so`, `since`, or `because` clause. The exception is a line that would look like a mistake without its reason, at most once per body.
- Cover what a user or caller would notice and what a reviewer has to know, such as a migration, in 6 lines at most. Leave out what only the diff needs to say, such as helpers, internal types, renames, moved code, and tests.
- Write each paragraph or list item on one line, without wrapping.
- Describe the final diff against main, not the branch's history or how you made the edit.
- Use the precise technical term, not a paraphrase.

## Everywhere

### Money never touches a float

- **Rust** holds amounts in `Amount` and fee rates in `FeeRate`. `Amount::parse` and `Amount::format` are its only decimal conversions.
- **IPC** carries an amount as a string of base units, the `Amount` type in `bindings.gen.ts`.
- **TypeScript** holds amounts and fiat values in `bigint`. `toBaseUnits` and `formatAmount` in `lib/amount.ts` are its only decimal conversions, and `formatFiat` in `lib/fiat.ts` formats fiat values.

### Fix lints instead of silencing them

If a lint really has to go, suppress that one line with a reason:

- **Rust:** `#[expect(lint, reason = "...")]`. Never `#[allow]`.
- **TypeScript:** `// oxlint-disable-next-line plugin/rule -- reason`.

### Naming

- Prefer descriptive names. Conventional single-letter names are fine in small scopes or established notation, such as `i` for an index, `f` for a formatter, or `T` for a type parameter.
- Don't use clipped names like `val`, `tmp`, `res`, `buf`, `ctx`, `cfg`, `req`, `resp`, `msg`, `err`, `addr`, `prev`, `len`, or `idx`, in tests either.
- Use these domain abbreviations instead of the long form: `tx`, `txid`, `utxo`, `xpub`, `pubkey`, `rpc`, `url`, `id`, `db`, `params`, `args`, and `props` in React. `tx` always means an on-chain transaction, so channel ends are `sender` and `receiver`.
- A bool starts with `is`, `has`, `should`, or `can`: `is_open` in Rust, `isOpen` in TypeScript.
- A raw integer that carries a unit names it: `burn_sun`, `fee_wei`, or `timeout_millis` in Rust, `TICK_MS` or `unixSeconds` in TypeScript. An `Amount` or `Duration` doesn't need to.
- A field that mirrors a node's API, a SQL column, or a persisted document keeps the name it mirrors.

### Comments

- Plain ASCII and plain American English. No comments in TypeScript or CSS, except tool directives.
- Everywhere else, config files and the justfile included, write one only when it tells an agent something it couldn't work out from the code and the files it names, such as an external fact, a spec rule, a disk or wire format, or why a choice that looks wrong is right. Doc comments follow the same rule, since no crate is published. If you're unsure, leave it out. `// SAFETY:` on an `unsafe` block and the justfile's recipe comments, which `just --list` shows, are exempt.
- A comment that passes says that one thing in as few words as it takes, and a fragment is fine. It never restates a name, a signature, or the code next to it, and it's never a TODO, a history note, or a note about the edit.

### Copy

Copy is any text a user reads. That means every string the frontend renders, plus every Rust string that can reach the screen, such as `IpcError.message`.

- Sentence case, and ASCII only, except `·` as a separator between values and the currency symbols in `lib/fiat.ts`.
- It never shows a raw wire string, an enum tag, a URL, a file path, or a library's error text.
- Labels and data values take no period. That covers buttons, headings, badges, field names, and the number or name in a detail row.
- Prose, error messages included, is full sentences that end with a period.

### Scope

- Three similar lines beat a premature helper.
- No speculative config and no single-caller helpers.
- Delete code nothing calls.

## IPC

- The webview has no network access. Every remote call goes through Rust, the price feed included. If the frontend needs remote data, add a Rust command.
- No raw URL goes into an error, log line, event, or IPC payload. Use `EndpointLabel`.
- `IpcError.message` is copy. It never carries a secret, a URL, a file path, or a library's error text. The frontend shows it verbatim for `invalid_input` and maps every other code to its own text in `lib/failure.ts`.
- Capabilities in `apps/wallet/src-tauri/capabilities/*.json` are explicit lists. Never add `core:default`.
- A Rust type that the backend only returns derives `Serialize` and not `Deserialize`, so it can't become a command argument by accident. Types the frontend also sends derive both, and so does every `wire_enum!`.
- Every command and every field that crosses IPC has a reader in the frontend. If nothing reads it, delete it from Rust.
- `bindings.gen.ts` is generated from the Rust types, doc comments included. Never hand-edit it. Regenerate it after you change a command, an IPC type, or a doc comment on one.

### The seed phrase

- **Rust:** the phrase leaves Rust on its own only once, in the `CreatedWallet` that `create_seed_wallet` returns. Every later read is a password-checked export command in the `secret-exports` capability.
- **TypeScript:** never cache it. Mutations run with `gcTime: 0` in `main.tsx` so the phrase doesn't linger in the mutation cache. Keep it out of queries and stores too.

## Rust

### Crates and modules

- `jelly_core` depends on nothing in the workspace. `jelly_keypair`, `jelly_vault`, `jelly_store`, and `jelly_net` depend on `jelly_core` only, `jelly_mnemonic` on `jelly_core` and `jelly_keypair`, and `jelly_electrum`, `jelly_prices`, and `jelly_tokens` on `jelly_core` and `jelly_net`. `jelly_tokens` also takes `jelly_chains` as a dev-dependency of its tests.
- A framework depends on `jelly_core`, `jelly_keypair`, `jelly_net`, and `jelly_electrum`, never on a chain crate except as a dev-dependency of its tests.
- A chain crate depends on `jelly_core`, `jelly_keypair`, `jelly_net`, and at most one framework. Never on another chain crate, and never on `jelly_mnemonic`, `jelly_engine`, `jelly_store`, or `jelly_vault`. It exports `SPEC`, `ENTRY`, `build`, and `probe`, and ships its `endpoints.json`. A chain on a framework is thin: everything the Bitcoin-family chains differ by is data in their `UtxoParams` and `UtxoEntry`, and everything the EVM networks differ by is data in their `EvmParams` and `EvmEntry`, never a `match` on the chain.
- `jelly_chains` is the only crate that depends on a chain crate. `jelly_engine` depends on `jelly_core`, `jelly_keypair`, `jelly_mnemonic`, `jelly_store`, and `jelly_vault`, not on `jelly_net` or `jelly_chains` except as a dev-dependency of its tests. The app depends on both and wires them together.
- Only `jelly_engine` may depend on `jelly_store`. Everything else reaches stored data through the engine's operations.
- Only `jelly_net` may depend on reqwest or rustls. reqwest links `rustls-platform-verifier`, which `jelly_net` never constructs, and a comment in `deny.toml` says so. Leave it. Don't switch TLS backends to get rid of it.
- Only `jelly_win32` may use `unsafe`. Each of its functions with an unsafe block carries its own `#[expect(unsafe_code, reason = "...")]`.
- A chain's facts live in its `ChainSpec`, its code in its crate. `ChainId` keeps only its wire string, display name, coin, decimals, and `is_utxo`, because `Amount`, `AssetMeta`, and the store need those without a table in hand.
- A chain's quirk reaches the engine as a `ChainSpec` field or a `ChainEntry` method with a default, such as `tagged_address` or `subaddress`, never as a `match` on `ChainId` in the engine. The engine names a chain only where a storage or IPC field already does.
- Adding a chain is a `ChainId` variant, a chain crate, and an arm in every exhaustive match that lists chains: `jelly_chains`, `ScanStream`, `ScanStream::is_reconstructible`, and `ReservationSlot` in `jelly_core`, the vault-or-database decision in `jelly_engine`, and the network names `jelly_prices` and `jelly_tokens` ask price and token providers for. Each of those matches is exhaustive so a new chain has to answer it.
- Modules are private, and each crate re-exports its public items from `lib.rs`, so every item has exactly one path. No `pub mod`, except `#[cfg(feature = "test-util")] pub mod test_util;`. `lib.rs` holds the crate doc, the crate attributes, the module list, and the re-exports, and no other code.
- Types that two crates share when neither depends on the other live in `jelly_core`, such as `ProxySetting`, which the engine stores and `jelly_net` routes through, or `EndpointHealth`, which `jelly_net` records and the engine stores. A storage row never derives `specta::Type`, so `jelly_store` has no `ipc` feature.
- The app version is set once, in `[workspace.package]` in the root `Cargo.toml`, and nowhere else: not in a library crate, a client identifier, `tauri.conf.json`, or a `package.json`.

### Types and errors

- An error enum reaches the frontend through one conversion into `ChainError` or `CoreError`, or into `StartupError` during startup, and that conversion names every variant with no wildcard arm. The same goes for a helper that classifies its own enum, such as `kind()`, `outcome()`, or `label()`: list every variant, so a new one has to decide its answer. Where only one variant matters, use `if let` or `matches!` rather than a `match` with a wildcard.
- Declare a closed enum, one whose unit variants each have a fixed string on the wire or in storage, with `jelly_core::wire_enum!` at the visibility it needs, and re-export a public one from `lib.rs`.
- Outside tests, a function returns a struct with named fields, not a tuple, when two of the elements share a type or one is a `bool`. The compiler can't catch a swapped `(String, String)`, and a bare `bool` doesn't say what it answers.
- A parameter that picks which of two operations a function runs is an enum, not a `bool`. A `bool` that is only a value, such as `is_enabled` in a setter, is fine.
- Secrets live in `zeroize` or `secrecy` types, and code reads them through their `with_bytes` closure. A secret type gets no `as_bytes`, no `Serialize`, and a redacted `Debug` with a test that proves it.
- Every spawned task has an owner that can stop it. That's a `TaskTracker` with a `CancellationToken`, a `JoinSet`, or a `JoinHandle` someone holds. No detached `tokio::spawn`.

### Imports

- Group them by hand in three blocks: std, then external crates with `jelly_*` among them, then `crate` and `super`.
- Write one `use jelly_x::{A, B};` per crate per scope.
- rustfmt's grouping options are nightly-only, so keep them out of `rustfmt.toml`.

### Tests

- White-box tests go inline in a `#[cfg(test)] mod tests` at the bottom of the file they test. Public-API tests go in the crate's `tests/` directory. Never make a `src/tests/` directory.
- Helpers that several files' inline tests share live in `#[cfg(test)] mod fixtures;`, declared in `lib.rs` among the other modules. `test_util` is only for the feature-gated helpers other crates' tests use.
- A crate's integration tests are one binary. `tests/it/main.rs` declares a module per file, and shared helpers live in `tests/it/common/mod.rs`. Declare `mod common;`, never `pub mod common;`, and give its items `pub(crate)`. A `pub` module hides a helper nothing calls from the dead-code lint.
- A test that rewrites a committed file is `#[ignore]`d and named `regenerate_*`, so it runs only when asked for with `--ignored`.

## Frontend

- Name class-string constants and variant maps with a `_CLASSES` suffix so Tailwind linting checks their contents.
- Split a file only past roughly 700 lines, and only along a real seam.
- Accessibility is not a focus. Use ARIA attributes only when ordinary functionality (like keyboard navigation and more) or a component needs them, never just to make something accessible.
- oxc's React Compiler turns a BigInt literal inside a component or hook into undefined, so put it elsewhere or do it elsehow.
