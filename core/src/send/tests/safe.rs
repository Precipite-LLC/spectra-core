//! Safe transactions against protocol-kit's (`safe-multisig.json`, from
//! tests/vectors/generate-safe-multisig-vectors.cjs).

use super::*;

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/safe-multisig.json")).unwrap()
}

fn text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn tx(vector: &serde_json::Value) -> SafeTx {
    SafeTransactionData {
        to: text(&vector["to"]),
        value: Number::Text(text(&vector["value"])),
        data: text(&vector["data"]),
        operation: vector["operation"].as_u64().unwrap() as u8,
        safe_tx_gas: Number::Text(text(&vector["safe_tx_gas"])),
        base_gas: Number::Text(text(&vector["base_gas"])),
        gas_price: Number::Text(text(&vector["gas_price"])),
        gas_token: text(&vector["gas_token"]),
        refund_receiver: text(&vector["refund_receiver"]),
        nonce: Number::Integer(vector["nonce"].as_u64().unwrap()),
    }
    .parse()
    .unwrap()
}

fn policy(fixture: &serde_json::Value, version: &str) -> SafePolicy {
    SafePolicy {
        version: version.into(),
        owners: fixture["owners"]
            .as_array()
            .unwrap()
            .iter()
            .map(|owner| owner["address"].as_str().unwrap().to_ascii_lowercase())
            .collect(),
        threshold: 2,
    }
}

fn bytes(value: &serde_json::Value) -> Vec<u8> {
    hex_bytes(value.as_str().unwrap()).unwrap()
}

/// Every transaction's domain separator, struct hash and safeTxHash are
/// protocol-kit's on both networks; each owner's ECDSA and eth_sign
/// signatures recover to that owner, and the ECDSA one is the signature
/// signing here gives.
#[test]
fn hashes_and_signatures_are_protocol_kits() {
    let fixture = fixture();
    let safe = parse_address(fixture["safe"].as_str().unwrap()).unwrap();
    let keys: Vec<Vec<u8>> = fixture["owners"]
        .as_array()
        .unwrap()
        .iter()
        .map(|owner| bytes(&owner["private_key"]))
        .collect();
    for vector in fixture["transactions"].as_array().unwrap() {
        let tx = tx(vector);
        for network in vector["chains"].as_array().unwrap() {
            let chain_id = network["chain_id"].as_u64().unwrap();
            assert_eq!(
                SafeTx::domain_separator(chain_id, &safe).to_vec(),
                bytes(&network["domain_separator"])
            );
            assert_eq!(tx.struct_hash().to_vec(), bytes(&network["struct_hash"]));
            let hash = tx.hash(chain_id, &safe);
            assert_eq!(hash.to_vec(), bytes(&network["safe_tx_hash"]));
            let Some(signatures) = network["signatures"].as_array() else {
                continue;
            };
            for (signature, key) in signatures.iter().zip(&keys) {
                let owner = parse_address(signature["owner"].as_str().unwrap()).unwrap();
                for kind in ["ecdsa", "eth_sign"] {
                    assert_eq!(
                        recover_signer(&hash, &bytes(&signature[kind])).unwrap(),
                        owner,
                        "{kind}"
                    );
                }
                assert_eq!(sign(&hash, key).unwrap(), bytes(&signature["ecdsa"]));
            }
        }
    }
}

