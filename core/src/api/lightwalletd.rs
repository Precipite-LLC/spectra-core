//! A lightwalletd server: the compact blocks, note commitment trees and
//! transparent outputs a Zcash light wallet reads, and taking its
//! transactions. One gRPC service (`CompactTxStreamer`) over `api::grpc`.
//!
//! A sync session talks to one server: the first that connects and says it
//! is on the wallet's network ([`LightwalletdClient::session_on`]), so the
//! blocks, trees and tip it reads agree. What a server answers for an id or a
//! height is that id's or height's: a transaction that is not the one asked
//! for, or a tree state of another block, is refused.

use std::sync::Arc;

use zcash_client_backend::proto::compact_formats::CompactBlock;
use zcash_client_backend::proto::service::{
    self, compact_tx_streamer_client::CompactTxStreamerClient,
};
use zcash_primitives::transaction::{Transaction, TxId};
use zcash_protocol::consensus::{BranchId, NetworkUpgrade, Parameters};

use crate::api::error::ApiError;
use crate::registry::Chain;

pub(crate) use service::{GetAddressUtxosReply, ShieldedProtocol, SubtreeRoot, TreeState};

/// What one connected server answers.
pub(crate) struct LightwalletdSession {
    client: CompactTxStreamerClient<tonic::transport::Channel>,
    /// The chain tip when the session began.
    pub tip: u32,
    /// The consensus branch of the tip block, as the server reports it
    /// (lightwalletd's `consensusBranchId`, the node's `consensus.chaintip`).
    pub branch: u32,
}

/// The transaction `raw` encodes, read under `branch`, if it is the one
/// `txid` names: its id as the network computes it (ZIP-244's digest from V5
/// on, SHA-256d of its bytes before) is `txid`, and nothing follows it. A
/// V5 or later transaction states its own branch; `branch` only fills in an
/// earlier one's, which its id does not cover.
pub(crate) fn bound_transaction(
    raw: &[u8],
    txid: &[u8; 32],
    branch: BranchId,
) -> Result<Transaction, ApiError> {
    let shown = TxId::from_bytes(*txid);
    let mut reader = std::io::Cursor::new(raw);
    let transaction = Transaction::read(&mut reader, branch)
        .map_err(|error| ApiError::decode(format!("lightwalletd: transaction {shown}: {error}")))?;
    if reader.position() != raw.len() as u64 {
        return Err(ApiError::decode(format!(
            "lightwalletd: transaction {shown} carries bytes after its end"
        )));
    }
    if transaction.txid() != shown {
        return Err(ApiError::decode(format!(
            "lightwalletd: asked for transaction {shown}, answered with {}",
            transaction.txid()
        )));
    }
    Ok(transaction)
}

/// A chain's lightwalletd servers.
pub struct LightwalletdClient {
    endpoints: Arc<Vec<String>>,
}

fn status(error: tonic::Status) -> ApiError {
    use tonic::Code;
    match error.code() {
        Code::Unavailable | Code::DeadlineExceeded | Code::ResourceExhausted | Code::Aborted => {
            ApiError::Transport(format!("lightwalletd: {}", error.message()))
        }
        _ => ApiError::Rejected(format!("lightwalletd: {}", error.message())),
    }
}

/// Refuses `endpoint` when its `GetLightdInfo` reply names another network
/// than `chain`'s `network`: by chain name, or by a Sapling activation
/// height that is not the network's.
fn serves_network(
    chain: Chain,
    network: zcash_protocol::consensus::Network,
    endpoint: &str,
    info: &service::LightdInfo,
) -> Result<(), ApiError> {
    let expected_name = match network.network_type() {
        zcash_protocol::consensus::NetworkType::Main => "main",
        zcash_protocol::consensus::NetworkType::Test => "test",
        zcash_protocol::consensus::NetworkType::Regtest => "regtest",
    };
    let sapling = network
        .activation_height(NetworkUpgrade::Sapling)
        .map(u64::from)
        .unwrap_or_default();
    if info.chain_name != expected_name || info.sapling_activation_height != sapling {
        return Err(ApiError::wrong_network(format!(
            "{endpoint} serves the {} network, not {}",
            info.chain_name,
            chain.chain_display_name()
        )));
    }
    Ok(())
}

