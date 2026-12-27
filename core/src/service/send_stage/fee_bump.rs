//! Speeding up and cancelling pending transactions of Bitcoin's family. A
//! replacement of the wallet's own send spends all of its inputs again, so
//! no block holds both: where nodes replace by fee (BIP-125) or as Kaspa's
//! do at a fee they take it at, and where they keep the first transaction
//! they saw only once none of them holds the send. A child spends an
//! unconfirmed output paying the wallet back to it, at a fee that lifts its
//! parent with it. Each is a staged send: reviewed, signed and broadcast like
//! any other.

use super::utxo::{FeePolicy, change_dust, select};
use super::*;
use crate::api::utxo::{Txid, UtxoInput, UtxoTxStatus};
use crate::registry::{NftStandard, UtxoReplacement};
use crate::send::account_utxo::{AccountProtocol, PreparedAccountTransfer};
use crate::send::reservation::Reservation;
use crate::send::stages::{
    NewArtifact, PreparedAccountUtxoTransaction, PreparedPayload, SendArtifactReview, SendStage,
    StoredSend, SubmissionOutcome, UtxoPreparedInput, WalletOperation,
};
use crate::store::TransactionStatusChange;
use crate::store::persistence_models::{TransactionFailure, TransactionRecord};
use crate::store::wallet_domain::TransactionStatus;
use futures::{StreamExt, TryStreamExt};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Bitcoin Core's incremental relay fee before version 29.1, in sat per
/// 1,000 vB: a replacement pays at least the fees it evicts and this much
/// again for its own size. Version 29.1 lowered its default to 100; the
/// older floor relays on both. Another network's is
/// [`UtxoReplacement::ByFee`]'s.
const INCREMENTAL_RELAY_FEE: u64 = 1_000;

/// The most transactions one replacement evicts, the replaced one and its
/// unconfirmed descendants together: Bitcoin Core's
/// `MAX_REPLACEMENT_CANDIDATES` (BIP-125 rule 5) through version 30.
/// Version 31 counts the clusters a replacement conflicts with instead,
/// which for one replaced transaction is one.
const MAX_REPLACEMENT_CANDIDATES: usize = 100;

/// The most transactions read to weigh what one replacement evicts: the
/// evicted ones and those that pay their inputs, each a request. An indexer
/// can list a transaction it made up, of as many inputs as it likes.
const MAX_WEIGHED_TRANSACTIONS: usize = 500;

/// What a replacement evicts: the replaced transaction first, then every
/// unconfirmed transaction spending it, directly or through another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::service) struct Evicted {
    transactions: Vec<EvictedTransaction>,
    /// What the network's nodes ask a replacement to pay beside the evicted
    /// fees, for each 1,000 virtual bytes of its own.
    relay_per_kvb: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EvictedTransaction {
    fee: u64,
    weight: u64,
    /// The positions of the evicted transactions whose outputs it spends.
    spends: Vec<usize>,
}

impl Evicted {
    /// The replaced transaction alone, paying `fee` over `weight` units.
    pub(super) fn alone(fee: u64, weight: u64) -> Self {
        Self {
            transactions: vec![EvictedTransaction {
                fee,
                weight,
                spends: Vec::new(),
            }],
            relay_per_kvb: INCREMENTAL_RELAY_FEE,
        }
    }

    /// At the incremental relay fee of `chain`'s nodes.
    fn on(mut self, chain: Chain) -> Self {
        if let Some(UtxoReplacement::ByFee { relay_per_kvb }) = chain.utxo_replacement() {
            self.relay_per_kvb = relay_per_kvb;
        }
        self
    }

    /// With one more, paying `fee` over `weight` units and spending outputs
    /// of those at `spends`: 0 is the replaced transaction, and each one
    /// added takes the next position.
    pub(super) fn with(mut self, fee: u64, weight: u64, spends: &[usize]) -> Self {
        self.transactions.push(EvictedTransaction {
            fee,
            weight,
            spends: spends.to_vec(),
        });
        self
    }

    /// Every evicted fee together.
    fn fee(&self) -> u128 {
        self.transactions.iter().map(|tx| u128::from(tx.fee)).sum()
    }

    /// The fee and weight of the evicted set paying the most per weight unit
    /// among those holding, with each member, every evicted transaction it
    /// spends: in any prefix of any order of the cluster around them, the
    /// evicted transactions pay at most this rate. Dinkelbach's iteration
    /// from the whole set: each step finds the set gaining most over the
    /// rate found so far, a maximum-weight closure ([`max_closure`]), until
    /// none gains.
    fn best_chunk(&self) -> (u128, u128) {
        let total = |set: &[bool]| {
            self.transactions
                .iter()
                .zip(set)
                .filter(|(_, held)| **held)
                .fold((0u128, 0u128), |(fee, weight), (tx, _)| {
                    (fee + u128::from(tx.fee), weight + u128::from(tx.weight))
                })
        };
        let mut best = total(&vec![true; self.transactions.len()]);
        loop {
            let (fee, weight) = (best.0 as i128, best.1 as i128);
            let gains: Vec<i128> = self
                .transactions
                .iter()
                .map(|tx| i128::from(tx.fee) * weight - i128::from(tx.weight) * fee)
                .collect();
            let spends: Vec<&[usize]> = self
                .transactions
                .iter()
                .map(|tx| tx.spends.as_slice())
                .collect();
            let found = total(&max_closure(&gains, &spends));
            if found.0 * best.1 <= best.0 * found.1 {
                return best;
            }
            best = found;
        }
    }
}

/// The positions of `gains` whose total gain is greatest among the sets
/// holding, with each position, every one its `spends` names: the source
/// side of a minimum cut (Picard), each gain an edge from the source or to
/// the sink and each spend an edge no cut crosses, by shortest augmenting
/// paths (Edmonds–Karp) over at most as many positions as a replacement
/// evicts.
fn max_closure(gains: &[i128], spends: &[&[usize]]) -> Vec<bool> {
    let count = gains.len();
    let (source, sink) = (count, count + 1);
    let mut capacity = vec![vec![0i128; count + 2]; count + 2];
    for (position, gain) in gains.iter().enumerate() {
        if *gain > 0 {
            capacity[source][position] = *gain;
        } else {
            capacity[position][sink] = -gain;
        }
        for spent in spends[position].iter().filter(|spent| **spent < count) {
            capacity[position][*spent] = i128::MAX / 2;
        }
    }
    loop {
        let mut previous = vec![usize::MAX; count + 2];
        previous[source] = source;
        let mut queue = std::collections::VecDeque::from([source]);
        while let Some(node) = queue.pop_front() {
            for next in 0..count + 2 {
                if previous[next] == usize::MAX && capacity[node][next] > 0 {
                    previous[next] = node;
                    queue.push_back(next);
                }
            }
        }
        if previous[sink] == usize::MAX {
            return previous[..count]
                .iter()
                .map(|from| *from != usize::MAX)
                .collect();
        }
        let mut flow = i128::MAX;
        let mut node = sink;
        while node != source {
            flow = flow.min(capacity[previous[node]][node]);
            node = previous[node];
        }
        node = sink;
        while node != source {
            capacity[previous[node]][node] -= flow;
            capacity[node][previous[node]] += flow;
            node = previous[node];
        }
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// Build a replacement of the wallet's own pending Bitcoin send whose
    /// history record is `transaction_id`, at `fee_rate` sat/vB: a speed-up
    /// pays the same recipients, adding the wallet's confirmed coins if its
    /// change cannot pay the fee; a cancel returns everything it spent to
    /// the wallet. A cancel can only be cancelled again.
    pub async fn build_bitcoin_replacement(
        &self,
        transaction_id: String,
        fee_rate: String,
        cancel: bool,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            this.bitcoin_replacement(&transaction_id, &fee_rate, cancel)
                .await
        })
        .await
    }

    /// Build the cancel of the wallet's own pending send whose history
    /// record is `transaction_id`, on a network of Bitcoin's family: a
    /// transaction spending every coin the send spends back to the wallet,
    /// at the fee core sets. A block holds only one of the two. Where nodes
    /// replace by fee it pays what they ask to take it in the send's place;
    /// where they keep the first transaction they saw it is refused while an
    /// indexer lists the send, as no node holding that one would take it. On
    /// Kaspa it pays more a gram than the send and is submitted as its
    /// replacement.
    /// An inscription's or a rune's send is cancelled with the coins holding
    /// it returned in an output of their own.
    ///
    /// On Sui, of any transaction Spectra signed: one that keeps the coins
    /// paying its gas, merged into one. Validators run whichever of the two
    /// is ordered first.
    ///
    /// On Monero, of any send Spectra signed, once no daemon holds it: one
    /// that spends the same outputs back to the wallet. A block holds only
    /// one of the two, and either can be the one until then.
    pub async fn build_send_cancel(
        &self,
        transaction_id: String,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move { this.send_cancel(&transaction_id).await }).await
    }

    /// Build a child of the pending transaction `txid` that spends its
    /// output `vout`, which pays the wallet `wallet_id`, back to the wallet,
    /// adding the wallet's confirmed coins if that output cannot pay the
    /// fee: enough fee that the two pay `fee_rate` sat/vB together.
    pub async fn build_bitcoin_child_pays_for_parent(
        &self,
        wallet_id: String,
        txid: String,
        vout: u32,
        fee_rate: String,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            this.bitcoin_child_pays_for_parent(&wallet_id, &txid, vout, &fee_rate)
                .await
        })
        .await
    }
}

/// Whether `transaction` may put an inscription or a rune in an output that
/// none of its inputs carried. ord reads an inscription from an envelope in
/// the tapscript of an input's witness, whose protocol is a push of `ord`, so
/// any witness item holding those bytes counts; and it mints and etches only
/// by a runestone, an output whose script starts `OP_RETURN OP_13`. A txid
/// does not commit to witnesses: an input with neither a witness nor an
/// input script was served without its witness, which may have held one.
fn creates_assets(transaction: &bitcoin::Transaction) -> bool {
    transaction.input.iter().any(|input| {
        input
            .witness
            .iter()
            .any(|item| item.windows(3).any(|bytes| bytes == b"ord"))
            || (input.witness.is_empty() && input.script_sig.is_empty())
    }) || transaction
        .output
        .iter()
        .any(|output| output.script_pubkey.as_bytes().starts_with(&[0x6a, 0x5d]))
}

