use super::*;

fn vectors_of(kind: &str) -> Vec<serde_json::Value> {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/cosmos-vectors.json")).unwrap();
    fixture[kind].as_array().unwrap().clone()
}

fn vectors() -> Vec<serde_json::Value> {
    vectors_of("transfers")
}

fn number(vector: &serde_json::Value, field: &str) -> u64 {
    match &vector[field] {
        serde_json::Value::String(text) => text.parse().unwrap(),
        value => value.as_u64().unwrap(),
    }
}

fn prepared(vector: &serde_json::Value) -> (Chain, PreparedCosmosTransaction) {
    let chain = Chain::parse(vector["chain"].as_str().unwrap()).unwrap();
    let amount = || vector["amount"].as_str().unwrap().parse().unwrap();
    let validator = || vector["validator"].as_str().unwrap().to_string();
    let message = match vector["action"].as_str() {
        Some("delegate") => CosmosMessage::Delegate {
            validator: validator(),
            amount: amount(),
        },
        Some("undelegate") => CosmosMessage::Undelegate {
            validator: validator(),
            amount: amount(),
        },
        Some("withdraw_reward") => CosmosMessage::WithdrawReward {
            validator: validator(),
        },
        Some(other) => panic!("{other}"),
        None => match vector["recipient"].as_str() {
            Some(recipient) => CosmosMessage::Send {
                recipient: recipient.into(),
                amount: amount(),
            },
            None => CosmosMessage::WithdrawStakingRewards,
        },
    };
    let transaction = prepare(
        chain,
        CosmosTerms {
            sender: vector["sender"].as_str().unwrap(),
            message,
            memo: vector["memo"].as_str().unwrap(),
            account_number: number(vector, "account_number"),
            sequence: number(vector, "sequence"),
            gas_limit: number(vector, "gas_limit"),
            fee: vector["fee"].as_str().unwrap().parse().unwrap(),
            timeout_height: number(vector, "timeout_height"),
        },
    )
    .unwrap();
    (chain, transaction)
}

fn key(vector: &serde_json::Value) -> SecretKey {
    SecretKey::from_slice(&hex::decode(vector["private_key"].as_str().unwrap()).unwrap()).unwrap()
}

/// The bank transfers and the staking messages CosmJS writes, and the reward
/// claim whose message Babylon's own client does.
#[test]
fn transactions_sign_to_the_bytes_and_hash_cosmjs_signs() {
    let claims = vectors_of("reward_claims");
    let stakes = vectors_of("stakes");
    assert!(!claims.is_empty() && stakes.len() == 4);
    for vector in vectors().into_iter().chain(stakes).chain(claims) {
        let (chain, transfer) = prepared(&vector);
        assert_eq!(
            transfer.chain_id,
            vector["chain_id"].as_str().unwrap(),
            "{chain}"
        );
        assert_eq!(transfer.denom, vector["denom"].as_str().unwrap(), "{chain}");
        assert_eq!(
            hex::encode(transfer.body_bytes()),
            vector["body_bytes"].as_str().unwrap(),
            "{chain}"
        );
        let (raw, hash) = transfer.sign(chain, &key(&vector)).unwrap();
        assert_eq!(
            hex::encode(&raw),
            vector["tx_raw"].as_str().unwrap(),
            "{chain}"
        );
        assert_eq!(hash, vector["tx_hash"].as_str().unwrap(), "{chain}");
    }
}

#[test]
fn a_key_for_another_account_or_network_is_refused() {
    let vectors = vectors();
    let (chain, transfer) = prepared(&vectors[0]);
    let other = SecretKey::from_slice(&[7; 32]).unwrap();
    assert!(transfer.sign(chain, &other).is_err());
    // The same transfer presented as another network's, the Hub's test
    // network among them: its prefix and key are the Hub's, its chain id not.
    assert!(transfer.sign(Chain::Celestia, &key(&vectors[0])).is_err());
    assert!(
        transfer
            .sign(Chain::CosmosHubTestnet, &key(&vectors[0]))
            .is_err()
    );
    let mut moved = transfer.clone();
    moved.chain_id = "cosmoshub-3".into();
    assert!(moved.sign(chain, &key(&vectors[0])).is_err());
}

