//! Account UTXO sends on every network without a protocol stage of its own
//! (all but Litecoin's and Peercoin's): the outputs at every address the
//! wallet's account is known to hold, the largest spent first until they pay
//! the amount and the fee, change back to the wallet's own address, and each
//! input signed with its own address's key.
use super::*;
use crate::api::utxo::{Txid, UtxoInput};
use crate::derivation::multisig::{MultisigPolicy, UtxoMultisigScript};
use crate::registry::cash_token::CashToken;
use crate::send::account_utxo::{AccountProtocol, PreparedAccountTransfer, newest_block};
use crate::send::payload::{PreparedSubmission, SignedPayload};
use crate::send::reservation::Reservation;
use crate::send::stages::{
    PreparedPayload, StoredSend, UtxoPreparedInput, UtxoSendSource, WalletOperation,
};
use std::collections::{BTreeMap, BTreeSet};
use zeroize::Zeroizing;

/// One confirmed output at a wallet address, as its indexer reports it.
pub(super) struct AddressOutput {
    pub(super) txid: Txid,
    pub(super) vout: u32,
    pub(super) value: u64,
    /// The block it is in, where the indexer says.
    height: Option<u64>,
    /// The CashToken it carries.
    token: Option<CashToken>,
}

impl AddressOutput {
    /// Its script field, `script` being its address's.
    fn field(&self, script: &[u8]) -> Vec<u8> {
        self.token
            .as_ref()
            .map_or_else(|| script.to_vec(), |token| token.before(script))
    }

    /// An indexer's output, its txid refused unless it is one.
    fn read(
        txid: &str,
        vout: u32,
        value: u64,
        height: Option<u64>,
    ) -> Result<Self, SpectraBridgeError> {
        Ok(Self {
            txid: txid
                .parse()
                .map_err(|_| SpectraBridgeError::invalid("The indexer reported an invalid txid"))?,
            vout,
            value,
            height,
            token: None,
        })
    }
}

/// The indexer an account UTXO network's outputs are read from.
pub(super) enum OutputReader {
    Utxo(crate::api::utxo::UtxoClient),
    Insight(InsightClient),
    Kaspa(KaspaClient),
}

impl OutputReader {
    pub(super) async fn new(
        service: &WalletService,
        chain: Chain,
    ) -> Result<Self, SpectraBridgeError> {
        let endpoints = || service.endpoints_for(chain, &[EndpointCapability::Utxo]);
        Ok(match chain.mainnet_counterpart() {
            Chain::Decred => Self::Insight(InsightClient::new(endpoints().await?)),
            Chain::Kaspa => Self::Kaspa(KaspaClient::new(endpoints().await?)),
            _ => Self::Utxo(
                service
                    .utxo_client(chain, &[EndpointCapability::Utxo])
                    .await?,
            ),
        })
    }

    /// The confirmed outputs paying `source` on `chain`. An unconfirmed
    /// output is not spent; nor is a coinbase or coinstake output short of
    /// its maturity, nor a Kaspa coinbase output, whose maturity the indexer
    /// does not say. Where a spend's signature would not commit to an
    /// output's amount, where staking rewards mature, and where an output may
    /// carry a CashToken ([`Chain::reads_outputs_from_transactions`]), each
    /// output is read from its hash-verified transaction: an amount the
    /// indexer misstates is refused, an output whose transaction pays
    /// another script than the address's (a reward paying its key) is passed
    /// over, and one that carries a CashToken comes with it. A Kaspa output
    /// the indexer reports with another script is refused rather than signed
    /// for.
    pub(super) async fn confirmed(
        &self,
        chain: Chain,
        source: &UtxoSendSource,
    ) -> Result<Vec<AddressOutput>, SpectraBridgeError> {
        let verified = |outputs: Vec<crate::api::utxo::VerifiedOutput>| {
            outputs
                .into_iter()
                .filter(|output| output.confirmed && output.mature)
                .filter_map(|output| {
                    let field = output.input.script_pubkey;
                    let token = if field == source.script_pubkey {
                        None
                    } else {
                        let (token, script) = chain
                            .carries_cash_tokens()
                            .then(|| CashToken::read(&field).ok())??;
                        Some(token.filter(|_| script == source.script_pubkey)?)
                    };
                    Some(AddressOutput {
                        txid: output.input.txid,
                        vout: output.input.vout,
                        value: output.input.value,
                        height: output.block_height,
                        token,
                    })
                })
                .collect()
        };
        Ok(match self {
            Self::Utxo(client) if chain.reads_outputs_from_transactions(&source.script_pubkey) => {
                verified(client.fetch_verified_outputs(&source.address).await?)
            }
            Self::Utxo(client) => client
                .fetch_utxos(&source.address)
                .await?
                .into_iter()
                .filter(|utxo| utxo.status.confirmed)
                .map(|utxo| {
                    AddressOutput::read(&utxo.txid, utxo.vout, utxo.value, utxo.status.block_height)
                })
                .collect::<Result<_, _>>()?,
            Self::Insight(client) => {
                verified(client.fetch_verified_outputs(&source.address).await?)
            }
            Self::Kaspa(client) => {
                let mut outputs = Vec::new();
                for utxo in client.fetch_utxos(&source.address).await? {
                    if utxo.script_version != 0
                        || hex::decode(&utxo.script_pubkey_hex).ok().as_deref()
                            != Some(source.script_pubkey.as_slice())
                    {
                        return Err(SpectraBridgeError::invalid(
                            "Kaspa output does not pay its address's script",
                        ));
                    }
                    if !utxo.is_coinbase {
                        outputs.push(AddressOutput::read(
                            &utxo.txid,
                            utxo.vout,
                            utxo.value_sompi,
                            None,
                        )?);
                    }
                }
                outputs
            }
        })
    }
}

impl OutputReader {
    /// Every output of `txid`, its amount and script, from its transaction,
    /// whose bytes or fields hash to that id. `None` where a Kaspa server's
    /// do not ([`KaspaClient::fetch_proven_outputs`]).
    async fn outputs_of(
        &self,
        txid: Txid,
    ) -> Result<Option<Vec<(u64, Vec<u8>)>>, SpectraBridgeError> {
        Ok(match self {
            Self::Utxo(client) => Some(
                client
                    .fetch_verified_transaction(txid)
                    .await?
                    .output
                    .into_iter()
                    .map(|output| (output.value.to_sat(), output.script_pubkey.into_bytes()))
                    .collect(),
            ),
            Self::Kaspa(client) => client.fetch_proven_outputs(txid).await?,
            Self::Insight(_) => {
                return Err(SpectraBridgeError::failure(
                    "Decred's outputs are read from their transactions when listed",
                ));
            }
        })
    }
}

/// Outpoints signed sends already spend, each with the id of the send.
pub(in crate::service) type HeldOutpoints = BTreeMap<(Txid, u32), String>;

/// The confirmed coins of an account left out of what a send may spend, but
/// for those the user froze.
pub(in crate::service) struct LeftOut {
    pub(in crate::service) signed: HeldOutpoints,
    pub(in crate::service) unlisted: Unlisted,
    /// Those that carry fungible CashTokens: only a send of the token
    /// spends them.
    pub(in crate::service) tokens: Vec<UtxoPreparedInput>,
}

/// The confirmed outputs of some addresses, by what may spend them.
pub(in crate::service) struct PaidInputs {
    /// What any send may.
    pub(in crate::service) plain: Vec<UtxoPreparedInput>,
    pub(in crate::service) unlisted: Unlisted,
    /// Those that carry fungible CashTokens, each with its token prefix
    /// before its script.
    pub(in crate::service) tokens: Vec<UtxoPreparedInput>,
}

/// The coins an Ordinals indexer paged too short to list
/// ([`crate::api::unisat_open_api::Listed::complete`]), largest first: each
/// may be plain, or carry an inscription or a rune, until it is read alone
/// ([`WalletService::read_unlisted`]).
#[derive(Debug, Clone)]
pub(in crate::service) struct Unlisted {
    chain: Chain,
    coins: Vec<UtxoPreparedInput>,
    /// The last block the indexer had indexed when it paged them.
    indexed: u64,
    /// How many more may be read alone.
    reads: usize,
}