/// The sat/vB rate `fee` pays over `vsize`, to one decimal place, rounded
/// down.
fn rate_of(fee: u64, vsize: u64) -> String {
    let tenths = u128::from(fee) * 10 / u128::from(vsize.max(1));
    crate::amount::decimal::from_units(tenths, 1)
}

/// The least fee a replacement of `vsize` pays for what it evicts for
/// Bitcoin Core 29, 30 and 31 to relay it (`MemPoolAccept::ReplacementChecks`
/// and `policy/rbf.cpp`), and the nodes of the networks that kept the rules
/// of BIP-125, each at its own incremental relay fee:
///
/// - every evicted fee, the descendants' included, and the incremental
///   relay fee over its own size (BIP-125 rules 3 and 4, on all three);
/// - a higher rate than the replaced transaction's own, in whole sat per
///   1,000 vB, as 29 rounds both rates down and 30 compares them exactly
///   (rule 6, which 31 no longer has);
/// - the rate of the best chunk of what it evicts ([`Evicted::best_chunk`])
///   per weight unit over four units a virtual byte, for 31, which relays
///   a replacement only where the feerate diagram of the clusters after it
///   is better than that of the clusters it changes: nowhere lower and
///   somewhere higher (`ImprovesFeerateDiagram`, `CompareChunks`), each
///   chunk weighed by its weight.
///
/// Why that rate and those fees are enough for 31. Let C be the cluster of
/// the replaced transaction, E what the replacement R evicts, A the rest of
/// C, and L the node's order of C, whose chunks are the diagram before: the
/// upper hull of the points (weight, fee) of L's prefixes. R spends the
/// replaced transaction's inputs, confirmed
/// ([`WalletService::refuse_unconfirmed_again`]) unless that is a child, and
/// confirmed coins (`account_inputs`), so R is a cluster of its own. The
/// node keeps L's order of what remains of A when it splits it, and its
/// relinearization never returns a worse order (`Linearize`,
/// `PostLinearize`), so the diagram after is at least the merge of R's
/// chunk with the chunks of L's order of A. A prefix P of L splits into
/// P ∩ A, a prefix of that order, and P ∩ E, which holds every evicted
/// transaction its members spend: its rate is at most the best chunk's, so
/// at most R's, and its fee at most E's, so below R's. R's chunk, or as
/// much of it as P ∩ E weighs, beside L's order of A up to P ∩ A therefore
/// reaches fee(P) at P's weight: the diagram after is nowhere below the one
/// before, and above it at its end. A child's cancel spends the child's
/// unconfirmed parent, so R is in the cluster of A, and the same holds as
/// long as the node orders that cluster optimally, as it does each cluster
/// it finishes within its cost budget: P ∩ A in L's order, then R, then the
/// rest of A, is one order of it.
/// Where E is the whole cluster and the node's order of it is optimal, its
/// first chunk is the best chunk, so the rate is also needed. Nodes weigh a
/// transaction by its weight, or its sigop cost times 20 where that is more
/// (`GetSigOpsAdjustedWeight`), which the scripts signed here do not reach:
/// R's rate is taken over four times its estimated virtual size, at least
/// its weight, and the evicted transactions' over their own weights, at
/// most what nodes weigh them by.
pub(super) fn replacement_minimum_fee(evicted: &Evicted, vsize: u64) -> u64 {
    let vsize = u128::from(vsize);
    let relay = evicted.fee() + (vsize * u128::from(evicted.relay_per_kvb)).div_ceil(1_000);
    let replaced = &evicted.transactions[0];
    let per_kvb = u128::from(replaced.fee) * 1_000 / u128::from(replaced.weight.div_ceil(4).max(1));
    let higher_rate = ((per_kvb + 1) * vsize).div_ceil(1_000);
    let (chunk_fee, chunk_weight) = evicted.best_chunk();
    let diagram = (chunk_fee * 4 * vsize).div_ceil(chunk_weight.max(1));
    u64::try_from(relay.max(higher_rate).max(diagram)).unwrap_or(u64::MAX)
}

/// The refusal of a replacement of what is not a pending send the wallet
/// signed, or not one its kind of replacement is built for.
pub(super) fn not_replaceable() -> SpectraBridgeError {
    SpectraBridgeError::invalid("Only a pending send signed here can be replaced")
}

/// Whether a cancel of `send` is built: of a payment, an inscription's or a
/// rune's send, a child, or an earlier replacement, on a network whose sends
/// are replaced ([`Chain::utxo_replacement`]); on Sui, of anything but a
/// cancel ([`Chain::cancels_with_gas_coins`]); on Monero, of anything
/// ([`Chain::cancels_by_key_images`]).
pub(in crate::service) fn cancellable(send: &StoredSend) -> bool {
    if send.view.chain_id.cancels_with_gas_coins() {
        return send.prepared.sui_gas().is_some() && !send.replaces_transaction();
    }
    if send.view.chain_id.cancels_by_key_images() {
        return matches!(send.prepared, PreparedPayload::Monero(_));
    }
    send.view.chain_id.utxo_replacement().is_some()
        && send.prepared.spent_coins().is_some()
        && send.view.staking.is_none()
        && matches!(
            send.view.operation,
            None | Some(
                WalletOperation::ReplaceTransaction { .. }
                    | WalletOperation::ChildPaysForParent { .. }
                    | WalletOperation::TransferNft {
                        standard: NftStandard::Ordinals,
                        ..
                    }
            )
        )
}

/// What the coins `send` spends hold beside the network's coin, an
/// inscription's id or a rune's, and the first output of its cancel, which
/// returns it to the wallet; `own` is the script of the wallet's own
/// address.
///
/// - An inscription's coin is the first input, as in its send, and the
///   output pays all of it to the script it was at. ord hands the satoshis
///   of the inputs to the outputs in order, so each satoshi of the coin,
///   the inscribed one included, stays in one output of the same value.
/// - ord hands the runes of all the inputs to the first output that is not
///   an `OP_RETURN` where a transaction has no runestone, which a cancel
///   has not (`rune_updater.rs`): the output is the wallet's, with
///   `postage`.
fn returned_whole(
    send: &StoredSend,
    prepared: &PreparedAccountTransfer,
    own: &[u8],
    postage: u64,
) -> Option<(String, (Vec<u8>, u64))> {
    match &send.view.operation {
        Some(WalletOperation::TransferNft { contract, .. }) => {
            let coin = &prepared.inputs.first()?.utxo;
            Some((contract.clone(), (coin.script_pubkey.clone(), coin.value)))
        }
        Some(WalletOperation::ReplaceTransaction { asset, .. }) => {
            Some((asset.clone()?, prepared.outputs.first()?.clone()))
        }
        None => {
            let rune = send.request.contract_address.clone()?;
            Some((rune, (own.to_vec(), postage)))
        }
        Some(_) => None,
    }
}

/// The virtual size of a transfer once signed, at most: over the fields of
/// its own network's signer.
fn signed_vsize(prepared: &PreparedAccountTransfer) -> Result<u64, SpectraBridgeError> {
    match prepared.protocol {
        AccountProtocol::Bitcoin => estimated_vsize(prepared),
        _ => super::utxo::legacy_size(
            prepared.inputs.len(),
            prepared.outputs.iter().map(|(script, _)| script.len()),
        ),
    }
}

/// The virtual size of a Bitcoin account transfer once signed, at most.
fn estimated_vsize(prepared: &PreparedAccountTransfer) -> Result<u64, SpectraBridgeError> {
    Ok(crate::send::bitcoin::estimate_vsize(
        prepared
            .inputs
            .iter()
            .map(|input| input.utxo.script_pubkey.as_slice()),
        prepared.outputs.iter().map(|(script, _)| script.len()),
    )?)
}

/// The transaction whose unconfirmed output `send` was built on: the parent
/// a child speeds up, which each replacement of the child spends too. `sends`
/// are the wallet's signed ones, where a replacement's original is found.
fn unconfirmed_parent(send: &StoredSend, sends: &[StoredSend]) -> Option<Txid> {
    let mut send = send;
    for _ in 0..=sends.len() {
        match &send.view.operation {
            Some(WalletOperation::ChildPaysForParent { parent, .. }) => return parent.parse().ok(),
            Some(WalletOperation::ReplaceTransaction { replaced, .. }) => {
                send = sends.iter().find(|other| {
                    other
                        .view
                        .transaction_hash
                        .as_deref()
                        .is_some_and(|hash| hash.eq_ignore_ascii_case(replaced))
                })?;
            }
            _ => return None,
        }
    }
    None
}

/// The sends among `spends` (each a transaction and the transactions its
/// inputs spend outputs of) that spend an output of one in `from`, or of
/// another send so found: by index.
pub(super) fn spending(spends: &[(Txid, BTreeSet<Txid>)], from: BTreeSet<Txid>) -> Vec<usize> {
    let mut evicted = from;
    let mut found = Vec::new();
    loop {
        let before = found.len();
        for (index, (txid, parents)) in spends.iter().enumerate() {
            if !found.contains(&index) && !evicted.contains(txid) && !parents.is_disjoint(&evicted)
            {
                evicted.insert(*txid);
                found.push(index);
            }
        }
        if found.len() == before {
            return found;
        }
    }
}

