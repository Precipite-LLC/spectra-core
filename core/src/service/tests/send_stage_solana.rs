//! SOL transfers against a Solana node: the sender's SOL and the recipient
//! read before a transfer is built and again before it is signed.
use super::*;
use crate::send::stages::SendStage;
use crate::service::send_stage_support::{Secret, Wallet, node, refusal};
use serde_json::{Value, json};
use std::sync::Mutex;

/// The key of the token fixture's owner, `AKnL4NNf3DGWZJS6cPknBuEGnVsV4A4m5tgebLHaRSZ9`.
const KEY: &str = "0101010101010101010101010101010101010101010101010101010101010101";
/// A wallet address on the curve: the token fixture's recipient.
const RECIPIENT: &str = "3JF3sEqM796hk5WFqA6EtmEwJQ9quALszsfJyvXNQKy3";
/// An empty account's rent exemption the node answers.
const KEPT: u64 = 890_880;
const FEE: u64 = 5_000;
/// The slot the node reads its blockhash at, and that blockhash's last valid
/// block height.
const READ_AT: u64 = 50;
const LAST_VALID: u64 = 200;
/// The slot of the node's finalized block.
const FINALIZED: u64 = 900;

/// What the node holds: the sender's lamports, whether the recipient's
/// account exists, and what it says of running a transaction.
struct Ledger {
    sol: u64,
    recipient: bool,
    refused: Value,
}