/// The most unlisted coins one build, quote or signature reads alone, at two
/// requests each.
const MAX_READ_ALONE: usize = 50;

impl Unlisted {
    /// The largest that may still be read alone. One in a block the indexer
    /// has not indexed is not stated plain, and not asked about.
    fn readable(&self) -> impl Iterator<Item = &UtxoPreparedInput> {
        let indexed = self.indexed;
        self.coins
            .iter()
            .filter(move |coin| coin.height.is_none_or(|height| height <= indexed))
            .take(self.reads)
    }

    /// What they are worth as an exact decimal, or `None` where every coin
    /// was listed.
    pub(super) fn balance(&self) -> Option<String> {
        let decimals = u32::from(self.chain.native_decimals());
        let value: u128 = self
            .coins
            .iter()
            .map(|coin| u128::from(coin.utxo.value))
            .sum();
        (value > 0).then(|| crate::amount::decimal::from_units(value, decimals))
    }

    /// The refusal of a transaction short of what the listed coins hold,
    /// where the indexer left others out.
    fn shortfall(&self) -> Option<SpectraBridgeError> {
        self.balance().map(|balance| {
            SpectraBridgeError::refused(
                "Insufficient funds for the amount plus the network fee: the Ordinals indexer lists only part of this wallet's coins, and the other %@ %@ is not spent because it may carry inscriptions or runes.",
                [balance, self.chain.coin_symbol().to_string()],
            )
        })
    }
}

/// Whether a selection refused for want of coins.
fn is_short(error: &SpectraBridgeError) -> bool {
    let short: SpectraBridgeError = crate::send::error::SendError::insufficient_funds().into();
    error.to_string() == short.to_string()
}

/// What a selection refused with, naming a signed send that holds some of
/// the wallet's coins, or else what the Ordinals indexer did not list, when
/// it was short of funds without them.
pub(in crate::service) fn short_of_held(
    error: SpectraBridgeError,
    left_out: &LeftOut,
) -> SpectraBridgeError {
    if is_short(&error) {
        spent_by_signed(&left_out.signed)
            .or_else(|| left_out.unlisted.shortfall())
            .unwrap_or(error)
    } else {
        error
    }
}

/// The refusal of a transaction short of what the wallet's free coins hold,
/// where a signed send already spends others of them.
pub(super) fn spent_by_signed(held: &HeldOutpoints) -> Option<SpectraBridgeError> {
    held.values().next().map(|id| {
        SpectraBridgeError::refused(
            "Insufficient funds for the amount plus the network fee: the signed transaction %@ already spends some of this wallet's coins.",
            [id],
        )
    })
}

/// How an account transfer's fee follows from its inputs and outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::service) enum FeePolicy {
    /// The Bitcoin-format networks: the signed virtual size at a sat/vB rate
    /// (an exact decimal), rounded up once.
    Rate(String),
    /// The network's static fee per started kilobyte of the signed size:
    /// the legacy-format networks.
    PerKilobyte(u64),
    /// ZIP-317's conventional fee: 5,000 zatoshis for each logical action,
    /// at least two.
    Zip317,
    /// Decred: dcrd's default relay fee, 10 atoms per byte, and at least the
    /// network's static fee.
    Decred(u64),
    /// Kaspa: rusty-kaspa's minimum relay fee over the transaction's mass
    /// ([`crate::send::kaspa::relay_fee`]), and at least the network's
    /// static fee.
    Kaspa(u64),
    /// A Bitcoin child that pays for its unconfirmed parent: the rate (an
    /// exact sat/vB decimal) over the two together, less what the parent
    /// pays, and never below the network's floor over the child's own size.
    Package {
        rate: String,
        parent_vsize: u64,
        parent_fee: u64,
        floor: u64,
    },
    /// A replacement by fee (BIP-125): what `base` asks of it, and never
    /// less than what the transactions it evicts ask of its size
    /// ([`super::fee_bump::replacement_minimum_fee`]).
    Replacement {
        base: Box<FeePolicy>,
        evicted: super::fee_bump::Evicted,
    },
    /// A session of the `sortedmulti` account `account`: what `base` asks of
    /// a transaction whose every input carries the threshold's signatures.
    Multisig {
        base: Box<FeePolicy>,
        account: MultisigPolicy,
    },
}

/// The highest rate a spend pays, in the network's smallest unit per virtual
/// byte: the 0.10 BTC per 1,000 vB above which Bitcoin Core refuses to send
/// a transaction (`-maxfeerate`). An indexer's estimate is one server's
/// answer, and a mistyped rate is a number like any other; neither is
/// signed above it.
pub(in crate::service) const MAX_FEE_RATE: u64 = 10_000;

/// The fee of `vsize` virtual bytes at `rate`, an exact decimal sat/vB:
/// multiplied exactly and rounded up once, so it is never below the rate.
pub(in crate::service) fn fee_for_vsize(rate: &str, vsize: u64) -> Result<u64, SpectraBridgeError> {
    let invalid = || SpectraBridgeError::invalid("Invalid fee rate");
    let rate = crate::amount::decimal::canonical(rate)
        .filter(|rate| rate != "0")
        .ok_or_else(invalid)?;
    let (whole, fraction) = rate.split_once('.').unwrap_or((&rate, ""));
    let numerator: u128 = format!("{whole}{fraction}")
        .parse()
        .map_err(|_| invalid())?;
    let denominator = 10u128
        .checked_pow(fraction.len().try_into().map_err(|_| invalid())?)
        .ok_or_else(invalid)?;
    let product = numerator
        .checked_mul(u128::from(vsize))
        .ok_or_else(invalid)?;
    let rounded = (product / denominator)
        .checked_add(u128::from(product % denominator != 0))
        .ok_or_else(invalid)?;
    u64::try_from(rounded).map_err(|_| invalid())
}

/// A spend's shape for sizing: its inputs' scripts and its outputs' script
/// lengths.
struct Shape<'a> {
    inputs: Vec<&'a [u8]>,
    outputs: Vec<usize>,
}

/// An upper bound of the signed size of a legacy-format P2PKH spend: its
/// version, counts and locktime; an outpoint, a 107-byte signature script
/// and a sequence for each input; a value and a script field, of `outputs`'
/// lengths, for each output.
pub(super) fn legacy_size(
    inputs: usize,
    outputs: impl IntoIterator<Item = usize>,
) -> Result<u64, SpectraBridgeError> {
    let outputs = outputs.into_iter().try_fold(10usize, |size, length| {
        size.checked_add(8 + crate::send::bitcoin_wire::varint(length).len())?
            .checked_add(length)
    });
    outputs
        .and_then(|size| size.checked_add(inputs.checked_mul(148)?))
        .and_then(|size| u64::try_from(size).ok())
        .ok_or_else(|| SpectraBridgeError::invalid("transaction size overflow"))
}

impl FeePolicy {
    /// An upper bound of the signed transaction's size in bytes, or virtual
    /// bytes where witnesses are discounted.
    fn size(&self, shape: &Shape<'_>) -> Result<u64, SpectraBridgeError> {
        let count = |n: usize| u64::try_from(n).map_err(SpectraBridgeError::invalid);
        let (overhead, per_input, per_output) = match self {
            Self::Replacement { base, .. } => return base.size(shape),
            Self::Multisig { account, .. } => {
                let inputs = shape.inputs.len();
                return match account.script {
                    UtxoMultisigScript::Wsh => Ok(crate::send::psbt::estimate_vsize(
                        account,
                        inputs,
                        shape.outputs.iter().copied(),
                    )),
                    UtxoMultisigScript::Sh => count(crate::send::p2sh_multisig::estimate_size(
                        account,
                        inputs,
                        &shape.outputs,
                    )),
                };
            }
            Self::Rate(_) | Self::Package { .. } => {
                return Ok(crate::send::bitcoin::estimate_vsize(
                    shape.inputs.iter().copied(),
                    shape.outputs.iter().copied(),
                )?);
            }
            Self::PerKilobyte(_) => {
                return legacy_size(shape.inputs.len(), shape.outputs.iter().copied());
            }
            Self::Zip317 => (40, 150, 34),
            // Prefix and witness halves of each input; a script version on
            // each output.
            Self::Decred(_) => (16, 166, 36),
            Self::Kaspa(_) => {
                return crate::send::kaspa::estimated_size(shape.inputs.len(), &shape.outputs)
                    .ok_or_else(|| SpectraBridgeError::invalid("transaction size overflow"));
            }
        };
        count(shape.inputs.len())?
            .checked_mul(per_input)
            .and_then(|size| {
                size.checked_add(count(shape.outputs.len()).ok()?.checked_mul(per_output)?)
            })
            .and_then(|size| size.checked_add(overhead))
            .ok_or_else(|| SpectraBridgeError::invalid("transaction size overflow"))
    }

