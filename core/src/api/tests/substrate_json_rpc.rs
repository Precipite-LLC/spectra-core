use super::*;
use crate::send::substrate::PreparedSubstrateTransaction;
use parity_scale_codec::{Compact, Decode, Encode};
use std::sync::{Arc, Mutex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};

pub(crate) fn fixture(chain: Chain) -> &'static [u8] {
    // Each runtime's V15 metadata, as `Metadata_metadata_at_version(15)`
    // answered it at a finalized block on the network's official node in
    // `core/data/endpoints.toml`, 2026-12-12.
    match chain {
        Chain::Polkadot => {
            include_bytes!("../../../tests/fixtures/asset-hub-polkadot-metadata.scale")
        }
        Chain::PolkadotWestend => {
            include_bytes!("../../../tests/fixtures/asset-hub-westend-metadata.scale")
        }
        Chain::Bittensor => {
            include_bytes!("../../../tests/fixtures/bittensor-finney-metadata.scale")
        }
        Chain::Kusama => include_bytes!("../../../tests/fixtures/asset-hub-kusama-metadata.scale"),
        Chain::Astar => include_bytes!("../../../tests/fixtures/astar-metadata.scale"),
        _ => panic!("fixture needs a Substrate chain"),
    }
}

/// The runtime version each metadata fixture was read at: spec name, spec
/// version and transaction version.
pub(crate) fn runtime_version_fixture(chain: Chain) -> (&'static str, u32, u32) {
    match chain {
        Chain::Polkadot => ("statemint", 2_007_001, 15),
        Chain::Kusama => ("statemine", 2_007_001, 15),
        Chain::PolkadotWestend => ("westmint", 1_026_003, 16),
        Chain::Astar => ("astar", 2_602, 3),
        Chain::Bittensor => ("node-subtensor", 502, 3),
        _ => panic!("fixture needs a Substrate chain"),
    }
}

/// `state_getRuntimeVersion`'s answer for the fixture's runtime.
pub(crate) fn runtime_version_result(chain: Chain) -> Value {
    let (name, spec, transaction) = runtime_version_fixture(chain);
    json!({"specName": name, "specVersion": spec, "transactionVersion": transaction})
}

/// `Metadata_metadata_at_version(15)`'s answer for the fixture's runtime:
/// `Some(OpaqueMetadata)`.
pub(crate) fn metadata_result(chain: Chain) -> Value {
    json!(format!(
        "0x{}",
        hex::encode(Some(fixture(chain).to_vec()).encode())
    ))
}