impl WalletService {
    async fn bitcoin_replacement(
        &self,
        transaction_id: &str,
        fee_rate: &str,
        cancel: bool,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let refused = || {
            SpectraBridgeError::invalid("Only a pending Bitcoin send can be sped up or cancelled")
        };
        let original = self.load_send_artifact(transaction_id.to_string()).await?;
        let chain = original.view.chain_id;
        let PreparedPayload::AccountTransfer(replaced) = &original.prepared else {
            return Err(refused());
        };
        let cancelled = match &original.view.operation {
            None => false,
            Some(WalletOperation::ReplaceTransaction {
                cancel,
                asset: None,
                ..
            }) => *cancel,
            Some(_) => return Err(refused()),
        };
        let hash = original.view.transaction_hash.clone().ok_or_else(refused)?;
        if !chain.takes_utxo_send_options()
            || original.view.asset != chain.coin_symbol()
            || replaced.protocol != AccountProtocol::Bitcoin
            || original.view.stage != SendStage::Signed
            || original.view.staking.is_some()
            || self
                .history_record(transaction_id)
                .await?
                .is_none_or(|record| record.status != TransactionStatus::Pending)
        {
            return Err(refused());
        }
        if cancelled && !cancel {
            return Err(SpectraBridgeError::invalid(
                "A cancelled send can only be cancelled again",
            ));
        }
        if self
            .fetch_utxo_tx_status(chain, hash.clone())
            .await?
            .confirmed
        {
            return Err(SpectraBridgeError::failure(
                "The transaction is confirmed; there is nothing to replace",
            ));
        }
        let FeePolicy::Rate(rate) = self.account_fee_policy(chain, Some(fee_rate)).await? else {
            return Err(SpectraBridgeError::invalid("Invalid fee rate"));
        };
        let evicted = self.evicted_by_replacing(&original).await?;
        let sender = original.view.sender.clone();
        let change_script = crate::send::account_utxo::source_script(chain, &sender)?;
        let mut request = original.request.clone();
        let (payments, candidates) = if cancel {
            (Vec::new(), Vec::new())
        } else {
            let count = 1
                + original.view.additional_payments.len()
                + usize::from(original.view.memo.is_some());
            let spent: BTreeSet<_> = replaced
                .inputs
                .iter()
                .map(|input| (input.utxo.txid, input.utxo.vout))
                .collect();
            let mut candidates = self.account_inputs(chain, &original.view.wallet_id).await?;
            candidates.retain(|input| !spent.contains(&(input.utxo.txid, input.utxo.vout)));
            (
                replaced.outputs.get(..count).ok_or_else(refused)?.to_vec(),
                candidates,
            )
        };
        // The coins are chosen as paying both the rate and what the
        // replacement evicts, over the size of the transaction each builds.
        let policy = FeePolicy::Replacement {
            base: Box::new(FeePolicy::Rate(rate.clone())),
            evicted: evicted.clone(),
        };
        let selection = select(
            replaced.inputs.clone(),
            candidates,
            &payments,
            &policy,
            &change_script,
            change_dust(chain, &change_script)?,
            None,
        )?;
        let has_change = selection.change > 0;
        let mut outputs = payments;
        if has_change {
            outputs.push((change_script, selection.change));
        }
        // A speed-up pays the same silent payments, whose keys its own
        // inputs derive at signing.
        let silent_payments = if cancel {
            Vec::new()
        } else {
            replaced.silent_payments.clone()
        };
        let prepared = PreparedAccountTransfer {
            inputs: selection.inputs,
            outputs,
            fee: selection.fee,
            protocol: AccountProtocol::Bitcoin,
            silent_payments,
        };
        prepared.validate()?;
        // One with change pays the rate over its size, which must pay what
        // it evicts asks: below the least whole rate that does, the rate
        // stated, the same coins build the same transaction. One without
        // change pays everything its coins leave beside the payments, which
        // pays both.
        let vsize = estimated_vsize(&prepared)?;
        let minimum = replacement_minimum_fee(&evicted, vsize);
        if has_change && super::utxo::fee_for_vsize(&rate, vsize)? < minimum {
            return Err(SpectraBridgeError::refused(
                "A replacement must pay at least %@ sat/vB.",
                [minimum.div_ceil(vsize).to_string()],
            ));
        }
        let units = |sats: u64| crate::amount::decimal::from_units(u128::from(sats), 8);
        request.fee_rate_svb = crate::amount::decimal::canonical(fee_rate);
        request.fee_sat = None;
        request.coins = Vec::new();
        if cancel {
            request.to_address = sender.clone();
            request.amount_str = units(selection.change);
            request.memo = None;
            request.additional_payments = Vec::new();
        }
        let paid: u64 = prepared.outputs
            [..prepared.outputs.len() - usize::from(selection.change > 0)]
            .iter()
            .map(|(_, value)| value)
            .sum();
        self.save_prepared_send(NewArtifact {
            sender,
            asset: original.view.asset.clone(),
            symbol: original.view.symbol.clone(),
            staking: None,
            operation: Some(WalletOperation::ReplaceTransaction {
                replaced: hash.to_ascii_lowercase(),
                cancel,
                asset: None,
            }),
            review: SendArtifactReview {
                total: Some(units(paid + prepared.fee)),
                ..SendArtifactReview::default()
            },
            signing_payload_hex: String::new(),
            request,
            prepared: PreparedPayload::AccountTransfer(prepared),
        })
        .await
    }

    async fn send_cancel(&self, transaction_id: &str) -> Result<SendArtifact, SpectraBridgeError> {
        let original = self.load_send_artifact(transaction_id.to_string()).await?;
        let chain = original.view.chain_id;
        let hash = original
            .view
            .transaction_hash
            .clone()
            .filter(|_| original.view.stage == SendStage::Signed && cancellable(&original))
            .ok_or_else(not_replaceable)?;
        if self
            .history_record(transaction_id)
            .await?
            .is_none_or(|record| record.status != TransactionStatus::Pending)
        {
            return Err(not_replaceable());
        }
        if chain.cancels_with_gas_coins() {
            return self.sui_cancel(&original, hash).await;
        }
        if let PreparedPayload::Monero(replaced) = &original.prepared {
            return self.monero_cancel(&original, replaced, hash).await;
        }
        let spent = original
            .prepared
            .spent_coins()
            .ok_or_else(not_replaceable)?;
        self.refuse_unreplaceable(chain, &hash).await?;
        let sender = original.view.sender.clone();
        let (prepared, returned, fee, asset) = match &original.prepared {
            PreparedPayload::AccountTransfer(replaced) => {
                let own = crate::send::account_utxo::source_script(chain, &sender)?;
                let kept = returned_whole(&original, replaced, &own, change_dust(chain, &own)?);
                let base = self.account_fee_policy(chain, None).await?;
                let policy = if chain.replaces_by_fee() {
                    FeePolicy::Replacement {
                        base: Box::new(base),
                        evicted: self.evicted_by_replacing(&original).await?,
                    }
                } else {
                    base
                };
                // Kaspa's nodes weigh the two by the fee of each gram.
                let fee = if chain.utxo_replacement() == Some(UtxoReplacement::AsReplacement) {
                    let values: Vec<u64> = replaced.inputs.iter().map(|i| i.utxo.value).collect();
                    Some(
                        crate::send::kaspa::replacement_fee(
                            &values,
                            &replaced.outputs,
                            replaced.fee,
                            &own,
                        )
                        .ok_or_else(crate::send::error::SendError::insufficient_funds)?,
                    )
                } else {
                    None
                };
                // The coins holding an asset are not spent on the fee, which
                // the wallet's plain ones pay where the send's do not.
                let (candidates, payments) = match &kept {
                    Some((_, output)) => (
                        self.account_inputs(chain, &original.view.wallet_id).await?,
                        vec![output.clone()],
                    ),
                    None => Default::default(),
                };
                let selection = select(
                    replaced.inputs.clone(),
                    candidates,
                    &payments,
                    &policy,
                    &own,
                    change_dust(chain, &own)?,
                    fee,
                )?;
                let mut outputs = payments;
                if selection.change > 0 {
                    outputs.push((own, selection.change));
                }
                let prepared = PreparedAccountTransfer {
                    inputs: selection.inputs,
                    outputs,
                    fee: selection.fee,
                    protocol: replaced.protocol,
                    silent_payments: Vec::new(),
                };
                prepared.validate()?;
                let returned: u64 = prepared.outputs.iter().map(|(_, value)| value).sum();
                let fee = prepared.fee;
                (
                    PreparedPayload::AccountTransfer(prepared),
                    returned,
                    fee,
                    kept.map(|(asset, _)| asset),
                )
            }
            // Litecoin's and Peercoin's, whose signers pay one output.
            _ => {
                let own = crate::derivation::utxo_address::parse_utxo_address(chain, &sender)?
                    .script_pubkey();
                let inputs = spent.inputs.to_vec();
                let total = inputs
                    .iter()
                    .try_fold(0u64, |sum, input| sum.checked_add(input.utxo.value))
                    .ok_or_else(|| SpectraBridgeError::invalid("input total overflow"))?;
                let peercoin = matches!(original.prepared, PreparedPayload::Peercoin(_));
                let (fee, least) = if peercoin {
                    let utxos: Vec<_> = inputs.iter().map(|input| input.utxo.clone()).collect();
                    (
                        crate::send::peercoin::sole_output_fee(chain, &utxos, &own)?,
                        chain.peercoin_min_output_units()?,
                    )
                } else {
                    (
                        super::litecoin::sole_output_fee(chain, &inputs, &own)?,
                        crate::send::litecoin::litecoin_dust_threshold(chain, &own)?,
                    )
                };
                let amount = total
                    .checked_sub(fee)
                    .filter(|amount| *amount >= least)
                    .ok_or_else(crate::send::error::SendError::insufficient_funds)?;
                let prepared = PreparedAccountUtxoTransaction {
                    inputs,
                    amount,
                    fee,
                    recipient_script: own,
                };
                let prepared = if peercoin {
                    PreparedPayload::Peercoin(prepared)
                } else {
                    PreparedPayload::Litecoin(prepared)
                };
                (prepared, amount, fee, None)
            }
        };
        let units = |units: u64| {
            crate::amount::decimal::from_units(
                u128::from(units),
                u32::from(chain.native_decimals()),
            )
        };
        let request = crate::send::SendExecutionRequest {
            chain_id: chain,
            wallet_id: original.view.wallet_id.clone(),
            to_address: sender.clone(),
            amount_str: units(returned),
            contract_address: None,
            token_standard: None,
            token_decimals: None,
            fee_rate_svb: None,
            fee_sat: None,
            gas_budget: None,
            fee_amount: None,
            evm_overrides: None,
            memo: None,
            coins: Vec::new(),
            additional_payments: Vec::new(),
            fee_priority: None,
            expires_at: None,
            references: Vec::new(),
        };
        let symbol = super::send_records::send_asset_names(&self.app_state().await, chain, None).0;
        self.save_prepared_send(NewArtifact {
            sender,
            asset: chain.coin_symbol().into(),
            symbol,
            staking: None,
            operation: Some(WalletOperation::ReplaceTransaction {
                replaced: hash.to_ascii_lowercase(),
                cancel: true,
                asset,
            }),
            review: SendArtifactReview {
                total: Some(units(fee)),
                ..SendArtifactReview::default()
            },
            signing_payload_hex: String::new(),
            request,
            prepared,
        })
        .await
    }

