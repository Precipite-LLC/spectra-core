# Rust Derivation Core

This crate is the runtime derivation core behind the app.

## Current State

- The app's derivation entry points call into Rust through FFI.
- Rust supports the full current `SeedDerivationChain` set in the bridge.
- The boundary is raw C ABI (not JSON).
- The Rust library is built and linked during app builds.

## Boundary

- Symbols:
  - `spectra_derivation_derive`
  - `spectra_derivation_response_free`
  - `spectra_derivation_buffer_free`

## Safety Model

- Secret fields are passed as UTF-8 byte buffers over FFI.
- The caller zeroizes temporary UTF-8 seed/passphrase/hmac buffers after call.
- Rust zeroizes sensitive owned strings on drop and zeroizes derived seed bytes.
- Rust allocates response buffers and the caller must free with `spectra_derivation_response_free`.

## Ownership Split

- The app owns:
  - presets/catalog selection
  - request assembly
  - UI-facing validation/normalization behavior
- Rust owns:
  - mnemonic normalization/parsing
  - seed derivation
  - key derivation
  - address/public/private output derivation

## Important Rule

FFI numeric IDs are treated as stable contract values.
Do not change them casually.
