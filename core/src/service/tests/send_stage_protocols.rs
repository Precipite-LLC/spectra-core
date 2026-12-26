//! A token send on each account network reads the token's own precision and
//! balances, carries the token in its own protocol's payload, and is signed
//! only while what was reviewed still holds: the account's sequence or the
//! coin objects it spends, the native coin for its fee, the token itself,
//! and on TON the jetton wallet it moves the token from.
//!
//! A payment to an account that asks for a destination tag or memo — XRP's
//! `lsfRequireDestTag`, Stellar's SEP-29 `config.memo_required` — is refused
//! without one, before anything is read for the transaction and again before
//! signing; the one given is bound into the review.

use super::*;
use crate::api::sui_graphql::node as graphql;
use crate::registry::PaymentMemoKind;
use crate::send::payment_memo::PaymentMemo;
use crate::send::stages::{SendArtifact, SendStage};
use crate::service::send_stage_support::{Secret, Wallet, methods, node, node_at, paths, refusal};
use serde_json::{Value, json};
use std::sync::Mutex;

const KEY: &str = "0101010101010101010101010101010101010101010101010101010101010101";
const TOKEN_BALANCE: u128 = 223_456_789;
/// The token's raw amount `123.456789` sends at six places.
const AMOUNT: &str = "123.456789";

/// What the nodes read: the token's precision, the version of the token's
/// Sui coin object, what a Sui simulation says is charged (computation,
/// storage and rebate; none where it fails), the account's sequence, the
/// balances, and on TON the
/// jetton wallet's get-methods: the wallet the master names (`0x33…` unless
/// changed), whether that wallet names another owner or another master,
/// and their exit code. TON's indexer names another wallet, `0x66…`, for
/// the sender.
struct Live {
    decimals: u8,
    version: u64,
    sui_costs: Option<[u64; 3]>,
    seqno: u64,
    native: u128,
    token: u128,
    master_names: u8,
    /// Whether the jetton wallet the master names is in the masterchain.
    in_masterchain: bool,
    wrong_owner: bool,
    wrong_jetton: bool,
    exit_code: i64,
    /// The owner the master was last asked about.
    owner: Option<String>,
}

impl Default for Live {
    fn default() -> Self {
        Self {
            decimals: 6,
            version: 8,
            sui_costs: Some([1_000_000, 1_976_000, 978_120]),
            seqno: 7,
            native: 10_000_000_000,
            token: TOKEN_BALANCE,
            master_names: 0x33,
            in_masterchain: false,
            wrong_owner: false,
            wrong_jetton: false,
            exit_code: 0,
            owner: None,
        }
    }
}

/// A TON address as TON Center writes a slice a get-method returns.
fn ton_slice(raw: &str) -> Value {
    use base64::Engine;
    let address = crate::derivation::ton::parse_ton_address(raw).unwrap();
    let mut cell = crate::derivation::ton_cell::Cell::default();
    cell.address(address.workchain, &address.account_id)
        .unwrap();
    json!(["cell", {"bytes": base64::engine::general_purpose::STANDARD
        .encode(cell.to_boc().unwrap())}])
}

/// The address a get-method's one slice argument holds.
fn ton_argument(stack: &Value) -> String {
    use base64::Engine;
    let [entry] = stack.as_array().unwrap().as_slice() else {
        panic!("one argument: {stack}");
    };
    assert_eq!(entry[0], "tvm.Slice");
    let boc = base64::engine::general_purpose::STANDARD
        .decode(entry[1].as_str().unwrap())
        .unwrap();
    let cell = crate::derivation::ton::cell_from_boc(&boc).unwrap();
    let mut reader = cell.reader();
    let (workchain, account) = reader.address().unwrap();
    reader.end().unwrap();
    format!("{workchain}:{}", hex::encode(account))
}

/// TON Center v2's `runGetMethod`: the wallet's seqno, the master's
/// `get_wallet_address` and the jetton wallet's `get_wallet_data`.
fn ton_get_method(live: &mut Live, contract: &str, body: &Value) -> Value {
    let wallet = format!(
        "{}:{}",
        if live.in_masterchain { -1 } else { 0 },
        format!("{:02x}", live.master_names).repeat(32)
    );
    let (exit_code, stack) = match body["method"].as_str().unwrap() {
        "seqno" => (0, json!([["num", format!("0x{:x}", live.seqno)]])),
        "get_wallet_address" => {
            assert_eq!(body["address"], contract, "the reviewed token's master");
            live.owner = Some(ton_argument(&body["stack"]));
            (live.exit_code, json!([ton_slice(&wallet)]))
        }
        "get_wallet_data" => {
            assert_eq!(body["address"], wallet, "the wallet the master named");
            let owner = match live.wrong_owner {
                true => format!("0:{}", "55".repeat(32)),
                false => live.owner.clone().unwrap(),
            };
            let jetton = match live.wrong_jetton {
                true => format!("0:{}", "77".repeat(32)),
                false => contract.to_string(),
            };
            (
                live.exit_code,
                json!([["num", format!("0x{:x}", live.token)], ton_slice(&owner),
                    ton_slice(&jetton), ["cell", {"bytes": "te6ccgEBAQEAAgAAAAA="}]]),
            )
        }
        other => panic!("unexpected get-method {other}"),
    };
    json!({"ok": true, "result": {"exit_code": exit_code, "stack": stack}})
}

/// One loopback host for every network's API: Sui GraphQL, EVM JSON-RPC, the
/// Aptos REST API, TON Center v2 and, under `/v3`, TON Center v3.
async fn nodes(contract: String, live: Arc<Mutex<Live>>) -> wiremock::MockServer {
    node_at(move |url, body| {
        let mut live = live.lock().unwrap();
        let rpc = |call: &Value| {
            let params = &call["params"];
            let result = match call["method"].as_str().unwrap() {
                "eth_call" => {
                    let data = params[0]["data"].as_str().unwrap();
                    match &data[..10] {
                        "0x313ce567" => json!(format!("0x{:064x}", live.decimals)),
                        "0x95d89b41" => json!(format!("0x{:0<64}", hex::encode("TEST"))),
                        // No ERC-165: a fungible token, not a collection.
                        "0x01ffc9a7" => json!(format!("0x{}", "0".repeat(64))),
                        _ => json!(format!("0x{:064x}", live.token)),
                    }
                }
                "eth_chainId" => json!("0x3d"),
                "eth_getBalance" => json!(format!("0x{:x}", live.native * 1_000_000_000)),
                "eth_estimateGas" => json!("0x186a0"),
                "eth_getCode" => json!("0x6000"),
                "eth_getTransactionCount" => json!(format!("0x{:x}", live.seqno)),
                "eth_blockNumber" => json!("0x123"),
                "eth_gasPrice" => json!("0x3b9aca00"),
                "eth_feeHistory" => {
                    json!({"baseFeePerGas": ["0x3b9aca00"], "reward": [["0x77359400"]]})
                }
                other => panic!("unexpected JSON-RPC request {other}"),
            };
            json!({"jsonrpc": "2.0", "id": call["id"], "result": result})
        };
        if let Some(batch) = body.as_array() {
            return Some(json!(batch.iter().map(rpc).collect::<Vec<_>>()));
        }
        if let Some(operation) = body["operationName"].as_str() {
            let variables = &body["variables"];
            let native = |kind: &str| kind.contains("::sui::SUI");
            return Some(json!({"data": match operation {
                "Chain" => graphql::chain(Chain::Sui),
                "CoinMetadata" => graphql::metadata(live.decimals),
                "Epoch" => graphql::epoch(10, 1000),
                "Simulate" => {
                    graphql::simulated(live.sui_costs.is_some(), live.sui_costs.unwrap_or_default())
                }
                "Balance" => {
                    let held = if native(variables["coinType"].as_str().unwrap()) {
                        live.native
                    } else {
                        live.token
                    };
                    graphql::balance(held, 0)
                }
                "Objects" => {
                    let kind = variables["type"].as_str().unwrap();
                    let coin_type = kind
                        .strip_prefix("0x2::coin::Coin<")
                        .and_then(|kind| kind.strip_suffix('>'))
                        .unwrap();
                    let (byte, version, balance) = if native(kind) {
                        ("33", 7, live.native)
                    } else {
                        ("44", live.version, live.token)
                    };
                    graphql::objects(variables["owner"].as_str().unwrap(), vec![graphql::coin(
                        &format!("0x{}", byte.repeat(32)),
                        version,
                        coin_type,
                        u64::try_from(balance).unwrap(),
                    )])
                }
                other => panic!("unexpected Sui operation {other}"),
            }}));
        }
        // TON Center v2 names its get-method `method` too; JSON-RPC is posted
        // to the root.
        if url.path() == "/" && body.get("method").is_some() {
            return Some(rpc(body));
        }
        let query = |key: &str| {
            url.query_pairs()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.into_owned())
        };
        Some(match url.path() {
            "/" => json!({"chain_id": 1, "ledger_version": "1"}),
            "/estimate_gas_price" => json!({"gas_estimate": 100}),
            path if path.starts_with("/accounts/") => {
                json!({"sequence_number": live.seqno.to_string()})
            }
            "/view" if body["function"].as_str().unwrap().ends_with("::decimals") => {
                json!([live.decimals])
            }
            "/view" if body["type_arguments"] == json!(["0x1::aptos_coin::AptosCoin"]) => {
                json!([live.native.to_string()])
            }
            "/view" => json!([live.token.to_string()]),
            "/transactions/simulate" => json!([{"success": true,
                "vm_status": "Executed successfully", "gas_used": "107"}]),
            "/getAddressBalance" => json!({"ok": true, "result": live.native.to_string()}),
            "/getMasterchainInfo" => {
                let (root, file) = Chain::Ton.ton_zero_state().unwrap();
                json!({"ok": true, "result": {"init": {"workchain": -1, "seqno": 0,
                    "root_hash": root, "file_hash": file}}})
            }
            "/getAddressInformation" => json!({"ok": true, "result": {"state": "active"}}),
            "/runGetMethod" => ton_get_method(&mut live, &contract, body),
            "/getTransactions" => json!({"ok": true, "result": []}),
            "/v3/masterchainInfo" => json!({"first": {"workchain": -1,
                "shard": "8000000000000000", "seqno": 1, "global_id": -239,
                "root_hash": "8GYhhrigd8CwZGrRT59iulLDcgiTYuvOAzFJxugc0Ts=",
                "file_hash": "V+XzykEwun4yePZhAEPZk77RbMfMOgS/S4GiJkSKY6s="}}),
            "/v3/jetton/transfers" => json!({"jetton_transfers": []}),
            "/v3/jetton/masters" => json!({"jetton_masters":
                [{"jetton_content": {"decimals": live.decimals.to_string()}}]}),
            // The list ends at a page with nothing on it.
            "/v3/jetton/wallets" if query("offset").is_some_and(|offset| offset != "0") => {
                json!({"jetton_wallets": [], "metadata": {}})
            }
            "/v3/jetton/wallets" => {
                json!({"jetton_wallets": [{"address": format!("0:{}", "66".repeat(32)),
                    "owner": query("owner_address").unwrap(), "jetton": contract,
                    "balance": live.token.to_string()}],
                    "metadata": {contract.as_str(): {"token_info": [{"type": "jetton_masters",
                        "extra": {"decimals": live.decimals.to_string()}}]}}})
            }
            other => panic!("unexpected request {other}"),
        })
    })
    .await
}