    /// Refuse a replacement of the transaction `hash` that no node would
    /// take: one of a confirmed transaction, and, where nodes keep the first
    /// transaction they saw, one of a transaction an indexer lists. What an
    /// indexer says only decides whether the replacement is worth sending:
    /// the two spend the same coins whatever it answers.
    async fn refuse_unreplaceable(
        &self,
        chain: Chain,
        hash: &str,
    ) -> Result<(), SpectraBridgeError> {
        let listed = if chain.replaces_by_fee() {
            match self.fetch_utxo_tx_status(chain, hash.to_string()).await {
                Ok(status) => Some(status.confirmed),
                // Read again where it is no longer known, which some
                // indexers answer as an error.
                Err(error) => self.utxo_listing(chain, hash).await.map_err(|_| error)?,
            }
        } else {
            self.utxo_listing(chain, hash).await?
        };
        match listed {
            Some(true) => Err(SpectraBridgeError::failure(
                "The transaction is confirmed; there is nothing to replace",
            )),
            Some(false) if chain.utxo_replacement() == Some(UtxoReplacement::FirstSeen) => {
                Err(SpectraBridgeError::refused(
                    "%@ nodes keep the first transaction they see that spends a coin, and one still holds this send, so none would take its cancel. It can be cancelled once no node lists it.",
                    [chain.chain_display_name()],
                ))
            }
            _ => Ok(()),
        }
    }

    /// Refuse a replacement of `original` while a coin it spends that was
    /// confirmed when it was built is not, as after a reorganization. The
    /// coin's own transaction is then in the mempools too, and what nodes
    /// ask of the replacement follows from how each orders the two
    /// ([`replacement_minimum_fee`]). A child's parent, among `sends`, was
    /// unconfirmed from the start.
    async fn refuse_unconfirmed_again(
        &self,
        original: &StoredSend,
        sends: &[StoredSend],
    ) -> Result<(), SpectraBridgeError> {
        let chain = original.view.chain_id;
        let parent = unconfirmed_parent(original, sends);
        let spent = original
            .prepared
            .spent_coins()
            .ok_or_else(not_replaceable)?;
        let funding: BTreeSet<Txid> = spent
            .inputs
            .iter()
            .map(|input| input.utxo.txid)
            .filter(|txid| Some(*txid) != parent)
            .collect();
        let confirmed = futures::stream::iter(funding)
            .map(|txid| async move {
                let status = self.fetch_utxo_tx_status(chain, txid.to_string()).await?;
                Ok::<_, SpectraBridgeError>(status.confirmed)
            })
            .buffered(4)
            .try_all(|confirmed| async move { confirmed })
            .await?;
        if !confirmed {
            return Err(SpectraBridgeError::failure(
                "A coin this transaction spends is no longer confirmed, as after a chain reorganization. Wait until it confirms again, then replace the transaction.",
            ));
        }
        Ok(())
    }

    /// Whether an indexer of `chain` lists the transaction `hash`, and then
    /// whether in a block ([`crate::api::utxo::UtxoClient::fetch_listing`]).
    async fn utxo_listing(
        &self,
        chain: Chain,
        hash: &str,
    ) -> Result<Option<bool>, SpectraBridgeError> {
        let txid = hash
            .parse()
            .map_err(|_| SpectraBridgeError::invalid("Invalid txid"))?;
        let asked = [EndpointCapability::Verification];
        if chain.uses_utxo_client() {
            return Ok(self
                .utxo_client(chain, &asked)
                .await?
                .fetch_listing(txid)
                .await?);
        }
        let (api, endpoints) = self.fetch_endpoints(chain, &asked).await?;
        let txid = txid.to_string();
        Ok(match api {
            EndpointApi::Insight => InsightClient::new(endpoints).fetch_listing(&txid).await?,
            EndpointApi::KaspaRest => KaspaClient::new(endpoints).fetch_listing(&txid).await?,
            _ => return Err(crate::api::error::ApiError::NoEndpoint.into()),
        })
    }

    async fn bitcoin_child_pays_for_parent(
        &self,
        wallet_id: &str,
        txid: &str,
        vout: u32,
        fee_rate: &str,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let wallet = self.stored_wallet(wallet_id).await?;
        let chain = wallet.chain_id;
        if !chain.takes_utxo_send_options() || wallet.multisig_policy.is_some() {
            return Err(SpectraBridgeError::invalid(
                "Only a Bitcoin wallet's own account can speed up a transaction",
            ));
        }
        let txid: Txid = txid
            .trim()
            .parse()
            .map_err(|_| SpectraBridgeError::invalid("Invalid txid"))?;
        if self
            .frozen_outpoints(wallet_id, chain)
            .await?
            .contains(&(txid.to_string(), vout))
        {
            return Err(SpectraBridgeError::invalid(
                "The coin is frozen; thaw it to spend it",
            ));
        }
        let client = self.utxo_client(chain, &[EndpointCapability::Utxo]).await?;
        let parent = self
            .agreeing_utxo_client(chain)
            .await?
            .fetch_agreed_transaction(txid)
            .await?;
        let output = usize::try_from(vout)
            .ok()
            .and_then(|index| parent.output.get(index))
            .ok_or_else(|| SpectraBridgeError::invalid("The transaction has no such output"))?;
        let source = self
            .account_utxo_send_sources(wallet_id, chain)
            .await?
            .into_iter()
            .find(|source| source.script_pubkey == output.script_pubkey.as_bytes())
            .ok_or_else(|| SpectraBridgeError::invalid("The output does not pay this wallet"))?;
        // The parent's fee from what each input spends, read from its own
        // transaction; each confirmed, so parent and child are the whole
        // package that a miner weighs.
        let mut spent = 0u64;
        for input in &parent.input {
            let previous = &input.previous_output;
            if !self
                .fetch_utxo_tx_status(chain, previous.txid.to_string())
                .await?
                .confirmed
            {
                return Err(SpectraBridgeError::invalid(
                    "The transaction spends another unconfirmed one; speed that one up first",
                ));
            }
            let funding = client
                .fetch_verified_transaction(previous.txid.into())
                .await?;
            let value = usize::try_from(previous.vout)
                .ok()
                .and_then(|index| funding.output.get(index))
                .ok_or_else(|| SpectraBridgeError::failure("The transaction spends no output"))?
                .value
                .to_sat();
            spent = spent
                .checked_add(value)
                .ok_or_else(|| SpectraBridgeError::failure("input total overflow"))?;
        }
        self.pending_plain_output(chain, &source.address, txid, &parent, vout)
            .await?;
        let parent_fee = parent
            .output
            .iter()
            .try_fold(0u64, |sum, output| sum.checked_add(output.value.to_sat()))
            .and_then(|paid| spent.checked_sub(paid))
            .ok_or_else(|| {
                SpectraBridgeError::failure("The transaction pays more than it spends")
            })?;
        let parent_vsize = parent.vsize() as u64;
        let FeePolicy::Rate(rate) = self.account_fee_policy(chain, Some(fee_rate)).await? else {
            return Err(SpectraBridgeError::invalid("Invalid fee rate"));
        };
        if super::utxo::fee_for_vsize(&rate, parent_vsize)? <= parent_fee {
            return Err(SpectraBridgeError::invalid(
                "The transaction already pays this fee rate",
            ));
        }
        let policy = FeePolicy::Package {
            rate: rate.clone(),
            parent_vsize,
            parent_fee,
            floor: chain.min_fee_rate().unwrap_or(1),
        };
        let forced = vec![UtxoPreparedInput {
            utxo: UtxoInput {
                txid,
                vout,
                value: output.value.to_sat(),
                script_pubkey: source.script_pubkey.clone(),
            },
            source: source.clone(),
            height: None,
        }];
        let sender = wallet
            .address_on(chain)
            .ok_or_else(|| SpectraBridgeError::failure("Wallet has no address on this network"))?
            .to_string();
        let change_script = crate::send::account_utxo::source_script(chain, &sender)?;
        let candidates = self.account_inputs(chain, wallet_id).await?;
        let selection = select(
            forced,
            candidates,
            &[],
            &policy,
            &change_script,
            change_dust(chain, &change_script)?,
            None,
        )?;
        let prepared = PreparedAccountTransfer {
            inputs: selection.inputs,
            outputs: vec![(change_script, selection.change)],
            fee: selection.fee,
            protocol: AccountProtocol::Bitcoin,
            silent_payments: Vec::new(),
        };
        prepared.validate()?;
        let vsize = crate::send::bitcoin::estimate_vsize(
            prepared
                .inputs
                .iter()
                .map(|input| input.utxo.script_pubkey.as_slice()),
            [prepared.outputs[0].0.len()],
        )?;
        let units = |sats: u64| crate::amount::decimal::from_units(u128::from(sats), 8);
        let request = crate::send::SendExecutionRequest {
            chain_id: chain,
            wallet_id: wallet_id.to_string(),
            to_address: sender.clone(),
            amount_str: units(selection.change),
            contract_address: None,
            token_standard: None,
            token_decimals: None,
            fee_rate_svb: Some(rate),
            fee_sat: None,
            gas_budget: None,
            fee_amount: None,
            evm_overrides: None,
            memo: None,
            coins: Vec::new(),
            additional_payments: Vec::new(),
            fee_priority: None,
            expires_at: None,
            references: Vec::new(),
        };
        let symbol = super::send_records::send_asset_names(&self.app_state().await, chain, None).0;
        self.save_prepared_send(NewArtifact {
            sender,
            asset: chain.coin_symbol().into(),
            symbol,
            staking: None,
            operation: Some(WalletOperation::ChildPaysForParent {
                parent: txid.to_string(),
                vout,
                package_fee_rate: rate_of(parent_fee + prepared.fee, parent_vsize + vsize),
            }),
            review: SendArtifactReview {
                total: Some(units(prepared.fee)),
                ..SendArtifactReview::default()
            },
            signing_payload_hex: String::new(),
            request,
            prepared: PreparedPayload::AccountTransfer(prepared),
        })
        .await
    }

