//! Substrate: building, revalidating, signing and expiring its staged
//! transactions.
use super::protocols::StagedAmount;
use super::*;
use crate::send::payload::SignedPayload;

impl WalletService {
    pub(super) async fn prepare_substrate(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        let StagedAmount { eps, amount, .. } = staged;
        let to = request.to_address.as_str();
        // A token is an `Assets` pallet asset, named by its id.
        let asset = request
            .contract_address
            .as_deref()
            .map(crate::service::network_tokens::asset_id)
            .transpose()?;
        Ok(match chain {
            substrate if substrate.is_substrate() => {
                let prepared = crate::api::http::race(&eps, |endpoint| async move {
                    let client = SubstrateClient::new(Arc::new(vec![endpoint]));
                    match asset {
                        Some(id) => {
                            crate::send::substrate::prepare_asset_transfer(
                                &client, chain, sender, to, id, amount,
                            )
                            .await
                        }
                        None => {
                            crate::send::substrate::prepare_transfer(
                                &client, chain, sender, to, amount,
                            )
                            .await
                        }
                    }
                })
                .await?;
                if let Some(reviewed) = &request.fee_amount {
                    let budget = crate::amount::input::parse_raw_amount(
                        reviewed,
                        u32::from(chain.native_decimals()),
                    )?;
                    if prepared.fee > budget {
                        return Err(SpectraBridgeError::failure(
                            "Substrate fee increased; refresh the preview and review again",
                        ));
                    }
                }
                request.fee_amount = Some(crate::amount::decimal::from_units(
                    prepared.fee,
                    u32::from(chain.native_decimals()),
                ));
                PreparedPayload::Substrate(prepared)
            }
            _ => {
                return Err(SpectraBridgeError::failure("Not a Substrate network"));
            }
        })
    }

    pub(super) async fn sign_staged_substrate(
        &self,
        chain: Chain,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        let eps = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(match &stored.prepared {
            PreparedPayload::Substrate(prepared) => {
                crate::api::http::race(&eps, |endpoint| async move {
                    prepared
                        .validate_for_signing(
                            &SubstrateClient::new(Arc::new(vec![endpoint])),
                            chain,
                            &stored.view.sender,
                        )
                        .await
                })
                .await?;
                let key = zeroize::Zeroizing::new(hex::decode(signer.private_key_hex.as_str())?);
                let public =
                    hex::decode(signer.public_key_hex.as_deref().ok_or_else(|| {
                        SpectraBridgeError::failure("Missing sr25519 public key")
                    })?)?;
                let public: &[u8; 32] = public
                    .as_slice()
                    .try_into()
                    .map_err(|_| SpectraBridgeError::failure("Invalid sr25519 public key"))?;
                let raw = prepared.sign(&key, public)?;
                let hash = format!(
                    "0x{}",
                    hex::encode(crate::derivation::primitives::blake2b::<32>(&[&raw]))
                );
                (
                    SignedPayload::Hex(format!("0x{}", hex::encode(raw))),
                    Some(hash),
                )
            }
            _ => {
                return Err(SpectraBridgeError::failure("Not a Substrate transaction"));
            }
        })
    }

    /// Whether a signed Substrate transaction can no longer land: the
    /// network finalized its era's last valid block, and every block after
    /// it is past the era.
    pub(super) async fn substrate_signature_expired(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let PreparedPayload::Substrate(prepared) = &stored.prepared else {
            return Ok(false);
        };
        self.agreed_expiry(chain, |node| async move {
            let finalized = SubstrateClient::new(node).finalized_number(chain).await?;
            Ok(finalized >= prepared.last_valid_block())
        })
        .await
    }

    /// Whether a signed transaction that the finality scan did not find
    /// landed. Asked once the scan ([`Self::substrate_scanned_through`]) has
    /// covered every finalized block that can hold it, from the one after
    /// its birth block through its last valid block, each read from a node
    /// whose genesis was verified; open until then. Each node then answers
    /// from its own finalized state
    /// ([`SubstrateClient::finalized_nonce_outcome`]): the nonce is unused at
    /// that last block, or the block that used it holds another transaction
    /// or this one.
    pub(in crate::service) async fn substrate_unlanded(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::api::transaction_status::TransactionStatus;
        use crate::service::pending_status::UnlandedSend;
        let PreparedPayload::Substrate(prepared) = &stored.prepared else {
            return Ok(UnlandedSend::Open);
        };
        let (born, last) = (prepared.finalized_number, prepared.last_valid_block());
        let scanned = self.substrate_scanned_through(&stored.view.id).await?;
        if scanned.unwrap_or(born) < last {
            return Ok(UnlandedSend::Open);
        }
        let hash = stored
            .view
            .transaction_hash
            .as_deref()
            .ok_or_else(|| SpectraBridgeError::failure("Missing transaction hash"))?;
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        UnlandedSend::prove(&endpoints, |endpoint| async move {
            let outcome = SubstrateClient::new(Arc::new(vec![endpoint]))
                .finalized_nonce_outcome(chain, hash, &prepared.sender, prepared.nonce, born, last)
                .await?;
            Ok(outcome.map_or(UnlandedSend::Expired, |outcome| {
                UnlandedSend::Landed(TransactionStatus::Confirmed {
                    succeeded: outcome.succeeded,
                    block: Some(outcome.block_number),
                })
            }))
        })
        .await
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_substrate.rs"]
mod tests;
