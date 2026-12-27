//! Core-owned local Monero sync cache and send preparation.
use super::*;
use crate::send::monero_local::{self, LocalWallet, PreparedMoneroTransaction};
use ::monero_wallet::address::MoneroAddress;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct MoneroSyncStatus {
    pub wallet_id: String,
    pub scanned_height: u64,
    pub target_height: u64,
    pub unlocked_piconeros: u64,
    pub complete: bool,
    /// Whether the wallet sees what it spends: it holds its spend key, or
    /// it is view-only and has imported the key image of every output it
    /// has found. Without an output's key image its spend is not seen, so
    /// the output still counts in the balance.
    pub spends_known: bool,
    /// Each account an output arrived in, with its highest address index
    /// one arrived at: what the scan watches wallet2's lookahead past.
    pub used_subaddresses: Vec<MoneroSubaddress>,
}

/// A Monero subaddress index: account, then address within it; `(0, 0)` is
/// the primary address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct MoneroSubaddress {
    pub account: u32,
    pub address: u32,
}

fn status(
    wallet: &LocalWallet,
    spends_known: bool,
) -> Result<MoneroSyncStatus, SpectraBridgeError> {
    Ok(MoneroSyncStatus {
        wallet_id: wallet.wallet_id.clone(),
        scanned_height: wallet.next_height,
        target_height: wallet.target_height,
        unlocked_piconeros: wallet.balance()?,
        complete: wallet.target_height > 0 && wallet.next_height >= wallet.target_height,
        spends_known: spends_known || wallet.outputs.iter().all(|o| o.key_image.is_some()),
        used_subaddresses: wallet
            .used_subaddresses
            .iter()
            .map(|(&account, &address)| MoneroSubaddress { account, address })
            .collect(),
    })
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    pub async fn monero_sync_status(
        &self,
        wallet_id: String,
    ) -> Result<Option<MoneroSyncStatus>, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let state = this.app_state().await;
            let wallet = state
                .wallets
                .iter()
                .find(|w| w.id == wallet_id)
                .ok_or_else(|| SpectraBridgeError::failure("Wallet removed"))?;
            let chain = wallet.chain_id;
            if chain.mainnet_counterpart() != Chain::Monero {
                return Ok(None);
            }
            let spends_known = !wallet.is_watch_only();
            if !matches!(
                this.monero_cache(&wallet_id, chain).await?,
                Some((_, Some(_), _))
            ) {
                // Not scanned yet: the scan will start at the restore height
                // the wallet was imported with.
                return Ok(Some(MoneroSyncStatus {
                    wallet_id,
                    scanned_height: wallet.restore_height.unwrap_or(0),
                    target_height: 0,
                    unlocked_piconeros: 0,
                    complete: false,
                    spends_known,
                    used_subaddresses: Vec::new(),
                }));
            }
            let (_, cached, _) = this.load_monero(&wallet_id).await?;
            Ok(Some(status(&cached, spends_known)?))
        })
        .await
    }

    /// Bounded, durable scan batch. Both shells can await batches until complete;
    /// cancellation between batches loses no progress. No key is sent to a server.
    /// The first batch starts at the restore height the wallet was imported
    /// with, which nothing changes afterwards. A view-only wallet scans with
    /// its view key alone and takes no password; a signing wallet unseals its
    /// spend key, which the key images of what it spends need.
    pub async fn sync_monero_wallet(
        &self,
        wallet_id: String,
        password: Option<String>,
    ) -> Result<MoneroSyncStatus, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let password = password.map(Zeroizing::new);
            let wallet = this.stored_wallet(&wallet_id).await?;
            let chain = wallet.chain_id;
            let restore_height = wallet.restore_height.unwrap_or(0);
            chain.monero_network_name()?;
            let address = wallet
                .address_on(chain)
                .ok_or_else(|| SpectraBridgeError::failure("Monero wallet has no address"))?
                .to_string();
            let spends_known = !wallet.is_watch_only();
            let keys = if spends_known {
                let signer = this
                    .resolve_send_identity(chain, &wallet_id, password.as_ref().map(|p| p.as_str()))
                    .await?;
                let keys = monero_local::ScanKeys::signing(chain, &signer.private_key_hex)?;
                // A wallet copied from another network's phrase first meets
                // its view key here.
                crate::secrets::wallet::store_scan_key(
                    &*this.secrets()?,
                    &wallet_id,
                    &hex::encode(*keys.view.view),
                )?;
                keys
            } else {
                monero_local::ScanKeys {
                    view: this
                        .monero_view_keys(&wallet_id, chain, &address)?
                        .ok_or_else(|| SpectraBridgeError::failure("Monero view key missing"))?,
                    spend: None,
                }
            };
            if keys.view.address.to_string() != address {
                return Err(SpectraBridgeError::failure(
                    "Monero keys do not belong to the wallet's address",
                ));
            }
            let _guard = this.lock_sender(chain, &address).await?;
            let (revision, scanned) = match this.monero_cache(&wallet_id, chain).await? {
                Some((revision, scanned, _)) => (Some(revision), scanned),
                None => (None, None),
            };
            let key = cache_key(&wallet_id, keys.view.view.as_slice());
            let mut cached = scanned.unwrap_or_else(|| LocalWallet {
                wallet_id: wallet_id.clone(),
                chain_id: chain,
                sender: address.clone(),
                restore_height,
                next_height: restore_height,
                timestamps: Vec::new(),
                last_hash: None,
                target_height: 0,
                outputs: Vec::new(),
                transfers: Vec::new(),
                used_subaddresses: Default::default(),
                pool: Vec::new(),
                in_use: Vec::new(),
                imported_key_images: Default::default(),
            });
            if cached.sender != address {
                return Err(cache_mismatch());
            }
            let daemons = this.monero_daemons(chain).await?;
            let handed_out = this.monero_handed_out(&wallet_id, chain).await?;
            monero_local::scan(&mut cached, &daemons, &keys, handed_out).await?;
            this.save_monero(revision, &cached, &key).await?;
            this.rotate_monero_receive(&wallet_id, chain, &cached)
                .await?;
            this.hold_signed_monero(&mut cached, &[]).await?;
            status(&cached, spends_known)
        })
        .await
    }
}
fn cache_mismatch() -> SpectraBridgeError {
    SpectraBridgeError::failure("Monero scan cache identity mismatch")
}
pub(crate) fn cache_key(wallet_id: &str, view: &[u8]) -> Zeroizing<Vec<u8>> {
    let mut hash = Sha256::new();
    hash.update(b"Spectra Monero local cache v1");
    hash.update(wallet_id.as_bytes());
    hash.update(view);
    Zeroizing::new(hash.finalize().to_vec())
}
impl WalletService {
    /// The wallet's scan keys from its stored view key and primary address;
    /// `None` until the view key is stored.
    pub(super) fn monero_view_keys(
        &self,
        wallet_id: &str,
        chain: Chain,
        address: &str,
    ) -> Result<Option<crate::derivation::monero::ViewKeys>, SpectraBridgeError> {
        let Some(view) = crate::secrets::wallet::load_scan_key(&*self.secrets()?, wallet_id)?
        else {
            return Ok(None);
        };
        Ok(Some(crate::derivation::monero::view_keys(
            chain, address, &view,
        )?))
    }

