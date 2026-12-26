use super::*;

fn reseal(stored: &mut StoredSend) {
    stored.view.prepared_fields =
        crate::send::prepared_fields::prepared_fields(&stored.prepared).unwrap();
    stored.view.review_digest = stored.digest().unwrap();
}

mod nft_tests {
    use super::*;
    use crate::registry::NftStandard;

    const OWNER: &str = "0x1111111111111111111111111111111111111111";
    const RECIPIENT: &str = "0x2222222222222222222222222222222222222222";
    const CONTRACT: &str = "0x3333333333333333333333333333333333333333";

    /// A stored NFT transfer exactly as `build_nft_transfer` stores one.
    fn transfer(standard: NftStandard, token_id: &str, quantity: &str) -> StoredSend {
        let prepared = PreparedPayload::Evm(crate::send::evm::PreparedEvmTransaction {
            chain_id: 1,
            nonce: 7,
            max_fee_per_gas: 3,
            max_priority_fee_per_gas: 1,
            gas_limit: 90_000,
            to: CONTRACT.into(),
            value_wei: 0,
            data: crate::send::evm::encode_nft_transfer(
                standard, OWNER, RECIPIENT, token_id, quantity,
            )
            .unwrap(),
            access_list: vec![],
            additional_fee_wei: 0,
        });
        let mut stored = StoredSend {
            view: SendArtifact {
                id: "nft".into(),
                revision: 0,
                stage: SendStage::Prepared,
                wallet_id: "wallet".into(),
                chain_id: crate::registry::Chain::Ethereum,
                sender: OWNER.into(),
                recipient: RECIPIENT.into(),
                amount: quantity.into(),
                asset: CONTRACT.into(),
                symbol: "APE".into(),
                staking: None,
                operation: Some(WalletOperation::TransferNft {
                    contract: CONTRACT.into(),
                    standard,
                    token_id: token_id.into(),
                    quantity: quantity.into(),
                    collection: "Apes".into(),
                }),
                created_at: 1.0,
                review_digest: String::new(),
                review: SendArtifactReview {
                    network_fee: Some(NetworkFee {
                        amount: "0.00000000000027".into(),
                        bound: FeeBound::AtMost,
                        value: None,
                        ceiling: None,
                    }),
                    ..SendArtifactReview::default()
                },
                prepared_fields: Vec::new(),
                signing_payload_hex: String::new(),
                signed_payload: None,
                transaction_hash: None,
                attempts: vec![],
                selected_endpoints: vec![],
                memo: None,
                additional_payments: Vec::new(),
            },
            request: crate::send::SendExecutionRequest {
                chain_id: crate::registry::Chain::Ethereum,
                wallet_id: "wallet".into(),
                to_address: RECIPIENT.into(),
                amount_str: quantity.into(),
                contract_address: None,
                token_standard: None,
                token_decimals: None,
                fee_rate_svb: None,
                fee_sat: None,
                gas_budget: None,
                fee_amount: None,
                evm_overrides: None,
                memo: None,
                coins: Vec::new(),
                additional_payments: Vec::new(),
                fee_priority: None,
                expires_at: None,
                references: Vec::new(),
            },
            prepared,
            submission: None,
            icp_staking_receipts: vec![],
        };
        reseal(&mut stored);
        stored
    }

    /// Building an operation again replaces the draft it was, and nothing
    /// else of the wallet's.
    #[test]
    fn an_operation_built_again_replaces_its_draft() {
        let db = crate::wallet_db::WalletDatabase::new(":memory:");
        for (id, token) in [("first", "1"), ("other", "2"), ("again", "1")] {
            let mut stored = transfer(NftStandard::Erc721, token, "1");
            stored.view.id = id.into();
            reseal(&mut stored);
            crate::wallet_db::send_save(&db, &stored, &[]).unwrap();
        }
        let kept: Vec<String> = crate::wallet_db::send_list(&db)
            .unwrap()
            .into_iter()
            .map(|stored| stored.view.id)
            .collect();
        assert_eq!(kept, ["again", "other"]);
    }

    /// A row's prepared fields are its typed content's, whatever the row
    /// says of them: a row written with none, with others, or before they
    /// were rows at all loads with the content's own.
    #[test]
    fn a_stored_row_s_prepared_fields_are_derived_from_its_content() {
        let stored = transfer(NftStandard::Erc721, "7", "1");
        let derived = stored.view.prepared_fields.clone();
        assert!(
            derived
                .iter()
                .any(|field| field.name == "gas_limit" && field.value == "90000")
        );
        let mut row = serde_json::to_value(&stored).unwrap();
        for written in [
            serde_json::json!([]),
            serde_json::json!([{"name": "gas_limit", "value": "1"}]),
        ] {
            row["view"]["prepared_fields"] = written;
            let loaded = StoredSend::decode(&row.to_string()).unwrap();
            assert_eq!(loaded.view.prepared_fields, derived);
            loaded.validate().unwrap();
        }
        let view = row["view"].as_object_mut().unwrap();
        view.remove("prepared_fields");
        view.insert("prepared_details".into(), "{\"Evm\": {}}".into());
        assert_eq!(
            StoredSend::decode(&row.to_string())
                .unwrap()
                .view
                .prepared_fields,
            derived
        );
    }

