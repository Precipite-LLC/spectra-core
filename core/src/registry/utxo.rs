//! The Bitcoin family: address versions, consensus limits and Zcash upgrades.

use super::*;

/// How an account UTXO network's transparent transfer is built and signed:
/// the transaction format and the signature hash its inputs commit to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UtxoTransfer {
    /// Bitcoin's: the legacy signature hash for P2PKH and P2SH spends,
    /// BIP143 and BIP341 for native witness programs.
    Bitcoin,
    /// Bitcoin's, built by Litecoin's own stage beside MWEB.
    Litecoin,
    /// Peercoin's version 3, built by its own stage.
    Peercoin,
    /// P2PKH alone, under the legacy signature hash: Dogecoin, Dash.
    LegacyP2pkh,
    /// P2PKH under BIP143 with SIGHASH_FORKID and this fork id: Bitcoin
    /// Gold's 79, and 0 on Bitcoin Cash, Bitcoin SV and eCash, whose replay
    /// protection is the flag alone.
    ForkId(u32),
    /// Zcash's transparent V5 under ZIP-244, built in the network upgrade
    /// the network is in.
    Zcash,
    /// Decred's regular-tree transaction.
    Decred,
    /// Kaspa's version-0 transaction of Schnorr P2PK inputs.
    Kaspa,
}

/// What a network's nodes do with a transaction spending a coin that one in
/// their mempool already spends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UtxoReplacement {
    /// They take it in the other's place where the other signals for it
    /// (BIP-125: a sequence below 0xfffffffe, as every send here has) and it
    /// pays the fees of all it evicts and `relay_per_kvb`, in the network's
    /// smallest unit, for each 1,000 virtual bytes of its own.
    ByFee { relay_per_kvb: u64 },
    /// They refuse it and keep the first they saw, so it reaches a block
    /// only once none of them holds that one.
    FirstSeen,
    /// They take it in the other's place only when it is submitted as a
    /// replacement, and where it pays more for each gram of its mass
    /// ([`crate::send::kaspa::replacement_fee`]).
    AsReplacement,
}

impl Chain {
    /// How a transparent transfer on this network is built and signed;
    /// `None` on a network that is not an account UTXO network.
    pub(crate) fn utxo_transfer(self) -> Option<UtxoTransfer> {
        Some(match self.mainnet_counterpart() {
            Self::Bitcoin | Self::Qtum | Self::FractalBitcoin | Self::Digibyte => {
                UtxoTransfer::Bitcoin
            }
            Self::Litecoin => UtxoTransfer::Litecoin,
            Self::Peercoin => UtxoTransfer::Peercoin,
            Self::Dogecoin | Self::Dash => UtxoTransfer::LegacyP2pkh,
            Self::BitcoinCash | Self::BitcoinSV | Self::Ecash => UtxoTransfer::ForkId(0),
            Self::BitcoinGold => UtxoTransfer::ForkId(79),
            Self::Zcash => UtxoTransfer::Zcash,
            Self::Decred => UtxoTransfer::Decred,
            Self::Kaspa => UtxoTransfer::Kaspa,
            _ => return None,
        })
    }

    /// The fork id a network's SIGHASH_FORKID signatures carry, where they
    /// carry one.
    pub(crate) fn sighash_fork_id(self) -> Option<u32> {
        match self.utxo_transfer() {
            Some(UtxoTransfer::ForkId(fork_id)) => Some(fork_id),
            _ => None,
        }
    }

    /// Whether a wallet's signature here commits every output its
    /// transaction spends (SIGHASH_UTXOS, CHIP-2022-02): Bitcoin Cash's,
    /// which its nodes take since May 2023. Bitcoin SV and eCash have no such
    /// hash type, so none of them takes a transaction signed with it. A
    /// multisig session's is signed without it, as Bitcoin Cash Node's PSBTs
    /// are.
    pub(crate) fn signs_spent_outputs(self) -> bool {
        self.mainnet_counterpart() == Self::BitcoinCash
    }