/// Refuses `block` as the next of a range from `start` that has read
/// `blocks`: it must be at the next height, carry the hashes librustzcash
/// reads (its header's when it has one, else two 32-byte fields, without
/// which the scanner panics), and name the block before it as its parent.
fn next_block(start: u32, blocks: &[CompactBlock], block: &CompactBlock) -> Result<(), ApiError> {
    if block.height != u64::from(start) + blocks.len() as u64 {
        return Err(ApiError::decode("lightwalletd: blocks out of order"));
    }
    if block.header().is_none() && (block.hash.len() != 32 || block.prev_hash.len() != 32) {
        return Err(ApiError::decode(format!(
            "lightwalletd: block {} has no hash",
            block.height
        )));
    }
    if blocks
        .last()
        .is_some_and(|parent| block.prev_hash() != parent.hash())
    {
        return Err(ApiError::decode(format!(
            "lightwalletd: block {} is not the child of the block before it",
            block.height
        )));
    }
    Ok(())
}

impl LightwalletdClient {
    pub fn new(endpoints: Arc<Vec<String>>) -> Self {
        Self { endpoints }
    }

    /// Refuse unless every server's `GetLightdInfo` names `chain`'s
    /// network.
    pub(crate) async fn verify_network(&self, chain: Chain) -> Result<(), ApiError> {
        let network = chain.zcash_network()?;
        if self.endpoints.is_empty() {
            return Err(ApiError::NoEndpoint);
        }
        for endpoint in self.endpoints.iter() {
            let info = CompactTxStreamerClient::new(crate::api::grpc::channel(endpoint).await?)
                .get_lightd_info(service::Empty {})
                .await
                .map_err(status)?
                .into_inner();
            serves_network(chain, network, endpoint, &info)?;
        }
        Ok(())
    }

    /// A session on the first server that connects and whose
    /// `GetLightdInfo` names `chain`'s network, asked before anything else
    /// is read or sent, with the tip it reports. A server on another network,
    /// or whose tip is under an upgrade that has not begun, is passed over for
    /// the next.
    pub(crate) async fn session_on(&self, chain: Chain) -> Result<LightwalletdSession, ApiError> {
        let network = chain.zcash_network()?;
        let mut last = ApiError::NoEndpoint;
        for endpoint in self.endpoints.iter() {
            let attempt = async {
                let mut client =
                    CompactTxStreamerClient::new(crate::api::grpc::channel(endpoint).await?)
                        .max_decoding_message_size(64 << 20);
                let info = client
                    .get_lightd_info(service::Empty {})
                    .await
                    .map_err(status)?
                    .into_inner();
                serves_network(chain, network, endpoint, &info)?;
                let tip = client
                    .get_latest_block(service::ChainSpec {})
                    .await
                    .map_err(status)?
                    .into_inner()
                    .height;
                let tip = u32::try_from(tip).map_err(|_| ApiError::decode("tip height"))?;
                chain.zcash_upgrade_begun(tip.saturating_add(1), crate::wallet_db::now_secs())?;
                let branch = u32::from_str_radix(&info.consensus_branch_id, 16)
                    .map_err(|_| ApiError::decode("lightwalletd: consensus branch"))?;
                Ok(LightwalletdSession {
                    client,
                    tip,
                    branch,
                })
            };
            match attempt.await {
                Ok(session) => return Ok(session),
                Err(error) => last = error,
            }
        }
        Err(last)
    }
}

impl LightwalletdSession {
    /// The note commitment trees as of the end of block `height`; a tree
    /// state of another block is refused.
    pub(crate) async fn tree_state(&mut self, height: u32) -> Result<TreeState, ApiError> {
        let state = self
            .client
            .get_tree_state(service::BlockId {
                height: u64::from(height),
                hash: vec![],
            })
            .await
            .map(tonic::Response::into_inner)
            .map_err(status)?;
        if state.height != u64::from(height) {
            return Err(ApiError::decode(format!(
                "lightwalletd: asked for the tree state at block {height}, answered with block {}",
                state.height
            )));
        }
        Ok(state)
    }

