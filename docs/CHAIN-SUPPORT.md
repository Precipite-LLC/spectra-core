# Supported chain scope

Spectra has 90 mainnets and 56 test networks. A chain entry identifies a
network; it does not promise every asset protocol or an address indexer. Chain
facts live in `registry::Chain` and `core/data/chains.toml`, provider claims in
`core/data/endpoints.toml`, and every operation refuses a missing capability
before signing or changing holdings.

The [overview](#overview) shows what each network offers, and
[rules every network shares](#rules-every-network-shares) what holds on all of
them. Then each network has its own section; networks that share one
implementation (the UTXO, EVM, Substrate and Cosmos SDK networks) share one
section, which names where each differs. A test network works as its mainnet
does, bound to its own network, and stakes only where it is a Cosmos SDK
network; where it differs otherwise, its mainnet's section says so.

## Overview

A dash is a capability the network does not offer. Payment codes are the
format a receiving wallet's code is written in and a scanned one is read in;
elsewhere a receiving wallet's code is the address alone.
[Payment codes](#payment-codes) says what a scanned one may be.

| Network | Test networks | Tokens | Multisig | Staking | Memo | Signs messages | Payment code |
|---|---|---|---|---|---|---|---|
| [Bitcoin](#bitcoin) | Testnet 3, Testnet 4, Signet | Runes, BRC-20, Ordinals inscriptions | P2WSH | [Babylon](#bitcoin-staking) | OP_RETURN text | P2PKH; BIP-322 | `bitcoin:` |
| [Litecoin](#litecoin) | Testnet | — | P2WSH | — | — | P2PKH | `litecoin:` |
| [Bitcoin Cash](#bitcoin-cash) | Testnet 3 | CashTokens | P2SH | — | — | P2PKH | `bitcoincash:` |
| [BSV](#bsv) | Testnet | — | — | — | — | P2PKH | — |
| [Bitcoin Gold](#bitcoin-gold) | — | — | — | — | — | P2PKH | — |
| [Dogecoin](#dogecoin) | Testnet | — | P2SH | — | — | P2PKH | `dogecoin:` |
| [Dash](#dash) | Testnet | — | — | — | — | P2PKH | `dash:` |
| [Peercoin](#peercoin) | Testnet | — | — | — | — | P2PKH | `peercoin:` |
| [Qtum](#qtum) | — | — | — | — | — | — | `qtum:` |
| [Fractal Bitcoin](#fractal-bitcoin) | — | Runes, BRC-20, Ordinals inscriptions | — | — | — | — | — |
| [eCash](#ecash) | — | — | — | — | — | — | `ecash:` |
| [DigiByte](#digibyte) | — | — | — | — | — | — | `digibyte:` |
| [Zcash](#zcash) | Testnet | — | — | — | shielded memo | — | ZIP-321 |
| [Decred](#decred) | Testnet 3 | — | — | — | — | — | — |
| [Kaspa](#kaspa) | Testnet 10 | — | — | — | — | Schnorr | — |
| [Monero](#monero) | Stagenet | — | — | — | — | `SigV2` | `monero:` |
| [EVM networks](#evm-networks) (41) | 24 | ERC-20; ERC-721, ERC-1155 | Safe | — | — | EIP-191 | EIP-681 |
| [Solana](#solana) | Devnet | SPL, Token-2022 | — | stake accounts | — | `signMessage` | Solana Pay |
| [Tron](#tron) | Nile | TRC-10, TRC-20 | permissions | — | — | TIP-191 | — |
| [XRP Ledger](#xrp-ledger) | Testnet | trust lines | signer list | — | destination tag | — | `ripple:` |
| [Stellar](#stellar) | Testnet | credit assets | signers | — | text or ID memo | SEP-53 | SEP-7 |
| [Cardano](#cardano) | Preprod | native assets; CIP-25, CIP-68 NFTs | native script | pool and DRep | CIP-20 message | CIP-8 | — |
| [Sui](#sui) | Testnet | `Coin<T>` | `MultiSig` | system staking | — | personal message | — |
| [Aptos](#aptos) | Testnet | coins, fungible assets | `MultiKey` | delegation pools | — | — | — |
| [TON](#ton) | Testnet | jettons | multisig v2 | — | comment | — | `ton://transfer` |
| [NEAR](#near) | Testnet | NEP-141 | — | staking pools | — | — | — |
| [Internet Computer](#internet-computer) | — | — | — | NNS neurons | — | — | — |
| [Polkadot Asset Hub](#substrate-networks) | Westend Asset Hub | `Assets` pallet | `pallet-multisig` | nomination pools | — | `signRaw` | — |
| [Kusama Asset Hub](#substrate-networks) | — | — | — | — | — | `signRaw` | — |
| [Astar](#substrate-networks) | — | — | — | — | — | `signRaw` | — |
| [Bittensor](#substrate-networks) | — | — | `pallet-multisig` | — | — | `signRaw` | — |
| [Cosmos SDK networks](#cosmos-sdk-networks) (13) | 3 | — | — | [delegation](#cosmos-sdk-staking), except Babylon Genesis | memo | — | — |
| [Algorand](#algorand) | TestNet | — | — | — | note | — | — |
| [VeChainThor](#vechainthor) | Testnet | VIP-180 | — | — | — | — | — |
| [Filecoin](#filecoin) | Calibration | — | — | — | — | — | — |
| [Tezos](#tezos) | Shadownet | — | — | — | — | — | — |
| [Starknet](#starknet) | Sepolia | ERC-20 | — | — | — | — | — |
| [Hedera](#hedera) | Testnet | — | — | — | memo | — | — |

## Rules every network shares

### Phrases and keys

Each network restores the phrase formats its own wallets write and creates in
one every wallet for it restores: BIP-39, except on Monero, TON and Algorand,
whose sections say what they read. A phrase wallet derives along one of its
network's derivation profiles at an account index, or a custom path; each
network's section names its profiles. Every profile is checked at two accounts
against independent implementations. A BIP-39 phrase takes a derivation
passphrase, and a TON mnemonic takes it as its password; Monero's seeds and
Algorand's 25-word mnemonic take none, and neither does a mnemonic created on
TON. The setup descriptor offers the passphrase, and the custom HMAC key on
the networks whose sections name one, only on the phrase methods that read it.

Raw private-key import covers every network. A key is 64 hex digits: an
Ed25519 chain's 32-byte seed, a Substrate chain's sr25519 seed, a secp256k1
chain's validated scalar or Monero's spend key; Cardano reads its extended key
instead and Starknet its Stark key. Where a network's wallets
export another encoding Spectra also reads, its section names it; elsewhere,
Tron, TON, the XRP Ledger and the Internet Computer among them, a key is hex
alone. A keypair whose public half is not its secret's is refused.

Every network can be watched from an address, on its mainnet and test
networks; Monero is watched from its view key instead, and a Zcash account
from its unified full viewing key as well. A watched wallet cannot sign.

### Memos and destination tags

For a recipient that shares one account among many, such as an exchange's
deposit address, a payment on the XRP Ledger, Stellar, TON, Solana, a Cosmos
SDK network, Hedera, Cardano, Algorand or Bitcoin carries its network's tag, memo,
comment or note; each section gives its form and limit. It is reviewed with the
transaction and bound into its review digest. A scanned code's tag or memo
comes with its address (XRP's `dt`, SEP-7's `memo`, a `ton://transfer` code's
`text`, a Cosmos SDK, Hedera or Cardano code's `memo`, a Solana Pay code's
`memo`, an Algorand code's `note` or `xnote`; the payer may not change the
`xnote` or the Solana Pay `memo`); one Spectra cannot send refuses the code: a
TON code's `bin` message body, a `monero:` code's `tx_payment_id`. So does a
parameter whose percent-encoding does not decode, which may be the tag the
payee credits the payment by.

### Payment codes

A scanned code is a bare address of the network or a URI in a scheme that
names it: the one its standard defines or, on a network without a standard,
its registry id or Cosmos address prefix (`tron:`, `cosmos:`). A web link,
another network's scheme and any other scheme are refused, whatever address
they contain. An amount is read only in the unit a standard gives it: the
networks in the overview's last column, Algorand (ARC-26 and ARC-90,
microAlgos) and Cardano (`web+cardano:`, CIP-13, ada). Elsewhere the code
gives its address and memo and the payer enters the amount, as with a bare
address followed by parameters, except on the XRP Ledger (XLS-2, in XRP). A
token's amount in the token's own units (EIP-681's `uint256`, a TON code's
`amount` of a `jetton`) is read with the decimals the wallet holds the token
under, exactly, and left to the payer for a token it does not hold. A code that
names when it ends (TON's `exp`, a Bitcoin Cash code's `e`) is refused past it,
by the device's clock, and gives the time to the send, which is neither built
nor signed past it. A code that asks for a payment is made for a wallet, at the receive address
core holds for it.

Parameter names are read in any case. A code is refused when it has a `req-`
parameter (BIP-321), names a parameter Spectra reads twice, has one that does
not decode, a memo with an unescaped `+` or an unescaped `#` (but for the ARC
list an `algorand:` code may end with), or asks for an amount finer than the
coin. A `bitcoin:` code is paid where its query says before its body, which
BIP-321 has for wallets that read no query: at a silent payment address (`sp`,
`tsp`), then a segwit one (`bc`, `tb`), then the body's; a rune at a segwit
one or the body's first. An address of another Bitcoin network refuses the
code. Its Lightning and BOLT 12 instructions are passed over where it has an
address, and the code is refused where it has none.

### Send review

Every recipient of a send, the first and each further one, passes its network's
address rule before anything is built. A send to an address no one can spend
from (`Chain::unspendable_addresses`), and a token or an NFT sent to its own
contract, mint, jetton master, package or metadata object, are refused on every
network, for a multisig's payment and an account's closing too; an issuer on
the XRP Ledger or Stellar is not one, since a token paid back to it is
redeemed. The address book does not save an address no one can spend from
either. A transfer whose network fee is not known is not built. Where a
network's send prices its own transaction, the review of the built send states
that fee, not the earlier quote's, and that review's digest is what a signature
approves. A signed transaction that expired without being sent gives back the
sequence, nonce or inputs it held when the next send needs them, once two
servers say it has expired or the only server the network has does; one that
carries no expiry holds them until it is discarded. Discarding is refused once
a transaction was submitted, unless it failed and can no longer be included.
Coin selection leaves out what a signed transaction already spends. A submitted
transaction that no status read finds is closed as expired only once two
servers each show what its network's section asks of one, or the only server
where the network's endpoints are on one. One a server reports as failed is
recorded so only once a second says the same, or it is the only one, and so is
any outcome of a send that shares a nonce or coins with another. A second that
proves the send never landed says it was not paid too. A history page
confirms a pending send and never fails one. A quote for a recipient the person
entered prices the transfer to it where the recipient changes the cost (Tron,
Filecoin, a Cosmos SDK network, Tezos, Cardano, Starknet, an Aptos token,
VeChainThor's VTHO and a Solana token payment); with none entered, or one it
cannot price, the quote is the costliest transfer, and the build prices or
refuses the recipient. A Cosmos SDK or Cardano quote prices the memo entered
and a Bitcoin quote the `OP_RETURN` output it adds, none when no memo is
entered; a memo the build would refuse is priced as the longest the network
takes. On Algorand, Hedera, Aptos, VeChainThor, the XRP Ledger, Stellar, Tron,
Cardano, Solana, TON, Tezos and Monero a build that prices above the fee
reviewed is refused, as it is on the EVM, UTXO and Substrate networks and NEAR.
What is held is all the quote states beside the amount: a Solana token
account's rent, a jetton's 0.1 TON, the storage a Tezos transfer burns and the
output that carries a rune. A UTXO payment whose coins now make it dearer is
refused too, and one with a rate, coins, recipients or a priority of the
person's own is quoted at what those cost. On the Cosmos SDK networks, Filecoin
and Starknet, whose prices move between blocks, a build priced a little above
it is signed at the reviewed fee, out of the headroom the price carries, and
one further above is refused; none pays more than the review. A review, and a
multisig session's, warns when the network fee is a tenth or more of everything
sent: compared exactly where the fee is paid in the asset sent, and by value
where it is not and both have a price. It does not warn on a test network, of a
fee known to be worth less than one US dollar, or for an operation that moves
no amount. A send to an address none of the user's wallets has paid warns of a
new address: only a stored send of a non-zero amount of the network's coin or
of a listed token counts as having paid one, not a payment received from the
address, a transfer of nothing to it, nor a transfer an unlisted token's
contract records.

A new address made to be taken for a known one warns of that instead, and
names the known one: a contact, one of the user's own wallets, or an address
they paid before (`send/lookalike.rs`). Two addresses look alike when at least
three characters match at each end and seven at both together, in either case,
past what every address of the format begins with; one shorter than 20
characters is read whole and is never held to look like another. Every
recipient of a payment to several is held against what the user knows. A
front end asks for the comparison before it builds, and a build's review
repeats the warning. A quote also says when a new address is paid a quarter or
more of the holding on a main network (`RecipientCheck.large_first_payment`),
which is when a front end asks whether someone told the user to send.

A stored transfer is read back only as it was reviewed. Each time one is
read, to show, list, sign or broadcast it, core derives from its prepared
transaction what it pays (the recipient, the amount, the asset or token,
the memo and, except on Tron, that the transaction cannot cost more than the
review's fee) and refuses the send if any differs from the review, even when
the review digest was recomputed to match. Where the prepared transaction
holds no recipient or memo (XRP Ledger, Stellar, TON), its signer
reads them from the request the review is held to. A Sui transfer is compared
only on the gas budget it signs, and rebuilt from its request before it is
signed. A row this device did not store, or that was altered since, is refused
whatever it says.

The same payment is not signed again while an earlier one's outcome is
unknown. Two addresses are one recipient when they name one account: TON's
raw, bounceable and non-bounceable forms, and Bitcoin Cash's CashAddr and
Base58, are compared as accounts there, in the new-address warning, in the
address book's duplicates and in the history of an address.

### Tokens

A network lists every token protocol it supports in `token_standards`, and each
deployment owns its actual protocol: no caller chooses a protocol from the
first entry of a chain's list. Token precision comes from validated metadata.
The decimals a send's amount is scaled by must be the same from two servers,
or from one and the built-in catalog, or come from the only one the network
has.

A wallet on an EVM network, Solana, Sui, Aptos, NEAR, Tron, TON, the XRP
Ledger, Stellar, Cardano, Bitcoin or Fractal Bitcoin lists every token its address holds, read from the
network's endpoints that list holdings, each marked as Known Tokens tracking it
or not. An untracked token carries no name: its on-chain symbol is whoever
deployed it's to write. Adding one adds a custom token under the protocol and
places the network reports. With no such endpoint configured the list is
refused, never answered empty.

Each built-in token deployment is named by its issuer or by the bridge that
mints it, and passes fixed-block chain reads; [audits/tokens](../audits/tokens/README.md)
holds the sources. A custom token can be added on any network that hosts
tokens.

### Messages

A wallet signs a plain-text message to prove its address in its network's own
scheme, the one the overview names, and checks such a signature. Every scheme
binds the text to its purpose, so a signature over a message cannot authorize
a transaction: a Solana message that reads as a transaction is refused, and
EIP-712 typed data, which can authorize a token permit, is refused on EVM
networks rather than signed as text. So is a message of exactly 32 bytes
on EVM networks: its EIP-191 digest is the one a Safe checks, with `v`
raised by four, as an owner's signature of the transaction whose hash those
bytes are. A message is signed as text and never hex-decoded, so a hash's
`0x` text is no such signature. A network the overview gives no scheme
signs none: Aptos, NEAR and TON among them, whose message formats bind a dApp's
domain and nonce.

### Multisig accounts

A multisig account is one wallet whose spends several signers sign. Core owns
each network's scheme: it reads the policy from the network or derives the
account from it, shows the signers with their weights and thresholds, and keeps
each spend as a session (`multisig_sessions`) that survives a restart. Every
session has a review digest a signature names; it covers the transaction and
what the review shows of its inputs and outputs, a token's symbol and amount
included, so a session whose token list changed since is reviewed again; every
signature is verified before it counts; what the network holds (inputs, nonces,
sequences, signer sets, deadlines) is read again before a signature and before
a submission; and data read from another signer or coordinator is decoded and
encoded again, refused unless it comes out byte for byte the same. Signatures
travel between signers as data in the network's own form, except on TON, where
each approval is a message on chain and only the order passes between signers:
no coordination service is used. A session that can no longer be read or
reviewed is listed with why, and can only be discarded. A token is named, and
its amount read, by the wallet's token list; one the list lacks shows its
contract or id and its raw amount, with a warning where it is paid out. A
session is listed and discarded by its stored row's id, whatever its content
says. A session warns of a high network fee as a send's review does.

What spends from the account has a history record, stored before anything is
sent and polled as a send's is: the session's transaction, the approval that
executes a Substrate transfer or a TON order, or the send in which a Safe's
owner executes it. Until that settles the session takes no signatures and is
not discarded. It settles as failed where the network says so, or where the
proof that closes an expired send of the same network holds for the session's
transaction; one on a Bitcoin-family network, or a Sui one built elsewhere with
no expiration, has no such proof and stays pending until it is found. A session whose transaction failed can be discarded,
and a TON order or Substrate transfer whose approval came to nothing takes
another.

An account pays the tokens the wallet tracks as well as the coin wherever its
network has tokens. A UTXO account pays the coin alone, and on Bitcoin Cash its
CashTokens too. A token whose network states other decimals for it than the
wallet's list, which the amount is scaled by, is refused, except an issued asset
of the XRP Ledger or Stellar, which has none of its own.

A Safe's, a Tron, XRP or Stellar account's and a TON multisig's signers and
thresholds are changed in a session of their own (`MultisigSignerChange`),
which the present signers sign first. The change names the whole set the
account is to have, and is refused before anything is signed where the network
would not take it, where a signer is named twice, where the new signers could
not meet the threshold together, and where it changes nothing. Its review is
decoded from the transaction and compared with the set the network holds: each
threshold before and after, each signer as added, removed or staying with its
weights, how many of the signers' keys can be lost before the account locks
for good, whether a wallet on this device is among them, and what the network
adds, such as a key that goes on signing alone. A network where the account's
address derives from its signers has no such change: other signers make another
account.

A wallet imported from a key that no longer controls its account shows funds it
cannot move, which is how a phrase handed out as bait works. On Tron, the XRP
Ledger and Stellar, where an account can be handed to other keys, core reads
whether the wallet's key alone still pays from it (`wallet_needs_other_keys`):
a Tron permission that covers a transfer and that the key meets by itself, an
XRP Ledger master key that is not disabled, a Stellar signer that weighs the
payment threshold. Where it does not, a front end warns before it shows the
address to receive at, which only the owner of a multisig account should fund.
A watched address is not asked about, and a network that does not answer
leaves the address as it is.

The overview names each network's scheme, and its section the details.

### Staking

The Solana, Sui, Aptos, NEAR, Polkadot, Internet Computer and Cardano mainnets,
Bitcoin through Babylon, and every Cosmos SDK network but Babylon Genesis,
test networks included, expose owned live positions and real transaction
preparation, signing and explicit broadcast. Core derives each action from current ownership, stake and
unlock state. Watch-only wallets cannot sign. Unknown yield or reward amounts
remain unknown. Reviews include exact amounts, fees or fee budgets. Artifacts,
signed payloads and execution receipts survive a restart; late UI reads cannot
switch wallet identity or overwrite a newer review. Staking history
distinguishes stake, unstake, withdraw, reward claims and vote delegation.

### History and confirmation

Indexed native and token history use bounded provider pages. Exhaustion follows
the raw provider page, including pages that contain no matching transfers.
Continuation is persisted after the transaction merge; a restart can repeat a
page safely but cannot skip it. A failed refresh retains the old continuation;
a successful refresh starts at the newest page while keeping older saved rows.
Provider failures are reported; they do not produce an empty successful
history.

Submitted transfers have confirmation polling. Account chains read the exact
transaction's execution result, including failed transactions omitted by
transfer history; the UTXO networks read their transaction status. Manual
status checks bypass background poll backoff. No age, provider failure or node
acceptance alone proves success or failure. A signed transaction carries the
id computed from its signed bytes, recorded before it is broadcast: a node's
answer naming another id leaves the submission uncertain, and a submission
whose answer is lost is still polled by that id. Official SDK fixtures and loopback
CLI checks exercise signing, reopen, uncertain submission, final outcomes and
refusal paths without sending real funds.

### Endpoints

Only verified keyless public endpoints are built in; failed providers are not
kept as fallbacks. A network whose section names no built-in provider for a
read needs a custom endpoint of a supported API before that read; without one
the read is refused with a sentence that says to add one, which a front end
does not word as a failure to reach the network.

Every endpoint is asked its network through its API's own client wherever the
API can say (an EVM chain id, a genesis or identity block, a Cosmos block's
chain id, a network passphrase and the like), once per process and before
anything else is sent to it: the first time a read, a send's build or a
broadcast would go there. An endpoint that names another network takes part in
nothing for the rest of the process, and a request with no other endpoint is
refused as on the wrong network. One that does not answer the question is left
out of that request and asked again by the next. A request waits for an
endpoint's answer only until another endpoint has given one. The health probe
asks afresh each time it runs. An indexer whose API names no network is asked
for what tells its network apart: Blockscout for the chain id of its node API,
TronGrid for the genesis block of the node API on the same host, NearBlocks
and Filfox for their network's genesis block. FastNEAR names neither a network
nor a block, and an IC replica's answers are certified under the network's
root key instead: both are read from unasked. A server that answers without
naming a network, as one of a Blockscout, WhatsOnChain, BCH REST, dcrdata or
Kaspa REST API can, is read from too, and the health probe says so; Routescan's
always does, and is refused only where its URL names another chain id. A
broadcast goes through such an endpoint only when it is built in, and it
counts towards nothing that takes two servers' word. WhatsOnChain and the BCH
REST API tell only the main network from a test one.
[audits/endpoints](../audits/endpoints/README.md) records every built-in
endpoint's network and each capability it claims.

An endpoint a person adds is `https://`. Plain `http://` is taken only for
this device, an address of a private network (10/8, 172.16/12, 192.168/16,
fc00::/7) or an `.onion` host, which is reached only through a custom SOCKS5
proxy; a name such as `node.local` is refused. No built-in endpoint is plain
HTTP. A redirect is not followed: an endpoint is entered at the address that
answers. No proxy is used but the one core sets, and where a client cannot be
built nothing is sent. An answer over
32 MiB is refused unless its reader sets another limit, and a JSON-RPC answer
under another id than the request's is refused.

### Prices

Prices and exchange rates come from four keyless services, each of which sees
the IP address a request comes from unless Tor or a proxy carries it, and none
of which is sent a wallet's address, a balance or an amount. A refresh asks
for prices only while a wallet holds a coin that has one or a price alert is
on, and for rates only while the display currency is not US dollars, unless
rates are asked for by hand.

| Service | What it is sent |
| --- | --- |
| CoinGecko | The ids of every coin in the catalog, the same from every wallet, so not which are held; then the CoinGecko id of each token the user added that is held, which it does learn |
| CoinPaprika | A request for its whole ticker list |
| ExchangeRate-API (`open.er-api.com`) | A request for its whole US dollar table |
| jsDelivr | A request for one day's table of `fawazahmed0/currency-api`, by the version of that day: today's, else yesterday's, else the day before's, by UTC. A table that says another day is refused |

Where both services of a pair answer, CoinGecko's price and
ExchangeRate-API's rate are the ones used.

## UTXO networks

Bitcoin, Litecoin, Bitcoin Cash, BSV, Bitcoin Gold, Dogecoin, Dash, Peercoin,
Qtum, Fractal Bitcoin, eCash, DigiByte, Zcash (its transparent funds), Decred
and Kaspa, and their test networks, share what this part says first; each
network's own rules follow. Cardano and Monero have sections of their own.

**Accounts.** A phrase wallet is a BIP-44 account. It stores the account's
public key, so a gap scan (twenty unused addresses past the last used one, on
the receive and the change branch) and a fresh receive address need no
password. The scan runs once on its own before a restored or watched account's
balance or history is first read, and again on request; what it finds is
stored. A branch that has not found its twenty unused addresses by index 999
fails the scan. A phrase is imported only at a path its profile's account
names: a path no account of the network's profiles holds is refused. A private
key or a watched address is the account's one address.

**Account public keys.** An account public key is watched as one wallet, in the
encodings its network's wallets write (`Chain::account_key_versions`, in the
table below), only at an account's depth: a test network's key is refused on
its mainnet. Bitcoin's three test networks and Peercoin's read the same `tpub`,
`upub` and `vpub`. No encoding names a Taproot account, so an `xpub` is read as
a P2PKH account. On Bitcoin, Litecoin, Bitcoin Cash, Dogecoin and their test
networks an account is also watched from an output descriptor of one key with
its origin, `pkh`, `sh(wpkh)`, `wpkh` or `tr` over `/<0;1>/*` or `/0/*`, of a
script its network's wallets pay (a checksum, when given, must match); the
wallet keeps it with `h` steps, `<0;1>` and a checksum. A Taproot phrase
wallet exports its account key as such a `tr` descriptor.

**Private keys.** Besides 64 hex digits, every network here but Decred and
Kaspa reads compressed WIF with its own version byte. A WIF for another network
and an uncompressed WIF are refused: an uncompressed key owns a different P2PKH
address than the compressed key Spectra signs with.

**Messages.** Bitcoin, Litecoin, Bitcoin Cash, BSV, Bitcoin Gold, Dogecoin,
Dash and Peercoin sign with `signmessage` from a P2PKH address, under each
network's own magic; Bitcoin also signs BIP-322 and Kaspa its own scheme, as
their sections say. Qtum, Fractal Bitcoin, eCash, DigiByte, Zcash and Decred
sign none.

**Balances and history.** The balance and history sum every address the account
is known to hold, each read from the network's own indexer (in the table
below). The coin listing, address by address with confirmations, covers the
networks whose indexer counts them, all but Decred and Kaspa.

**Sends.** A send spends the largest confirmed outputs it needs (on Litecoin,
every confirmed output), across addresses, each signed with its own address's key derived along its stored
path, and returns change to the wallet's own address; an output gone or changed
after review is refused at signing. A transaction on Bitcoin's format (Bitcoin,
Qtum, Fractal Bitcoin, DigiByte) is version 2 with every input signalling
replace-by-fee, as Dogecoin's and Bitcoin Gold's inputs do. Where a signature would not commit to an
output's amount — a P2PKH or P2SH output under Bitcoin's legacy signature hash
on Bitcoin, Litecoin, Fractal Bitcoin and DigiByte, every output on Dogecoin,
Dash, Peercoin and Decred — and on Qtum and Bitcoin Cash, the output is read
from its transaction, whose bytes must hash to its txid (Decred's prefix under
BLAKE-256, and a Dash asset unlock with its quorum's fields zeroed, as Dash
Core 24 hashes one), and an amount the indexer lists that the transaction does not pay
is refused before a build and again at signing; an output whose transaction
pays another script than its address's is not spent. BlockCypher's unspent
outputs are read 2,000 at a time, each page below the last block read, to the
end of `hasMore`; an address with more than 10,000 is refused.

A native witness output, and every output under a fork id (BSV, Bitcoin Gold,
eCash) or Kaspa's signature hash, is listed with the amount the indexer states:
a signature commits the amount of its own input. It does not commit the other
inputs' amounts, and two signings of the same coins, each with another one
understated, could be joined into a transaction that pays the difference in
fees. So the coins a transaction takes are read from their own transactions
before it is stored and again before it is signed, a multisig session's
included, and nothing is built or signed where the indexer states another
amount or script. ZIP-244 (Zcash) commits every amount, and its outputs take
the indexer's listing.

**Cancelling a pending send.** A pending send Spectra signed is cancelled by
one that spends every coin it spends back to the wallet, at a fee core sets. A
block holds only one of the two, so a cancel is safe whatever a server says
about the send. A send is sped up on Bitcoin alone, whose section names the
rest.

| Nodes | Networks | A cancel |
|---|---|---|
| Replace by fee (BIP-125) | Bitcoin, Fractal Bitcoin, Bitcoin Gold; Dogecoin, DigiByte, Qtum | Pays the send's fee and, over its own size, the nodes' incremental relay fee: 1,000 units per 1,000 bytes on the first three, 10,000 on the others |
| Keep the first transaction they saw | Litecoin (a peg-in included), Dash, Bitcoin Cash, BSV, eCash, Peercoin, Decred | Refused, before a build, at signing and before its first broadcast, while an indexer lists the send; built once none does |
| Replace what a transaction submitted as a replacement conflicts with | Kaspa | Pays more for each gram of its mass than the send (the greater of the two masses, compute and storage), and at least the relay fee; submitted as a replacement, and as any transaction only to a node that answers it holds nothing to replace |
| — | Zcash (a send expires) | Not offered |

Where nodes replace by fee, a replacement is refused, before a build, at
signing and before its first broadcast, while a coin the send spends that was
confirmed when it was built is unconfirmed again, as after a reorganization.

The outcome is settled as a Bitcoin fee bump's is (below): the cancelled send
is recorded as failed, replaced by its cancel, and as confirmed if it lands
instead. Outside Bitcoin and its test networks, only the wallet's own pending
sends and what an Esplora indexer lists count as spending the cancelled one.

**Indexer identity.** An Esplora, Blockbook, Blockcypher, Chronik or UniSat
indexer, or Dash's Insight, is sent nothing until it names its network's
identity block: its genesis, or a later block where networks share one (block 1
on Bitcoin and Fractal Bitcoin, 160,000 on Signet, whose genesis every signet has, 661,648 on
Bitcoin Cash and 1,421,482 on its test network, 640,650 on Bitcoin Gold,
896,800 on eCash). A Peercoin Blockbook is checked by
its coin name, decimals and backend chain. A WhatsOnChain, BCH REST, Kaspa REST
or Decred's Insight server (dcrdata) is asked the network it names; where it
names none, a send or a multisig submission goes through it only when it is built in (see
[Endpoints](#endpoints)).

**Fees and dust.** Each network prices a send by its own rule for the
transaction's size, never below its static fee. Bitcoin reads its indexer's
6-block estimate (the next target above when it has none for six blocks, and 10
sat/vB when an Esplora lists no target; a failed read fails the send) and
Litecoin its 3-block one (1 sat/vB when the read fails), each read as the whole
satoshis per 1,000 bytes the indexer states and rounded up once to a whole
sat/vB; a reviewed rate can be given instead. A rate above 10,000 per
virtual byte, the ceiling Bitcoin Core itself sends under, is refused from
either source, as is any fee that comes to more over the size of the
transaction built, whether set by a rate, a reviewed fee, a child's package or
a replacement's floor; what is left over that joins the fee is not counted. A
recipient amount below the network's dust threshold for the recipient's script
is refused; the change's is its own script's. A spend is
priced over the size of the transaction it builds: it has a change output when
what that output's fee leaves is at least the dust threshold, and otherwise
none, what is left after the fee of the transaction without it joining that fee
(less than the dust threshold and the change output's fee together). A quote's
maximum is the most that the largest coins, as many as pay the most, leave
after the fee of spending them without change, with a Bitcoin memo's
`OP_RETURN` output when one is entered: a send of the maximum spends those
coins and leaves nothing over, and a coin worth less than what it adds to the
fee is left out. Litecoin's spend, which spends every confirmed output, and a
peg-in's canonical transaction are priced by the same rule over every output,
and a quote's maximum is what they leave after the fee of spending them
without change. Peercoin prices a spend without change when its change would
be under its minimum output.

Bitcoin Core's dust rule, which most nodes keep, is the bytes that create an
output and spend it (67 for a witness program, 148 for another script) at the
node's dust rate: at 3 sat/vB, 546 to P2PKH, 540 to P2SH, 294 to P2WPKH and 330
to P2WSH and P2TR. A network with one figure below has one for every script.

| Network | Built-in indexers | Account keys | Fee | Dust |
|---|---|---|---|---|
| Bitcoin | Esplora, Blockcypher | `xpub`, `ypub`, `zpub` | the indexer's sat/vB rate over the virtual size | by script, at 3 sat/vB |
| Litecoin | Esplora, Blockbook, Blockcypher | `Ltub`, `Mtub`, `zpub` | the indexer's sat/vB rate over the virtual size | by script, at 30,000 litoshis per kvB: 5,460 P2PKH, 5,400 P2SH, 2,940 P2WPKH, 3,300 P2WSH, P2TR and a peg-in |
| Bitcoin Cash | Blockbook, BCH REST v2 | `xpub` | 1,000 sat per started kilobyte | by script, at 3 sat/vB |
| BSV | WhatsOnChain | `xpub` | 1,000 sat per started kilobyte | 546 sat |
| Bitcoin Gold | Blockbook | `xpub` | 1,000 sat per started kilobyte | by script, at 3 sat/vB |
| Dogecoin | Blockbook, Blockcypher | `dgub` | 0.01 DOGE per started kilobyte | 0.01 DOGE |
| Dash | Blockbook, Blockcypher; Insight on its test network | `xpub`, `drkp` | 1,000 duffs per started kilobyte | by script, at 3 duffs per byte |
| Peercoin | Blockbook | `xpub`, `ypub`, `zpub` | 0.01 PPC per kB, at least 0.001 PPC | 0.01 PPC |
| Qtum | Blockbook | `xpub`, `ypub`, `zpub` | Qtum Core's 400 sat/vB | by script, at 400 sat/vB: 72,800 P2PKH |
| Fractal Bitcoin | UniSat Open API, Esplora | `xpub`, `ypub`, `zpub` | the indexer's sat/vB rate, at least 1 | by script, at 3 sat/vB |
| eCash | Chronik | `xpub` | 1,000 sat per started kilobyte | by script, at 3 sat/vB |
| DigiByte | Esplora, Blockbook | `xpub`, `ypub`, `zpub` | the indexer's sat/vB rate, at least 100 | by script, at 30 sat/vB: 5,460 P2PKH |
| Zcash | Blockbook | `xpub` | ZIP-317: 5,000 zatoshis per logical action, at least two | 546 zatoshis |
| Decred | Insight | `dpub` | at least dcrd's 10 atoms a byte | 6,030 atoms |
| Kaspa | Kaspa's REST API | `kpub` | 100 sompi a gram of the transaction's mass | 1,000 sompi |

A test network reads its own account-key versions (`tpub`, `upub`, `vpub`;
Litecoin testnet also `ttub`, Decred's its own `tpub`, Kaspa testnet `ktub`).
Dash testnet's one built-in indexer is Dash Core Group's Insight. The Bitcoin
Cash, Dogecoin and Decred test networks have none: each needs a configured one.
Zcash testnet's transparent funds need a configured Blockbook, and Litecoin
testnet's a configured Esplora: its built-in endpoints are peer-to-peer nodes,
which serve only its MWEB history. No keyless provider served what a send on
any of these five needs on 2026-12-26
([audit](../audits/endpoints/notes.md#six-utxo-test-networks-asked-again-2026-12-26)).

**Multisig.** Bitcoin and Litecoin hold P2WSH `sortedmulti` accounts and
Bitcoin Cash and Dogecoin P2SH `sortedmulti` ones, each with its test networks.
The account's addresses are derived per index (BIP-67 sorted keys), so
discovery, the balance, history and receive rotation are an account's; a spend
uses its largest confirmed outputs not held by another open session, returns
change to its next change address, and signs only after the indexer confirms
each input unspent and of the amount reviewed. A cosigner signs with its phrase
added to the account wallet. Descriptor keys are `xpub` on a mainnet and `tpub`
on a test network, Litecoin's included, and the threshold may be 1. A P2WSH
spend pays the indexer's rate and a P2SH one the static fee per started
kilobyte, unless a rate is given, never above the ceiling an ordinary send's
rate is held to. An output of a session read from another
signer counts as the account's change only at an index discovery reads, the
next unused one on its branch and the nineteen after it; one further along
is shown as a payment. P2SH-wrapped, Taproot and non-sorted
multisig, and multisig on the other UTXO networks, are not offered.

### Bitcoin

**Keys.** Native SegWit `m/84'/0'/{account}'/0/0` (default), legacy
`m/44'/0'/…`, nested SegWit `m/49'/0'/…` and Taproot `m/86'/0'/…`; the test
networks the same at coin type 1.

**Messages.** Signed with `signmessage` from a P2PKH address and with a BIP-322
simple signature from a native SegWit, nested SegWit or Taproot address.

**Multisig.** A `wsh(sortedmulti(k, …))` descriptor (`<0;1>` or `/0/*` keys
with origins), up to 20 keys; a spend is a PSBT (BIP-174), finalized and
broadcast.

**Inscriptions and runes.** An output can carry Ordinals inscriptions and runes
beside its coin, which a plain spend hands to its recipient or the fee. A send
on Bitcoin, its test networks and Fractal Bitcoin spends only the outputs
UniSat's Open API (the `ordinals` capability) lists as carrying nothing else,
in a block at or below the lower of its runes and BRC-20 index heights (a newer
coin waits until both have it); with no such endpoint enabled it is refused. A
rune send checks again at signing that the coins it spends carry no
inscription. UniSat lists an address's outputs
no further than the 500th: Fractal Bitcoin's coins and sends refuse an address
with more, as does a rune send from an address whose rune outputs it lists only
in part. Elsewhere such an address spends the outputs listed, and where those
cannot pay for a send, as many of the others as it takes, the largest first:
each is read alone (`/utxo/<txid>/<vout>` and its runes), at most 50 of them,
and spent only if the indexer states it plain in a block it has indexed. A
quote leaves those still unread out of the balance and the maximum and says
what they are worth, as does the refusal of an amount only they could pay. A
coin chosen by hand must be one the indexer lists, and a replacement, a cancel
or a child spends listed coins alone. The coins page says what each coin
carries: its inscriptions, other assets, or nothing the indexer lists; a coin
in a block the indexer has not indexed reads as not listed.

**Coins.** A coin can be frozen, which keeps it out of every send until it is
thawed. A send can name the coins it spends, which are spent exactly (a frozen
or spent one is refused), pay further recipients after the first, carry a text
memo as an `OP_RETURN` output of at most 80 bytes, and take a fee rate in
sat/vB; the quote is for those choices, the review shows the exact fee and what
leaves the wallet, and a build that costs more than its quote is refused.

**Fee bumps.** A pending send Spectra signed can be sped up or cancelled by a
replacement (BIP-125) that spends all its inputs again, adding the largest
confirmed coins until they pay both the rate given and what it must pay
(below), over the size of the transaction they build, and evicts the replaced
send and every unconfirmed transaction spending it, which two Esplora servers
list alike, or the only one there is, together with the wallet's own pending
sends that spend it. Where one server of several answers, that nothing spends
the send stands and a spender is refused; with no Esplora endpoint only the
wallet's own sends count. The fee and weight of each are read
from its bytes, which hash to its id, and the outputs its inputs spend, not
from the indexer's figures; one that does not spend what the indexer lists it
spending is refused. A send the indexer no longer knows, as once it left the
mempools, evicts nothing more. It pays at least all their fees and 1
sat/vB of its own size more, a higher rate than the replaced send's own, and,
per weight unit, the rate of the evicted set that pays the most among those
holding every evicted transaction their members spend, which Bitcoin Core 31's
feerate diagram asks of a replacement heavier than that set. A replacement with
change pays the rate over its size and is refused, naming the least whole rate
at which one builds, when that does not pay this; one without change pays
everything its coins leave beside the recipients. What it evicts is read again
before it is signed and before its first broadcast, and it is refused when its
fee no longer pays for that, when it would evict more than 100 transactions,
when weighing them would read more than 500, or when one of them is confirmed. A speed-up pays the same recipients; a cancel
returns everything to the wallet and can only be cancelled again. Once a node
accepts the replacement, the replaced send is recorded as failed, replaced by
the new one, and each pending send of the wallet's that spends it, directly or
through another, as failed, evicted by the new one. That is not final: the
pending poll reads the replaced send while its replacement is pending, and a
recheck and a history refresh weigh the two too, so when the replaced send
confirms instead it is confirmed, the replacement failed, replaced by it, the
sends spending the replacement failed and those spending the replaced send
pending again. One of them is counted as sent at any time. A settlement
confirms one on two endpoints' word where the network has two, and in the same
write frees what the others, and the sends spending them, reserved. A send
failed as replaced is not broadcast again. An unconfirmed
output paying the wallet can be spent by a child (CPFP) whose fee lifts the
parent and child together to the rate given. The parent must be one whose
output can carry no inscription or rune: no inscription envelope or runestone
in it, every input's witness served, and every coin it spends stated plain by
the Ordinals indexer in a block it has indexed. Its bytes, witnesses included,
are those two of the network's servers serve alike, since its txid does not
commit to a witness. Signing checks this again. A
child, and an inscription's or a rune's send, is cancelled and not sped up.
Neither step of a BRC-20 send is either: a replaced commit would leave its
reveal nothing to spend.
An inscription's cancel spends its coin first and pays that coin's whole value
back to the script it was at. A rune's has no runestone, so every rune its
inputs hold goes to its first output (`ord`), which pays the wallet its
address's dust threshold. Plain coins pay either's fee.

**Silent payments.** A send pays an `sp1…` address (BIP-352), `tsp1…` on the
test networks: the output's key is derived at signing from every input and the
address's keys, and the review binds the address. Receiving at one is not
offered (it needs a scanning index), nor paying one from a multisig PSBT.

**Inscriptions as NFTs.** A wallet on Bitcoin, its test networks or Fractal
Bitcoin lists the inscriptions its addresses' outputs hold as NFTs, each its
id and number. Sending one spends the output holding it first and pays that
output's whole value to the recipient first, so the inscribed satoshi lands
there; the fee comes from plain coins. An output holding a second inscription
or a rune, or not yet confirmed, is refused, and signing checks again that the
inscription is where it was. So is an output holding less than the network
relays to the recipient's kind of address, and an inscription the indexer lists
as a valid BRC-20 transfer, which is sent as its token instead. The only
inscription Spectra creates is a BRC-20 transfer.

**Runes and BRC-20.** A wallet's runes (identified `<block>:<tx>`) and BRC-20
tokens (by ticker, matched without case) are read from UniSat's Open API, each
summed over every address the wallet holds; a listing the indexer pages only
part of is refused. Their places are the indexer's: a rune's divisibility, a
BRC-20 token's decimals. Before a send scales an amount by a rune's, it reads
the transaction the rune's id names from the network's Esplora servers and
refuses divisibility other than that etching's runestone gives (none is 0, as
is `1:0`, which no transaction etched). A rune's send spends the wallet's confirmed outputs
holding it, largest first, never one that also holds an inscription or is
frozen (an address whose inscriptions the indexer lists only in part is
refused), and the fee from plain coins. It pays the recipient and the wallet
each the dust threshold of its address, then an `OP_RETURN OP_13` runestone
whose edict moves the amount to the recipient and whose pointer returns every
other rune those outputs hold to the wallet's output. It carries no memo, coin
choice or further recipient, pays no silent payment address and is not sped up.

**Sending BRC-20.** A BRC-20 token moves in two sends. The first inscribes a
transfer: a commit paying a Taproot output whose one script holds the
inscription, then the reveal that spends it and leaves the inscription, on 546
sats, at the wallet's address holding the token. The review states the exact
text, both fees and the postage; both transactions are signed and stored
together before the commit is broadcast, and the reveal follows it. If the
reveal is refused, sending the transaction again submits the stored pair again.
The output key of the wallet's own address is the script's key and the output's
internal key, so that wallet's key alone can spend the commit either way. The
commit spends only native SegWit and Taproot coins, which fixes both
transaction ids at review. An inscription must be made at one Taproot address
that can inscribe the whole amount: what UniSat calls available there (the
lower of its two figures), less what the wallet's own signed inscriptions will
take that UniSat has not counted. It is refused above that, for a ticker UniSat
does not list, for more places than the token has, while the address holds an
inscription from a block UniSat has not counted, and from a wallet with no
Taproot address. The second send spends that inscription's output whole to the
recipient, as an NFT's is, and its review states the amount and ticker. UniSat
must list the inscription as a valid transfer of that amount, at the build and
again before signing and the first broadcast. It is not sent to the wallet's own
addresses, except as a cancel, which pays it back to the address it is at and
makes the amount available again. Neither send is sped up or cancelled once
broadcast.

A commit whose reveal is lost with the data that held it, as when the wallet
was restored on another device in between, is taken back
(`build_brc20_commit_return`, `spectra send brc20 take-back`). Core derives the
output it paid from the ticker, the amount and each of the wallet's Taproot
addresses, spends the confirmed coins there by the key alone, and pays them,
less the fee, to the wallet's own address; nothing is inscribed. While a signed
send stored on the device spends that output it is refused and names the send,
which is submitted again instead.

**dApps.** A phrase wallet that is not a multisig account connects to
Bitcoin dApps, on Bitcoin and its test networks, through the providers they
call. The front ends inject core's provider for the wallet's network
(`dapp_provider_script`) into each https page's main frame: Sats Connect's
`BitcoinProvider.request` as `window.SpectraProviders.BitcoinProvider`,
listed in `window.btc_providers` and set as `window.BitcoinProvider` where no
other wallet set it, and Babylon's `window.btcwallet` and `window.bbnwallet`.
Each call goes to core
with the page's origin, as on [Cardano](#cardano-dapps): a page reads nothing
until the user connects its origin, the connection is core's per wallet and
origin, and the browser does not open while Tor is on. Errors are JSON-RPC's:
`-32002` for a page not connected, `-32000` when the user declines, `-32601`
for a method not offered.

| Call | Answer |
| --- | --- |
| `wallet_connect`, `getAccounts`, `getAddresses`; `btcwallet.connectWallet` | The wallet's own address, its public key and its script type, once the user approves connecting the origin; the address serves as payment and ordinals address alike |
| `wallet_getAccount`, `wallet_getNetwork`, `getInfo`; `btcwallet.getAddress`, `getPublicKeyHex`, `getNetwork` | The same, read |
| `getBalance` | The own address's confirmed, unconfirmed and total sats |
| `ord_getInscriptions`; `btcwallet.getInscriptions` | The inscriptions on the own address, refused where the Ordinals indexer pages only part of them |
| `signMessage`; `btcwallet.signMessage` | A signature from one of the wallet's addresses, in the scheme it signs ([Messages](#bitcoin)), after the user approves it; a protocol the address does not sign is refused |
| `signPsbt`; `btcwallet.signPsbt`, `signPsbts` | The PSBT, its wallet inputs signed, after the user approves its review: finalized where asked (Babylon's default) and broadcast where asked (Sats Connect's `broadcast`) |
| `wallet_disconnect`, `wallet_renouncePermissions` | The origin disconnected |
| `bbnwallet.connectWallet`, `getAddress`, `getPublicKeyHex`, `getOfflineSigner`, `getOfflineSignerAuto` | A Babylon Genesis wallet the user picks; its signer has `signDirect` and no amino ([Bitcoin staking](#bitcoin-staking)) |

A PSBT, hex or base64, of up to 100 inputs is judged by the outputs its inputs
spend as the network gives them, each read from its transaction; a PSBT that
states another amount or script for one is refused. The wallet signs the
inputs the page names, each of which must pay one of its addresses, or, named
none, every input that does; each must be a coin the Ordinals indexer lists as
plain, so no inscription or rune leaves unreviewed, except in a listing. A
signature hashes every output (`SIGHASH_ALL`, Taproot's default or
`ALL|ANYONECANPAY`), except in a listing; `SIGHASH_NONE`, `SIGHASH_SINGLE`
alone, a Taproot script path other than a Babylon stake's
([Bitcoin staking](#bitcoin-staking)) and an input already finalized are
refused. Its review is the wallet's BTC change, the fee, each
output to a script that is not the wallet's (an `OP_RETURN` output's data,
and whether it is a runestone), how many inputs the wallet signs and leaves,
whether others may add inputs, and whether it is finalized and broadcast. A
broadcast is refused while an input the wallet does not sign is unsigned. The
user approves a digest of the request and its review, and core reviews the
request again before signing. Signing matches bitcoinjs-lib for P2WPKH,
nested P2WPKH, P2PKH and Taproot key-path inputs.

An input whose hash type is `SINGLE|ANYONECANPAY` is a marketplace's listing:
it sells the coin for the output at the same index. It is signed only from a
native SegWit or Taproot address, where that output pays this wallet more than
the coin itself holds, and never beside an input signed with a hash of every
output. Core reads what the coin carries from the Ordinals indexer, under the
same height rule as the wallet's own views, and refuses a coin the indexer does
not answer for or has not reached, and one with no inscription and no rune on
it. Inputs at other indexes, such as a marketplace's stand-ins for its buyer's,
are left unsigned and counted in the review. The approval names each
inscription and rune, the price and what the wallet nets, and says that whoever
holds the signature can complete the sale at that price until the coin is
spent, which is also how to end it. The wallet does not broadcast a listing.

**Test networks.** Testnet 3, Testnet 4 and Signet, each with its own Esplora
and UniSat Open API.

### Bitcoin staking

A single-key native SegWit or Taproot wallet on Bitcoin stakes through
Babylon's phase 2: the bitcoin stays on Bitcoin, locked to the wallet's key,
and a finality provider of Babylon Genesis stakes with it. A legacy or nested
SegWit address does not stake, since its signatures are part of its
transaction's id and the transaction Babylon registered would not be the one
that confirms.

**Stakes.** A stake names one finality provider from Babylon's active set ten
blocks back, those with voting power and neither jailed, slashed nor removed,
the most powerful first. The active set and the finality providers are read to
the last key Babylon pages them by; a list of more than 10,000 is refused. Its
amount lies between the minimum and maximum of the parameters version Babylon
names at its Bitcoin tip, and it runs for the longest staking time they allow.
It spends only plain coins, as a send does, at the fee rate a send pays by
default, with change to the wallet's address; one short of coins that a signed
send holds names that send. While those parameters name an allow list that has
not expired, a stake is refused.

The parameters, the provider's standing and the delegation Babylon holds for a
stake are what two servers of different hosts say alike, or the only one there
is. Parameters outside what Babylon has published for `bbn-1` are refused,
whatever the servers say: a covenant committee of nine of whom six sign,
slashed bitcoin burned in an `OP_RETURN` output, a slashing rate of at most
0.001, and fees of at most 150,000 satoshis for a slashing and 64,000 for an
unbonding.

The stake pays a Taproot output under BIP-341's unspendable internal key with
three leaves: a timelock the wallet's key alone spends once the staking time
has passed, an unbonding path that also needs a quorum of the covenant
committee, and a slashing path that needs the finality provider and that
quorum. Babylon Genesis registers it before Bitcoin sees it:
`MsgCreateBTCDelegation` carries the staking transaction, the unbonding
transaction, both slashing transactions with the wallet's signatures over them,
and a BIP-322 proof of possession binding the Bitcoin key to a Babylon Genesis
address. That address is one of the user's own Babylon Genesis wallets, chosen
for the stake: it signs the registration, pays its fee in BABY (the gas a
node's simulation of the registration uses, with two fifths more but no more
than the 10,000,000 a node's mempool admits, at the network's gas price; a
simulation of more than 10,000,000 gas is refused) and receives the stake's
rewards. Signing opens both wallets, each with its own password; the review
shows the staking and unbonding times, the unbonding fee, how many of the
committee's members sign, the slashing rate, what a slashing burns and what it
pays in fees, the registering address and the registration's fee.

**Broadcast.** A stake's first broadcast sends its registration to Babylon
Genesis and goes no further; once Babylon's covenant committee has signed the
stake, a later broadcast sends Bitcoin the very transaction Babylon
registered. That takes the status `VERIFIED` and a quorum's signatures over
the unbonding transaction, each checked under its member's key; every later
status is of bitcoin already sent. Before signing, the parameters, the
provider's place in the active set, the registering account's number and
sequence and its BABY balance are read again. A registering wallet that sends
another transaction before the registration lands leaves the stake unable to
register, and its broadcast fails, once that account's sequence is past the
registration's and two servers hold no such stake. Its coins go to the next
transaction once two Bitcoin servers say they have not seen the staking
transaction either. A signed stake whose staking transaction has not been sent
to Bitcoin can be discarded, whether or not its registration landed; its coins
are free again. The same coins, amount and fee make the same stake, so one
built again after its registration landed goes on from the delegation Babylon
holds: nothing is registered or paid again, and the registering wallet is not
opened. Where that delegation was registered by another wallet or under other
terms, the stake is refused and takes another amount.

**Positions.** A position is a delegation Babylon holds for the wallet's key,
looked up from the stakes the wallet signed and its twenty newest outgoing
Bitcoin transactions, so a restored wallet finds its stakes once its history
is read. It is activating until Bitcoin confirms the stake and Babylon marks
it active, and then offers unbonding. An unbonding sends the unbonding
transaction Babylon registered, paying the parameters' unbonding fee, with the
committee's signatures Babylon holds and the wallet's; it is refused until a
quorum of the committee has signed it. The bitcoin becomes withdrawable once
its lock has passed: the unbonding time after the unbonding transaction
confirms, the staking time after the stake confirms, or the unbonding time
after a slashing transaction leaves its change. A withdrawal spends that
output through its timelock path to the wallet's address at the default fee
rate.

Scripts, the staking, unbonding, slashing and withdrawal transactions, the
wallet's signatures and the registration are checked byte for byte against
btc-staking-ts 2.8.6, and a native SegWit proof of possession against
bip322-js; a Taproot one, which bip322-js signs with auxiliary randomness, is
checked as a valid BIP-322 signature by the same key. A delegation read from
Babylon Genesis rebuilds into the same transactions, and its committee's
signatures verify against them.

**Rewards.** A stake earns BABY for the Babylon Genesis account that registered
it. That wallet's own page shows what its Bitcoin stakes have earned and it has
not claimed: what the `BTC_STAKER` and `COSTAKER` reward gauges hold less what
was withdrawn, an account with neither having earned nothing. A claim is
`MsgWithdrawReward` for `btc_staker`, which pays both gauges whole to the
account's withdraw address, and goes through the send stages. It is refused
where nothing is claimable, where the withdraw address is another one, and
where the balance does not cover its fee, which is the gas a simulation uses
with two fifths more at the network's gas price (a simulation of more than
1,000,000 gas is refused). A claim that would pay less than was reviewed is not
signed. Its encoding is checked against `@babylonlabs-io/babylon-proto-ts`.

**Babylon's dApp.** Babylon's own dashboard stakes through
`window.btcwallet` and `window.bbnwallet` ([dApps](#bitcoin)) on Bitcoin's
mainnet. The second is one of the user's Babylon Genesis wallets, picked when
the page first asks for one and kept with the site and the Bitcoin wallet it is
open in: a page loaded again is given it without asking, and each Bitcoin wallet
has its own there. Disconnecting the site from the Bitcoin wallet, or removing
either wallet, forgets it. The Genesis wallet's password is asked for with each
of its signatures. A PSBT that names
Babylon's contracts is signed by its script only when it is, byte for byte, the
transaction core makes itself: the slashing of the staking or unbonding output
under the parameters in force, or the unbonding or withdrawal of a stake
Babylon holds for this wallet's key, a withdrawal to the wallet's own address
alone and only once its lock has passed. The staking transaction is signed once two servers hold it as verified
for the connected Genesis address, with a quorum of the covenant committee's
signatures. A message that proves possession of the Bitcoin key is signed only
for the connected Genesis address. The Genesis wallet signs, in
`SIGN_MODE_DIRECT`, only `MsgCreateBTCDelegation` for the same rebuilt
transactions and active finality providers, `MsgWithdrawReward`,
`MsgWrappedDelegate`, `MsgWrappedUndelegate` and `MsgWithdrawDelegatorReward`,
each for its own address with a BABY fee; any other message is refused by its
type. Core broadcasts none of these: the page sends them.

**Not offered.** Staking from the wallet itself to more than one finality
provider or for a shorter time, and through Babylon's dApp extending a stake or
registering one already on Bitcoin.

### Litecoin

**Keys.** Legacy `m/44'/2'/{account}'/0/0` (default), native SegWit
`m/84'/2'/…` and nested SegWit `m/49'/2'/…`; the test network the same at coin
type 1.

**Addresses.** A recipient may be `L…`, `M…` or the older `3…`, or `ltc1`
SegWit of version 0 or 1 (Taproot); an account spends version 0 alone.

**Sends.** A transparent send spends every confirmed output, in a version-1
transaction that does not signal replace-by-fee. An output of 20,000 litoshis
or less, the most Litecoin's `ord` leaves on an inscription, is not spent,
since no indexer read here lists Litecoin inscriptions; one in a larger output
is not recognised. The balance counts these outputs, and the coins page says
each may carry an inscription.

**Messages.** Signed with `signmessage` from a P2PKH address; a SegWit address
signs none.

**Multisig.** P2WSH `sortedmulti` as on [Bitcoin](#bitcoin); a PSBT refuses an
MWEB recipient.

#### Litecoin MWEB funds

A Litecoin wallet restored from its phrase holds the phrase's MWEB funds,
whatever path its transparent address is at: the scan key is the BIP-32 key at
`m/1000'/0'` of its seed and the spend key the one at `m/1000'/1'`, where Cake
Wallet and mwebd derive them, so a phrase restored here finds what it received
there. One wallet per phrase and network holds them; the first to sync claims
them, and a second wallet of the same phrase is refused. A key, a watched
address or another network's wallet has none. The wallet receives at its
stealth address 2 (`ltcmweb1…`, `tmweb1…` on testnet); address 0 takes change
and address 1 peg-ins, as Litecoin Core keeps them, and a scan recognizes the
first 1,000. An MWEB address is a Litecoin address for the send screen and the
address book, and never a wallet's own: a watch import refuses one, as nothing
public shows what it holds.

| What | How |
| --- | --- |
| Anchor | The block the wallet's indexer names as its tip; a Litecoin node's headers after it are checked, each by scrypt proof of work and Litecoin's retarget, the retarget window's first time read the same way |
| Scan | Over the peer-to-peer protocol (`NODE_MWEB_LIGHT_CLIENT`): the node's tip's MWEB header, proved through the block's HogEx by its merkle root; the leafset, proved by the header's leafset root; pages of 4,096 unspent outputs, proved into the output root; eight pages a batch, each kept, so a cancelled scan resumes |
| Recognition | Each output's view tag, then its key exchange with the scan key, on the device; the scan key and what it finds stay there, the cache encrypted under a key derived from it |
| Balance | Unspent outputs, less what a signed payment spends, with what broadcast payments return to the wallet; added to the wallet's LTC holding |
| History | Outputs received at addresses the wallet gives out, dated by the scan that found them; payments this device sent, confirmed once their inputs are spent; peg-ins as `shield` |
| Fees | 100 litoshis per unit of MWEB weight (3 a kernel, 18 an output, a peg-out's script a unit per 42 bytes), as Litecoin Core weighs them; a peg-out's canonical bytes at 10,000 litoshis per kB |
| Signing | Inputs, outputs with their range proofs, and the kernel, made on the device from the seed; the transaction checked as a node checks one before it is stored |
| Broadcast | The wallet's Litecoin indexers |

A payment out of MWEB funds spends the largest outputs first and pays an MWEB
address inside MWEB, or any other Litecoin address by a peg-out whose amount
and script the kernel names; its change goes to address 0, unless what is left
would not pay for its own output, when it joins the fee. Litecoin Core relays
at most 1,000 inputs in one transaction. Moving transparent LTC into MWEB is a
peg-in to address 1: a canonical transaction from the wallet's transparent
outputs pays the script its kernel makes, the amount and the kernel's fee, with
the canonical fee beside it; a send from transparent funds to any MWEB address
is the same peg-in to that address. Litecoin Core's relay rules are the
builder's: a peg-in kernel is the one its canonical output names, a transaction
with a canonical part has no other kernel, and every output, peg-in and peg-out
alike, clears the dust threshold. What is reviewed is the inputs, the
recipient, the amount, the change and the fee; signing finds each input among
the wallet's unspent outputs again and refuses a review that does not balance.

A light client reads unspent outputs only, so what was received and spent
before a wallet's first scan is not in its history, and a restored wallet's
change and peg-ins are its own outputs, not receipts. Nodes serve leafsets and
outputs only for blocks within ten of their tip, and only 32 such requests at
once, then one every two seconds, across every client they serve: requests from
here keep to that allowance per node, and one left unanswered fails the batch,
which can be run again. A chain that no longer holds the last scan's tip is
scanned again whole; the whole unspent set is a few dozen pages. The node
learns that a light client asked for its tip's outputs, nothing about which are
the wallet's; the indexer learns what the transparent address always told it.
[Dated read-only checks](../audits/endpoints/services.json) of the built-in
nodes record their service bits, heights and the activation blocks.

### Bitcoin Cash

**Keys.** `m/44'/145'/{account}'/0/0` (default) and the older
`m/44'/0'/{account}'/0/0`; the test network has `m/44'/1'/{account}'/0/0`
alone.

**Addresses.** A wallet's address is legacy Base58 (`1…`). A recipient may be
legacy or CashAddr, with or without its `bitcoincash:` or `bchtest:` prefix; a
CashAddr is a 20-byte P2PKH or P2SH, plain or token-aware, and P2SH32 is
refused. The token-aware form (`z…` or `r…`) names the same output and says
that its owner's wallet knows CashTokens: it is what a wallet gives to be paid
them (`token_receive_address`, `spectra wallet receive`).

**Sends.** P2PKH under BIP-143 with `SIGHASH_FORKID` at fork id 0 and
`SIGHASH_UTXOS` (hash type `0x61`, CHIP-2022-02), so each signature commits
every output the transaction spends. Each output is read from its transaction,
whose bytes hash to its txid, and one carrying a CashToken (its script behind
the token prefix, CHIP-2022-02) is not spent by a payment of the coin, and the
balance leaves out what it holds; the coins page shows it as carrying other
assets. A scanned code that asks for a CashToken (CHIP PayPro's `c`, `f` or
`n`) is refused, since plain BCH paid for it would be lost.

**CashTokens.** A wallet's fungible CashTokens, named by their category, are
read from the outputs at its addresses, each in its own transaction's bytes. An
output that also holds an NFT is not counted and never spent, and an NFT is not
listed. An output states no divisibility: a category's decimal places are read
from the registry its issuer publishes (BCMR), through Paytaca's indexer of
those registries, and a category with none, or whose registry gives it
different places at different times, cannot be added to the token list. A send
is paid only to a token-aware address, since another wallet would destroy the
tokens with the first coin it spends. It spends the outputs holding the
category, the most first, until they cover the amount, and the fee and what the
outputs need from the coin; it pays the amount to the recipient and the rest
back to the wallet, each in the least output the network relays with it.
Consensus takes a transaction that pays out fewer tokens than it spends, which
destroys the difference, so core refuses any whose tokens do not come out
equal, category by category, when it builds, signs and reviews one. A send
carries no memo, coin choice or further recipient.

**Replay.** Bitcoin Cash, BSV and eCash were one chain to block 556,766, and
Bitcoin Cash and eCash to block 661,647. A Bitcoin Cash wallet's send is valid
on Bitcoin Cash alone, whatever coins it spends: neither of the others has the
`SIGHASH_UTXOS` hash type it is signed with. A BSV or eCash send and a Bitcoin
Cash multisig spend are signed `SIGHASH_ALL|FORKID`, which all three check with
fork id 0 and the same preimage, so one spending only coins confirmed before a
split is valid on the other side too, where anyone can send it and it pays the
same recipient the coins the same keys still hold there. The review of such a
send names the other networks, and so does a multisig session's, by the blocks
this device's indexer names the coins in when the session is built and when a
cosigner's copy is opened; a copy is not opened where that read fails. A
network is left out only where a second server, if there is one, puts the
newest coin past the split too; where the servers do not agree on it, the
review names every other network. BSV takes no transaction with a P2SH output,
so a payment to one, or a multisig spend whose change returns to the account,
is not valid there. One input that exists on this network alone, as a coin
mined here since does, makes the transaction valid here alone. A coin paid
since from nothing but older ones can still be replayed once the payment that
made it has been, which no review says: it takes the coin's whole ancestry to
tell. A wallet whose keys held nothing before the splits has no such coin of
its own. A transaction on Bitcoin or Bitcoin Gold (fork id 79) is not valid on
any of the three, nor theirs on it.

**Multisig.** A `sh(sortedmulti(k, …))` descriptor, up to 15 keys; a spend is a
BCHN PSBT (`SIGHASH_ALL|FORKID`: Bitcoin Cash Node completes no PSBT signed
with `SIGHASH_UTXOS`). A session is submitted, as a single key's send is,
through a built-in endpoint or a custom one that serves Bitcoin Cash's own
block at 661,648, where eCash split from it: the two share Bitcoin's genesis
block. A session pays a CashToken by the same rules as a single key's send: each
signature commits the token of the output it spends, the PSBT carries it in the
spent output under input key 0, and a review names every token spent, paid and
returned, refusing an NFT. Schnorr multisig signatures are not offered.

### BSV

**Keys.** `m/44'/236'/{account}'/0/0`.

**Addresses.** Base58 P2PKH. A P2SH address is refused: since Genesis, BSV's
consensus refuses a transaction with a P2SH output.

**Sends.** P2PKH under BIP-143 with `SIGHASH_FORKID` at fork id 0, which
[Bitcoin Cash](#bitcoin-cash) and eCash share. WhatsOnChain's unspent outputs are read page by page to the last, leaving out
outputs it marks spent in the mempool; an address with more than 10,000 is
refused.

### Bitcoin Gold

**Keys.** `m/44'/156'/{account}'/0/0`.

**Addresses.** An account is P2PKH; a recipient may also be `btg1` SegWit of
version 0. A Taproot one is refused: its deployment there timed out, so anyone
could take what is paid to it.

**Sends.** P2PKH under BIP-143 with `SIGHASH_FORKID` at fork id 79.

### Dogecoin

**Keys.** `m/44'/3'/{account}'/0/0`.

**Addresses.** Base58 P2PKH and P2SH.

**Sends.** P2PKH under the legacy signature hash. Dogecoin Core's dust limit is
0.01 DOGE: below it an output pays that much again in fee, and below a tenth of
it an output is not relayed. An output below 0.01 DOGE, where Doginals sit
(0.001 DOGE), is not spent, since no indexer read here lists them; one in a
larger output is not recognised. The balance counts these outputs, and the
coins page says each may carry an inscription.

**Multisig.** A `sh(sortedmulti(k, …))` descriptor, up to 15 keys; a spend is
Dogecoin Core's partially signed transaction (legacy digest). A Dogecoin
transaction carries no amounts, so a session read from elsewhere must spend the
account's unspent outputs.

### Dash

**Keys.** `m/44'/5'/{account}'/0/0`.

**Addresses.** Base58 P2PKH and P2SH.

**Sends.** P2PKH under the legacy signature hash.

### Peercoin

**Keys.** Legacy `m/44'/6'/{account}'/0/0` (default), nested SegWit
`m/49'/6'/…`, native SegWit `m/84'/6'/…` and Taproot `m/86'/6'/…`; the test
network the same at coin type 1.

**Addresses.** `P…`, `p…`, and `pc1` (`tpc1` on testnet) SegWit of version 0
or 1.

**Messages.** Signed with `signmessage` from a P2PKH address; a SegWit or
Taproot address signs none.

**Sends.** PPC has six decimal places. An ordinary version-3 transfer keeps the
actual P2PK, P2PKH, SegWit or Taproot script of each output it spends and
derives each signing key from its owned source. A transfer spends confirmed
outputs only; miner and coinstake rewards count in the balance but are not
spent until 500 confirmations (60 on testnet). Recipient and change outputs
follow Peercoin Core's 0.01 PPC wallet minimum; smaller change joins the fee.
The fee reserves the full serialized size, witness bytes included. A send
chooses the largest inputs it needs; the most-sendable amount uses a
deterministic set within the single-transaction money bound and a 100 kB
serialized-size limit. A Blockbook's coin name, precision and backend chain
must match before reads or submission.

**Not offered.** Minting, which needs an online node.

### Qtum

**Keys.** Legacy `m/44'/88'/{account}'/0/0` (default), native SegWit
`m/84'/88'/…` and nested SegWit `m/49'/88'/…`.

**Addresses.** `Q…`, `M…` and version-0 `qc` SegWit; a recipient may also be a
Taproot one (`qc1p…`), which Qtum has enforced since block 2,080,512.

**Sends.** Its Blockbook estimates no fee, so a send pays Qtum Core's minimum
relay rate. A staking reward is spent after 2,000 confirmations; pay-to-pubkey
coinstake outputs are not spent.

**Not offered.** QRC-20 tokens and multisig.

### Fractal Bitcoin

**Keys.** Bitcoin's four profiles at coin type 0, native SegWit the default.

**Addresses.** Bitcoin's, Taproot included. A Bitcoin indexer configured for
Fractal hands a Fractal send no inputs.

**Sends.** Only the outputs UniSat lists as available, in a block it has
indexed, are spent, so none carrying an inscription or a rune is.

**Inscriptions, runes and BRC-20.** Inscriptions are listed and sent as NFTs,
runes and BRC-20 tokens listed and sent, as on [Bitcoin](#bitcoin).

**Not offered.** Multisig, and Bitcoin's coin choice, memo, fee bumps and
silent payments.

### eCash

**Keys.** `m/44'/1899'/{account}'/0/0` (default) and the older
`m/44'/899'/{account}'/0/0`.

**Addresses.** CashAddr under `ecash:` alone; a legacy or `bitcoincash:` address
is refused. An `ecash:` code with a `token_id`, an `op_return_raw` or
`empp_raw`, or a further `addr` is refused.

**Sends.** [Bitcoin Cash](#bitcoin-cash)'s digest at fork id 0. A coinbase output is spent after
100 confirmations. An output carrying an eToken is never spent, which would
burn the token; a send takes two servers' lists for which do, and passes over
any either names. Its XEC is not in the balance; the coins page lists it as
carrying other assets.

**Not offered.** eTokens and multisig.

### DigiByte

**Keys.** Bitcoin's four profiles at coin type 20, native SegWit the
default.

**Addresses.** `D…`, `S…` and the older `3…`, and `dgb` SegWit and Taproot.

**Not offered.** Multisig.

### Zcash

**Keys.** `m/44'/133'/{account}'/0/0`, coin type 1 on testnet: a phrase
wallet's transparent address.

**Watch-only.** A unified full viewing key (ZIP-316, `uview1…`, `uviewtest1…`
on testnet) watches its account: the wallet's address and account key are the
transparent part's, and its shielded account is made view-only from the key
at the first sync. The key must hold transparent, Sapling and Orchard parts
and belong to the wallet's network, and takes no address beside it. A phrase
wallet exports its account's key behind its password, and a watched wallet the
key it was given. The phrase added to a watched wallet makes its shielded
account again from the seed, from the same restore height unless one is
given.

**Restore height.** A Zcash wallet restored from a phrase or watched by its
viewing key has one, where its scan for shielded funds starts: typed, near now
for a created wallet (a recent block of each network and librustzcash's target
spacing, 75 seconds and 25 from NU7, less a week), or Sapling's activation, the
first block a ZIP-32 key could receive at. A typed height below Sapling's
activation is refused, and so is one past the lightwalletd server's tip at the
first sync. A created wallet's estimate is held at the first sync to 100 blocks
below that tip (librustzcash's margin for a new wallet), never below Sapling's
activation, so a device clock ahead of the network does not keep its shielded
account from being made; from then on the scan starts at, and the status
reports, the birthday the account was made at. Its transparent outputs are
asked for from the chain's start, so one paid before that birthday is still
found and shielded.

**Transparent sends.** Spend every address the scan found, and go through a
Blockbook, the one indexer that names the consensus branch: the genesis, the
tip and the next block's branch are checked at build and again at signing, and
a tip under an upgrade that has not begun by the device's clock is refused. A
transparent send expires when librustzcash would have a shielded one expire,
its branch's default delta past the next block (120 blocks under NU7), and
before a later upgrade activates. A send spends the coins chosen, or else the
largest it needs, and pays further recipients after the first; its fee is
ZIP-317's for the inputs and outputs it has, so it takes no fee rate. The quote
is for the coins and recipients chosen. A TEX address (ZIP-320) takes only
transparent funds, so the transparent send pays it, the P2PKH script of its key
hash; the transparent send refuses a Sapling or unified address. One no status
read finds is closed as failed, as expired, once a verified Blockbook's tip is
1,000 blocks past its expiry height, that indexer holds no such transaction and
lists one of its inputs unspent in a block.

**Payment codes.** A `zcash:` code is ZIP-321, read and written by
librustzcash's `zip321`: a text memo in base64url, and further payments
(`address.1`, `amount.1`, `memo.1`) after the first, each of which needs an
amount. A code with a memo that is not text is refused, as is a bare address
followed by parameters.

**Test network.** Its shielded funds read the built-in lightwalletds; its
transparent funds need a configured Blockbook.

#### Zcash shielded funds

A Zcash wallet restored from its phrase holds a shielded account: the ZIP-32
account its standard path names (`m/44'/133'/account'/0/0`, coin type 1 on
testnet), so its transparent receiver at index 0 is the wallet's address. A
wallet watched by its viewing key holds that key's account, which scans and
shows what it holds and spends nothing. A wallet added from a private key,
watched by addresses or an account key, or derived along a custom path has
none. A phrase wallet's first shielded sync needs the seed, so the wallet's
password; later batches do not. The account receives at a unified address with Orchard and Sapling
receivers and no transparent one, so the wallet's public address is not tied to
it. librustzcash (`zcash_client_backend`, `zcash_client_sqlite`) does the
protocol work over a wallet database of the account's own beside Spectra's,
holding viewing keys, notes and note commitment trees and never a spending key;
it is deleted with the wallet. That database is not encrypted: whoever reads
the file learns the account's full viewing key, and with it every address,
payment and memo of the account, past and future, but can spend nothing. What
guards it is where it lies: the app's own storage, which no device backup
copies, or the CLI's data directory, which only its owner reads.

| What | How |
| --- | --- |
| Scan | Compact blocks from a lightwalletd server, from the restore height, a bounded batch per call; each batch is kept, so a cancelled scan resumes |
| Trees | The server's tree state at the restore height, and the completed subtree roots of the Sapling, Orchard and Ironwood trees |
| Memos and spends | Each transaction the scan finds, read whole and decrypted on the device |
| Balance | Spendable and pending shielded ZEC, added to the wallet's ZEC holding; transparent ZEC the account can shield |
| History | Received into the shielded pools, sent out of them, and shielded, one row each; a received or sent row shows the text memo its payment carries (ZIP-302), never a binary or empty one. A TEX payment's hop to the account's own ephemeral address is no row of its own |
| Fees | ZIP-317, as librustzcash's proposal chooses inputs and change |
| Signing | Proofs on the device: Orchard needs no parameters; a Sapling spend or output needs the published Sapling parameters, downloaded once from `download.z.cash` and used only when each file matches its pinned BLAKE2b-512 hash |
| Broadcast | The network's lightwalletd servers |

Shielding moves every transparent output of the wallet into its own shielded
pool, paying no one, from the addresses librustzcash's own gap window tracks;
it is refused below 10,000 zatoshis. A shielded payment pays one or more
unified, Sapling, transparent or TEX addresses, each with a memo of up to 512
bytes for a shielded recipient, in one transaction, or in ZIP-320's two when
one is a TEX address: the first leaves the TEX payments and the second's fee at
a one-time ephemeral transparent address of the account, and the second spends
that alone to pay them. The review lists the first transaction's recipients in
the order given, then the TEX recipients. Both are reviewed and signed as one
send, which the review warns of with the value left at that address. The second
is broadcast only once the server has accepted the first, and a retry skips a
first the server already has. If the second is never mined, the value waits at
the ephemeral address until the second has expired and the wallet's check of
that address, which comes about once a day, sees it still unspent; shielding
then moves it back first, alone, before the wallet's other transparent funds. A
shielded send no status read finds is closed as failed, as expired, once two
lightwalletd servers' tips are 1,000 blocks past its expiry height, each knows
no such transaction and none of the 240 blocks up to that height lists it; for
a TEX payment, once the first is in none, or the one-time address shows the
first and not the second up to that height. Since NU6.3, shielded value and
payments to an Orchard receiver land in the Ironwood pool. A payment to a
transparent address spends the Sapling pool first when it covers the amount, as
librustzcash prefers. The proposal is what is reviewed: its encoding and what
it pays, its memo and fee are bound into the review digest, and signing decodes
it against the database again and refuses it if anything changed. Before
signing, the server's consensus branch, its tip block's, must be the one
librustzcash gives for that block, and a server whose tip is under an upgrade
that has not begun by the device's clock is not read at all; a network past the
upgrades this build knows, NU7 the last, scans but does not sign. Every
Zcash address form is a
valid address on its network for the address book and the send screen. A
restored wallet recovers a payment it sent from the chain with its outgoing
viewing key, which gives the receiver the payment reached, not the whole
unified address it was sent to.

A sync, a signing or a broadcast reads one server that has said, before
anything else is asked, it is on the wallet's network, with Sapling's
activation where the network has it; a server on another network is passed
over for the next and never read. What a server answers for an id or a height
must be that id's or that height's: a transaction whose bytes do not hash to
the id asked for (ZIP-244 from V5, SHA-256d of its bytes before) or that
carries bytes after its end, a tree state of another block, a range of blocks
that is not one chain, and a range whose first block is not the child of the
tree state it scans from are refused, and nothing of them is stored. The
heights, subtree roots and transparent outputs a server reports are otherwise
its word. lightwalletd learns the restore height, which transactions the
wallet reads whole, every transparent address of librustzcash's gap window,
asked about together, and which transactions' status is polled. An ephemeral
address is asked about alone, over a connection of its own, at the random
time librustzcash sets for it about once a day: one at most in a sync, and
only once the scan has caught up, so a server is not shown the ephemeral
addresses together or beside the wallet's others. It still sees where each
request comes from, unless Tor carries it. Every gRPC
connection goes through the same Tor kill switch, SOCKS5 proxy and
loopback-only guard as HTTP. [Dated read-only checks](../audits/endpoints/services.json)
of the built-in servers record their network, branch, trees and subtree roots,
and [a later one](../audits/networks/evidence.json) their branch under NU7 and
the blocks a created wallet's restore height is estimated from.

### Decred

**Keys.** `m/44'/42'/{account}'/0/0`, coin type 1 on testnet.

**Addresses.** A send pays the script its recipient names on the wallet's own
network: a secp256k1 pubkey hash (`Ds…`, `Ts…`) or a script hash (`Dc…`,
`Tc…`). Decred's pay-to-pubkey (`Dk…`), Ed25519 (`De…`) and Schnorr (`DS…`)
pubkey-hash addresses, and every address of the other network, are refused
before an input is read.

### Kaspa

**Keys.** `m/44'/111111'/{account}'/0/0`, on mainnet and testnet.

**Addresses.** A wallet's address is a Schnorr P2PK one (version 0). A
recipient may be a Schnorr P2PK, an ECDSA P2PK (version 1) or a P2SH (version
8) address of the wallet's own network.

**Sends.** Kaspa's version-0 transaction of Schnorr P2PK inputs. A coinbase
output is not spent, since the indexer does not say when it matures. A spend
keeps within the 100,000-gram standard limit on its KIP-9 storage mass, which
charges an output small beside the coins it spends: selection takes more coins
while the mass is over the limit, and a send no selection fits, such as less
than a tenth of a kaspa from a large coin, is refused. The fee is the
100 sompi a gram rusty-kaspa relays at, of its compute mass, counted over its
estimated serialized size (94 bytes, 118 an input, and 18 and its script an
output).

**Amounts.** A Kaspa server serves a transaction's fields, not its bytes, and
leaves out its lock time and its inputs' sequences. The fields prove the
amounts a coin's transaction paid where they hash to its id with a lock time of
0 and the sequences wallets write (0, 1, the highest, or each input's place). A
coin no server's answer proves is not spent beside another: a send leaves it
out where the others suffice, else spends the largest that pays for the send by
itself, as the signature of a transaction's only input commits all it spends.
A send neither pays is refused with the most that one transaction can send.

**Messages.** Signed from a Schnorr address with BIP-340 over a keyed Blake2b
hash.

## Monero

**Phrases.** Monero reads its 25-word seed in all thirteen Monero wordlists and
the 16-word Polyseed in all ten of its lists; it does not read BIP-39, which
none of its wallets restore. It creates the 25-word seed, which every Monero
wallet restores, or on request an English Polyseed with no features, which
records its birthday but Monero's own CLI and GUI do not read. An encrypted
Polyseed is refused, because Monero imports take no passphrase. Keys derive
without a path, and a path is refused.

**Keys.** A private spend key, 64 hex digits, restores a wallet as
`--generate-from-spend-key` does: the view key is the reduced hash of the spend
key, as wallet2 derives it for every seed. A key at or past the group order,
which wallet2 would reduce first, and the zero key are refused. It takes a
restore height as a phrase does, and upgrades the view-only wallet of its
address in place. A wallet's export is its spend key and its view key, whether
it came from a phrase or a key.

**Restore height.** Fixed at import: typed, from a Polyseed's birthday, for a
created wallet the newest checkpoint this build ships at or before now
(`core/data/monero-checkpoints.json`, monthly heights read off two public
daemons), or the start of the chain. A typed height more than 30 days of
blocks past the estimated tip is refused, and so is a scan from a height above
the chain.

**Daemons.** A daemon must report itself synchronized and on hard fork 16, or
scanning and sending are refused. Mainnet and Stagenet scan locally against
built-in daemons, mainnet's three and Stagenet's two, over HTTPS. What one
daemon states of the chain is believed once a second server's daemon, built in
or added, states the same, or where the network has only the one. A scan reads
up to 500 blocks from one daemon and keeps what they hold only where two state
the hash of the last of them, which commits to every block before it, and the
number of RingCT outputs through it, which numbers the wallet's own. The chain
is as long as two daemons hold it, and a wallet scans again from its restore
height only where two state another block at the height it had reached. Where
daemons disagree, or only one of several answers, the sync is refused and the
wallet stays as the last agreed scan left it. A daemon that fails, or that the
others contradict, gives way to the next. A daemon's fee rate above 240,000,000
piconero per unit of weight, or one that rounds fees to more than the network's
10,000 piconero, is refused.

One daemon alone can still withhold transactions from the pool it gives, or
invent some, which shows or hides pending rows and holds the outputs they spend
until the next sync, and can name any fee rate up to the bound above, which the
review shows. Where only two servers answer, one of them can hold back the
newest blocks or have every sync refused. The daemon a send's decoys come from,
and the one they are checked against, see the outputs each ring is drawn from,
without being told which one is spent.

**Balances.** An output is spendable once 10 blocks deep and past any timelock
and while neither a transaction in the daemon's pool nor a send this device
signed spends it, and the balance shown is what is spendable. Of two outputs to
one one-time key, which share a key image so that only one can ever be spent,
the wallet counts one, as wallet2 does: the larger while the one it holds is
unspent, else the one it holds. The balance and history are refused until the
scan reaches the chain's tip.

**History.** Each transfer is one row: what it received less what it spent, or
what left net of change and fee, with its block. At the tip a sync also reads
the daemon's pool, and a pool transaction that pays the wallet or spends its
outputs is a pending row, dated when it was first seen, until it is mined. The
chain names no counterparty; a send's row keeps the recipient Spectra recorded.

**Sends.** Up to fifteen recipients and change, in a CLSAG transaction with
Bulletproofs+ and rings of 16. Each recipient is a standard address, subaddress
or integrated address of the wallet's network whose checksum holds, at most one
of them integrated; a featured address is refused. The fee priority is Slow,
Normal (the default), Fast or Fastest: the daemon's rate for wallet2's
`unimportant`, `normal`, `elevated` and `priority`. A send spends from one
account, the one with the most unlocked funds (the lowest of equals), its
outputs largest first, leaving out outputs a signed send already uses, and
returns change to that account's address 0; a send no single account covers, or
one that needs more outputs than one transaction can spend under the relay
rule's size limit, is refused. The preview quotes Normal priority, and the
review is held to a quote for the priority and recipients chosen: the most it
offers is what that account's largest outputs hold, as many as one transaction
can spend, less the fee spending them can need with every ring offset as wide
as one can be, since the real ring, which fixes the exact fee, is chosen when
the transaction is built. A send that spends those outputs and would get back
no more than that bound over-reserved pays the remainder to its first recipient
instead, which the review's amount shows. The decoys are drawn by wallet2's
distribution from one daemon's count of outputs, and the build is refused
unless a second states the same count at the three heights the draw is scaled
by, and the same key, commitment, block and lock for every output the draw
asked for. The review states the exact fee and what leaves the wallet. A build
is refused until the scan reaches the tip; signing scans again first and is
refused if the scan is behind or an input was spent since the review. A sent
transaction's payment proof is its key, with its additional keys where it
carries them, and each address it paid with what `check_tx_key` shows that
address received, checked against the signed bytes.

**Cancelling.** A pending send is never sped up: monerod refuses any
transaction that spends a key image one in its pool spends, whatever fee it
pays, until the first is mined or has waited three days, and a daemon that
dropped one then also refuses its bytes again. Another daemon still takes them,
so a send can be sent again. It is cancelled only once no daemon asked holds
it: two servers, or the only one there is, answer that neither their pool nor a
block spends its key images, and one that says otherwise refuses the cancel,
when it is built, signed and first submitted. The cancel spends the same
outputs, all of them, back to the wallet's primary address, at the fee the
daemon asks now at the send's priority. Each is spent in the ring the send
spent it in, as wallet2 does, so that whoever sees both transactions learns no
more of which output is spent than from one. A daemon that still passes the
send on privately does not say so, and whoever kept its bytes can submit them
again, so either of the two can be the one mined, which the review says.
Neither is failed until two daemons place the other ten blocks deep, and one
whose block was undone is pending again. Until then the same payment is not
signed a second time.

**View-only wallets.** A view-only wallet is a primary address and its private
view key, refused unless the key is the one the address's view key was made
from (a subaddress or an integrated address is refused). It scans with the view
key alone and takes no password, but no key image is known without the spend
key: its balance is what it received, and a spend made elsewhere does not lower
it (`MoneroSyncStatus.spends_known` says so), nor does it record outgoing
transfers. Importing a key image file the wallet's own software exports
(monero-wallet-cli's `export_key_images`, which encrypts it under the view key
and signs it with it) gives it what was spent: each key image whose signature
holds for one of its outputs is kept, the wallet scans again, and once every
output has its key image the balance and history are complete. A file for
another wallet, one that is not a key image file, and an import into a wallet
with its spend key are refused. Importing the wallet's phrase or spend key
upgrades it in place and scans again with the spend key.

**Offline signing.** A view-only wallet sends through a device that holds the
spend key and never connects, in wallet2's own files, so either side can be
the official wallet. In the apps the view-only wallet has Send and Key Images,
and the one with the spend key has Offline Signing; the CLI's commands are:

| Step | View-only wallet | Wallet with the spend key | Official command |
|---|---|---|---|
| Outputs out | `wallet export-outputs` | | `export_outputs`, `import_outputs` |
| Key images back | `wallet import-key-images` | `wallet export-key-images` | `export_key_images`, `import_key_images` |
| Transaction out | `send build`, `send export-unsigned` | `wallet review-unsigned` | `transfer`, `sweep_all` |
| Signature back | `send import-signed`, `send broadcast-signed` | `wallet sign-unsigned` | `sign_transfer`, `submit_transfer` |

Each file is encrypted and signed with the view key, and one of another
wallet, of another kind, changed or with bytes left over is refused.

The spending side reads no chain: it goes by the file, and signs only what the
file proves. The amounts and recipients shown add up to the outputs made and
the fee, the change returns to the account spent from, each output spent is
this wallet's, opens its commitment and stands where the ring says, and the
transaction carries nothing but its keys and one encrypted payment ID. It is
signed to the digest of the review, under the wallet's password, in the form
Spectra's own sends have: CLSAG, Bulletproofs+ and rings of 16, with no unlock
time. What the outputs in the ring's other places are, and what the network's
fee is, only the view-only side can check.

The view-only wallet takes back the signature of the send it exported and of
no other: the same outputs in the same rings, the same number of outputs and
the fee reviewed, every signature and range proof valid, and the change it
asked for back in its own account. That the rest went to the recipients
reviewed only the spending side can tell, so its review is the one to read. A
signed file is taken once, after a scan, and holds what it spends as a send
signed here does; it also names the key image of the change, so the balance
stays complete. The transaction's key, which a payment proof to
another address needs, stays with the wallet that signed.

A payment with an integrated address beside another recipient is signed by
Spectra but refused by the official wallet, which encrypts a payment ID only
for a transaction of one recipient.

**Proofs.** Spectra makes and checks wallet2's proofs, as
monero-wallet-cli's `get_tx_proof`, `get_spend_proof` and `get_reserve_proof`
and their checks do, reading the transactions from the chain's daemons; checks
read the V1 forms too, and go by the block, the rings and the spent key images
two daemons state alike. A payment proof to the wallet's own address or
subaddress (`InProofV2`) is made with the view key; one to another address
(`OutProofV2`) needs the transaction's keys, so only a transaction this device
signed makes one. Either is refused when the transaction paid that address
nothing, and its check shows what the address received, and the
transaction's confirmations or that it is in the pool. A spend proof
(`SpendProofV1`) signs each input's ring with that input's key, so it needs
the spend key and every input to be the wallet's; an input spent before RingCT
is refused. A reserve proof (`ReserveProofV2`) needs the spend key and covers
the wallet's unspent outputs: all of them, or the fewest of one account's
largest that hold an amount, as wallet2 picks them. Its check shows what the
outputs hold and what of it has since been spent, and refuses a proof that
lists an output twice, holds an invalid key image, names an output its
transaction lacks or a transaction not yet mined, or whose keys are not the
address's.

**Subaddresses.** A wallet, from its phrase or its view key, watches its
subaddresses with wallet2's default lookahead: fifty accounts past the highest
one an output arrived in, and two hundred addresses past each account's highest
used, widened while it scans — a block is scanned again when its own outputs
widen the window. What was used is kept in the encrypted scan cache, so a
restart watches the same subaddresses. The balance sums every account; a send
spends from one account and returns change to it. The receive address is
account 0's: the primary address until an output arrives there, then the first
subaddress past the highest used or handed out. The private view key is stored
at import outside the password, so a fresh subaddress needs none.

**Messages.** wallet2's `SigV2`, signed with the spend key.

## EVM networks

Ethereum, Arbitrum One, OP Mainnet, Avalanche C-Chain, Base, Ethereum Classic,
BNB Smart Chain, HyperEVM, Polygon PoS, Linea, Scroll, Mantle, Sei, Celo,
Cronos EVM, opBNB, ZKsync Era, Sonic, Berachain, Unichain, Ink, X Layer,
Plasma, Monad, World Chain, Kaia, XDC Network, Robinhood Chain, Kava EVM,
Chiliz Chain, Stable, Arc, Manta Pacific, Metis Andromeda, Flare, Katana,
MegaETH, Merlin Chain, peaq, Somnia and 0G, and their 24 test networks. The
[table below](#evm-network-differences) gives each network's differences from
what this section says.

**Keys.** `m/44'/60'/{account}'/0/0` (default) and `m/44'/60'/0'/0/{account}`,
as MetaMask numbers a phrase's accounts, whose first is the default's. An
address is the same on every EVM network; the default of Ethereum Classic and
Mordor is `m/44'/61'/{account}'/0/0`. Five networks also offer, and scan, a path
wallets derived at, `m/44'/{coin}'/0'/0/{account}`: BNB Smart Chain at coin
type 714 (Trust Wallet's Smart Chain Legacy), Sei at 118 (its
Cosmos wallets), Celo at 52752 (its SDK before 7.0), Kaia at 8217 (D'CENT) and
XDC Network at 550 (MyEtherWallet). A private key is 64 hex digits, `0x`
optional.

**Addresses.** An address written in mixed case is read with its EIP-55
checksum, wherever it is typed, scanned, resolved from ENS or kept in the
address book, and refused when the checksum fails; one written in a single case
carries none. An XDC address is also read with the `xdc` prefix its wallets
write, and stored and sent as `0x`. A payment code is EIP-681: the receive
screen writes `ethereum:<address>@<chain id>`, a scanned code pinned to another
chain id is refused, a `/transfer` code pays its `address` parameter its
`uint256` of the token, and any other function call is refused. The
`ethereum:` scheme is read on the EVM networks alone. A send to the zero
address is refused.

**Transfers.** An EIP-1559 transaction priced from `eth_feeHistory` over the
last four blocks, its block count asked for as a hex quantity, which XDC and
Somnia nodes require: the tip is the median of the four blocks'
25th-percentile rewards, the lower of the middle two (0 for a block that
sampled none), raised to the network's floor where it has one and refused
above the network's tip ceiling; the next base fee is refused above the
network's base-fee ceiling, and the max fee is twice it plus the tip. Up to
three servers are asked, and the tip and the base fee are each the middle of
three answers, the lower of two or the only one. The nonce is the highest two
servers count, or the only one that answers. A gas estimate is padded by a
fifth (7.5% on Monad and its testnet, which charge the whole gas limit); a plain 21,000-gas
transfer is not padded.
A network that takes only legacy transactions gets an EIP-155 transaction at
`eth_gasPrice`, chosen as a tip is, which fills both reviewed fee fields, with
no access list; a zero gas price, or one above the network's ceiling, is
refused. The ceiling on a suggested tip or gas price is 500 gwei, the most
go-ethereum's own oracle suggests, except where a network's history asks more:
Arc Testnet 500,000 gwei; Cronos EVM, peaq and Sei 100,000 gwei; Chiliz Chain
and Flare 50,000; 0G Galileo 20,000; XDC and Polygon PoS 10,000; Kaia, Mantle,
Berachain, Monad, Polygon Amoy, Kava EVM and Mordor 5,000; Avalanche C-Chain,
Arc, 0G and Monad Testnet 2,000
([audits/networks](../audits/networks/evm-tips.json)). The ceiling on a base
fee is ten times the highest the network's blocks have shown and at least 500
gwei: Cronos EVM 2,000,000 gwei; Monad Testnet 1,000,000; Flare 500,000;
Ethereum Sepolia 200,000; Ethereum, Avalanche C-Chain, HyperEVM, Polygon PoS
and Cronos EVM Testnet 100,000; Chiliz Chain and Polygon Amoy 50,000; Arc
Testnet, whose protocol bounds it there, 20,000; Celo, Arc and Ethereum Hoodi
5,000; Monad, peaq, 0G, Arbitrum Sepolia and OP Sepolia 2,000; Sei, Sonic and
Kaia, whose governance bounds it at 750, 1,000; every other network 500
([audits/networks](../audits/networks/evm-base-fees.json)). A rollup's data
fee is read from its oracle and added to the reviewed maximum; an oracle
method a network lacks fails the send rather than counting as zero.

**Overrides.** A send may set its nonce, fees, gas limit, calldata and access
list. Calldata or an access list needs an explicit gas limit, custom fees skip
the network's tip floor and both ceilings, and on a legacy network the two fees
must be equal and an access list is refused. A nonce set past the account's
next, the node's pending count or one past the wallet's own pending or signed
send, whichever is higher, is refused when the send is built and again when it
is signed, since the transaction would wait for the nonces before it.

**Messages.** EIP-191 `personal_sign`; EIP-712 typed data and a message of
exactly 32 bytes are refused.

**Replacing a pending send.** A pending native send that only pays its
recipient can be sped up, paying the recipient and value its signed bytes pay;
one that calls with data, creates a contract or sets an account's code
(EIP-7702) cannot. Any pending send can be cancelled by a zero-value transfer
to the wallet itself at the same nonce. The pending transaction's nonce and fees are read from its signed
bytes: those Spectra stored for it, else a node's `eth_getRawTransactionByHash`
answer, else rebuilt from its `eth_getTransactionByHash` fields. They must hash
to its hash, be signed for the network and recover to the wallet's address, so
no node's word sets them; legacy (EIP-155), EIP-2930, EIP-1559 and EIP-7702
transactions are read, and one signed without a chain id, a blob transaction
or a network's own type is not replaced. Each new fee is a fifth over the one
the pending transaction offered (a legacy or EIP-2930 transaction's gas price
for both), and never below a fresh estimate or 0.1 gwei; a replacement whose
tip, or legacy gas price, passes the network's tip ceiling, or whose max fee
passes twice the base-fee ceiling and the tip ceiling, is refused.

The wallet's sends from one address at one nonce are settled together, by the
pending poll, a history refresh and a recheck. Once a node accepts a
replacement, the send it outbids is recorded as failed, replaced by it. When
one of them is mined it is confirmed, or failed if it reverted, and every other
is failed, replaced by it. When none is and a transaction outside the wallet
used the nonce, all are failed: two servers, or the only one there is, must
count the nonce used in their `finalized` block (64 blocks below the latest
where a node refuses that tag) and hold no receipt of a success for any of
them, and no server may say otherwise. One of them is counted as sent at any
time. A send signed elsewhere is settled by the nonce its signed bytes proved
when its replacement was drafted.

**Tokens.** ERC-20, under the network's registry label where it has one (BEP-20
on BNB Smart Chain, opBNB and BNB testnet, ARC-20 on Avalanche and Fuji).
Tracked token balances, NFT transfers and approval reads need a node that
claims token balances; every built-in node does but Ethereum Classic's and
Mordor's, where a custom node is needed. On Celo, Stable, Arc, Metis and peaq
the gas coin is also an ERC-20 over the same balance (Stable's USDT0 and Arc's
USDC, 18 places as the coin, are 6 as the token), and ZKsync's indexer lists
ETH as a token at the network's base token contract. That face is the
network's coin row and never a token: discovery leaves it out of an indexer's
listing, and adding it as a custom token is refused as a duplicate. Discovery
reads a Blockscout-compatible indexer, whose whole list is one answer:
Routescan's holds up to 10,000 tokens and 0G's up to 100, and a holder of more
is refused rather than cut short. A token the listing names with a balance that cannot be read keeps the
balance it had rather than reading as none.

**Token approvals.** A wallet lists what it has let others move: its ERC-20
allowances (`Approval`), its Permit2 allowances (`Approval` and `Permit` of
Uniswap's AllowanceTransfer contract, whose address on ZKsync Era is its own),
its approvals of single ERC-721 tokens (an `Approval` naming a token id) and
its operators of whole ERC-721 and ERC-1155 collections (`ApprovalForAll`).
Each is found in the indexer's logs (up to 20 pages of 1,000 for each event,
each asked for as its `offset`) and shown as a live `allowance()` or
`isApprovedForAll()` read states it, asked once more when it fails. A Permit2
allowance names when it expires, and one that has is not shown. A single NFT's
stands while `getApproved()` names the spender and `ownerOf()` the wallet,
since a transfer clears it, and a collection that reverts has none; the 100
logged last are read. The list is marked incomplete past those bounds, where a
full page does not run oldest first, and where an approval cannot be read,
which is then not shown. 2⁹⁶−1 or more counts as unlimited. Revoking is
`approve(spender, 0)`, Permit2's `approve(token, spender, 0, 0)`, a single
NFT's `approve(0x0, tokenId)` or `setApprovalForAll(operator, false)`, refused
when the approval no longer stands; its history row is the token's or the
collection's. A network with no indexer that finds logs by their topics
refuses the list: 0G's wants a contract named, and ZKsync's answers whatever
topic was asked for.

**History.** A Blockscout-compatible indexer: native transactions, tracked
tokens' transfers and every ERC-721 and ERC-1155 transfer; ZKsync's lists no
ERC-1155 ones. A page asks for no more rows than each of the network's
indexers answers, which is 100 on 0G. A history row's fee is gas price times
gas used. A network with no built-in indexer takes a
configured one; without one, native transfers, tracked token balances and
transfers and submitted receipts still work, but history, token discovery, NFT
listing and token approvals do not. A confirmed send's actual fee adds the
receipt's `l1Fee` and, where the network has one, the operator fee read from
its oracle at the mined block; where that read fails, a block before the
network's pinned operator-fee activation counts none, and otherwise the total
is left unknown while the execution outcome stands.

### EVM network differences

Each network's departures from the rules above. The last column is its
built-in indexer: a Blockscout one also lists NFTs; Routescan gives NFT history
but no inventory, so listing NFTs there is refused; 0G's and ZKsync's own
explorers give history and token discovery, but neither an inventory nor
approvals; where there is none, history, token discovery, NFT listing and
approvals need a configured one.
Manta Pacific's gives history and token history alone: token discovery and NFT
listing there need a configured one.

| Network | Tip floor | Transactions | Rollup fee | Gas-coin ERC-20 | Built-in indexer |
|---|---|---|---|---|---|
| Ethereum, Sepolia, Hoodi | — | EIP-1559 | — | — | Blockscout |
| Arbitrum One, Arbitrum Sepolia | — | EIP-1559 | in gas | — | none |
| OP Mainnet, Base, Unichain, Ink | — | EIP-1559 | Fjord bound and operator fee (from 2025-05-09) | — | Blockscout; Base none |
| OP Sepolia, Base Sepolia, Ink Sepolia | — | EIP-1559 | Fjord bound and operator fee (from 2025-04-17) | — | Blockscout |
| World Chain | — | EIP-1559 | Fjord bound and operator fee (from 2025-11-25) | — | Blockscout |
| Celo | — | EIP-1559 | Fjord bound and operator fee (from 2025-07-09) | CELO | Blockscout |
| Celo Sepolia | — | EIP-1559 | Fjord bound | — | Blockscout |
| Manta Pacific | — | EIP-1559 | Fjord bound and operator fee | — | History only |
| MegaETH | — | EIP-1559 | Fjord bound and operator fee | — | Blockscout |
| Katana | — | EIP-1559 | Fjord bound and operator fee | — | none |
| opBNB, opBNB Testnet | 1,001 wei | EIP-1559 | Fjord bound | — | none |
| Metis Andromeda, Metis Sepolia | — | legacy | Bedrock `getL1Fee` | METIS (`0xdead…0000`) | Blockscout |
| Robinhood Chain | — | EIP-1559 | in gas (Arbitrum Orbit) | — | none |
| Ethereum Classic, Mordor | — | legacy | — | — | Blockscout |
| Kava EVM | — | legacy | — | — | none |
| Merlin Chain | — | legacy | — | — | Blockscout |
| Avalanche C-Chain, Fuji | — | EIP-1559 | — | — | Routescan |
| Mantle | — | EIP-1559 | Fjord bound at the oracle's `tokenRatio`, and operator fee | — | Routescan |
| Scroll | — | EIP-1559 | `getL1Fee` of its oracle at `0x5300…0002`, at a signed transaction's length | — | Blockscout |
| Flare, Somnia | — | EIP-1559 | — | — | Blockscout |
| ZKsync Era, ZKsync Era Testnet | — | EIP-1559 | — | ETH (`0x…800a`) | ZKsync's explorer |
| Chiliz Chain | 1 gwei | EIP-1559 | — | — | Blockscout |
| Stable, Stable Testnet | — | EIP-1559 | — | USDT0, at its own address on each | none |
| Arc | — | EIP-1559 | — | USDC | none |
| Arc Testnet | — | EIP-1559 | — | USDC | Blockscout |
| peaq, peaq Agung | — | EIP-1559 | — | PEAQ (balances precompile) | none |
| 0G | 4 gwei | EIP-1559 | — | — | 0G's explorer |
| 0G Galileo | 2,000 gwei | EIP-1559 | — | — | 0G's explorer |
| BNB testnet | 0.1 gwei | EIP-1559 | — | — | none |
| BNB Smart Chain, HyperEVM, Polygon PoS, Linea, Sei, Cronos EVM, Sonic, Berachain, X Layer, Plasma, Monad, Kaia, XDC Network | — | EIP-1559 | — | — | none |
| Polygon Amoy, HyperEVM Testnet, Linea Sepolia, Cronos EVM Testnet, Sonic Testnet, X Layer Testnet, Monad Testnet | — | EIP-1559 | — | — | none |

### ENS names

On Ethereum mainnet alone, a destination may be an ENS `.eth` name. It is
resolved on chain through the network-checked Ethereum nodes: the resolver the
ENS registry names for the name, then that resolver's `addr`. Two servers must
name the same address, or the only one configured does. Only the form ENSIP-15
normalizes an ASCII name to is resolved, capitals lowered: labels of lowercase
letters, digits, hyphens and `$` after any leading underscores, none with `--`
as its third and fourth characters. A name in another script, with emoji, or
with a character normalization maps elsewhere (an apostrophe) is refused
rather than normalized. A name served through a parent's wildcard resolver
(ENSIP-10) has no resolver of its own, and a resolver that answers off-chain
(CCIP-read, EIP-3668) fails its call: neither resolves. The review resolves
the name again and refuses the send if its address changed. An Ethereum
wallet's ENS primary name is shown only when it is in that form and resolves
back to the wallet.

### EVM NFTs

Every EVM network holds ERC-721 and ERC-1155 tokens, each one a collection's
contract and a token id, and an ERC-1155 holding a whole-number quantity of it.
None is a balance: no token id or quantity is ever scaled by decimals, and no
NFT is a holding, a price or part of the portfolio total.

| What | Source |
| --- | --- |
| The NFTs a wallet holds | A Blockscout explorer's inventory (`/api/v2/addresses/{address}/nft`), up to 20 pages of 50, marked incomplete past that |
| The standard | The contract's own ERC-165 answer |
| Ownership and quantity | `ownerOf` and ERC-1155 `balanceOf`, read live before building and again before signing |
| History | `tokennfttx` and `token1155tx`, from the network's indexer; ZKsync's serves the first alone |
| Transfer | The collection's `safeTransferFrom`, from the wallet, with no value |

A network whose only explorer is Routescan (Avalanche, Fuji and Mantle), 0G's
or ZKsync's has NFT history but no inventory, so listing a wallet's NFTs there is refused rather
than answered empty; a Blockscout endpoint added for it lists them. A transfer
is refused before anything is built when the contract reports neither standard,
reports both, or claims every interface; when the wallet does not own the
ERC-721 token or holds fewer of the ERC-1155 id than it sends; for an ERC-721
quantity other than one, a zero quantity, the wallet's own address, the zero
address or the collection's own contract. A contract recipient must accept the
token or the transfer reverts. History gives each token its own asset
(`ethereum:erc-721:0xcontract:1234`), its quantity the amount. A contract that
reports an NFT standard is never read as a fungible token: its ERC-20 metadata
read is refused, so it cannot be sent as one, and a tracked token whose
contract turns out to be a collection holding something has its balance
refused. Token images are not loaded, since a token's metadata can point at any
host. Contracts that predate ERC-165's ERC-721 interface, such as CryptoKitties
and CryptoPunks, are not NFTs here.

### Safe multisig

A Safe 1.3.0 or 1.4.1 proxy, watched as an EVM wallet, is a multisig account.
Its runtime code must be one of the four known proxies (two on ZKsync Era), it
must delegate to one of the ten official singletons (six 1.3.0, four 1.4.1) and
report that singleton's version, and its threshold must be one its owners can
meet. Its owners, threshold, nonce, modules (50 to a page, with a warning when
there are more) and guard are read from the contract, alike from two servers
or from the only one the network has; a Safe shows its modules
and guard, which can move or block funds outside the threshold. Owner wallets
sign the `SafeTx`; an EIP-712 or `eth_sign` signature from another owner is
accepted, an approved-hash or contract signature refused. An owner wallet
executes it in a send of its own, whose review states the most its gas costs;
one submitted is not executed again.

A session built here sends the coin or a token the wallet tracks, or changes
the owners; one read from another owner may call another contract. A token
payment is the token's `transfer` called by the Safe with no coin. It is
refused where the token states other decimals than the wallet's list, where the
Safe's balance does not cover it beside what sessions still to run pay of the
same token, and where the token, called from the Safe's address, reverts or
answers anything but true or nothing. `transfer` and
`transferFrom` show who is paid and how much of the token, `approve` and
`increaseAllowance` the spender and the allowance, with a warning for one of
2⁹⁶ − 1 or more, for one that adds to another and for tokens taken from another
account; coin sent along is a row of its own. Permit2's `approve`, and a
`permit` or batch `permit` the Safe itself gives, at Uniswap's own Permit2
contract, show each token, the spender, the allowance and when it ends. A
batch that delegates to one of Safe's own `MultiSend` or `MultiSendCallOnly`
contracts (1.3.0 and 1.4.1) shows each call it makes as a single one is shown;
one that is not written as the contract's ABI has it is refused.
`setApprovalForAll` granting a collection is warned of by its operator. Any
other call, or one whose arguments are not exactly the standard's, shows its
contract, coin and data in hex with a warning that it is not decoded.

A call to the Safe itself is refused unless it changes the owners or the
threshold: `enableModule`, `disableModule`, `setGuard` and
`setFallbackHandler` are refused by name, and any other data as undecoded.
One with no data, which pays the Safe or cancels a nonce, is reviewed like any
other. `addOwnerWithThreshold`, `removeOwner`, `swapOwner` and
`changeThreshold`, alone or in a batch, are run in order on the session's
owners as the contract runs them, and the review shows the owners and
threshold they leave, beside whatever else the batch pays. One the contract
would revert is refused: a wrong previous owner, an owner already there, a
threshold the owners cannot meet, or the zero address, the list's sentinel or
the Safe itself as an owner. A change built here is the fewest such calls, the
threshold within reach after each. Several go through Safe's
`MultiSendCallOnly`, of the Safe's version if the network has it with the
official code, else of the other version; with neither, the change is refused. Once a change runs, sessions
built before it are refused, which its review warns of. The execution is in
its owner's history as a change of signers.

An open session says when the Safe already used its nonce, and then
takes no signature, and when earlier transactions wait before it; where the
Safe cannot be read, it is shown without that. Any other delegate call, one
within a batch included, is refused. So is a gas refund out of the Safe: a transaction with any of `safeTxGas`, `baseGas`,
`gasPrice`, `gasToken` or `refundReceiver` set, which would pay
`refundReceiver` beyond the call its review shows.

A Safe 1.4.1 is deployed by any wallet with a key on the network, an owner or
not, through Safe's own proxy factory (`build_safe_deployment`): `Safe` on
Ethereum and `SafeL2` elsewhere, as Safe's SDK chooses, with the official
fallback handler, no module and no payment. Its address follows from the
network, the owners in their order and the threshold, so the same ones give
the same Safe and a second is refused as already deployed. The factory,
singleton and handler must have the official code, and the factory, asked
first, must answer the address core derived. All of it is checked when the
deployment is built, before it is signed and before it is broadcast. The
review warns where no owner is a wallet on this device that can sign
(`ReviewWarning::NoOwnerHere`). Once a node first takes the transaction, core
adds the Safe to the wallets as a watched one, unless one there already has its
address. No Safe is deployed on ZKsync Era, which derives addresses another way.

## Solana

**Keys.** `m/44'/501'/{account}'/0'` (default) and the older
`m/44'/501'/{account}'`. A custom SLIP-10 HMAC key may stand in for
`ed25519 seed`. A private key is also read as a base58 or Solana-CLI JSON
keypair.

**History.** Solana's JSON-RPC, native and token transfers together.

**Transfers.** SOL is paid to a wallet's address alone, read by the rule a
token's recipient is read by. A payment that would open an account at an
address with nothing at it is refused below an empty account's rent-exempt
minimum, read from the network; an existing account takes any amount. The
sender's SOL must pay the amount and the network fee (one signature, 0.000005
SOL), and what the fee leaves and what the transfer leaves must each be nothing
or at least an empty account's rent-exempt minimum: an account already below it
can only be emptied. The recipient and the sender's SOL are read before
building and again before signing. The maximum is the balance less the fee,
which empties the account, or nothing when the fee alone would leave the
account below that minimum. A stored transfer, SOL or token, signs only while
the fee its message pays (its signatures, and any compute-unit price times
limit) is within the fee its review states; the rent a token payment carries is
not counted as fee.

**Sends that never land.** A transaction keeps the last block height its
blockhash is valid at and the slot the blockhash was read at. A signed one is
expired, its reservation released and a broadcast refused, once a verified
node's finalized block is past that height: a node calling the blockhash
invalid is no proof, as one that has not reached the blockhash says so too.
A transaction no status read finds is closed as failed, as expired, once a
verified node's finalized block is 150 blocks past that height and that node's
own ledger has every block that could hold it and no such signature. Those are
the 152 blocks from the slot the blockhash was read at, and the node shows it
misses none by the height of the last, which it gives only once it has the
status of each of that block's transactions. A node whose ledger starts later
or has a gap there, as after a restart from a later snapshot, whose history
trails that block, or that keeps no transaction history, leaves it pending. No
clock is read.

**Payment codes.** A scanned Solana Pay code gives its recipient, `amount`,
`spl-token`, `memo` and every `reference`, by which the payee finds the
payment. The transfer, SOL's or a token's, names each reference as a read-only
account, in the code's order, after the memo's own instruction, as
`@solana/pay` does. Both are bound into the review digest. A `reference` that
is not a 32-byte key refuses the code, and a payment that does not fit in one
transaction (1,232 bytes) is not built.

**Memos.** Text of up to 566 bytes, in an instruction of the Memo program,
version 2. A transfer with a memo is simulated before its review; one the
network refuses is not built.

**Tokens.** SPL and Token-2022. A token transfer is one `TransferChecked` from
the owner's associated account, after an idempotent create of the recipient's.
A token's balance, and a send's maximum, is what that account holds: nothing
while it is frozen or holds a non-transferable token, and nothing another
account of the mint holds; a mint held only so is not listed among the wallet's
tokens. A token whose mint refuses every send (a pause, interest-bearing or
scaled amounts, an extension core does not know) keeps its balance, and its
quote says why it cannot be sent. When the recipient has no account for the token, the transfer opens it
with its rent-exempt minimum, read from the network for its size (165 bytes
under the Token program; under Token-2022, 170, plus 12 for a transfer fee, 5
for a transfer hook and 4 for a pause), and the review states that SOL as going
with the token, which the recipient keeps; a quote for that recipient adds it
to the network fee. The sender's SOL is read before building and again before
signing: it must pay the network fee (one signature, 0.000005 SOL) and that
rent, and what the fee leaves and what the payment leaves must each be nothing
or at least an empty account's rent-exempt minimum; an account opened or closed
since review, or a changed rent, refuses signing. The recipient is a wallet's
address, read from the network before building and again before signing: an
account the System program owns, or an address on the curve with nothing at it
yet. A token account or a mint, an account another program owns and an address
off the curve with nothing at it are refused, by the recipient check too, since
the associated account derived from one may be out of anyone's reach; a token
account is not paid directly. Token-2022 rules are read from the mint before building and again
before signing. A transfer fee is computed for the current epoch as the program
computes it (basis points of the amount, rounded up and capped) and stated with
`TransferCheckedWithFee`, so a fee changed after review fails the transfer
rather than withholding more; the review shows the fee and what the recipient
receives, and a fee that changes in an epoch about to start is refused near the
boundary. A transfer hook's extra accounts are resolved from its validation
account exactly as spl-transfer-hook-interface resolves them (literal, PDA,
instruction-data, account-data, external-program and pubkey-data entries, read-
only accounts kept read-only), the transfer is simulated, and the review names
the hook program. Refused before anything is built: a hook asking for a
signature, a missing or foreign validation account, a simulation the hook
fails, a paused or non-transferable mint, a frozen sending or receiving
account, a recipient account that requires a memo or accepts only confidential
transfers, a recipient without an account when new accounts start frozen, an
insufficient associated-account balance, SOL short of the fee and rent, or that
the fee or the payment would leave above nothing and below an empty account's
rent-exempt minimum, interest-bearing and scaled-amount mints (their displayed
amount is not the amount moved), and any mint extension but metadata and group
pointers and records, a mint close authority, a permanent delegate,
confidential transfer, fee and mint-and-burn configs, a permissioned burn, a
transfer fee, a transfer hook, a default account state and a pause that is not
on.

**Token accounts.** An empty token account can be closed for its rent, up to
twenty a transaction, which pays one signature's fee; one that holds tokens,
has another owner or close authority, holds withheld transfer fees or a
confidential balance not emptied, or has extensions that cannot be read is
refused; a frozen one is closed. Each account is read again before signing, and
one that is gone or can no longer be closed refuses the closure. The network
takes the fee, and checks what it leaves the owner, before the closed accounts'
rent comes back, so a closure is refused when it is built and again before it
is signed when the owner's SOL does not pay the fee, or when what the fee
leaves, or what the whole transaction leaves, is above nothing and below an
empty account's rent-exempt minimum.

**Staking.** Wallet-controlled stake account creation and delegation, full
deactivation, unlocked withdrawal and simulated excess-lamport withdrawal. The
staker and withdrawer authorities are checked, and a lockup is read from the
account. Positions are computed from the stake account, the Clock and
StakeHistory sysvars and the network's rent today, as the stake program does;
the reserve in the account's `Meta` is not used. The review includes the stake
account's rent. The payer's SOL is read before building and again before
signing, ahead of the simulation: it must pay the network fee and, for a stake,
the amount and the stake account's rent-exempt minimum, read from the network
for its 200 bytes; and what the fee leaves, and what the whole transaction
leaves (a withdrawal returns its amount to the payer), must each be nothing or
at least an empty account's rent-exempt minimum. Rewards compound in the stake
account; there is no separate claim. Dated mainnet simulations validate current
instruction layouts with zero signatures and no broadcast.

**Messages.** Ed25519 over the message bytes; a message that reads as a Solana
transaction is refused.

## Tron

**Keys.** `m/44'/195'/{account}'/0/0`.

**Transfers.** An ordinary send signs under the owner permission, or else an
active permission covering its contract. A TRX or TRC-20 transfer is priced
from the sender's resources and the network's parameters when it is built, and
again before signing and before broadcast. Bandwidth that staked bandwidth, or
else free bandwidth, does not pay whole is burned at `getTransactionFee` a
point. Free bandwidth pays only while the network's shared pool of it lasts,
which no node reports: a quote and a review whose bandwidth free bandwidth
alone pays for state what the transfer burns once that pool is spent, and one
that would burn more than reviewed is refused. A TRC-20 transfer whose
bandwidth free bandwidth alone pays for must hold that bandwidth at
`getTransactionFee` as well as what it burns, since once the pool is spent the
bandwidth is burned before the call runs and a balance then short of the energy
lands a call that runs out of it; the refusal names the two apart. A TRX
transfer needs no such reserve, as the network drops one its balance then
cannot pay, unsent, and its review says so. A TRX transfer to an
account not yet on the network burns `getCreateNewAccountFeeInSystemContract`
and, unless staked bandwidth pays for the creation, `getCreateAccountFee`. A
TRC-20 transfer's energy is a node's constant call of that transfer to that
recipient; energy that staked energy does not cover is burned at
`getEnergyFee`. Where the network's next maintenance is due before the transfer
expires, or within a minute of its quote, the call is priced at the most that
maintenance can raise its dynamic energy to: `getDynamicEnergyIncreaseFactor`
more, up to `getDynamicEnergyMaxFactor`. A TRC-20 transfer is signed with a
100 TRX `fee_limit` and is
refused when its call fails or needs energy worth more than that. The sender is
priced as paying all of the energy: a contract's deployer shares it only from
its staked energy left when the transfer lands. A transfer whose TRX does not
pay its amount and burn is refused, and its review states the burn. A quote
prices the recipient entered; with none, the costlier one: a TRX maximum that
an account not yet on the network can receive, a TRC-20 transfer to an address
holding none of the token, and a TRC-10 transfer that activates its recipient.
A TRC-10 transfer's fee budget is its bandwidth burned at `getTransactionFee`,
or both activation fees for a recipient not yet on the network, and one to a
contract is refused where the network forbids it. A wallet's network account
shows its bandwidth and energy with their burn prices, and what a TRC-20
transfer usually burns: 64,285 energy at `getEnergyFee`.

**Tokens.** TRC-10 asset IDs and TRC-20 contracts. TRC-20 holdings are read
from TronGrid's `trc20/balance`, 200 at a time to the last page; more than
10,000, or a balance that does not parse, is refused. A TRC-10 token is a
canonical numeric asset ID, whose on-chain precision and balance are validated
before a token transfer is created or signed. `TransferAssetContract` bytes and
signatures match independent TronWeb fixtures; mainnet and Nile keep distinct
network identity. Legacy BTTOLD (TRC-10 ID `1002000`) is separate from the
redenominated TRC-20 BTT; it does not inherit BTT's market quote or conflate
their 1:1000 denomination.

**Multisig.** An account's owner and active permissions, with their weighted
keys, are read from the network; wallets holding the keys sign, and the
transaction names its permission (`Permission_id`). A session pays TRX, or a
TRC-10 or TRC-20 token that the wallet's token list names, built in or added,
under a permission that covers its contract, or changes the signers of one
permission. One paying any other contract or asset is refused when built or
read in and again before every signature and the broadcast. A token's amount is
scaled by the list's decimals, which must be the ones the network states when
the session is built. A transaction read from another signer must be one
permission change as described below, or one transfer as an ordinary send
writes it: one contract, no memo, provider or other field,
a TRC-20 call of `transfer(address,uint256)` alone with nothing sent beside it,
and an expiration within a day of its timestamp. A TRC-20 transfer read so is
refused when its `fee_limit` is above the 100 TRX an ordinary token transfer is
signed with, as TronWeb's default of 150 TRX is. A review shows a token's amount in
its own unit with its symbol, both from the token list, beside its contract or
asset ID. A session is priced when it is built
or read in and before every signature with a signature from each key of its
permission, and before broadcast with the signatures it carries: the signed
transaction's bandwidth, each signature adding 67 points; `getMultiSignFee`
once it carries more than one signature; a new TRX recipient's activation fees;
a TRC-20 transfer's constant call, refused when it fails or needs energy worth
more than its `fee_limit`; a TRC-10 transfer's token balance and fee budget.
One whose burn now the account's TRX does not cover is refused. The review
states the most it can cost while the network's prices hold: its bandwidth at
full price whatever staked or free bandwidth pays now, a new recipient's
creation and activation fees, and for a TRC-20 transfer its whole `fee_limit`
in place of the energy. A session that would cost more than that, which only a
raised network price or fee makes it, is neither signed nor broadcast. An
ordinary send is refused before signing when no permission the wallet's key
meets alone covers the contract.

A change of signers is an `AccountPermissionUpdateContract`, which writes every
permission of the account anew: the one changed with its new keys and
threshold, the others, a super representative's witness permission among them,
as the network holds them. A permission takes 1 to 5 keys, the account's own
address among them if named. A session built here is signed under the owner
permission, so an account of a single key sets up multisig with its own
wallet's signature. The review is read from the bytes and shows each permission
before and after. It warns where the account's own key no longer meets a
permission alone, where another permission still lets fewer signers move the
funds than the changed one needs, and where an active permission's signers can
themselves change permissions. An update that leaves out the owner permission,
gives a witness permission to an account that is no super representative or
takes one's away, adds or removes a permission, renames one, changes what one
covers, or carries any other field is refused, as is one built when the
account's permissions were others. It costs the network's update fee
(`getUpdateAccountPermissionFee`) and its bandwidth, and `getMultiSignFee` once
more than one key signs; the review states the sum with bandwidth at full
price, and an account that does not hold it is refused.

**Sends that never land.** A transaction no status read finds is closed as
failed, as expired, once its expiration is a minute behind the device's clock
and a verified node's newest solidified block, and that node, whose receipts
hold the first transaction of the lowest and of the highest block that is not
empty among those that could hold the send, holds the send in neither its
receipts nor its transactions. Those blocks are the ones above the block the
send references, as many as there are three-second slots from it to the
expiration; where every one is empty, no receipt is asked for. A node without
that history leaves it pending, as do 100 empty blocks in a row; one that finds
the send gives its outcome.

**History.** TronGrid: TRX, TRC-10 and TRC-20 transfers.

**Messages.** TIP-191 (`signMessageV2`).

## XRP Ledger

**Keys.** `m/44'/144'/{account}'/0/0`.

**Accounts.** An account exists only once it holds the network's reserve,
which the receive screen reads from the network while a wallet is empty.
Destinations are classic `r…` accounts; X-addresses, which carry the tag in
the address, are not accepted. An account keeps its reserve (the base reserve
and an owner reserve per object it owns, read from the validated ledger): the
send screen's spendable balance and maximum leave it out, and an XRP payment
whose amount and fee reach into it is refused before building and again before
signing. An XRP payment to an account that does not exist creates it, and is
refused, from a signer-list account too, unless it delivers at least the base
reserve. Under the Sponsor amendment (XLS-68, not enabled on mainnet) the
reserve is counted as rippled counts it: with a base and an owner reserve for
each account and object the account sponsors, and without those another account
sponsors for it.

**Fees.** A transaction pays the open ledger fee a node reports. One above
2 XRP, the ceiling xrpl.js signs under by default, is refused.

**Expiry.** A payment, trust line change or account deletion is signed with a
`LastLedgerSequence` twenty ledgers past the open one, about a minute, as
xrpl.js sets it. Once the network has validated that ledger the signed
transaction is not sent again. A `submit` answer of `tesSUCCESS` or `terQUEUED`
records only that a node took the transaction; the send stays pending until it
is in a validated ledger. One no status read finds is closed as failed, as
expired, once the device's clock is past the earliest its window can end (1.95
seconds a ledger, rippled's least consensus round, from when it was built: 39
seconds for 20 ledgers) and one verified node, answering for a validated ledger
at or past its last ledger, holds the sender's sequence there at the
transaction's, unused, and does not find the transaction. A sequence past it,
or no sender in that ledger, leaves it pending; one found in a validated ledger
takes the outcome it had there.

**Destination tags.** A payment or account deletion carries a destination tag.
A destination that sets `lsfRequireDestTag` is refused without one, read from a
verified node at build and again before signing. A scanned code's `dt` or `tag`
comes with its address.

**Closing an account.** `AccountDelete` sends everything the account holds,
less the fee of one owner reserve, to another existing account. Refused before
building and again before signing: any object the ledger does not delete with
an account, as a verified node's `account_objects` lists them with
`deletion_blockers_only` over every page at one validated ledger, the refusal
naming each kind present by its `LedgerEntryType` (`RippleState`, `Escrow`,
`PayChannel`, `Check`, `NFTokenPage`, `AMM`, `MPToken` and the others
rippled marks); more than 1,000 owned objects; reserves sponsored for other
accounts; a sequence (or minted-NFT sequence) within 256 ledgers of the current
one; and a destination that does not exist, requires a tag the deletion lacks,
takes only payments it has authorized, or is not the account that sponsors this
one's reserve. The ledger burns the whole fee a deletion states, so one above
2 XRP is refused, whatever owner reserve the node answers.

**Issued currencies.** A trust-line token (`CODE.rIssuer`) is identified by its
code and issuer together, so two currencies with one code are two tokens in the
list, the balances, discovery and history; a code is kept as its three
characters or 40 uppercase hex digits, and keeps its case. A value has 16
significant digits at a floating exponent, which Spectra keeps at 15 places,
rounding a balance down, and a send refuses an amount the ledger cannot hold
exactly. A node's `account_lines` list every line, every page after the first
read at the validated ledger the first was. History is the account's
successful payments, each row from the line's or the account's own change in
the transaction (an `AccountDelete` does not appear), and a row of a listed
token is named as the list names it. Opening a trust line sets the largest
limit, with no rippling through the wallet, and locks a reserve, which the
ledger waives while the account keeps under two; it is refused when the issuer
disallows incoming trust lines. Removing an empty one frees the reserve, and is
refused while the issuer extends a limit of its own on the line. A payment is
refused before building when the sender or recipient has no line, the issuer
has not authorized it or has frozen it, the recipient's line has no room, the
recipient does not exist or does not accept the sender's deposits, the issuer
lets its currency ripple on neither line, or the balance is short. An issuer's
transfer rate is paid with `SendMax` (the amount times the rate, rounded up),
reviewed as the asset's transfer terms and read again before signing; paying
the issuer back takes none. A wallet that is an asset's issuer does not send
it.

**Multisig.** A signer list (signers, weights, quorum) is read from the
network; signer accounts' master keys sign, and the transaction is multi-signed
with a `LastLedgerSequence`. A session pays XRP or an issued currency the
wallet tracks, or changes the signer list. A payment of an issued currency is
held to what a single-key one is, and its review names the most that leaves the
account where the issuer takes a transfer fee. A session's fee is the open ledger fee once for the
transaction and once for each entry on the list, since every listed signer may
sign and the fee is fixed before the first signature; a total above 2 XRP, a
single payment's ceiling, is refused. A session, and a blob imported from
another signer, is refused when it is built or imported and again before each
signature and the submission when its fee passes that ceiling, its payment
would not create its destination or lacks a tag the destination requires, or
the account's balance above its reserve, from one read of the validated ledger,
does not cover the amount and fee. A submitted one no status read finds is
closed as a send is. An ordinary send is refused before signing when the master
key is disabled.

A change of signers is a `SignerListSet`: a list of 1 to 32 other accounts with
weights and a quorum they meet, or none, which removes the list. The present
list signs it; where there is none, the account's own master key does, for the
open ledger fee once. The account must hold its reserve, an owner reserve more
for a first list, and the fee. The review shows the list before and after, and
warns that the master key, where it is enabled, and a regular key still sign
for the account alone. A list naming the account itself, removing a list that
does not exist, and removing one from an account whose master key is disabled
and that has no regular key are refused, as is a change on an account that only
its regular key signs for. A session is refused once the account's list, or for
a change its master or regular key, is no longer what it was built under.

## Stellar

**Keys.** SLIP-10 `m/44'/148'/{account}'`; a custom SLIP-10 HMAC key may
stand in for `ed25519 seed`. A private key is also read as an `S…` secret
seed.

**Accounts.** An account exists only once it holds the network's reserve, which
the receive screen reads from the network while a wallet is empty. Destinations
are `G…` accounts; muxed `M…` accounts, which carry the memo in the address,
are not accepted. An account keeps its minimum balance, and what its open
offers sell is not available: the send screen's spendable balance and maximum
and the Account page's spendable figure leave both out, the page with a line for
each, and an XLM payment
whose amount and fee reach into them is refused before building and again
before signing, a multisig payment when its session is built or imported and
again before each signature and the submission. A payment does not create an
account (`CREATE_ACCOUNT` is not built), so one to an account that does not
exist is refused.

**Fees.** A transaction bids, per operation, the fee Horizon reports most
recent transactions were charged. A read that states none, or more than
1 XLM, is refused.

**Expiry.** A payment, trustline change or merge is signed with time bounds
that close three minutes after signing. Past them the signed transaction is not
sent again. One no status read finds is closed as failed, as expired, once its
time bounds closed a minute before both the device's clock and the close of the
last ledger a verified Horizon node has read, that node has no record of it,
and it holds the sender's account short of the transaction's sequence. An
account that is gone, or a sequence another transaction took, leaves it
pending; one the node finds takes its outcome.

**Memos.** A payment or merge carries a text memo of up to 28 bytes or an ID
memo, of XLM and credit assets alike. A destination whose SEP-29
`config.memo_required` is set is refused without one, read from a verified node
at build and again before signing. A scanned SEP-7 code is read when its
operation is `pay`; `tx` and any other are refused. It is for the public
network unless its `network_passphrase` names another, and a testnet request
writes it. An asset needs both its code and its issuer. The code's `memo`
comes with its address; a `memo_type` other than text or ID, a numeric memo
without a `memo_type`, and a `callback` refuse the code. So does an
`origin_domain`, signed or not: SEP-7 has a wallet refuse one whose `signature`
it cannot check against the key in that domain's `stellar.toml`, which Spectra
does not read.

**Closing an account.** `AccountMerge` sends everything the account holds, less
the fee, to another existing account. Refused before building and again before
signing: trustlines, offers, data entries or extra signers still held,
sponsoring another account's reserves, immutable authorization flags, a
sequence ahead of the ledger, and a destination that does not exist or requires
a memo the merge lacks.

**Credit assets.** A credit asset (`CODE:ISSUER`) is identified by its code and
issuer together, so two assets with one code are two tokens in the list, the
balances, discovery and history; the issuer is kept in capitals and the code
keeps its case. Amounts have seven places. An account's Horizon balances list
every trustline. Opening a trustline sets the largest limit and locks a
reserve; removing an empty one frees it, and is refused while open offers use
it. A payment is refused before building when the sender or recipient has no
trustline, the issuer has not authorized either to hold the asset, the
recipient's line has no room, the recipient does not exist, or the asset or
the XLM for the fee is short. A wallet that is an asset's issuer does not send
it.

**History.** Horizon's `payment` and `create_account` records; path payments
and merges are not listed.

**Multisig.** An account's signers, their weights and its low, medium and high
thresholds are read from the network; signer keys' wallets sign, and the
envelope carries every signature and time bounds. An ordinary send is refused
before signing when the wallet's key weight is below the operation's threshold.
A session pays lumens or an issued asset, or changes the signers. An asset
payment is held to what a single-key one is: an authorized trustline on both
sides, the balance its open offers leave and the room under the recipient's
limit. A change is one `SetOptions` for each signer it writes, at the high
threshold: signers are removed, then given other weights, then added. Its
threshold is the medium one, its high threshold the high one, and the low one
stays unless it would pass the medium. The account's own key counts as a
signer; left out, its weight becomes 0. Signers that are hashes or
pre-authorized transactions stay with their weights, each named in a warning,
and a change under which they alone could pay is refused. An imported envelope
is one of these as Spectra writes it, expires, and states no earliest time,
which a review would not show. A session, and an envelope imported from another
signer, is refused when it is built or imported and again before each signature
and the submission when its fee is above 1 XLM an operation (the most a send
bids for one), when a payment's destination does not exist or requires a memo
the payment lacks, when the available balance does not cover the amount and
fee, or when it does not hold a base reserve for each signer added. The
envelope submitted carries no signature beyond those that meet the threshold,
since the network refuses one it did not need.

**Messages.** SEP-53.

## Cardano

### Cardano wallets and transfers

A Cardano phrase holds the CIP-19 base address mainstream wallets restore: the
payment key at `m/1852'/1815'/{account}'/{role}/{index}` (role 0 or 1) with its
account's stake key at `m/1852'/1815'/{account}'/2/0`, signed as CIP-1852's
extended Ed25519 key; a path of any other shape names no stake key and is
refused. The wallet stores its account's public key (CIP-5 `acct_xvk`), and its
balance, tokens, history and spends cover every base address of the account
that has held funds: on the receive (role 0) and change (role 1) chains, to
twenty unused addresses past each chain's last used one, as CIP-1852 takes
BIP-44's gap. Koios lists the addresses that have named the account's stake
key; one whose payment key the account does not derive is not the wallet's,
since any address may name any stake key. Koios answers a list at most 1,000
rows at a time, and a node may answer fewer: each list is read page by page
from one node in a fixed order (outputs by transaction and index, addresses by
address) until a page comes back empty, and more than 10,000 rows are refused
rather than read short; a balance is one such list of the wallet's addresses. A
request's keys are split to fit the node's body limit, and a key left
unanswered is asked for again. An output that carries a reference script is
spent only where the others fall short, and its spend pays Conway's charge for
the script's bytes (`minFeeRefScriptCostPerByte`, a fifth more for each 25,600).
They are counted from what hashes to the script's hash, a native script's CBOR
written from the JSON Koios gives; an output whose script does not hash so, or
that takes the wallet's past the 200 KiB a transaction may spend, is counted in
the balance and held back. A page's `getUtxos` and `getBalance` leave out every
output that carries a script. Change returns to the wallet's
own address, and each address a spend draws on witnesses it with its own
payment key.

A raw key is a validated 64-byte extended key, as 128 hex digits; it, and a
watched address, holds no account key and reads its own address alone, and a
raw key keeps its enterprise address. A phrase wallet exports only its phrase:
its payment key alone imports as the enterprise address, not the base address
that holds its funds. An account key is neither watched nor exported.

A recipient is a payment address of the wallet's network. A Shelley address is
bech32, `addr1…` on mainnet and `addr_test1…` on Preprod, whose checksum
holds, whose header names the same network and whose length fits its type; a
pointer address's slot, transaction index and certificate index are read as
the ledger reads them since protocol version 9 (at most 32, 16 and 16 bits, in
no more bytes than those need, nothing after). A Byron address is plain base58
of `[#6.24(bytes .cbor [root, attributes, type]), crc32]`, read as the ledger
reads an output's: the CRC holds, the root is 28 bytes, the type is a key's
(0), a derivation path is at most 64 bytes, and its protocol magic is the
network's (none on mainnet, 1 on Preprod); a redeem address, another
attribute or anything not written canonically is refused.

A quote prices the transaction the build makes of the recipient, amount and
memo entered, with the minimum ADA a token's own output carries; with no
recipient entered it prices the longest Byron address a recipient can be,
longer than any Shelley one. Change too small to stand as an output is quoted
as fee.

A transaction no status read finds is closed as failed, as expired, once a
verified Koios node's tip is 129,600 slots (36 hours, the stability window)
past its TTL, and one of its inputs is unspent at a server that has read that
far: the output's own block has as many confirmations there as reach the tip's
height, in the answer that has no record of the transaction.

A base address's network account shows the stake address its stake credential
names (CIP-19 type 14, or 15 for a script's) with the registration, available
rewards and pool and DRep delegation Koios reports for it; an enterprise
address has none.

A transfer spends any of the wallet's outputs, those holding native assets
included, and its change returns every asset the inputs held that the transfer
does not send: outputs of the sent asset first, then ADA alone, then other
token-bearing outputs, each largest first. Every output holds the protocol's
minimum ADA for its size, the fee is the protocol's linear fee for the signed
size, both from the latest epoch's parameters, which are refused above the
ceilings Cardano's constitution sets (1,000 lovelace a byte and 10 ADA fixed
for the fee, 6,500 lovelace a byte for minimum ADA). Change too small to stand
as an output takes the next outputs in that order until it stands, and joins
the fee, which the review states whole, only when no more outputs let it stand
or standing it would cost more fee than it holds. The most-sendable amount
keeps back the minimum ADA the change holding native assets needs. A
transaction, a staking or NFT one included, is valid for 7,200 slots; before
signing it is refused once expired, when any input changed, or when it no
longer meets the protocol's limits (minimum ADA, value and transaction size,
fee). A Koios endpoint is asked its genesis network magic (764824073 on
mainnet, 1 on Preprod) before anything is sent to it.

A transfer, a native-script spend's included, may carry a CIP-20 message of up
to 256 bytes, written under metadata label 674 as lines of at most 64 bytes
split between characters, which a cosigner's copy must carry as nothing but
that; an NFT transfer and a staking transaction carry none. A send's quoted fee
and most-sendable amount allow for the longest message. Cardano has no flag
that requires a message.

### Cardano native tokens

A native token (`Cardano Native Token`) is its policy and name, written
`POLICY.NAME` in lowercase hex (the policy alone for an empty name). Its
decimals are its CIP-68 fungible-token datum's, else the token registry's, else
none. Balances and discovery sum the wallet's outputs and leave out an asset
its metadata makes an NFT, history gives each token its own row from the
wallet's net change, and a transfer of a token carries the minimum ADA its
output needs, reviewed as ADA sent with it.

### CIP-113 programmable tokens

A CIP-113 programmable token (`CIP-113`) is a native token whose policy the
network's CIP-113 registry lists, written as a native token is. It is held at
its owner's smart wallet: the deployment's `programmableLogicBase` script as
payment credential and the wallet's own payment credential, key or script, as
stake credential, the address CIP-113 recommends. Cardano and Cardano Preprod
name their deployment in `chains.toml`
([record](../audits/networks/notes.md#cip-113-deployments-2026-12-02)).
Balances, discovery and history read the smart wallet beside the wallet's
address and count a policy only where the registry holds the node NFT named by
the policy; an asset of any other policy there is left out, and so is the smart
wallet's ADA, which only a script spend moves. A node NFT that does not sit at
the registry script, or whose datum does not name its policy, fails the read. A token's terms are its registry node's: that
its issuer's script decides every transfer, whether that script reads state the
issuer keeps, and whether a third-party script can move it without the holder.
No CIP-113 transfer is built, and a send of one is refused: each mainnet
token's transfer logic is a script of its own whose redeemer is not published.

### Cardano NFTs

Cardano and its test networks hold CIP-25 and CIP-68 NFTs. An NFT is a native
asset its Koios `asset_info` metadata makes one: a CIP-68 NFT by its name's
CIP-67 label 222, named by its reference datum's `name`; else a CIP-25 NFT, of
which exactly one is in circulation (Koios's total supply) and which its
minting transaction describes under label 721, keyed by its policy and by its name as text or hex. Its contract is
the policy id and its token id the asset name, in hex. The wallet lists those
its account's addresses hold, apart from its tokens; none is a balance, a
price or part of the portfolio total. A transfer is a native-asset transfer of
that asset alone to the recipient, carrying the minimum ADA its output needs,
reviewed as ADA sent with it; it is refused for an asset the metadata does not
make an NFT, the wallet's own address, or more than the account holds. History
gives an NFT its own row as it does a native token. CIP-68's other labels are
not NFTs: 333 is a fungible token, and 100 the reference NFT a script holds.

### Cardano multisig

A native-script address is a multisig account: its policy is cardano-cli's
native-script JSON (`sig`, `all`, `any`, `atLeast`, `after`, `before`), and its
address is an enterprise script address, with no stake credential. Phrase
wallets sign with their CIP-1854 keys (`m/1854'/1815'/0'/0/i`), a cosigner's
key found among its phrase's first twenty; the transaction carries the script
and every vkey witness. A session pays ADA or one native asset the wallet
tracks, from any of the script's outputs. An asset goes out with the least ADA
its output must hold, which the recipient keeps, planned as a single-key asset
send plans it; a CIP-113 token is refused. Outputs holding the asset paid are
spent first, then those of ADA alone, then the others, and the change returns
every other native asset they hold to the script's address with at least the
ADA the ledger asks of it. A review shows each asset as a row of its own, in
the asset's unit where the wallet's token list names it: a payment's asset
comes before the ADA of the same output, which says the token goes with it.
Each output pays a payment
address of the account's network as the recipient rule takes it, a Shelley one
(CIP-19 types 0 to 7) in bech32 and a Byron one (type 8) in base58: an output
of another network, a Byron one naming another network's magic included, is
refused as another network's, and a reward or malformed address as unread. A
transaction read from another cosigner may pay native assets to any payment
address. It is refused when it mints or burns one, or when its outputs and fee
are not exactly what its inputs hold, in ADA and in every asset, and a stored
session that would is refused before
it is reviewed, witnessed or submitted.

A script's time bounds bind only the branch they sit in, read as the ledger's
`evalTimelock` reads them: `after s` holds for a transaction whose validity
starts at or after slot s, `before s` for one whose validity ends at or before
s. A session built in slot N counts every key the script names as able to sign
and meets the bounds of each branch some transaction valid in N could satisfy:
it starts at the latest such `after` and ends at the earliest such `before` or
when its lifetime runs out, whichever is first. A branch no transaction valid
in N can satisfy is left out with its bounds. When none can be satisfied in N,
building is refused, naming the first later slot one can be, or saying the
funds can no longer be spent. The script is evaluated as cardano-ledger's
`evalTimelock` evaluates it, over the distinct keys that signed and the
transaction's validity interval, so a key several `sig`s name counts once. A
session's threshold is the fewest distinct keys whose signatures satisfy the
script within its transaction's validity, found exactly, and a transaction none
can satisfy within its validity is refused; a signature counts toward it only
when a `sig` naming its key sits in parts that can all hold within that
validity, and any other key weighs nothing. The account's threshold is the
fewest keys that satisfy the script in the slot most favourable to it, so no
spend asks for fewer. A script naming more than 16 keys or of more than 64
parts is refused, as is one no keys satisfy in any slot. The account names the
first slot the script can be spent in and the slot from which it never can be
again, across all branches: an expired branch beside one with no bound leaves
it spendable.

### Cardano staking

A phrase wallet's stake key, the one its base address names (CIP-1852 role 2,
index 0), stakes everything the addresses naming it hold, and the ADA stays
spendable: a position is the registered key, with what Koios reports it
staking, its rewards, its pool and its DRep. Its actions are delegation to a
pool, vote delegation to a DRep or a predefined DRep, whole reward withdrawal,
and deregistration with its deposit's refund; a key's first delegation
registers it for the current deposit, and no action takes an amount.

A staking transaction is a Conway transaction (`reg_cert`, `unreg_cert`,
`stake_delegation`, `vote_deleg_cert`, a withdrawal from the key's reward
account) paid from the wallet's account like a transfer and witnessed by each
input address's key and then the stake key; a raw key's enterprise address and
an address whose stake credential is a script name no key and offer no
staking. Delegating to the pool or DRep the key already delegates to is
refused, as are a pool that is not registered or has announced its retirement
and a DRep that is not registered. CIP-1694 lets a key withdraw rewards only
once its vote is delegated, so a reward claim, and a deregistration while
rewards remain, is offered and built only then; a withdrawal takes the whole
reward balance, and deregistering withdraws it and refunds the deposit the
registration paid. The key's registration, delegations and rewards are read
again before signing and before the first broadcast, and a transaction that
would now certify or withdraw anything else is refused. The pool picker lists
the hundred registered pools with the most active stake, none retiring; the
DRep picker lists Always Abstain and Always No Confidence, then the hundred
active DReps with the most voting power, named by their CIP-119 metadata. Pools and DReps are read to the end of
Koios's list, and refused past 10,000.
Byte-for-byte certificate, withdrawal and witness encoding is checked against
cardano-serialization-lib.

### Cardano dApps

A Cardano wallet that signs, and is not a multisig account, connects to dApps
through CIP-30 (`apiVersion` 1), with CIP-95's governance as its one extension,
on Cardano and its test networks. The front ends open a page in a browser of their own and inject
core's provider (`dapp_provider_script`) into each https page's main frame as
`window.cardano.spectra`; every call goes to core with the page's origin as the
browser reports it, and core decides every answer. A frame inside a page is
given no wallet, and an http page's calls are answered with CIP-30's `Refused`,
as is every call to a wallet that does not connect.

A page reads nothing until the user connects its origin to the wallet; the
connection is core's, per wallet and origin, lasts until the user disconnects
it and goes with the wallet. A page that asks `enable` for CIP-95 is given it
only if the user approves that too, and is asked about again when it was
connected without it; the extension is stored with the connection and goes with
it. Only a phrase wallet's account has a DRep key, so a page asking a raw-key
wallet for CIP-95 is connected without it.

While Tor is on the browser does not open, and a browser open when Tor turns on
closes (`dapp_browser_opens`). A web view's WebRTC reaches the network over UDP,
which no proxy carries, and no web view offers a switch for it, so a page could
learn the device's IP address around Tor.

| Call | Answer |
| --- | --- |
| `enable` | The API, once the user approves connecting the origin, with `api.cip95` where the page asked for CIP-95 and was given it |
| `isEnabled` | Whether the origin is connected, connected or not |
| `getExtensions` | `[{cip: 95}]` where the page asked for CIP-95 and has it, else none |
| `getNetworkId` | 1 on mainnet, 0 on a testnet |
| `getUtxos` | The account's unspent outputs; with an amount, those holding an asset still short first and then the largest, until they cover it, `null` when they cannot; paginated |
| `getCollateral` | The smallest pure-ADA output that covers the amount asked, else the three largest together, `null` when those fall short; 5 ADA when no amount is given, and more than 5 ADA is refused |
| `getBalance` | The account's ADA and native assets |
| `getUsedAddresses` | Every address of the account, its own first; paginated |
| `getUnusedAddresses` | None |
| `getChangeAddress` | The wallet's own address |
| `getRewardAddresses` | Its stake key's reward address; none for an enterprise address |
| `signTx` | The vkey witness set of the wallet's keys, after the user approves its review |
| `signData` | A CIP-8 `COSE_Sign1` and `COSE_Key`, after the user approves it |
| `cip95.getPubDRepKey` | The public key at `m/1852'/1815'/account'/3/0` (CIP-105) |
| `cip95.getRegisteredPubStakeKeys`, `cip95.getUnregisteredPubStakeKeys` | The account's stake key, under the one its registration puts it in; unregistered when no node says |
| `cip95.signData` | As `signData`, and by the DRep key for its DRep id, over its enterprise address |
| `submitTx` | Its id, once a broadcast endpoint accepts it; no approval, and refused for whatever `signTx` refuses on reading it |

A transaction to sign is read in full or refused: its body is hashed as the
page wrote it, and every input and collateral input is looked up on Koios. Its
review is what it does to the wallet: the ADA and assets that come back to the
account's addresses less everything the wallet's keys give up, its fee, each
output to an address that is not the wallet's and whether a script holds it,
the ADA of collateral the wallet loses if a script fails (tokens on a
collateral input of the wallet's must come back to it in the collateral return,
and a total collateral the body names must be the collateral inputs less that
return, or the transaction is refused), what it mints and burns, what its certificates
and withdrawals do to the wallet's stake key, its CIP-20 message, whether it
runs scripts, the address each of the wallet's keys signs for, and whether
other keys must sign too. Each input a script locks and each reward a script's
account pays out is listed with what it holds, since the wallet's signature may
be what unlocks it; neither is counted in the wallet's change. What the wallet
signs for and what it debits are one set: each input and collateral input under
a payment key it signs with, wherever it lies (an enterprise address of that
key or one naming another stake key included), and each reward withdrawal and
deposit refund whose credential it signs for. An output counts as the wallet's
only at an address the account lists, and a registration's deposit counts as
leaving. A Shelley deregistration (certificate 1) of a credential the wallet
signs for is refused: its refund is the deposit the ledger recorded, which the
transaction does not state; Conway's (certificate 8) names it. The wallet signs
with the payment key of each of its addresses an input, collateral input or
required signer names, and, in a phrase wallet, with its stake key where a
certificate, withdrawal or required signer names it (a Shelley stake
registration needs none); a key only another wallet holds needs `partialSign`,
and a transaction the wallet holds no key for is refused.

For a page given CIP-95, a transaction's votes, proposals and DRep certificates
are read whole and each is an item of the review: a vote's DRep, governance
action (CIP-129), choice and anchor; a proposal's kind with what it asks for,
its deposit, the address the deposit returns to and whether that is this
wallet's, and its anchor; a DRep's registration, update or retirement with its
deposit or refund and anchor; and the treasury value the body states and the
ADA it donates. A cost model in a parameter change is shown as the number of
its costs and the start of their hash. The DRep key witnesses only a vote or
certificate of its own DRep, never because the body only requires its
signature. A transaction is refused where that key also locks an input,
collateral, rewards or a stake credential, or where the wallet's payment or
stake key stands as a DRep. A transaction without governance is held to the
same balance rule: inputs, withdrawals and refunds must equal outputs, fee,
deposits and donation in ADA, and inputs and mint must equal outputs in every
asset. With a Shelley stake certificate, which leaves its deposit unstated,
only the assets are checked.

The user approves a digest of the request and its review, and core reviews the
request again before signing: one whose inputs were spent or whose review
changed since is refused. Refused before any review: a transaction marked
invalid, a body field other than 0–5, 7–9, 11 and 13–22, fields 19–22 and DRep
certificates from a page not given CIP-95, a committee member's or stake pool's
vote, pool and committee certificates, the certificates Conway took out (5 and
6), metadata other than the one its body names, and a transaction, output or withdrawal for
another network; a Byron output is not checked against the network. `signData` signs with the payment
key of one of the wallet's addresses or with its stake key for its reward
address, and refuses a script's address. Outside a dApp, a wallet signs a message in
the same CIP-8 form from an address whose payment credential is a key.

## Sui

**Keys.** `m/44'/784'/{account}'/0'/0'`. A private key is also read as
`suiprivkey1…` (Ed25519).

**Endpoints.** Sui is read and written through Sui GraphQL, Mysten's and ZAN's
public endpoints built in; Sui's JSON-RPC is not spoken. An endpoint is the
network whose checkpoint-zero digest it answers as its chain identifier.

**Addresses.** A recipient is the whole address, `0x` and 64 hex digits; a
shorter one is refused, not padded with zeros. A coin type's package address
may be short, as `0x2::sui::SUI`, and its module and type must be Move names.

**Balances and transfers.** A transfer signs a gas budget of 0.01 SUI, the most
it can cost. Its preview and review state as the fee what a simulation of it is
charged, computation and storage less the storage rebate, and the budget beside
it. The network holds the whole budget back from the SUI coin objects, so the
most SUI that can be sent is what they hold less the budget. A transfer is
simulated again before signing; one the simulation refuses, or charges more
than the budget, is neither built nor signed. A balance, SUI's or a token's,
counts the address's coin objects and its address balance together. A transfer
or stake spends coin objects first and takes only what they lack from the
address balance. SUI comes from there as a coin reservation at the head of the
gas payment, whose leftover returns to the address balance, and a token as a
withdrawal redeemed into a coin. Such a transaction is bound to its network, to
the epoch it was built in and the next, and to a random nonce. A token is a
`Coin<T>`, moved in a programmable transaction with separate SUI gas. Coin
objects of one type can be merged: SUI's by paying gas with up to 256 of them,
any other type's with `MergeCoins` over up to 500, its gas taken as a
transfer's is. What an address balance holds of SUI is not merged. A multisig
session spends coin objects alone, since a reservation lasts two epochs.

**Expiration.** Every transaction signed here can land through the epoch after
the one it was built in (`TransactionExpiration::Epoch`), one to two days, the
network's epoch being the lower of two servers', or the only one's there is.
One reviewed in one epoch and not signed by the next is built again.

**Sends that never land.** A transaction no status read finds is closed as
failed, as expired, once a verified server's epoch is past the last that can
include it, in an answer that finds no such transaction, and that server still
keeps the transactions of the epoch it was built in. One that is found there
takes its outcome.

**Cancelling a pending send.** Any pending transaction Spectra signed but a
cancel, a merge or a stake included, is cancelled by one paid with the same gas
coins, which it returns to the wallet merged into one; none is sped up. One
whose gas the address balance pays alone cannot be cancelled: it uses up no
coin a cancel could take first. A multisig session's is not: it ends with its
last epoch. A coin's version is used once: validators run whichever of the two
consensus orders first and drop the other, whatever fee either pays, and freeze
the coin for neither. The cancel is refused once the first gas coin has moved.
Once two servers (or the only one) find one of the two in a checkpoint, the
other is recorded as failed, replaced by it.

**History.** Every transaction Sui GraphQL lists as affecting the address, each
coin type it moved read from the transaction's balance changes, gas aside.

**Multisig.** A `MultiSig` address whose policy is
`{"threshold", "publicKeys": [{"publicKey", "weight"}]}`, up to 10 Ed25519,
secp256k1 or secp256r1 keys; Spectra's wallets sign with Ed25519, another
member's signature is taken as data and verified, and one combined `MultiSig`
signature reaches the network. A token is paid out of the account's own coin
objects of it. The transaction names those objects and not their type, so which
token a session read from another member pays is what the network says the
objects are, never what the member's file says; every object it spends has to
be the account's, of that type and unchanged, before a signature and before
submission. A session's review states the last epoch that
can include it: the first that leaves a day to gather signatures, or as long as
was asked for. It is neither signed nor sent after that epoch.

**Staking.** System staking of at least 1 SUI, with a 0.01 SUI gas budget, and
whole withdrawal of owned `StakedSui` objects, including the chain's reward
payout in that withdrawal. No artificial unlock delay. A position's pending
reward is what withdrawing it now would pay beyond its principal, worked out
from its pool's exchange rates at the epoch it began earning and now, as
`staking_pool::calculate_rewards` does. A position in the pool of a validator
that has left the active set is inactive, earned until the epoch it left in,
and can still be withdrawn. One in the pool of a validator that has not joined
the set is named by the pool's id, with its reward unknown.

**Messages.** Sui's personal message, returned as its serialized signature.

## Aptos

**Keys.** `m/44'/637'/{account}'/0'/0'`. A private key is also read as AIP-80
`ed25519-priv-0x…`.

**Addresses.** A recipient is the whole address, 64 hex digits with or
without `0x`; a shorter one is refused, not padded with zeros. A token's
type or metadata address may be short, as `0x1::aptos_coin::AptosCoin` and
`0xa`.

**Tokens.** Legacy Move coins and AIP-21 fungible assets in the primary
fungible store.

**Fees.** A transfer of APT or a token is simulated on a node before it is
built for review, with no account paying its gas (fee payer `0x0`) and at most
20,000 gas units; one that does not execute is refused with the node's VM
status. It is signed for half as much gas again as the simulation used, as the
Aptos CLI signs, and at most 20,000 units, at the node's gas unit price; a
price of zero or above 10,000 octas (a hundred times the network's minimum) is
refused. The review states the most it pays, that gas times the price, and the
APT balance must hold it, and for APT the amount too. The transfer as signed is
simulated again, paying its own gas without the sender's key, when it is built
and before it is signed or first broadcast. APT's quoted maximum is the balance
less the fee of the costliest transfer, all of it to an address holding no APT,
whose store the transfer opens; an empty account is quoted the 20,000-unit
ceiling. A token's quote prices that token's own transfer to the recipient
entered, or to an address whose store it opens; a build above the quoted fee
is refused. A MultiKey account's transfer is measured and signed the same way, its
simulations carrying an all-zero signature from every member, as the Aptos TS
SDK simulates a MultiKey; it is simulated again, paying its own gas, before
each member signs and before it is submitted.

**Sends that never land.** A transaction no status read finds is closed as
failed, as expired, once its expiration is a minute behind the device's clock
and a verified node, whose latest ledger is dated at or past it, holds the
sender's sequence number at the transaction's and has no record of it. Another
sequence number, or the transaction in the node's pool, leaves it pending; one
the node finds takes its outcome. A coin or fungible-asset transfer, a
delegation-pool call and a MultiKey session's submission close so.

**History.** The public address Indexer for received, submitted and orderless
transactions, with fullnode network verification.

**Multisig.** A `MultiKey` account whose policy is `{"signaturesRequired",
"publicKeys": ["ed25519-pub-0x…", …]}`, up to 32 Ed25519 or uncompressed
secp256k1 (`secp256k1-pub-0x…`) keys; Spectra's wallets sign with Ed25519,
another member's signature is taken as data and verified, and one MultiKey
authenticator is submitted as BCS. A coin or a fungible asset is paid by the
call a single key's transfer makes, which names it. A session read from another member is
refused when its transaction names another Aptos network's chain id. So is one
carrying more than 20,000 gas units or more than 10,000 octas a unit; the
review states the most a session pays, its gas times its price. The on-chain
`0x1::multisig_account` is not offered.

**Staking.** Delegation-pool stake, unlock and withdrawal using actual
delegator balances and Move simulation; validator identities alone do not prove
delegation pools. A pool must be on the allowlist, and a stake must leave at
least 10 APT of shares after the add-stake fee. Existing positions are found
through the Aptos Indexer. Rewards compound in the pool. A pool counts in
shares, so part of a balance unlocks or withdraws as entered or an octa less;
any other amount is refused with the amount the pool would move. A stake,
unlock or withdrawal is simulated with no account paying its gas and signed for
half as much gas again as it used, at the node's gas unit price; one whose half
again is above 60,000 units is refused, and so is a price of zero or above
10,000 octas; a simulation that reports more gas used than the
transaction carried is refused. Holdings and delegation pools are read from the
indexer to an empty page; more than 10,000 are refused.

## TON

**Phrases.** TON reads and creates ton-crypto's 24-word mnemonic, including
password-protected ones opened with the derivation passphrase; it does not read
BIP-39, which none of its wallets restore. Keys derive without a path, and a
path is refused.

**Wallet contracts.** A phrase or key holds one account per wallet contract: W5
(wallet v5r1, the default and what a created wallet uses) or v4R2, chosen at
import and found by the used-account search. W5 folds the network's global id
into its wallet id, so its testnet account is not its mainnet one; v4R2's is
the same on both. Nothing stores the version: a send signs as the version whose
account the stored address is for the key, and refuses an address no version
gives it.

**Transfers.** Send mode 3 alone, at the registry's fee of 0.007 TON rather
than a quote; a payment to a masterchain (`-1:`) account is quoted 0.01 TON
more, and with a comment another 0.001 TON and 0.00001 TON a bit. A wallet's
first send (seqno 0) deploys its contract with the
message, and expires a minute after it is built like any other. A wallet's network account shows its contract state (active,
uninitialized or frozen).

**Sends that never land.** A transfer no status read finds is closed as failed,
as expired, once a verified node's state of the wallet is dated a minute past
the message's `valid_until` with the wallet's seqno still the message's. A
seqno that moved leaves it pending.

**Comments.** A transfer or multisig order carries a text comment of up to 123
bytes, one cell; a jetton transfer forwards it to the recipient as its forward
payload. TON has no flag that requires a comment. A scanned `ton://transfer`
code's `text` comes with its address, and a code with a `bin` message body or
an `init` is refused. Its `amount` is read in nanotons, or in the units of the
`jetton` it names. A code naming an `nft` is refused, and so is one past its
`exp`, at which the message it is paid with expires too, where that is sooner
than its own minute.
Tonkeeper's `https:` links are not read.

**Jettons.** TEP-74 jettons move through the owner's jetton wallet: the one
the token's master computes for the owner (`get_wallet_address`), whose own
`get_wallet_data` names that owner and master and holds the amount, both read
from TON Center v2 before review and again before signing. A failed or
malformed get-method refuses the send.
A jetton master is identified by its raw account address, with friendly-address
network flags checked first; raw, bounceable and non-bounceable aliases cannot
create duplicate holdings. Jetton amounts use TEP-74's 120-bit integer range,
including amounts beyond 64-bit units; values outside the wire format are
refused before signing.

The jetton list is read to its first short page; one that changes while it is
read is refused, and so is one not ended past 10,000 wallets.

**History.** TON Center v2 for TON and v3 for jettons.

**Confirmation.** The external message is followed into its execution trace; a
jetton's confirmation also checks the token-delivery action.

**Multisig.** A multisig v2 contract, its code hash checked, watched as a
wallet, whose signers and threshold are read from the contract: the first
signer's wallet proposes the order, attaching 0.2 TON, and the others approve
it on chain, attaching 0.1 TON each; the approval meeting the threshold
executes it, and is confirmed once its trace shows what the order does: the
multisig paying the recipient, its jetton wallet transferring to the
recipient's, or the multisig taking its new parameters. Only the order is passed between signers. The review states the
forwarding fee the multisig pays and what the next signer's own wallet attaches
beside its network fee. An order that the multisig's balance does not cover,
amount and fee, is refused when it is built, when it is proposed at a threshold
of one and at the last approval, since the contract would execute it and send
nothing. An order lasts from ten minutes to a year, seven days by default.

A jetton order pays from the wallet the jetton's own master names for the
multisig, attaching 0.1 TON whose rest comes back; an order from another signer
is shown as paying a jetton only when that wallet and the master name each
other, the wallet names the multisig and the token list has the jetton. A
change of signers is an `update_multisig_params` order: signers that stay keep
their order, new ones follow, and the proposers stay, each named in a warning.
The contract ends every order already proposed when its signers change or its
threshold rises: the review warns of it, and such an order takes no approval
here. Multisigs that take orders by arbitrary number are not offered.

**Test network.** No built-in history of TON itself (its TON Center archive
answered no request on 2026-11-26); jetton history is built in.

## NEAR

**Keys.** SLIP-10 along `m/44'/397'/{account}'`, as near-seed-phrase derives. A
private key is also read as an `ed25519:…` key string. A phrase or key may hold
a named account instead of its implicit one, once a verified node lists the key
among the account's full-access keys.

**Fees.** Native, token and staking fee budgets use live protocol action and
receipt overhead and gas prices, including the protocol purchase minimum for
prepaid gas. Creating an implicit account includes its account and access-key
costs. Each transaction validates its canonical reference block against the
live protocol validity period rather than an arbitrary wall-clock timeout.
Storage reserve, funds and the reviewed budget are checked again before signing
or submitting; pending retries also check the current budget, because signed
bytes do not cap the gas price. Native and NEP-141 sends keep the local hash,
checked against official SDK vectors; a foreign node's receipt remains
uncertain.

**Recipients.** NEAR and tokens go to a named account only where one exists: a
transfer to a name no account holds would fail and still pay its fee, and a
token's contract would credit the name, for whoever creates it. An implicit
account, named by its key, is paid whether or not the network holds it yet. The
quote, the recipient check, the build and the check before signing each refuse
a name no account holds.

**Sends that never land.** A status read asks a node for what it holds without
waiting, so a transaction it does not hold reads pending. One no status read
finds is closed as failed, as expired, once a verified node's newest final
block is more than the validity period above the transaction's reference block,
the access key's nonce at that block is below the transaction's, and the node
has no record of it. A nonce that reached the transaction's, a transaction the
node holds short of final, or a node that no longer holds the reference block
leaves it pending.

**Tokens.** NEP-141. A transfer includes the transfer call and its attached
deposit. A send reads the recipient's NEP-145 `storage_balance_of`; when the
token has not registered it, the transaction calls `storage_deposit` with
`registration_only` and `storage_balance_bounds().min` before `ft_transfer`,
its budget covers both calls and the deposit is quoted and reviewed as part of
the cost: a build above the quote is refused, and so is a deposit above 0.1
NEAR. A contract that answers neither query is refused. The recipient's
registration is checked again before signing or submitting. A wallet lists the
token contracts its NearBlocks inventory, holdings and history name that hold a
NEP-145 deposit while the account holds none of their token, and returns one
deposit per transaction with `storage_unregister`: empty arguments, so never
`force`, and one yoctoNEAR. A held balance or a missing deposit is refused, and
both are read again before signing or submitting.

**Access keys.** A wallet lists its account's access keys. An Ed25519
function-call key can be deleted; a full-access key is listed only. The key,
the contract it calls, the nonce, the fee and the balance are read again before
signing or submitting.

**Staking.** Verified delegation-pool `deposit_and_stake`, `unstake` and
`withdraw` with full-access-key authority, storage and gas budgets, to a pool
listed in `lockup-whitelist.near` and not paused. Existing pools are found
through FastNEAR and the targets core keeps. Rewards compound in the pool.

**History.** NearBlocks, native and token transfers together.

## Internet Computer

**Keys.** The BIP-32 secp256k1 key at `m/44'/223'/{account}'/0/0`, as quill,
dfx and DFINITY's agent libraries derive it: its principal is the
self-authenticating one of the key's DER encoding with the uncompressed point,
and every ingress is signed with ECDSA over SHA-256.

**Addresses.** A recipient is a 64-hex account identifier; a principal or an
ICRC-1 text account is refused. ICP is the only token, and there is no test
network. Balances and history come from ICP Rosetta.

**Sends that never land.** A transfer no status read finds is closed as
failed, as expired, once its ingress expiry, four minutes after its build, is
a minute behind the device's clock, and a Rosetta node lists every ledger
block from a minute before it was made to a minute past that expiry without
it. The list is found by date however long ago that was; a node that dropped
those blocks leaves the send pending. A staking call is settled by its
certified receipts alone.

**Staking.** Controller-owned NNS neuron funding and claim, an explicit dissolve
delay and following, whole-neuron dissolve, disbursement and delayed maturity
payout. A new neuron follows the chosen known neuron on topics 0, 4 and 14. Hot keys cannot withdraw another controller's neuron. Each funding and
governance ingress is signed locally. Each successful step requires a
certificate verified against the pinned IC root key, the exact canister and
request ID, and persists that proof immediately; a transfer alone cannot
confirm the whole operation. An interrupted new-neuron setup can prepare a
recovery review only after the original transfer is proved; it keeps the same
controller, nonce and derived subaccount and never creates another funding
call, and needs a new review, signature and explicit broadcast. Pending ingress
cannot be replaced while it may still execute. A new dissolve delay is at most
two years, counted from the configuration's execution; this is the
application's bound, not a claim that every existing neuron has that maximum.
A maturity claim requires at least 1 ICP of maturity, a non-spawning neuron and
fewer than ten pending payouts. The zero-fee minting payout waits until the
time the neuron names (`finalize_disbursement_timestamp_seconds`), and is shown
apart from liquid ICP. A
principal disbursement's fee is deducted from the reviewed amount once; a full
disbursement does not subtract already-accounted neuron fees again. The review
shows the lock period.

## Substrate networks

Polkadot Asset Hub, its Westend Asset Hub test network, Kusama Asset Hub, Astar
and Bittensor. Kusama is its Asset Hub, where KSM balances now live, and Astar
its own chain.

**Keys.** A phrase derives along a Substrate path of hard (`//`) and soft (`/`)
junctions under its sr25519 root, as subkey and polkadot.js read a secret URI
(none is the root key), checked against polkadot.js; its `///password` is the
passphrase, entered as one, and salts the root composed (NFC) as polkadot.js
reads a secret URI, without BIP-39's NFKD: subkey takes the bytes as typed,
which are the same for a passphrase a keyboard composed. A junction the two read differently is refused:
`0x` hex, which polkadot.js reads as bytes, a number past 64 bits, and a
number written with a plus sign, which subkey reads as the number. On
Polkadot and Westend the HMAC override takes `uniform` alone, which
expands the root seed in schnorrkel's Uniform mode; the other networks take
none. A key whose path has a soft junction has no seed, and nor has a Uniform
root with no path, so such a wallet exports only its phrase. A private key is
a 64-hex sr25519 seed.

**Addresses.** Every network reads an address only under its own SS58 prefix (0
on Polkadot, 2 on Kusama, 5 on Astar, 42 on Westend and Bittensor), so a generic
`5…` address is refused on Polkadot.

**Balances.** A balance, an `Assets` holding and a transaction's finalized
events are read by the layouts of whichever stable metadata the runtime
serves: V15, else V16 or V14, else the V14 of `state_getMetadata`. One whose
account record is not laid out as core reads it is refused.

**Transfers.** Each network uses its verified genesis and the live runtime's
V15 metadata rather than hard-coded pallet indices, and sends its coin with
`Balances.transfer_keep_alive`. Polkadot, Westend and Kusama Asset Hub pay
their fees through `ChargeAssetTxPayment`, Astar and Bittensor through
`ChargeTransactionPayment` (Bittensor's five inert extensions of its own
accepted); metadata naming another fee extension is refused. Every transaction
is mortal: born at the finalized head it is built at, whose hash it signs, and
valid for 512 blocks from it, or the longest power of two the runtime's
`System::BlockHashCount` covers where that is fewer (a runtime keeping fewer
than 4 is refused). None is built while finality is a whole era behind; one is
refused at signing, and its signature at broadcast, once the node's next block
is past its last valid block, and a signed send's nonce is released once that
block is finalized. Each tips nothing, pays in the network's coin and signs
with `CheckMetadataHash` enabled: the hash is RFC-0078's, of the metadata its
call was built from, the runtime's name and version, and the network's SS58
prefix, symbol and decimals (DOT 10, KSM 12, WND 12, ASTR 18, TAO 9, registry
facts), so a node serving other metadata gets a signature the runtime refuses.
A node whose runtime name, version or transaction version is not the one its
metadata names (`System.Version`) is refused before anything is built.
Staking and multisig approvals sign so too. A runtime without V15 metadata or
the extension's enabled mode is refused, as is metadata whose transactions
reach more than 2,000 types. The sender keeps the existential deposit and any
freeze its reserves do not cover, and the recipient must end at or above the
existential deposit; Bittensor refuses an amount past 64 bits. The fee is the
node's quote, quoted again before signing and on each node a broadcast goes to,
and a higher one refuses the send, as does a changed runtime (its metadata hash
included) or nonce. A transfer is confirmed by its finalized extrinsic events.
One that no finalized block from the one after its birth through its last valid
block holds, each block read in turn from a verified node, is closed as failed,
as expired, once a verified node that has finalized that last block holds the
sender's nonce there at or below the transaction's, or holds another
transaction in the block that used that nonce. A node without the state of
those blocks, or no account record, leaves it pending.

**History.** None: no API Spectra speaks for these networks serves address
history, built in or configured. The verified nodes serve balances, transfers
and finality.

**Messages.** `signRaw`: sr25519 over the message wrapped in `<Bytes>`.

**Asset Hub assets.** On Polkadot and Westend, an `Assets` pallet asset
(`Asset Hub Asset`) is named by its `u32` ID in decimal: USDT is 1984 and USDC
1337 on Polkadot. Its decimals are its pallet metadata's, and an asset with no
metadata is refused. Each tracked asset's balance is the account's `Account`
entry, every asset read from one pinned state; nothing lists an account's
assets, so none is discovered. A transfer is `Assets.transfer`, encoded from the
runtime's metadata with its fee paid and quoted in DOT as that transfer; all of
a holding may be sent. Refused at build and again before signing: a frozen or
destroying asset, a frozen holding or one short of the amount, a remainder
below the asset's minimum balance (the runtime removes such a holding), a
recipient whose holding is blocked, less than the minimum balance to a
recipient that holds none, and an asset that cannot open an account (not
sufficient) to a recipient without DOT of its own; before signing, also an
asset whose decimals changed since the review. Kusama's `Assets` pallet is not
offered.

**Multisig.** On Polkadot Asset Hub, Westend Asset Hub and Bittensor, a
`pallet-multisig` account whose policy is `{"threshold", "signatories": [SS58
…]}`, of 2 to 100 signatories (the runtime's `MaxSignatories` read again) and a
threshold of at least 2: each signatory's wallet submits its approval, and the
approval meeting the threshold executes the call. A threshold of one is not
offered. On the Asset Hubs the call can be an `Assets.transfer`, held to what a
single key's is: refused where the asset or a holding is frozen, or where what
is left, or what the recipient gets, would be below the minimum balance. What
the account pays is checked when the session is built and again before the
approval that executes it. Each review
states what the next approval costs its signatory: the fee, quoted as an
ordinary transfer's, and for the first approval the deposit the pallet reserves
until the operation ends (`DepositBase` + threshold × `DepositFactor`, read
from the runtime). An approval that would cost more than the review showed is
refused, and the session then shows what it costs now. The approval that
executes the call does not mark the transfer sent: a refresh of the session, by
listing or reading it, reads that approval's finalized blocks with no
signature, and the transfer is sent only when `MultisigExecuted` reports
success; until then a further approval is refused. An approval short of the
threshold is dropped, with why, once no finalized block up to its last valid
one holds it or its block shows it failed, and the session takes another; one a
block recorded in an operation the network no longer holds ends the session,
which takes no further approval. A signatory with an approval out is refused a
second. Why an approval came to nothing stays on the session until the next
goes out. An operation that ended on chain while the session held its timepoint takes no
further approval. If the call failed, the operation has ended, nothing was
sent, and the session starts again from a first approval. If the executing
approval's last valid block is finalized without it, nothing was sent, and the
session takes the network's state again. A runtime whose Multisig pallet lacks
that event is refused.

While a transfer waits for approvals, the signatory whose approval came first
can cancel it from its session (`cancel_as_multi`), which drops the approvals
and returns the deposit to them; the pallet takes it from no one else. The
cancellation is that wallet's own transaction, through the send stages, and its
review names the transfer, its first approval and the deposit. It is refused
while the approval that executes the transfer is out, and at signing where the
network holds another operation of the transfer, or none. From its broadcast to
its block the session takes no approval.

**Staking.** On Polkadot, Asset Hub nomination-pool join and top-up, unbond,
withdraw and claim, using live runtime metadata, pool points, migration and
slashing state; required prerequisites execute atomically. The pool directory
is read live. A member stays in one pool: another is refused until the
membership is withdrawn. Joining needs an open pool and at least the live
minimum join; an unbond is converted to pool points, and one that would leave
less than the live minimum join bonded is refused unless it unbonds everything.
The pool's depositor must leave its minimum bond (the largest of the minimum
nominator bond, the minimum create bond, the minimum join and the existential
deposit) and may unbond everything only from a destroying pool it is the only
member of, and is not offered Unstake while at or below that bond. An unbond is
refused while the member holds the runtime's `MaxUnbonding` unbonding entries,
unlocked ones counted until withdrawn: the era it unbonds to is fixed only at inclusion, and Asset Hub's active era
turns when a relay chain session report activates the planned one, which
nothing in its state schedules, so an entry for the current unbond era is not
counted as room. It is refused too while the pool's own staking ledger holds
the runtime's `MaxUnlockingChunks` entries and staking would release none:
before the oldest unlocks, and while slashes are still to be applied. A
withdrawal is refused, and not offered, while such slashes are, and while
staking's offence queue has not passed the era its funds unlocked in. Each
refusal says what to wait for. A top-up is also refused, and not offered, to a member left
with no points (it unbonded everything and has not withdrawn), whose payout
fails with `FullyUnbonding`. A top-up, an unbond and a claim each pay out the
member's pending rewards first, and are refused, and not offered, when the
pool's reward account could not pay them and keep its existential deposit and
freezes; joining pays nothing out. While the pool nominates, an unbond that
would leave the pool's bonded stake below staking's minimum nominator bond (at
least the existential deposit), short of all of it, is refused. Unstake is
offered only where some unbond passes these checks, and a position states the
most one takes now where that is less than what is staked. Withdrawal is offered once
an unbonding entry has unlocked, even one a slash left worth nothing, and is
refused for a position worth nothing at all; a claim is offered only for
pending rewards, which are claimed explicitly. Before signing the call, nonce
and runtime are built again, and a higher fee is refused. Staking is not
offered on the other networks.

## Cosmos SDK networks

Cosmos Hub, Celestia, dYdX Chain, Terra, Kava, Injective, Akash, Babylon
Genesis, Osmosis, Dymension, Saga, Allora and BandChain, and the Hub's,
Osmosis's and Injective's test networks (`provider`, `osmo-test-5` and
`injective-888`), each with its mainnet's keys, fee coin and gas price.

**Keys.** BIP-32 secp256k1 along `m/44'/{coin}'/{account}'/0/0`, at coin type
118, Terra's 330, Kava's 459, BandChain's 494 and 60 on Injective and
Dymension, whose Ethermint keys take the key's Ethereum address as the account
and sign over Keccak-256 of the sign document; the others take RIPEMD-160 of
SHA-256 of the compressed key and sign over SHA-256.

**Addresses.** Classic bech32 under the network's prefix, in one case, of 20
bytes or a module's 32; another network's prefix is refused. An address counts
as used, for the funds scan and the send destination check, while the chain
holds an account for it, which every node keeps however few blocks it does. A
sender the chain holds no account for is refused.

**Transfers.** A network sends its own coin with one bank `MsgSend`, signed in
`SIGN_MODE_DIRECT`. The gas a node's simulation of the transfer uses, with two
fifths more, is priced at the network's gas price: chain-registry's `low`
price, or a fee market's live price and a fifth more where that is higher
(Skip's `x/feemarket` on Cosmos Hub and Allora, the `txfees` base fee on
Osmosis and Injective). A Cosmos SDK network charges the whole fee, used or
not, so a price more than 100 times the network's own and a simulation of more
than 500,000 gas for a transfer are refused. A build pays at most the reviewed
fee: a market price that rose is paid out of the fifth added to it, and a
review below the market's own price for the gas limit is refused. A
transaction is valid for about ten minutes of blocks (its `timeout_height`),
from an account the network has, at its next sequence, with the amount and fee
in its spendable balance (vesting coins excluded); each is read again before
signing. The sign document binds the chain id a verified node's newest block
names. The public key in its `AuthInfo` is the signing key's, written at
signing: a wallet stores none. A quote prices, by the same simulation, the
transfer of the amount entered with the memo entered (none when none is), or
the longest the network takes where no memo is known or the one entered would
be refused, to the recipient entered or, with none, the maximum to a 32-byte
account the transfer creates; its maximum is the spendable balance less the
fee of a transfer that size.

**Sends that never land.** A transfer no status read finds is closed as failed,
as expired, once a verified node reads the sender's account from a block at or
past the timeout height, the sequence there is the transaction's, and the node
has no record of it. Another sequence leaves it pending; one the node finds
takes its outcome.

**Memos.** A text memo of up to the network's `max_memo_characters` bytes (512
on Cosmos Hub and its test network, Terra, Kava and BandChain, 256 elsewhere).
The Cosmos SDK has no flag that requires one. A scanned code's `memo` comes
with its address.

**History.** One node's transaction search, newest first, over the
transactions the address signed and the transfers it received (Kava's SDK 0.47
node takes the search as `events=`, the others as `query=`), each shown as what
its messages moved in the network's coin, the fee aside; a failed send is
listed at the amount its `MsgSend` asked for, and a transaction that moved
nothing net is left out. Nodes keep only recent
blocks: on 2026-11-29 the node that kept the most kept two to three weeks on
Osmosis, BandChain and Injective, one to seven months elsewhere, and every
block at Kava Labs' and Numia's (Celestia)
([audit](../audits/endpoints/notes.md#cosmos-node-retention--2026-11-29)); on
2026-11-30, about 15 months on the Hub's test network, 6 weeks on Osmosis's and
18 days on Injective's, whose PublicNode gateway searches by block height alone
and serves no history
([audit](../audits/networks/notes.md#three-cosmos-sdk-test-networks-2026-11-30)).
A read starts by asking every node, once each one's network check has ended,
for block 1, which a pruned node refuses naming its lowest block; a node synced
from a snapshot names a block it holds no block for, and keeps the next. The
read goes to the node that keeps the most blocks; one that serves neither the
block it names nor the next comes after every node that says which blocks it
keeps, and a node that fails the first page gives way to the next. Every page
of the read comes from that node, since each pages over its own index: a later
page waits for that node's network check, and a read whose node is no longer
configured starts again. Each read asks again, since a node that prunes as it
goes moves its lowest block by about a block a block.

Unless the read's node keeps the chain's first block, the wallet's history is
marked cut at the time of the first block the node keeps: the apps say history
before that date is not kept. A node that still indexes transactions older than
the blocks it keeps refuses a page holding one and names its lowest block; it
is asked again for the page's transactions from that block on (`tx.height>=`;
PublicNode's Saga gateway refuses any such range), that page ends the
direction, and the cut moves to that block. The mark holds until a read reaches
the end of the history on a node that keeps every block. A page past a node's
last ends a direction.

### Cosmos SDK staking

Every network above but Babylon Genesis, and the three test networks, stakes
its own coin through the SDK's staking module. A stake is one `MsgDelegate` to
a validator, an unstake one `MsgUndelegate` and a claim one
`MsgWithdrawDelegatorReward`, each alone in a transaction with no memo that is
priced, expires and is followed as a transfer is; a simulation of more than
2,100,000 gas is refused.

A position is what the account has at one validator: its delegation, what is
unbonding and when the next of it returns, and the rewards earned, in whole
units of the network's coin. The validators offered are the bonded ones that
are not jailed, the largest first, and a stake with any other is refused. An
unstake takes all or part of a delegation and is refused while the validator
holds as many unbondings of the account as the network allows (`max_entries`).
Unbonded coins return to the account by themselves, so nothing is withdrawn.

A claim takes everything one validator owes, whatever it is when it lands. It
is refused where the network pays the account's rewards to another address.
Staking more with a validator, or unstaking from it, pays out its rewards too.
Rewards in other coins (USDC on dYdX, several on Terra) come with the same
payout and are not shown. What a review states is read again before signing:
the validator, the delegation, the rewards, which may only have grown, and the
balance.

**Not offered.** Redelegation, a claim over several validators in one
transaction, changing the address rewards go to and compounding.

The messages are checked against CosmJS's, and the reads against every
network's nodes ([audit](../audits/staking/README.md)).

### What Cosmos SDK networks do not offer

Tokens (IBC denominations, CW-20s) and multisig. A
Babylon Genesis wallet signs and pays for the registration of a Bitcoin stake,
claims what the stake earns ([Bitcoin staking](#bitcoin-staking)), and stakes
no BABY of its own: Babylon queues a delegation in messages of its `epoching`
module.

Evidence is in [the 2026-11-24 audit](../audits/networks/notes.md#thirteen-cosmos-sdk-mainnets-2026-11-24),
and for the test networks [the 2026-11-30 one](../audits/networks/notes.md#three-cosmos-sdk-test-networks-2026-11-30).

## Algorand

**Phrases.** Algorand reads and creates its 25-word mnemonic, one account's
key, and also reads a BIP-39 phrase, whose accounts derive along ARC-52
(`m/44'/283'/{account}'/0/0`, BIP32-Ed25519 as Pera's Universal Wallet and
Lute derive it); a 25-word mnemonic takes no path or passphrase. A BIP-39
wallet exports only its phrase.

**Transfers.** One `pay` transaction in canonical msgpack, signed with Ed25519
over `TX` and its bytes. Its fee is the network's minimum or its per-byte fee
for the signed size, whichever is more, or the reviewed fee where that is
higher; either above 1 ALGO is refused, and it is valid for 1,000 rounds from
the node's last round, whose block the same node must date within 60 seconds of
the device's clock, at build and again before signing, when a node more than one
round short of the first valid round refuses it. The round is the lower of two
nodes', or the only one's there is: where the network has another that does not
answer, nothing is built. The network's genesis id and hash, which the node
must name beside that round, are bound in. A payment that never commits is closed as failed, as expired, once the
device's clock is past the earliest its window can end (2.5 seconds a round,
go-algorand's least period-0 filter timeout, from a minute before the payment
was built: 2,440 seconds for 1,000 rounds), and an indexer has no record of it
in an answer that states a round at or past its last valid one. Refused before
signing: a rekeyed sender, an amount and fee more than the balance above the account's minimum
balance, and a recipient left below its own minimum balance as the node
reports it (0.1 ALGO for an account that has opted into nothing). A scanned
`algorand://` code (ARC-26, ARC-90) is for MainNet unless it names another
network by `gh:` or `net:testnet`. Its `amount` is in microAlgos, and its
`note` or `xnote` is the payment's; one naming both, an `asset` or a `type` is
refused.

**Notes.** A payment carries a note of up to 1,024 bytes of UTF-8 text
(`MaxTxnNoteBytes`). It counts toward the size a per-byte fee prices. Algorand
has no flag that requires one.

**History.** The indexer's payments and close-outs, inner transactions
included, each known by its genesis hash and by its genesis id where it names
one (a transaction may leave it out), fees aside; no failed transfer is listed.
A transaction that cannot be read is left out and counted in the log.

**Test network.** Algorand TestNet (`testnet-v1.0` and its genesis hash).

**Not offered.** Assets.

## VeChainThor

**Keys.** `m/44'/818'/0'/0/{account}`.

**Transfers.** VET, VTHO or a tracked VIP-180 token moves in one clause of a
dynamic-fee transaction (type `0x51`), signed over BLAKE2b-256. Its fee is
paid in VTHO, a VET transfer's too. The gas is the clause's intrinsic gas and
what a node's simulation at the next block uses, a fifth more (at least
15,000) when code runs; the max fee is twice the base fee plus the node's
priority fee; a base fee above 10^15 wei a gas (a hundred times the network's
floor) or a priority fee above the base fee is refused. The quote and the
review state the gas at that max fee, the most the transfer can cost, and the
VTHO balance must cover it (a node takes the base fee and tip). VTHO's
quoted maximum is its balance less the fee of a transfer whose amount is as
wide as the balance with no zero byte; with no recipient entered, or the sender
itself, VTHO is priced to an account that does not exist yet. A transfer whose
simulation reverts is refused. A transaction refers to the best block, the
lower of two nodes' or the only one's there is, and expires 60 blocks later;
where the network has another node that does not answer, nothing is built. That
block must be dated within 60 seconds of the device's clock and be no higher than one
every ten seconds since the network's launch allows, at build and again before
signing, when a best block more than six below the one referred to refuses the
transaction. A mixed-case address needs its EIP-55 checksum.
A scanned `ethereum:` code is refused; a bare address is read.

**Sends that never land.** A transaction no status read finds is closed as
failed, as expired, once a verified node has finalized the last block that can
include it, 60 after the one it refers to, and holds no such transaction on
the chain up to that finalized block. One the node finds there takes its
outcome.

**History.** The node's transfer logs for VET and `Transfer` events for VTHO and
tracked tokens, fees aside; no failed transfer is listed. A log that cannot be
read is left out with its transaction's others, and counted in Spectra's log.

**Test network.** VeChainThor's testnet (chain tag `0x27`).

**Not offered.** Fee delegation (VIP-191), several clauses, contract calls and
memos.

## Filecoin

**Keys.** An `f1` secp256k1 account at `m/44'/461'/{account}'/0/0`. On
Calibration the wallet is a `t1` account at `m/44'/1'/{account}'/0/0`, as Glif
and Zondax derive it.

**Addresses.** A wallet pays `f1`, `f2`, `f3` and `f410f` addresses: an `f410f`
address, or an `f2` actor whose `DelegatedAddress` two verified nodes report as
one, with `InvokeEVM`, anything else with method 0. On Calibration the same are
written under `t`. An `f0` ID address is refused at build: it carries no
checksum, and until its tipset is final a reorganization can give its number to
another actor. The other network's prefix, `0x…`, mixed case or a non-canonical
address is refused. A message names no network, so one signed on either network
is valid on the other at the same nonce; a phrase derives a different key on
each (coin type 461 and 1). A key a wallet signs with on one network is refused
on the other, whether imported, copied or derived along a custom path.

**Transfers.** The message is DAG-CBOR, signed with recoverable secp256k1 over
BLAKE2b-256 of its CID. Gas is the node's estimate, its gas limit times fee cap
the reviewed fee, at most 0.07 FIL; the nonce is the node's next, read again
before signing and broadcasting. A quote for a recipient entered estimates the
transfer of the amount entered to it at the next nonce, and its maximum leaves
the fee of a transfer of the whole balance; a build whose estimate is above
the reviewed fee has its fee cap cut to what the review pays for, by up to a
quarter, and past that is refused. With no recipient entered, one
it cannot price or no FIL, it reserves 0.07 FIL, the most any message may pay,
and its fee basis says which of the three it is. The node must name the
wallet's network and its genesis before a build, a signature, a status read or
a broadcast.

**Replacing a pending send.** A pending message this wallet signed can be sped
up, paying the same recipient the same amount, or cancelled by a message of no
FIL to the wallet itself, at the same nonce. A node's pool takes a second
message at a nonce only at a gas premium a tenth above the first's and one
attoFIL more; the replacement offers a quarter and one more, as Lotus does,
than every message the wallet signed at that nonce, and no less than a fresh
estimate. A cancel can only be cancelled again. A nonce the chain has run, or
one with an earlier message missing from the node's pool, is refused. The
wallet's sends at one nonce settle together, as an EVM network's do. That a
message from outside the wallet used it is read from the chain 900 epochs below
the head, Lotus's finality: the first tipset whose state counts the nonce used
names the message. A node that no longer answers about that tipset proves
nothing, and the public ones go back 14 days.

**History.** Filfox's transfer list, fees aside; no failed transfer is listed.

**Test network.** Filecoin Calibration (`calibrationnet`).

## Tezos

**Keys.** A `tz1` Ed25519 account at SLIP-10 `m/44'/1729'/{account}'/0'`, as
Temple, Kukai and Umami derive it. A private key is also read as an `edsk…`
key: the seed, or the 64-byte key whose public half is checked.

**Transfers.** One transaction operation, with a reveal before it while the
account's key is unrevealed, forged here in the encoding of protocol 026
(Ushuaia2, `PtUSHuai…`) and signed over
BLAKE2b-256 of its watermarked bytes; the operation hash computed here must be
the node's. It pays `tz1` to `tz4` and `KT1` addresses (`tz5` is refused); an
unrevealed account's first transfer must go to a `tz` address. Gas and storage
come from simulating the operation (for an unrevealed account, the protocol's
fixed reveal and transfer gas and 257 bytes of storage to an empty account,
until signing simulates the batch), its fee from the protocol's minimal-fee
rule and 100 mutez more; the reviewed fee includes the most its storage can
burn (0.06425 XTZ to an empty account). A quote prices the transfer to the
recipient entered of the balance less the fee of a one-mutez transfer, so the
maximum's amount encodes no longer than the one priced; with no recipient
entered it prices one to an empty `tz` address, which a transfer to a contract
can exceed, and its fee basis says so. Before signing, the chain id, protocol,
branch, counter and reveal state are read again and the exact batch is
simulated with the signing key; a protocol switch at the next block refuses it.
The balance is the spendable one: staked tez are not counted.

**Another protocol.** Under a protocol core does not know, a transfer is built
and signed only where two of the network's nodes, or the only one there is,
state the same constants and forge the exact operations into the very bytes
core does, at the build and again at signing. A cost per byte or an origination
size above 026's, or an operation life over twice its 600 blocks, is refused;
the burn is reviewed at 026's cost, gas and storage limits are the lower of the
two, and an operation is held for no fewer than 600 blocks.

**Sends that never land.** A block includes an operation up to one level past
its branch's level plus `max_operations_ttl`. One no status read finds is
closed as failed, as expired, once a verified node's block two below its head
is at or past that level, and the source's counter in that block's state is
below the operation's. A counter that reached the
operation's leaves it pending. A signed operation's reservation is released,
and a rebroadcast of it refused, from that same block and level; signing and a
first broadcast are refused from that level at the node's head.

**History.** TzKT's transactions, one row per operation group, fees aside; a
failed send is listed at the amount it asked for.

**Test network.** Tezos Shadownet (chain id `NetXsqzbfFenSTS`, on mainnet's
protocol; Ghostnet is shut down). Evidence is in
[its audit](../audits/networks/notes.md#tezos-shadownet-2026-11-30).

**Not offered.** FA1.2 and FA2 tokens, staking and memos. Evidence is in
[the 2026-11-24 audit](../audits/networks/notes.md#tezos-support-evidence--2026-11-24).

## Starknet

**Keys.** Derived as Argent X derives it: the Ethereum key at
`m/44'/60'/0'/0/0` seeds a second BIP-32 tree whose
`m/44'/9004'/0'/0/{account}` key is ground into a Stark key. A private key is
the Stark key alone, up to 64 hex digits below the curve order.

**Accounts.** A Ready (Argent X) account of class 0.4.0 whose address is that
class deployed with the wallet's Stark key.

**Addresses.** Hex of at most 64 digits, with or without `0x` and its leading
zeros, below the address bound; one in mixed case must carry starknet.js's
checksum case. An address that fits in 20 bytes is refused: an account's
address is a hash, so such a value is an Ethereum address, which would pad
to an account no key controls.

**Transfers.** STRK and ERC-20 tokens in v3 invoke
transactions, hashed with Poseidon and signed with Stark ECDSA; an account not
yet deployed deploys itself in the same review, at the next nonce before the
transfer's. Resource bounds and prices carry half again the node's estimate and
are paid in STRK. A quote estimates the transfer of the token and amount
entered to the recipient entered, or to an address holding none of the token.
Where prices rose since the review, the bounds carry what it leaves of that
half above the prices; less than a quarter is refused.

**Replacing a pending send.** A pending transfer this wallet signed can be sped
up, paying the same recipient the same amount, or cancelled by a transfer of no
STRK to the wallet itself, at the same nonce. The sequencer takes a second
transaction at a nonce only when its tip and its highest L2 gas price are each
at least a tenth above the first's; the wallet signs no tip, and the
replacement's L2 gas price is a tenth above that of every transfer it signed at
that nonce, and no less than a fresh one. While the account is not deployed the
replacement carries its deployment again, raised alike. A cancel can only be
cancelled again, and a nonce already used is refused. The wallet's sends at one
nonce settle together, as an EVM network's do: that a transaction from outside
the wallet used it is read in the last block Ethereum has accepted
(`l1_accepted`). A transaction the sequencer rejected used no nonce and stays
pending, so it can be sent again or replaced.

**History.** None: no API Spectra speaks for Starknet serves address history,
built in or configured. The verified nodes serve balances, transfers and
finality.

**Test network.** Starknet Sepolia (`SN_SEPOLIA`, with mainnet's STRK contract
and account class).

**Not offered.** Another account class, a guardian, a changed owner key and
memos. Evidence is in [the 2026-11-24 audit](../audits/networks/notes.md#starknet-support-evidence--2026-11-24).

## Hedera

**Accounts.** A Hedera wallet is an existing account `0.0.N`: a key alone has
none. The account is found by its key on a verified mirror node, or named at
import, and accepted only when that one key is all it holds (key lists and
threshold keys are refused); a key that holds several accounts must name one.
Two mirror nodes must name the same account where the network has two, as
mainnet's built-in ones are; on the test network it is its one node's word, as
no free query of a consensus node returns an account's key. No phrase is
created for Hedera.

**Keys.** Ed25519 SLIP-10 `m/44'/3030'/0'/0'/{account}'` (default), ECDSA
`m/44'/3030'/0'/0/{account}` and EVM `m/44'/60'/0'/0/{account}`. A private key
is read as DER, and a bare 64-hex key is tried as Ed25519 and as ECDSA against
the network.

**Transfers.** A `CryptoTransfer` of HBAR whose fee bound is ten times the
$0.0001 base fee, in tinybars at the better of the current and next exchange
rates; or the reviewed bound where that is higher; a bound above 1 HBAR, from
the rate or the review, is refused. It is valid for 120 seconds from a start
set at signing a second before the earlier of the device's clock and a
verified mirror node's newest consensus time, refused when the two are more
than 30 seconds apart; a transfer that never lands is closed as failed, as expired, once
the device's clock is 60 seconds past its validity and a mirror node lists the
sender's transactions since its start without it, in an answer whose balance is
dated as far past. It is signed for three of the network's reviewed consensus
nodes (`core/data/hedera-nodes.toml`) and sent over gRPC TLS pinned to each
node's reviewed certificate hash, one node at a time: a busy or unreachable
one passes it to the next, and one that was sent it and gave no answer does
after five seconds, by when the others have heard of it and refuse a duplicate
free. A duplicate that still reaches consensus moves nothing and is charged a
second fee, within the same bound. The mirror node's address book adds hosts to
those nodes and none of its own; a node it lists under another certificate, as
after a rotation, is skipped, and the send fails only when none is left.
Refused at build and again before
signing: a recipient that does not exist, is deleted or requires its own
signature, a payment to the sender itself, and a balance below the amount and
the fee bound.

**Memos.** A memo of up to 100 bytes, with no zero byte. Hedera has no flag
that requires one. A scanned code's `memo` comes with its address.

**History.** The mirror node's crypto transfers net of the fee, and staking
rewards; no failed transfer is listed.

**Test network.** Hedera Testnet (ledger id `0x01` in account checksums, and the
first record file of its 2024-02-01 reset, which a later reset replaces until
Spectra's is updated).

**Not offered.** HTS tokens, staking, contracts and account creation.

Evidence for the Algorand, VeChainThor, Filecoin, Tezos, Starknet and Hedera
test networks is in [the 2026-11-30 audit](../audits/networks/notes.md#five-account-test-networks-2026-11-30).