    /// The highest account-0 address index the wallet has handed out.
    async fn monero_handed_out(
        &self,
        wallet_id: &str,
        chain: Chain,
    ) -> Result<u32, SpectraBridgeError> {
        let reserved = self
            .keypool_state(wallet_id.to_string(), chain)
            .await?
            .reserved_receive_index
            .unwrap_or(0);
        Ok(u32::try_from(reserved).unwrap_or(0))
    }

    /// Move the receive address past one an output has arrived at, so the
    /// next payer gets a fresh subaddress.
    async fn rotate_monero_receive(
        &self,
        wallet_id: &str,
        chain: Chain,
        wallet: &LocalWallet,
    ) -> Result<(), SpectraBridgeError> {
        if let Some(&used) = wallet.used_subaddresses.get(&0) {
            self.advance_receive_past(wallet_id.to_string(), chain, i64::from(used))
                .await?;
        }
        Ok(())
    }

    /// Account 0's address at the wallet's reserved receive index: its
    /// primary address until an output arrives there, then the next
    /// subaddress. `None` until the view key is stored.
    pub(super) async fn monero_receive_address(
        &self,
        wallet_id: &str,
        chain: Chain,
        primary: &str,
        reserve: bool,
    ) -> Result<Option<String>, SpectraBridgeError> {
        let Some(keys) = self.monero_view_keys(wallet_id, chain, primary)? else {
            return Ok(None);
        };
        let index = if reserve {
            self.reserve_receive_index(wallet_id.to_string(), chain, 0)
                .await?
        } else {
            self.keypool_state(wallet_id.to_string(), chain)
                .await?
                .reserved_receive_index
                .unwrap_or(0)
        };
        let index = u32::try_from(index)
            .map_err(|_| SpectraBridgeError::failure("receive index is out of range"))?;
        let address = crate::derivation::monero::subaddress(&keys, 0, index)?;
        if reserve {
            self.register_owned_address(
                wallet_id.to_string(),
                chain,
                address.clone(),
                None,
                Some(crate::wallet_db::AddressBranch::Receive),
                Some(i64::from(index)),
            )
            .await?;
        }
        Ok(Some(address))
    }

