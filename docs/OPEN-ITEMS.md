# Open items

Engineering work that remains. Delete an item once it is done. Rule 0 and
[Funds and keys](../AGENTS.md#funds-and-keys) in `AGENTS.md` apply to all of it.

## Fund safety before release

What the pre-release audit of 2026-12-12 found and this repository does not
yet do. Each item was read from the code by the audit and again by a second
pass that compared every finding with the code as it stands; "reported"
marks one the second pass could not settle from the code alone.

### What a signer approves

- [ ] **End the replay of Bitcoin Cash sends at its source.** A review names
  the other networks only where every coin spent predates a split
  (`valid_beside`, `core/src/send/account_utxo.rs`). A newer coin that
  descends only from such ones can be replayed once the payment that made it
  has been, and no review says so: it takes the coin's whole ancestry to
  tell. Signing Bitcoin Cash with `SIGHASH_UTXOS` (0x20, CHIP-2022-02) as
  well would make its sends valid there alone; eCash has no such flag. It
  needs an SDK that signs with it for the vectors (libauth does), and a
  Bitcoin Cash Node that completes a PSBT carrying such a signature: its
  `walletprocesspsbt` checks the input without the other inputs' outputs,
  which that signature hash reads.

### Answers taken from one server

- [ ] **Confirm a Hedera account with more than one mirror.** An imported
  key's account id takes two mirror nodes' word, or the only one's there is
  (`resolve_key_account` in `core/src/service/wallet_import.rs`): the test
  network has one built-in mirror. The key it is compared with comes from the
  same answers. Proving it takes a paid `CryptoGetInfo` query of a consensus
  node, which an imported key would have to sign and pay for.
- [ ] **Prove an expired send on networks with one server.** That a send never
  landed takes two servers (`race_agreed` in `core/src/api/http.rs`), and the
  word of one where the network's built-in endpoints are on one
  (`core/data/endpoints.toml`): the Internet Computer, TON, transparent Zcash,
  Kaspa, Bitcoin Gold, Bitcoin SV, Decred, Peercoin, Qtum, and the test
  networks of Hedera, Aptos, Cardano, Stellar, Solana, Osmosis, Kaspa, TON,
  Tron, Bitcoin SV and Peercoin. XDC Network's and Aptos's two servers are one
  operator's. No second keyless operator was found on 2026-12-25 for the
  Internet Computer, TON or transparent Zcash (`audits/endpoints/notes.md`).
  Bittensor's own node holds no state 600 blocks back, so a proof that reads
  further back has one server there. A proof made of several requests holds
  only while one server answers them all: an endpoint that balances over
  several, one of them further behind than the proof's margin, can answer each
  from another. So it is on Tron, whose lookups by hash state no height
  (reading each block that could hold a send would tie them, at about 9 MB a
  server), for the start of a Solana node's ledger, and for transparent Zcash
  and Stellar, whose Horizon states its latest ledger only in a header
  (`core/src/service/send_stage/`).
- [ ] **Read a balance from more than one endpoint.** A balance is the first
  endpoint's answer everywhere, when a send is quoted and when it is built
  (`core/src/service/network_tokens.rs`). Reported.
- [ ] **Read the inscription index's own height.** The height coins are
  held to is the lower of UniSat's runes and BRC-20 heights
  (`fetch_indexed_height` in `core/src/api/unisat_open_api.rs`): no endpoint
  in its docs states the inscription index's own, and a stalled index holds
  every newer coin back. A child-pays-for-parent reads the coins its parent
  spends by the same height.

### Keys and local data

- [ ] **Time a wallet password's key on a phone.** One derivation is scrypt at
  N = 2^17, r = 8, p = 1 and takes 128 MB (`PasswordKdf` in
  `core/src/secrets/wallet.rs`). It has been timed on a development machine
  alone. The envelope stores its costs, so another cost opens what is sealed
  at this one.

### What a wallet shows

- [ ] **Settle every send of a store moved to another device.** None of its
  rows verifies there. One whose network id vouches for what a proof reads is
  still closed (`core/src/send/signed_id.rs`). A Solana, Substrate, Tezos,
  TON, Internet Computer or Zcash send is not, nor an ICP stake: it stays
  pending if it never landed, and `discard_send` refuses it. A pending TON or
  Substrate send and an ICP stake are not polled there either, as their status
  is read through the row (`load_send_artifact` in
  `core/src/service/pending_status.rs`). Their history records would have to
  hold what the proof reads: the last height or time, and the nonce or seqno.
- [ ] **Recognise Dogecoin and Litecoin inscriptions by more than value.**
  `inscription_postage_limit` (`core/src/registry/utxo.rs`) holds back small
  outputs alone: an inscription in a larger one is spent, and an ordinary
  Litecoin coin or change of 20,000 litoshis or less cannot be. No indexer core
  reads lists either network's inscriptions. On Bitcoin, Dogecoin and Litecoin
  held coins count in the balance though no plain send spends them; reading
  Bitcoin's from the Ordinals indexer would hang every balance on one
  rate-limited service.
- [ ] **Name only the endpoints a funds scan asks.** `FundsScan::endpoints`
  (`core/src/service/funds_scan.rs`) lists every configured endpoint that
  declares balance or history, so the catalog's three Litecoin nodes
  (`litecoin-p2p`, for MWEB) and three `lightwalletd` servers on Zcash are among
  them. The scan's reads go through `chain_endpoints` there, which never asks
  either: they serve the shielded scans of a wallet that exists. Both apps'
  Funds Finder and accounts scan, and the CLI, show the list.

### Dependencies

- [ ] **Dependencies no compatible version fixes.** Three crates in
  `Cargo.lock` have a RustSec advisory whose fix is in an incompatible
  version (their dependents checked on 2026-12-25): `libsqlite3-sys` 0.35
  needs `rusqlite` 0.41, which `zcash_client_sqlite` and Arti have to take
  with core; `crypto-bigint` 0.5 is under the Monero crates; `rsa` 0.9 is
  under Arti. No target checks the lock file against new advisories.
- [ ] **Move `libc` past 0.2.185.** Arti's `sysinfo` 0.38 does not build for
  iOS with `libc` 0.2.192, which `rustix` 1.1.7 requires and `cargo update`
  takes (`make apple` fails), so `Cargo.lock` holds `libc` 0.2.185, `rustix`
  1.1.6, `mio` 1.2.0 and `tokio` 1.54.2.
- [ ] **Offer a post-quantum key exchange.** Every TLS connection core makes
  uses `rustls` with `ring`, which has none, so recorded traffic could be
  read by a later quantum computer: the addresses a wallet asks about, never
  a key. `rustls` deprecated that provider for it (`connect` in
  `core/src/api/grpc.rs`); the other one, `aws-lc-rs`, would have to be
  chosen for `reqwest` and Arti too and built for both phones.

## Supported chain scope

[CHAIN-SUPPORT.md](CHAIN-SUPPORT.md) defines supported protocols, import formats,
provider coverage, staking actions and explicit exclusions. These are the gaps
in it. An absent feature is not a supported capability.

### Asset and privacy protocols

- [ ] **Attach a Solana Pay reference and memo.** A Solana Pay code that asks
  for a `reference` or a `memo` is refused
  ([CHAIN-SUPPORT.md](CHAIN-SUPPORT.md#solana)), which is most merchants'
  codes. Add the reference keys and the Memo instruction to the transfer,
  with vectors from `@solana/pay`.
- [ ] **Send CIP-113 programmable tokens on Cardano.** Spectra shows a
  wallet's CIP-113 tokens and their issuers' terms
  ([CHAIN-SUPPORT.md](CHAIN-SUPPORT.md#cip-113-programmable-tokens)) and refuses to send
  one. A transfer spends from the smart wallet with the protocol-parameters UTxO and
  the registry's nodes as reference inputs, running the global, transfer and
  token's own transfer logic as zero-amount withdrawals, with execution units,
  collateral and the script data hash. Each token's own transfer logic takes
  its substandard's redeemer and reference inputs: mainnet's five registered
  policies each name a script of their own that none of the Cardano
  Foundation's published modules compiles to, and the KYC modules also need an
  attestation the issuer's service signs per transfer
  ([record](../audits/networks/notes.md#cip-113-deployments-2026-12-02)).
  Build transfers for a substandard once an issuer on mainnet publishes it,
  refuse a policy the registry does not list and a transfer its logic rejects,
  prove the transaction bytes against the reference implementation and the
  transfer and refusal paths through the CLI.
- [ ] **Send BRC-20 tokens on Bitcoin.** Spectra lists a wallet's BRC-20
  balances ([CHAIN-SUPPORT.md](CHAIN-SUPPORT.md#bitcoin)) and refuses to send
  one: a transfer first inscribes a `transfer` JSON inscription to the
  wallet (a commit transaction to a Taproot script, then its reveal), and only
  then sends that inscription as an NFT is sent. Build the commit and reveal
  with their script path spend, prove the bytes against an independent
  inscriber's, check the inscribed transfer is valid in the indexer before
  sending it, and drive both steps through the CLI.
- [ ] **Spend Sui address balances.** Sui holds an address's funds in coin
  objects and in its address balance (the balance accumulator), and mainnet
  addresses already hold SUI and tokens in the latter. Spectra shows both but
  builds transactions from coin objects alone, so a send, merge or stake
  cannot reach what the address balance holds. Build the withdrawal from the
  address balance, and gas paid from it, as `@mysten/sui` does; prove the bytes
  and digests against SDK vectors, select between coin objects and the address
  balance in core, simulate before review, and drive the send, merge and
  stake paths through the CLI.
- [ ] **Sign a Monero view-only wallet's send on a cold device.** A view-only
  wallet imports key images, so its balance is complete, but it cannot send.
  In wallet2's offline flow the view-only wallet exports its outputs
  (`export_outputs`) to a cold wallet holding the spend key, which returns
  their key images; the view-only wallet writes an unsigned transaction
  (`transfer` to `unsigned_monero_tx`), the cold wallet signs it
  (`sign_transfer`) and the view-only wallet broadcasts it (`submit_transfer`).
  Implement each step with the official wallet's files on regtest as
  reference, and drive them through the CLI.
- [ ] **Follow Monero's FCMP++ and Carrot hard fork.** A daemon not on hard
  fork 16 is refused, so once mainnet forks, scanning and sending stop.
  Sending needs FCMP++ membership proofs in place of CLSAG rings, and scanning
  needs Carrot addressing. No mainnet height is set as of 2026-12-09; the
  stressnet forked on 2026-10-05. Both depend on `monero-wallet`
  (monero-oxide) supporting them; test against the stressnet before
  mainnet.

### Multisig accounts

Every network with a multisig scheme has its multisig account and sessions
([CHAIN-SUPPORT.md](CHAIN-SUPPORT.md#multisig-accounts)): a policy core reads and
checks itself, a review digest a signature is given for, signatures verified
before they count, and sessions that survive a restart. None depends on a
coordination service that needs an API key; signatures travel between
cosigners as data, as PSBTs do. What remains:

- [ ] **Set up and change multisig signer sets.** Every multisig account is
  spent from, never created or changed: deploying a Safe and changing its
  owners or threshold, Tron's `AccountPermissionUpdate` (which replaces the
  whole permission set for a fee), XRP's `SignerListSet`, Stellar's
  `SetOptions` signers and thresholds, and TON's `update_multisig_params`
  order. Each needs a review as strict as a send's — on most of these
  networks a wrong signer set locks the account — and should state what
  the account can no longer do afterwards. Policies that derive the account
  (UTXO descriptors, Sui, Aptos MultiKey, Cardano scripts, Substrate
  signatories) change only by moving the funds to a new account, which is a
  spend.
- [ ] **Spend tokens from multisig accounts.** Sessions pay the network's own
  coin only. ERC-20 from a Safe, TRC-10/TRC-20 from a Tron account, issued
  currencies and Stellar assets, Cardano native assets and TON jettons each
  need their transfer encoded in the session, decoded back on review and
  checked against the token's identity, as single-key sends already do.
- [ ] **Cancel a pending Substrate multisig operation.** A `pallet-multisig`
  operation whose first approval is on chain keeps its depositor's deposit
  reserved until it executes or the depositor cancels it (`cancel_as_multi`).
  Discarding the session here leaves it pending; offer the cancel to the
  depositor's wallet, with the timepoint read from the chain.

### History and provider coverage

- [ ] **Add built-in EVM history and token-discovery providers.** Arbitrum,
  Base, Polygon, Arbitrum Sepolia, Plasma, BNB, HyperEVM, Linea, Sei, Cronos,
  opBNB, Sonic, Berachain, X Layer, Monad, Kaia, XDC Network, Robinhood Chain,
  Kava EVM, Stable, Arc, Katana, peaq, 0G and ZKsync Era currently require a
  custom Blockscout-compatible address indexer. Manta Pacific's explorer serves
  history alone: no token list, no NFT inventory, and no log query over more
  than 100,000 blocks, so token discovery and NFT listing there need a
  configured indexer and the approvals list fails. Add only independently verified
  keyless sources for the concrete network, including the corresponding test
  networks where coverage is absent. Verify network identity, paginated
  native/token history, discovery and failure reporting; an ordinary RPC does
  not supply complete address history. Robinhood Chain's and Arc's Blockscout
  instances answer non-browser clients with a Cloudflare challenge, and 0G's
  `chainscan.0g.ai/open/api` speaks a variant of the Etherscan API
  (`timestamp`, hex `gas` and `gasUsed`, `addresstokenbalance`) that the
  Blockscout adapter does not read ([audit](../audits/networks/notes.md#sixteen-evm-mainnets-2026-11-24)).
  Arbitrum's, Base's, Polygon's and Arbitrum Sepolia's Blockscout instances
  began answering every client with a Cloudflare challenge, and Routescan
  stopped serving Plasma ([audit](../audits/endpoints/notes.md#every-built-in-endpoint-2026-11-26)).
  ZKsync's own explorer API lists transactions, ERC-20 and ERC-721
  transfers, but refuses `token1155tx` and `tokenlist`, and its `getLogs`
  ignores the topic asked for; the history read asks for both NFT lists and
  fails whole when one is refused (`core/src/service/network_history.rs`).
- [ ] **Implement Substrate address-history adapters** for Polkadot/Westend,
  Kusama Asset Hub, Astar and Bittensor. Their current Substrate RPC path
  supports balances, transfers and submitted finality, but no complete
  address history (Subscan needs an API key). A custom RPC cannot fill the gap:
  add an independently verified indexer API, registry capabilities, pagination
  and durable merge/continuation handling. Prove received and externally
  submitted transactions through CLI fixtures, not only local submissions.
- [ ] **Restore verified default providers for BCH, DOGE, ZEC, DCR, DASH and
  LTC testnets.** These networks require custom endpoints before reads or
  transfers: on 2026-12-11 no keyless provider of an API core reads for them
  served any of them ([audit](../audits/endpoints/notes.md#six-utxo-test-networks-without-an-indexer-2026-12-11)).
  BitPay's Bitcore API answers for the Litecoin and Dogecoin testnets
  (Dogecoin's heights one below the chain's), and Dash Core Group's Insight
  for Dash testnet, but core has no Bitcore adapter and its Insight adapter
  reads Decred's dcrdata alone. TestnetScan's Litecoin testnet Esplora had its
  node down, dcrdata's testnet answered 503, and no Bitcoin Cash testnet3
  indexer or Zcash testnet Blockbook (which the transparent builder needs for
  the consensus branch) was found. Add an adapter for a provider that answers
  or check again for one in an API core reads; verify the concrete network and
  every advertised capability, including balance, UTXOs, history, fee/status
  reads and submission routing, and retain no failed endpoint as a fallback.

### Test networks

- [ ] **Add test networks for the EVM chains whose own code no test network
  exercises.** Today's EVM test networks run paths the Sepolia networks
  already cover. Stable's and Arc's coin is the balance behind a 6-place
  ERC-20, peaq's behind its balances precompile and Metis's behind
  `0xdead…0000` (`Chain::evm_native_coin_contract`, a fact of one concrete
  network: each test network names its own address or none). Metis also
  takes only legacy transactions and prices its rollup fee with Bedrock's
  oracle (`evm_legacy_transactions`, `evm_rollup_fee_model`, which a test
  network takes from its mainnet). Monad's gas buffer is 750 basis points
  rather than 2,000 (`evm_gas_buffer_bps`, which names Monad alone). opBNB
  has a documented tip floor (`evm_min_priority_fee_wei`, measured on each
  concrete network) and Fjord's fee oracle. For each test network, verify
  its chain id, keyless RPC nodes, fee behaviour and the fact above live,
  and its faucet, as [the 0G Galileo audit](../audits/networks/notes.md#0g-galileo-2026-11-30)
  did.

### Staking and governance

- [ ] **Extend staking beyond the seven supported mainnets and enable supported
  testnets.** Only SOL, SUI, APT, NEAR, DOT, ICP and ADA mainnets currently
  have adapters; all testnets are refused. Add other staking integrations one
  protocol at a time, with owned positions, exact action prerequisites,
  preparation/signing, explicit broadcast, final execution proof and durable
  recovery. Prove the whole action lifecycle and wrong-owner/network refusal
  through the CLI before enabling a network in the registry.
- [ ] **Read Sui staking rewards and departed validators.** Sui GraphQL
  reports neither a stake's reward estimate nor the validator of a pool that
  left the active set, so a Sui position's reward is unknown and such a
  position is named by its pool's id. Compute the reward from the pool's
  exchange rates at the stake's activation epoch and now, and read a departed
  pool's validator from the system state's inactive validators, checked
  against `@mysten/sui`'s staking reads.
- [ ] **Stake bitcoin through Babylon's dApp.** A Bitcoin wallet stakes
  through Babylon natively ([CHAIN-SUPPORT.md](CHAIN-SUPPORT.md#bitcoin-staking)),
  but not through Babylon's own dApp: `window.btcwallet` signs no Taproot
  script path, so the dApp's slashing and unbonding PSBTs are refused, and
  the Genesis account it registers from needs Babylon's `window.bbnwallet`.
  Sign those script paths only against the transactions rebuilt from the
  page's parameters, as the native stake builds them, and answer `bbnwallet`
  from a Babylon Genesis wallet the user picks.
- [ ] **Claim Babylon staking rewards.** A Bitcoin stake's BABY rewards
  accrue to the Babylon Genesis wallet that registered it, which cannot claim
  them: offer the `incentive` module's `MsgWithdrawReward` from that wallet,
  with its pending rewards read from Babylon's `incentive` API, checked
  against Babylon's own client.
- [ ] **Sign Bitcoin dApps' marketplace PSBTs.** A Bitcoin dApp's PSBT is
  signed only with a hash of every output and only over the wallet's plain
  coins, so a listing that signs an inscribed or rune-holding coin with
  `SINGLE|ANYONECANPAY` is refused. Review such a listing by what the coin
  carries and the payment its signed output fixes, read from the Ordinals
  indexer, and prove the signature against bitcoinjs-lib before allowing it.
- [ ] **Sign Cardano governance for dApps (CIP-95).** A dApp connects to a
  Cardano wallet through CIP-30 alone
  ([CHAIN-SUPPORT.md](CHAIN-SUPPORT.md#cardano-dapps)): a transaction with
  governance votes or proposals, or with DRep or committee certificates, is
  refused, and `signData` signs with no DRep key. CIP-95 adds the wallet's
  DRep key (CIP-105, `m/1852'/1815'/0'/3/0`), its public key and registered
  stake keys as reads, and those fields to `signTx`. Derive and show the DRep
  key, review each vote and proposal as the user casts it, prove the
  witnesses against cardano-serialization-lib and the flow through the CLI
  before advertising the extension.
- [ ] **Implement Peercoin minting if it is brought into product scope.**
  Minting is explicitly excluded today. It needs an online node and its own
  authority, key-access, process-lifetime and recovery model; a staking catalog
  entry alone is not an implementation. Resolve those requirements in core
  and prove the lifecycle through the CLI before exposing the action.

## Code to consolidate

One fact written in more than one place. None changes what a transaction pays
today.

- [ ] **Bitcoin scripts, addresses and fees.** Two address parsers
  (`core/src/derivation/bitcoin.rs`, `derivation/utxo_address.rs`) and three
  script builders (`core/src/send/bitcoin_wire.rs`, `send/bitcoin.rs`,
  `derivation/utxo_address.rs`); the Taproot tweak by hand and by
  rust-bitcoin; a multisig session priced in `f64` beside the exact
  `fee_for_vsize`, which lives in `send_stage/litecoin.rs`, and its coin
  selection beside `select`; `Network::Bitcoin` written into Babylon's code.
- [ ] **Cardano.** Three CBOR writers (`core/src/send/cardano.rs`,
  `derivation/cardano_script.rs`, `send/message/cardano.rs`); the
  7,200-slot lifetime in three constants; `/epoch_params` fetched twice
  (`core/src/api/koios.rs`); address-shape rules in four places; Koios's
  number-or-string fields parsed per call site.
- [ ] **Account networks.** XRP Ledger and Stellar single-key and multisig
  builders kept apart; TON's relaxed internal message built in
  `send/ton.rs` and `send/ton_multisig.rs`; ICP's ingress expiry computed
  twice; Sui and Aptos addresses parsed in three places and
  `core/src/send/bcs.rs` still padding short ones for callers that validate
  first; offsets summed by hand in `core/src/send/aptos_multikey.rs`; three
  SCALE walkers and `action_amount`'s 10 decimals written in
  (`core/src/service/staking_substrate.rs`); a NEAR transfer's bytes built
  at signing while a function call's and a key deletion's are stored
  (`PreparedPayload::Near` in `core/src/send/stages.rs`); no recipient
  preflight branch for Solana, Sui, Aptos or NEAR
  (`core/src/service/send_destination.rs`), so the read of a Solana
  recipient sits in the token builder.
- [ ] **Substrate.** Runtime metadata fetched and decoded several times in
  one operation (`pinned_runtime`, `pool_call_metadata`,
  `multisig_snapshot` under `core/src/api/substrate_json_rpc/`);
  `System.Account` decoded at fixed offsets beside storage decoded by the
  runtime's types (`decode_account_info`); `PolkadotRuntime`,
  `PreparedPolkadotTransaction` and `polkadot_context` named for one
  network and serving all (`core/src/send/polkadot.rs`).
- [ ] **Monero and Zcash.** Largest-first selection in
  `service/monero_wallet.rs` and `send/monero_local.rs`;
  `transaction_keys` parsing `SignableTransaction` bytes by hand;
  `PrivatePlan` repeating prepared fields; base58 tables written twice; the
  Zcash database reopened per closure and read with raw SQL over
  zcash_client_sqlite's views (`core/src/service/zcash_shielded.rs`).
- [ ] **The send pipeline.** Two EVM nonce guards (`reserve_nonce`,
  `send_reservations`); four generations of `rand` in the lock file.