/// A session of two owners reviews complete, its signatures in owner
/// order as protocol-kit concatenates them, and its `execTransaction` call
/// is viem's.
#[test]
fn a_reviewed_session_executes_as_protocol_kit_encodes_it() {
    let fixture = fixture();
    let safe = parse_address(fixture["safe"].as_str().unwrap()).unwrap();
    let vector = &fixture["transactions"][0];
    let network = &vector["chains"][0];
    let chain_id = network["chain_id"].as_u64().unwrap();
    let policy = policy(&fixture, "1.4.1");
    let tx = tx(vector);
    let signatures: Vec<(EvmAddress, Vec<u8>)> = network["signatures"].as_array().unwrap()[..2]
        .iter()
        .map(|signature| {
            (
                parse_address(signature["owner"].as_str().unwrap()).unwrap(),
                bytes(&signature["ecdsa"]),
            )
        })
        .collect();
    let data = session_data(&safe, chain_id, &policy, &tx, &signatures);
    let reviewed = review(&policy, &safe, chain_id, &data).unwrap();
    assert!(reviewed.complete(&policy));
    assert_eq!(
        reviewed.signature_bytes(&policy),
        bytes(&network["signatures_p0_p1"])
    );
    assert_eq!(
        reviewed
            .tx
            .exec_calldata(&reviewed.signature_bytes(&policy)),
        bytes(&network["exec_transaction_p0_p1"])
    );
    // The interchange form reads back as the same session.
    let json = serde_json::to_string(&data).unwrap();
    let read: SafeSessionData = serde_json::from_str(&json).unwrap();
    assert_eq!(review(&policy, &safe, chain_id, &read).unwrap(), reviewed);
    // protocol-kit's own shape: nonce a number, amounts strings.
    let sdk: SafeSessionData = serde_json::from_value(serde_json::json!({
        "safe": fixture["safe"],
        "chainId": chain_id,
        "version": "1.4.1",
        "transaction": {
            "to": vector["to"], "value": vector["value"], "data": vector["data"],
            "operation": 0, "safeTxGas": "0", "baseGas": "0", "gasPrice": "0",
            "gasToken": vector["gas_token"], "refundReceiver": vector["refund_receiver"],
            "nonce": 7,
        },
        "signatures": [],
    }))
    .unwrap();
    assert_eq!(
        review(&policy, &safe, chain_id, &sdk).unwrap().hash,
        reviewed.hash
    );
}

/// Refused: another Safe, network or version, a delegate call to an account
/// that is no batch contract, a gas refund, a signature by someone who is no owner, one named for another
/// owner, an owner twice, and approved-hash or contract signatures.
#[test]
fn foreign_and_unverifiable_sessions_are_refused() {
    let fixture = fixture();
    let safe = parse_address(fixture["safe"].as_str().unwrap()).unwrap();
    let vector = &fixture["transactions"][0];
    let network = &vector["chains"][0];
    let chain_id = network["chain_id"].as_u64().unwrap();
    let policy = policy(&fixture, "1.4.1");
    let tx = tx(vector);
    let signed = |index: usize| {
        let signature = &network["signatures"][index];
        (
            parse_address(signature["owner"].as_str().unwrap()).unwrap(),
            bytes(&signature["ecdsa"]),
        )
    };
    let data = session_data(&safe, chain_id, &policy, &tx, &[signed(0)]);
    assert!(review(&policy, &safe, chain_id, &data).is_ok());
    assert!(review(&policy, &[0x11; 20], chain_id, &data).is_err());
    assert!(review(&policy, &safe, 1, &data).is_err());
    assert!(review(&self::policy(&fixture, "1.3.0"), &safe, chain_id, &data).is_err());
    let mut delegate = data.clone();
    delegate.transaction = self::tx(&fixture["transactions"][2]).data();
    delegate.signatures.clear();
    assert!(review(&policy, &safe, chain_id, &delegate).is_err());
    // Each refund field on its own. With `gasPrice` set the Safe pays
    // `(gasUsed + baseGas) * gasPrice` of `gasToken` to `refundReceiver` on
    // top of the call the review shows, so an owner would approve a payment
    // they never saw.
    let one = Number::Text("1".into());
    let receiver = address_text(&[0x22; 20]);
    let refunds: [fn(&mut SafeTransactionData, Number, String); 5] = [
        |tx, one, _| tx.safe_tx_gas = one,
        |tx, one, _| tx.base_gas = one,
        |tx, one, _| tx.gas_price = one,
        |tx, _, address| tx.gas_token = address,
        |tx, _, address| tx.refund_receiver = address,
    ];
    for set in refunds {
        let mut refund = data.clone();
        refund.signatures.clear();
        set(&mut refund.transaction, one.clone(), receiver.clone());
        let refusal = review(&policy, &safe, chain_id, &refund).unwrap_err();
        assert!(refusal.to_string().contains("gas refund"), "{refusal}");
    }
    let mut stranger = policy.clone();
    stranger.owners.remove(0);
    assert!(review(&stranger, &safe, chain_id, &data).is_err());
    let mut misnamed = data.clone();
    misnamed.signatures[0].signer = address_text(&signed(1).0);
    assert!(review(&policy, &safe, chain_id, &misnamed).is_err());
    let twice = session_data(&safe, chain_id, &policy, &tx, &[signed(0), signed(0)]);
    assert!(review(&policy, &safe, chain_id, &twice).is_err());
    for v in [0u8, 1] {
        let mut signature = signed(0).1;
        signature[64] = v;
        assert!(recover_signer(&tx.hash(chain_id, &safe), &signature).is_err());
    }
}