    /// Every completed subtree root of `protocol`'s note commitment tree
    /// from `start_index`.
    pub(crate) async fn subtree_roots(
        &mut self,
        protocol: ShieldedProtocol,
        start_index: u32,
    ) -> Result<Vec<SubtreeRoot>, ApiError> {
        let mut request = service::GetSubtreeRootsArg {
            start_index,
            ..Default::default()
        };
        request.set_shielded_protocol(protocol);
        let mut stream = self
            .client
            .get_subtree_roots(request)
            .await
            .map_err(status)?
            .into_inner();
        let mut roots = Vec::new();
        while let Some(root) = stream.message().await.map_err(status)? {
            roots.push(root);
        }
        Ok(roots)
    }

    /// The compact blocks from `start` through `end`, in order, each the
    /// child of the one before it.
    pub(crate) async fn blocks(
        &mut self,
        start: u32,
        end: u32,
    ) -> Result<Vec<CompactBlock>, ApiError> {
        let mut stream = self
            .client
            .get_block_range(service::BlockRange {
                start: Some(service::BlockId {
                    height: u64::from(start),
                    hash: vec![],
                }),
                end: Some(service::BlockId {
                    height: u64::from(end),
                    hash: vec![],
                }),
                pool_types: vec![],
            })
            .await
            .map_err(status)?
            .into_inner();
        let mut blocks = Vec::new();
        while let Some(block) = stream.message().await.map_err(status)? {
            next_block(start, &blocks, &block)?;
            blocks.push(block);
        }
        if blocks.len() as u64 != u64::from(end) - u64::from(start) + 1 {
            return Err(ApiError::decode(
                "lightwalletd: blocks missing from the range",
            ));
        }
        Ok(blocks)
    }