    /// What a tamperer with the database would do after an edit: make the
    /// stored artifact consistent with itself again.
    fn evm(stored: &mut StoredSend) -> &mut crate::send::evm::PreparedEvmTransaction {
        match &mut stored.prepared {
            PreparedPayload::Evm(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    fn operation(stored: &mut StoredSend) -> (&mut String, &mut String) {
        match stored.view.operation.as_mut().unwrap() {
            WalletOperation::TransferNft {
                token_id, quantity, ..
            } => (token_id, quantity),
            _ => unreachable!(),
        }
    }

    /// An NFT transfer signs exactly the reviewed call: the collection's
    /// `safeTransferFrom` of that token and quantity, from the wallet to the
    /// reviewed recipient, with no value. Any other call under its name, even
    /// one consistent with itself, is refused.
    #[test]
    fn only_the_reviewed_transfer_is_signed() {
        for (standard, id, quantity) in [
            (NftStandard::Erc721, "1234", "1"),
            (NftStandard::Erc1155, "7", "3"),
        ] {
            transfer(standard, id, quantity).validate().unwrap();
            let tampers: Vec<(&str, Box<dyn Fn(&mut StoredSend)>)> = vec![
                (
                    "another token",
                    Box::new(|s| *operation(s).0 = "1235".into()),
                ),
                (
                    "another collection",
                    Box::new(|s| evm(s).to = RECIPIENT.into()),
                ),
                ("ether attached", Box::new(|s| evm(s).value_wei = 1)),
                (
                    "another call",
                    Box::new(|s| {
                        evm(s).data = crate::send::evm::encode_erc20_transfer(RECIPIENT, 1).unwrap()
                    }),
                ),
                (
                    "another recipient",
                    Box::new(|s| {
                        s.view.recipient = CONTRACT.into();
                        s.request.to_address = CONTRACT.into();
                    }),
                ),
                ("another fee", Box::new(|s| evm(s).max_fee_per_gas = 4)),
            ];
            for (what, tamper) in tampers {
                let mut stored = transfer(standard, id, quantity);
                tamper(&mut stored);
                reseal(&mut stored);
                let error = stored.validate().unwrap_err().to_string();
                assert!(error.contains("operation was altered"), "{what}: {error}");
            }
            // The amount on screen is the quantity in the call.
            let mut stored = transfer(standard, id, quantity);
            stored.view.amount = "2".into();
            stored.request.amount_str = "2".into();
            reseal(&mut stored);
            assert!(stored.validate().is_err());
            // An operation dropped from the artifact leaves an NFT call unnamed:
            // the digest that bound it fails.
            let mut stored = transfer(standard, id, quantity);
            stored.view.operation = None;
            assert!(stored.validate().is_err());
        }
        // An ERC-721 transfer is one token: a quantity of two encodes no call.
        let mut stored = transfer(NftStandard::Erc721, "1", "1");
        *operation(&mut stored).1 = "2".into();
        stored.view.amount = "2".into();
        stored.request.amount_str = "2".into();
        reseal(&mut stored);
        assert!(stored.validate().is_err());
    }

    const ME: &str = "addr1qx2kd28nq8ac5prwg32hhvudlwggpgfp8utlyqxu6wqgz62f79qsdmm5dsknt9ecr5w468r9ey0fxwkdrwh08ly3tu9sy0f4qd";
    const THEM: &str = "addr1q8zup8m9ue3p98kxlxl9q8rnyan8hw3ul282tsl9s326dfj088lvedv4zckcj24arcpasr0gua4c5gq4zw2rpcpjk2lq8cmd9l";
    const POLICY: &str = "d5e6bf0500378d4f0da4e8dde6becec7621cd8cbf5cbb9b87013d4cc";
    const NAME: &str = "537061636542756430";

    fn cardano(stored: &mut StoredSend) -> &mut crate::send::cardano::PreparedCardanoTransaction {
        match &mut stored.prepared {
            PreparedPayload::Cardano(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    /// A stored Cardano NFT transfer as `build_nft_transfer` stores one:
    /// SpaceBud #0 and the ADA it needs to the recipient, the rest back.
    fn cardano_transfer() -> StoredSend {
        use crate::send::cardano::{CardanoAssetAmount, CardanoInput, CardanoOutput};
        let asset = format!("{POLICY}.{NAME}");
        let held = |quantity| {
            vec![CardanoAssetAmount {
                asset: asset.clone(),
                quantity,
            }]
        };
        let mut stored = transfer(NftStandard::Erc721, "1", "1");
        stored.prepared =
            PreparedPayload::Cardano(crate::send::cardano::PreparedCardanoTransaction {
                inputs: vec![CardanoInput {
                    address: ME.into(),
                    path: None,
                    tx_hash: "11".repeat(32),
                    tx_index: 0,
                    lovelace: 5_000_000,
                    assets: held(1),
                    script_size: 0,
                }],
                outputs: vec![
                    CardanoOutput {
                        address: THEM.into(),
                        lovelace: 1_150_000,
                        assets: held(1),
                    },
                    CardanoOutput {
                        address: ME.into(),
                        lovelace: 3_680_000,
                        assets: vec![],
                    },
                ],
                fee: 170_000,
                ttl: 7200,
                script: None,
                message: vec![],
                staking: None,
            });
        stored.view.chain_id = crate::registry::Chain::Cardano;
        stored.request.chain_id = crate::registry::Chain::Cardano;
        (stored.view.sender, stored.view.recipient) = (ME.into(), THEM.into());
        stored.request.to_address = THEM.into();
        (stored.view.asset, stored.view.symbol) = (asset.clone(), "SpaceBud #0".into());
        stored.request.contract_address = Some(asset);
        stored.request.token_decimals = Some(0);
        stored.view.operation = Some(WalletOperation::TransferNft {
            contract: POLICY.into(),
            standard: NftStandard::Cip25,
            token_id: NAME.into(),
            quantity: "1".into(),
            collection: "SpaceBud #0".into(),
        });
        stored.view.review.network_fee = Some(NetworkFee {
            amount: "0.17".into(),
            bound: FeeBound::Exact,
            value: None,
            ceiling: None,
        });
        reseal(&mut stored);
        stored
    }

    /// A Cardano NFT transfer signs exactly the reviewed payment: the token
    /// alone to the reviewed recipient first, with no message or staking.
    /// Any other transaction under its name, even one consistent with
    /// itself, is refused.
    #[test]
    fn only_the_reviewed_cardano_transfer_is_signed() {
        use crate::send::cardano::CardanoAssetAmount;
        cardano_transfer().validate().unwrap();
        let tampers: Vec<(&str, Box<dyn Fn(&mut StoredSend)>)> = vec![
            ("another token", Box::new(|s| *operation(s).0 = "00".into())),
            (
                "the token kept",
                Box::new(|s| {
                    let outputs = &mut cardano(s).outputs;
                    outputs[1].assets = std::mem::take(&mut outputs[0].assets);
                }),
            ),
            (
                "another asset with it",
                Box::new(|s| {
                    cardano(s).outputs[0].assets.push(CardanoAssetAmount {
                        asset: format!("{}.01", "a".repeat(56)),
                        quantity: 1,
                    })
                }),
            ),
            (
                "a message",
                Box::new(|s| cardano(s).message = vec!["hi".into()]),
            ),
            (
                "another recipient",
                Box::new(|s| {
                    s.view.recipient = ME.into();
                    s.request.to_address = ME.into();
                }),
            ),
            ("another fee", Box::new(|s| cardano(s).fee = 180_000)),
        ];
        for (what, tamper) in tampers {
            let mut stored = cardano_transfer();
            tamper(&mut stored);
            reseal(&mut stored);
            let error = stored.validate().unwrap_err().to_string();
            assert!(error.contains("altered"), "{what}: {error}");
        }
    }
}

mod zcash_shielded_tests {
    use super::*;
    use crate::send::zcash_shielded::{PreparedZcashShielded, ZcashPayment};

    const SENDER: &str = "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F";
    const RECIPIENT: &str = "u1hekqggren38vzwhnny8vewspf9j59nxaly64ese097lmedgnyzv979k9rh00wj7lyhfxjkvwee5rw44vppm656k4qyp6fxq99588xm68mryat0nejep54e2g2ge23vpn0u5u23gpnzc63teksttlk455q8xxm0j9m8e76mg4lqh752r4";
    const OWN: &str = "u14hxpxnwfzfujl6n36gfpr2e90mxzupmaksy3ly7ztgcey8qa06703yutk3m3u46tfkeywk9w69atu6zmdlp0lekh8jpsxmpzngrspf379dtgyvyfggtqlyvcq3wjr5y5xngex2qtsxheywdyzdfalk5clnms8wy3fje0j560wvsjm6d8";

    /// A stored shielded artifact as `store_zcash_shielded` stores one: a
    /// payment of 0.3 ZEC with a memo, or shielding 0.49985 ZEC.
    fn stored(shielding: bool) -> StoredSend {
        let prepared = if shielding {
            PreparedZcashShielded {
                proposal_hex: "00".into(),
                payments: vec![],
                fee_zat: 15_000,
                transparent_in_zat: 50_000_000,
                shielded_in_zat: 0,
                change_zat: 49_985_000,
                ephemeral_zat: 0,
                spends_sapling: false,
                uses_sapling: false,
            }
        } else {
            PreparedZcashShielded {
                proposal_hex: "00".into(),
                payments: vec![ZcashPayment {
                    address: RECIPIENT.into(),
                    zatoshis: 30_000_000,
                    memo: Some("thanks".into()),
                }],
                fee_zat: 10_000,
                transparent_in_zat: 0,
                shielded_in_zat: 150_000_000,
                change_zat: 119_990_000,
                ephemeral_zat: 0,
                spends_sapling: false,
                uses_sapling: false,
            }
        };
        let (recipient, amount) = if shielding {
            (OWN, "0.49985")
        } else {
            (RECIPIENT, "0.3")
        };
        let mut stored = StoredSend {
            view: SendArtifact {
                id: "zec".into(),
                revision: 0,
                stage: SendStage::Prepared,
                wallet_id: "wallet".into(),
                chain_id: crate::registry::Chain::Zcash,
                sender: SENDER.into(),
                recipient: recipient.into(),
                amount: amount.into(),
                asset: "ZEC".into(),
                symbol: "ZEC".into(),
                staking: None,
                operation: Some(if shielding {
                    WalletOperation::ShieldTransparent {
                        amount: amount.into(),
                    }
                } else {
                    WalletOperation::ShieldedPayment {
                        memo: Some("thanks".into()),
                    }
                }),
                created_at: 1.0,
                review_digest: String::new(),
                review: SendArtifactReview {
                    network_fee: Some(NetworkFee {
                        amount: (if shielding { "0.00015" } else { "0.0001" }).into(),
                        bound: FeeBound::Exact,
                        value: None,
                        ceiling: None,
                    }),
                    ..SendArtifactReview::default()
                },
                prepared_fields: Vec::new(),
                signing_payload_hex: String::new(),
                signed_payload: None,
                transaction_hash: None,
                attempts: vec![],
                selected_endpoints: vec![],
                memo: None,
                additional_payments: Vec::new(),
            },
            request: crate::send::SendExecutionRequest {
                chain_id: crate::registry::Chain::Zcash,
                wallet_id: "wallet".into(),
                to_address: recipient.into(),
                amount_str: amount.into(),
                contract_address: None,
                token_standard: None,
                token_decimals: None,
                fee_rate_svb: None,
                fee_sat: None,
                gas_budget: None,
                fee_amount: None,
                evm_overrides: None,
                memo: None,
                coins: Vec::new(),
                additional_payments: Vec::new(),
                fee_priority: None,
                expires_at: None,
                references: Vec::new(),
            },
            prepared: PreparedPayload::ZcashShielded(prepared),
            submission: None,
            icp_staking_receipts: vec![],
        };
        reseal(&mut stored);
        stored
    }

    /// What a tamperer with the database would do after an edit: make the
    /// stored artifact consistent with itself again.
    fn prepared(stored: &mut StoredSend) -> &mut PreparedZcashShielded {
        match &mut stored.prepared {
            PreparedPayload::ZcashShielded(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    fn memo(stored: &mut StoredSend) -> &mut Option<String> {
        match stored.view.operation.as_mut().unwrap() {
            WalletOperation::ShieldedPayment { memo, .. } => memo,
            _ => unreachable!(),
        }
    }

    fn refused(shielding: bool, what: &str, tamper: impl Fn(&mut StoredSend)) {
        let mut stored = stored(shielding);
        tamper(&mut stored);
        reseal(&mut stored);
        let error = stored.validate().unwrap_err().to_string();
        assert!(error.contains("operation was altered"), "{what}: {error}");
    }

    /// A shielded payment shows what its proposal pays: the one recipient, the
    /// amount, the memo and the fee, from shielded notes alone.
    #[test]
    fn a_shielded_payment_shows_what_it_pays() {
        stored(false).validate().unwrap();
        refused(false, "another recipient", |s| {
            s.view.recipient = OWN.into();
            s.request.to_address = OWN.into();
        });
        refused(false, "another amount", |s| {
            s.view.amount = "0.31".into();
            s.request.amount_str = "0.31".into();
        });
        refused(false, "another memo", |s| {
            *memo(s) = Some("thank you".into())
        });
        refused(false, "a memo hidden", |s| *memo(s) = None);
        refused(false, "another fee", |s| prepared(s).fee_zat = 15_000);
        refused(false, "a second payment", |s| {
            let payment = prepared(s).payments[0].clone();
            prepared(s).payments.push(payment);
        });
        refused(false, "transparent funds spent", |s| {
            prepared(s).transparent_in_zat = 1
        });
        refused(false, "named a shielding", |s| {
            s.view.operation = Some(WalletOperation::ShieldTransparent {
                amount: "0.3".into(),
            })
        });
        refused(false, "unnamed", |s| s.view.operation = None);
    }

    /// A shielded payment to several recipients shows each further one, its
    /// amount and memo, in the order the proposal pays them.
    #[test]
    fn a_shielded_payment_to_several_shows_each() {
        let further = |memo: Option<&str>, amount: &str| crate::send::SendPayment {
            address: OWN.into(),
            amount: amount.into(),
            memo: memo.map(str::to_string),
        };
        let reviewed = |payments: Vec<crate::send::SendPayment>| {
            move |s: &mut StoredSend| {
                s.view.additional_payments = payments.clone();
                s.request.additional_payments = payments.clone();
            }
        };
        let several = || {
            let mut stored = stored(false);
            prepared(&mut stored).payments.push(ZcashPayment {
                address: OWN.into(),
                zatoshis: 5_000_000,
                memo: Some("second".into()),
            });
            reviewed(vec![further(Some("second"), "0.05")])(&mut stored);
            reseal(&mut stored);
            stored
        };
        several().validate().unwrap();
        let refused = |what: &str, tamper: &dyn Fn(&mut StoredSend)| {
            let mut stored = several();
            tamper(&mut stored);
            reseal(&mut stored);
            let error = stored.validate().unwrap_err().to_string();
            assert!(error.contains("operation was altered"), "{what}: {error}");
        };
        refused(
            "another amount",
            &reviewed(vec![further(Some("second"), "0.06")]),
        );
        refused(
            "another memo",
            &reviewed(vec![further(Some("third"), "0.05")]),
        );
        refused("its memo hidden", &reviewed(vec![further(None, "0.05")]));
        refused("one hidden", &reviewed(Vec::new()));
        refused("in another order", &|s| prepared(s).payments.reverse());
    }

    /// Shielding pays no one: every transparent input moves to the wallet's own
    /// shielded pool, and the amount shown is what arrives there.
    #[test]
    fn shielding_moves_only_the_wallets_own_funds() {
        stored(true).validate().unwrap();
        refused(true, "a payment", |s| {
            prepared(s).payments.push(ZcashPayment {
                address: RECIPIENT.into(),
                zatoshis: 1,
                memo: None,
            })
        });
        refused(true, "another amount", |s| {
            s.view.amount = "0.5".into();
            s.request.amount_str = "0.5".into();
            if let Some(WalletOperation::ShieldTransparent { amount, .. }) = &mut s.view.operation {
                *amount = "0.5".into();
            }
        });
        refused(true, "another fee", |s| prepared(s).fee_zat = 10_000);
        refused(true, "shielded notes spent", |s| {
            prepared(s).shielded_in_zat = 1
        });
        refused(true, "nothing to shield", |s| {
            prepared(s).transparent_in_zat = 0
        });
        refused(true, "named a payment", |s| {
            s.view.operation = Some(WalletOperation::ShieldedPayment { memo: None })
        });
    }
}

mod own_account_operation_tests {
    use super::*;
    use crate::registry::Chain;
    use crate::send::cosmos::{CosmosMessage, CosmosTerms};
    use crate::send::substrate::PreparedSubstrateTransaction;
    use crate::store::wallet_domain::TransactionKind;

    const SENDER: [u8; 32] = [3; 32];
    const OTHERS: [[u8; 32]; 2] = [[1; 32], [5; 32]];

    /// `operation` of `account`'s own, stating `amount`, as its build stores
    /// it.
    fn stored(
        chain: Chain,
        account: String,
        amount: &str,
        operation: WalletOperation,
        prepared: PreparedPayload,
    ) -> StoredSend {
        let request = crate::send::SendExecutionRequest {
            chain_id: chain,
            wallet_id: "wallet".into(),
            to_address: account.clone(),
            amount_str: amount.into(),
            contract_address: None,
            token_standard: None,
            token_decimals: None,
            fee_rate_svb: None,
            fee_sat: None,
            gas_budget: None,
            fee_amount: None,
            evm_overrides: None,
            memo: None,
            coins: Vec::new(),
            additional_payments: Vec::new(),
            fee_priority: None,
            expires_at: None,
            references: Vec::new(),
        };
        StoredSend::prepared(
            NewArtifact {
                request,
                prepared,
                sender: account,
                asset: chain.coin_symbol().into(),
                symbol: chain.coin_symbol().into(),
                staking: None,
                operation: Some(operation),
                review: SendArtifactReview::default(),
                signing_payload_hex: String::new(),
            },
            |_, _| ReviewValues::default(),
        )
        .unwrap()
    }

    /// Whether `edit`, resealed, leaves a send its operation still describes.
    fn stands(stored: &StoredSend, edit: impl FnOnce(&mut StoredSend)) -> bool {
        let mut edited = stored.clone();
        edit(&mut edited);
        reseal(&mut edited);
        edited.validate().is_ok()
    }

    /// The `cancel_as_multi` of the operation on `hash` at `timepoint`.
    fn cancel(timepoint: (u32, u32), hash: [u8; 32]) -> Vec<u8> {
        let pallet = crate::api::substrate_json_rpc::multisig::MultisigPallet {
            index: 41,
            as_multi: 1,
            approve_as_multi: 2,
            cancel_as_multi: 3,
            deposit_base: 0,
            deposit_factor: 0,
            max_signatories: 100,
        };
        crate::send::substrate_multisig::cancel_as_multi(&pallet, 2, &OTHERS, timepoint, &hash)
    }

    /// A cancellation is `cancel_as_multi` of the operation its review
    /// names and nothing else: not of another account, transfer or
    /// timepoint, nor any other call.
    #[test]
    fn a_cancellation_ends_the_operation_its_review_names() {
        use crate::derivation::primitives::encode_ss58;
        let chain = Chain::Polkadot;
        let address = |key: &[u8; 32]| encode_ss58(key, chain.ss58_prefix().unwrap());
        let account = address(&crate::derivation::substrate_multisig::account_id(
            &[OTHERS[0], SENDER, OTHERS[1]],
            2,
        ));
        let prepared = PreparedSubstrateTransaction {
            runtime: crate::api::substrate_json_rpc::tests::runtime_fixture(chain),
            sender: SENDER,
            call_data: cancel((123, 2), [7; 32]),
            nonce: 0,
            amount: 0,
            asset: None,
            fee: 10_000_000,
            finalized_number: 200,
            finalized_hash: [0x11; 32],
            era_period: 512,
        };
        let cancellation = stored(
            chain,
            address(&SENDER),
            "0.20152",
            WalletOperation::CancelMultisig {
                session_id: "session".into(),
                account,
                transaction: format!("0x{}", "07".repeat(32)),
                timepoint: "123-2".into(),
                deposit: "0.20152".into(),
            },
            PreparedPayload::Substrate(prepared),
        );
        assert_eq!(cancellation.view.kind(), TransactionKind::CancelSend);
        let fee = cancellation.view.review.network_fee.clone().unwrap();
        assert_eq!((fee.amount.as_str(), fee.bound), ("0.001", FeeBound::Exact));
        assert!(stands(&cancellation, |_| {}));
        fn call(stored: &mut StoredSend) -> &mut PreparedSubstrateTransaction {
            match &mut stored.prepared {
                PreparedPayload::Substrate(prepared) => prepared,
                _ => unreachable!(),
            }
        }
        for (name, call_data) in [
            ("another timepoint", cancel((123, 3), [7; 32])),
            ("another transfer", cancel((123, 2), [8; 32])),
            (
                "a longer call",
                [cancel((123, 2), [7; 32]), vec![0]].concat(),
            ),
            ("no call", vec![41, 3]),
        ] {
            assert!(
                !stands(&cancellation, |s| call(s).call_data = call_data),
                "{name}"
            );
        }
        assert!(!stands(&cancellation, |s| call(s).amount = 1));
        assert!(!stands(&cancellation, |s| call(s).sender = OTHERS[0]));
        assert!(!stands(&cancellation, |s| {
            s.view.amount = "1".into();
            s.request.amount_str = "1".into();
        }));
        assert!(!stands(&cancellation, |s| {
            let Some(WalletOperation::CancelMultisig { account, .. }) = &mut s.view.operation
            else {
                unreachable!()
            };
            *account = address(&OTHERS[0]);
        }));
        assert!(!stands(&cancellation, |s| {
            s.view.recipient = address(&OTHERS[0]);
            s.request.to_address = address(&OTHERS[0]);
        }));
    }

    /// A claim is Babylon's one message for it, from the account it pays,
    /// for the rewards its review states.
    #[test]
    fn a_claim_withdraws_rewards_and_pays_no_one() {
        let chain = Chain::Babylon;
        let account = crate::derivation::cosmos::encode_address(chain, &[7; 20]).unwrap();
        let prepared = |message: CosmosMessage, memo: &str| {
            PreparedPayload::Cosmos(
                crate::send::cosmos::prepare(
                    chain,
                    CosmosTerms {
                        sender: &account,
                        message,
                        memo,
                        account_number: 1,
                        sequence: 2,
                        gas_limit: 210_000,
                        fee: 420,
                        timeout_height: 1_000,
                    },
                )
                .unwrap(),
            )
        };
        let claim = stored(
            chain,
            account.clone(),
            "12.5",
            WalletOperation::ClaimStakingRewards {
                rewards: "12.5".into(),
            },
            prepared(CosmosMessage::WithdrawStakingRewards, ""),
        );
        assert_eq!(claim.view.kind(), TransactionKind::ClaimRewards);
        let fee = claim.view.review.network_fee.clone().unwrap();
        assert_eq!(
            (fee.amount.as_str(), fee.bound),
            ("0.00042", FeeBound::Exact)
        );
        assert!(stands(&claim, |_| {}));
        let payment = CosmosMessage::Send {
            recipient: account.clone(),
            amount: 12_500_000,
        };
        for (name, payload) in [
            ("a payment", prepared(payment, "")),
            (
                "a memo",
                prepared(CosmosMessage::WithdrawStakingRewards, "104857600"),
            ),
        ] {
            assert!(!stands(&claim, |s| s.prepared = payload), "{name}");
        }
        assert!(!stands(&claim, |s| {
            s.view.amount = "99".into();
            s.request.amount_str = "99".into();
        }));
    }
}

mod near_storage_refund_tests {
    use super::*;
    use crate::send::near::PreparedNearFunctionCall;

    const ACCOUNT: &str = "alice.near";
    const TOKEN: &str = "usdt.tether-token.near";

    /// A stored storage refund exactly as `build_token_storage_refund` stores
    /// one: 0.00125 NEAR back, at most 0.0003 NEAR in fees.
    fn refund() -> StoredSend {
        let prepared =
            PreparedPayload::NearFunctionCall(PreparedNearFunctionCall::storage_unregister(
                ACCOUNT,
                [1; 32],
                43,
                TOKEN,
                30_000_000_000_000,
                [2; 32],
                300_000_000_000_000_000_000,
            ));
        let mut stored = StoredSend {
            view: SendArtifact {
                id: "refund".into(),
                revision: 0,
                stage: SendStage::Prepared,
                wallet_id: "wallet".into(),
                chain_id: crate::registry::Chain::Near,
                sender: ACCOUNT.into(),
                recipient: ACCOUNT.into(),
                amount: "0.00125".into(),
                asset: "NEAR".into(),
                symbol: "NEAR".into(),
                staking: None,
                operation: Some(WalletOperation::RefundTokenStorage {
                    contract: TOKEN.into(),
                    refund: "0.00125".into(),
                }),
                created_at: 1.0,
                review_digest: String::new(),
                review: SendArtifactReview {
                    network_fee: Some(NetworkFee {
                        amount: "0.0003".into(),
                        bound: FeeBound::AtMost,
                        value: None,
                        ceiling: None,
                    }),
                    ..SendArtifactReview::default()
                },
                prepared_fields: Vec::new(),
                signing_payload_hex: String::new(),
                signed_payload: None,
                transaction_hash: None,
                attempts: vec![],
                selected_endpoints: vec![],
                memo: None,
                additional_payments: Vec::new(),
            },
            request: crate::send::SendExecutionRequest {
                chain_id: crate::registry::Chain::Near,
                wallet_id: "wallet".into(),
                to_address: ACCOUNT.into(),
                amount_str: "0.00125".into(),
                contract_address: None,
                token_standard: None,
                token_decimals: None,
                fee_rate_svb: None,
                fee_sat: None,
                gas_budget: None,
                fee_amount: Some("0.0003".into()),
                evm_overrides: None,
                memo: None,
                coins: Vec::new(),
                additional_payments: Vec::new(),
                fee_priority: None,
                expires_at: None,
                references: Vec::new(),
            },
            prepared,
            submission: None,
            icp_staking_receipts: vec![],
        };
        reseal(&mut stored);
        stored
    }

    /// What a tamperer with the database would do after an edit: make the
    /// stored artifact consistent with itself again.
    fn call(stored: &mut StoredSend) -> &mut PreparedNearFunctionCall {
        match &mut stored.prepared {
            PreparedPayload::NearFunctionCall(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    /// A storage refund signs exactly the reviewed call: the account
    /// unregistering itself from the token it names, without `force`, with one
    /// yoctoNEAR, its deposit coming back to it. Any other call under its name,
    /// even one consistent with itself, is refused.
    #[test]
    fn only_the_reviewed_unregistration_is_signed() {
        refund().validate().unwrap();
        let tampers: Vec<(&str, Box<dyn Fn(&mut StoredSend)>)> = vec![
            (
                "force",
                Box::new(|s| call(s).args = br#"{"force":true}"#.to_vec()),
            ),
            ("no yoctoNEAR", Box::new(|s| call(s).deposit = 0)),
            (
                "another contract",
                Box::new(|s| call(s).receiver = "wrap.near".into()),
            ),
            (
                "another method",
                Box::new(|s| call(s).method = "storage_withdraw".into()),
            ),
            ("another fee", Box::new(|s| call(s).fee_budget = 1)),
            (
                "another refund",
                Box::new(|s| {
                    s.view.amount = "1".into();
                    s.request.amount_str = "1".into();
                }),
            ),
            (
                "another recipient",
                Box::new(|s| {
                    s.view.recipient = "bob.near".into();
                    s.request.to_address = "bob.near".into();
                }),
            ),
        ];
        for (what, tamper) in tampers {
            let mut stored = refund();
            tamper(&mut stored);
            reseal(&mut stored);
            let error = stored.validate().unwrap_err().to_string();
            assert!(error.contains("operation was altered"), "{what}: {error}");
        }
        // A NEAR call with its operation dropped is no staking and no
        // operation: refused, however consistent.
        let mut stored = refund();
        stored.view.operation = None;
        reseal(&mut stored);
        assert!(stored.validate().is_err());
    }
}

mod exact_amount_tests {
    use super::PreparedPayload;

    /// Every big integer a prepared payload stores is an exact decimal
    /// string, which a JSON reader keeps whole, and reads back as written.
    #[test]
    fn prepared_big_integers_are_exact_strings() {
        let yocto = 10u128.pow(24) + 1;
        let near = |registration_deposit| {
            PreparedPayload::Near(
                crate::send::near::PreparedNearTransfer::prepare(
                    "alice.near",
                    [1; 32],
                    7,
                    "bob.near",
                    yocto,
                    Some(crate::send::near::PreparedNearToken {
                        contract: "usdt.near".into(),
                        gas: 1,
                        registration_deposit,
                    }),
                    [2; 32],
                    yocto + 1,
                )
                .unwrap(),
            )
        };
        let json = serde_json::to_value(near(Some(yocto + 2))).unwrap();
        let fields = &json["Near"];
        assert_eq!(fields["amount"], yocto.to_string());
        assert_eq!(fields["fee_budget"], (yocto + 1).to_string());
        assert_eq!(
            fields["token"]["registration_deposit"],
            (yocto + 2).to_string()
        );
        let read: PreparedPayload = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap(), json);

        let json = serde_json::to_value(near(None)).unwrap();
        assert!(json["Near"]["token"]["registration_deposit"].is_null());
        assert!(serde_json::from_value::<PreparedPayload>(json).is_ok());
    }
}

mod monero_tests {
    use super::*;
    use crate::send::monero_local::{MoneroPayment, PreparedMoneroTransaction};

    const SENDER: &str = "48ZFsbBKZAnN9Tyw7XsCakJ4dBxBpaD3wa9Az6V5ZwAK99kYQzcgckSNVv5iZhMp8o37fhNzY7eM2ERGoTWr4B282s4mcDi";
    const FIRST: &str = "44AFFq5kSiGBoZ4NMDwYtN18obc8AemS33DBLWs3H7otXft3XjrpDtQGv7SqSsaBYBb98uNbr2VBBEt7f2wfn3RVGQBEP3A";
    const SECOND: &str = "429voCDUEW1bda8A6Y4zrMNaveaPDBaDz2oi8GqUtA53Dv9dhVnsDbHEC9WEXFdhsL5rm9Vzp1SRvhwFGHSKVc4WTLzdFYo";

    /// A stored Monero send as `store_prepared_send` stores one: 0.3 XMR
    /// and 0.05 XMR to two recipients from account 2, at an exact fee.
    fn stored() -> StoredSend {
        let further = vec![crate::send::SendPayment {
            address: SECOND.into(),
            amount: "0.05".into(),
            memo: None,
        }];
        let mut stored = StoredSend {
            view: SendArtifact {
                id: "xmr".into(),
                revision: 0,
                stage: SendStage::Prepared,
                wallet_id: "wallet".into(),
                chain_id: crate::registry::Chain::Monero,
                sender: SENDER.into(),
                recipient: FIRST.into(),
                amount: "0.3".into(),
                asset: "XMR".into(),
                symbol: "XMR".into(),
                staking: None,
                operation: None,
                created_at: 1.0,
                review_digest: String::new(),
                review: SendArtifactReview {
                    network_fee: Some(NetworkFee {
                        amount: "0.0001".into(),
                        bound: FeeBound::Exact,
                        value: None,
                        ceiling: None,
                    }),
                    ..SendArtifactReview::default()
                },
                prepared_fields: Vec::new(),
                signing_payload_hex: String::new(),
                signed_payload: None,
                transaction_hash: None,
                attempts: vec![],
                selected_endpoints: vec![],
                memo: None,
                additional_payments: further.clone(),
            },
            request: crate::send::SendExecutionRequest {
                chain_id: crate::registry::Chain::Monero,
                wallet_id: "wallet".into(),
                to_address: FIRST.into(),
                amount_str: "0.3".into(),
                contract_address: None,
                token_standard: None,
                token_decimals: None,
                fee_rate_svb: None,
                fee_sat: None,
                gas_budget: None,
                fee_amount: None,
                evm_overrides: None,
                memo: None,
                coins: Vec::new(),
                additional_payments: further,
                fee_priority: Some(crate::send::FeePriority::Fast),
                expires_at: None,
                references: Vec::new(),
            },
            prepared: PreparedPayload::Monero(PreparedMoneroTransaction {
                sender: SENDER.into(),
                account: 2,
                payments: vec![
                    MoneroPayment {
                        address: FIRST.into(),
                        amount: 300_000_000_000,
                    },
                    MoneroPayment {
                        address: SECOND.into(),
                        amount: 50_000_000_000,
                    },
                ],
                fee: 100_000_000,
                input_key_images: vec!["11".repeat(32)],
                encrypted_plan: "{}".into(),
            }),
            submission: None,
            icp_staking_receipts: vec![],
        };
        reseal(&mut stored);
        stored
    }

    fn prepared(stored: &mut StoredSend) -> &mut PreparedMoneroTransaction {
        match &mut stored.prepared {
            PreparedPayload::Monero(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    /// A Monero send signs only what was reviewed: each recipient and
    /// amount in order and the exact fee. A plan that pays otherwise, even
    /// one consistent with itself, is refused.
    #[test]
    fn only_the_reviewed_monero_payments_are_signed() {
        stored().validate().unwrap();
        let tampers: Vec<(&str, Box<dyn Fn(&mut StoredSend)>)> = vec![
            (
                "another amount",
                Box::new(|s| prepared(s).payments[0].amount += 1),
            ),
            (
                "recipients swapped",
                Box::new(|s| prepared(s).payments.swap(0, 1)),
            ),
            (
                "a recipient dropped",
                Box::new(|s| {
                    prepared(s).payments.pop();
                }),
            ),
            (
                "a recipient added",
                Box::new(|s| {
                    prepared(s).payments.push(MoneroPayment {
                        address: SENDER.into(),
                        amount: 1,
                    })
                }),
            ),
            ("another fee", Box::new(|s| prepared(s).fee += 1)),
            (
                "an estimated fee",
                Box::new(|s| {
                    s.view.review.network_fee.as_mut().unwrap().bound = FeeBound::Estimate
                }),
            ),
            (
                "another sender",
                Box::new(|s| prepared(s).sender = FIRST.into()),
            ),
        ];
        for (what, tamper) in tampers {
            let mut stored = stored();
            tamper(&mut stored);
            reseal(&mut stored);
            let error = stored.validate().unwrap_err().to_string();
            assert!(error.contains("altered"), "{what}: {error}");
        }
    }
}

mod transfer_binding_tests {
    use super::*;
    use crate::registry::Chain;
    use crate::send::SendExecutionRequest;
    use crate::send::payment_memo::PaymentMemo;

    const REFUSAL: &str = "Transaction identity was altered";

    /// A plain transfer as its build stores it: `amount` of the coin, or of
    /// `token` with its decimals, from `sender` to `recipient`, for the fee
    /// the review states.
    fn transfer(
        chain: Chain,
        (sender, recipient, amount): (&str, &str, &str),
        token: Option<(&str, u32)>,
        fee: Option<(u128, FeeBound)>,
        prepared: PreparedPayload,
    ) -> StoredSend {
        let decimals = token.map(|(_, places)| places);
        let mut stored = StoredSend {
            view: SendArtifact {
                id: "transfer".into(),
                revision: 0,
                stage: SendStage::Prepared,
                wallet_id: "wallet".into(),
                chain_id: chain,
                sender: sender.into(),
                recipient: recipient.into(),
                amount: amount.into(),
                asset: token
                    .map_or(chain.coin_symbol(), |(contract, _)| contract)
                    .into(),
                symbol: "SYM".into(),
                staking: None,
                operation: None,
                created_at: 1.0,
                review_digest: String::new(),
                review: SendArtifactReview {
                    network_fee: fee
                        .map(|(units, bound)| NetworkFee::of_units(chain, units, bound)),
                    transfer_terms: prepared.transfer_terms(decimals),
                    ..SendArtifactReview::default()
                },
                prepared_fields: Vec::new(),
                signing_payload_hex: String::new(),
                signed_payload: None,
                transaction_hash: None,
                attempts: vec![],
                selected_endpoints: vec![],
                memo: None,
                additional_payments: Vec::new(),
            },
            request: SendExecutionRequest {
                chain_id: chain,
                wallet_id: "wallet".into(),
                to_address: recipient.into(),
                amount_str: amount.into(),
                contract_address: token.map(|(contract, _)| contract.into()),
                token_standard: None,
                token_decimals: decimals,
                fee_rate_svb: None,
                fee_sat: None,
                gas_budget: None,
                fee_amount: None,
                evm_overrides: None,
                memo: None,
                coins: Vec::new(),
                additional_payments: Vec::new(),
                fee_priority: None,
                expires_at: None,
                references: Vec::new(),
            },
            prepared,
            submission: None,
            icp_staking_receipts: vec![],
        };
        reseal(&mut stored);
        stored
    }

    type Tamper<'a> = (&'a str, &'a dyn Fn(&mut StoredSend));

    /// `stored` rewritten by `tamper` with its digest recomputed, as
    /// whatever can write the database could, is refused when it is read.
    fn refused(stored: &StoredSend, what: &str, tamper: &dyn Fn(&mut StoredSend)) {
        let mut stored = stored.clone();
        tamper(&mut stored);
        reseal(&mut stored);
        let error = stored.validate().err().map(|error| error.to_string());
        assert_eq!(error.as_deref(), Some(REFUSAL), "{what}");
    }

    /// The view and its request showing `memo`, the payload unchanged.
    fn shows_memo(stored: &mut StoredSend, kind: crate::registry::PaymentMemoKind) {
        let memo = Some(PaymentMemo {
            kind,
            value: "invoice 7".into(),
        });
        stored.view.memo.clone_from(&memo);
        stored.request.memo = memo;
    }

    /// The transfer as built is accepted. Each tamper is refused, and so is
    /// a view (with its request) showing another amount or asset than the
    /// payload moves, or, where the payload names the recipient, another
    /// recipient.
    fn bound(stored: &StoredSend, names_recipient: bool, tampers: &[Tamper]) {
        stored.validate().unwrap();
        for (what, tamper) in tampers {
            refused(stored, what, tamper);
        }
        refused(stored, "the view shows another amount", &|s| {
            s.view.amount = "7".into();
            s.request.amount_str = "7".into();
        });
        refused(stored, "the view shows another asset", &|s| {
            let chain = s.view.chain_id;
            if s.request.contract_address.take().is_some() {
                s.request.token_decimals = None;
                s.view.asset = chain.coin_symbol().into();
            } else {
                let token = "0x5555555555555555555555555555555555555555";
                s.request.contract_address = Some(token.into());
                s.request.token_decimals = Some(6);
                s.view.asset = token.into();
            }
        });
        if names_recipient {
            refused(stored, "the view shows another recipient", &|s| {
                s.view.recipient.clone_from(&s.view.sender);
                s.request.to_address.clone_from(&s.view.sender);
            });
        }
    }

    fn evm(stored: &mut StoredSend) -> &mut crate::send::evm::PreparedEvmTransaction {
        match &mut stored.prepared {
            PreparedPayload::Evm(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    const OWNER: &str = "0x1111111111111111111111111111111111111111";
    const RECIPIENT: &str = "0x2222222222222222222222222222222222222222";
    const TOKEN: &str = "0x3333333333333333333333333333333333333333";
    const OTHER: &str = "0x4444444444444444444444444444444444444444";

    fn evm_transfer(to: &str, value_wei: u128, data: Vec<u8>) -> PreparedPayload {
        PreparedPayload::Evm(crate::send::evm::PreparedEvmTransaction {
            chain_id: 1,
            nonce: 7,
            max_fee_per_gas: 3,
            max_priority_fee_per_gas: 1,
            gas_limit: 65_000,
            to: to.into(),
            value_wei,
            data,
            access_list: vec![],
            additional_fee_wei: 0,
        })
    }

    /// ERC-20 `transfer(address,uint256)` calldata: the selector, then each
    /// argument as a 32-byte word.
    fn erc20_transfer(recipient: &str, amount: u128) -> Vec<u8> {
        hex::decode(format!("a9059cbb{:0>64}{amount:064x}", &recipient[2..])).unwrap()
    }

    #[test]
    fn an_ether_transfer_pays_what_its_view_shows() {
        let stored = transfer(
            Chain::Ethereum,
            (OWNER, RECIPIENT, "0.5"),
            None,
            Some((195_000, FeeBound::AtMost)),
            evm_transfer(RECIPIENT, 500_000_000_000_000_000, vec![]),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| evm(s).to = OTHER.into()),
                ("another value", &|s| evm(s).value_wei += 1),
                ("a call added", &|s| evm(s).data = vec![0xa9]),
                ("another network", &|s| evm(s).chain_id = 5),
                ("a fee above the review", &|s| evm(s).max_fee_per_gas += 1),
            ],
        );
    }

    #[test]
    fn a_token_transfer_pays_what_its_view_shows() {
        let stored = transfer(
            Chain::Ethereum,
            (OWNER, RECIPIENT, "12.5"),
            Some((TOKEN, 6)),
            Some((195_000, FeeBound::AtMost)),
            evm_transfer(TOKEN, 0, erc20_transfer(RECIPIENT, 12_500_000)),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    evm(s).data = erc20_transfer(OTHER, 12_500_000)
                }),
                ("another amount", &|s| {
                    evm(s).data = erc20_transfer(RECIPIENT, 12_500_001)
                }),
                ("another token", &|s| evm(s).to = OTHER.into()),
                ("ether sent too", &|s| evm(s).value_wei = 1),
                ("other decimals", &|s| s.request.token_decimals = Some(18)),
            ],
        );
    }

    fn script(chain: Chain, address: &str) -> Vec<u8> {
        crate::derivation::utxo_address::parse_utxo_address(chain, address)
            .unwrap()
            .script_pubkey()
    }

    fn spending(chain: Chain, address: &str, value: u64) -> Vec<UtxoPreparedInput> {
        vec![UtxoPreparedInput {
            source: UtxoSendSource {
                address: address.into(),
                derivation_path: None,
                script_pubkey: script(chain, address),
            },
            utxo: crate::api::utxo::UtxoInput::fixture(
                "00ab11cd22ef33aa44bb55cc66dd77ee88ff99aabbccddeeff00112233445566",
                0,
                value,
                script(chain, address),
            ),
            height: None,
        }]
    }

    const BTC_SENDER: &str = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";
    const BTC_RECIPIENT: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
    const BTC_OTHER: &str = "bc1q9vza2e8x573nczrlzms0wvx3gsqjx7vavgkx0l";

    fn outputs(stored: &mut StoredSend) -> &mut Vec<(Vec<u8>, u64)> {
        match &mut stored.prepared {
            PreparedPayload::AccountTransfer(prepared) => &mut prepared.outputs,
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_bitcoin_transfer_pays_what_its_view_shows() {
        let chain = Chain::Bitcoin;
        let stored = transfer(
            chain,
            (BTC_SENDER, BTC_RECIPIENT, "0.0004"),
            None,
            Some((10_000, FeeBound::Exact)),
            PreparedPayload::AccountTransfer(crate::send::account_utxo::PreparedAccountTransfer {
                inputs: spending(chain, BTC_SENDER, 100_000),
                outputs: vec![
                    (script(chain, BTC_RECIPIENT), 40_000),
                    (script(chain, BTC_SENDER), 50_000),
                ],
                fee: 10_000,
                protocol: crate::send::account_utxo::AccountProtocol::Bitcoin,
                silent_payments: Vec::new(),
            }),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    outputs(s)[0].0 = script(Chain::Bitcoin, BTC_OTHER)
                }),
                ("another amount", &|s| outputs(s)[0].1 += 1),
                ("change to another", &|s| {
                    outputs(s)[1].0 = script(Chain::Bitcoin, BTC_OTHER)
                }),
                ("an output added", &|s| {
                    outputs(s).push((script(Chain::Bitcoin, BTC_OTHER), 1_000))
                }),
                ("another fee", &|s| match &mut s.prepared {
                    PreparedPayload::AccountTransfer(prepared) => prepared.fee += 1,
                    _ => unreachable!(),
                }),
                ("a memo shown but not paid", &|s| {
                    shows_memo(s, crate::registry::PaymentMemoKind::MemoText)
                }),
                ("the fee shown as an estimate", &|s| {
                    s.view.review.network_fee.as_mut().unwrap().bound = FeeBound::Estimate
                }),
            ],
        );
    }

    fn utxo(stored: &mut StoredSend) -> &mut PreparedAccountUtxoTransaction {
        match &mut stored.prepared {
            PreparedPayload::Litecoin(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_litecoin_transfer_pays_what_its_view_shows() {
        let chain = Chain::Litecoin;
        let sender = "ltc1qjmxnz78nmc8nq77wuxh25n2es7rzm5c2rkk4wh";
        let recipient = "ltc1qw508d6qejxtdg4y5r3zarvary0c5xw7kgmn4n9";
        let stored = transfer(
            chain,
            (sender, recipient, "0.0004"),
            None,
            Some((10_000, FeeBound::Exact)),
            PreparedPayload::Litecoin(PreparedAccountUtxoTransaction {
                inputs: spending(chain, sender, 100_000),
                amount: 40_000,
                fee: 10_000,
                recipient_script: script(chain, recipient),
            }),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    utxo(s).recipient_script = script(Chain::Litecoin, sender)
                }),
                ("another amount", &|s| utxo(s).amount += 1),
                ("a fee above the review", &|s| utxo(s).fee += 1),
            ],
        );
    }

    const XRP_SENDER: &str = "rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe";
    const XRP_RECIPIENT: &str = "rDsbeomae4FXwgQTJp9Rs64Qg9vDiTCdBv";

    fn xrp(stored: &mut StoredSend) -> (&mut u64, &mut u64) {
        match &mut stored.prepared {
            PreparedPayload::Xrp {
                fee_drops,
                amount_drops,
                ..
            } => (fee_drops, amount_drops),
            _ => unreachable!(),
        }
    }

    /// An XRP payment names its recipient and tag only in the request, so
    /// its signer pays what the view shows; the payload holds the amount
    /// and the fee.
    #[test]
    fn an_xrp_payment_pays_what_its_view_shows() {
        let stored = transfer(
            Chain::Xrp,
            (XRP_SENDER, XRP_RECIPIENT, "1.5"),
            None,
            Some((12, FeeBound::Exact)),
            PreparedPayload::Xrp {
                sequence: 3,
                fee_drops: 12,
                amount_drops: 1_500_000,
            },
        );
        bound(
            &stored,
            false,
            &[
                ("another amount", &|s| *xrp(s).1 += 1),
                ("a fee above the review", &|s| *xrp(s).0 += 1),
            ],
        );
    }

    fn xrp_issued(
        stored: &mut StoredSend,
    ) -> &mut crate::send::xrp_issued::PreparedXrpIssuedPayment {
        match &mut stored.prepared {
            PreparedPayload::XrpIssuedPayment(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    #[test]
    fn an_issued_xrp_payment_pays_what_its_view_shows() {
        let asset = "USD.rhub8VRN55s94qWKDv6jmDy1pUykJzF3wq";
        let stored = transfer(
            Chain::Xrp,
            (XRP_SENDER, XRP_RECIPIENT, "10"),
            Some((asset, 15)),
            Some((12, FeeBound::Exact)),
            PreparedPayload::XrpIssuedPayment(crate::send::xrp_issued::PreparedXrpIssuedPayment {
                sequence: 3,
                fee_drops: 12,
                asset: asset.into(),
                amount: "10".into(),
                send_max: None,
                transfer_rate: 0,
            }),
        );
        bound(
            &stored,
            false,
            &[
                ("another issuer", &|s| {
                    xrp_issued(s).asset = "USD.rN7n7otQDd6FczFgLdSqtcsAUxDkw6fzRH".into()
                }),
                ("another amount", &|s| xrp_issued(s).amount = "11".into()),
                ("more debited", &|s| {
                    xrp_issued(s).send_max = Some("11".into())
                }),
                ("a fee above the review", &|s| xrp_issued(s).fee_drops += 1),
            ],
        );
    }

    const XLM_SENDER: &str = "GBRPYHIL2CI3FNQ4BXLFMNDLFJUNPU2HY3ZMFSHONUCEOASW7QC7OX2H";
    const XLM_RECIPIENT: &str = "GA7QYNF7SOWQ3GLR2BGMZEHXAVIRZA4KVWLTJJFC7MGXUA74P7UJVSGZ";

    #[test]
    fn a_stellar_payment_pays_what_its_view_shows() {
        let stored = transfer(
            Chain::Stellar,
            (XLM_SENDER, XLM_RECIPIENT, "1.5"),
            None,
            Some((100, FeeBound::Exact)),
            PreparedPayload::Stellar {
                sequence: 3,
                fee_stroops: 100,
                amount_stroops: 15_000_000,
            },
        );
        let stellar =
            |s: &mut StoredSend, change: &dyn Fn(&mut u64, &mut i64)| match &mut s.prepared {
                PreparedPayload::Stellar {
                    fee_stroops,
                    amount_stroops,
                    ..
                } => change(fee_stroops, amount_stroops),
                _ => unreachable!(),
            };
        bound(
            &stored,
            false,
            &[
                ("another amount", &|s| stellar(s, &|_, amount| *amount += 1)),
                ("a fee above the review", &|s| {
                    stellar(s, &|fee, _| *fee += 1)
                }),
            ],
        );
    }

    fn stellar_asset(
        stored: &mut StoredSend,
    ) -> &mut crate::send::stellar_issued::PreparedStellarAssetPayment {
        match &mut stored.prepared {
            PreparedPayload::StellarAssetPayment(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_stellar_asset_payment_pays_what_its_view_shows() {
        let asset = "USDC:GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN";
        let stored = transfer(
            Chain::Stellar,
            (XLM_SENDER, XLM_RECIPIENT, "1.5"),
            Some((asset, 7)),
            Some((100, FeeBound::Exact)),
            PreparedPayload::StellarAssetPayment(
                crate::send::stellar_issued::PreparedStellarAssetPayment {
                    sequence: 3,
                    fee_stroops: 100,
                    asset: asset.into(),
                    amount_stroops: 15_000_000,
                },
            ),
        );
        bound(
            &stored,
            false,
            &[
                ("another issuer", &|s| {
                    stellar_asset(s).asset =
                        "USDC:GDVEU3DD4KOFECV66VIHWEZOYX4ZKR3WV27L464SIIPOU2IUI3JCZA57".into()
                }),
                ("another amount", &|s| stellar_asset(s).amount_stroops += 1),
                ("a fee above the review", &|s| {
                    stellar_asset(s).fee_stroops += 1
                }),
            ],
        );
    }

    #[test]
    fn a_ton_transfer_pays_what_its_view_shows() {
        let chain = Chain::Ton;
        let stored = transfer(
            chain,
            (
                &format!("0:{}", "11".repeat(32)),
                &format!("0:{}", "33".repeat(32)),
                "1.5",
            ),
            None,
            Some((7_000_000, FeeBound::Estimate)),
            PreparedPayload::Ton {
                seqno: 3,
                amount: 1_500_000_000,
                valid_until: 100,
                jetton: None,
            },
        );
        let ton = |s: &mut StoredSend,
                   change: &dyn Fn(
            &mut u128,
            &mut Option<crate::send::ton::PreparedJettonTransfer>,
        )| match &mut s.prepared {
            PreparedPayload::Ton { amount, jetton, .. } => change(amount, jetton),
            _ => unreachable!(),
        };
        bound(
            &stored,
            false,
            &[
                ("another amount", &|s| ton(s, &|amount, _| *amount += 1)),
                ("a jetton sent instead", &|s| {
                    ton(s, &|_, jetton| {
                        *jetton = Some(crate::send::ton::PreparedJettonTransfer {
                            master: format!("0:{}", "44".repeat(32)),
                            source_wallet: format!("0:{}", "55".repeat(32)),
                            attached_nanotons: 50_000_000,
                        })
                    })
                }),
            ],
        );
    }

    /// A NEAR transfer as a build prepares one.
    fn near_transfer(
        signer: &str,
        recipient: &str,
        amount: u128,
        token: Option<(&str, u64, Option<u128>)>,
        fee_budget: u128,
    ) -> PreparedPayload {
        PreparedPayload::Near(
            crate::send::near::PreparedNearTransfer::prepare(
                signer,
                [1; 32],
                3,
                recipient,
                amount,
                token.map(|(contract, gas, registration_deposit)| {
                    crate::send::near::PreparedNearToken {
                        contract: contract.into(),
                        gas,
                        registration_deposit,
                    }
                }),
                [2; 32],
                fee_budget,
            )
            .unwrap(),
        )
    }

    /// Another byte in the message a NEAR transfer signs, its fields as
    /// they were.
    fn another_near_message(stored: &mut StoredSend) {
        match &mut stored.prepared {
            PreparedPayload::Near(prepared) => *prepared.message.last_mut().unwrap() ^= 1,
            _ => unreachable!(),
        }
    }

    /// A NEAR transfer's payload names its sender, recipient, amount and
    /// fee, and holds the message those encode to.
    #[test]
    fn a_near_transfer_pays_what_its_view_shows() {
        const NEAR: u128 = 1_500_000_000_000_000_000_000_000;
        const FEE: u128 = 1_000_000_000_000_000_000;
        let stored = transfer(
            Chain::Near,
            ("alice.near", "bob.near", "1.5"),
            None,
            Some((FEE, FeeBound::AtMost)),
            near_transfer("alice.near", "bob.near", NEAR, None, FEE),
        );
        bound(
            &stored,
            true,
            &[
                ("another sender", &|s| {
                    s.prepared = near_transfer("mallory.near", "bob.near", NEAR, None, FEE)
                }),
                ("another recipient", &|s| {
                    s.prepared = near_transfer("alice.near", "mallory.near", NEAR, None, FEE)
                }),
                ("another amount", &|s| {
                    s.prepared = near_transfer("alice.near", "bob.near", NEAR + 1, None, FEE)
                }),
                ("a token sent instead", &|s| {
                    let token = Some(("usdt.tether-token.near", 30_000_000_000_000, None));
                    s.prepared = near_transfer("alice.near", "bob.near", NEAR, token, FEE)
                }),
                ("a fee above the review", &|s| {
                    s.prepared = near_transfer("alice.near", "bob.near", NEAR, None, FEE + 1)
                }),
                ("another message", &another_near_message),
            ],
        );
    }

    fn cosmos(stored: &mut StoredSend) -> &mut crate::send::cosmos::PreparedCosmosTransaction {
        match &mut stored.prepared {
            PreparedPayload::Cosmos(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_cosmos_transfer_pays_what_its_view_shows() {
        use crate::send::cosmos::CosmosMessage;
        let chain = Chain::CosmosHub;
        let network = chain.cosmos_network().unwrap();
        let sender = "cosmos19rl4cm2hmr8afy4kldpxz3fka4jguq0auqdal4";
        let recipient = "cosmos1tehv5km5e9y706rc2gzk9yyun9dljjjnvyt3u0";
        let paying = |recipient: &str, amount| CosmosMessage::Send {
            recipient: recipient.into(),
            amount,
        };
        let stored = transfer(
            chain,
            (sender, recipient, "1.5"),
            None,
            Some((5_000, FeeBound::Exact)),
            PreparedPayload::Cosmos(crate::send::cosmos::PreparedCosmosTransaction {
                chain_id: network.chain_id.into(),
                sender: sender.into(),
                denom: network.denom.into(),
                message: paying(recipient, 1_500_000),
                memo: String::new(),
                account_number: 1,
                sequence: 2,
                gas_limit: 200_000,
                fee: 5_000,
                timeout_height: 0,
            }),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    cosmos(s).message = paying(sender, 1_500_000)
                }),
                ("another amount", &|s| {
                    cosmos(s).message = paying(recipient, 1_500_001)
                }),
                ("a claim of rewards in its place", &|s| {
                    cosmos(s).message = CosmosMessage::WithdrawStakingRewards
                }),
                ("another denomination", &|s| {
                    cosmos(s).denom = "uother".into()
                }),
                ("another network", &|s| {
                    cosmos(s).chain_id = "other-1".into()
                }),
                ("a memo signed but not shown", &|s| {
                    cosmos(s).memo = "x".into()
                }),
                ("a memo shown but not signed", &|s| {
                    shows_memo(s, crate::registry::PaymentMemoKind::MemoText)
                }),
                ("a fee above the review", &|s| cosmos(s).fee += 1),
            ],
        );
    }

    fn hedera(stored: &mut StoredSend) -> &mut crate::send::hedera::PreparedHederaTransfer {
        match &mut stored.prepared {
            PreparedPayload::Hedera(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_hedera_transfer_pays_what_its_view_shows() {
        let stored = transfer(
            Chain::Hedera,
            ("0.0.1001", "0.0.1234", "1.5"),
            None,
            Some((100_000_000, FeeBound::AtMost)),
            PreparedPayload::Hedera(crate::send::hedera::PreparedHederaTransfer {
                payer: "0.0.1001".into(),
                public_key: String::new(),
                recipient: "0.0.1234".into(),
                amount: 150_000_000,
                memo: String::new(),
                max_fee: 100_000_000,
                nodes: vec!["0.0.3".into()],
            }),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    hedera(s).recipient = "0.0.1235".into()
                }),
                ("another amount", &|s| hedera(s).amount += 1),
                ("a memo signed but not shown", &|s| {
                    hedera(s).memo = "x".into()
                }),
                ("a memo shown but not signed", &|s| {
                    shows_memo(s, crate::registry::PaymentMemoKind::MemoText)
                }),
                ("a fee above the review", &|s| hedera(s).max_fee += 1),
            ],
        );
    }

    /// A Tron transfer's payload is the raw transaction it signs, built
    /// again from the view and compared.
    #[test]
    fn a_tron_transfer_pays_what_its_view_shows() {
        let sender = "THHsfg2eNiv6MSXC4y5d4t5wkvRVADRKiF";
        let recipient = "TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t";
        // A block id starts with its number, big-endian.
        let mut id = [7; 32];
        id[..8].copy_from_slice(&70_000_000u64.to_be_bytes());
        let block = crate::api::tron_http::BlockReference {
            number: 70_000_000,
            id,
            timestamp_ms: 1_700_000_000_000,
        };
        let prepared = crate::send::tron::prepare_transfer(
            sender,
            crate::send::tron::Transfer::Native {
                to: recipient,
                amount: 1_500_000,
            },
            block,
        )
        .unwrap();
        let stored = transfer(
            Chain::Tron,
            (sender, recipient, "1.5"),
            None,
            None,
            PreparedPayload::Tron(prepared),
        );
        bound(
            &stored,
            true,
            &[("another transaction", &|s| match &mut s.prepared {
                PreparedPayload::Tron(prepared) => *prepared.raw.last_mut().unwrap() ^= 1,
                _ => unreachable!(),
            })],
        );
    }

    /// An Aptos transfer's payload is the message it signs, built again
    /// from the view and compared.
    #[test]
    fn an_aptos_transfer_pays_what_its_view_shows() {
        let sender = format!("0x{}", "11".repeat(32));
        let recipient = format!("0x{}", "22".repeat(32));
        let prepared = crate::send::aptos::prepare_transfer(
            &sender,
            &recipient,
            150_000_000,
            3,
            100,
            2_000,
            1_700_000_000,
            Chain::Aptos.aptos_chain_id().unwrap(),
        )
        .unwrap();
        let stored = transfer(
            Chain::Aptos,
            (&sender, &recipient, "1.5"),
            None,
            Some((200_000, FeeBound::AtMost)),
            PreparedPayload::Aptos(prepared),
        );
        let aptos =
            |s: &mut StoredSend,
             change: &dyn Fn(&mut crate::send::aptos::PreparedAptosTransfer)| {
                match &mut s.prepared {
                    PreparedPayload::Aptos(prepared) => change(prepared),
                    _ => unreachable!(),
                }
            };
        bound(
            &stored,
            true,
            &[
                ("another message", &|s| {
                    aptos(s, &|p| *p.message.last_mut().unwrap() ^= 1)
                }),
                ("a fee above the review", &|s| {
                    aptos(s, &|p| p.gas_price += 1)
                }),
            ],
        );
    }

    /// A Solana transfer's payload is the message it signs, compiled again
    /// from the view and compared, and the fee that message pays, read from
    /// it, is no more than the review states.
    #[test]
    fn a_solana_transfer_pays_what_its_view_shows() {
        let payer = [1; 32];
        let recipient = [2; 32];
        let blockhash = bs58::encode([3; 32]).into_string();
        let mut data = 2u32.to_le_bytes().to_vec();
        data.extend(1_500_000_000u64.to_le_bytes());
        let message = crate::send::solana::compile_message(
            &payer,
            &[(payer, true), (recipient, true), ([0; 32], false)],
            &[(2, vec![0, 1], data)],
            &blockhash,
        )
        .unwrap();
        let stored = transfer(
            Chain::Solana,
            (
                &bs58::encode(payer).into_string(),
                &bs58::encode(recipient).into_string(),
                "1.5",
            ),
            None,
            Some((5_000, FeeBound::Estimate)),
            PreparedPayload::Solana(crate::send::solana::PreparedSolanaTransaction {
                payer,
                blockhash,
                last_valid_block_height: 150,
                blockhash_slot: 1,
                message,
                account_seed: None,
                network_fee: None,
                stake_rent: None,
                token: None,
            }),
        );
        let solana =
            |s: &mut StoredSend,
             change: &dyn Fn(&mut crate::send::solana::PreparedSolanaTransaction)| {
                match &mut s.prepared {
                    PreparedPayload::Solana(prepared) => change(prepared),
                    _ => unreachable!(),
                }
            };
        bound(
            &stored,
            true,
            &[
                ("another message", &|s| {
                    solana(s, &|p| *p.message.last_mut().unwrap() ^= 1)
                }),
                ("another payer", &|s| solana(s, &|p| p.payer = [4; 32])),
                ("a review stating less than the fee", &|s| {
                    s.view.review.network_fee = Some(NetworkFee::of_units(
                        Chain::Solana,
                        4_999,
                        FeeBound::Estimate,
                    ));
                }),
            ],
        );
    }

    /// A Sui transfer's payload is held to the most its review states it can
    /// cost, the gas budget, and not to the lower charge a simulation gave.
    #[test]
    fn a_sui_transfer_signs_no_more_than_the_ceiling_its_review_states() {
        let (sender, recipient) = (
            format!("0x{}", "11".repeat(32)),
            format!("0x{}", "22".repeat(32)),
        );
        let coin = crate::send::sui::GasCoin {
            id: [3; 32],
            version: 7,
            digest: [4; 32],
            balance: 200_000_000,
        };
        let prepared = crate::send::sui::prepare_transfer(
            &sender,
            &recipient,
            100_000_000,
            10_000_000,
            1_000,
            &[coin],
            Some(11),
            None,
        )
        .unwrap();
        let mut stored = transfer(
            Chain::Sui,
            (&sender, &recipient, "0.1"),
            None,
            Some((1_997_880, FeeBound::Estimate)),
            PreparedPayload::Sui(prepared),
        );
        let states = |stored: &mut StoredSend, ceiling: Option<&str>| {
            stored.view.review.network_fee.as_mut().unwrap().ceiling = ceiling.map(str::to_string);
        };
        states(&mut stored, Some("0.01"));
        reseal(&mut stored);
        stored.validate().unwrap();
        refused(&stored, "a ceiling below the budget", &|s| {
            states(s, Some("0.009"));
        });
        refused(&stored, "the charge alone", &|s| states(s, None));
    }

    fn icp(stored: &mut StoredSend) -> &mut crate::send::icp_stages::PreparedIcpTransaction {
        match &mut stored.prepared {
            PreparedPayload::Icp(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    #[test]
    fn an_icp_transfer_pays_what_its_view_shows() {
        let stored = transfer(
            Chain::Icp,
            (&"cd".repeat(32), &"ab".repeat(32), "1.5"),
            None,
            Some((10_000, FeeBound::Exact)),
            PreparedPayload::Icp(crate::send::icp_stages::PreparedIcpTransaction {
                sender: "cd".repeat(32),
                recipient: "ab".repeat(32),
                amount: 150_000_000,
                fee: 10_000,
                memo: 0,
                created_at_time_ns: 1,
                ingress_expiry_ns: 2,
                ledger_canister: Chain::Icp.icp_ledger_id().unwrap().into(),
                argument_hex: String::new(),
            }),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| icp(s).recipient = "ef".repeat(32)),
                ("another amount", &|s| icp(s).amount += 1),
                ("another fee", &|s| icp(s).fee += 1),
            ],
        );
    }

    fn algorand(stored: &mut StoredSend) -> &mut crate::send::algorand::PreparedAlgorandPayment {
        match &mut stored.prepared {
            PreparedPayload::Algorand(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    #[test]
    fn an_algorand_payment_pays_what_its_view_shows() {
        use crate::derivation::algorand::address_from_public_key;
        let sender = address_from_public_key(&[1; 32]);
        let recipient = address_from_public_key(&[2; 32]);
        let stored = transfer(
            Chain::Algorand,
            (&sender, &recipient, "1.5"),
            None,
            Some((1_000, FeeBound::Exact)),
            PreparedPayload::Algorand(crate::send::algorand::PreparedAlgorandPayment {
                sender: sender.clone(),
                receiver: recipient.clone(),
                amount: 1_500_000,
                fee: 1_000,
                first_valid: 1,
                last_valid: 1_000,
                genesis_id: "mainnet-v1.0".into(),
                genesis_hash: [0; 32],
                note: String::new(),
            }),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    algorand(s).receiver.clone_from(&sender)
                }),
                ("another amount", &|s| algorand(s).amount += 1),
                ("a note the review lacks", &|s| {
                    algorand(s).note = "deposit".into()
                }),
                ("a fee above the review", &|s| algorand(s).fee += 1),
            ],
        );
    }

    fn filecoin(stored: &mut StoredSend) -> &mut crate::send::filecoin::PreparedFilecoinMessage {
        match &mut stored.prepared {
            PreparedPayload::Filecoin(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_filecoin_message_pays_what_its_view_shows() {
        let sender = "f12oiips7bvuo3owfeietpqwhb6jf2zlcyoitbvra";
        let recipient = "f1mu7f2m4nbhnqsuphkeeujnecezbuxkwgru7el5a";
        let stored = transfer(
            Chain::Filecoin,
            (sender, recipient, "1.5"),
            None,
            Some((100_000_000, FeeBound::AtMost)),
            PreparedPayload::Filecoin(crate::send::filecoin::PreparedFilecoinMessage {
                sender: sender.into(),
                recipient: recipient.into(),
                nonce: 3,
                value: 1_500_000_000_000_000_000,
                method: 0,
                gas_limit: 1_000_000,
                gas_fee_cap: 100,
                gas_premium: 1,
            }),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    filecoin(s).recipient = sender.into()
                }),
                ("another amount", &|s| filecoin(s).value += 1),
                ("a fee above the review", &|s| filecoin(s).gas_fee_cap += 1),
            ],
        );
    }

    /// A replacement at a pending message's nonce is a payment as its view
    /// shows it, or as a cancel nothing sent to the wallet itself.
    #[test]
    fn a_replacement_at_a_nonce_pays_what_its_view_shows() {
        let sender = "f12oiips7bvuo3owfeietpqwhb6jf2zlcyoitbvra";
        let recipient = "f1mu7f2m4nbhnqsuphkeeujnecezbuxkwgru7el5a";
        let accepted = |to: &str, value: u128, cancel: bool| {
            let mut stored = transfer(
                Chain::Filecoin,
                (sender, to, &crate::amount::decimal::from_units(value, 18)),
                None,
                Some((100_000_000, FeeBound::AtMost)),
                PreparedPayload::Filecoin(crate::send::filecoin::PreparedFilecoinMessage {
                    sender: sender.into(),
                    recipient: to.into(),
                    nonce: 3,
                    value,
                    method: 0,
                    gas_limit: 1_000_000,
                    gas_fee_cap: 100,
                    gas_premium: 1,
                }),
            );
            stored.view.operation = Some(WalletOperation::ReplaceTransaction {
                replaced: crate::derivation::filecoin::message_cid(b"replaced").1,
                cancel,
                asset: None,
            });
            reseal(&mut stored);
            stored.validate().is_ok()
        };
        assert!(accepted(recipient, 5, false));
        assert!(accepted(sender, 0, true));
        for (to, value, cancel) in [(recipient, 0, true), (sender, 5, true), (sender, 0, false)] {
            assert!(!accepted(to, value, cancel), "{to} {value} {cancel}");
        }
    }

    fn tezos(stored: &mut StoredSend) -> &mut crate::send::tezos::PreparedTezosTransfer {
        match &mut stored.prepared {
            PreparedPayload::Tezos(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_tezos_transfer_pays_what_its_view_shows() {
        let sender = "tz1VQA4RP4fLjEEMW2FR4pE9kAg5abb5h5GL";
        let recipient = "tz1gud9W8wmESYFsjbyqUcD8ZPC3GHQy3zhD";
        let stored = transfer(
            Chain::Tezos,
            (sender, recipient, "1.5"),
            None,
            Some((1_000, FeeBound::AtMost)),
            PreparedPayload::Tezos(crate::send::tezos::PreparedTezosTransfer {
                chain_id: "NetXdQprcVkpaWU".into(),
                protocol: Chain::Tezos.tezos_network().unwrap().protocols[0]
                    .hash
                    .into(),
                branch: String::new(),
                expires_at_level: 100,
                source: sender.into(),
                destination: recipient.into(),
                amount: 1_500_000,
                reveal: None,
                transaction: crate::send::tezos::TezosLimits {
                    fee: 1_000,
                    counter: 3,
                    gas_limit: 1_000,
                    storage_limit: 0,
                },
            }),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    tezos(s).destination = sender.into()
                }),
                ("another amount", &|s| tezos(s).amount += 1),
                ("a fee above the review", &|s| tezos(s).transaction.fee += 1),
                ("storage the review does not state", &|s| {
                    tezos(s).transaction.storage_limit = 1
                }),
                ("a review stating no fee", &|s| {
                    s.view.review.network_fee = None
                }),
            ],
        );
    }

    fn vechain(stored: &mut StoredSend) -> &mut crate::send::vechain::PreparedVechainTransfer {
        match &mut stored.prepared {
            PreparedPayload::Vechain(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    /// A transfer to [`RECIPIENT`] whose 21,000 gas costs at most ten each.
    fn vechain_transfer(token: Option<&str>, amount: u128) -> PreparedPayload {
        PreparedPayload::Vechain(crate::send::vechain::PreparedVechainTransfer {
            chain_tag: Chain::Vechain.thor_network().unwrap().chain_tag(),
            sender: OWNER.into(),
            recipient: RECIPIENT.into(),
            token: token.map(Into::into),
            amount,
            block_ref: [0; 8],
            expiration: 720,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 10,
            gas: 21_000,
            nonce: [0; 8],
        })
    }

    #[test]
    fn a_vechain_transfer_pays_what_its_view_shows() {
        let chain = Chain::Vechain;
        let stored = transfer(
            chain,
            (OWNER, RECIPIENT, "1.5"),
            None,
            Some((210_000, FeeBound::AtMost)),
            vechain_transfer(None, 1_500_000_000_000_000_000),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    vechain(s).recipient = OTHER.into()
                }),
                ("another amount", &|s| vechain(s).amount += 1),
                ("a token sent instead", &|s| {
                    vechain(s).token = Some(TOKEN.into())
                }),
                ("another network", &|s| vechain(s).chain_tag ^= 1),
                ("a fee above the review", &|s| vechain(s).gas += 1),
                ("a review stating no fee", &|s| {
                    s.view.review.network_fee = None
                }),
            ],
        );
        let stored = transfer(
            chain,
            (OWNER, RECIPIENT, "1.5"),
            Some((TOKEN, 6)),
            Some((210_000, FeeBound::AtMost)),
            vechain_transfer(Some(TOKEN), 1_500_000),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    vechain(s).recipient = OTHER.into()
                }),
                ("another amount", &|s| vechain(s).amount += 1),
                ("another token", &|s| vechain(s).token = Some(OTHER.into())),
                ("the coin sent instead", &|s| vechain(s).token = None),
                ("other decimals", &|s| s.request.token_decimals = Some(18)),
            ],
        );
    }

    fn starknet(stored: &mut StoredSend) -> &mut crate::send::starknet::PreparedStarknetTransfer {
        match &mut stored.prepared {
            PreparedPayload::Starknet(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_starknet_transfer_pays_what_its_view_shows() {
        use crate::derivation::starknet::{decode_address, parse_felt};
        let chain = Chain::Starknet;
        let sender = "0x001f03432e214578b6ac859bd1d282e948a615bef54feaf8da02141d42a5f5fa";
        let recipient = "0x0424e0202bce2d9abbee87ee8faa8fd416bcf02ad8fe18d66320f23b1b07fc02";
        let payload = |token: &str, amount| {
            PreparedPayload::Starknet(crate::send::starknet::PreparedStarknetTransfer {
                chain_id: "SN_MAIN".into(),
                sender: decode_address(chain, sender).unwrap(),
                token: parse_felt(token).unwrap(),
                recipient: decode_address(chain, recipient).unwrap(),
                amount,
                nonce: 3,
                resource_bounds: crate::api::starknet_json_rpc::ResourceBounds::ZERO,
                deployment: None,
            })
        };
        let stored = transfer(
            chain,
            (sender, recipient, "1.5"),
            None,
            Some((0, FeeBound::AtMost)),
            payload(
                chain.starknet_network().unwrap().fee_token,
                1_500_000_000_000_000_000,
            ),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    starknet(s).recipient = decode_address(Chain::Starknet, sender).unwrap()
                }),
                ("another amount", &|s| starknet(s).amount += 1),
                ("another token", &|s| {
                    starknet(s).token = decode_address(Chain::Starknet, sender).unwrap()
                }),
                ("a review stating no fee", &|s| {
                    s.view.review.network_fee = None
                }),
            ],
        );
        let contract = "0x053c91253bc9682c04929ca02ed00b3e423f6710d2ee7e0d5ebb06f3ecf368a8";
        let stored = transfer(
            chain,
            (sender, recipient, "1.5"),
            Some((contract, 6)),
            Some((0, FeeBound::AtMost)),
            payload(contract, 1_500_000),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    starknet(s).recipient = decode_address(Chain::Starknet, sender).unwrap()
                }),
                ("another amount", &|s| starknet(s).amount += 1),
                ("another token", &|s| {
                    starknet(s).token = decode_address(Chain::Starknet, sender).unwrap()
                }),
                ("other decimals", &|s| s.request.token_decimals = Some(18)),
            ],
        );
    }

    const ADA_SENDER: &str = "addr1qx2kd28nq8ac5prwg32hhvudlwggpgfp8utlyqxu6wqgz62f79qsdmm5dsknt9ecr5w468r9ey0fxwkdrwh08ly3tu9sy0f4qd";
    const ADA_RECIPIENT: &str = "addr1q8zup8m9ue3p98kxlxl9q8rnyan8hw3ul282tsl9s326dfj088lvedv4zckcj24arcpasr0gua4c5gq4zw2rpcpjk2lq8cmd9l";

    fn cardano(stored: &mut StoredSend) -> &mut crate::send::cardano::PreparedCardanoTransaction {
        match &mut stored.prepared {
            PreparedPayload::Cardano(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_cardano_transfer_pays_what_its_view_shows() {
        use crate::send::cardano::{CardanoInput, CardanoOutput};
        let stored = transfer(
            Chain::Cardano,
            (ADA_SENDER, ADA_RECIPIENT, "1.5"),
            None,
            Some((170_000, FeeBound::Exact)),
            PreparedPayload::Cardano(crate::send::cardano::PreparedCardanoTransaction {
                inputs: vec![CardanoInput {
                    address: ADA_SENDER.into(),
                    path: None,
                    tx_hash: "11".repeat(32),
                    tx_index: 0,
                    lovelace: 5_000_000,
                    assets: vec![],
                    script_size: 0,
                }],
                outputs: vec![
                    CardanoOutput {
                        address: ADA_RECIPIENT.into(),
                        lovelace: 1_500_000,
                        assets: vec![],
                    },
                    CardanoOutput {
                        address: ADA_SENDER.into(),
                        lovelace: 3_330_000,
                        assets: vec![],
                    },
                ],
                fee: 170_000,
                ttl: 7200,
                script: None,
                message: vec![],
                staking: None,
            }),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    cardano(s).outputs[0].address = ADA_SENDER.into()
                }),
                ("another amount", &|s| cardano(s).outputs[0].lovelace += 1),
                ("change to another", &|s| {
                    cardano(s).outputs[1].address = ADA_RECIPIENT.into()
                }),
                ("a message signed but not shown", &|s| {
                    cardano(s).message = vec!["x".into()]
                }),
                ("a memo shown but not signed", &|s| {
                    shows_memo(s, crate::registry::PaymentMemoKind::MemoText)
                }),
                ("a fee above the review", &|s| cardano(s).fee += 1),
            ],
        );
    }

    /// A Cardano asset's payment: the first output carries exactly the
    /// amount of that asset to the recipient, and the rest returns.
    #[test]
    fn a_cardano_asset_payment_pays_what_its_view_shows() {
        use crate::send::cardano::{CardanoAssetAmount, CardanoInput, CardanoOutput};
        const ASSET: &str =
            "d5e6bf0500378d4f0da4e8dde6becec7621cd8cbf5cbb9b87013d4cc.537061636542756430";
        const SAME_POLICY: &str =
            "d5e6bf0500378d4f0da4e8dde6becec7621cd8cbf5cbb9b87013d4cc.537061636542756431";
        let held = |quantity| {
            vec![CardanoAssetAmount {
                asset: ASSET.into(),
                quantity,
            }]
        };
        let stored = transfer(
            Chain::Cardano,
            (ADA_SENDER, ADA_RECIPIENT, "1.5"),
            Some((ASSET, 6)),
            Some((170_000, FeeBound::Exact)),
            PreparedPayload::Cardano(crate::send::cardano::PreparedCardanoTransaction {
                inputs: vec![CardanoInput {
                    address: ADA_SENDER.into(),
                    path: None,
                    tx_hash: "11".repeat(32),
                    tx_index: 0,
                    lovelace: 5_000_000,
                    assets: held(2_000_000),
                    script_size: 0,
                }],
                outputs: vec![
                    CardanoOutput {
                        address: ADA_RECIPIENT.into(),
                        lovelace: 1_150_000,
                        assets: held(1_500_000),
                    },
                    CardanoOutput {
                        address: ADA_SENDER.into(),
                        lovelace: 3_680_000,
                        assets: held(500_000),
                    },
                ],
                fee: 170_000,
                ttl: 7200,
                script: None,
                message: vec![],
                staking: None,
            }),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    cardano(s).outputs[0].address = ADA_SENDER.into()
                }),
                ("another amount", &|s| {
                    cardano(s).outputs[0].assets[0].quantity += 1
                }),
                ("another asset", &|s| {
                    cardano(s).outputs[0].assets[0].asset = SAME_POLICY.into()
                }),
                ("an asset sent too", &|s| {
                    cardano(s).outputs[0].assets.push(CardanoAssetAmount {
                        asset: SAME_POLICY.into(),
                        quantity: 1,
                    })
                }),
                ("more ADA carried than shown", &|s| {
                    cardano(s).outputs[0].lovelace += 1
                }),
                ("other decimals", &|s| s.request.token_decimals = Some(0)),
            ],
        );
    }

    /// A rune's send moves the reviewed amount of that rune to its first
    /// output, the recipient's, and the rest to the second, the wallet's.
    #[test]
    fn a_rune_transfer_pays_what_its_view_shows() {
        use crate::send::runes::{RuneId, transfer_runestone};
        let chain = Chain::Bitcoin;
        let stone = |rune: &str, amount, output, pointer| {
            transfer_runestone(RuneId::parse(rune).unwrap(), amount, output, pointer)
        };
        let mut stored = transfer(
            chain,
            (BTC_SENDER, BTC_RECIPIENT, "1.5"),
            Some(("840000:3", 2)),
            Some((10_000, FeeBound::Exact)),
            PreparedPayload::AccountTransfer(crate::send::account_utxo::PreparedAccountTransfer {
                inputs: spending(chain, BTC_SENDER, 100_000),
                outputs: vec![
                    (script(chain, BTC_RECIPIENT), 546),
                    (script(chain, BTC_SENDER), 546),
                    (stone("840000:3", 150, 0, 1), 0),
                    (script(chain, BTC_SENDER), 88_908),
                ],
                fee: 10_000,
                protocol: crate::send::account_utxo::AccountProtocol::Bitcoin,
                silent_payments: Vec::new(),
            }),
        );
        stored.view.review.transfer_terms = stored.expected_transfer_terms();
        reseal(&mut stored);
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    outputs(s)[0].0 = script(Chain::Bitcoin, BTC_OTHER)
                }),
                ("another amount", &|s| {
                    outputs(s)[2].0 = stone("840000:3", 151, 0, 1)
                }),
                ("another rune", &|s| {
                    outputs(s)[2].0 = stone("840000:4", 150, 0, 1)
                }),
                ("the rest of the rune sent too", &|s| {
                    outputs(s)[2].0 = stone("840000:3", 150, 0, 0)
                }),
                ("the wallet's rune output to another", &|s| {
                    outputs(s)[1].0 = script(Chain::Bitcoin, BTC_OTHER)
                }),
                ("change to another", &|s| {
                    outputs(s)[3].0 = script(Chain::Bitcoin, BTC_OTHER)
                }),
                ("other decimals", &|s| s.request.token_decimals = Some(0)),
            ],
        );
    }

    /// A jetton's payload names its master and amount; the signer reads the
    /// recipient from the request.
    #[test]
    fn a_jetton_transfer_pays_what_its_view_shows() {
        fn jetton(
            stored: &mut StoredSend,
        ) -> (&mut u128, &mut crate::send::ton::PreparedJettonTransfer) {
            match &mut stored.prepared {
                PreparedPayload::Ton {
                    amount,
                    jetton: Some(jetton),
                    ..
                } => (amount, jetton),
                _ => unreachable!(),
            }
        }
        let master = format!("0:{}", "44".repeat(32));
        let stored = transfer(
            Chain::Ton,
            (
                &format!("0:{}", "11".repeat(32)),
                &format!("0:{}", "33".repeat(32)),
                "1.5",
            ),
            Some((master.as_str(), 6)),
            Some((
                Chain::Ton.static_fee_units().unwrap() + 50_000_000,
                FeeBound::Estimate,
            )),
            PreparedPayload::Ton {
                seqno: 3,
                amount: 1_500_000,
                valid_until: 100,
                jetton: Some(crate::send::ton::PreparedJettonTransfer {
                    master: master.clone(),
                    source_wallet: format!("0:{}", "55".repeat(32)),
                    attached_nanotons: 50_000_000,
                }),
            },
        );
        bound(
            &stored,
            false,
            &[
                ("another amount", &|s| *jetton(s).0 += 1),
                ("another jetton", &|s| {
                    jetton(s).1.master = format!("0:{}", "66".repeat(32))
                }),
                ("more coin attached than the fee states", &|s| {
                    jetton(s).1.attached_nanotons += 1
                }),
                ("other decimals", &|s| s.request.token_decimals = Some(9)),
            ],
        );
    }

    /// A NEAR token's payload names its contract, recipient, amount, gas
    /// and the deposit that registers the recipient, and holds the message
    /// those encode to.
    #[test]
    fn a_near_token_transfer_pays_what_its_view_shows() {
        const TOKEN: &str = "usdt.tether-token.near";
        const GAS: u64 = 30_000_000_000_000;
        const DEPOSIT: Option<u128> = Some(1_250_000_000_000_000_000_000);
        let payload = |recipient: &str, amount, token| {
            near_transfer(
                "alice.near",
                recipient,
                amount,
                token,
                1_000_000_000_000_000_000,
            )
        };
        let stored = transfer(
            Chain::Near,
            ("alice.near", "bob.near", "1.5"),
            Some((TOKEN, 6)),
            Some((1_000_000_000_000_000_000, FeeBound::AtMost)),
            payload("bob.near", 1_500_000, Some((TOKEN, GAS, DEPOSIT))),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    s.prepared = payload("mallory.near", 1_500_000, Some((TOKEN, GAS, DEPOSIT)))
                }),
                ("another amount", &|s| {
                    s.prepared = payload("bob.near", 1_500_001, Some((TOKEN, GAS, DEPOSIT)))
                }),
                ("another token", &|s| {
                    s.prepared = payload("bob.near", 1_500_000, Some(("wrap.near", GAS, DEPOSIT)))
                }),
                ("the coin sent instead", &|s| {
                    s.prepared = payload("bob.near", 1_500_000, None)
                }),
                ("more gas than a token call may burn", &|s| {
                    s.prepared = payload("bob.near", 1_500_000, Some((TOKEN, GAS + 1, DEPOSIT)))
                }),
                ("another deposit than shown", &|s| {
                    s.prepared = payload("bob.near", 1_500_000, Some((TOKEN, GAS, Some(1))))
                }),
                ("another message", &another_near_message),
                ("other decimals", &|s| s.request.token_decimals = Some(24)),
            ],
        );
    }

    /// A TRC-20 and a TRC-10 transfer's raw transactions are built again
    /// from the view and compared.
    #[test]
    fn a_tron_token_transfer_pays_what_its_view_shows() {
        use crate::send::tron::{TRC20_FEE_LIMIT_SUN, Transfer, prepare_transfer};
        const SENDER: &str = "THHsfg2eNiv6MSXC4y5d4t5wkvRVADRKiF";
        const RECIPIENT: &str = "T9yD14Nj9j7xAB4dbGeiX9h8unkKHxuWwb";
        const USDT: &str = "TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t";
        fn block() -> crate::api::tron_http::BlockReference {
            // A block id starts with its number, big-endian.
            let mut id = [7; 32];
            id[..8].copy_from_slice(&70_000_000u64.to_be_bytes());
            crate::api::tron_http::BlockReference {
                number: 70_000_000,
                id,
                timestamp_ms: 1_700_000_000_000,
            }
        }
        fn paying(s: &mut StoredSend, transfer: Transfer<'_>) {
            s.prepared =
                PreparedPayload::Tron(prepare_transfer(SENDER, transfer, block()).unwrap());
        }
        let trc20 = |to, amount| Transfer::Token {
            contract: USDT,
            to,
            amount,
            fee_limit: TRC20_FEE_LIMIT_SUN,
        };
        let stored = transfer(
            Chain::Tron,
            (SENDER, RECIPIENT, "1.5"),
            Some((USDT, 6)),
            None,
            PreparedPayload::Tron(
                prepare_transfer(SENDER, trc20(RECIPIENT, 1_500_000), block()).unwrap(),
            ),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| paying(s, trc20(USDT, 1_500_000))),
                ("another amount", &|s| {
                    paying(s, trc20(RECIPIENT, 1_500_001))
                }),
                ("another token", &|s| {
                    paying(
                        s,
                        Transfer::Token {
                            contract: SENDER,
                            to: RECIPIENT,
                            amount: 1_500_000,
                            fee_limit: TRC20_FEE_LIMIT_SUN,
                        },
                    )
                }),
                ("a higher fee limit", &|s| {
                    paying(
                        s,
                        Transfer::Token {
                            contract: USDT,
                            to: RECIPIENT,
                            amount: 1_500_000,
                            fee_limit: TRC20_FEE_LIMIT_SUN + 1,
                        },
                    )
                }),
                ("other decimals", &|s| s.request.token_decimals = Some(18)),
            ],
        );
        let trc10 = |asset_id, to, amount| Transfer::Trc10 {
            asset_id,
            to,
            amount,
        };
        let stored = transfer(
            Chain::Tron,
            (SENDER, RECIPIENT, "1.5"),
            Some(("1002000", 6)),
            None,
            PreparedPayload::Tron(
                prepare_transfer(SENDER, trc10("1002000", RECIPIENT, 1_500_000), block()).unwrap(),
            ),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    paying(s, trc10("1002000", USDT, 1_500_000))
                }),
                ("another amount", &|s| {
                    paying(s, trc10("1002000", RECIPIENT, 1_500_001))
                }),
                ("another asset", &|s| {
                    paying(s, trc10("1002001", RECIPIENT, 1_500_000))
                }),
                ("other decimals", &|s| s.request.token_decimals = Some(0)),
            ],
        );
    }

    /// An Aptos fungible asset's and a coin type's messages are built again
    /// from the view and compared.
    #[test]
    fn an_aptos_token_transfer_pays_what_its_view_shows() {
        let sender = format!("0x{}", "11".repeat(32));
        let recipient = format!("0x{}", "22".repeat(32));
        let other = format!("0x{}", "33".repeat(32));
        let asset = format!("0x{}", "44".repeat(32));
        let coin = format!("{asset}::coin::USDC");
        for (token, another) in [
            (asset.as_str(), other.as_str()),
            (coin.as_str(), "0x1::aptos_coin::AptosCoin"),
        ] {
            let payload = |to: &str, amount, token: &str| {
                PreparedPayload::Aptos(
                    crate::send::aptos::prepare_token_transfer(
                        &sender,
                        to,
                        amount,
                        3,
                        100,
                        2_000,
                        1_700_000_000,
                        Chain::Aptos.aptos_chain_id().unwrap(),
                        token,
                    )
                    .unwrap(),
                )
            };
            let stored = transfer(
                Chain::Aptos,
                (&sender, &recipient, "1.5"),
                Some((token, 6)),
                Some((200_000, FeeBound::AtMost)),
                payload(&recipient, 1_500_000, token),
            );
            bound(
                &stored,
                true,
                &[
                    ("another recipient", &|s| {
                        s.prepared = payload(&other, 1_500_000, token)
                    }),
                    ("another amount", &|s| {
                        s.prepared = payload(&recipient, 1_500_001, token)
                    }),
                    ("another token", &|s| {
                        s.prepared = payload(&recipient, 1_500_000, another)
                    }),
                    ("other decimals", &|s| s.request.token_decimals = Some(8)),
                ],
            );
        }
    }

    /// An SPL token's message is compiled again from the view and compared,
    /// and the token the payload names is the view's.
    #[test]
    fn a_solana_token_transfer_pays_what_its_view_shows() {
        use crate::send::solana_token::PreparedSolanaTokenTransfer;
        const PAYER: [u8; 32] = [1; 32];
        const RECIPIENT: [u8; 32] = [2; 32];
        const MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
        const OTHER_MINT: &str = "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB";
        fn blockhash() -> String {
            bs58::encode([3; 32]).into_string()
        }
        fn paying(recipient: [u8; 32], mint: &str, amount: u64) -> PreparedPayload {
            let token = PreparedSolanaTokenTransfer {
                mint: mint.into(),
                program: "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".into(),
                decimals: 6,
                amount,
                fee: None,
                hook: None,
                account_rent: None,
            };
            PreparedPayload::Solana(crate::send::solana::PreparedSolanaTransaction {
                payer: PAYER,
                blockhash: blockhash(),
                last_valid_block_height: 150,
                blockhash_slot: 1,
                message: token
                    .message(&PAYER, &recipient, &Default::default(), &blockhash())
                    .unwrap(),
                account_seed: None,
                network_fee: None,
                stake_rent: None,
                token: Some(token),
            })
        }
        let stored = transfer(
            Chain::Solana,
            (
                &bs58::encode(PAYER).into_string(),
                &bs58::encode(RECIPIENT).into_string(),
                "1.5",
            ),
            Some((MINT, 6)),
            Some((5_000, FeeBound::Estimate)),
            paying(RECIPIENT, MINT, 1_500_000),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    s.prepared = paying([4; 32], MINT, 1_500_000)
                }),
                ("another amount", &|s| {
                    s.prepared = paying(RECIPIENT, MINT, 1_500_001)
                }),
                ("another token", &|s| {
                    s.prepared = paying(RECIPIENT, OTHER_MINT, 1_500_000)
                }),
                ("another message under the token shown", &|s| {
                    let PreparedPayload::Solana(other) = paying([4; 32], MINT, 1_500_000) else {
                        unreachable!()
                    };
                    match &mut s.prepared {
                        PreparedPayload::Solana(prepared) => prepared.message = other.message,
                        _ => unreachable!(),
                    }
                }),
                ("other decimals", &|s| s.request.token_decimals = Some(9)),
            ],
        );
    }

    fn substrate(
        stored: &mut StoredSend,
    ) -> &mut crate::send::substrate::PreparedSubstrateTransaction {
        match &mut stored.prepared {
            PreparedPayload::Substrate(prepared) => prepared,
            _ => unreachable!(),
        }
    }

    /// A Substrate transfer's call is encoded again from the view and
    /// compared, the coin's and an asset's.
    #[test]
    fn a_substrate_transfer_pays_what_its_view_shows() {
        use crate::api::substrate_json_rpc::AssetTransferCall;
        use crate::send::substrate::{
            PreparedAssetTransfer, PreparedSubstrateTransaction, asset_transfer_call,
            native_transfer_call,
        };
        let chain = Chain::Polkadot;
        let address = |key: [u8; 32]| {
            crate::derivation::primitives::encode_ss58(&key, chain.ss58_prefix().unwrap())
        };
        let (sender, recipient) = (address([1; 32]), address([2; 32]));
        let runtime = crate::api::substrate_json_rpc::tests::runtime_fixture(chain);
        let payload = |call_data, amount, asset| {
            PreparedPayload::Substrate(PreparedSubstrateTransaction {
                runtime: runtime.clone(),
                sender: [1; 32],
                call_data,
                nonce: 3,
                amount,
                asset,
                fee: 160_000_000,
                finalized_number: 1_000,
                finalized_hash: [3; 32],
                era_period: 512,
            })
        };
        let coin = |to: [u8; 32], amount| native_transfer_call(&runtime, &to, amount);
        let stored = transfer(
            chain,
            (&sender, &recipient, "1.5"),
            None,
            Some((160_000_000, FeeBound::Estimate)),
            payload(coin([2; 32], 15_000_000_000), 15_000_000_000, None),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    substrate(s).call_data = coin([4; 32], 15_000_000_000)
                }),
                ("another amount", &|s| {
                    substrate(s).call_data = coin([2; 32], 15_000_000_001)
                }),
                ("another call", &|s| substrate(s).call_data[1] ^= 1),
                ("bytes after the call", &|s| substrate(s).call_data.push(0)),
                ("another sender", &|s| substrate(s).sender = [4; 32]),
                ("a fee above the review", &|s| substrate(s).fee += 1),
            ],
        );

        let asset = |id, to: [u8; 32], amount| {
            let asset = PreparedAssetTransfer {
                id,
                recipient: to,
                amount,
                decimals: 6,
            };
            let call = AssetTransferCall {
                pallet: 50,
                call: 8,
            };
            payload(asset_transfer_call(call, &asset), 0, Some(asset))
        };
        let stored = transfer(
            chain,
            (&sender, &recipient, "1.5"),
            Some(("1984", 6)),
            Some((160_000_000, FeeBound::Estimate)),
            asset(1984, [2; 32], 1_500_000),
        );
        bound(
            &stored,
            true,
            &[
                ("another recipient", &|s| {
                    s.prepared = asset(1984, [4; 32], 1_500_000)
                }),
                ("another amount", &|s| {
                    s.prepared = asset(1984, [2; 32], 1_500_001)
                }),
                ("another asset", &|s| {
                    s.prepared = asset(1337, [2; 32], 1_500_000)
                }),
                ("a call the payload's asset does not name", &|s| {
                    let PreparedPayload::Substrate(other) = asset(1984, [4; 32], 1_500_000) else {
                        unreachable!()
                    };
                    substrate(s).call_data = other.call_data;
                }),
                ("other decimals", &|s| s.request.token_decimals = Some(10)),
            ],
        );
    }
}