/// The fixture's runtime as metadata `version` declares it: the types,
/// storage, constants, calls and events of its V15, laid out by
/// `frame-metadata`'s own V14 or V16.
pub(crate) fn metadata_as(chain: Chain, version: u32) -> Vec<u8> {
    use frame_metadata::v16::{EnumDeprecationInfo, ItemDeprecationInfo::NotDeprecated};
    use frame_metadata::{RuntimeMetadata, RuntimeMetadataPrefixed, v14, v16};
    let prefixed = RuntimeMetadataPrefixed::decode(&mut &fixture(chain)[..]).unwrap();
    let RuntimeMetadata::V15(metadata) = prefixed.1 else {
        panic!("fixture is not V15");
    };
    let metadata = match version {
        14 => RuntimeMetadata::V14(v14::RuntimeMetadataV14 {
            types: metadata.types,
            pallets: metadata
                .pallets
                .into_iter()
                .map(|pallet| v14::PalletMetadata {
                    name: pallet.name,
                    storage: pallet.storage,
                    calls: pallet.calls,
                    event: pallet.event,
                    constants: pallet.constants,
                    error: pallet.error,
                    index: pallet.index,
                })
                .collect(),
            extrinsic: v14::ExtrinsicMetadata {
                ty: 0.into(),
                version: 4,
                signed_extensions: Vec::new(),
            },
            ty: 0.into(),
        }),
        15 => return fixture(chain).to_vec(),
        16 => RuntimeMetadata::V16(v16::RuntimeMetadataV16 {
            types: metadata.types,
            pallets: metadata
                .pallets
                .into_iter()
                .map(|pallet| v16::PalletMetadata {
                    name: pallet.name,
                    storage: pallet.storage.map(|storage| v16::PalletStorageMetadata {
                        prefix: storage.prefix,
                        entries: storage
                            .entries
                            .into_iter()
                            .map(|entry| v16::StorageEntryMetadata {
                                name: entry.name,
                                modifier: entry.modifier,
                                ty: entry.ty,
                                default: entry.default,
                                docs: entry.docs,
                                deprecation_info: NotDeprecated,
                            })
                            .collect(),
                    }),
                    calls: pallet.calls.map(|calls| v16::PalletCallMetadata {
                        ty: calls.ty,
                        deprecation_info: EnumDeprecationInfo::nothing_deprecated(),
                    }),
                    event: pallet.event.map(|event| v16::PalletEventMetadata {
                        ty: event.ty,
                        deprecation_info: EnumDeprecationInfo::nothing_deprecated(),
                    }),
                    constants: pallet
                        .constants
                        .into_iter()
                        .map(|constant| v16::PalletConstantMetadata {
                            name: constant.name,
                            ty: constant.ty,
                            value: constant.value,
                            docs: constant.docs,
                            deprecation_info: NotDeprecated,
                        })
                        .collect(),
                    error: pallet.error.map(|error| v16::PalletErrorMetadata {
                        ty: error.ty,
                        deprecation_info: EnumDeprecationInfo::nothing_deprecated(),
                    }),
                    associated_types: Vec::new(),
                    view_functions: Vec::new(),
                    index: pallet.index,
                    docs: pallet.docs,
                    deprecation_info: NotDeprecated,
                })
                .collect(),
            extrinsic: v16::ExtrinsicMetadata {
                versions: vec![4],
                address_ty: metadata.extrinsic.address_ty,
                call_ty: metadata.extrinsic.call_ty,
                signature_ty: metadata.extrinsic.signature_ty,
                transaction_extensions_by_version: Default::default(),
                transaction_extensions: Vec::new(),
            },
            apis: Vec::new(),
            outer_enums: metadata.outer_enums,
            custom: metadata.custom,
        }),
        _ => panic!("no metadata version {version}"),
    };
    RuntimeMetadataPrefixed(frame_metadata::META_RESERVED, metadata).encode()
}

/// [`metadata_result`] of the same runtime naming itself `name` at version
/// `spec` in its `System::Version`, `sp_version::RuntimeVersion`'s SCALE
/// layout, as after a runtime upgrade.
pub(crate) fn metadata_result_naming(chain: Chain, name: &str, spec: u32) -> Value {
    type Version = (String, String, u32, u32, u32, Vec<([u8; 8], u32)>, u32, u8);
    if (name, spec)
        == (
            runtime_version_fixture(chain).0,
            runtime_version_fixture(chain).1,
        )
    {
        return metadata_result(chain);
    }
    let mut prefixed =
        frame_metadata::RuntimeMetadataPrefixed::decode(&mut &fixture(chain)[..]).unwrap();
    let frame_metadata::RuntimeMetadata::V15(metadata) = &mut prefixed.1 else {
        panic!("fixture is not V15");
    };
    let constant = metadata
        .pallets
        .iter_mut()
        .find(|pallet| pallet.name == "System")
        .and_then(|system| system.constants.iter_mut().find(|c| c.name == "Version"))
        .unwrap();
    let mut version = Version::decode(&mut constant.value.as_slice()).unwrap();
    (version.0, version.3) = (name.into(), spec);
    constant.value = version.encode();
    json!(format!(
        "0x{}",
        hex::encode(Some(prefixed.encode()).encode())
    ))
}

/// Whether a `state_call` asks for V15 metadata, as `metadata_at` does.
pub(crate) fn asks_for_metadata(body: &Value) -> bool {
    body["method"] == "state_call"
        && body["params"][0] == "Metadata_metadata_at_version"
        && body["params"][1] == "0x0f000000"
}

/// How many times `server` has been asked for V15 metadata.
pub(crate) async fn metadata_reads(server: &MockServer) -> usize {
    let requests = server.received_requests().await.unwrap();
    requests
        .iter()
        .filter(|request| asks_for_metadata(&serde_json::from_slice(&request.body).unwrap()))
        .count()
}

