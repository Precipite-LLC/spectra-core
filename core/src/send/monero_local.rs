//! Device-local Monero scanning and CLSAG/Bulletproof+ signing.
//! Only public daemon requests cross the transport; keys and scan results stay local.

use crate::api::error::ApiError;
use crate::api::monero_daemon_rpc::{self as rpc, BlockState, Daemon, DecoySource};
use crate::derivation::monero::ViewKeys;
use crate::send::error::SendError;
use crate::send::monero_proof as proof;
use monero_wallet::{
    OutputWithDecoys, Scanner, ViewPair, WalletOutput,
    address::{MoneroAddress, SubaddressIndex},
    ed25519::{Point, Scalar},
    interface::prelude::*,
    ringct::RctType,
    send::{Change, SignableTransaction},
    transaction::{Input, Timelock},
};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// wallet2's default subaddress lookahead (`--subaddress-lookahead 50:200`):
/// how many accounts past the highest one used, and addresses past each
/// account's highest used, a scan watches.
pub(crate) const LOOKAHEAD_ACCOUNTS: u32 = 50;
pub(crate) const LOOKAHEAD_ADDRESSES: u32 = 200;

#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub(crate) struct LocalOutput {
    pub encoded: String,
    /// The transaction key that derived it, its torsion cleared, in hex:
    /// what the wallet that holds the spend key finds its key image with,
    /// and what a reserve proof shows of it.
    pub tx_key: String,
    /// `None` for a wallet scanned without its spend key, which cannot
    /// know it.
    pub key_image: Option<String>,
    pub received_height: u64,
    pub spent: bool,
}
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub(crate) struct LocalTransfer {
    pub txid: String,
    pub timestamp: u64,
    pub amount_piconeros: u64,
    pub fee_piconeros: u64,
    pub is_incoming: bool,
    pub block_height: u64,
}
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub(crate) struct LocalWallet {
    pub wallet_id: String,
    #[zeroize(skip)]
    pub chain_id: crate::registry::Chain,
    pub sender: String,
    pub restore_height: u64,
    pub next_height: u64,
    pub timestamps: Vec<u64>,
    pub last_hash: Option<[u8; 32]>,
    pub target_height: u64,
    pub outputs: Vec<LocalOutput>,
    pub transfers: Vec<LocalTransfer>,
    /// Each account's highest address index an output arrived at, its
    /// primary address being 0: what the scan's lookahead is counted from,
    /// so the subaddresses it watches survive a restart.
    #[zeroize(skip)]
    #[serde(default)]
    pub used_subaddresses: std::collections::BTreeMap<u32, u32>,
    /// The transfers the daemon's pool held for the wallet at the last
    /// sync that reached the tip, each with block height 0 and the time it
    /// was first seen: credits to the wallet's subaddresses, and spends of
    /// its outputs where it knows their key images.
    #[serde(default)]
    pub pool: Vec<LocalTransfer>,
    /// The key images of outputs in use before a block says they are
    /// spent, which the wallet counts and spends no more: those the pool's
    /// transactions spend, as the last sync that reached the tip found
    /// them, and those of the sends this device signed, which the service
    /// adds when it loads the wallet and after each scan.
    #[serde(default)]
    pub in_use: Vec<String>,
    /// The key images a view-only wallet imported, by the key of the
    /// output each belongs to: what its scan gives each output it finds,
    /// so it sees them spent.
    #[zeroize(skip)]
    #[serde(default)]
    pub imported_key_images: std::collections::BTreeMap<String, String>,
}
/// The subaddresses a scan watches: each account's addresses below the
/// bound it maps to.
type Window = std::collections::BTreeMap<u32, u32>;