    /// The unspent transparent outputs of `addresses` from `start_height`.
    pub(crate) async fn utxos(
        &mut self,
        addresses: Vec<String>,
        start_height: u32,
    ) -> Result<Vec<GetAddressUtxosReply>, ApiError> {
        if addresses.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .client
            .get_address_utxos(service::GetAddressUtxosArg {
                addresses,
                start_height: u64::from(start_height),
                max_entries: 0,
            })
            .await
            .map_err(status)?
            .into_inner()
            .address_utxos)
    }

    /// The id and height of each transaction mined from block `start`
    /// through `end` that pays `address` or spends what it held. Asked by the
    /// call's first name: `GetTaddressTransactions` is newer than some
    /// servers.
    pub(crate) async fn address_transactions(
        &mut self,
        address: &str,
        start: u32,
        end: u32,
    ) -> Result<Vec<([u8; 32], u32)>, ApiError> {
        let block = |height: u32| {
            Some(service::BlockId {
                height: u64::from(height),
                hash: vec![],
            })
        };
        let mut stream = self
            .client
            .get_taddress_txids(service::TransparentAddressBlockFilter {
                address: address.to_string(),
                range: Some(service::BlockRange {
                    start: block(start),
                    end: block(end),
                    pool_types: vec![],
                }),
            })
            .await
            .map_err(status)?
            .into_inner();
        let mut transactions = Vec::new();
        while let Some(raw) = stream.message().await.map_err(status)? {
            // Any branch reads the id, as in [`Self::transaction`].
            let transaction = Transaction::read(raw.data.as_slice(), BranchId::Nu5)
                .map_err(|error| ApiError::decode(format!("lightwalletd: transaction: {error}")))?;
            let height = u32::try_from(raw.height)
                .ok()
                .filter(|height| (start..=end).contains(height))
                .ok_or_else(|| {
                    ApiError::decode("lightwalletd: a transaction outside the blocks asked for")
                })?;
            transactions.push((*transaction.txid().as_ref(), height));
        }
        Ok(transactions)
    }

    /// A transaction by id, with the height it was mined at; `None` when
    /// the server does not know it. Bytes that are not the transaction
    /// `txid` names ([`bound_transaction`]) are refused.
    pub(crate) async fn transaction(
        &mut self,
        txid: [u8; 32],
    ) -> Result<Option<(Vec<u8>, Option<u32>)>, ApiError> {
        match self
            .client
            .get_transaction(service::TxFilter {
                block: None,
                index: 0,
                hash: txid.to_vec(),
            })
            .await
        {
            Ok(raw) => {
                let raw = raw.into_inner();
                // Any branch reads the id: the caller reads the bytes again
                // under the branch of the height they were mined at.
                bound_transaction(&raw.data, &txid, BranchId::Nu5)?;
                // lightwalletd reports a mempool transaction's height as 0,
                // and one mined off the main chain's as u64::MAX.
                let height = u32::try_from(raw.height).ok().filter(|height| *height > 0);
                Ok(Some((raw.data, height)))
            }
            Err(error) if error.code() == tonic::Code::NotFound => Ok(None),
            Err(error) => Err(status(error)),
        }
    }

    /// Hand a signed transaction to the server, which relays it to the
    /// network.
    pub(crate) async fn submit(&mut self, raw: Vec<u8>) -> Result<(), ApiError> {
        let response = self
            .client
            .send_transaction(service::RawTransaction {
                data: raw,
                height: 0,
            })
            .await
            .map_err(status)?
            .into_inner();
        if response.error_code != 0 {
            return Err(ApiError::Rejected(format!(
                "lightwalletd refused the transaction ({}): {}",
                response.error_code, response.error_message
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn info(chain_name: &str, sapling_activation_height: u64) -> service::LightdInfo {
        service::LightdInfo {
            chain_name: chain_name.into(),
            sapling_activation_height,
            ..Default::default()
        }
    }

    /// A server is on a network when it names the network and its Sapling
    /// activation height; one naming another network, or Mainnet with
    /// another height, is refused.
    #[test]
    fn a_server_on_another_network_is_refused() {
        let check = |chain: Chain, info: &service::LightdInfo| {
            serves_network(chain, chain.zcash_network().unwrap(), "http://node", info)
        };
        assert!(check(Chain::Zcash, &info("main", 419_200)).is_ok());
        assert!(check(Chain::ZcashTestnet, &info("test", 280_000)).is_ok());
        for (chain, reply, network) in [
            (Chain::Zcash, info("test", 280_000), "test"),
            (Chain::Zcash, info("main", 280_000), "main"),
            (Chain::ZcashTestnet, info("main", 419_200), "main"),
        ] {
            let refusal = check(chain, &reply).unwrap_err().to_string();
            assert!(
                refusal.contains(&format!(
                    "http://node serves the {network} network, not {}",
                    chain.chain_display_name()
                )),
                "{refusal}"
            );
        }
    }

    /// Two mainnet transactions mined under NU7, a V5 and a V6, and their ids
    /// as the network gives them (`core/tests/fixtures`, from
    /// `tests/vectors/generate-zcash-nu7-vectors.py`), as raw bytes and ids
    /// in the byte order a request carries.
    fn mined() -> Vec<(Vec<u8>, [u8; 32])> {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/zcash-nu7-transactions.json"
        ))
        .unwrap();
        ["transparent", "shielding"]
            .iter()
            .map(|name| {
                let vector = &fixture[name];
                let mut txid: [u8; 32] = hex::decode(vector["txid"].as_str().unwrap())
                    .unwrap()
                    .try_into()
                    .unwrap();
                txid.reverse();
                (hex::decode(vector["hex"].as_str().unwrap()).unwrap(), txid)
            })
            .collect()
    }

    /// A transaction is the one asked for only when its bytes hash to that
    /// id, under ZIP-244 for V5 and V6, and nothing follows them: another
    /// transaction, one cut short and one with bytes after it are refused.
    #[test]
    fn a_transaction_is_the_one_its_id_names() {
        let mined = mined();
        for (raw, txid) in &mined {
            for branch in [BranchId::Nu5, BranchId::Canopy] {
                assert_eq!(
                    bound_transaction(raw, txid, branch).unwrap().txid(),
                    TxId::from_bytes(*txid)
                );
            }
        }
        let [(v5, v5_id), (v6, v6_id)] = &mined[..] else {
            unreachable!()
        };
        let refusal = bound_transaction(v5, v6_id, BranchId::Nu5)
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains(&format!(
                "asked for transaction {}, answered with {}",
                TxId::from_bytes(*v6_id),
                TxId::from_bytes(*v5_id)
            )),
            "{refusal}"
        );
        assert!(bound_transaction(v6, v5_id, BranchId::Nu5).is_err());
        let mut longer = v5.clone();
        longer.push(0);
        assert!(
            bound_transaction(&longer, v5_id, BranchId::Nu5)
                .unwrap_err()
                .to_string()
                .contains("carries bytes after its end")
        );
        assert!(bound_transaction(&v5[..v5.len() - 1], v5_id, BranchId::Nu5).is_err());
    }

    fn block(height: u64, hash: u8, parent: u8) -> CompactBlock {
        CompactBlock {
            height,
            hash: vec![hash; 32],
            prev_hash: vec![parent; 32],
            ..Default::default()
        }
    }

    /// A range of blocks is one chain from its first height: a block at
    /// another height, one without the hashes the scanner reads, and one
    /// that names another parent than the block before it are refused.
    #[test]
    fn a_block_range_is_one_chain() {
        let read = |blocks: &[CompactBlock]| {
            let mut taken = Vec::new();
            for block in blocks {
                next_block(100, &taken, block).map_err(|error| error.to_string())?;
                taken.push(block.clone());
            }
            Ok::<_, String>(taken.len())
        };
        assert_eq!(
            read(&[block(100, 1, 0), block(101, 2, 1), block(102, 3, 2)]),
            Ok(3)
        );
        assert_eq!(
            read(&[block(100, 1, 0), block(102, 3, 1)]),
            Err("lightwalletd: blocks out of order".into())
        );
        let mut short = block(101, 2, 1);
        short.prev_hash.pop();
        assert_eq!(
            read(&[block(100, 1, 0), short]),
            Err("lightwalletd: block 101 has no hash".into())
        );
        let mut unnamed = block(100, 1, 0);
        unnamed.hash.clear();
        assert_eq!(
            read(&[unnamed]),
            Err("lightwalletd: block 100 has no hash".into())
        );
        assert_eq!(
            read(&[block(100, 1, 0), block(101, 2, 9)]),
            Err("lightwalletd: block 101 is not the child of the block before it".into())
        );
    }

    /// A lightwalletd on loopback that names `chain_name` as its network and
    /// answers whatever it was set to, right or wrong.
    pub(crate) struct Server {
        chain_name: &'static str,
        sapling_activation_height: u64,
        pub(crate) tip: u64,
        /// The bytes `GetTransaction` answers for each id, and the height it
        /// gives them all.
        pub(crate) transactions: Vec<([u8; 32], Vec<u8>)>,
        pub(crate) height: u64,
        /// The height and id of each transaction a compact block lists.
        pub(crate) listed: Vec<(u64, [u8; 32])>,
        /// The bytes and height of each transaction `GetTaddressTxids`
        /// answers, and the one address it answers for.
        pub(crate) moved: Vec<(Vec<u8>, u64)>,
        pub(crate) address: String,
        /// The height `GetTreeState` answers with, whatever was asked.
        tree_height: Option<u64>,
    }

    impl Server {
        fn answer(&self, method: &str, request: &[u8]) -> Result<Vec<u8>, tonic::Status> {
            use prost::Message;
            Ok(match method {
                "GetLightdInfo" => service::LightdInfo {
                    chain_name: self.chain_name.into(),
                    sapling_activation_height: self.sapling_activation_height,
                    consensus_branch_id: "77190ad9".into(),
                    ..Default::default()
                }
                .encode_to_vec(),
                "GetLatestBlock" => service::BlockId {
                    height: self.tip,
                    hash: vec![],
                }
                .encode_to_vec(),
                "GetTransaction" => {
                    let filter = service::TxFilter::decode(request).unwrap();
                    let (_, data) = self
                        .transactions
                        .iter()
                        .find(|(txid, _)| txid[..] == filter.hash[..])
                        .ok_or_else(|| tonic::Status::not_found("transaction not found"))?;
                    service::RawTransaction {
                        data: data.clone(),
                        height: self.height,
                    }
                    .encode_to_vec()
                }
                "GetTreeState" => {
                    let block = service::BlockId::decode(request).unwrap();
                    service::TreeState {
                        network: self.chain_name.into(),
                        height: self.tree_height.unwrap_or(block.height),
                        hash: "00".repeat(32),
                        ..Default::default()
                    }
                    .encode_to_vec()
                }
                _ => return Err(tonic::Status::unimplemented(method.to_string())),
            })
        }

        /// The compact blocks of a `GetBlockRange`, each the child of the
        /// one before.
        fn blocks(&self, request: &[u8]) -> Vec<Result<Vec<u8>, tonic::Status>> {
            use prost::Message;
            let range = service::BlockRange::decode(request).unwrap();
            let hash = |height: u64| [&[0; 24][..], &height.to_be_bytes()].concat();
            (range.start.unwrap().height..=range.end.unwrap().height)
                .map(|height| {
                    let listed = self.listed.iter().filter(|(at, _)| *at == height);
                    Ok(CompactBlock {
                        height,
                        hash: hash(height),
                        prev_hash: hash(height - 1),
                        vtx: listed
                            .map(|(_, txid)| {
                                zcash_client_backend::proto::compact_formats::CompactTx {
                                    txid: txid.to_vec(),
                                    ..Default::default()
                                }
                            })
                            .collect(),
                        ..Default::default()
                    }
                    .encode_to_vec())
                })
                .collect()
        }

        /// The transactions of a `GetTaddressTxids`.
        fn moved(&self, request: &[u8]) -> Vec<Result<Vec<u8>, tonic::Status>> {
            use prost::Message;
            let asked = service::TransparentAddressBlockFilter::decode(request).unwrap();
            self.moved
                .iter()
                .filter(|_| asked.address == self.address)
                .map(|(data, height)| {
                    Ok(service::RawTransaction {
                        data: data.clone(),
                        height: *height,
                    }
                    .encode_to_vec())
                })
                .collect()
        }
    }

    /// A `GetBlockRange` or a `GetTaddressTxids`.
    struct Streamed(Arc<Server>, String);

    impl tonic::server::ServerStreamingService<Vec<u8>> for Streamed {
        type Response = Vec<u8>;
        type ResponseStream =
            futures::stream::Iter<std::vec::IntoIter<Result<Vec<u8>, tonic::Status>>>;
        type Future =
            std::future::Ready<Result<tonic::Response<Self::ResponseStream>, tonic::Status>>;

        fn call(&mut self, request: tonic::Request<Vec<u8>>) -> Self::Future {
            let request = request.into_inner();
            let items = match self.1.as_str() {
                "GetBlockRange" => self.0.blocks(&request),
                _ => self.0.moved(&request),
            };
            std::future::ready(Ok(tonic::Response::new(futures::stream::iter(items))))
        }
    }

    struct Unary(Arc<Server>, String);

    impl tonic::server::UnaryService<Vec<u8>> for Unary {
        type Response = Vec<u8>;
        type Future = std::future::Ready<Result<tonic::Response<Vec<u8>>, tonic::Status>>;

        fn call(&mut self, request: tonic::Request<Vec<u8>>) -> Self::Future {
            std::future::ready(
                self.0
                    .answer(&self.1, &request.into_inner())
                    .map(tonic::Response::new),
            )
        }
    }

    /// `server` on a loopback port, as an endpoint URL.
    pub(crate) async fn serve(server: Server) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = Arc::new(server);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let server = server.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(
                        move |request: http::Request<hyper::body::Incoming>| {
                            let server = server.clone();
                            async move {
                                let method = request
                                    .uri()
                                    .path()
                                    .rsplit('/')
                                    .next()
                                    .unwrap_or_default()
                                    .to_string();
                                let mut grpc =
                                    tonic::server::Grpc::new(crate::api::hedera_hapi::RawCodec);
                                let streams = ["GetBlockRange", "GetTaddressTxids"];
                                Ok::<_, std::convert::Infallible>(
                                    if streams.contains(&method.as_str()) {
                                        grpc.server_streaming(Streamed(server, method), request)
                                            .await
                                    } else {
                                        grpc.unary(Unary(server, method), request).await
                                    },
                                )
                            }
                        },
                    );
                    let _ = hyper::server::conn::http2::Builder::new(
                        hyper_util::rt::TokioExecutor::new(),
                    )
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
                });
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    pub(crate) fn server(chain_name: &'static str, sapling_activation_height: u64) -> Server {
        Server {
            chain_name,
            sapling_activation_height,
            tip: 3_623_400,
            transactions: Vec::new(),
            height: 3_623_300,
            listed: Vec::new(),
            moved: Vec::new(),
            address: String::new(),
            tree_height: None,
        }
    }

    /// A session is opened on a server that names the wallet's network
    /// before anything else is asked: a testnet server is passed over for a
    /// mainnet wallet, and with no other server the session is refused, as
    /// a mainnet server is for a testnet wallet.
    #[tokio::test]
    async fn a_session_is_on_the_wallet_network() {
        let testnet = serve(server("test", 280_000)).await;
        let mut mainnet = server("main", 419_200);
        let (raw, txid) = mined().remove(0);
        mainnet.transactions.push((txid, raw.clone()));
        let mainnet = serve(mainnet).await;

        let client = |urls: &[&String]| {
            LightwalletdClient::new(Arc::new(urls.iter().map(|url| url.to_string()).collect()))
        };
        let mut session = client(&[&testnet, &mainnet])
            .session_on(Chain::Zcash)
            .await
            .unwrap();
        assert_eq!(session.tip, 3_623_400);
        assert_eq!(
            session.transaction(txid).await.unwrap(),
            Some((raw, Some(3_623_300)))
        );

        let refused = client(&[&testnet])
            .session_on(Chain::Zcash)
            .await
            .err()
            .unwrap();
        assert_eq!(
            refused,
            ApiError::WrongNetwork(format!("{testnet} serves the test network, not Zcash"))
        );
        assert!(matches!(
            client(&[&mainnet]).session_on(Chain::ZcashTestnet).await,
            Err(ApiError::WrongNetwork(_))
        ));
    }

    /// What a server answers for an id or a height is refused unless it is
    /// that id's or that height's: another transaction's bytes for an id,
    /// and a tree state of another block.
    #[tokio::test]
    async fn an_answer_for_another_id_or_height_is_refused() {
        let mined = mined();
        let mut lying = server("main", 419_200);
        // The V6 transaction's bytes answered for the V5's id.
        lying.transactions.push((mined[0].1, mined[1].0.clone()));
        lying.tree_height = Some(3_623_000);
        let url = serve(lying).await;
        let mut session = LightwalletdClient::new(Arc::new(vec![url]))
            .session_on(Chain::Zcash)
            .await
            .unwrap();
        let refusal = session.transaction(mined[0].1).await.unwrap_err();
        assert!(
            refusal.to_string().contains(&format!(
                "asked for transaction {}, answered with {}",
                TxId::from_bytes(mined[0].1),
                TxId::from_bytes(mined[1].1)
            )),
            "{refusal}"
        );
        assert_eq!(session.transaction([7; 32]).await.unwrap(), None);
        assert_eq!(
            session.tree_state(3_623_099).await.unwrap_err(),
            ApiError::Decode(
                "lightwalletd: asked for the tree state at block 3623099, answered with block 3623000"
                    .into()
            )
        );
        assert_eq!(
            session.tree_state(3_623_000).await.unwrap().height,
            3_623_000
        );
    }
}
