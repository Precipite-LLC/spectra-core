//! Durable, secret-free transaction artifacts. Protocol fields stay typed.

use crate::amount::units_u128;
use crate::send::error::SendError;
use serde::{Deserialize, Serialize};

/// Wallet-owned account UTXO source, kept with each reviewed input so signing
/// derives the exact key and checks ownership again after a restart.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct UtxoSendSource {
    pub address: String,
    pub derivation_path: Option<String>,
    pub script_pubkey: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UtxoPreparedInput {
    pub source: UtxoSendSource,
    pub utxo: crate::api::utxo::UtxoInput,
    /// The block it was confirmed in, where the account's indexer says.
    pub height: Option<u64>,
}

impl UtxoPreparedInput {
    /// Whether the coin pays its source's script: with `tokens`, on a
    /// network that carries CashTokens, behind any the coin holds.
    pub(crate) fn pays_source(&self, tokens: bool) -> bool {
        let field = self.utxo.script_pubkey.as_slice();
        let script = if tokens {
            crate::registry::cash_token::locking_script(field)
        } else {
            Some(field)
        };
        script == Some(self.source.script_pubkey.as_slice())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PreparedAccountUtxoTransaction {
    pub inputs: Vec<UtxoPreparedInput>,
    pub amount: u64,
    pub fee: u64,
    pub recipient_script: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum PreparedPayload {
    Evm(super::evm::PreparedEvmTransaction),
    /// A transparent transfer from a wallet account's addresses, on every
    /// account UTXO network without a protocol stage of its own.
    AccountTransfer(super::account_utxo::PreparedAccountTransfer),
    /// A BRC-20 transfer inscription's commit and reveal on Bitcoin.
    Inscription(Box<super::inscription::PreparedInscription>),
    /// Takes back what such a commit paid, whose reveal is lost.
    CommitReturn(super::inscription::PreparedCommitReturn),
    Icp(super::icp_stages::PreparedIcpTransaction),
    IcpStaking(super::icp_staking::PreparedIcpStaking),
    Monero(super::monero_local::PreparedMoneroTransaction),
    Litecoin(PreparedAccountUtxoTransaction),
    Peercoin(PreparedAccountUtxoTransaction),
    Near(super::near::PreparedNearTransfer),
    NearFunctionCall(super::near::PreparedNearFunctionCall),
    NearDeleteKey(super::near::PreparedNearDeleteKey),
    Ton {
        seqno: u32,
        #[serde(with = "units_u128")]
        amount: u128,
        valid_until: u32,
        jetton: Option<super::ton::PreparedJettonTransfer>,
    },
    Xrp {
        sequence: u32,
        fee_drops: u64,
        amount_drops: u64,
    },
    Stellar {
        sequence: u64,
        fee_stroops: u64,
        amount_stroops: i64,
    },
    /// Pays an XRP Ledger issued currency to the artifact's recipient.
    XrpIssuedPayment(super::xrp_issued::PreparedXrpIssuedPayment),
    /// Pays a Stellar credit asset to the artifact's recipient.
    StellarAssetPayment(super::stellar_issued::PreparedStellarAssetPayment),
    /// Opens or removes the sender's XRP Ledger trust line.
    XrpTrustSet(super::xrp_issued::PreparedXrpTrustSet),
    /// Opens or removes the sender's Stellar trustline.
    StellarChangeTrust(super::stellar_issued::PreparedStellarChangeTrust),
    /// Deletes the sender's XRP account into the artifact's recipient.
    XrpAccountDelete {
        sequence: u32,
        fee_drops: u64,
    },
    /// Merges the sender's Stellar account into the artifact's recipient.
    StellarAccountMerge {
        sequence: u64,
        fee_stroops: u64,
    },
    Substrate(super::substrate::PreparedSubstrateTransaction),
    Cardano(super::cardano::PreparedCardanoTransaction),
    Solana(super::solana::PreparedSolanaTransaction),
    SolanaAccountClosure(super::solana::PreparedSolanaAccountClosure),
    Tron(super::tron::PreparedTronTransfer),
    Aptos(super::aptos::PreparedAptosTransfer),
    /// A Cosmos SDK network's own coin, sent with a bank `MsgSend`, or
    /// Babylon Genesis's claim of Bitcoin staking rewards.
    Cosmos(super::cosmos::PreparedCosmosTransaction),
    /// A payment of ALGO.
    Algorand(super::algorand::PreparedAlgorandPayment),
    /// VET or a VIP-180 token on VeChainThor, in a dynamic-fee transaction.
    Vechain(super::vechain::PreparedVechainTransfer),
    /// FIL, sent from a secp256k1 account.
    Filecoin(super::filecoin::PreparedFilecoinMessage),
    /// Tez, with the reveal of the sender's key ahead of it while the key
    /// is not on chain.
    Tezos(super::tezos::PreparedTezosTransfer),
    /// An ERC-20 transfer on Starknet, behind its account's deployment
    /// while the account has none.
    Starknet(super::starknet::PreparedStarknetTransfer),
    /// HBAR, sent with a `CryptoTransfer` signed for a few consensus nodes.
    Hedera(super::hedera::PreparedHederaTransfer),
    Sui(super::sui::PreparedSuiTransfer),
    SuiMerge(super::sui::PreparedSuiMerge),
    /// A Zcash transaction that touches the shielded pools, as librustzcash
    /// proposed it.
    ZcashShielded(super::zcash_shielded::PreparedZcashShielded),
    /// A payment out of a Litecoin wallet's MWEB funds, to an MWEB address
    /// or by a peg-out.
    LitecoinMweb(super::litecoin_mweb::prepared::PreparedMwebSpend),
    /// A Litecoin payment from transparent funds to an MWEB address.
    LitecoinPegIn(super::litecoin_mweb::prepared::PreparedPegIn),
    /// A Bitcoin stake through Babylon Genesis, its unbonding or a
    /// withdrawal of its bitcoin.
    Babylon(crate::staking::babylon::PreparedBabylon),
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Enum, PartialEq, Eq)]
pub enum SendStage {
    Prepared,
    Signed,
}

/// What a submission to a node came to. A node's refusal is `Uncertain`: a
/// transaction one node turns away can be valid later, or at another.
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Enum, PartialEq, Eq)]
pub enum SubmissionOutcome {
    Accepted,
    Uncertain,
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct BroadcastAttempt {
    pub endpoint: String,
    pub attempted_at: f64,
    pub outcome: SubmissionOutcome,
    pub transaction_hash: Option<String>,
    pub detail: String,
}

/// Build-time advisories, bound to the immutable transaction and retained on resume.
#[derive(Debug, Clone, Default, Serialize, Deserialize, uniffi::Record)]
pub struct SendArtifactReview {
    /// What the review says before signing, in the order it says it.
    pub warnings: Vec<ReviewWarning>,
    pub staking: Option<crate::staking::StakingReview>,
    /// What the asset's own rules do to the transfer, when they do more than
    /// move the amount.
    pub transfer_terms: Option<AssetTransferTerms>,
    /// What the transaction pays the network, when it is known at review.
    #[uniffi(default = None)]
    pub network_fee: Option<NetworkFee>,
    /// The amount and that fee together, when the fee is paid in the sent
    /// asset: what leaves the wallet.
    #[uniffi(default = None)]
    pub total: Option<String>,
}

impl SendArtifactReview {
    /// A transfer's review: the reasons it looks risky, what its EVM
    /// contract checks found, and a destination that is the user's own.
    pub(crate) fn of_transfer(
        risks: Vec<crate::send::flow::HighRiskSendWarning>,
        contracts: Vec<crate::send::flow::EvmRecipientPreflightWarning>,
        own_address: bool,
    ) -> Self {
        let warnings = risks
            .into_iter()
            .map(|warning| ReviewWarning::Risk { warning })
            .chain(
                contracts
                    .into_iter()
                    .map(|warning| ReviewWarning::Contract { warning }),
            )
            .chain(own_address.then_some(ReviewWarning::OwnAddress))
            .collect();
        Self {
            warnings,
            ..Self::default()
        }
    }

    /// Adopt what the asset's rules do to the transfer, read from the
    /// prepared transaction, and say each part of it before signing.
    pub(crate) fn adopt_transfer_terms(&mut self, terms: Option<AssetTransferTerms>) {
        if let Some(terms) = &terms {
            if terms.fee != "0" {
                self.warnings.push(ReviewWarning::TokenFee {
                    fee: terms.fee.clone(),
                    received: terms.received.clone(),
                });
            }
            if let Some(amount) = &terms.carried_native {
                self.warnings.push(ReviewWarning::CarriesNative {
                    amount: amount.clone(),
                });
            }
            if let Some(deposit) = &terms.recipient_registration {
                self.warnings.push(ReviewWarning::RegistersRecipient {
                    deposit: deposit.clone(),
                });
            }
            if let Some(program) = &terms.hook_program {
                self.warnings.push(ReviewWarning::TransferHook {
                    program: program.clone(),
                });
            }
        }
        self.transfer_terms = terms;
    }
}

/// Something a review says before a transaction is signed. Which apply, and
/// in what order, are core's, so every page that reviews an artifact — the
/// composer, its signing prompt, a wallet tool's sheet — says the same
/// things. Front ends word each one; a new one is a compile error on every
/// front end that has not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, uniffi::Enum)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewWarning {
    /// A reason the send looks risky.
    Risk {
        warning: crate::send::flow::HighRiskSendWarning,
    },
    /// A reason the EVM recipient or token contract looks wrong.
    Contract {
        warning: crate::send::flow::EvmRecipientPreflightWarning,
    },
    /// The destination is one of the user's own wallets: a self-send, which
    /// is to be meant.
    OwnAddress,
    /// The asset's rules take `fee` of the amount on the way, and the
    /// recipient receives `received`, both exact decimals of the asset.
    TokenFee { fee: String, received: String },
    /// `amount` of the network's coin goes with the token, the least its
    /// output can hold, and the recipient keeps it.
    CarriesNative { amount: String },
    /// The token has not registered the recipient: the send registers it
    /// first, depositing `deposit` of the network's coin with the token.
    RegistersRecipient { deposit: String },
    /// The token runs `program` on every transfer, and it can refuse this one.
    TransferHook { program: String },
    /// A TEX address is paid through a one-time transparent address of the
    /// wallet's own (ZIP-320): two transactions, the second sent once the
    /// first is accepted. `amount` waits at that address, to be shielded
    /// back, should the second never be mined.
    TexHop { amount: String },
    /// Free bandwidth pays for this Tron transfer's bandwidth, so its fee
    /// counts nothing for it. Free bandwidth pays only while the network's
    /// shared pool of it lasts, which no node reports: once that is spent the
    /// transfer burns `burn` of the network's coin more.
    SharedBandwidth {
        burn: String,
        /// Whether the balance pays that too. A transfer of the network's
        /// coin whose balance does not is then dropped unsent, nothing burned.
        covered: bool,
    },
    /// Every coin the send spends was confirmed before its network split
    /// from `networks`, which sign alike, or the network's servers do not
    /// agree that one was not: whoever sees the transaction can send it
    /// there too, where it pays the same recipient the coins the same keys
    /// still hold on that network.
    Replayable {
        networks: Vec<crate::registry::Chain>,
    },
    /// The send this one cancels can still be the one mined, since whoever
    /// kept its bytes can submit them again: neither is settled until the
    /// other is `blocks` deep, and the same payment made again before that
    /// can be paid twice.
    CancelledMayLand { blocks: u64 },
    /// No owner of the Safe this deploys is a wallet on this device that
    /// signs, so nothing here shows that anyone can move what it will hold.
    NoOwnerHere,
    /// The network fee is out of proportion to what is sent: a tenth of it or
    /// more ([`ReviewWarning::high_fee`]). A quote and the build it leads to
    /// can be two reads of one server, so where that server is wrong in both,
    /// only the person reading the fee can tell.
    HighFee {
        /// The fee as the review states it, an exact decimal of the asset
        /// the network's fees are paid in.
        fee: String,
        /// Everything sent, an exact decimal of the asset sent.
        amount: String,
        /// The symbol of the asset sent, which is not always the artifact's:
        /// a Safe's execution moves what the Safe pays.
        symbol: String,
        /// `fee` in `currency`, where its asset has a price.
        fee_value: Option<f64>,
        /// `amount` in `currency`, where the asset has a price.
        amount_value: Option<f64>,
        /// The display currency when the review was made.
        currency: crate::store::state::FiatCurrency,
    },
}

/// The part of what is sent, one in this many, a fee is high from.
const HIGH_FEE_SHARE: u128 = 10;

/// What a fee is worth, in US dollars, before it can be high: below it, a
/// large share of a small payment is still nothing to stop for.
const HIGH_FEE_LEAST_USD: f64 = 1.0;

