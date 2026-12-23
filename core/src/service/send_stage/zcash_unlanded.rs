//! Whether a Zcash send whose expiry height has passed landed: a transparent
//! one by an indexer, a shielded one by lightwalletd.
use super::*;
use crate::api::endpoint::Endpoint;
use crate::api::error::ApiError;
use crate::api::lightwalletd::LightwalletdClient;
use crate::api::transaction_status::TransactionStatus as SendStatus;
use crate::send::account_utxo::AccountProtocol;
use crate::send::payload::SignedPayload;
use crate::service::pending_status::UnlandedSend;

/// How many blocks past a transaction's expiry height the tip must be
/// before no node replaces a block at that height: the most Zebra rolls
/// back, `MAX_BLOCK_REORG_HEIGHT`. zcashd rolls back 99.
const REORG_LIMIT_BLOCKS: u64 = 1_000;

/// How many blocks up to a shielded transaction's expiry height are read for
/// it. librustzcash builds one to expire
/// [`NU7_DEFAULT_TX_EXPIRY_DELTA`](zcash_primitives::transaction::builder::NU7_DEFAULT_TX_EXPIRY_DELTA)
/// blocks after the tip it was built at, 40 before NU7; the other half is
/// for a tip rolled back since.
const WINDOW_BLOCKS: u32 = 2 * zcash_primitives::transaction::builder::NU7_DEFAULT_TX_EXPIRY_DELTA;

/// What says whether a signed shielded send landed.
struct ShieldedSend {
    /// The transaction its record follows, which pays the recipients.
    txid: [u8; 32],
    /// The one with a shielded part, which a compact block lists: the same,
    /// or a TEX payment's first (ZIP-320).
    listed: [u8; 32],
    expiry_height: u32,
    /// The one-time address a TEX payment's first transaction pays and its
    /// second spends from.
    hop: Option<String>,
}

impl ShieldedSend {
    fn read(chain: Chain, payload: &SignedPayload) -> Result<Self, SpectraBridgeError> {
        use zcash_keys::encoding::AddressCodec;
        let network = chain.zcash_network()?;
        let read = |raw: &str| {
            crate::service::zcash_shielded::read_transaction(&network, &hex::decode(raw)?)
        };
        let SignedPayload::ZcashTransactions(raws) = payload else {
            let sent = read(payload.raw_hex()?)?;
            let txid = *sent.txid().as_ref();
            return Ok(Self {
                txid,
                listed: txid,
                expiry_height: sent.expiry_height().into(),
                hop: None,
            });
        };
        let unlinked =
            || SpectraBridgeError::failure("A TEX payment's transactions are not linked");
        let [first, last] = raws.as_slice() else {
            return Err(unlinked());
        };
        let (first, last) = (read(first)?, read(last)?);
        let listed = *first.txid().as_ref();
        let index = last
            .transparent_bundle()
            .and_then(|bundle| bundle.vin.first())
            .map(|input| input.prevout())
            .filter(|spent| *spent.hash() == listed)
            .map(|spent| spent.n())
            .ok_or_else(unlinked)?;
        let address = first
            .transparent_bundle()
            .and_then(|bundle| bundle.vout.get(index as usize))
            .and_then(|output| output.recipient_address())
            .ok_or_else(unlinked)?;
        Ok(Self {
            txid: *last.txid().as_ref(),
            listed,
            expiry_height: last.expiry_height().into(),
            hop: Some(address.encode(&network)),
        })
    }