async fn token_wallet(
    chain: Chain,
    contract: &str,
) -> (Wallet, wiremock::MockServer, Arc<Mutex<Live>>) {
    let live = Arc::new(Mutex::new(Live::default()));
    let server = nodes(contract.into(), live.clone()).await;
    let wallet = Wallet::import(chain, &server.uri(), Secret::Key(KEY)).await;
    if chain == Chain::Ton {
        wallet
            .add_endpoint("toncenter-v3", &format!("{}/v3", server.uri()))
            .await;
    }
    (wallet, server, live)
}

fn destination(chain: Chain) -> String {
    match chain {
        Chain::Ton => format!("0:{}", "22".repeat(32)),
        chain if chain.is_evm() => format!("0x{}", "22".repeat(20)),
        _ => format!("0x{}", "22".repeat(32)),
    }
}

fn send(wallet: &Wallet, contract: &str) -> crate::send::SendExecutionRequest {
    wallet.token_request(&destination(wallet.chain), AMOUNT, contract, 6)
}

type Change = fn(&mut Live);

/// Under each change the build is refused with its words and stores
/// nothing.
async fn refused_at_build(
    wallet: &Wallet,
    contract: &str,
    live: &Mutex<Live>,
    cases: &[(Change, &str)],
) {
    for (change, words) in cases {
        *live.lock().unwrap() = Live::default();
        change(&mut live.lock().unwrap());
        let error = refusal(wallet.build(send(wallet, contract)).await);
        assert!(error.contains(words), "{:?} {words}: {error}", wallet.chain);
        assert!(wallet.built_nothing().await, "{words}");
    }
    *live.lock().unwrap() = Live::default();
}

/// Under each change signing is refused with its words and leaves the
/// reviewed transaction unsigned; with none, it signs.
async fn refused_at_signing(
    wallet: &Wallet,
    built: &SendArtifact,
    live: &Mutex<Live>,
    cases: &[(Change, &str)],
) {
    for (change, words) in cases {
        *live.lock().unwrap() = Live::default();
        change(&mut live.lock().unwrap());
        let error = refusal(wallet.sign(built).await);
        assert!(error.contains(words), "{:?} {words}: {error}", wallet.chain);
        assert_eq!(wallet.stored(built).await.stage, SendStage::Prepared);
    }
    *live.lock().unwrap() = Live::default();
    assert_eq!(wallet.sign(built).await.unwrap().stage, SendStage::Signed);
}

async fn prepared(wallet: &Wallet, built: &SendArtifact) -> Value {
    wallet.service.prepared_json(built).await
}

