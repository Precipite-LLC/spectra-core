//! What the staged-send tests share: a service holding one imported wallet,
//! its network's one endpoint a mock node, and the build, sign and broadcast
//! stages run against it.
use super::*;
use crate::derivation::import::{WalletImportCommit, WalletImportKind, WalletImportRequest};
use crate::send::SendExecutionRequest;
use crate::send::stages::SendArtifact;
use serde_json::Value;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

/// What a wallet is imported from.
pub(crate) enum Secret<'a> {
    Key(&'a str),
    Phrase(&'a str),
}

/// A mock node answering each request from its path and JSON body (`Null`
/// for a body that is none): `None` is a 404.
pub(crate) async fn node(
    answer: impl Fn(&str, &Value) -> Option<Value> + Send + Sync + 'static,
) -> MockServer {
    node_at(move |url, body| answer(url.path(), body)).await
}

/// [`node`] answering from the whole URL, its query included.
pub(crate) async fn node_at(
    answer: impl Fn(&reqwest::Url, &Value) -> Option<Value> + Send + Sync + 'static,
) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let body = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            match answer(&request.url, &body) {
                Some(value) => ResponseTemplate::new(200).set_body_json(value),
                None => {
                    ResponseTemplate::new(404).set_body_json(serde_json::json!({"status": 404}))
                }
            }
        })
        .mount(&server)
        .await;
    server
}

/// Esplora's answers about the transaction that etched the rune `840000:3`,
/// divisible to `places` as an etching of `runestones.json` is: the block,
/// the transaction at the rune's place in it, and its bytes; `None` for a
/// read of anything else. Fractal Bitcoin's lists the block's transactions
/// and names none by its place.
pub(crate) fn etching_answer(
    chain: Chain,
    places: u64,
    parts: &[&str],
) -> Option<ResponseTemplate> {
    let fixture: Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/runestones.json")).unwrap();
    let etchings = fixture["etchings"].as_array().unwrap();
    let script = etchings
        .iter()
        .find(|case| case["divisibility"] == places)
        .and_then(|case| case["script"].as_str())
        .unwrap();
    let etching = bitcoin::Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![bitcoin::TxIn::default()],
        output: vec![bitcoin::TxOut {
            value: bitcoin::Amount::ZERO,
            script_pubkey: hex::decode(script).unwrap().into(),
        }],
    };
    let txid = etching.compute_txid().to_string();
    let block = "84".repeat(32);
    let lists = chain == Chain::FractalBitcoin;
    let found = ResponseTemplate::new(200);
    Some(match parts {
        ["block-height", "840000"] => found.set_body_string(block),
        ["block", _, "txid", _] if lists => ResponseTemplate::new(404),
        ["block", hash, "txid", "3"] if *hash == block => found.set_body_string(txid),
        ["block", hash, "txids"] if *hash == block => {
            let other = |n: u8| hex::encode([n; 32]);
            found.set_body_json([other(0), other(1), other(2), txid])
        }
        ["tx", id, "hex"] if *id == txid => {
            found.set_body_string(bitcoin::consensus::encode::serialize_hex(&etching))
        }
        _ => return None,
    })
}

/// The JSON-RPC method of each request `server` received, in order.
pub(crate) async fn methods(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter_map(|request| {
            serde_json::from_slice::<Value>(&request.body).ok()?["method"]
                .as_str()
                .map(str::to_string)
        })
        .collect()
}

/// The path of each request `server` received, in order.
pub(crate) async fn paths(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.url.path().to_string())
        .collect()
}

impl WalletService {
    /// The typed content `artifact` was prepared with, as stored.
    pub(crate) async fn prepared_payload(
        &self,
        artifact: &SendArtifact,
    ) -> crate::send::stages::PreparedPayload {
        self.load_send_artifact(artifact.id.clone())
            .await
            .unwrap()
            .prepared
    }

    /// That content as JSON, for a test that reads it field by field.
    pub(crate) async fn prepared_json(&self, artifact: &SendArtifact) -> Value {
        let prepared = self.prepared_payload(artifact).await;
        serde_json::from_str(&serde_json::to_string(&prepared).unwrap()).unwrap()
    }
}

pub(crate) struct Wallet {
    pub service: Arc<WalletService>,
    pub id: String,
    pub address: String,
    pub chain: Chain,
    database: crate::test_support::TempPath,
}

