use super::*;
use crate::service::send_stage_support::{Secret, Wallet, node_at, refusal};
use std::sync::{Arc, Mutex};
use wiremock::{Mock, ResponseTemplate, matchers::path};

const ORIGIN: &str = "https://dapp.example";

fn vectors() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/cardano-dapp.json")).unwrap()
}

fn text(value: &Value) -> String {
    value.as_str().unwrap().to_string()
}

/// The ABANDON wallet on a mock Koios: its own address and its change
/// address at 1/0 hold four outputs between them, its stake key is
/// registered, and `utxo_info` knows every output the vectors' transactions
/// spend; `spent` marks the wallet's first output spent.
async fn connected_wallet(spent: Arc<Mutex<bool>>) -> (Wallet, wiremock::MockServer) {
    let vectors = vectors();
    let phrase = text(&vectors["phrase"]);
    let rows = vectors["outputs"].as_array().unwrap().clone();
    let (own, second, reward) = (
        text(&vectors["own"]),
        text(&vectors["second"]),
        text(&vectors["reward"]),
    );
    let server = node_at(move |url, body| {
        let mut rows = rows.clone();
        rows[0]["is_spent"] = json!(*spent.lock().unwrap());
        Some(match url.path() {
            "/genesis" => json!([{"networkmagic": "764824073"}]),
            "/account_addresses" => {
                json!([{"stake_address": reward, "addresses": [own, second]}])
            }
            "/account_info" => json!([{"stake_address": reward, "status": "registered",
                "rewards_available": "0", "total_balance": "0", "deposit": "2000000",
                "delegated_pool": null, "delegated_drep": null}]),
            "/address_utxos" => crate::api::koios::listed(
                url,
                json!(
                    rows.iter()
                        .filter(|row| {
                            row["address"] != json!(text(&vectors["script"]))
                                && row["address"] != json!(text(&vectors["stranger"]))
                                && body["_addresses"]
                                    .as_array()
                                    .unwrap()
                                    .contains(&row["address"])
                                && row["is_spent"] == json!(false)
                        })
                        .collect::<Vec<_>>()
                ),
            ),
            "/utxo_info" => json!(
                rows.iter()
                    .filter(|row| {
                        body["_utxo_refs"]
                            .as_array()
                            .unwrap()
                            .contains(&json!(format!(
                                "{}#{}",
                                text(&row["tx_hash"]),
                                row["tx_index"]
                            )))
                    })
                    .collect::<Vec<_>>()
            ),
            "/asset_info" => json!([]),
            other => panic!("unexpected Koios request {other}"),
        })
    })
    .await;
    Mock::given(path("/submittx"))
        .respond_with(ResponseTemplate::new(202).set_body_json("ab".repeat(32)))
        .with_priority(1)
        .mount(&server)
        .await;
    let wallet = Wallet::import(Chain::Cardano, &server.uri(), Secret::Phrase(&phrase)).await;
    (wallet, server)
}

fn request(id: u64, method: &str, params: Value) -> String {
    json!({"id": id, "method": method, "params": params}).to_string()
}

impl Wallet {
    async fn ask(&self, origin: &str, request: &str) -> DappReply {
        self.service
            .dapp_request(self.id.clone(), origin.into(), request.into())
            .await
    }

    /// The page's answer to `request`: what core answered it with.
    async fn answered(&self, request: &str) -> Value {
        match self.ask(ORIGIN, request).await {
            DappReply::Answer { json } => serde_json::from_str(&json).unwrap(),
            DappReply::Approval { approval } => panic!("asked for approval: {approval:?}"),
        }
    }

    async fn approval(&self, request: &str) -> DappApproval {
        match self.ask(ORIGIN, request).await {
            DappReply::Approval { approval } => approval,
            DappReply::Answer { json } => panic!("answered: {json}"),
        }
    }

    async fn approve(&self, request: &str, digest: &str) -> Result<Value, SpectraBridgeError> {
        self.service
            .approve_dapp_request(
                self.id.clone(),
                ORIGIN.into(),
                request.into(),
                digest.into(),
                None,
            )
            .await
            .map(|json| serde_json::from_str(&json).unwrap())
    }

    async fn connect(&self) {
        let enable = request(1, "enable", json!([]));
        let approval = self.approval(&enable).await;
        assert_eq!(approval.request, DappApprovalRequest::Connect);
        assert!(!approval.signs);
        assert_eq!(
            self.approve(&enable, &approval.digest).await.unwrap(),
            json!({"id": 1, "result": []})
        );
    }