impl LocalWallet {
    pub fn unlocked(&self) -> Result<Vec<WalletOutput>, SendError> {
        let mut timestamps = self.timestamps.clone();
        timestamps.sort_unstable();
        let chain_time = timestamps.get(timestamps.len() / 2).copied().unwrap_or(0);
        self.outputs
            .iter()
            .filter(|o| {
                !o.spent
                    && o.received_height.saturating_add(10) <= self.next_height
                    && !o
                        .key_image
                        .as_ref()
                        .is_some_and(|image| self.in_use.contains(image))
            })
            .map(|o| {
                WalletOutput::read(
                    &mut hex::decode(&o.encoded)
                        .map_err(SendError::invalid)?
                        .as_slice(),
                )
                .map_err(SendError::invalid)
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|outputs| {
                outputs
                    .into_iter()
                    .filter(|o| match o.additional_timelock() {
                        Timelock::None => true,
                        Timelock::Block(height) => (height as u64) < self.next_height,
                        Timelock::Time(time) => time <= chain_time,
                    })
                    .collect()
            })
            .map_err(SendError::invalid)
    }

    pub fn balance(&self) -> Result<u64, SendError> {
        self.unlocked()?.iter().try_fold(0u64, |sum, o| {
            sum.checked_add(o.commitment().amount)
                .ok_or_else(|| SendError::invalid("Monero balance overflow"))
        })
    }

    /// Start the scan over from the restore height. Imported key images
    /// stay.
    pub(crate) fn reset(&mut self) {
        self.outputs.clear();
        self.transfers.clear();
        self.timestamps.clear();
        self.used_subaddresses.clear();
        self.pool.clear();
        self.in_use.clear();
        self.next_height = self.restore_height;
        self.last_hash = None;
    }

    /// wallet2's lookahead past what was used: `LOOKAHEAD_ACCOUNTS`
    /// accounts past the highest used, and in each `LOOKAHEAD_ADDRESSES`
    /// addresses past its highest used — in account 0 past `handed_out`
    /// too, the receive index the wallet last gave out.
    fn window(&self, handed_out: u32) -> Window {
        let past = |used: Option<u32>| used.map_or(0, |used| used.saturating_add(1));
        let accounts = past(self.used_subaddresses.keys().next_back().copied())
            .saturating_add(LOOKAHEAD_ACCOUNTS);
        (0..accounts)
            .map(|account| {
                let mut bound = past(self.used_subaddresses.get(&account).copied());
                if account == 0 {
                    bound = bound.max(handed_out);
                }
                (account, bound.saturating_add(LOOKAHEAD_ADDRESSES))
            })
            .collect()
    }
}

/// Register on `scanner` the subaddresses `to` holds and `from` does not.
fn register(scanner: &mut Scanner, from: &Window, to: &Window) {
    for (&account, &bound) in to {
        for address in from.get(&account).copied().unwrap_or(0)..bound {
            if let Some(index) = SubaddressIndex::new(account, address) {
                scanner.register_subaddress(index);
            }
        }
    }
}

pub(crate) fn keys(private: &str) -> Result<(Zeroizing<Scalar>, ViewPair), SendError> {
    let raw = Zeroizing::new(hex::decode(private)?);
    if raw.len() != 64 {
        return Err(SendError::Invalid(
            "Monero signing identity must contain spend and view keys".into(),
        ));
    }
    let spend = Scalar::read(&mut &raw[..32]).map_err(SendError::invalid)?;
    let view = Scalar::read(&mut &raw[32..]).map_err(SendError::invalid)?;
    let spend_point = curve25519_dalek::constants::ED25519_BASEPOINT_TABLE * &spend.into();
    Ok((
        Zeroizing::new(spend),
        ViewPair::new(Point::from(spend_point), Zeroizing::new(view))
            .map_err(SendError::invalid)?,
    ))
}

/// What a scan reads with: the wallet's view keys, and its spend key when
/// the wallet holds one. Without it no output's key image is known, so
/// neither is what the wallet spent.
pub(crate) struct ScanKeys {
    pub view: ViewKeys,
    pub spend: Option<Zeroizing<Scalar>>,
}

impl ScanKeys {
    /// A signing wallet's, from its spend and view keys in hex.
    pub(crate) fn signing(chain: crate::registry::Chain, private: &str) -> Result<Self, SendError> {
        let (spend, _) = keys(private)?;
        Ok(Self {
            view: ViewKeys::from_private(chain, private)?,
            spend: Some(spend),
        })
    }
}

/// How many blocks a scan reads at once.
const SCAN_BATCH: u64 = 500;

/// What `ask` gets from the first of the daemons at `endpoints` that gives
/// it. One that cannot be read, or whose answer the others contradict, gives
/// way to the next; an error of the wallet's own ends it.
pub(crate) async fn first_daemon<T, F, Fut>(endpoints: &[String], ask: F) -> Result<T, SendError>
where
    F: Fn(Daemon) -> Fut,
    Fut: std::future::Future<Output = Result<T, SendError>>,
{
    let mut failure = ApiError::NoEndpoint;
    for endpoint in endpoints {
        let answer = match rpc::daemon(endpoint).await {
            Ok(daemon) => ask(daemon).await,
            Err(error) => Err(error.into()),
        };
        match answer {
            Err(SendError::Api(error)) => failure = error,
            answer => return answer,
        }
    }
    Err(failure.into())
}

/// Scan a bounded batch and account for spent outputs locally, never
/// querying key images. Every subaddress in wallet2's lookahead is watched;
/// a block whose outputs widen it is scanned again under the wider window.
///
/// The blocks come from one of the daemons at `endpoints`, and what they
/// hold is kept only where two servers, or the only one there is, state the
/// block the batch ends at: its hash commits to every block before it. Two
/// have to state another block where the wallet's last one was before its
/// scan starts over. An error leaves `wallet` as the last agreed batch did.
pub(crate) async fn scan(
    wallet: &mut LocalWallet,
    endpoints: &[String],
    keys: &ScanKeys,
    handed_out: u32,
) -> Result<(), SendError> {
    let mut from = wallet.clone();
    // A wallet that holds its spend key now scans again what it scanned
    // without it: no output found then has a key image, so no spend of one
    // was seen.
    if keys.spend.is_some() && from.outputs.iter().any(|o| o.key_image.is_none()) {
        from.reset();
    }
    let height = rpc::agreed_height(endpoints, from.next_height.saturating_add(SCAN_BATCH)).await?;
    // Where two daemons hold less than the wallet has scanned, they have not
    // caught up with those that agreed on it.
    if from.last_hash.is_some() && from.next_height <= height {
        let held = rpc::agreed_block(endpoints, from.next_height - 1).await?;
        if Some(held.hash) != from.last_hash {
            from.reset();
        }
    }
    if from.last_hash.is_none() && from.next_height > height {
        return Err(SendError::Invalid(
            "Monero restore height is ahead of the chain".into(),
        ));
    }
    from.target_height = height.max(from.next_height);
    let end = from
        .next_height
        .saturating_add(SCAN_BATCH)
        .min(from.target_height);
    let to = if end > from.next_height {
        Some((end, rpc::agreed_block(endpoints, end - 1).await?))
    } else {
        None
    };
    *wallet = first_daemon(endpoints, |daemon| {
        let mut scanned = from.clone();
        async move {
            if let Some((end, state)) = to {
                scan_blocks(&mut scanned, &daemon, keys, handed_out, end, state).await?;
            }
            if scanned.next_height >= scanned.target_height {
                scan_pool(&mut scanned, &daemon, keys, handed_out).await?;
            } else {
                scanned.pool.clear();
                scanned.in_use.clear();
            }
            Ok(scanned)
        }
    })
    .await?;
    Ok(())
}

/// The key images of the outputs `inputs` spend, in hex and their order.
pub(crate) fn key_images(inputs: &[Input]) -> impl Iterator<Item = String> {
    inputs.iter().filter_map(|input| match input {
        Input::ToKey { key_image, .. } => Some(hex::encode(key_image.to_bytes())),
        Input::Gen(_) => None,
    })
}

/// What `tx` spends of the wallet's unspent outputs: their sum, and their
/// key images.
fn debit(
    wallet: &LocalWallet,
    tx: &monero_wallet::transaction::Transaction<monero_wallet::transaction::Pruned>,
) -> Result<(u64, Vec<String>), SendError> {
    let mut debit = 0_u64;
    let mut images = Vec::new();
    for image in key_images(&tx.prefix().inputs) {
        if let Some(output) = wallet
            .outputs
            .iter()
            .find(|o| o.key_image.as_deref() == Some(image.as_str()) && !o.spent)
        {
            let output = WalletOutput::read(&mut hex::decode(&output.encoded)?.as_slice())
                .map_err(SendError::invalid)?;
            debit = debit
                .checked_add(output.commitment().amount)
                .ok_or_else(|| SendError::Invalid("Monero debit overflow".into()))?;
            images.push(image);
        }
    }
    Ok((debit, images))
}

fn fee_of(tx: &monero_wallet::transaction::Transaction<monero_wallet::transaction::Pruned>) -> u64 {
    match tx {
        monero_wallet::transaction::Transaction::V2 {
            proofs: Some(proofs),
            ..
        } => proofs.base.fee,
        _ => 0,
    }
}

/// A transaction's transfer for the wallet: what it received less what it
/// spent, or what left it net of its change and the fee.
fn transfer(
    txid: String,
    timestamp: u64,
    block_height: u64,
    credit: u64,
    debit: u64,
    fee: u64,
) -> Result<LocalTransfer, SendError> {
    Ok(LocalTransfer {
        txid,
        timestamp,
        block_height,
        is_incoming: credit >= debit,
        amount_piconeros: if credit >= debit {
            credit - debit
        } else {
            debit
                .checked_sub(credit)
                .and_then(|n| n.checked_sub(fee))
                .ok_or_else(|| SendError::Invalid("Invalid Monero net amount".into()))?
        },
        fee_piconeros: if debit > 0 { fee } else { 0 },
    })
}

/// Read the daemon's pool for what it pays the wallet and spends of it.
/// Its transactions are scanned as one block on top of the chain, which
/// gives them no output indexes: what they pay is shown, not spent.
async fn scan_pool(
    wallet: &mut LocalWallet,
    daemon: &Daemon,
    keys: &ScanKeys,
    handed_out: u32,
) -> Result<(), SendError> {
    use monero_wallet::block::{Block, BlockHeader};
    use monero_wallet::transaction::{Transaction, TransactionPrefix};
    let pool = rpc::pool_transactions(daemon).await?;
    let mut credits = std::collections::BTreeMap::<[u8; 32], u64>::new();
    if !pool.is_empty() {
        let miner = Transaction::V2 {
            prefix: TransactionPrefix {
                additional_timelock: Timelock::None,
                inputs: vec![Input::Gen(wallet.next_height as usize)],
                outputs: Vec::new(),
                extra: Vec::new(),
            },
            proofs: None,
        };
        let block = Block::new(
            BlockHeader {
                hardfork_version: 16,
                hardfork_signal: 16,
                timestamp: 0,
                previous: wallet.last_hash.unwrap_or([0; 32]),
                nonce: 0,
            },
            miner,
            pool.iter().map(|(hash, _)| *hash).collect(),
        )
        .ok_or_else(|| SendError::Internal("Monero pool block".into()))?;
        let mut scanner = Scanner::new(keys.view.pair()?);
        register(&mut scanner, &Window::new(), &wallet.window(handed_out));
        for output in scanner
            .scan(ScannableBlock {
                block,
                transactions: pool.iter().map(|(_, tx)| tx.clone()).collect(),
                output_index_for_first_ringct_output: Some(0),
            })
            .map_err(ApiError::decode)?
            .ignore_additional_timelock()
        {
            let credit = credits.entry(output.transaction()).or_default();
            *credit = credit
                .checked_add(output.commitment().amount)
                .ok_or_else(|| SendError::Invalid("Monero credit overflow".into()))?;
        }
    }
    let now = crate::store::now_unix() as u64;
    let mut transfers = Vec::new();
    let mut spent = Vec::new();
    for (hash, tx) in &pool {
        let credit = credits.get(hash).copied().unwrap_or(0);
        let (debit, images) = debit(wallet, tx)?;
        if credit == 0 && debit == 0 {
            continue;
        }
        let txid = hex::encode(hash);
        // A transaction keeps the time it was first seen in the pool.
        let seen = wallet
            .pool
            .iter()
            .find(|held| held.txid == txid)
            .map_or(now, |held| held.timestamp);
        transfers.push(transfer(txid, seen, 0, credit, debit, fee_of(tx))?);
        spent.extend(images);
    }
    wallet.pool = transfers;
    wallet.in_use = spent;
    Ok(())
}

/// Which of two outputs to one one-time key the wallet counts.
#[derive(Debug, PartialEq, Eq)]
enum Twin {
    /// The one it holds; the one found adds nothing.
    Held,
    /// The one found, in the held one's place, adding `credit`.
    Found { credit: u64 },
}

/// Of two outputs to one one-time key, only one can be spent, so the wallet
/// counts one: the larger, as wallet2 does, or the held one once it is
/// spent, which leaves the other unspendable. Counting both would show
/// funds that cannot move; refusing the block would stop the wallet's scan
/// at it for good, and anyone who has been paid by the wallet can make such
/// an output.
fn spendable_twin(held_spent: bool, held_amount: u64, found_amount: u64) -> Twin {
    if held_spent || found_amount <= held_amount {
        Twin::Held
    } else {
        Twin::Found {
            credit: found_amount - held_amount,
        }
    }
}

/// An output's subaddress index: its account, then the address within it;
/// `(0, 0)` for the primary address.
pub(crate) fn index_of(output: &WalletOutput) -> (u32, u32) {
    output
        .subaddress()
        .map_or((0, 0), |index| (index.account(), index.address()))
}

/// The transaction key, its torsion cleared, that derived `output`, one the
/// wallet of `keys` found in `block`: a main key of its transaction, else
/// the output's additional key.
fn deriving_key(
    block: &ScannableBlock,
    keys: &ViewKeys,
    output: &WalletOutput,
) -> Result<[u8; 32], SendError> {
    let id = output.transaction();
    let miner = block.block.miner_transaction();
    let prefix = if miner.hash() == id {
        miner.prefix()
    } else {
        std::iter::zip(&block.block.transactions, &block.transactions)
            .find(|(hash, _)| **hash == id)
            .map(|(_, tx)| tx.prefix())
            .ok_or_else(|| ApiError::decode("Monero output of no transaction"))?
    };
    let tx_keys = proof::TransactionKeys::of(prefix)?;
    let index = output.index_in_transaction();
    let at = index_of(output);
    let receiver = keys.address_at(at)?.spend().compress().to_bytes();
    proof::derived_for(
        &*keys.scalar()?,
        &output.key().compress().to_bytes(),
        index,
        tx_keys.of_output(index),
        &[(at, receiver)],
    )
    .map(|(tx_key, ..)| tx_key)
    .ok_or_else(|| ApiError::decode("No transaction key derives this Monero output").into())
}

/// How many RingCT outputs `block` makes: all those of its version 2
/// transactions, the miner's included.
fn ringct_outputs(block: &ScannableBlock) -> u64 {
    let miner = block.block.miner_transaction();
    let miner = (miner.version() == 2).then(|| miner.prefix().outputs.len());
    let others = block
        .transactions
        .iter()
        .filter(|tx| tx.version() == 2)
        .map(|tx| tx.prefix().outputs.len());
    miner.into_iter().chain(others).sum::<usize>() as u64
}

/// Scan the blocks from the wallet's next height up to `end`, refused
/// unless they leave the chain in `state`.
async fn scan_blocks(
    wallet: &mut LocalWallet,
    daemon: &Daemon,
    keys: &ScanKeys,
    handed_out: u32,
    end: u64,
    state: BlockState,
) -> Result<(), SendError> {
    let pair = keys.view.pair()?;
    let blocks = daemon
        .contiguous_scannable_blocks(wallet.next_height as usize..=(end - 1) as usize)
        .await
        .map_err(ApiError::decode)?;
    // How many RingCT outputs the chain holds through the last block read,
    // by the indexes the daemon gives.
    let mut outputs = None;
    let mut window = wallet.window(handed_out);
    let mut scanner = Scanner::new(pair);
    register(&mut scanner, &Window::new(), &window);
    for block in blocks {
        let height = block.block.number() as u64;
        if height != wallet.next_height
            || wallet
                .last_hash
                .is_some_and(|hash| hash != block.block.header.previous)
        {
            return Err(ApiError::decode("Monero scan chain is discontinuous").into());
        }
        if let Some(first) = block.output_index_for_first_ringct_output {
            if outputs.is_some_and(|outputs| outputs != first) {
                return Err(ApiError::decode("Monero output indexes are discontinuous").into());
            }
            outputs = first.checked_add(ringct_outputs(&block));
        }
        let hash = block.block.hash();
        wallet.timestamps.push(block.block.header.timestamp);
        if wallet.timestamps.len() > 60 {
            wallet.timestamps.remove(0);
        }
        let timestamp = block.block.header.timestamp;
        let mut transfers = std::collections::BTreeMap::<String, (u64, u64, u64)>::new();
        for (txid, tx) in block.block.transactions.iter().zip(&block.transactions) {
            let (debit, _) = debit(wallet, tx)?;
            if debit > 0 {
                transfers.insert(hex::encode(txid), (0, debit, fee_of(tx)));
            }
        }
        let spent: std::collections::HashSet<String> = block
            .transactions
            .iter()
            .flat_map(|t| key_images(&t.prefix().inputs))
            .collect();
        // The block's outputs, scanned again while what they were sent to
        // widens the window.
        let mut found: Vec<WalletOutput> = Vec::new();
        loop {
            for output in scanner
                .scan(block.clone())
                .map_err(ApiError::decode)?
                .ignore_additional_timelock()
            {
                if found.iter().any(|seen| {
                    seen.transaction() == output.transaction()
                        && seen.index_in_transaction() == output.index_in_transaction()
                }) {
                    continue;
                }
                let (account, address) = index_of(&output);
                let used = wallet.used_subaddresses.entry(account).or_insert(address);
                *used = (*used).max(address);
                found.push(output);
            }
            let wider = wallet.window(handed_out);
            if wider == window {
                break;
            }
            register(&mut scanner, &window, &wider);
            window = wider;
        }
        for output in found {
            let tx_key = hex::encode(deriving_key(&block, &keys.view, &output)?);
            let image = match keys.spend.as_ref() {
                Some(spend) => {
                    let offset: curve25519_dalek::scalar::Scalar = output.key_offset().into();
                    let spend_scalar: curve25519_dalek::scalar::Scalar = (**spend).into();
                    let scalar = Zeroizing::new(spend_scalar + offset);
                    let point: curve25519_dalek::EdwardsPoint =
                        Point::biased_hash(output.key().compress().to_bytes()).into();
                    Some(hex::encode((point * *scalar).compress().to_bytes()))
                }
                None => wallet
                    .imported_key_images
                    .get(&hex::encode(output.key().compress().to_bytes()))
                    .cloned(),
            };
            let encoded = hex::encode(output.serialize());
            let amount = output.commitment().amount;
            // An output to a one-time key the wallet already holds an output
            // to: the two share a key image, so the network lets one of
            // them be spent, ever.
            let mut twin = None;
            for (index, held) in wallet.outputs.iter().enumerate() {
                let same_key = match (&held.key_image, &image) {
                    (Some(held), Some(image)) => held == image,
                    _ => {
                        WalletOutput::read(&mut hex::decode(&held.encoded)?.as_slice())
                            .map_err(SendError::invalid)?
                            .key()
                            == output.key()
                    }
                };
                if same_key {
                    twin = Some(index);
                    break;
                }
            }
            let credit = match twin {
                None => {
                    wallet.outputs.push(LocalOutput {
                        encoded,
                        tx_key,
                        key_image: image,
                        received_height: height,
                        spent: false,
                    });
                    amount
                }
                Some(index) => {
                    let held = &mut wallet.outputs[index];
                    let held_amount =
                        WalletOutput::read(&mut hex::decode(&held.encoded)?.as_slice())
                            .map_err(SendError::invalid)?
                            .commitment()
                            .amount;
                    match spendable_twin(held.spent, held_amount, amount) {
                        Twin::Held => 0,
                        Twin::Found { credit } => {
                            held.encoded = encoded;
                            held.tx_key = tx_key;
                            held.received_height = height;
                            credit
                        }
                    }
                }
            };
            if credit > 0 {
                let entry = transfers
                    .entry(hex::encode(output.transaction()))
                    .or_default();
                entry.0 = entry
                    .0
                    .checked_add(credit)
                    .ok_or_else(|| SendError::Invalid("Monero credit overflow".into()))?;
            }
        }
        for output in &mut wallet.outputs {
            if output
                .key_image
                .as_ref()
                .is_some_and(|image| spent.contains(image))
            {
                output.spent = true;
            }
        }
        for (txid, (credit, debit, fee)) in transfers {
            wallet
                .transfers
                .push(transfer(txid, timestamp, height, credit, debit, fee)?);
        }
        wallet.next_height = height + 1;
        wallet.last_hash = Some(hash);
    }
    // Blocks without a RingCT output have no index to compare, and hold
    // nothing a scan finds.
    if wallet.last_hash != Some(state.hash)
        || outputs
            .zip(state.outputs)
            .is_some_and(|(outputs, agreed)| outputs != agreed)
    {
        return Err(crate::api::http::servers_disagree().into());
    }
    Ok(())
}

/// One payment of a Monero send: the address, and the piconeros it gets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MoneroPayment {
    pub address: String,
    pub amount: u64,
}