/// The metadata hash @polkadot-api/merkleize-metadata computes for the
/// fixture's runtime (`substrate-metadata-hashes.json`).
pub(crate) fn independent_metadata_hash(chain: Chain) -> [u8; 32] {
    let hashes: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/substrate-metadata-hashes.json"
    ))
    .unwrap();
    decode_hex(hashes[chain.str_id()]["metadataHash"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap()
}

pub(crate) fn runtime_fixture(chain: Chain) -> SubstrateRuntime {
    let metadata = metadata::Metadata::decode(fixture(chain)).unwrap();
    let (transfer_pallet, transfer_call, existential_deposit, extensions, block_hash_count) =
        metadata.contract(chain).unwrap();
    let (spec_name, spec_version, transaction_version) = runtime_version_fixture(chain);
    SubstrateRuntime {
        spec_version,
        transaction_version,
        genesis_hash: chain.substrate_genesis_hash().unwrap().into(),
        metadata_hash: metadata
            .metadata_hash(chain, spec_name, spec_version)
            .unwrap(),
        transfer_pallet,
        transfer_call,
        existential_deposit,
        extensions,
        block_hash_count,
    }
}

#[derive(Clone)]
struct State {
    genesis: String,
    nonce: u64,
    fee: u128,
    free: u128,
    /// The best block's number, its hash `0x22` × 32.
    best: u64,
    /// The finalized head's number, its hash `0x11` × 32.
    finalized: u64,
    /// `state_getRuntimeVersion`'s answer.
    version: Value,
    /// The metadata versions the runtime API serves; with none it has no
    /// such API, and `state_getMetadata` answers V14 either way.
    serves: Vec<u32>,
}

/// The finalized head's hash in `node`.
const FINALIZED: [u8; 32] = [0x11; 32];

async fn node(chain: Chain) -> (SubstrateClient, Arc<Mutex<State>>, MockServer) {
    let state = Arc::new(Mutex::new(State {
        genesis: chain.substrate_genesis_hash().unwrap().into(),
        nonce: 7,
        fee: 8_758_355,
        free: 100_000_000_000,
        best: 100,
        finalized: 100,
        version: runtime_version_result(chain),
        serves: vec![14, 15, 16],
    }));
    let server = MockServer::start().await;
    let copy = state.clone();
    Mock::given(method("POST"))
        .respond_with(move |request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let live = copy.lock().unwrap();
            let scale = |bytes: Vec<u8>| json!(format!("0x{}", hex::encode(bytes)));
            let result = match body["method"].as_str().unwrap() {
                "chain_getBlockHash" if body["params"][0] == 0 => json!(live.genesis),
                "chain_getBlockHash" => json!(format!("0x{}", "22".repeat(32))),
                "chain_getFinalizedHead" => json!(format!("0x{}", hex::encode(FINALIZED))),
                "chain_getHeader" => {
                    let number = if body["params"][0] == format!("0x{}", hex::encode(FINALIZED)) {
                        live.finalized
                    } else {
                        live.best
                    };
                    json!({"number": format!("{number:#x}")})
                }
                "state_call" if live.serves.is_empty() => {
                    let error = json!({"code": -32000, "message": "Exported method is not found"});
                    return ResponseTemplate::new(200)
                        .set_body_json(json!({"jsonrpc":"2.0","id":1,"error":error}));
                }
                "state_call" if body["params"][0] == "Metadata_metadata_versions" => {
                    scale(live.serves.encode())
                }
                "state_call" if body["params"][0] == "Metadata_metadata_at_version" => {
                    let argument = decode_hex(body["params"][1].as_str().unwrap()).unwrap();
                    let version = u32::decode(&mut argument.as_slice()).unwrap();
                    let served = live.serves.contains(&version);
                    scale(served.then(|| metadata_as(chain, version)).encode())
                }
                "state_getMetadata" => scale(metadata_as(chain, 14)),
                "state_getRuntimeVersion" => live.version.clone(),
                "system_accountNextIndex" => json!(live.nonce),
                "payment_queryInfo" => json!({"partialFee":live.fee.to_string()}),
                "state_getStorage" => {
                    let mut bytes = vec![0; 16];
                    let width = chain.substrate_balance_bytes().unwrap();
                    bytes.extend(&live.free.to_le_bytes()[..width]);
                    bytes.extend(vec![0; 2 * width + 16]);
                    json!(format!("0x{}", hex::encode(bytes)))
                }
                method => panic!("unexpected RPC {method}"),
            };
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc":"2.0","id":1,"result":result}))
        })
        .mount(&server)
        .await;
    (
        SubstrateClient::new(Arc::new(vec![server.uri()])),
        state,
        server,
    )
}