    /// Connect the page with CIP-95.
    async fn connect_governance(&self) {
        let enable = request(1, "enable", json!([{"extensions": [{"cip": 95}]}]));
        let approval = self.approval(&enable).await;
        assert_eq!(approval.request, DappApprovalRequest::ConnectGovernance);
        assert!(!approval.signs);
        assert_eq!(
            self.approve(&enable, &approval.digest).await.unwrap(),
            json!({"id": 1, "result": [{"cip": 95}]})
        );
    }

    /// The page's answer to `method` with `params`: its error's code.
    async fn error(&self, method: &str, params: Value) -> Value {
        self.answered(&request(1, method, params)).await["error"]["code"].clone()
    }

    /// The review of the CIP-95 vector `name`'s transaction.
    async fn governance(&self, name: &str) -> Vec<DappGovernanceItem> {
        let transaction = &vectors()["cip95"][name]["transaction"];
        match self
            .approval(&request(1, "signTx", json!([transaction, true])))
            .await
            .request
        {
            DappApprovalRequest::SignTransaction { review } => review.governance,
            other => panic!("{other:?}"),
        }
    }
}

/// A page reads nothing until the user connects it; connecting asks once,
/// and core keeps the connection until the user disconnects it. A declined
/// connection is CIP-30's `Refused`.
#[tokio::test]
async fn a_page_reads_the_wallet_only_once_connected() {
    let (wallet, _server) = connected_wallet(Default::default()).await;
    assert_eq!(
        wallet.answered(&request(7, "isEnabled", json!([]))).await,
        json!({"id": 7, "result": false})
    );
    let balance = request(8, "getBalance", json!([]));
    assert_eq!(wallet.answered(&balance).await["error"]["code"], json!(-3));
    let enable = request(9, "enable", json!([{"extensions": []}]));
    let approval = wallet.approval(&enable).await;
    assert_eq!(
        serde_json::from_str::<Value>(&decline_dapp_request(enable.clone())).unwrap(),
        json!({"id": 9, "error": {"code": -3, "info": "The user declined to connect"}})
    );
    assert!(refusal(wallet.approve(&enable, &"00".repeat(32)).await).contains("changed"));
    assert!(wallet.approve(&enable, &approval.digest).await.is_ok());
    assert_eq!(
        wallet
            .service
            .dapp_connections(wallet.id.clone())
            .await
            .unwrap()[0]
            .origin,
        ORIGIN
    );
    assert_eq!(
        wallet.answered(&request(10, "enable", json!([]))).await,
        json!({"id": 10, "result": []})
    );
    assert!(wallet.answered(&balance).await["result"].is_string());
    // The origin is the platform's, in one spelling; only https connects.
    assert!(matches!(
        wallet.ask("https://DAPP.example:443/", &balance).await,
        DappReply::Answer { json } if json.contains("result")
    ));
    assert!(matches!(
        wallet.ask("https://other.example", &balance).await,
        DappReply::Answer { json } if json.contains("-3")
    ));
    let http = match wallet.ask("http://dapp.example", &balance).await {
        DappReply::Answer { json } => serde_json::from_str::<Value>(&json).unwrap(),
        DappReply::Approval { approval } => panic!("asked for approval: {approval:?}"),
    };
    assert_eq!(http["error"]["code"], json!(-3));
    assert!(http["error"]["info"].as_str().unwrap().contains("https"));
    wallet
        .service
        .disconnect_dapp(wallet.id.clone(), ORIGIN.into())
        .await
        .unwrap();
    assert_eq!(wallet.answered(&balance).await["error"]["code"], json!(-3));
}