/// The most payments one transaction makes: Bulletproofs+ prove at most 16
/// outputs, and one is the change.
pub(crate) const MAX_PAYMENTS: usize = 15;

/// The ring size Monero's consensus requires.
pub(crate) const RING: u8 = 16;

/// A ring member's offset as wide as one can be: a varint of 5 bytes,
/// room for 2^35 outputs, which the chain is far from.
const WIDEST_OFFSET: u64 = (1 << 35) - 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PreparedMoneroTransaction {
    pub sender: String,
    /// The account the transaction spends from and returns its change to.
    pub account: u32,
    /// What it pays, in the order reviewed: the recipient, then each
    /// further one.
    pub payments: Vec<MoneroPayment>,
    pub fee: u64,
    pub input_key_images: Vec<String>,
    pub encrypted_plan: String,
}

/// What a prepared transaction's `encrypted_plan` holds: the transaction to
/// sign, as `SignableTransaction` writes it, in hex.
#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
struct PrivatePlan {
    encoded: String,
}

/// A stored plan: the transaction to sign, and the parts of it that
/// monero-wallet writes and offers no way to read back.
pub(crate) struct Plan {
    transaction: SignableTransaction,
    /// The outgoing view key its transaction keys derive from.
    outgoing: Zeroizing<[u8; 32]>,
    /// The outputs it spends, each in its ring.
    pub(crate) inputs: Vec<OutputWithDecoys>,
}