    fn fee(&self, shape: &Shape<'_>) -> Result<u64, SpectraBridgeError> {
        self.fee_over(shape, self.size(shape)?)
    }

    /// The fee of a transaction of `shape` that signs to `size`.
    fn fee_over(&self, shape: &Shape<'_>, size: u64) -> Result<u64, SpectraBridgeError> {
        let overflow = || SpectraBridgeError::invalid("fee overflow");
        Ok(match self {
            Self::Rate(rate) => fee_for_vsize(rate, size)?,
            Self::Package {
                rate,
                parent_vsize,
                parent_fee,
                floor,
            } => fee_for_vsize(rate, size.checked_add(*parent_vsize).ok_or_else(overflow)?)?
                .saturating_sub(*parent_fee)
                .max(size.checked_mul(*floor).ok_or_else(overflow)?),
            Self::Multisig { base, .. } => base.fee_over(shape, size)?,
            Self::Replacement { base, evicted } => base
                .fee_over(shape, size)?
                .max(super::fee_bump::replacement_minimum_fee(evicted, size)),
            Self::PerKilobyte(per_kilobyte) => size
                .div_ceil(1_000)
                .checked_mul(*per_kilobyte)
                .ok_or_else(overflow)?,
            Self::Zip317 => {
                let actions = shape.inputs.len().max(shape.outputs.len()).max(2);
                u64::try_from(actions)
                    .ok()
                    .and_then(|actions| actions.checked_mul(5_000))
                    .ok_or_else(overflow)?
            }
            Self::Decred(floor) => size.checked_mul(10).ok_or_else(overflow)?.max(*floor),
            Self::Kaspa(floor) => crate::send::kaspa::relay_fee(shape.inputs.len(), &shape.outputs)
                .ok_or_else(overflow)?
                .max(*floor),
        })
    }

    /// The rate a quote states, whole sat/vB rounded up, and the fee's basis,
    /// at the exact rate; none where the fee follows no rate.
    fn stated(&self) -> (u64, Option<crate::error::LocalizableMessage>) {
        match self {
            Self::Rate(rate) => (
                crate::amount::decimal::to_f64(rate).ceil() as u64,
                Some(crate::error::LocalizableMessage::new("%@ sat/vB", [rate])),
            ),
            _ => (0, None),
        }
    }

    /// Whether nodes relay a spend of `inputs` paying `outputs`: on Kaspa,
    /// one whose KIP-9 storage mass is within the standard limit.
    fn admits(&self, inputs: &[u64], outputs: &[u64]) -> bool {
        match self {
            Self::Kaspa(_) => crate::send::kaspa::storage_mass(inputs, outputs)
                .is_some_and(|mass| mass <= crate::send::kaspa::MAXIMUM_STANDARD_MASS),
            _ => true,
        }
    }
}

/// The smallest output paying `script` the network relays: a recipient
/// amount below it is refused, and change below it joins the fee rather than
/// standing as an output.
pub(in crate::service) fn change_dust(
    chain: Chain,
    script: &[u8],
) -> Result<u64, SpectraBridgeError> {
    Ok(chain.relay_dust_threshold(script)?)
}

/// The `OP_RETURN` output's script a send's `memo` adds on `chain`, as the
/// build writes it: none without a memo or where payments carry none, and
/// the longest the network takes for a memo the build would refuse.
fn memo_output(
    chain: Chain,
    memo: Option<&crate::send::payment_memo::PaymentMemo>,
) -> Option<Vec<u8>> {
    let memo = memo?;
    crate::send::bitcoin::op_return_script(chain, memo)
        .ok()
        .or_else(|| {
            let longest = crate::send::payment_memo::PaymentMemo {
                kind: crate::registry::PaymentMemoKind::MemoText,
                value: "m".repeat(chain.memo_text_limit()?),
            };
            crate::send::bitcoin::op_return_script(chain, &longest).ok()
        })
}

/// The selected inputs, the fee and the change of a spend of `amount`.
pub(in crate::service) struct Selection {
    pub(in crate::service) inputs: Vec<UtxoPreparedInput>,
    pub(in crate::service) fee: u64,
    pub(in crate::service) change: u64,
}

/// The order a spend takes candidates in: the largest first, then by
/// outpoint.
fn largest_first(candidates: &mut [UtxoPreparedInput]) {
    candidates.sort_by(|a, b| {
        b.utxo
            .value
            .cmp(&a.utxo.value)
            .then_with(|| (a.utxo.txid, a.utxo.vout).cmp(&(b.utxo.txid, b.utxo.vout)))
    });
}

/// Spend every `forced` input (the coins the user chose, a replaced
/// transaction's inputs), then the largest candidates until they pay
/// `payments` (each output's script and value, in order) and the fee of the
/// transaction built, priced over that transaction's own size. It returns
/// change in an output of its own when what the change output's fee leaves
/// stands, at least `dust`; otherwise it has no change output, and what is
/// left after its own fee joins that fee: less than `dust` and the change
/// output's fee together. A spend that pays nobody needs change that
/// stands. `fixed_fee` is a reviewed fee the spend pays instead, refused
/// below the policy's for the transaction built; less than `dust` left
/// beside it joins it. Either is refused above [`MAX_FEE_RATE`] over the
/// size of the transaction built.
pub(in crate::service) fn select(
    forced: Vec<UtxoPreparedInput>,
    mut candidates: Vec<UtxoPreparedInput>,
    payments: &[(Vec<u8>, u64)],
    policy: &FeePolicy,
    change_script: &[u8],
    dust: u64,
    fixed_fee: Option<u64>,
) -> Result<Selection, SpectraBridgeError> {
    let amount = payments
        .iter()
        .try_fold(0u64, |sum, (_, value)| sum.checked_add(*value))
        .ok_or_else(|| SpectraBridgeError::invalid("payment total overflow"))?;
    let changed = || SpectraBridgeError::invalid("Network fee changed; build and review again");
    largest_first(&mut candidates);
    let required = forced.len();
    let mut candidates: Vec<_> = forced.into_iter().chain(candidates).collect();
    let paid: Vec<usize> = payments.iter().map(|(script, _)| script.len()).collect();
    let mut total = 0u64;
    let mut over_mass = false;
    for count in 1..=candidates.len() {
        total = total
            .checked_add(candidates[count - 1].utxo.value)
            .ok_or_else(|| SpectraBridgeError::invalid("input total overflow"))?;
        if count < required {
            continue;
        }
        let inputs: Vec<&[u8]> = candidates[..count]
            .iter()
            .map(|input| input.utxo.script_pubkey.as_slice())
            .collect();
        let bare = Shape {
            inputs: inputs.clone(),
            outputs: paid.clone(),
        };
        let with_change = Shape {
            inputs,
            outputs: paid.iter().copied().chain([change_script.len()]).collect(),
        };
        let bare_fee = policy.fee(&bare)?;
        let change_fee = policy.fee(&with_change)?;
        // More inputs only raise either fee.
        if fixed_fee.is_some_and(|fee| fee < bare_fee) {
            return Err(changed());
        }
        let Some(left) = total.checked_sub(amount) else {
            continue;
        };
        let change = left
            .checked_sub(fixed_fee.unwrap_or(change_fee))
            .filter(|change| *change >= dust);
        let (shape, priced, fee, change) = match change {
            Some(_) if fixed_fee.is_some_and(|fee| fee < change_fee) => return Err(changed()),
            Some(change) => {
                let priced = fixed_fee.unwrap_or(change_fee);
                (with_change, priced, priced, change)
            }
            None if payments.is_empty() => continue,
            None => {
                let priced = fixed_fee.unwrap_or(bare_fee);
                if left < priced {
                    continue;
                }
                (bare, priced, left, 0)
            }
        };
        let values: Vec<u64> = candidates[..count]
            .iter()
            .map(|input| input.utxo.value)
            .collect();
        let outputs: Vec<u64> = payments
            .iter()
            .map(|(_, value)| *value)
            .chain((change > 0).then_some(change))
            .collect();
        // More inputs leave more change and weigh less against it.
        if !policy.admits(&values, &outputs) {
            over_mass = true;
            continue;
        }
        // The ceiling every UTXO network's rate is held to, whichever of
        // the rate, a reviewed fee or a parent's package set this one, over
        // the size of the transaction built; what is left over that joins
        // it is not counted, as on Litecoin.
        if priced > MAX_FEE_RATE.saturating_mul(policy.size(&shape)?) {
            return Err(SpectraBridgeError::invalid("Invalid fee rate"));
        }
        candidates.truncate(count);
        return Ok(Selection {
            inputs: candidates,
            fee,
            change,
        });
    }
    Err(if over_mass {
        SpectraBridgeError::invalid(
            "Kaspa's storage mass limit refuses an output this small beside the coins it spends. Send more, or the whole balance.",
        )
    } else {
        crate::send::error::SendError::insufficient_funds().into()
    })
}