/// What `policy`'s review of `tx` comes to on Sepolia.
fn reviewed(policy: &SafePolicy, safe: &EvmAddress, tx: &SafeTx) -> Result<SafeReview, SendError> {
    let data = session_data(safe, 11_155_111, policy, tx, &[]);
    review(policy, safe, 11_155_111, &data)
}

/// Whatever changes a Safe is the Safe calling itself (`authorized`), so a
/// call to the Safe that carries data and is no change of its owners is
/// refused whatever its selector, and one core knows is named for what it
/// does. One with no data, which cancels a nonce, and a call to another
/// contract are still reviewed, as no change.
#[test]
fn a_call_to_the_safe_itself_is_refused_unless_it_changes_the_owners() {
    use sha3::{Digest as _, Keccak256};
    let fixture = fixture();
    let safe = parse_address(fixture["safe"].as_str().unwrap()).unwrap();
    let policy = policy(&fixture, "1.4.1");
    // The other `authorized` functions of safe-smart-account v1.3.0 and
    // v1.4.1 (ModuleManager, GuardManager and FallbackManager); v1.5.0's
    // `setModuleGuard`; and `setSafeMethod`, which ExtensibleFallbackHandler
    // allows when the Safe calls itself.
    let named = [
        ("enableModule(address)", "enables a module"),
        (
            "disableModule(address,address)",
            "disables one of the Safe's modules",
        ),
        ("setGuard(address)", "sets the Safe's guard"),
        (
            "setFallbackHandler(address)",
            "sets the Safe's fallback handler",
        ),
        ("setModuleGuard(address)", "does not decode this call"),
        ("setSafeMethod(bytes4,bytes32)", "does not decode this call"),
    ];
    for (signature, what) in named {
        let mut data = Keccak256::digest(signature.as_bytes())[..4].to_vec();
        for _ in 0..=signature.matches(',').count() {
            data.extend(address_word(&[0x66; 20]));
        }
        let refusal = reviewed(&policy, &safe, &SafeTx::call(safe, 0, data, 7)).unwrap_err();
        assert!(refusal.to_string().contains(what), "{signature}: {refusal}");
    }
    assert!(reviewed(&policy, &safe, &SafeTx::call(safe, 0, vec![0], 7)).is_err());
    let cancelling = SafeTx::call(safe, 0, Vec::new(), 7);
    // protocol-kit's ERC-20 transfer, to the token's contract.
    for tx in [cancelling, tx(&fixture["transactions"][1])] {
        assert_eq!(reviewed(&policy, &safe, &tx).unwrap().change, None);
    }
}

