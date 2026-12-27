//! Both sides of a Monero send whose spend key stays on another device: the
//! view-only wallet that builds it and takes back the signed transaction,
//! and the wallet that holds the spend key, which reviews and signs it with
//! no network. Either side can be monero-wallet-cli: what passes between
//! them are its own files ([`super::monero_files`]).

use super::monero_files::{
    Account, Construction, Destination, ExportedOutput, ExportedOutputs, Key, SignedKeyImages,
    SignedSet, SignedTransaction, Source, UnsignedSet, read_outputs,
};
use super::monero_local::{
    LocalWallet, Plan, PreparedMoneroTransaction, RING, addressed, index_of, key_images,
};
use super::monero_proof as proof;
use crate::derivation::monero::ViewKeys;
use crate::registry::Chain;
use crate::send::error::SendError;
use curve25519_dalek::edwards::CompressedEdwardsY;
use monero_wallet::{
    OutputWithDecoys, WalletOutput,
    address::{AddressType, MoneroAddress, SubaddressIndex},
    ed25519::{Commitment, Point, Scalar},
    extra::{ExtraField, PaymentId},
    interface::FeeRate,
    ringct::{RctProofs, RctPrunable, RctType, clsag::Decoys},
    send::{Change, SignableTransaction, TransactionKeys},
    transaction::{Input, Timelock, Transaction},
};
use zeroize::Zeroizing;

type DalekScalar = curve25519_dalek::scalar::Scalar;

impl Account {
    pub(crate) fn of(address: &MoneroAddress) -> Self {
        Self {
            spend: address.spend().compress().to_bytes(),
            view: address.view().compress().to_bytes(),
        }
    }
}

fn point(key: &Key) -> Option<Point> {
    CompressedEdwardsY(*key).decompress().map(Point::from)
}

fn key(text: &str) -> Result<Key, SendError> {
    let mut key = [0; 32];
    hex::decode_to_slice(text, &mut key)?;
    Ok(key)
}

fn total(amounts: impl IntoIterator<Item = u64>) -> Option<u64> {
    amounts
        .into_iter()
        .try_fold(0u64, |sum, amount| sum.checked_add(amount))
}

// ── The view-only wallet ────────────────────────────────────────────────

/// The outputs `wallet` found, in its scan's order, for the wallet that
/// holds the spend key to find their key images with.
pub(crate) fn exported(wallet: &LocalWallet) -> Result<ExportedOutputs, SendError> {
    let outputs = wallet
        .outputs
        .iter()
        .map(|held| {
            let output = WalletOutput::read(&mut hex::decode(&held.encoded)?.as_slice())
                .map_err(SendError::invalid)?;
            let (account, address) = index_of(&output);
            let mut flags = ExportedOutput::RINGCT;
            if held.spent {
                flags |= ExportedOutput::SPENT;
            }
            if held.key_image.is_some() {
                flags |= ExportedOutput::KEY_IMAGE_KNOWN;
            }
            Ok(ExportedOutput {
                key: output.key().compress().to_bytes(),
                index_in_transaction: output.index_in_transaction(),
                index_on_blockchain: output.index_on_blockchain(),
                tx_key: key(&held.tx_key)?,
                flags,
                amount: output.commitment().amount,
                additional_tx_keys: Vec::new(),
                account,
                address,
            })
        })
        .collect::<Result<Vec<_>, SendError>>()?;
    Ok(ExportedOutputs {
        offset: 0,
        total: outputs.len() as u64,
        outputs,
    })
}

/// Whether a transaction with this change makes an output for it: one with
/// no change and one payment makes a second output of nothing, since a
/// transaction has two at least.
fn makes_change(change: u64, payments: usize) -> bool {
    change > 0 || payments == 1
}

/// What a transaction pays `address`.
fn destination(address: &MoneroAddress, amount: u64) -> Destination {
    Destination {
        typed: address.to_string().into_bytes(),
        amount,
        account: Account::of(address),
        subaddress: address.is_subaddress(),
        integrated: address.payment_id().is_some(),
    }
}

