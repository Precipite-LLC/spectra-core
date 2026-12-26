//! Cardano: building, revalidating, signing and expiring its staged
//! transactions.
use super::protocols::{StagedAmount, protocol_u64, require_reviewed_fee};
use super::utxo::{HeldOutpoints, spent_by_signed};
use super::*;
use crate::api::error::ApiError;
use crate::send::payload::SignedPayload;

/// How many slots past a transaction's `ttl` the tip must be before the
/// chain up to it cannot be rolled back: Cardano's stability window, `3k/f`,
/// within which the chain grows by the security parameter `k` of 2,160
/// blocks, the most a node rolls back, at an active slot coefficient `f` of
/// 0.05. It is 36 hours; Preview, whose `k` is smaller, needs less.
const STABILITY_WINDOW_SLOTS: u64 = 3 * 2_160 * 20;

impl WalletService {
    pub(super) async fn prepare_cardano(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        let StagedAmount { eps, amount, .. } = staged;
        let amount_u64 = protocol_u64(amount)?;
        let to = request.to_address.as_str();
        let prepared = match chain.mainnet_counterpart() {
            Chain::Cardano => {
                let client = KoiosClient::new(eps);
                let transfer = match request.contract_address.as_deref() {
                    Some(asset) => crate::send::cardano::CardanoTransfer::Asset {
                        asset: crate::registry::cardano_asset::CardanoAssetId::parse(asset)?,
                        quantity: amount_u64,
                    },
                    None => crate::send::cardano::CardanoTransfer::Ada(amount_u64),
                };
                let message = crate::send::cardano::message_lines(
                    crate::send::payment_memo::PaymentMemo::text(request.memo.as_ref(), chain)?,
                );
                let (utxos, held_back) = self.cardano_unspent(chain, sender).await?;
                let (utxos, spent) = self.unheld_cardano_inputs(chain, utxos).await?;
                crate::send::cardano::PreparedCardanoTransaction::plan(
                    &utxos,
                    &client.fetch_protocol_params().await?,
                    sender,
                    to,
                    &transfer,
                    client
                        .fetch_latest_slot()
                        .await?
                        .checked_add(crate::send::cardano::LIFETIME_SLOTS)
                        .ok_or_else(|| SpectraBridgeError::failure("Slot overflow"))?,
                    None,
                    &message,
                )
                .map_err(|error| {
                    if spent.is_empty() {
                        short_of_held_back(error, &transfer, &held_back)
                    } else {
                        short_of_spent(error, &spent)
                    }
                })?
            }
            _ => {
                return Err(SpectraBridgeError::failure("Not a Cardano network"));
            }
        };
        // A token's quote states the ADA it carries with the fee. The review
        // states the fee alone, and that ADA beside it.
        let carried = match (&request.contract_address, prepared.outputs.first()) {
            (Some(_), Some(output)) => output.lovelace,
            _ => 0,
        };
        require_reviewed_fee(
            chain,
            request,
            u128::from(prepared.fee) + u128::from(carried),
        )?;
        // The fee the transaction body states, with any change too small
        // to stand as an output, is the one the review states.
        request.fee_amount = Some(crate::amount::decimal::from_units(
            u128::from(prepared.fee),
            u32::from(chain.native_decimals()),
        ));
        Ok(PreparedPayload::Cardano(prepared))
    }