impl Wallet {
    /// A fresh store holding one wallet imported from `secret`, sealed with
    /// no password, whose network's only endpoint is `endpoint`.
    pub(crate) async fn import(chain: Chain, endpoint: &str, secret: Secret<'_>) -> Self {
        let service = WalletService::serving(vec![ChainEndpoints {
            chain_id: chain,
            endpoints: vec![endpoint.to_string()],
            capabilities: EndpointCapability::ALL.to_vec(),
        }])
        .unwrap();
        service.set_secret_store(Arc::new(
            crate::secrets::backends::InMemorySecretStore::new(),
        ));
        let database = crate::test_support::temp_path("staged-send.sqlite");
        service
            .opened(database.to_string_lossy().into())
            .await
            .unwrap();
        let (kind, seed_phrase, private_key) = match secret {
            Secret::Key(key) => (WalletImportKind::PrivateKey, None, Some(key.to_string())),
            Secret::Phrase(phrase) => (WalletImportKind::Phrase, Some(phrase.to_string()), None),
        };
        let wallet = service
            .import_wallets(WalletImportCommit {
                password: None,
                request: WalletImportRequest {
                    wallet_name: "Sender".into(),
                    chain,
                    kind,
                },
                derivation_path: None,
                derivation_overrides: Default::default(),
                seed_phrase,
                private_key,
                restore_height: None,
                named_account: None,
                ton_wallet_version: None,
                upgrade_wallet_id: None,
                created: false,
            })
            .await
            .unwrap()
            .wallets
            .remove(0);
        let address = wallet.address.clone().unwrap();
        Self {
            service,
            id: wallet.id,
            address,
            chain,
            database,
        }
    }

    /// Add `url` as the user's endpoint for `api`, with every capability the
    /// API offers there.
    pub(crate) async fn add_endpoint(&self, api: &str, url: &str) {
        use crate::store::state::{AppSettingUpdate, StateCommand};
        let api_kind = self
            .chain
            .compatible_endpoint_apis()
            .into_iter()
            .find(|candidate| candidate.as_str() == api)
            .unwrap();
        self.service
            .apply_state_command(StateCommand::SetAppSetting {
                update: AppSettingUpdate::AddCustomEndpoint {
                    chain_id: self.chain,
                    api: api_kind,
                    endpoint: url.into(),
                    capabilities: crate::api::endpoint::endpoint_capability_options(
                        self.chain, api_kind,
                    ),
                },
            })
            .await
            .unwrap();
        // With the wallet's own where that serves the API too, and none of
        // the catalog's.
        let served = self
            .service
            .configured_api_endpoints(self.chain, api_kind, &[])
            .await;
        assert!(
            served
                .iter()
                .any(|served| served == url.trim_end_matches('/'))
                && served
                    .iter()
                    .all(|url| url.starts_with("http://127.0.0.1:")),
            "{served:?}"
        );
    }

    /// Track the token `contract` under `standard` and give the wallet a
    /// holding of `amount` of it, as a refresh would have: what an owned
    /// preview quotes from. Returns the holding's key.
    pub(crate) async fn hold_token(
        &self,
        standard: &str,
        contract: &str,
        decimals: u32,
        amount: &str,
    ) -> String {
        use crate::store::state::StateCommand;
        self.service
            .apply_state_command(StateCommand::AddCustomToken {
                standard: crate::registry::TokenStandard::parse(standard),
                chain_id: self.chain,
                symbol: "TEST".into(),
                name: "Test".into(),
                contract: contract.into(),
                coingecko_id: String::new(),
                coinpaprika_id: String::new(),
                decimals: Some(decimals),
            })
            .await
            .unwrap();
        let holding = crate::store::wallet_domain::AssetHolding {
            id: String::new(),
            name: "Test".into(),
            symbol: "TEST".into(),
            coingecko_id: String::new(),
            chain_id: self.chain,
            token_standard: crate::registry::TokenStandard::parse(standard),
            contract_address: Some(contract.into()),
            amount: amount.into(),
        };
        let mut wallet = self.service.stored_wallet(&self.id).await.unwrap();
        wallet.holdings = vec![holding.clone()];
        self.service.upsert_wallet(wallet).await.unwrap();
        holding.deployment_id()
    }

    /// A send of `amount` of the network's coin to `to`.
    pub(crate) fn request(&self, to: &str, amount: &str) -> SendExecutionRequest {
        SendExecutionRequest {
            chain_id: self.chain,
            wallet_id: self.id.clone(),
            to_address: to.into(),
            amount_str: amount.into(),
            contract_address: None,
            token_standard: None,
            token_decimals: None,
            fee_rate_svb: None,
            fee_sat: None,
            gas_budget: None,
            fee_amount: None,
            evm_overrides: None,
            memo: None,
            coins: Vec::new(),
            additional_payments: Vec::new(),
            fee_priority: None,
            expires_at: None,
        }
    }

