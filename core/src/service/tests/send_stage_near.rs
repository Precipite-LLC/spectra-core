//! A NEAR send — native or NEP-141 — is quoted at the protocol's real
//! prepayment, built only when the account can pay it with its full-access
//! key, registers a recipient the token has not (NEP-145) at a reviewed
//! deposit, and is signed only while all of that still holds.
use super::*;
use crate::send::stages::SendStage;
use crate::service::send_stage_support::{Secret, Wallet, node, refusal};
use serde_json::{Value, json};
use sha2::Digest as _;
use std::sync::Mutex;

const PHRASE: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
const NEAR: u128 = 1_000_000_000_000_000_000_000_000;
const CONTRACT: &str = "token.near";
const REGISTRATION: u128 = 1_250_000_000_000_000_000_000;
/// The token's raw amount `123.456789` sends at six places.
const TOKEN_AMOUNT: &str = "123456789";
/// The storage stake of the account's 1000 bytes, at 10^19 yoctoNEAR a byte.
const STORAGE_STAKE: u128 = 10_000_000_000_000_000_000_000;

#[derive(Clone, Copy, PartialEq)]
enum Nep145 {
    Registered,
    Unregistered,
    /// The contract answers no storage query at all.
    Absent,
}

/// What the NEAR node reads: the account, its key, the token and the gas
/// price.
struct Account {
    balance: u128,
    nonce: u64,
    full_access: bool,
    token_balance: u128,
    decimals: u8,
    gas_price: u128,
    nep145: Nep145,
    /// The deposit that registers an account with the token.
    deposit: u128,
    /// The height of the newest final block, whose state a query reads.
    final_height: u64,
    /// Whether the node holds a transaction looked up, final, and whether
    /// it succeeded, once the first `unfound_reads` lookups have found
    /// nothing.
    found: Option<bool>,
    unfound_reads: u32,
}

impl Default for Account {
    fn default() -> Self {
        Self {
            balance: 100 * NEAR,
            nonce: 7,
            full_access: true,
            token_balance: 223_456_789,
            decimals: 6,
            gas_price: 100_000_000,
            nep145: Nep145::Registered,
            deposit: REGISTRATION,
            final_height: 10_000,
            found: None,
            unfound_reads: 0,
        }
    }
}

fn protocol() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/near-staking-fee-protocol86.json"
    ))
    .unwrap()
}

fn b58(byte: u8) -> String {
    bs58::encode([byte; 32]).into_string()
}

