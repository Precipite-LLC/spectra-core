# Spectra — Architecture

**Goal:** shared Rust core, 100% native iOS (Liquid Glass) and Android (Material You) apps, each in its own repository.

This document describes the layout **as it is**. Where it is going: core
owns the domain state, the CLI proves core needs no platform, the UI renders and
forwards. The gap between the two
is real and is catalogued under "Known divergence" below.

---

## Workspace model

Spectra is an *application*, not a library. The Cargo workspace is intentionally small — three published-shape crates (`core`, `ffi`, `cli`) plus the bindgen tool. Heavy splitting would buy nothing.

```
Cargo.toml          ← workspace root, members = ["core", "ffi", "cli", "tools/uniffi-bindgen"]
core/               ← Rust domain logic + the UniFFI-exported surface
ffi/                ← UniFFI binding crate (thin re-export shim)
cli/                ← command-line driver against the same core (also the check that core is platform-neutral)
tools/uniffi-bindgen/  ← tiny binary, only used at codegen time
```

`cargo test -p spectra_core` runs on any machine without a mobile toolchain.

---

## Top-level layout

```
Spectra/
│
├── Cargo.toml                  ← workspace root
├── Cargo.lock
├── Makefile                    ← `make test` / `make check`
├── README.md
├── ARCHITECTURE.md             ← this file
│
├── core/                       ← Rust domain logic, including UniFFI exports
│   └── src/
│       ├── lib.rs              ← crate entry, scaffolding, SpectraBridgeError, module declarations
│       ├── service.rs          ← WalletService UniFFI object + every impl block
│       ├── app_core.rs         ← chain catalog, derivation paths, registry data
│       ├── registry.rs         ← canonical Chain enum + EvmChain newtype + EndpointSlot
│       ├── tokens.rs           ← built-in token catalog + token-id normalization
│       ├── formatting.rs       ← decimals / fiat / stablecoin / icon helpers
│       ├── receive.rs          ← receive-address message builder
│       ├── resources.rs        ← static-resource lookup (currently empty stub)
│       ├── derivation/         ← key + address derivation
│       ├── fetch/              ← balance / history / price / HTTP transport
│       ├── send/               ← per-chain send flow + utxo + preview decoders
│       ├── store/              ← persistence + state reducer + secret-store callback
│       ├── staking/            ← cross-chain staking surface
│       └── diagnostics/        ← runtime self-tests + per-wallet diagnostics registry
│
├── ffi/                        ← thin UniFFI wrapper
│   └── src/lib.rs              ← re-exports from core; #[uniffi::export] mostly lives in core itself
│
├── cli/                        ← CLI driver against the same core types + SQLite store
│
├── tools/
│   └── uniffi-bindgen/         ← cargo binary that drives bindgen for both platforms
│
├── resources/                  ← cross-platform shared assets (icons, strings)
│
└── docs/
```

---

## `core/src/` — file-level map

Each top-level item below is either a `.rs` at the crate root or a folder. Domain folders carry their own per-chain `chains/` subfolder where every chain owns one self-contained file (BIP-39, the relevant curve walk, address encoders).

### Root-level

- **`lib.rs`** — crate entry, `SpectraBridgeError`, top-level module declarations, `pub use` shortcuts.
- **`service.rs`** (~3860 lines) — the stateful `WalletService` UniFFI object. Holds endpoint index, history pagination, secret-store callback, in-memory `CoreAppState`, and an Etherscan API key. Async chain-dispatched methods live here in `impl WalletService` blocks; per-chain send parameter records are split into `service_send_params.rs`.
- **`service_send_params.rs`** — typed serde contracts for chain-dispatched native/token send payloads. `WalletService` still receives heterogeneous JSON internally, but dispatch arms parse into these records before touching fields.
- **`app_core.rs`** (~940 lines) — chain catalog (`AppCoreChainPreset`, endpoint records, broadcast options), derivation-path resolution, registry data. Embeds `data/AppEndpointDirectory.json`.
- **`registry.rs`** — canonical `Chain` enum with frozen u32 IDs, `EvmChain` newtype, `EndpointSlot` enum, and the per-chain metadata tables (`coin_name`, `coin_symbol`, `chain_display_name`, `native_decimals`, `evm_chain_id`, `static_fee_units`, `mainnet_counterpart`, `address_slot`, `address_validation_kind`, `supports_watch_only_import`, etc.). Single source of truth for "what chains exist" **and for per-chain facts** — a new fact about chains goes here, not in a match inside the module that needs it.
- **`tokens.rs`** — built-in token catalog (sourced from `core/data/tokens.toml`) plus token-id and endpoint-URL normalization helpers (Aptos canonical hex, Sui token IDs, etc.).
- **`formatting.rs`** — decimals resolution, fiat amount rules, stablecoin fallback prices, asset display formatting, dashboard grouping keys.
- **`receive.rs`** — pure receive-address message builder; turns a (chain, wallet, resolved address, has-seed, has-watch) tuple into the user-facing string the app renders.
- **`resources.rs`** — static-resource lookup with two FFI exports. The embedded arrays are currently empty; the app falls back gracefully when nothing is registered.

