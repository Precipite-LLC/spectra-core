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

The 345 findings stand at 319 fixed, 7 fixed in part, 3 open and 16 not a
defect. The pass that compared every finding with the code again is the
entry of 2026-12-12 in `notes.md`; the newest entry is its first.

| At stake | Fixed | Fixed in part | Open | Not a defect |
|---|---|---|---|---|
| Funds: money can be lost or misdirected | 97 | 4 | 1 | 3 |
| Information: the wallet shows something false | 67 | 1 | 0 | 2 |
| Availability: a send or a feature fails | 55 | 2 | 1 | 0 |
| Privacy | 14 | 0 | 1 | 1 |
| Debt: code that is untidy rather than wrong | 86 | 0 | 0 | 10 |

| Area | Read against | Findings | Checked |
|---|---|---|---|
| [Monero offline signing](notes.md#monero-offline-signing-2026-12-27) | wallet2's source, and the official v0.18.5.5 wallet and daemon on a private regtest chain | none | 2026-12-27 |
| [Cosmos SDK staking](notes.md#cosmos-sdk-staking-2026-12-27) | cosmos-sdk's `x/staking` and `x/distribution` definitions, vectors from CosmJS, fifteen networks' nodes read-only | none | 2026-12-27 |
| [CashTokens](notes.md#cashtokens-2026-12-27) | CHIP-2022-02 and its test vectors, Bitcoin Cash Node's source, `@bitauth/libauth`'s virtual machine | none | 2026-12-27 |
| [Secrets, derivation, amounts and the send flow](notes.md#secrets-derivation-amounts-and-the-send-flow-2026-12-12) | BIP-39 and SLIP-10, ARC-26, BIP-21 and BIP-321, OWASP's password storage guidance, SQLite's pragma documentation, the SDK vectors in `tests/vectors/` | 53: 50 fixed, 2 fixed in part, 1 not a defect | 2026-12-26 |
| [Staged send pipeline](notes.md#staged-send-pipeline-2026-12-12) | The stage invariants `docs/ARCHITECTURE.md` states, SQLite's pragma documentation, the XRP Ledger's submission and transaction cost documentation | 16: 15 fixed, 1 not a defect | 2026-12-26 |
| [Destination validation, payment codes and the FFI surface](notes.md#destination-validation-payment-codes-and-the-ffi-surface-2026-12-12) | BIP-21, BIP-321, EIP-681, ARC-26, ARC-90, SEP-7, CIP-13, XLS-2, Solana Pay, TON's deep-link documentation, the associated token account program's interface | 21: 20 fixed, 1 not a defect | 2026-12-25 |
| [Network trust and dependencies](notes.md#network-trust-and-dependencies-2026-12-12) | Core's transport and endpoint code end to end, the TLS features in the manifests, rustsec.org | 20: 18 fixed, 1 fixed in part, 1 not a defect | 2026-12-26 |
| [Bitcoin send path and Babylon staking](notes.md#bitcoin-send-path-and-babylon-staking-2026-12-12) | Babylon's Go source, UniSat's API documentation, ord's and the Layer 1 Foundation's documentation, Magic Eden's msigner, vectors from bitcoinjs-lib, btc-staking-ts, bip322-js, runestone-lib, micro-ordinals and BIP-352 | 25: 24 fixed, 1 not a defect | 2026-12-26 |
| [UTXO networks other than Bitcoin](notes.md#utxo-networks-other-than-bitcoin-2026-12-12) | The networks' node sources (rusty-kaspa, dcrd, Litecoin Core's `libmw`, Peercoin, Bitcoin Gold, Dogecoin, Dash, Qtum, DigiByte, Chronik), SDK vectors | 20: 17 fixed, 2 fixed in part, 1 not a defect | 2026-12-26 |
| [Monero and Zcash shielded](notes.md#monero-and-zcash-shielded-2026-12-12) | wallet2's source and Monero's burning-bug post-mortem, the pinned Monero and Zcash crates' sources, vectors from monero-ts, monero-python, polyseed and zcash-test-vectors | 17: 16 fixed, 1 not a defect | 2026-12-26 |
| [EVM networks, Safe multisig and ENS](notes.md#evm-networks-safe-multisig-and-ens-2026-12-12) | Safe's contracts 1.3.0 and 1.4.1, safe-deployments, protocol-kit, the OP Stack, Mantle and Scroll gas oracle contracts, ethereum-lists/chains, the issuers' token address lists | 23: 22 fixed, 1 not a defect | 2026-12-26 |
| [Solana, Sui, Aptos and NEAR](notes.md#solana-sui-aptos-and-near-2026-12-12) | The associated token account and stake programs' sources, Sui's gas documentation, aptos-core's coin and delegation modules, SDK vectors | 26: 26 fixed | 2026-12-26 |
| [Tron, XRP Ledger and Stellar](notes.md#tron-xrp-ledger-and-stellar-2026-12-12) | java-tron's, rippled's and stellar-core's source, xrpl.org (transaction cost, reliable submission, reserves, `AccountDelete`), Stellar's developer documentation and SEP-53, vectors from TronWeb, the ripple libraries and the Stellar SDKs | 25: 25 fixed | 2026-12-26 |
| [Cardano, TON, Internet Computer and Starknet](notes.md#cardano-ton-internet-computer-and-starknet-2026-12-12) | cardano-ledger's Babbage rules and Conway CDDL, CIP-30, CIP-40, CIP-95, CIP-105 and CIP-129, TON's multisig-contract-v2, the Koios API specification, the ICP ledger's protobuf definitions, Argent X's signer, @ton/ton's wallet source, SDK vectors | 23: 23 fixed | 2026-12-26 |
| [Substrate and Cosmos SDK networks](notes.md#substrate-and-cosmos-sdk-networks-2026-12-12) | substrate-bip39, sp-core and polkadot-sdk's pallets, polkadot.js, cosmos-sdk `x/auth`, Skip's feemarket module, cosmos/chain-registry, public RPC nodes read-only | 23: 22 fixed, 1 not a defect | 2026-12-26 |
| [Tezos, VeChainThor and Filecoin](notes.md#tezos-vechainthor-and-filecoin-2026-12-12) | Taquito's operation schema and the Octez documentation, thor's source, lotus's `send`, the Filecoin address documentation, SDK vectors | 12: 12 fixed | 2026-12-25 |
| [Algorand and Hedera](notes.md#algorand-and-hedera-2026-12-12) | go-algorand's handlers, the Hiero mirror node's source, Hedera's transaction id and response code documentation, vectors from algosdk and `@hashgraph/sdk` | 13: 10 fixed, 2 fixed in part, 1 not a defect | 2026-12-25 |
| [Dependency advisories](notes.md#dependency-advisories-2026-12-11) | rustsec.org, OSV and the crates.io index, for every crate name in `Cargo.lock` | 28: 19 fixed, 3 open, 6 not a defect | 2026-12-26 |
