# Open items

Engineering work that remains. Delete an item once it is done. Rule 0 and
[Funds and keys](../AGENTS.md#funds-and-keys) in `AGENTS.md` apply to all of it.

## Fund safety before release

What the pre-release audit of 2026-12-12 found and this repository does not
yet do. Each item was read from the code by the audit and again by a second
pass that compared every finding with the code as it stands; "reported"
marks one the second pass could not settle from the code alone.

### Fees

- [ ] **Quote a send with its options.** `review_owned_send`
  (`core/src/service/send_review.rs`) quotes the default transaction and
  applies a fee rate, chosen coins, further recipients or a priority after
  it, so the one-call path (`execute_owned_send`, the CLI's `send broadcast`)
  shows a fee those options did not price and signs without holding the build
  to one.
- [ ] **Quote a NEAR token's registration deposit.** A token payment to an
  unregistered recipient pays a deposit the token's contract sets. The quote
  states the gas budget alone, and the build is not refused when the deposit
  rises (`core/src/service/send_stage/near.rs`).
- [ ] **State what a TON order pays into the masterchain costs.** A multisig
  order that pays a `-1:` account is forwarded at the masterchain's prices,
  0.01 TON or more, and its review states the registry's fee alone
  (`core/src/service/multisig/ton.rs`).
- [ ] **Warn of a high fee on a multisig spend.** A send's review warns
  when the fee is a tenth or more of everything sent
  (`ReviewWarning::high_fee` in `core/src/send/stages.rs`); a multisig
  session's review states its fee and does not compare the two
  (`core/src/service/multisig/mod.rs`).
- [ ] **Bound the fees a ceiling still misses.** An EVM fee history is one
  endpoint's answer, held only by the tip and base-fee ceilings
  (`core/src/api/evm_json_rpc.rs`). The tip ceilings of the networks not
  re-sampled on 2026-12-16 still rest on one block's samples, not the
  four-block median the tip now is: the median would tighten Mantle, Sei,
  Celo, Cronos EVM, Berachain, Arc, Polygon Amoy, BNB testnet, Cronos EVM
  Testnet and 0G Galileo and raise Polygon PoS and Monad
  (`audits/networks/evm-tips.json`). Avalanche, Flare and peaq serve little
  fee history, so their ceilings rest on thin data. What an Aptos
  delegation-pool call uses was not measured: one using more than 13,333
  units is signed at the 20,000 ceiling without its half again of headroom
  (`core/src/service/staking_protocols.rs`).
- [ ] **Review and bound the fee of a Safe execution.** Executing a Safe
  transaction signs the executing owner's own transaction in the same call,
  at a fee the session's review shows as zero
  (`core/src/service/multisig/safe.rs`). It needs an export that quotes the
  executing transaction's fee for the owner named and a submission that
  refuses above the quote, shown in both apps. The executing transaction is
  not stored as a pending send of the executor either, so nothing tracks its
  nonce or polls its status.
- [ ] **State on a Tron review what a spent bandwidth pool burns.** No node
  answer carries the network's shared pool of free bandwidth, so a send whose
  bandwidth free bandwidth alone pays for is priced at no bandwidth burn, and
  its quote states what it burns once the pool is spent
  (`bandwidth_burn_if_pool_spent` in `core/src/send/tron.rs`). The built
  send's review does not: it has no place for a note (`SendArtifactReview` in
  `core/src/send/stages.rs`), which is an FFI field and a row in both apps. A
  TRC-20 transfer short of the bandwidth it holds in reserve is refused with a
  sentence that names the sum as the network fee. A contract's dynamic energy
  factor can rise between the check before signing and inclusion, so a TRC-20
  call can need more energy than was reserved; an endpoint that serves
  `estimateenergy` would bound a call that forwards or reads its remaining
  energy, and neither built-in endpoint does.
- [ ] **State the fee a Sui transfer is charged.** A Sui quote and review
  state the transfer's gas budget, 0.01 SUI, as its fee
  (`Chain::static_fee_units` in `core/src/registry/send.rs`); the transfer is
  not dry-run, so what it is charged (computation and storage less the rebate)
  is not stated. It needs a dry-run in the quote and the build, and the budget
  stated beside the fee as the signed ceiling: an FFI field and a row in both
  apps.
- [ ] **Read a Solana token account again before closing it.** A closure reads
  the owner's SOL again before signing but not whether each account can still
  be closed (`core/src/service/send_stage/solana.rs`).
- [ ] **Show what open offers sell on the Account page.** The Account page
  shows no line for
  what open offers sell, so its spendable figure can be less than balance
  less reserve with no reason on screen; the line is an FFI field and a
  row in both apps. Under the XRP Ledger's Sponsor amendment, not enabled,
  the reserve is (OwnerCount + SponsoringOwnerCount − SponsoredOwnerCount)
  × increment + ((no `Sponsor` ? 1 : 0) + SponsoringAccountCount) × base;
  core refuses an account root that carries those fields
  (`owner_count_of` in `core/src/api/xrpl_json_rpc.rs`).
- [ ] **Refuse the pool calls that still fail.** An unbond fails when the
  pool's own staking ledger is at `MaxUnlockingChunks` or has unapplied
  slashes from an earlier era, which core does not read
  (`core/src/service/staking_substrate.rs`). The most that can be unbonded
  is not shown: it is a `StakingPosition` field and a row in both apps.
- [ ] **Read a fee bump's evicted set from more than the indexer's word.**
  Which transactions spend the replaced send, and whether one is confirmed, are
  Esplora's (`fetch_descendants` in `core/src/api/utxo.rs`); each one's fee and
  weight are read from its own bytes, but a transaction and the outputs it
  spends can be made up, so an indexer can still raise the minimum or force the
  refusal past 100 transactions, or past 500 read to weigh them; the fee signed
  is never above the one reviewed. With only a BlockCypher endpoint the bump is
  refused. Where the replaced send's inputs became unconfirmed in a
  reorganization, the minimum holds only if the node orders that cluster
  optimally (`replacement_minimum_fee` in
  `core/src/service/send_stage/fee_bump.rs`).
- [ ] **Prove Kaspa's mass against an SDK.** The size and mass a fee is
  counted over follow rusty-kaspa's source
  (`core/src/service/send_stage/utxo.rs`); `kaspa-wasm` 0.13.0 in
  `tests/vectors/` exposes no mass function. Generate vectors with a
  release that does.

### Transactions that can outlive their review

- [ ] **Free what a send the network refused reserves.** A node's definite
  refusal of a broadcast is stored as an unknown outcome:
  `SubmissionOutcome::Rejected` is never assigned
  (`core/src/service/send_execution.rs`). Such a send keeps its coins or
  its nonce, the same payment is not signed again while it does, and
  `discard_send` refuses it, so where it carries no expiry only sending it
  again, or a replacement, frees them. A broadcast EVM send the network
  dropped holds its nonce the same way, and speeding it up or cancelling it
  reads the old transaction from a node (`replacement_draft` in
  `core/src/service/owned_send.rs`), which fails once no node knows it. A
  refusal is definite only where the node says the transaction can never be
  valid, which each API words its own way.
- [ ] **Prune finished send artifacts.** A send's stored artifact, its
  payload and submission attempts included, is deleted only when it is
  discarded or its wallet is removed (`core/src/wallet_db/sends.rs`), and
  `send_list` skips an invalid row whose reservations still hold.
- [ ] **Hand a resumed transaction to its own servers.** The composer's
  "Resume a transaction" lists every stored send, wallet tools' and staking
  actions included, and asks `send_endpoints` for where each goes. A Zcash
  shielded one goes to `zcash_shielded_broadcast_endpoints` and an ICP stake
  to `staking_broadcast_endpoints`, so a resumed one is offered servers that
  do not take it, and a Bitcoin stake signed there has no registration
  password. Core can answer for a stored send by its id, and that list can
  name each send's operation.
- [ ] **Reach a stored transaction when no wallet can send.** The apps open
  the composer, and with it the list of stored sends, only when some wallet
  can send. A wallet tool whose page is reopened builds a new transaction and
  leaves the unsigned one before it in that list.
- [ ] **Hold a server-stated "not before" outside Hedera and Algorand.**
  VeChainThor's BlockRef is the node's best block
  (`core/src/send/vechain.rs`), and a Zcash transaction's consensus branch
  is chosen from the server's height. A server stating a future block has a
  transaction signed that is refused now and valid later, after the person
  has sent again. An Algorand node that states a future round and a header
  for it dated now is not caught: a header is not checked against its
  block's certificate.
- [ ] **Close an expired shielded Zcash send.** One that no status read
  finds stays Pending after its window (`unlanded_send` in
  `core/src/service/pending_status.rs`). A Tron send whose reference block
  is empty or was orphaned stays Pending too (`tron_unlanded` in
  `core/src/service/send_stage/tron.rs`). An XRP Ledger multisig submission
  and an Aptos MultiKey one keep no history record and are not polled
  (`core/src/service/multisig/`).
- [ ] **Prove a Solana ledger has no gap.** `solana_unlanded`
  (`core/src/service/send_stage/solana.rs`) takes a node's
  `minimumLedgerSlot` as the start of an unbroken history. A node restarted
  from a later snapshot can hold older slots and miss some after them, and
  one whose transaction history trails its finalized block by more than 150
  blocks answers a signed transaction it holds as one it does not.

### What a signer approves

- [ ] **Debit a script-locked input a CIP-30 signature unlocks.** An input
  under a payment key the wallet signs with is debited
  (`core/src/send/cardano_dapp.rs`); one a native script locks to the
  wallet's key, or a Plutus script that checks it among the required
  signers, is signed for with no debit shown, since core cannot tell whose
  funds it holds.
- [ ] **Decode a Safe batch.** A MultiSend batch or a Permit2 call in a
  Safe session read from another owner is shown as its contract, coin and
  data in hex with a warning, not decoded
  (`core/src/service/multisig/safe.rs`), where the allowance taken as
  unlimited is written a second time beside
  `core/src/service/wallet_approvals.rs`.
- [ ] **Read a Substrate balance without V15 metadata.** Balance reads go
  through `pinned_runtime` (`core/src/api/substrate_json_rpc/mod.rs`), so a
  runtime upgrade that drops V15 metadata, or an endpoint that does not
  answer `Metadata_metadata_at_version`, stops them; the built-in endpoints
  other than each network's first were not checked for it.
- [ ] **Key a stored send's review digest.** A transfer's payload is held
  to its view (`validate_transfer` in `core/src/send/stages.rs`), but the
  digest is unkeyed: a row whose view, request and payload are rewritten
  together passes, and so does a token's `token_decimals` rewritten with
  its raw amount where signing does not read decimals again (ERC-20,
  VeChain, Starknet, Cardano assets, runes, TRC-20). A Substrate transfer's
  call is not compared, a send built with no review fee has no fee bound,
  and the token paths of the comparison have no tamper test (runes,
  jettons, NEAR, Tron, Aptos, Solana, VeChain and Starknet tokens, Cardano
  assets). A MAC under a key derived from the device key, checked at sign,
  would cover the first two.

### Recipients

- [ ] **Finish scanned payment codes.** `ScannedPayment` carries no expiry,
  so a TON code's `exp` is checked at the scan and not at signing or in the
  message's `valid_until`. A SEP-7 `signature` is not checked against the
  origin's `stellar.toml`, and its origin is not shown. BIP-321's `bc`, `tb`
  and `sp` instructions, and a bare silent payment address, are refused
  though core can pay them, and a Bitcoin Cash code's CashToken parameters
  are passed over (`core/src/send/scanned_payment.rs`).
- [ ] **One address model.** The Bitcoin parser used for validation accepts
  `bcrt` and any witness version, and the build refuses them later
  (`core/src/derivation/bitcoin.rs`, `core/src/derivation/utxo_address.rs`);
  two lists decide address normalization (`core/src/send/flow.rs`,
  `core/src/registry/address.rs`); outside EVM no burn address or token
  contract is refused as a recipient; an EVM address in one case carries no
  checksum and no note says so.

### Answers taken from one server

- [ ] **Confirm a Hedera account with more than one mirror.** An imported
  key's account id is the first mirror node's answer, and the key it is
  compared with comes from the same answer
  (`core/src/service/wallet_import.rs`). The one built-in mirror host also
  serves the address book the consensus nodes' hosts and certificate pins
  come from (`core/src/api/hedera_hapi.rs`), so a mirror can direct a
  submission to its own host and answer that it was accepted. A second
  mirror of the same operator is not independent.
- [ ] **Pin Babylon's staking parameters and statuses.** The parameters a
  Bitcoin stake is built from, the finality provider's status and the
  delegation's status are the first REST node's answer
  (`core/src/service/staking_babylon.rs`); any status but pending starts
  the Bitcoin broadcast. No ceiling holds the slashing rate, and the review
  shows neither the covenant committee nor where slashed coins go.
- [ ] **Do not close a send's status on one endpoint's word.** A
  transaction's final status is the first endpoint's answer, and ten endpoint
  APIs are read without the network identity check the others get
  (`core/src/api/`). A record marked failed is no longer polled, which is what
  leads a person to pay again. Hedera's status takes the first row for an id
  (`core/src/api/hedera_mirror.rs`). A Bitcoin replacement conflict's own reads
  take two endpoints (`fetch_agreed_tx_status` in `core/src/api/utxo.rs`); the
  poll and a history merge still confirm on one, and the settlement, which
  frees the losers' coins, acts on what they wrote.
- [ ] **Prove an expired send on networks with one server.** That a send
  never landed, or that another transaction took an EVM send's nonce, takes
  two servers (`race_agreed` in `core/src/api/http.rs`), and the word of one
  where the network's built-in endpoints are on one: Hedera, the Internet
  Computer, Zcash, TON, Bittensor, Celestia, 26 of the EVM networks and
  most test networks (`core/data/endpoints.toml`). An Algorand payment's
  last valid round, and the indexer a Tezos or TON transfer is looked up in,
  are still one server's. A proof made of several requests (Tron, the
  Internet Computer, Solana, Hedera, Cardano) holds only while one server
  answers them all: an endpoint that balances over several, one of them
  further behind than the proof's margin, can answer each from another.