    /// An unconfirmed output of `parent`, the transaction `txid` as two
    /// servers serve it, its witnesses included
    /// ([`crate::api::utxo::UtxoClient::fetch_agreed_transaction`]), at
    /// `address`: its indexer still lists it as unspent, its Ordinals indexer
    /// as carrying nothing else, and it can carry nothing. The list alone
    /// does not say so, as the Ordinals indexer may not have read the
    /// transaction for assets yet. By ord's rules an output carries only what
    /// its transaction's inputs carried, what an inscription envelope in an
    /// input's witness creates there, and what a runestone mints or etches:
    /// so the parent has neither, and each input spends an output the indexer
    /// states plain in a block it has indexed.
    async fn pending_plain_output(
        &self,
        chain: Chain,
        address: &str,
        txid: Txid,
        parent: &bitcoin::Transaction,
        vout: u32,
    ) -> Result<(), SpectraBridgeError> {
        let listed = self
            .utxo_client(chain, &[EndpointCapability::Utxo])
            .await?
            .fetch_utxos(address)
            .await?
            .into_iter()
            .find(|utxo| utxo.txid.parse::<Txid>().ok() == Some(txid) && utxo.vout == vout)
            .ok_or_else(|| SpectraBridgeError::failure("The output is spent or not listed"))?;
        if listed.status.confirmed {
            return Err(SpectraBridgeError::invalid(
                "The transaction is confirmed already",
            ));
        }
        if creates_assets(parent) {
            return Err(SpectraBridgeError::invalid(
                "The transaction may create an inscription or move runes, so its unconfirmed output cannot be spent",
            ));
        }
        let ordinals = self.ordinals_client(chain).await?;
        if !ordinals
            .fetch_plain_outpoints(address)
            .await?
            .items
            .contains(&(txid, vout))
        {
            return Err(SpectraBridgeError::invalid(
                "The output carries an inscription or a rune, or the Ordinals indexer does not list it",
            ));
        }
        let indexed = ordinals.fetch_indexed_height().await?;
        let spent: Vec<(Txid, u32)> = parent
            .input
            .iter()
            .map(|input| {
                let output = input.previous_output;
                (output.txid.into(), output.vout)
            })
            .collect();
        let ordinals = &ordinals;
        let plain = futures::stream::iter(spent)
            .map(|(txid, vout)| ordinals.is_indexed_plain_output(txid, vout, indexed))
            .buffered(4)
            .try_all(|plain| async move { plain })
            .await?;
        if !plain {
            return Err(SpectraBridgeError::invalid(
                "The transaction spends a coin the Ordinals indexer does not list as plain, so its output may carry an inscription or a rune; try again later",
            ));
        }
        Ok(())
    }

    /// Before a replacement or a child is signed: the inputs the chain has
    /// not confirmed are still spendable by it. A replacement's are the
    /// inputs of the replaced transaction as the wallet signed it, while
    /// that is still unconfirmed (its fee
    /// against what it evicts is read again before, by
    /// [`Self::validate_replacement_state`]); a child's is its parent's
    /// output, still unconfirmed, unspent and plain. Every other input is
    /// confirmed and checked as any send's.
    pub(super) async fn pending_inputs(
        &self,
        stored: &StoredSend,
    ) -> Result<BTreeSet<(Txid, u32)>, SpectraBridgeError> {
        let chain = stored.view.chain_id;
        let PreparedPayload::AccountTransfer(prepared) = &stored.prepared else {
            return Ok(BTreeSet::new());
        };
        match &stored.view.operation {
            // Where no node may hold the replaced one, and on Kaspa, whose
            // indexer lists what the blocks alone leave unspent, its inputs
            // are listed unspent and checked as any send's.
            Some(WalletOperation::ReplaceTransaction { .. }) if !chain.replaces_by_fee() => {
                Ok(BTreeSet::new())
            }
            Some(WalletOperation::ReplaceTransaction { replaced, .. }) => {
                let txid: Txid = replaced
                    .parse()
                    .map_err(|_| SpectraBridgeError::invalid("Invalid txid"))?;
                self.refuse_unreplaceable(chain, replaced).await?;
                // The replaced send's own signed bytes: an indexer that no
                // longer knows it, as once it left the mempools, cannot
                // serve them.
                let original = self
                    .signed_sends(&stored.view.wallet_id, chain)
                    .await?
                    .into_iter()
                    .find(|send| {
                        send.view
                            .transaction_hash
                            .as_deref()
                            .and_then(|hash| hash.parse::<Txid>().ok())
                            == Some(txid)
                    })
                    .ok_or_else(not_replaceable)?;
                let spent: BTreeSet<(Txid, u32)> = signed_transaction(&original)?
                    .input
                    .iter()
                    .map(|input| {
                        (
                            input.previous_output.txid.into(),
                            input.previous_output.vout,
                        )
                    })
                    .collect();
                let ours: BTreeSet<(Txid, u32)> = prepared
                    .inputs
                    .iter()
                    .map(|input| (input.utxo.txid, input.utxo.vout))
                    .collect();
                if !spent.is_subset(&ours) {
                    return Err(SpectraBridgeError::failure(
                        "The replacement no longer spends every input of the transaction; build and review again",
                    ));
                }
                Ok(spent)
            }
            Some(WalletOperation::ChildPaysForParent { parent, vout, .. }) => {
                let input = &prepared.inputs[0];
                let txid: Txid = parent
                    .parse()
                    .map_err(|_| SpectraBridgeError::invalid("Invalid txid"))?;
                let parent = self
                    .agreeing_utxo_client(chain)
                    .await?
                    .fetch_agreed_transaction(txid)
                    .await?;
                self.pending_plain_output(chain, &input.source.address, txid, &parent, *vout)
                    .await?;
                let output = parent.output.get(*vout as usize).cloned().ok_or_else(|| {
                    SpectraBridgeError::failure("The transaction has no such output")
                })?;
                if output.value.to_sat() != input.utxo.value
                    || output.script_pubkey.as_bytes() != input.utxo.script_pubkey
                {
                    return Err(SpectraBridgeError::failure(
                        "Input changed or was spent; build and review again",
                    ));
                }
                Ok(BTreeSet::from([(txid, *vout)]))
            }
            _ => Ok(BTreeSet::new()),
        }
    }

    /// Before a replacement is signed and before its first broadcast: what
    /// it evicts, read again ([`Self::evicted_by_replacing`], which refuses
    /// a replacement that would evict more than nodes relay or a
    /// transaction a confirmed one spends), is still paid for by its fee.
    /// Once a node has taken the replacement, an indexer that has not yet
    /// dropped the replaced transaction may list more spending it than
    /// nodes held: a signed replacement the indexer already serves has
    /// replaced it, and passes. Where nodes keep the first transaction they
    /// saw, the replaced one is still listed by no indexer
    /// ([`Self::refuse_unreplaceable`]), or the replacement is; on Kaspa the
    /// replaced one is not accepted yet. Any other send passes.
    pub(super) async fn validate_replacement_state(
        &self,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let Some(WalletOperation::ReplaceTransaction { replaced, .. }) = &stored.view.operation
        else {
            return Ok(());
        };
        let chain = stored.view.chain_id;
        if !chain.replaces_by_fee() {
            let checked = self.refuse_unreplaceable(chain, replaced).await;
            if checked.is_err()
                && let Some(hash) = &stored.view.transaction_hash
                && matches!(self.utxo_listing(chain, hash).await, Ok(Some(_)))
            {
                return Ok(());
            }
            return checked;
        }
        let PreparedPayload::AccountTransfer(prepared) = &stored.prepared else {
            return Ok(());
        };
        let sends = self.signed_sends(&stored.view.wallet_id, chain).await?;
        let original = sends
            .iter()
            .find(|send| {
                send.view
                    .transaction_hash
                    .as_deref()
                    .is_some_and(|hash| hash.eq_ignore_ascii_case(replaced))
            })
            .ok_or_else(not_replaceable)?;
        let evicted = match self.evicted_by_replacing(original).await {
            Ok(evicted) => evicted,
            Err(error) => {
                if stored.submission.is_some() {
                    let txid: Txid = signed_transaction(stored)?.compute_txid().into();
                    let served = self
                        .utxo_client(chain, &[EndpointCapability::Utxo])
                        .await?
                        .fetch_verified_transaction(txid)
                        .await;
                    if served.is_ok() {
                        return Ok(());
                    }
                }
                return Err(error);
            }
        };
        if prepared.fee < replacement_minimum_fee(&evicted, signed_vsize(prepared)?) {
            return Err(SpectraBridgeError::invalid(
                "Network fee changed; build and review again",
            ));
        }
        Ok(())
    }