/// A Sui token send spends the token's coin object and pays gas from a SUI
/// one; either object changing since the review is a different transaction.
#[tokio::test]
async fn a_sui_token_send_signs_only_the_coin_objects_it_was_reviewed_with() {
    let contract = format!("0x{}::coins::USD", "44".repeat(32));
    let (wallet, _server, live) = token_wallet(Chain::Sui, &contract).await;
    refused_at_build(
        &wallet,
        &contract,
        &live,
        &[(|l| l.decimals = 7, "Token decimals changed")],
    )
    .await;
    let built = wallet.build(send(&wallet, &contract)).await.unwrap();
    assert_eq!(
        prepared(&wallet, &built).await["Sui"]["objects"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    refused_at_signing(
        &wallet,
        &built,
        &live,
        &[
            (|l| l.version += 1, "Sui objects or gas changed"),
            (|l| l.native = 0, "Insufficient 0x2::sui::SUI balance"),
            (|l| l.token = 0, "::coins::USD balance"),
        ],
    )
    .await;
}

/// A Sui send's fee is what a simulation says it is charged, computation and
/// storage less the rebate, and beside it stands the gas budget it signs,
/// which the SUI it can send leaves out. One the simulation refuses, or
/// prices above that budget, is neither built nor signed.
#[tokio::test]
async fn a_sui_send_states_its_simulated_charge_beside_the_budget_it_signs() {
    use crate::send::preview_types::SendFeeTerms;
    use crate::send::stages::FeeBound;
    const CHARGE: &str = "0.00199788";
    const BUDGET: &str = "0.01";
    let contract = format!("0x{}::coins::USD", "44".repeat(32));
    let (wallet, _server, live) = token_wallet(Chain::Sui, &contract).await;
    let token = wallet
        .hold_token("Sui Coin", &contract, 6, "223.456789")
        .await;
    let mut state = wallet.service.stored_wallet(&wallet.id).await.unwrap();
    let mut coin = Chain::Sui.native_holding_template();
    coin.amount = "10".into();
    let native = coin.deployment_id();
    state.holdings.push(coin);
    wallet.service.upsert_wallet(state).await.unwrap();
    for (holding, amount, maximum) in [(native, "9.99", "9.99"), (token, AMOUNT, "223.456789")] {
        let quoted = wallet
            .service
            .preview_owned_send(
                wallet.id.clone(),
                holding,
                amount.into(),
                String::new(),
                None,
                None,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(quoted.preview.estimated_network_fee, CHARGE);
        assert_eq!(
            quoted.preview.terms,
            SendFeeTerms::Budget {
                maximum_fee: BUDGET.into()
            }
        );
        assert_eq!(quoted.preview.max_sendable, maximum);
        assert!(quoted.amount_refusal.is_none(), "{amount}");
    }
    let over = "Sui charges more than the transaction's gas budget";
    refused_at_build(
        &wallet,
        &contract,
        &live,
        &[
            (|l| l.sui_costs = None, "Sui simulation refused"),
            (|l| l.sui_costs = Some([10_000_000, 1, 0]), over),
        ],
    )
    .await;
    let built = wallet.build(send(&wallet, &contract)).await.unwrap();
    let fee = built.review.network_fee.as_ref().unwrap();
    assert_eq!(fee.amount, CHARGE);
    assert_eq!(fee.bound, FeeBound::Estimate);
    assert_eq!(fee.ceiling.as_deref(), Some(BUDGET));
    refused_at_signing(
        &wallet,
        &built,
        &live,
        &[(|l| l.sui_costs = None, "Sui simulation refused")],
    )
    .await;
}

/// An Aptos legacy coin moves through `coin::transfer`, a fungible asset
/// through its primary store; the account's sequence, its APT for gas and
/// the token are each read again before signing.
#[tokio::test]
async fn an_aptos_token_send_calls_its_standards_transfer_and_rechecks_the_account() {
    for (contract, function) in [
        (
            format!("0x{}::coins::USD", "44".repeat(32)),
            "0x1::coin::transfer",
        ),
        (
            format!("0x{}", "44".repeat(32)),
            "0x1::primary_fungible_store::transfer",
        ),
    ] {
        let (wallet, _server, live) = token_wallet(Chain::Aptos, &contract).await;
        refused_at_build(
            &wallet,
            &contract,
            &live,
            &[(|l| l.decimals = 7, "Token decimals changed")],
        )
        .await;
        let built = wallet.build(send(&wallet, &contract)).await.unwrap();
        let message: Vec<u8> =
            serde_json::from_value(prepared(&wallet, &built).await["Aptos"]["message"].clone())
                .unwrap();
        let call = crate::send::aptos::decode(&message[32..]);
        assert_eq!(call.function, function);
        assert_eq!(
            call.arguments.last().unwrap(),
            &123_456_789u64.to_le_bytes()
        );
        refused_at_signing(
            &wallet,
            &built,
            &live,
            &[
                (|l| l.seqno += 1, "Aptos sequence or expiration is stale"),
                (
                    |l| l.native = 0,
                    "Insufficient APT for the reviewed gas budget",
                ),
                (|l| l.token = 0, "Insufficient Aptos token balance"),
            ],
        )
        .await;
    }
}

/// A jetton moves from the sender's jetton wallet: the one the reviewed
/// token's master computes for the sender (TEP-74 `get_wallet_address`),
/// whose own `get_wallet_data` names that sender and master and holds the
/// amount. The indexer, which names another wallet, is not asked. Its
/// preview quotes the network fee and the 0.1 TON attached to that wallet.
#[tokio::test]
async fn a_jetton_send_moves_from_the_wallet_its_master_names() {
    let contract = format!("0:{}", "44".repeat(32));
    let (wallet, server, live) = token_wallet(Chain::Ton, &contract).await;
    let holding = wallet
        .hold_token("TEP-74", &contract, 6, "223.456789")
        .await;
    let preview = wallet
        .service
        .preview_owned_send(
            wallet.id.clone(),
            holding,
            AMOUNT.into(),
            String::new(),
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(preview.preview.estimated_network_fee, "0.107");
    assert_eq!(preview.preview.max_sendable, "223.456789");
    // The holdings are the indexer's; building and signing never ask it.
    let indexed = || async {
        paths(&server)
            .await
            .iter()
            .filter(|path| *path == "/v3/jetton/wallets")
            .count()
    };
    let listed = indexed().await;
    let mismatch = "Jetton source wallet owner or master mismatch";
    let failed = "get_wallet_address failed with exit code -13";
    refused_at_build(
        &wallet,
        &contract,
        &live,
        &[
            (|l| l.decimals = 7, "Token decimals changed"),
            (|l| l.wrong_owner = true, mismatch),
            (|l| l.wrong_jetton = true, mismatch),
            (|l| l.token = 0, "Insufficient jetton balance"),
            (|l| l.exit_code = -13, failed),
        ],
    )
    .await;
    let built = wallet.build(send(&wallet, &contract)).await.unwrap();
    let plan = &prepared(&wallet, &built).await["Ton"]["jetton"];
    assert_eq!(plan["master"], contract);
    assert_eq!(plan["source_wallet"], format!("0:{}", "33".repeat(32)));
    refused_at_signing(
        &wallet,
        &built,
        &live,
        &[
            (|l| l.seqno += 1, "TON sequence or expiration changed"),
            (
                |l| l.native = 0,
                "Insufficient TON for the reviewed transfer and network fee",
            ),
            (|l| l.token = 0, "Insufficient jetton balance"),
            (|l| l.wrong_owner = true, mismatch),
            (|l| l.wrong_jetton = true, mismatch),
            (
                |l| l.master_names = 0x77,
                "Jetton source wallet changed; review again",
            ),
            (|l| l.exit_code = -13, failed),
        ],
    )
    .await;
    assert_eq!(indexed().await, listed, "the indexer's row is not read");
}

/// A jetton send is built at no more than its quote said, the network's fee
/// and the 0.1 TON attached: where the master now names a jetton wallet in
/// the masterchain, which a message costs more to reach, it is refused.
#[tokio::test]
async fn a_jetton_send_dearer_than_its_quote_is_refused() {
    let contract = format!("0:{}", "44".repeat(32));
    let (wallet, _server, live) = token_wallet(Chain::Ton, &contract).await;
    let holding = wallet
        .hold_token("TEP-74", &contract, 6, "223.456789")
        .await;
    wallet.service.hold_coin(&wallet.id, "10").await;
    let request = wallet
        .service
        .quoted_request(&wallet.id, &holding, AMOUNT, &destination(Chain::Ton))
        .await
        .unwrap();
    assert_eq!(request.fee_amount.as_deref(), Some("0.107"));
    live.lock().unwrap().in_masterchain = true;
    let refused = refusal(wallet.build(request.clone()).await);
    assert!(refused.contains("Network fee changed"), "{refused}");
    assert!(wallet.built_nothing().await);
    live.lock().unwrap().in_masterchain = false;
    let built = wallet.build(request).await.unwrap();
    assert_eq!(built.review.network_fee.unwrap().amount, "0.107");
}

/// A payment to a masterchain account is forwarded at the masterchain's
/// prices, 0.01 TON for a message and more for a comment, so its quote, its
/// maximum and the TON it needs all count them, and a build reviewed at the
/// basechain's fee is refused.
#[tokio::test]
async fn a_ton_payment_into_the_masterchain_is_quoted_at_its_prices() {
    let (wallet, _server, live) = token_wallet(Chain::Ton, &format!("0:{}", "44".repeat(32))).await;
    let holding = wallet.service.hold_coin(&wallet.id, "10").await;
    let masterchain = format!("-1:{}", "22".repeat(32));
    let comment = PaymentMemo {
        kind: PaymentMemoKind::Comment,
        value: "hello".into(),
    };
    for (to, memo, fee, most) in [
        (destination(Chain::Ton), None, "0.007", "9.993"),
        (
            destination(Chain::Ton),
            Some(comment.clone()),
            "0.007",
            "9.993",
        ),
        (masterchain.clone(), None, "0.017", "9.983"),
        // A cell and its 9 bytes: 1,000,000 and 72 × 10,000 nanotons.
        (masterchain.clone(), Some(comment), "0.01872", "9.98128"),
    ] {
        let quote = wallet
            .service
            .quote_owned_send(crate::service::send_review::SendReviewInput {
                wallet_id: wallet.id.clone(),
                holding_key: holding.clone(),
                amount: "1".into(),
                destination: to.clone(),
                overrides: None,
                memo,
                expires_at: None,
                references: Vec::new(),
                options: None,
            })
            .await
            .unwrap();
        let preview = quote.preview.unwrap();
        assert_eq!(
            (
                preview.estimated_network_fee.as_str(),
                preview.max_sendable.as_str()
            ),
            (fee, most),
            "{to}"
        );
        let built = wallet.build(quote.request).await.unwrap();
        assert_eq!(built.review.network_fee.unwrap().amount, fee, "{to}");
    }
    let built = wallet.service.list_sends().await.unwrap().len();
    let mut request = wallet.request(&masterchain, "1");
    request.fee_amount = Some("0.007".into());
    let refused = refusal(wallet.build(request.clone()).await);
    assert!(refused.contains("Network fee changed"), "{refused}");
    request.fee_amount = None;
    live.lock().unwrap().native = 1_016_999_999;
    let refused = refusal(wallet.build(request).await);
    assert!(refused.contains("Insufficient TON"), "{refused}");
    assert_eq!(wallet.service.list_sends().await.unwrap().len(), built);
}

/// An ERC-20 send reads the contract's precision, and is signed only at the
/// reviewed nonce while the account holds the token and the gas for it.
#[tokio::test]
async fn an_erc20_send_is_signed_only_while_the_reviewed_nonce_and_funds_hold() {
    let contract = format!("0x{}", "44".repeat(20));
    let (wallet, _server, live) = token_wallet(Chain::EthereumClassic, &contract).await;
    refused_at_build(
        &wallet,
        &contract,
        &live,
        &[(|l| l.decimals = 7, "Token decimals do not match")],
    )
    .await;
    let built = wallet.build(send(&wallet, &contract)).await.unwrap();
    refused_at_signing(
        &wallet,
        &built,
        &live,
        &[
            (|l| l.seqno += 1, "Prepared nonce or network is stale"),
            (|l| l.native = 0, "Insufficient funds"),
            (|l| l.token = 0, "Insufficient funds"),
        ],
    )
    .await;
}

/// Nothing comes back from the zero address or from a token's own contract:
/// an EVM send to either is refused before any node is read, and nothing is
/// built.
#[tokio::test]
async fn an_evm_send_to_the_zero_address_or_the_tokens_contract_is_refused() {
    let contract = format!("0x{}", "44".repeat(20));
    let (wallet, server, _live) = token_wallet(Chain::EthereumClassic, &contract).await;
    let before = server.received_requests().await.unwrap().len();
    let zero = format!("0x{}", "00".repeat(20));
    for request in [
        wallet.request(&zero, "1"),
        crate::send::SendExecutionRequest {
            to_address: zero.clone(),
            ..send(&wallet, &contract)
        },
    ] {
        let error = refusal(wallet.build(request).await);
        assert!(error.contains("belongs to no one"), "{error}");
    }
    let error = refusal(
        wallet
            .build(crate::send::SendExecutionRequest {
                to_address: contract.to_uppercase().replacen("0X", "0x", 1),
                ..send(&wallet, &contract)
            })
            .await,
    );
    assert!(error.contains("token's own address"), "{error}");
    assert_eq!(server.received_requests().await.unwrap().len(), before);
    assert!(wallet.built_nothing().await);
}

/// What the Solana node holds for a Token-2022 payment: the mint's transfer
/// fee, whether the recipient has its token account, the network's rent per
/// byte and the sender's lamports.
struct Token2022 {
    basis_points: u64,
    recipient_account: bool,
    rent_per_byte: u64,
    /// Whether the node answers no rent for a token account's size.
    token_rent_unread: bool,
    /// An extension the mint has beside its transfer fee, as the node
    /// parses it.
    extension: Option<Value>,
    sol: u64,
}

impl Default for Token2022 {
    fn default() -> Self {
        Self {
            basis_points: 50,
            recipient_account: false,
            rent_per_byte: 6_960,
            token_rent_unread: false,
            extension: None,
            sol: 1_000_000_000,
        }
    }
}

fn token_2022_fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/solana-token-2022.json"
    ))
    .unwrap()
}

/// The fixture's owner, holding its Token-2022 mint with a transfer fee, on
/// a node that answers as `live` says; and that owner's one-token payment
/// to the fixture's recipient.
async fn token_2022_payment(
    live: Arc<Mutex<Token2022>>,
) -> (
    Wallet,
    wiremock::MockServer,
    crate::send::SendExecutionRequest,
) {
    let t22 = token_2022_fixture();
    let program = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
    let fixture = t22.clone();
    let server = node(move |_, body| {
        let live = live.lock().unwrap();
        let params = &body["params"];
        let text = |key: &str| fixture[key].as_str().unwrap().to_string();
        let account = |holder: &str, amount: &str| {
            json!({"owner": program, "data": {"parsed": {"type": "account", "info": {
                "mint": fixture["mint"], "owner": fixture[holder], "state": "initialized",
                "extensions": [], "tokenAmount": {"amount": amount, "decimals": 6}}}}})
        };
        let result = match body["method"].as_str().unwrap() {
            "getGenesisHash" => json!(Chain::Solana.solana_genesis_hash().unwrap()),
            "getAccountInfo" => {
                let address = params[0].as_str().unwrap();
                let raw = params[1]["encoding"] == "base64";
                let rate = json!({"epoch": 0, "transferFeeBasisPoints": live.basis_points,
                    "maximumFee": 1_000_000_000_000u64});
                let value = if address == text("mint") && !raw {
                    let mut extensions = vec![json!({
                        "extension": "transferFeeConfig", "state": {"withheldAmount": 0,
                        "olderTransferFee": rate, "newerTransferFee": rate}})];
                    extensions.extend(live.extension.clone());
                    json!({"owner": program, "data": {"parsed": {"type": "mint", "info": {
                        "isInitialized": true, "decimals": 6, "extensions": extensions}}}})
                } else if address == text("source") && raw {
                    json!({"owner": program, "data": [fixture["source_data"], "base64"]})
                } else if address == text("source") {
                    account("owner", "5000000")
                } else if address == text("destination") && !raw && live.recipient_account {
                    account("recipient", "0")
                } else {
                    Value::Null
                };
                json!({"context": {"slot": 1}, "value": value})
            }
            // The owner's account of the token, under its program, which a
            // quote reads the balance from; a recipient holds none.
            "getTokenAccountsByOwner" => {
                let filter = &params[1];
                let value = if params[0] == fixture["owner"]
                    && (filter["mint"] == fixture["mint"] || filter["programId"] == program)
                {
                    json!([{"pubkey": fixture["source"], "account": account("owner", "5000000")}])
                } else {
                    json!([])
                };
                json!({"context": {"slot": 1}, "value": value})
            }
            "getSignaturesForAddress" => json!([]),
            "getBalance" => json!({"context": {"slot": 1}, "value": live.sol}),
            "getMinimumBalanceForRentExemption" => match params[0].as_u64().unwrap() {
                size if size > 0 && live.token_rent_unread => Value::Null,
                size => json!((size + 128) * live.rent_per_byte),
            },
            "getEpochInfo" => json!({"epoch": 700, "slotIndex": 1_000, "slotsInEpoch": 432_000,
                "absoluteSlot": 1}),
            "getLatestBlockhash" => {
                json!({"context": {"slot": 1}, "value": {"blockhash": bs58::encode([5u8; 32]).into_string(),
                "lastValidBlockHeight": 100}})
            }
            "simulateTransaction" => json!({"value": {"err": null, "logs": []}}),
            "isBlockhashValid" => json!({"value": true}),
            other => panic!("unexpected Solana request {other}"),
        };
        Some(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
    })
    .await;
    let wallet = Wallet::import(Chain::Solana, &server.uri(), Secret::Key(KEY)).await;
    assert_eq!(wallet.address, t22["owner"].as_str().unwrap());
    let request = wallet.token_request(
        t22["recipient"].as_str().unwrap(),
        "1",
        t22["mint"].as_str().unwrap(),
        6,
    );
    (wallet, server, request)
}

/// A Token-2022 mint's transfer fee is part of the reviewed transfer: raised
/// before signing, what the recipient receives is no longer what was
/// reviewed.
#[tokio::test]
async fn a_token_2022_fee_raised_after_review_refuses_signing() {
    let live = Arc::new(Mutex::new(Token2022::default()));
    let (wallet, _server, request) = token_2022_payment(live.clone()).await;
    let built = wallet.build(request).await.unwrap();
    let terms = built.review.transfer_terms.clone().unwrap();
    assert_eq!(
        (
            terms.debited.as_str(),
            terms.received.as_str(),
            terms.fee.as_str()
        ),
        ("1", "0.995", "0.005")
    );
    live.lock().unwrap().basis_points = 100;
    let error = refusal(wallet.sign(&built).await);
    assert!(
        error.contains("transfer fee or hook accounts changed"),
        "{error}"
    );
    assert_eq!(wallet.stored(&built).await.stage, SendStage::Prepared);
    live.lock().unwrap().basis_points = 50;
    assert_eq!(wallet.sign(&built).await.unwrap().stage, SendStage::Signed);
}

/// A first payment opens the recipient's token account, 182 bytes for a
/// mint with a transfer fee: the review says the SOL that goes with the
/// token, a sender without the fee and that SOL is refused, and the review
/// is signed only while the recipient still has no account and the rent is
/// still what it said.
#[tokio::test]
async fn a_first_token_2022_payment_states_the_rent_it_deposits() {
    let live = Arc::new(Mutex::new(Token2022::default()));
    let (wallet, _server, request) = token_2022_payment(live.clone()).await;
    let rent = (182 + 128) * 6_960;
    live.lock().unwrap().sol = 5_000 + rent - 1;
    let error = refusal(wallet.build(request.clone()).await);
    assert!(
        error.contains("network fee and the 0.0021576 SOL"),
        "{error}"
    );
    assert!(wallet.built_nothing().await);
    *live.lock().unwrap() = Token2022::default();
    let built = wallet.build(request).await.unwrap();
    let carried = built
        .review
        .transfer_terms
        .as_ref()
        .unwrap()
        .carried_native
        .clone();
    assert_eq!(carried.as_deref(), Some("0.0021576"));
    assert!(
        built
            .review
            .warnings
            .contains(&crate::send::stages::ReviewWarning::CarriesNative {
                amount: "0.0021576".into()
            })
    );
    let changes: [(fn(&mut Token2022), &str); 3] = [
        (
            |live| live.recipient_account = true,
            "token account or its rent changed",
        ),
        (
            |live| live.rent_per_byte = 2_575,
            "token account or its rent changed",
        ),
        (
            |live| live.sol = 5_000 + (182 + 128) * 6_960 - 1,
            "opens the recipient's token account",
        ),
    ];
    for (change, words) in changes {
        *live.lock().unwrap() = Token2022::default();
        change(&mut live.lock().unwrap());
        let error = refusal(wallet.sign(&built).await);
        assert!(error.contains(words), "{words}: {error}");
        assert_eq!(wallet.stored(&built).await.stage, SendStage::Prepared);
    }
    *live.lock().unwrap() = Token2022::default();
    assert_eq!(wallet.sign(&built).await.unwrap().stage, SendStage::Signed);
}

/// The composer's quote of a payment to a recipient with no account for the
/// token states the rent that opens one with the fee, so the SOL it checks
/// covers both; to one with an account, or with none named, the fee alone.
#[tokio::test]
async fn a_quote_to_a_recipient_without_a_token_account_states_its_rent() {
    let live = Arc::new(Mutex::new(Token2022::default()));
    let (wallet, _server, request) = token_2022_payment(live.clone()).await;
    let mint = request.contract_address.clone().unwrap();
    let holding = wallet.hold_token("SPL", &mint, 6, "5").await;
    let quote = |destination: &str| {
        let service = wallet.service.clone();
        let (id, holding) = (wallet.id.clone(), holding.clone());
        let destination = destination.to_string();
        async move {
            let preview = service
                .preview_owned_send(id, holding, "1".into(), destination, None, None, None)
                .await
                .unwrap()
                .unwrap()
                .preview;
            (
                preview.estimated_network_fee,
                preview.fee_basis.map(|basis| basis.template),
            )
        }
    };
    // 5,000 lamports and the rent of 182 bytes, (182 + 128) × 6,960.
    assert_eq!(
        quote(&request.to_address).await,
        (
            "0.0021626".to_string(),
            Some("Network fee and the rent that opens the recipient's token account".into())
        )
    );
    assert_eq!(quote("").await, ("0.000005".to_string(), None));
    live.lock().unwrap().recipient_account = true;
    assert_eq!(
        quote(&request.to_address).await,
        ("0.000005".to_string(), None)
    );
}

/// A token payment is built at no more than its quote said, the fee and the
/// rent of the account it opens: a dearer rent, or an account the quote
/// found and the build does not, is refused; at the quoted rent or a lower
/// one it is built, its review stating the fee, and the rent with the
/// transfer's terms. A quote that cannot read the rent fails.
#[tokio::test]
async fn a_token_payment_dearer_than_its_quote_is_refused() {
    let live = Arc::new(Mutex::new(Token2022::default()));
    let (wallet, _server, request) = token_2022_payment(live.clone()).await;
    let mint = request.contract_address.clone().unwrap();
    let holding = wallet.hold_token("SPL", &mint, 6, "5").await;
    wallet.service.hold_coin(&wallet.id, "1").await;
    let quote = || {
        wallet
            .service
            .quoted_request(&wallet.id, &holding, "1", &request.to_address)
    };
    let change = |change: fn(&mut Token2022)| {
        *live.lock().unwrap() = Token2022::default();
        change(&mut live.lock().unwrap());
    };

    change(|live| live.token_rent_unread = true);
    assert!(quote().await.is_err());

    // The rent of 182 bytes, (182 + 128) × 6,960 lamports, and the fee.
    change(|_| {});
    let opening = quote().await.unwrap();
    assert_eq!(opening.fee_amount.as_deref(), Some("0.0021626"));
    change(|live| live.recipient_account = true);
    let holding_already = quote().await.unwrap();
    assert_eq!(holding_already.fee_amount.as_deref(), Some("0.000005"));

    change(|live| live.rent_per_byte = 6_961);
    let refused = refusal(wallet.build(opening.clone()).await);
    assert!(refused.contains("Network fee changed"), "{refused}");
    change(|_| {});
    let refused = refusal(wallet.build(holding_already).await);
    assert!(refused.contains("Network fee changed"), "{refused}");
    assert!(wallet.built_nothing().await);

    for (rent_per_byte, carried) in [(6_960, "0.0021576"), (2_575, "0.00079825")] {
        live.lock().unwrap().rent_per_byte = rent_per_byte;
        let review = wallet.build(opening.clone()).await.unwrap().review;
        assert_eq!(review.network_fee.unwrap().amount, "0.000005");
        assert_eq!(
            review.transfer_terms.unwrap().carried_native.as_deref(),
            Some(carried)
        );
    }

    // So does the review made with the quote, whose own figure is the two
    // together.
    change(|_| {});
    let built = wallet
        .service
        .build_owned_send(crate::service::send_review::SendReviewInput {
            wallet_id: wallet.id.clone(),
            holding_key: holding.clone(),
            amount: "1".into(),
            destination: request.to_address.clone(),
            overrides: None,
            memo: None,
            expires_at: None,
            references: Vec::new(),
            options: None,
        })
        .await
        .unwrap();
    assert_eq!(built.review.network_fee.unwrap().amount, "0.000005");
}

/// A token whose mint a send refuses keeps its balance, and its quote, with
/// or without an amount or a recipient, says why before it states an amount
/// that can be sent.
#[tokio::test]
async fn a_token_its_mint_keeps_from_sending_is_held_and_its_quote_says_why() {
    let live = Arc::new(Mutex::new(Token2022::default()));
    let (wallet, _server, request) = token_2022_payment(live.clone()).await;
    let mint = request.contract_address.clone().unwrap();
    let holding = wallet.hold_token("SPL", &mint, 6, "5").await;
    let quote = |amount: &str, to: &str| {
        wallet.service.preview_owned_send(
            wallet.id.clone(),
            holding.clone(),
            amount.into(),
            to.into(),
            None,
            None,
            None,
        )
    };
    let paused = |paused: bool| json!({"extension": "pausableConfig", "state": {"authority": null, "paused": paused}});
    for (extension, words) in [
        (paused(true), "The token's issuer has paused its transfers"),
        (
            json!({"extension": "scaledUiAmountConfig", "state": {"multiplier": "2"}}),
            "displayed amount is scaled",
        ),
        (
            json!({"extension": "interestBearingConfig", "state": {"currentRate": 500}}),
            "displayed amount is scaled",
        ),
        (
            json!({"extension": "somethingNew", "state": {}}),
            "somethingNew",
        ),
    ] {
        live.lock().unwrap().extension = Some(extension);
        for (amount, to) in [("", ""), ("1", request.to_address.as_str())] {
            let refused = quote(amount, to).await.unwrap_err().to_string();
            assert!(refused.contains(words), "{words}: {refused}");
        }
        let held = wallet
            .service
            .discover_token_balances(Chain::Solana, wallet.address.clone())
            .await
            .unwrap();
        assert_eq!(held[0].balance_display, "5", "{words}");
    }
    live.lock().unwrap().extension = Some(paused(false));
    let quoted = quote("", "").await.unwrap().unwrap();
    assert_eq!(quoted.preview.max_sendable, "5");
}

/// A TRC-20 amount is a 256-bit word on the wire, not one `u64`: 100 of a
/// token at 18 places, 10^20 base units, builds with every unit in its
/// transfer call.
#[tokio::test]
async fn a_trc20_amount_past_u64_builds_whole() {
    let contract = "TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t";
    let server = node(|path, body| {
        Some(match path {
            "/wallet/getblockbynum" => {
                json!({"blockID": Chain::Tron.tron_genesis_block_id().unwrap()})
            }
            "/wallet/getnowblock" => json!({
                "blockID": format!("0000000000000007{}", "33".repeat(24)),
                "block_header": {"raw_data": {"number": 7}}}),
            "/wallet/getaccount" => {
                json!({"address": body["address"], "balance": 10_000_000_000u64})
            }
            // Free bandwidth and no energy, at mainnet's prices.
            "/wallet/getaccountresource" => json!({"freeNetLimit": 600}),
            "/wallet/getchainparameters" => json!({"chainParameter": [
                {"key": "getTransactionFee", "value": 1_000},
                {"key": "getEnergyFee", "value": 100},
                {"key": "getCreateAccountFee", "value": 100_000},
                {"key": "getCreateNewAccountBandwidthRate", "value": 1},
                {"key": "getCreateNewAccountFeeInSystemContract", "value": 1_000_000}]}),
            "/wallet/getnextmaintenancetime" => json!({"num": u64::MAX}),
            "/wallet/triggerconstantcontract"
                if body["function_selector"] == "transfer(address,uint256)" =>
            {
                json!({"result": {"result": true}, "constant_result": [format!("{:064x}", 1)],
                    "energy_used": 64_285, "transaction": {"ret": [{}]}})
            }
            "/wallet/triggerconstantcontract" => {
                let result = if body["function_selector"] == "decimals()" {
                    format!("{:064x}", 18)
                } else {
                    format!("{:064x}{:064x}{:0<64}", 32, 4, hex::encode("TEST"))
                };
                json!({"result": {"result": true}, "constant_result": [result]})
            }
            _ => return None,
        })
    })
    .await;
    let wallet = Wallet::import(Chain::Tron, &server.uri(), Secret::Key(KEY)).await;
    let amount = 10u128.pow(20);
    assert!(amount > u128::from(u64::MAX));
    let built = wallet
        .build(wallet.token_request("THHsfg2eNiv6MSXC4y5d4t5wkvRVADRKiF", "100", contract, 18))
        .await
        .unwrap();
    let raw: Vec<u8> =
        serde_json::from_value(prepared(&wallet, &built).await["Tron"]["raw"].clone()).unwrap();
    let crate::send::tron_multisig::TronPayment::Trc20 { amount: built, .. } =
        crate::send::tron_multisig::decode(&raw).unwrap().payment
    else {
        panic!("a TRC-20 transfer")
    };
    assert_eq!(built, amount);
}

const REQUIRE_DEST_TAG: u32 = 0x0002_0000;

fn vectors() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/payment-memos.json")).unwrap()
}

/// An XRPL node holding the sender and a destination whose flags are
/// `flags`.
async fn xrpl(destination: String, flags: Arc<Mutex<u32>>) -> wiremock::MockServer {
    node(move |_, body| {
        let account = body["params"][0]["account"].as_str().unwrap_or_default();
        let result = match body["method"].as_str().unwrap() {
            "server_info" => json!({"info": {"network_id": 0}}),
            "fee" => json!({"drops": {"open_ledger_fee": "12"}}),
            "server_state" => json!({"state": {"validated_ledger":
                {"seq": 93_000_300, "reserve_base": 1_000_000, "reserve_inc": 200_000}}}),
            "account_info" if account == destination => json!({"account_data":
                {"Balance": "50000000", "Sequence": 5, "OwnerCount": 0, "Flags": *flags.lock().unwrap()}}),
            "account_info" => json!({"account_data":
                {"Balance": "25000000", "Sequence": 7, "OwnerCount": 0, "Flags": 0}}),
            "account_objects" => json!({"account_objects": []}),
            other => panic!("unexpected XRPL request {other}"),
        };
        Some(json!({"result": result}))
    })
    .await
}

/// A Horizon on the test network holding the sender and a destination that
/// asks for a memo while `required` holds.
async fn horizon(destination: String, required: Arc<Mutex<bool>>) -> wiremock::MockServer {
    node(move |path, _| {
        let account = |sequence: &str, data: Value| {
            json!({"balances": [{"balance": "5.0000000", "asset_type": "native"}],
                "sequence": sequence, "subentry_count": 0, "num_sponsoring": 0,
                "num_sponsored": 0, "flags": {"auth_immutable": false}, "data": data})
        };
        Some(match path {
            "/" => json!({"network_passphrase": "Test SDF Network ; September 2015"}),
            "/ledgers" => json!({"_embedded": {"records":
                [{"sequence": 1_000, "base_reserve_in_stroops": 5_000_000}]}}),
            "/fee_stats" => json!({"fee_charged": {"mode": "100"}}),
            path if path == format!("/accounts/{destination}") => account(
                "1",
                if *required.lock().unwrap() {
                    json!({"config.memo_required": "MQ=="})
                } else {
                    json!({})
                },
            ),
            path if path.starts_with("/accounts/") => account("123456789100", json!({})),
            other => panic!("unexpected Horizon request {other}"),
        })
    })
    .await
}

async fn xrp_wallet(flags: u32) -> (Wallet, wiremock::MockServer, Arc<Mutex<u32>>, String) {
    let vectors = vectors();
    let destination = vectors["xrpl"]["payments"][0]["transaction"]["Destination"]
        .as_str()
        .unwrap()
        .to_string();
    let flags = Arc::new(Mutex::new(flags));
    let server = xrpl(destination.clone(), flags.clone()).await;
    let wallet = Wallet::import(
        Chain::Xrp,
        &server.uri(),
        Secret::Key(vectors["xrpl"]["key"].as_str().unwrap()),
    )
    .await;
    (wallet, server, flags, destination)
}

async fn stellar_wallet(
    required: bool,
) -> (Wallet, wiremock::MockServer, Arc<Mutex<bool>>, String) {
    let vectors = vectors();
    let destination = vectors["stellar"]["destination"]
        .as_str()
        .unwrap()
        .to_string();
    let required = Arc::new(Mutex::new(required));
    let server = horizon(destination.clone(), required.clone()).await;
    let wallet = Wallet::import(
        Chain::StellarTestnet,
        &server.uri(),
        Secret::Key(vectors["stellar"]["seed"].as_str().unwrap()),
    )
    .await;
    (wallet, server, required, destination)
}

fn memo(kind: PaymentMemoKind, value: &str) -> Option<PaymentMemo> {
    Some(PaymentMemo {
        kind,
        value: value.into(),
    })
}

/// A transaction refused at signing stays as it was reviewed: unsigned.
async fn still_unsigned(wallet: &Wallet, artifact: &crate::send::stages::SendArtifact) {
    let stored = wallet.stored(artifact).await;
    assert_eq!(stored.stage, SendStage::Prepared);
    assert!(stored.signed_payload.is_none());
}

#[tokio::test]
async fn an_xrp_destination_that_requires_a_tag_refuses_an_untagged_payment_having_read_only_that()
{
    let (wallet, server, _, destination) = xrp_wallet(REQUIRE_DEST_TAG).await;
    let error = refusal(wallet.build(wallet.request(&destination, "1")).await);
    assert!(error.contains("requires a destination tag"), "{error}");
    assert_eq!(methods(&server).await, ["account_info"]);
    assert!(wallet.built_nothing().await);
}

#[tokio::test]
async fn an_xrp_destination_that_starts_requiring_a_tag_after_review_refuses_signing() {
    let (wallet, _server, flags, destination) = xrp_wallet(0).await;
    let built = wallet
        .build(wallet.request(&destination, "1"))
        .await
        .unwrap();
    assert_eq!(built.memo, None);
    *flags.lock().unwrap() = REQUIRE_DEST_TAG;
    let error = refusal(wallet.sign(&built).await);
    assert!(error.contains("requires a destination tag"), "{error}");
    still_unsigned(&wallet, &built).await;
}

#[tokio::test]
async fn a_stellar_destination_that_requires_a_memo_refuses_a_bare_payment_having_read_only_that() {
    let (wallet, server, _, destination) = stellar_wallet(true).await;
    let error = refusal(wallet.build(wallet.request(&destination, "1.5")).await);
    assert!(error.contains("requires a memo"), "{error}");
    assert_eq!(paths(&server).await, [format!("/accounts/{destination}")]);
    assert!(wallet.built_nothing().await);
}

#[tokio::test]
async fn a_stellar_destination_that_starts_requiring_a_memo_after_review_refuses_signing() {
    let (wallet, _server, required, destination) = stellar_wallet(false).await;
    let built = wallet
        .build(wallet.request(&destination, "1.5"))
        .await
        .unwrap();
    *required.lock().unwrap() = true;
    let error = refusal(wallet.sign(&built).await);
    assert!(error.contains("requires a memo"), "{error}");
    still_unsigned(&wallet, &built).await;
}

/// The tag or memo is part of what was reviewed: one changed in the store
/// afterwards, request and view alike, is refused on reading and signing.
#[tokio::test]
async fn a_tag_or_memo_changed_after_review_is_refused_as_altered() {
    let (xrp, _xrp_server, _, xrp_destination) = xrp_wallet(REQUIRE_DEST_TAG).await;
    let (stellar, _stellar_server, _, stellar_destination) = stellar_wallet(true).await;
    for (wallet, destination, given, changed) in [
        (
            &xrp,
            &xrp_destination,
            memo(PaymentMemoKind::DestinationTag, "77"),
            "78",
        ),
        (
            &stellar,
            &stellar_destination,
            memo(PaymentMemoKind::MemoText, "deposit"),
            "elsewhere",
        ),
    ] {
        let built = wallet
            .build(crate::send::SendExecutionRequest {
                memo: given.clone(),
                ..wallet.request(destination, "1")
            })
            .await
            .unwrap();
        assert_eq!(built.memo, given);
        wallet.rewrite(&built, |payload| {
            payload["view"]["memo"]["value"] = json!(changed);
            payload["request"]["memo"]["value"] = json!(changed);
        });
        let error = refusal(wallet.service.inspect_send(built.id.clone()).await);
        assert!(error.contains("altered"), "{error}");
        let error = refusal(wallet.sign(&built).await);
        assert!(error.contains("altered"), "{error}");
    }
}

/// An XRP payment is signed for the twenty ledgers after the open one, as
/// ripple-binary-codec encodes it, and is not sent once the network has
/// validated the last of them.
#[tokio::test]
async fn an_xrp_payment_is_not_sent_past_its_last_ledger() {
    let vectors = vectors();
    let vector = &vectors["xrpl"]["payments"][0];
    let tx = &vector["transaction"];
    let last = tx["LastLedgerSequence"].as_u64().unwrap();
    let validated = Arc::new(Mutex::new(last - 21));
    let submitted = Arc::new(Mutex::new(Vec::new()));
    let server = node({
        let (validated, submitted) = (validated.clone(), submitted.clone());
        move |_, body| {
            let result = match body["method"].as_str().unwrap() {
                "server_info" => json!({"info": {"network_id": 0}}),
                "fee" => json!({"drops": {"open_ledger_fee": "12"}}),
                "server_state" => json!({"state": {"validated_ledger": {
                    "seq": *validated.lock().unwrap(),
                    "reserve_base": 1_000_000, "reserve_inc": 200_000}}}),
                "account_info" => json!({"account_data":
                    {"Balance": "25000000", "Sequence": tx_sequence(), "OwnerCount": 0, "Flags": 0},
                    "ledger_current_index": last - 20}),
                "submit" => {
                    let blob = body["params"][0]["tx_blob"].clone();
                    let hash = crate::send::xrp::transaction_id(blob.as_str().unwrap()).unwrap();
                    submitted.lock().unwrap().push(blob);
                    json!({"engine_result": "tesSUCCESS", "accepted": true,
                        "tx_json": {"hash": hash}})
                }
                other => panic!("unexpected XRPL request {other}"),
            };
            Some(json!({"result": result}))
        }
    })
    .await;
    let wallet = Wallet::import(
        Chain::Xrp,
        &server.uri(),
        Secret::Key(vectors["xrpl"]["key"].as_str().unwrap()),
    )
    .await;
    let built = wallet
        .build(crate::send::SendExecutionRequest {
            memo: memo(
                PaymentMemoKind::DestinationTag,
                &tx["DestinationTag"].to_string(),
            ),
            ..wallet.request(tx["Destination"].as_str().unwrap(), "1")
        })
        .await
        .unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    assert_eq!(
        signed.signed_payload.as_deref(),
        vector["signed_hex"].as_str()
    );

    *validated.lock().unwrap() = last;
    let error = refusal(wallet.broadcast(&signed).await);
    assert!(error.contains("expired"), "{error}");
    assert!(submitted.lock().unwrap().is_empty());

    *validated.lock().unwrap() = last - 1;
    wallet.broadcast(&signed).await.unwrap();
    assert_eq!(*submitted.lock().unwrap(), [vector["signed_hex"].clone()]);
}

/// A signed payment that was never included holds its sequence only until
/// it expires: a second payment at that sequence is refused while the first
/// can still be sent, and signed once the first's last ledger has passed.
#[tokio::test]
async fn an_expired_payment_gives_its_sequence_back() {
    let vectors = vectors();
    let tx = &vectors["xrpl"]["payments"][0]["transaction"];
    let last = tx["LastLedgerSequence"].as_u64().unwrap();
    let validated = Arc::new(Mutex::new(last - 21));
    let server = node({
        let validated = validated.clone();
        move |_, body| {
            let result = match body["method"].as_str().unwrap() {
                "server_info" => json!({"info": {"network_id": 0}}),
                "fee" => json!({"drops": {"open_ledger_fee": "12"}}),
                "server_state" => json!({"state": {"validated_ledger": {
                    "seq": *validated.lock().unwrap(),
                    "reserve_base": 1_000_000, "reserve_inc": 200_000}}}),
                "account_info" => json!({"account_data":
                    {"Balance": "25000000", "Sequence": tx_sequence(), "OwnerCount": 0, "Flags": 0},
                    "ledger_current_index": *validated.lock().unwrap() + 1}),
                other => panic!("unexpected XRPL request {other}"),
            };
            Some(json!({"result": result}))
        }
    })
    .await;
    let wallet = Wallet::import(
        Chain::Xrp,
        &server.uri(),
        Secret::Key(vectors["xrpl"]["key"].as_str().unwrap()),
    )
    .await;
    let request = || crate::send::SendExecutionRequest {
        memo: memo(
            PaymentMemoKind::DestinationTag,
            &tx["DestinationTag"].to_string(),
        ),
        ..wallet.request(tx["Destination"].as_str().unwrap(), "1")
    };
    let first = wallet.build(request()).await.unwrap();
    wallet.sign(&first).await.unwrap();

    let second = wallet.build(request()).await.unwrap();
    let error = refusal(wallet.sign(&second).await);
    assert!(error.contains("already reserved"), "{error}");

    *validated.lock().unwrap() = last;
    let third = wallet.build(request()).await.unwrap();
    wallet.sign(&third).await.unwrap();
    let error = refusal(wallet.broadcast(&first).await);
    assert!(error.contains("expired"), "{error}");
}

/// An XRP or Stellar payment's review states the fee read when it was
/// built, which is the fee signed, not the earlier quote's; one above the
/// quote's is refused.
#[tokio::test]
async fn an_xrp_or_stellar_review_states_the_fee_the_payment_carries() {
    use crate::send::stages::{FeeBound, NetworkFee, SendArtifactReview};
    let quoted = |fee: &str, total: &str| SendArtifactReview {
        network_fee: Some(NetworkFee {
            amount: fee.into(),
            bound: FeeBound::Estimate,
            value: Some(1.0),
            ceiling: None,
        }),
        total: Some(total.into()),
        ..Default::default()
    };
    let stated = |fee: &str| {
        Some(NetworkFee {
            amount: fee.into(),
            bound: FeeBound::Estimate,
            value: None,
            ceiling: None,
        })
    };

    let vectors = vectors();
    let tx = &vectors["xrpl"]["payments"][0]["transaction"];
    let server = node(move |_, body| {
        let result = match body["method"].as_str().unwrap() {
            "server_info" => json!({"info": {"network_id": 0}}),
            "fee" => json!({"drops": {"open_ledger_fee": "5000"}}),
            "server_state" => json!({"state": {"validated_ledger": {
                "seq": 1_000, "reserve_base": 1_000_000, "reserve_inc": 200_000}}}),
            "account_info" => json!({"account_data":
                {"Balance": "25000000", "Sequence": 7, "OwnerCount": 0, "Flags": 0},
                "ledger_current_index": 1_001}),
            other => panic!("unexpected XRPL request {other}"),
        };
        Some(json!({"result": result}))
    })
    .await;
    let wallet = Wallet::import(
        Chain::Xrp,
        &server.uri(),
        Secret::Key(vectors["xrpl"]["key"].as_str().unwrap()),
    )
    .await;
    let mut request = crate::send::SendExecutionRequest {
        memo: memo(
            PaymentMemoKind::DestinationTag,
            &tx["DestinationTag"].to_string(),
        ),
        ..wallet.request(tx["Destination"].as_str().unwrap(), "1")
    };
    request.fee_amount = Some("0.004999".into());
    let error = refusal(wallet.build(request.clone()).await);
    assert!(error.contains("Network fee changed"), "{error}");
    request.fee_amount = Some("0.006".into());
    let built = wallet
        .service
        .build_send_with_review(request, Some(quoted("0.006", "1.006")))
        .await
        .unwrap();
    assert_eq!(built.review.network_fee, stated("0.005"));
    assert_eq!(built.review.total.as_deref(), Some("1.005"));

    let (wallet, _server, _, destination) = stellar_wallet(false).await;
    let mut request = wallet.request(&destination, "1");
    request.fee_amount = Some("0.0000001".into());
    let error = refusal(wallet.build(request.clone()).await);
    assert!(error.contains("Network fee changed"), "{error}");
    request.fee_amount = Some("0.9".into());
    let built = wallet
        .service
        .build_send_with_review(request, Some(quoted("0.9", "1.9")))
        .await
        .unwrap();
    let PreparedPayload::Stellar { fee_stroops, .. } = wallet
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap()
        .prepared
    else {
        panic!("not a Stellar payment");
    };
    assert!(fee_stroops > 1, "{fee_stroops}");
    let fee = crate::amount::decimal::from_units(u128::from(fee_stroops), 7);
    assert_eq!(built.review.network_fee, stated(&fee));
}

/// The sequence the memo vectors' first payment was signed at.
fn tx_sequence() -> u64 {
    vectors()["xrpl"]["payments"][0]["transaction"]["Sequence"]
        .as_u64()
        .unwrap()
}

/// A Stellar payment is valid for three minutes from signing, and one whose
/// time bounds have passed is not sent.
#[tokio::test]
async fn a_stellar_payment_is_not_sent_past_its_time_bounds() {
    use base64::Engine as _;
    let (wallet, _server, _, destination) = stellar_wallet(false).await;
    let built = wallet
        .build(wallet.request(&destination, "1"))
        .await
        .unwrap();
    let before = crate::store::now_unix() as u64;
    let signed = wallet.sign(&built).await.unwrap();
    let envelope = base64::engine::general_purpose::STANDARD
        .decode(signed.signed_payload.as_deref().unwrap())
        .unwrap();
    let lifetime = crate::send::stellar::max_time(&envelope).unwrap() - before;
    assert!((180..=182).contains(&lifetime), "{lifetime}");

    let mut stored = wallet
        .service
        .load_send_artifact(built.id.clone())
        .await
        .unwrap();
    wallet
        .service
        .validate_signed_expiry(wallet.chain, &stored)
        .await
        .unwrap();
    // The same envelope with bounds that closed long ago.
    let mut past = envelope.clone();
    past[64..72].copy_from_slice(&1_700_000_000u64.to_be_bytes());
    stored.submission.as_mut().unwrap().payload = crate::send::payload::SignedPayload::Base64(
        base64::engine::general_purpose::STANDARD.encode(past),
    );
    let error = refusal(
        wallet
            .service
            .validate_signed_expiry(wallet.chain, &stored)
            .await,
    );
    assert!(error.contains("expired"), "{error}");
}

/// A Monero payment whose fee is above its quote's is refused, and one at it
/// or below is built.
#[test]
fn a_monero_payment_dearer_than_its_quote_is_refused() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/monero-local.json")).unwrap();
    let transaction: crate::send::monero_local::PreparedMoneroTransaction =
        serde_json::from_value(fixture["prepared"].clone()).unwrap();
    let fee = u128::from(transaction.fee);
    let paid = transaction.payments[0].address.clone();
    let prepared = PreparedPayload::Monero(transaction);
    let quoted = |fee: u128| crate::send::SendExecutionRequest {
        chain_id: Chain::Monero,
        wallet_id: "w".into(),
        to_address: paid.clone(),
        amount_str: "1".into(),
        contract_address: None,
        token_standard: None,
        token_decimals: None,
        fee_rate_svb: None,
        fee_sat: None,
        gas_budget: None,
        fee_amount: Some(crate::amount::decimal::from_units(fee, 12)),
        evm_overrides: None,
        memo: None,
        coins: Vec::new(),
        additional_payments: Vec::new(),
        fee_priority: None,
        expires_at: None,
        references: Vec::new(),
    };
    let held = |request| require_quoted_spend(Chain::Monero, &request, &prepared);
    let refused = refusal(held(quoted(fee - 1)));
    assert!(refused.contains("Network fee changed"), "{refused}");
    held(quoted(fee)).unwrap();
    held(quoted(fee + 1)).unwrap();
}