async fn sol_wallet(ledger: Arc<Mutex<Ledger>>) -> (Wallet, wiremock::MockServer) {
    let server = node(move |_, body| {
        let ledger = ledger.lock().unwrap();
        let params = &body["params"];
        let result = match body["method"].as_str().unwrap() {
            "getGenesisHash" => json!(Chain::Solana.solana_genesis_hash().unwrap()),
            "getAccountInfo" => {
                assert_eq!(params[0], RECIPIENT);
                let value = if ledger.recipient {
                    json!({"owner": "11111111111111111111111111111111", "data": ["", "base64"]})
                } else {
                    Value::Null
                };
                json!({"context": {"slot": 1}, "value": value})
            }
            "getBalance" => json!({"context": {"slot": 1}, "value": ledger.sol}),
            "getMinimumBalanceForRentExemption" => {
                assert_eq!(params[0], 0);
                json!(KEPT)
            }
            "getLatestBlockhash" => {
                json!({"context": {"slot": READ_AT},
                    "value": {"blockhash": bs58::encode([5u8; 32]).into_string(),
                        "lastValidBlockHeight": LAST_VALID}})
            }
            "isBlockhashValid" => json!({"value": true}),
            "simulateTransaction" => json!({"value": {"err": ledger.refused}}),
            other => panic!("unexpected Solana request {other}"),
        };
        Some(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
    })
    .await;
    let wallet = Wallet::import(Chain::Solana, &server.uri(), Secret::Key(KEY)).await;
    (wallet, server)
}

/// A SOL transfer reviewed while the sender's SOL paid it and the recipient
/// took it is signed only while both still hold: a balance that no longer
/// pays the amount and fee, or would be left below an empty account's rent
/// exemption, and a recipient account closed since with the amount below
/// what opens it, each refuse signing.
#[tokio::test]
async fn a_sol_transfer_is_signed_only_while_it_can_still_land() {
    let ledger = Arc::new(Mutex::new(Ledger {
        sol: 1_000_000_000,
        recipient: true,
        refused: Value::Null,
    }));
    let (wallet, _server) = sol_wallet(ledger.clone()).await;
    let built = wallet
        .build(wallet.request(RECIPIENT, "0.0005"))
        .await
        .unwrap();
    let changes: [(fn(&mut Ledger), &str); 3] = [
        (
            |ledger| ledger.sol = 500_000 + FEE - 1,
            "Insufficient SOL for the amount plus the network fee (requires 0.000505 SOL).",
        ),
        (
            |ledger| ledger.sol = 500_000 + FEE + 1,
            "Insufficient SOL to leave the 0.00089088 SOL the account must keep after this send (requires 0.00139588 SOL).",
        ),
        (
            |ledger| ledger.recipient = false,
            "3JF3sEqM796hk5WFqA6EtmEwJQ9quALszsfJyvXNQKy3 is not on the network yet: a payment of at least 0.00089088 SOL creates it.",
        ),
    ];
    for (change, words) in changes {
        *ledger.lock().unwrap() = Ledger {
            sol: 1_000_000_000,
            recipient: true,
            refused: Value::Null,
        };
        change(&mut ledger.lock().unwrap());
        assert_eq!(refusal(wallet.sign(&built).await), words);
        assert_eq!(wallet.stored(&built).await.stage, SendStage::Prepared);
    }
    *ledger.lock().unwrap() = Ledger {
        sol: 1_000_000_000,
        recipient: true,
        refused: Value::Null,
    };
    assert_eq!(wallet.sign(&built).await.unwrap().stage, SendStage::Signed);
}

/// A payment of a Solana Pay code carries its memo and references through
/// review and signing: another memo or reference than the ones reviewed is
/// signed by nothing, the same payment with other references is another
/// one, and a memo the network will not run is refused before review.
#[tokio::test]
async fn a_payment_codes_memo_and_references_are_signed_as_reviewed() {
    let ledger = Arc::new(Mutex::new(Ledger {
        sol: 1_000_000_000,
        recipient: true,
        refused: Value::Null,
    }));
    let (wallet, _server) = sol_wallet(ledger.clone()).await;
    let reference = |byte: u8| bs58::encode([byte; 32]).into_string();
    let request = |references: Vec<String>| crate::send::SendExecutionRequest {
        memo: Some(crate::send::payment_memo::PaymentMemo {
            kind: crate::registry::PaymentMemoKind::MemoText,
            value: "Order #42".into(),
        }),
        references,
        ..wallet.request(RECIPIENT, "0.0005")
    };
    let built = wallet
        .build(request(vec![reference(0x99), reference(0x33)]))
        .await
        .unwrap();
    let stored = || async {
        wallet
            .service
            .load_send_artifact(built.id.clone())
            .await
            .unwrap()
    };
    let PreparedPayload::Solana(prepared) = stored().await.prepared else {
        panic!("not a Solana transfer")
    };
    let message = &prepared.message;
    let position = |needle: &[u8]| {
        message
            .windows(needle.len())
            .position(|window| window == needle)
    };
    assert!(position(b"Order #42").is_some());
    assert!(position(&[0x99; 32]).unwrap() < position(&[0x33; 32]).unwrap());

    for change in [
        |request: &mut crate::send::SendExecutionRequest| request.references.reverse(),
        |request: &mut crate::send::SendExecutionRequest| request.references.clear(),
    ] {
        let mut altered = stored().await;
        change(&mut altered.request);
        altered.view.review_digest = altered.digest().unwrap();
        assert!(altered.validate().is_err());
    }
    let mut other = stored().await;
    other.request.references = vec![reference(0x55)];
    assert!(!crate::service::send_execution::same_payment(
        &stored().await,
        &other
    ));
    assert_eq!(wallet.sign(&built).await.unwrap().stage, SendStage::Signed);

    ledger.lock().unwrap().refused = json!({"InstructionError": [0, "ProgramFailedToComplete"]});
    let error = refusal(wallet.build(request(Vec::new())).await);
    assert!(
        error.contains("refuses this payment with its memo"),
        "{error}"
    );
    let error = refusal(wallet.build(request(vec!["order42".into()])).await);
    assert!(!error.is_empty());
}

/// A balance the fee alone would leave below an empty account's rent
/// exemption sends nothing, all of it included, and nothing is built.
#[tokio::test]
async fn a_sol_transfer_the_fee_strands_is_not_built() {
    let ledger = Arc::new(Mutex::new(Ledger {
        sol: FEE + KEPT - 1,
        recipient: true,
        refused: Value::Null,
    }));
    let (wallet, _server) = sol_wallet(ledger).await;
    for amount in ["0.000890879", "0.000000001"] {
        let error = refusal(wallet.build(wallet.request(RECIPIENT, amount)).await);
        assert!(
            error.contains("must keep after this send"),
            "{amount}: {error}"
        );
    }
    assert!(wallet.built_nothing().await);
}

/// A closure is signed only while each account in it can still be closed:
/// tokens received since the review, a close authority given away, withheld
/// fees, a confidential balance, extensions the node cannot read and an
/// account closed elsewhere each refuse signing with what the build of it
/// would say. A freeze does not.
#[tokio::test]
async fn a_closure_is_signed_only_while_every_account_can_be_closed() {
    let [spl, token_2022] = crate::api::solana_json_rpc::TOKEN_PROGRAMS;
    let address = |byte: u8| bs58::encode([byte; 32]).into_string();
    let owner = "AKnL4NNf3DGWZJS6cPknBuEGnVsV4A4m5tgebLHaRSZ9";
    // What the node reads of the Token-2022 account; `null` once it is gone.
    let empty = json!({"mint": address(0x23), "owner": owner, "state": "initialized",
        "tokenAmount": {"amount": "0", "decimals": 6},
        "extensions": [{"extension": "immutableOwner"}]});
    let live = Arc::new(Mutex::new(empty.clone()));
    let reads = live.clone();
    let server = node(move |_, body| {
        let params = &body["params"];
        let account = |byte: u8, info: Value| {
            json!({"pubkey": bs58::encode([byte; 32]).into_string(), "account":
                {"lamports": 2_039_280, "data": {"parsed": {"info": info}, "space": 170}}})
        };
        let result = match body["method"].as_str().unwrap() {
            "getGenesisHash" => json!(Chain::Solana.solana_genesis_hash().unwrap()),
            "getTokenAccountsByOwner" => {
                assert_eq!(params[0], owner);
                let info = reads.lock().unwrap().clone();
                json!({"value": if params[1]["programId"] == spl {
                    vec![account(0x11, json!({"mint": bs58::encode([0x12; 32]).into_string(),
                        "owner": owner, "state": "initialized",
                        "tokenAmount": {"amount": "0", "decimals": 6}}))]
                } else if info.is_null() {
                    vec![]
                } else {
                    vec![account(0x22, info)]
                }})
            }
            "getFeeForMessage" => json!({"value": FEE}),
            "getBalance" => json!({"value": 1_000_000_000}),
            "getMinimumBalanceForRentExemption" => json!(KEPT),
            "getLatestBlockhash" => json!({"context": {"slot": READ_AT}, "value":
                {"blockhash": bs58::encode([5u8; 32]).into_string(),
                    "lastValidBlockHeight": LAST_VALID}}),
            "isBlockhashValid" => json!({"value": true}),
            other => panic!("unexpected Solana request {other}"),
        };
        Some(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
    })
    .await;
    let wallet = Wallet::import(Chain::Solana, &server.uri(), Secret::Key(KEY)).await;
    let built = wallet
        .service
        .build_token_account_closure(wallet.id.clone(), vec![])
        .await
        .unwrap();
    let stored = wallet.service.load_send_artifact(built.id.clone()).await;
    let PreparedPayload::SolanaAccountClosure(closure) = stored.unwrap().prepared else {
        panic!("not a closure")
    };
    assert_eq!(
        closure.accounts,
        [
            (address(0x11), spl.to_string()),
            (address(0x22), token_2022.to_string())
        ]
    );
    let with = |field: &str, value: Value| {
        let mut info = empty.clone();
        info[field] = value;
        info
    };
    for (now, words) in [
        (
            with("tokenAmount", json!({"amount": "1", "decimals": 6})),
            "The account still holds tokens.".to_string(),
        ),
        (
            with("closeAuthority", json!(address(9))),
            "Another address holds this account's close authority.".into(),
        ),
        (
            with(
                "extensions",
                json!([{"extension": "transferFeeAmount", "state": {"withheldAmount": 5}}]),
            ),
            "Transfer fees are withheld in this account until the issuer collects them.".into(),
        ),
        (
            with(
                "extensions",
                json!([{"extension": "confidentialTransferAccount", "state": {
                    "pendingBalanceLo": format!("{}==", "A".repeat(86)),
                    "pendingBalanceHi": format!("{}==", "A".repeat(86)),
                    "availableBalance": format!("B{}==", "A".repeat(85))}}]),
            ),
            "The account's confidential balance has not been emptied.".into(),
        ),
        (
            with("extensions", json!([])),
            "This account has token extensions that cannot be read, so Spectra cannot tell whether it can be closed.".into(),
        ),
        (
            Value::Null,
            format!("{} is not a token account of this wallet.", address(0x22)),
        ),
    ] {
        *live.lock().unwrap() = now;
        assert_eq!(refusal(wallet.sign(&built).await), words);
        assert_eq!(wallet.stored(&built).await.stage, SendStage::Prepared);
    }
    *live.lock().unwrap() = with("state", json!("frozen"));
    assert_eq!(wallet.sign(&built).await.unwrap().stage, SendStage::Signed);
}

/// What the node says of a transfer's window: whether it takes the
/// blockhash, its finalized block's height, the first slot its ledger holds,
/// how many of the window's blocks that ledger misses, whether it has the
/// statuses of the last one, the slot its history reaches, and the
/// transfer's outcome once `unfound_reads` lookups have found nothing.
struct Window {
    valid: bool,
    height: u64,
    ledger_from: u64,
    missed: u64,
    statuses: bool,
    history: u64,
    found: Option<bool>,
    unfound_reads: u32,
    submitted: u32,
}

impl Window {
    /// A node that proves the transfer never landed, just barely.
    fn whole() -> Self {
        Self {
            valid: false,
            height: LAST_VALID + UNLANDED_MARGIN_BLOCKS + 1,
            ledger_from: READ_AT,
            missed: 0,
            statuses: true,
            history: FINALIZED,
            found: None,
            unfound_reads: 0,
            submitted: 0,
        }
    }
}

/// A wallet on a node that answers from `window`, and a transfer it signed
/// while the node took the blockhash.
async fn signed_transfer(
    window: &Arc<Mutex<Window>>,
) -> (
    Wallet,
    wiremock::MockServer,
    crate::send::stages::SendArtifact,
) {
    let node_window = window.clone();
    let server = node(move |_, body| {
        let mut window = node_window.lock().unwrap();
        let params = &body["params"];
        let result = match body["method"].as_str().unwrap() {
            "getGenesisHash" => json!(Chain::Solana.solana_genesis_hash().unwrap()),
            "getAccountInfo" => json!({"context": {"slot": 1}, "value":
                {"owner": "11111111111111111111111111111111", "data": ["", "base64"]}}),
            "getBalance" => json!({"context": {"slot": 1}, "value": 1_000_000_000}),
            "getMinimumBalanceForRentExemption" => json!(KEPT),
            "getLatestBlockhash" => {
                json!({"context": {"slot": READ_AT},
                    "value": {"blockhash": bs58::encode([5u8; 32]).into_string(),
                        "lastValidBlockHeight": LAST_VALID}})
            }
            "isBlockhashValid" => {
                json!({"context": {"slot": FINALIZED}, "value": window.valid})
            }
            "sendTransaction" => {
                window.submitted += 1;
                let raw = STANDARD.decode(params[0].as_str().unwrap()).unwrap();
                json!(bs58::encode(&raw[1..65]).into_string())
            }
            "getEpochInfo" => {
                assert_eq!(params[0]["commitment"], "finalized");
                json!({"absoluteSlot": FINALIZED, "blockHeight": window.height})
            }
            "minimumLedgerSlot" => json!(window.ledger_from),
            // A block in every second slot, from the blockhash's own.
            "getBlocksWithLimit" => {
                assert_eq!(params[0], READ_AT);
                assert_eq!(params[2]["commitment"], "finalized");
                (0..params[1].as_u64().unwrap())
                    .map(|index| READ_AT + 2 * index)
                    .collect()
            }
            "getBlock" if !window.statuses => {
                return Some(json!({"jsonrpc": "2.0", "id": body["id"], "error": {
                    "code": -32004, "message": "Block status not yet available for slot"}}));
            }
            "getBlock" => {
                assert_eq!(params[1]["commitment"], "finalized");
                let above = (params[0].as_u64().unwrap() - READ_AT) / 2;
                json!({"blockHeight": LAST_VALID - 150 + above + window.missed})
            }
            "getSignatureStatuses" => {
                let row = match window.found {
                    _ if window.unfound_reads > 0 => {
                        window.unfound_reads -= 1;
                        Value::Null
                    }
                    None => Value::Null,
                    Some(applied) => json!({"slot": 500, "confirmationStatus": "finalized",
                        "err": if applied { Value::Null } else { json!("AccountInUse") }}),
                };
                json!({"context": {"slot": window.history}, "value": [row]})
            }
            other => panic!("unexpected Solana request {other}"),
        };
        Some(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
    })
    .await;
    let wallet = Wallet::import(Chain::Solana, &server.uri(), Secret::Key(KEY)).await;
    let valid = std::mem::replace(&mut window.lock().unwrap().valid, true);
    let built = wallet
        .build(wallet.request(RECIPIENT, "0.0005"))
        .await
        .unwrap();
    let signed = wallet.sign(&built).await.unwrap();
    window.lock().unwrap().valid = valid;
    (wallet, server, signed)
}

/// A node that has not reached the blockhash calls it invalid too, so only a
/// finalized block past its last valid height expires a signed transfer:
/// until then what it reserves is held and it is broadcast; past it, it is
/// refused.
#[tokio::test]
async fn a_signed_transfer_expires_by_finalized_height_alone() {
    let window = Arc::new(Mutex::new(Window::whole()));
    let (wallet, _server, signed) = signed_transfer(&window).await;
    let stored = wallet
        .service
        .load_send_artifact(signed.id.clone())
        .await
        .unwrap();
    let transaction = solana_transaction(&stored.prepared).unwrap();
    assert_eq!(transaction.last_valid_block_height, LAST_VALID);
    assert_eq!(transaction.blockhash_slot, READ_AT);
    for (height, expired) in [(LAST_VALID + 1, true), (LAST_VALID, false)] {
        window.lock().unwrap().height = height;
        assert_eq!(
            wallet
                .service
                .signed_send_expired(Chain::Solana, &stored)
                .await
                .unwrap(),
            expired,
            "{height}"
        );
        let broadcast = wallet.broadcast(&signed).await;
        if expired {
            assert!(refusal(broadcast).starts_with("Signed transaction expired"));
        } else {
            broadcast.unwrap();
        }
        assert_eq!(window.lock().unwrap().submitted, u32::from(!expired));
    }
}

/// A transfer no status read finds closes as failed for its expiry once one
/// node's finalized block is `UNLANDED_MARGIN_BLOCKS` past its blockhash's
/// last valid height and the ledger that node holds has every block that
/// could hold the transfer and no such signature. Not on a node still short
/// of that height, though it calls the blockhash invalid, nor on one whose
/// ledger starts later, misses a block of them, as after a restart from a
/// later snapshot, or has not written their statuses, or whose history stops
/// short, and not when the history holds the signature: then it takes its
/// outcome, whatever the ledger lacks.
#[tokio::test]
async fn a_transfer_closes_as_expired_only_on_the_whole_proof() {
    use crate::store::persistence_models::TransactionFailure;
    use crate::store::wallet_domain::TransactionStatus as Status;
    for found in [None, Some(true), Some(false)] {
        let window = Arc::new(Mutex::new(Window::whole()));
        let (wallet, _server, signed) = signed_transfer(&window).await;
        window.lock().unwrap().height = LAST_VALID;
        wallet.broadcast(&signed).await.unwrap();
        *window.lock().unwrap() = Window::whole();
        let service = &wallet.service;
        let poll = || async {
            for tracker in service.status_trackers.write().await.values_mut() {
                tracker.next_check_at_unix = 0.0;
            }
            service
                .poll_pending_transactions(Chain::Solana)
                .await
                .unwrap()
        };
        let record = || async {
            service
                .transaction(signed.id.clone())
                .await
                .unwrap()
                .unwrap()
        };
        if found.is_none() {
            let gaps: [fn(&mut Window); 5] = [
                |window| window.height -= 1,
                |window| window.ledger_from += 1,
                |window| window.missed += 1,
                |window| window.statuses = false,
                |window| window.history -= 1,
            ];
            for (index, gap) in gaps.into_iter().enumerate() {
                gap(&mut window.lock().unwrap());
                assert!(poll().await.is_empty(), "{index}");
                assert_eq!(record().await.status, Status::Pending);
                *window.lock().unwrap() = Window::whole();
            }
        } else {
            window.lock().unwrap().ledger_from += 1;
            window.lock().unwrap().missed += 1;
        }
        window.lock().unwrap().found = found;
        // The status read finds nothing; the read after the window does.
        window.lock().unwrap().unfound_reads = 1;
        assert_eq!(poll().await.len(), 1);
        let closed = record().await;
        match found {
            None => {
                assert_eq!(closed.status, Status::Failed);
                assert_eq!(closed.failure_reason, Some(TransactionFailure::Expired));
            }
            Some(applied) => {
                let status = if applied {
                    Status::Confirmed
                } else {
                    Status::Failed
                };
                assert_eq!(closed.status, status);
                assert_ne!(closed.failure_reason, Some(TransactionFailure::Expired));
                assert_eq!(closed.receipt_block_number, Some(500));
            }
        }
    }
}