    /// What replacing `original`'s transaction evicts: it, every unconfirmed
    /// transaction two servers list spending it in turn, or the only one the
    /// network has, and every pending send of the wallet's own doing so,
    /// which an indexer may not list yet; each with its fee, its weight and
    /// which of the others it spends. The wallet's own are read from what it
    /// signed and the others from their own bytes ([`listed_from_bytes`]):
    /// the indexers' word is taken only for which transactions spend an
    /// output and whether one is confirmed, and no one server's raises the
    /// fee ([`crate::api::utxo::UtxoClient::fetch_descendants`]). Where the
    /// network has no indexer that lists spenders, only the wallet's own
    /// count: a replacement short of what another's ask is refused by the
    /// nodes. One that would evict more than nodes relay is refused, as is
    /// one of a transaction a confirmed one spends or whose own coins are
    /// unconfirmed again ([`Self::refuse_unconfirmed_again`]).
    async fn evicted_by_replacing(
        &self,
        original: &StoredSend,
    ) -> Result<Evicted, SpectraBridgeError> {
        let chain = original.view.chain_id;
        let PreparedPayload::AccountTransfer(replaced) = &original.prepared else {
            return Err(not_replaceable());
        };
        let signed = signed_transaction(original)?;
        let txid: Txid = signed.compute_txid().into();
        let client = self.agreeing_utxo_client(chain).await?;
        let listed = client
            .fetch_descendants(txid, signed.output.len(), MAX_REPLACEMENT_CANDIDATES - 1)
            .await?;
        if listed.iter().any(|descendant| descendant.confirmed) {
            return Err(SpectraBridgeError::failure(
                "The transaction is confirmed; there is nothing to replace",
            ));
        }
        let sends = self.signed_sends(&original.view.wallet_id, chain).await?;
        self.refuse_unconfirmed_again(original, &sends).await?;
        let mut walk: BTreeSet<Txid> = listed.iter().map(|descendant| descendant.txid).collect();
        walk.insert(txid);
        let mut descendants: BTreeMap<Txid, (u64, u64, BTreeSet<Txid>)> = BTreeMap::new();
        for (send, hash) in self.pending_spenders(&sends, walk.clone()).await? {
            let PreparedPayload::AccountTransfer(prepared) = &send.prepared else {
                continue;
            };
            let weight = signed_transaction(send)?.weight().to_wu();
            let spends = prepared
                .inputs
                .iter()
                .map(|input| input.utxo.txid)
                .collect();
            descendants.insert(hash, (prepared.fee, weight, spends));
        }
        let listed: Vec<_> = listed
            .into_iter()
            .filter(|descendant| !descendants.contains_key(&descendant.txid))
            .collect();
        if descendants.len() + listed.len() >= MAX_REPLACEMENT_CANDIDATES {
            return Err(SpectraBridgeError::refused(
                "Nodes refuse a replacement that evicts more than %@ transactions, counting those that spend the one replaced.",
                [MAX_REPLACEMENT_CANDIDATES],
            ));
        }
        walk.extend(descendants.keys());
        descendants.extend(listed_from_bytes(&client, &signed, &walk, listed).await?);
        let position: BTreeMap<Txid, usize> = std::iter::once(txid)
            .chain(descendants.keys().copied())
            .enumerate()
            .map(|(position, txid)| (txid, position))
            .collect();
        Ok(descendants.into_values().fold(
            Evicted::alone(replaced.fee, signed.weight().to_wu()).on(chain),
            |evicted, (fee, weight, spends)| {
                let spends: Vec<usize> = spends
                    .iter()
                    .filter_map(|txid| position.get(txid).copied())
                    .collect();
                evicted.with(fee, weight, &spends)
            },
        ))
    }

    /// The wallet's signed sends on `chain`.
    async fn signed_sends(
        &self,
        wallet_id: &str,
        chain: Chain,
    ) -> Result<Vec<StoredSend>, SpectraBridgeError> {
        let db = self.bound_database().await?;
        let wallet = wallet_id.to_string();
        tokio::task::spawn_blocking(move || {
            crate::wallet_db::signed_sends_for_wallet(&db, chain, &wallet)
        })
        .await
        .map_err(SpectraBridgeError::failure)?
        .map_err(Into::into)
    }

    /// The pending account transfers among `sends` that spend an output of
    /// a transaction in `from`, or of one another so found, each with its
    /// txid: what a replacement of `from` evicts of the wallet's own.
    async fn pending_spenders<'a>(
        &self,
        sends: &'a [StoredSend],
        from: BTreeSet<Txid>,
    ) -> Result<Vec<(&'a StoredSend, Txid)>, SpectraBridgeError> {
        let mut spends = Vec::new();
        let mut pending = Vec::new();
        for send in sends {
            let PreparedPayload::AccountTransfer(prepared) = &send.prepared else {
                continue;
            };
            let Some(txid) = send
                .view
                .transaction_hash
                .as_deref()
                .and_then(|hash| hash.parse::<Txid>().ok())
            else {
                continue;
            };
            if self
                .history_record(&send.view.id)
                .await?
                .is_none_or(|record| record.status != TransactionStatus::Pending)
            {
                continue;
            }
            spends.push((
                txid,
                prepared
                    .inputs
                    .iter()
                    .map(|input| input.utxo.txid)
                    .collect(),
            ));
            pending.push(send);
        }
        Ok(spending(&spends, from)
            .into_iter()
            .map(|index| (pending[index], spends[index].0))
            .collect())
    }

    /// Once a node has accepted `replacement`, a replacement of `replaced`:
    /// settle their conflict from what the store holds ([`Settlement::conflict`]),
    /// which marks the pending record of `replaced` failed, replaced by
    /// `replacement`, and each pending send of the wallet's spending its
    /// outputs, directly or through another, failed for that ancestor's
    /// replacement. A node's acceptance proves nothing final: the poll and a
    /// recheck correct it if `replaced` confirms instead.
    pub(super) async fn mark_replaced(
        &self,
        wallet_id: &str,
        chain: Chain,
        replaced: &str,
        replacement: String,
    ) -> Result<(), SpectraBridgeError> {
        let Some(txid) = [replaced, replacement.as_str()]
            .into_iter()
            .find_map(|hash| hash.parse::<Txid>().ok())
        else {
            return Ok(());
        };
        self.settle(
            chain,
            Settle::Conflict {
                wallet: wallet_id,
                txid,
                read: false,
            },
        )
        .await?;
        Ok(())
    }

    /// Settle the wallet's replaced sends on `chain` for the pending
    /// poll ([`Settlement::conflict`]): from what the store holds, after the poll
    /// has written what it read, and with a read of each replaced send of a
    /// conflict one of whose records the poll found due (`due`), the pending
    /// one being the poll's own to read. `None` reads nothing: after a
    /// history merge, which confirms none of a conflict's sends. What changed
    /// a conflict's outcome is returned, as the poll returns its own.
    pub(in crate::service) async fn settle_replacements(
        &self,
        chain: Chain,
        due: Option<&std::collections::HashSet<String>>,
    ) -> Result<Vec<TransactionStatusChange>, SpectraBridgeError> {
        self.settle(chain, due.map_or(Settle::Stored, Settle::Due))
            .await
    }

    /// An explicit recheck of `record` where it is one of a conflict of the
    /// wallet's sends, the replaced and their replacements: every
    /// send of the conflict not confirmed is read, and the conflict settled
    /// ([`Settlement::conflict`]). `None` for any other record. A failed read of
    /// `record` itself leaves everything as it was; a pending answer resumes
    /// its polling.
    pub(in crate::service) async fn recheck_replacement(
        &self,
        record: &TransactionRecord,
    ) -> Result<Option<TransactionStatusChange>, SpectraBridgeError> {
        let chain = record.chain_id;
        let (Some(wallet), Some(txid)) = (
            record.wallet_id.as_deref(),
            record
                .transaction_hash
                .as_deref()
                .and_then(|hash| hash.parse::<Txid>().ok()),
        ) else {
            return Ok(None);
        };
        if chain.utxo_replacement().is_none() {
            return Ok(None);
        }
        let records = self.chain_records(chain).await?;
        let sends = self.own_sends(wallet, chain).await?;
        let in_conflict = conflicts(&sends).iter().any(|group| {
            group.iter().any(|&index| sends[index].id == record.id)
                && group
                    .iter()
                    .filter(|&&index| {
                        record_of(find(&records, &sends[index].id), wallet, &sends[index]).is_some()
                    })
                    .count()
                    > 1
        });
        if !in_conflict {
            return Ok(None);
        }
        let changes = self
            .settle(
                chain,
                Settle::Conflict {
                    wallet,
                    txid,
                    read: true,
                },
            )
            .await?;
        let after = self
            .history_record(&record.id)
            .await?
            .ok_or_else(|| SpectraBridgeError::failure("Transaction not found."))?;
        if after.status == TransactionStatus::Pending {
            self.record_status_poll(
                record.id.clone(),
                crate::service::StatusPollOutcome::Pending,
            )
            .await;
        }
        Ok(Some(
            changes
                .into_iter()
                .find(|change| change.id == record.id)
                .unwrap_or_else(|| TransactionStatusChange {
                    id: record.id.clone(),
                    chain_id: chain,
                    transaction_hash: after.transaction_hash.clone(),
                    old_status: record.status,
                    new_status: after.status,
                    status_changed: record.status != after.status,
                    notify: false,
                }),
        ))
    }

    /// Settle the conflicts `scope` names ([`Settlement::conflict`]): the reads
    /// it asks first, then every conflict's records, and what the sends that
    /// lost one reserve ([`Settlement::lost`]), in one write against the
    /// store as it is then. A pass over the chain takes in every wallet with
    /// an unconfirmed send that reserves something, so what a confirmation
    /// written before a crash should have freed is freed by the next.
    async fn settle(
        &self,
        chain: Chain,
        scope: Settle<'_>,
    ) -> Result<Vec<TransactionStatusChange>, SpectraBridgeError> {
        if chain.utxo_replacement().is_none() {
            return Ok(Vec::new());
        }
        let records = self.chain_records(chain).await?;
        let database = self.bound_database().await?;
        let wallets: BTreeSet<String> = match &scope {
            Settle::Conflict { wallet, .. } => BTreeSet::from([wallet.to_string()]),
            Settle::Stored | Settle::Due(_) => {
                let database = database.clone();
                let mut wallets = unsettled_wallets(&records);
                wallets.extend(
                    tokio::task::spawn_blocking(move || {
                        crate::wallet_db::send_wallets_with_unconfirmed_reservations(
                            &database, chain,
                        )
                    })
                    .await??,
                );
                wallets
            }
        };
        let mut owners = Vec::new();
        for wallet in wallets {
            let sends = self.own_sends(&wallet, chain).await?;
            let mut groups = conflicts(&sends);
            if let Settle::Conflict { txid, .. } = &scope {
                groups.retain(|group| group.iter().any(|&index| sends[index].txid == *txid));
            }
            if !groups.is_empty() {
                owners.push(Owner {
                    wallet,
                    sends,
                    conflicts: groups,
                });
            }
        }
        let mut reads = BTreeMap::new();
        for owner in &owners {
            for group in &owner.conflicts {
                let records: Vec<(Txid, &TransactionRecord)> = group
                    .iter()
                    .filter_map(|&index| {
                        let send = &owner.sends[index];
                        Some((
                            send.txid,
                            record_of(find(&records, &send.id), &owner.wallet, send)?,
                        ))
                    })
                    .collect();
                for (txid, record) in &records {
                    let read = match &scope {
                        Settle::Stored => false,
                        Settle::Due(due) => {
                            record.status == TransactionStatus::Failed
                                && records.iter().any(|(_, other)| due.contains(&other.id))
                                && records
                                    .iter()
                                    .all(|(_, other)| other.status != TransactionStatus::Confirmed)
                        }
                        Settle::Conflict { read, .. } => {
                            *read && record.status != TransactionStatus::Confirmed
                        }
                    };
                    if !read {
                        continue;
                    }
                    let asked =
                        matches!(&scope, Settle::Conflict { txid: asked, .. } if asked == txid);
                    match self.agreed_utxo_status(chain, &txid.to_string()).await {
                        Ok(status) if status.txid.parse::<Txid>().ok() == Some(*txid) => {
                            reads.insert(*txid, status);
                        }
                        Ok(_) if asked => {
                            return Err(SpectraBridgeError::failure(
                                "Provider returned a different transaction hash.",
                            ));
                        }
                        Err(error) if asked => return Err(error),
                        _ => {}
                    }
                }
            }
        }
        if owners.is_empty() {
            return Ok(Vec::new());
        }
        let mut changes = tokio::task::spawn_blocking(move || {
            crate::wallet_db::history_update_chain_checked(&database, chain, |conn, rows| {
                let before: HashMap<String, TransactionStatus> = rows
                    .iter()
                    .map(|row| (row.id.clone(), row.status))
                    .collect();
                let mut settlement = Settlement {
                    rows: rows.into_iter().map(|row| (row.id.clone(), row)).collect(),
                    written: BTreeSet::new(),
                    reported: BTreeSet::new(),
                };
                for owner in &owners {
                    for group in &owner.conflicts {
                        settlement.conflict(owner, group, &reads);
                    }
                }
                for owner in &owners {
                    for group in &owner.conflicts {
                        let Some((winner, lost)) = settlement.lost(owner, group) else {
                            continue;
                        };
                        let winner = &owner.sends[winner];
                        let spent: Vec<String> = winner
                            .outpoints
                            .iter()
                            .map(|&(txid, index)| Reservation::Outpoint { txid, index }.key(chain))
                            .collect();
                        let lost: Vec<String> = lost
                            .iter()
                            .map(|&index| owner.sends[index].id.clone())
                            .collect();
                        crate::wallet_db::send_release_lost(conn, &winner.id, &spent, &lost)?;
                    }
                }
                let Settlement {
                    rows,
                    written,
                    reported,
                } = settlement;
                let changes = reported
                    .iter()
                    .filter_map(|id| {
                        let row = &rows[id];
                        (before[id] != row.status).then(|| TransactionStatusChange {
                            id: id.clone(),
                            chain_id: chain,
                            transaction_hash: row.transaction_hash.clone(),
                            old_status: before[id],
                            new_status: row.status,
                            status_changed: true,
                            notify: false,
                        })
                    })
                    .collect::<Vec<_>>();
                let writes = written.iter().map(|id| rows[id].clone()).collect();
                Ok::<_, SpectraBridgeError>((writes, changes))
            })
        })
        .await
        .map_err(SpectraBridgeError::failure)??;
        self.record_status_changes(&mut changes).await;
        Ok(changes)
    }

    /// The stored records on `chain`.
    async fn chain_records(
        &self,
        chain: Chain,
    ) -> Result<Vec<TransactionRecord>, SpectraBridgeError> {
        Ok(self
            .fetch_all_history_records()
            .await?
            .into_iter()
            .filter(|record| record.chain_id == chain)
            .collect())
    }

    /// The wallet's signed sends on `chain` that spend coins and carry a
    /// transaction id, of those this build can read.
    async fn own_sends(
        &self,
        wallet_id: &str,
        chain: Chain,
    ) -> Result<Vec<OwnSend>, SpectraBridgeError> {
        let db = self.bound_database().await?;
        let wallet = wallet_id.to_string();
        let sends = tokio::task::spawn_blocking(move || {
            crate::wallet_db::stated_signed_sends_for_wallet(&db, chain, &wallet)
        })
        .await??;
        Ok(sends.iter().filter_map(OwnSend::of).collect())
    }
}

