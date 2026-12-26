# Contributing

## Setup

You need [rustup](https://rustup.rs), which installs the Rust version `rust-toolchain.toml` pins, [just](https://github.com/casey/just), [Vite+](https://viteplus.dev) with the Node.js version `.node-version` pins, and the system packages [Tauri's prerequisites](https://v2.tauri.app/start/prerequisites/) list for your platform. On Linux, the app and the ignored keychain test also need a running Secret Service, such as GNOME Keyring. Then run `just init` once to install the frontend packages and the cargo tools the checks use.

## Checking a change

Run `just ready` before you open a pull request. It formats the code and runs every lint, test, and check CI runs, and CI fails if it leaves a file changed, so commit what it formats.

`just` lists every recipe. `just dev` runs the app, and `just test` runs the tests and takes nextest's arguments, as in `just test -p jelly_core`.

## Pull requests

Pull requests are squash merged, and release notes come from their titles, so a title is `type(scope): subject`, as in `fix(electrum): retry a request after the server drops the connection`. The type is one of:

- `feat`: something new a user or a caller can do
- `fix`: a bug fix
- `perf`: a speedup with no change in behavior
- `refactor`: a code change with no change in behavior
- `test`: tests only
- `docs`: docs, comments, and agent instructions only
- `build`: Cargo, pnpm, Vite+, Tauri bundling, and toolchain configuration
- `ci`: GitHub workflows and actions
- `chore`: anything else, such as dependency bumps
- `revert`: undoing an earlier commit

The scope is a crate's directory name without `jelly_`, such as `core`, `engine`, `evm`, or `bitcoin_cash`, or `wallet` for `apps/wallet/src`, `app` for `apps/wallet/src-tauri`, `web` for `apps/web`, `icons` for `packages/icons`, `branding` for `packages/branding`, `deps` for dependency bumps, or `repo` for root files and `.github`. Separate several with commas, as in `fix(utxo,bitcoin): ...`.

Put `!` before the colon when existing installs have to migrate, such as for a new database schema, vault format, or persisted document: `feat(store)!: ...`.

## License

Jelly is under the [MIT license](LICENSE), and by opening a pull request you license your contribution under it too. A crate or npm package the app ships needs a license that `about.toml` accepts, which `just notices` checks while it writes the third-party notices every release carries. A third-party file committed to the repository keeps its license text beside it, as the fonts and the TRON protocol definitions do, and the chain, token, and platform logos are trademarks of their owners.