    pub(super) async fn monero_history(
        &self,
        chain: Chain,
        address: &str,
    ) -> Result<Vec<crate::api::history_page::HistoryEntry>, SpectraBridgeError> {
        use crate::api::history_page::{HistoryAmount, HistoryEntry, HistoryOutcome};
        let state = self.app_state().await;
        let owner = state
            .wallets
            .iter()
            .find(|w| w.chain_id == chain && w.address_on(chain) == Some(address))
            .ok_or_else(|| {
                SpectraBridgeError::failure("Monero history requires an owned local wallet")
            })?;
        let (_, wallet, _) = self.load_monero(&owner.id).await?;
        if wallet.next_height < wallet.target_height {
            return Err(SpectraBridgeError::failure(
                "Finish Monero sync before reading history",
            ));
        }
        // A transaction in the pool is pending, and has no block yet. The
        // chain names no counterparty: a send's recipient is the one its
        // record holds.
        let confirmed = wallet.transfers.iter().map(|transfer| {
            (
                transfer,
                HistoryOutcome::Confirmed,
                i64::try_from(transfer.block_height).ok(),
            )
        });
        let pending = wallet
            .pool
            .iter()
            .filter(|held| !wallet.transfers.iter().any(|t| t.txid == held.txid))
            .map(|transfer| (transfer, HistoryOutcome::Pending, None));
        Ok(confirmed
            .chain(pending)
            .map(|(transfer, outcome, block_height)| HistoryEntry {
                txid: transfer.txid.clone(),
                contract: None,
                amount: HistoryAmount::Units(transfer.amount_piconeros.into()),
                incoming: transfer.is_incoming,
                outcome,
                block_height,
                timestamp: Some(transfer.timestamp as f64),
                counterparty: String::new(),
            })
            .collect())
    }
    /// The daemons on `chain`'s network, built in or added, of two servers
    /// at least or of the only one there is: what one states of the chain
    /// is believed once another states the same.
    pub(super) async fn monero_daemons(
        &self,
        chain: Chain,
    ) -> Result<Vec<String>, SpectraBridgeError> {
        let configured = self
            .configured_chain_endpoints(
                chain,
                &[EndpointCapability::Verification, EndpointCapability::Fee],
            )
            .await;
        Ok(self
            .network_checks
            .admit_two(chain, configured)
            .await?
            .into_iter()
            .map(|endpoint| endpoint.url)
            .collect())
    }
    /// The wallet as its last scan left it, less what this device has
    /// signed away since.
    pub(super) async fn load_monero(
        &self,
        wallet_id: &str,
    ) -> Result<(u64, LocalWallet, Zeroizing<Vec<u8>>), SpectraBridgeError> {
        self.load_monero_but(wallet_id, &[]).await
    }