#[test]
fn live_metadata_contracts_select_asset_hub_calls_and_deposits() {
    for (chain, ed) in [
        (Chain::Polkadot, 100_000_000),
        (Chain::PolkadotWestend, 1_000_000_000),
    ] {
        let runtime = runtime_fixture(chain);
        assert_eq!((runtime.transfer_pallet, runtime.transfer_call), (10, 3));
        assert_eq!(runtime.existential_deposit, ed);
        assert!(
            runtime
                .extensions
                .contains(&SubstrateExtension::MetadataHash)
        );
    }
}

/// Each runtime's metadata names the runtime it was read from in
/// `System::Version`, and a node stating another name, spec version or
/// transaction version than the metadata it serves is refused before
/// anything is built or its hash computed.
#[tokio::test]
async fn a_runtime_version_its_metadata_does_not_name_is_refused() {
    for chain in Chain::all().filter(|chain| chain.is_substrate()) {
        let (name, spec, transaction) = runtime_version_fixture(chain);
        assert_eq!(
            metadata::Metadata::decode(fixture(chain))
                .unwrap()
                .runtime_version()
                .unwrap(),
            (name.to_string(), spec, transaction),
            "{chain:?}"
        );
    }
    let (client, live, _server) = node(Chain::Polkadot).await;
    let sender = crate::derivation::primitives::encode_ss58(&[7; 32], 0);
    for (field, value) in [
        ("specName", json!("statemine")),
        ("specVersion", json!(2_007_002)),
        ("transactionVersion", json!(16)),
    ] {
        let stated = runtime_version_result(Chain::Polkadot);
        live.lock().unwrap().version = stated.clone();
        live.lock().unwrap().version[field] = value;
        let error = crate::send::substrate::prepare_transfer(
            &client,
            Chain::Polkadot,
            &sender,
            &sender,
            10_000_000_000,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("Substrate runtime version does not match its metadata"),
            "{field}: {error}"
        );
        live.lock().unwrap().version = stated;
    }
}

#[tokio::test]
async fn wrong_relay_genesis_is_refused_before_balance_or_nonce() {
    for chain in Chain::all().filter(|chain| chain.is_substrate()) {
        let (client, live, server) = node(chain).await;
        live.lock().unwrap().genesis =
            "0x91b171bb158e2d3848fa23a9f1c25182fb8e20313b2c1eb49219da7a70ce90c3".into();
        assert!(
            client
                .fetch_balance(chain, &[0; 32])
                .await
                .unwrap_err()
                .to_string()
                .contains("wrong Substrate")
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(
            |r| serde_json::from_slice::<Value>(&r.body).unwrap()["method"] == "chain_getBlockHash"
        ));
    }
}

/// A balance and the runtime's existential deposit are read by whichever
/// stable metadata a runtime serves: V15, V16 or V14 through the runtime
/// API, or `state_getMetadata` where it has no such API. What is signed is
/// laid out by V15, so without it nothing is built.
#[tokio::test]
async fn a_balance_needs_no_v15_metadata_and_a_transfer_does() {
    for chain in [Chain::Polkadot, Chain::Bittensor] {
        let (client, live, _server) = node(chain).await;
        let deposit = runtime_fixture(chain).existential_deposit;
        let prefix = chain.substrate().unwrap().ss58_prefix;
        let sender = crate::derivation::primitives::encode_ss58(&[7; 32], prefix);
        for serves in [vec![14, 15, 16], vec![14, 16], vec![14], Vec::new()] {
            live.lock().unwrap().serves = serves.clone();
            let (balance, stated) = client
                .fetch_balance_and_deposit(chain, &[7; 32])
                .await
                .unwrap_or_else(|error| panic!("{chain} {serves:?}: {error}"));
            assert_eq!(
                (balance.free, stated),
                (100_000_000_000, deposit),
                "{chain} {serves:?}"
            );
            assert_eq!(
                client.fetch_balance(chain, &[7; 32]).await.unwrap(),
                balance
            );
            let built = crate::send::substrate::prepare_transfer(
                &client,
                chain,
                &sender,
                &sender,
                10_000_000_000,
            )
            .await;
            assert_eq!(built.is_ok(), serves.contains(&15), "{chain} {serves:?}");
        }
    }
}