/// The most a send from `candidates` pays its recipient, the first of
/// `payments`, beside the rest: the largest amount the largest coins, as
/// many as pay most, leave after the fee of a transaction of them without
/// change. [`select`] spends those coins for that amount, the first ones
/// that pay it, with nothing left over, and one unit more is not paid. A
/// coin worth less than what it adds to the fee is left out.
fn most_sendable(
    mut candidates: Vec<UtxoPreparedInput>,
    payments: &[(Vec<u8>, u64)],
    policy: &FeePolicy,
) -> Result<u64, SpectraBridgeError> {
    largest_first(&mut candidates);
    let paid: Vec<usize> = payments.iter().map(|(script, _)| script.len()).collect();
    let others = payments
        .iter()
        .skip(1)
        .try_fold(0u64, |sum, (_, value)| sum.checked_add(*value))
        .ok_or_else(|| SpectraBridgeError::invalid("payment total overflow"))?;
    let mut most = 0u64;
    let mut total = 0u64;
    for count in 1..=candidates.len() {
        total = total
            .checked_add(candidates[count - 1].utxo.value)
            .ok_or_else(|| SpectraBridgeError::invalid("input total overflow"))?;
        let spent = &candidates[..count];
        let fee = policy.fee(&Shape {
            inputs: spent
                .iter()
                .map(|input| input.utxo.script_pubkey.as_slice())
                .collect(),
            outputs: paid.clone(),
        })?;
        let Some(amount) = total
            .checked_sub(fee)
            .and_then(|left| left.checked_sub(others))
            .filter(|amount| *amount > most)
        else {
            continue;
        };
        let values: Vec<u64> = spent.iter().map(|input| input.utxo.value).collect();
        let outputs: Vec<u64> = std::iter::once(amount)
            .chain(payments.iter().skip(1).map(|(_, value)| *value))
            .collect();
        if policy.admits(&values, &outputs) {
            most = amount;
        }
    }
    Ok(most)
}

impl WalletService {
    /// Every confirmed output of the wallet's account on `chain` that a
    /// send may spend, each with the source address whose key spends it:
    /// none the user froze, and none a signed send already spends.
    pub(in crate::service) async fn account_inputs(
        &self,
        chain: Chain,
        wallet_id: &str,
    ) -> Result<Vec<UtxoPreparedInput>, SpectraBridgeError> {
        Ok(self.free_and_held_inputs(chain, wallet_id).await?.0)
    }

    /// [`Self::account_inputs`], and beside them the outputs left out: those
    /// a signed send spends, each with its id, and those of the rest that the
    /// Ordinals indexer did not list or that carry a CashToken.
    pub(in crate::service) async fn free_and_held_inputs(
        &self,
        chain: Chain,
        wallet_id: &str,
    ) -> Result<(Vec<UtxoPreparedInput>, LeftOut), SpectraBridgeError> {
        let sources = self.account_utxo_send_sources(wallet_id, chain).await?;
        let frozen = self.frozen_outpoints(wallet_id, chain).await?;
        let PaidInputs {
            plain: mut inputs,
            mut unlisted,
            mut tokens,
        } = self.inputs_paying(chain, sources).await?;
        for coins in [&mut inputs, &mut unlisted.coins, &mut tokens] {
            coins.retain(|input| !frozen.contains(&(input.utxo.txid.to_string(), input.utxo.vout)));
        }
        let signed = self
            .held_outpoints(
                chain,
                inputs
                    .iter()
                    .chain(&unlisted.coins)
                    .chain(&tokens)
                    .map(|input| (input.utxo.txid, input.utxo.vout)),
            )
            .await?;
        for coins in [&mut inputs, &mut unlisted.coins, &mut tokens] {
            coins.retain(|input| !signed.contains_key(&(input.utxo.txid, input.utxo.vout)));
        }
        Ok((
            inputs,
            LeftOut {
                signed,
                unlisted,
                tokens,
            },
        ))
    }

    /// What `spend` selects from `listed`; and where those are too few, from
    /// the coins the Ordinals indexer did not list too, as many of them as
    /// the selection takes, largest first: each is read alone before
    /// ([`Self::read_unlisted`]) and joins `listed` only where it is plain.
    /// A refusal for want of coins names what holds the others back
    /// ([`short_of_held`]), with no coin read where all that may be would
    /// not do.
    pub(in crate::service) async fn select_reading_unlisted(
        &self,
        listed: &mut Vec<UtxoPreparedInput>,
        left_out: &mut LeftOut,
        spend: impl Fn(Vec<UtxoPreparedInput>) -> Result<Selection, SpectraBridgeError>,
    ) -> Result<Selection, SpectraBridgeError> {
        loop {
            let error = match spend(listed.clone()) {
                Err(error) if is_short(&error) => error,
                settled => return settled,
            };
            let mut taken: BTreeSet<(Txid, u32)> = left_out
                .unlisted
                .readable()
                .map(|input| (input.utxo.txid, input.utxo.vout))
                .collect();
            if !taken.is_empty() {
                let every = listed.iter().chain(left_out.unlisted.readable());
                let spent: BTreeSet<(Txid, u32)> = spend(every.cloned().collect())
                    .map(|selection| selection.inputs)
                    .unwrap_or_default()
                    .iter()
                    .map(|input| (input.utxo.txid, input.utxo.vout))
                    .collect();
                taken.retain(|outpoint| spent.contains(outpoint));
            }
            if taken.is_empty() {
                return Err(short_of_held(error, left_out));
            }
            listed.extend(self.read_unlisted(&mut left_out.unlisted, &taken).await?);
        }
    }

    /// Those of `outpoints` among the coins the Ordinals indexer did not list
    /// that it states plain when asked about each alone
    /// ([`crate::api::unisat_open_api::UnisatOpenApiClient::is_indexed_plain_output`]),
    /// at most [`MAX_READ_ALONE`] of them. None that was asked about is
    /// unlisted any more: what is not stated plain is not spent.
    pub(in crate::service) async fn read_unlisted(
        &self,
        unlisted: &mut Unlisted,
        outpoints: &BTreeSet<(Txid, u32)>,
    ) -> Result<Vec<UtxoPreparedInput>, SpectraBridgeError> {
        use futures::{StreamExt, TryStreamExt};
        let asked: Vec<UtxoPreparedInput> = unlisted
            .readable()
            .filter(|input| outpoints.contains(&(input.utxo.txid, input.utxo.vout)))
            .cloned()
            .collect();
        if asked.is_empty() {
            return Ok(Vec::new());
        }
        let ordinals = &self.ordinals_client(unlisted.chain).await?;
        let indexed = unlisted.indexed;
        let read: Vec<(UtxoPreparedInput, bool)> = futures::stream::iter(asked)
            .map(|input| async move {
                let plain = ordinals
                    .is_indexed_plain_output(input.utxo.txid, input.utxo.vout, indexed)
                    .await?;
                Ok::<_, SpectraBridgeError>((input, plain))
            })
            .buffered(4)
            .try_collect()
            .await?;
        unlisted.reads -= read.len();
        unlisted
            .coins
            .retain(|coin| !read.iter().any(|(input, _)| input.utxo == coin.utxo));
        Ok(read
            .into_iter()
            .filter_map(|(input, plain)| plain.then_some(input))
            .collect())
    }