impl Plan {
    /// Read `encoded` to its last byte. What is read by hand here is checked
    /// where it matters: [`PreparedMoneroTransaction::sign`] builds the
    /// transaction again from it.
    fn read(encoded: &[u8]) -> Result<Self, SendError> {
        let mut rest = encoded;
        let transaction = SignableTransaction::read(&mut rest).map_err(SendError::invalid)?;
        if !rest.is_empty() {
            return Err(SendError::Invalid("Trailing data in Monero plan".into()));
        }
        // SignableTransaction::write: the RingCT type in a byte, the
        // outgoing view key, then the inputs.
        let mut rest = &encoded[1..];
        let outgoing =
            Zeroizing::new(monero_wallet::io::read_bytes(&mut rest).map_err(SendError::invalid)?);
        let inputs = monero_wallet::io::read_vec(OutputWithDecoys::read, None, &mut rest)
            .map_err(SendError::invalid)?;
        Ok(Self {
            transaction,
            outgoing,
            inputs,
        })
    }
}

/// The daemon's fee priority for `priority`: wallet2's `unimportant`,
/// `normal`, `elevated` and `priority`.
fn daemon_priority(priority: crate::send::FeePriority) -> FeePriority {
    match priority {
        crate::send::FeePriority::Slow => FeePriority::Unimportant,
        crate::send::FeePriority::Normal => FeePriority::Normal,
        crate::send::FeePriority::Fast => FeePriority::Elevated,
        crate::send::FeePriority::Fastest => FeePriority::Priority,
    }
}