impl PreparedMoneroTransaction {
    /// What the outputs of `plan` hold beyond the payments and the fee.
    fn change(&self, plan: &Plan) -> Result<u64, SendError> {
        let held = total(plan.inputs.iter().map(|input| input.commitment().amount));
        let paid = total(self.payments.iter().map(|payment| payment.amount));
        held.zip(paid)
            .and_then(|(held, paid)| held.checked_sub(paid)?.checked_sub(self.fee))
            .ok_or_else(|| SendError::Internal("Monero change".into()))
    }

    /// The transaction for the wallet that holds the spend key to sign:
    /// what was reviewed, from the outputs `wallet` still holds.
    pub(crate) fn unsigned(
        &self,
        wallet: &LocalWallet,
        keys: &ViewKeys,
        encryption_key: &[u8],
    ) -> Result<UnsignedSet, SendError> {
        self.refuse_unavailable(wallet)?;
        let plan = self.reviewed(wallet.chain_id, &keys.pair()?, encryption_key)?;
        let outputs = exported(wallet)?;
        let mut sources = Vec::with_capacity(plan.inputs.len());
        let mut selected = Vec::with_capacity(plan.inputs.len());
        let mut addresses = std::collections::BTreeSet::new();
        for input in &plan.inputs {
            let decoys = input.decoys();
            let ring: Vec<_> = std::iter::zip(decoys.positions(), decoys.ring())
                .map(|(position, [key, commitment])| {
                    (
                        position,
                        key.compress().to_bytes(),
                        commitment.compress().to_bytes(),
                    )
                })
                .collect();
            let (on_blockchain, key, _) = ring[usize::from(decoys.signer_index())];
            let (index, held) = outputs
                .outputs
                .iter()
                .enumerate()
                .find(|(_, held)| held.key == key && held.index_on_blockchain == on_blockchain)
                .ok_or_else(|| {
                    SendError::invalid("Monero input spent or unavailable; sync and rebuild")
                })?;
            selected.push(index as u64);
            addresses.insert(held.address);
            sources.push(Source {
                ring,
                real: decoys.signer_index().into(),
                tx_key: held.tx_key,
                additional_tx_keys: Vec::new(),
                index_in_transaction: held.index_in_transaction,
                amount: held.amount,
                ringct: true,
                mask: input.commitment().mask.into().to_bytes(),
            });
        }
        let change = Destination {
            typed: Vec::new(),
            ..destination(&keys.address_at((self.account, 0))?, self.change(&plan)?)
        };
        let addressed = addressed(wallet.chain_id, &self.payments)?;
        let payments: Vec<_> = addressed
            .iter()
            .map(|(address, amount)| destination(address, *amount))
            .collect();
        let mut paid = payments.clone();
        if makes_change(change.amount, payments.len()) {
            paid.push(change.clone());
        }
        // The payment ID an integrated address carries, as the wallet that
        // signs reads it: in the clear, which it encrypts.
        let mut extra = Vec::new();
        if let Some(id) = addressed
            .iter()
            .find_map(|(address, _)| address.payment_id())
        {
            ExtraField::Nonce(PaymentId::Encrypted(id).serialize())
                .write(&mut extra)
                .map_err(SendError::invalid)?;
        }
        Ok(UnsignedSet {
            transactions: vec![Construction {
                sources,
                change,
                outputs: paid,
                selected,
                extra,
                unlock_time: 0,
                flags: Construction::FLAGS,
                range_proof: Construction::RANGE_PROOF,
                bulletproof: Construction::BULLETPROOF,
                payments,
                account: self.account,
                addresses: addresses.into_iter().collect(),
            }],
            outputs,
        })
    }