### `derivation/` — keypair + address derivation

- **`mod.rs`** — module entry + re-exports. `validation` is also aliased as `addressing`; prefer the real name in new code.
- **`types.rs`** — derivation output types (`DerivationResult`, `BitcoinScriptType`, …).
- **`dispatch.rs`** — per-chain dispatch table plus script-type-from-purpose resolution.
- **`primitives.rs`** — shared crypto helpers: BIP-39 seed expansion, PBKDF2, Blake2b, base32 / base58check, secp pubkey formatting.
- **`funds_finder.rs`** — candidate-address generation for the funds finder.
- **`import.rs`** — wallet import flow (seed-phrase, watch-only, private-key) with FFI-exported `core_plan_wallet_import`, `core_validate_wallet_import_draft`, `core_address_slot` and `core_supports_watch_only_import`. Addresses are keyed by `Chain::address_slot`, not one field per chain.
- **`validation.rs`** — chain-aware address validation, exposed via `core_validate_address` / `core_validate_string_identifier` FFI.
- **`xpub_walker.rs`** — Bitcoin HD multi-address derivation from xpub/ypub/zpub plus aggregated UTXO/balance scanning.
- **`tests.rs`** — golden-vector tests across all chains.
- **`chains/<chain>.rs`** — one self-contained file per chain. Each owns its full pipeline: BIP-39, the relevant curve walk (BIP-32 for secp; SLIP-10 for ed25519; substrate-bip39 for sr25519; direct-seed for NEAR; TON mnemonic; Icarus for Cardano), and the chain-specific address encoder. No shared `primitives/` or `curves/` subdirectory — Bitcoin-internal helpers (`hash160`, `parse_bitcoin_address`, `ExtendedPrivateKey`, etc.) live in `chains/bitcoin.rs` and are imported by `validation.rs` + `xpub_walker.rs`.

### `fetch/` — balance, history, price, HTTP

- **`mod.rs`** — balance-refresh planning + targeting, plus `core_plan_*` FFI surface for refresh planning.
- **`http.rs`** — async HTTP transport (single shared `reqwest::Client`) with retry/backoff and the byte-oriented FFI HTTP entry point. All network access goes through here, on either platform.
- **`history.rs`** — chain-history normalization + bitcoin inventory snapshot merging.
- **`history_decode.rs`** — typed JSON decoders for chain-history shapes (EVM pages, BTC raw snapshots, Dogecoin aggregates).
- **`history_store.rs`** — per-wallet pagination state (cursor / page / exhaustion).
- **`price.rs`** — price + fiat-rate fetch service.
- **`refresh.rs`** — chain refresh / history refresh / active-maintenance plan builders (`core_active_maintenance_plan`, `core_chain_refresh_plans`, `core_history_refresh_plans`).
- **`refresh_engine.rs`** — Rust-driven balance refresh loop + the `BalanceObserver` callback trait it pushes results to.
- **`transactions.rs`** — tx merge logic with app-compatible precedence rules.
- **`chains/<chain>.rs`** — one client per chain (`BitcoinClient`, `EvmClient`, …) handling balance / history / fee / native-summary RPC.

### `send/` — outgoing-transaction flow