mod high_fee_tests {
    use super::*;
    use crate::registry::Chain;
    use crate::send::{SendExecutionRequest, SendPayment};
    use crate::store::state::FiatCurrency;

    const OWNER: &str = "0x1111111111111111111111111111111111111111";
    const RECIPIENT: &str = "0x2222222222222222222222222222222222222222";
    const TOKEN: &str = "0x3333333333333333333333333333333333333333";

    fn request(chain: Chain, amount: &str, token: Option<(&str, u32)>) -> SendExecutionRequest {
        SendExecutionRequest {
            chain_id: chain,
            wallet_id: "wallet".into(),
            to_address: RECIPIENT.into(),
            amount_str: amount.into(),
            contract_address: token.map(|(contract, _)| contract.into()),
            token_standard: None,
            token_decimals: token.map(|(_, places)| places),
            fee_rate_svb: None,
            fee_sat: None,
            gas_budget: None,
            fee_amount: None,
            evm_overrides: None,
            memo: None,
            coins: Vec::new(),
            additional_payments: Vec::new(),
            fee_priority: None,
            expires_at: None,
            references: Vec::new(),
        }
    }

    /// A fee worth `fee` dollars and an amount worth `amount`, at half a
    /// unit of the display currency to the dollar.
    fn worth(fee: Option<f64>, amount: Option<f64>) -> ReviewValues {
        let worth = |usd: Option<f64>| Worth {
            usd,
            display: usd.map(|usd| usd / 2.0),
        };
        ReviewValues {
            fee: worth(fee),
            amount: worth(amount),
            currency: FiatCurrency::Eur,
        }
    }