    /// Those of `outpoints` that a signed send already spends, each with
    /// that send's id. Another send takes other coins; only a replacement of
    /// that send spends them again, and it reads them from the send it
    /// replaces.
    pub(in crate::service) async fn held_outpoints(
        &self,
        chain: Chain,
        outpoints: impl IntoIterator<Item = (Txid, u32)>,
    ) -> Result<HeldOutpoints, SpectraBridgeError> {
        let outpoints: Vec<(Txid, u32)> = outpoints.into_iter().collect();
        let reservations: Vec<Reservation> = outpoints
            .iter()
            .map(|(txid, index)| Reservation::Outpoint {
                txid: *txid,
                index: *index,
            })
            .collect();
        let held = self.reserved_by(chain, &reservations).await?;
        Ok(outpoints
            .into_iter()
            .zip(&reservations)
            .filter_map(|(outpoint, reservation)| {
                Some((outpoint, held.get(&reservation.key(chain))?.clone()))
            })
            .collect())
    }

    /// Every confirmed output paying one of `sources`. Where outputs carry
    /// inscriptions and runes ([`Chain::carries_ordinals`]), only those the
    /// Ordinals indexer lists as carrying nothing else, in a block it has
    /// indexed: an output it does not list, or has not caught up with, is
    /// not spent, so an asset is never handed to a recipient or the fee.
    /// Beside them, those it paged too short to list. Where outputs carry
    /// inscriptions and no indexer says which, none as small as an
    /// inscription's postage ([`Chain::inscription_postage_limit`]). Of
    /// eCash's, none a second server lists carrying an eToken
    /// ([`crate::api::utxo::UtxoClient::fetch_token_outpoints`]). Bitcoin
    /// Cash's that carry fungible CashTokens come apart, and none that
    /// carries an NFT comes at all.
    pub(in crate::service) async fn inputs_paying(
        &self,
        chain: Chain,
        sources: Vec<UtxoSendSource>,
    ) -> Result<PaidInputs, SpectraBridgeError> {
        let reader = OutputReader::new(self, chain).await?;
        let ordinals = if chain.carries_ordinals() {
            Some(self.ordinals_client(chain).await?)
        } else {
            None
        };
        let tokens = if chain.mainnet_counterpart() == Chain::Ecash {
            Some(self.agreeing_utxo_client(chain).await?)
        } else {
            None
        };
        let postage = chain.inscription_postage_limit().unwrap_or(0);
        let mut indexed = None;
        let mut inputs = Vec::new();
        let mut tokens_held = Vec::new();
        let mut unlisted = Unlisted {
            chain,
            coins: Vec::new(),
            indexed: 0,
            reads: MAX_READ_ALONE,
        };
        let mut outpoints = BTreeSet::new();
        for source in sources {
            let mut confirmed = reader.confirmed(chain, &source).await?;
            if let Some(client) = &tokens
                && !confirmed.is_empty()
            {
                let carrying = client.fetch_token_outpoints(&source.address).await?;
                confirmed.retain(|output| !carrying.contains(&(output.txid, output.vout)));
            }
            let plain = match &ordinals {
                Some(client) if !confirmed.is_empty() => {
                    // Read before the lists, which are then at least as new.
                    let indexed = match indexed {
                        Some(height) => height,
                        None => *indexed.insert(client.fetch_indexed_height().await?),
                    };
                    unlisted.indexed = indexed;
                    let listed = client
                        .fetch_indexed_plain_outpoints(&source.address, indexed)
                        .await?;
                    let plain: BTreeSet<_> = listed.items.into_iter().collect();
                    Some((plain, listed.complete))
                }
                _ => None,
            };
            for output in confirmed {
                let null = output.txid.display_bytes() == [0; 32] && output.vout == u32::MAX;
                if output.value == 0 || null || !outpoints.insert((output.txid, output.vout)) {
                    return Err(SpectraBridgeError::invalid("Invalid or duplicate input"));
                }
                if output.value <= postage {
                    continue;
                }
                let mut input = UtxoPreparedInput {
                    utxo: UtxoInput {
                        txid: output.txid,
                        vout: output.vout,
                        value: output.value,
                        script_pubkey: source.script_pubkey.clone(),
                    },
                    source: source.clone(),
                    height: output.height,
                };
                if let Some(token) = &output.token {
                    if token.nft.is_none() {
                        input.utxo.script_pubkey = output.field(&source.script_pubkey);
                        tokens_held.push(input);
                    }
                    continue;
                }
                match &plain {
                    Some((plain, complete)) if !plain.contains(&(output.txid, output.vout)) => {
                        if !complete {
                            unlisted.coins.push(input);
                        }
                    }
                    _ => inputs.push(input),
                }
            }
        }
        largest_first(&mut unlisted.coins);
        Ok(PaidInputs {
            plain: inputs,
            unlisted,
            tokens: tokens_held,
        })
    }

    /// Refuse `coins`, all that one transaction spends, unless each is of the
    /// amount and script its own transaction gives it, where the network's
    /// signatures need that ([`Chain::proves_chosen_coins`]). A Kaspa coin
    /// whose transaction no server's answer proves is spent alone
    /// ([`Self::select_proven`]), as the signature of a transaction's only
    /// input commits every amount it spends.
    pub(in crate::service) async fn prove_coins(
        &self,
        chain: Chain,
        coins: &[UtxoInput],
    ) -> Result<(), SpectraBridgeError> {
        let unproven = self.unproven_coins(chain, coins).await?;
        match unproven.first() {
            Some((txid, vout)) if coins.len() > 1 => Err(SpectraBridgeError::refused(
                "The amount of coin %@ cannot be checked against its transaction, so it is not spent beside other coins.",
                [format!("{txid}:{vout}")],
            )),
            _ => Ok(()),
        }
    }

    /// Those of `coins` whose transactions no server's answer proves, where
    /// the network's signatures need the proof. A coin of another amount or
    /// script than its transaction gives it is a refusal.
    async fn unproven_coins(
        &self,
        chain: Chain,
        coins: &[UtxoInput],
    ) -> Result<BTreeSet<(Txid, u32)>, SpectraBridgeError> {
        use futures::{StreamExt, TryStreamExt};
        let mut unproven = BTreeSet::new();
        if coins.is_empty() || !chain.proves_chosen_coins() {
            return Ok(unproven);
        }
        let reader = &OutputReader::new(self, chain).await?;
        let transactions: BTreeSet<Txid> = coins.iter().map(|coin| coin.txid).collect();
        let outputs: BTreeMap<Txid, Option<Vec<(u64, Vec<u8>)>>> =
            futures::stream::iter(transactions)
                .map(|txid| async move {
                    Ok::<_, SpectraBridgeError>((txid, reader.outputs_of(txid).await?))
                })
                .buffer_unordered(4)
                .try_collect()
                .await?;
        for coin in coins {
            let Some(outputs) = &outputs[&coin.txid] else {
                unproven.insert((coin.txid, coin.vout));
                continue;
            };
            let paid = usize::try_from(coin.vout)
                .ok()
                .and_then(|index| outputs.get(index));
            if paid
                .is_none_or(|(value, script)| *value != coin.value || *script != coin.script_pubkey)
            {
                return Err(SpectraBridgeError::refused(
                    "The indexer states another amount or address for coin %@ than its transaction does, so nothing is signed.",
                    [format!("{}:{}", coin.txid, coin.vout)],
                ));
            }
        }
        Ok(unproven)
    }

