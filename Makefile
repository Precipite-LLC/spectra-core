SHELL := /bin/bash

.DEFAULT_GOAL := help

.PHONY: help check test clean

help:
	@printf "Spectra build targets\n"
	@printf "\n"
	@printf "  make check                 Cargo check the full Rust workspace\n"
	@printf "  make test                  Run spectra_core Rust tests\n"
	@printf "  make clean                 Remove Rust artifacts\n"

check:
	cargo check --workspace

test:
	cargo test -p spectra_core

clean:
	cargo clean