    pub(super) async fn sign_staged_cardano(
        &self,
        chain: Chain,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        let eps = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(match &stored.prepared {
            PreparedPayload::Cardano(prepared) => {
                let client = KoiosClient::new(eps);
                if client.fetch_latest_slot().await? >= prepared.ttl {
                    return Err(SpectraBridgeError::failure(
                        "Cardano transaction expired; build and review again",
                    ));
                }
                // Every input still unspent with the value it was reviewed
                // with, and the fee and outputs still what the protocol asks.
                let current = self.cardano_inputs(chain, &stored.view.sender).await?;
                for input in &prepared.inputs {
                    if !current.contains(input) {
                        return Err(SpectraBridgeError::failure(
                            "Cardano input changed; build and review again",
                        ));
                    }
                }
                prepared
                    .clone()
                    .within_limits(&client.fetch_protocol_params().await?)?;
                let own = signer.private_key_array::<64>()?;
                let own_public = decode_hex_array::<32>(
                    signer
                        .public_key_hex
                        .as_deref()
                        .ok_or_else(|| SpectraBridgeError::failure("Missing Cardano public key"))?,
                    "Cardano public key",
                )?;
                // The wallet's own key signs for its address, and its
                // account's key at each other input's path for that one.
                let mut derived = Vec::new();
                for address in prepared.input_addresses() {
                    let input = prepared
                        .inputs
                        .iter()
                        .find(|input| input.address == address)
                        .expect("an input of each address");
                    derived.push(match input.path {
                        None => None,
                        Some(path) => {
                            let account = signer.cardano_account.as_ref().ok_or_else(|| {
                                SpectraBridgeError::failure(
                                    "Only a phrase wallet signs for its account's other addresses",
                                )
                            })?;
                            Some(crate::derivation::cardano::payment_signing_key(
                                account, path,
                            )?)
                        }
                    });
                }
                // A staking transaction's stake key signs last.
                let stake = match &prepared.staking {
                    None => None,
                    Some(_) => Some(crate::derivation::cardano::stake_signing_key(
                        signer.cardano_account.as_ref().ok_or_else(|| {
                            SpectraBridgeError::failure(
                                "Only a phrase wallet signs with its stake key",
                            )
                        })?,
                    )?),
                };
                let keys: Vec<(&[u8; 64], [u8; 32])> = derived
                    .iter()
                    .map(|key| match key {
                        Some((private, public)) => (&**private, *public),
                        None => (&*own, own_public),
                    })
                    .chain(stake.iter().map(|(private, public)| (&**private, *public)))
                    .collect();
                let raw = prepared.sign(&keys)?;
                (
                    SignedPayload::Hex(raw),
                    Some(hex::encode(prepared.transaction_hash()?)),
                )
            }
            _ => {
                return Err(SpectraBridgeError::failure("Not a Cardano transaction"));
            }
        })
    }

    /// Whether a signed Cardano transaction can no longer land.
    pub(super) async fn cardano_signature_expired(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let PreparedPayload::Cardano(prepared) = &stored.prepared else {
            return Ok(false);
        };
        self.agreed_expiry(chain, |node| async move {
            Ok(KoiosClient::new(node).fetch_latest_slot().await? >= prepared.ttl)
        })
        .await
    }

    /// Whether a signed transaction that a status read did not find landed:
    /// a verified node whose tip is [`STABILITY_WINDOW_SLOTS`] past its
    /// `ttl`, which holds one of its inputs unspent and has no such
    /// transaction, proves it never did. The confirmations it counts of the
    /// transaction that made that input, in the answer that says it has no
    /// record of this one, put the chain it read at that tip or past it,
    /// whichever server behind the address answered. A block takes a
    /// transaction only in a slot before its `ttl`
    /// (`inInterval` of the ledger's `ValidityInterval`), a transaction that
    /// lands spends every input it names, and no block that old is rolled
    /// back. The same node holding the transaction gives its outcome. Open
    /// until then, while every input is spent or unknown to the node, and
    /// while the node is short of that slot.
    pub(in crate::service) async fn cardano_unlanded(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::service::pending_status::UnlandedSend;
        let PreparedPayload::Cardano(prepared) = &stored.prepared else {
            return Ok(UnlandedSend::Open);
        };
        let Some(hash) = stored
            .submission
            .as_ref()
            .and_then(|submission| submission.transaction_hash.as_deref())
        else {
            return Ok(UnlandedSend::Open);
        };
        self.cardano_expired(chain, prepared, hash).await
    }