- **`mod.rs`** — `route_send_asset`, `plan_send_preview_routing`, `plan_send_submit_preflight`, `TransferRequest` + traits, `SendExecutionRequest`/`SendExecutionResult`.
- **`amount_input.rs`** — pure decimal parser with max fractional digits.
- **`flow.rs`** — pure-logic helpers backing the send flow: address validation, EVM chain context tags, ENS-candidate detection, high-risk-send warning evaluation.
- **`ethereum.rs`** — Ethereum / EVM send core (overrides parsing, payload assembly, send-result decoding).
- **`payload.rs`** — per-chain send-payload JSON builders + tx-id classification.
- **`preview_decode.rs`** — send-preview decoders for the 17 non-EVM chains.
- **`preview_types.rs`** — per-chain send-preview record types (`BitcoinSendPreview`, `SolanaSendPreview`, …), plus the `SendPreview` tagged enum that carries one across the FFI. Also re-exported as `crate::wallet_core`; prefer the real path.
- **`transfer.rs`** — generic transfer-availability planning.
- **`utxo.rs`** — UTXO selection, dust thresholds, kilobyte/sat-vbyte fee previews, change-output decisions.
- **`verification.rs`** — pure state machine for send-broadcast verification notices.
- **`chains/<chain>.rs`** — per-chain sign-and-broadcast methods. Bitcoin/UTXO chains have their own family. `substrate.rs` is a shared base for sr25519 chains.

### `store/` — persistence + state

- **`mod.rs`** (~1950 lines) — the bulk of the store surface: persisted-snapshot building, derived-state planning, owned-address aggregation, receive selection, dashboard token-preference merging, transaction-status polling, EVM keypool baselines, holding merges, EVM recipient preflight warnings, price-alert evaluation, dashboard rebuild decisions, Ethereum custom-fee / nonce validation, large parts of the `core_plan_*` FFI surface.
- **`state.rs`** — `WalletAddress`, `AssetHolding`, `WalletSummary`, `AppSettings`, `CoreAppState`, `StateCommand`, plus `reduce_state_in_place`.

  **This is the chain-agnostic wallet model, and the iOS app does not use it yet.** The app keeps its own canonical store of imported wallets; no app code constructs a `StateCommand`. Today `reduce_state_in_place` is driven by `WalletService::init_wallet_state_direct` and by the CLI. Moving the iOS app onto it is the open work — see "Known divergence" below.
- **`persistence_models.rs`** — on-disk record shapes for the wallet store, round-trippable as JSON.
- **`wallet_domain.rs`** — `CoreImportedWallet` and the value types around it. Carries no Rust behaviour; see "Known divergence".
- **`wallet_db.rs`** — SQLite-backed relational store. Per-wallet UTXO state (keypool + owned addresses, replacing 4 UserDefaults JSON blobs the app used to own), transaction history, and the `CoreAppState` snapshot itself (`app_state_save` / `app_state_load`, `wallet_upsert` / `wallet_load_all`).
- **`secret_store.rs`** — `SecretStore` UniFFI callback trait. The app implements it; Rust drives all secret I/O through it so raw key material stays out of Rust-owned memory.
- **`secret_backends.rs`** — native `SecretStore` implementations: `InMemorySecretStore` (tests) and `FileSecretStore` (the CLI, and any headless Rust consumer). These exist so secret-bearing core paths can run without a mobile platform; a trait with no Rust implementation cannot be tested or driven from the CLI.
- **`seed_envelope.rs`** — AES-256-GCM seed-phrase envelope.
- **`password_verifier.rs`** — PBKDF2-HMAC-SHA256 password-verifier envelope.
- **`chain_aliases.rs`** — canonical chain-name + icon-identifier helpers used by store dashboard plans.
- **`tests.rs`** — store-surface integration tests.

### `staking/` — cross-chain staking surface

- **`mod.rs`** — module doc.
- **`types.rs`** — chain-agnostic `StakingActionKind`, `StakingPositionStatus`, `StakingValidator`, `StakingPosition`, `StakingActionPreview`, `StakingError`.
- **`chains/<chain>.rs`** — one client per chain that supports staking (Solana, Cardano, Polkadot, Sui, Aptos, NEAR, ICP). Each owns chain-native vocabulary; the shared types are the UI-facing intersection.

