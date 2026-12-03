#!/usr/bin/env -S just --justfile

set windows-shell := ["powershell.exe", "-NoLogo", "-Command"]
set shell := ["bash", "-cu"]

_default:
    @just --list -u

alias r := ready
alias t := test
alias f := fmt

# Install the frontend packages with vp (viteplus.dev), cargo-nextest, cargo-deny, cargo-shear, zizmor, and cargo-about
init:
    vp install
    cargo install --locked cargo-nextest@0.9.148 cargo-deny@0.20.2 cargo-shear@1.14.0 zizmor@1.31.1
    cargo install --locked --features cli cargo-about@0.9.2

# Run the app with the frontend served by Vite
dev:
    vp -C apps/wallet exec tauri dev

# Build the release app with the third-party notices, or pass tauri build args like --target aarch64-apple-darwin or --debug
build *args: notices
    vp -C apps/wallet exec tauri build --config src-tauri/tauri.notices.conf.json {{ args }}

# CI runs this on every OS and fails if it leaves any file changed.

# Regenerate the icons, then run fmt, clippy, rustdoc, cargo-shear, vp check, knip, zizmor, the frontend build, the tests, cargo-deny, and the third-party notices
ready:
    just icons
    just fmt
    just lint
    cargo doc --workspace --no-deps --document-private-items --keep-going --config "build.warnings='deny'"
    cargo shear
    vp run check
    vp run knip
    zizmor --offline --pedantic .github
    vp run jelly-wallet#build
    just test
    just deny
    just notices
    git status

# Run all tests, or narrow them with nextest args like -p jelly_core amount
test *args:
    cargo nextest run --workspace {{ args }}

# Format Rust and frontend code
fmt:
    cargo fmt --all
    vp fmt

# Run clippy and fail on any warning
lint *args:
    cargo clippy --workspace --all-targets --all-features --keep-going --config "build.warnings='deny'" {{ args }} -- --cap-lints warn

# Apply oxlint's fixes and suggestions, such as canonical Tailwind classes
lint-fix:
    vp lint --fix --fix-suggestions

# Check bans and sources
deny:
    cargo deny check bans sources

# Kept out of ready because a new advisory can fail an unchanged commit. CI runs it daily and before each release.

# Check the locked crates and the npm packages the app ships against published advisories
advisories:
    cargo deny check advisories
    vp pm audit --production

# Write target/THIRD-PARTY-NOTICES.txt, failing if a crate or npm package the app ships has a license about.toml doesn't accept
notices:
    vp run jelly-wallet#notices

# Regenerate apps/wallet/src/ipc/bindings.gen.ts after an IPC change
bindings:
    cargo test -p jelly --test it regenerate_bindings -- --ignored

# Regenerate packages/icons/src/icons.gen.tsx from the SVGs in packages/icons/svg
icons:
    vp run @jelly/icons#generate