- [ ] **Read what decides a send from more than one endpoint.** An ENS
  name's address, a token's decimals, balances, the nonce and a Safe's
  state are the first endpoint's answer (`core/src/api/http.rs`,
  `core/src/api/evm_json_rpc.rs`). An ENS answer sets the recipient; it is
  shown and resolved again at review. Whether a Filecoin `f2` recipient is
  an EVM contract is one node's `DelegatedAddress`
  (`core/src/service/send_stage/filecoin.rs`): a node that leaves it out
  turns an `InvokeEVM` call into a method-0 transfer, which credits the
  contract without running its code, and one that invents it makes the
  message fail for its gas. Reported.
- [ ] **More than one Monero mainnet daemon.** Mainnet has one built-in
  daemon (`core/data/endpoints.toml`), read without checking proof of work:
  it can show payments that do not exist, choose decoys and withhold
  transactions, and when it is down there is no Monero.
- [ ] **Read every list to its end.** A Bitcoin or Fractal send leaves out
  plain outputs past the Ordinals indexer's 500
  (`core/src/service/send_stage/utxo.rs`): the list is an allowlist, so the
  send spends less than the address holds, with nothing said. Routescan's order
  across pages is not documented (`core/src/api/blockscout.rs`).
- [ ] **List approvals beyond ERC-20 `approve`.** The approvals list
  covers ERC-20 `approve` alone, not Permit2 or `setApprovalForAll`
  (`core/src/service/wallet_approvals.rs`).