async fn near(account: Arc<Mutex<Account>>) -> wiremock::MockServer {
    node(move |_, body| {
        let mut live = account.lock().unwrap();
        let params = &body["params"];
        let view = |value: Value| {
            json!({"result": serde_json::to_vec(&value).unwrap(), "logs": [], "block_height": 100})
        };
        let result = match body["method"].as_str().unwrap() {
            "status" => json!({"chain_id": "mainnet"}),
            "block" if params["finality"] == "optimistic" => {
                json!({"header": {"hash": b58(0x66), "height": 10_001}})
            }
            "block" => json!({"header": {"hash": b58(0x33), "height": 10_000}}),
            "gas_price" => json!({"gas_price": live.gas_price.to_string()}),
            "EXPERIMENTAL_protocol_config" => {
                let mut config = protocol();
                config["transaction_validity_period"] = json!(86_400);
                config["runtime_config"]["storage_amount_per_byte"] =
                    json!("10000000000000000000");
                config
            }
            "query" => match params["request_type"].as_str().unwrap() {
                "view_access_key" => json!({"nonce": live.nonce, "permission":
                    if live.full_access { json!("FullAccess") } else { json!({"FunctionCall": {}}) },
                    "block_height": live.final_height, "block_hash": b58(0x77)}),
                // nearcore's answer for a name no account holds.
                "view_account" if params["account_id"] == "nobody.near" => {
                    return Some(json!({"jsonrpc": "2.0", "id": body["id"], "error": {
                        "name": "HANDLER_ERROR", "cause": {"name": "UNKNOWN_ACCOUNT",
                        "info": {"requested_account_id": "nobody.near"}}, "code": -32000,
                        "message": "Server error"}}));
                }
                "view_account" => json!({"amount": live.balance.to_string(), "locked": "0",
                    "storage_usage": 1_000}),
                "call_function" => {
                    use base64::Engine;
                    let args: Value = serde_json::from_slice(
                        &base64::engine::general_purpose::STANDARD
                            .decode(params["args_base64"].as_str().unwrap())
                            .unwrap(),
                    )
                    .unwrap();
                    match params["method_name"].as_str().unwrap() {
                        "ft_metadata" => view(json!({"spec": "ft-1.0.0", "name": "Fixture",
                            "symbol": "TEST", "decimals": live.decimals})),
                        "ft_balance_of" if args["account_id"] == "22".repeat(32).as_str() => {
                            view(json!("0"))
                        }
                        "ft_balance_of" => view(json!(live.token_balance.to_string())),
                        // nearcore's answer for a method the contract lacks.
                        "storage_balance_of" | "storage_balance_bounds"
                            if live.nep145 == Nep145::Absent =>
                        {
                            json!({"error": "wasm execution failed with error: \
                                FunctionCallError(MethodResolveError(MethodNotFound))",
                                "logs": [], "block_height": 100})
                        }
                        "storage_balance_of" if live.nep145 == Nep145::Registered => {
                            view(json!({"total": REGISTRATION.to_string(), "available": "0"}))
                        }
                        "storage_balance_of" => view(Value::Null),
                        "storage_balance_bounds" => view(json!({"min": live.deposit.to_string(),
                            "max": live.deposit.to_string()})),
                        other => panic!("unexpected view {other}"),
                    }
                }
                other => panic!("unexpected query {other}"),
            },
            "broadcast_tx_commit" => {
                use base64::Engine;
                let signed = base64::engine::general_purpose::STANDARD
                    .decode(params[0].as_str().unwrap())
                    .unwrap();
                // The transaction without its Ed25519 signature is what is
                // hashed.
                let unsigned = &signed[..signed.len() - 65];
                json!({"transaction": {"hash":
                    bs58::encode(sha2::Sha256::digest(unsigned)).into_string()}})
            }
            "tx" => {
                let found = if live.unfound_reads > 0 {
                    live.unfound_reads -= 1;
                    None
                } else {
                    live.found
                };
                let Some(succeeded) = found else {
                    // nearcore's answer, when asked to wait for nothing, for a
                    // transaction it does not hold.
                    return Some(json!({"jsonrpc": "2.0", "id": body["id"], "error": {
                        "name": "HANDLER_ERROR", "cause": {"name": "UNKNOWN_TRANSACTION",
                        "info": {"requested_transaction_hash": params["tx_hash"]}},
                        "code": -32000, "message": "Server error"}}));
                };
                assert_eq!(params["wait_until"], "NONE");
                json!({"final_execution_status": "FINAL",
                    "transaction": {"hash": params["tx_hash"],
                        "signer_id": params["sender_account_id"]},
                    "status": if succeeded { json!({"SuccessValue": ""}) }
                        else { json!({"Failure": {}}) }})
            }
            other => panic!("unexpected NEAR request {other}"),
        };
        Some(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
    })
    .await
}

async fn wallet() -> (Wallet, wiremock::MockServer, Arc<Mutex<Account>>) {
    let account = Arc::new(Mutex::new(Account::default()));
    let server = near(account.clone()).await;
    let wallet = Wallet::import(Chain::Near, &server.uri(), Secret::Phrase(PHRASE)).await;
    wallet.add_endpoint("near-json-rpc", &server.uri()).await;
    (wallet, server, account)
}

fn receiver() -> String {
    "22".repeat(32)
}

fn native(wallet: &Wallet) -> crate::send::SendExecutionRequest {
    wallet.request(&receiver(), "1")
}

fn token(wallet: &Wallet) -> crate::send::SendExecutionRequest {
    wallet.token_request(&receiver(), "123.456789", CONTRACT, 6)
}

/// The prepayment the protocol charges for the token's calls, from the
/// protocol's own cost table: `storage_deposit` first when the recipient
/// needs registering, then `ft_transfer`, each with 30 Tgas, and the one
/// yoctoNEAR `ft_transfer` attaches.
fn token_budget(register: bool) -> u128 {
    let config = protocol();
    let costs = &config["runtime_config"]["transaction_costs"];
    let actions = &costs["action_creation_config"];
    let number = |value: &Value| {
        value
            .as_u64()
            .map(u128::from)
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
            .unwrap()
    };
    let mut calls = vec![(
        "ft_transfer",
        json!({"amount": TOKEN_AMOUNT, "receiver_id": receiver()}),
    )];
    if register {
        calls.insert(
            0,
            (
                "storage_deposit",
                json!({"account_id": receiver(), "registration_only": true}),
            ),
        );
    }
    let receipt = &costs["action_receipt_creation_config"];
    let (mut burnt, mut remaining) = (
        number(&receipt["send_not_sir"]),
        number(&receipt["execution"]),
    );
    for (method, args) in calls {
        let bytes = (method.len() + serde_json::to_string(&args).unwrap().len()) as u128;
        let call = &actions["function_call_cost"];
        let per_byte = &actions["function_call_cost_per_byte"];
        burnt += number(&call["send_not_sir"]) + number(&per_byte["send_not_sir"]) * bytes;
        remaining += number(&call["execution"])
            + number(&per_byte["execution"]) * bytes
            + 30_000_000_000_000;
    }
    let price = 100_000_000u128;
    let purchase = price.max(number(&config["runtime_config"]["min_gas_purchase_price"]));
    burnt * price + remaining * purchase + 1
}

async fn prepared(wallet: &Wallet, artifact: &crate::send::stages::SendArtifact) -> Value {
    wallet.service.prepared_json(artifact).await["Near"].clone()
}

/// The token's preview quotes the prepayment its calls cost, and the build
/// reviews and stores that same budget.
#[tokio::test]
async fn a_near_token_send_reviews_the_prepayment_its_calls_cost() {
    let (wallet, _server, _) = wallet().await;
    let preview = wallet
        .service
        .preview_near_send(
            Chain::Near,
            &wallet.address,
            &receiver(),
            123_456_789,
            Some(CONTRACT),
        )
        .await
        .unwrap();
    let budget = token_budget(false);
    assert_eq!(
        preview.estimated_network_fee,
        crate::amount::decimal::from_units(budget, 24)
    );
    let built = wallet.build(token(&wallet)).await.unwrap();
    let near = prepared(&wallet, &built).await;
    assert_eq!(near["fee_budget"], budget.to_string());
    assert_eq!(near["token"]["registration_deposit"], Value::Null);
    assert_eq!(
        wallet
            .service
            .load_send_artifact(built.id.clone())
            .await
            .unwrap()
            .request
            .fee_amount
            .as_deref(),
        Some(preview.estimated_network_fee.as_str())
    );
    assert_eq!(built.review.transfer_terms, None);
}

/// Each refusal names its reason and builds nothing: NEAR that covers the
/// amount but not the protocol's real prepayment, a key that is not the
/// account's full-access key, a token whose precision is not the reviewed
/// one, and a token balance short of the amount.
#[tokio::test]
async fn a_near_send_the_account_cannot_pay_or_sign_is_never_built() {
    let (wallet, _server, account) = wallet().await;
    type Change = fn(&mut Account);
    let cases: [(
        fn(&Wallet) -> crate::send::SendExecutionRequest,
        Change,
        &str,
    ); 5] = [
        // One NEAR, the storage stake and an old flat 0.001 fee.
        (
            native,
            |a| a.balance = NEAR + STORAGE_STAKE + NEAR / 1_000,
            "Insufficient spendable NEAR for amount, protocol fee and storage stake",
        ),
        (
            token,
            |a| a.balance = STORAGE_STAKE + NEAR / 1_000,
            "Insufficient spendable NEAR for amount, protocol fee and storage stake",
        ),
        (
            native,
            |a| a.full_access = false,
            "NEAR requires the wallet's full-access key",
        ),
        (token, |a| a.decimals = 7, "Token decimals changed"),
        (
            token,
            |a| a.token_balance = 0,
            "Insufficient NEP-141 balance",
        ),
    ];
    for (request, change, words) in cases {
        *account.lock().unwrap() = Account::default();
        change(&mut account.lock().unwrap());
        let error = refusal(wallet.build(request(&wallet)).await);
        assert!(error.contains(words), "{words}: {error}");
        assert!(wallet.built_nothing().await, "{words}");
    }
}

/// A name no account holds yet is not paid. A token contract registers and
/// credits whatever name it is given, so tokens would be its future
/// creator's; NEAR sent to it fails and still pays its fee. A named account
/// that exists is paid, and so is an implicit one, which is its key holder's
/// whether or not the network holds it yet.
#[tokio::test]
async fn nothing_is_sent_to_a_name_no_account_holds() {
    let (wallet, _server, account) = wallet().await;
    account.lock().unwrap().nep145 = Nep145::Unregistered;
    let to = |name: &str| wallet.token_request(name, "123.456789", CONTRACT, 6);
    let error = refusal(wallet.build(to("nobody.near")).await);
    assert!(error.contains("does not exist"), "{error}");
    let error = refusal(wallet.build(wallet.request("nobody.near", "1")).await);
    assert!(error.contains("has no account nobody.near"), "{error}");
    assert!(wallet.built_nothing().await);
    assert!(wallet.build(to("somebody.near")).await.is_ok());
    assert!(wallet.build(token(&wallet)).await.is_ok());
    assert!(
        wallet
            .build(wallet.request("somebody.near", "1"))
            .await
            .is_ok()
    );
    assert!(wallet.build(native(&wallet)).await.is_ok());
}

/// A recipient the token has not registered gets `storage_deposit` at the
/// contract's minimum first: a deposit reviewed with the send, counted
/// against the balance, and read again at signing. A contract that answers
/// no NEP-145 query is refused, since nothing can say whether the recipient
/// can hold the token.
#[tokio::test]
async fn a_recipient_the_token_has_not_registered_is_registered_at_the_reviewed_deposit() {
    let (wallet, _server, account) = wallet().await;
    account.lock().unwrap().nep145 = Nep145::Absent;
    let error = refusal(wallet.build(token(&wallet)).await);
    assert!(error.contains("NEP-145"), "{error}");
    assert!(wallet.built_nothing().await);

    let budget = token_budget(true);
    {
        let mut account = account.lock().unwrap();
        account.nep145 = Nep145::Unregistered;
        // The fee and the storage stake, but not the deposit too.
        account.balance = budget + REGISTRATION - 1 + STORAGE_STAKE;
    }
    let error = refusal(wallet.build(token(&wallet)).await);
    assert!(error.contains("Insufficient spendable NEAR"), "{error}");
    assert!(wallet.built_nothing().await);

    account.lock().unwrap().balance = 100 * NEAR;
    let built = wallet.build(token(&wallet)).await.unwrap();
    let near = prepared(&wallet, &built).await;
    assert_eq!(near["fee_budget"], budget.to_string());
    assert_eq!(
        near["token"]["registration_deposit"],
        REGISTRATION.to_string()
    );
    assert_eq!(
        built
            .review
            .transfer_terms
            .as_ref()
            .and_then(|terms| terms.recipient_registration.as_deref()),
        Some("0.00125")
    );
    // Registered between the review and signing: a different transfer.
    account.lock().unwrap().nep145 = Nep145::Registered;
    let error = refusal(wallet.sign(&built).await);
    assert!(
        error.contains("registration with the token changed"),
        "{error}"
    );
    assert_eq!(wallet.stored(&built).await.stage, SendStage::Prepared);
    account.lock().unwrap().nep145 = Nep145::Unregistered;
    assert_eq!(wallet.sign(&built).await.unwrap().stage, SendStage::Signed);
}

/// A quote for a recipient the token has not registered states the deposit
/// with the budget, and the build is held to the two together: a dearer
/// deposit, or a recipient the quote found registered and the build does
/// not, is refused. The review states the budget as the fee and the deposit
/// with the transfer's terms.
#[tokio::test]
async fn a_near_token_payment_dearer_than_its_quote_is_refused() {
    let (wallet, _server, account) = wallet().await;
    let holding = wallet.hold_token("NEP-141", CONTRACT, 6, "200").await;
    wallet.service.hold_coin(&wallet.id, "99").await;
    let near = |units| crate::amount::decimal::from_units(units, 24);
    let quote = || async {
        let quote = wallet
            .service
            .quote_owned_send(crate::service::send_review::SendReviewInput {
                wallet_id: wallet.id.clone(),
                holding_key: holding.clone(),
                amount: "123.456789".into(),
                destination: receiver(),
                overrides: None,
                memo: None,
                expires_at: None,
                references: Vec::new(),
                options: None,
            })
            .await
            .unwrap();
        let preview = quote.preview.unwrap();
        assert_eq!(
            quote.request.fee_amount.as_ref(),
            Some(&preview.estimated_network_fee)
        );
        (quote.request, preview.fee_basis.unwrap().template)
    };
    let (registered, basis) = quote().await;
    assert_eq!(registered.fee_amount, Some(near(token_budget(false))));
    assert_eq!(basis, "Protocol prepayment budget; storage stake retained");
    account.lock().unwrap().nep145 = Nep145::Unregistered;
    let (registering, basis) = quote().await;
    assert_eq!(
        registering.fee_amount,
        Some(near(token_budget(true) + REGISTRATION))
    );
    assert_eq!(
        basis,
        "Protocol prepayment budget and the deposit that registers the recipient with the token; storage stake retained"
    );

    let refused = refusal(wallet.build(registered).await);
    assert!(refused.contains("Network fee changed"), "{refused}");
    account.lock().unwrap().deposit = REGISTRATION + 1;
    let refused = refusal(wallet.build(registering.clone()).await);
    assert!(refused.contains("Network fee changed"), "{refused}");
    assert!(wallet.built_nothing().await);

    for deposit in [REGISTRATION, REGISTRATION / 2] {
        account.lock().unwrap().deposit = deposit;
        let review = wallet.build(registering.clone()).await.unwrap().review;
        assert_eq!(review.network_fee.unwrap().amount, near(token_budget(true)));
        assert_eq!(
            review.transfer_terms.unwrap().recipient_registration,
            Some(near(deposit))
        );
    }
}

/// A token contract names its own deposit, which NEP-145 does not limit:
/// one above what a send pays at most is neither quoted nor built.
#[tokio::test]
async fn a_registration_deposit_past_the_most_a_send_pays_is_refused() {
    let (wallet, _server, account) = wallet().await;
    account.lock().unwrap().nep145 = Nep145::Unregistered;
    account.lock().unwrap().deposit = NEAR / 10;
    assert!(wallet.build(token(&wallet)).await.is_ok());

    let (wallet, _server, account) = self::wallet().await;
    account.lock().unwrap().nep145 = Nep145::Unregistered;
    account.lock().unwrap().deposit = NEAR / 10 + 1;
    let words = "above the 0.1 NEAR Spectra pays at most";
    let refused = refusal(wallet.build(token(&wallet)).await);
    assert!(refused.contains(words), "{refused}");
    assert!(wallet.built_nothing().await);
    let refused = wallet
        .service
        .preview_near_send(
            Chain::Near,
            &wallet.address,
            &receiver(),
            123_456_789,
            Some(CONTRACT),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains(words), "{refused}");
}

/// Between review and signing the gas price may double, the balance go,
/// the key lose its full access or its nonce be used: each is refused and
/// leaves the send unsigned.
#[tokio::test]
async fn a_reviewed_near_send_is_refused_at_signing_when_the_account_changed() {
    let (wallet, _server, account) = wallet().await;
    let built = wallet.build(native(&wallet)).await.unwrap();
    type Change = fn(&mut Account);
    let cases: [(Change, &str); 4] = [
        (|a| a.gas_price *= 2, "NEAR fee exceeds reviewed budget"),
        (|a| a.balance = 0, "Insufficient spendable NEAR"),
        (
            |a| a.full_access = false,
            "NEAR requires the wallet's full-access key",
        ),
        (|a| a.nonce += 1, "NEAR access-key nonce changed"),
    ];
    for (change, words) in cases {
        *account.lock().unwrap() = Account::default();
        change(&mut account.lock().unwrap());
        let error = refusal(wallet.sign(&built).await);
        assert!(error.contains(words), "{words}: {error}");
        assert_eq!(wallet.stored(&built).await.stage, SendStage::Prepared);
    }
    *account.lock().unwrap() = Account::default();
    assert_eq!(wallet.sign(&built).await.unwrap().stage, SendStage::Signed);
}

/// A send no status read finds closes as failed for its expiry once the
/// newest final block a node holds is more than the validity period above
/// the block the send references, and the signing key's nonce in the state
/// that block left is below the send's. Not before, not while the nonce
/// has reached the send's, and not when the node, asked after, finds the
/// send: then it takes its outcome.
#[tokio::test]
async fn a_send_closes_as_expired_only_on_the_whole_proof() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus as Status;
    for found in [None, Some(true), Some(false)] {
        let (wallet, _server, account) = wallet().await;
        let built = wallet.build(native(&wallet)).await.unwrap();
        let signed = wallet.sign(&built).await.unwrap();
        let sent = wallet.broadcast(&signed).await.unwrap();
        assert_eq!(sent.transaction_hash, signed.transaction_hash);
        let service = &wallet.service;
        let poll = || async {
            for tracker in service.status_trackers.write().await.values_mut() {
                tracker.next_check_at_unix = 0.0;
            }
            service
                .poll_pending_transactions(Chain::Near)
                .await
                .unwrap()
        };
        let record = || async {
            service
                .transaction(built.id.clone())
                .await
                .unwrap()
                .unwrap()
        };
        // The send references the final block at 10,000.
        let last = 10_000 + 86_400;

        if found.is_none() {
            // The final block is still within the period.
            account.lock().unwrap().final_height = last;
            assert!(poll().await.is_empty());
            assert_eq!(record().await.status, Status::Pending);
            // The key's nonce has reached the send's.
            account.lock().unwrap().final_height = last + 1;
            account.lock().unwrap().nonce = 8;
            assert!(poll().await.is_empty());
            assert_eq!(record().await.status, Status::Pending);
        }

        {
            let mut account = account.lock().unwrap();
            account.final_height = last + 1;
            account.nonce = 7;
            if found.is_some() {
                account.found = found;
                // The status read finds nothing; the read after the window does.
                account.unfound_reads = 1;
            }
        }
        assert_eq!(poll().await.len(), 1);
        let closed = record().await;
        match found {
            None => {
                assert_eq!(closed.status, Status::Failed);
                assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
            }
            Some(succeeded) => {
                let status = if succeeded {
                    Status::Confirmed
                } else {
                    Status::Failed
                };
                assert_eq!(closed.status, status);
                assert_ne!(closed.failure_reason, Some(TransactionFailure::Expired));
            }
        }
    }
}