### `diagnostics/` — runtime self-tests + diagnostics state

- **`mod.rs`** — re-exports.
- **`registry.rs`** — per-wallet diagnostics dictionary, keyed by wallet and chain.
- **`types.rs`** — diagnostic record types exposed to the apps via UniFFI.
- **`aggregate.rs`** — pure JSON-parsing + aggregation for diagnostic record building.
- **`export.rs`** — per-chain diagnostics JSON builders for the export bundle.
- **`degraded.rs`** — degraded-chain-sync message pattern matching.
- **`sanitizer.rs`** — BIP-39 word + extended-key + hex-key redaction for diagnostic logs.
- **`self_tests.rs`** — runtime self-tests covering address validation + derivation across every supported chain.

---

## FFI surface

Each `#[uniffi::export]` lives in the module that owns its logic — there is **no central `ffi.rs`** under `core/src/`. The `ffi/` crate exists as the binding shim but the bulk of `#[uniffi::export]` annotations are in the core crate alongside the functions they expose.

Pattern for a free function:

```rust
// core/src/derivation/validation.rs
#[uniffi::export]
pub fn core_validate_address(request: AddressValidationRequest) -> AddressValidationResult {
    validate_address(request)
}

pub fn validate_address(request: AddressValidationRequest) -> AddressValidationResult { /* … */ }
```

Pattern for a `WalletService` method:

```rust
// core/src/service.rs
#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    pub async fn fetch_balance(&self, chain_id: u32, address: String) -> Result<String, SpectraBridgeError> { /* … */ }
}
```

When extending the FFI: prefer free functions on typed UniFFI Records over `WalletService` methods; reserve methods for chain-dispatched flows that genuinely need state.

---

## Build commands

```
make test         → cargo test -p spectra_core
make check        → cargo check --workspace
make clean        → cargo clean + rm -rf build/
```

---

## Design principles

- **Vertical slicing in `chains/`.** Each chain owns its full pipeline in one file. Some chain-local duplication is intentional where it makes protocol behavior clearer; pure wrapper repetition (for example EVM replica derivation exports) should be generated by local macros or registry-driven helpers.
- **Decentralized FFI.** Each `#[uniffi::export]` lives next to the logic it exposes. Centralizing them was tried and abandoned — the boundary tracking grew faster than the surface itself.
- **`registry::Chain` is the single source of truth** for what chains exist. New chains add one variant + per-chain rows in the metadata tables; `Chain::from_id` and `Chain::all` keep iteration safe.
- **Rust owns the domain, the apps own the UI.** No cross-platform UI framework. This is the intent, not yet the state — see "Known divergence" below. The FFI boundary is typed UniFFI records where practical; heterogeneous chain-dispatched send flows still use an internal JSON shuttle, parsed immediately into typed Rust records before dispatch.
- **`core` builds without a mobile toolchain.** `cargo test --workspace` needs no Xcode, runs the full suite, and gates every change.

---

## Known divergence: the app owns the domain state

The app was written before the core, and that ordering is still visible: the app's
own state is the authoritative store for wallets, transactions and the address
book, and Rust's `reduce_state_in_place` reducer has never been called from
the app.

Two consequences show up throughout this document:

- **`store::wallet_domain::CoreImportedWallet` carries no Rust behaviour.** It
  exists so UniFFI emits a Swift struct. `store::state::WalletSummary` is the
  model the core actually computes with, and the two describe the same thing.
- **42 of the ~90 `core_*` FFI exports are `core_plan_*` planners** — core
  computes a decision, the app applies it to app-owned state. That splits one
  state machine across the boundary, and each signature describes the screen it
  was extracted from rather than a domain concept.

Closing this is the project's current work. This file describes what exists.

---

## What this is NOT

- Not a cross-platform UI framework. Both UIs are written natively.
- Not a public library workspace. No published crates, no `[features]` flags for optional functionality, no semver commitments between crates.
- Not a multi-crate domain split. `core` is a single crate. Splitting per-domain (derivation-crate, fetch-crate, …) was considered and rejected — it would multiply Cargo overhead with zero downstream consumers.
