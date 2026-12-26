//! A Bitcoin stake through Babylon Genesis, against one mock serving
//! Esplora, the Ordinals indexer and a Babylon Genesis node: registered by
//! the user's Babylon Genesis wallet before its staking transaction reaches
//! Bitcoin, which waits for the covenant committee; unbonded with the
//! committee's signatures, then withdrawn once the unbonding has passed.
//! What either network would refuse is refused before anything is signed.
use super::*;
use crate::api::cosmos_rest::staking_params;
use crate::derivation::import::{WalletImportCommit, WalletImportKind, WalletImportRequest};
use crate::send::stages::SendArtifact;
use crate::service::send_stage_support::refusal;
use crate::staking::babylon::registration::proto::MsgCreateBtcDelegation;
use bitcoin::consensus::encode::deserialize;
use serde_json::{Value, json};
use std::str::FromStr as _;
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const PHRASE: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
/// What the wallet holds, in one plain coin, and what it stakes.
const HELD: u64 = 1_000_000;
const STAKED: &str = "0.005";
const STAKE: u64 = 500_000;
const UNBONDING_BLOCKS: u64 = 20;
const UNBONDING_FEE: u64 = 2_000;
const STAKING_BLOCKS: u64 = 1_000;

fn key(byte: u8) -> bitcoin::secp256k1::SecretKey {
    bitcoin::secp256k1::SecretKey::from_slice(&[byte; 32]).unwrap()
}

fn x_only(secret: &bitcoin::secp256k1::SecretKey) -> [u8; 32] {
    secret
        .x_only_public_key(&bitcoin::secp256k1::Secp256k1::signing_only())
        .0
        .serialize()
}

/// The covenant committee: nine members, six of whom sign.
fn committee() -> Vec<bitcoin::secp256k1::SecretKey> {
    (1..=9).map(key).collect()
}

fn script_of(address: &str) -> Vec<u8> {
    bitcoin::Address::from_str(address)
        .unwrap()
        .assume_checked()
        .script_pubkey()
        .to_bytes()
}

fn provider() -> [u8; 32] {
    x_only(&key(10))
}

fn params() -> Value {
    use base64::Engine as _;
    json!({
        "covenant_pks": committee().iter().map(|k| hex::encode(x_only(k))).collect::<Vec<_>>(),
        "covenant_quorum": 6,
        "min_staking_value_sat": "100000",
        "max_staking_value_sat": "100000000",
        "min_staking_time_blocks": 100,
        "max_staking_time_blocks": STAKING_BLOCKS,
        "slashing_pk_script": base64::engine::general_purpose::STANDARD.decode("agdiYWJ5bG9u")
            .map(|script| base64::engine::general_purpose::STANDARD.encode(script)).unwrap(),
        "min_slashing_tx_fee_sat": "1000",
        "slashing_rate": "0.001000000000000000",
        "unbonding_time_blocks": UNBONDING_BLOCKS,
        "unbonding_fee_sat": UNBONDING_FEE.to_string(),
        "delegation_creation_base_gas_fee": "1000",
        "allow_list_expiration_height": "10",
        "btc_activation_height": 0,
    })
}

#[derive(Clone)]
struct Coin {
    txid: String,
    vout: u32,
    value: u64,
    script: Vec<u8>,
    height: Option<u64>,
}

/// What the two networks hold.
struct Ledger {
    tip: u64,
    coins: Vec<Coin>,
    /// The transaction the wallet's first coin is of: its id and its bytes.
    funding: (String, String),
    /// Every transaction Bitcoin took, the coins each spent, and the
    /// height each confirmed at.
    sent: Vec<bitcoin::Transaction>,
    spent: HashMap<String, Vec<Coin>>,
    confirmed: HashMap<String, u64>,
    babylon_height: u64,
    sequence: u64,
    balance: u128,
    provider_jailed: bool,
    /// The gas a simulated registration uses.
    gas_used: u64,
    registrations: usize,
    /// The registered stake, where it stands and whether the committee
    /// has signed it.
    delegation: Option<(MsgCreateBtcDelegation, &'static str, bool)>,
    /// How many more reads of it Babylon answers that it holds none, as
    /// before the registration's block.
    unseen: usize,
    /// The unbonding fee the staking parameters in force name.
    unbonding_fee: u64,
}

/// What another Babylon Genesis server says otherwise than the first.
type Lie = fn(&mut Ledger);

fn honest(_: &mut Ledger) {}

impl Ledger {
    fn delegation(&self) -> Option<Value> {
        use base64::Engine as _;
        let (message, status, signed) = self.delegation.as_ref()?;
        let signatures: Vec<Value> = if *signed {
            let terms = crate::staking::babylon::terms(
                &staking_params(&params(), 1).unwrap(),
                message.btc_pk.clone().try_into().unwrap(),
                vec![provider()],
                message.staking_time,
            )
            .unwrap();
            let staking: bitcoin::Transaction = deserialize(&message.staking_tx).unwrap();
            let digest = terms
                .unbonding(
                    bitcoin::OutPoint {
                        txid: staking.compute_txid(),
                        vout: 0,
                    },
                    message.staking_value as u64,
                )
                .unwrap()
                .sighash()
                .unwrap();
            committee()[..6]
                .iter()
                .map(|member| {
                    json!({"pk": hex::encode(x_only(member)), "sig": base64::engine::general_purpose::STANDARD
                        .encode(crate::staking::babylon::tx::sign(member, digest))})
                })
                .collect()
        } else {
            Vec::new()
        };
        Some(json!({
            "staker_addr": message.staker_addr,
            "btc_pk": hex::encode(&message.btc_pk),
            "fp_btc_pk_list": message.fp_btc_pk_list.iter().map(hex::encode).collect::<Vec<_>>(),
            "staking_time": message.staking_time,
            "unbonding_time": message.unbonding_time,
            "total_sat": message.staking_value.to_string(),
            "staking_tx_hex": hex::encode(&message.staking_tx),
            "staking_output_idx": 0,
            "status_desc": status,
            "params_version": 1,
            "covenant_sigs": signatures,
            "undelegation_response": {"covenant_unbonding_sig_list": signatures},
        }))
    }

    /// Whether the delegation `held` was staked by the transaction `txid`.
    fn staked_by(&self, held: &Value, txid: &str) -> bool {
        let raw = hex::decode(held["staking_tx_hex"].as_str().unwrap()).unwrap();
        let staking: bitcoin::Transaction = deserialize(&raw).unwrap();
        staking.compute_txid().to_string() == txid
    }

    /// Bitcoin takes `raw`: its inputs are spent, its outputs held
    /// unconfirmed.
    fn take(&mut self, raw: &str) -> String {
        let transaction: bitcoin::Transaction = deserialize(&hex::decode(raw).unwrap()).unwrap();
        let txid = transaction.compute_txid().to_string();
        for input in &transaction.input {
            let outpoint = (
                input.previous_output.txid.to_string(),
                input.previous_output.vout,
            );
            let (spent, kept) = std::mem::take(&mut self.coins)
                .into_iter()
                .partition(|coin| (coin.txid.clone(), coin.vout) == outpoint);
            self.coins = kept;
            self.spent
                .entry(txid.clone())
                .or_default()
                .extend::<Vec<Coin>>(spent);
        }
        for (vout, output) in transaction.output.iter().enumerate() {
            self.coins.push(Coin {
                txid: txid.clone(),
                vout: vout as u32,
                value: output.value.to_sat(),
                script: output.script_pubkey.to_bytes(),
                height: None,
            });
        }
        self.sent.push(transaction);
        txid
    }

    /// The next block confirms everything Bitcoin holds unconfirmed.
    fn mine(&mut self) {
        self.tip += 1;
        for coin in &mut self.coins {
            if coin.height.is_none() {
                coin.height = Some(self.tip);
                self.confirmed.insert(coin.txid.clone(), self.tip);
            }
        }
    }

