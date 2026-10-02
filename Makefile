SHELL := /bin/bash

.PHONY: verify fmt lint check-icons test test-cli clean

# ── Verification ────────────────────────────────────────────────────
# `verify` runs the full gate for major changes described in AGENTS.md.
# The app's own checks run in spectra-apple,
# against a checkout of this repository.
verify: lint test test-cli

lint:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets -- -D warnings

fmt:
	cargo fmt --all

check-icons:
	scripts/normalize-icons.sh --check

test:
	cargo test --workspace

test-cli:
	scripts/cli-acceptance.sh

clean:
	cargo clean