    fn is_high(request: &SendExecutionRequest, fee: &str, values: ReviewValues) -> bool {
        ReviewWarning::high_fee(request, "SYM", fee, &values).is_some()
    }

    /// A tenth of the amount is high and one unit less is not. Where a tenth
    /// is no whole unit, the first unit above it is high.
    #[test]
    fn a_fee_is_high_from_a_tenth_of_the_amount() {
        let unpriced = ReviewValues::default();
        for (chain, amount, high, low) in [
            (Chain::Ethereum, "1", "0.1", "0.099999999999999999"),
            (Chain::Bitcoin, "0.00000011", "0.00000002", "0.00000001"),
            (Chain::Bitcoin, "0.0001", "0.00001", "0.00000999"),
            // Many times the amount.
            (Chain::Bitcoin, "0.0001", "0.05", "0"),
        ] {
            let request = request(chain, amount, None);
            assert!(is_high(&request, high, unpriced), "{chain} {high}");
            assert!(!is_high(&request, low, unpriced), "{chain} {low}");
        }
        assert_eq!(
            ReviewWarning::high_fee(
                &request(Chain::Ethereum, "1.0", None),
                "SYM",
                "0.2",
                &worth(Some(400.0), Some(2_000.0)),
            ),
            Some(ReviewWarning::HighFee {
                fee: "0.2".into(),
                amount: "1".into(),
                symbol: "SYM".into(),
                fee_value: Some(200.0),
                amount_value: Some(1_000.0),
                currency: FiatCurrency::Eur,
            })
        );
        // Nothing is sent, so nothing is out of proportion.
        assert!(!is_high(
            &request(Chain::Ethereum, "0", None),
            "0.1",
            unpriced
        ));
    }