    /// Esplora's history of `address`: every transaction Bitcoin took that
    /// pays or spends it, the newest first.
    fn history(&self, address: &str) -> Value {
        let script = script_of(address);
        let named = |script: &[u8], value: u64| {
            json!({"scriptpubkey_address": bitcoin::Address::from_script(
                bitcoin::Script::from_bytes(script), bitcoin::Network::Bitcoin).ok()
                .map(|address| address.to_string()), "value": value})
        };
        json!(
            self.sent
                .iter()
                .rev()
                .filter_map(|transaction| {
                    let txid = transaction.compute_txid().to_string();
                    let spent = self.spent.get(&txid).cloned().unwrap_or_default();
                    let touches = spent.iter().any(|coin| coin.script == script)
                        || transaction.output.iter().any(|output| output.script_pubkey.as_bytes() == script);
                    let height = self.confirmed.get(&txid);
                    touches.then(|| json!({
                        "txid": txid,
                        "status": {"confirmed": height.is_some(), "block_height": height,
                            "block_time": height.map(|height| 1_700_000_000 + height * 600)},
                        "vin": spent.iter().map(|coin| json!({"prevout": named(&coin.script, coin.value)}))
                            .collect::<Vec<_>>(),
                        "vout": transaction.output.iter()
                            .map(|output| named(output.script_pubkey.as_bytes(), output.value.to_sat()))
                            .collect::<Vec<_>>(),
                        "fee": 1000,
                    }))
                })
                .collect::<Vec<_>>()
        )
    }

    fn held_by(&self, address: &str) -> Vec<&Coin> {
        let script = script_of(address);
        self.coins
            .iter()
            .filter(|coin| coin.script == script)
            .collect()
    }

    fn answer(&mut self, request: &Request) -> ResponseTemplate {
        let path = request.url.path().to_string();
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let json = |value: Value| ResponseTemplate::new(200).set_body_json(value);
        let text = |value: String| ResponseTemplate::new(200).set_body_string(value);
        match parts.as_slice() {
            ["blocks", "tip", "height"] => text(self.tip.to_string()),
            ["block-height", height] => {
                let (identity, hash) = Chain::Bitcoin.identity_block().unwrap();
                assert_eq!(height.parse::<u64>().unwrap(), identity);
                text(hash)
            }
            ["fee-estimates"] => json(json!({"1": 2.0, "6": 2.0, "144": 1.0})),
            ["address", address, "utxo"] => json(json!(
                self.held_by(address)
                    .iter()
                    .map(|coin| json!({"txid": coin.txid, "vout": coin.vout, "value": coin.value,
                        "status": {"confirmed": coin.height.is_some(), "block_height": coin.height}}))
                    .collect::<Vec<_>>()
            )),
            ["address", address] => {
                let count = self.history(address).as_array().map_or(0, Vec::len)
                    + usize::from(!self.held_by(address).is_empty());
                let held: u64 = self.held_by(address).iter().map(|coin| coin.value).sum();
                json(json!({"address": address,
                    "chain_stats": {"funded_txo_sum": held, "spent_txo_sum": 0, "tx_count": count},
                    "mempool_stats": {"funded_txo_sum": 0, "spent_txo_sum": 0, "tx_count": 0}}))
            }
            ["address", address, "txs"] => json(self.history(address)),
            ["address", _, "txs", "chain", _] => json(json!([])),
            ["tx", txid, "status"] => json(match self.confirmed.get(*txid) {
                Some(height) => json!({"confirmed": true, "block_height": height}),
                None => json!({"confirmed": false}),
            }),
            ["tx", txid, "hex"] if self.funding.0 == *txid => text(self.funding.1.clone()),
            ["tx", txid, "hex"] => match self
                .sent
                .iter()
                .find(|transaction| transaction.compute_txid().to_string() == *txid)
            {
                Some(transaction) => text(bitcoin::consensus::encode::serialize_hex(transaction)),
                None => ResponseTemplate::new(404).set_body_string("Transaction not found"),
            },
            ["tx"] => {
                let raw = String::from_utf8(request.body.clone()).unwrap();
                text(self.take(&raw))
            }
            ["ordinals", "v1", "indexer", "height", _, "block"] => {
                let (identity, hash) = Chain::Bitcoin.identity_block().unwrap();
                json(json!({"code": 0, "msg": "ok", "data": {"id": hash, "height": identity}}))
            }
            ["ordinals", "v1", "indexer", rest @ ("runes" | "brc20"), height] => json(
                crate::api::unisat_open_api::indexed_height_answer(
                    &[*rest, *height],
                    u64::from(u32::MAX),
                )
                .unwrap(),
            ),
            ["ordinals", "v1", "indexer", "address", address, "available-utxo-data"] => {
                let held: Vec<(String, u32, u64)> = self
                    .held_by(address)
                    .iter()
                    .filter(|coin| coin.height.is_some())
                    .map(|coin| (coin.txid.clone(), coin.vout, coin.value))
                    .collect();
                json(crate::api::unisat_open_api::available_answer(
                    Chain::Bitcoin,
                    address,
                    &held,
                ))
            }
            ["babylon", rest @ ..] => self.babylon(rest, request),
            _ => ResponseTemplate::new(404).set_body_string(format!("unexpected {path}")),
        }
    }

