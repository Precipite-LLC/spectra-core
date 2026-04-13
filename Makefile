.PHONY: test check clean

# Run Rust unit tests (no mobile toolchain required)
test:
	cargo test -p spectra_core

# Type-check without codegen
check:
	cargo check --workspace

# Remove all build artifacts
clean:
	cargo clean
