# Tests

| Where | What | Run with |
|---|---|---|
| `core/src/<domain>/tests/` | A module's rules, with private access | `make test` |
| `core/tests/` | Core tests that need their own process; shared reference data in `fixtures/` | `make test` |
| [`tests/acceptance/`](acceptance/) | The real `spectra` binary across processes, against loopback nodes | `make test-cli` |
| [`tests/vectors/`](vectors/) | Independent SDK generators for `core/tests/fixtures/`; not tests themselves | By hand, below |

This directory holds the acceptance suites and the generators. Build and
source-check tools live in [`scripts/`](../scripts/README.md). Run everything
from the repository root.

A core test that needs a file takes its path from
`crate::test_support::temp_path`: a `spectra-test-*` directory of its own
under the system temp directory, removed with everything in it (a database's
`-wal` and `-shm` files, its Zcash data) when the returned `TempPath` drops,
a failing test included. A helper that opens a database returns the
`TempPath` with it. `core/tests/` uses `tempfile` directly.

`core/tests/transport_before_open.rs` checks that nothing leaves the device
until a store says whether to use Tor. The policy is unknown only once in a
process, and core's unit tests start with Tor stated off.

## CLI acceptance

These tests exercise the `spectra` command-line program using temporary databases.
When node responses are needed, they start mock servers on `127.0.0.1`; they do
not broadcast transactions to real chains. Databases and servers are cleaned up
when tests finish. The environment must allow binding local ports.

`python3 -B tests/acceptance [path/to/spectra]` (what `make test-cli` runs)
builds the CLI and the Zcash and MWEB fixture programs unless given a binary,
starts every suite below but the optional `monero_regtest.py` at once — each
owns its data directories and loopback nodes — and meanwhile checks what only
the binary shows: state across
processes, the SQLite store and sealed secret files, exit codes, confirmation
gates and the loopback network guard. `SPECTRA_LOOPBACK_ONLY` makes core refuse
and journal any request beyond loopback; a journaled request fails the run,
and a refusal core cannot journal makes the CLI exit 70.
Rules themselves are tested in core.

