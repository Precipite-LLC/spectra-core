# Rust Core

This crate is the Rust application core behind the app's UI layers.

## Current State

- The app calls Rust through generated UniFFI bindings.
- The public bridge surface is JSON-oriented for complex payloads.
- Rust supports the current derivation, catalog, localization, state, fetch-planning, and send-planning APIs used by the app.
- The Rust library and the app's bindings are generated during app builds.

## Boundary

- Rust exports are declared with `#[uniffi::export]`.
- The app generates its bindings from these exports and keeps its own bridge
  adapters over them.

## Safety Model

- Sensitive request fields are encoded as strings and passed through UniFFI-generated bindings.
- Rust zeroizes sensitive owned strings on drop and zeroizes derived seed bytes.
- Errors cross the boundary as typed UniFFI errors instead of manual status structs.

## Ownership Split

- The app owns:
  - UI flow orchestration
  - request assembly
  - presentation-specific validation and fallback behavior
- Rust owns:
  - derivation and address generation
  - static catalogs and localization loading
  - state reduction and migration
  - fetch/send planning logic

## Important Rule

Numeric chain, network, curve, and algorithm IDs are still shared contract values between the app and Rust.
Keep them aligned when changing either side of the bridge.
