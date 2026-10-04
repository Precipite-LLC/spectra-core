# Open items

Engineering work that remains. Rule 0 in [AGENTS.md](../AGENTS.md) applies.
Delete an item once it is done.

## Tasks

- [ ] **Detect FFI record fields with no production writer.** A syntactic scan
  cannot reliably distinguish unwritten fields from serde or multi-line writes.
  A useful gate needs type-aware analysis before it can reject unused fields.

- [ ] **Name FFI types once, in Rust, so the app needs no typealiases.** The app
  renames nine UniFFI types with `typealias`, so each has two names and both
  appear in code: `Coin = AssetHolding`, `TransactionRecord =
  CorePersistedTransactionRecord`, `TransactionStatus = CoreTransactionStatus`,
  `PriceAlertRule = PriceAlertEvaluationAlert`, `PriceAlertCondition =
  CorePriceAlertCondition`, `TokenPreferenceEntry = CoreTokenPreferenceEntry`,
  `SeedDerivationPaths = CoreSeedDerivationPaths`, `DashboardAssetGroup =
  CoreDashboardAssetGroup` and `DashboardPinOption = CoreDashboardPinOption`.
  Pick the one name each type should have — drop the `Core` prefix, which says
  where a type lives rather than what it is, and settle `Coin` versus
  `AssetHolding` — and rename the Rust type (or set its UniFFI name) so the
  binding carries it.
  Apply the same rule to the remaining `Core*` exports the app uses unaliased
  (`CoreSeedDerivationPreset`, `CoreWalletDerivationOverrides`,
  `CoreTokenPreferenceKey`, `CoreAppState`). Rename in CLI call sites in the
  same change and pass `make verify`. No behaviour changes; nothing to record
  beyond the commit.

## Supported chain scope

[CHAIN-SUPPORT.md](CHAIN-SUPPORT.md) defines supported protocols, import formats,
provider coverage, staking actions and explicit exclusions. The 59 unverified
deployments and associated identity/wiki records are preserved as commented
TODO records in the source catalog; verification may activate them individually.

- [ ] Verify the issuer or official bridge evidence for each pending deployment
  before making it a trusted default. Preserve the researched records while
  checking them.
- [ ] Extend protocol support for XRP/Stellar issued assets, Cardano native
  assets and Token-2022 transfer hooks/fees, with exact ownership, metadata and
  signing semantics. These are explicit exclusions today.
- [ ] Add independently verified keyless history/discovery providers for networks
  listed as requiring custom sources. A general RPC does not supply complete
  address history.