    /// [`Self::cardano_unlanded`], of a transaction with no stored send, as
    /// a multisig session's is.
    pub(in crate::service) async fn cardano_expired(
        &self,
        chain: Chain,
        prepared: &crate::send::cardano::PreparedCardanoTransaction,
        hash: &str,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::api::transaction_status::TransactionStatus;
        use crate::service::pending_status::UnlandedSend;
        let closes = prepared.ttl.saturating_add(STABILITY_WINDOW_SLOTS);
        let inputs: Vec<String> = prepared
            .inputs
            .iter()
            .map(|input| format!("{}#{}", input.tx_hash, input.tx_index))
            .collect();
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(UnlandedSend::prove(&endpoints, |endpoint| {
            let inputs = &inputs;
            async move {
                let node = KoiosClient::new(Arc::new(vec![endpoint]));
                let (slot, height) = node.fetch_tip().await?;
                if slot < closes {
                    return Err(ApiError::rejected(
                        "Cardano node's tip has not settled the transaction's expiry",
                    ));
                }
                match node.fetch_transaction_status(hash).await? {
                    TransactionStatus::Pending => {}
                    status => return Ok(UnlandedSend::Landed(status)),
                }
                let Some((source, mined)) = node.fetch_unspent_source(inputs).await? else {
                    return Err(ApiError::rejected(
                        "Cardano node holds none of the transaction's inputs unspent",
                    ));
                };
                match node.fetch_confirmations([hash, &source]).await? {
                    [None, Some(since)] if mined.saturating_add(since) >= height => {
                        Ok(UnlandedSend::Expired)
                    }
                    _ => Err(ApiError::rejected(
                        "Cardano node has not read the block that settles the transaction's expiry",
                    )),
                }
            }
        })
        .await?)
    }
}

/// The refusal of a transaction the wallet's free outputs cannot fund: where a
/// signed send already spends others of them, it names that send.
pub(in crate::service) fn short_of_spent(
    error: crate::send::error::SendError,
    spent: &HeldOutpoints,
) -> SpectraBridgeError {
    match error {
        crate::send::error::SendError::InsufficientFunds(_) => {
            spent_by_signed(spent).unwrap_or_else(|| error.into())
        }
        error => error.into(),
    }
}

/// The refusal of a transfer the spendable outputs cannot fund: where some of
/// what it lacks is in the outputs [`WalletService::cardano_unspent`] holds
/// back, it says so.
fn short_of_held_back(
    error: crate::send::error::SendError,
    transfer: &crate::send::cardano::CardanoTransfer,
    held_back: &[crate::send::cardano::CardanoInput],
) -> SpectraBridgeError {
    use crate::send::cardano::CardanoTransfer;
    if held_back.is_empty() || !matches!(error, crate::send::error::SendError::InsufficientFunds(_))
    {
        return error.into();
    }
    if let CardanoTransfer::Asset { asset, .. } = transfer {
        let asset = asset.identifier();
        let held = |output: &crate::send::cardano::CardanoInput| {
            output.assets.iter().any(|amount| amount.asset == asset)
        };
        if held_back.iter().any(held) {
            return SpectraBridgeError::refused(
                "Not enough of this token can be sent: some is in an output that carries a reference script, which Spectra does not spend.",
                [""; 0],
            );
        }
    }
    let lovelace = held_back
        .iter()
        .map(|output| u128::from(output.lovelace))
        .sum();
    SpectraBridgeError::refused(
        "Not enough ADA can be sent: %@ ADA is in outputs that carry a reference script, which Spectra does not spend.",
        [crate::amount::decimal::from_units(lovelace, 6)],
    )
}

impl WalletService {
    /// Those of `inputs` that no signed send already spends: what a new
    /// transaction and its quote choose from; and beside them the ones left
    /// out, each with the id of the send that spends it. The check before
    /// signing reads them all, the ones it signs for among them.
    pub(in crate::service) async fn unheld_cardano_inputs(
        &self,
        chain: Chain,
        inputs: Vec<crate::send::cardano::CardanoInput>,
    ) -> Result<(Vec<crate::send::cardano::CardanoInput>, HeldOutpoints), SpectraBridgeError> {
        let outpoints = inputs
            .iter()
            .map(|input| {
                let txid = input
                    .tx_hash
                    .parse::<crate::api::utxo::Txid>()
                    .map_err(|_| {
                        SpectraBridgeError::invalid("The indexer reported an invalid txid")
                    })?;
                Ok((txid, input.tx_index))
            })
            .collect::<Result<Vec<_>, SpectraBridgeError>>()?;
        let held = self
            .held_outpoints(chain, outpoints.iter().copied())
            .await?;
        let free = inputs
            .into_iter()
            .zip(outpoints)
            .filter(|(_, outpoint)| !held.contains_key(outpoint))
            .map(|(input, _)| input)
            .collect();
        Ok((free, held))
    }