impl ReviewWarning {
    /// The warning that `fee`, what a review of `request` states the network
    /// takes, is out of proportion to everything the request sends, of the
    /// asset `symbol` names, or `None`. Both reviews of a send ask here: the
    /// quote's and the built transaction's.
    ///
    /// A fee paid in the asset sent is compared with the amount itself, unit
    /// for unit; any other by what `values` says the two are worth, and not
    /// at all where either has no price. A fee known to be worth less than
    /// [`HIGH_FEE_LEAST_USD`] is never high, nor is one on a test network,
    /// whose coins are worth nothing.
    pub(crate) fn high_fee(
        request: &super::SendExecutionRequest,
        symbol: &str,
        fee: &str,
        values: &ReviewValues,
    ) -> Option<Self> {
        let chain = request.chain_id;
        if chain.is_testnet() || values.fee.usd.is_some_and(|usd| usd < HIGH_FEE_LEAST_USD) {
            return None;
        }
        let amount = sent_amount(request)?;
        let is_high = if chain.pays_own_fee(request.contract_address.as_deref()) {
            // An asset that pays the network's fees has the coin's decimals.
            let units = |text: &str| {
                crate::amount::decimal::to_units(text, u32::from(chain.native_decimals()))
            };
            let (fee, amount) = (units(fee)?, units(&amount)?);
            amount > 0 && fee >= amount.div_ceil(HIGH_FEE_SHARE)
        } else {
            let (fee, amount) = (values.fee.usd?, values.amount.usd?);
            amount > 0.0 && fee * HIGH_FEE_SHARE as f64 >= amount
        };
        is_high.then(|| Self::HighFee {
            fee: fee.to_string(),
            amount,
            symbol: symbol.to_string(),
            fee_value: values.fee.display,
            amount_value: values.amount.display,
            currency: values.currency,
        })
    }
}

/// Everything `request` sends, its amount and each further payment's, as an
/// exact decimal of the asset. `None` when one is not a decimal, which no
/// amount that builds is: the send reads the same spellings
/// ([`crate::amount::input::parse_raw_amount`]).
pub(crate) fn sent_amount(request: &super::SendExecutionRequest) -> Option<String> {
    request.additional_payments.iter().try_fold(
        crate::amount::decimal::canonical(&request.amount_str)?,
        |sum, payment| crate::amount::decimal::add(&sum, &payment.amount),
    )
}

/// What an amount is worth, where its asset has a price.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Worth {
    /// In US dollars, which prices are read in.
    pub usd: Option<f64>,
    /// In the display currency, where its rate is known.
    pub display: Option<f64>,
}

/// What a review's network fee and everything it sends are worth.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ReviewValues {
    pub fee: Worth,
    pub amount: Worth,
    /// The display currency.
    pub currency: crate::store::state::FiatCurrency,
}

/// What a reviewed transaction pays the network, in its own coin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, uniffi::Record)]
pub struct NetworkFee {
    /// An exact decimal of the network's coin.
    pub amount: String,
    /// How `amount` relates to what the network charges.
    pub bound: FeeBound,
    /// `amount` in the display currency when the transaction was built, when
    /// the coin had a quote.
    pub value: Option<f64>,
    /// The most the signed transaction can cost, an exact decimal of the
    /// network's coin, where that is not `amount`: a Sui transfer's gas
    /// budget, beside what a simulation says it is charged.
    #[uniffi(default = None)]
    pub ceiling: Option<String>,
}

impl NetworkFee {
    /// `units` of `chain`'s coin, valued when the review is stored.
    pub(crate) fn of_units(chain: crate::registry::Chain, units: u128, bound: FeeBound) -> Self {
        Self {
            amount: crate::amount::decimal::from_units(units, u32::from(chain.native_decimals())),
            bound,
            value: None,
            ceiling: None,
        }
    }
}

/// How a reviewed fee relates to what the network charges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum FeeBound {
    /// What the quote the transaction was built from estimated, or the
    /// fee the built transaction was priced at where its stage prices it.
    Estimate,
    /// What the signed transaction pays.
    Exact,
    /// The most it can cost: the network charges what it uses, up to this.
    AtMost,
}

/// What an asset's rules do to a transfer beyond moving the amount: a fee
/// its token program or issuer takes on the way, and a program it runs that
/// can refuse the transfer. Read from the prepared transaction, so the review
/// digest binds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct AssetTransferTerms {
    /// The most that leaves the sender, as an exact decimal of the asset.
    pub debited: String,
    /// What arrives at the recipient.
    pub received: String,
    /// What the asset's rules take between the two.
    pub fee: String,
    /// A program the asset runs on every transfer: a Solana transfer hook.
    pub hook_program: Option<String>,
    /// The network's own coin that travels with the asset and stays with
    /// the recipient, as an exact decimal: the minimum ADA a Cardano output
    /// holding the asset needs.
    pub carried_native: Option<String>,
    /// The network's own coin the sender deposits with the token to register
    /// a recipient it does not yet hold, as an exact decimal: a NEP-141
    /// token's NEP-145 storage deposit.
    #[uniffi(default = None)]
    pub recipient_registration: Option<String>,
}

/// The coins a payload spends in one transaction, and the fee it pays.
pub(crate) struct SpentCoins<'a> {
    pub inputs: &'a [UtxoPreparedInput],
    pub fee: u64,
}

impl PreparedPayload {
    /// The coins it spends, on a network of Bitcoin's family; `None` for any
    /// other payload, and for one spending Litecoin's MWEB outputs or shielded
    /// notes.
    pub(crate) fn spent_coins(&self) -> Option<SpentCoins<'_>> {
        let (inputs, fee) = match self {
            Self::AccountTransfer(prepared) => (&prepared.inputs, prepared.fee),
            Self::Litecoin(prepared) | Self::Peercoin(prepared) => (&prepared.inputs, prepared.fee),
            Self::LitecoinPegIn(prepared) => (
                &prepared.inputs,
                prepared.mweb_fee.checked_add(prepared.canonical_fee)?,
            ),
            _ => return None,
        };
        Some(SpentCoins { inputs, fee })
    }

    /// The asset's transfer terms, read from what will be signed;
    /// `token_decimals` are the sent token's.
    pub(crate) fn transfer_terms(&self, token_decimals: Option<u32>) -> Option<AssetTransferTerms> {
        match self {
            Self::Solana(prepared) => prepared.token.as_ref()?.terms(),
            Self::XrpIssuedPayment(prepared) => prepared.terms(),
            Self::Cardano(prepared) => prepared.terms(token_decimals?),
            Self::Near(prepared) => {
                let deposit = prepared.token.as_ref()?.registration_deposit?;
                let sent = crate::amount::decimal::from_units(prepared.amount, token_decimals?);
                Some(AssetTransferTerms {
                    debited: sent.clone(),
                    received: sent,
                    fee: "0".into(),
                    hook_program: None,
                    carried_native: None,
                    recipient_registration: Some(crate::amount::decimal::from_units(
                        deposit,
                        u32::from(crate::registry::Chain::Near.native_decimals()),
                    )),
                })
            }
            _ => None,
        }
    }
}

