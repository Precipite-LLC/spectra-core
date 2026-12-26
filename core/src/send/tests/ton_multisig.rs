//! TON multisig v2 data, orders and messages against @ton/core's
//! (`ton-multisig.json`, from tests/vectors/generate-ton-multisig-vectors.cjs).

use super::*;
use crate::derivation::ton::cell_from_boc;

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/ton-multisig.json")).unwrap()
}

fn cell(value: &serde_json::Value) -> Cell {
    cell_from_boc(&hex::decode(value["boc_hex"].as_str().unwrap()).unwrap()).unwrap()
}

fn hash(value: &serde_json::Value) -> String {
    value["hash"].as_str().unwrap().to_string()
}

fn raw(text: &str) -> TonAccount {
    let (workchain, account) = text.split_once(':').unwrap();
    (
        workchain.parse().unwrap(),
        hex::decode(account).unwrap().try_into().unwrap(),
    )
}

fn transfer(fixture: &serde_json::Value) -> TonTransferOrder {
    let order = &fixture["order"];
    TonTransferOrder {
        destination: raw(order["destination"]["raw"].as_str().unwrap()),
        bounce: order["destination"]["bounce"].as_bool().unwrap(),
        nanotons: order["value"].as_str().unwrap().parse().unwrap(),
        comment: order["comment"].as_str().map(str::to_string),
    }
}

