//! A Monero send whose spend key never meets the network: a view-only
//! wallet builds it and submits it, and a wallet that holds the spend key
//! signs it on a device of its own. What passes between the two are
//! monero-wallet-cli's files, so either side can be that wallet instead.
use super::*;
use crate::derivation::monero::ViewKeys;
use crate::send::monero_files as files;
use crate::send::monero_local;
use crate::send::monero_offline::{self, OfflineTransaction, Signer};
use crate::send::payload::{PreparedSubmission, SignedPayload};
use crate::send::stages::{PreparedPayload, SendArtifact, SendStage, StoredSend};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// A transaction another wallet asks this one to sign.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MoneroOfflineTransaction {
    /// The account it spends from and returns its change to.
    pub account: u32,
    /// Whom it pays, amounts as exact decimals of XMR.
    pub payments: Vec<crate::send::SendPayment>,
    /// The network fee, an exact decimal of XMR.
    pub fee: String,
    /// What returns to the wallet, an exact decimal of XMR.
    pub change: String,
}

/// What an unsigned file asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MoneroOfflineReview {
    /// The file's fingerprint: signing asks for it, so nothing but the file
    /// reviewed is signed.
    pub review_digest: String,
    pub transactions: Vec<MoneroOfflineTransaction>,
}

/// A transaction signed for another wallet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MoneroOfflineSignature {
    pub txid: String,
    /// Its transaction key, followed by each additional key where it carries
    /// them, as monero-wallet-cli's `check_tx_key` takes it: the proof of
    /// what it paid, which only the device that signed it has and which
    /// Spectra does not keep.
    pub tx_key: String,
}

/// The signed file, for the wallet that asked, and what it holds.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MoneroOfflineSigned {
    pub file: Vec<u8>,
    pub transactions: Vec<MoneroOfflineSignature>,
}

fn digest(file: &[u8]) -> String {
    hex::encode(Sha256::digest(file))
}

fn prepared_monero(
    stored: &StoredSend,
) -> Result<&monero_local::PreparedMoneroTransaction, SpectraBridgeError> {
    match &stored.prepared {
        PreparedPayload::Monero(prepared) => Ok(prepared),
        _ => Err(SpectraBridgeError::invalid(
            "This is not a Monero transaction",
        )),
    }
}

/// What `prepared` spends where the send `stored` replaces an earlier one,
/// which holds the same outputs.
fn cancelled<'a>(
    stored: &StoredSend,
    prepared: &'a monero_local::PreparedMoneroTransaction,
) -> &'a [String] {
    if stored.replaces_transaction() {
        &prepared.input_key_images
    } else {
        &[]
    }
}

impl WalletService {
    /// The view keys of a wallet that holds nothing else; one that holds its
    /// spend key signs its own sends.
    async fn view_only_monero_keys(
        &self,
        wallet_id: &str,
    ) -> Result<(Chain, ViewKeys), SpectraBridgeError> {
        if !self.stored_wallet(wallet_id).await?.is_watch_only() {
            return Err(SpectraBridgeError::invalid(
                "This Monero wallet holds its spend key and signs its own sends",
            ));
        }
        let (chain, keys) = self.monero_keys(wallet_id, None, false).await?;
        Ok((chain, keys.view))
    }

    /// The keys of a wallet that signs for its view-only copy.
    async fn offline_monero_keys(
        &self,
        wallet_id: &str,
        password: Option<&str>,
    ) -> Result<(ViewKeys, Zeroizing<curve25519_dalek::scalar::Scalar>), SpectraBridgeError> {
        let refused = || {
            SpectraBridgeError::invalid("A view-only Monero wallet holds no spend key to sign with")
        };
        if self.stored_wallet(wallet_id).await?.is_watch_only() {
            return Err(refused());
        }
        let (_, keys) = self.monero_keys(wallet_id, password, true).await?;
        Ok((keys.view, keys.spend.ok_or_else(refused)?))
    }