    /// The other networks a coin this one confirmed in block `height` is on
    /// too: Bitcoin Cash, Bitcoin SV and eCash are one chain to the blocks
    /// they split after, 556,766 (Bitcoin Cash and SV) and 661,647 (Bitcoin
    /// Cash and eCash; Bitcoin ABC's `magneticAnomalyHeight` and
    /// `axionHeight`). All three check SIGHASH_ALL|FORKID with fork id 0 and
    /// the same preimage, so a transaction signed under it alone
    /// ([`Self::signs_spent_outputs`]) and spending only such coins is valid
    /// on every one that still holds them and takes its outputs.
    pub(crate) fn networks_sharing(self, height: u64) -> &'static [Chain] {
        const SV_SPLIT: u64 = 556_766;
        const ECASH_SPLIT: u64 = 661_647;
        match self {
            Self::BitcoinCash if height <= SV_SPLIT => &[Self::BitcoinSV, Self::Ecash],
            Self::BitcoinCash if height <= ECASH_SPLIT => &[Self::Ecash],
            Self::BitcoinSV if height <= SV_SPLIT => &[Self::BitcoinCash, Self::Ecash],
            Self::Ecash if height <= SV_SPLIT => &[Self::BitcoinCash, Self::BitcoinSV],
            Self::Ecash if height <= ECASH_SPLIT => &[Self::BitcoinCash],
            _ => &[],
        }
    }

    /// Legacy output address versions: P2PKH, followed by accepted P2SH aliases.
    pub(crate) fn fixed_utxo_address_versions(self) -> Result<(u8, &'static [u8]), RegistryError> {
        match self {
            Self::Bitcoin => Ok((0x00, &[0x05])),
            Self::BitcoinTestnet | Self::BitcoinTestnet4 | Self::BitcoinSignet => {
                Ok((0x6f, &[0xc4]))
            }
            Self::BitcoinCash => Ok((0x00, &[0x05])),
            Self::BitcoinCashTestnet => Ok((0x6f, &[0xc4])),
            // Since Genesis, BSV's consensus refuses a transaction with a P2SH
            // output (`bad-txns-vout-p2sh` in bitcoin-sv's validation.cpp).
            Self::BitcoinSV => Ok((0x00, &[])),
            Self::BitcoinSVTestnet => Ok((0x6f, &[])),
            Self::Dogecoin => Ok((0x1e, &[0x16])),
            Self::DogecoinTestnet => Ok((0x71, &[0xc4])),
            Self::Litecoin => Ok((0x30, &[0x32, 0x05])),
            Self::LitecoinTestnet => Ok((0x6f, &[0x3a, 0xc4])),
            Self::Dash => Ok((0x4c, &[0x10])),
            Self::DashTestnet => Ok((0x8c, &[0x13])),
            Self::BitcoinGold => Ok((0x26, &[0x17])),
            Self::Peercoin => Ok((0x37, &[0x75])),
            Self::PeercoinTestnet => Ok((0x6f, &[0xc4])),
            // Qtum Core chainparams: `Q…` and `M…`.
            Self::Qtum => Ok((0x3a, &[0x32])),
            // Fractal's chainparams keep Bitcoin's versions.
            Self::FractalBitcoin => Ok((0x00, &[0x05])),
            // DigiByte Core: `D…`, `S…`, and the `3…` P2SH its nodes still
            // decode as SCRIPT_ADDRESS_OLD.
            Self::Digibyte => Ok((0x1e, &[0x3f, 0x05])),
            _ => Err(self.not_in("Base58 UTXO")),
        }
    }

    /// Decred's two-byte address versions, `(P2PKH, P2SH)`, from dcrd's
    /// chaincfg: secp256k1 ECDSA pubkey hash (`Ds`/`Ts`) and script hash
    /// (`Dc`/`Tc`).
    pub(crate) fn decred_address_versions(self) -> Result<([u8; 2], [u8; 2]), RegistryError> {
        match self {
            Self::Decred => Ok(([0x07, 0x3f], [0x07, 0x1a])),
            Self::DecredTestnet => Ok(([0x0f, 0x21], [0x0e, 0xfc])),
            _ => Err(self.not_in("Decred")),
        }
    }

    /// A wallet on this chain is a BIP-44 account rather than one address:
    /// a phrase wallet stores its account public key, a gap scan finds the
    /// receive and change addresses it has used, receive addresses rotate,
    /// its balance and history sum every one of them, and a send spends from
    /// each with that address's own key. A private-key or watched-address
    /// wallet is the account's one address.
    pub fn uses_account_utxo(self) -> bool {
        self.utxo_transfer().is_some()
    }

    /// Whether the network's outputs can carry inscriptions and runes beside
    /// the coin, which a plain send would hand to its recipient or the fee:
    /// Bitcoin, its test networks and Fractal Bitcoin. A send there spends
    /// only the coins an Ordinals indexer lists as carrying nothing else.
    pub fn carries_ordinals(self) -> bool {
        matches!(
            self.mainnet_counterpart(),
            Self::Bitcoin | Self::FractalBitcoin
        )
    }

    /// The most an output that may be an inscription's postage holds on a
    /// network whose outputs carry inscriptions while no indexer core reads
    /// lists which; `None` elsewhere. No send spends an output this small
    /// there. It is a guess from the value alone: an inscription in a larger
    /// output is not seen, and a payment this small is held back with them.
    ///
    /// Litecoin's `ord` (ord-litecoin's `TARGET_POSTAGE` and `MAX_POSTAGE`)
    /// puts an inscription in 10,000 litoshis and leaves an output of up to
    /// 20,000 as it is when it sends one. The Doginals inscriber
    /// (doginals.js) puts one in 100,000 koinu, below the 1,000,000 of
    /// [`Self::relay_dust_threshold`], under which no send here pays an
    /// output, so all below that is held back.
    pub(crate) fn inscription_postage_limit(self) -> Option<u64> {
        match self.mainnet_counterpart() {
            Self::Litecoin => Some(20_000),
            Self::Dogecoin => Some(999_999),
            _ => None,
        }
    }

    /// Whether a send chooses its coins and takes a fee rate, a pending send
    /// is sped up by a replacement and a pending coin by a child, and a
    /// payment carries `OP_RETURN` text: Bitcoin and its test networks.
    pub fn takes_utxo_send_options(self) -> bool {
        self.mainnet_counterpart() == Self::Bitcoin
    }

    /// How this network's nodes meet a cancel of a pending send, one that
    /// spends the same coins back to the wallet, by the defaults of its node
    /// software; `None` where core builds none. Whatever they do, a block
    /// holds only one of the two.
    ///
    /// By fee: Bitcoin Core before 29.1, whose `DEFAULT_INCREMENTAL_RELAY_FEE`
    /// is 1,000 sat per 1,000 vB (100 since), and Fractal Bitcoin's, the same
    /// or 100 by release; Bitcoin Gold's, 1,000; Dogecoin's, 10,000 koinu
    /// (`DEFAULT_ENABLE_REPLACEMENT` is true there); DigiByte's and Qtum's,
    /// 10,000. First seen: Litecoin, whose `DEFAULT_ENABLE_REPLACEMENT` is
    /// false; Dash, Bitcoin Cash Node, Bitcoin SV, Bitcoin ABC (eCash) and
    /// Peercoin, which answer `txn-mempool-conflict` to any such
    /// transaction; and Decred, whose dcrd refuses one in
    /// `checkPoolDoubleSpend`. As a replacement: Kaspa, whose rusty-kaspa
    /// takes one over `submit_transaction_replacement` alone
    /// (`RbfPolicy::Mandatory`). None: a Zcash send expires.
    pub(crate) fn utxo_replacement(self) -> Option<UtxoReplacement> {
        Some(match self.mainnet_counterpart() {
            Self::Bitcoin | Self::FractalBitcoin | Self::BitcoinGold => UtxoReplacement::ByFee {
                relay_per_kvb: 1_000,
            },
            Self::Dogecoin | Self::Digibyte | Self::Qtum => UtxoReplacement::ByFee {
                relay_per_kvb: 10_000,
            },
            Self::Litecoin
            | Self::Dash
            | Self::BitcoinCash
            | Self::BitcoinSV
            | Self::Ecash
            | Self::Peercoin
            | Self::Decred => UtxoReplacement::FirstSeen,
            Self::Kaspa => UtxoReplacement::AsReplacement,
            _ => return None,
        })
    }

    /// Whether this network's nodes take one transaction in the place of
    /// another by fee ([`Self::utxo_replacement`]), so that every input of a
    /// send signals for it.
    pub(crate) fn replaces_by_fee(self) -> bool {
        matches!(self.utxo_replacement(), Some(UtxoReplacement::ByFee { .. }))
    }

    /// The prefix of the silent payment addresses (BIP-352) a send on this
    /// network pays: `sp` on Bitcoin, `tsp` on its test networks.
    pub(crate) fn silent_payment_hrp(self) -> Option<&'static str> {
        match self {
            Self::Bitcoin => Some("sp"),
            Self::BitcoinTestnet | Self::BitcoinTestnet4 | Self::BitcoinSignet => Some("tsp"),
            _ => None,
        }
    }

    /// Peercoin Core amount.h: amount range sanity bound, not a supply cap.
    pub(crate) fn peercoin_max_money(self) -> Result<u64, RegistryError> {
        match self.mainnet_counterpart() {
            Self::Peercoin => Ok(21_000_000 * 1_000_000),
            _ => Err(self.not_in("Peercoin")),
        }
    }

    /// The smallest output a send pays or keeps as change: Peercoin Core's
    /// `MIN_TXOUT_AMOUNT`, 0.01 PPC. Consensus asks it only of transactions
    /// before version 3 (`CheckTransaction`) and no relay rule asks it of
    /// one; it is what the node calls dust (`IsDust`) and what its own
    /// wallet refuses to pay or keep, whatever the version.
    pub(crate) fn peercoin_min_output_units(self) -> Result<u64, RegistryError> {
        match self.mainnet_counterpart() {
            Self::Peercoin => Ok(10_000),
            _ => Err(self.not_in("Peercoin")),
        }
    }

    pub(crate) fn peercoin_min_fee_units(self) -> Result<u64, RegistryError> {
        match self.mainnet_counterpart() {
            Self::Peercoin => Ok(1_000),
            _ => Err(self.not_in("Peercoin")),
        }
    }

    /// Consensus fees charge complete serialized bytes, including witness bytes.
    pub(crate) fn peercoin_fee_per_kb_units(self) -> Result<u64, RegistryError> {
        match self.mainnet_counterpart() {
            Self::Peercoin => Ok(10_000),
            _ => Err(self.not_in("Peercoin")),
        }
    }

    /// The confirmations a coinbase or coinstake output needs before it can
    /// be spent, where an indexer lists immature ones among an address's
    /// spendable outputs: Peercoin's, Qtum's 2,000 (Qtum Core's
    /// `nRBTCoinbaseMaturity` since its block time was cut to 32 seconds at
    /// height 845,000) and eCash's 100 (Bitcoin ABC's `COINBASE_MATURITY`).
    pub(crate) fn generated_output_maturity(self) -> Result<u32, RegistryError> {
        match self {
            Self::Peercoin => Ok(500),
            Self::PeercoinTestnet => Ok(60),
            Self::Qtum => Ok(2_000),
            Self::Ecash => Ok(100),
            _ => Err(self.not_in("maturing-reward UTXO")),
        }
    }

    /// Whether the network's staking rewards mature and may pay a key
    /// rather than an address (Peercoin, Qtum), so that an output's script
    /// and maturity are read from its transaction.
    pub(crate) fn matures_staking_rewards(self) -> bool {
        matches!(self.mainnet_counterpart(), Self::Peercoin | Self::Qtum)
    }

    /// Whether the network's outputs can carry a CashToken (CHIP-2022-02):
    /// Bitcoin Cash and its test network.
    pub(crate) fn carries_cash_tokens(self) -> bool {
        self.mainnet_counterpart() == Self::BitcoinCash
    }

    /// Whether a send reads an output paying `script_pubkey` from its
    /// hash-verified transaction rather than take the indexer's word for its
    /// amount: wherever a signature spending it would not commit to the
    /// amount, so that one the indexer understated would go to the fee, on a
    /// network whose staking rewards mature, and on Bitcoin Cash, where an
    /// output of the address may carry a CashToken: its script field is then
    /// the address's script behind the token's prefix
    /// ([`super::cash_token`]), which the signature commits and no listing
    /// shows. Bitcoin's legacy
    /// signature hash, which P2PKH and P2SH spend under on the Bitcoin-format
    /// networks and every spend on Dogecoin, Dash and Peercoin, commits no
    /// amount, and nor does Decred's; BIP143's and BIP341's commit a native
    /// witness program's, and BIP143 with a fork id (Bitcoin Cash, Bitcoin
    /// SV, Bitcoin Gold, eCash), ZIP-244 (Zcash) and Kaspa's every input's.
    pub(crate) fn reads_outputs_from_transactions(self, script_pubkey: &[u8]) -> bool {
        self.matures_staking_rewards()
            || self.carries_cash_tokens()
            || match self.utxo_transfer() {
                Some(UtxoTransfer::LegacyP2pkh | UtxoTransfer::Decred) => true,
                Some(UtxoTransfer::Bitcoin | UtxoTransfer::Litecoin) => {
                    !bitcoin::Script::from_bytes(script_pubkey).is_witness_program()
                }
                _ => false,
            }
    }

    /// Whether each coin a transaction takes is read from its own transaction
    /// once it is chosen, before the send is stored or a cosigner signs:
    /// where a signature commits the amount of its own input alone, so that
    /// two signings of the same coins, each with another one's amount
    /// understated, join into one valid transaction that pays the difference
    /// in fees (CVE-2020-14199). A network whose listed outputs are all read
    /// so already ([`Self::reads_outputs_from_transactions`]) needs no second
    /// read, and ZIP-244 (Zcash) commits every amount.
    pub(crate) fn proves_chosen_coins(self) -> bool {
        matches!(
            self.utxo_transfer(),
            Some(
                UtxoTransfer::Bitcoin
                    | UtxoTransfer::Litecoin
                    | UtxoTransfer::ForkId(_)
                    | UtxoTransfer::Kaspa
            )
        ) && !self.matures_staking_rewards()
            && !self.carries_cash_tokens()
    }

    /// The hash of the network's genesis block, as an indexer names the
    /// block at height 0.
    pub(crate) fn genesis_block_hash(self) -> Result<String, RegistryError> {
        match self {
            Self::Litecoin => {
                Ok("12a765e31ffd4059bada1e25190f6e98c99d9714d334efa41a195a7e7e04bfe2".into())
            }
            Self::LitecoinTestnet => {
                Ok("4966625a4b2851d9fdee139e56211a0d88575f59ed816ff5e6a63deb4e3e29a0".into())
            }
            Self::Zcash | Self::ZcashTestnet => self.zcash_genesis().map(str::to_string),
            // Qtum Core's and DigiByte Core's chainparams.
            Self::Qtum => {
                Ok("000075aef83cf2853580f8ae8ce6f8c3096cfa21d98334d6e3f95e5582ed986c".into())
            }
            Self::Digibyte => {
                Ok("7497ea1b465eb39f1c8f507bc877078fe016d6fcb6dfad3a64c98dcc6e1e8496".into())
            }
            // Dogecoin Core's and Dash Core's chainparams.
            Self::Dogecoin => {
                Ok("1a91e3dace36e2be3bf030a65679fe821aa1d6ef92e7c9902eb318182c355691".into())
            }
            Self::DogecoinTestnet => {
                Ok("bb0a78264637406b6360aad926284d544d7049f45189db5664f3c4d07350559e".into())
            }
            Self::Dash => {
                Ok("00000ffd590b1485b3caadc19b22e6379c733355108f107a430458cdf3407ab6".into())
            }
            Self::DashTestnet => {
                Ok("00000bafbc94add76cb75e2ec92894837288a481e5c005f6563d91623bf8bc2c".into())
            }
            _ => self
                .bitcoin_network()
                .map(|network| {
                    bitcoin::blockdata::constants::genesis_block(network)
                        .block_hash()
                        .to_string()
                })
                .ok_or_else(|| self.not_in("Bitcoin, Litecoin, Dogecoin, Dash or Zcash")),
        }
    }

    /// The block whose hash tells this network apart from every other an
    /// indexer of its API could serve, as `(height, hash)`: what a UTXO
    /// indexer is checked against before core sends it anything else.
    ///
    /// Usually the genesis block. Fractal Bitcoin, eCash, Bitcoin Cash and
    /// Bitcoin Gold start from Bitcoin's genesis block, so theirs is a later
    /// one: Fractal's block 1 (its chainparams' `BIP34Hash`), eCash's block
    /// 896,800 (Bitcoin ABC's assumeutxo snapshot, after its 2020 split from
    /// Bitcoin Cash), Bitcoin Cash's block 661,648 (the first after that
    /// split) and its testnet's block 1,421,482, and Bitcoin Gold's block
    /// 640,650, the last three from Bitcoin Cash Node's and BTCGPU's
    /// checkpoints. Every signet starts from one genesis block, whatever
    /// challenge its blocks are signed for (BIP-325): the default one's is
    /// its block 160,000 (Bitcoin Core's assumeutxo snapshot).
    /// Bitcoin's own is its block 1, so a Fractal indexer, which names
    /// Bitcoin's genesis block, is not taken for a Bitcoin one.
    pub(crate) fn identity_block(self) -> Result<(u64, String), RegistryError> {
        Ok(match self {
            Self::Bitcoin => (
                1,
                "00000000839a8e6886ab5951d76f411475428afc90947ee320161bbf18eb6048".into(),
            ),
            Self::FractalBitcoin => (
                1,
                "00000000000000005a5c13fe33f6717c7ad81fc8837ae75e4693c16acbdd0f66".into(),
            ),
            Self::Ecash => (
                896_800,
                "0000000000000000297efb200794348b44bff4bfb31716cf64dc45bac0a251ea".into(),
            ),
            Self::BitcoinCash => (
                661_648,
                "0000000000000000029e471c41818d24b8b74c911071c4ef0b4a0509f9b5a8ce".into(),
            ),
            Self::BitcoinCashTestnet => (
                1_421_482,
                "0000000023e0680a8a062b3cc289a4a341124ce7fcb6340ede207e194d73b60a".into(),
            ),
            Self::BitcoinGold => (
                640_650,
                "000000059ec8884fa4fbbdbe46c09cfb4ecba281dfa2351a05084e817c1200ae".into(),
            ),
            Self::BitcoinSignet => (
                160_000,
                "0000003ca3c99aff040f2563c2ad8f8ec88bd0fd6b8f0895cfaf1ef90353a62c".into(),
            ),
            _ => (0, self.genesis_block_hash()?),
        })
    }

    /// The lowest fee rate, in sat/vB, a send on the network pays, whatever
    /// an indexer estimates: Qtum Core's and DigiByte Core's
    /// `DEFAULT_MIN_RELAY_TX_FEE` (400,000 and 100,000 per virtual kilobyte),
    /// and 1 on Fractal, the least its mempool recommends.
    pub(crate) fn min_fee_rate(self) -> Option<u64> {
        match self.mainnet_counterpart() {
            Self::Qtum => Some(400),
            Self::Digibyte => Some(100),
            Self::FractalBitcoin => Some(1),
            _ => None,
        }
    }

    /// Whether a send on the network is priced at its indexers' fee rate:
    /// Bitcoin's, Fractal's and DigiByte's, and Litecoin's MWEB quote. Every
    /// other UTXO network pays the registry's fee, Qtum at
    /// [`Chain::min_fee_rate`] since its Blockbook estimates zero.
    pub(crate) fn reads_indexer_fee_rate(self) -> bool {
        matches!(
            self.mainnet_counterpart(),
            Self::Bitcoin | Self::FractalBitcoin | Self::Digibyte | Self::Litecoin
        )
    }

    pub(crate) fn litecoin_max_money(self) -> Result<u64, RegistryError> {
        match self {
            Self::Litecoin | Self::LitecoinTestnet => Ok(84_000_000 * 100_000_000),
            _ => Err(self.not_in("Litecoin")),
        }
    }

    /// Litecoin Core's default dust relay fee, in litoshis per virtual kilobyte.
    pub(crate) fn litecoin_dust_relay_fee_per_kvb(self) -> Result<u64, RegistryError> {
        match self {
            Self::Litecoin | Self::LitecoinTestnet => Ok(30_000),
            _ => Err(self.not_in("Litecoin")),
        }
    }

    pub(crate) fn fixed_utxo_segwit_hrp(self) -> Option<&'static str> {
        match self {
            Self::Bitcoin => Some("bc"),
            Self::BitcoinTestnet | Self::BitcoinTestnet4 | Self::BitcoinSignet => Some("tb"),
            Self::Litecoin => Some("ltc"),
            Self::LitecoinTestnet => Some("tltc"),
            Self::BitcoinGold => Some("btg"),
            Self::Peercoin => Some("pc"),
            Self::PeercoinTestnet => Some("tpc"),
            Self::Qtum => Some("qc"),
            Self::FractalBitcoin => Some("bc"),
            Self::Digibyte => Some("dgb"),
            _ => None,
        }
    }

    /// Zcash's two-byte transparent P2PKH version (`t1…` on mainnet, `tm…` on
    /// testnet), from zcashd's chainparams.
    pub(crate) fn zcash_transparent_p2pkh_version(self) -> Result<[u8; 2], RegistryError> {
        match self {
            Self::Zcash => Ok([0x1c, 0xb8]),
            Self::ZcashTestnet => Ok([0x1d, 0x25]),
            _ => Err(self.not_in("Zcash")),
        }
    }

    /// The human-readable part of a Kaspa address (`kaspa:`, `kaspatest:`).
    pub(crate) fn kaspa_address_hrp(self) -> Result<&'static str, RegistryError> {
        match self {
            Self::Kaspa => Ok("kaspa"),
            Self::KaspaTestnet => Ok("kaspatest"),
            _ => Err(self.not_in("Kaspa")),
        }
    }

    pub(crate) fn cashaddr_prefix(self) -> Option<&'static str> {
        match self {
            Self::BitcoinCash => Some("bitcoincash"),
            Self::BitcoinCashTestnet => Some("bchtest"),
            Self::Ecash => Some("ecash"),
            _ => None,
        }
    }

    pub(crate) fn fixed_utxo_supports_witness(self, version: u8, program_length: usize) -> bool {
        let segwit = version == 0 && matches!(program_length, 20 | 32);
        let taproot = version == 1 && program_length == 32;
        match self.mainnet_counterpart() {
            // Fractal enforces Taproot from its block 1; DigiByte buried its
            // activation at height 21,168,000. Qtum's deployment has no
            // timeout and was active from its `min_activation_height`,
            // 2,080,512: blocks signalled for it (bit 2) up to the one before
            // and none after, and Qtum Core checks every block under it.
            Self::Bitcoin
            | Self::Litecoin
            | Self::Peercoin
            | Self::FractalBitcoin
            | Self::Digibyte
            | Self::Qtum => segwit || taproot,
            // BTCGPU's deployment timed out on 2021-08-11 with no block seen
            // signalling for it, so an output of version 1 is anyone's there.
            Self::BitcoinGold => segwit,
            _ => false,
        }
    }

    /// The smallest output paying `script` that an account UTXO network
    /// relays, in its smallest unit: a recipient amount below it is refused,
    /// and change below it joins the fee.
    ///
    /// Most nodes keep Bitcoin Core's `GetDustThreshold`: the bytes that
    /// create the output and spend it, 67 to spend a witness program and 148
    /// any other script, at the node's `DUST_RELAY_TX_FEE`. That rate is 3 a
    /// byte on Bitcoin, Fractal Bitcoin, Bitcoin Gold, Dash, Bitcoin Cash
    /// Node and Bitcoin ABC, 30 on DigiByte and 400 on Qtum, so 546 for P2PKH
    /// at 3, 540 for P2SH, 330 for P2WSH and P2TR and 294 for P2WPKH.
    ///
    /// The others have one threshold for every script. Dogecoin Core's is its
    /// dust limit of 0.01 DOGE (policy.h `DEFAULT_DUST_LIMIT`), below which an
    /// output pays that much again in fee and, below a tenth of it, is not
    /// relayed at all; bitcoin-sv relays any output of a satoshi and zcashd
    /// one of 54 zatoshis, where 546 is kept.
    pub(crate) fn relay_dust_threshold(self, script: &[u8]) -> Result<u64, RegistryError> {
        let per_byte = match self.mainnet_counterpart() {
            Self::Bitcoin
            | Self::FractalBitcoin
            | Self::BitcoinGold
            | Self::Dash
            | Self::BitcoinCash
            | Self::Ecash => 3,
            Self::Digibyte => 30,
            Self::Qtum => 400,
            Self::BitcoinSV | Self::Zcash => return Ok(546),
            Self::Dogecoin => return Ok(1_000_000),
            Self::Decred => return Ok(6_030),
            Self::Kaspa => return Ok(1_000),
            _ => return Err(self.not_in("account UTXO")),
        };
        Ok(bitcoin::Script::from_bytes(script)
            .minimal_non_dust_custom(bitcoin::FeeRate::from_sat_per_vb_unchecked(per_byte))
            .to_sat())
    }

    /// The consensus parameters librustzcash builds and scans this network
    /// with: its upgrade schedule is the one schedule Spectra uses.
    pub(crate) fn zcash_network(self) -> Result<zcash_protocol::consensus::Network, RegistryError> {
        match self {
            Self::Zcash => Ok(zcash_protocol::consensus::Network::MainNetwork),
            Self::ZcashTestnet => Ok(zcash_protocol::consensus::Network::TestNetwork),
            _ => Err(self.not_in("Zcash")),
        }
    }

    /// The consensus branch at `height`, from librustzcash's upgrade schedule.
    /// Before NU5 no V5 transaction is valid, so there is none to build for.
    pub(crate) fn zcash_consensus_branch(self, height: u32) -> Result<u32, RegistryError> {
        use zcash_protocol::consensus::{BlockHeight, BranchId, NetworkUpgrade, Parameters};
        let network = self.zcash_network()?;
        if !network.is_nu_active(NetworkUpgrade::Nu5, BlockHeight::from_u32(height)) {
            return Err(RegistryError::ZcashV5Inactive(height));
        }
        Ok(u32::from(BranchId::for_height(
            &network,
            BlockHeight::from_u32(height),
        )))
    }

    /// Refuse `height`, one a server states, under an upgrade that has not
    /// begun by `now`, this device's clock in Unix seconds: a transaction
    /// signed for its branch would be refused now and valid once it begins.
    /// The newest upgrade of librustzcash's schedule begins at the time of
    /// its first block, and one a later version adds does not compile here
    /// until it is given the earliest it can begin.
    pub(crate) fn zcash_upgrade_begun(self, height: u32, now: i64) -> Result<(), RegistryError> {
        use zcash_protocol::consensus::{BlockHeight, BranchId as Branch};
        let begins = match Branch::for_height(&self.zcash_network()?, BlockHeight::from_u32(height))
        {
            Branch::Sprout
            | Branch::Overwinter
            | Branch::Sapling
            | Branch::Blossom
            | Branch::Heartwood
            | Branch::Canopy
            | Branch::Nu5
            | Branch::Nu6
            | Branch::Nu6_1
            | Branch::Nu6_2
            | Branch::Nu6_3 => return Ok(()),
            Branch::Nu7 if self == Self::ZcashTestnet => 1_791_138_105,
            Branch::Nu7 => 1_793_932_442,
        };
        if now < begins {
            return Err(RegistryError::ZcashUpgradeAhead(height));
        }
        Ok(())
    }

    /// The height a transaction built on `tip` expires at, as librustzcash
    /// sets one: the next block's height plus its branch's default expiry
    /// delta (40 blocks, 120 from NU7), brought back below a later upgrade,
    /// under which a transaction signed for this branch is invalid.
    pub(crate) fn zcash_expiry_height(self, tip: u32) -> Result<u32, RegistryError> {
        use zcash_primitives::transaction::builder::default_tx_expiry_delta;
        use zcash_protocol::consensus::{BlockHeight, BranchId};
        /// ZIP 203's bound on `nExpiryHeight`.
        const MAX_EXPIRY_HEIGHT: u32 = 499_999_999;
        let network = self.zcash_network()?;
        let next = tip.saturating_add(1);
        let branch = self.zcash_consensus_branch(next)?;
        let mut expiry = next.saturating_add(default_tx_expiry_delta(BranchId::for_height(
            &network,
            BlockHeight::from_u32(next),
        )));
        if expiry > MAX_EXPIRY_HEIGHT {
            return Err(RegistryError::ZcashExpiryOutOfRange(tip));
        }
        while self.zcash_consensus_branch(expiry)? != branch {
            expiry -= 1;
        }
        Ok(expiry)
    }

    pub(crate) fn zcash_genesis(self) -> Result<&'static str, RegistryError> {
        match self {
            Self::Zcash => Ok("00040fe8ec8471911baa1db1266ea15dd06b4a8a5c453883c000b031973dce08"),
            Self::ZcashTestnet => {
                Ok("05a60a92d99d85997cce3b87616c089f6124d7342af37106edc76126334a2c38")
            }
            _ => Err(self.not_in("Zcash")),
        }
    }

    /// Encode a discovered public child using this chain's supported address format.
    pub(crate) fn encode_discovery_address(
        self,
        key: &secp256k1::PublicKey,
        script: crate::derivation::types::BitcoinScriptType,
    ) -> Result<String, crate::derivation::error::DerivationError> {
        use crate::derivation::bitcoin::encode_address;
        use crate::derivation::error::DerivationError;
        use crate::derivation::types::BitcoinScriptType;
        match self {
            Self::Bitcoin
            | Self::BitcoinTestnet
            | Self::BitcoinTestnet4
            | Self::BitcoinSignet
            | Self::Peercoin
            | Self::PeercoinTestnet
            | Self::Qtum
            | Self::FractalBitcoin
            | Self::Digibyte => encode_address(self, script, key),
            Self::BitcoinCash
            | Self::BitcoinCashTestnet
            | Self::BitcoinSV
            | Self::BitcoinSVTestnet
            | Self::Dogecoin
            | Self::DogecoinTestnet
            | Self::BitcoinGold
            | Self::Dash
            | Self::DashTestnet
            | Self::Ecash => encode_address(self, BitcoinScriptType::P2pkh, key),
            Self::Litecoin | Self::LitecoinTestnet => {
                crate::derivation::litecoin::encode_litecoin_address(self, script, key)
            }
            Self::Zcash | Self::ZcashTestnet => Ok(crate::derivation::zcash::zcash_p2pkh_addr(
                self.zcash_transparent_p2pkh_version()?,
                key,
            )),
            Self::Decred | Self::DecredTestnet => crate::derivation::decred::encode_decred_p2pkh(
                self,
                &crate::derivation::decred::dcr_hash160(&key.serialize()),
            ),
            Self::Kaspa | Self::KaspaTestnet => crate::derivation::kaspa::encode_kaspa_address(
                0,
                &key.x_only_public_key().0.serialize(),
                self.kaspa_address_hrp()?,
            ),
            _ => Err(DerivationError::invalid(
                "chain does not support UTXO discovery",
            )),
        }
    }

    /// Whether a wallet account on this network spends from its addresses
    /// of witness `version`: native and nested P2WPKH for 0, a Taproot key
    /// path for 1. Its account signer signs them, and the network has them.
    pub(crate) fn account_spends_witness(self, version: u8) -> bool {
        match self.mainnet_counterpart() {
            Self::Bitcoin | Self::Peercoin | Self::FractalBitcoin | Self::Digibyte => version <= 1,
            Self::Litecoin | Self::Qtum => version == 0,
            _ => false,
        }
    }

    /// The rust-bitcoin network a Bitcoin chain is; `None` off Bitcoin.
    pub(crate) fn bitcoin_network(self) -> Option<bitcoin::Network> {
        match self {
            Chain::Bitcoin => Some(bitcoin::Network::Bitcoin),
            Chain::BitcoinTestnet => Some(bitcoin::Network::Testnet),
            Chain::BitcoinTestnet4 => Some(bitcoin::Network::Testnet4),
            Chain::BitcoinSignet => Some(bitcoin::Network::Signet),
            _ => None,
        }
    }

    /// The script a UTXO multisig account pays its `sortedmulti` through:
    /// P2WSH on Bitcoin and Litecoin, P2SH on Bitcoin Cash and Dogecoin,
    /// which have no SegWit.
    pub(crate) fn utxo_multisig_script(
        self,
    ) -> Option<crate::derivation::multisig::UtxoMultisigScript> {
        use crate::derivation::multisig::UtxoMultisigScript;
        match self.mainnet_counterpart() {
            Self::Bitcoin | Self::Litecoin => Some(UtxoMultisigScript::Wsh),
            Self::BitcoinCash | Self::Dogecoin => Some(UtxoMultisigScript::Sh),
            _ => None,
        }
    }

    /// Whether this network's wallets write their accounts as output
    /// descriptors (BIP-380): a multisig account and a watched single-key
    /// account are both read from one.
    pub(crate) fn reads_descriptors(self) -> bool {
        self.utxo_multisig_script().is_some()
    }
}
