//! Internet Computer: building, revalidating, signing and expiring its staged
//! transactions.
use super::protocols::{StagedAmount, protocol_u64};
use super::*;
use crate::send::payload::SignedPayload;

/// How far past a transfer's ingress expiry, in nanoseconds, this device's
/// clock and a ledger block must both be before the ledger is taken to have
/// closed to it. The rule needs none.
const UNLANDED_MARGIN_NS: u64 = 60_000_000_000;

/// How far ahead of the ledger's clock, in nanoseconds, it still takes the
/// time a transfer says it was made at (`PERMITTED_DRIFT` in dfinity/ic's
/// `rs/limits`): no block of a transfer is dated earlier than this before it.
const PERMITTED_DRIFT_NS: u64 = 60_000_000_000;

impl WalletService {
    pub(super) async fn prepare_icp(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        let StagedAmount { amount, .. } = staged;
        let amount_u64 = protocol_u64(amount)?;
        let to = request.to_address.as_str();
        Ok(match chain.mainnet_counterpart() {
            Chain::Icp => PreparedPayload::Icp(
                crate::send::icp_stages::prepare_transfer(
                    &IcpClient::new(
                        self.endpoints_for(
                            chain,
                            &[EndpointCapability::Verification, EndpointCapability::Fee],
                        )
                        .await?,
                    ),
                    sender,
                    to,
                    amount_u64,
                )
                .await?,
            ),
            _ => {
                return Err(SpectraBridgeError::failure(
                    "Not a Internet Computer network",
                ));
            }
        })
    }

    pub(super) async fn sign_staged_icp(
        &self,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        Ok(match &stored.prepared {
            PreparedPayload::Icp(p) => {
                if (crate::store::now_unix() * 1_000_000_000.0) as u64 >= p.ingress_expiry_ns {
                    return Err(SpectraBridgeError::failure(
                        "ICP transaction expired; build and review again",
                    ));
                }
                let key = crate::send::keys::Secp256k1Key::from_hex(&signer.private_key_hex)?;
                (
                    SignedPayload::Hex(hex::encode(p.sign(&key)?)),
                    Some(p.transaction_hash()?),
                )
            }
            PreparedPayload::IcpStaking(p) => {
                if (crate::store::now_unix() * 1_000_000_000.0) as u64 >= p.ingress_expiry_ns {
                    return Err(SpectraBridgeError::failure(
                        "ICP staking expired; build and review again",
                    ));
                }
                let calls = p.sign(&crate::send::keys::Secp256k1Key::from_hex(
                    &signer.private_key_hex,
                )?)?;
                let hash = calls.last().map(|c| c.request_id.clone()).ok_or_else(|| {
                    SpectraBridgeError::invalid("Missing ICP staking ingress IDs")
                })?;
                (SignedPayload::IcpStaking(calls), Some(hash))
            }
            _ => {
                return Err(SpectraBridgeError::failure(
                    "Not a Internet Computer transaction",
                ));
            }
        })
    }

    /// Whether a signed Internet Computer transaction can no longer land.
    pub(super) async fn icp_signature_expired(
        &self,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let now = crate::store::now_unix();
        Ok(match &stored.prepared {
            PreparedPayload::Icp(p) => (now * 1_000_000_000.0) as u64 >= p.ingress_expiry_ns,
            PreparedPayload::IcpStaking(p) => (now * 1_000_000_000.0) as u64 >= p.ingress_expiry_ns,
            _ => false,
        })
    }

    /// Whether a signed ledger transfer that a status read did not find ran:
    /// once its ingress expiry is [`UNLANDED_MARGIN_NS`] behind this device's
    /// clock, a listing of every ledger block from before it could run to as
    /// far past that expiry has it or proves it never did. A canister does
    /// not start a call past its `ingress_expiry` (the IC interface
    /// specification), the ledger dates a block by the time it runs at and
    /// refuses one dated before the last, and every transfer it makes is a
    /// block, which names the transfer's hash. Open until then. A staking
    /// call's outcome is its certified receipts'.
    pub(in crate::service) async fn icp_unlanded(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::api::transaction_status::TransactionStatus;
        use crate::service::pending_status::UnlandedSend;
        let PreparedPayload::Icp(prepared) = &stored.prepared else {
            return Ok(UnlandedSend::Open);
        };
        let Some(hash) = stored
            .submission
            .as_ref()
            .and_then(|submission| submission.transaction_hash.as_deref())
        else {
            return Ok(UnlandedSend::Open);
        };
        let opens = prepared
            .created_at_time_ns
            .saturating_sub(PERMITTED_DRIFT_NS);
        let closes = prepared
            .ingress_expiry_ns
            .saturating_add(UNLANDED_MARGIN_NS);
        if crate::store::now_unix() * 1e9 < closes as f64 {
            return Ok(UnlandedSend::Open);
        }
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        UnlandedSend::prove(&endpoints, |endpoint| async move {
            let rosetta = IcpClient::new(Arc::new(vec![endpoint]));
            let ledger = rosetta.fetch_transaction_status_between(hash, opens, closes);
            Ok::<_, SpectraBridgeError>(match ledger.await? {
                TransactionStatus::Pending => UnlandedSend::Expired,
                status => UnlandedSend::Landed(status),
            })
        })
        .await
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_icp.rs"]
mod tests;