    /// What `spend` selects from `listed` ([`Self::select_reading_unlisted`]),
    /// on Kaspa of coins the network's signatures let it spend together: one
    /// whose transaction no server's answer proves is left out, and where the
    /// others are too few, the largest that pays for the whole alone is
    /// spent alone. The refusal of a spend neither pays says how much one
    /// transaction can pay beside `payments`' others.
    async fn select_proven(
        &self,
        chain: Chain,
        listed: &mut Vec<UtxoPreparedInput>,
        left_out: &mut LeftOut,
        payments: &[(Vec<u8>, u64)],
        policy: &FeePolicy,
        spend: impl Fn(Vec<UtxoPreparedInput>) -> Result<Selection, SpectraBridgeError>,
    ) -> Result<Selection, SpectraBridgeError> {
        let mut alone: Vec<UtxoPreparedInput> = Vec::new();
        loop {
            let error = match self.select_reading_unlisted(listed, left_out, &spend).await {
                Ok(selection)
                    if chain.mainnet_counterpart() == Chain::Kaspa
                        && selection.inputs.len() > 1 =>
                {
                    let spent: Vec<UtxoInput> = selection
                        .inputs
                        .iter()
                        .map(|input| input.utxo.clone())
                        .collect();
                    let unproven = self.unproven_coins(chain, &spent).await?;
                    if unproven.is_empty() {
                        return Ok(selection);
                    }
                    alone.extend(listed.extract_if(.., |input| {
                        unproven.contains(&(input.utxo.txid, input.utxo.vout))
                    }));
                    continue;
                }
                Err(error) if is_short(&error) && !alone.is_empty() => error,
                settled => return settled,
            };
            largest_first(&mut alone);
            for coin in &alone {
                match spend(vec![coin.clone()]) {
                    Err(error) if is_short(&error) => {}
                    settled => return settled,
                }
            }
            let mut most = most_sendable(listed.clone(), payments, policy)?;
            for coin in &alone {
                most = most.max(most_sendable(vec![coin.clone()], payments, policy)?);
            }
            if most == 0 {
                return Err(error);
            }
            let decimals = u32::from(chain.native_decimals());
            return Err(SpectraBridgeError::refused(
                "The amounts of some coins cannot be checked against their transactions, so each of them is only sent by itself. Send at most %@ %@ at once.",
                [
                    crate::amount::decimal::from_units(u128::from(most), decimals),
                    chain.coin_symbol().to_string(),
                ],
            ));
        }
    }

    /// The newest block of the coins a spend on `chain` takes
    /// ([`newest_block`]), by which its review says where else it is valid.
    /// `coins` hold the blocks one indexer named: where the newest is past a
    /// split, so that a network is left out, two of the network's servers,
    /// or the only one it has, have to put that coin past it too. `None`
    /// where they do not, or the indexer named no block of one.
    pub(in crate::service) async fn agreed_newest_block(
        &self,
        chain: Chain,
        coins: &[(Txid, Option<u64>)],
    ) -> Option<u64> {
        let newest = newest_block(coins.iter().map(|(_, height)| *height))?;
        let beside = chain.networks_sharing(newest);
        if beside == chain.networks_sharing(0) {
            return Some(newest);
        }
        let (txid, _) = coins.iter().find(|(_, height)| *height == Some(newest))?;
        let txid = txid.to_string();
        let read = self.agreed_utxo_status(chain, &txid);
        let status = tokio::time::timeout(crate::api::http::AGREED_WITHIN, read)
            .await
            .ok()?
            .ok()?;
        let agreed = status.block_height.filter(|_| status.confirmed)?;
        (chain.networks_sharing(agreed) == beside).then_some(agreed)
    }

    /// The Ordinals indexer of a network whose outputs carry inscriptions
    /// and runes. None configured is a refusal: a spend chosen without one
    /// could hand an asset to the fee.
    pub(in crate::service) async fn ordinals_client(
        &self,
        chain: Chain,
    ) -> Result<crate::api::unisat_open_api::UnisatOpenApiClient, SpectraBridgeError> {
        let urls = self
            .api_endpoints(
                chain,
                crate::api::endpoint::EndpointApi::UnisatOpenApi,
                &[EndpointCapability::Ordinals],
            )
            .await?;
        if urls.is_empty() {
            return Err(SpectraBridgeError::failure(
                "No Ordinals indexer is enabled for this network, so Spectra cannot tell which coins carry inscriptions or runes",
            ));
        }
        Ok(crate::api::unisat_open_api::UnisatOpenApiClient::new(
            std::sync::Arc::new(urls),
            chain,
        ))
    }

    /// The sat/vB rate a spend on `chain` pays, as an exact decimal: `rate`
    /// where one was reviewed, else the network's current one in whole
    /// sat/vB, rounded up. A reviewed rate below the network's minimum is
    /// refused and a current one raised to it; either is refused above
    /// [`MAX_FEE_RATE`].
    pub(in crate::service) async fn spend_fee_rate(
        &self,
        chain: Chain,
        rate: Option<&str>,
    ) -> Result<String, SpectraBridgeError> {
        let floor = chain.min_fee_rate().unwrap_or(0);
        if let Some(rate) = rate {
            return crate::amount::decimal::canonical(rate)
                .filter(|rate| {
                    rate != "0"
                        && crate::amount::decimal::to_f64(rate) >= floor as f64
                        && crate::amount::decimal::to_f64(rate) <= MAX_FEE_RATE as f64
                })
                .ok_or_else(|| SpectraBridgeError::invalid("Invalid fee rate"));
        }
        if !chain.reads_indexer_fee_rate() {
            return Ok(floor.to_string());
        }
        let rate = self.bitcoin_fee_rate(chain).await?.whole_sats_per_vbyte();
        if rate > MAX_FEE_RATE {
            return Err(SpectraBridgeError::failure("Invalid fee rate"));
        }
        Ok(rate.max(floor).to_string())
    }

    /// The fee rule a spend on `chain` follows: on the Bitcoin-format
    /// networks [`Self::spend_fee_rate`], else the network's own.
    pub(in crate::service) async fn account_fee_policy(
        &self,
        chain: Chain,
        rate: Option<&str>,
    ) -> Result<FeePolicy, SpectraBridgeError> {
        let static_fee = || fee_or_static(chain, None);
        Ok(match chain.mainnet_counterpart() {
            Chain::Bitcoin | Chain::Qtum | Chain::FractalBitcoin | Chain::Digibyte => {
                FeePolicy::Rate(self.spend_fee_rate(chain, rate).await?)
            }
            Chain::Zcash => FeePolicy::Zip317,
            Chain::Decred => FeePolicy::Decred(static_fee()?),
            Chain::Kaspa => FeePolicy::Kaspa(static_fee()?),
            _ => FeePolicy::PerKilobyte(static_fee()?),
        })
    }

    /// The protocol a transfer on `chain` signs under, read from the network
    /// where it changes: Zcash's expiry and network upgrade, so the reviewed
    /// transaction cannot span an upgrade.
    pub(super) async fn account_protocol(
        &self,
        chain: Chain,
    ) -> Result<AccountProtocol, SpectraBridgeError> {
        if chain.utxo_transfer() != Some(crate::registry::UtxoTransfer::Zcash) {
            return Ok(AccountProtocol::for_chain(chain)?);
        }
        let (height, branch) = self.zcash_blockbook(chain).await?.zcash_context().await?;
        Ok(AccountProtocol::Zcash {
            expiry_height: chain.zcash_expiry_height(height)?,
            upgrade: crate::send::zcash::ZcashNetworkUpgrade {
                version_group_id: 0x26a7_270a,
                consensus_branch_id: branch,
            },
        })
    }

    async fn zcash_blockbook(&self, chain: Chain) -> Result<BlockbookClient, SpectraBridgeError> {
        Ok(BlockbookClient::new(
            self.endpoints_for(
                chain,
                &[EndpointCapability::Verification, EndpointCapability::Utxo],
            )
            .await?,
            chain,
        ))
    }