    /// The comparison is of units. As floating-point numbers the fee one
    /// unit below a tenth and the tenth are one number.
    #[test]
    fn the_largest_amounts_compare_exactly() {
        let units = |units: u128| crate::amount::decimal::from_units(units, 18);
        let tenth = u128::MAX.div_ceil(10);
        assert_eq!((tenth - 1) as f64, tenth as f64);
        let request = request(Chain::Ethereum, &units(u128::MAX), None);
        assert!(is_high(&request, &units(tenth), ReviewValues::default()));
        assert!(!is_high(
            &request,
            &units(tenth - 1),
            ReviewValues::default()
        ));
    }

    /// Every payment of a send counts, not the first alone.
    #[test]
    fn a_fee_is_compared_with_everything_sent() {
        let mut several = request(Chain::Bitcoin, "0.0001", None);
        assert!(is_high(&several, "0.00001", ReviewValues::default()));
        several.additional_payments = vec![SendPayment {
            address: "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu".into(),
            amount: "0.0002".into(),
            memo: None,
        }];
        assert!(!is_high(&several, "0.00001", ReviewValues::default()));
        assert!(!is_high(&several, "0.00002999", ReviewValues::default()));
        let Some(ReviewWarning::HighFee { amount, .. }) =
            ReviewWarning::high_fee(&several, "SYM", "0.00003", &ReviewValues::default())
        else {
            panic!("a tenth of everything sent is high");
        };
        assert_eq!(amount, "0.0003");
    }