#[test]
fn a_transfer_the_network_would_refuse_is_not_built() {
    let vector = &vectors()[0];
    let (chain, _) = prepared(vector);
    let sender = vector["sender"].as_str().unwrap();
    let recipient = vector["recipient"].as_str().unwrap();
    let terms = |recipient: &str, amount, memo, gas_limit, timeout_height| CosmosTerms {
        sender,
        message: CosmosMessage::Send {
            recipient: recipient.into(),
            amount,
        },
        memo,
        account_number: 1,
        sequence: 1,
        gas_limit,
        fee: 1,
        timeout_height,
    };
    let limit = chain.memo_text_limit().unwrap();
    let long = "1".repeat(limit + 1);
    // The recipient's own account under another network's prefix.
    let osmosis = crate::derivation::cosmos::encode_address(
        Chain::Osmosis,
        &crate::derivation::cosmos::decode_address(chain, recipient).unwrap(),
    )
    .unwrap();
    for (recipient, amount, memo, gas, timeout) in [
        (osmosis.as_str(), 1, "", 1, 1),
        (recipient, 0, "", 1, 1),
        (recipient, 1, long.as_str(), 1, 1),
        (recipient, 1, "", 0, 1),
        (recipient, 1, "", 1, 0),
    ] {
        assert!(
            prepare(chain, terms(recipient, amount, memo, gas, timeout)).is_err(),
            "{recipient} {amount} {gas} {timeout}"
        );
    }
    assert!(prepare(chain, terms(recipient, 1, &long[1..], 1, 1)).is_ok());
    // Another network has no such rewards to withdraw.
    let claim = CosmosTerms {
        message: CosmosMessage::WithdrawStakingRewards,
        ..terms(recipient, 1, "", 1, 1)
    };
    assert!(prepare(chain, claim).is_err());
}

#[test]
fn a_simulation_carries_no_key_and_one_empty_signature() {
    let (_, transfer) = prepared(&vectors()[0]);
    let simulation = transfer.simulation_bytes();
    let raw = proto::TxRaw::decode(simulation.as_slice()).unwrap();
    assert_eq!(raw.body_bytes, transfer.body_bytes());
    assert_eq!(raw.signatures, vec![Vec::<u8>::new()]);
    let auth = proto::AuthInfo::decode(raw.auth_info_bytes.as_slice()).unwrap();
    assert!(auth.signer_infos[0].public_key.is_none());
    assert_eq!(auth.signer_infos[0].sequence, transfer.sequence);
}

/// A staking message names a validator of its own network and moves
/// something, on a network whose stake is the module's: Babylon Genesis's is
/// not.
#[test]
fn a_staking_message_the_network_would_refuse_is_not_built() {
    use crate::derivation::cosmos::encode_address;
    let hub = "cosmosvaloper1tehv5km5e9y706rc2gzk9yyun9dljjjnfslysu";
    let built = |chain: Chain, message| {
        let sender = encode_address(chain, &[5; 20]).unwrap();
        prepare(
            chain,
            CosmosTerms {
                sender: &sender,
                message,
                memo: "",
                account_number: 1,
                sequence: 1,
                gas_limit: 1,
                fee: 1,
                timeout_height: 1,
            },
        )
    };
    let delegate = |validator: &str, amount| CosmosMessage::Delegate {
        validator: validator.into(),
        amount,
    };
    built(Chain::CosmosHub, delegate(hub, 1)).unwrap();
    assert!(built(Chain::CosmosHub, delegate(hub, 0)).is_err());
    assert!(built(Chain::CosmosHub, delegate(&hub.to_uppercase(), 1)).is_err());
    assert!(built(Chain::Osmosis, delegate(hub, 1)).is_err());
    let account = encode_address(Chain::CosmosHub, &[5; 20]).unwrap();
    let paid = CosmosMessage::WithdrawReward { validator: account };
    assert!(built(Chain::CosmosHub, paid).is_err());
    let babylon = "bbnvaloper1qtzq2dx69pwftwykzn02nuesjp5sdpvpeacdp3";
    crate::derivation::cosmos::decode_validator_address(Chain::Babylon, babylon).unwrap();
    assert!(built(Chain::Babylon, delegate(babylon, 1)).is_err());
}