- [ ] **Read the inscription index's own height.** The height coins are
  held to is the lower of UniSat's runes and BRC-20 heights
  (`fetch_indexed_height` in `core/src/api/unisat_open_api.rs`): no endpoint
  in its docs states the inscription index's own, and a stalled index holds
  every newer coin back. A child-pays-for-parent reads the coins its parent
  spends by the same height, and a witness an endpoint serves altered, as
  opposed to absent, is not detected: a txid does not commit to it
  (`pending_plain_output` in `core/src/service/send_stage/fee_bump.rs`).

### Transport and privacy

- [ ] **Read Monero Stagenet over HTTPS.** Its three daemons are
  `http://` rows (`core/data/endpoints.toml`): none of the public Stagenet
  daemons asked on 2026-12-12 offers a certificate core's roots verify
  ([check](../audits/endpoints/notes.md#monero-stagenets-daemons-over-https-2026-12-12)).
  Change a row when a daemon does.
- [ ] **Say what leaves the device for prices.** CoinGecko is sent the list
  of coins held, and the fiat rate table comes from jsDelivr's `@latest`
  (`core/src/api/price.rs`).

### Keys and local data

- [ ] **Wallet password strength.** A password of four characters is
  accepted (`MIN_WALLET_PASSWORD_CHARS`), and its key is PBKDF2-HMAC-SHA256
  at 210,000 iterations (`core/src/secrets/wallet.rs`); the envelope
  records no KDF parameters. In the apps the result is sealed again under
  the device key; the CLI's `FileSecretStore` keeps the device key beside
  the ciphertext (`core/src/secrets/backends.rs`), so there the password is
  the only protection. Decide the minimum and whether a memory-hard
  function replaces PBKDF2.
- [ ] **Reveal a phrase from a store that cannot be read.**
  `reveal_seed_phrase` needs only a wallet's id, and core exports no list of an
  unreadable store's wallets (`stored_wallet_ids` in
  `core/src/wallet_db/connection.rs`), so a front end can only offer to delete
  them. A store whose `wallets` table is damaged, or whose `history_records`
  table is an older build's, cannot be deleted either: reading its wallets
  fails, or it fails to open without being reported unreadable.
- [ ] **Space requests to TON Center.** Without a key it allows about one
  request a second, and core retries a 429 twice without spacing requests
  (`core/src/api/http.rs`): of three TON wallets refreshed at once, one failed
  in both sweeps on 2026-12-23.
- [ ] **Clear secrets from memory.** The records that carry a phrase or key
  into a send still derive `Debug` and `Clone` and are not wiped
  (`core/src/send/mod.rs`), nor is a funds scan's phrase once the scan ends
  (`core/src/service/funds_scan.rs`). Copies in the FFI's buffers and in
  the apps are outside core's reach.
- [ ] **Protect what the wallet database tells.** A Zcash unified full
  viewing key is stored in the clear (`core/src/wallet_db/zcash.rs`), and
  the Zcash wallet database is plain SQLite beside an encrypted Monero scan
  cache.
- [ ] **One model of a Monero output in use.** The scan cache's
  `pool_spent` (`core/src/send/monero_local.rs`) and the key images of the
  stored signed sends (`core/src/service/monero_wallet.rs`) each say that an
  output is spent before a block does. Keep one.
- [ ] **Decide what core checks at the FFI for secrets.** A wallet without
  a password reveals and exports on the app's word alone, the secret
  crosses the boundary as a plain `String`
  (`core/src/service/wallet_keys.rs`, `core/src/service/wallet_import.rs`),
  and `payment_request_uri` takes its address from the app.

### What a wallet shows

- [ ] **Read a Solana mint's rules with its balance.** A token balance is its
  associated account's (`sendable_spl` in
  `core/src/service/network_tokens.rs`) without a read of the mint, so a
  paused mint, or one with an interest-bearing, scaled or unknown extension,
  shows a balance whose send is refused (`validate_transfer_mint`).
