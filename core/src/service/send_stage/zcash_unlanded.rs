//! Whether a transparent Zcash send whose expiry height has passed landed.
use super::*;
use crate::api::error::ApiError;
use crate::send::account_utxo::AccountProtocol;
use crate::service::pending_status::UnlandedSend;

/// How many blocks past a transaction's expiry height the tip must be
/// before no node replaces a block at that height: the most Zebra rolls
/// back, `MAX_BLOCK_REORG_HEIGHT`. zcashd rolls back 99.
const REORG_LIMIT_BLOCKS: u64 = 1_000;

impl WalletService {
    /// Whether a signed transparent Zcash transaction that a status read did
    /// not find landed: an indexer whose tip is [`REORG_LIMIT_BLOCKS`] past
    /// its expiry height, which holds no such transaction and has one of its
    /// inputs unspent in a block, proves it never did. No block above the
    /// expiry height takes it (`IsExpiredTx`), and one that lands spends
    /// every input it names. The same indexer finding it confirmed gives its
    /// outcome. Open until then, while the indexer finds it unconfirmed, and
    /// while none of its inputs is listed unspent.
    pub(in crate::service) async fn zcash_unlanded(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<UnlandedSend, SpectraBridgeError> {
        use crate::api::transaction_status::TransactionStatus;
        let PreparedPayload::AccountTransfer(prepared) = &stored.prepared else {
            return Ok(UnlandedSend::Open);
        };
        let AccountProtocol::Zcash { expiry_height, .. } = prepared.protocol else {
            return Ok(UnlandedSend::Open);
        };
        let Some(txid) = stored
            .submission
            .as_ref()
            .and_then(|submission| submission.transaction_hash.as_deref())
        else {
            return Ok(UnlandedSend::Open);
        };
        let closes = u64::from(expiry_height).saturating_add(REORG_LIMIT_BLOCKS);
        let addresses: std::collections::BTreeSet<&str> = prepared
            .inputs
            .iter()
            .map(|input| input.source.address.as_str())
            .collect();
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(crate::api::http::race(&endpoints, |endpoint| {
            let addresses = &addresses;
            async move {
                let indexer = BlockbookClient::new(Arc::new(vec![endpoint]), chain);
                if indexer.fetch_tip_height().await? < closes {
                    return Err(ApiError::rejected(
                        "Zcash indexer's tip has not settled the transaction's expiry",
                    ));
                }
                if let Some(status) = indexer.find_transaction(txid).await? {
                    return if status.confirmed {
                        Ok(UnlandedSend::Landed(TransactionStatus::Confirmed {
                            succeeded: true,
                            block: status.block_height,
                        }))
                    } else {
                        Err(ApiError::rejected(
                            "Zcash indexer holds the transaction unconfirmed",
                        ))
                    };
                }
                for address in addresses {
                    let unspent = indexer.fetch_utxos(address).await?;
                    if prepared.inputs.iter().any(|input| {
                        unspent.iter().any(|output| {
                            output.status.confirmed
                                && output.vout == input.utxo.vout
                                && output.txid == input.utxo.txid.to_string()
                        })
                    }) {
                        return Ok(UnlandedSend::Expired);
                    }
                }
                Err(ApiError::rejected(
                    "Zcash indexer holds none of the transaction's inputs unspent",
                ))
            }
        })
        .await?)
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_zcash_unlanded.rs"]
mod tests;