/// Every change of owners or threshold is the calls protocol-kit makes, the
/// owner before each read from the list the calls before it leave, and
/// several of them are its batch: the same data and the same hash on both
/// networks. Reviewed, each leaves the owners the contract would list.
#[test]
fn owner_changes_are_protocol_kits_and_read_back_as_what_they_leave() {
    let fixture = fixture();
    let safe = parse_address(fixture["safe"].as_str().unwrap()).unwrap();
    let policy = policy(&fixture, "1.4.1");
    let addresses = |value: &serde_json::Value| -> Vec<EvmAddress> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|owner| parse_address(owner.as_str().unwrap()).unwrap())
            .collect()
    };
    let changes = fixture["owner_changes"].as_array().unwrap();
    assert!(!changes.is_empty());
    for vector in changes {
        let name = &vector["name"];
        let threshold = vector["threshold"].as_u64().unwrap();
        let owners = addresses(&vector["owners"]);
        let calls = owner_changes(&safe, &policy, &owners, threshold, 7).unwrap();
        let expected: Vec<SafeTx> = vector["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|call| SafeTx::call(safe, 0, bytes(&call["data"]), 7))
            .collect();
        assert_eq!(calls, expected, "{name}");
        let tx = match calls.as_slice() {
            [call] => call.clone(),
            calls => {
                let (contract, _) = batch_contracts("1.4.1")[0];
                SafeTx::batch(contract, calls, 7)
            }
        };
        assert_eq!(
            (tx.to, tx.operation, &tx.data),
            (
                parse_address(vector["to"].as_str().unwrap()).unwrap(),
                vector["operation"].as_u64().unwrap() as u8,
                &bytes(&vector["data"])
            ),
            "{name}"
        );
        for network in vector["chains"].as_array().unwrap() {
            assert_eq!(
                tx.hash(network["chain_id"].as_u64().unwrap(), &safe)
                    .to_vec(),
                bytes(&network["safe_tx_hash"]),
                "{name}"
            );
        }
        let after = SafePolicy {
            version: policy.version.clone(),
            owners: addresses(&vector["owners_after"])
                .iter()
                .map(address_text)
                .collect(),
            threshold,
        };
        assert_eq!(
            reviewed(&policy, &safe, &tx).unwrap().change,
            Some(after),
            "{name}"
        );
    }
    let kept = addresses(&serde_json::json!(policy.owners));
    let refusal = owner_changes(&safe, &policy, &kept, 2, 7).unwrap_err();
    assert_eq!(
        refusal.to_string(),
        "The account already has these signers and this threshold."
    );
}

