# Scripts

This directory contains source-check, icon and runtime-data tools. CLI
acceptance suites, their helpers and independent test-fixture generators live
in [`tests/`](../tests/README.md). Use the Makefile for routine work:

```sh
make verify       # Formatting, Rust lint/tests, CLI tests and icon checks
make check-icons     # SVG formatting of the icon library
```

## Code checks

These source scans help identify problems. Review findings for dynamic calls and
other cases a scan cannot resolve. Each scan is a Python script run as
`python3 -B scripts/<scan>.py` from any directory; it prints its findings and
a count, and exits non-zero when it found anything. `make lint` runs every scan
below.

| File | Purpose |
|---|---|
| `uncalled-core-fns.py` | Finds public Rust core functions with no detected callers. |
| `unwritten-record-fields.py` | Finds `uniffi::Record` fields no production code writes. Builds the CLI in the `mir-scan` profile, with `emit-mir.sh` as the workspace wrapper writing core's and the CLI's MIR into `target/mir/`, and runs `record_writers.py` on the result. Its own profile keeps the dev build fresh. |
| `emit-mir.sh` | `RUSTC_WORKSPACE_WRAPPER` for that scan: adds `--emit=mir` to core's library and the CLI's binary, and passes every other crate through. |
| `record_writers.py` | Reads rustc's MIR, where every place carries its type, to find each record field's writes; its docstring says what counts as one. |
| `test-record-writers.py` | Compiles a fixture with the installed rustc and checks what the MIR reader reports, so a toolchain that prints MIR differently fails there first. |
| `source_scan.py` | What the scans share: production-source selection for Rust (test fixtures do not count as runtime callers), call text with comments and declarations removed, and the report and exit status. |
| `test-source-scan.py` | Tests the shared helpers: production/test source selection, Rust module paths, call text and reporting. |

The function scan matches names rather than resolving receiver types or building
a call graph. An unrelated method with the same name can hide an unused method;
review these candidates manually even when the scan passes. The record-field
scan does resolve types — it reads them from the compiler — but it does not
follow a value through a function call, so a field set from a call's result
counts as written whatever the call returns.

## Icons

Normalizing needs `svgo` (`brew install svgo`).

| File | Purpose |
|---|---|
| `normalize-icons.sh` | Normalizes crypto SVGs to the project's format. `--check` reports drift without modifying files. |
| `svgo.config.mjs` | SVG normalization rules used by the script above; this is a configuration file. |

After editing icon sources, run:

```sh
scripts/normalize-icons.sh
```

## Runtime reference data generation

| File | Purpose |
|---|---|
| `generate-monero-checkpoints.py` | Monero height/timestamp checkpoints for `core/data/monero-checkpoints.json`. |