    /// [`Self::load_monero`], where the sends this device signed that spend
    /// one of `cancelled`'s key images hold nothing: their cancel spends the
    /// same.
    pub(super) async fn load_monero_but(
        &self,
        wallet_id: &str,
        cancelled: &[String],
    ) -> Result<(u64, LocalWallet, Zeroizing<Vec<u8>>), SpectraBridgeError> {
        let owner = self.stored_wallet(wallet_id).await?;
        let chain = owner.chain_id;
        let Some((revision, Some(mut wallet), key)) = self.monero_cache(wallet_id, chain).await?
        else {
            return Err(SpectraBridgeError::failure("Sync this Monero wallet first"));
        };
        if owner.address_on(chain) != Some(wallet.sender.as_str()) {
            return Err(cache_mismatch());
        }
        self.hold_signed_monero(&mut wallet, cancelled).await?;
        Ok((revision, wallet, key))
    }

    /// What the wallet's last scan saved, its revision and the key that
    /// seals it; `None` before the first scan. The wallet is `None` where
    /// the cache is not one this build reads: the next scan starts over.
    async fn monero_cache(
        &self,
        wallet_id: &str,
        chain: Chain,
    ) -> Result<Option<(u64, Option<LocalWallet>, Zeroizing<Vec<u8>>)>, SpectraBridgeError> {
        let Some((revision, payload)) = crate::wallet_db::scan_cache_load(
            self.bound_database().await?.as_ref(),
            wallet_id,
            chain,
        )?
        else {
            return Ok(None);
        };
        let view = crate::secrets::wallet::load_scan_key(&*self.secrets()?, wallet_id)?
            .ok_or_else(|| SpectraBridgeError::failure("This Monero wallet has no view key"))?;
        let view = Zeroizing::new(hex::decode(view.as_str())?);
        if view.len() != 32 {
            return Err(SpectraBridgeError::failure("Invalid Monero local view key"));
        }
        let key = cache_key(wallet_id, &view);
        let plaintext = Zeroizing::new(crate::secrets::seed_envelope::decrypt(
            payload.as_bytes(),
            &key,
        )?);
        let wallet = serde_json::from_str::<LocalWallet>(&plaintext).ok();
        if wallet
            .as_ref()
            .is_some_and(|wallet| wallet.wallet_id != wallet_id || wallet.chain_id != chain)
        {
            return Err(cache_mismatch());
        }
        Ok(Some((revision, wallet, key)))
    }
    pub(super) async fn save_monero(
        &self,
        revision: Option<u64>,
        wallet: &LocalWallet,
        key: &[u8],
    ) -> Result<(), SpectraBridgeError> {
        let plain = Zeroizing::new(serde_json::to_vec(wallet)?);
        let encrypted = String::from_utf8(crate::secrets::seed_envelope::encrypt(&plain, key)?)
            .map_err(SpectraBridgeError::failure)?;
        let _writer = self.state_writer.lock().await;
        let state = self.wallet_state.read().await;
        if !state
            .wallets
            .iter()
            .any(|w| w.id == wallet.wallet_id && w.chain_id == wallet.chain_id)
        {
            return Err(SpectraBridgeError::failure(
                "Wallet removed during Monero sync",
            ));
        }
        crate::wallet_db::scan_cache_save(
            self.bound_database().await?.as_ref(),
            &wallet.wallet_id,
            wallet.chain_id,
            revision,
            &encrypted,
        )?;
        Ok(())
    }
    /// Add what the sends this device signed spend to what the pool's
    /// transactions do: a daemon may hold one this one's pool lacks. A
    /// discarded send's outputs are free at the next load, since the scan
    /// saves what it found alone. A send that spends one of `cancelled`'s
    /// key images holds nothing.
    async fn hold_signed_monero(
        &self,
        wallet: &mut LocalWallet,
        cancelled: &[String],
    ) -> Result<(), SpectraBridgeError> {
        let chain = wallet.chain_id;
        let db = self.bound_database().await?;
        let id = wallet.wallet_id.clone();
        let signed = tokio::task::spawn_blocking(move || {
            crate::wallet_db::signed_sends_for_wallet(&db, chain, &id)
        })
        .await??;
        for stored in signed {
            if let crate::send::stages::PreparedPayload::Monero(prepared) = stored.prepared
                && !prepared
                    .input_key_images
                    .iter()
                    .any(|image| cancelled.contains(image))
            {
                wallet.in_use.extend(prepared.input_key_images);
            }
        }
        Ok(())
    }