/// A change the contract would revert is refused, whichever its rule: the
/// owner before is not the one the list has, the owner is there already or
/// is one no Safe takes, or its owners could not meet the threshold; and so
/// is one that carries a payment, or that is not written as the ABI has it.
/// A batch is held to the list as its own earlier calls leave it.
#[test]
fn an_owner_change_the_safe_would_revert_is_refused() {
    let fixture = fixture();
    let safe = parse_address(fixture["safe"].as_str().unwrap()).unwrap();
    let policy = policy(&fixture, "1.4.1");
    let owners: Vec<EvmAddress> = policy
        .owners
        .iter()
        .map(|owner| parse_address(owner).unwrap())
        .collect();
    let [p0, p1, p2] = owners[..] else { panic!() };
    let new = [0x99; 20];
    let count = |count: u32| BigUint::from(count);
    let add = |owner, threshold| OwnerCall::Add {
        owner,
        threshold: count(threshold),
    };
    let remove = |previous, owner, threshold| OwnerCall::Remove {
        previous,
        owner,
        threshold: count(threshold),
    };
    let swap = |previous, old, new| OwnerCall::Swap { previous, old, new };
    let call = |call: OwnerCall| SafeTx::call(safe, 0, call.data(), 7);
    let refusal = |tx: &SafeTx| reviewed(&policy, &safe, tx).unwrap_err().to_string();

    let (unlisted, already, never, unmet) = (
        "The Safe does not list",
        "is already one of the Safe's owners",
        "cannot be an owner of this Safe",
        "is not one the Safe's",
    );
    let cases = [
        // GS205, and an owner the list does not have at all.
        (remove(p1, p1, 1), unlisted),
        (remove(SENTINEL, p1, 1), unlisted),
        (remove(p2, SENTINEL, 1), unlisted),
        (remove(p0, new, 1), unlisted),
        (swap(p0, p2, new), unlisted),
        (swap(new, p0, [0x88; 20]), unlisted),
        // GS204.
        (add(p2, 2), already),
        (swap(SENTINEL, p0, p1), already),
        (swap(SENTINEL, p0, p0), already),
        // GS203.
        (add([0; 20], 2), never),
        (add(SENTINEL, 2), never),
        (add(safe, 2), never),
        (swap(SENTINEL, p0, SENTINEL), never),
        (swap(SENTINEL, p0, safe), never),
        // GS201 and GS202.
        (add(new, 0), unmet),
        (add(new, 5), unmet),
        (remove(SENTINEL, p0, 3), unmet),
        (remove(SENTINEL, p0, 0), unmet),
        (OwnerCall::Threshold(count(0)), unmet),
        (OwnerCall::Threshold(count(4)), unmet),
        (OwnerCall::Threshold(BigUint::from(1u8) << 64u8), unmet),
    ];
    for (change, why) in cases {
        let refusal = refusal(&call(change.clone()));
        assert!(refusal.contains(why), "{change:?}: {refusal}");
    }

    let threshold = call(OwnerCall::Threshold(count(3)));
    let paying = SafeTx {
        value: count(1),
        ..threshold.clone()
    };
    assert!(refusal(&paying).contains("takes no payment"));
    let with = |tx: &SafeTx, alter: &dyn Fn(&mut Vec<u8>)| {
        let mut tx = tx.clone();
        alter(&mut tx.data);
        tx
    };
    let adding = call(add(new, 2));
    for altered in [
        with(&threshold, &|data: &mut Vec<u8>| data.push(0)),
        with(&threshold, &|data: &mut Vec<u8>| data.truncate(4)),
        with(&adding, &|data: &mut Vec<u8>| data[4] = 1),
        with(&adding, &|data: &mut Vec<u8>| data.truncate(4 + 32)),
    ] {
        assert!(refusal(&altered).contains("cannot read this change"));
    }

    // Once `p0` is out, `p1` is first: the second call of each is right only
    // for one list.
    let (contract, _) = batch_contracts("1.4.1")[0];
    let batch = |second: OwnerCall| {
        SafeTx::batch(contract, &[call(remove(SENTINEL, p0, 1)), call(second)], 7)
    };
    assert!(refusal(&batch(remove(p0, p1, 1))).contains(unlisted));
    let after = reviewed(&policy, &safe, &batch(remove(SENTINEL, p1, 1)))
        .unwrap()
        .change
        .unwrap();
    assert_eq!(
        (after.owners, after.threshold),
        (vec![address_text(&p2)], 1)
    );
}

/// A new Safe is the one protocol-kit deploys, and ethers derives the
/// address of: `Safe` on Ethereum and `SafeL2` elsewhere, the same setup
/// call, factory call and `CREATE2` address. What `setup` would revert on is
/// refused.
#[test]
fn a_deployment_is_protocol_kits() {
    let fixture = fixture();
    let deployments = fixture["deployments"].as_array().unwrap();
    assert!(!deployments.is_empty());
    for vector in deployments {
        let owners: Vec<String> = serde_json::from_value(vector["owners"].clone()).unwrap();
        let deployment = SafeDeployment::new(
            vector["chain_id"].as_u64().unwrap(),
            &owners,
            vector["threshold"].as_u64().unwrap(),
        )
        .unwrap();
        let address = |name: &str| parse_address(vector[name].as_str().unwrap()).unwrap();
        assert_eq!(PROXY_FACTORY.address(), address("factory"));
        assert_eq!(deployment.singleton().address(), address("singleton"));
        assert_eq!(
            deployment.salt_nonce().to_vec(),
            bytes(&vector["salt_nonce"])
        );
        assert_eq!(deployment.initializer(), bytes(&vector["initializer"]));
        assert_eq!(deployment.calldata(), bytes(&vector["data"]));
        assert_eq!(deployment.address(), address("address"));
        // The new Safe is one this wallet then accepts.
        assert_eq!(
            official_singleton(&deployment.singleton().address()),
            Some(DEPLOYED_VERSION)
        );
    }
    let owner = |byte: u8| address_text(&[byte; 20]);
    let refused: [(&[String], u64); 6] = [
        (&[], 1),
        (&[owner(1)], 0),
        (&[owner(1)], 2),
        (&[owner(1), owner(1)], 1),
        (&[owner(0)], 1),
        (&[owner(1), address_text(&SENTINEL)], 1),
    ];
    for (owners, threshold) in refused {
        assert!(
            SafeDeployment::new(1, owners, threshold).is_err(),
            "{threshold} of {owners:?}"
        );
    }
}