/// The multisig's data reads as its signers, threshold and next number;
/// order addresses derive as the contract derives them.
#[test]
fn multisig_data_and_order_addresses_are_the_contracts() {
    let fixture = fixture();
    let signers: Vec<TonAccount> = fixture["signers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|signer| raw(signer["raw"].as_str().unwrap()))
        .collect();
    for (name, next) in [("data", 0), ("data_at_next_order_seqno", 5)] {
        let data = cell(&fixture["multisig"][name]);
        assert_eq!(
            hex::encode(data.hash_depth().0),
            hash(&fixture["multisig"][name])
        );
        assert_eq!(
            MultisigData::parse(&data).unwrap(),
            MultisigData {
                next_order_seqno: next,
                threshold: 2,
                signers: signers.clone(),
                proposers: vec![raw(fixture["proposers"][0]["raw"].as_str().unwrap())],
                allow_arbitrary_seqno: false,
            }
        );
    }
    let multisig = raw(fixture["multisig"]["raw"].as_str().unwrap());
    for vector in fixture["order_addresses"].as_array().unwrap() {
        assert_eq!(
            order_address(&multisig, vector["seqno"].as_u64().unwrap()).unwrap(),
            raw(vector["raw"].as_str().unwrap())
        );
    }
    let fixed = &fixture["fixed_signers"];
    for vector in fixed["order_addresses"].as_array().unwrap() {
        assert_eq!(
            order_address(
                &raw(fixed["raw"].as_str().unwrap()),
                vector["seqno"].as_u64().unwrap()
            )
            .unwrap(),
            raw(vector["raw"].as_str().unwrap())
        );
    }
}

/// The order, its proposal and an approval are @ton/core's; the order
/// decodes back, and another one does not pass for a transfer.
#[test]
fn orders_and_bodies_encode_as_ton_core_does() {
    let fixture = fixture();
    let transfer = transfer(&fixture);
    let order = transfer.order().unwrap();
    assert_eq!(
        hex::encode(order.hash_depth().0),
        hash(&fixture["order"]["cell"])
    );
    assert!(cell(&fixture["order"]["cell"]) == order);
    assert_eq!(
        TonOrder::decode(&order).unwrap(),
        TonOrder::Transfer(transfer.clone())
    );
    let signer = &fixture["new_order"]["signer"];
    let proposal = new_order(
        signer["query_id"].as_u64().unwrap(),
        signer["order_seqno"].as_u64().unwrap(),
        signer["index"].as_u64().unwrap() as u8,
        fixture["order"]["expiration_date"].as_u64().unwrap(),
        order.clone(),
    )
    .unwrap();
    assert_eq!(hex::encode(proposal.hash_depth().0), hash(signer));
    let vector = &fixture["approve"];
    let approval = approve(
        vector["query_id"].as_u64().unwrap(),
        vector["signer_index"].as_u64().unwrap() as u8,
    )
    .unwrap();
    assert_eq!(hex::encode(approval.hash_depth().0), hash(vector));

    let plain = TonTransferOrder {
        comment: None,
        bounce: true,
        ..transfer.clone()
    };
    assert_eq!(
        TonOrder::decode(&plain.order().unwrap()).unwrap(),
        TonOrder::Transfer(plain.clone())
    );
    let long = TonTransferOrder {
        comment: Some("x".repeat(300)),
        ..transfer.clone()
    };
    assert_eq!(
        TonOrder::decode(&long.order().unwrap()).unwrap(),
        TonOrder::Transfer(long)
    );
    // A transfer of nothing is no order.
    let nothing = TonTransferOrder {
        nanotons: 0,
        ..plain
    };
    assert!(nothing.order().is_err());
    // A proposal is no order; nor is a transfer under another key.
    assert!(TonOrder::decode(&proposal).is_err());
    let mut action = Cell::default();
    action.reference(order.clone()).unwrap();
    let other_key = crate::derivation::ton_cell::single_entry_dictionary(8, 1, action).unwrap();
    assert!(TonOrder::decode(&other_key).is_err());
}

/// A jetton order is @ton/core's, with a comment, without one, and with one
/// longer than a cell at the largest amount; each decodes back.
#[test]
fn jetton_orders_encode_as_ton_core_does() {
    let fixture = fixture();
    let vectors = fixture["jetton_orders"].as_array().unwrap();
    assert_eq!(vectors.len(), 3);
    for vector in vectors {
        let account = |name: &str| raw(vector[name].as_str().unwrap());
        assert_eq!(
            vector["attached"].as_str().unwrap(),
            JETTON_ATTACHED_NANOTONS.to_string()
        );
        assert_eq!(vector["query_id"].as_u64().unwrap(), JETTON_QUERY_ID);
        let transfer = TonJettonOrder {
            wallet: account("jetton_wallet"),
            recipient: account("recipient"),
            response: account("response_destination"),
            amount: vector["amount"].as_str().unwrap().parse().unwrap(),
            comment: vector["comment"].as_str().map(str::to_string),
        };
        let order = transfer.order().unwrap();
        assert_eq!(hex::encode(order.hash_depth().0), hash(&vector["cell"]));
        assert_eq!(
            TonOrder::decode(&cell(&vector["cell"])).unwrap(),
            TonOrder::Jetton(transfer.clone())
        );
        let nothing = TonJettonOrder {
            amount: 0,
            ..transfer
        };
        assert!(nothing.order().is_err());
    }
}

/// Refused when read: a jetton transfer with a query id, an amount attached,
/// or a payload that this one does not write, none of which a review shows.
#[test]
fn a_jetton_order_with_anything_more_is_refused() {
    let fixture = fixture();
    let account = |name: &str| raw(fixture["jetton_orders"][1][name].as_str().unwrap());
    let wallet = account("jetton_wallet");
    let order = |query: u64, custom: Option<Cell>, forwarded: u64, attached: u64, bounce: bool| {
        let mut body = Cell::default();
        body.uint(OP_JETTON_TRANSFER, 32).unwrap();
        body.uint(query, 64).unwrap().coins_u128(1).unwrap();
        for name in ["recipient", "response_destination"] {
            let (workchain, id) = account(name);
            body.address(workchain, &id).unwrap();
        }
        match custom {
            Some(cell) => body.uint(1, 1).unwrap().reference(cell).unwrap(),
            None => body.uint(0, 1).unwrap(),
        };
        body.coins(forwarded).unwrap().uint(0, 1).unwrap();
        sending(internal_message(wallet.0, &wallet.1, bounce, attached, Some(body)).unwrap())
            .unwrap()
    };
    let attached = JETTON_ATTACHED_NANOTONS;
    assert!(TonOrder::decode(&order(0, None, 1, attached, true)).is_ok());
    for refused in [
        order(1, None, 1, attached, true),
        order(0, Some(Cell::default()), 1, attached, true),
        order(0, None, 2, attached, true),
        order(0, None, 1, attached + 1, true),
        order(0, None, 1, attached, false),
    ] {
        assert!(TonOrder::decode(&refused).is_err());
    }
}

/// `update_multisig_params` is @ton/core's for signer sets of every shape a
/// dictionary of indices takes, and the proposal that carries one with it.
#[test]
fn parameter_orders_encode_as_ton_core_does() {
    let fixture = fixture();
    let accounts = |list: &serde_json::Value| -> Vec<TonAccount> {
        list.as_array()
            .unwrap()
            .iter()
            .map(|account| raw(account.as_str().unwrap()))
            .collect()
    };
    let vector = &fixture["parameter_order"];
    let parameters = TonParameters {
        threshold: vector["threshold"].as_u64().unwrap() as u8,
        signers: accounts(&vector["signers"]),
        proposers: accounts(&vector["proposers"]),
    };
    let order = parameters.order().unwrap();
    assert_eq!(hex::encode(order.hash_depth().0), hash(&vector["cell"]));
    assert_eq!(
        TonOrder::decode(&cell(&vector["cell"])).unwrap(),
        TonOrder::Parameters(parameters.clone())
    );
    let proposed = &vector["new_order"];
    let proposal = new_order(
        proposed["query_id"].as_u64().unwrap(),
        proposed["order_seqno"].as_u64().unwrap(),
        proposed["index"].as_u64().unwrap() as u8,
        fixture["order"]["expiration_date"].as_u64().unwrap(),
        order,
    )
    .unwrap();
    assert_eq!(hex::encode(proposal.hash_depth().0), hash(proposed));
    // The multisig's data once it executes the order reads as the order's.
    let after = MultisigData::parse(&cell(&vector["data_after"])).unwrap();
    assert_eq!(
        (after.threshold, after.signers, after.proposers),
        (
            parameters.threshold,
            parameters.signers,
            parameters.proposers
        )
    );

    let numbered = |count: u64| -> Vec<TonAccount> {
        (1..=count).map(|index| (0, [index as u8; 32])).collect()
    };
    let vectors = fixture["parameter_orders"].as_array().unwrap();
    assert_eq!(vectors.len(), 14);
    for vector in vectors {
        let count = |name: &str| vector[name].as_u64().unwrap();
        let parameters = TonParameters {
            threshold: count("threshold") as u8,
            signers: numbered(count("signer_count")),
            proposers: numbered(count("proposer_count")),
        };
        let order = parameters.order().unwrap();
        assert_eq!(
            hex::encode(order.hash_depth().0),
            vector["order_hash"].as_str().unwrap(),
            "{vector}"
        );
        assert_eq!(
            TonOrder::decode(&order).unwrap(),
            TonOrder::Parameters(parameters)
        );
    }
}

/// An order's state reads as the contract keeps it: uninitialized, then
/// with its approvals by index.
#[test]
fn order_state_reads_its_approvals() {
    let fixture = fixture();
    let multisig = raw(fixture["multisig"]["raw"].as_str().unwrap());
    let signers: Vec<TonAccount> = fixture["signers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|signer| raw(signer["raw"].as_str().unwrap()))
        .collect();
    let order = transfer(&fixture).order().unwrap();
    let mut head = Cell::default();
    head.address(multisig.0, &multisig.1)
        .unwrap()
        .uint(0, 64)
        .unwrap()
        .uint(0, 64)
        .unwrap()
        .uint(0, 64)
        .unwrap()
        .uint(5, 64)
        .unwrap();
    assert_eq!(OrderState::parse(&head, &multisig, 5).unwrap(), None);
    assert!(OrderState::parse(&head, &multisig, 6).is_err());
    let signers_cell = cell(&fixture["multisig"]["signers_cell"]);
    let mut state = head.clone();
    state
        .uint(2, 8)
        .unwrap()
        .uint(0, 1)
        .unwrap()
        .reference(signers_cell)
        .unwrap()
        .uint(0, 64)
        .unwrap()
        .uint(0, 64)
        .unwrap()
        .uint(0, 64)
        .unwrap()
        .uint(0b101, 64)
        .unwrap()
        .uint(2, 8)
        .unwrap()
        .uint(1_762_592_000, 48)
        .unwrap()
        .reference(order.clone())
        .unwrap();
    assert_eq!(
        OrderState::parse(&state, &multisig, 5).unwrap(),
        Some(OrderState {
            threshold: 2,
            sent_for_execution: false,
            signers,
            approvals: vec![0, 2],
            expiration: 1_762_592_000,
            order,
        })
    );
}

/// The multisig's code (`build/Multisig.compiled.json` of
/// multisig-contract-v2 9a4b13df, its Order code a library reference)
/// hashes to the code hash an account must carry.
#[test]
fn multisig_code_hashes_to_the_contracts() {
    let code = cell_from_boc(include_bytes!(
        "../../../tests/fixtures/ton-multisig-code.boc"
    ))
    .unwrap();
    assert_eq!(hex::encode(code.hash_depth().0), MULTISIG_CODE_HASH);
}