/// The wallet's unlocked outputs by account, each account's largest first.
pub(crate) fn accounts(
    wallet: &LocalWallet,
) -> Result<std::collections::BTreeMap<u32, Vec<WalletOutput>>, SendError> {
    let mut accounts = std::collections::BTreeMap::<u32, Vec<WalletOutput>>::new();
    for output in wallet.unlocked()? {
        accounts
            .entry(index_of(&output).0)
            .or_default()
            .push(output);
    }
    for outputs in accounts.values_mut() {
        outputs.sort_by_key(|o| std::cmp::Reverse(o.commitment().amount));
    }
    Ok(accounts)
}

fn sum(outputs: &[WalletOutput]) -> u128 {
    outputs
        .iter()
        .map(|o| u128::from(o.commitment().amount))
        .sum()
}

/// What `payments` pay together.
fn total_paid(payments: &[(MoneroAddress, u64)]) -> u128 {
    payments.iter().map(|(_, amount)| u128::from(*amount)).sum()
}

/// `payments` with their addresses parsed, as `chain`'s.
pub(crate) fn addressed(
    chain: crate::registry::Chain,
    payments: &[MoneroPayment],
) -> Result<Vec<(MoneroAddress, u64)>, SendError> {
    let network = crate::derivation::monero::address_network(chain)?;
    payments
        .iter()
        .map(|payment| {
            MoneroAddress::from_str(network, &payment.address)
                .map(|address| (address, payment.amount))
                .map_err(SendError::invalid)
        })
        .collect()
}

/// The change of a send from `account`, to that account's address 0.
fn change_to(pair: &ViewPair, account: u32) -> Change {
    Change::new(pair.clone(), SubaddressIndex::new(account, 0))
}

/// The transaction that spends `inputs` and makes `payments`.
fn signable(
    outgoing: Zeroizing<[u8; 32]>,
    inputs: Vec<OutputWithDecoys>,
    payments: Vec<(MoneroAddress, u64)>,
    change: Change,
    fee_rate: FeeRate,
) -> Result<SignableTransaction, monero_wallet::send::SendError> {
    SignableTransaction::new(
        RctType::ClsagBulletproofPlus,
        outgoing,
        inputs,
        payments,
        change,
        vec![],
        fee_rate,
    )
}

fn too_many_outputs() -> SendError {
    SendError::invalid("This Monero transaction would spend too many outputs; send less")
}

/// A send's refusal for what monero-wallet refuses to build.
pub(crate) fn refusal(error: monero_wallet::send::SendError) -> SendError {
    use monero_wallet::send::SendError as Build;
    match error {
        Build::NotEnoughFunds { .. } => SendError::insufficient_funds(),
        Build::MultiplePaymentIds => {
            SendError::invalid("A Monero transaction pays at most one integrated address")
        }
        Build::TooManyOutputs => {
            SendError::invalid("A Monero transaction pays at most 15 recipients")
        }
        Build::TooLargeTransaction => too_many_outputs(),
        e => SendError::Internal(e.to_string()),
    }
}

/// The most fee a transaction that spends `inputs` and pays `payments` can
/// need at `fee_rate`: monero-wallet's own fee for it, with every ring
/// member's offset as wide as one can be. A real ring's offsets, which fix
/// the exact fee, are chosen only when the transaction is built. The fee
/// follows the addresses paid, not the amounts.
pub(crate) fn fee_bound(
    fee_rate: FeeRate,
    inputs: &[WalletOutput],
    payments: &[(MoneroAddress, u64)],
    change: Change,
) -> Result<u64, SendError> {
    bound_if_fits(fee_rate, inputs, payments, change)?.ok_or_else(too_many_outputs)
}

/// How many of `outputs`, largest first, one transaction spends at most:
/// every one, or as many as fit under the relay rule's size limit. With
/// them, the fee bound for paying `payments`.
pub(crate) fn most_at_once(
    fee_rate: FeeRate,
    outputs: &[WalletOutput],
    payments: &[(MoneroAddress, u64)],
    change: &Change,
) -> Result<(usize, u64), SendError> {
    let fits = |count: usize| bound_if_fits(fee_rate, &outputs[..count], payments, change.clone());
    if outputs.is_empty() {
        return Ok((0, 0));
    }
    if let Some(bound) = fits(outputs.len())? {
        return Ok((outputs.len(), bound));
    }
    // One input always fits; the size grows with each input added.
    let (mut fitting, mut too_many) = (1, outputs.len());
    while too_many - fitting > 1 {
        let middle = (fitting + too_many) / 2;
        match fits(middle)? {
            Some(_) => fitting = middle,
            None => too_many = middle,
        }
    }
    let bound = fits(fitting)?.ok_or_else(|| SendError::Internal("Monero size bound".into()))?;
    Ok((fitting, bound))
}

/// Which of an account's outputs, largest first, a send spends.
struct Selection {
    /// How many of them, and the fee bound for spending those.
    count: usize,
    bound: u64,
    /// How many one transaction spends at most, and the bound for those.
    most: usize,
    most_bound: u64,
}

/// The fewest of `outputs`, largest first, that cover `payments` and the fee
/// bound for spending them, or, where none do, as many as one transaction
/// spends.
fn select(
    fee_rate: FeeRate,
    outputs: &[WalletOutput],
    payments: &[(MoneroAddress, u64)],
    change: &Change,
) -> Result<Selection, SendError> {
    let (most, most_bound) = most_at_once(fee_rate, outputs, payments, change)?;
    let paid = total_paid(payments);
    let mut held = 0_u128;
    for count in 1..most {
        held += u128::from(outputs[count - 1].commitment().amount);
        if held <= paid {
            continue;
        }
        let bound = fee_bound(fee_rate, &outputs[..count], payments, change.clone())?;
        if held >= paid + u128::from(bound) {
            return Ok(Selection {
                count,
                bound,
                most,
                most_bound,
            });
        }
    }
    Ok(Selection {
        count: most,
        bound: most_bound,
        most,
        most_bound,
    })
}

/// What all the wallet's accounts hold unlocked, and the account a send
/// spends from, with its outputs, largest first: the one that holds the
/// most, the lowest of equals.
fn spending_account(
    wallet: &LocalWallet,
) -> Result<(u128, Option<(u32, Vec<WalletOutput>)>), SendError> {
    let accounts = accounts(wallet)?;
    let held: u128 = accounts.values().map(|outputs| sum(outputs)).sum();
    let richest = accounts
        .into_iter()
        .max_by_key(|(account, outputs)| (sum(outputs), std::cmp::Reverse(*account)));
    Ok((held, richest))
}

/// What a send is quoted at.
pub(crate) struct Quote {
    /// What all the wallet's accounts hold unlocked.
    pub held: u128,
    /// The most the first payment can be beside the others: what one
    /// transaction spends at most, less the most fee that can need.
    pub max: u128,
    /// The fee bound for the outputs the payments spend.
    pub fee: u64,
}