/// The contracts a deployment and a batch are checked against are the ones
/// `safe-deployments` lists, each with its code's hash.
#[test]
fn the_official_contracts_are_safe_deployments_own() {
    let contracts: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/safe-contracts.json")).unwrap();
    for (name, contract) in [
        ("safe_proxy_factory", PROXY_FACTORY),
        ("safe_l2", SAFE_L2_SINGLETON),
        ("compatibility_fallback_handler", FALLBACK_HANDLER),
    ] {
        let official = &contracts[name];
        assert_eq!(
            address_text(&contract.address()),
            official["address"].as_str().unwrap().to_ascii_lowercase()
        );
        assert_eq!(
            hex::encode(keccak256(&bytes(&official["code"]))),
            contract.code_hash,
            "{name}"
        );
    }
    // What creates a proxy: the factory's code for one, then the singleton.
    let creation = bytes(&contracts["proxy_creation_code"]);
    for (singleton, hash) in [
        (SAFE_SINGLETON, SAFE_INIT_CODE_HASH),
        (SAFE_L2_SINGLETON, SAFE_L2_INIT_CODE_HASH),
    ] {
        let mut code = creation.clone();
        code.extend(address_word(&singleton.address()));
        assert_eq!(hex::encode(keccak256(&code)), hash);
    }
    let fixture = fixture();
    let listed = fixture["batch_contracts"].as_object().unwrap();
    assert_eq!(listed.len(), BATCH_CONTRACTS.len());
    for (address, kind) in listed {
        let contract = BATCH_CONTRACTS
            .iter()
            .find(|contract| {
                address_text(&constant_address(contract.address)) == address.to_ascii_lowercase()
            })
            .unwrap_or_else(|| panic!("{address}"));
        assert_eq!(kind["version"], contract.version);
        assert_eq!(
            kind["contract"] == "MultiSendCallOnly",
            contract.call_only,
            "{address}"
        );
        assert_eq!(kind["code_hash"], format!("0x{}", contract.code_hash));
    }
    // A Safe's own version comes first, and no batch goes through a contract
    // that would delegate a call of it.
    for version in ["1.3.0", "1.4.1"] {
        let ordered = batch_contracts(version);
        assert_eq!(ordered.len(), 5);
        let first = address_text(&ordered[0].0);
        let (_, kind) = listed
            .iter()
            .find(|(address, _)| address.to_ascii_lowercase() == first)
            .unwrap();
        assert_eq!(kind["version"], version);
    }
}

