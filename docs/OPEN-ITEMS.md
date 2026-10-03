# Open items

Engineering work that remains. Rule 0 in [AGENTS.md](../AGENTS.md) applies.
Delete an item once it is done.

## Tasks

- [ ] **Support Plasma and add EURC and USDC deployments.** Plasma is not
  yet in the chain registry. Once supported, add `euro-coin` (EURC) at
  `0x3EE196E78d4d4248b849B8E1C7F44C5457FAFD2C` and `usd-coin` (USDC)
  at `0x2d661C89D812261039AF9764eceaAee884f5F67F`, both ERC-20 with
  6 decimals. [Circle's launch announcement](https://www.circle.com/blog/now-available-usdc-eurc-cctp-and-bridge-kit-on-plasma)
  identifies both as native Circle-issued tokens, and live Plasma RPC
  reads confirmed their precision. The user requested recording these
  addresses here before adding Plasma chain support.
- [ ] **Support Monad and add its CAKE deployment.** Monad is not yet in the
  chain registry. Once supported, add a deployment of `pancakeswap-token`
  (CAKE) at `0xF59D81cd43f620E722E07f9Cb3f6E41B031017a3`.
- [ ] **Detect FFI record fields with no production writer.** A syntactic scan
  cannot reliably distinguish unwritten fields from serde or multi-line writes.
  A useful gate needs type-aware analysis before it can reject unused fields.
- [ ] **Staking transaction execution.** The app currently provides information
  and validator queries. Transaction execution remains future work.
- [ ] **Staking reads go through the API adapters.** AGENTS.md puts an API's
  network I/O in `core/src/api/<api>.rs`; `staking/` predates that rule.
  `SolanaStakingClient`, `SuiStakingClient`, `NearStakingClient` and
  `AptosStakingClient` each build their own JSON-RPC or REST request and race
  their own endpoint list in `fetch_validators` (`getVoteAccounts`,
  `suix_getLatestSuiSystemState`, `validators`, the Aptos validator-set
  resource). Move each request and its response type into the matching adapter
  (`solana_json_rpc`, `sui_json_rpc`, `near_json_rpc`, `aptos_rest`) as a client
  method, and have `staking/` take that client and keep only the staking
  decisions: ranking, commission and APY projection, position shaping.
  ICP's static NNS neuron directory and Polkadot's unwired Sidecar queries
  make no network requests. Pass `make verify`.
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

## Known limitations

- **Endpoint availability and redundancy:** the 2026-09-23 live audit removed
  failed built-in providers instead of retaining broken fallbacks. Zcash,
  Bitcoin Gold, Dash, Dogecoin testnet and Monero stagenet now have no built-in
  API; supported custom nodes remain configurable. Tron PublicNode uses its
  verified `/jsonrpc` path. Diagnostics probe actual read methods on the selected
  endpoint, including testnets and catalogued EVM history sources. Passing these
  checks does not prove every advertised capability or transaction broadcast.
- **EVM history availability:** only verified keyless indexers are configured.
  BNB Chain, Sonic, opBNB, Sei, Linea, Hyperliquid, Cronos, X Layer and
  Berachain have no built-in history source;
  Etherscan V2 and its API-key setting were removed by user request.

- **Keyless provider policy:** API-key configuration and authenticated provider
  adapters are removed. Polkadot/Westend and Bittensor read balances from
  `System.Account` storage over their own RPC; their history remains
  unavailable until a keyless indexer exists. Blockchair, SoChain and Trezor's
  Blockbooks refuse keyless clients and are not candidates. Cardano staking
  queries are unavailable; its keyless Koios broadcast is implemented.