/// The quote of a send that makes `payments`, one at least, from the outputs
/// [`prepare`] spends for them. It takes no decoys, and the build, which
/// draws its own, pays no more than its fee.
pub(crate) fn quote(
    wallet: &LocalWallet,
    pair: &ViewPair,
    fee_rate: FeeRate,
    payments: &[(MoneroAddress, u64)],
) -> Result<Quote, SendError> {
    let (held, richest) = spending_account(wallet)?;
    let Some((account, outputs)) = richest else {
        return Ok(Quote {
            held,
            max: 0,
            fee: 0,
        });
    };
    let chosen = select(fee_rate, &outputs, payments, &change_to(pair, account))?;
    let further = total_paid(&payments[1..]);
    Ok(Quote {
        held,
        max: sum(&outputs[..chosen.most]).saturating_sub(u128::from(chosen.most_bound) + further),
        fee: chosen.bound,
    })
}

/// `fee_bound`, or `None` where `inputs` are more than one transaction can
/// spend.
fn bound_if_fits(
    fee_rate: FeeRate,
    inputs: &[WalletOutput],
    payments: &[(MoneroAddress, u64)],
    change: Change,
) -> Result<Option<u64>, SendError> {
    use monero_wallet::ringct::clsag::Decoys;
    let synthetic = inputs
        .iter()
        .map(|output| {
            let mut bytes = output.key().compress().to_bytes().to_vec();
            output.key_offset().write(&mut bytes)?;
            output.commitment().write(&mut bytes)?;
            let member = [output.key(), output.commitment().commit()];
            Decoys::new(
                vec![WIDEST_OFFSET; usize::from(RING)],
                0,
                vec![member; usize::from(RING)],
            )
            .ok_or_else(|| std::io::Error::other("ring"))?
            .write(&mut bytes)?;
            OutputWithDecoys::read(&mut bytes.as_slice())
        })
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(SendError::invalid)?;
    // monero-wallet looks at what the payments need before it looks at the
    // size, so amounts the inputs do not cover would hide the limit.
    let payments = payments.iter().map(|(address, _)| (*address, 1)).collect();
    let outgoing = Zeroizing::new([0; 32]);
    match signable(outgoing, synthetic, payments, change, fee_rate) {
        Ok(plan) => Ok(Some(plan.necessary_fee())),
        Err(monero_wallet::send::SendError::NotEnoughFunds {
            necessary_fee: Some(fee),
            ..
        }) => Ok(Some(fee)),
        Err(monero_wallet::send::SendError::TooLargeTransaction) => Ok(None),
        Err(e) => Err(refusal(e)),
    }
}

/// The most a daemon's fee rate may be, in piconero per unit of weight: the
/// one node the wallet asks sets the fee, so its answer is bounded. A
/// transaction of 2,000 weight pays at most 0.48 XMR under it.
const MAX_FEE_PER_WEIGHT: u64 = 240_000_000;

/// The multiple a fee is rounded up to: 10^4 piconero, the network's own
/// (`PER_KB_FEE_QUANTIZATION_DECIMALS` of 8 against 12 decimals). A larger
/// one rounds every fee up to itself.
const FEE_QUANTIZATION_MASK: u64 = 10_000;

/// The daemon's fee rate for `priority`, refused above
/// [`MAX_FEE_PER_WEIGHT`] or with a rounding coarser than the network's.
pub(crate) async fn fee_rate(
    daemon: &Daemon,
    priority: crate::send::FeePriority,
) -> Result<FeeRate, ApiError> {
    let rate = daemon
        .fee_rate(daemon_priority(priority), MAX_FEE_PER_WEIGHT)
        .await
        .map_err(ApiError::decode)?;
    network_rounding(rate)
}

/// `rate`, refused when it rounds a fee coarser than the network does.
fn network_rounding(rate: FeeRate) -> Result<FeeRate, ApiError> {
    // `FeeRate` keeps its mask private; its serialization is the rate, then
    // the mask, each eight little-endian bytes.
    let mask = rate.serialize()[8..]
        .try_into()
        .map(u64::from_le_bytes)
        .map_err(|_| ApiError::decode("Monero fee rate is unreadable"))?;
    if mask > FEE_QUANTIZATION_MASK {
        return Err(ApiError::rejected(
            "The Monero node rounds fees coarser than the network does",
        ));
    }
    Ok(rate)
}

/// Build the transaction that makes `payments`, from one account
/// ([`spending_account`]), the outputs [`select`] takes, its change to that
/// account's address 0. A send that spends as many outputs as one
/// transaction can and would get back no more than the fee bound
/// over-reserved pays that remainder to its first recipient instead: the
/// most a [`quote`] offers is what the bound leaves. The decoys come from
/// `daemon`, and are kept where those at `endpoints` agree
/// ([`DecoySource::confirm`]).
pub(crate) async fn prepare(
    wallet: &LocalWallet,
    daemon: &Daemon,
    endpoints: &[String],
    pair: &ViewPair,
    payments: &[MoneroPayment],
    priority: crate::send::FeePriority,
    encryption_key: &[u8],
) -> Result<PreparedMoneroTransaction, SendError> {
    if payments.is_empty() || payments.iter().any(|p| p.amount == 0) {
        return Err(SendError::invalid("amount must be positive"));
    }
    if payments.len() > MAX_PAYMENTS {
        return Err(SendError::invalid(
            "A Monero transaction pays at most 15 recipients",
        ));
    }
    let addressed = addressed(wallet.chain_id, payments)?;
    if wallet.next_height < wallet.target_height {
        return Err(SendError::Invalid(
            "Monero local wallet must finish syncing before building".into(),
        ));
    }
    let fee_rate = fee_rate(daemon, priority).await?;
    let short = "Insufficient unlocked Monero funds";
    let (held, Some((account, mut outputs))) = spending_account(wallet)? else {
        return Err(SendError::InsufficientFunds(short.into()));
    };
    let chosen = select(fee_rate, &outputs, &addressed, &change_to(pair, account))?;
    let owned = sum(&outputs);
    let refused = if chosen.most < outputs.len() && owned > total_paid(&addressed) {
        too_many_outputs()
    } else if held > owned {
        SendError::InsufficientFunds(
            "No single Monero account holds enough unlocked funds; a send spends from one account"
                .into(),
        )
    } else {
        SendError::InsufficientFunds(short.into())
    };
    outputs.truncate(chosen.count);
    let spend = Spend {
        account,
        outputs,
        bound: chosen.bound,
        most: chosen.count == chosen.most,
        payments,
        addressed,
    };
    let decoys = DecoySource::read(daemon, wallet.next_height - 1).await?;
    let rings = Rings::Drawn(&decoys);
    let prepared = build(wallet, rings, pair, fee_rate, spend, encryption_key)
        .await?
        .ok_or(refused)?;
    decoys.confirm(endpoints).await?;
    Ok(prepared)
}