    /// A Monero send's quote at `priority`, from the synced wallet, for its
    /// recipient and each of `further` ([`monero_local::quote`]).
    pub(super) async fn preview_monero_send(
        &self,
        chain: Chain,
        wallet_id: &str,
        amount: &str,
        destination: &str,
        priority: crate::send::FeePriority,
        further: &[crate::send::SendPayment],
    ) -> Result<crate::send::preview_types::SendPreview, SpectraBridgeError> {
        let (_, wallet, _) = self.load_monero(wallet_id).await?;
        if wallet.next_height < wallet.target_height {
            return Err(SpectraBridgeError::failure(
                "Monero local wallet must finish syncing before building",
            ));
        }
        let decimals = u32::from(chain.native_decimals());
        let units_of = |amount: &str| {
            u64::try_from(crate::amount::input::parse_raw_amount(amount, decimals)?)
                .map_err(|_| SpectraBridgeError::invalid("Amount exceeds protocol range"))
        };
        let network = crate::derivation::monero::address_network(chain)?;
        // An address not yet typed is priced as the wallet's own: the fee
        // depends on the payment's kind of address, not on its keys.
        let recipient = MoneroAddress::from_str(network, destination)
            .or_else(|_| MoneroAddress::from_str(network, &wallet.sender))
            .map_err(SpectraBridgeError::failure)?;
        let mut payments = vec![(recipient, units_of(amount)?)];
        for payment in further {
            let address = MoneroAddress::from_str(network, &payment.address)
                .map_err(SpectraBridgeError::invalid)?;
            payments.push((address, units_of(&payment.amount)?));
        }
        let pair = self
            .monero_view_keys(wallet_id, chain, &wallet.sender)?
            .ok_or_else(|| SpectraBridgeError::failure("Monero view key missing"))?
            .pair()?;
        let daemons = self.monero_daemons(chain).await?;
        let rate = monero_local::first_daemon(&daemons, |daemon| async move {
            Ok(monero_local::fee_rate(&daemon, priority).await?)
        })
        .await?;
        let quote = monero_local::quote(&wallet, &pair, rate, &payments)?;
        let units = |value: u128| crate::amount::decimal::from_units(value, decimals);
        Ok(crate::send::preview_types::SendPreview {
            estimated_network_fee: units(u128::from(quote.fee)),
            spendable_balance: units(quote.held),
            max_sendable: units(quote.max),
            fee_basis: Some(crate::error::LocalizableMessage::sentence(
                if priority == crate::send::FeePriority::Normal {
                    "Normal priority, for this transaction's size; a send spends from one account"
                } else {
                    "The chosen priority, for this transaction's size; a send spends from one account"
                },
            )),
            ..Default::default()
        })
    }

