# Security

Every area of core that was read for fund safety and when: what its code
was read against, what was found correct, and each finding with where it
stands. A check is read-only: nothing was signed, funded or broadcast.

| File | What it holds |
|---|---|
| [notes.md](notes.md) | Per area: the sources, the scope, what was found correct, the findings and what was not covered. |
| [findings.json](findings.json) | Every finding as data: id, area, where in the code, what is at stake, its state and the open item that covers it. |

A finding's state is one of:

- **Fixed**: the code no longer has the problem.
- **Fixed in part**: part is fixed, and the row names the
  [OPEN-ITEMS.md](../../docs/OPEN-ITEMS.md) item that covers the rest.
- **Open**: the row names the item that covers it.
- **Not a defect**: the code or
  [CHAIN-SUPPORT.md](../../docs/CHAIN-SUPPORT.md) shows the behaviour is
  right or intended, and the row says why.

When a fix lands or an item is deleted, the finding's row in `notes.md` and
in `findings.json` changes with it. An id keeps its area's stem, and a
`TD` in it marks code that is untidy rather than wrong. Two areas can hold
one defect each from its own side, so the rows count findings as each area
read them, not distinct defects.

The 321 findings stand at 177 fixed, 44 fixed in part, 88 open and 12 not a
defect. The pass that compared every finding with the code again is the
entry of 2026-12-12 in `notes.md`; the newest entry is its first.

| At stake | Fixed | Fixed in part | Open | Not a defect |
|---|---|---|---|---|
| Funds: money can be lost or misdirected | 69 | 16 | 13 | 2 |
| Information: the wallet shows something false | 40 | 12 | 12 | 2 |
| Availability: a send or a feature fails | 35 | 8 | 6 | 0 |
| Privacy | 7 | 4 | 2 | 0 |
| Debt: code that is untidy rather than wrong | 26 | 4 | 55 | 8 |

| Area | Read against | Findings | Checked |
|---|---|---|---|
| [Secrets, derivation, amounts and the send flow](notes.md#secrets-derivation-amounts-and-the-send-flow-2026-12-12) | BIP-39 and SLIP-10, ARC-26, BIP-21 and BIP-321, OWASP's password storage guidance, SQLite's pragma documentation, the SDK vectors in `tests/vectors/` | 51: 25 fixed, 13 fixed in part, 13 open | 2026-12-23 |
| [Staged send pipeline](notes.md#staged-send-pipeline-2026-12-12) | The stage invariants `docs/ARCHITECTURE.md` states, SQLite's pragma documentation, the XRP Ledger's submission and transaction cost documentation | 14: 6 fixed, 3 fixed in part, 5 open | 2026-12-23 |
| [Destination validation, payment codes and the FFI surface](notes.md#destination-validation-payment-codes-and-the-ffi-surface-2026-12-12) | BIP-21, BIP-321, EIP-681, ARC-26, ARC-90, SEP-7, CIP-13, XLS-2, Solana Pay, TON's deep-link documentation, the associated token account program's interface | 21: 11 fixed, 2 fixed in part, 8 open | 2026-12-22 |
| [Network trust and dependencies](notes.md#network-trust-and-dependencies-2026-12-12) | Core's transport and endpoint code end to end, the TLS features in the manifests, rustsec.org | 20: 8 fixed, 3 fixed in part, 7 open, 2 not a defect | 2026-12-23 |
| [Bitcoin send path and Babylon staking](notes.md#bitcoin-send-path-and-babylon-staking-2026-12-12) | Babylon's Go source, UniSat's API documentation, vectors from bitcoinjs-lib, btc-staking-ts, bip322-js, runestone-lib and BIP-352 | 21: 10 fixed, 4 fixed in part, 6 open, 1 not a defect | 2026-12-23 |
| [UTXO networks other than Bitcoin](notes.md#utxo-networks-other-than-bitcoin-2026-12-12) | The networks' node sources (rusty-kaspa, dcrd, Litecoin Core's `libmw`, Peercoin, Bitcoin Gold, Dogecoin, Dash, Qtum, DigiByte, Chronik), SDK vectors | 15: 7 fixed, 2 fixed in part, 6 open | 2026-12-23 |
| [Monero and Zcash shielded](notes.md#monero-and-zcash-shielded-2026-12-12) | wallet2's source and Monero's burning-bug post-mortem, the pinned Monero and Zcash crates' sources, vectors from monero-ts, monero-python, polyseed and zcash-test-vectors | 17: 11 fixed, 2 fixed in part, 4 open | 2026-12-23 |
| [EVM networks, Safe multisig and ENS](notes.md#evm-networks-safe-multisig-and-ens-2026-12-12) | Safe.sol 1.4.1, safe-deployments, protocol-kit, the OP Stack, Mantle and Scroll gas oracle contracts, ethereum-lists/chains, the issuers' token address lists | 22: 11 fixed, 2 fixed in part, 8 open, 1 not a defect | 2026-12-23 |
| [Solana, Sui, Aptos and NEAR](notes.md#solana-sui-aptos-and-near-2026-12-12) | The associated token account and stake programs' sources, Sui's gas documentation, aptos-core's coin and delegation modules, SDK vectors | 23: 12 fixed, 4 fixed in part, 7 open | 2026-12-23 |
| [Tron, XRP Ledger and Stellar](notes.md#tron-xrp-ledger-and-stellar-2026-12-12) | xrpl.org (transaction cost, reliable submission, reserves, `AccountDelete`), Stellar's developer documentation and SEP-53, vectors from TronWeb, the ripple libraries and the Stellar SDKs | 24: 17 fixed, 4 fixed in part, 3 open | 2026-12-23 |
| [Cardano, TON, Internet Computer and Starknet](notes.md#cardano-ton-internet-computer-and-starknet-2026-12-12) | cardano-ledger's Babbage rules, CIP-40, the Koios API specification, the ICP ledger's protobuf definitions, Argent X's signer, @ton/ton's wallet source, SDK vectors | 19: 14 fixed, 1 fixed in part, 4 open | 2026-12-23 |
| [Substrate and Cosmos SDK networks](notes.md#substrate-and-cosmos-sdk-networks-2026-12-12) | substrate-bip39, sp-core and polkadot-sdk's pallets, polkadot.js, cosmos-sdk `x/auth`, Skip's feemarket module, cosmos/chain-registry, public RPC nodes read-only | 23: 16 fixed, 2 fixed in part, 4 open, 1 not a defect | 2026-12-22 |
| [Tezos, VeChainThor and Filecoin](notes.md#tezos-vechainthor-and-filecoin-2026-12-12) | Taquito's operation schema and the Octez documentation, thor's source, lotus's `send`, the Filecoin address documentation, SDK vectors | 12: 8 fixed, 4 open | 2026-12-23 |
| [Algorand and Hedera](notes.md#algorand-and-hedera-2026-12-12) | go-algorand's handlers, the Hiero mirror node's source, Hedera's transaction id and response code documentation, vectors from algosdk and `@hashgraph/sdk` | 13: 4 fixed, 2 fixed in part, 6 open, 1 not a defect | 2026-12-23 |
| [Dependency advisories](notes.md#dependency-advisories-2026-12-11) | rustsec.org and the crates.io index, for every crate name in `Cargo.lock` | 26: 17 fixed, 3 open, 6 not a defect | 2026-12-23 |