/// Build the cancel of `replaced`: it spends the same outputs, all of them,
/// and pays what they hold less the fee to the wallet's primary address. A
/// chain holds one of the two alone. `wallet` must not count the outputs as
/// in use for that send's sake.
///
/// Each output is spent in the ring `replaced` spent it in, as wallet2 does
/// (`get_ring` in its ring database): whoever saw both transactions could
/// tell it from the decoys by its being in two rings that share little else.
pub(crate) async fn prepare_cancel(
    wallet: &LocalWallet,
    pair: &ViewPair,
    replaced: &PreparedMoneroTransaction,
    fee_rate: FeeRate,
    encryption_key: &[u8],
) -> Result<PreparedMoneroTransaction, SendError> {
    let images = &replaced.input_key_images;
    if wallet.next_height < wallet.target_height {
        return Err(SendError::Invalid(
            "Monero local wallet must finish syncing before building".into(),
        ));
    }
    let mut spend = None;
    for (account, mut outputs) in accounts(wallet)? {
        outputs.retain(|output| {
            key_image_of(wallet, output).is_some_and(|image| images.contains(&image))
        });
        if !outputs.is_empty() && outputs.len() == images.len() {
            spend = Some((account, outputs));
        }
    }
    let (account, outputs) = spend
        .ok_or_else(|| SendError::invalid("Monero input spent or unavailable; sync and rebuild"))?;
    let network = crate::derivation::monero::address_network(wallet.chain_id)?;
    let own = MoneroAddress::from_str(network, &wallet.sender).map_err(SendError::invalid)?;
    // What the bound reserves over the fee is added to the payment.
    let bound = fee_bound(fee_rate, &outputs, &[(own, 1)], change_to(pair, account))?;
    let short = || SendError::InsufficientFunds("Insufficient unlocked Monero funds".into());
    let amount = sum(&outputs)
        .checked_sub(u128::from(bound))
        .filter(|amount| *amount > 0)
        .ok_or_else(short)?;
    let amount = u64::try_from(amount).map_err(SendError::invalid)?;
    let payment = MoneroPayment {
        address: wallet.sender.clone(),
        amount,
    };
    let spend = Spend {
        account,
        outputs,
        bound,
        most: true,
        payments: &[payment],
        addressed: vec![(own, amount)],
    };
    let rings = Rings::Kept(replaced.plan(encryption_key)?.inputs);
    build(wallet, rings, pair, fee_rate, spend, encryption_key)
        .await?
        .ok_or_else(short)
}

/// The key image of `output`, one of the wallet's.
fn key_image_of(wallet: &LocalWallet, output: &WalletOutput) -> Option<String> {
    let encoded = hex::encode(output.serialize());
    wallet
        .outputs
        .iter()
        .find(|held| held.encoded == encoded)?
        .key_image
        .clone()
}

/// What a transaction is built from and pays: outputs, all of one account,
/// and payments.
struct Spend<'a> {
    account: u32,
    /// Every one is spent.
    outputs: Vec<WalletOutput>,
    /// The fee bound for spending them.
    bound: u64,
    /// Whether they are as many as the send can spend.
    most: bool,
    payments: &'a [MoneroPayment],
    /// `payments`, their addresses parsed.
    addressed: Vec<(MoneroAddress, u64)>,
}

/// Where the ring an output is spent in comes from.
enum Rings<'a> {
    /// Decoys drawn from a daemon's chain.
    Drawn(&'a DecoySource<'a>),
    /// The rings an earlier transaction spent the same outputs in.
    Kept(Vec<OutputWithDecoys>),
}

impl Rings<'_> {
    /// `output` in its ring, for a wallet that has scanned up to `height`.
    async fn of(&self, output: &WalletOutput, height: u64) -> Result<OutputWithDecoys, SendError> {
        match self {
            Self::Drawn(decoys) => Ok(OutputWithDecoys::new(
                &mut rand::rngs::OsRng,
                *decoys,
                RING,
                height as usize,
                output.clone(),
            )
            .await
            .map_err(ApiError::decode)?),
            Self::Kept(rings) => rings
                .iter()
                .find(|ring| {
                    ring.key() == output.key()
                        && ring.commitment().commit() == output.commitment().commit()
                })
                .cloned()
                .ok_or_else(|| SendError::invalid("The replaced Monero send has no such input")),
        }
    }
}

/// Build the transaction `spend` describes: `None` where its outputs do not
/// cover the payments and the fee.
async fn build(
    wallet: &LocalWallet,
    rings: Rings<'_>,
    pair: &ViewPair,
    fee_rate: FeeRate,
    spend: Spend<'_>,
    encryption_key: &[u8],
) -> Result<Option<PreparedMoneroTransaction>, SendError> {
    let Spend {
        account,
        outputs,
        bound,
        most,
        payments,
        mut addressed,
    } = spend;
    let mut inputs = Vec::with_capacity(outputs.len());
    let mut images = Vec::with_capacity(outputs.len());
    for output in &outputs {
        let image = key_image_of(wallet, output).ok_or_else(|| {
            SendError::invalid(
                "Import the key images of this wallet's outputs before spending them",
            )
        })?;
        images.push(image);
        inputs.push(rings.of(output, wallet.next_height - 1).await?);
    }
    let outgoing = Zeroizing::new(rand::random::<[u8; 32]>());
    let paying = |payments: &[(MoneroAddress, u64)]| {
        signable(
            outgoing.clone(),
            inputs.clone(),
            payments.to_vec(),
            change_to(pair, account),
            fee_rate,
        )
    };
    let mut plan = match paying(&addressed) {
        Ok(plan) => plan,
        Err(monero_wallet::send::SendError::NotEnoughFunds { .. }) => return Ok(None),
        Err(e) => return Err(refusal(e)),
    };
    let fee = plan.necessary_fee();
    let remainder = sum(&outputs) - total_paid(&addressed) - u128::from(fee);
    if most && remainder > 0 && remainder <= u128::from(bound.saturating_sub(fee)) {
        let first = &mut addressed[0].1;
        *first = first
            .checked_add(u64::try_from(remainder).map_err(SendError::invalid)?)
            .ok_or_else(|| SendError::invalid("Monero amount overflow"))?;
        plan = paying(&addressed).map_err(refusal)?;
        if plan.necessary_fee() != fee {
            return Err(SendError::Internal(
                "Monero fee changed when sending the whole account".into(),
            ));
        }
    }
    let payments: Vec<MoneroPayment> = payments
        .iter()
        .zip(&addressed)
        .map(|(payment, (_, amount))| MoneroPayment {
            address: payment.address.clone(),
            amount: *amount,
        })
        .collect();
    let private = PrivatePlan {
        encoded: hex::encode(plan.serialize()),
    };
    let json = Zeroizing::new(serde_json::to_vec(&private)?);
    let encrypted = crate::secrets::seed_envelope::encrypt(&json, encryption_key)?;
    Ok(Some(PreparedMoneroTransaction {
        sender: wallet.sender.clone(),
        account,
        payments,
        fee,
        input_key_images: images,
        encrypted_plan: String::from_utf8(encrypted).map_err(SendError::invalid)?,
    }))
}

fn changed() -> SendError {
    SendError::Invalid("Monero reviewed content changed".into())
}