/// A connected page reads the wallet's network, addresses, unspent outputs
/// and balance, CIP-30's encoding of each, paginated where it asks.
#[tokio::test]
async fn a_connected_page_reads_addresses_outputs_and_the_balance() {
    let vectors = vectors();
    let (wallet, _server) = connected_wallet(Default::default()).await;
    wallet.connect().await;
    let result = |answer: Value| answer["result"].clone();
    let decode = |bech32: &Value| {
        hex::encode(
            crate::derivation::cardano::decode_cardano_addr_bytes(bech32.as_str().unwrap())
                .unwrap(),
        )
    };
    assert_eq!(
        result(
            wallet
                .answered(&request(1, "getNetworkId", json!([])))
                .await
        ),
        json!(1)
    );
    assert_eq!(
        result(
            wallet
                .answered(&request(1, "getExtensions", json!([])))
                .await
        ),
        json!([])
    );
    assert_eq!(
        result(
            wallet
                .answered(&request(1, "getChangeAddress", json!([])))
                .await
        ),
        vectors["own_hex"]
    );
    assert_eq!(
        result(
            wallet
                .answered(&request(1, "getRewardAddresses", json!([])))
                .await
        ),
        json!([vectors["reward_hex"]])
    );
    assert_eq!(
        result(
            wallet
                .answered(&request(1, "getUsedAddresses", json!([])))
                .await
        ),
        json!([decode(&vectors["own"]), decode(&vectors["second"])])
    );
    assert_eq!(
        result(
            wallet
                .answered(&request(
                    1,
                    "getUsedAddresses",
                    json!([{"page": 1, "limit": 1}])
                ))
                .await
        ),
        json!([decode(&vectors["second"])])
    );
    assert_eq!(
        wallet
            .answered(&request(
                1,
                "getUsedAddresses",
                json!([{"page": 2, "limit": 1}])
            ))
            .await["error"],
        json!({"maxSize": 2})
    );
    assert_eq!(
        result(
            wallet
                .answered(&request(1, "getUnusedAddresses", json!([])))
                .await
        ),
        json!([])
    );
    let utxos = result(wallet.answered(&request(1, "getUtxos", json!([]))).await);
    assert_eq!(utxos.as_array().unwrap().len(), 3);
    assert!(
        utxos
            .as_array()
            .unwrap()
            .contains(&vectors["unspent_output"]["cbor"])
    );
    // An amount: the outputs that reach it, or none.
    let wanted = request(1, "getUtxos", json!([vectors["balance"]]));
    assert_eq!(
        result(wallet.answered(&wanted).await),
        json!([vectors["unspent_output"]["cbor"]])
    );
    let too_much = request(1, "getUtxos", json!(["1b000000e8d4a51000"]));
    assert_eq!(result(wallet.answered(&too_much).await), Value::Null);
    // 20 ADA and the 100 tokens: [20000000, {policy: {name: 100}}].
    let balance = text(&result(
        wallet.answered(&request(1, "getBalance", json!([]))).await,
    ));
    let (lovelace, assets) = crate::send::cardano_dapp::parse_value(&balance).unwrap();
    assert_eq!(
        (lovelace, assets.values().copied().collect::<Vec<_>>()),
        (20_000_000, vec![100])
    );
    // Collateral: a pure-ADA output reaching the amount, at most 5 ADA.
    let collateral = result(
        wallet
            .answered(&request(
                1,
                "getCollateral",
                json!([{"amount": "1a004c4b40"}]),
            ))
            .await,
    );
    assert_eq!(collateral.as_array().unwrap().len(), 1);
    assert_eq!(
        wallet
            .answered(&request(1, "getCollateral", json!([{"amount": 6_000_000}])))
            .await["error"]["code"],
        json!(-1)
    );
    assert_eq!(
        wallet.answered(&request(1, "getNothing", json!([]))).await["error"]["code"],
        json!(-1)
    );
}