    /// The transaction in `signed`, refused unless it is the one reviewed
    /// here as far as a view key shows it: the same outputs in the same
    /// rings, each signed for, the same fee, as many outputs, and the change
    /// back in the wallet. What it pays the recipients only the device that
    /// signed it can see.
    pub(crate) fn accept(
        &self,
        chain: Chain,
        keys: &ViewKeys,
        encryption_key: &[u8],
        signed: SignedSet,
    ) -> Result<AcceptedTransaction, SendError> {
        let plan = self.reviewed(chain, &keys.pair()?, encryption_key)?;
        let change = self.change(&plan)?;
        let another = || SendError::invalid("This file signs another transaction");
        let [signed_transaction] =
            <[SignedTransaction; 1]>::try_from(signed.transactions).map_err(|_| another())?;
        let transaction = signed_transaction.transaction;
        let message = transaction.signature_hash().ok_or_else(another)?;
        let Transaction::V2 {
            prefix,
            proofs: Some(proofs),
        } = &transaction
        else {
            return Err(another());
        };
        if proofs.rct_type() != RctType::ClsagBulletproofPlus {
            return Err(another());
        }
        let RctProofs {
            base,
            prunable:
                RctPrunable::Clsag {
                    clsags,
                    pseudo_outs,
                    bulletproof,
                },
        } = proofs
        else {
            return Err(another());
        };
        let outputs = self.payments.len() + usize::from(makes_change(change, self.payments.len()));
        if prefix.additional_timelock != Timelock::None
            || prefix.inputs.len() != plan.inputs.len()
            || prefix.outputs.len() != outputs
            || clsags.len() != plan.inputs.len()
            || pseudo_outs.len() != plan.inputs.len()
            || base.fee != self.fee
        {
            return Err(another());
        }
        // The plan names each input's key image in the plan's order.
        for ((input, clsag), pseudo_out) in prefix.inputs.iter().zip(clsags).zip(pseudo_outs) {
            let Input::ToKey {
                amount: None,
                key_offsets,
                key_image,
            } = input
            else {
                return Err(another());
            };
            let image = hex::encode(key_image.to_bytes());
            let planned = std::iter::zip(&self.input_key_images, &plan.inputs)
                .find(|(named, _)| **named == image)
                .map(|(_, planned)| planned.decoys())
                .filter(|decoys| decoys.offsets() == key_offsets)
                .ok_or_else(another)?;
            let ring = planned
                .ring()
                .iter()
                .map(|member| member.map(Point::compress))
                .collect();
            clsag
                .verify(ring, key_image, pseudo_out, &message)
                .map_err(|_| unsigned())?;
        }
        let mut spent: Vec<String> = key_images(&prefix.inputs).collect();
        spent.sort_unstable();
        spent.dedup();
        if spent.len() != plan.inputs.len() {
            return Err(another());
        }
        if !bulletproof.verify(&mut rand::rngs::OsRng, &base.commitments) {
            return Err(unsigned());
        }
        // What came back: the change, and any payment to that same address.
        let own = keys.address_at((self.account, 0))?;
        let view = keys.scalar()?;
        let tx_keys = proof::TransactionKeys::of(prefix)?;
        let derive = |key: &Key| {
            CompressedEdwardsY(*key)
                .decompress()
                .map(|key| (*view * key).mul_by_cofactor())
        };
        let additional: Vec<_> = tx_keys.additional.iter().map(derive).collect();
        let received = tx_keys
            .main
            .iter()
            .map(|main| proof::received(prefix, Some(base), derive(main), &additional, &own))
            .collect::<Result<Vec<_>, _>>()?;
        let to_self = addressed(chain, &self.payments)?
            .into_iter()
            .filter(|(address, _)| address.spend() == own.spend())
            .map(|(_, amount)| amount);
        let expected = total(to_self.chain([change]));
        if !received
            .into_iter()
            .any(|amounts| total(amounts) == expected)
        {
            return Err(SendError::invalid(
                "This transaction does not return the change to this wallet",
            ));
        }
        // The key images of its own outputs, which it can then spend without
        // asking for them.
        let returned = signed
            .returned
            .into_iter()
            .filter(|(key, image)| {
                proof::valid_key_image(image)
                    && prefix
                        .outputs
                        .iter()
                        .any(|output| output.key.to_bytes() == *key)
            })
            .map(|(key, image)| (hex::encode(key), hex::encode(image)))
            .collect();
        Ok(AcceptedTransaction {
            raw: hex::encode(transaction.serialize()),
            hash: hex::encode(transaction.hash()),
            returned,
        })
    }
}

fn unsigned() -> SendError {
    SendError::invalid("This file's transaction is not validly signed")
}