    fn babylon(&mut self, parts: &[&str], request: &Request) -> ResponseTemplate {
        let json = |value: Value| ResponseTemplate::new(200).set_body_json(value);
        let provider_json = || {
            json!({"btc_pk": hex::encode(provider()), "description": {"moniker": "Finality"},
                "commission": "0.050000000000000000", "slashed_babylon_height": "0",
                "slashed_btc_height": 0, "jailed": self.provider_jailed, "soft_deleted": false})
        };
        match parts {
            [
                "cosmos",
                "base",
                "tendermint",
                "v1beta1",
                "blocks",
                "latest",
            ] => json(
                json!({"block": {"header": {"chain_id": "bbn-1", "height": self.babylon_height.to_string()}}}),
            ),
            ["babylon", "btcstaking", "v1", "params", "btc_height", _] => {
                let mut params = params();
                params["unbonding_fee_sat"] = self.unbonding_fee.to_string().into();
                json(json!({"params": params, "version": 1}))
            }
            ["babylon", "btcstaking", "v1", "params", "1"] => json(json!({"params": params()})),
            ["babylon", "btclightclient", "v1", "tip"] => {
                json(json!({"header": {"height": self.tip}}))
            }
            ["babylon", "btcstaking", "v1", "finality_providers"] => json(
                json!({"finality_providers": [provider_json()], "pagination": {"next_key": null}}),
            ),
            [
                "babylon",
                "btcstaking",
                "v1",
                "finality_providers",
                key,
                "finality_provider",
            ] => {
                if *key == hex::encode(provider()) {
                    json(json!({"finality_provider": provider_json()}))
                } else {
                    ResponseTemplate::new(404)
                        .set_body_json(json!({"code": 5, "message": "not found"}))
                }
            }
            ["babylon", "finality", "v1", "finality_providers", _] => json(json!({
                "finality_providers": [{"btc_pk_hex": hex::encode(provider()),
                    "voting_power": "1000", "jailed": self.provider_jailed}]
            })),
            ["babylon", "btcstaking", "v1", "btc_delegation", txid] => match self
                .delegation()
                .filter(|held| self.staked_by(held, txid))
            {
                Some(delegation) if self.unseen == 0 => json(json!({"btc_delegation": delegation})),
                held => {
                    self.unseen -= usize::from(held.is_some());
                    ResponseTemplate::new(500).set_body_json(json!({"code": 2,
                    "message": "codespace btcstaking code 1102: the BTC delegation is not found"}))
                }
            },
            ["cosmos", "auth", "v1beta1", "accounts", address] => json(json!({"account": {
                "@type": "/cosmos.auth.v1beta1.BaseAccount", "address": address,
                "account_number": "42", "sequence": self.sequence.to_string()}})),
            ["cosmos", "bank", "v1beta1", _, _, "by_denom"] => {
                json(json!({"balance": {"denom": "ubbn", "amount": self.balance.to_string()}}))
            }
            ["cosmos", "tx", "v1beta1", "simulate"] => json(
                json!({"gas_info": {"gas_wanted": "0", "gas_used": self.gas_used.to_string()}}),
            ),
            ["cosmos", "tx", "v1beta1", "txs"] => {
                use base64::Engine as _;
                use prost::Message as _;
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(body["tx_bytes"].as_str().unwrap())
                    .unwrap();
                let tx = crate::send::cosmos::proto::TxRaw::decode(raw.as_slice()).unwrap();
                let tx_body =
                    crate::send::cosmos::proto::TxBody::decode(tx.body_bytes.as_slice()).unwrap();
                let message =
                    MsgCreateBtcDelegation::decode(tx_body.messages[0].value.as_slice()).unwrap();
                self.registrations += 1;
                self.sequence += 1;
                self.delegation = Some((message, "PENDING", false));
                json(json!({"tx_response": {"code": 0, "txhash": "AB".repeat(32)}}))
            }
            _ => ResponseTemplate::new(404).set_body_string(format!("unexpected {parts:?}")),
        }
    }
}

/// A wallet on `chain` imported from the phrase, unsealed: its id and
/// address.
async fn import(service: &WalletService, chain: Chain) -> (String, String) {
    import_sealed(service, chain, PHRASE, None).await
}

/// A wallet on `chain` imported from `phrase`, sealed with `password` when
/// one is given: its id and address.
async fn import_sealed(
    service: &WalletService,
    chain: Chain,
    phrase: &str,
    password: Option<&str>,
) -> (String, String) {
    let wallet = service
        .import_wallets(WalletImportCommit {
            password: password.map(str::to_owned),
            request: WalletImportRequest {
                wallet_name: chain.str_id().into(),
                chain,
                kind: WalletImportKind::Phrase,
            },
            derivation_path: None,
            derivation_overrides: Default::default(),
            seed_phrase: Some(phrase.into()),
            private_key: None,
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
    (wallet.id, wallet.address.unwrap())
}

struct Staking {
    service: Arc<WalletService>,
    bitcoin: String,
    babylon: String,
    owner: String,
    ledger: Arc<Mutex<Ledger>>,
    _servers: Vec<MockServer>,
    _database: crate::test_support::TempPath,
}

impl Staking {
    async fn new() -> Self {
        Self::served(None).await
    }

    /// Served by one server, and where `other` is given, by a second for
    /// Babylon Genesis, which answers from the same ledger as changed by the
    /// lie `other` holds.
    async fn served(other: Option<Arc<Mutex<Lie>>>) -> Self {
        let ledger = Arc::new(Mutex::new(Ledger {
            tip: 900,
            coins: Vec::new(),
            funding: Default::default(),
            sent: Vec::new(),
            spent: HashMap::new(),
            confirmed: HashMap::new(),
            babylon_height: 100,
            sequence: 3,
            balance: 1_000_000,
            provider_jailed: false,
            gas_used: 1_000_000,
            registrations: 0,
            delegation: None,
            unseen: 0,
            unbonding_fee: UNBONDING_FEE,
        }));
        let reads = ledger.clone();
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(move |request: &Request| reads.lock().unwrap().answer(request))
            .mount(&server)
            .await;
        let mut nodes = vec![format!("{}/babylon", server.uri())];
        let mut servers = vec![server];
        if let Some(lie) = other {
            let (reads, server) = (ledger.clone(), MockServer::start().await);
            Mock::given(any())
                .respond_with(move |request: &Request| {
                    let mut ledger = reads.lock().unwrap();
                    let truth = (
                        ledger.provider_jailed,
                        ledger.unbonding_fee,
                        ledger.delegation.clone(),
                    );
                    let lie = *lie.lock().unwrap();
                    lie(&mut ledger);
                    let answer = ledger.answer(request);
                    if request.method == "GET" {
                        (
                            ledger.provider_jailed,
                            ledger.unbonding_fee,
                            ledger.delegation,
                        ) = truth;
                    }
                    answer
                })
                .mount(&server)
                .await;
            nodes.push(format!("{}/babylon", server.uri()));
            servers.push(server);
        }
        let service = WalletService::serving(vec![
            ChainEndpoints {
                chain_id: Chain::Bitcoin,
                endpoints: vec![servers[0].uri()],
                capabilities: EndpointCapability::ALL.to_vec(),
            },
            ChainEndpoints {
                chain_id: Chain::Babylon,
                endpoints: nodes,
                capabilities: EndpointCapability::ALL.to_vec(),
            },
        ])
        .unwrap();
        service.set_secret_store(Arc::new(
            crate::secrets::backends::InMemorySecretStore::new(),
        ));
        let database = crate::test_support::temp_path("babylon-staking.sqlite");
        service
            .opened(database.to_string_lossy().into())
            .await
            .unwrap();
        let (bitcoin, owner) = import(&service, Chain::Bitcoin).await;
        let (babylon, _) = import(&service, Chain::Babylon).await;
        let script = script_of(&owner);
        let funding = crate::service::send_stage_support::funding(0xaa, 0, script.clone(), HELD);
        {
            let mut ledger = ledger.lock().unwrap();
            ledger.coins.push(Coin {
                txid: funding.0.clone(),
                vout: 0,
                value: HELD,
                script,
                height: Some(800),
            });
            ledger.funding = funding;
        }
        Self {
            service,
            bitcoin,
            babylon,
            owner,
            ledger,
            _servers: servers,
            _database: database,
        }
    }

    fn request(&self, action: StakingAction) -> StakingRequest {
        StakingRequest {
            wallet_id: self.bitcoin.clone(),
            chain_id: Chain::Bitcoin,
            action,
            validator_id: None,
            position_id: None,
            amount: None,
            lockup_seconds: None,
            registration_wallet_id: None,
        }
    }

    fn stake(&self) -> StakingRequest {
        StakingRequest {
            validator_id: Some(hex::encode(provider())),
            amount: Some(STAKED.into()),
            registration_wallet_id: Some(self.babylon.clone()),
            ..self.request(StakingAction::Stake)
        }
    }

    fn on(&self, position: &str, action: StakingAction) -> StakingRequest {
        StakingRequest {
            position_id: Some(position.into()),
            ..self.request(action)
        }
    }

    async fn build(&self, request: StakingRequest) -> Result<SendArtifact, SpectraBridgeError> {
        self.service.build_staking(request, None).await
    }

    async fn sign(&self, artifact: &SendArtifact) -> SendArtifact {
        self.service
            .sign_send(
                artifact.id.clone(),
                artifact.review_digest.clone(),
                None,
                None,
            )
            .await
            .unwrap()
    }

    async fn broadcast(&self, artifact: &SendArtifact) -> Result<SendArtifact, SpectraBridgeError> {
        let endpoints = self
            .service
            .send_endpoints(artifact.id.clone())
            .await
            .unwrap();
        self.service
            .broadcast_send(artifact.id.clone(), endpoints)
            .await
    }

    async fn positions(&self) -> Vec<crate::staking::StakingPosition> {
        self.service
            .fetch_staking_positions(self.bitcoin.clone(), Chain::Bitcoin, vec![], None)
            .await
            .unwrap()
    }

    /// Babylon says the registered stake is `status`, and lists the
    /// committee's signatures where it has `signed`.
    fn stands(&self, status: &'static str, signed: bool) {
        let mut ledger = self.ledger.lock().unwrap();
        let delegation = ledger.delegation.as_mut().unwrap();
        (delegation.1, delegation.2) = (status, signed);
    }

    fn sent(&self) -> Vec<bitcoin::Transaction> {
        self.ledger.lock().unwrap().sent.clone()
    }

    fn mine(&self, blocks: u64) {
        let mut ledger = self.ledger.lock().unwrap();
        for _ in 0..blocks {
            ledger.mine();
        }
    }
}

#[tokio::test]
async fn a_stake_registers_first_then_unbonds_and_withdraws() {
    let staking = Staking::new().await;
    let validators = staking
        .service
        .fetch_staking_validators(Chain::Bitcoin, StakingAction::Stake)
        .await
        .unwrap();
    assert_eq!(validators.len(), 1);
    assert_eq!(validators[0].identifier, hex::encode(provider()));

    let built = staking.build(staking.stake()).await.unwrap();
    let terms = built
        .review
        .staking
        .as_ref()
        .unwrap()
        .bitcoin_stake
        .clone()
        .unwrap();
    assert_eq!(terms.staking_blocks as u64, STAKING_BLOCKS);
    assert_eq!(terms.unbonding_blocks as u64, UNBONDING_BLOCKS);
    assert_eq!(terms.unbonding_fee, "0.00002");
    assert_eq!((terms.covenant_quorum, terms.covenant_members), (6, 9));
    // A thousandth of 500,000 satoshis burned, and the slashing's own fee.
    assert_eq!(terms.slashing_rate, "0.001");
    assert_eq!(terms.slashed_amount, "0.000005");
    assert_eq!(terms.slashing_fee, "0.00001");
    // 1,000,000 gas and 40% headroom at 0.007 ubbn.
    assert_eq!(terms.registration_fee, "0.0098");
    let signed = staking.sign(&built).await;
    assert!(staking.sent().is_empty() && staking.ledger.lock().unwrap().registrations == 0);

    // Babylon takes the registration first; the stake waits for the
    // committee, then goes to Bitcoin as it was registered.
    let registered = refusal(staking.broadcast(&signed).await);
    assert!(
        registered.contains("took the stake's registration"),
        "{registered}"
    );
    assert_eq!(staking.ledger.lock().unwrap().registrations, 1);
    let pending = refusal(staking.broadcast(&signed).await);
    assert!(
        pending.contains("has not signed the stake yet"),
        "{pending}"
    );
    assert_eq!(staking.ledger.lock().unwrap().registrations, 1);
    staking.stands("VERIFIED", true);
    staking.broadcast(&signed).await.unwrap();
    let [staked] = <[_; 1]>::try_from(staking.sent()).unwrap();
    let txid = staked.compute_txid().to_string();
    assert_eq!(signed.transaction_hash.as_deref(), Some(txid.as_str()));
    let registered = staking.ledger.lock().unwrap().delegation.clone().unwrap().0;
    assert_eq!(registered.staking_tx, {
        let mut unsigned = staked.clone();
        unsigned
            .input
            .iter_mut()
            .for_each(|input| input.witness.clear());
        bitcoin::consensus::encode::serialize(&unsigned)
    });
    assert_eq!(
        registered.staker_addr,
        staking
            .service
            .stored_wallet(&staking.babylon)
            .await
            .unwrap()
            .address
            .unwrap()
    );
    assert_eq!(staked.output[0].value.to_sat(), STAKE);

    // Not yet on Bitcoin, the stake is activating and nothing can be done.
    let [position] = <[_; 1]>::try_from(staking.positions().await).unwrap();
    assert_eq!(position.id, txid);
    assert_eq!(
        position.status,
        crate::staking::StakingPositionStatus::Activating
    );
    staking.mine(1);
    staking.stands("ACTIVE", true);
    let [position] = <[_; 1]>::try_from(staking.positions().await).unwrap();
    assert_eq!(
        position.status,
        crate::staking::StakingPositionStatus::Active
    );
    assert_eq!(position.available_actions, [StakingAction::Unstake]);
    assert_eq!(position.staked_amount_smallest_unit, STAKE.to_string());
    let early = refusal(
        staking
            .build(staking.on(&txid, StakingAction::Withdraw))
            .await,
    );
    assert!(early.contains("unlocks at block"), "{early}");

    // Unbonded with the committee's quorum, the stake's bitcoin waits out
    // the unbonding and is withdrawn to the wallet.
    let unbond = staking
        .build(staking.on(&txid, StakingAction::Unstake))
        .await
        .unwrap();
    let unbond = staking.sign(&unbond).await;
    staking.broadcast(&unbond).await.unwrap();
    let unbonding = staking.sent().pop().unwrap();
    assert_eq!(unbonding.input[0].previous_output.txid.to_string(), txid);
    assert_eq!(unbonding.output[0].value.to_sat(), STAKE - UNBONDING_FEE);
    // The committee's six signatures, the staker's, the script and the
    // control block.
    let witness: Vec<_> = unbonding.input[0].witness.iter().collect();
    assert_eq!(witness.iter().filter(|item| item.len() == 64).count(), 7);
    staking.mine(1);
    staking.stands("UNBONDED", true);
    let [position] = <[_; 1]>::try_from(staking.positions().await).unwrap();
    assert_eq!(
        position.status,
        crate::staking::StakingPositionStatus::Unbonding
    );
    assert!(position.available_actions.is_empty());
    assert!(
        refusal(
            staking
                .build(staking.on(&txid, StakingAction::Withdraw))
                .await
        )
        .contains("unlocks at block")
    );
    staking.mine(UNBONDING_BLOCKS);
    let [position] = <[_; 1]>::try_from(staking.positions().await).unwrap();
    assert_eq!(
        position.status,
        crate::staking::StakingPositionStatus::Withdrawable
    );
    assert_eq!(position.available_actions, [StakingAction::Withdraw]);
    let withdraw = staking
        .build(staking.on(&txid, StakingAction::Withdraw))
        .await
        .unwrap();
    let withdraw = staking.sign(&withdraw).await;
    staking.broadcast(&withdraw).await.unwrap();
    let withdrawal = staking.sent().pop().unwrap();
    assert_eq!(
        withdrawal.input[0].previous_output.txid,
        unbonding.compute_txid()
    );
    assert_eq!(withdrawal.input[0].sequence.0 as u64, UNBONDING_BLOCKS);
    let script = bitcoin::Address::from_str(&staking.owner)
        .unwrap()
        .assume_checked()
        .script_pubkey();
    assert_eq!(withdrawal.output[0].script_pubkey, script);
    staking.mine(1);
    assert!(staking.positions().await.is_empty());
}

#[tokio::test]
async fn a_stake_neither_network_would_take_is_refused_before_signing() {
    let staking = Staking::new().await;
    let refused = |words: &'static str| {
        move |result: Result<SendArtifact, SpectraBridgeError>| {
            let text = refusal(result);
            assert!(text.contains(words), "{text} lacks {words}");
        }
    };
    refused("Choose the Babylon Genesis wallet")(
        staking
            .build(StakingRequest {
                registration_wallet_id: None,
                ..staking.stake()
            })
            .await,
    );
    refused("Choose a Babylon Genesis wallet that signs")(
        staking
            .build(StakingRequest {
                registration_wallet_id: Some(staking.bitcoin.clone()),
                ..staking.stake()
            })
            .await,
    );
    refused("Only a new stake names a registering wallet")(
        staking
            .build(StakingRequest {
                registration_wallet_id: Some(staking.babylon.clone()),
                ..staking.on(&"cc".repeat(32), StakingAction::Unstake)
            })
            .await,
    );
    refused("Babylon takes stakes of")(
        staking
            .build(StakingRequest {
                amount: Some("0.0005".into()),
                ..staking.stake()
            })
            .await,
    );
    refused("finality provider is not active")(
        staking
            .build(StakingRequest {
                validator_id: Some("11".repeat(32)),
                ..staking.stake()
            })
            .await,
    );
    staking.ledger.lock().unwrap().provider_jailed = true;
    refused("finality provider is not active")(staking.build(staking.stake()).await);
    staking.ledger.lock().unwrap().provider_jailed = false;
    staking.ledger.lock().unwrap().babylon_height = 5;
    refused("allow list")(staking.build(staking.stake()).await);
    staking.ledger.lock().unwrap().babylon_height = 100;
    staking.ledger.lock().unwrap().balance = 10;
    refused("needs 0.0098 BABY")(staking.build(staking.stake()).await);
    staking.ledger.lock().unwrap().balance = 1_000_000;
    // A simulation that says the registration uses more gas than Spectra
    // pays for: the fee would follow the node's figure.
    staking.ledger.lock().unwrap().gas_used = 10_000_001;
    refused("above the 10000000 Spectra pays for at most")(staking.build(staking.stake()).await);
    staking.ledger.lock().unwrap().gas_used = 1_000_000;
    refused("Babylon holds no such stake")(
        staking
            .build(staking.on(&"cc".repeat(32), StakingAction::Unstake))
            .await,
    );

    // A registering wallet is a Bitcoin stake's alone, and its password
    // signs nothing else.
    let (solana, _) = import(&staking.service, Chain::Solana).await;
    refused("Only a Bitcoin stake names a registering wallet")(
        staking
            .service
            .build_staking(
                StakingRequest {
                    wallet_id: solana,
                    chain_id: Chain::Solana,
                    registration_wallet_id: Some(staking.babylon.clone()),
                    ..staking.stake()
                },
                None,
            )
            .await,
    );
    let built = staking.build(staking.stake()).await.unwrap();
    let password = refusal(
        staking
            .service
            .sign_send(
                built.id.clone(),
                built.review_digest.clone(),
                None,
                Some("x".into()),
            )
            .await,
    );
    assert!(
        password.contains("Password") || password.contains("password"),
        "{password}"
    );
    assert!(staking.sent().is_empty());
}

/// A registration's gas limit is the simulation's figure and two fifths
/// more only up to the 10,000,000 a node's mempool admits: above about 7.1
/// million simulated, the limit is that cap, not one no node would take.
#[tokio::test]
async fn a_registrations_gas_limit_stops_at_what_a_mempool_admits() {
    let staking = Staking::new().await;
    // At 0.007 ubbn a gas: 7,000,000 × 1.4 is 9,800,000 gas, under the cap;
    // 8,000,000 × 1.4 would be 11,200,000, and 10,000,000 leaves no room.
    for (used, fee) in [
        (7_000_000, "0.0686"),
        (8_000_000, "0.07"),
        (10_000_000, "0.07"),
    ] {
        staking.ledger.lock().unwrap().gas_used = used;
        let built = staking.build(staking.stake()).await.unwrap();
        let terms = built.review.staking.unwrap().bitcoin_stake.unwrap();
        assert_eq!(terms.registration_fee, fee, "{used}");
    }
}

#[tokio::test]
async fn a_sealed_registering_wallet_signs_only_with_its_own_password() {
    let staking = Staking::new().await;
    let (sealed, _) = import_sealed(
        &staking.service,
        Chain::Babylon,
        "legal winner thank year wave sausage worth useful legal winner thank yellow",
        Some("babylon password"),
    )
    .await;
    let built = staking
        .build(StakingRequest {
            registration_wallet_id: Some(sealed),
            ..staking.stake()
        })
        .await
        .unwrap();
    for password in [None, Some("another password")] {
        let refused = refusal(
            staking
                .service
                .sign_send(
                    built.id.clone(),
                    built.review_digest.clone(),
                    None,
                    password.map(str::to_owned),
                )
                .await,
        );
        assert!(refused.to_lowercase().contains("password"), "{refused}");
    }
    let signed = staking
        .service
        .sign_send(
            built.id.clone(),
            built.review_digest.clone(),
            None,
            Some("babylon password".into()),
        )
        .await
        .unwrap();
    assert!(signed.transaction_hash.is_some());
    assert!(staking.sent().is_empty());
}

/// A registration whose sequence another transaction used can never land,
/// and its stake's bitcoin transaction never left the device: the refusal
/// says to discard it, and its coins go to the next stake whether or not it
/// is, unless Bitcoin has the transaction. Until then they are the stake's.
#[tokio::test]
async fn a_stake_whose_registration_was_overtaken_frees_its_coins() {
    let staking = Staking::new().await;
    let built = staking.build(staking.stake()).await.unwrap();
    // The registering wallet sends something else after the review.
    staking.ledger.lock().unwrap().sequence += 1;
    let stale = refusal(
        staking
            .service
            .sign_send(built.id.clone(), built.review_digest.clone(), None, None)
            .await,
    );
    assert!(stale.contains("sent another transaction"), "{stale}");

    let built = staking.build(staking.stake()).await.unwrap();
    let signed = staking.sign(&built).await;
    let held = refusal(staking.build(staking.stake()).await);
    assert!(
        held.contains("already spends some of this wallet's coins"),
        "{held}"
    );
    staking.ledger.lock().unwrap().sequence += 1;
    let overtaken = refusal(staking.broadcast(&signed).await);
    assert!(
        overtaken.contains("can no longer reach Babylon Genesis"),
        "{overtaken}"
    );
    assert_eq!(staking.ledger.lock().unwrap().registrations, 0);
    assert!(staking.sent().is_empty());

    // Handed to Bitcoin by other means, the transaction keeps its coins.
    let payload: Value = serde_json::from_str(signed.signed_payload.as_ref().unwrap()).unwrap();
    let handed = hex::decode(payload["staking_tx"].as_str().unwrap()).unwrap();
    let handed = deserialize(&handed).unwrap();
    staking.ledger.lock().unwrap().sent.push(handed);
    let held = refusal(staking.build(staking.stake()).await);
    assert!(
        held.contains("already spends some of this wallet's coins"),
        "{held}"
    );
    staking.ledger.lock().unwrap().sent.clear();
    let progress = staking.service.send_progress(signed.id.clone()).await;
    assert!(progress.unwrap().can_discard);
    let again = staking.build(staking.stake()).await.unwrap();
    let again = staking.sign(&again).await;
    let registered = refusal(staking.broadcast(&again).await);
    assert!(
        registered.contains("took the stake's registration"),
        "{registered}"
    );
}

/// A registration that lands between the reads of the stake and of its
/// wallet's sequence is what used the sequence: the stake waits for its
/// committee, and is not told that it can never register.
#[tokio::test]
async fn a_registration_landing_while_it_is_read_is_not_overtaken() {
    let staking = Staking::new().await;
    let built = staking.build(staking.stake()).await.unwrap();
    let signed = staking.sign(&built).await;
    refusal(staking.broadcast(&signed).await);
    staking.ledger.lock().unwrap().unseen = 1;
    let pending = refusal(staking.broadcast(&signed).await);
    assert!(
        pending.contains("has not signed the stake yet"),
        "{pending}"
    );
    let ledger = staking.ledger.lock().unwrap();
    assert_eq!((ledger.unseen, ledger.registrations), (0, 1));
}

/// Bitcoin gets the stake's transaction only while Babylon holds the stake
/// as verified and its committee's signatures over the unbonding are there:
/// any later status is of a transaction Bitcoin already has.
#[tokio::test]
async fn a_stake_reaches_bitcoin_only_once_its_committee_has_signed() {
    let staking = Staking::new().await;
    let built = staking.build(staking.stake()).await.unwrap();
    let signed = staking.sign(&built).await;
    refusal(staking.broadcast(&signed).await);
    for (status, signatures, words) in [
        ("VERIFIED", false, "has not signed the stake yet"),
        ("ACTIVE", true, "was already sent"),
        ("UNBONDED", true, "was already sent"),
        ("EXPIRED", true, "was already sent"),
    ] {
        staking.stands(status, signatures);
        let refused = refusal(staking.broadcast(&signed).await);
        assert!(refused.contains(words), "{status}: {refused}");
    }
    assert!(staking.sent().is_empty());
    staking.stands("VERIFIED", true);
    staking.broadcast(&signed).await.unwrap();
    assert_eq!(staking.sent().len(), 1);
}

/// What a stake is locked under, who it backs and whether its committee has
/// signed take two servers: one that says otherwise stops the stake.
#[tokio::test]
async fn a_stake_takes_what_two_babylon_servers_agree_on() {
    let lie = Arc::new(Mutex::new(honest as Lie));
    let staking = Staking::served(Some(lie.clone())).await;
    let disagreed = |text: String| assert!(text.contains("servers disagree"), "{text}");
    *lie.lock().unwrap() = |ledger| ledger.unbonding_fee += 1;
    disagreed(refusal(staking.build(staking.stake()).await));
    *lie.lock().unwrap() = |ledger| ledger.provider_jailed = true;
    disagreed(refusal(staking.build(staking.stake()).await));
    *lie.lock().unwrap() = honest;
    let built = staking.build(staking.stake()).await.unwrap();
    let signed = staking.sign(&built).await;
    refusal(staking.broadcast(&signed).await);
    staking.stands("PENDING", false);
    *lie.lock().unwrap() = |ledger| {
        let delegation = ledger.delegation.as_mut().unwrap();
        (delegation.1, delegation.2) = ("VERIFIED", true);
    };
    disagreed(refusal(staking.broadcast(&signed).await));
    assert!(staking.sent().is_empty());
    *lie.lock().unwrap() = honest;
    staking.stands("VERIFIED", true);
    staking.broadcast(&signed).await.unwrap();
    assert_eq!(staking.sent().len(), 1);
}

/// A stake discarded after Babylon took its registration goes on from it:
/// the same stake is built again without a second registration or its fee,
/// and one another wallet would register is told what to change.
#[tokio::test]
async fn a_registered_stake_that_was_discarded_goes_on_from_its_registration() {
    let staking = Staking::new().await;
    let built = staking.build(staking.stake()).await.unwrap();
    let signed = staking.sign(&built).await;
    refusal(staking.broadcast(&signed).await);
    staking
        .service
        .discard_send(signed.id.clone())
        .await
        .unwrap();

    let (other, _) = import_sealed(
        &staking.service,
        Chain::Babylon,
        "legal winner thank year wave sausage worth useful legal winner thank yellow",
        None,
    )
    .await;
    let refused = refusal(
        staking
            .build(StakingRequest {
                registration_wallet_id: Some(other),
                ..staking.stake()
            })
            .await,
    );
    assert!(refused.contains("Stake another amount"), "{refused}");

    // Its registering wallet pays nothing more, so it needs no balance.
    staking.ledger.lock().unwrap().balance = 0;
    let again = staking.build(staking.stake()).await.unwrap();
    let terms = again.review.staking.clone().unwrap().bitcoin_stake.unwrap();
    assert_eq!(terms.registration_fee, "0");
    let again = staking.sign(&again).await;
    assert_eq!(again.transaction_hash, signed.transaction_hash);
    let pending = refusal(staking.broadcast(&again).await);
    assert!(
        pending.contains("has not signed the stake yet"),
        "{pending}"
    );
    staking.stands("VERIFIED", true);
    staking.broadcast(&again).await.unwrap();
    assert_eq!(staking.sent().len(), 1);
    assert_eq!(staking.ledger.lock().unwrap().registrations, 1);
}

#[tokio::test]
async fn a_restored_wallet_finds_its_stake_in_its_bitcoin_history() {
    let staking = Staking::new().await;
    let built = staking.build(staking.stake()).await.unwrap();
    let signed = staking.sign(&built).await;
    let _ = staking.broadcast(&signed).await;
    staking.stands("VERIFIED", true);
    staking.broadcast(&signed).await.unwrap();
    staking.mine(1);
    staking.stands("ACTIVE", true);
    let txid = signed.transaction_hash.clone().unwrap();

    // Another store holding only the phrase knows nothing of the stake
    // until it reads the wallet's history.
    let fresh = Staking::new().await;
    let moved = std::mem::take(&mut staking.ledger.lock().unwrap().sent);
    {
        let mut ledger = fresh.ledger.lock().unwrap();
        let old = staking.ledger.lock().unwrap();
        ledger.coins = old.coins.clone();
        ledger.spent = old.spent.clone();
        ledger.confirmed = old.confirmed.clone();
        ledger.tip = old.tip;
        ledger.sequence = old.sequence;
        ledger.delegation = old.delegation.clone();
        ledger.sent = moved;
    }
    assert!(fresh.positions().await.is_empty());
    fresh
        .service
        .refresh_history(
            crate::service::HistoryRefreshScope::Wallets {
                wallet_ids: vec![fresh.bitcoin.clone()],
            },
            false,
            None,
            0.0,
        )
        .await
        .unwrap();
    let [position] = <[_; 1]>::try_from(fresh.positions().await).unwrap();
    assert_eq!(position.id, txid);
    assert_eq!(position.available_actions, [StakingAction::Unstake]);
    // A delegation staked by another key is not the wallet's.
    fresh
        .ledger
        .lock()
        .unwrap()
        .delegation
        .as_mut()
        .unwrap()
        .0
        .btc_pk = x_only(&key(11)).to_vec();
    assert!(fresh.positions().await.is_empty());
}

const PAGE: &str = "https://btcstaking.example";

/// Babylon's dapp in the Bitcoin wallet's browser.
struct Page {
    staking: Staking,
    genesis: String,
    key: [u8; 32],
}

impl Page {
    /// Connected to the Bitcoin wallet and to the Babylon Genesis one.
    async fn connected() -> Self {
        let staking = Staking::new().await;
        let mut page = Self {
            staking,
            genesis: String::new(),
            key: [0; 32],
        };
        let accounts = page.approved("connect", json!([])).await.unwrap();
        let public = accounts[0]["publicKey"].as_str().unwrap().to_string();
        page.key = hex::decode(&public[2..]).unwrap().try_into().unwrap();
        let account = page.approved("connectGenesis", json!([])).await.unwrap();
        page.genesis = account["address"].as_str().unwrap().into();
        page
    }

    fn call(method: &str, params: Value) -> String {
        json!({"id": 1, "method": method, "params": params}).to_string()
    }

    /// What core asks the user about a call, or the refusal the page gets.
    async fn asks(&self, method: &str, params: Value) -> Result<DappApproval, String> {
        let reply = self
            .staking
            .service
            .dapp_request(
                self.staking.bitcoin.clone(),
                PAGE.into(),
                Self::call(method, params),
            )
            .await;
        match reply {
            DappReply::Approval { approval } => Ok(approval),
            DappReply::Answer { json } => {
                let answer: Value = serde_json::from_str(&json).unwrap();
                Err(answer["error"]["info"].as_str().unwrap().to_string())
            }
        }
    }

    /// The answer to a call the user approves.
    async fn approved(&self, method: &str, params: Value) -> Result<Value, String> {
        let approval = self.asks(method, params.clone()).await?;
        let digest = match &approval.request {
            DappApprovalRequest::ConnectGenesis { wallets } => wallets[0].digest.clone(),
            _ => approval.digest,
        };
        let answer = self
            .staking
            .service
            .approve_dapp_request(
                self.staking.bitcoin.clone(),
                PAGE.into(),
                Self::call(method, params),
                digest,
                None,
            )
            .await
            .map_err(|error| error.to_string())?;
        let answer: Value = serde_json::from_str(&answer).unwrap();
        Ok(answer["result"].clone())
    }

    /// The review of a stake's transaction, or its refusal.
    async fn reviews(&self, params: Value) -> Result<DappBabylonReview, String> {
        match self.asks("signPsbt", params).await?.request {
            DappApprovalRequest::SignBabylon { review } => Ok(review),
            other => panic!("not a stake's transaction: {other:?}"),
        }
    }

    fn terms(&self) -> crate::staking::babylon::tx::DelegationTerms {
        crate::staking::babylon::terms(
            &staking_params(&params(), 1).unwrap(),
            self.key,
            vec![provider()],
            STAKING_BLOCKS as u32,
        )
        .unwrap()
    }

    /// A staking transaction of the wallet's one coin.
    fn staking_transaction(&self) -> bitcoin::Transaction {
        let output = |script: Vec<u8>, value| bitcoin::TxOut {
            value: bitcoin::Amount::from_sat(value),
            script_pubkey: script.into(),
        };
        let coin = self.staking.ledger.lock().unwrap().coins[0].clone();
        crate::staking::babylon::tx::staking_transaction(
            &[bitcoin::OutPoint {
                txid: coin.txid.parse().unwrap(),
                vout: coin.vout,
            }],
            output(
                self.terms()
                    .staking_output()
                    .unwrap()
                    .script_pubkey()
                    .to_bytes(),
                STAKE,
            ),
            Some(output(script_of(&self.staking.owner), HELD - STAKE - 1_000)),
        )
        .unwrap()
    }

    /// The staker's signature of `spend`, through an approval.
    async fn signature(
        &self,
        spend: &crate::staking::babylon::tx::ScriptSpend,
        contracts: Value,
    ) -> Vec<u8> {
        let signed = self
            .approved("signPsbt", script_psbt(spend, contracts))
            .await
            .unwrap();
        let psbt = hex::decode(signed["hex"].as_str().unwrap()).unwrap();
        let psbt = bitcoin::psbt::Psbt::deserialize(&psbt).unwrap();
        assert_eq!(signed["txid"], Value::Null);
        psbt.inputs[0].final_script_witness.as_ref().unwrap()[0].to_vec()
    }

    /// The registration btc-staking-ts builds of what the wallet signs for
    /// it: both slashings, then the proof of possession.
    async fn registration(&self, staking: &bitcoin::Transaction) -> MsgCreateBtcDelegation {
        use crate::staking::babylon::registration::proto;
        use base64::Engine as _;
        use prost::Message as _;
        let terms = self.terms();
        let staked = bitcoin::OutPoint {
            txid: staking.compute_txid(),
            vout: 0,
        };
        let unbonding = terms.unbonding_transaction(staked, STAKE).unwrap();
        let slashing = terms.staking_slashing(staked, STAKE).unwrap();
        let unbonding_slashing = terms.unbonding_slashing(&unbonding).unwrap();
        let proof = self
            .approved(
                "signMessage",
                json!([self.staking.owner, self.genesis, "BIP322"]),
            )
            .await
            .unwrap();
        let bytes = bitcoin::consensus::encode::serialize::<bitcoin::Transaction>;
        MsgCreateBtcDelegation {
            staker_addr: self.genesis.clone(),
            pop: Some(proto::ProofOfPossessionBtc {
                btc_sig_type: 1,
                btc_sig: proto::Bip322Sig {
                    address: self.staking.owner.clone(),
                    sig: base64::engine::general_purpose::STANDARD
                        .decode(proof["signature"].as_str().unwrap())
                        .unwrap(),
                }
                .encode_to_vec(),
            }),
            btc_pk: self.key.to_vec(),
            fp_btc_pk_list: vec![provider().to_vec()],
            staking_time: STAKING_BLOCKS as u32,
            staking_value: STAKE as i64,
            staking_tx: bytes(staking),
            slashing_tx: bytes(&slashing.transaction),
            delegator_slashing_sig: self
                .signature(&slashing, slashing_contracts(&provider()))
                .await,
            unbonding_time: UNBONDING_BLOCKS as u32,
            unbonding_tx: bytes(&unbonding),
            unbonding_value: (STAKE - UNBONDING_FEE) as i64,
            unbonding_slashing_tx: bytes(&unbonding_slashing.transaction),
            delegator_unbonding_slashing_sig: self
                .signature(
                    &unbonding_slashing,
                    json!([
                        {"id": "babylon:unbonding",
                            "params": {"finalityProviders": [hex::encode(provider())]}},
                        {"id": "babylon:slashing", "params": {}},
                    ]),
                )
                .await,
        }
    }

    /// `signGenesis`'s parameters for a document of one message.
    fn document(&self, type_url: &str, value: Vec<u8>) -> Value {
        use crate::send::cosmos::proto;
        use prost::Message as _;
        let key = crate::derivation::bip32::phrase_key(PHRASE, None, "m/44'/118'/0'/0/0").unwrap();
        let public = bitcoin::secp256k1::PublicKey::from_secret_key(
            &bitcoin::secp256k1::Secp256k1::signing_only(),
            &key,
        );
        let body = proto::TxBody {
            messages: vec![proto::Any {
                type_url: type_url.into(),
                value,
            }],
            memo: String::new(),
            timeout_height: 0,
        };
        let info = proto::AuthInfo {
            signer_infos: vec![proto::SignerInfo {
                public_key: Some(proto::Any {
                    type_url: "/cosmos.crypto.secp256k1.PubKey".into(),
                    value: proto::PubKey {
                        key: public.serialize().to_vec(),
                    }
                    .encode_to_vec(),
                }),
                mode_info: Some(proto::ModeInfo {
                    single: Some(proto::Single { mode: 1 }),
                }),
                sequence: 3,
            }],
            fee: Some(proto::Fee {
                amount: vec![proto::Coin {
                    denom: "ubbn".into(),
                    amount: "2500".into(),
                }],
                gas_limit: 1_250_000,
            }),
        };
        json!([{
            "bodyBytes": hex::encode(body.encode_to_vec()),
            "authInfoBytes": hex::encode(info.encode_to_vec()),
            "chainId": "bbn-1",
            "accountNumber": "42",
        }, self.genesis])
    }
}

fn slashing_contracts(provider: &[u8; 32]) -> Value {
    json!([
        {"id": "babylon:staking", "params": {"finalityProviders": [hex::encode(provider)],
            "stakingDuration": STAKING_BLOCKS}},
        {"id": "babylon:slashing", "params": {}},
        {"id": "babylon:slashing-burn", "params": {}},
    ])
}

/// `signPsbt`'s parameters for `spend`, as btc-staking-ts asks for it.
fn script_psbt(spend: &crate::staking::babylon::tx::ScriptSpend, contracts: Value) -> Value {
    let mut psbt = bitcoin::psbt::Psbt::from_unsigned_tx(spend.transaction.clone()).unwrap();
    psbt.inputs[0].witness_utxo = Some(spend.prevout.clone());
    psbt.inputs[0].tap_scripts.insert(
        bitcoin::taproot::ControlBlock::decode(&spend.control_block).unwrap(),
        (
            spend.script.clone(),
            bitcoin::taproot::LeafVersion::TapScript,
        ),
    );
    json!([hex::encode(psbt.serialize()), null, true, false, contracts])
}

/// Babylon's dapp registers a stake with what the wallet signs for it, then
/// has its staking transaction signed once the committee has, unbonds it and
/// withdraws it: each approved as what it does, and nothing sent.
#[tokio::test]
async fn babylons_dapp_stakes_through_the_wallets_it_is_connected_to() {
    use prost::Message as _;
    let page = Page::connected().await;
    let staking = page.staking_transaction();
    let staked = bitcoin::OutPoint {
        txid: staking.compute_txid(),
        vout: 0,
    };
    let terms = page.terms();

    let slashing = terms.staking_slashing(staked, STAKE).unwrap();
    let review = page
        .reviews(script_psbt(&slashing, slashing_contracts(&provider())))
        .await
        .unwrap();
    assert_eq!(review.action, DappBabylonAction::AllowSlashing);
    assert_eq!(
        (review.amount.as_str(), review.fee.as_str()),
        (STAKED, "0.00001")
    );
    assert_eq!(review.burned.as_deref(), Some("0.000005"));
    assert_eq!(review.finality_providers, [hex::encode(provider())]);
    // Another provider's keys make another transaction.
    let other = script_psbt(&slashing, slashing_contracts(&x_only(&key(11))));
    let why = page.reviews(other).await.unwrap_err();
    assert!(why.contains("Babylon's own parameters"), "{why}");

    let message = page.registration(&staking).await;
    const REGISTER: &str = "/babylon.btcstaking.v1.MsgCreateBTCDelegation";
    let asked = page.document(REGISTER, message.encode_to_vec());
    let DappApprovalRequest::SignGenesis { review } = page
        .asks("signGenesis", asked.clone())
        .await
        .unwrap()
        .request
    else {
        panic!("a Babylon Genesis transaction");
    };
    assert_eq!(
        (review.wallet_id, review.fee),
        (page.staking.babylon.clone(), "0.0025".into())
    );
    assert_eq!(
        review.messages,
        [DappGenesisMessage::RegisterStake {
            transaction_id: staked.txid.to_string(),
            amount: STAKED.into(),
            finality_providers: vec![hex::encode(provider())],
            staking_blocks: STAKING_BLOCKS as u32,
            unbonding_blocks: UNBONDING_BLOCKS as u32,
        }]
    );
    let signed = page.approved("signGenesis", asked.clone()).await.unwrap();
    assert_eq!(signed["pub_key"]["type"], "tendermint/PubKeySecp256k1");
    // A jailed provider's stake is not registered.
    page.staking.ledger.lock().unwrap().provider_jailed = true;
    let why = page.asks("signGenesis", asked).await.unwrap_err();
    assert!(why.contains("not active"), "{why}");
    page.staking.ledger.lock().unwrap().provider_jailed = false;

    // The staking transaction, only once the committee has signed.
    let psbt = bitcoin::psbt::Psbt::from_unsigned_tx(staking.clone()).unwrap();
    let stake = json!([hex::encode(psbt.serialize()), null, true, false,
        [{"id": "babylon:staking", "params": {}}]]);
    let why = page.reviews(stake.clone()).await.unwrap_err();
    assert!(why.contains("no such stake"), "{why}");
    let stands = |status, signed| {
        page.staking.ledger.lock().unwrap().delegation = Some((message.clone(), status, signed));
    };
    stands("VERIFIED", false);
    let why = page.reviews(stake.clone()).await.unwrap_err();
    assert!(why.contains("has not signed"), "{why}");
    stands("VERIFIED", true);
    let review = page.reviews(stake.clone()).await.unwrap();
    assert_eq!(review.action, DappBabylonAction::Stake);
    assert_eq!(review.amount, STAKED);
    let signed = page.approved("signPsbt", stake).await.unwrap();
    assert_eq!(signed["txid"], Value::Null);

    // Bitcoin takes it; it unbonds while it is active.
    let unbonding = terms.unbonding(staked, STAKE).unwrap();
    let unbond = script_psbt(
        &unbonding,
        json!([{"id": "babylon:staking"}, {"id": "babylon:unbonding"}]),
    );
    let why = page.reviews(unbond.clone()).await.unwrap_err();
    assert!(why.contains("Only an active stake"), "{why}");
    stands("ACTIVE", true);
    let review = page.reviews(unbond).await.unwrap();
    assert_eq!(review.action, DappBabylonAction::Unbond);
    assert_eq!(review.fee, "0.00002");
    {
        let mut ledger = page.staking.ledger.lock().unwrap();
        for sent in [&staking, &unbonding.transaction] {
            ledger.take(&bitcoin::consensus::encode::serialize_hex(sent));
        }
    }
    stands("UNBONDED", true);

    // A withdrawal pays the wallet alone.
    let unbonded = bitcoin::OutPoint {
        txid: unbonding.transaction.compute_txid(),
        vout: 0,
    };
    let withdraws = |script: Vec<u8>| {
        let spend = terms
            .withdrawal(
                crate::staking::babylon::WithdrawalPath::Unbonded,
                unbonded,
                STAKE - UNBONDING_FEE,
                script.into(),
                500,
            )
            .unwrap();
        script_psbt(&spend, json!([{"id": "babylon:withdraw"}]))
    };
    // Bitcoin takes it once the unbonding has confirmed and its lock passed.
    let own = withdraws(script_of(&page.staking.owner));
    let why = page.reviews(own.clone()).await.unwrap_err();
    assert!(why.contains("nothing to withdraw"), "{why}");
    page.staking.mine(1);
    let unlocks = page.staking.ledger.lock().unwrap().tip + UNBONDING_BLOCKS;
    page.staking.mine(UNBONDING_BLOCKS - 2);
    let why = page.reviews(own.clone()).await.unwrap_err();
    assert!(
        why.contains(&format!("unlocks at block {unlocks}")),
        "{why}"
    );
    page.staking.mine(1);
    let review = page.reviews(own).await.unwrap();
    assert_eq!(review.action, DappBabylonAction::Withdraw);
    assert_eq!(review.receives.as_deref(), Some("0.004975"));
    assert_eq!(review.pays_address.as_ref(), Some(&page.staking.owner));
    let elsewhere = script_of("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4");
    let why = page.reviews(withdraws(elsewhere)).await.unwrap_err();
    assert!(why.contains("own address alone"), "{why}");
    assert_eq!(page.staking.ledger.lock().unwrap().registrations, 0);
}

/// What a page asks of a Babylon Genesis wallet needs the one the user picked
/// beside the Bitcoin wallet, whose connection it ends with.
#[tokio::test]
async fn a_pages_genesis_wallet_is_the_one_the_user_picked() {
    use prost::Message as _;
    let page = Page::connected().await;
    let claim = |address: &str| {
        crate::send::cosmos::proto::MsgWithdrawReward {
            r#type: "btc_staker".into(),
            address: address.into(),
        }
        .encode_to_vec()
    };
    const CLAIM: &str = "/babylon.incentive.MsgWithdrawReward";
    let asked = page.document(CLAIM, claim(&page.genesis));
    page.approved("signGenesis", asked.clone()).await.unwrap();
    let why = page
        .asks(
            "signGenesis",
            page.document("/cosmos.bank.v1beta1.MsgSend", vec![]),
        )
        .await
        .unwrap_err();
    assert!(why.contains("/cosmos.bank.v1beta1.MsgSend"), "{why}");

    // A proof of possession for an address other than the connected one.
    let other = "bbn1tehv5km5e9y706rc2gzk9yyun9dljjjnm66qrk";
    let proof = |address: &str| json!([page.staking.owner, address, "BIP322"]);
    let why = page.asks("signMessage", proof(other)).await.unwrap_err();
    assert!(why.contains("another Babylon Genesis address"), "{why}");
    let DappApprovalRequest::SignMessage { review } = page
        .asks("signMessage", proof(&page.genesis))
        .await
        .unwrap()
        .request
    else {
        panic!("a message");
    };
    assert_eq!(review.genesis_address.as_ref(), Some(&page.genesis));

    page.staking
        .service
        .disconnect_dapp(page.staking.bitcoin.clone(), PAGE.into())
        .await
        .unwrap();
    assert!(
        page.staking
            .connections(&page.staking.bitcoin)
            .await
            .is_empty()
    );
    page.approved("connect", json!([])).await.unwrap();
    let why = page.asks("signGenesis", asked).await.unwrap_err();
    assert!(why.contains("not connected to a Babylon Genesis"), "{why}");
}

impl Staking {
    /// The sites `wallet` is connected to, each with its Genesis wallet.
    async fn connections(&self, wallet: &str) -> Vec<(String, Option<String>)> {
        self.service
            .dapp_connections(wallet.to_string())
            .await
            .unwrap()
            .into_iter()
            .map(|connection| (connection.origin, connection.genesis_wallet))
            .collect()
    }
}

/// A page loaded again reads the Genesis wallet it has without asking or the
/// wallet's password, until the user disconnects it or removes that wallet.
#[tokio::test]
async fn a_page_loaded_again_keeps_its_genesis_wallet() {
    let page = Page::connected().await;
    let staking = &page.staking;
    let read = async || {
        let reply = staking
            .service
            .dapp_request(
                staking.bitcoin.clone(),
                PAGE.into(),
                Page::call("connectGenesis", json!([])),
            )
            .await;
        match reply {
            DappReply::Answer { json } => Some(serde_json::from_str::<Value>(&json).unwrap()),
            DappReply::Approval { .. } => None,
        }
    };
    let answered = read().await.unwrap();
    assert_eq!(answered["result"]["address"], page.genesis.as_str());
    let key = crate::derivation::bip32::phrase_key(PHRASE, None, "m/44'/118'/0'/0/0").unwrap();
    let public = bitcoin::secp256k1::PublicKey::from_secret_key(
        &bitcoin::secp256k1::Secp256k1::signing_only(),
        &key,
    );
    assert_eq!(answered["result"]["publicKey"], public.to_string());
    let name = staking
        .service
        .stored_wallet(&staking.babylon)
        .await
        .unwrap()
        .name;
    assert_eq!(
        staking.connections(&staking.bitcoin).await,
        [(PAGE.to_string(), Some(name))]
    );
    // The connection is the Bitcoin wallet's alone.
    assert!(staking.connections(&staking.babylon).await.is_empty());

    staking
        .service
        .disconnect_dapp(staking.bitcoin.clone(), PAGE.into())
        .await
        .unwrap();
    assert!(read().await.is_none());
    page.approved("connect", json!([])).await.unwrap();
    page.approved("connectGenesis", json!([])).await.unwrap();
    assert!(read().await.is_some());

    staking
        .service
        .apply_state_command(crate::store::state::StateCommand::RemoveWallet {
            wallet_id: staking.babylon.clone(),
        })
        .await
        .unwrap();
    assert_eq!(
        staking.connections(&staking.bitcoin).await,
        [(PAGE.to_string(), None)]
    );
    let why = page.asks("connectGenesis", json!([])).await.unwrap_err();
    assert!(why.contains("needs a Babylon Genesis wallet"), "{why}");
}

/// Two Bitcoin wallets on one site each have the Genesis wallet picked for
/// them, and disconnecting the site from one leaves the other's.
#[tokio::test]
async fn each_bitcoin_wallet_has_its_own_genesis_wallet_on_a_site() {
    const OTHER: &str =
        "legal winner thank year wave sausage worth useful legal winner thank yellow";
    let page = Page::connected().await;
    let service = &page.staking.service;
    let (bitcoin, _) = import_sealed(service, Chain::Bitcoin, OTHER, None).await;
    let (babylon, address) = import_sealed(service, Chain::Babylon, OTHER, None).await;
    let request = Page::call("connectGenesis", json!([]));
    let ask = async || {
        service
            .dapp_request(bitcoin.clone(), PAGE.into(), request.clone())
            .await
    };
    // A page may ask for it before the Bitcoin wallet.
    let DappReply::Approval { approval } = ask().await else {
        panic!("the other wallet's Genesis wallet is not this one's");
    };
    let DappApprovalRequest::ConnectGenesis { wallets } = approval.request else {
        panic!("which Genesis wallet");
    };
    let picked = wallets.iter().find(|one| one.wallet_id == babylon).unwrap();
    service
        .approve_dapp_request(
            bitcoin.clone(),
            PAGE.into(),
            request.clone(),
            picked.digest.clone(),
            None,
        )
        .await
        .unwrap();
    let read = |reply| match reply {
        DappReply::Answer { json } => {
            serde_json::from_str::<Value>(&json).unwrap()["result"]["address"].clone()
        }
        DappReply::Approval { approval } => panic!("asked again: {approval:?}"),
    };
    assert_eq!(read(ask().await), address.as_str());
    assert_eq!(
        page.staking.connections(&bitcoin).await,
        [(PAGE.to_string(), Some(picked.name.clone()))]
    );
    let first = service
        .dapp_request(page.staking.bitcoin.clone(), PAGE.into(), request.clone())
        .await;
    assert_eq!(read(first), page.genesis.as_str());

    service
        .disconnect_dapp(page.staking.bitcoin.clone(), PAGE.into())
        .await
        .unwrap();
    assert!(
        page.staking
            .connections(&page.staking.bitcoin)
            .await
            .is_empty()
    );
    assert_eq!(read(ask().await), address.as_str());
}