    /// Whatever the send path reads as an amount is compared: one with spaces
    /// around it, which builds, has a high fee as the same without them does.
    #[test]
    fn every_amount_that_builds_is_compared() {
        for amount in ["0.1", " 0.1", "0.1 ", "00.100", ".1", "\t0.1\n"] {
            crate::amount::input::parse_raw_amount(amount, 18).unwrap();
            let mut request = request(Chain::Ethereum, amount, None);
            let Some(ReviewWarning::HighFee { amount: sent, .. }) =
                ReviewWarning::high_fee(&request, "SYM", "0.02", &ReviewValues::default())
            else {
                panic!("{amount:?} is compared");
            };
            assert_eq!(sent, "0.1");
            request.additional_payments = vec![SendPayment {
                address: RECIPIENT.into(),
                amount: amount.into(),
                memo: None,
            }];
            assert_eq!(sent_amount(&request).as_deref(), Some("0.2"), "{amount:?}");
        }
    }

    /// A token's fee is in another asset: what the two are worth decides,
    /// and without a price for both nothing does.
    #[test]
    fn a_fee_in_another_asset_is_compared_by_value() {
        let token = request(Chain::Ethereum, "20", Some((TOKEN, 6)));
        assert!(is_high(&token, "0.001", worth(Some(2.0), Some(20.0))));
        assert!(!is_high(&token, "0.001", worth(Some(1.99), Some(20.0))));
        for unpriced in [
            worth(None, Some(20.0)),
            worth(Some(20.0), None),
            worth(None, None),
        ] {
            // The fee is a tenth of the amount as a number, which says nothing.
            assert!(!is_high(&token, "2", unpriced));
        }
        // VET pays its fee in VTHO, and VTHO in itself.
        let vet = request(Chain::Vechain, "20", None);
        assert!(!is_high(&vet, "2", ReviewValues::default()));
        assert!(is_high(&vet, "0.001", worth(Some(2.0), Some(20.0))));
        let energy = Chain::Vechain.fee_token_contract().unwrap();
        let vtho = request(Chain::Vechain, "20", Some((energy, 18)));
        assert!(is_high(&vtho, "2", ReviewValues::default()));
        assert!(!is_high(&vtho, "1.9", ReviewValues::default()));
    }