    /// The unspent outputs a transaction of the wallet at `address` may
    /// spend: [`Self::cardano_unspent`]'s first.
    pub(in crate::service) async fn cardano_inputs(
        &self,
        chain: Chain,
        address: &str,
    ) -> Result<Vec<crate::send::cardano::CardanoInput>, SpectraBridgeError> {
        Ok(self.cardano_unspent(chain, address).await?.0)
    }

    /// Every unspent output of the wallet at `address`, across its
    /// account's used addresses, with the assets each holds and where its
    /// key is: those a transaction may spend, then those held back.
    ///
    /// Spending an output that carries a reference script pays for the
    /// script's bytes, so one is held back where Koios's answer does not
    /// prove how many they are, or where they and those of the outputs before
    /// it are more than one transaction may carry.
    async fn cardano_unspent(
        &self,
        chain: Chain,
        address: &str,
    ) -> Result<
        (
            Vec<crate::send::cardano::CardanoInput>,
            Vec<crate::send::cardano::CardanoInput>,
        ),
        SpectraBridgeError,
    > {
        let client = KoiosClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Utxo])
                .await?,
        );
        let owned = self
            .cardano_owned_addresses(&client, chain, address)
            .await?;
        let mut script_bytes = 0;
        let (mut spendable, mut held_back) = (Vec::new(), Vec::new());
        for utxo in client
            .fetch_utxos(&crate::service::cardano_account::addresses(&owned))
            .await?
        {
            match utxo.script_size {
                Some(size)
                    if size <= crate::send::cardano::MAX_REFERENCE_SCRIPT_BYTES - script_bytes =>
                {
                    script_bytes += size;
                    spendable.push((utxo, size));
                }
                size => held_back.push((utxo, size.unwrap_or_default())),
            }
        }
        let inputs = |utxos: Vec<(crate::api::koios::CardanoUtxo, u64)>| {
            utxos
                .into_iter()
                .map(|(utxo, script_size)| {
                    let path = owned
                        .iter()
                        .find(|owned| owned.address == utxo.address)
                        .and_then(|owned| owned.path);
                    Ok(crate::send::cardano::CardanoInput {
                        address: utxo.address,
                        path,
                        assets: utxo
                            .assets
                            .iter()
                            .map(|asset| {
                                Ok(crate::send::cardano::CardanoAssetAmount {
                                    asset: asset.id()?.identifier(),
                                    quantity: asset.amount()?,
                                })
                            })
                            .collect::<Result<_, ApiError>>()?,
                        tx_hash: utxo.tx_hash,
                        tx_index: utxo.tx_index,
                        lovelace: utxo.lovelace,
                        script_size,
                    })
                })
                .collect::<Result<Vec<_>, SpectraBridgeError>>()
        };
        Ok((inputs(spendable)?, inputs(held_back)?))
    }
}

/// Decode a hex string of an exact byte length. Replaces repeated
/// per-arm hex decoding and fixed-length conversion boilerplate. Includes
/// the field name in both the
/// "not hex" and "wrong length" error variants.
pub(super) fn decode_hex_array<const N: usize>(
    hex_str: &str,
    field_name: &str,
) -> Result<[u8; N], SpectraBridgeError> {
    let bytes = hex::decode(hex_str)
        .map_err(|e| SpectraBridgeError::failure(format!("{field_name} hex decode: {e}")))?;
    bytes.try_into().map_err(|v: Vec<u8>| {
        SpectraBridgeError::failure(format!(
            "{field_name} wrong length: expected {N} bytes, got {}",
            v.len()
        ))
    })
}

#[cfg(test)]
#[path = "../tests/send_stage_cardano.rs"]
mod tests;