/// A signed transaction the view-only wallet took back.
pub(crate) struct AcceptedTransaction {
    pub raw: String,
    pub hash: String,
    /// The key and the key image, in hex, of each output it pays the wallet
    /// that the signer named.
    pub returned: Vec<(String, String)>,
}

// ── The wallet that holds the spend key ─────────────────────────────────

/// The keys of the wallet that signs, and the one-time secrets they give.
pub(crate) struct Signer<'a> {
    pub view: &'a ViewKeys,
    pub spend: &'a DalekScalar,
}

impl Signer<'_> {
    /// The key image of an output the view-only wallet found, and the
    /// output's one-time secret; refused where the output is not the
    /// wallet's.
    fn key_image(&self, output: &ExportedOutput) -> Result<(Key, DalekScalar), SendError> {
        let additional = own_additional(&output.additional_tx_keys, output.index_in_transaction);
        let offset = Receivers::of(self.view, [(output.account, output.address)])?
            .offset(
                &output.key,
                output.index_in_transaction,
                std::iter::once(&output.tx_key).chain(additional),
            )
            .ok_or_else(|| SendError::invalid("This file lists an output of another wallet"))?;
        let secret = self.spend + offset;
        Ok((proof::key_image(&output.key, &secret), secret))
    }

    /// The key images of the outputs in `file`, each signed as
    /// `export_key_images` signs it.
    pub(crate) fn key_images(&self, file: &[u8]) -> Result<SignedKeyImages, SendError> {
        let (account, exported) = read_outputs(file, &*self.view.scalar()?)?;
        if account != Account::of(&self.view.address) {
            return Err(SendError::invalid("These outputs belong to another wallet"));
        }
        let images = exported
            .outputs
            .iter()
            .map(|output| {
                let (image, secret) = self.key_image(output)?;
                let signature = proof::ring_sign(&image, &image, &[output.key], &secret, 0)?;
                Ok((image, signature[0]))
            })
            .collect::<Result<_, SendError>>()?;
        Ok(SignedKeyImages {
            offset: u32::try_from(exported.offset).map_err(SendError::invalid)?,
            account,
            images,
        })
    }

    /// Sign every transaction of `set`, each reviewed again, and say what
    /// the view-only wallet needs to spend what comes back.
    pub(crate) fn sign(
        &self,
        set: UnsignedSet,
    ) -> Result<(SignedSet, Vec<TransactionSecret>), SendError> {
        let mut signed = SignedSet {
            transactions: Vec::with_capacity(set.transactions.len()),
            key_images: self.known_images(&set)?,
            returned: Vec::new(),
        };
        let mut secrets = Vec::with_capacity(set.transactions.len());
        for construction in set.transactions {
            let reviewed = OfflineTransaction::of(self.view, &construction)?;
            let known = set
                .outputs
                .outputs
                .iter()
                .map(|output| (output.account, output.address))
                .chain([(0, 0), (construction.account, 0)]);
            let own = Receivers::of(self.view, known)?;
            let (transaction, secret) = reviewed.sign(self)?;
            let prefix = transaction.prefix();
            let tx_keys = proof::TransactionKeys::of(prefix)?;
            for (index, output) in (0u64..).zip(&prefix.outputs) {
                let key = output.key.to_bytes();
                if let Some(offset) = own.offset(&key, index, tx_keys.of_output(index)) {
                    let image = proof::key_image(&key, &(self.spend + offset));
                    signed.returned.push((key, image));
                }
            }
            let key_images = prefix
                .inputs
                .iter()
                .filter_map(|input| match input {
                    Input::ToKey { key_image, .. } => Some(key_image.to_bytes()),
                    Input::Gen(_) => None,
                })
                .collect();
            signed.transactions.push(SignedTransaction {
                transaction,
                fee: reviewed.fee,
                key_images,
                construction,
            });
            secrets.push(secret);
        }
        Ok((signed, secrets))
    }

    /// The key image of every output the view-only wallet holds, in its
    /// order. A file that starts past its first outputs leaves out those
    /// whose key images that wallet knows: then it needs none, unless what
    /// it spends is among the rest.
    fn known_images(&self, set: &UnsignedSet) -> Result<Vec<Key>, SendError> {
        let outputs = &set.outputs;
        if outputs.offset == 0 {
            return outputs
                .outputs
                .iter()
                .map(|output| Ok(self.key_image(output)?.0))
                .collect();
        }
        let unknown = set
            .transactions
            .iter()
            .flat_map(|transaction| &transaction.selected)
            .filter_map(|index| index.checked_sub(outputs.offset))
            .any(|index| {
                usize::try_from(index)
                    .ok()
                    .and_then(|index| outputs.outputs.get(index))
                    .is_none_or(|output| output.flags & ExportedOutput::KEY_IMAGE_KNOWN == 0)
            });
        if unknown {
            return Err(SendError::invalid(
                "Give the view-only wallet its outputs' key images first, then build this transaction again",
            ));
        }
        Ok(Vec::new())
    }
}

