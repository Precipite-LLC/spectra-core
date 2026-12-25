//! Signed EVM transactions as ethers.js signs them and viem recovers them,
//! read back from their bytes and rebuilt from the fields a node gives.
use super::{decode, rebuild};
use serde_json::Value;

fn fixture(json: &str) -> Value {
    serde_json::from_str(json).unwrap()
}

fn signed_transactions() -> Value {
    fixture(include_str!(
        "../../../tests/fixtures/evm-signed-transactions.json"
    ))
}

fn case<'a>(fixture: &'a Value, name: &str) -> &'a Value {
    fixture["transactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == name)
        .unwrap()
}

fn raw(value: &Value) -> Vec<u8> {
    hex::decode(value.as_str().unwrap().trim_start_matches("0x")).unwrap()
}

fn wei(value: &Value) -> u128 {
    value.as_str().unwrap().parse().unwrap()
}

/// Every type a wallet's send can be, legacy under EIP-155, EIP-2930,
/// EIP-1559 (a transfer, a call with an access list and a contract
/// creation) and EIP-7702, gives back its network, nonce, fees, what it
/// calls and pays, and the account viem recovers, and the fields a node
/// gives for it rebuild its exact bytes.
#[test]
fn each_type_a_wallet_sends_is_read_and_rebuilt_from_its_fields() {
    let fixture = signed_transactions();
    for name in [
        "legacy",
        "access-list",
        "eip1559",
        "eip1559-access-list",
        "eip1559-creation",
        "set-code",
        "eip1559-other-signer",
        "eip1559-op-mainnet",
        "eip1559-nonce-9",
    ] {
        let case = case(&fixture, name);
        let bytes = raw(&case["raw"]);
        let read = decode(&bytes).unwrap_or_else(|| panic!("{name} is not read"));
        assert_eq!(
            (
                read.chain_id,
                read.nonce,
                read.fees.max_fee_per_gas_wei,
                read.fees.priority_fee_wei,
                format!("0x{}", hex::encode(read.sender)),
            ),
            (
                case["chain_id"].as_u64().unwrap(),
                case["nonce"].as_u64().unwrap(),
                wei(&case["max_fee_per_gas"]),
                wei(&case["max_priority_fee_per_gas"]),
                case["sender"].as_str().unwrap().to_string(),
            ),
            "{name}"
        );
        let fields = &case["fields"];
        assert_eq!(
            (
                read.to
                    .map_or(Value::Null, |to| format!("0x{}", hex::encode(to)).into()),
                format!("0x{:x}", read.value),
                format!("0x{}", hex::encode(&read.data)),
                read.sets_code,
            ),
            (
                fields["to"].clone(),
                fields["value"].as_str().unwrap().to_string(),
                fields["input"].as_str().unwrap().to_string(),
                name == "set-code",
            ),
            "{name}"
        );
        assert_eq!(rebuild(fields), Some(bytes), "{name}");
    }
}

/// An empty access list a node leaves out of a typed transaction's fields,
/// as 0G's and some proxies' nodes do, is rebuilt as the empty list it
/// signs; one with entries is not guessed.
#[test]
fn an_empty_access_list_a_node_leaves_out_is_rebuilt() {
    let fixture = signed_transactions();
    let eip1559 = case(&fixture, "eip1559");
    let mut fields = eip1559["fields"].clone();
    fields.as_object_mut().unwrap().remove("accessList");
    assert_eq!(rebuild(&fields), Some(raw(&eip1559["raw"])));

    let creation = case(&fixture, "eip1559-creation");
    let mut fields = creation["fields"].clone();
    fields.as_object_mut().unwrap().remove("accessList");
    let rebuilt = rebuild(&fields).unwrap();
    assert_ne!(rebuilt, raw(&creation["raw"]));
}