    /// Build a Monero send: its recipient and each further one, at the
    /// request's fee priority. A send of the whole account pays its first
    /// recipient what the fee bound left over, which the request's amount
    /// then says.
    pub(super) async fn prepare_monero(
        &self,
        request: &mut crate::send::SendExecutionRequest,
        amount: u64,
    ) -> Result<PreparedMoneroTransaction, SpectraBridgeError> {
        let (_, initial, _) = self.load_monero(&request.wallet_id).await?;
        let chain = initial.chain_id;
        let _guard = self.lock_sender(chain, &initial.sender).await?;
        let (_, wallet, key) = self.load_monero(&request.wallet_id).await?;
        let decimals = u32::from(chain.native_decimals());
        let mut payments = vec![monero_local::MoneroPayment {
            address: request.to_address.clone(),
            amount,
        }];
        for payment in &request.additional_payments {
            payments.push(monero_local::MoneroPayment {
                address: payment.address.clone(),
                amount: u64::try_from(crate::amount::input::parse_raw_amount(
                    &payment.amount,
                    decimals,
                )?)
                .map_err(|_| SpectraBridgeError::invalid("Amount exceeds protocol range"))?,
            });
        }
        let pair = self
            .monero_view_keys(&request.wallet_id, chain, &wallet.sender)?
            .ok_or_else(|| SpectraBridgeError::failure("Monero view key missing"))?
            .pair()?;
        let priority = request.fee_priority.unwrap_or_default();
        let daemons = self.monero_daemons(chain).await?;
        let prepared = monero_local::first_daemon(&daemons, |daemon| {
            let (wallet, daemons, pair, payments, key) =
                (&wallet, &daemons, &pair, &payments, &key);
            async move {
                monero_local::prepare(wallet, &daemon, daemons, pair, payments, priority, key).await
            }
        })
        .await?;
        if prepared.payments[0].amount != amount {
            request.amount_str = crate::amount::decimal::from_units(
                u128::from(prepared.payments[0].amount),
                decimals,
            );
        }
        Ok(prepared)
    }
    /// Build the cancel of `replaced` ([`monero_local::prepare_cancel`]).
    pub(super) async fn prepare_monero_cancel(
        &self,
        wallet_id: &str,
        replaced: &PreparedMoneroTransaction,
        priority: crate::send::FeePriority,
    ) -> Result<PreparedMoneroTransaction, SpectraBridgeError> {
        let (_, initial, _) = self.load_monero(wallet_id).await?;
        let chain = initial.chain_id;
        let _guard = self.lock_sender(chain, &initial.sender).await?;
        let (_, wallet, key) = self
            .load_monero_but(wallet_id, &replaced.input_key_images)
            .await?;
        let pair = self
            .monero_view_keys(wallet_id, chain, &wallet.sender)?
            .ok_or_else(|| SpectraBridgeError::failure("Monero view key missing"))?
            .pair()?;
        let daemons = self.monero_daemons(chain).await?;
        let rate = monero_local::first_daemon(&daemons, |daemon| async move {
            Ok(monero_local::fee_rate(&daemon, priority).await?)
        })
        .await?;
        Ok(monero_local::prepare_cancel(&wallet, &pair, replaced, rate, &key).await?)
    }

    /// Called under the sender lock by sign_send. Scan new blocks before
    /// spending. What `cancelled` names is spent again: `prepared` is the
    /// cancel of the send that spends it.
    pub(super) async fn sign_monero(
        &self,
        prepared: &PreparedMoneroTransaction,
        cancelled: &[String],
        wallet_id: &str,
        private: &str,
    ) -> Result<(String, String), SpectraBridgeError> {
        let chain = self.stored_wallet(wallet_id).await?.chain_id;
        let keys = monero_local::ScanKeys::signing(chain, private)?;
        let (wallet, key) = self.synced_monero(wallet_id, cancelled, &keys).await?;
        Ok(prepared.sign(private, &key, &wallet)?)
    }