#[tokio::test]
async fn asset_hub_signing_uses_genesis_and_all_current_extensions_and_rechecks_funds() {
    let (client, live, _server) = node(Chain::Polkadot).await;
    let key = [7u8; 32];
    let pair = schnorrkel::MiniSecretKey::from_bytes(&key)
        .unwrap()
        .expand_to_keypair(schnorrkel::ExpansionMode::Ed25519);
    let sender = crate::derivation::primitives::encode_ss58(&pair.public.to_bytes(), 0);
    let prepared = crate::send::substrate::prepare_transfer(
        &client,
        Chain::Polkadot,
        &sender,
        &sender,
        10_000_000_000,
    )
    .await
    .unwrap();
    let raw = prepared.sign(&key, &pair.public.to_bytes()).unwrap();
    let mut bytes = raw.as_slice();
    let length = Compact::<u32>::decode(&mut bytes).unwrap().0 as usize;
    assert_eq!(length, bytes.len());
    assert_eq!(&bytes[..2], &[0x84, 0]);
    assert_eq!(bytes[2..34], pair.public.to_bytes());
    assert_eq!(bytes[34], 1);
    let signature = schnorrkel::Signature::from_bytes(&bytes[35..99]).unwrap();
    let mut expected = vec![10, 3, 0];
    expected.extend(pair.public.to_bytes());
    expected.extend(Compact(10_000_000_000u128).encode());
    // Mortal for 512 blocks from block 100, as polkadot.js encodes it
    // (`substrate-transfers.json`'s `eras`); nonce 7, zero tip, None asset,
    // metadata hash enabled.
    expected.extend([0x48, 0x06, 28, 0, 0, 1]);
    expected.extend(2_007_001u32.to_le_bytes());
    expected.extend(15u32.to_le_bytes());
    let genesis = hex::decode(
        Chain::Polkadot
            .substrate_genesis_hash()
            .unwrap()
            .trim_start_matches("0x"),
    )
    .unwrap();
    expected.extend(&genesis);
    expected.extend(FINALIZED); // the era's birth block
    expected.push(1); // Some(metadata hash)
    expected.extend(independent_metadata_hash(Chain::Polkadot));
    assert_eq!(prepared.signing_payload().unwrap(), expected);
    pair.public
        .verify_simple(b"substrate", &expected, &signature)
        .unwrap();
    let uniform = schnorrkel::MiniSecretKey::from_bytes(&key)
        .unwrap()
        .expand_to_keypair(schnorrkel::ExpansionMode::Uniform);
    let mut uniform_prepared = prepared.clone();
    uniform_prepared.sender = uniform.public.to_bytes();
    let uniform_raw = uniform_prepared
        .sign(&key, &uniform.public.to_bytes())
        .unwrap();
    let (_, uniform_body) = {
        let mut body = uniform_raw.as_slice();
        let length = Compact::<u32>::decode(&mut body).unwrap();
        (length, body)
    };
    let signature = schnorrkel::Signature::from_bytes(&uniform_body[35..99]).unwrap();
    uniform
        .public
        .verify_simple(
            b"substrate",
            &uniform_prepared.signing_payload().unwrap(),
            &signature,
        )
        .unwrap();
    assert_eq!(&bytes[99..105], &[0x48, 0x06, 28, 0, 0, 1]);
    assert!(prepared.sign(&[8; 32], &pair.public.to_bytes()).is_err());
    // A soft junction's 64-byte expanded key signs as its own account, and
    // as no other.
    let (soft, _) = crate::derivation::substrate_path::derive(
        &key,
        schnorrkel::ExpansionMode::Ed25519,
        &crate::derivation::substrate_path::parse("//polkadot/0").unwrap(),
    )
    .unwrap();
    let soft_public = soft.to_public().to_bytes();
    let mut soft_prepared = prepared.clone();
    soft_prepared.sender = soft_public;
    let soft_raw = soft_prepared.sign(&soft.to_bytes(), &soft_public).unwrap();
    let mut soft_body = soft_raw.as_slice();
    Compact::<u32>::decode(&mut soft_body).unwrap();
    assert_eq!(soft_body[2..34], soft_public);
    schnorrkel::PublicKey::from_bytes(&soft_public)
        .unwrap()
        .verify_simple(
            b"substrate",
            &soft_prepared.signing_payload().unwrap(),
            &schnorrkel::Signature::from_bytes(&soft_body[35..99]).unwrap(),
        )
        .unwrap();
    assert!(
        prepared
            .sign(&soft.to_bytes(), &pair.public.to_bytes())
            .is_err()
    );
    prepared
        .validate_for_signing(&client, Chain::Polkadot, &sender)
        .await
        .unwrap();
    live.lock().unwrap().fee += 1;
    assert!(
        prepared
            .validate_for_signing(&client, Chain::Polkadot, &sender)
            .await
            .unwrap_err()
            .to_string()
            .contains("fee increased")
    );
    live.lock().unwrap().fee -= 1;
    live.lock().unwrap().free =
        prepared.amount + prepared.fee + prepared.runtime.existential_deposit - 1;
    assert!(
        prepared
            .validate_for_signing(&client, Chain::Polkadot, &sender)
            .await
            .unwrap_err()
            .to_string()
            .contains("Insufficient")
    );
    live.lock().unwrap().nonce = u64::from(u32::MAX) + 1;
    assert!(client.fetch_nonce(&sender).await.is_err());
    live.lock().unwrap().nonce = 7;
    live.lock().unwrap().free = 1u128 << 100;
    let large = crate::send::substrate::prepare_transfer(
        &client,
        Chain::Polkadot,
        &sender,
        &sender,
        u128::from(u64::MAX) + 1,
    )
    .await
    .unwrap();
    let payload = large.signing_payload().unwrap();
    let mut encoded_amount = &payload[35..];
    assert_eq!(
        Compact::<u128>::decode(&mut encoded_amount).unwrap().0,
        u128::from(u64::MAX) + 1
    );
}