/// Legacy transactions on networks whose chain ids take `v` past a byte,
/// an ERC-20 transfer among them, and EIP-1559 NFT transfers, as ethers.js
/// signed them for the send vectors, read the same.
#[test]
fn transactions_signed_for_the_send_vectors_are_read() {
    let legacy = fixture(include_str!(
        "../../../tests/fixtures/evm-legacy-transactions.json"
    ));
    let signer = legacy["signer"].as_str().unwrap().to_string();
    for case in legacy["transactions"].as_array().unwrap() {
        let read = decode(&raw(&case["raw"])).unwrap();
        let price = wei(&case["gas_price"]);
        assert_eq!(
            (
                read.chain_id,
                read.nonce,
                read.fees.max_fee_per_gas_wei,
                read.fees.priority_fee_wei,
                format!("0x{}", hex::encode(read.sender)),
            ),
            (
                case["chain_id"].as_u64().unwrap(),
                case["nonce"].as_u64().unwrap(),
                price,
                price,
                signer.clone(),
            ),
            "{}",
            case["name"]
        );
    }
    let nft = fixture(include_str!(
        "../../../tests/fixtures/nft-transfer-vectors.json"
    ));
    for case in [&nft["signed"]["erc721"], &nft["signed"]["erc1155"]] {
        let read = decode(&raw(&case["raw"])).unwrap();
        assert_eq!(read.nonce, case["nonce"].as_u64().unwrap());
        assert_eq!(
            format!("0x{}", hex::encode(&read.data)),
            case["data"].as_str().unwrap()
        );
        assert_eq!(read.plain_transfer(), None);
        assert_eq!(
            (read.fees.max_fee_per_gas_wei, read.fees.priority_fee_wei),
            (4_000_000_000, 2_000_000_000)
        );
        assert_eq!(
            hex::encode(read.sender),
            nft["signed"]["signer"].as_str().unwrap()[2..]
        );
    }
}

/// A legacy transaction signed without a chain id names no network, and a
/// blob transaction is no wallet's send: neither is read, nor rebuilt where
/// its type is not one read.
#[test]
fn a_transaction_naming_no_network_or_carrying_blobs_is_not_read() {
    let fixture = signed_transactions();
    let unprotected = case(&fixture, "legacy-without-chain-id");
    assert!(decode(&raw(&unprotected["raw"])).is_none());
    let blob = case(&fixture, "blob");
    assert!(decode(&raw(&blob["raw"])).is_none());
    assert_eq!(rebuild(&blob["fields"]), None);
}

/// Bytes that are not exactly one signed transaction are not read: cut
/// short, followed by more, with a field added, an integer not in its
/// shortest form, a y-parity past 1, a zero `r`, or an `s` in the upper half
/// of the curve's order, which EIP-2 refuses (the same signature's other
/// form, which recovers the same key).
#[test]
fn bytes_that_are_not_one_signed_transaction_are_not_read() {
    let fixture = signed_transactions();
    let signed = raw(&case(&fixture, "eip1559")["raw"]);
    let fields = |bytes: &[u8]| -> Vec<Vec<u8>> {
        let mut list = &bytes[1..];
        let payload = alloy_rlp::Header::decode_bytes(&mut list, true).unwrap();
        super::items(payload)
            .unwrap()
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect()
    };
    let typed = |items: &[Vec<u8>]| [vec![2], super::list(items)].concat();
    let original = fields(&signed);
    assert_eq!(typed(&original), signed);
    let altered = |index: usize, item: Vec<u8>| {
        let mut items = original.clone();
        items[index] = item;
        typed(&items)
    };
    let mut trailing = signed.clone();
    trailing.push(0);
    let mut added = original.clone();
    added.insert(9, vec![0x80]);
    // n − s, and the other y-parity: the same key's signature in the form
    // EIP-2 refuses.
    let order = num_bigint::BigUint::parse_bytes(
        b"fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141",
        16,
    )
    .unwrap();
    let s = num_bigint::BigUint::from_bytes_be(&original[11][1..]);
    let parity = if original[9] == [0x80] { 1u8 } else { 0x80 };
    let mut high = original.clone();
    high[9] = vec![parity];
    high[11] = super::string(&(order - s).to_bytes_be());
    for (what, bytes) in [
        ("cut short", signed[..signed.len() - 1].to_vec()),
        ("followed by more", trailing),
        ("a field added", typed(&added)),
        (
            "a nonce with a leading zero",
            altered(1, vec![0x82, 0x00, 0x07]),
        ),
        ("a y-parity of 2", altered(9, vec![0x02])),
        ("a zero r", altered(10, vec![0x80])),
        ("a high s", typed(&high)),
        ("no type", signed[1..].to_vec()),
        ("nothing", vec![]),
    ] {
        assert!(decode(&bytes).is_none(), "{what}");
    }
}
