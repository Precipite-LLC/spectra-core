# Scripts

This directory contains source-check, icon and runtime-data tools. CLI
acceptance suites, their helpers and independent test-fixture generators live
in [`tests/`](../tests/README.md). Use the Makefile for routine work:

```sh
make verify       # Formatting, Rust lint/tests, CLI tests and icon checks
make check-icons     # SVG formatting of the icon library
```

## Code checks

These source scans help identify problems. They read source and compile nothing.
Review findings for dynamic calls and other cases a scan cannot resolve. Each
scan is a Python script run as
`python3 -B scripts/<scan>.py` from any directory; it prints its findings and
a count, and exits non-zero when it found anything. `make lint` runs every scan
below.

| File | Purpose |
|---|---|
| `uncalled-core-fns.py` | Finds public Rust core functions with no detected callers. |
| `source_scan.py` | What the scans share: production-source selection for Rust (test fixtures do not count as runtime callers), call text with comments and declarations removed, and the report and exit status. |
| `test-source-scan.py` | Tests the shared helpers: production/test source selection, Rust module paths, call text and reporting. |

The function scan matches names rather than resolving receiver types or building
a call graph. An unrelated method with the same name can hide an unused method;
review these candidates manually even when the scan passes.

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