/// The Dogecoin or Zcash indexer, listing the outputs of `address` that
/// `held` names, all of one transaction: its first of 100 coins and seven of
/// 5 each.
async fn utxo_wallet(chain: Chain, held: Arc<Mutex<Vec<u32>>>) -> (Wallet, wiremock::MockServer) {
    const COIN: u64 = 100_000_000;
    // The key's address, which only an import tells: every output pays it.
    let address = {
        let wallet = Wallet::import(chain, "http://127.0.0.1:9", Secret::Key(KEY)).await;
        wallet.address.clone()
    };
    let script = crate::send::account_utxo::source_script(chain, &address).unwrap();
    let value = |vout: u32| if vout == 0 { 100 * COIN } else { 5 * COIN };
    let transaction = bitcoin::Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![bitcoin::TxIn::default()],
        output: (0..8)
            .map(|vout| bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(value(vout)),
                script_pubkey: bitcoin::ScriptBuf::from_bytes(script.clone()),
            })
            .collect(),
    };
    let txid = transaction.compute_txid().to_string();
    let raw = bitcoin::consensus::encode::serialize_hex(&transaction);
    let server = node_at(move |url, _| {
        let path = url.path().trim_matches('/').to_string();
        let parts: Vec<&str> = path.split('/').collect();
        let held = held.lock().unwrap();
        Some(match parts.as_slice() {
            ["addrs", _] => json!({"txrefs": held.iter().map(|vout| json!({
                "tx_hash": txid, "tx_output_n": vout, "value": value(*vout),
                "block_height": 1, "confirmations": 6})).collect::<Vec<_>>()}),
            ["txs", asked] if *asked == txid => json!({"hash": txid, "hex": raw}),
            // What the quote asks about the recipient: an unused address.
            ["addrs", _, "balance"] => {
                json!({"balance": 0, "n_tx": 0, "unconfirmed_n_tx": 0})
            }
            ["api", "v2", "address", _] => {
                json!({"balance": "0", "txs": 0, "unconfirmedTxs": 0})
            }
            ["api", "v2", "block-index", "0"] => {
                json!({"blockHash": chain.zcash_genesis().unwrap()})
            }
            ["api", "v2"] => {
                let branch =
                    |height| format!("{:08x}", chain.zcash_consensus_branch(height).unwrap());
                json!({
                    "blockbook": {"coin": chain.chain_display_name(), "decimals": 8,
                        "bestHeight": 3_620_000},
                    "backend": {"blocks": 3_620_000, "consensus":
                        {"chaintip": branch(3_620_000), "nextblock": branch(3_620_001)}},
                })
            }
            ["api", "v2", "utxo", _] => json!(
                held.iter()
                    .map(|vout| json!({
                "txid": txid, "vout": vout, "value": value(*vout).to_string(),
                "confirmations": 6, "height": 3_619_995}))
                    .collect::<Vec<_>>()
            ),
            other => panic!("unexpected {chain} request {other:?}"),
        })
    })
    .await;
    let wallet = Wallet::import(chain, &server.uri(), Secret::Key(KEY)).await;
    assert_eq!(wallet.address, address);
    (wallet, server)
}