/// `signTx` shows what the transaction does to the wallet and signs only
/// once the user approves that review: the wallet's witnesses are the
/// SDK's. A transaction needing another key's signature is refused unless
/// the page asked for a partial signature; one whose input was spent since
/// the review is not signed.
#[tokio::test]
async fn a_dapps_transaction_is_reviewed_then_signed() {
    let vectors = vectors();
    let spent = Arc::new(Mutex::new(false));
    let (wallet, _server) = connected_wallet(spent.clone()).await;
    wallet.connect().await;
    let sign = request(3, "signTx", json!([vectors["dapp"]["transaction"], false]));
    let approval = wallet.approval(&sign).await;
    assert!(approval.signs);
    let DappApprovalRequest::SignTransaction { review } = &approval.request else {
        panic!("{approval:?}");
    };
    assert_eq!(review.transaction_id, text(&vectors["dapp"]["id"]));
    // The stake key's 1.5 ADA of rewards count with the inputs.
    assert_eq!(review.ada_change, "-1.2");
    assert_eq!(review.asset_changes.len(), 2);
    assert_eq!(review.asset_changes[1].amount, "1");
    assert!(review.governance.is_empty());
    assert_eq!(review.asset_changes[0].amount, "-40");
    assert_eq!(review.asset_changes[0].name.as_deref(), Some("MIN"));
    assert_eq!(review.fee, "0.2");
    assert_eq!(review.outputs.len(), 1);
    assert!(review.outputs[0].is_script);
    assert_eq!(review.outputs[0].address, text(&vectors["script"]));
    assert_eq!(review.outputs[0].ada, "3");
    // The script's own output, which the wallet's signature may unlock.
    let locked = vectors["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["address"] == vectors["script"])
        .unwrap();
    let [spent_from] = review.script_spends.as_slice() else {
        panic!("{:?}", review.script_spends);
    };
    assert_eq!(spent_from.address, text(&vectors["script"]));
    assert!(spent_from.is_script);
    assert_eq!(
        crate::amount::decimal::to_units(&spent_from.ada, 6),
        text(&locked["value"]).parse().ok()
    );
    assert_eq!(review.collateral.as_deref(), Some("0.3"));
    assert_eq!(review.mint[0].name.as_deref(), Some("Spectra"));
    assert_eq!(review.mint[0].amount, "1");
    assert_eq!(
        review.stake_actions,
        [
            DappStakeAction::DelegateVote {
                drep: "drep_always_abstain".into()
            },
            DappStakeAction::Withdraw {
                amount: "1.5".into()
            }
        ]
    );
    assert_eq!(review.message.as_deref(), Some("Swap via a dApp"));
    assert!(review.runs_scripts && !review.others_sign);
    assert_eq!(review.signs_with.len(), 3);
    assert!(review.signs_with.contains(&text(&vectors["reward"])));

    assert_eq!(
        serde_json::from_str::<Value>(&decline_dapp_request(sign.clone())).unwrap()["error"]["code"],
        json!(2)
    );
    let signed = wallet.approve(&sign, &approval.digest).await.unwrap();
    let ours = hex::decode(text(&signed["result"])).unwrap();
    let theirs = hex::decode(text(&vectors["dapp"]["witness_set"])).unwrap();
    let pairs = |set: &[u8]| {
        let value: ciborium::Value = ciborium::from_reader(set).unwrap();
        let mut pairs = format!("{value:?}")
            .split("Array([Bytes(")
            .map(str::to_owned)
            .collect::<Vec<_>>();
        pairs.sort();
        pairs
    };
    assert_eq!(pairs(&ours), pairs(&theirs), "the SDK's witnesses");

    // Another key's input: refused whole, reviewed when partial.
    let stranger = &vectors["with_stranger"]["transaction"];
    let whole = request(4, "signTx", json!([stranger]));
    assert_eq!(wallet.answered(&whole).await["error"]["code"], json!(1));
    let partial = request(4, "signTx", json!([stranger, true]));
    let DappApprovalRequest::SignTransaction { review } = wallet.approval(&partial).await.request
    else {
        panic!();
    };
    assert!(review.others_sign);

    // An input spent since the review.
    *spent.lock().unwrap() = true;
    assert!(refusal(wallet.approve(&sign, &approval.digest).await).contains("already spent"));
}

/// `signData` signs bytes with the key the address names, the SDK's
/// COSE structures: a payment address's or the reward address's. A script's
/// address and an address the wallet does not hold are CIP-30's refusals.
#[tokio::test]
async fn a_page_has_data_signed_by_an_address_it_names() {
    let vectors = vectors();
    let (wallet, _server) = connected_wallet(Default::default()).await;
    wallet.connect().await;
    for (case, address, key) in [
        (
            &vectors["sign_data"][0],
            vectors["own_hex"].clone(),
            DappDataSigner::Payment,
        ),
        (
            &vectors["sign_data"][2],
            vectors["reward"].clone(),
            DappDataSigner::Stake,
        ),
    ] {
        let sign = request(5, "signData", json!([address, case["payload"]]));
        let approval = wallet.approval(&sign).await;
        let DappApprovalRequest::SignData { review } = &approval.request else {
            panic!("{approval:?}");
        };
        assert_eq!(review.key, key);
        assert_eq!(review.hex, text(&case["payload"]));
        assert_eq!(
            review.text.as_deref(),
            (key == DappDataSigner::Payment).then_some("Sign in to the dApp")
        );
        let signed = wallet.approve(&sign, &approval.digest).await.unwrap();
        assert_eq!(
            signed["result"],
            json!({"signature": case["signature"], "key": case["key"]})
        );
    }
    let refused = |address: &Value| request(6, "signData", json!([address, "00"]));
    assert_eq!(
        wallet.answered(&refused(&vectors["script"])).await["error"]["code"],
        json!(2)
    );
    assert_eq!(
        wallet.answered(&refused(&vectors["stranger"])).await["error"]["code"],
        json!(1)
    );
    assert_eq!(
        serde_json::from_str::<Value>(&decline_dapp_request(refused(&vectors["own"]))).unwrap()["error"]
            ["code"],
        json!(3)
    );
}

/// `submitTx` sends a signed transaction through the wallet's node and
/// answers its id.
#[tokio::test]
async fn a_page_submits_a_transaction_through_the_wallet() {
    let vectors = vectors();
    let (wallet, _server) = connected_wallet(Default::default()).await;
    wallet.connect().await;
    assert_eq!(
        wallet
            .answered(&request(
                2,
                "submitTx",
                json!([vectors["dapp"]["transaction"]])
            ))
            .await,
        json!({"id": 2, "result": "ab".repeat(32)})
    );
    assert_eq!(
        wallet
            .answered(&request(2, "submitTx", json!(["00"])))
            .await["error"]["code"],
        json!(-1)
    );
}

/// Cardano's and Bitcoin's wallets connect, each through its own provider
/// script, which names the wallet, carries its icon, posts to one handler
/// and defines nothing in a frame; and with Tor off the browser opens.
#[tokio::test]
async fn only_cardano_and_bitcoin_wallets_connect() {
    for (chain, provider, network) in [
        (Chain::Cardano, "window.cardano", None),
        (Chain::Bitcoin, "window.btcwallet", Some("'mainnet'")),
        (Chain::BitcoinSignet, "BitcoinProvider", Some("'signet'")),
    ] {
        let script = dapp_provider_script(chain).unwrap();
        assert!(script.contains("name: 'Spectra'") || script.contains("'Spectra'"));
        assert!(script.contains("data:image/svg+xml;base64,"));
        assert!(!script.contains("__SPECTRA_"));
        assert!(script.contains("if (window.top !== window) return;"));
        assert!(script.contains("messageHandlers.spectraDapp") && script.contains(provider));
        if let Some(network) = network {
            assert!(script.contains(&format!("const NETWORK = {network};")));
        }
    }
    assert_eq!(dapp_provider_script(Chain::Ethereum), None);
    // No test turns Tor on, which is process-wide: with it off, the browser opens.
    assert!(dapp_browser_opens());
}

/// CIP-95 is given only to a page that asks for it and only by the user:
/// one connected without it is refused every method of it and is asked again
/// when it asks, an extension core does not have is left out, and a page
/// that reconnects without asking no longer has it.
#[tokio::test]
async fn a_page_governs_only_where_the_user_let_it() {
    let (wallet, _server) = connected_wallet(Default::default()).await;
    let vectors = vectors();
    let vote = json!([vectors["cip95"]["vote"]["transaction"]]);
    let drep = json!([vectors["cip95"]["key_hash"], "deadbeef"]);
    let extensions = async || {
        wallet
            .service
            .dapp_connections(wallet.id.clone())
            .await
            .unwrap()[0]
            .extensions
            .clone()
    };
    let refused_all = async || {
        for (method, params) in [
            ("cip95.getPubDRepKey", json!([])),
            ("cip95.getRegisteredPubStakeKeys", json!([])),
            ("cip95.getUnregisteredPubStakeKeys", json!([])),
            ("cip95.signData", drep.clone()),
            ("signTx", vote.clone()),
        ] {
            assert_eq!(wallet.error(method, params).await, json!(-3), "{method}");
        }
    };
    refused_all().await;
    // Extensions core does not have, or that name none, ask for nothing.
    for unknown in [
        json!([{"cip": 103}]),
        json!([{"cip": "95"}]),
        json!([95]),
        json!("95"),
    ] {
        let enable = request(1, "enable", json!([{"extensions": unknown}]));
        assert_eq!(
            wallet.approval(&enable).await.request,
            DappApprovalRequest::Connect
        );
    }
    wallet.connect().await;
    assert_eq!(extensions().await, Vec::<u32>::new());
    refused_all().await;

    wallet.connect_governance().await;
    assert_eq!(extensions().await, [95]);
    let asking = json!([{"extensions": [{"cip": 95}, {"cip": 103}]}]);
    let answer = async |method: &str, params: Value| {
        wallet.answered(&request(1, method, params)).await["result"].clone()
    };
    for method in ["enable", "getExtensions"] {
        assert_eq!(answer(method, asking.clone()).await, json!([{"cip": 95}]));
        assert_eq!(answer(method, json!([])).await, json!([]), "{method}");
    }
    assert_eq!(
        answer("cip95.getPubDRepKey", json!([])).await,
        vectors["cip95"]["public_key"]
    );

    // A signature approved while the page had it is not given after.
    let sign = request(1, "signTx", vote.clone());
    let approval = wallet.approval(&sign).await;
    let data = request(1, "cip95.signData", drep.clone());
    let signs_data = wallet.approval(&data).await;
    wallet
        .service
        .disconnect_dapp(wallet.id.clone(), ORIGIN.into())
        .await
        .unwrap();
    wallet.connect().await;
    assert_eq!(extensions().await, Vec::<u32>::new());
    refused_all().await;
    assert_eq!(answer("getExtensions", asking).await, json!([]));
    for (request, approval) in [(&sign, approval), (&data, signs_data)] {
        let refused = refusal(wallet.approve(request, &approval.digest).await);
        assert!(refused.contains("CIP-95"), "{refused}");
    }
}

/// The extension's reads: the DRep key's public key, and the stake key's
/// under the list its registration puts it in, or the unregistered one where
/// the node does not say. Each takes no parameter.
#[tokio::test]
async fn a_governing_page_reads_the_drep_key_and_the_stake_keys() {
    let vectors = vectors();
    let (wallet, server) = connected_wallet(Default::default()).await;
    wallet.connect_governance().await;
    let read = async |method: &str| {
        wallet.answered(&request(1, method, json!([]))).await["result"].clone()
    };
    let stake = json!([vectors["cip95"]["stake_public_key"]]);
    assert_eq!(read("cip95.getRegisteredPubStakeKeys").await, stake);
    assert_eq!(read("cip95.getUnregisteredPubStakeKeys").await, json!([]));
    for method in [
        "cip95.getPubDRepKey",
        "cip95.getRegisteredPubStakeKeys",
        "cip95.getUnregisteredPubStakeKeys",
    ] {
        assert_eq!(
            wallet.error(method, json!([0])).await,
            json!(-1),
            "{method}"
        );
    }
    assert_eq!(wallet.error("cip95.getNothing", json!([])).await, json!(-1));

    // A key the chain has never seen, then a node that does not answer.
    Mock::given(path("/account_info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .up_to_n_times(2)
        .with_priority(1)
        .mount(&server)
        .await;
    assert_eq!(read("cip95.getRegisteredPubStakeKeys").await, json!([]));
    assert_eq!(read("cip95.getUnregisteredPubStakeKeys").await, stake);
    Mock::given(path("/account_info"))
        .respond_with(ResponseTemplate::new(400))
        .with_priority(2)
        .mount(&server)
        .await;
    assert_eq!(read("cip95.getUnregisteredPubStakeKeys").await, stake);
}

/// The wallet's DRep key and both its ids are the SDK's; a wallet of another
/// network has none.
#[tokio::test]
async fn a_phrase_wallet_shows_its_drep_id() {
    let vectors = vectors();
    let (wallet, _server) = connected_wallet(Default::default()).await;
    let expected = &vectors["cip95"];
    assert_eq!(
        wallet
            .service
            .cardano_drep_key(wallet.id.clone())
            .await
            .unwrap(),
        CardanoDrepKey {
            path: "m/1852'/1815'/0'/3/0".into(),
            public_key: text(&expected["public_key"]),
            drep_id: text(&expected["drep_id"]),
            cip105_id: text(&expected["cip105_id"]),
        }
    );
    let phrase = text(&vectors["phrase"]);
    let other = Wallet::import(
        Chain::Ethereum,
        "http://127.0.0.1:1",
        Secret::Phrase(&phrase),
    )
    .await;
    let refused = refusal(other.service.cardano_drep_key(other.id.clone()).await);
    assert!(refused.contains("has a DRep key"), "{refused}");
}

/// A wallet of a raw key has no account and so no DRep key: a page that asks
/// for the extension is connected without it, and there is no id to show.
#[tokio::test]
async fn a_raw_key_wallet_is_not_given_governance() {
    let phrase = text(&vectors()["phrase"]);
    let account =
        crate::derivation::cardano::account_signing_key(&phrase, "", "m/1852'/1815'/0'/0/0")
            .unwrap();
    let (key, _) = crate::derivation::cardano::payment_signing_key(&account, (0, 0)).unwrap();
    let key = hex::encode(key.as_slice());
    let wallet = Wallet::import(Chain::Cardano, "http://127.0.0.1:1", Secret::Key(&key)).await;
    let enable = request(1, "enable", json!([{"extensions": [{"cip": 95}]}]));
    let approval = wallet.approval(&enable).await;
    assert_eq!(approval.request, DappApprovalRequest::Connect);
    assert_eq!(
        wallet.approve(&enable, &approval.digest).await.unwrap(),
        json!({"id": 1, "result": []})
    );
    assert_eq!(
        wallet.error("cip95.getPubDRepKey", json!([])).await,
        json!(-3)
    );
    let refused = refusal(wallet.service.cardano_drep_key(wallet.id.clone()).await);
    assert!(refused.contains("has a DRep key"), "{refused}");
}

/// Every vote, proposal and DRep certificate is shown before it is signed,
/// each amount in ADA and each id in CIP-129's form, and the wallet's
/// witnesses of a vote are the SDK's.
#[tokio::test]
async fn governance_is_reviewed_then_signed() {
    let vectors = vectors();
    let cip95 = &vectors["cip95"];
    let (wallet, _server) = connected_wallet(Default::default()).await;
    wallet.connect_governance().await;
    let drep = text(&cip95["drep_id"]);
    let about = |name: &str, byte: &str| DappAnchor {
        url: format!("https://{name}.example/a.json"),
        hash: byte.repeat(32),
    };

    let sign = request(1, "signTx", json!([cip95["vote"]["transaction"]]));
    let approval = wallet.approval(&sign).await;
    let DappApprovalRequest::SignTransaction { review } = &approval.request else {
        panic!("{approval:?}");
    };
    assert_eq!(review.governance.len(), 3);
    assert!(review.governance.contains(&DappGovernanceItem::Vote {
        vote: DappVoteReview {
            drep: drep.clone(),
            own: true,
            action: "gov_action1zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygsq6dmejn".into(),
            choice: DappVoteChoice::Yes,
            anchor: Some(about("vote", "33")),
        }
    }));
    assert!(review.signs_with.contains(&drep));
    let signed = wallet.approve(&sign, &approval.digest).await.unwrap();
    assert_eq!(signed["result"], cip95["vote"]["witness_set"]);

    // Another DRep's vote is shown as another's, and is not this wallet's to
    // sign whole.
    assert!(matches!(
        wallet.governance("others_vote").await.as_slice(),
        [DappGovernanceItem::Vote { vote }]
            if !vote.own && vote.drep == text(&cip95["other_drep_id"])
    ));
    let whole = json!([cip95["others_vote"]["transaction"]]);
    assert_eq!(wallet.error("signTx", whole).await, json!(1));

    let proposals = wallet.governance("proposals").await;
    let [
        DappGovernanceItem::Proposal { proposal: change },
        _,
        DappGovernanceItem::Proposal { proposal: treasury },
        _,
        DappGovernanceItem::Proposal {
            proposal: committee,
        },
        _,
        DappGovernanceItem::Proposal { proposal: info },
    ] = proposals.as_slice()
    else {
        panic!("{proposals:?}");
    };
    assert_eq!(change.deposit, "100000");
    assert_eq!(change.return_address, text(&vectors["reward"]));
    assert!(change.returns_here);
    assert_eq!(change.anchor, about("proposal", "40"));
    let DappProposalKind::ParameterChange { parameters, .. } = &change.action else {
        panic!("{change:?}");
    };
    assert!(parameters.contains(&DappParameterChange {
        name: "govActionDeposit".into(),
        value: "100000000000".into(),
    }));
    assert_eq!(
        treasury.action,
        DappProposalKind::TreasuryWithdrawals {
            withdrawals: vec![DappTreasuryWithdrawal {
                address: text(&cip95["other_reward"]),
                amount: "7".into(),
            }],
            guardrails: Some("dd".repeat(28)),
        }
    );
    let DappProposalKind::UpdateCommittee {
        removed,
        added,
        threshold,
        ..
    } = &committee.action
    else {
        panic!("{committee:?}");
    };
    assert_eq!(threshold, "2/3");
    assert_eq!(added[0].until_epoch, 600);
    // CIP-129: a cold key's credential is headed 0x12, a script's 0x13.
    for (id, header, hash) in [(&added[0].id, 0x12, 0xab), (&removed[0], 0x13, 0xac)] {
        let (hrp, data) = bech32::decode(id).unwrap();
        assert_eq!(hrp.as_str(), "cc_cold");
        assert_eq!(data, [&[header][..], &[hash; 28]].concat());
    }
    assert_eq!(info.action, DappProposalKind::Info);
    // Its deposit goes back to an account that is not the wallet's.
    assert!(!info.returns_here);

    for (name, action) in [
        (
            "registration",
            DappDrepAction::Register {
                deposit: "500".into(),
                anchor: Some(about("drep", "31")),
            },
        ),
        ("update", DappDrepAction::Update { anchor: None }),
        (
            "deregistration",
            DappDrepAction::Deregister {
                refund: "500".into(),
            },
        ),
    ] {
        assert_eq!(
            wallet.governance(name).await,
            [DappGovernanceItem::Drep {
                change: DappDrepChange {
                    drep: drep.clone(),
                    own: true,
                    action,
                }
            }]
        );
    }
    assert_eq!(
        wallet.governance("treasury").await,
        [
            DappGovernanceItem::Donation { amount: "5".into() },
            DappGovernanceItem::TreasuryValue {
                amount: "1500000000".into()
            },
        ]
    );
    for name in ["committee_vote", "pool_vote", "committee_certificate"] {
        let refused = json!([cip95[name]["transaction"], true]);
        assert_eq!(wallet.error("signTx", refused).await, json!(-1), "{name}");
    }
    // A certificate Conway took out has CIP-95's own error: an input, no
    // output, no fee, and one genesis key's delegation.
    let deprecated = format!("84a40081825820{}000180020004818105a0f5f6", "11".repeat(32));
    assert_eq!(wallet.error("signTx", json!([deprecated])).await, json!(3));
}

/// CIP-95's `signData` signs with the DRep key where the page names its id,
/// the SDK's COSE structures, and still takes an address; another DRep's id,
/// and a DRep id in CIP-30's `signData`, are refused.
#[tokio::test]
async fn a_page_has_data_signed_by_the_drep_key() {
    let vectors = vectors();
    let cip95 = &vectors["cip95"];
    let (wallet, _server) = connected_wallet(Default::default()).await;
    wallet.connect_governance().await;
    let case = &cip95["sign_data"];
    for named in [&cip95["key_hash"], &case["address"]] {
        let sign = request(5, "cip95.signData", json!([named, case["payload"]]));
        let approval = wallet.approval(&sign).await;
        assert!(approval.signs);
        assert_eq!(
            approval.request,
            DappApprovalRequest::SignData {
                review: DappDataReview {
                    address: text(&cip95["drep_id"]),
                    key: DappDataSigner::Drep,
                    text: None,
                    hex: "deadbeef".into(),
                }
            }
        );
        let signed = wallet.approve(&sign, &approval.digest).await.unwrap();
        assert_eq!(
            signed["result"],
            json!({"signature": case["signature"], "key": case["key"]})
        );
        let declined = decline_dapp_request(sign);
        assert_eq!(
            serde_json::from_str::<Value>(&declined).unwrap()["error"]["code"],
            json!(3)
        );
    }
    let address = request(
        5,
        "cip95.signData",
        json!([vectors["own_hex"], vectors["sign_data"][0]["payload"]]),
    );
    assert!(matches!(
        wallet.approval(&address).await.request,
        DappApprovalRequest::SignData { review } if review.key == DappDataSigner::Payment
    ));
    for (method, named) in [
        ("cip95.signData", json!("ab".repeat(28))),
        ("signData", cip95["key_hash"].clone()),
        ("signData", case["address"].clone()),
    ] {
        assert_eq!(
            wallet.error(method, json!([named, "00"])).await,
            json!(1),
            "{method}"
        );
    }
}