    /// The wallet with the chain's new blocks scanned, and its cache key, to
    /// spend what it holds; called under the sender lock. What `cancelled`
    /// names is spent again.
    pub(super) async fn synced_monero(
        &self,
        wallet_id: &str,
        cancelled: &[String],
        keys: &monero_local::ScanKeys,
    ) -> Result<(LocalWallet, Zeroizing<Vec<u8>>), SpectraBridgeError> {
        let (revision, mut wallet, key) = self.load_monero_but(wallet_id, cancelled).await?;
        let chain = wallet.chain_id;
        let daemons = self.monero_daemons(chain).await?;
        let handed_out = self.monero_handed_out(wallet_id, chain).await?;
        monero_local::scan(&mut wallet, &daemons, keys, handed_out).await?;
        self.save_monero(Some(revision), &wallet, &key).await?;
        self.rotate_monero_receive(wallet_id, chain, &wallet)
            .await?;
        self.hold_signed_monero(&mut wallet, cancelled).await?;
        if wallet.next_height < wallet.target_height {
            return Err(SpectraBridgeError::failure(
                "Monero sync is behind; finish syncing before signing",
            ));
        }
        Ok((wallet, key))
    }

    /// Remember the key images of outputs a view-only wallet has yet to
    /// find: each output's key and its key image, in hex. One it knows
    /// already stays.
    pub(super) async fn keep_monero_key_images(
        &self,
        wallet_id: &str,
        images: Vec<(String, String)>,
    ) -> Result<(), SpectraBridgeError> {
        let chain = self.stored_wallet(wallet_id).await?.chain_id;
        let Some((revision, Some(mut wallet), key)) = self.monero_cache(wallet_id, chain).await?
        else {
            return Err(SpectraBridgeError::failure("Sync this Monero wallet first"));
        };
        for (key, image) in images {
            wallet.imported_key_images.entry(key).or_insert(image);
        }
        self.save_monero(Some(revision), &wallet, &key).await
    }
}

/// A Monero send this device signed: its plan, its transaction and the
/// transaction's keys.
pub(super) struct SignedMonero {
    pub prepared: PreparedMoneroTransaction,
    pub transaction: ::monero_wallet::transaction::Transaction,
    pub tx_key: Zeroizing<[u8; 32]>,
    pub additional: Vec<Zeroizing<[u8; 32]>>,
}

impl WalletService {
    /// The send this device signed as `txid`, checked against its signed
    /// bytes; `None` for a transaction it did not sign, as every one of a
    /// view-only wallet is: the device that signed it has its keys.
    pub(super) async fn signed_monero(
        &self,
        wallet_id: &str,
        chain: Chain,
        txid: &str,
    ) -> Result<Option<SignedMonero>, SpectraBridgeError> {
        if self.stored_wallet(wallet_id).await?.is_watch_only() {
            return Ok(None);
        }
        let db = self.bound_database().await?;
        let id = wallet_id.to_string();
        let sends = tokio::task::spawn_blocking(move || {
            crate::wallet_db::signed_sends_for_wallet(&db, chain, &id)
        })
        .await??;
        let Some((prepared, raw)) = sends.into_iter().find_map(|stored| {
            let crate::send::stages::PreparedPayload::Monero(prepared) = stored.prepared else {
                return None;
            };
            let submission = stored.submission?;
            (submission.transaction_hash.as_deref() == Some(txid))
                .then_some((prepared, submission.payload))
        }) else {
            return Ok(None);
        };
        let raw = hex::decode(raw.raw_hex()?)?;
        let transaction = ::monero_wallet::transaction::Transaction::read(&mut raw.as_slice())
            .map_err(SpectraBridgeError::failure)?;
        if hex::encode(transaction.hash()) != txid {
            return Err(SpectraBridgeError::failure(
                "The stored Monero transaction is not the one asked for",
            ));
        }
        // A transaction that carries additional keys carries one per
        // output, each derived after the first key.
        let outputs = transaction.prefix().outputs.len();
        let carries_additional =
            ::monero_wallet::extra::Extra::read(&mut transaction.prefix().extra.as_slice())
                .ok()
                .and_then(|extra| extra.keys())
                .is_some_and(|(_, additional)| additional.is_some());
        let (_, _, key) = self.load_monero(wallet_id).await?;
        let (tx_key, additional) =
            prepared.transaction_keys(&key, if carries_additional { outputs } else { 0 })?;
        Ok(Some(SignedMonero {
            prepared,
            transaction,
            tx_key,
            additional,
        }))
    }
}