/// A transaction is born at the finalized head, whose hash it signs, and
/// lives 512 blocks from it: signing it is refused, and so is submitting
/// its signature, once the node's next block is past its last valid block,
/// and none is built while finality is a whole era behind. A runtime
/// keeping fewer block hashes gets the longest era they cover, and one
/// keeping fewer than the shortest era gets none.
#[tokio::test]
async fn a_transaction_lives_one_era_from_the_finalized_head() {
    let (client, live, _server) = node(Chain::Polkadot).await;
    let key = [7u8; 32];
    let public = schnorrkel::MiniSecretKey::from_bytes(&key)
        .unwrap()
        .expand_to_keypair(schnorrkel::ExpansionMode::Ed25519)
        .public
        .to_bytes();
    let sender = crate::derivation::primitives::encode_ss58(&public, 0);
    live.lock().unwrap().best = 103;
    let prepared = crate::send::substrate::prepare_transfer(
        &client,
        Chain::Polkadot,
        &sender,
        &sender,
        10_000_000_000,
    )
    .await
    .unwrap();
    assert_eq!(
        (
            prepared.finalized_number,
            prepared.finalized_hash,
            prepared.era_period,
            prepared.last_valid_block()
        ),
        (100, FINALIZED, 512, 611)
    );
    // The next block, 611, is the last that can hold it.
    live.lock().unwrap().best = 610;
    prepared
        .validate_for_signing(&client, Chain::Polkadot, &sender)
        .await
        .unwrap();
    prepared
        .validate_for_submission(&client, Chain::Polkadot)
        .await
        .unwrap();
    live.lock().unwrap().best = 611;
    let error = prepared
        .validate_for_signing(&client, Chain::Polkadot, &sender)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("Substrate transaction expired; build and review again"),
        "{error}"
    );
    let error = prepared
        .validate_for_submission(&client, Chain::Polkadot)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("Signed transaction expired"), "{error}");
    // Finality 511 blocks behind leaves nothing to build.
    let error = crate::send::substrate::prepare_transfer(
        &client,
        Chain::Polkadot,
        &sender,
        &sender,
        10_000_000_000,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("Substrate finality has stalled"), "{error}");
    live.lock().unwrap().best = 103;
    let mut context = client
        .pinned_runtime(Chain::Polkadot)
        .await
        .unwrap()
        .context;
    context.runtime.block_hash_count = 300;
    let short =
        PreparedSubstrateTransaction::new(&context, public, vec![10, 3], 7, 0, None).unwrap();
    assert_eq!(short.era_period, 256);
    context.runtime.block_hash_count = 3;
    assert!(PreparedSubstrateTransaction::new(&context, public, vec![10, 3], 7, 0, None).is_err());
}

