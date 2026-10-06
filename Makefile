SHELL := /bin/bash

.PHONY: verify fmt lint check-icons test test-cli clean

# ── Verification ────────────────────────────────────────────────────
# `verify` runs the full gate for major changes described in AGENTS.md.
# The app's own checks run in spectra-apple,
# against a checkout of this repository.
verify: lint test test-cli

# Source scans: nothing public may go unused.
SOURCE_SCANS := scripts/uncalled-core-fns.sh

lint:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets -- -D warnings
	python3 -B scripts/test-source-scan.py
	@set -e; for scan in $(SOURCE_SCANS); do echo "$$scan"; $$scan; done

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