/// Which conflicts of replaced sends a settlement weighs, and which of
/// their sends it reads from the network first.
enum Settle<'a> {
    /// Every conflict on the chain, from the store alone.
    Stored,
    /// Every conflict, reading the failed sends of each, none of whose
    /// sends is confirmed, that has a record among these, the ids the
    /// pending poll found due.
    Due(&'a std::collections::HashSet<String>),
    /// The one conflict of `wallet` holding `txid`, reading each of its
    /// sends not confirmed where `read` asks; a failed read of `txid`
    /// fails the settlement.
    Conflict {
        wallet: &'a str,
        txid: Txid,
        read: bool,
    },
}

/// One of a wallet's signed sends of coins, as a settlement weighs it.
#[derive(Debug, Clone)]
struct OwnSend {
    /// Its stored send's id, which is its history record's.
    id: String,
    txid: Txid,
    /// The transactions whose outputs its inputs spend.
    parents: BTreeSet<Txid>,
    /// Those outputs.
    outpoints: Vec<(Txid, u32)>,
    /// The transaction it replaces, where it is a replacement.
    replaces: Option<Txid>,
    /// Whether a node accepted it.
    accepted: bool,
}

impl OwnSend {
    fn of(send: &StoredSend) -> Option<Self> {
        let spent = send.prepared.spent_coins()?;
        let replaces = match &send.view.operation {
            Some(WalletOperation::ReplaceTransaction { replaced, .. }) => {
                Some(replaced.parse().ok()?)
            }
            _ => None,
        };
        Some(Self {
            id: send.view.id.clone(),
            txid: send.view.transaction_hash.as_deref()?.parse().ok()?,
            parents: spent.inputs.iter().map(|input| input.utxo.txid).collect(),
            outpoints: spent
                .inputs
                .iter()
                .map(|input| (input.utxo.txid, input.utxo.vout))
                .collect(),
            replaces,
            accepted: send
                .view
                .attempts
                .iter()
                .any(|attempt| attempt.outcome == SubmissionOutcome::Accepted),
        })
    }
}

/// A wallet's sends and the conflicts among them a settlement weighs.
struct Owner {
    wallet: String,
    sends: Vec<OwnSend>,
    conflicts: Vec<Vec<usize>>,
}

/// The wallet's sends that spend the same coins, by position in `sends`:
/// a send another replaces, with each replacement of it and of those in
/// turn. Each spends every input of the first, so at most one of them can
/// confirm.
fn conflicts(sends: &[OwnSend]) -> Vec<Vec<usize>> {
    let at: BTreeMap<Txid, usize> = sends
        .iter()
        .enumerate()
        .map(|(index, send)| (send.txid, index))
        .collect();
    let first = |mut index: usize| {
        for _ in 0..sends.len() {
            match sends[index].replaces.and_then(|txid| at.get(&txid)) {
                Some(&replaced) => index = replaced,
                None => break,
            }
        }
        index
    };
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for index in 0..sends.len() {
        groups.entry(first(index)).or_default().push(index);
    }
    groups
        .into_values()
        .filter(|group| group.len() > 1)
        .collect()
}

/// `record`, the record of `send`'s id, where it is of `wallet` and names
/// `send`'s transaction.
fn record_of<'r>(
    record: Option<&'r TransactionRecord>,
    wallet: &str,
    send: &OwnSend,
) -> Option<&'r TransactionRecord> {
    record.filter(|record| {
        record.wallet_id.as_deref() == Some(wallet)
            && record
                .transaction_hash
                .as_deref()
                .and_then(|hash| hash.parse::<Txid>().ok())
                == Some(send.txid)
    })
}

/// The record of `id` among `records`.
fn find<'r>(records: &'r [TransactionRecord], id: &str) -> Option<&'r TransactionRecord> {
    records.iter().find(|record| record.id == id)
}

/// The wallets on a chain with a pending record, or with a record failed for
/// a replacement that no confirmed record of theirs settles (or not failed
/// though it names one): those whose replaced sends may need settling.
fn unsettled_wallets(records: &[TransactionRecord]) -> BTreeSet<String> {
    let confirmed: BTreeSet<(Option<&str>, Txid)> = records
        .iter()
        .filter(|record| record.status == TransactionStatus::Confirmed)
        .filter_map(|record| {
            let txid = record.transaction_hash.as_deref()?.parse().ok()?;
            Some((record.wallet_id.as_deref(), txid))
        })
        .collect();
    records
        .iter()
        .filter(|record| {
            let pending = record.status == TransactionStatus::Pending;
            let settled_by = match &record.failure_reason {
                Some(
                    TransactionFailure::Replaced { transaction_hash }
                    | TransactionFailure::AncestorReplaced { transaction_hash },
                ) => Some(
                    record.status == TransactionStatus::Failed
                        && transaction_hash.parse::<Txid>().is_ok_and(|txid| {
                            confirmed.contains(&(record.wallet_id.as_deref(), txid))
                        }),
                ),
                _ => None,
            };
            pending || settled_by == Some(false)
        })
        .filter_map(|record| record.wallet_id.clone())
        .collect()
}

/// The records of one chain a settlement reads and writes, in one write of
/// the store: which it wrote, and which of those a front end reports.
struct Settlement {
    rows: HashMap<String, TransactionRecord>,
    written: BTreeSet<String>,
    reported: BTreeSet<String>,
}

impl Settlement {
    /// The record of `send`, of `wallet`.
    fn record(&self, wallet: &str, send: &OwnSend) -> Option<&TransactionRecord> {
        record_of(self.rows.get(&send.id), wallet, send)
    }

    fn set(
        &mut self,
        id: &str,
        status: TransactionStatus,
        failure: Option<TransactionFailure>,
        report: bool,
    ) {
        let Some(row) = self.rows.get_mut(id) else {
            return;
        };
        if row.status != status || row.failure_reason != failure {
            row.status = status;
            row.failure_reason = failure;
            self.written.insert(id.to_string());
            if report {
                self.reported.insert(id.to_string());
            }
        }
    }