    /// Build a transfer of `amount` to the request's recipient from the
    /// wallet's account, its change to `sender`, the wallet's own address.
    pub(super) async fn prepare_account_transfer(
        &self,
        chain: Chain,
        request: &crate::send::SendExecutionRequest,
        sender: &str,
        amount: u64,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        if self
            .stored_wallet(&request.wallet_id)
            .await?
            .multisig_policy
            .is_some()
        {
            return Err(SpectraBridgeError::invalid(
                "A multisig wallet spends from its Multisig page, where its signers sign.",
            ));
        }
        // Every script before any provider read.
        let mut payments = Vec::new();
        let mut silent_payments = Vec::new();
        let mut pay = |address: &str, value: u64| -> Result<(), SpectraBridgeError> {
            let (script, silent) = crate::send::account_utxo::payment_script(chain, address)?;
            if let Some(address) = silent {
                silent_payments.push(crate::send::account_utxo::SilentPaymentOutput {
                    output: payments.len(),
                    address,
                });
            }
            payments.push((script, value));
            Ok(())
        };
        pay(&request.to_address, amount)?;
        let decimals = u32::from(chain.native_decimals());
        for payment in &request.additional_payments {
            let value = u64::try_from(crate::amount::input::parse_raw_amount(
                &payment.amount,
                decimals,
            )?)
            .map_err(|_| SpectraBridgeError::invalid("Amount exceeds protocol range"))?;
            pay(&payment.address, value)?;
        }
        for (script, value) in &payments {
            if *value < change_dust(chain, script)? {
                return Err(SpectraBridgeError::invalid(
                    "The amount is below the network's dust threshold",
                ));
            }
        }
        if let Some(memo) = &request.memo {
            payments.push((crate::send::bitcoin::op_return_script(chain, memo)?, 0));
        }
        let change_script = crate::send::account_utxo::source_script(chain, sender)?;
        let chosen = request
            .coins
            .iter()
            .map(|coin| {
                coin.txid
                    .parse::<Txid>()
                    .map(|txid| (txid, coin.vout))
                    .map_err(|_| SpectraBridgeError::invalid("Invalid txid"))
            })
            .collect::<Result<BTreeSet<_>, _>>()?;
        if chosen.len() != request.coins.len() {
            return Err(SpectraBridgeError::invalid("A coin is chosen twice"));
        }
        let protocol = self.account_protocol(chain).await?;
        let policy = self
            .account_fee_policy(chain, request.fee_rate_svb.as_deref())
            .await?;
        let (mut inputs, mut left_out) =
            self.free_and_held_inputs(chain, &request.wallet_id).await?;
        let mut forced = Vec::new();
        if !chosen.is_empty() {
            let frozen = self.frozen_outpoints(&request.wallet_id, chain).await?;
            if chosen
                .iter()
                .any(|(txid, vout)| frozen.contains(&(txid.to_string(), *vout)))
            {
                return Err(SpectraBridgeError::invalid(
                    "A chosen coin is frozen; thaw it to spend it",
                ));
            }
            let signed = &left_out.signed;
            if let Some(id) = chosen.iter().find_map(|outpoint| signed.get(outpoint)) {
                return Err(SpectraBridgeError::refused(
                    "The signed transaction %@ already spends a chosen coin.",
                    [id],
                ));
            }
            forced = std::mem::take(&mut inputs);
            forced.retain(|input| chosen.contains(&(input.utxo.txid, input.utxo.vout)));
            if forced.len() != chosen.len() {
                return Err(SpectraBridgeError::invalid(
                    "A chosen coin is spent, unconfirmed, not this wallet's, or carries an inscription or a rune",
                ));
            }
        }
        if chain.mainnet_counterpart() == Chain::Zcash {
            let total = inputs
                .iter()
                .try_fold(0u64, |sum, input| sum.checked_add(input.utxo.value));
            if total.is_none_or(|total| total > 21_000_000 * 100_000_000) {
                return Err(SpectraBridgeError::invalid(
                    "Zcash inputs exceed the available money range",
                ));
            }
        }
        let dust = change_dust(chain, &change_script)?;
        let spend = |coins| {
            select(
                forced.clone(),
                coins,
                &payments,
                &policy,
                &change_script,
                dust,
                request.fee_sat,
            )
        };
        // Coins the user chose pay alone.
        let selection = if chosen.is_empty() {
            self.select_proven(chain, &mut inputs, &mut left_out, &payments, &policy, spend)
                .await?
        } else {
            spend(inputs).map_err(|error| short_of_held(error, &left_out))?
        };
        let mut spent = selection.inputs;
        let heights: Vec<_> = spent
            .iter()
            .map(|input| (input.utxo.txid, input.height))
            .collect();
        if !chain.signs_spent_outputs() && self.agreed_newest_block(chain, &heights).await.is_none()
        {
            for input in &mut spent {
                input.height = None;
            }
        }
        let mut outputs = payments;
        if selection.change > 0 {
            outputs.push((change_script, selection.change));
        }
        let prepared = PreparedAccountTransfer {
            inputs: spent,
            outputs,
            fee: selection.fee,
            protocol,
            silent_payments,
        };
        prepared.validate()?;
        Ok(PreparedPayload::AccountTransfer(prepared))
    }