#[test]
fn keep_alive_reductions_follow_runtime_freeze_and_reserve_rules() {
    let balance = SubstrateBalance {
        free: 100,
        reserved: 10,
        frozen: 40,
    };
    assert_eq!(balance.keep_alive_spendable(20), 70);
    assert_eq!(balance.keep_alive_spendable(50), 50);
    let prepared = PreparedSubstrateTransaction {
        runtime: runtime_fixture(Chain::PolkadotWestend),
        sender: [0; 32],
        call_data: crate::send::substrate::native_transfer_call(
            &runtime_fixture(Chain::PolkadotWestend),
            &[1; 32],
            u128::MAX,
        ),
        nonce: u32::MAX,
        amount: u128::MAX,
        asset: None,
        fee: 1,
        finalized_number: 0,
        finalized_hash: [0; 32],
        era_period: 512,
    };
    assert!(!prepared.fee_extrinsic().unwrap().is_empty());
}

#[tokio::test]
async fn finney_signing_uses_runtime_call_extensions_and_balance_width() {
    let (client, live, _server) = node(Chain::Bittensor).await;
    let key = [7u8; 32];
    let pair = schnorrkel::MiniSecretKey::from_bytes(&key)
        .unwrap()
        .expand_to_keypair(schnorrkel::ExpansionMode::Ed25519);
    let sender = crate::derivation::primitives::encode_ss58(&pair.public.to_bytes(), 42);
    let prepared = crate::send::substrate::prepare_transfer(
        &client,
        Chain::Bittensor,
        &sender,
        &sender,
        1_000_000_000,
    )
    .await
    .unwrap();
    assert_eq!(prepared.runtime.existential_deposit, 500);
    let raw = prepared.sign(&key, &pair.public.to_bytes()).unwrap();
    let mut body = raw.as_slice();
    let length = Compact::<u32>::decode(&mut body).unwrap().0 as usize;
    assert_eq!(length, body.len());
    assert_eq!(&body[99..107], &[0x48, 0x06, 28, 0, 1, 5, 3, 0]); // era, nonce, tip, metadata mode, call
    let payload = prepared.signing_payload().unwrap();
    pair.public
        .verify_simple(
            b"substrate",
            &payload,
            &schnorrkel::Signature::from_bytes(&body[35..99]).unwrap(),
        )
        .unwrap();
    // Some(metadata hash) ends AdditionalSigned.
    assert_eq!(payload[payload.len() - 33], 1);
    assert_eq!(
        payload[payload.len() - 32..],
        independent_metadata_hash(Chain::Bittensor)
    );
    prepared
        .validate_for_submission(&client, Chain::Bittensor)
        .await
        .unwrap();
    live.lock().unwrap().fee += 1;
    assert!(
        prepared
            .validate_for_submission(&client, Chain::Bittensor)
            .await
            .is_err()
    );
    live.lock().unwrap().genesis = Chain::Polkadot.substrate_genesis_hash().unwrap().into();
    assert!(
        client
            .pinned_runtime(Chain::Bittensor)
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("wrong Substrate")
    );
    assert!(
        crate::send::substrate::prepare_transfer(
            &client,
            Chain::Bittensor,
            &sender,
            &sender,
            u128::from(u64::MAX) + 1
        )
        .await
        .is_err()
    );
}

mod account_tests {
    use super::*;

