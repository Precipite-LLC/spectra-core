//! A Babylon Genesis account's rewards read, claimed, signed and broadcast
//! against a mock node.
use super::*;
use crate::service::send_stage_support::{Secret, Wallet, node, refusal};
use base64::Engine as _;
use serde_json::json;
use sha2::Digest as _;
use std::sync::Mutex;

const PHRASE: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// What the node holds of the account.
struct Held {
    earned: u64,
    withdrawn: u64,
    /// Where its rewards go, itself where none is named.
    paid_to: Option<String>,
    spendable: u64,
    gas_used: u64,
}

async fn babylon() -> (Arc<Mutex<Held>>, wiremock::MockServer, Wallet) {
    let held = Arc::new(Mutex::new(Held {
        earned: 13_000_000,
        withdrawn: 500_000,
        paid_to: None,
        spendable: 1_000_000,
        gas_used: 150_000,
    }));
    let state = held.clone();
    let server = node(move |path, body| {
        let held = state.lock().unwrap();
        let coins = |amount: u64| json!([{"denom": "ubbn", "amount": amount.to_string()}]);
        let account = path.split('/').find(|part| part.starts_with("bbn1"));
        Some(match path {
            "/cosmos/base/tendermint/v1beta1/blocks/latest" => json!({
                "block": {"header": {"chain_id": "bbn-1", "height": "1000"}}
            }),
            "/cosmos/tx/v1beta1/simulate" => {
                json!({"gas_info": {"gas_wanted": "0", "gas_used": held.gas_used.to_string()}})
            }
            "/cosmos/tx/v1beta1/txs" => {
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(body["tx_bytes"].as_str().unwrap())
                    .unwrap();
                json!({"tx_response": {
                    "code": 0,
                    "txhash": hex::encode_upper(sha2::Sha256::digest(&raw)),
                }})
            }
            _ if path.ends_with("/reward_gauge") => json!({"reward_gauges": {"BTC_STAKER": {
                "coins": coins(held.earned), "withdrawn_coins": coins(held.withdrawn),
            }}}),
            _ if path.ends_with("/withdraw_address") => json!({
                "withdraw_address": held.paid_to.as_deref().or(account)?
            }),
            _ if path.starts_with("/cosmos/auth/v1beta1/accounts/") => json!({"account": {
                "@type": "/cosmos.auth.v1beta1.BaseAccount",
                "address": account?, "account_number": "12", "sequence": "3",
            }}),
            _ if path.starts_with("/cosmos/bank/v1beta1/spendable_balances/") => {
                json!({"balance": {"denom": "ubbn", "amount": held.spendable.to_string()}})
            }
            _ => return None,
        })
    })
    .await;
    let wallet = Wallet::import(Chain::Babylon, &server.uri(), Secret::Phrase(PHRASE)).await;
    (held, server, wallet)
}

async fn claim(wallet: &Wallet) -> Result<SendArtifact, SpectraBridgeError> {
    wallet
        .service
        .build_staking_reward_claim(wallet.id.clone())
        .await
}

/// The claim states what the account has earned and not withdrawn, is
/// priced by its simulation, and goes through the send stages as Babylon's
/// own message, to a history record of a claim.
#[tokio::test]
async fn rewards_are_claimed_to_the_account_that_earned_them() {
    let (_held, _server, wallet) = babylon().await;
    let rewards = wallet
        .service
        .wallet_staking_rewards(wallet.id.clone())
        .await
        .unwrap();
    assert_eq!(
        rewards,
        StakingRewards {
            account: wallet.address.clone(),
            rewards: "12.5".into(),
            paid_elsewhere: None,
            claimable: true,
        }
    );
    let built = claim(&wallet).await.unwrap();
    assert_eq!(
        (&built.sender, &built.recipient, built.amount.as_str()),
        (&wallet.address, &wallet.address, "12.5")
    );
    let PreparedPayload::Cosmos(prepared) = wallet.service.prepared_payload(&built).await else {
        panic!("not a Cosmos transaction");
    };
    assert_eq!(prepared.message, CosmosMessage::WithdrawStakingRewards);
    assert_eq!((prepared.gas_limit, prepared.sequence), (210_000, 3));
    let fee = crate::amount::decimal::from_units(prepared.fee, 6);
    assert_eq!(built.review.network_fee.as_ref().unwrap().amount, fee);

    let signed = wallet.sign(&built).await.unwrap();
    wallet.broadcast(&signed).await.unwrap();
    let record = wallet
        .service
        .history_record(&signed.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (record.kind, record.amount.as_str()),
        (
            crate::store::wallet_domain::TransactionKind::ClaimRewards,
            "12.5"
        )
    );
}

/// Nothing is built where nothing was earned, where the network would pay
/// another address, where the account cannot pay the fee, or where a node
/// says a claim costs far more gas than one does.
#[tokio::test]
async fn a_claim_that_would_not_pay_the_account_is_not_built() {
    let (held, _server, wallet) = babylon().await;
    let other = crate::derivation::cosmos::encode_address(Chain::Babylon, &[9; 20]).unwrap();
    held.lock().unwrap().paid_to = Some(other.clone());
    let read = wallet
        .service
        .wallet_staking_rewards(wallet.id.clone())
        .await
        .unwrap();
    assert_eq!(
        (read.paid_elsewhere.as_ref(), read.claimable),
        (Some(&other), false)
    );
    assert!(refusal(claim(&wallet).await).contains(&format!("go to {other}")));
    held.lock().unwrap().paid_to = None;

    held.lock().unwrap().withdrawn = 13_000_000;
    let read = wallet
        .service
        .wallet_staking_rewards(wallet.id.clone())
        .await
        .unwrap();
    assert_eq!((read.rewards.as_str(), read.claimable), ("0", false));
    assert!(refusal(claim(&wallet).await).contains("no staking rewards"));
    held.lock().unwrap().withdrawn = 0;

    held.lock().unwrap().spendable = 1;
    assert!(refusal(claim(&wallet).await).contains("for the network fee"));
    held.lock().unwrap().spendable = 1_000_000;

    held.lock().unwrap().gas_used = MAX_CLAIM_GAS + 1;
    assert!(refusal(claim(&wallet).await).contains("above the"));
    assert!(wallet.built_nothing().await);
}

/// Rewards that went elsewhere, or were claimed, since the review stop the
/// signature; more of them do not.
#[tokio::test]
async fn a_claim_worth_less_than_reviewed_is_not_signed() {
    let (held, _server, wallet) = babylon().await;
    let built = claim(&wallet).await.unwrap();
    held.lock().unwrap().withdrawn = 600_000;
    assert!(refusal(wallet.sign(&built).await).contains("less than reviewed"));
    held.lock().unwrap().withdrawn = 500_000;
    held.lock().unwrap().paid_to =
        Some(crate::derivation::cosmos::encode_address(Chain::Babylon, &[9; 20]).unwrap());
    assert!(refusal(wallet.sign(&built).await).contains("not to this wallet"));
    held.lock().unwrap().paid_to = None;
    held.lock().unwrap().earned = 14_000_000;
    wallet.sign(&built).await.unwrap();
}