/// What a transaction built from a wallet's page does when it is not a
/// transfer. Each is bound into the review digest, and `StoredSend::validate`
/// checks the prepared payload is exactly that operation and nothing else.
/// Its fee is the review's, read from the prepared payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum WalletOperation {
    /// Takes back `spender`'s approval of `token`, a token or an NFT
    /// collection: `asset` is the token, `recipient` the contract that keeps
    /// the approval, and the prepared call its revocation there
    /// (`ApprovalKind::revocation_call`).
    RevokeApproval {
        token: String,
        spender: String,
        approval: crate::api::evm_approvals::ApprovalKind,
    },
    /// Executes a Safe transaction its owners signed: `recipient` is the
    /// Safe, nothing is sent to it, and the prepared call is
    /// `execTransaction` with exactly the transaction `transaction` names
    /// and its owners' signatures. The sender, one of the owners, pays the
    /// gas, which the Safe refunds none of.
    ExecuteSafe {
        /// The multisig session that holds the transaction.
        session_id: String,
        safe: String,
        /// The hash the owners signed, `0x…`: it commits to the network, the
        /// Safe and everything the transaction does.
        transaction: String,
        /// The Safe's nonce the transaction takes.
        nonce: u64,
        /// Whether it changes the Safe's owners or threshold.
        changes_signers: bool,
    },
    /// Deploys a new Safe multisig account through Safe's own factory:
    /// `recipient` is the factory, nothing is sent to it, and the prepared
    /// call is `createProxyWithNonce` with exactly these owners and this
    /// threshold. The sender pays the gas and need not be an owner.
    DeploySafe {
        /// The new Safe's address, `0x…`, which follows from the network,
        /// the owners in their order and the threshold.
        safe: String,
        /// `0x…`, in the order the Safe lists them.
        owners: Vec<String>,
        /// How many of the owners sign each of the Safe's transactions.
        threshold: u64,
        /// The Safe contracts' version.
        version: String,
    },
    /// Ends a transfer a Substrate multisig's signatories have not finished
    /// approving (`multisig.cancel_as_multi`): the sender is the signatory
    /// whose approval came first, and the recipient too, as the deposit it
    /// reserved returns to it, which is `amount`. The approvals given so far
    /// are gone.
    CancelMultisig {
        /// The multisig session that holds the transfer.
        session_id: String,
        /// The multisig account the transfer would leave.
        account: String,
        /// The transfer's call hash, `0x…`, which its approvals name.
        transaction: String,
        /// Where its first approval landed, `height-index`, which tells this
        /// operation from another on the same transfer.
        timepoint: String,
        /// The deposit returned, as an exact decimal of the native coin.
        deposit: String,
    },
    /// Withdraws what the Bitcoin stakes this Babylon Genesis account
    /// registered have earned, and with it what it earned by staking BABY
    /// beside them: the account is the recipient and `amount` what they had
    /// earned at the build. All there is when it lands is paid.
    ClaimStakingRewards {
        /// The rewards at the build, as an exact decimal of BABY.
        rewards: String,
    },
    /// Closes the account: it is removed and everything it holds, less the
    /// fee, goes to `destination`, the artifact's recipient; `amount` is
    /// what it held at the build, less the fee.
    CloseAccount {
        destination: String,
        /// The reserve the account held, which goes to the destination with
        /// the rest, as an exact decimal of the native coin.
        reserve: String,
        /// Objects the network deletes with the account: offers, tickets, a
        /// signer list. Always none on Stellar, which refuses to merge them.
        removed_objects: u64,
    },
    /// Closes empty token accounts into their owner, returning their rent:
    /// the owner is the recipient and `amount` the rent.
    CloseTokenAccounts {
        /// The closed accounts.
        accounts: Vec<String>,
        /// The rent they return, as an exact decimal of SOL.
        rent: String,
    },
    /// Merges a Sui coin type's objects into one: the account is the
    /// recipient and nothing leaves it.
    MergeCoins {
        coin_type: String,
        /// How many objects become one.
        objects: u64,
    },
    /// Opens a trust line (XRP Ledger) or trustline (Stellar) so the account
    /// can hold an issued asset: the account is the recipient and nothing
    /// leaves it but the fee.
    TrustAsset {
        /// `CODE.rIssuer` or `CODE:ISSUER`.
        asset: String,
        /// The reserve the line locks, as an exact decimal of the native coin.
        reserve: String,
    },
    /// Removes an empty trust line, freeing its reserve.
    RemoveTrustLine {
        asset: String,
        /// The reserve the line held, as an exact decimal of the native coin.
        reserve: String,
    },
    /// Sends an NFT: the artifact's recipient receives it and its `amount` is
    /// the quantity, a whole number. On an EVM network the prepared call is
    /// the collection's `safeTransferFrom` from the wallet, with no value; on
    /// Cardano, a native-asset transfer whose first output pays the recipient
    /// the token with the minimum ADA it needs; on Bitcoin, an account
    /// transfer spending the inscription's output first and paying all of it
    /// to the recipient first.
    TransferNft {
        /// The collection's contract, which the transaction calls; a Cardano
        /// NFT's policy, in hex; an inscription's id, `<txid>i<index>`.
        contract: String,
        standard: crate::registry::NftStandard,
        /// The token's id, a whole number in decimal; a Cardano NFT's asset
        /// name, in hex; an inscription's number.
        token_id: String,
        /// How many: one for an ERC-721 token.
        quantity: String,
        /// The collection's name as its contract gives it, or a Cardano
        /// NFT's own name as its metadata does; or empty.
        collection: String,
    },
    /// Inscribes a transfer of a BRC-20 token on Bitcoin, the first of the
    /// two steps that send one. The prepared payload is a commit paying a
    /// Taproot output that holds the inscribed text, and the reveal spending
    /// it, which leaves the inscription at the recipient: the wallet's own
    /// address that holds the token. The artifact's `amount` moves from what
    /// that address can inscribe to what the inscription sends, and nothing
    /// leaves the wallet but the two fees. Both transactions are signed and
    /// sent together; the artifact's transaction is the reveal.
    InscribeBrc20Transfer {
        /// The token's ticker, as it was deployed.
        ticker: String,
        /// How much of it the inscription will send, an exact decimal.
        amount: String,
        /// The inscribed text, exactly.
        content: String,
        /// The id the inscription will have, `<reveal's id>i0`.
        inscription: String,
        /// The commit's transaction id.
        commit_txid: String,
        /// What the inscription's output holds, in the network's coin: it
        /// stays the wallet's, and goes to the recipient with the token.
        postage: String,
        commit_fee: String,
        reveal_fee: String,
    },
    /// Sends the BRC-20 tokens a transfer inscription holds, the second
    /// step: an account transfer spending the inscription's output first and
    /// paying all of it to the recipient first. A `cancel` pays it back to
    /// the address holding it, which uses the inscription up and gives the
    /// amount back to what that address can inscribe.
    TransferBrc20 {
        /// The token's ticker, as it was deployed.
        ticker: String,
        amount: String,
        /// The inscription's id, `<txid>i<index>`.
        inscription: String,
        /// The inscription's number.
        number: String,
        cancel: bool,
    },
    /// Takes back the coins the first transaction of a BRC-20 transfer
    /// inscription paid, whose second is lost: they go to the wallet's own
    /// address, the recipient, and `amount` is what arrives. Nothing is
    /// inscribed and no token moves.
    ReturnBrc20Commit {
        /// The token's ticker, as it was deployed.
        ticker: String,
        /// How much of it the inscription would have sent, an exact decimal.
        amount: String,
        /// The address the first transaction paid, which the ticker, the
        /// amount and the wallet's address holding the token make.
        address: String,
    },
    /// Moves a Zcash wallet's transparent funds into its own shielded pool:
    /// the recipient is the wallet's unified address and `amount` what
    /// arrives there.
    ShieldTransparent {
        /// What arrives in the shielded pool, as an exact decimal of ZEC.
        amount: String,
    },
    /// Pays the recipient the amount from a Zcash wallet's shielded funds.
    ShieldedPayment {
        /// The text memo a shielded recipient reads, exactly as it is signed.
        memo: Option<String>,
    },
    /// Deletes one of a NEAR account's function-call keys: the account is
    /// the recipient, and the dapp the key could call loses that access.
    DeleteAccessKey {
        /// The deleted key, as `ed25519:…`.
        public_key: String,
        /// The contract the key could call.
        receiver: String,
    },
    /// Unregisters a NEAR account from a token contract it holds none of
    /// (NEP-145 `storage_unregister`, never with `force`), returning the
    /// storage deposit the contract held: the account is the recipient and
    /// `amount` the deposit.
    RefundTokenStorage {
        /// The token contract, which the transaction calls.
        contract: String,
        /// The deposit returned, as an exact decimal of NEAR.
        refund: String,
    },
    /// Replaces the wallet's own pending transaction on a network of
    /// Bitcoin's family, spending every input it spent again
    /// ([`crate::registry::Chain::utxo_replacement`]). A speed-up, on
    /// Bitcoin alone, pays the same recipients, amounts and memo with less
    /// change at a higher fee; a cancel pays everything back to the wallet's
    /// own address, the recipient, and `amount` is what returns.
    ///
    /// On Filecoin and Starknet it takes the pending transaction's nonce
    /// instead, at a higher bid: a speed-up makes the same payment, and a
    /// cancel pays nothing of the network's coin to the wallet's own
    /// address, so `amount` is zero.
    ///
    /// On Sui it is only a cancel, paid with the pending transaction's gas
    /// coins: it merges them into one the wallet keeps, and `amount` is zero.
    /// On Monero too, one that spends the pending transaction's outputs:
    /// `amount` is what returns to the wallet.
    ReplaceTransaction {
        /// The replaced transaction's id.
        replaced: String,
        cancel: bool,
        /// The inscription or rune, by its id, that a cancel of its send
        /// returns to the wallet whole, in the first output.
        asset: Option<String>,
    },
    /// Speeds up a pending Bitcoin transaction that pays the wallet by
    /// spending its output to the wallet's own address, the recipient, at a
    /// fee that lifts the two together (child pays for parent): `amount` is
    /// what arrives.
    ChildPaysForParent {
        /// The pending transaction's id.
        parent: String,
        /// Its output the child spends first.
        vout: u32,
        /// What the parent and the child pay together per virtual byte, in
        /// sat/vB.
        package_fee_rate: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct SendArtifact {
    pub id: String,
    pub revision: u64,
    pub stage: SendStage,
    pub wallet_id: String,
    pub chain_id: crate::registry::Chain,
    pub sender: String,
    pub recipient: String,
    /// The XRP destination tag, Stellar memo or TON comment the transaction
    /// carries to the recipient, or a Bitcoin transaction's `OP_RETURN`
    /// text: the request's, reviewed with it.
    pub memo: Option<super::payment_memo::PaymentMemo>,
    /// What `recipient` is paid: the first payment.
    pub amount: String,
    /// The recipients a Bitcoin, Monero or Zcash transaction pays after
    /// `recipient`, in order, a Zcash shielded payment's each with its
    /// memo: the request's, reviewed with it.
    pub additional_payments: Vec<super::SendPayment>,
    /// Native symbol or exact token contract/mint identity.
    pub asset: String,
    /// What the asset is called on screen: the coin's symbol, the known
    /// token's symbol, or the contract when no known token claims it.
    pub symbol: String,
    pub staking: Option<crate::staking::StakingRequest>,
    /// What the transaction does when it is a wallet operation rather than
    /// a transfer.
    pub operation: Option<WalletOperation>,
    pub created_at: f64,
    /// Fingerprint of the complete immutable prepared content, confirmed by Sign.
    pub review_digest: String,
    pub review: SendArtifactReview,
    /// The prepared transaction field by field, exactly as it will be
    /// signed: derived from the typed content whenever a row is read
    /// ([`StoredSend::decode`]), whatever the row itself says.
    #[serde(skip_deserializing)]
    pub prepared_fields: Vec<super::prepared_fields::PreparedField>,
    pub signing_payload_hex: String,
    pub signed_payload: Option<String>,
    pub transaction_hash: Option<String>,
    pub attempts: Vec<BroadcastAttempt>,
    pub selected_endpoints: Vec<String>,
}

impl SendArtifact {
    /// What its history record is listed as.
    pub(crate) fn kind(&self) -> crate::store::wallet_domain::TransactionKind {
        use crate::store::wallet_domain::TransactionKind as Kind;
        if let Some(intent) = &self.staking {
            return intent.action.transaction_kind();
        }
        match &self.operation {
            Some(WalletOperation::RevokeApproval { .. }) => Kind::RevokeApproval,
            Some(WalletOperation::DeleteAccessKey { .. }) => Kind::DeleteAccessKey,
            Some(WalletOperation::MergeCoins { .. }) => Kind::MergeCoins,
            Some(WalletOperation::CloseTokenAccounts { .. }) => Kind::CloseTokenAccounts,
            Some(WalletOperation::RefundTokenStorage { .. }) => Kind::RefundTokenStorage,
            Some(WalletOperation::TrustAsset { .. }) => Kind::TrustAsset,
            Some(WalletOperation::RemoveTrustLine { .. }) => Kind::RemoveTrustLine,
            Some(WalletOperation::ShieldTransparent { .. }) => Kind::Shield,
            Some(
                WalletOperation::ReplaceTransaction { cancel: true, .. }
                | WalletOperation::TransferBrc20 { cancel: true, .. }
                | WalletOperation::ReturnBrc20Commit { .. }
                | WalletOperation::CancelMultisig { .. },
            ) => Kind::CancelSend,
            Some(WalletOperation::InscribeBrc20Transfer { .. }) => Kind::InscribeTransfer,
            Some(WalletOperation::ClaimStakingRewards { .. }) => Kind::ClaimRewards,
            Some(WalletOperation::DeploySafe { .. }) => Kind::DeploySafe,
            Some(WalletOperation::ExecuteSafe {
                changes_signers: true,
                ..
            }) => Kind::ChangeSigners,
            Some(WalletOperation::ChildPaysForParent { .. }) => Kind::SpeedUp,
            Some(
                WalletOperation::CloseAccount { .. }
                | WalletOperation::ExecuteSafe { .. }
                | WalletOperation::ShieldedPayment { .. }
                | WalletOperation::TransferNft { .. }
                | WalletOperation::TransferBrc20 { .. }
                | WalletOperation::ReplaceTransaction { .. },
            )
            | None => Kind::Send,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct StoredSend {
    pub view: SendArtifact,
    pub request: super::SendExecutionRequest,
    pub prepared: PreparedPayload,
    pub submission: Option<super::payload::PreparedSubmission>,
    pub icp_staking_receipts: Vec<super::icp_staking::IcpStakingReceipt>,
}

/// What a newly prepared artifact says beyond its request. The rest of its
/// view — wallet, network, recipient, amount and memo — is the request's,
/// which [`StoredSend::validate`] holds it to anyway.
pub(crate) struct NewArtifact {
    pub request: super::SendExecutionRequest,
    pub prepared: PreparedPayload,
    pub sender: String,
    pub asset: String,
    pub symbol: String,
    pub staking: Option<crate::staking::StakingRequest>,
    pub operation: Option<WalletOperation>,
    pub review: SendArtifactReview,
    pub signing_payload_hex: String,
}

impl StoredSend {
    /// An artifact as a row stores it, its view's prepared fields derived
    /// from its typed content.
    pub(crate) fn decode(row: &str) -> Result<Self, serde_json::Error> {
        let mut stored: Self = serde_json::from_str(row)?;
        stored.view.prepared_fields = super::prepared_fields::prepared_fields(&stored.prepared)?;
        Ok(stored)
    }

    /// A prepared artifact nothing has signed or sent yet, its review digest
    /// committing to everything it holds. A wallet operation's fee is read
    /// from its prepared payload, and so is a transfer's whose review states
    /// none, as one built without a quote. `values` says what the request
    /// and a fee are worth: the review gives the fee's value, and warns where
    /// the fee is out of proportion to what it sends.
    pub fn prepared(
        new: NewArtifact,
        values: impl FnOnce(&super::SendExecutionRequest, &str) -> ReviewValues,
    ) -> Result<Self, SendError> {
        let NewArtifact {
            request,
            prepared,
            sender,
            asset,
            symbol,
            staking,
            operation,
            review,
            signing_payload_hex,
        } = new;
        let mut stored = Self {
            view: SendArtifact {
                id: crate::store::new_id(),
                revision: 0,
                stage: SendStage::Prepared,
                wallet_id: request.wallet_id.clone(),
                chain_id: request.chain_id,
                sender,
                recipient: request.to_address.clone(),
                memo: request.memo.clone(),
                amount: request.amount_str.clone(),
                additional_payments: request.additional_payments.clone(),
                asset,
                symbol,
                staking,
                operation,
                created_at: crate::store::now_unix().floor(),
                review_digest: String::new(),
                review,
                prepared_fields: super::prepared_fields::prepared_fields(&prepared)?,
                signing_payload_hex,
                signed_payload: None,
                transaction_hash: None,
                attempts: Vec::new(),
                selected_endpoints: Vec::new(),
            },
            request,
            prepared,
            submission: None,
            icp_staking_receipts: Vec::new(),
        };
        if let Some(operation) = &stored.view.operation {
            let (units, bound) = stored
                .operation_fee(operation)?
                .ok_or_else(|| SendError::invalid("The wallet operation was altered"))?;
            stored.view.review.network_fee =
                Some(NetworkFee::of_units(stored.view.chain_id, units, bound));
        } else if stored.view.staking.is_none()
            && stored.view.review.network_fee.is_none()
            && let Some(fee) = stored.transfer_fee()?
        {
            if stored
                .view
                .chain_id
                .pays_own_fee(stored.request.contract_address.as_deref())
            {
                stored.view.review.total = sent_amount(&stored.request)
                    .and_then(|sent| crate::amount::decimal::add(&sent, &fee.amount));
            }
            stored.view.review.network_fee = Some(fee);
        }
        // Signing holds a transfer to the fee its review states.
        if stored.view.operation.is_none()
            && stored.view.staking.is_none()
            && stored.view.review.network_fee.is_none()
        {
            return Err(SendError::invalid(
                "The network fee could not be determined, so nothing was built.",
            ));
        }
        let sends_an_amount = stored.sends_an_amount();
        if let Some(fee) = &mut stored.view.review.network_fee {
            let values = values(&stored.request, &fee.amount);
            fee.value = fee.value.or(values.fee.display);
            if sends_an_amount {
                stored.view.review.warnings.extend(ReviewWarning::high_fee(
                    &stored.request,
                    &stored.view.symbol,
                    &fee.amount,
                    &values,
                ));
            }
        }
        stored.view.review_digest = stored.digest()?;
        Ok(stored)
    }

    /// What a signature approves: the person confirms this digest of the
    /// review they were shown, and signing goes on only if the stored
    /// artifact still has it. It is no proof of who wrote the row, which the
    /// row's MAC is ([`crate::wallet_db`]).
    pub fn digest(&self) -> Result<String, SendError> {
        use sha2::Digest;
        let bytes = serde_json::to_vec(&(
            &self.request,
            &self.prepared,
            &self.view.sender,
            &self.view.id,
            self.view.created_at,
            &self.view.signing_payload_hex,
            &self.view.asset,
            &self.view.symbol,
            &self.view.staking,
            &self.view.operation,
            &self.view.review,
        ))?;
        Ok(hex::encode(sha2::Sha256::digest(bytes)))
    }
    pub fn validate(&self) -> Result<(), SendError> {
        let mut receipt_ids = std::collections::HashSet::new();
        for receipt in &self.icp_staking_receipts {
            if !receipt_ids.insert(&receipt.request_id) {
                return Err(SendError::invalid("Duplicate ICP execution proof"));
            }
            receipt.validate()?;
            let PreparedPayload::IcpStaking(prepared) = &self.prepared else {
                return Err(SendError::invalid(
                    "ICP execution proof attached to another protocol",
                ));
            };
            let active: &[super::icp_staking::SignedIcpStakingCall] =
                match self.submission.as_ref().map(|s| &s.payload) {
                    None => &[],
                    Some(super::payload::SignedPayload::IcpStaking(calls)) => calls,
                    Some(_) => {
                        return Err(SendError::invalid(
                            "Staking was not signed as ICP ingress calls",
                        ));
                    }
                };
            let controller = hex::decode(&prepared.controller_hex)?;
            for call in active
                .iter()
                .chain(&prepared.completed_calls)
                .chain(&prepared.prior_calls)
            {
                call.validated_argument(&controller)?;
            }
            if !active
                .iter()
                .chain(&prepared.completed_calls)
                .chain(&prepared.prior_calls)
                .any(|call| receipt.matches(call))
            {
                return Err(SendError::invalid(
                    "ICP execution proof is not bound to this artifact",
                ));
            }
        }
        if self.digest()? != self.view.review_digest {
            return Err(SendError::Invalid(
                "Prepared transaction was altered; build and review again".into(),
            ));
        }
        if self.request.wallet_id != self.view.wallet_id
            || self.request.chain_id != self.view.chain_id
            || self.request.to_address != self.view.recipient
            || self.request.memo != self.view.memo
            || self.request.amount_str != self.view.amount
            || self.request.additional_payments != self.view.additional_payments
        {
            return Err(SendError::Invalid(
                "Transaction identity was altered".into(),
            ));
        }
        if self.view.staking.as_ref().is_some_and(|intent| {
            intent.wallet_id != self.view.wallet_id || intent.chain_id != self.view.chain_id
        }) {
            return Err(SendError::invalid("Staking wallet or network was altered"));
        }
        self.validate_operation()?;
        self.validate_transfer()?;
        match (&self.submission, &self.view.stage) {
            (None, SendStage::Prepared)
                if self.view.signed_payload.is_none() && self.view.transaction_hash.is_none() => {}
            (Some(signed), SendStage::Signed)
                if self.view.signed_payload == Some(signed.payload.to_string())
                    && self.view.transaction_hash == signed.transaction_hash => {}
            _ => {
                return Err(SendError::Invalid(
                    "Transaction stage does not match its signed content".into(),
                ));
            }
        }
        Ok(())
    }
}

impl StoredSend {
    /// Whether it replaces a pending transaction of the wallet's.
    pub(crate) fn replaces_transaction(&self) -> bool {
        matches!(
            self.view.operation,
            Some(WalletOperation::ReplaceTransaction { .. })
        )
    }

    /// Whether the artifact's `amount` is money the transaction moves, which
    /// a fee can be out of proportion to: a payment, the wallet's own funds
    /// moved, or a stake put in or taken out. The rest state another figure
    /// there, as a token's count, a deposit that returns or a whole balance
    /// that stays, or none.
    fn sends_an_amount(&self) -> bool {
        use crate::registry::StakingModel;
        use crate::staking::StakingAction;
        if let Some(staking) = &self.view.staking {
            return match staking.action {
                // A stake key delegates all its addresses hold, moving none.
                StakingAction::Stake | StakingAction::Unstake | StakingAction::Withdraw => {
                    self.view.chain_id.staking_model() != Some(StakingModel::StakeKey)
                }
                StakingAction::ClaimRewards | StakingAction::DelegateVote => false,
            };
        }
        match &self.view.operation {
            None => true,
            Some(
                WalletOperation::ShieldTransparent { .. }
                | WalletOperation::ShieldedPayment { .. }
                | WalletOperation::ReplaceTransaction { .. }
                | WalletOperation::TransferBrc20 { cancel: false, .. }
                | WalletOperation::ReturnBrc20Commit { .. }
                | WalletOperation::ChildPaysForParent { .. },
            ) => true,
            Some(
                WalletOperation::RevokeApproval { .. }
                | WalletOperation::ExecuteSafe { .. }
                | WalletOperation::DeploySafe { .. }
                | WalletOperation::CancelMultisig { .. }
                | WalletOperation::ClaimStakingRewards { .. }
                | WalletOperation::CloseAccount { .. }
                | WalletOperation::CloseTokenAccounts { .. }
                | WalletOperation::MergeCoins { .. }
                | WalletOperation::TrustAsset { .. }
                | WalletOperation::RemoveTrustLine { .. }
                | WalletOperation::TransferNft { .. }
                | WalletOperation::InscribeBrc20Transfer { .. }
                | WalletOperation::TransferBrc20 { cancel: true, .. }
                | WalletOperation::DeleteAccessKey { .. }
                | WalletOperation::RefundTokenStorage { .. },
            ) => false,
        }
    }

    /// What a transfer pays the network, as its prepared payload says it.
    /// `None` where neither the payload nor the stage that built it does.
    fn transfer_fee(&self) -> Result<Option<NetworkFee>, SendError> {
        use FeeBound::{AtMost, Estimate, Exact};
        let (units, bound) = match &self.prepared {
            PreparedPayload::Evm(prepared) => (prepared.maximum_fee_wei()?, AtMost),
            // The build writes the charge it simulated into the request.
            PreparedPayload::Sui(prepared) => {
                return Ok(self.request.fee_amount.clone().map(|amount| NetworkFee {
                    amount,
                    bound: Estimate,
                    value: None,
                    ceiling: Some(crate::amount::decimal::from_units(
                        u128::from(prepared.gas_budget),
                        u32::from(self.view.chain_id.native_decimals()),
                    )),
                }));
            }
            // The rent that opens a recipient's token account is stated with
            // the transfer's terms.
            PreparedPayload::Solana(prepared) => {
                match super::solana::message_fee_at_most(&prepared.message) {
                    Some(fee) => (u128::from(fee), AtMost),
                    None => return Ok(None),
                }
            }
            PreparedPayload::Icp(prepared) => (u128::from(prepared.fee), Exact),
            PreparedPayload::Litecoin(prepared) | PreparedPayload::Peercoin(prepared) => {
                (u128::from(prepared.fee), Exact)
            }
            PreparedPayload::LitecoinPegIn(prepared) => (
                u128::from(prepared.mweb_fee) + u128::from(prepared.canonical_fee),
                Exact,
            ),
            // Every other stage writes the fee it priced its payload at into
            // the request, as a quoted build's review states it.
            _ => {
                return Ok(self.request.fee_amount.clone().map(|amount| NetworkFee {
                    amount,
                    bound: Estimate,
                    value: None,
                    ceiling: None,
                }));
            }
        };
        Ok(Some(NetworkFee::of_units(self.view.chain_id, units, bound)))
    }

    /// An MWEB payment or peg-in pays the reviewed recipient the reviewed
    /// amount, and is one Litecoin Core relays.
    fn validate_litecoin_mweb(&self) -> Result<(), SendError> {
        let chain = self.view.chain_id;
        let (recipient, amount) = match &self.prepared {
            PreparedPayload::LitecoinMweb(prepared) => {
                prepared.check(chain)?;
                (&prepared.recipient, prepared.amount)
            }
            PreparedPayload::LitecoinPegIn(prepared) => {
                prepared.check(chain)?;
                (&prepared.recipient, prepared.amount)
            }
            _ => return Ok(()),
        };
        if *recipient != self.view.recipient
            || crate::amount::decimal::from_units(u128::from(amount), 8) != self.view.amount
            || self.view.asset != chain.coin_symbol()
        {
            return Err(SendError::invalid("Transaction identity was altered"));
        }
        Ok(())
    }

    /// A Monero transaction pays the reviewed recipient and each further
    /// one the reviewed amounts, in order, for the reviewed exact fee.
    fn validate_monero(&self) -> Result<(), SendError> {
        let PreparedPayload::Monero(prepared) = &self.prepared else {
            return Ok(());
        };
        let chain = self.view.chain_id;
        let decimals = u32::from(chain.native_decimals());
        let reviewed = std::iter::once((&self.view.recipient, &self.view.amount)).chain(
            self.view
                .additional_payments
                .iter()
                .map(|payment| (&payment.address, &payment.amount)),
        );
        let fee = NetworkFee::of_units(chain, u128::from(prepared.fee), FeeBound::Exact);
        if prepared.sender != self.view.sender
            || prepared.payments.len() != 1 + self.view.additional_payments.len()
            || !prepared
                .payments
                .iter()
                .zip(reviewed)
                .all(|(paid, (address, amount))| {
                    paid.address == *address
                        && crate::amount::decimal::from_units(u128::from(paid.amount), decimals)
                            == *amount
                })
            || self
                .view
                .review
                .network_fee
                .as_ref()
                .is_none_or(|reviewed| reviewed.amount != fee.amount || reviewed.bound != fee.bound)
        {
            return Err(SendError::invalid("Transaction identity was altered"));
        }
        Ok(())
    }

    /// A transfer's payload pays what its view shows, whatever built or
    /// stored it: each recipient, amount, asset and memo the payload carries
    /// must be the view's, and its fee no more than the review states.
    fn validate_transfer(&self) -> Result<(), SendError> {
        if self.view.operation.is_some() || self.view.staking.is_some() {
            return Ok(());
        }
        let chain = self.view.chain_id;
        let asset = self
            .request
            .contract_address
            .clone()
            .unwrap_or_else(|| chain.coin_symbol().into());
        if self.view.asset != asset
            || self.view.review.transfer_terms != self.expected_transfer_terms()
            || !self.transfer_matches().unwrap_or(false)
        {
            return Err(SendError::invalid("Transaction identity was altered"));
        }
        Ok(())
    }

    /// What the asset's rules do to the transfer, read from the payload as
    /// the build reads it. A rune's or a CashToken's send carries the least
    /// output to its recipient, which its first output holds.
    fn expected_transfer_terms(&self) -> Option<AssetTransferTerms> {
        let decimals = self.request.token_decimals;
        match (&self.prepared, &self.request.contract_address, decimals) {
            (PreparedPayload::AccountTransfer(prepared), Some(_), Some(places)) => {
                let sent = crate::amount::decimal::from_units(
                    crate::amount::input::parse_raw_amount(&self.view.amount, places).ok()?,
                    places,
                );
                let carried = prepared.outputs.first().map_or(0, |(_, value)| *value);
                Some(AssetTransferTerms {
                    debited: sent.clone(),
                    received: sent,
                    fee: "0".into(),
                    hook_program: None,
                    carried_native: Some(crate::amount::decimal::from_units(
                        u128::from(carried),
                        u32::from(self.view.chain_id.native_decimals()),
                    )),
                    recipient_registration: None,
                })
            }
            _ => self.prepared.transfer_terms(decimals),
        }
    }

    /// Whether `units` of the network's coin are no more than the most the
    /// review states the transaction can cost. A review that states no fee
    /// bounds none, and nothing passes it.
    fn fee_within(&self, units: u128) -> bool {
        self.view.review.network_fee.as_ref().is_some_and(|fee| {
            crate::amount::input::parse_raw_amount(
                fee.ceiling.as_ref().unwrap_or(&fee.amount),
                u32::from(self.view.chain_id.native_decimals()),
            )
            .is_ok_and(|reviewed| units <= reviewed)
        })
    }

    /// Whether the review states `units` of the network's coin as the exact
    /// fee.
    fn fee_exact(&self, units: u128) -> bool {
        self.view.review.network_fee.as_ref().is_some_and(|fee| {
            fee.bound == FeeBound::Exact
                && crate::amount::input::parse_raw_amount(
                    &fee.amount,
                    u32::from(self.view.chain_id.native_decimals()),
                )
                .is_ok_and(|reviewed| units == reviewed)
        })
    }

    /// Whether the prepared payload pays exactly the view's transfer. Where
    /// a payload holds no recipient or memo, its signer reads them from the
    /// request, which [`Self::validate`] holds to the view. Monero payloads
    /// are compared apart. A Sui one is held to its gas budget alone, and
    /// rebuilt from the request before signing; a payload no transfer
    /// builds is not read here.
    fn transfer_matches(&self) -> Result<bool, SendError> {
        use crate::amount::input::parse_raw_amount;
        use crate::send::payment_memo::PaymentMemo;
        if !matches!(
            self.prepared,
            PreparedPayload::Evm(_)
                | PreparedPayload::AccountTransfer(_)
                | PreparedPayload::Litecoin(_)
                | PreparedPayload::LitecoinPegIn(_)
                | PreparedPayload::Peercoin(_)
                | PreparedPayload::Xrp { .. }
                | PreparedPayload::XrpIssuedPayment(_)
                | PreparedPayload::Stellar { .. }
                | PreparedPayload::StellarAssetPayment(_)
                | PreparedPayload::Ton { .. }
                | PreparedPayload::Near { .. }
                | PreparedPayload::Tron(_)
                | PreparedPayload::Aptos(_)
                | PreparedPayload::Cosmos(_)
                | PreparedPayload::Algorand(_)
                | PreparedPayload::Vechain(_)
                | PreparedPayload::Filecoin(_)
                | PreparedPayload::Tezos(_)
                | PreparedPayload::Starknet(_)
                | PreparedPayload::Hedera(_)
                | PreparedPayload::Solana(_)
                | PreparedPayload::Sui(_)
                | PreparedPayload::Substrate(_)
                | PreparedPayload::Cardano(_)
                | PreparedPayload::Icp(_)
        ) {
            return Ok(true);
        }
        let chain = self.view.chain_id;
        let view = &self.view;
        let contract = self.request.contract_address.as_deref();
        let decimals = match contract {
            Some(_) => self.request.token_decimals,
            None => Some(u32::from(chain.native_decimals())),
        };
        let Some(amount) = decimals.and_then(|places| parse_raw_amount(&view.amount, places).ok())
        else {
            return Ok(false);
        };
        let amount_u64 = u64::try_from(amount).ok();
        let plain = view.additional_payments.is_empty() && view.memo.is_none();
        let text_memo = || PaymentMemo::text(view.memo.as_ref(), chain);
        Ok(match &self.prepared {
            PreparedPayload::Evm(prepared) => {
                let call = crate::send::evm::transfer_call(
                    chain,
                    &view.recipient,
                    &view.amount,
                    contract.zip(self.request.token_decimals),
                )
                .ok();
                plain
                    && prepared.chain_id == chain.evm_chain_id()?
                    && call.is_some_and(|call| {
                        prepared.to.eq_ignore_ascii_case(&call.to)
                            && prepared.value_wei == call.value
                            && prepared.data == call.data
                    })
                    && self.fee_within(prepared.maximum_fee_wei()?)
            }
            PreparedPayload::AccountTransfer(prepared) => match contract {
                None => {
                    self.pays_as_reviewed(prepared)? && self.fee_exact(u128::from(prepared.fee))
                }
                Some(category) if chain.carries_cash_tokens() => {
                    self.sends_cash_token_as_viewed(prepared, category, amount)?
                        && self.fee_exact(u128::from(prepared.fee))
                }
                Some(rune) => {
                    self.sends_rune_as_viewed(prepared, rune, amount)?
                        && self.fee_exact(u128::from(prepared.fee))
                }
            },
            PreparedPayload::Litecoin(prepared) => {
                plain
                    && contract.is_none()
                    && amount_u64 == Some(prepared.amount)
                    && matches!(
                        crate::send::litecoin_mweb::prepared::CanonicalRecipient::parse(
                            chain,
                            &view.recipient,
                        ),
                        Ok(crate::send::litecoin_mweb::prepared::CanonicalRecipient::Script(script))
                            if script == prepared.recipient_script
                    )
                    && self.fee_within(u128::from(prepared.fee))
            }
            // Its recipient and amount are compared with the MWEB checks.
            PreparedPayload::LitecoinPegIn(prepared) => {
                plain
                    && contract.is_none()
                    && self.fee_within(
                        u128::from(prepared.mweb_fee) + u128::from(prepared.canonical_fee),
                    )
            }
            PreparedPayload::Peercoin(prepared) => {
                plain
                    && contract.is_none()
                    && amount_u64 == Some(prepared.amount)
                    && crate::derivation::utxo_address::parse_utxo_address(chain, &view.recipient)
                        .is_ok_and(|address| address.script_pubkey() == prepared.recipient_script)
                    && self.fee_within(u128::from(prepared.fee))
            }
            PreparedPayload::Xrp {
                fee_drops,
                amount_drops,
                ..
            } => {
                view.additional_payments.is_empty()
                    && contract.is_none()
                    && amount_u64 == Some(*amount_drops)
                    && self.fee_within(u128::from(*fee_drops))
            }
            PreparedPayload::XrpIssuedPayment(prepared) => {
                view.additional_payments.is_empty()
                    && contract.is_some_and(|asset| {
                        crate::registry::xrpl_amount::XrplIssue::parse(asset)
                            .is_ok_and(|issue| issue.identifier() == prepared.asset)
                    })
                    && crate::registry::xrpl_amount::IouValue::from_decimal(&view.amount)
                        .is_some_and(|value| value.to_decimal() == prepared.amount)
                    && self.fee_within(u128::from(prepared.fee_drops))
            }
            PreparedPayload::Stellar {
                fee_stroops,
                amount_stroops,
                ..
            } => {
                view.additional_payments.is_empty()
                    && contract.is_none()
                    && u128::try_from(*amount_stroops).ok() == Some(amount)
                    && self.fee_within(u128::from(*fee_stroops))
            }
            PreparedPayload::StellarAssetPayment(prepared) => {
                view.additional_payments.is_empty()
                    && contract.is_some_and(|asset| {
                        crate::registry::stellar_asset::StellarAsset::parse(asset)
                            .is_ok_and(|asset| asset.identifier() == prepared.asset)
                    })
                    && u128::try_from(prepared.amount_stroops).ok() == Some(amount)
                    && self.fee_within(u128::from(prepared.fee_stroops))
            }
            PreparedPayload::Ton {
                amount: sent,
                valid_until,
                jetton,
                ..
            } => {
                view.additional_payments.is_empty()
                    && *sent == amount
                    && self
                        .request
                        .expires_at
                        .is_none_or(|expires_at| u64::from(*valid_until) <= expires_at)
                    && jetton.as_ref().map(|jetton| jetton.master.as_str()) == contract
                    && chain.static_fee_units().is_some_and(|fee| {
                        self.fee_within(
                            fee + jetton
                                .as_ref()
                                .map_or(0, |jetton| u128::from(jetton.attached_nanotons)),
                        )
                    })
            }
            PreparedPayload::Near(prepared) => {
                let gas = chain.near_token_gas_limit()?;
                plain
                    && prepared.signer == view.sender
                    && prepared.recipient == view.recipient
                    && prepared.amount == amount
                    && prepared.token.as_ref().map(|token| token.contract.as_str()) == contract
                    && prepared.token.as_ref().is_none_or(|token| token.gas == gas)
                    && prepared.is_exact()
                    && self.fee_within(prepared.fee_budget)
            }
            PreparedPayload::Tron(prepared) => {
                use crate::send::tron::Transfer;
                let to = view.recipient.as_str();
                let transfer = match (contract, amount_u64) {
                    (Some(asset_id), Some(amount))
                        if chain.token_standard_for_identifier(asset_id)
                            == Some(crate::registry::TokenStandard::Trc10) =>
                    {
                        Some(Transfer::Trc10 {
                            asset_id,
                            to,
                            amount,
                        })
                    }
                    (Some(contract), _)
                        if chain.token_standard_for_identifier(contract)
                            != Some(crate::registry::TokenStandard::Trc10) =>
                    {
                        Some(Transfer::Token {
                            contract,
                            to,
                            amount,
                            fee_limit: crate::send::tron::TRC20_FEE_LIMIT_SUN,
                        })
                    }
                    (None, Some(amount)) => Some(Transfer::Native { to, amount }),
                    _ => None,
                };
                plain
                    && transfer.is_some_and(|transfer| {
                        crate::send::tron::encode(&view.sender, transfer, &prepared.reference)
                            .is_ok_and(|reviewed| reviewed.raw == prepared.raw)
                    })
            }
            PreparedPayload::Aptos(prepared) => {
                let network = chain.aptos_chain_id()?;
                plain
                    && prepared.staking_public_key.is_none()
                    && amount_u64.is_some_and(|amount| {
                        crate::send::aptos::prepare_token_transfer(
                            &view.sender,
                            &view.recipient,
                            amount,
                            prepared.sequence,
                            prepared.gas_price,
                            prepared.max_gas,
                            prepared.expiration,
                            network,
                            contract.unwrap_or("0x1::aptos_coin::AptosCoin"),
                        )
                        .is_ok_and(|reviewed| reviewed.message == prepared.message)
                    })
                    && self
                        .fee_within(u128::from(prepared.max_gas) * u128::from(prepared.gas_price))
            }
            PreparedPayload::Cosmos(prepared) => {
                let network = chain.cosmos_network()?;
                view.additional_payments.is_empty()
                    && contract.is_none()
                    && prepared.chain_id == network.chain_id
                    && prepared.denom == network.denom
                    && matches!(
                        &prepared.message,
                        super::cosmos::CosmosMessage::Send { recipient, amount: sent }
                            if recipient.eq_ignore_ascii_case(&view.recipient) && *sent == amount
                    )
                    && prepared.memo == text_memo()?
                    && self.fee_within(prepared.fee)
            }
            PreparedPayload::Algorand(prepared) => {
                view.additional_payments.is_empty()
                    && contract.is_none()
                    && prepared.note == text_memo()?
                    && crate::derivation::algorand::decode_address(&view.recipient).is_ok_and(
                        |key| {
                            crate::derivation::algorand::address_from_public_key(&key)
                                == prepared.receiver
                        },
                    )
                    && prepared.amount == amount
                    && self.fee_within(u128::from(prepared.fee))
            }
            PreparedPayload::Vechain(prepared) => {
                let same = |a: Option<&str>, b: Option<&str>| match (a, b) {
                    (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                    (a, b) => a.is_none() && b.is_none(),
                };
                plain
                    && prepared.chain_tag == chain.thor_network()?.chain_tag()
                    && prepared.recipient.eq_ignore_ascii_case(&view.recipient)
                    && same(prepared.token.as_deref(), contract)
                    && prepared.amount == amount
                    && u128::from(prepared.gas)
                        .checked_mul(prepared.max_fee_per_gas)
                        .is_some_and(|fee| self.fee_within(fee))
            }
            PreparedPayload::Filecoin(prepared) => {
                plain
                    && contract.is_none()
                    && prepared.recipient == view.recipient
                    && prepared.value == amount
                    && prepared
                        .maximum_fee()
                        .is_some_and(|fee| self.fee_within(fee))
            }
            PreparedPayload::Tezos(prepared) => {
                plain
                    && contract.is_none()
                    && prepared.destination == view.recipient
                    && prepared.amount == amount
                    && prepared
                        .total_fee()
                        .checked_add(prepared.max_burn(chain)?)
                        .is_some_and(|fee| self.fee_within(fee))
            }
            PreparedPayload::Starknet(prepared) => {
                use crate::derivation::starknet::{decode_address, parse_felt};
                let token = match contract {
                    Some(contract) => decode_address(chain, contract).ok(),
                    None => parse_felt(chain.starknet_network()?.fee_token),
                };
                plain
                    && token == Some(prepared.token)
                    && decode_address(chain, &view.recipient)
                        .is_ok_and(|recipient| recipient == prepared.recipient)
                    && prepared.amount == amount
                    && self.fee_within(prepared.max_fee()?)
            }
            PreparedPayload::Hedera(prepared) => {
                view.additional_payments.is_empty()
                    && contract.is_none()
                    && crate::derivation::hedera::HederaAccountId::parse(chain, &view.recipient)
                        .is_ok_and(|recipient| recipient.to_string() == prepared.recipient)
                    && prepared.amount == amount
                    && prepared.memo == text_memo()?
                    && self.fee_within(prepared.max_fee)
            }
            // The fee is what the message pays the network, read from its
            // bytes; the rent a token payment carries to its recipient's new
            // account is the recipient's, stated with the transfer's terms.
            PreparedPayload::Solana(prepared) => {
                view.additional_payments.is_empty()
                    && prepared.account_seed.is_none()
                    && prepared.stake_rent.is_none()
                    && self.pays_solana_as_viewed(prepared, contract, decimals, amount_u64)?
                    && super::solana::message_fee_at_most(&prepared.message)
                        .is_some_and(|fee| self.fee_within(u128::from(fee)))
            }
            PreparedPayload::Cardano(prepared) => {
                let sent = |output: &crate::send::cardano::CardanoOutput| match contract {
                    None => u128::from(output.lovelace) == amount && output.assets.is_empty(),
                    Some(asset) => crate::registry::cardano_asset::CardanoAssetId::parse(asset)
                        .is_ok_and(|asset| {
                            matches!(output.assets.as_slice(), [held]
                                    if held.asset == asset.identifier()
                                        && u128::from(held.quantity) == amount)
                        }),
                };
                view.additional_payments.is_empty()
                    && prepared.script.is_none()
                    && prepared.staking.is_none()
                    && prepared.message == crate::send::cardano::message_lines(text_memo()?)
                    && prepared
                        .outputs
                        .split_first()
                        .is_some_and(|(first, change)| {
                            first.address == view.recipient
                                && sent(first)
                                && change.iter().all(|output| output.address == view.sender)
                        })
                    && self.fee_within(u128::from(prepared.fee))
            }
            PreparedPayload::Sui(prepared) => {
                plain && self.fee_within(u128::from(prepared.gas_budget))
            }
            // The coin's transfer is encoded again whole. An asset's is too,
            // but for the two bytes naming the runtime's call, which only the
            // network's metadata says and signing compares with it.
            PreparedPayload::Substrate(prepared) => {
                use crate::derivation::polkadot::decode_ss58;
                let recipient = decode_ss58(chain, &view.recipient)?;
                let call = match (&prepared.asset, contract) {
                    (None, None) => (prepared.amount == amount).then(|| {
                        super::substrate::native_transfer_call(
                            &prepared.runtime,
                            &recipient,
                            amount,
                        )
                    }),
                    (Some(asset), Some(id))
                        if id.parse() == Ok(asset.id)
                            && asset.recipient == recipient
                            && asset.amount == amount
                            && decimals == Some(u32::from(asset.decimals))
                            && prepared.amount == 0 =>
                    {
                        match prepared.call_data.as_slice() {
                            [pallet, call, ..] => Some(asset.call_data(
                                crate::api::substrate_json_rpc::AssetTransferCall {
                                    pallet: *pallet,
                                    call: *call,
                                },
                            )),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                plain
                    && decode_ss58(chain, &view.sender)? == prepared.sender
                    && call.is_some_and(|call| call == prepared.call_data)
                    && self.fee_within(prepared.fee)
            }
            PreparedPayload::Icp(prepared) => {
                plain
                    && contract.is_none()
                    && prepared.recipient == view.recipient.to_lowercase()
                    && u128::from(prepared.amount) == amount
                    && chain.static_fee_units() == Some(u128::from(prepared.fee))
            }
            _ => true,
        })
    }

    /// Whether a rune's send is the view's: its recipient's output first,
    /// then the wallet's, then the runestone moving exactly the amount of
    /// that rune to the first and the rest to the second, then at most
    /// change to the wallet.
    fn sends_rune_as_viewed(
        &self,
        prepared: &super::account_utxo::PreparedAccountTransfer,
        rune: &str,
        amount: u128,
    ) -> Result<bool, SendError> {
        let chain = self.view.chain_id;
        let Some(rune) = super::runes::RuneId::parse(rune) else {
            return Ok(false);
        };
        let (recipient, silent) = super::account_utxo::payment_script(chain, &self.view.recipient)?;
        let own = super::account_utxo::source_script(chain, &self.view.sender)?;
        let stone = super::runes::transfer_runestone(rune, amount, 0, 1);
        Ok(silent.is_none()
            && self.view.memo.is_none()
            && self.view.additional_payments.is_empty()
            && prepared.silent_payments.is_empty()
            && match prepared.outputs.as_slice() {
                [(paid, _), (returned, _), (runestone, 0), rest @ ..] => {
                    *paid == recipient
                        && *returned == own
                        && *runestone == stone
                        && match rest {
                            [] => true,
                            [(script, _)] => *script == own,
                            _ => false,
                        }
                }
                _ => false,
            })
    }

    /// Whether a CashToken's send is the view's: every token it spends is of
    /// that category, the amount in its recipient's output first, the rest
    /// in the wallet's, then at most change to the wallet.
    fn sends_cash_token_as_viewed(
        &self,
        prepared: &super::account_utxo::PreparedAccountTransfer,
        category: &str,
        amount: u128,
    ) -> Result<bool, SendError> {
        use crate::registry::cash_token::{fungible_totals, parse_category};
        let chain = self.view.chain_id;
        let own = super::account_utxo::source_script(chain, &self.view.sender)?;
        let spent = fungible_totals(
            prepared
                .inputs
                .iter()
                .map(|input| input.utxo.script_pubkey.as_slice()),
        );
        let (Some(spent), Some(id)) = (spent, parse_category(category)) else {
            return Ok(false);
        };
        let (Some(held), 1) = (spent.get(&id), spent.len()) else {
            return Ok(false);
        };
        let paid = super::cash_tokens::transfer_outputs(
            chain,
            category,
            amount,
            *held,
            &self.view.recipient,
            &own,
        )?;
        let fields: Vec<&[u8]> = prepared
            .outputs
            .iter()
            .map(|(field, _)| field.as_slice())
            .collect();
        Ok(self.view.memo.is_none()
            && self.view.additional_payments.is_empty()
            && prepared.silent_payments.is_empty()
            && fields
                .strip_prefix(
                    paid.iter()
                        .map(Vec::as_slice)
                        .collect::<Vec<_>>()
                        .as_slice(),
                )
                .is_some_and(|rest| matches!(rest, []) || *rest == [own.as_slice()]))
    }

    /// Whether a Solana transfer's message is the one the view makes: SOL
    /// from the sender to the recipient, or the token's transfer of the
    /// amount between their associated accounts, with the memo and the
    /// references reviewed.
    fn pays_solana_as_viewed(
        &self,
        prepared: &super::solana::PreparedSolanaTransaction,
        mint: Option<&str>,
        decimals: Option<u32>,
        amount: Option<u64>,
    ) -> Result<bool, SendError> {
        use crate::derivation::solana::decode_b58_32;
        let (Ok(payer), Ok(recipient), Some(amount)) = (
            decode_b58_32(&self.view.sender),
            decode_b58_32(&self.view.recipient),
            amount,
        ) else {
            return Ok(false);
        };
        if prepared.payer != payer {
            return Ok(false);
        }
        let as_viewed = match (&prepared.token, mint) {
            (None, None) => true,
            (Some(token), Some(mint)) => {
                token.mint == mint
                    && decimals == Some(u32::from(token.decimals))
                    && token.amount == amount
            }
            _ => false,
        };
        Ok(as_viewed
            && prepared.message
                == super::solana::transfer_message(
                    &payer,
                    &recipient,
                    amount,
                    prepared.token.as_ref(),
                    &super::solana::PayeeMarks::of(&self.request)?,
                    &prepared.blockhash,
                )?)
    }

    /// The operation is exactly what the prepared payload does, and a
    /// payload only an operation builds carries one.
    fn validate_operation(&self) -> Result<(), SendError> {
        self.validate_litecoin_mweb()?;
        self.validate_monero()?;
        let altered = || SendError::invalid("The wallet operation was altered");
        let Some(operation) = &self.view.operation else {
            return match self.prepared {
                PreparedPayload::ZcashShielded(_)
                | PreparedPayload::LitecoinMweb(_)
                | PreparedPayload::Inscription(_)
                | PreparedPayload::CommitReturn(_)
                | PreparedPayload::XrpAccountDelete { .. }
                | PreparedPayload::StellarAccountMerge { .. }
                | PreparedPayload::NearDeleteKey(_)
                | PreparedPayload::SuiMerge(_)
                | PreparedPayload::SolanaAccountClosure(_)
                | PreparedPayload::XrpTrustSet(_)
                | PreparedPayload::StellarChangeTrust(_) => Err(altered()),
                // Staking builds a NEAR call too; anything else is an
                // operation's.
                PreparedPayload::NearFunctionCall(_) if self.view.staking.is_none() => {
                    Err(altered())
                }
                _ => Ok(()),
            };
        };
        if self.view.staking.is_some() {
            return Err(altered());
        }
        let (units, bound) = self.operation_fee(operation)?.ok_or_else(altered)?;
        let fee = NetworkFee::of_units(self.view.chain_id, units, bound);
        if self
            .view
            .review
            .network_fee
            .as_ref()
            .is_none_or(|reviewed| reviewed.amount != fee.amount || reviewed.bound != fee.bound)
        {
            return Err(altered());
        }
        Ok(())
    }

    /// Whether an account transfer is a Bitcoin one, signalling
    /// replace-by-fee on a network that takes Bitcoin's send options.
    fn replaces_on_bitcoin(&self, prepared: &super::account_utxo::PreparedAccountTransfer) -> bool {
        prepared.protocol == super::account_utxo::AccountProtocol::Bitcoin
            && self.view.chain_id.takes_utxo_send_options()
    }

    /// Whether an account transfer's outputs are the reviewed payments in
    /// order (the recipient's, each additional one's, the memo's), each
    /// silent payment's waiting for its key, then at most one output of
    /// change to the sender.
    fn pays_as_reviewed(
        &self,
        prepared: &super::account_utxo::PreparedAccountTransfer,
    ) -> Result<bool, SendError> {
        let chain = self.view.chain_id;
        let decimals = u32::from(chain.native_decimals());
        let mut payments = Vec::new();
        let mut silent_payments = Vec::new();
        let reviewed = std::iter::once((&self.view.recipient, &self.view.amount)).chain(
            self.view
                .additional_payments
                .iter()
                .map(|payment| (&payment.address, &payment.amount)),
        );
        for (address, amount) in reviewed {
            let (script, silent) = super::account_utxo::payment_script(chain, address)?;
            if let Some(address) = silent {
                silent_payments.push(super::account_utxo::SilentPaymentOutput {
                    output: payments.len(),
                    address,
                });
            }
            payments.push((
                script,
                crate::amount::decimal::to_units(amount, decimals)
                    .and_then(|units| u64::try_from(units).ok())
                    .ok_or_else(|| SendError::invalid("Invalid amount"))?,
            ));
        }
        if let Some(memo) = &self.view.memo {
            payments.push((super::bitcoin::op_return_script(chain, memo)?, 0));
        }
        let change = super::account_utxo::source_script(chain, &self.view.sender)?;
        Ok(prepared.outputs.starts_with(&payments)
            && prepared.silent_payments == silent_payments
            && match &prepared.outputs[payments.len().min(prepared.outputs.len())..] {
                [] => true,
                [(script, _)] => *script == change,
                _ => false,
            })
    }

    /// Whether an account transfer pays one output, the reviewed amount, to
    /// the sender's own address, the recipient, with nothing else reviewed.
    fn returns_to_sender(
        &self,
        prepared: &super::account_utxo::PreparedAccountTransfer,
    ) -> Result<bool, SendError> {
        let chain = self.view.chain_id;
        Ok(self.view.recipient == self.view.sender
            && self.view.memo.is_none()
            && self.view.additional_payments.is_empty()
            && prepared.silent_payments.is_empty()
            && matches!(prepared.outputs.as_slice(), [(script, value)]
                if *script == super::account_utxo::source_script(chain, &self.view.sender)?
                    && crate::amount::decimal::from_units(
                        u128::from(*value),
                        u32::from(chain.native_decimals()),
                    ) == self.view.amount))
    }

    /// Whether an account transfer returns `asset`, whose send it cancels,
    /// to the wallet whole: an inscription's coin, the first input, all in
    /// the first output and at the script it was at, so that every satoshi
    /// of it stays there; a rune's in a first output at the sender's
    /// address, where ord moves the runes of every input without a
    /// runestone, and none is here. Then at most change to the sender, the
    /// reviewed amount being all the outputs hold.
    fn returns_asset(
        &self,
        prepared: &super::account_utxo::PreparedAccountTransfer,
        asset: &str,
    ) -> Result<bool, SendError> {
        let chain = self.view.chain_id;
        let own = super::account_utxo::source_script(chain, &self.view.sender)?;
        let (Some(coin), Some(((script, value), change))) =
            (prepared.inputs.first(), prepared.outputs.split_first())
        else {
            return Ok(false);
        };
        let whole = if crate::api::unisat_open_api::inscription_id(asset).as_deref() == Some(asset)
        {
            *script == coin.utxo.script_pubkey && *value == coin.utxo.value
        } else {
            super::runes::RuneId::parse(asset).is_some_and(|rune| rune.to_string() == asset)
                && *script == own
        };
        let returned: u128 = prepared
            .outputs
            .iter()
            .map(|(_, value)| u128::from(*value))
            .sum();
        Ok(whole
            && chain.carries_ordinals()
            && prepared.protocol == super::account_utxo::AccountProtocol::Bitcoin
            && prepared.silent_payments.is_empty()
            && match change {
                [] => true,
                [(script, _)] => *script == own,
                _ => false,
            }
            && self.view.recipient == self.view.sender
            && self.view.asset == chain.coin_symbol()
            && self.view.memo.is_none()
            && self.view.additional_payments.is_empty()
            && self.view.amount
                == crate::amount::decimal::from_units(returned, u32::from(chain.native_decimals())))
    }

    /// Whether the artifact and its request name `amount` of the BRC-20
    /// token `ticker`, written as its indexers read one, and nothing beside
    /// it.
    fn names_brc20(&self, ticker: &str, amount: &str) -> bool {
        use crate::registry::TokenStandard::Brc20;
        crate::catalog::tokens::validate_protocol_identifier(self.view.chain_id, Brc20, ticker)
            .is_ok_and(|identifier| {
                self.view.asset == identifier
                    && self.request.contract_address.as_ref() == Some(&identifier)
            })
            && self.request.token_standard == Some(Brc20)
            && self.view.symbol == ticker
            && self.view.amount == amount
            && crate::amount::decimal::canonical(amount).as_deref() == Some(amount)
            && self.request.token_decimals.is_some_and(|places| {
                crate::amount::decimal::to_units(amount, places).is_some_and(|units| units > 0)
            })
            && self.view.memo.is_none()
            && self.view.additional_payments.is_empty()
    }

    /// Whether the prepared message or transfer, which takes a pending one's
    /// nonce, is what was reviewed: a payment, or as a `cancel` nothing of
    /// the network's coin to the sender's own address.
    fn replaces_as_reviewed(&self, cancel: bool) -> Result<bool, SendError> {
        let coin = self.view.chain_id.coin_symbol();
        let asset = self.request.contract_address.as_deref().unwrap_or(coin);
        let nothing_to_self = asset == coin
            && self.view.recipient == self.view.sender
            && crate::amount::decimal::is_zero(&self.view.amount);
        Ok(self.view.asset == asset && cancel == nothing_to_self && self.transfer_matches()?)
    }

    /// What the prepared payload pays the network, in base units of the
    /// coin, and how — when it is exactly `operation` and nothing else.
    /// `None` when it is not.
    fn operation_fee(
        &self,
        operation: &WalletOperation,
    ) -> Result<Option<(u128, FeeBound)>, SendError> {
        use FeeBound::{AtMost, Exact};
        let fee = |exact: bool, units: u128, bound: FeeBound| exact.then_some((units, bound));
        Ok(match (operation, &self.prepared) {
            // The approval's revocation on the contract keeping it, with no
            // value: anything else signed under its name would be another
            // call. Its fee is the call's ceiling.
            (
                WalletOperation::RevokeApproval {
                    token,
                    spender,
                    approval,
                },
                PreparedPayload::Evm(prepared),
            ) => fee(
                [&prepared.to, &self.view.recipient].iter().all(|contract| {
                    contract.eq_ignore_ascii_case(approval.keeper(self.view.chain_id, token))
                }) && self.view.asset.eq_ignore_ascii_case(token)
                    && prepared.value_wei == 0
                    && prepared.data == approval.revocation_call(token, spender)?,
                prepared.maximum_fee_wei()?,
                AtMost,
            ),
            // `execTransaction` on the Safe, with no value, of exactly the
            // transaction whose hash is named: no gas refund, which would
            // be a payment out of the Safe, and nothing the hash does not
            // cover but the signatures.
            (
                WalletOperation::ExecuteSafe {
                    safe,
                    transaction,
                    nonce,
                    changes_signers,
                    ..
                },
                PreparedPayload::Evm(prepared),
            ) => {
                use super::safe::{SafeTx, parse_address};
                let address = parse_address(safe)?;
                let named =
                    crate::api::evm_safe::executed_call(&prepared.data).is_some_and(|call| {
                        let tx = SafeTx {
                            value: call.value,
                            operation: call.operation,
                            ..SafeTx::call(call.to, 0, call.data, *nonce)
                        };
                        tx.exec_calldata(&call.signatures) == prepared.data
                            && tx.changes_control(&address).ok() == Some(*changes_signers)
                            && format!("0x{}", hex::encode(tx.hash(prepared.chain_id, &address)))
                                == *transaction
                    });
                fee(
                    named
                        && prepared.to.eq_ignore_ascii_case(safe)
                        && self.view.recipient.eq_ignore_ascii_case(safe)
                        && self.view.amount == "0"
                        && prepared.value_wei == 0,
                    prepared.maximum_fee_wei()?,
                    AtMost,
                )
            }
            // The factory's call for a Safe of exactly these owners and this
            // threshold on the network the payload is for, with no value:
            // built again from them, address included, and compared whole.
            (
                WalletOperation::DeploySafe {
                    safe,
                    owners,
                    threshold,
                    version,
                },
                PreparedPayload::Evm(prepared),
            ) => {
                use super::safe::{DEPLOYED_VERSION, PROXY_FACTORY, SafeDeployment, address_text};
                let deployment = SafeDeployment::new(prepared.chain_id, owners, *threshold)?;
                let factory = address_text(&PROXY_FACTORY.address());
                fee(
                    prepared.data == deployment.calldata()
                        && *safe == address_text(&deployment.address())
                        && *version == DEPLOYED_VERSION
                        && prepared.to.eq_ignore_ascii_case(&factory)
                        && self.view.recipient.eq_ignore_ascii_case(&factory)
                        && self.view.amount == "0"
                        && prepared.value_wei == 0,
                    prepared.maximum_fee_wei()?,
                    AtMost,
                )
            }
            // `cancel_as_multi` whole, of the operation the account's
            // signatories, the sender among them, hold on the named call.
            (
                WalletOperation::CancelMultisig {
                    account,
                    transaction,
                    timepoint,
                    deposit,
                    ..
                },
                PreparedPayload::Substrate(prepared),
            ) => {
                use crate::derivation::polkadot::decode_ss58;
                let chain = self.view.chain_id;
                let account = decode_ss58(chain, account)?;
                let ended = super::substrate_multisig::cancelled_operation(
                    &prepared.sender,
                    &prepared.call_data,
                );
                fee(
                    self.view.recipient == self.view.sender
                        && prepared.sender == decode_ss58(chain, &self.view.sender)?
                        && ended.is_some_and(|ended| {
                            let (height, index) = ended.timepoint;
                            ended.account == account
                                && format!("0x{}", hex::encode(ended.call_hash)) == *transaction
                                && format!("{height}-{index}") == *timepoint
                        })
                        && prepared.amount == 0
                        && prepared.asset.is_none()
                        && self.view.amount == *deposit,
                    prepared.fee,
                    Exact,
                )
            }
            // The claim alone, from the account it pays.
            (
                WalletOperation::ClaimStakingRewards { rewards },
                PreparedPayload::Cosmos(prepared),
            ) => {
                let network = self.view.chain_id.cosmos_network()?;
                fee(
                    self.view.chain_id.registers_staking()
                        && self.view.recipient == self.view.sender
                        && prepared.sender == self.view.sender
                        && prepared.chain_id == network.chain_id
                        && prepared.denom == network.denom
                        && prepared.message == super::cosmos::CosmosMessage::WithdrawStakingRewards
                        && prepared.memo.is_empty()
                        && self.view.amount == *rewards,
                    prepared.fee,
                    Exact,
                )
            }
            // Every transparent output moves to the wallet's own shielded
            // pool: no payment to anyone, the change is the amount.
            (
                WalletOperation::ShieldTransparent { amount },
                PreparedPayload::ZcashShielded(prepared),
            ) => fee(
                prepared.payments.is_empty()
                    && prepared.transparent_in_zat > 0
                    && prepared.shielded_in_zat == 0
                    && *amount == self.view.amount
                    && *amount
                        == crate::amount::decimal::from_units(u128::from(prepared.change_zat), 8),
                u128::from(prepared.fee_zat),
                Exact,
            ),
            // Transparent funds pegged into the wallet's own MWEB
            // address: the amount is what arrives there.
            (
                WalletOperation::ShieldTransparent { amount },
                PreparedPayload::LitecoinPegIn(prepared),
            ) => {
                let paid = prepared
                    .mweb_fee
                    .checked_add(prepared.canonical_fee)
                    .ok_or_else(|| SendError::invalid("The peg-in's fee overflows"))?;
                fee(*amount == self.view.amount, u128::from(paid), Exact)
            }
            // A payment out of MWEB funds carries no memo.
            (
                WalletOperation::ShieldedPayment { memo },
                PreparedPayload::LitecoinMweb(prepared),
            ) => fee(memo.is_none(), u128::from(prepared.fee), Exact),
            // The payments the proposal makes, from shielded notes alone:
            // the reviewed recipient's, amount and memo, then each further
            // one's, in order, and no other.
            (
                WalletOperation::ShieldedPayment { memo },
                PreparedPayload::ZcashShielded(prepared),
            ) => {
                let decimals = u32::from(self.view.chain_id.native_decimals());
                let reviewed = std::iter::once((&self.view.recipient, &self.view.amount, memo))
                    .chain(
                        self.view
                            .additional_payments
                            .iter()
                            .map(|payment| (&payment.address, &payment.amount, &payment.memo)),
                    );
                fee(
                    prepared.transparent_in_zat == 0
                        && self.view.memo.is_none()
                        && prepared.payments.len() == 1 + self.view.additional_payments.len()
                        && prepared.payments.iter().zip(reviewed).all(
                            |(paid, (address, amount, memo))| {
                                paid.address == *address
                                    && paid.memo == *memo
                                    && crate::amount::decimal::from_units(
                                        u128::from(paid.zatoshis),
                                        decimals,
                                    ) == *amount
                            },
                        ),
                    u128::from(prepared.fee_zat),
                    Exact,
                )
            }
            // The collection's `safeTransferFrom` of exactly this token
            // and quantity, from the wallet to the reviewed recipient,
            // with no value.
            (
                WalletOperation::TransferNft {
                    contract,
                    standard,
                    token_id,
                    quantity,
                    ..
                },
                PreparedPayload::Evm(prepared),
            ) => fee(
                prepared.to.eq_ignore_ascii_case(contract)
                    && self.view.asset.eq_ignore_ascii_case(contract)
                    && self.view.amount == *quantity
                    && prepared.value_wei == 0
                    && prepared.data
                        == super::evm::encode_nft_transfer(
                            *standard,
                            &self.view.sender,
                            &self.view.recipient,
                            token_id,
                            quantity,
                        )?,
                prepared.maximum_fee_wei()?,
                AtMost,
            ),
            // The token, and only it, paid to the reviewed recipient
            // first, with no staking or message riding along.
            (
                WalletOperation::TransferNft {
                    contract,
                    token_id,
                    quantity,
                    ..
                },
                PreparedPayload::Cardano(prepared),
            ) => {
                let asset = crate::registry::cardano_asset::CardanoAssetId::new(contract, token_id)
                    .map_err(|_| SendError::invalid("The wallet operation was altered"))?
                    .identifier();
                fee(
                    prepared.staking.is_none()
                        && prepared.message.is_empty()
                        && self.view.asset == asset
                        && self.view.amount == *quantity
                        && prepared.outputs.first().is_some_and(|output| {
                            output.address == self.view.recipient
                                && matches!(output.assets.as_slice(), [sent]
                                    if sent.asset == asset
                                        && sent.quantity.to_string() == *quantity)
                        }),
                    u128::from(prepared.fee),
                    Exact,
                )
            }
            // The output holding the inscription spent first and paid
            // whole to the reviewed recipient first, so every satoshi of
            // it, the inscribed one included, lands there; then at most
            // change to the sender.
            (
                WalletOperation::TransferNft {
                    contract,
                    standard: crate::registry::NftStandard::Ordinals,
                    token_id,
                    quantity,
                    collection,
                },
                PreparedPayload::AccountTransfer(prepared),
            ) => {
                let chain = self.view.chain_id;
                let (script, silent) =
                    super::account_utxo::payment_script(chain, &self.view.recipient)?;
                let change = super::account_utxo::source_script(chain, &self.view.sender)?;
                fee(
                    chain.carries_ordinals()
                        && prepared.protocol == super::account_utxo::AccountProtocol::Bitcoin
                        && crate::api::unisat_open_api::inscription_id(contract).as_ref()
                            == Some(contract)
                        && token_id.parse::<i64>().is_ok()
                        && collection.is_empty()
                        && *quantity == "1"
                        && self.view.amount == "1"
                        && self.view.asset == *contract
                        && self.view.memo.is_none()
                        && self.view.additional_payments.is_empty()
                        && prepared.silent_payments
                            == silent
                                .map(|address| super::account_utxo::SilentPaymentOutput {
                                    output: 0,
                                    address,
                                })
                                .into_iter()
                                .collect::<Vec<_>>()
                        && match (prepared.inputs.first(), prepared.outputs.as_slice()) {
                            (Some(first), [(paid, value), rest @ ..]) => {
                                *paid == script
                                    && *value == first.utxo.value
                                    && match rest {
                                        [] => true,
                                        [(script, _)] => *script == change,
                                        _ => false,
                                    }
                            }
                            _ => false,
                        },
                    u128::from(prepared.fee),
                    Exact,
                )
            }
            // The commit and the reveal of exactly this text, at the
            // reviewed fees, the inscription left at the recipient and any
            // change at the sender.
            (
                WalletOperation::InscribeBrc20Transfer {
                    ticker,
                    amount,
                    content,
                    inscription,
                    commit_txid,
                    postage,
                    commit_fee,
                    reveal_fee,
                },
                PreparedPayload::Inscription(prepared),
            ) => {
                let chain = self.view.chain_id;
                let coins = |sats: u64| {
                    crate::amount::decimal::from_units(
                        u128::from(sats),
                        u32::from(chain.native_decimals()),
                    )
                };
                prepared.validate(chain)?;
                let change = super::account_utxo::source_script(chain, &self.view.sender)?;
                fee(
                    self.names_brc20(ticker, amount)
                        && self.view.recipient == prepared.holder.address
                        && *content == prepared.content
                        && *content == super::inscription::transfer_content(ticker, amount)
                        && *inscription == prepared.inscription_id()?
                        && *commit_txid == prepared.commit_txid().to_string()
                        && *postage == coins(super::inscription::POSTAGE)
                        && *commit_fee == coins(prepared.commit.fee)
                        && *reveal_fee == coins(prepared.reveal_fee)
                        && prepared.commit.outputs[1..]
                            .iter()
                            .all(|(script, _)| *script == change),
                    u128::from(prepared.commit.fee) + u128::from(prepared.reveal_fee),
                    Exact,
                )
            }
            // The output holding the inscription spent first and paid whole
            // to the recipient first, as an inscription's send does: back to
            // the address it is at to cancel, and to another to send. Then
            // at most change to the sender.
            (
                WalletOperation::TransferBrc20 {
                    ticker,
                    amount,
                    inscription,
                    number,
                    cancel,
                },
                PreparedPayload::AccountTransfer(prepared),
            ) => {
                let chain = self.view.chain_id;
                let recipient = super::account_utxo::recipient_script(chain, &self.view.recipient)?;
                let change = super::account_utxo::source_script(chain, &self.view.sender)?;
                fee(
                    self.names_brc20(ticker, amount)
                        && chain.carries_ordinals()
                        && prepared.protocol == super::account_utxo::AccountProtocol::Bitcoin
                        && prepared.silent_payments.is_empty()
                        && crate::api::unisat_open_api::inscription_id(inscription).as_ref()
                            == Some(inscription)
                        && number.parse::<i64>().is_ok()
                        && match (prepared.inputs.first(), prepared.outputs.as_slice()) {
                            (Some(first), [(paid, value), rest @ ..]) => {
                                *paid == recipient
                                    && *cancel == (recipient == first.utxo.script_pubkey)
                                    && *value == first.utxo.value
                                    && rest.len() < 2
                                    && rest.iter().all(|(script, _)| *script == change)
                            }
                            _ => false,
                        },
                    u128::from(prepared.fee),
                    Exact,
                )
            }
            // Outputs only this text's commits pay, all of them back to the
            // sender's own address in the network's coin.
            (
                WalletOperation::ReturnBrc20Commit {
                    ticker,
                    amount,
                    address,
                },
                PreparedPayload::CommitReturn(prepared),
            ) => {
                let chain = self.view.chain_id;
                prepared.validate(chain)?;
                fee(
                    prepared.content == super::inscription::transfer_content(ticker, amount)
                        && prepared.coins.first().is_some_and(|coin| {
                            crate::derivation::utxo_address::script_address(
                                chain,
                                &coin.script_pubkey,
                            )
                            .as_ref()
                                == Some(address)
                        })
                        && self.view.recipient == self.view.sender
                        && prepared.recipient_script
                            == super::account_utxo::source_script(chain, &self.view.sender)?
                        && self.view.asset == chain.coin_symbol()
                        && self.request.contract_address.is_none()
                        && self.view.memo.is_none()
                        && self.view.additional_payments.is_empty()
                        && self.view.amount
                            == crate::amount::decimal::from_units(
                                u128::from(prepared.amount),
                                u32::from(chain.native_decimals()),
                            ),
                    u128::from(prepared.fee),
                    Exact,
                )
            }
            (
                WalletOperation::CloseAccount { destination, .. },
                PreparedPayload::XrpAccountDelete {
                    fee_drops: paid, ..
                }
                | PreparedPayload::StellarAccountMerge {
                    fee_stroops: paid, ..
                },
            ) => fee(
                self.view.recipient == *destination,
                u128::from(*paid),
                Exact,
            ),
            (
                WalletOperation::CloseTokenAccounts { accounts, .. },
                PreparedPayload::SolanaAccountClosure(prepared),
            ) => match prepared.transaction.network_fee {
                Some(paid) => fee(
                    self.view.recipient == self.view.sender
                        && prepared
                            .accounts
                            .iter()
                            .map(|(account, _)| account)
                            .eq(accounts.iter())
                        && prepared.is_exact(&self.view.sender),
                    u128::from(paid),
                    Exact,
                ),
                None => None,
            },
            // The gas budget is the most the merge costs; a merge often
            // refunds more storage than it spends.
            (
                WalletOperation::MergeCoins { coin_type, objects },
                PreparedPayload::SuiMerge(prepared),
            ) => fee(
                self.view.recipient == self.view.sender
                    && prepared.coin_type == *coin_type
                    && prepared.object_count() as u64 == *objects
                    && *objects > 1
                    && prepared.is_exact(&self.view.sender),
                u128::from(prepared.transaction.gas_budget),
                AtMost,
            ),
            // The gas coins it is paid with stay the wallet's, and it uses
            // nothing else.
            (
                WalletOperation::ReplaceTransaction {
                    replaced,
                    cancel: true,
                    asset: None,
                },
                PreparedPayload::SuiMerge(prepared),
            ) => fee(
                bs58::decode(replaced)
                    .into_vec()
                    .is_ok_and(|digest| digest.len() == 32)
                    && self.view.asset == self.view.chain_id.coin_symbol()
                    && self.view.recipient == self.view.sender
                    && crate::amount::decimal::is_zero(&self.view.amount)
                    && prepared.coin_type == crate::api::sui_graphql::SUI_COIN_TYPE
                    && prepared.merged.is_empty()
                    && prepared.is_exact(&self.view.sender),
                u128::from(prepared.transaction.gas_budget),
                AtMost,
            ),
            // One payment, to the wallet itself, of what the outputs it
            // spends hold less the fee; `validate_monero` holds the payload
            // to the amount and the fee the review states.
            (
                WalletOperation::ReplaceTransaction {
                    replaced,
                    cancel: true,
                    asset: None,
                },
                PreparedPayload::Monero(prepared),
            ) => fee(
                is_txid(replaced)
                    && self.view.asset == self.view.chain_id.coin_symbol()
                    && self.view.recipient == self.view.sender
                    && self.view.memo.is_none()
                    && self.view.additional_payments.is_empty(),
                u128::from(prepared.fee),
                Exact,
            ),
            // The line it names and nothing else, set to the largest
            // limit or removed: the account changes its own line.
            (
                WalletOperation::TrustAsset { asset, .. }
                | WalletOperation::RemoveTrustLine { asset, .. },
                PreparedPayload::XrpTrustSet(prepared),
            ) => {
                let removes = matches!(operation, WalletOperation::RemoveTrustLine { .. });
                fee(
                    self.view.recipient == self.view.sender
                        && prepared.asset == *asset
                        && prepared.removes() == removes
                        && (removes
                            || prepared.limit
                                == crate::registry::xrpl_amount::IouValue::parse(
                                    super::xrp_issued::MAX_TRUST_LIMIT,
                                )
                                .expect("the largest limit")
                                .to_decimal()),
                    u128::from(prepared.fee_drops),
                    Exact,
                )
            }
            (
                WalletOperation::TrustAsset { asset, .. }
                | WalletOperation::RemoveTrustLine { asset, .. },
                PreparedPayload::StellarChangeTrust(prepared),
            ) => {
                let removes = matches!(operation, WalletOperation::RemoveTrustLine { .. });
                fee(
                    self.view.recipient == self.view.sender
                        && prepared.asset == *asset
                        && prepared.removes() == removes
                        && (removes || prepared.limit_stroops == super::stellar::MAX_TRUST_LIMIT),
                    u128::from(prepared.fee_stroops),
                    Exact,
                )
            }
            // A speed-up's outputs are its reviewed payments; a cancel's
            // one output returns the rest to the wallet, beside the one
            // holding the asset whose send it cancels.
            (
                WalletOperation::ReplaceTransaction {
                    replaced,
                    cancel,
                    asset,
                },
                PreparedPayload::AccountTransfer(prepared),
            ) => fee(
                is_txid(replaced)
                    && match (cancel, asset) {
                        (false, None) => {
                            self.replaces_on_bitcoin(prepared) && self.pays_as_reviewed(prepared)?
                        }
                        (true, None) => {
                            let chain = self.view.chain_id;
                            chain.utxo_replacement().is_some()
                                && prepared.protocol
                                    == super::account_utxo::AccountProtocol::for_chain(chain)?
                                && self.returns_to_sender(prepared)?
                        }
                        (true, Some(asset)) => self.returns_asset(prepared, asset)?,
                        (false, Some(_)) => false,
                    },
                u128::from(prepared.fee),
                Exact,
            ),
            // Every coin of the send but the fee, in one output at the
            // wallet's own address.
            (
                WalletOperation::ReplaceTransaction {
                    replaced,
                    cancel: true,
                    asset: None,
                },
                PreparedPayload::Litecoin(prepared) | PreparedPayload::Peercoin(prepared),
            ) => {
                let chain = self.view.chain_id;
                let spent: u128 = prepared
                    .inputs
                    .iter()
                    .map(|input| u128::from(input.utxo.value))
                    .sum();
                fee(
                    is_txid(replaced)
                        && chain.utxo_replacement().is_some()
                        && self.view.recipient == self.view.sender
                        && self.view.memo.is_none()
                        && self.view.additional_payments.is_empty()
                        && crate::derivation::utxo_address::parse_utxo_address(
                            chain,
                            &self.view.sender,
                        )
                        .is_ok_and(|address| address.script_pubkey() == prepared.recipient_script)
                        && spent == u128::from(prepared.amount) + u128::from(prepared.fee)
                        && self.view.amount
                            == crate::amount::decimal::from_units(
                                u128::from(prepared.amount),
                                u32::from(chain.native_decimals()),
                            ),
                    u128::from(prepared.fee),
                    Exact,
                )
            }
            (
                WalletOperation::ReplaceTransaction {
                    replaced,
                    cancel,
                    asset: None,
                },
                PreparedPayload::Filecoin(prepared),
            ) => fee(
                crate::derivation::filecoin::is_message_cid(replaced)
                    && self.replaces_as_reviewed(*cancel)?,
                prepared
                    .maximum_fee()
                    .ok_or_else(|| SendError::invalid("Amount overflow"))?,
                AtMost,
            ),
            (
                WalletOperation::ReplaceTransaction {
                    replaced,
                    cancel,
                    asset: None,
                },
                PreparedPayload::Starknet(prepared),
            ) => fee(
                crate::derivation::starknet::parse_felt(replaced).is_some()
                    && self.replaces_as_reviewed(*cancel)?,
                prepared.max_fee()?,
                AtMost,
            ),
            // The parent's output first, and everything back to the wallet.
            (
                WalletOperation::ChildPaysForParent {
                    parent,
                    vout,
                    package_fee_rate,
                },
                PreparedPayload::AccountTransfer(prepared),
            ) => fee(
                self.replaces_on_bitcoin(prepared)
                    && is_txid(parent)
                    && crate::amount::decimal::canonical(package_fee_rate).as_ref()
                        == Some(package_fee_rate)
                    && prepared.inputs.first().is_some_and(|input| {
                        input.utxo.txid.to_string() == *parent && input.utxo.vout == *vout
                    })
                    && self.returns_to_sender(prepared)?,
                u128::from(prepared.fee),
                Exact,
            ),
            // A NEAR call's fee is the gas it may burn at most.
            (
                WalletOperation::DeleteAccessKey { public_key, .. },
                PreparedPayload::NearDeleteKey(prepared),
            ) => fee(
                self.view.recipient == self.view.sender
                    && prepared.signer == self.view.sender
                    && *public_key
                        == format!(
                            "ed25519:{}",
                            bs58::encode(prepared.deleted_key).into_string()
                        ),
                prepared.fee_budget,
                AtMost,
            ),
            // The account unregistering itself from the token it names,
            // with no `force` and the one yoctoNEAR; the deposit returns
            // to it.
            (
                WalletOperation::RefundTokenStorage { contract, refund },
                PreparedPayload::NearFunctionCall(prepared),
            ) => fee(
                self.view.recipient == self.view.sender
                    && prepared.is_storage_unregister(&self.view.sender, contract)
                    && self.view.amount == *refund,
                prepared.fee_budget,
                AtMost,
            ),
            _ => None,
        })
    }
}

/// Whether `text` is a transaction id as core writes one: 64 lowercase hex
/// digits.
fn is_txid(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
#[path = "tests/stages.rs"]
mod tests;
