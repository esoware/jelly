#!/usr/bin/env -S just --justfile

set windows-shell := ["powershell.exe", "-NoLogo", "-Command"]
set shell := ["bash", "-cu"]

_default:
    @just --list -u

alias r := ready
alias t := test
alias f := fmt

# Install the frontend packages and the cargo tools
init:
    vp install
    cargo install --locked cargo-nextest@0.9.148 cargo-deny@0.20.2 cargo-shear@1.14.0 zizmor@1.31.1
    cargo install --locked --features cli cargo-about@0.9.2

# Run the app with Vite serving the frontend
dev:
    vp -C apps/wallet exec tauri dev

# Run the website with Vite
web:
    vp run jelly-web#dev

# Build the website into apps/web/dist
web-build:
    vp run jelly-web#build

# Build the website and serve the result with Vite
web-preview: web-build
    vp run jelly-web#preview

# Build the website and deploy it to jelly.cash
web-deploy: web-build
    vp -C apps/web exec cf deploy ./dist

# Build the release app with third-party notices, passing args to tauri build
build *args: notices
    vp -C apps/wallet exec tauri build --config src-tauri/tauri.notices.conf.json {{ args }}

# Regenerate and format everything, then run every check
ready:
    just check
    just lint
    just doc
    just test
    git status

# Regenerate and format everything, then run the checks that don't compile Rust
check:
    just icons
    just fmt
    cargo shear
    vp run check
    vp run knip
    zizmor --offline --pedantic .github
    vp run jelly-wallet#build
    just web-build
    just deny
    just notices

# Run the tests, passing args to nextest
test *args:
    cargo nextest run --workspace {{ args }}

# Change the code where a wrong operator costs money, and list what no test catches
mutants *args:
    cargo mutants --test-tool nextest --file crates/jelly_core/src/amount.rs --file 'crates/frameworks/jelly_utxo/src/{select,fee,weight,claim}.rs' --file 'crates/frameworks/jelly_evm/src/{fee,ledger}.rs' --file crates/chains/jelly_monero/src/state.rs {{ args }}

# Format Rust and frontend code
fmt:
    cargo fmt --all
    vp fmt

# Run clippy and fail on any warning
lint *args:
    cargo clippy --workspace --all-targets --all-features --keep-going --config "build.warnings='deny'" {{ args }} -- --cap-lints warn

# Build the docs of every crate and fail on any warning
doc *args:
    cargo doc --workspace --no-deps --document-private-items --keep-going --config "build.warnings='deny'" {{ args }}

# Apply oxlint's fixes and suggestions
lint-fix:
    vp lint --fix --fix-suggestions

# Check crate bans and sources
deny:
    cargo deny check bans sources

# Not in ready because a new advisory can fail an unchanged commit.

# Check the crates and shipped npm packages for security advisories
advisories:
    cargo deny check advisories
    vp pm audit --production

# Write target/THIRD-PARTY-NOTICES.txt, failing on a license about.toml doesn't accept
notices:
    vp run jelly-wallet#notices

# Regenerate bindings.gen.ts after an IPC change
bindings:
    cargo test -p jelly --test it regenerate_bindings -- --ignored

# Record what this version stores, once its number is raised for a release
stored:
    cargo nextest run --workspace --run-ignored only regenerate_stored

# Regenerate icons.gen.tsx from packages/icons/svg
icons:
    vp run @jelly/icons#generate
