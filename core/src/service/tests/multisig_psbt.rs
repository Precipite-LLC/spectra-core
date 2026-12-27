//! A `sortedmulti` account's sessions through the service, against a
//! loopback indexer: Bitcoin's and Litecoin's PSBTs (`multisig-psbt.json`)
//! and Dogecoin's partially signed transactions (`p2sh-multisig.json`).
//! Each service is a data directory of its own.

use super::*;
use crate::api::endpoint::EndpointApi;
use crate::derivation::import::{WalletImportCommit, WalletImportKind, WalletImportRequest};
use crate::secrets::backends::InMemorySecretStore;
use crate::service::multisig::MultisigInput;
use crate::store::state::AppSettingUpdate;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

/// The unspent outputs (txid, vout, value) the indexer holds per address.
type Funds = Arc<std::sync::Mutex<HashMap<String, Vec<(String, u32, u64)>>>>;
/// What was posted to the indexer: broadcasts.
type Posted = Arc<std::sync::Mutex<Vec<String>>>;

/// The transaction behind an output the indexer lists, its id and its
/// bytes: outputs up to `vout`, the last paying `address` `value`, and an
/// input named by `label`, so that each listed output's transaction hashes
/// to the txid listed.
fn funding(chain: Chain, address: &str, label: &str, vout: u32, value: u64) -> (String, String) {
    use bitcoin::hashes::Hash as _;
    let script = crate::derivation::utxo_address::parse_utxo_address(chain, address)
        .unwrap()
        .script_pubkey();
    let tx = bitcoin::Transaction {
        version: bitcoin::transaction::Version::ONE,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![bitcoin::TxIn {
            previous_output: bitcoin::OutPoint {
                txid: bitcoin::Txid::from_byte_array(
                    hex::decode(label).unwrap().try_into().unwrap(),
                ),
                vout,
            },
            ..Default::default()
        }],
        output: (0..=vout)
            .map(|index| bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(if index == vout { value } else { 1 }),
                script_pubkey: bitcoin::ScriptBuf::from_bytes(if index == vout {
                    script.clone()
                } else {
                    vec![0x6a]
                }),
            })
            .collect(),
    };
    (
        tx.compute_txid().to_string(),
        bitcoin::consensus::encode::serialize_hex(&tx),
    )
}

/// A loopback indexer on `chain` answering for `funds`, as Esplora at its
/// root and as Blockbook under `/api/v2`, keeping whatever is posted to it.
/// Each output's txid is its [`funding`] transaction's, which it serves.
async fn indexer(chain: Chain, funds: Funds, posted: Posted) -> MockServer {
    indexer_at(chain, funds, posted, 1).await
}

/// [`indexer`], the outputs confirmed in block `height`.
async fn indexer_at(chain: Chain, funds: Funds, posted: Posted, height: u64) -> MockServer {
    let server = MockServer::start().await;
    let served = Arc::new(std::sync::Mutex::new(HashMap::<String, String>::new()));
    Mock::given(any())
        .respond_with(move |request: &Request| {
            if request.method.as_str() == "POST" {
                posted
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request.body).into_owned());
                let tx: bitcoin::Transaction =
                    bitcoin::consensus::deserialize(&hex::decode(&request.body).unwrap()).unwrap();
                return ResponseTemplate::new(200)
                    .set_body_json(json!({"result": tx.compute_txid().to_string()}));
            }
            let path = request.url.path().to_string();
            let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
            let held = |address: &str| {
                funds
                    .lock()
                    .unwrap()
                    .get(address)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(label, vout, value)| {
                        let (txid, raw) = funding(chain, address, &label, vout, value);
                        served.lock().unwrap().insert(txid.clone(), raw);
                        (txid, vout, value)
                    })
                    .collect::<Vec<_>>()
            };
            let body = match parts.as_slice() {
                ["api", "v2", "block-index", height] => {
                    let (identity, hash) = chain.identity_block().unwrap();
                    assert_eq!(height.parse::<u64>().unwrap(), identity);
                    json!({"blockHash": hash})
                }
                ["fee-estimates"] => json!({"6": 2.5, "144": 1.0}),
                ["ordinals", "v1", "indexer", rest @ ("runes" | "brc20"), height] => {
                    crate::api::unisat_open_api::indexed_height_answer(&[*rest, *height], 1)
                        .unwrap()
                }
                ["ordinals", "v1", "indexer", "address", address, "available-utxo-data"] => {
                    crate::api::unisat_open_api::available_answer(chain, address, &held(address))
                }
                ["address", address] => {
                    let held = held(address);
                    let funded: u64 = held.iter().map(|(_, _, value)| value).sum();
                    json!({
                        "address": address,
                        "chain_stats": {"funded_txo_sum": funded, "spent_txo_sum": 0, "tx_count": held.len()},
                        "mempool_stats": {"funded_txo_sum": 0, "spent_txo_sum": 0, "tx_count": 0},
                    })
                }
                ["address", address, "utxo"] => json!(
                    held(address)
                        .iter()
                        .map(|(txid, vout, value)| json!({
                            "txid": txid, "vout": vout, "value": value,
                            "status": {"confirmed": true, "block_height": height},
                        }))
                        .collect::<Vec<_>>()
                ),
                ["api", "v2", "address", address] => {
                    let held = held(address);
                    let balance: u64 = held.iter().map(|(_, _, value)| value).sum();
                    json!({
                        "address": address, "balance": balance.to_string(),
                        "unconfirmedBalance": "0", "txs": held.len(), "unconfirmedTxs": 0,
                    })
                }
                ["api", "v2", "utxo", address] => json!(
                    held(address)
                        .iter()
                        .map(|(txid, vout, value)| json!({
                            "txid": txid, "vout": vout, "value": value.to_string(),
                            "confirmations": 6, "height": height,
                        }))
                        .collect::<Vec<_>>()
                ),
                ["tx", txid, "hex"] => match served.lock().unwrap().get(*txid) {
                    Some(raw) => return ResponseTemplate::new(200).set_body_string(raw.clone()),
                    None => return ResponseTemplate::new(404),
                },
                ["api", "v2", "tx", txid] => match served.lock().unwrap().get(*txid) {
                    Some(raw) => json!({
                        "txid": txid, "hex": raw, "confirmations": 6, "blockHeight": height,
                    }),
                    None => return ResponseTemplate::new(404),
                },
                _ => return ResponseTemplate::new(404),
            };
            ResponseTemplate::new(200).set_body_json(body)
        })
        .mount(&server)
        .await;
    server
}

