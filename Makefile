SHELL := /bin/bash

.PHONY: verify fmt lint check-icons test test-cli clean

# ── Verification ────────────────────────────────────────────────────
# `verify` runs the full gate for major changes described in AGENTS.md.
# The app's own checks run in spectra-apple, against a checkout
# of this repository.
verify: lint test test-cli check-icons

# Source scans: nothing public may go unused, and no FFI record field may go
# unwritten.
SOURCE_SCANS := scripts/uncalled-core-fns.py scripts/unwritten-record-fields.py

lint:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets -- -D warnings
	python3 -B scripts/test-source-scan.py
	python3 -B scripts/test-record-writers.py
	@set -e; for scan in $(SOURCE_SCANS); do echo "$$scan"; python3 -B $$scan; done

fmt:
	cargo fmt --all

check-icons:
	scripts/normalize-icons.sh --check

test:
	cargo test --workspace

test-cli:
	python3 -B tests/acceptance

clean:
	cargo clean