    /// Sign a reviewed account transfer: each input still the wallet's,
    /// unspent and as reviewed, signed with its source's key, and on Zcash
    /// the network still before the reviewed expiry and upgrade.
    pub(super) async fn sign_account_transfer(
        &self,
        chain: Chain,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<PreparedSubmission, SpectraBridgeError> {
        let PreparedPayload::AccountTransfer(prepared) = &stored.prepared else {
            return Err(SpectraBridgeError::invalid("Expected an account transfer"));
        };
        prepared.validate()?;
        if let AccountProtocol::Zcash {
            expiry_height,
            upgrade,
        } = prepared.protocol
        {
            let (height, branch) = self.zcash_blockbook(chain).await?.zcash_context().await?;
            if height >= expiry_height || branch != upgrade.consensus_branch_id {
                return Err(SpectraBridgeError::failure(
                    "Zcash transaction expired or consensus changed; build and review again",
                ));
            }
        }
        self.validate_inscription_transfer(stored).await?;
        self.validate_rune_transfer(stored).await?;
        let pending = self.pending_inputs(stored).await?;
        let keys = self
            .unspent_input_keys(chain, &prepared.inputs, signer, &pending)
            .await?;
        let signed = prepared.sign(chain, &keys)?;
        let payload = match (signed.payload, &stored.view.operation) {
            (SignedPayload::Kaspa(cancel), Some(WalletOperation::ReplaceTransaction { .. })) => {
                SignedPayload::KaspaReplacement(cancel)
            }
            (payload, _) => payload,
        };
        Ok(PreparedSubmission {
            payload,
            transaction_hash: signed.transaction_hash,
            nonce: None,
        })
    }

    /// The key of each reviewed input, after reading again that it is still
    /// the wallet's, unspent and of the reviewed amount; or, for one in
    /// `pending`, after its own checks found it still spendable while
    /// unconfirmed ([`WalletService::pending_inputs`]).
    pub(in crate::service) async fn unspent_input_keys(
        &self,
        chain: Chain,
        inputs: &[UtxoPreparedInput],
        signer: &crate::service::send_identity::ResolvedSendIdentity,
        pending: &BTreeSet<(Txid, u32)>,
    ) -> Result<Vec<Zeroizing<Vec<u8>>>, SpectraBridgeError> {
        let by_address: BTreeMap<&str, _> = signer
            .account_utxo_sources
            .iter()
            .map(|key| (key.source.address.as_str(), key))
            .collect();
        let reader = OutputReader::new(self, chain).await?;
        let mut current: BTreeMap<String, Vec<AddressOutput>> = BTreeMap::new();
        let mut outpoints = BTreeSet::new();
        let mut keys = Vec::with_capacity(inputs.len());
        for input in inputs {
            let key = by_address
                .get(input.source.address.as_str())
                .filter(|key| key.source == input.source)
                .ok_or_else(|| {
                    SpectraBridgeError::invalid("Input source changed; build and review again")
                })?;
            if !input.pays_source(chain.carries_cash_tokens())
                || !outpoints.insert((input.utxo.txid, input.utxo.vout))
            {
                return Err(SpectraBridgeError::invalid("Invalid or duplicate input"));
            }
            if pending.contains(&(input.utxo.txid, input.utxo.vout)) {
                keys.push(Zeroizing::new(hex::decode(key.private_key_hex.as_str())?));
                continue;
            }
            if !current.contains_key(&input.source.address) {
                let outputs = reader.confirmed(chain, &input.source).await?;
                current.insert(input.source.address.clone(), outputs);
            }
            if !current[&input.source.address].iter().any(|output| {
                output.txid == input.utxo.txid
                    && output.vout == input.utxo.vout
                    && output.value == input.utxo.value
                    && output.field(&input.source.script_pubkey) == input.utxo.script_pubkey
            }) {
                return Err(SpectraBridgeError::failure(
                    "Input changed or was spent; build and review again",
                ));
            }
            keys.push(Zeroizing::new(hex::decode(key.private_key_hex.as_str())?));
        }
        Ok(keys)
    }

    /// What a send of `amount` from the wallet's account would spend and
    /// cost, and the most it can send: the outputs it would select, their
    /// fee, whether change stands, and the size it is sized at. Each is
    /// priced as [`select`] prices the build, with the output `memo` adds
    /// ([`memo_output`]). The maximum is the most that the largest coins,
    /// as many as pay the most, leave after the fee of a transaction
    /// without change: what the build of that amount spends and pays. Coins
    /// the Ordinals indexer did not list count in the balance and the maximum
    /// once `amount` takes them and they are read alone, as the build reads
    /// them ([`Self::select_reading_unlisted`]); the terms name the others.
    pub(in crate::service) async fn preview_account_send(
        &self,
        chain: Chain,
        wallet_id: &str,
        amount: &str,
        destination: &str,
        memo: Option<&crate::send::payment_memo::PaymentMemo>,
    ) -> Result<crate::send::preview_types::SendPreview, SpectraBridgeError> {
        let decimals = u32::from(chain.native_decimals());
        let amount = u64::try_from(crate::amount::input::parse_raw_amount(amount, decimals)?)
            .map_err(|_| SpectraBridgeError::invalid("Amount exceeds protocol range"))?;
        let sender = self
            .stored_wallet(wallet_id)
            .await?
            .address_on(chain)
            .map(str::to_string)
            .ok_or_else(|| SpectraBridgeError::invalid("wallet has no address on this network"))?;
        let change_script = crate::send::account_utxo::source_script(chain, &sender)?;
        let recipient_script = if destination.trim().is_empty() {
            change_script.clone()
        } else {
            crate::send::account_utxo::payment_script(chain, destination)?.0
        };
        let policy = self.account_fee_policy(chain, None).await?;
        let dust = change_dust(chain, &change_script)?;
        let (mut inputs, mut left_out) = self.free_and_held_inputs(chain, wallet_id).await?;
        let payments: Vec<(Vec<u8>, u64)> = std::iter::once((recipient_script, amount))
            .chain(memo_output(chain, memo).map(|script| (script, 0)))
            .collect();
        let selection = if amount > 0 {
            let spend = |coins| {
                select(
                    Vec::new(),
                    coins,
                    &payments,
                    &policy,
                    &change_script,
                    dust,
                    None,
                )
            };
            self.select_proven(chain, &mut inputs, &mut left_out, &payments, &policy, spend)
                .await
                .ok()
        } else {
            None
        };
        let total = inputs
            .iter()
            .try_fold(0u64, |sum, input| sum.checked_add(input.utxo.value))
            .ok_or_else(|| SpectraBridgeError::invalid("input total overflow"))?;
        let units = |raw: u64| crate::amount::decimal::from_units(u128::from(raw), decimals);
        let paid: Vec<usize> = payments.iter().map(|(script, _)| script.len()).collect();
        let all = Shape {
            inputs: inputs
                .iter()
                .map(|input| input.utxo.script_pubkey.as_slice())
                .collect(),
            outputs: paid.clone(),
        };
        let max_sendable = most_sendable(inputs.clone(), &payments, &policy)?;
        let (count, fee, change, size) = match &selection {
            Some(selection) => {
                let mut outputs = paid.clone();
                if selection.change > 0 {
                    outputs.push(change_script.len());
                }
                let shape = Shape {
                    inputs: selection
                        .inputs
                        .iter()
                        .map(|input| input.utxo.script_pubkey.as_slice())
                        .collect(),
                    outputs,
                };
                (
                    selection.inputs.len(),
                    selection.fee,
                    selection.change > 0,
                    policy.size(&shape)?,
                )
            }
            // Nothing selected yet, or not enough to send the amount: the
            // fee of spending everything without change, which the
            // affordability check then refuses rather than this preview
            // guessing.
            None if !inputs.is_empty() => {
                (inputs.len(), policy.fee(&all)?, false, policy.size(&all)?)
            }
            None => (0, 0, false, 0),
        };
        let (rate, fee_basis) = policy.stated();
        Ok(crate::send::preview_types::SendPreview {
            estimated_network_fee: units(fee),
            spendable_balance: units(total),
            max_sendable: units(max_sendable),
            fee_basis,
            estimated_transaction_bytes: Some(i64::try_from(size).unwrap_or(i64::MAX)),
            terms: crate::send::preview_types::SendFeeTerms::Utxo {
                fee_rate_sat_vb: rate,
                selected_input_count: i64::try_from(count).unwrap_or(i64::MAX),
                uses_change_output: change,
                unlisted_balance: left_out.unlisted.balance(),
            },
        })
    }

    /// `quoted`, the quote of a send without options, as the transaction
    /// that `request`'s fee rate, coins and further recipients make: planned
    /// as the build plans it, so its fee, inputs, change and size are that
    /// transaction's, and what the build refuses is refused here. Its
    /// balances stay the wallet's, for a send without options.
    pub(in crate::service) async fn preview_planned_send(
        &self,
        chain: Chain,
        request: &crate::send::SendExecutionRequest,
        sender: &str,
        quoted: crate::send::preview_types::SendPreview,
    ) -> Result<crate::send::preview_types::SendPreview, SpectraBridgeError> {
        let decimals = u32::from(chain.native_decimals());
        let amount = u64::try_from(crate::amount::input::parse_raw_amount(
            &request.amount_str,
            decimals,
        )?)
        .map_err(|_| SpectraBridgeError::invalid("Amount exceeds protocol range"))?;
        let PreparedPayload::AccountTransfer(planned) = self
            .prepare_account_transfer(chain, request, sender, amount)
            .await?
        else {
            return Err(SpectraBridgeError::invalid("Expected an account transfer"));
        };
        let policy = self
            .account_fee_policy(chain, request.fee_rate_svb.as_deref())
            .await?;
        let size = policy.size(&Shape {
            inputs: planned
                .inputs
                .iter()
                .map(|input| input.utxo.script_pubkey.as_slice())
                .collect(),
            outputs: planned
                .outputs
                .iter()
                .map(|(script, _)| script.len())
                .collect(),
        })?;
        let paid = 1 + request.additional_payments.len() + usize::from(request.memo.is_some());
        let (rate, fee_basis) = policy.stated();
        let unlisted_balance = match &quoted.terms {
            crate::send::preview_types::SendFeeTerms::Utxo {
                unlisted_balance, ..
            } => unlisted_balance.clone(),
            _ => None,
        };
        Ok(crate::send::preview_types::SendPreview {
            estimated_network_fee: crate::amount::decimal::from_units(
                u128::from(planned.fee),
                decimals,
            ),
            fee_basis,
            estimated_transaction_bytes: Some(i64::try_from(size).unwrap_or(i64::MAX)),
            terms: crate::send::preview_types::SendFeeTerms::Utxo {
                fee_rate_sat_vb: rate,
                selected_input_count: i64::try_from(planned.inputs.len()).unwrap_or(i64::MAX),
                uses_change_output: planned.outputs.len() > paid,
                unlisted_balance,
            },
            ..quoted
        })
    }
}

/// The fee to sign with: whatever the preview settled on, and otherwise the
/// chain's own [`Chain::static_fee_units`] — which is where the fee the user
/// was shown comes from.
pub(in crate::service) fn fee_or_static(
    chain: crate::registry::Chain,
    fee: Option<u64>,
) -> Result<u64, SpectraBridgeError> {
    let fee = match fee {
        Some(fee) => fee,
        None => u64::try_from(
            chain
                .static_fee_units()
                .ok_or_else(|| SpectraBridgeError::failure("No fee available for this chain"))?,
        )
        .map_err(|_| SpectraBridgeError::failure("Fee exceeds protocol range"))?,
    };
    if fee == 0 {
        return Err(SpectraBridgeError::failure("Fee must be positive"));
    }
    Ok(fee)
}

#[cfg(test)]
#[path = "../tests/send_stage_utxo.rs"]
mod tests;
