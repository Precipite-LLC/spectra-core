SHELL := /bin/bash

.PHONY: verify fmt lint check check-icons test test-cli clean

# ── Verification ────────────────────────────────────────────────────
# `verify` is the gate AGENTS.md describes: both suites must pass
# before a change is done. The app's own
# checks run in spectra-apple, against a checkout of this repository.
verify: lint test test-cli

lint:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets -- -D warnings

fmt:
	cargo fmt --all

check:
	cargo check --workspace

check-icons:
	scripts/normalize-icons.sh --check

test:
	cargo test --workspace

test-cli:
	scripts/cli-acceptance.sh

clean:
	cargo clean