Every suite builds on [`acceptance/harness.py`](acceptance/harness.py): the
binary under test, `Spectra` (one data directory and the environment its
processes see, with `run`, `fail` and `process`), `serve` (a loopback node for
a block's length) with the `Handler` and `JsonRpc` bases, `fixture` for
`core/tests/fixtures/`, `companion` and `ChainFixture` for the fixture
programs, the multisig helpers `Spectra.sign` and `signed_by`, the Sui GraphQL
answers `sui_object`, `sui_objects` and `sui_simulated`, and `suite` for a node
another suite defines. Suites check with `assert`, so the harness refuses
to load under `python -O` or `PYTHONOPTIMIZE`.

| Suite | Purpose |
|---|---|
| `send.py` | A password-protected owned send: `send owned-broadcast` is refused without `--yes`; with it and the password from the environment it broadcasts exactly once. |
| `endpoints.py` | The listing's built-in/custom source filter, the health verdict the CLI aggregates (networks without APIs, unreachable endpoints, an indexer that names its network by its genesis block); a network with no endpoint told apart from one whose only endpoint fails, by the probe and by a balance read (refused as served by no endpoint, exit 3, against the provider's HTTP 500, a failure with exit 1), staking and a Monero scan with no endpoint refused the same way, and its balance read from that endpoint once it answers, against a loopback Blockbook node; a probe that fails a node on another network; a custom endpoint on another network answering no read, alone or beside the network's own; `--endpoint` reading through the named node alone, and a broadcast to a node on another network refused with nothing submitted. |
| `send_stages.py` | An EVM send built, signed and broadcast in separate processes: nothing submitted before `broadcast-signed --yes`, an identical retry, and two processes racing to sign at one nonce, one refused as reserved until the winner is discarded; a submitted send is not discarded. |
| `send_polkadot.py` | A Polkadot Asset Hub send across processes: a fee changed at broadcast submits nothing, one broadcast, an unchanged rebroadcast, polled finality, recovery after a lost status write, and a failed outcome with its cursor kept; then a USDT `Assets.transfer` built, signed and broadcast in separate processes. |
| `send_cardano.py` | A Cardano phrase wallet's balance summed over its account's used addresses, an address naming its stake key under another payment key left out, and a send drawing on two of them with a memo built, signed for each and broadcast once, exactly as signed, carrying the memo as its CIP-20 message. |
| `cip113.py` | A CIP-113 token at a phrase wallet's smart wallet listed and refreshed under its standard, in history, its issuer's terms read from the registry, a send of it refused, and the phrase restored into a fresh data directory finding it again; a policy the registry does not list is neither listed nor given terms. |
| `send_tokens.py` | A TON jetton send built from the jetton wallet its master names for the sender, with a comment that reaches its signed message, broadcast once, then an incomplete trace, an aborted one and a lost status write recovered to its final outcome across processes. |
| `send_icp_zcash.py` | ICP and transparent Zcash sends built, signed and broadcast in separate processes against loopback providers, with an identical retry; a transparent Zcash send from a chosen coin to two recipients and its change. |
| `trc10.py` | A mainnet TRC-10 send broadcast once with its `TransferAssetContract` body, polled to confirmed and recorded with its token and amount. |
| `staking.py` | One stake per account chain and a DOT pool stake across processes: the stored artifact reopened exactly, a broadcast refusal, a same-bytes retry, and exact-hash and finalized recovery. |
| `nfts.py` | ERC-721 and ERC-1155 transfers signed and broadcast, exactly the ethers.js bytes submitted. |
| `nfts_cardano.py` | A Cardano phrase wallet's CIP-25 and CIP-68 NFTs listed apart from its tokens, and one sent, signed in another process and broadcast once as signed. |
| `dapp_cardano.py` | A Cardano wallet's dApp connection against a loopback Koios, each step a process of its own: a page that reads nothing until the user connects its origin, the connection kept across processes, a dApp's transaction reviewed in one process and signed with the review's digest in another with cardano-serialization-lib's witnesses, a wrong digest refused, a signed transaction submitted once, a page given CIP-95 reading the DRep key and having a vote and data signed by it, an http page refused, and a disconnected page reading nothing again. |
| `dapp_bitcoin.py` | A Bitcoin phrase wallet's dApp connection against a loopback Esplora and UniSat Ordinals indexer, each step a process of its own: a page that reads nothing until the user connects its origin, the connection kept across processes, a dApp's PSBT reviewed in one process and signed, finalized and broadcast once with the review's digest in another, an inscribed coin listed for sale once its indexer names what it carries, a declined request answered with the user's rejection, and a disconnected page reading nothing again. |
| `zcash_shielded.py` | Zcash shielded funds against `spectra-zcash-fixture`, a loopback lightwalletd whose synthetic chain checks each transaction as a node would and journals what it paid whom, and which takes `refuse`, `mine` and `fund` on stdin: scanning from the restore height, shielding, a shielded payment with a memo only its recipient reads, paying a transparent address, a scanned ZIP-321 code's two payments in one transaction, recovery into a second data directory, the account watched in a third by the unified full viewing key it exports, a TEX address given after another recipient built as one given first, a TEX payment's two transactions with its refused second sent again, a never-mined second's value found only once its address's check is due and then shielded back, a restore height past the tip refused, a created wallet's estimate past the tip starting its account 100 blocks below it, and a transparent payment mined below that found and shielded; the Sapling parameters the one request beyond loopback, refused. |
| `litecoin_mweb.py` | Litecoin MWEB funds against `spectra-litecoin-mweb-fixture`, a loopback Litecoin node and Esplora indexer whose synthetic chain — independent of core's MWEB, its transactions decoded by the `litecoin` crate — proves every light-client answer, checks each transaction as a node would and journals what it paid whom: a scan of forty thousand outputs in batches, a payment inside MWEB, a peg-out, a peg-in to the wallet, recovery at another path, and a node on another network refused. |
| `send_cash_tokens.py` | CashTokens sent from Bitcoin Cash wallets against a loopback Blockbook and token registry, across processes: a phrase wallet states its token address, lists its holding, is refused a recipient whose address takes no tokens and sends part of it, the rest paid back; a 2-of-3 account pays the token between two cosigners in their own data directories, submitted once. |
| `send_brc20.py` | A Taproot wallet sends a BRC-20 token against a loopback Esplora and UniSat Ordinals indexer, across processes: a transfer inscribed and signed in one, its second transaction refused by the node and the stored pair submitted again by another, then the inscription sent whole to the recipient. The same wallet restored in an empty directory takes back a first transaction whose second is lost, which the directory still holding the pair is refused. |
| `send_bitcoin.py` | A Bitcoin phrase wallet's sends against a loopback Esplora and UniSat Ordinals indexer, across processes: a coin frozen in one process and one the indexer leaves out are refused by the next; a send spending the coin it chose, paying two recipients and an `OP_RETURN` memo, signed without broadcast and broadcast once as signed; then replaced at a higher rate from what it signed, its record marked replaced. |
| `multisig_psbt.py` | A 2-of-3 P2WSH multisig on Bitcoin across three data directories against a loopback Esplora: receive, discovery and balance kept across processes, a PSBT signed by two cosigners in their own data directories, joined and broadcast once, and followed from the history; submit and discard ask for `--yes`. |
| `multisig_safe.py` | A Safe's policy read from a loopback node, two owners signing in their own data directories and one executing once in a send of its own; a second execution refused as already submitted; then a change of owners read alike in both directories and signed by both, and a new Safe deployed at the address its review names and watched there. |
| `multisig_tron.py` | A Tron account's active permission multi-signed in two data directories, joined and broadcast once; USDT paid and the permission's signers changed the same way; `wallet receive` warned of for the key the account was taken from, and not for its signer. |
| `multisig_xrp.py` | An XRP signer-list payment with a destination tag signed in two data directories, joined, finalized and submitted once against a loopback rippled; an issued currency paid and the signer list changed the same way. |
| `multisig_stellar.py` | A Stellar memo payment signed by two signers in two data directories, joined and submitted once against a loopback Horizon; an issued asset paid and the signers changed the same way. |
| `multisig_aptos.py` | An Aptos MultiKey transfer signed for the gas its simulation measures, in two data directories, joined and submitted once against a loopback node, and one of a fungible asset the same way. |
| `multisig_cardano.py` | A Cardano native-script spend returning a token to the script, witnessed by two CIP-1854 keys in two data directories, joined and submitted once against a loopback Koios, and a payment of a tracked token reviewed alike in both. |
| `multisig_substrate.py` | A pallet-multisig transfer on Asset Hub against a node that keeps the pallet's state: approved by hash in one data directory and with its call in another, which executes it; each review's fee and deposit, and the transfer marked sent, by listing the sessions with no signer, only once the executing approval's block shows it succeeded; a discard refused until its history record is polled to confirmed; then a session stored in a form no longer read, listed with why, refused a signature and discarded by its id; another transfer cancelled by the signatory who approved it first, refused where that signatory has no wallet, and its sessions ended by it; an asset paid by the same two approvals. |
| `multisig_ton.py` | A TON multisig v2 against a toncenter that keeps the multisig's and its orders' state: one signer's W5 wallet proposes an order, another's approves it in a second data directory and executes it; a jetton paid and the multisig's signers changed the same way. |
| `issued_assets.py` | XRP Ledger and Stellar trust lines opened, paid through and removed, each signed once and broadcast once as signed, and recorded in history by kind. |
| `send_solana_sui.py` | A Solana Pay code read by `send scan` and paid with its amount, memo and both references, the signed message read back; a Sui send whose gas and amount come from the address balance alone. Each is built, signed and broadcast once with exactly the reviewed bytes, and an unreadable reference or an amount past the balance stores nothing. |
| `wallet_operations.py` | Operations a wallet's page builds, against loopback nodes: closing XRP and Stellar accounts, deleting a NEAR access key, refunding NEAR token storage, merging Sui coins and closing Solana token accounts, each built, signed, broadcast once with the exact signed bytes and recorded in history; a refused closing stores nothing. |
| `icp_staking.py` | An ICP neuron stake signed and reopened, then refused before funding on a forged certificate; recheck and repair leave the stored payload unchanged. |
| `staking_cardano.py` | A Cardano phrase wallet's first delegation registering its stake key, signed in another process and broadcast once as signed; the key then a position whose reward claim fails until its vote is delegated to a predefined DRep, after which its rewards are withdrawn. |
| `staking_cosmos.py` | A delegation on Osmosis's test network built in one process, signed in another and broadcast once as signed; the position then listed with what it earned, its rewards claimed and half of it undelegated, each its own transaction and its own kind of history record; a jailed validator refused and nothing stored. |
| `staking_babylon.py` | A Bitcoin stake through Babylon Genesis against one loopback node serving Esplora, the UniSat indexer and a Babylon gateway: refused without a registering Babylon Genesis wallet; its coins held while its registration can land, and taken by the next stake once it cannot; signed with nothing sent, registered on Babylon by its first broadcast and held until the covenant committee signs, then sent to Bitcoin as the bytes Babylon holds; found again from history in a restored data directory, unbonded with the committee's quorum (each signature checked over a BIP-341 sighash the suite computes), refused a withdrawal before the unbonding has passed, then withdrawn to the wallet; its rewards claimed from the registering wallet once, and refused before any are earned and after; Babylon's dApp connected to both wallets and its registration signed as the wallet's own is. |
| `send_near.py` | A NEAR send across processes: a refused broadcast submits nothing, an uncertain one is retried with the same bytes, and the final status is recovered before the nonce, expiry or fee could change. |
| `send_cosmos.py` | A Cosmos Hub send with a memo across processes: signing submits nothing, a node's refusal leaves it uncertain with its reason, the retry submits the same bytes with the memo and timeout height, and the status poll confirms it. |
| `monero_offline.py` | The device that signs a view-only Monero wallet's sends, from files the official wallet wrote, with no endpoint to reach: key images for its outputs, the review of three unsigned transactions and their signed files, each by a process of its own; an existing file, a file changed or of another wallet, a wrong digest or password and a view-only wallet are refused and write nothing. |
| `monero_regtest.py` | Optional: a real `monerod` behind a loopback proxy, with the `monero-wallet-rpc` shipped beside it restoring the payer's seed to check accounts and change, checking every payment, spend and reserve proof Spectra makes while Spectra checks its own, exporting the key images a view-only wallet imports (with `monero-wallet-cli`) and the spend key another restores from, and exchanging the offline-signing files of a view-only wallet and one with the spend key both ways, each side Spectra and the official wallet in turn; a send the proxy withholds is cancelled, and settles against its cancel. Run by hand with `--monerod /path/to/monerod`. Not part of `make test-cli`. |