    /// The stored send `id`, built by a view-only Monero wallet and not
    /// signed yet.
    async fn unsigned_monero(&self, id: String) -> Result<StoredSend, SpectraBridgeError> {
        let stored = self.load_send_artifact(id).await?;
        prepared_monero(&stored)?;
        if stored.view.stage != SendStage::Prepared {
            return Err(SpectraBridgeError::invalid(
                "This transaction is already signed",
            ));
        }
        crate::send::scanned_payment::refuse_expired(
            stored.request.expires_at,
            crate::store::now_unix() as u64,
        )?;
        Ok(stored)
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// The outputs a view-only wallet has found, as monero-wallet-cli's
    /// `export_outputs all` writes them: what the wallet that holds the
    /// spend key makes their key images from. The wallet must be synced.
    pub async fn export_monero_outputs(
        &self,
        wallet_id: String,
    ) -> Result<Vec<u8>, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let (_, keys) = this.view_only_monero_keys(&wallet_id).await?;
            let (_, wallet, _) = this.load_monero(&wallet_id).await?;
            let outputs = monero_offline::exported(&wallet)?;
            Ok(files::write_outputs(
                files::Account::of(&keys.address),
                &outputs,
                &*keys.scalar()?,
            ))
        })
        .await
    }

    /// The key images of the outputs in `outputs`, an `export_outputs` file,
    /// as monero-wallet-cli's `export_key_images` writes them. It needs the
    /// spend key and no network.
    pub async fn export_monero_key_images(
        &self,
        wallet_id: String,
        outputs: Vec<u8>,
        password: Option<String>,
    ) -> Result<Vec<u8>, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let password = password.map(Zeroizing::new);
            let (view, spend) = this
                .offline_monero_keys(&wallet_id, password.as_ref().map(|p| p.as_str()))
                .await?;
            let signer = Signer {
                view: &view,
                spend: &spend,
            };
            let images = signer.key_images(&outputs)?;
            Ok(files::write_key_images(&images, &*view.scalar()?))
        })
        .await
    }

    /// The stored send `id` of a view-only wallet as the file
    /// monero-wallet-cli calls `unsigned_monero_tx`, for the wallet that
    /// holds the spend key to review and sign.
    pub async fn export_monero_unsigned(&self, id: String) -> Result<Vec<u8>, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let stored = this.unsigned_monero(id).await?;
            let prepared = prepared_monero(&stored)?;
            let wallet_id = &stored.view.wallet_id;
            let (_, keys) = this.view_only_monero_keys(wallet_id).await?;
            let (_, wallet, key) = this
                .load_monero_but(wallet_id, cancelled(&stored, prepared))
                .await?;
            Ok(prepared
                .unsigned(&wallet, &keys, &key)?
                .write(&*keys.scalar()?))
        })
        .await
    }

    /// What the unsigned file of this wallet's view-only copy asks for, read
    /// with the view key and no network. Each output it spends, its change
    /// and its fee are checked; a file that is not this wallet's is refused.
    pub async fn review_monero_unsigned(
        &self,
        wallet_id: String,
        file: Vec<u8>,
    ) -> Result<MoneroOfflineReview, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let (chain, keys) = this.monero_keys(&wallet_id, None, false).await?;
            let keys = keys.view;
            let set = files::UnsignedSet::read(&file, &*keys.scalar()?)?;
            let decimals = u32::from(chain.native_decimals());
            let xmr = |amount: u64| crate::amount::decimal::from_units(amount.into(), decimals);
            let transactions = set
                .transactions
                .iter()
                .map(|construction| {
                    let read = OfflineTransaction::of(&keys, construction)?;
                    Ok(MoneroOfflineTransaction {
                        account: read.account,
                        payments: read
                            .payments
                            .iter()
                            .map(|(address, amount)| crate::send::SendPayment {
                                address: address.to_string(),
                                amount: xmr(*amount),
                                memo: None,
                            })
                            .collect(),
                        fee: xmr(read.fee),
                        change: xmr(read.change),
                    })
                })
                .collect::<Result<Vec<_>, SpectraBridgeError>>()?;
            if transactions.is_empty() {
                return Err(SpectraBridgeError::invalid(
                    "This file holds no transaction to sign",
                ));
            }
            Ok(MoneroOfflineReview {
                review_digest: digest(&file),
                transactions,
            })
        })
        .await
    }

    /// Sign the unsigned file whose review gave `review_digest`, with no
    /// network: the file the view-only wallet submits, which
    /// monero-wallet-cli calls `signed_monero_tx`.
    pub async fn sign_monero_unsigned(
        &self,
        wallet_id: String,
        file: Vec<u8>,
        review_digest: String,
        password: Option<String>,
    ) -> Result<MoneroOfflineSigned, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let password = password.map(Zeroizing::new);
            if digest(&file) != review_digest {
                return Err(SpectraBridgeError::invalid(
                    "This is not the file that was reviewed",
                ));
            }
            let (view, spend) = this
                .offline_monero_keys(&wallet_id, password.as_ref().map(|p| p.as_str()))
                .await?;
            let scan = view.scalar()?;
            let set = files::UnsignedSet::read(&file, &scan)?;
            let signer = Signer {
                view: &view,
                spend: &spend,
            };
            let (signed, secrets) = signer.sign(set)?;
            Ok(MoneroOfflineSigned {
                file: signed.write(&scan),
                transactions: secrets
                    .into_iter()
                    .map(|secret| MoneroOfflineSignature {
                        txid: secret.hash,
                        tx_key: secret.tx_key.to_string(),
                    })
                    .collect(),
            })
        })
        .await
    }

    /// Take back the stored send `id` as another device signed it, from the
    /// `signed_monero_tx` file: refused unless it signs what was reviewed
    /// here, from outputs the wallet still holds. It is then a signed send
    /// like any other, and `broadcast_send` submits it.
    pub async fn import_monero_signed(
        &self,
        id: String,
        file: Vec<u8>,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let mut stored = this.unsigned_monero(id).await?;
            let wallet_id = stored.view.wallet_id.clone();
            let (chain, keys) = this.view_only_monero_keys(&wallet_id).await?;
            let set = files::SignedSet::read(&file, &*keys.scalar()?)?;
            let _guard = this.lock_sender(chain, &keys.address.to_string()).await?;
            let reservations = stored.reservations()?;
            this.refuse_unresolved_repeat(&stored, &reservations)
                .await?;
            let prepared = prepared_monero(&stored)?;
            let scan = monero_local::ScanKeys {
                view: keys,
                spend: None,
            };
            let (wallet, key) = this
                .synced_monero(&wallet_id, cancelled(&stored, prepared), &scan)
                .await?;
            prepared.refuse_unavailable(&wallet)?;
            let accepted = prepared.accept(chain, &scan.view, &key, set)?;
            this.keep_monero_key_images(&wallet_id, accepted.returned)
                .await?;
            let submission = PreparedSubmission {
                payload: SignedPayload::Hex(accepted.raw),
                transaction_hash: Some(accepted.hash),
                nonce: None,
            };
            this.store_signed(&mut stored, submission, &reservations)
                .await?;
            Ok(stored.view)
        })
        .await
    }
}

#[cfg(test)]
#[path = "tests/monero_offline.rs"]
mod tests;