/// A fresh data directory on `chain` reading `server`: Dogecoin's through
/// Blockbook, one of its indexers, rather than its default.
async fn service(
    chain: Chain,
    server: &MockServer,
) -> (Arc<WalletService>, crate::test_support::TempPath) {
    let service = WalletService::serving(vec![ChainEndpoints {
        capabilities: EndpointCapability::ALL.to_vec(),
        chain_id: chain,
        endpoints: vec![server.uri()],
    }])
    .unwrap();
    service.set_secret_store(Arc::new(InMemorySecretStore::new()));
    let database = crate::test_support::temp_path("multisig-psbt.sqlite");
    service
        .opened(database.to_string_lossy().into_owned())
        .await
        .unwrap();
    if chain.mainnet_counterpart() == Chain::Dogecoin {
        service
            .apply_state_command(StateCommand::SetAppSetting {
                update: AppSettingUpdate::AddCustomEndpoint {
                    capabilities: crate::api::endpoint::endpoint_capability_options(
                        chain,
                        EndpointApi::Blockbook,
                    ),
                    chain_id: chain,
                    api: crate::api::endpoint::EndpointApi::Blockbook,
                    endpoint: server.uri(),
                },
            })
            .await
            .unwrap();
    }
    (service, database)
}

fn commit(chain: Chain, kind: WalletImportKind) -> WalletImportCommit {
    WalletImportCommit {
        password: None,
        request: WalletImportRequest {
            wallet_name: "Vault".into(),
            chain,
            kind,
        },
        derivation_path: None,
        derivation_overrides: Default::default(),
        seed_phrase: None,
        private_key: None,
        restore_height: None,
        named_account: None,
        ton_wallet_version: None,
        upgrade_wallet_id: None,
        created: false,
    }
}

/// A 2-of-3 account of a fixture's network: its descriptor, its addresses
/// by place, a recipient, and its cosigners' phrases and fingerprints.
struct Account {
    chain: Chain,
    descriptor: String,
    addresses: HashMap<(u64, u64), String>,
    recipient: String,
    phrases: Vec<String>,
    fingerprints: Vec<String>,
}

