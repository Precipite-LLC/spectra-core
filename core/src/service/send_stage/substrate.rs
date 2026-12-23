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
                            crate::send::polkadot::prepare_asset_transfer(
                                &client, chain, sender, to, id, amount,
                            )
                            .await
                        }
                        None => {
                            crate::send::polkadot::prepare_transfer(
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
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        let finalized = crate::api::http::race(&endpoints, |endpoint| async move {
            SubstrateClient::new(Arc::new(vec![endpoint]))
                .finalized_number(chain)
                .await
        })
        .await?;
        Ok(finalized >= prepared.last_valid_block())
    }

    /// Whether a signed transaction that the finality scan did not find
    /// landed: once the scan's cursor (`substrate_verified_through`) has
    /// covered every finalized block that can hold it, from the one after
    /// its birth block through its last valid block, each read from a node
    /// whose genesis was verified, it is in none of them, and no later
    /// block can hold it. A verified node's record of the sender at that
    /// last block must agree: a nonce past the transaction's, or no record,
    /// means a transaction it was not found as took its nonce, and which
    /// one is not known. Open until the cursor reaches the last valid block,
    /// and while no node can read that record.
    pub(in crate::service) async fn substrate_unlanded(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::service::pending_status::UnlandedSend;
        let PreparedPayload::Substrate(prepared) = &stored.prepared else {
            return Ok(UnlandedSend::Open);
        };
        let last = prepared.last_valid_block();
        if stored
            .substrate_verified_through
            .unwrap_or(prepared.finalized_number)
            < last
        {
            return Ok(UnlandedSend::Open);
        }
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        let unused = |nonce: &Option<_>| nonce.is_some_and(|nonce| nonce <= prepared.nonce);
        let nonce = crate::api::http::race_agreed(&endpoints, unused, |endpoint| async move {
            SubstrateClient::new(Arc::new(vec![endpoint]))
                .finalized_nonce_at(chain, &prepared.sender, last)
                .await
        })
        .await?;
        Ok(match nonce {
            Some(nonce) if nonce <= prepared.nonce => UnlandedSend::Expired,
            _ => UnlandedSend::Open,
        })
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_substrate.rs"]
mod tests;