- [ ] **Recognise Dogecoin and Litecoin inscriptions by more than value.**
  `inscription_postage_limit` (`core/src/registry/utxo.rs`) holds back small
  outputs alone: an inscription in a larger one is spent, and an ordinary
  Litecoin coin or change of 20,000 litoshis or less cannot be. No indexer core
  reads lists either network's inscriptions. On Bitcoin, Dogecoin and Litecoin
  held coins count in the balance though no plain send spends them; reading
  Bitcoin's from the Ordinals indexer would hang every balance on one
  rate-limited service.
- [ ] **Find a second EVM account.** EVM derives
  `m/44'/60'/{account}'/0/0` alone (`core/data/chains.toml`); an account at
  `m/44'/60'/0'/0/{index}`, as MetaMask numbers them, does not appear and
  reads as missing funds.
- [ ] **Describe a bridged token as what it is.** `usd-coin` on Scroll,
  Mantle and BNB Smart Chain carries the "Circle-issued" description
  (`core/data/tokens.toml`), for bridged and Binance-pegged tokens.

### Availability

- [ ] **Replace the built-in endpoints that do not answer.** Reported on
  2026-12-15: Ethereum Classic's one built-in endpoint answers
  `eth_chainId` with a backend error, and ZKsync Era Sepolia's answers
  chain id 312, not 300 (`core/data/endpoints.toml`).