    /// A fee known to be worth less than a dollar is nothing to stop for,
    /// whatever its share; one of unknown worth is judged by its share.
    #[test]
    fn a_fee_worth_less_than_a_dollar_is_never_high() {
        let coin = request(Chain::Ethereum, "0.0005", None);
        assert!(!is_high(&coin, "0.0004", worth(Some(0.99), Some(1.2))));
        assert!(is_high(&coin, "0.0004", worth(Some(1.0), Some(1.2))));
        assert!(is_high(&coin, "0.0004", worth(None, None)));
        let token = request(Chain::Ethereum, "1", Some((TOKEN, 6)));
        assert!(!is_high(&token, "0.0004", worth(Some(0.99), Some(1.0))));
        assert!(is_high(&token, "0.0004", worth(Some(1.0), Some(1.0))));
    }

    #[test]
    fn a_test_network_fee_is_never_high() {
        for chain in [Chain::EthereumSepolia, Chain::BitcoinTestnet] {
            let request = request(chain, "0.0001", None);
            assert!(!is_high(&request, "0.05", ReviewValues::default()));
            assert!(!is_high(&request, "0.05", worth(Some(100.0), Some(1.0))));
        }
    }

    /// An ether or token transfer whose gas costs at most a hundredth of an
    /// ether, as its build hands it over: `review` as it stands then.
    fn artifact(
        amount: &str,
        token: Option<(&str, u32)>,
        review: SendArtifactReview,
        values: ReviewValues,
    ) -> StoredSend {
        let request = request(Chain::Ethereum, amount, token);
        let call =
            crate::send::evm::transfer_call(Chain::Ethereum, RECIPIENT, amount, token).unwrap();
        StoredSend::prepared(
            NewArtifact {
                request,
                prepared: PreparedPayload::Evm(crate::send::evm::PreparedEvmTransaction {
                    chain_id: 1,
                    nonce: 7,
                    max_fee_per_gas: 100_000_000_000,
                    max_priority_fee_per_gas: 1,
                    gas_limit: 100_000,
                    to: call.to,
                    value_wei: call.value,
                    data: call.data,
                    access_list: vec![],
                    additional_fee_wei: 0,
                }),
                sender: OWNER.into(),
                asset: token.map_or("ETH", |(contract, _)| contract).into(),
                symbol: "SYM".into(),
                staking: None,
                operation: None,
                review,
                signing_payload_hex: String::new(),
            },
            |_, _| values,
        )
        .unwrap()
    }