    /// The one send of `owner`'s conflict `group` whose record is confirmed,
    /// and those that can no longer confirm for it: every other one of the
    /// conflict, broadcast or only signed, and each send spending an output
    /// of one of those, directly or through another. `None` while none is
    /// confirmed, when each may still confirm and keeps its coins, and where
    /// the records contradict each other.
    fn lost(&self, owner: &Owner, group: &[usize]) -> Option<(usize, BTreeSet<usize>)> {
        let sends = &owner.sends;
        let confirmed = |index: usize| {
            self.record(&owner.wallet, &sends[index])
                .is_some_and(|record| record.status == TransactionStatus::Confirmed)
        };
        let winner = group.iter().copied().find(|&index| confirmed(index))?;
        let mut lost: BTreeSet<usize> = group
            .iter()
            .copied()
            .filter(|&index| index != winner)
            .collect();
        let spends: Vec<(Txid, BTreeSet<Txid>)> = sends
            .iter()
            .map(|send| (send.txid, send.parents.clone()))
            .collect();
        let from = lost.iter().map(|&index| sends[index].txid).collect();
        lost.extend(spending(&spends, from));
        (!lost.iter().any(|&index| confirmed(index))).then_some((winner, lost))
    }

    /// Settle one conflict of `owner`'s sends, `group`, reading `reads`
    /// beside the records: a replacement a node accepted is not final, as
    /// the send it replaces may confirm instead, and exactly one of them can.
    ///
    /// - One confirmed, by its record or a read: it is confirmed, every
    ///   other one failed, replaced by it, and so is each send of the
    ///   wallet's spending an output of another, directly or through
    ///   another, unless it is confirmed. A send spending the confirmed
    ///   one's outputs that a replacement had evicted is pending again.
    ///   These are reported.
    /// - None confirmed: each send a node-accepted replacement replaced
    ///   reads failed, replaced by it, and each pending send spending its
    ///   outputs failed for that ancestor's replacement, as when the
    ///   replacement was accepted: one send of the conflict counts as sent.
    ///   It replaced the send it names and, where no node accepted that one,
    ///   the send that one names in turn.
    ///   The poll goes on reading the failed ones while one is pending.
    /// - More than one confirmed, which the chain cannot hold: nothing
    ///   changes.
    fn conflict(&mut self, owner: &Owner, group: &[usize], reads: &BTreeMap<Txid, UtxoTxStatus>) {
        let sends = &owner.sends;
        let wallet = owner.wallet.as_str();
        let members: Vec<usize> = group
            .iter()
            .copied()
            .filter(|&index| self.record(wallet, &sends[index]).is_some())
            .collect();
        if members.len() < 2 {
            return;
        }
        let hash_of = |settlement: &Self, index: usize| {
            settlement.rows[&sends[index].id]
                .transaction_hash
                .clone()
                .unwrap_or_else(|| sends[index].txid.to_string())
        };
        let spends: Vec<(Txid, BTreeSet<Txid>)> = sends
            .iter()
            .map(|send| (send.txid, send.parents.clone()))
            .collect();
        let confirmed: Vec<usize> = members
            .iter()
            .copied()
            .filter(|&index| {
                self.rows[&sends[index].id].status == TransactionStatus::Confirmed
                    || reads
                        .get(&sends[index].txid)
                        .is_some_and(|status| status.confirmed)
            })
            .collect();
        match confirmed.as_slice() {
            [winner] => {
                let winner = *winner;
                let hash = hash_of(self, winner);
                if let Some(read) = reads.get(&sends[winner].txid).filter(|read| read.confirmed)
                    && let Some(row) = self.rows.get_mut(&sends[winner].id)
                {
                    let block = read
                        .block_height
                        .and_then(|height| i64::try_from(height).ok())
                        .or(row.receipt_block_number);
                    let count = read
                        .confirmations
                        .and_then(|count| i64::try_from(count).ok())
                        .or(row.confirmation_count);
                    if (row.receipt_block_number, row.confirmation_count) != (block, count) {
                        row.receipt_block_number = block;
                        row.confirmation_count = count;
                        self.written.insert(row.id.clone());
                    }
                }
                self.set(&sends[winner].id, TransactionStatus::Confirmed, None, true);
                let losers: BTreeSet<Txid> = members
                    .iter()
                    .filter(|&&index| index != winner)
                    .map(|&index| sends[index].txid)
                    .collect();
                for &index in members.iter().filter(|&&index| index != winner) {
                    let failure = TransactionFailure::Replaced {
                        transaction_hash: hash.clone(),
                    };
                    self.set(
                        &sends[index].id,
                        TransactionStatus::Failed,
                        Some(failure),
                        true,
                    );
                }
                let lost: BTreeSet<usize> = spending(&spends, losers).into_iter().collect();
                for &index in &lost {
                    if self
                        .record(wallet, &sends[index])
                        .is_some_and(|record| record.status != TransactionStatus::Confirmed)
                    {
                        let failure = TransactionFailure::AncestorReplaced {
                            transaction_hash: hash.clone(),
                        };
                        self.set(
                            &sends[index].id,
                            TransactionStatus::Failed,
                            Some(failure),
                            true,
                        );
                    }
                }
                for index in spending(&spends, BTreeSet::from([sends[winner].txid])) {
                    if !lost.contains(&index)
                        && self.record(wallet, &sends[index]).is_some_and(|record| {
                            record.status == TransactionStatus::Failed
                                && matches!(
                                    record.failure_reason,
                                    Some(TransactionFailure::AncestorReplaced { .. })
                                )
                        })
                    {
                        self.set(&sends[index].id, TransactionStatus::Pending, None, true);
                    }
                }
            }
            [] => {
                for &replacement in &members {
                    if !sends[replacement].accepted {
                        continue;
                    }
                    let mut replaced = Vec::new();
                    let mut last = replacement;
                    for _ in group {
                        let Some(next) = sends[last].replaces.and_then(|txid| {
                            group
                                .iter()
                                .copied()
                                .find(|&index| sends[index].txid == txid)
                        }) else {
                            break;
                        };
                        replaced.push(next);
                        last = next;
                        if sends[next].accepted {
                            break;
                        }
                    }
                    let hash = hash_of(self, replacement);
                    for &index in &replaced {
                        if self
                            .record(wallet, &sends[index])
                            .is_some_and(|record| record.status == TransactionStatus::Pending)
                        {
                            let failure = TransactionFailure::Replaced {
                                transaction_hash: hash.clone(),
                            };
                            self.set(
                                &sends[index].id,
                                TransactionStatus::Failed,
                                Some(failure),
                                false,
                            );
                        }
                    }
                    let evicted = replaced.iter().map(|&index| sends[index].txid).collect();
                    for index in spending(&spends, evicted) {
                        if self
                            .record(wallet, &sends[index])
                            .is_some_and(|record| record.status == TransactionStatus::Pending)
                        {
                            let failure = TransactionFailure::AncestorReplaced {
                                transaction_hash: hash.clone(),
                            };
                            self.set(
                                &sends[index].id,
                                TransactionStatus::Failed,
                                Some(failure),
                                false,
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// The fee, weight and spends of each of `listed`, transactions an indexer
/// lists spending `replaced` or one another (`walk` is their ids and the
/// replaced one's), read from bytes that hash to its id: its weight is its
/// bytes', what it spends among `walk` its inputs', and its fee what those
/// inputs spend, each read from the transaction paying it, less what it
/// pays. A transaction that does not spend what the indexer lists it
/// spending is refused, as are more transactions to read than
/// [`MAX_WEIGHED_TRANSACTIONS`]. Whether one is confirmed, and which spend
/// an output, stay the indexer's word.
async fn listed_from_bytes(
    client: &crate::api::utxo::UtxoClient,
    replaced: &bitcoin::Transaction,
    walk: &BTreeSet<Txid>,
    listed: Vec<crate::api::utxo::Descendant>,
) -> Result<BTreeMap<Txid, (u64, u64, BTreeSet<Txid>)>, SpectraBridgeError> {
    let mut known: BTreeMap<Txid, bitcoin::Transaction> =
        BTreeMap::from([(replaced.compute_txid().into(), replaced.clone())]);
    let mut reads: BTreeSet<Txid> = listed.iter().map(|descendant| descendant.txid).collect();
    for descendant in &listed {
        let tx = client.fetch_verified_transaction(descendant.txid).await?;
        reads.extend(
            tx.input
                .iter()
                .map(|input| Txid::from(input.previous_output.txid)),
        );
        reads.remove(&replaced.compute_txid().into());
        if reads.len() > MAX_WEIGHED_TRANSACTIONS {
            return Err(SpectraBridgeError::refused(
                "The transactions spending the one replaced spend too many others to weigh: more than %@.",
                [MAX_WEIGHED_TRANSACTIONS],
            ));
        }
        known.insert(descendant.txid, tx);
    }
    let mut found = BTreeMap::new();
    for descendant in listed {
        let tx = known[&descendant.txid].clone();
        let parents: BTreeSet<Txid> = tx
            .input
            .iter()
            .map(|input| input.previous_output.txid.into())
            .collect();
        if !descendant.spends.is_subset(&parents) {
            return Err(SpectraBridgeError::failure(
                "The indexer lists a transaction spending the one replaced that does not spend it",
            ));
        }
        let mut spent = 0u64;
        for input in &tx.input {
            let parent: Txid = input.previous_output.txid.into();
            let funding = match known.entry(parent) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(client.fetch_verified_transaction(parent).await?)
                }
            };
            let value = usize::try_from(input.previous_output.vout)
                .ok()
                .and_then(|index| funding.output.get(index))
                .ok_or_else(|| SpectraBridgeError::failure("The transaction spends no output"))?
                .value
                .to_sat();
            spent = spent
                .checked_add(value)
                .ok_or_else(|| SpectraBridgeError::failure("input total overflow"))?;
        }
        let fee = tx
            .output
            .iter()
            .try_fold(0u64, |sum, output| sum.checked_add(output.value.to_sat()))
            .and_then(|paid| spent.checked_sub(paid))
            .ok_or_else(|| {
                SpectraBridgeError::failure("The transaction pays more than it spends")
            })?;
        let spends = parents.intersection(walk).copied().collect();
        found.insert(descendant.txid, (fee, tx.weight().to_wu(), spends));
    }
    Ok(found)
}

/// A signed artifact's transaction, from its bytes.
fn signed_transaction(stored: &StoredSend) -> Result<bitcoin::Transaction, SpectraBridgeError> {
    let raw = hex::decode(
        stored
            .submission
            .as_ref()
            .ok_or_else(|| SpectraBridgeError::failure("Missing signed transaction"))?
            .payload
            .raw_hex()?,
    )?;
    bitcoin::consensus::deserialize(&raw)
        .map_err(|_| SpectraBridgeError::failure("The signed transaction does not decode"))
}