impl PreparedMoneroTransaction {
    /// The transaction key `r` the plan's transaction is built with, and
    /// the `count` keys after it, which a transaction that carries
    /// additional keys uses for its outputs in turn: what monero-wallet's
    /// `TransactionKeys` derives from the plan's outgoing view key and
    /// inputs.
    pub(crate) fn transaction_keys(
        &self,
        encryption_key: &[u8],
        count: usize,
    ) -> Result<(Zeroizing<[u8; 32]>, Vec<Zeroizing<[u8; 32]>>), SendError> {
        let Plan {
            outgoing, inputs, ..
        } = self.plan(encryption_key)?;
        let mut keys = monero_wallet::send::TransactionKeys::new(
            &outgoing,
            inputs
                .iter()
                .map(|input| (input.key(), input.commitment().commit()))
                .collect(),
        )
        .map(|key| Zeroizing::new((*key).into().to_bytes()));
        let main = keys
            .next()
            .ok_or_else(|| SendError::Internal("no Monero transaction key".into()))?;
        Ok((main, keys.take(count).collect()))
    }

    /// The plan, opened with the wallet's scan cache key.
    pub(crate) fn plan(&self, encryption_key: &[u8]) -> Result<Plan, SendError> {
        let json = Zeroizing::new(crate::secrets::seed_envelope::decrypt(
            self.encrypted_plan.as_bytes(),
            encryption_key,
        )?);
        let private: PrivatePlan = serde_json::from_str(&json)?;
        Plan::read(&Zeroizing::new(hex::decode(&private.encoded)?))
    }

    /// Sign the plan, refused unless it is what was reviewed
    /// ([`Self::reviewed`]) and what it spends is what is named and still
    /// held.
    pub(crate) fn sign(
        &self,
        private: &str,
        encryption_key: &[u8],
        wallet: &LocalWallet,
    ) -> Result<(String, String), SendError> {
        self.refuse_unavailable(wallet)?;
        let (spend, pair) = keys(private)?;
        let Plan {
            transaction: plan, ..
        } = self.reviewed(wallet.chain_id, &pair, encryption_key)?;
        let transaction = plan
            .sign(&mut rand::rngs::OsRng, &spend)
            .map_err(SendError::invalid)?;
        let mut spent: Vec<String> = key_images(&transaction.prefix().inputs).collect();
        let mut named = self.input_key_images.clone();
        spent.sort_unstable();
        named.sort_unstable();
        if spent != named {
            return Err(changed());
        }
        Ok((
            hex::encode(transaction.serialize()),
            hex::encode(transaction.hash()),
        ))
    }

    /// Refuse unless `wallet` is the one the transaction was built from and
    /// still holds every output it spends, unlocked.
    pub(crate) fn refuse_unavailable(&self, wallet: &LocalWallet) -> Result<(), SendError> {
        if wallet.sender != self.sender {
            return Err(SendError::Invalid("Monero sender mismatch".into()));
        }
        let unlocked = wallet.unlocked()?;
        for image in &self.input_key_images {
            if !wallet.outputs.iter().any(|o| {
                o.key_image.as_ref() == Some(image)
                    && !o.spent
                    && unlocked
                        .iter()
                        .any(|u| hex::encode(u.serialize()) == o.encoded)
            }) {
                return Err(SendError::Invalid(
                    "Monero input spent or unavailable; sync and rebuild".into(),
                ));
            }
        }
        Ok(())
    }

    /// The plan, refused unless it is what was reviewed. Only the fields
    /// beside it are reviewed and bound to the stored send's digest, so the
    /// transaction is built again from them, with the plan's rings and the
    /// wallet's own change, and has to come out the same.
    pub(crate) fn reviewed(
        &self,
        chain: crate::registry::Chain,
        pair: &ViewPair,
        encryption_key: &[u8],
    ) -> Result<Plan, SendError> {
        let plan = self.plan(encryption_key)?;
        let reviewed = signable(
            plan.outgoing.clone(),
            plan.inputs.clone(),
            addressed(chain, &self.payments)?,
            change_to(pair, self.account),
            plan.transaction.fee_rate(),
        )
        .map_err(|_| changed())?;
        if reviewed != plan.transaction || reviewed.necessary_fee() != self.fee {
            return Err(changed());
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod twin_output_tests {
    use super::*;

    /// A second output to a key the wallet holds one to is counted once:
    /// the larger of the two while neither is spent, never both, and
    /// nothing once the held one is spent.
    #[test]
    fn of_two_outputs_to_one_key_the_larger_unspent_one_counts() {
        assert_eq!(spendable_twin(false, 5, 5), Twin::Held);
        assert_eq!(spendable_twin(false, 5, 3), Twin::Held);
        assert_eq!(spendable_twin(false, 5, 9), Twin::Found { credit: 4 });
        assert_eq!(spendable_twin(true, 5, 9), Twin::Held);
        assert_eq!(spendable_twin(true, 5, 1), Twin::Held);
    }
}

#[cfg(test)]
mod fee_rate_tests {
    use super::*;

    /// A daemon's rounding mask above the network's is refused: every fee
    /// is rounded up to a multiple of it, so a mask of one XMR makes each
    /// transaction pay at least one XMR whatever the rate says.
    #[test]
    fn a_mask_coarser_than_the_networks_is_refused() {
        let rate = |mask| FeeRate::new(20_000, mask).unwrap();
        assert_eq!(
            network_rounding(rate(FEE_QUANTIZATION_MASK)).unwrap(),
            rate(FEE_QUANTIZATION_MASK)
        );
        assert!(network_rounding(rate(1)).is_ok());
        for mask in [FEE_QUANTIZATION_MASK + 1, 1_000_000_000_000, u64::MAX] {
            assert!(network_rounding(rate(mask)).is_err(), "{mask}");
        }
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;

    fn wallet(used: &[(u32, u32)]) -> LocalWallet {
        LocalWallet {
            wallet_id: "w".into(),
            chain_id: crate::registry::Chain::Monero,
            sender: String::new(),
            restore_height: 0,
            next_height: 0,
            timestamps: Vec::new(),
            last_hash: None,
            target_height: 0,
            outputs: Vec::new(),
            transfers: Vec::new(),
            used_subaddresses: used.iter().copied().collect(),
            pool: Vec::new(),
            in_use: Vec::new(),
            imported_key_images: Default::default(),
        }
    }

    /// wallet2's 50:200 from nothing; past each account's highest used and
    /// the highest account used; and in account 0 past what was handed out.
    #[test]
    fn the_window_is_wallet2s_lookahead_past_what_was_used() {
        let fresh = wallet(&[]).window(0);
        assert_eq!(fresh.len(), 50);
        assert!(fresh.values().all(|bound| *bound == 200));
        let used = wallet(&[(0, 300), (49, 199)]).window(0);
        assert_eq!(used.len(), 100);
        assert_eq!(
            (used[&0], used[&1], used[&49], used[&99]),
            (501, 200, 400, 200)
        );
        assert_eq!(wallet(&[(0, 300)]).window(700)[&0], 900);
        assert_eq!(wallet(&[(0, 0)]).window(0)[&0], 201);
    }
}