    fn quoted(fee: &str) -> SendArtifactReview {
        SendArtifactReview {
            network_fee: Some(NetworkFee {
                amount: fee.into(),
                bound: FeeBound::Estimate,
                value: None,
                ceiling: None,
            }),
            ..SendArtifactReview::default()
        }
    }

    /// A review that states no fee, as a build without a quote makes, states
    /// the most the built transaction can cost, and the total with it where
    /// the fee is paid in the asset sent. One that states a fee keeps it.
    #[test]
    fn a_transfer_built_without_a_quote_states_its_own_fee() {
        let values = worth(Some(30.0), None);
        let coin = artifact("1", None, SendArtifactReview::default(), values).view;
        assert_eq!(
            coin.review.network_fee,
            Some(NetworkFee {
                amount: "0.01".into(),
                bound: FeeBound::AtMost,
                value: Some(15.0),
                ceiling: None,
            })
        );
        assert_eq!(coin.review.total.as_deref(), Some("1.01"));
        let token = artifact("1", Some((TOKEN, 6)), SendArtifactReview::default(), values).view;
        assert_eq!(token.review.network_fee.unwrap().amount, "0.01");
        assert_eq!(token.review.total, None);
        let kept = artifact("1", None, quoted("0.02"), values).view.review;
        let fee = kept.network_fee.unwrap();
        assert_eq!(
            (fee.amount.as_str(), fee.bound, fee.value),
            ("0.02", FeeBound::Estimate, Some(15.0))
        );
        assert_eq!(kept.total, None);
    }

    /// The artifact's review carries the warning of the fee it states, once,
    /// and its digest binds it: a row it was taken out of is refused.
    #[test]
    fn an_artifact_warns_of_the_fee_its_review_states() {
        for review in [SendArtifactReview::default(), quoted("0.01")] {
            let quiet = artifact("0.11", None, review.clone(), ReviewValues::default());
            assert!(quiet.view.review.warnings.is_empty());
            let warned = artifact("0.1", None, review, ReviewValues::default());
            assert_eq!(
                warned.view.review.warnings,
                [ReviewWarning::HighFee {
                    fee: "0.01".into(),
                    amount: "0.1".into(),
                    symbol: "SYM".into(),
                    fee_value: None,
                    amount_value: None,
                    currency: FiatCurrency::Usd,
                }]
            );
            warned.validate().unwrap();
            let mut silenced = warned.clone();
            silenced.view.review.warnings.clear();
            assert!(silenced.validate().is_err());
            // It survives the row it is stored in.
            let row = serde_json::to_string(&warned).unwrap();
            let loaded = StoredSend::decode(&row).unwrap();
            assert_eq!(loaded.view.review.warnings, warned.view.review.warnings);
            loaded.validate().unwrap();
        }
        let token = |fee, amount| {
            artifact(
                "20",
                Some((TOKEN, 6)),
                quoted("0.01"),
                worth(Some(fee), Some(amount)),
            )
            .view
            .review
            .warnings
            .len()
        };
        assert_eq!((token(2.0, 20.0), token(2.0, 20.1)), (1, 0));
    }

    /// Only an amount the transaction moves can make its fee high: a
    /// payment, a replacement or a stake, not a call, a closing account's
    /// balance, a token's count or a claim.
    #[test]
    fn only_what_moves_an_amount_has_a_high_fee() {
        use crate::staking::{StakingAction, StakingRequest};
        let sends = |operation: Option<WalletOperation>| {
            let mut stored = artifact("0.1", None, quoted("0.01"), ReviewValues::default());
            stored.view.operation = operation;
            stored.sends_an_amount()
        };
        let text = String::new;
        assert!(sends(None));
        for moves in [
            WalletOperation::ShieldTransparent { amount: text() },
            WalletOperation::ShieldedPayment { memo: None },
            WalletOperation::ReplaceTransaction {
                replaced: text(),
                cancel: false,
                asset: None,
            },
            WalletOperation::ReplaceTransaction {
                replaced: text(),
                cancel: true,
                asset: None,
            },
            WalletOperation::ChildPaysForParent {
                parent: text(),
                vout: 0,
                package_fee_rate: text(),
            },
        ] {
            assert!(sends(Some(moves.clone())), "{moves:?}");
        }
        for moves_none in [
            WalletOperation::RevokeApproval {
                token: text(),
                spender: text(),
                approval: crate::api::evm_approvals::ApprovalKind::Allowance,
            },
            WalletOperation::CloseAccount {
                destination: text(),
                reserve: text(),
                removed_objects: 0,
            },
            WalletOperation::CloseTokenAccounts {
                accounts: vec![],
                rent: text(),
            },
            WalletOperation::MergeCoins {
                coin_type: text(),
                objects: 2,
            },
            WalletOperation::TrustAsset {
                asset: text(),
                reserve: text(),
            },
            WalletOperation::RemoveTrustLine {
                asset: text(),
                reserve: text(),
            },
            WalletOperation::TransferNft {
                contract: text(),
                standard: crate::registry::NftStandard::Erc721,
                token_id: text(),
                quantity: text(),
                collection: text(),
            },
            WalletOperation::DeleteAccessKey {
                public_key: text(),
                receiver: text(),
            },
            WalletOperation::RefundTokenStorage {
                contract: text(),
                refund: text(),
            },
            WalletOperation::CancelMultisig {
                session_id: text(),
                account: text(),
                transaction: text(),
                timepoint: text(),
                deposit: text(),
            },
            WalletOperation::ClaimStakingRewards { rewards: text() },
        ] {
            assert!(!sends(Some(moves_none.clone())), "{moves_none:?}");
        }
        let stakes = |chain: Chain, action: StakingAction| {
            let mut stored = artifact("0.1", None, quoted("0.01"), ReviewValues::default());
            stored.view.chain_id = chain;
            stored.view.staking = Some(StakingRequest {
                chain_id: chain,
                wallet_id: "wallet".into(),
                action,
                amount: None,
                validator_id: None,
                position_id: None,
                lockup_seconds: None,
                registration_wallet_id: None,
            });
            stored.sends_an_amount()
        };
        assert!(stakes(Chain::Solana, StakingAction::Stake));
        assert!(stakes(Chain::Bitcoin, StakingAction::Withdraw));
        assert!(!stakes(Chain::Solana, StakingAction::ClaimRewards));
        // Its amount is everything the stake key holds, which stays.
        assert!(!stakes(Chain::Cardano, StakingAction::Stake));
        assert!(!stakes(Chain::Cardano, StakingAction::DelegateVote));
    }

    /// The payloads whose stage writes no fee into the request say it
    /// themselves, and the rest state the fee their stage wrote there.
    #[test]
    fn each_payload_states_the_fee_it_carries() {
        let mut stored = artifact("0.1", None, quoted("0.01"), ReviewValues::default());
        let transfer = PreparedAccountUtxoTransaction {
            inputs: vec![],
            amount: 40_000,
            fee: 1_234,
            recipient_script: vec![],
        };
        for (chain, prepared, amount) in [
            (
                Chain::Litecoin,
                PreparedPayload::Litecoin(transfer.clone()),
                "0.00001234",
            ),
            (
                Chain::Peercoin,
                PreparedPayload::Peercoin(transfer),
                "0.001234",
            ),
            (
                Chain::Icp,
                PreparedPayload::Icp(crate::send::icp_stages::PreparedIcpTransaction {
                    sender: "cd".repeat(32),
                    recipient: "ab".repeat(32),
                    amount: 150_000_000,
                    fee: 10_000,
                    memo: 0,
                    created_at_time_ns: 1,
                    ingress_expiry_ns: 2,
                    ledger_canister: Chain::Icp.icp_ledger_id().unwrap().into(),
                    argument_hex: String::new(),
                }),
                "0.0001",
            ),
        ] {
            stored.view.chain_id = chain;
            stored.prepared = prepared;
            // What a caller may have asked for is not what the payload pays.
            stored.request.fee_amount = Some("9".into());
            let fee = stored.transfer_fee().unwrap().unwrap();
            assert_eq!((fee.amount.as_str(), fee.bound), (amount, FeeBound::Exact));
        }
        stored.view.chain_id = Chain::Xrp;
        stored.prepared = PreparedPayload::Xrp {
            sequence: 3,
            fee_drops: 12,
            amount_drops: 1_000_000,
        };
        stored.request.fee_amount = Some("0.000012".into());
        let fee = stored.transfer_fee().unwrap().unwrap();
        assert_eq!(
            (fee.amount.as_str(), fee.bound),
            ("0.000012", FeeBound::Estimate)
        );
    }
}