/// Of a transaction's additional keys, the one of its `index`th output.
fn own_additional(keys: &[Key], index: u64) -> Option<&Key> {
    keys.get(usize::try_from(index).ok()?)
}

/// Some of the wallet's addresses, as what an output's key is tried against.
struct Receivers {
    view: Zeroizing<DalekScalar>,
    addresses: Vec<((u32, u32), Key)>,
}

impl Receivers {
    fn of(
        keys: &ViewKeys,
        indexes: impl IntoIterator<Item = (u32, u32)>,
    ) -> Result<Self, SendError> {
        let indexes: std::collections::BTreeSet<_> = indexes.into_iter().collect();
        let addresses = indexes
            .into_iter()
            .map(|at| Ok((at, keys.address_at(at)?.spend().compress().to_bytes())))
            .collect::<Result<_, SendError>>()?;
        Ok(Self {
            view: keys.scalar()?,
            addresses,
        })
    }

    /// What the spend key gains for the one-time secret of the output
    /// `key`; `None` where it pays none of the addresses.
    fn offset<'a>(
        &self,
        key: &Key,
        index: u64,
        tx_keys: impl IntoIterator<Item = &'a Key>,
    ) -> Option<DalekScalar> {
        let (_, shared, at) = proof::derived_for(&self.view, key, index, tx_keys, &self.addresses)?;
        Some(shared + proof::subaddress_secret(&self.view, at))
    }
}

/// A transaction's ID and the keys it was made with, which prove what it
/// paid and which only the device that signed it has.
pub(crate) struct TransactionSecret {
    pub hash: String,
    /// The transaction key in hex, followed by each additional key where
    /// the transaction carries them.
    pub tx_key: Zeroizing<String>,
}

/// An unsigned transaction as the wallet that signs reads it, everything it
/// says of its own outputs, its change and its fee checked with the view
/// key.
pub(crate) struct OfflineTransaction {
    /// Whom it pays; an integrated address carries its payment ID.
    pub payments: Vec<(MoneroAddress, u64)>,
    pub fee: u64,
    /// What returns to the wallet.
    pub change: u64,
    /// The account it spends from and returns its change to.
    pub account: u32,
    inputs: Vec<OutputWithDecoys>,
}