    /// `record`, a `System.Account` record, as `chain`'s runtime lays it out.
    fn balance(chain: Chain, record: &[u8]) -> Result<SubstrateBalance, ApiError> {
        let layout = metadata::Layout::decode(fixture(chain))?;
        layout.check_account(chain)?;
        SubstrateBalance::read(&layout.decode_storage("System", "Account", record)?)
    }

    /// The key a status read makes without metadata is the one every
    /// runtime's own hashers make.
    #[test]
    fn the_account_key_is_the_one_each_runtime_declares() {
        for chain in Chain::all().filter(|chain| chain.is_substrate()) {
            let layout = metadata::Layout::decode(fixture(chain)).unwrap();
            assert_eq!(
                layout.storage_key("System", "Account", &[7; 32]).unwrap(),
                system_account_key(&[7; 32]),
                "{chain}"
            );
        }
    }

    /// Records read from `rpc.polkadot.io` (the treasury, `u128` balances)
    /// and `entrypoint-finney.opentensor.ai` (`u64` balances), 2026-09-29.
    #[test]
    fn account_records_decode_at_each_chains_balance_width() {
        let treasury: [u8; 32] =
            hex::decode("6d6f646c70792f74727372790000000000000000000000000000000000000000")
                .unwrap()
                .try_into()
                .unwrap();
        assert_eq!(
            system_account_key(&treasury),
            "0x26aa394eea5630e07c48ae0c9558cef7b99d880ec681799c0cf30e8886371da95ecffd7b6c0f78751baa9d281e0bfa3a6d6f646c70792f74727372790000000000000000000000000000000000000000"
        );
        let polkadot = hex::decode("000000000000000001000000000000001a8ea401a31900000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000080").unwrap();
        assert_eq!(
            balance(Chain::Polkadot, &polkadot).unwrap(),
            SubstrateBalance {
                free: 28_187_897_925_146,
                reserved: 0,
                frozen: 0
            }
        );
        let bittensor = hex::decode("88ff1000000000000100000000000000a006fe05000000000000000000000000000000000000000000000000000000000000000000000080").unwrap();
        assert_eq!(
            balance(Chain::Bittensor, &bittensor).unwrap(),
            SubstrateBalance {
                free: 100_533_920,
                reserved: 0,
                frozen: 0
            }
        );
        // Read at the wrong width, either record is refused, not misread.
        assert!(balance(Chain::Bittensor, &polkadot).is_err());
        assert!(balance(Chain::Polkadot, &bittensor).is_err());
        // The nonce a status read takes from its place, the same way.
        assert_eq!(account_nonce(&polkadot, 16).unwrap(), 0);
        assert_eq!(account_nonce(&bittensor, 8).unwrap(), 1_113_992);
        assert!(account_nonce(&polkadot, 8).is_err());
        assert!(account_nonce(&bittensor, 16).is_err());
    }

    /// The treasury's records read at one finalized block from every
    /// configured Kusama Asset Hub and Astar endpoint on 2026-11-24, which
    /// all answered these bytes; both networks hold `u128` balances.
    #[test]
    fn kusama_and_astar_records_decode_at_u128() {
        let kusama = hex::decode("00000000010000000100000001000000ec25ba5a6621e60d0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000080").unwrap();
        let astar = hex::decode("00000000000000000100000018000000d47a5540c1c4f177c73afc0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000080").unwrap();
        for (chain, record, free) in [
            (Chain::Kusama, &kusama, 1_001_524_690_629_043_692u128),
            (Chain::Astar, &astar, 304_926_883_343_869_153_836_890_836),
        ] {
            assert_eq!(
                balance(chain, record).unwrap(),
                SubstrateBalance {
                    free,
                    reserved: 0,
                    frozen: 0
                },
                "{chain}"
            );
            assert!(balance(Chain::Bittensor, record).is_err());
        }
    }

    #[test]
    fn frozen_funds_beyond_the_reserve_are_not_transferable() {
        let staked = SubstrateBalance {
            free: 100,
            reserved: 10,
            frozen: 40,
        };
        assert_eq!(staked.transferable(), 70);
        let covered = SubstrateBalance {
            free: 100,
            reserved: 50,
            frozen: 40,
        };
        assert_eq!(covered.transferable(), 100);
    }
}