/// A delegate call to any of Safe's own batch contracts is the plain calls
/// protocol-kit packed into it. One to another contract, one that carries a
/// value, one with a delegate call inside, one with a call to the Safe itself
/// that is no change of its owners and one not written as the ABI has it are
/// refused.
#[test]
fn a_batch_is_the_plain_calls_it_makes_or_is_refused() {
    let fixture = fixture();
    let safe = parse_address(fixture["safe"].as_str().unwrap()).unwrap();
    let vector = &fixture["transactions"][3];
    let batch = tx(vector);
    let expected: Vec<SafeTx> = vector["calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| {
            let to = parse_address(call["to"].as_str().unwrap()).unwrap();
            let value = text(&call["value"]).parse().unwrap();
            SafeTx::call(to, value, bytes(&call["data"]), batch.nonce)
        })
        .collect();
    // The same calls, packed here.
    assert_eq!(SafeTx::batch(batch.to, &expected, batch.nonce), batch);
    let contracts = fixture["batch_contracts"].as_object().unwrap();
    for contract in contracts.keys() {
        let to = parse_address(contract).unwrap();
        let batch = SafeTx {
            to,
            ..batch.clone()
        };
        assert_eq!(batch.calls().unwrap(), expected, "{contract}");
        // Called rather than delegated to, it runs nothing as the Safe.
        let called = SafeTx {
            operation: 0,
            ..batch
        };
        assert_eq!(called.calls().unwrap(), std::slice::from_ref(&called));
    }

    let chain_id = 11_155_111;
    let policy = policy(&fixture, "1.4.1");
    let refusal = |tx: &SafeTx| {
        let data = session_data(&safe, chain_id, &policy, tx, &[]);
        review(&policy, &safe, chain_id, &data)
            .unwrap_err()
            .to_string()
    };
    let foreign = SafeTx {
        to: [0x11; 20],
        ..batch.clone()
    };
    let paying = SafeTx {
        value: BigUint::from(1u8),
        ..batch.clone()
    };
    assert!(refusal(&foreign).contains("A delegate call"));
    assert!(refusal(&paying).contains("A delegate call"));
    let with = |alter: &dyn Fn(&mut Vec<u8>)| {
        let mut altered = batch.clone();
        alter(&mut altered.data);
        altered
    };
    // The first call starts after the selector, the offset and the length.
    const FIRST: usize = 4 + 64;
    let delegating = with(&|data: &mut Vec<u8>| data[FIRST] = 1);
    assert!(refusal(&delegating).contains("A delegate call"));
    // The second call, which carries data, follows the first's 85 bytes.
    let inward = with(&|data: &mut Vec<u8>| data[FIRST + 86..FIRST + 106].copy_from_slice(&safe));
    assert!(refusal(&inward).contains("does not decode this call to the Safe itself"));
    let malformed: [(&str, &dyn Fn(&mut Vec<u8>)); 6] = [
        ("cut short", &|data: &mut Vec<u8>| {
            data.truncate(data.len() - 32)
        }),
        ("bytes after it", &|data: &mut Vec<u8>| {
            data.extend([0u8; 32])
        }),
        ("padding that is not zero", &|data: &mut Vec<u8>| {
            *data.last_mut().unwrap() = 1
        }),
        ("another offset", &|data: &mut Vec<u8>| data[4 + 31] = 64),
        ("a call longer than the batch", &|data: &mut Vec<u8>| {
            data[FIRST + 84] = 255
        }),
        ("no call", &|data: &mut Vec<u8>| {
            data.truncate(FIRST);
            data[4 + 32..].fill(0);
        }),
    ];
    for (what, alter) in malformed {
        let refused = with(alter).calls();
        assert!(refused.is_err(), "{what}: {refused:?}");
    }
}

/// Only an official proxy's code is one, and only the listed singletons
/// are official, each with its version.
#[test]
fn official_proxies_and_singletons() {
    let fixture = fixture();
    for (address, kind) in fixture["singleton_kinds"].as_object().unwrap() {
        assert_eq!(
            official_singleton(&parse_address(address).unwrap()),
            Some(kind["version"].as_str().unwrap()),
            "{address}"
        );
    }
    assert_eq!(official_singleton(&[0x11; 20]), None);
    let proxy_130 = hex::decode("608060405273ffffffffffffffffffffffffffffffffffffffff600054167fa619486e0000000000000000000000000000000000000000000000000000000060003514156050578060005260206000f35b3660008037600080366000845af43d6000803e60008114156070573d6000fd5b3d6000f3fea2646970667358221220d1429297349653a4918076d650332de1a1068c5f3e07c5c82360c277770b955264736f6c63430007060033").unwrap();
    assert!(is_official_proxy(&proxy_130));
    let mut tampered = proxy_130.clone();
    tampered[1] ^= 1;
    assert!(!is_official_proxy(&tampered));
    assert!(!is_official_proxy(&[]));
}