impl OfflineTransaction {
    /// Review `construction`, refused where it is not a transaction of this
    /// wallet, or not one the network and Spectra make.
    pub(crate) fn of(keys: &ViewKeys, construction: &Construction) -> Result<Self, SendError> {
        if construction.flags != Construction::FLAGS
            || construction.range_proof != Construction::RANGE_PROOF
            || construction.bulletproof != Construction::BULLETPROOF
            || construction.unlock_time != 0
        {
            return Err(SendError::invalid(
                "This Monero transaction is of a kind Spectra does not sign",
            ));
        }
        let account = construction.account;
        let own = Receivers::of(
            keys,
            construction
                .addresses
                .iter()
                .map(|address| (account, *address)),
        )?;
        let inputs = construction
            .sources
            .iter()
            .map(|source| input(source, &own))
            .collect::<Result<Vec<_>, _>>()?;
        let mut spent: Vec<Key> = inputs
            .iter()
            .map(|input| input.key().compress().to_bytes())
            .collect();
        spent.sort_unstable();
        spent.dedup();
        let not_consistent =
            || SendError::invalid("This Monero transaction does not state its own amounts");
        if spent.is_empty() || spent.len() != inputs.len() || construction.payments.is_empty() {
            return Err(not_consistent());
        }
        // What it pays is what it says it pays, and its change.
        let change = &construction.change;
        let mut stated = construction.payments.clone();
        if makes_change(change.amount, stated.len()) {
            stated.push(change.clone());
        }
        let mut outputs = construction.outputs.clone();
        let order = |destination: &Destination| {
            (
                destination.account.spend,
                destination.account.view,
                destination.amount,
                destination.subaddress,
            )
        };
        stated.sort_by_key(order);
        outputs.sort_by_key(order);
        if !std::iter::zip(&stated, &outputs).all(|(a, b)| order(a) == order(b))
            || stated.len() != outputs.len()
        {
            return Err(not_consistent());
        }
        if change.amount > 0 {
            let own = keys.address_at((account, 0))?;
            if change.account != Account::of(&own) || change.subaddress != own.is_subaddress() {
                return Err(SendError::invalid(
                    "This Monero transaction does not return its change to this wallet",
                ));
            }
        }
        let held = total(inputs.iter().map(|input| input.commitment().amount));
        let paid = total(outputs.iter().map(|output| output.amount));
        let fee = held
            .zip(paid)
            .and_then(|(held, paid)| held.checked_sub(paid))
            .filter(|fee| *fee > 0)
            .ok_or_else(not_consistent)?;
        Ok(Self {
            payments: payments(keys, construction)?,
            fee,
            change: change.amount,
            account,
            inputs,
        })
    }

    /// Sign it, with keys no other device has.
    fn sign(&self, signer: &Signer<'_>) -> Result<(Transaction, TransactionSecret), SendError> {
        let outgoing = Zeroizing::new(rand::random::<[u8; 32]>());
        // Nothing comes back: the fee is all the payments leave, and where a
        // second output has to be made it goes to the wallet.
        let change = if makes_change(self.change, self.payments.len()) {
            Change::new(signer.view.pair()?, SubaddressIndex::new(self.account, 0))
        } else {
            Change::fingerprintable(None)
        };
        // The fee the file states, whatever the transaction weighs under it.
        let fee_rate = FeeRate::new(1, self.fee)
            .ok_or_else(|| SendError::Internal("Monero fee rate".into()))?;
        let unsigned = SignableTransaction::new(
            RctType::ClsagBulletproofPlus,
            outgoing.clone(),
            self.inputs.clone(),
            self.payments.clone(),
            change,
            Vec::new(),
            fee_rate,
        )
        .map_err(super::monero_local::refusal)?;
        let spend = Zeroizing::new(Scalar::from(*signer.spend));
        let transaction = unsigned
            .sign(&mut rand::rngs::OsRng, &spend)
            .map_err(SendError::invalid)?;
        let fee = match &transaction {
            Transaction::V2 {
                proofs: Some(proofs),
                ..
            } => proofs.base.fee,
            _ => 0,
        };
        if fee != self.fee {
            return Err(SendError::invalid(
                "This Monero transaction's fee is too low for its size",
            ));
        }
        let additional = proof::TransactionKeys::of(transaction.prefix())?
            .additional
            .len();
        let mut tx_key = Zeroizing::new(String::new());
        for key in TransactionKeys::new(
            &outgoing,
            self.inputs
                .iter()
                .map(|input| (input.key(), input.commitment().commit()))
                .collect(),
        )
        .take(1 + additional)
        {
            tx_key.push_str(&hex::encode(
                Zeroizing::new((*key).into().to_bytes()).as_slice(),
            ));
        }
        let hash = hex::encode(transaction.hash());
        Ok((transaction, TransactionSecret { hash, tx_key }))
    }
}