- [ ] **Survive a Tezos protocol change.** Tezos's constants sit behind one
  protocol hash (`core/src/registry/tezos.rs`): the next protocol disables
  every Tezos send until a release, as 026 did.
- [ ] **Send an Algorand note.** No note is sent
  (`core/src/send/algorand.rs`, whose comment says no exchange asks for
  one), so a deposit that needs one cannot be made.
- [ ] **Spend a Cardano output that carries a reference script.** It is counted
  in the balance and never selected (`core/src/service/send_stage/cardano.rs`);
  spending one needs the script's size, which Koios does not give for a native
  script.
### Dependencies

- [ ] **Dependencies no compatible version fixes.** Three crates in
  `Cargo.lock` have a RustSec advisory whose fix is in an incompatible
  version (checked on 2026-12-23): `libsqlite3-sys` 0.35 needs `rusqlite`
  0.41, which `zcash_client_sqlite` and Arti have to take with core;
  `crypto-bigint` 0.5 is under the Monero crates; `rsa` 0.9 is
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

### Other

- [ ] **Replay between Bitcoin Cash, BSV and eCash.** Reported: the three
  sign with one fork id (`core/src/registry/utxo.rs`), so a coin from
  before their splits under one key could be replayed across them.

### Tests that prove less than they say

- [ ] **Vectors that pin a layout independently.** Both sides of these
  build the layout by hand, so a wrong one would agree with itself:
  `generate-account-staking-vectors.cjs`,
  `generate-solana-close-accounts-vector.cjs`,
  `generate-icp-staking-vectors.cjs`, `generate-starknet-vectors.cjs`
  (`tests/vectors/`). `generate-derivation-profile-vectors.cjs` and
  `generate-account-utxo-vectors.cjs` enter version bytes, prefixes and
  Bitcoin Gold's fork id by hand. Decred's and the static-fee networks' fee
  tests assert core's own constants
  (`core/src/service/tests/send_stage_utxo.rs`). An ICP ledger transfer's
  signed envelope is pinned by core's own output
  (`signed_envelope_bytes_are_pinned` in `core/src/send/icp_stages.rs`). No
  vector carries a non-empty EIP-2930 access list.