    /// [`Self::request`] for `amount` of the token `contract`.
    pub(crate) fn token_request(
        &self,
        to: &str,
        amount: &str,
        contract: &str,
        decimals: u32,
    ) -> SendExecutionRequest {
        SendExecutionRequest {
            contract_address: Some(contract.into()),
            token_decimals: Some(decimals),
            ..self.request(to, amount)
        }
    }

    pub(crate) async fn build(
        &self,
        request: SendExecutionRequest,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        self.service.build_send(request).await
    }

    pub(crate) async fn sign(
        &self,
        artifact: &SendArtifact,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        self.service
            .sign_send(
                artifact.id.clone(),
                artifact.review_digest.clone(),
                None,
                None,
            )
            .await
    }

    pub(crate) async fn broadcast(
        &self,
        artifact: &SendArtifact,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let endpoints = self.service.send_endpoints(artifact.id.clone()).await?;
        let sent = self
            .service
            .broadcast_send(artifact.id.clone(), endpoints)
            .await?;
        // What a store moved to another device follows the send by.
        let stored = self.service.load_send_artifact(sent.id.clone()).await?;
        assert_eq!(
            crate::send::signed_id::vouches_for(&stored),
            has_a_vouching_id(&stored.prepared),
            "{:?}",
            sent.transaction_hash
        );
        Ok(sent)
    }

    /// Leave every stored send as a store moved to another device has it:
    /// with a MAC that is not of that device's key.
    pub(crate) fn move_to_another_device(&self) {
        rusqlite::Connection::open(&self.database)
            .unwrap()
            .execute("UPDATE send_macs SET mac = ?1", [hex::encode([0u8; 32])])
            .unwrap();
    }

    /// The artifact as stored now.
    pub(crate) async fn stored(&self, artifact: &SendArtifact) -> SendArtifact {
        self.service
            .inspect_send(artifact.id.clone())
            .await
            .unwrap()
    }

    /// Whether the store holds any built transaction.
    pub(crate) async fn built_nothing(&self) -> bool {
        self.service.list_sends().await.unwrap().is_empty()
    }

    /// Edit the stored artifact's JSON in place, as anything that can write
    /// the database file could.
    pub(crate) fn rewrite(&self, artifact: &SendArtifact, edit: impl FnOnce(&mut Value)) {
        let db = rusqlite::Connection::open(&self.database).unwrap();
        let payload: String = db
            .query_row(
                "SELECT payload FROM send_artifacts WHERE id=?1",
                [&artifact.id],
                |row| row.get(0),
            )
            .unwrap();
        let mut payload: Value = serde_json::from_str(&payload).unwrap();
        edit(&mut payload);
        db.execute(
            "UPDATE send_artifacts SET payload=?2 WHERE id=?1",
            rusqlite::params![artifact.id, payload.to_string()],
        )
        .unwrap();
    }
}

/// Whether the id of a transaction of this kind vouches for what proves that
/// it never landed.
fn has_a_vouching_id(prepared: &crate::send::stages::PreparedPayload) -> bool {
    use crate::send::stages::PreparedPayload as P;
    matches!(
        prepared,
        P::Evm(_)
            | P::Algorand(_)
            | P::Cardano(_)
            | P::Vechain(_)
            | P::Starknet(_)
            | P::Filecoin(_)
            | P::Tron(_)
            | P::Sui(_)
            | P::SuiMerge(_)
            | P::Hedera(_)
            | P::Xrp { .. }
            | P::XrpIssuedPayment(_)
            | P::XrpTrustSet(_)
            | P::XrpAccountDelete { .. }
            | P::Stellar { .. }
            | P::StellarAssetPayment(_)
            | P::StellarChangeTrust(_)
            | P::StellarAccountMerge { .. }
            | P::Aptos(_)
            | P::Cosmos(_)
            | P::Near { .. }
            | P::NearFunctionCall(_)
            | P::NearDeleteKey(_)
    )
}

/// What a refusal says, for an assertion on its words.
pub(crate) fn refusal<T: std::fmt::Debug>(result: Result<T, SpectraBridgeError>) -> String {
    result.unwrap_err().to_string()
}

/// Whether `a` and `b` are one address of `chain`'s: the same text, or the
/// same script written in two of its forms (Bitcoin Cash's legacy and
/// CashAddr), as an indexer answers either for the other.
pub(crate) fn same_utxo_address(chain: Chain, a: &str, b: &str) -> bool {
    use crate::derivation::utxo_address::parse_utxo_address;
    a == b
        || matches!(
            (parse_utxo_address(chain, a), parse_utxo_address(chain, b)),
            (Ok(a), Ok(b)) if a == b
        )
}