/// What proves a Monero send's payments to their recipients: the
/// transaction, its key, and each address it paid, which monero-wallet-cli
/// checks with `check_tx_key <txid> <tx key> <address>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MoneroPaymentProof {
    pub txid: String,
    /// The transaction key `r`, hex, followed by each additional key where
    /// the transaction carries them, as monero-wallet-cli's `get_tx_key`
    /// prints it. It shows whoever holds it what the transaction paid an
    /// address, and nothing else.
    pub tx_key: String,
    /// Each address the transaction paid, in the order reviewed.
    pub payments: Vec<MoneroProvenPayment>,
}

/// One address a Monero proof covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MoneroProvenPayment {
    pub address: String,
    /// What the proof shows the address received, as an exact decimal of
    /// XMR: what `check_tx_key` reports for it.
    pub amount: String,
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// The proof of a payment the wallet sent, derived again from the
    /// transaction's stored plan and checked against its signed bytes before
    /// it is shown. `None` for a transaction this device did not sign.
    pub async fn monero_payment_proof(
        &self,
        wallet_id: String,
        txid: String,
    ) -> Result<Option<MoneroPaymentProof>, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let wallet = this.stored_wallet(&wallet_id).await?;
            let chain = wallet.chain_id;
            if chain.mainnet_counterpart() != Chain::Monero {
                return Ok(None);
            }
            let Some(SignedMonero {
                prepared,
                transaction,
                tx_key: main,
                additional,
            }) = this.signed_monero(&wallet_id, chain, &txid).await?
            else {
                return Ok(None);
            };
            let additional: Vec<[u8; 32]> = additional.iter().map(|key| **key).collect();
            let mut payments: Vec<MoneroProvenPayment> = Vec::new();
            for paid in &prepared.payments {
                if payments.iter().any(|proven| proven.address == paid.address) {
                    continue;
                }
                let address = MoneroAddress::from_str_with_unchecked_network(&paid.address)
                    .map_err(SpectraBridgeError::failure)?;
                let received: u128 = crate::send::monero_proof::received_with_tx_key(
                    &transaction,
                    &main,
                    &additional,
                    &address,
                )?
                .iter()
                .map(|amount| u128::from(*amount))
                .sum();
                let sent: u128 = prepared
                    .payments
                    .iter()
                    .filter(|other| other.address == paid.address)
                    .map(|other| u128::from(other.amount))
                    .sum();
                // A key that does not prove the payment is not shown as its
                // proof.
                if received < sent {
                    return Err(SpectraBridgeError::failure(
                        "The Monero transaction key does not prove this payment",
                    ));
                }
                payments.push(MoneroProvenPayment {
                    address: paid.address.clone(),
                    amount: crate::amount::decimal::from_units(
                        received,
                        u32::from(chain.native_decimals()),
                    ),
                });
            }
            let mut tx_key = hex::encode(*main);
            for key in &additional {
                tx_key.push_str(&hex::encode(key));
            }
            Ok(Some(MoneroPaymentProof {
                txid,
                tx_key,
                payments,
            }))
        })
        .await
    }
}

#[cfg(test)]
#[path = "tests/monero_wallet.rs"]
pub(super) mod tests;