## Supported chain scope

[CHAIN-SUPPORT.md](CHAIN-SUPPORT.md) defines supported protocols, import formats,
provider coverage, staking actions and explicit exclusions. These are the gaps
in it. An absent feature is not a supported capability.

### Asset and privacy protocols

- [ ] **Fill a scanned token amount.** A `ton://transfer` code with a
  `jetton` and an EIP-681 `/transfer` code state their amount in the token's
  smallest units, and the scanner (`read_scanned_payment` in
  `core/src/send/scanned_payment.rs`) is not told the token's decimals, so it
  leaves the amount for the payer. Read the decimals in core, from the token
  the wallet holds.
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
- [ ] **Read a rune's divisibility from its etching.** A rune's places are the
  Ordinals indexer's answer, so an indexer stating the wrong divisibility would
  scale what a person types by a power of ten. Read the etching transaction its
  id names (block and index) from the network's own indexer, decode its
  runestone's divisibility and refuse a mismatch, with vectors from an
  independent runestone decoder.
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
  Kava EVM, Stable, Arc, Katana, peaq and 0G currently require a custom
  Blockscout-compatible address indexer. Manta Pacific's explorer serves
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
- [ ] **Free the coins of a Bitcoin stake that can no longer register.** A
  stake whose registering Babylon Genesis wallet sends another transaction
  before the registration lands fails at broadcast, and the coins its staking
  transaction spends stay reserved: later sends select them and are refused
  at signing. Release them
  once Babylon holds no delegation for the stake and Bitcoin has not seen its
  transaction, proved through the CLI.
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