/// The output `source` spends, in its ring, with what the spend key gains
/// for its secret.
fn input(source: &Source, own: &Receivers) -> Result<OutputWithDecoys, SendError> {
    let not_a_ring = || SendError::invalid("Not a valid Monero ring");
    let real = usize::try_from(source.real)
        .ok()
        .and_then(|real| source.ring.get(real))
        .ok_or_else(not_a_ring)?;
    let mask = Option::<DalekScalar>::from(DalekScalar::from_canonical_bytes(source.mask))
        .ok_or_else(not_a_ring)?;
    let commitment = Commitment::new(Scalar::from(mask), source.amount);
    if !source.ringct
        || source.ring.len() != usize::from(RING)
        || !source.ring.is_sorted_by(|a, b| a.0 < b.0)
        || real.2 != commitment.commit().compress().to_bytes()
    {
        return Err(not_a_ring());
    }
    let additional = own_additional(&source.additional_tx_keys, source.index_in_transaction);
    let offset = own
        .offset(
            &real.1,
            source.index_in_transaction,
            std::iter::once(&source.tx_key).chain(additional),
        )
        .ok_or_else(|| {
            SendError::invalid("This Monero transaction spends an output of another wallet")
        })?;
    let mut offsets = Vec::with_capacity(source.ring.len());
    let mut ring = Vec::with_capacity(source.ring.len());
    let mut last = 0;
    for (position, key, commitment) in &source.ring {
        offsets.push(position - last);
        last = *position;
        let member = point(key).zip(point(commitment)).ok_or_else(not_a_ring)?;
        ring.push([member.0, member.1]);
    }
    let real_index = u8::try_from(source.real).map_err(SendError::invalid)?;
    let decoys = Decoys::new(offsets, real_index, ring).ok_or_else(not_a_ring)?;
    // As `OutputWithDecoys::write` writes one.
    let mut bytes = Zeroizing::new(real.1.to_vec());
    bytes.extend(offset.to_bytes());
    commitment
        .write(&mut *bytes)
        .and_then(|()| decoys.write(&mut *bytes))
        .map_err(SendError::invalid)?;
    OutputWithDecoys::read(&mut bytes.as_slice()).map_err(SendError::invalid)
}

/// Whom `construction` pays, by the addresses its keys spell: what it says
/// was typed is not read.
fn payments(
    keys: &ViewKeys,
    construction: &Construction,
) -> Result<Vec<(MoneroAddress, u64)>, SendError> {
    let id = payment_id(&construction.extra)?;
    let integrated = construction.payments.iter().any(|paid| paid.integrated);
    let unreadable =
        || SendError::invalid("This Monero transaction names a recipient that cannot be read");
    if !integrated && id.is_some_and(|id| id != [0; 8]) {
        return Err(unreadable());
    }
    let network = keys.address.network();
    construction
        .payments
        .iter()
        .map(|paid| {
            let kind = match (paid.integrated, paid.subaddress) {
                (true, false) => AddressType::LegacyIntegrated(id.ok_or_else(unreadable)?),
                (false, true) => AddressType::Subaddress,
                (false, false) => AddressType::Legacy,
                (true, true) => return Err(unreadable()),
            };
            let (spend, view) = point(&paid.account.spend)
                .zip(point(&paid.account.view))
                .ok_or_else(unreadable)?;
            // Read back from its text, as a typed address is checked.
            let address = MoneroAddress::new(network, kind, spend, view).to_string();
            let address = MoneroAddress::from_str(network, &address).map_err(|_| unreadable())?;
            Ok((address, paid.amount))
        })
        .collect()
}

/// The short payment ID a transaction's extra holds in the clear before it
/// is signed. Its transaction keys are made anew; anything else in it is
/// refused, since the transaction signed here would not carry it.
fn payment_id(extra: &[u8]) -> Result<Option<[u8; 8]>, SendError> {
    let refused =
        || SendError::invalid("This Monero transaction carries data Spectra does not sign");
    let mut rest = extra;
    let mut id = None;
    while !rest.is_empty() {
        match ExtraField::read(&mut rest).map_err(|_| refused())? {
            ExtraField::PublicKey(_) | ExtraField::PublicKeys(_) => {}
            ExtraField::Nonce(nonce) if id.is_none() => {
                let mut nonce = nonce.as_slice();
                match PaymentId::read(&mut nonce) {
                    Ok(PaymentId::Encrypted(read)) if nonce.is_empty() => id = Some(read),
                    _ => return Err(refused()),
                }
            }
            _ => return Err(refused()),
        }
    }
    Ok(id)
}

#[cfg(test)]
#[path = "tests/monero_offline.rs"]
mod tests;
