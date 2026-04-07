# Changelog

## Beta 22: Require explicit derivation parameters from callers

- **Rust no longer fills in derivation defaults** (`src/main.rs`)
  - A derivation path is required (before: a default path per chain).
  - Derivation algorithm, address algorithm, public key format and script type
    must be explicit; `Auto` is refused.
  - The Bitcoin script type is no longer inferred from the path purpose and must
    be P2PKH, P2SH-P2WPKH, P2WPKH or P2TR.
- **The derivation runtime moves from `src/lib.rs` to `src/main.rs`**, which
  `lib.rs` includes as a module.
- **Derivation request presets parse from JSON** (`src/lib.rs`
  `DerivationRequestPreset`, `parse_derivation_request_presets_json`)
- Total: 2 .rs files changed (1 new), +1463 −1398 lines; data and config files:
  none; dependencies unchanged; `#[test]` functions unchanged at 1.

## Beta 18: Derive addresses from raw private keys

- **Addresses from a raw private key**
  (`spectra_derivation_derive_from_private_key`,
  `SpectraPrivateKeyDerivationRequest`;
  `src/lib.rs`): the key is exactly 64 hex characters and its curve must match
  the chain; addresses for all 22 chains, with P2WPKH as the Bitcoin default.
- Total: 1 .rs file changed, +254 −0 lines; data and config files:
  `core/Cargo.lock`, `core/Cargo.toml`; dependencies: added
  elliptic-curve 0.13 (`core/Cargo.toml`); `#[test]`
  functions unchanged at 1.

## Beta 16: Add derivation for 22 chains

- **Derivation for 22 chains** (`src/lib.rs`; chain ids 3–21)
  - secp256k1 (BIP-32): Bitcoin, Bitcoin Cash and Bitcoin SV (legacy P2PKH),
    Litecoin, Dogecoin, the EVM chains (Ethereum, Ethereum Classic, Arbitrum,
    Optimism, Avalanche, Hyperliquid), Tron, XRP.
  - ed25519 (SLIP-0010): Solana, Stellar, Cardano, Sui, Aptos, TON, Internet
    Computer, NEAR, Polkadot; Cardano, TON, ICP and Polkadot addresses are ad
    hoc encodings of the public key (e.g. Cardano `addr1` + hex SHA-256), not
    those chains' standard formats.
  - Each chain requires its curve and derivation algorithm; Bitcoin accepts all
    four networks, Dogecoin mainnet and testnet, the rest mainnet only.
- **BIP-39 seed computed directly** (PBKDF2-HMAC-SHA512 over NFKD text)
  - Any iteration count is accepted (0 means 2048; 1 is refused).
  - An HMAC key other than "Bitcoin seed" or "ed25519 seed" is refused.
- **Unknown output flags are refused** (`src/lib.rs`)
- **`.gitignore` added**
- Tests: 1 new
  - Derivation 1: a supported chain failing to derive.
- Docs: `core/README.md` rewritten as "Rust Derivation Core":
  the app calls Rust for every chain over the C ABI, safety model, ownership
  split.
- Total: 1 .rs file changed, +622 −101 lines; data and config files:
  `.gitignore`, `core/Cargo.lock`,
  `core/Cargo.toml`; dependencies: added
  unicode-normalization 0.1 (`core/Cargo.toml`); `#[test]`
  functions 0 → 1.

## Beta 15: Zeroize secrets after derivation

- **Secrets zeroized after derivation** (`src/lib.rs`): the parsed request
  clears seed phrase, passphrase, HMAC key, wordlist and path on drop, and the
  BIP-39 seed bytes are cleared after the master key is built.
- Docs: `core/README.md` "Bridge Notes" (the app calls the C
  symbols directly, with no fallback) and "Seed Safety Notes".
- Total: 1 .rs file changed, +43 −9 lines; data and config files: none;
  dependencies unchanged; `#[test]` functions unchanged at 0.

## Beta 14: Add Rust derivation crate with C ABI

- **Rust derivation crate with a C ABI** (new `core/`, crate
  `spectra_derivation` as a static library)
  - `spectra_derivation_derive` takes chain, network, curve, output flags,
    algorithm and script-type ids plus UTF-8 buffers for seed phrase, path,
    passphrase, HMAC key and wordlist, and returns optional address, public key
    and private key hex or an error; `spectra_derivation_response_free` and
    `spectra_derivation_buffer_free` release it.
  - Bitcoin only: BIP-32 secp256k1 with P2PKH, P2SH-P2WPKH, P2WPKH or P2TR,
    inferred from the path purpose when not given (an unknown purpose is
    refused); default path `m/84'/0'/0'/0/0`; testnet, testnet4 and signet use
    testnet addresses.
  - Refused: Ethereum and Solana (ids reserved), an iteration count other than 0
    (default) or 2048, a custom HMAC key, a non-English wordlist, ed25519 or
    SLIP-0010 for Bitcoin.
- Docs: `core/README.md` (new):
  migration plan from the app's engine, ownership split, frozen FFI ids.
- Total: 1 .rs file changed (1 new), +595 −0 lines; data and config files:
  `core/Cargo.lock`, `core/Cargo.toml`; dependencies: added
  bech32 0.11, bip39 2, bitcoin 0.32, bs58 0.5, curve25519-dalek 4,
  ed25519-dalek 2, hex 0.4, hmac 0.12, pbkdf2 0.12, secp256k1 0.29, secrecy
  0.8, serde 1, serde_json 1, sha2 0.10, slip10 0.4, tiny-keccak 2, zeroize 1
  (`core/Cargo.toml`); `#[test]` functions unchanged at 0.

## Beta 0: Add README and contributor guidance

- **Project README and agent guidance** (`README.md`, `AGENTS.md`)
  - The README states the wallet's ethos (self-custody, payments, staking,
    recovery, diagnostics; no trading, swap funnels or card on-ramps).
  - `AGENTS.md` asks for permission before applying a change app-wide.
- **Spectra is licensed GPL-3.0** (`LICENSE`; `README.md` "License").
- Docs: `README.md` (new), `AGENTS.md` (new).
- Total: No code changed.