One fact written in more than one place, or a comment the code does not
keep. None changes what a transaction pays today.

- [ ] **Bitcoin scripts, addresses and fees.** Two address parsers
  (`core/src/derivation/bitcoin.rs`, `derivation/utxo_address.rs`) and three
  script builders (`core/src/send/bitcoin_wire.rs`, `send/bitcoin.rs`,
  `derivation/utxo_address.rs`); the Taproot tweak by hand and by
  rust-bitcoin; a multisig session priced in `f64` beside the exact
  `fee_for_vsize`, which lives in `send_stage/litecoin.rs`, and its coin
  selection beside `select`; size estimates one or two bytes short above
  16 keys (`core/src/send/psbt.rs`, `send/p2sh_multisig.rs`); a flat 546
  dust for every Bitcoin script in the registry beside the per-script rule
  an inscription uses; Signet identified by the genesis block every signet
  shares; `Network::Bitcoin` written into Babylon's code; Taproot
  recipients refused on Qtum and Bitcoin Gold on a comment's word;
  Peercoin's 0.01 PPC minimum kept for version 3; Bitcoin Cash's and Dash's
  static fees at twice the minimum relay fee.
- [ ] **Cardano.** Three CBOR writers (`core/src/send/cardano.rs`,
  `derivation/cardano_script.rs`, `send/message/cardano.rs`); the
  7,200-slot lifetime in three constants; `/epoch_params` fetched twice
  (`core/src/api/koios.rs`); address-shape rules in four places;
  `total_collateral` parsed and unused (`core/src/send/cardano_dapp.rs`);
  Koios's number-or-string fields parsed per call site.
- [ ] **Account networks.** XRP Ledger and Stellar single-key and multisig
  builders kept apart; TON's relaxed internal message built in
  `send/ton.rs` and `send/ton_multisig.rs`, and `derive_ton_seed`
  validating a normalized phrase while deriving from the raw one; ICP's
  ingress expiry computed twice; Sui and Aptos addresses parsed in three
  places and `core/src/send/bcs.rs` still padding short ones for callers
  that validate first; offsets summed by hand in
  `core/src/send/aptos_multikey.rs`; three SCALE walkers and
  `action_amount`'s 10 decimals written in
  (`core/src/service/staking_substrate.rs`); NEAR's key deletion not read
  again before signing, its match ending in `_ => {}`
  (`core/src/service/send_stage/near.rs`); `is_actor_not_found` matching a
  substring (`core/src/api/lotus_json_rpc.rs`); `fetch_trc20_balance_of`
  not reading `result.result` (`core/src/api/tron_http.rs`); one odd row
  failing a whole history page (`core/src/api/thor_rest.rs`,
  `api/algorand_indexer.rs`); `validate_algorand_address` not trimming, and
  an Algorand address that does not decode written as the zero address in
  a transaction's bytes (`key_of(...).unwrap_or_default()` in
  `core/src/send/algorand.rs`; `sign` refuses it); a NEAR transfer's bytes
  built at signing while a function call's and a key deletion's are stored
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
  `send_reservations`); `SubmissionOutcome::Rejected` read and never
  produced; the history kind mapped from `WalletOperation` in one long
  match at broadcast; password protection known from two sources;
  `paid_addresses` reading all history on every preflight;
  `payment_memo.rs` stating each rule twice; four generations of `rand` in
  the lock file.
- [ ] **Comments the code does not keep.** `core/src/api/network.rs`,
  `core/src/api/esplora.rs` (the fee fallback),
  `core/src/service/send_stage/protocols.rs`,
  `core/src/service/send_broadcast.rs`, `core/src/service/funds_scan.rs`,
  `core/src/store/settings.rs` (Orbot's port), `core/src/send/stages.rs`,
  `core/src/send/mod.rs` (`fee_amount` as Cardano's), `core/src/send/hedera.rs`
  (a duplicate's fee), `core/src/send/algorand.rs` (notes).