Each suite exercises only what the binary alone shows; the rules behind it are
cargo tests in core. A suite is a script: it defines its nodes and helpers, and
runs its scenarios in order under `if __name__ == '__main__':`, so another suite
can load it for a node (`harness.suite`). A failed assertion ends the suite. No
third-party Python packages are required. Run a whole suite:

```sh
python3 -B tests/acceptance/send_stages.py target/debug/spectra
```

A suite run on its own is confined to loopback as the driver's are: the
harness journals what core refuses and fails the run when anything was. Mock
nodes verify requests, error handling and persistence; they do not establish
acceptance by a real chain.

## Test reference data generation

These scripts use independent SDKs to generate reference results for Rust and
CLI tests in [`core/tests/fixtures/`](../core/tests/fixtures/): addresses, keys,
transaction bytes, hashes and signatures. Keeping the generators makes the
reference data reproducible and inspectable without using core's implementation
to compute its own expected results. Every `.cjs` generator has fixture data
consumed by tests.

The `.cjs` extension selects Node.js CommonJS, matching the scripts' `require()`
imports. These are developer tools; the app, builds and normal test runs use
the checked-in fixtures and do not run the generators. Regenerate only when
changing or extending the reference cases.

The generators live in [`vectors/`](vectors/) and share one install:
`package.json` pins one version of every SDK they load, but two of
`@mysten/sui` (3.2.0, as `mysten-sui-3`, for address balances alone), and
`package-lock.json` the rest of the tree. Install it once (into the ignored
`tests/vectors/node_modules/`), then run a generator from the repository root
with the line in its header; each writes its own fixture:

```sh
npm ci --ignore-scripts --prefix tests/vectors
node tests/vectors/generate-account-key-vectors.cjs
```

Two pins are held back on purpose: `@noble/hashes` stays on 1.x because the
DFINITY 3.4.3 packages require it as a peer, and `overrides` keeps bip322-js
2.0.0 on bitcoinjs-lib 6.1.8: from 6.1.9 its fee check rejects the UTXO-less
`to_spend` transaction bip322-js builds. Babylon's btc-staking-ts 2.8.6 takes
bitcoinjs-lib 6.1.7 as a peer, which the top level's 7.0.2 cannot satisfy, so
the two sit in the install's one workspace, [`vectors/babylon/`](vectors/babylon/),
installed with the rest; its generator loads them from there. Some fixtures hold randomized
values (Taproot BIP-322, sr25519, Kaspa and Monero message signatures, new
TON mnemonics, and the Monero proof and offline-signing wallets and chains),
which change on every run. The Python generators and `polyseed-vectors.c` are
not part of the install: their headers give their own setup, and the Monero
phrase generator's Polyseed build steps use that helper source.

| File | Purpose |
|---|---|
| `generate-trc10-send-vectors.cjs` | Independent TronWeb 6.0.4 TRC-10 protobuf, digest and signature references. |
| `generate-account-staking-vectors.cjs` | Solana, Sui, Aptos and NEAR staking transactions from each network's SDK: Solana's instructions are @solana/web3.js's `StakeProgram`, less the sysvar accounts the current stake interface no longer takes. |
| `generate-polkadot-staking-vectors.cjs` | Independent @polkadot/types 17.0.2 metadata, storage values and nomination-pool call references. |
| `generate-asset-hub-asset-vectors.cjs` | `Assets.transfer` calls on Polkadot and Westend Asset Hub, and the `Asset`, `Account` and `Metadata` storage keys and values a transfer reads, from @polkadot/types 17.0.2 and each runtime's metadata. |
| `generate-icp-staking-vectors.cjs` | NNS governance calls and replies, owned and queued-maturity neurons among them, in DFINITY's generated binding of the canister ([`vectors/icp/governance.idl.mjs`](vectors/icp/governance.idl.mjs)), with ingress IDs and secp256k1 update/read-state signatures from the DFINITY 3.4.3 SDKs. |
| `generate-icp-transfer-vector.cjs` | An ICP ledger transfer as Rosetta takes it: the `send_pb` argument from the ledger's protobuf messages (protobufjs, which @hashgraph/sdk installs) and the signed update and read_state envelopes from the DFINITY 3.4.3 SDKs. |
| `generate-ton-v4r2-vectors.cjs` | @ton/ton v4R2 wallet transfers: active, deploying (with an expiry, as an active wallet's has), with a comment and with one past a cell; optionally decodes BoCs core exported. |
| `generate-ton-get-method-vectors.cjs` | TEP-74 `get_wallet_address` and `get_wallet_data` through @ton/ton's own TON Center client: the owner slice it sends for six addresses on both workchains in raw and friendly forms, the wallet addresses and wallet data it reads from TON Center–shaped answers, and four answers it refuses. |
| `generate-transfer-vectors.cjs` | Sui and Aptos native transfers, Solana SOL and SPL transfers and Tron TRX and TRC-20 transfers, signed by each network's SDK from the abandon phrase. |
| `generate-token-send-vectors.cjs` | Sui, Aptos and TON (v4R2 jetton, with and without a comment) token-transfer references from the official SDKs. |
| `generate-xrp-payment-vector.cjs` | XRPL payment signing reference, with its `LastLedgerSequence`, from the official XRPL packages, and the transaction's id from xrpl.js `hashes.hashSignedTx`. |
| `generate-payment-memo-vectors.cjs` | XRP destination tags and Stellar text/ID memos on payments and account closing, each with its expiry (`LastLedgerSequence`, time bounds), from each network's SDK; the Stellar ones are built by the SDK's `TransactionBuilder`; each with the id its SDK gives the signed transaction (xrpl.js `hashSignedTx`, the Stellar SDK's `hash()`). |
| `generate-cosmos-vectors.cjs` | Phrase addresses on every Cosmos SDK network, and bank `MsgSend` transfers with memos, three under a test network's chain id, signed and hashed by CosmJS 0.39.0 (SDK secp256k1) and by CosmJS's protobuf with ethers.js's signing key (Ethermint `eth_secp256k1`, Injective and Dymension); the staking module's delegation, undelegation and payout of rewards signed alike; and Babylon Genesis's `MsgWithdrawReward`, encoded by @babylonlabs-io/babylon-proto-ts 1.22.1. |
| `generate-substrate-metadata-hash-vectors.cjs` | Each Substrate network's RFC-0078 metadata hash, from @polkadot-api/merkleize-metadata 1.3.3 over its runtime's V15 metadata with its symbol and decimals. Run before the transfer and multisig generators, which sign with it. |
| `generate-substrate-transfer-vectors.cjs` | `Balances.transfer_keep_alive` on Polkadot, Bittensor, Kusama Asset Hub and Astar from @polkadot/types 17.0.2 and each runtime's metadata: call, signing payload and signed extrinsic with the metadata hash enabled, and captured finalized blocks' dispatch outcomes; every extrinsic mortal from a named birth block, with each runtime's `System.BlockHashCount` and `ExtrinsicEra`'s bytes, period, phase and birth for periods and blocks at the edges. |
| `generate-algorand-vectors.cjs` | Algorand 25-word mnemonics, ARC-52 BIP-39 accounts (xhd-wallet-api) and `pay` transactions encoded, named and signed by algosdk 3.9.0, two bound to TestNet's genesis and four carrying a note, to the longest. |
| `generate-vechain-vectors.cjs` | VeChainThor accounts and dynamic-fee (type `0x51`) VET, VTHO and VIP-180 transfers from @vechain/sdk-core 2.1.0, one under the testnet's chain tag, and two transactions from each network decoded by it. |
| `generate-filecoin-vectors.cjs` | Filecoin `f1` accounts and a Calibration `t1` one at coin type 1, addresses of every protocol a send pays, and messages with their CIDs and signatures from Zondax's filecoin-signing-tools, checked against Glif's address codec; one message each from mainnet and Calibration. |
| `generate-tezos-vectors.cjs` | Tezos `tz1` accounts and `edsk` keys, and reveal and transaction operations forged for protocol 026, signed and hashed by Taquito 25.2.0; five mainnet and two Shadownet operations, included under protocol 025 and under 026, hashed again. |
| `generate-starknet-vectors.cjs` | Ready (Argent X) Stark keys and class 0.4.0 addresses, and STRK and ETH v3 invokes with the deploy an undeployed account sends first, on mainnet and Sepolia, each with the body its RPC channel posts, from starknet.js 11.6.1; the key derivation is held to argent-x's own test keys. |
| `generate-hedera-vectors.cjs` | Hedera keys on each derivation profile, both readings of a bare key, HIP-15 checksums on mainnet and testnet, and HBAR transfers signed for one to three nodes, from @hashgraph/sdk 2.81.0. |
| `generate-message-signature-vectors.cjs` | Legacy Bitcoin-family, BIP-322, EVM, Tron, Solana, Sui and Substrate message signatures from independent libraries; Cardano CIP-8 data signatures, Kaspa personal messages and Monero `SigV2` from each network's SDK. |
| `generate-stellar-message-vectors.py` | Stellar SEP-53 message signatures from the Stellar SDK for Python. |
| `generate-zcash-nu7-vectors.py` | Two Zcash mainnet transactions mined under NU7, as Zebra decodes them for the built-in Blockbook, with the outputs they spend: a transparent V5 payment and a V6 shielding into Ironwood. |
| `generate-near-vectors.cjs` | NEAR transactions from @near-js/transactions, one signer for all: a transfer, an `ft_transfer` call, a `DeleteKey`, a NEP-145 `storage_unregister` (empty arguments, one yoctoNEAR) and a token transfer with and without the recipient's storage registration. |
| `generate-cip113-vectors.cjs` | CIP-113 smart wallet addresses behind a phrase's base addresses and every address shape with a payment credential on mainnet and Preprod, the CIP's own Preview example, and mainnet registry nodes decoded as Plutus data, from the Cardano Serialization Library. |
| `generate-cardano-account-vectors.cjs` | CIP-1852 account public keys as CIP-5 `acct_xvk`, their stake addresses and receive and change base addresses on mainnet and Preprod and with a passphrase, an address naming an account's stake key under another account's payment key, and a transfer from three of an account's addresses witnessed by each one's key, from the Cardano Serialization Library. |
| `generate-cardano-memo-vectors.cjs` | Cardano transfers carrying a CIP-20 message, one line and three split between characters, with their auxiliary data, body, signed transaction and minimum fee, from the Cardano Serialization Library. |
| `generate-cardano-staking-vectors.cjs` | Cardano Conway staking transactions witnessed by the payment and stake keys: stake key registration with a pool delegation, vote delegation to a key DRep and to both predefined DReps, a reward withdrawal and a withdrawal with deregistration, each with its body, signed transaction and minimum fee, from the Cardano Serialization Library. |
| `generate-cardano-stake-address-vectors.cjs` | The CIP-19 stake address behind a phrase's base address and behind every base-address credential mix, and none behind enterprise and pointer addresses, from the Cardano Serialization Library. |
| `generate-cardano-dapp-vectors.cjs` | CIP-30 for a phrase wallet: a dApp's transaction spending the wallet's own and change addresses and a script's output, with collateral, a mint, a vote delegation, a reward withdrawal, a required signer and a CIP-20 message, and the vkey witness set the wallet's keys add; the same spending another key's output; an unspent output and a balance as `getUtxos` and `getBalance` encode them; CIP-8 `signData` by an address and by the reward address; and the DRep key and its ids, a transaction of votes, of all seven kinds of proposal, of each DRep certificate and of the treasury fields, and `signData` by the DRep key, from the Cardano Serialization Library and cardano-message-signing. |
| `generate-sui-merge-vectors.cjs` | Sui coin merges, a token type's and SUI's own, and a send's cancel, from @mysten/sui. |
| `generate-sui-address-balance-vectors.cjs` | Sui transactions that draw on the address balance, from @mysten/sui 3.2.0: SUI and a token sent from it alone and beside coin objects, a merge whose gas it pays and a stake. |
| `generate-solana-pay-vectors.cjs` | SOL and token transfers with a memo and references laid out as @solana/pay's `createTransfer` does, compiled by @solana/web3.js. |
| `generate-solana-close-accounts-vector.cjs` | Closing SPL and Token-2022 accounts by @solana/spl-token's `CloseAccount` instruction, compiled and signed by @solana/web3.js. |
| `generate-cardano-asset-vectors.cjs` | Cardano transfers carrying native assets, and payments to Byron addresses (an Icarus address and one carrying a 64-byte derivation path, read back by CSL), with each output's minimum ADA and the minimum fee, and Conway's charge for reference scripts about its 25,600-byte steps, from the Cardano Serialization Library. |
| `generate-nft-transfer-vectors.cjs` | ERC-721 and ERC-1155 `safeTransferFrom`, `ownerOf`, `balanceOf` and ERC-165 calls for token ids up to 2^256 − 1, and two transfers signed as EIP-1559 transactions, from ethers.js. |
| `generate-approval-vectors.cjs` | An EVM wallet's approvals (an ERC-20 allowance, one kept in Permit2, a single NFT's, an NFT collection's operator): each one's event topics, the calls that read it and the call that revokes it, from ethers.js. |
| `generate-issued-asset-vectors.cjs` | XRP Ledger issued-currency payments (with SendMax) and TrustSet, rippled's amount encoding, and Stellar credit-asset payments and ChangeTrust, each with its expiry, from ripple-binary-codec and the Stellar SDK's `TransactionBuilder`; each with the id its SDK gives the signed transaction (xrpl.js `hashSignedTx`, the Stellar SDK's `hash()`). |
| `generate-solana-token-2022-vectors.cjs` | Token-2022 `TransferCheckedWithFee` and a transfer hook's extra accounts, every seed kind, resolved by @solana/spl-token; whether each address it names is on the curve, by @solana/web3.js. |
| `generate-account-closing-vectors.cjs` | XRP AccountDelete and Stellar AccountMerge, each with its expiry, built and signed by the official XRPL packages and the Stellar SDK; each with the id its SDK gives the signed transaction (xrpl.js `hashSignedTx`, the Stellar SDK's `hash()`). |
| `generate-derivation-profile-vectors.cjs` | Addresses for every registry derivation profile at accounts 0 and 1, from independent libraries, with the version bytes and prefixes of each network's node ([`vectors/utxo-networks.cjs`](vectors/utxo-networks.cjs)) where no library has them. |
| `generate-evm-legacy-vectors.cjs` | Legacy EIP-155 transactions on Kava EVM, Merlin, Metis and Ethereum Classic (native transfers, an ERC-20 transfer, a gas price past 2^32 wei): signing payload, signed bytes and hash, from ethers.js. |
| `generate-evm-signed-transaction-vectors.cjs` | Signed EVM transactions of each type a wallet's send can be (legacy with and without EIP-155, EIP-2930, EIP-1559 transfers, a contract creation and a call with an access list, an EIP-7702 authorization, a blob transaction, and transfers by another key, on OP Mainnet and at another nonce) from ethers.js, with their hashes, the sender viem 2.56.9 recovers and the fields `eth_getTransactionByHash` gives as go-ethereum formats them. |
| `generate-ens-vectors.cjs` | ENS names as ENSIP-15 normalizes them and EIP-137 hashes them (every printable ASCII character, hyphens, underscores, capitals, other scripts and emoji), from viem 2.56.9 checked against ethers.js 6.17.0. |
| `generate-account-key-vectors.cjs` | Account extended public keys in each UTXO network's encoding, from bip39, bip32 and tiny-secp256k1; single-key output descriptors (`pkh`, `sh(wpkh)`, `wpkh`, `tr`) with BIP-380 checksums and the receive and change addresses bitcoinjs-lib derives from them. |
| `generate-bitcoin-cash-vectors.cjs` | Bitcoin Cash spends signed with `SIGHASH_ALL\|FORKID\|UTXOS`, their preimages and signatures from @bitauth/libauth, whose Bitcoin Cash virtual machine accepts them and whose eCash one refuses them; CashToken spends that pay out every token, and a 2-of-3 P2SH one with its BCHN PSBT, run in the same machine. |
| `generate-account-utxo-vectors.cjs` | Signed transactions spending several account addresses with separate input keys, one paying two recipients and an `OP_RETURN` memo, from bitcoinjs-lib and kaspa-wasm, with kaspa-wasm's id for the Kaspa transaction, and per Bitcoin script type (P2PKH, P2SH-P2WPKH, P2WPKH, P2TR, and a P2PKH input beside a P2WPKH one) a two-input spend with and without change, with bitcoinjs-lib's virtual size and weight, and the compute mass kaspa-wasm's `MassCalculator` counts for signed Kaspa spends to each kind of address. |
| `generate-runestone-vectors.cjs` | Transfer runestones (one edict and a pointer) for rune ids from block 1 to past 2 million and amounts up to 2^128 − 1, each decoded back, and the divisibility of etchings, from @magiceden-oss/runestone-lib. |
| `generate-brc20-vectors.cjs` | BRC-20 transfer inscriptions for six tickers from micro-ordinals 0.4.0 and @scure/btc-signer 2.5.0: envelope script, leaf hash, control block, commit address and the signed reveal; bitcoinjs-lib 7.0.2 derives the same commit output, and the reveal's signature verifies, as does the key-path transaction that takes a commit back beside a second payment to the same address. |
| `generate-bitcoin-psbt-vectors.cjs` | A dApp's PSBTs a wallet signs part of, from bitcoinjs-lib 7.0.2 on testnet: P2WPKH, nested P2WPKH (ALL\|ANYONECANPAY) and P2PKH inputs beside another wallet's, finalized; Taproot key-path inputs beside another wallet's, with each signature's BIP-341 sighash and output key; and marketplace listings, `SINGLE\|ANYONECANPAY` over P2WPKH and Taproot inputs. |
| `generate-babylon-staking-vectors.cjs` | Babylon phase-2 BTC stakes driven through btc-staking-ts 2.8.6's `BabylonBtcStakingManager`, by native SegWit and Taproot stakers (the only ones that stake) at accounts 0 and 1, under the mainnet parameters and two synthetic sets: scripts, leaves, control blocks and outputs, the staking, unbonding and slashing transactions, the staker's script-path signatures, the proof of possession, `MsgCreateBTCDelegation` in a CosmJS-signed Babylon Genesis transaction, the unbonding finished with a covenant quorum's signatures, and the withdrawals from an unbonding, an expiry and a slashing; the PSBTs and contracts its library hands a wallet for each, and the Babylon Genesis documents Babylon's dashboard has one sign; with `--capture`, mainnet parameters, finality providers and a delegation read from a Babylon Genesis node, which btc-staking-ts rebuilds and whose signatures are checked. |
| `extract-bip352-send-vectors.py` | BIP-352's sending test vectors, from the BIP's own JSON: each case's inputs, eligible keys, silent payment recipients and the outputs they derive. Its header names the source and its checksum. |
| `generate-bip39-passphrase-vectors.cjs` | BIP-39 seeds under passphrases whose NFC and NFKD forms differ (a composed and a decomposed accent, full-width letters, the Japanese test vectors' passphrase), from bitcoinjs's `bip39` checked against `@scure/bip39`, each with ethers' Ethereum address for the seed. |
| `generate-wallet-password-vectors.cjs` | Keys scrypt derives from a wallet password: at the cost core seals at, at another, and under a password outside ASCII, from `@noble/hashes` checked against OpenSSL. |
| `generate-substrate-path-vectors.cjs` | Substrate hard/soft derivation paths and passphrases, one of them spelled composed and decomposed, with sr25519 keys and SS58 addresses, and one key's address at fourteen prefixes on both sides of the one- and two-byte forms, from polkadot.js. |
| `generate-private-key-vectors.cjs` | Each chain's own private-key encodings, from the chains' SDKs. |
| `generate-ton-mnemonic-vectors.cjs` | ton-crypto 24-word mnemonics, one of them with capitals and stray spaces, their keys and v4R2 accounts. The phrases already recorded are kept. |
| `generate-multisig-psbt-vectors.cjs` | Bitcoin and Litecoin 2-of-3 P2WSH descriptors, addresses, PSBTs and finished transactions from bitcoinjs-lib. |
| `generate-p2sh-multisig-vectors.cjs` | Bitcoin Cash and Dogecoin 2-of-3 P2SH addresses, digests, signatures, BCHN PSBTs (ecash-lib), Dogecoin partially signed transactions and finished transactions (bitcoinjs-lib, bitcore-lib-cash). |
| `generate-safe-multisig-vectors.cjs` | Safe `SafeTx` hashes, owner signatures and `execTransaction` calldata from protocol-kit, a `MultiSend` batch and Permit2 calls among them, with the official singleton and batch contract deployments, every owner-manager change with the owners it leaves, and `createProxyWithNonce` deployments with their initializer and address; it reads `safe-contracts.json`, the recorded code of Safe 1.4.1's contracts, and checks it against safe-deployments. |
| `generate-tron-multisig-vectors.cjs` | Tron TRX, TRC-10 and TRC-20 transactions naming a permission, their ids, each key's signature and TronWeb's reading of them; transactions that are not one ordinary transfer (other call data, value sent with a call, two contracts, a memo, a lifetime past a day, TronWeb's default fee limit, an untracked contract); permission updates (one active permission, a first owner list, a witness account's, one as TronWeb's builder writes it) and updates the network or the decoder refuses, from TronWeb's protobuf. |
| `generate-xrp-multisig-vectors.cjs` | XRP Ledger multi-signed payments of XRP and issued currencies and signer list changes, each signer's signature and the combined blob, the same signed by the account's own key, and blobs no session writes, from xrpl.js and ripple-binary-codec. |
| `generate-stellar-multisig-vectors.cjs` | Stellar payment envelopes of lumens and issued assets with several signers and time bounds, and envelopes that change an account's signers and thresholds, from stellar-base. |
| `generate-sui-multisig-vectors.cjs` | Sui multisig addresses and combined signatures over Ed25519, secp256k1 and secp256r1 keys, and transfers of a coin type held in one object and in two, from @mysten/sui. |
| `generate-aptos-multikey-vectors.cjs` | Aptos MultiKey authentication keys, signatures, signed transactions, those of a coin type and a fungible asset among them, and simulation bodies (single sender, and fee payer `0x0`) from the Aptos TS SDK. |
| `generate-cardano-multisig-vectors.cjs` | Cardano native scripts, their addresses, CIP-1854 keys and witnessed spends, a spend returning native assets in change, a payment of a native asset, every CIP-19 Shelley and reward address type and Icarus Byron addresses, from cardano-serialization-lib; native-script evaluation cases from cardano-ledger's test suite and its `evalTimelock`. |
| `generate-substrate-multisig-vectors.cjs` | pallet-multisig account ids, approval calls, of an `Assets.transfer` on Asset Hub too, `Multisigs` storage and the `System.Events` of an approval that executed, failed on execution, failed outright or only approved, and that approval signed with the metadata hash enabled, on Asset Hub and Bittensor from polkadot.js; the signed approval is mortal. |
| `generate-ton-multisig-vectors.cjs` | TON multisig v2 data, order addresses, orders (payments, jetton transfers and parameter updates), proposals and approvals from @ton/core and the contract's build. |
| `generate-ton-w5-vectors.cjs` | @ton/ton W5 (wallet v5r1) accounts on both networks, transfers and jetton transfers, one with a comment. |
| `generate-monero-subaddress-vectors.cjs` | Monero mainnet and stagenet subaddresses from wallet2 compiled to WebAssembly by monero-ts. |
| `generate-monero-phrase-vectors.py` | Monero 25-word seeds and Polyseeds from two independent implementations (with `polyseed-vectors.c`). |
| `polyseed-vectors.c` | Polyseed reference-implementation helper for `generate-monero-phrase-vectors.py`; build instructions are in that generator's header. |
| `generate-monero-proof-vectors.py` | Monero payment, spend and reserve proofs and a key image file from the official wallet on a regtest chain, with what its checks found (`--monerod`, as `monero_regtest.py`). |
| `generate-monero-offline-vectors.py` | The files the official view-only and offline wallets exchange for three transactions, a send of Spectra's signed by the official offline wallet, and the wallet, plan and transaction of `monero-local.json`, which a regtest daemon accepted (`--monerod`, as `monero_regtest.py`). |

## Test organisation

CLI acceptance suites check behaviour across processes and persisted results.
Rust unit tests cover the rules behind it. Group new scenarios by feature,
rather than creating a file for each development batch; assertion counts are not
a measure of coverage quality.