    /// What the lightwalletd server at `endpoint` proves of it.
    async fn at(&self, chain: Chain, endpoint: String) -> Result<UnlandedSend, ApiError> {
        let mut session = LightwalletdClient::new(Arc::new(vec![endpoint]))
            .session_on(chain)
            .await?;
        if u64::from(session.tip) < u64::from(self.expiry_height) + REORG_LIMIT_BLOCKS {
            return Err(ApiError::rejected(
                "Zcash server's tip has not settled the transaction's expiry",
            ));
        }
        let landed = |height: u32| {
            UnlandedSend::Landed(SendStatus::Confirmed {
                succeeded: true,
                block: Some(height.into()),
            })
        };
        match session.transaction(self.txid).await? {
            Some((_, Some(height))) => return Ok(landed(height)),
            Some((_, None)) => {
                return Err(ApiError::rejected(
                    "Zcash server holds the transaction outside the main chain",
                ));
            }
            // Also what a node that keeps no transaction index answers.
            None => {}
        }
        let start = self.expiry_height.saturating_sub(WINDOW_BLOCKS).max(1);
        let mined = session
            .blocks(start, self.expiry_height)
            .await?
            .into_iter()
            .find(|block| block.vtx.iter().any(|tx| tx.txid == self.listed))
            .map(|block| u32::try_from(block.height))
            .transpose()
            .map_err(|_| ApiError::decode("lightwalletd: block height"))?;
        match (mined, &self.hop) {
            (None, _) => Ok(UnlandedSend::Expired),
            (Some(height), None) => Ok(landed(height)),
            (Some(height), Some(address)) => {
                let moved = session
                    .address_transactions(address, height, self.expiry_height)
                    .await?;
                let at = |txid| moved.iter().find(|(moved, _)| *moved == txid);
                match (at(self.txid), at(self.listed)) {
                    (Some((_, height)), _) => Ok(landed(*height)),
                    (None, Some(_)) => Ok(UnlandedSend::Expired),
                    (None, None) => Err(ApiError::rejected(
                        "Zcash server does not list the TEX payment's first transaction at the address it paid",
                    )),
                }
            }
        }
    }
}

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
        Ok(UnlandedSend::prove(&endpoints, |endpoint| {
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
                        Ok(UnlandedSend::Landed(SendStatus::Confirmed {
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

    /// Whether `record`'s signed shielded transaction landed; `None` where
    /// its send is not a shielded one. A lightwalletd server whose tip is
    /// [`REORG_LIMIT_BLOCKS`] past the expiry height, which answers that it
    /// knows no such transaction and sends every block that could hold it,
    /// none of which lists it, proves it never landed. Those blocks are what
    /// proves it: a node without a transaction index knows no transaction
    /// either, and lightwalletd passes on its answer. A TEX payment's record
    /// follows its second transaction, which has no shielded part for a
    /// compact block to list. It never landed where the first did not, or
    /// where the server lists the first and not the second among what moved
    /// at the address between them up to the expiry height; what was left
    /// there may have been shielded back since. The same server
    /// finding it mined gives its outcome. Every server the network has is
    /// asked its network before two are taken to agree
    /// ([`admit_agreeing`](crate::api::network::NetworkChecks::admit_agreeing)).
    pub(in crate::service) async fn zcash_shielded_unlanded(
        &self,
        chain: Chain,
        record: &crate::store::persistence_models::TransactionRecord,
    ) -> Result<Option<UnlandedSend>, SpectraBridgeError> {
        let stored = self.load_send_artifact(record.id.clone()).await?;
        if !matches!(stored.prepared, PreparedPayload::ZcashShielded(_)) {
            return Ok(None);
        }
        stored.validate()?;
        let Some(submission) = stored.submission.as_ref().filter(|submission| {
            stored.view.chain_id == chain
                && submission.transaction_hash.is_some()
                && submission.transaction_hash == record.transaction_hash
        }) else {
            return Ok(Some(UnlandedSend::Open));
        };
        let send = ShieldedSend::read(chain, &submission.payload)?;
        // Zero is no expiry.
        if send.expiry_height == 0 {
            return Ok(Some(UnlandedSend::Open));
        }
        let api = EndpointApi::Lightwalletd;
        let servers = self
            .configured_api_endpoints(chain, api, &[EndpointCapability::Verification])
            .await
            .into_iter()
            .map(|url| Endpoint { api, url })
            .collect();
        let servers: Vec<String> = self
            .network_checks
            .admit_agreeing(chain, servers)
            .await?
            .into_iter()
            .map(|endpoint| endpoint.url)
            .collect();
        Ok(Some(
            UnlandedSend::prove(&servers, |endpoint| send.at(chain, endpoint)).await?,
        ))
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_zcash_unlanded.rs"]
mod tests;