/// The fee of a payment from coins core picks follows what it spends. One
/// quoted from a coin since spent, now made of many small ones, costs more
/// and is refused, by the staged build and by the send that builds, signs
/// and broadcasts in one call; from coins that cost no more it is built.
#[tokio::test]
async fn a_payment_from_coins_dearer_than_its_quote_is_refused() {
    // Dogecoin's 0.01 is per started kilobyte, which seven inputs pass;
    // Zcash's ZIP-317 fee is 5,000 for each input past the second.
    for (chain, to, fee) in [
        (
            Chain::Dogecoin,
            "DH5yaieqoZN36fDVciNyRueRGvGLR3mr7L",
            "0.01",
        ),
        (
            Chain::Zcash,
            "t1Hsc1LR8yKnbbe3twRp88p6vFfC5t7DLbs",
            "0.0001",
        ),
    ] {
        let held = Arc::new(Mutex::new(vec![0]));
        let (wallet, server) = utxo_wallet(chain, held.clone()).await;
        let holding = wallet.service.hold_coin(&wallet.id, "135").await;
        let request = wallet
            .service
            .quoted_request(&wallet.id, &holding, "32", to)
            .await
            .unwrap();
        assert_eq!(request.fee_amount.as_deref(), Some(fee), "{chain}");
        let input = crate::service::send_review::SendReviewInput {
            wallet_id: wallet.id.clone(),
            holding_key: holding,
            amount: "32".into(),
            destination: to.into(),
            overrides: None,
            memo: None,
            expires_at: None,
            references: Vec::new(),
            options: None,
        };
        let review = wallet
            .service
            .review_owned_send(input.clone())
            .await
            .unwrap();

        *held.lock().unwrap() = (1..8).collect();
        for refused in [
            refusal(wallet.build(request.clone()).await),
            refusal(
                wallet
                    .service
                    .execute_owned_send(review.id, input, None)
                    .await
                    .map(|sent| sent.transaction_hash),
            ),
        ] {
            assert!(
                refused.contains("Network fee changed"),
                "{chain}: {refused}"
            );
        }
        assert!(wallet.built_nothing().await, "{chain}");
        assert!(
            !paths(&server)
                .await
                .iter()
                .any(|path| path.contains("push") || path.contains("sendtx"))
        );

        *held.lock().unwrap() = vec![0, 1];
        let built = wallet.build(request).await.unwrap();
        assert_eq!(built.review.network_fee.unwrap().amount, fee, "{chain}");
    }
}
