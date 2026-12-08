set shell := ["zsh", "-cu"]

default:
    @just --list

fmt:
    cargo fmt --all

fmt-check:
    cargo fmt --all -- --check

check:
    cargo check --workspace --all-targets

# `clippy::redundant_clone` stays advisory (-W) so it warns without blocking development.
clippy:
    cargo clippy --workspace --all-targets -- -D warnings -W clippy::redundant_clone

test:
    cargo test --workspace

xtask-verify:
    cargo run -p xtask -- verify

schemas-check:
    cargo run -p xtask -- schemas --check

check-standalone:
    cargo run -p xtask -- check-standalone

verify: fmt-check clippy test xtask-verify schemas-check check-standalone