impl Account {
    fn of(fixture: &serde_json::Value, chain: Chain, script: &str, spend: &str) -> Self {
        let network = fixture["networks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|network| network["chain"] == chain.str_id())
            .unwrap();
        let cosigners = network["cosigners"].as_array().unwrap();
        let keys: Vec<String> = cosigners
            .iter()
            .map(|c| {
                format!(
                    "[{}/{}]{}/<0;1>/*",
                    c["fingerprint"].as_str().unwrap(),
                    c["origin"].as_str().unwrap(),
                    c["xpub"].as_str().unwrap()
                )
            })
            .collect();
        let text = |value: &serde_json::Value| value.as_str().unwrap().to_string();
        Self {
            chain,
            descriptor: format!("{script}(sortedmulti(2,{}))", keys.join(",")),
            addresses: network["addresses"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| {
                    (
                        (a["branch"].as_u64().unwrap(), a["index"].as_u64().unwrap()),
                        text(&a["address"]),
                    )
                })
                .collect(),
            recipient: text(&network[spend]["recipient"]["address"]),
            phrases: fixture["phrases"]
                .as_array()
                .unwrap()
                .iter()
                .map(text)
                .collect(),
            fingerprints: cosigners.iter().map(|c| text(&c["fingerprint"])).collect(),
        }
    }

    fn psbt(chain: Chain) -> Self {
        Self::of(
            &crate::derivation::multisig::tests::fixture(),
            chain,
            "wsh",
            "psbt",
        )
    }

    fn p2sh(chain: Chain) -> Self {
        let fixture =
            serde_json::from_str(include_str!("../../../tests/fixtures/p2sh-multisig.json"))
                .unwrap();
        Self::of(&fixture, chain, "sh", "transaction")
    }

    fn at(&self, branch: u64, index: u64) -> String {
        self.addresses[&(branch, index)].clone()
    }

    /// The account watched in `service`, as a coordinator holds it.
    async fn watch(&self, service: &WalletService) -> String {
        service
            .import_wallets(commit(
                self.chain,
                WalletImportKind::WatchMultisig {
                    policy: self.descriptor.clone(),
                },
            ))
            .await
            .unwrap()
            .wallets
            .remove(0)
            .id
    }

    /// The account watched in `service` and given cosigner `cosigner`'s
    /// phrase, as that cosigner holds it.
    async fn cosigner(&self, service: &WalletService, cosigner: usize) -> String {
        let wallet = self.watch(service).await;
        let mut phrase = commit(self.chain, WalletImportKind::Phrase);
        phrase.seed_phrase = Some(self.phrases[cosigner].clone());
        phrase.upgrade_wallet_id = Some(wallet.clone());
        assert!(service.import_wallets(phrase).await.unwrap().upgraded);
        wallet
    }
}

fn spend(to: &str, amount: &str, fee_rate: Option<&str>) -> MultisigSpend {
    MultisigSpend {
        asset: None,
        to_address: to.into(),
        amount: amount.into(),
        fee_rate: fee_rate.map(Into::into),
        expires_in_secs: None,
        memo: None,
    }
}

fn addresses(inputs: &[MultisigInput]) -> Vec<String> {
    inputs.iter().map(|input| input.address.clone()).collect()
}

fn signed_by(session: &MultisigSession) -> Vec<String> {
    session
        .signers
        .iter()
        .filter(|signer| signer.signed)
        .map(|signer| signer.signer.clone())
        .collect()
}

/// A PSBT pays transparent outputs only: a Litecoin session to an MWEB
/// address is refused before the network is read, and nothing is kept.
#[tokio::test]
async fn a_litecoin_psbt_cannot_pay_an_mweb_address() {
    let account = Account::psbt(Chain::Litecoin);
    let server = indexer(Chain::Litecoin, Funds::default(), Posted::default()).await;
    let (service, _database) = service(Chain::Litecoin, &server).await;
    let vault = account.watch(&service).await;
    let key = secp256k1::PublicKey::from_secret_key(
        &secp256k1::Secp256k1::new(),
        &secp256k1::SecretKey::from_slice(&[1; 32]).unwrap(),
    );
    let mweb = crate::send::litecoin_mweb::keys::StealthAddress {
        scan: key,
        spend: key,
    }
    .encode(Chain::Litecoin)
    .unwrap();
    let read = server.received_requests().await.unwrap().len();
    let refused = service
        .create_multisig(vault.clone(), spend(&mweb, "0.001", Some("2")))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("A PSBT cannot pay an MWEB address"),
        "{refused}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), read);
    assert!(service.multisig_sessions(vault).await.unwrap().is_empty());
}

/// A PSBT spends the account's confirmed coins largest first, as few as
/// pay the amount and the fee at the rate asked, its change to the next
/// change address discovery leaves. A second session takes only coins no
/// open session spends, at the network's rate rounded up to a whole sat/vB.
#[tokio::test]
async fn a_psbt_spends_the_largest_free_coins_and_pays_change_to_the_next_change_address() {
    let account = Account::psbt(Chain::Bitcoin);
    let funds = Funds::default();
    funds.lock().unwrap().extend([
        (account.at(0, 0), vec![("aa".repeat(32), 0, 100_000)]),
        (account.at(0, 2), vec![("bb".repeat(32), 1, 300_000)]),
        (account.at(1, 0), vec![("cc".repeat(32), 2, 50_000)]),
    ]);
    let server = indexer(Chain::Bitcoin, funds, Posted::default()).await;
    let (service, _database) = service(Chain::Bitcoin, &server).await;
    let vault = account.watch(&service).await;
    service
        .discover_utxo_addresses(vault.clone(), Chain::Bitcoin)
        .await
        .unwrap();

    // The account consolidates coins by paying an address of its own, its
    // first or one discovery found; a signer is shown it as the payment.
    for own in [account.at(0, 0), account.at(0, 2), account.at(1, 0)] {
        let session = service
            .create_multisig(vault.clone(), spend(&own, "0.0032", Some("2")))
            .await
            .unwrap();
        let paid = &session.outputs[0];
        assert_eq!(
            (paid.address.as_str(), paid.value.as_str(), paid.is_change),
            (own.as_str(), "320000", false)
        );
        service.discard_multisig(session.id).await.unwrap();
    }
    let first = service
        .create_multisig(
            vault.clone(),
            spend(&account.recipient, "0.0032", Some("2")),
        )
        .await
        .unwrap();
    assert_eq!(
        addresses(&first.inputs),
        [account.at(0, 2), account.at(0, 0)]
    );
    // Two inputs, a P2WPKH payment and P2WSH change: 294 vB at 2 sat/vB.
    assert_eq!(first.fee, "588");
    let [payment, change] = first.outputs.as_slice() else {
        panic!("{:?}", first.outputs)
    };
    assert_eq!(
        (
            payment.address.as_str(),
            payment.value.as_str(),
            payment.is_change
        ),
        (account.recipient.as_str(), "320000", false)
    );
    assert_eq!(
        (
            change.address.clone(),
            change.value.as_str(),
            change.is_change
        ),
        (account.at(1, 1), "79412", true)
    );

    // The network asks 2.5 sat/vB for six blocks; the one coin the first
    // session leaves pays 189 vB at 3.
    let second = service
        .create_multisig(vault, spend(&account.recipient, "0.0003", None))
        .await
        .unwrap();
    assert_eq!(addresses(&second.inputs), [account.at(1, 0)]);
    assert_eq!(second.fee, "567");
}

/// A Bitcoin Cash PSBT names each output's place as a Bitcoin one does, and
/// its change is counted by the same rule.
#[tokio::test]
async fn p2sh_change_past_the_addresses_the_wallet_reads_is_shown_as_a_payment() {
    use bitcoin::hashes::Hash as _;
    use std::str::FromStr as _;
    let chain = Chain::BitcoinCash;
    let account = Account::p2sh(chain);
    let funds = Funds::default();
    funds
        .lock()
        .unwrap()
        .insert(account.at(0, 0), vec![("aa".repeat(32), 0, 100_000)]);
    let server = indexer(chain, funds, Posted::default()).await;
    let (service, _database) = service(chain, &server).await;
    let vault = account.watch(&service).await;
    service
        .discover_utxo_addresses(vault.clone(), chain)
        .await
        .unwrap();
    let policy =
        crate::derivation::multisig::MultisigPolicy::parse(chain, &account.descriptor).unwrap();
    let recipient = bitcoin::ScriptBuf::new_p2pkh(&bitcoin::PubkeyHash::all_zeros());
    let outpoint = bitcoin::OutPoint::from_str(&format!("{}:0", "aa".repeat(32))).unwrap();
    for (place, is_change) in [((1, 0), true), ((1, 19), true), ((1, 20), false)] {
        let spend = crate::send::p2sh_multisig::build(
            &policy,
            chain,
            vec![(
                outpoint,
                crate::send::p2sh_multisig::SpentInput::new(100_000, (0, 0), None),
            )],
            &[(recipient.clone(), 30_000)],
            &[(place, 69_000, None)],
        )
        .unwrap();
        let session = service
            .import_multisig(
                vault.clone(),
                crate::send::p2sh_multisig::encode(&policy, chain, &spend).unwrap(),
            )
            .await
            .unwrap();
        let change = session.outputs.last().unwrap();
        assert_eq!(
            (change.address.clone(), change.is_change),
            (policy.address(chain, place).unwrap(), is_change),
            "{place:?}"
        );
        service.discard_multisig(session.id).await.unwrap();
    }
}

/// A Bitcoin Cash session pays a CashToken as a single-key wallet does: from
/// the outputs that hold it, the rest of them back to the account's change
/// address, the fee from its coin. A cosigner opening the PSBT reads what the
/// tokens are and that the coin beside them goes with them; one whose
/// indexer lists an output with another amount of the token refuses it, as
/// the session does an address that takes no tokens and an output holding an
/// NFT.
#[tokio::test]
async fn a_bitcoin_cash_session_pays_a_cash_token() {
    use crate::derivation::utxo_address::cash_token_address;
    use crate::registry::cash_token::{CashNft, CashToken, category_identifier};
    let chain = Chain::BitcoinCash;
    let account = Account::p2sh(chain);
    let category = [0xa1; 32];
    let token = |amount| CashToken::fungible(category, amount).unwrap();
    let nft = CashToken {
        nft: Some(CashNft {
            capability: 0,
            commitment: Vec::new(),
        }),
        ..token(10_000)
    };
    let place = |index| account.at(0, index);
    let ledger = |first: u64| {
        vec![
            (place(0), 1u8, 1_000, Some(token(first))),
            (place(1), 2, 1_000, Some(token(300))),
            (place(1), 3, 1_000, Some(nft.clone())),
            (place(2), 4, 50_000, None),
        ]
    };
    let server = token_indexer(chain, ledger(600)).await;
    let (coordinator, _database) = service(chain, &server).await;
    let vault = account.watch(&coordinator).await;
    coordinator
        .discover_utxo_addresses(vault.clone(), chain)
        .await
        .unwrap();
    assert!(
        coordinator
            .multisig_account(vault.clone())
            .await
            .unwrap()
            .pays_tokens
    );
    let name = category_identifier(&category);
    coordinator
        .apply_state_command(StateCommand::AddCustomToken {
            standard: Some(crate::registry::TokenStandard::CashToken),
            chain_id: chain,
            symbol: "TEST".into(),
            name: "Test".into(),
            contract: name.clone(),
            coingecko_id: String::new(),
            coinpaprika_id: String::new(),
            decimals: Some(2),
        })
        .await
        .unwrap();
    let paying = |to: &str, amount: &str| MultisigSpend {
        asset: Some(name.clone()),
        ..spend(to, amount, Some("1"))
    };
    let to = cash_token_address(chain, &account.recipient).unwrap();
    let refused = coordinator
        .create_multisig(vault.clone(), paying(&account.recipient, "8"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("is not an address for CashTokens"),
        "{refused}"
    );
    // The NFT's output holds more, and is not spent.
    let refused = coordinator
        .create_multisig(vault.clone(), paying(&to, "9.01"))
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("Insufficient funds"), "{refused}");

    let session = coordinator
        .create_multisig(vault, paying(&to, "8"))
        .await
        .unwrap();
    let name = Some(name.clone());
    let inputs: Vec<_> = session
        .inputs
        .iter()
        .map(|input| {
            (
                input.address.clone(),
                input.value.as_str(),
                input.asset.clone(),
            )
        })
        .collect();
    assert_eq!(
        inputs,
        [
            (place(0), "1000", None),
            (place(0), "600", name.clone()),
            (place(1), "1000", None),
            (place(1), "300", name.clone()),
            (place(2), "50000", None),
        ]
    );
    let outputs: Vec<_> = session
        .outputs
        .iter()
        .map(|paid| (paid.value.as_str(), paid.is_change, paid.asset.clone()))
        .collect();
    let [payment, beside, rest_coin, rest, change] = outputs.as_slice() else {
        panic!("{outputs:?}")
    };
    assert_eq!(*payment, ("800", false, name.clone()));
    assert_eq!((beside.1, &beside.2), (false, &None));
    assert_eq!(session.outputs[1].warnings.len(), 1);
    assert_eq!((rest_coin.1, &rest_coin.2), (true, &None));
    assert_eq!(*rest, ("100", true, name));
    assert_eq!((change.1, &change.2), (true, &None));

    let opened = |first| {
        let (account, data) = (&account, session.data.clone());
        async move {
            let server = token_indexer(chain, ledger(first)).await;
            let (cosigner, _database) = service(chain, &server).await;
            let wallet = account.cosigner(&cosigner, 1).await;
            let session = cosigner.import_multisig(wallet, data).await?;
            cosigner
                .sign_multisig(session.id, session.review_digest, None, None)
                .await
        }
    };
    let signed = opened(600).await.unwrap();
    assert_eq!(signed_by(&signed), [account.fingerprints[1].clone()]);
    assert_eq!(signed.transaction_id, session.transaction_id);
    assert!(opened(601).await.is_err());
}

/// A Blockbook of `outputs`, (address, serial, value, the CashToken it
/// carries), each the first of a transaction of its own, and under `/bcmr`
/// a registry dividing every token to 2 places.
async fn token_indexer(
    chain: Chain,
    outputs: Vec<(
        String,
        u8,
        u64,
        Option<crate::registry::cash_token::CashToken>,
    )>,
) -> MockServer {
    use crate::service::send_stage_support::{funding, node, same_utxo_address};
    let outputs: Vec<_> = outputs
        .into_iter()
        .map(|(address, serial, value, token)| {
            let script = crate::send::account_utxo::recipient_script(chain, &address).unwrap();
            let field = token.map_or(script.clone(), |token| token.before(&script));
            let (txid, raw) = funding(serial, 0, field, value);
            (address, txid, raw, value)
        })
        .collect();
    node(move |path, _| {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let at = |address: &str| {
            outputs
                .iter()
                .filter(|(held, ..)| same_utxo_address(chain, held, address))
                .collect::<Vec<_>>()
        };
        Some(match parts.as_slice() {
            ["bcmr", "api", "registries", category, "latest"] => {
                json!({"identities": {"id": {"2026-01-01T00:00:00.000Z": {"name": "Test",
                    "token": {"category": category, "symbol": "TEST", "decimals": 2}}}}})
            }
            ["api", "v2", "block-index", _] => {
                json!({"blockHash": chain.identity_block().unwrap().1})
            }
            ["api", "v2", "address", address] => {
                let balance: u64 = at(address).iter().map(|held| held.3).sum();
                json!({"address": address, "balance": balance.to_string(),
                    "unconfirmedBalance": "0", "txs": at(address).len(), "unconfirmedTxs": 0})
            }
            ["api", "v2", "utxo", address] => json!(
                at(address)
                    .iter()
                    .map(|(_, txid, _, value)| json!({"txid": txid, "vout": 0,
                        "value": value.to_string(), "confirmations": 6, "height": 900_000}))
                    .collect::<Vec<_>>()
            ),
            ["api", "v2", "tx", txid] => {
                let (_, _, raw, _) = outputs.iter().find(|held| held.1 == *txid)?;
                json!({"txid": txid, "hex": raw, "confirmations": 6, "blockHeight": 900_000})
            }
            _ => return None,
        })
    })
    .await
}

/// A Bitcoin Cash session of nothing but coins from before a split says, as
/// a single-key review does, where else its transaction is valid: on eCash,
/// and on Bitcoin SV where no output pays P2SH, which it refuses. A cosigner
/// is told by the blocks its own indexer names the coins in.
#[tokio::test]
async fn a_session_of_coins_older_than_a_split_names_the_networks_it_is_valid_on() {
    use crate::derivation::utxo_address::{encode_cashaddr, parse_utxo_address};
    let chain = Chain::BitcoinCash;
    let account = Account::p2sh(chain);
    let held = parse_utxo_address(chain, &account.at(0, 0)).unwrap();
    let funds = Funds::default();
    // Blockbook is asked for the address as a CashAddr.
    funds.lock().unwrap().insert(
        encode_cashaddr(chain, &held).unwrap(),
        vec![("aa".repeat(32), 0, 100_000)],
    );
    let replayable = |networks: &[Chain]| {
        vec![ReviewWarning::Replayable {
            networks: networks.to_vec(),
        }]
    };
    let server = indexer_at(chain, funds.clone(), Posted::default(), 556_766).await;
    let (coordinator, _database) = service(chain, &server).await;
    let vault = account.watch(&coordinator).await;
    // What change would be is dust, and the fee is all of it.
    let whole = coordinator
        .create_multisig(
            vault.clone(),
            spend(&account.recipient, "0.000993", Some("1")),
        )
        .await
        .unwrap();
    assert_eq!(whole.outputs.len(), 1);
    assert_eq!(
        whole.warnings,
        replayable(&[Chain::BitcoinSV, Chain::Ecash])
    );
    coordinator.discard_multisig(whole.id).await.unwrap();
    let changed = coordinator
        .create_multisig(
            vault.clone(),
            spend(&account.recipient, "0.0005", Some("1")),
        )
        .await
        .unwrap();
    assert_eq!(changed.outputs.len(), 2);
    assert_eq!(changed.warnings, replayable(&[Chain::Ecash]));
    let kept = coordinator.multisig_session(changed.id).await.unwrap();
    assert_eq!(kept.warnings, changed.warnings);

    for (height, warnings) in [(661_647, replayable(&[Chain::Ecash])), (661_648, vec![])] {
        let server = indexer_at(chain, funds.clone(), Posted::default(), height).await;
        let (cosigner, _database) = service(chain, &server).await;
        let wallet = account.watch(&cosigner).await;
        let opened = cosigner
            .import_multisig(wallet, changed.data.clone())
            .await
            .unwrap();
        assert_eq!(opened.warnings, warnings, "{height}");
    }
}

/// A session's fee rate is held to the ceiling an ordinary send's is.
#[tokio::test]
async fn a_session_is_not_priced_above_the_rate_ceiling() {
    let account = Account::psbt(Chain::Bitcoin);
    let funds = Funds::default();
    funds
        .lock()
        .unwrap()
        .insert(account.at(0, 0), vec![("aa".repeat(32), 0, 10_000_000)]);
    let server = indexer(Chain::Bitcoin, funds, Posted::default()).await;
    let (service, _database) = service(Chain::Bitcoin, &server).await;
    let vault = account.watch(&service).await;
    let refused = service
        .create_multisig(
            vault.clone(),
            spend(&account.recipient, "0.0005", Some("10001")),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("Invalid fee rate"), "{refused}");
    assert!(
        service
            .multisig_sessions(vault.clone())
            .await
            .unwrap()
            .is_empty()
    );
    service
        .create_multisig(vault, spend(&account.recipient, "0.0005", Some("10000")))
        .await
        .unwrap();
}

/// A session's fee is its rate, as the decimal asked, over its size: one
/// input, a P2SH payment and P2WSH change are 190 vB, at 1.1 sat/vB 209.
#[tokio::test]
async fn a_session_pays_a_fractional_rate_exactly() {
    use crate::derivation::utxo_address::{ParsedUtxoAddress, script_address};
    let account = Account::psbt(Chain::Bitcoin);
    let funds = Funds::default();
    funds
        .lock()
        .unwrap()
        .insert(account.at(0, 0), vec![("aa".repeat(32), 0, 10_000_000)]);
    let server = indexer(Chain::Bitcoin, funds, Posted::default()).await;
    let (service, _database) = service(Chain::Bitcoin, &server).await;
    let vault = account.watch(&service).await;
    let recipient = script_address(
        Chain::Bitcoin,
        &ParsedUtxoAddress::P2sh([7; 20]).script_pubkey(),
    )
    .unwrap();
    let session = service
        .create_multisig(vault, spend(&recipient, "0.0005", Some("1.1")))
        .await
        .unwrap();
    assert_eq!(session.fee, "209");
}

/// A signature is given only by a wallet holding a cosigner's key, and only
/// for the session as reviewed: the watching coordinator, which holds no
/// key, is refused, and so is a cosigner naming another review digest;
/// neither signs anything.
#[tokio::test]
async fn a_signature_needs_a_cosigners_key_and_the_reviewed_digest() {
    let account = Account::psbt(Chain::Bitcoin);
    let funds = Funds::default();
    funds
        .lock()
        .unwrap()
        .insert(account.at(0, 0), vec![("aa".repeat(32), 0, 100_000)]);
    let server = indexer(Chain::Bitcoin, funds, Posted::default()).await;
    let (service, _database) = service(Chain::Bitcoin, &server).await;
    let vault = account.watch(&service).await;
    let created = service
        .create_multisig(
            vault.clone(),
            spend(&account.recipient, "0.0005", Some("2")),
        )
        .await
        .unwrap();

    let keyless = service
        .sign_multisig(
            created.id.clone(),
            created.review_digest.clone(),
            None,
            None,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(keyless.contains("holds no cosigner's key"), "{keyless}");

    let mut phrase = commit(Chain::Bitcoin, WalletImportKind::Phrase);
    phrase.seed_phrase = Some(account.phrases[0].clone());
    phrase.upgrade_wallet_id = Some(vault);
    service.import_wallets(phrase).await.unwrap();
    let stale = service
        .sign_multisig(created.id.clone(), "00".repeat(32), None, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(stale.contains("not the one reviewed"), "{stale}");
    let kept = service.multisig_session(created.id.clone()).await.unwrap();
    assert!(signed_by(&kept).is_empty());
    assert_eq!(kept.data, created.data);

    let signed = service
        .sign_multisig(created.id, created.review_digest, None, None)
        .await
        .unwrap();
    assert_eq!(signed_by(&signed), [account.fingerprints[0].clone()]);
}

/// Each input must still be a confirmed output of the amount reviewed when
/// a cosigner signs: spent, or of another amount, it is refused and the
/// session is left unsigned.
#[tokio::test]
async fn a_spent_or_changed_input_stops_the_signature() {
    let account = Account::psbt(Chain::Bitcoin);
    let funds = Funds::default();
    funds.lock().unwrap().extend([
        (account.at(0, 0), vec![("aa".repeat(32), 0, 100_000)]),
        (account.at(0, 2), vec![("bb".repeat(32), 1, 300_000)]),
    ]);
    let server = indexer(Chain::Bitcoin, funds.clone(), Posted::default()).await;
    let (service, _database) = service(Chain::Bitcoin, &server).await;
    let vault = account.cosigner(&service, 0).await;
    service
        .discover_utxo_addresses(vault.clone(), Chain::Bitcoin)
        .await
        .unwrap();
    let created = service
        .create_multisig(vault, spend(&account.recipient, "0.0032", Some("2")))
        .await
        .unwrap();
    assert_eq!(created.inputs.len(), 2);

    let held = funds.lock().unwrap().remove(&account.at(0, 2)).unwrap();
    for (now, outputs) in [
        ("spent", vec![]),
        ("of another amount", vec![("bb".repeat(32), 1, 299_999)]),
    ] {
        funds.lock().unwrap().insert(account.at(0, 2), outputs);
        let refused = service
            .sign_multisig(
                created.id.clone(),
                created.review_digest.clone(),
                None,
                None,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("An input is spent, unconfirmed or not of the amount the PSBT says"),
            "{now}: {refused}"
        );
        let kept = service.multisig_session(created.id.clone()).await.unwrap();
        assert!(signed_by(&kept).is_empty(), "{now}");
    }
    funds.lock().unwrap().insert(account.at(0, 2), held);
    let signed = service
        .sign_multisig(created.id, created.review_digest, None, None)
        .await
        .unwrap();
    assert_eq!(signed_by(&signed), [account.fingerprints[0].clone()]);
}

/// An input its indexer lists for less than its transaction pays is in no
/// PSBT built here, and a cosigner whose indexer agrees with the PSBT of
/// another coordinator that understates one does not sign it.
#[tokio::test]
async fn a_psbt_of_an_understated_input_is_neither_built_nor_signed() {
    use base64::Engine as _;
    let base64 = base64::engine::general_purpose::STANDARD;
    let account = Account::psbt(Chain::Bitcoin);
    let funds = Funds::default();
    let holder = account.at(0, 0);
    funds
        .lock()
        .unwrap()
        .insert(holder.clone(), vec![("aa".repeat(32), 0, 100_000)]);
    let server = indexer(Chain::Bitcoin, funds, Posted::default()).await;
    let (service, _database) = service(Chain::Bitcoin, &server).await;
    let vault = account.cosigner(&service, 0).await;
    let request = spend(&account.recipient, "0.0005", Some("2"));
    let honest = service
        .create_multisig(vault.clone(), request.clone())
        .await
        .unwrap();
    service.discard_multisig(honest.id).await.unwrap();

    let (txid, _) = funding(Chain::Bitcoin, &holder, &"aa".repeat(32), 0, 100_000);
    let listed = json!([{"txid": txid, "vout": 0, "value": 99_900,
        "status": {"confirmed": true, "block_height": 1}}]);
    let plain = crate::api::unisat_open_api::available_answer(
        Chain::Bitcoin,
        &holder,
        &[(txid.clone(), 0, 99_900)],
    );
    for (path, body) in [
        (format!("/address/{holder}/utxo"), listed),
        (
            format!("/ordinals/v1/indexer/address/{holder}/available-utxo-data"),
            plain,
        ),
    ] {
        Mock::given(wiremock::matchers::path(path))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .with_priority(1)
            .mount(&server)
            .await;
    }
    let refused = service
        .create_multisig(vault.clone(), request)
        .await
        .unwrap_err()
        .to_string();
    let reason = "states another amount or address for coin";
    assert!(refused.contains(reason), "{refused}");

    let mut psbt = bitcoin::Psbt::deserialize(&base64.decode(honest.data.trim()).unwrap()).unwrap();
    psbt.inputs[0].witness_utxo.as_mut().unwrap().value = bitcoin::Amount::from_sat(99_900);
    let given = service
        .import_multisig(vault, base64.encode(psbt.serialize()))
        .await
        .unwrap();
    let refused = service
        .sign_multisig(given.id.clone(), given.review_digest, None, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains(reason), "{refused}");
    let kept = service.multisig_session(given.id).await.unwrap();
    assert!(signed_by(&kept).is_empty());
}

/// A P2SH spend made without a fee rate pays the network's static fee for
/// each kilobyte it starts, as Dogecoin's ordinary sends do: 0.01 DOGE for
/// one input's 375 bytes, 0.02 for five inputs' 1,571.
#[tokio::test]
async fn a_dogecoin_spend_without_a_rate_pays_the_static_fee_per_started_kilobyte() {
    let account = Account::p2sh(Chain::Dogecoin);
    let funds = Funds::default();
    funds.lock().unwrap().insert(
        account.at(0, 0),
        (0..6)
            .map(|vout| ("aa".repeat(32), vout, 100_000_000))
            .collect(),
    );
    let server = indexer(Chain::Dogecoin, funds, Posted::default()).await;
    let (service, _database) = service(Chain::Dogecoin, &server).await;
    let vault = account.watch(&service).await;
    for (amount, inputs, fee) in [("0.5", 1, "1000000"), ("4.5", 5, "2000000")] {
        let created = service
            .create_multisig(vault.clone(), spend(&account.recipient, amount, None))
            .await
            .unwrap();
        assert_eq!((created.inputs.len(), created.fee.as_str()), (inputs, fee));
    }
}

/// Dogecoin's partially signed transactions carry no amounts, so a cosigner
/// in a fresh data directory reads them from the network: its own
/// account's coins, found by discovery where it has seen no address used.
/// Two cosigners sign, each from the other's copy; the coordinator joins
/// both copies and finalizes. While the user's own node does not name
/// Dogecoin's identity block the submission is refused, nothing reaches it
/// and nothing is recorded; once it does, the session's transaction is sent.
#[tokio::test]
async fn dogecoin_cosigners_in_fresh_data_directories_find_the_coins_and_finish_the_spend() {
    let account = Account::p2sh(Chain::Dogecoin);
    let coin = 100_000_000;
    let funds = Funds::default();
    funds.lock().unwrap().extend([
        (account.at(0, 0), vec![("aa".repeat(32), 0, coin)]),
        (account.at(0, 2), vec![("bb".repeat(32), 1, 3 * coin)]),
        (account.at(1, 0), vec![("cc".repeat(32), 2, coin / 2)]),
    ]);
    let posted = Posted::default();
    let server = indexer(Chain::Dogecoin, funds, posted.clone()).await;
    let (coordinator, _database) = service(Chain::Dogecoin, &server).await;
    let vault = account.watch(&coordinator).await;
    coordinator
        .discover_utxo_addresses(vault.clone(), Chain::Dogecoin)
        .await
        .unwrap();
    let created = coordinator
        .create_multisig(vault.clone(), spend(&account.recipient, "3.2", None))
        .await
        .unwrap();
    assert_eq!(
        addresses(&created.inputs),
        [account.at(0, 2), account.at(0, 0)]
    );

    let mut copy = created.data.clone();
    for cosigner in [0, 1] {
        let (directory, _database) = service(Chain::Dogecoin, &server).await;
        let wallet = account.cosigner(&directory, cosigner).await;
        let imported = directory.import_multisig(wallet, copy).await.unwrap();
        assert_eq!(imported.transaction_id, created.transaction_id);
        assert_eq!(imported.review_digest, created.review_digest);
        assert_eq!(addresses(&imported.inputs), addresses(&created.inputs));
        assert_eq!(imported.outputs, created.outputs);
        let signed = directory
            .sign_multisig(imported.id, imported.review_digest, None, None)
            .await
            .unwrap();
        assert_eq!(signed.complete, cosigner == 1);
        coordinator
            .import_multisig(vault.clone(), signed.data.clone())
            .await
            .unwrap();
        copy = signed.data;
    }

    let joined = coordinator
        .multisig_session(created.id.clone())
        .await
        .unwrap();
    assert!(joined.complete);
    assert_eq!(
        signed_by(&joined),
        [
            account.fingerprints[0].clone(),
            account.fingerprints[1].clone()
        ]
    );
    let raw = coordinator
        .finalize_multisig(created.id.clone())
        .await
        .unwrap();
    let tx: bitcoin::Transaction =
        bitcoin::consensus::deserialize(&hex::decode(&raw).unwrap()).unwrap();
    assert_eq!(tx.compute_txid().to_string(), joined.transaction_id);

    Mock::given(wiremock::matchers::path_regex("^/api/v2/block-index/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"blockHash": "00".repeat(32)})),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    coordinator.network_checks.forget();
    coordinator
        .submit_multisig(created.id.clone())
        .await
        .unwrap_err();
    assert!(posted.lock().unwrap().is_empty());
    // Nothing was sent, so nothing is recorded as out.
    let history = coordinator.fetch_all_history_records().await.unwrap();
    assert!(history.is_empty(), "{history:?}");
    let submitted = || async {
        coordinator
            .multisig_session(created.id.clone())
            .await
            .unwrap()
            .submitted_txid
    };
    assert_eq!(submitted().await, None);

    coordinator.network_checks.forget();
    coordinator
        .submit_multisig(created.id.clone())
        .await
        .unwrap();
    assert_eq!(*posted.lock().unwrap(), [raw]);
    assert_eq!(submitted().await, Some(joined.transaction_id));
    assert_eq!(
        coordinator.fetch_all_history_records().await.unwrap().len(),
        1
    );
}

/// An imported PSBT's output at the account's own script is change only
/// where the wallet's address discovery reads: at the next change index and
/// the nineteen after it. One further along is the account's, and a signer
/// is still shown it as a payment, since the wallet would not see the coins
/// arrive.
#[tokio::test]
async fn change_past_the_addresses_the_wallet_reads_is_shown_as_a_payment() {
    use std::str::FromStr as _;
    let account = Account::psbt(Chain::Bitcoin);
    let funds = Funds::default();
    funds
        .lock()
        .unwrap()
        .insert(account.at(0, 0), vec![("aa".repeat(32), 0, 100_000)]);
    let server = indexer(Chain::Bitcoin, funds, Posted::default()).await;
    let (service, _database) = service(Chain::Bitcoin, &server).await;
    let vault = account.watch(&service).await;
    service
        .discover_utxo_addresses(vault.clone(), Chain::Bitcoin)
        .await
        .unwrap();
    let policy =
        crate::derivation::multisig::MultisigPolicy::parse(Chain::Bitcoin, &account.descriptor)
            .unwrap();
    let recipient = bitcoin::Address::from_str(&account.recipient)
        .unwrap()
        .assume_checked()
        .script_pubkey();
    let outpoint = bitcoin::OutPoint::from_str(&format!("{}:0", "aa".repeat(32))).unwrap();
    for (place, is_change) in [((1, 0), true), ((1, 19), true), ((1, 20), false)] {
        let psbt = crate::send::psbt::build(
            &policy,
            &[(outpoint, 100_000, (0, 0))],
            &[(recipient.clone(), 30_000)],
            Some((place, 69_000)),
        )
        .unwrap();
        let session = service
            .import_multisig(vault.clone(), crate::send::psbt::encode(&psbt))
            .await
            .unwrap();
        let change = session.outputs.last().unwrap();
        assert_eq!(
            (change.address.clone(), change.is_change),
            (policy.address(Chain::Bitcoin, place).unwrap(), is_change),
            "{place:?}"
        );
        service.discard_multisig(session.id).await.unwrap();
    }
}
