# FFI boundary

What core exports to the apps through **UniFFI 0.31.2**, and the rules an
export follows. See [architecture](ARCHITECTURE.md) for ownership. How an app builds
core and generates its bindings is that app's to describe: see
spectra-apple.

## Export shapes

| Rust declaration | Use |
|---|---|
| `#[derive(uniffi::Record)]` | Data with FFI-compatible fields; add serde naming explicitly if serialized |
| `#[derive(uniffi::Enum)]` | Plain or payload-carrying enums; Swift gets exhaustive switches |
| `#[derive(uniffi::Object)]` | Identity and interior state behind `Arc`, such as `WalletService` |
| `#[derive(uniffi::Error)]` | Structured errors; branch on variants rather than message strings |
| `#[uniffi::export] pub fn` | Stateless validation, decoding and lookups |
| `#[uniffi::export] impl` | Methods on an object; keep internal helpers in an unexported block |
| `#[uniffi::export(with_foreign)]` trait | Shell callbacks implemented by Swift and called by Rust |

Borrowed types, lifetimes, generics, closures and unexported trait objects do
not cross. Do not rely on a custom `Drop` implementation on a secret-bearing
record: scrub its owned strings on the receiving call path.

## Runtime and storage traps

- **Async exports:** use `#[uniffi::export(async_runtime = "tokio")]` for
  exported async operations using Tokio. Rust and CLI tests run inside their
  own runtime and cannot catch a missing reactor when Swift calls the binding.
  Exercise the affected path in the app as well.
- **Short-lived callers:** spawned work can outlive a CLI process. Provide an
  awaited operation, as `refresh_now` does alongside `trigger_immediate`.
- **Timestamps:** transaction payload/FFI `created_at_unix` and the indexed
  `HistoryRecord.created_at` all use Unix seconds, including fractional seconds.
  Swift renders with `Date(timeIntervalSince1970:)`; there is no epoch conversion.
- **Versions:** `CoreAppState.revision` orders successful state publications within
  one service session. Failed and no-op commands do not advance it; it is not
  persisted. Snapshot sequence numbers order projections; their contained state
  revision must also pass the front end's committed-state check.
- **Secrets:** core owns layout and encryption; `SecretStore` supplies Keychain,
  file or in-memory storage. A new secret operation must work through that
  abstraction so the CLI can exercise it.
- **Serialization:** serde controls stored JSON independently of Swift naming.
  Field, variant and numeric-meaning changes require checking all producers and
  consumers. Spectra is prelaunch: change stored shapes directly; do not add
  migration shims merely to read an older checkout's data.

## Callers and coverage

Search both Rust names and generated camelCase names before deleting an export.
`SecretStore` and `BalanceObserver` are foreign callback protocols: their Swift
implementations need no Swift caller. A dead Swift wrapper does not prove that
the export behind it is unused.

An export's callers are in the front ends, so the scan for unreachable exports
is spectra-apple's `scripts/unreachable-exports.sh`, which reads the app's Swift
and this repository's CLI. Use
`scripts/count-exports.sh` to measure the callable surface. Cross-check generated
bindings when macros are involved; exclude `FfiConverter*` helpers from API
counts. Counting attribute occurrences or all generated `public func` lines
measures neither the same set nor the same thing.

`scripts/uncalled-core-fns.sh` checks the layer below. A `pub fn` that no
longer carries `#[uniffi::export]` is invisible to both gates rustc offers —
`dead_code` treats it as API because the crate is a library, and the bindings
never mentioned it — so it can lose its last caller and keep compiling.
`derive_bitcoin_account_xpub_typed` did, for long enough that its doc comment
still said it was exported. Both scripts here run in `scripts/cli-acceptance.sh`.

An export used only by the app may have no Rust coverage. Add a CLI entry point
for domain rules: `spectra send assemble` exercises EVM assembly without keys
or network. Offline assembly does not prove broadcasting works.

## Common errors

| Symptom | Check |
|---|---|
| `Unknown network: …` | A stored row or TOML entry names an id the catalog does not have; chains cross the FFI as `Chain`, so the text came from storage or a file |
