//! The account protocols' staged sends: which protocol prepares, revalidates,
//! signs and expires a transaction. Each protocol's own rules are in its
//! sibling under `send_stage` (NEAR's in `near`); the UTXO family's are in
//! `utxo`, `litecoin` and `peercoin`.
use super::*;
use crate::api::endpoint::{Endpoint, EndpointApi};
use crate::api::error::ApiError;
use crate::send::payload::{PreparedSubmission, SignedPayload};
use crate::send::payment_memo::PaymentMemo;

/// What preparation reads before a protocol builds: the endpoints that
/// verify the network, and the amount at the asset's precision. Each protocol
/// narrows `amount` to its own wire type: [`protocol_u64`] where that is one
/// `u64` of smallest units, while TRC-20 and jettons carry wider words.
pub(super) struct StagedAmount {
    pub eps: Arc<Vec<String>>,
    pub decimals: u32,
    pub amount: u128,
}

/// `amount` as the one `u64` of smallest units a protocol's transfer carries,
/// refused where it does not fit.
pub(super) fn protocol_u64(amount: u128) -> Result<u64, SpectraBridgeError> {
    u64::try_from(amount).map_err(|_| SpectraBridgeError::failure("Amount exceeds protocol range"))
}

/// Refuse a node's newest block where its `timestamp`, in Unix seconds, is
/// more than `tolerance` seconds from `device`, this device's clock. One
/// ahead of the clock has not happened yet: a transaction valid from it is
/// refused now and valid later. One far behind is of a node that has stopped
/// following the chain.
pub(super) fn within_chain_time(
    chain: Chain,
    timestamp: i64,
    device: i64,
    tolerance: u64,
) -> Result<(), SpectraBridgeError> {
    let apart = timestamp.abs_diff(device);
    if apart > tolerance {
        return Err(SpectraBridgeError::failed(
            "This device's clock is %@ seconds from %@'s network time; check the clock and the network's endpoint.",
            [apart.to_string(), chain.chain_display_name().to_string()],
        ));
    }
    Ok(())
}

/// Refuse a transaction that pays `priced`, in the network's smallest unit,
/// where that is above the fee `request` was reviewed at. A request without
/// one was not quoted: its review states the fee priced here.
///
/// Only for a network whose quote bounds what its build prices from the same
/// state of the network: elsewhere the build would be refused for no change.
pub(super) fn require_reviewed_fee(
    chain: Chain,
    request: &crate::send::SendExecutionRequest,
    priced: u128,
) -> Result<(), SpectraBridgeError> {
    let Some(reviewed) = &request.fee_amount else {
        return Ok(());
    };
    let within = crate::amount::decimal::to_units(reviewed, u32::from(chain.native_decimals()))
        .is_some_and(|reviewed| priced <= reviewed);
    if within {
        Ok(())
    } else {
        Err(SpectraBridgeError::failure(
            "Network fee changed; build and review again",
        ))
    }
}

/// The most a transaction priced at `priced` is signed to pay, in the
/// network's smallest unit: that, or the reviewed fee where it is lower.
/// `least` is what `priced` comes to with no more headroom than the network
/// needs to take the transaction; a review below it is refused
/// ([`require_reviewed_fee`]).
///
/// For a network whose price moves between a quote and the build, or whose
/// node draws part of it at random: a small rise comes out of the headroom
/// rather than sending the person back to review.
pub(super) fn fee_within_review(
    chain: Chain,
    request: &crate::send::SendExecutionRequest,
    priced: u128,
    least: u128,
) -> Result<u128, SpectraBridgeError> {
    require_reviewed_fee(chain, request, least)?;
    Ok(request
        .fee_amount
        .as_ref()
        .and_then(|reviewed| {
            crate::amount::decimal::to_units(reviewed, u32::from(chain.native_decimals()))
        })
        .map_or(priced, |reviewed| priced.min(reviewed)))
}

/// Refuse a payment built from chosen coins, or Monero's outputs, that pays a
/// higher fee than `request` was reviewed at ([`require_reviewed_fee`]). Its
/// fee follows what it spends, and what is left over below the least output
/// joins it, so coins that came or went since the quote raise it even at the
/// reviewed rate, or beside a reviewed fee.
fn require_quoted_spend(
    chain: Chain,
    request: &crate::send::SendExecutionRequest,
    prepared: &PreparedPayload,
) -> Result<(), SpectraBridgeError> {
    let fee = match prepared {
        PreparedPayload::AccountTransfer(prepared) => u128::from(prepared.fee),
        PreparedPayload::Litecoin(prepared) | PreparedPayload::Peercoin(prepared) => {
            u128::from(prepared.fee)
        }
        PreparedPayload::LitecoinPegIn(prepared) => {
            u128::from(prepared.mweb_fee) + u128::from(prepared.canonical_fee)
        }
        PreparedPayload::Monero(prepared) => u128::from(prepared.fee),
        _ => return Ok(()),
    };
    require_reviewed_fee(chain, request, fee)
}

impl WalletService {
    /// Verify the persisted transaction against current chain state without
    /// substituting new fields. Used before signing and before its first send.
    pub(super) async fn validate_prepared_protocol_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        match &stored.prepared {
            PreparedPayload::Xrp { .. }
            | PreparedPayload::XrpIssuedPayment(_)
            | PreparedPayload::XrpTrustSet(_)
            | PreparedPayload::XrpAccountDelete { .. } => {
                self.validate_xrp_state(chain, stored).await?
            }
            PreparedPayload::Stellar { .. }
            | PreparedPayload::StellarAssetPayment(_)
            | PreparedPayload::StellarChangeTrust(_)
            | PreparedPayload::StellarAccountMerge { .. } => {
                self.validate_stellar_state(chain, stored).await?
            }
            PreparedPayload::Evm(_) => self.validate_evm_state(chain, stored).await?,
            PreparedPayload::Ton { .. } => self.validate_ton_state(chain, stored).await?,
            PreparedPayload::Tron(_) => self.validate_tron_state(chain, stored).await?,
            PreparedPayload::Aptos(_) => self.validate_aptos_state(chain, stored).await?,
            PreparedPayload::Cosmos(_) => {
                self.validate_cosmos_state(chain, stored).await?;
                self.validate_reward_claim(chain, stored).await?
            }
            PreparedPayload::Substrate(_) => self.validate_multisig_cancellation(stored).await?,
            PreparedPayload::Algorand(_) => self.validate_algorand_state(chain, stored).await?,
            PreparedPayload::Vechain(_) => self.validate_vechain_state(chain, stored).await?,
            PreparedPayload::Filecoin(_) => self.validate_filecoin_state(chain, stored).await?,
            PreparedPayload::Tezos(_) => self.validate_tezos_state(chain, stored).await?,
            PreparedPayload::Starknet(_) => self.validate_starknet_state(chain, stored).await?,
            PreparedPayload::Hedera(_) => self.validate_hedera_state(chain, stored).await?,
            PreparedPayload::Sui(_) | PreparedPayload::SuiMerge(_) => {
                self.validate_sui_state(chain, stored).await?
            }
            PreparedPayload::Solana(_) | PreparedPayload::SolanaAccountClosure(_) => {
                self.validate_solana_state(chain, stored).await?
            }
            PreparedPayload::Near { .. }
            | PreparedPayload::NearFunctionCall(_)
            | PreparedPayload::NearDeleteKey(_) => self.validate_near_state(stored).await?,
            PreparedPayload::AccountTransfer(_)
            | PreparedPayload::Litecoin(_)
            | PreparedPayload::Peercoin(_) => {
                self.validate_replacement_state(stored).await?;
                self.validate_brc20_state(chain, stored).await?
            }
            PreparedPayload::Inscription(_) => self.validate_brc20_state(chain, stored).await?,
            PreparedPayload::Monero(prepared) if stored.replaces_transaction() => {
                self.refuse_held_monero(chain, &prepared.input_key_images)
                    .await?
            }
            _ => {}
        }
        Ok(())
    }

    /// Refuse a payment with no destination tag or memo to an account that
    /// asks for one — XRP's `lsfRequireDestTag`, Stellar's SEP-29
    /// `config.memo_required` — read from a verified node. An exchange
    /// cannot tell whose deposit such a payment is, and the network takes
    /// it all the same.
    pub(in crate::service) async fn require_payment_memo(
        &self,
        chain: Chain,
        destination: &str,
        memo: Option<&PaymentMemo>,
    ) -> Result<(), SpectraBridgeError> {
        if memo.is_some() || chain.payment_memo_kinds().is_empty() {
            return Ok(());
        }
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        let refusal = match chain.mainnet_counterpart() {
            Chain::Xrp
                if XrplClient::new(endpoints.clone())
                    .requires_destination_tag(destination)
                    .await? =>
            {
                "%@ requires a destination tag. Add the one the recipient gave you."
            }
            Chain::Stellar
                if HorizonClient::new(endpoints)
                    .fetch_memo_required(destination)
                    .await? =>
            {
                "%@ requires a memo. Add the one the recipient gave you."
            }
            _ => return Ok(()),
        };
        Err(SpectraBridgeError::refused(refusal, [destination]))
    }

    pub(super) async fn prepare_staged_protocol(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        let eps = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        let decimals = if let Some(contract) = &request.contract_address {
            let decimals = u32::from(
                self.token_decimals(chain, contract, MetadataRead::Fresh)
                    .await?,
            );
            if request.token_decimals.is_some_and(|d| d != decimals) {
                return Err(SpectraBridgeError::failure(
                    "Token decimals changed; review again",
                ));
            }
            request.token_decimals = Some(decimals);
            decimals
        } else {
            u32::from(chain.native_decimals())
        };
        let amount = crate::amount::input::parse_raw_amount(&request.amount_str, decimals)?;
        self.require_payment_memo(chain, &request.to_address, request.memo.as_ref())
            .await?;
        let staged = StagedAmount {
            eps,
            decimals,
            amount,
        };
        if chain.is_cosmos() {
            return self.prepare_cosmos(chain, request, sender, staged).await;
        }
        let prepared = match chain.mainnet_counterpart() {
            Chain::Xrp => self.prepare_xrp(chain, request, sender, staged).await?,
            Chain::Stellar => self.prepare_stellar(chain, request, sender, staged).await?,
            Chain::Ton => self.prepare_ton(chain, request, sender, staged).await?,
            Chain::Tron => self.prepare_tron(chain, request, sender, staged).await?,
            Chain::Aptos => self.prepare_aptos(chain, request, sender, staged).await?,
            Chain::Algorand => {
                self.prepare_algorand(chain, request, sender, staged)
                    .await?
            }
            Chain::Vechain => self.prepare_vechain(chain, request, sender, staged).await?,
            Chain::Starknet => {
                self.prepare_starknet(chain, request, sender, staged)
                    .await?
            }
            Chain::Sui => self.prepare_sui(chain, request, sender, staged).await?,
            Chain::Solana => self.prepare_solana(chain, request, sender, staged).await?,
            Chain::Cardano => self.prepare_cardano(chain, request, sender, staged).await?,
            _ if chain.is_substrate() => {
                self.prepare_substrate(chain, request, sender, staged)
                    .await?
            }
            Chain::Icp => self.prepare_icp(chain, request, sender, staged).await?,
            Chain::Near => self.prepare_near(chain, request, sender, staged).await?,
            Chain::Filecoin => {
                self.prepare_filecoin(chain, request, sender, staged)
                    .await?
            }
            Chain::Tezos => self.prepare_tezos(chain, request, sender, staged).await?,
            Chain::Hedera => self.prepare_hedera(chain, request, sender, staged).await?,
            Chain::Bitcoin
            | Chain::Dogecoin
            | Chain::BitcoinSV
            | Chain::BitcoinCash
            | Chain::BitcoinGold
            | Chain::Dash
            | Chain::Zcash
            | Chain::Decred
            | Chain::Kaspa
            | Chain::Qtum
            | Chain::FractalBitcoin
            | Chain::Ecash
            | Chain::Digibyte => {
                if request.contract_address.is_some() && chain.carries_cash_tokens() {
                    self.prepare_cash_token_transfer(chain, request, sender, amount)
                        .await?
                } else if request.contract_address.is_some() {
                    self.prepare_rune_transfer(chain, request, sender, amount)
                        .await?
                } else {
                    self.prepare_account_transfer(chain, request, sender, protocol_u64(amount)?)
                        .await?
                }
            }
            Chain::Litecoin => {
                self.prepare_litecoin(chain, request, sender, protocol_u64(amount)?)
                    .await?
            }
            Chain::Peercoin => {
                self.prepare_peercoin(chain, request, sender, protocol_u64(amount)?)
                    .await?
            }
            Chain::Monero => {
                PreparedPayload::Monero(self.prepare_monero(request, protocol_u64(amount)?).await?)
            }
            _ => {
                return Err(SpectraBridgeError::failure(
                    "Transparent preparation unavailable for this protocol",
                ));
            }
        };
        require_quoted_spend(chain, request, &prepared)?;
        Ok(prepared)
    }

    pub(super) async fn sign_staged_protocol(
        &self,
        chain: Chain,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<PreparedSubmission, SpectraBridgeError> {
        let (payload, hash) = match &stored.prepared {
            PreparedPayload::Xrp { .. }
            | PreparedPayload::XrpIssuedPayment(_)
            | PreparedPayload::XrpTrustSet(_)
            | PreparedPayload::XrpAccountDelete { .. } => {
                self.sign_staged_xrp(chain, stored, signer).await?
            }
            PreparedPayload::Stellar { .. }
            | PreparedPayload::StellarAssetPayment(_)
            | PreparedPayload::StellarChangeTrust(_)
            | PreparedPayload::StellarAccountMerge { .. } => {
                self.sign_staged_stellar(chain, stored, signer).await?
            }
            PreparedPayload::Evm(_) => {
                return Err(SpectraBridgeError::failure(
                    "EVM signing uses its typed signer",
                ));
            }
            PreparedPayload::Babylon(_) => {
                return Err(SpectraBridgeError::failure(
                    "A Bitcoin stake signs with its registering wallet",
                ));
            }
            PreparedPayload::Ton { .. } => self.sign_staged_ton(chain, stored, signer).await?,
            PreparedPayload::Tron(_) => self.sign_staged_tron(stored, signer).await?,
            PreparedPayload::Aptos(_) => self.sign_staged_aptos(stored, signer).await?,
            PreparedPayload::Cosmos(_) => self.sign_staged_cosmos(chain, stored, signer).await?,
            PreparedPayload::Algorand(_) => {
                self.sign_staged_algorand(chain, stored, signer).await?
            }
            PreparedPayload::Vechain(_) => self.sign_staged_vechain(chain, stored, signer).await?,
            PreparedPayload::Filecoin(_) => {
                self.sign_staged_filecoin(chain, stored, signer).await?
            }
            PreparedPayload::Tezos(_) => self.sign_staged_tezos(chain, stored, signer).await?,
            PreparedPayload::Starknet(_) => {
                self.sign_staged_starknet(chain, stored, signer).await?
            }
            PreparedPayload::Hedera(_) => self.sign_staged_hedera(chain, stored, signer).await?,
            PreparedPayload::Sui(_) | PreparedPayload::SuiMerge(_) => {
                self.sign_staged_sui(stored, signer).await?
            }
            PreparedPayload::Solana(_) | PreparedPayload::SolanaAccountClosure(_) => {
                self.sign_staged_solana(chain, stored, signer).await?
            }
            PreparedPayload::Cardano(_) => self.sign_staged_cardano(chain, stored, signer).await?,
            PreparedPayload::Substrate(_) => {
                self.sign_staged_substrate(chain, stored, signer).await?
            }
            PreparedPayload::Icp(_) | PreparedPayload::IcpStaking(_) => {
                self.sign_staged_icp(stored, signer).await?
            }
            PreparedPayload::Near { .. }
            | PreparedPayload::NearFunctionCall(_)
            | PreparedPayload::NearDeleteKey(_) => {
                self.sign_staged_near(chain, stored, signer).await?
            }
            // Signed with the shielded account's key, which the seed
            // derives: `sign_send` does that before this is reached.
            PreparedPayload::ZcashShielded(_) | PreparedPayload::LitecoinMweb(_) => {
                return Err(SpectraBridgeError::failure(
                    "A shielded transaction is signed with the shielded account's key",
                ));
            }
            PreparedPayload::Monero(p) => {
                let cancelled: &[String] = if stored.replaces_transaction() {
                    &p.input_key_images
                } else {
                    &[]
                };
                let (raw, hash) = self
                    .sign_monero(
                        p,
                        cancelled,
                        &stored.view.wallet_id,
                        &signer.private_key_hex,
                    )
                    .await?;
                (SignedPayload::Hex(raw), Some(hash))
            }
            PreparedPayload::Inscription(prepared) => {
                return self.sign_brc20_inscription(chain, prepared, signer).await;
            }
            PreparedPayload::CommitReturn(prepared) => {
                return self.sign_brc20_commit_return(chain, prepared, signer).await;
            }
            PreparedPayload::AccountTransfer(prepared)
                if matches!(
                    stored.view.operation,
                    Some(crate::send::stages::WalletOperation::TransferBrc20 { .. })
                ) =>
            {
                return self.sign_brc20_transfer(chain, prepared, signer).await;
            }
            PreparedPayload::AccountTransfer(_) => {
                return self.sign_account_transfer(chain, stored, signer).await;
            }
            PreparedPayload::Litecoin(_) => {
                return self.sign_litecoin(chain, stored, signer).await;
            }
            PreparedPayload::LitecoinPegIn(_) => {
                return self.sign_litecoin_pegin(chain, stored, signer).await;
            }
            PreparedPayload::Peercoin(_) => return self.sign_peercoin(chain, stored, signer).await,
        };
        Ok(PreparedSubmission {
            payload,
            transaction_hash: hash,
            nonce: None,
        })
    }
}

impl WalletService {
    /// Refuse a broadcast through `endpoint` unless it is one of `chain`'s
    /// broadcast endpoints and on its network. An endpoint that does not name
    /// its network ([`crate::api::network::NetworkChecks::names`]) takes a
    /// broadcast only when it is built in, on the word of its row in the
    /// catalog.
    pub(in crate::service) async fn validate_broadcast_endpoint(
        &self,
        chain: Chain,
        endpoint: &str,
    ) -> Result<(), SpectraBridgeError> {
        let Some(record) = self.endpoint_records(chain).await.into_iter().find(|r| {
            chain.endpoint_apis().contains(&r.api)
                && r.capabilities.contains(&EndpointCapability::Broadcast)
                && r.endpoint.trim_end_matches('/') == endpoint.trim_end_matches('/')
        }) else {
            return Err(SpectraBridgeError::failure(
                "Endpoint does not support broadcasts on the selected network",
            ));
        };
        let endpoint = crate::api::endpoint::Endpoint {
            api: record.api,
            url: record.endpoint,
        };
        if self.network_checks.names(chain, &endpoint).await? {
            return Ok(());
        }
        if !self.built_in_endpoints().iter().any(|r| r.id == record.id) {
            return Err(ApiError::invalid(
                "Endpoint network and broadcast capability cannot be verified",
            )
            .into());
        }
        Ok(())
    }
}

impl WalletService {
    /// Recheck expiry at submission time: a saved signature may outlive its block reference.
    /// Never rebuild or resign here, including after a lost response.
    pub(in crate::service) async fn validate_signed_expiry(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        if self.signed_send_expired(chain, stored).await? {
            return Err(SpectraBridgeError::failure(
                "Signed transaction expired; inspect its on-chain status before building a new transaction",
            ));
        }
        Ok(())
    }

    /// Whether the network can no longer include `stored`'s signed
    /// transaction: its ledger, block reference or time window has passed, or
    /// a Bitcoin stake's registration, without which it is never sent.
    /// False for a transaction that carries no expiry.
    pub(in crate::service) async fn signed_send_expired(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let expired = match &stored.prepared {
            PreparedPayload::Ton { .. } => self.ton_signature_expired(stored).await?,
            PreparedPayload::Tron(_) => self.tron_signature_expired(stored).await?,
            PreparedPayload::Xrp { .. }
            | PreparedPayload::XrpIssuedPayment(_)
            | PreparedPayload::XrpTrustSet(_)
            | PreparedPayload::XrpAccountDelete { .. } => {
                self.xrp_signature_expired(chain, stored).await?
            }
            PreparedPayload::Stellar { .. }
            | PreparedPayload::StellarAssetPayment(_)
            | PreparedPayload::StellarChangeTrust(_)
            | PreparedPayload::StellarAccountMerge { .. } => {
                self.stellar_signature_expired(stored)?
            }
            PreparedPayload::Aptos(_) => self.aptos_signature_expired(stored).await?,
            PreparedPayload::Cosmos(_) => self.cosmos_signature_expired(chain, stored).await?,
            PreparedPayload::Algorand(_) => self.algorand_signature_expired(chain, stored).await?,
            PreparedPayload::Vechain(_) => self.vechain_signature_expired(chain, stored).await?,
            PreparedPayload::Filecoin(_) => self.filecoin_signature_expired(chain, stored).await?,
            PreparedPayload::Tezos(_) => self.tezos_signature_expired(chain, stored).await?,
            PreparedPayload::Starknet(_) => self.starknet_signature_expired(chain, stored).await?,
            PreparedPayload::Hedera(_) => self.hedera_signature_expired(chain, stored).await?,
            PreparedPayload::Sui(_) | PreparedPayload::SuiMerge(_) => {
                self.sui_signature_expired(chain, stored).await?
            }
            PreparedPayload::Solana(_) | PreparedPayload::SolanaAccountClosure(_) => {
                self.solana_signature_expired(chain, stored).await?
            }
            PreparedPayload::Cardano(_) => self.cardano_signature_expired(chain, stored).await?,
            PreparedPayload::Substrate(_) => {
                self.substrate_signature_expired(chain, stored).await?
            }
            PreparedPayload::Icp(_) | PreparedPayload::IcpStaking(_) => {
                self.icp_signature_expired(stored).await?
            }
            PreparedPayload::Near { .. }
            | PreparedPayload::NearFunctionCall(_)
            | PreparedPayload::NearDeleteKey(_) => {
                self.near_signature_expired(chain, stored).await?
            }
            PreparedPayload::Babylon(crate::staking::babylon::PreparedBabylon::Stake(stake)) => {
                stored.view.attempts.is_empty() && self.babylon_stake_expired(chain, stake).await?
            }
            PreparedPayload::AccountTransfer(p) => match p.protocol {
                crate::send::account_utxo::AccountProtocol::Zcash {
                    expiry_height,
                    upgrade,
                } => {
                    let signed_for = upgrade.consensus_branch_id;
                    self.agreed_expiry(chain, |node| async move {
                        let (height, branch) =
                            BlockbookClient::new(node, chain).zcash_context().await?;
                        Ok(height >= expiry_height || branch != signed_for)
                    })
                    .await?
                }
                _ => false,
            },
            PreparedPayload::ZcashShielded(_) => {
                let submission = stored
                    .submission
                    .as_ref()
                    .ok_or_else(|| SpectraBridgeError::failure("Missing signed transaction"))?;
                // A TEX payment's two transactions expire together; the
                // last is the one a retry may still need to send.
                let raw = match &submission.payload {
                    crate::send::payload::SignedPayload::ZcashTransactions(raws) => raws
                        .last()
                        .ok_or_else(|| SpectraBridgeError::failure("Missing signed transaction"))?,
                    payload => payload.raw_hex()?,
                };
                let expiry = crate::service::zcash_shielded::zcash_expiry_height(
                    &chain.zcash_network()?,
                    raw,
                )?;
                let api = EndpointApi::Lightwalletd;
                let lightwalletd = self
                    .configured_api_endpoints(chain, api, &[EndpointCapability::History])
                    .await
                    .into_iter()
                    .map(|url| Endpoint { api, url })
                    .collect();
                expiry != 0
                    && self
                        .agreed_expiry_among(chain, lightwalletd, |node| async move {
                            let client = crate::api::lightwalletd::LightwalletdClient::new(node);
                            Ok(client.session_on(chain).await?.tip >= expiry)
                        })
                        .await?
            }
            _ => false,
        };
        Ok(expired)
    }

    /// Of the first two servers to answer `read`, the answer whose `height`
    /// is lower, for the newest block a transaction is not valid before. A
    /// server can state one the network has not reached and date it now, and
    /// a transaction refused until then is paid a second time once it is
    /// valid. One server's answer is taken only where the network has no
    /// other, as [`crate::api::http::Answers::only`] takes one: refused
    /// where another failed or was late, one on another network not being
    /// there.
    pub(super) async fn lowest_of_two<T, F, Fut>(
        &self,
        chain: Chain,
        height: impl Fn(&T) -> u64,
        read: F,
    ) -> Result<T, SpectraBridgeError>
    where
        F: Fn(Arc<Vec<String>>) -> Fut,
        Fut: std::future::Future<Output = Result<T, SpectraBridgeError>>,
    {
        let nodes = self
            .configured_chain_endpoints(chain, &[EndpointCapability::Verification])
            .await;
        let urls: Vec<String> = nodes.iter().map(|node| node.url.clone()).collect();
        let (nodes, read) = (&nodes, &read);
        // Each failure beside whether its server is on another network.
        let asked = crate::api::http::answers(
            &urls,
            crate::api::http::AGREED_WITHIN,
            |given: &[T], _| given.len() > 1,
            |url| async move {
                if let Err(error) = self.require_named(chain, nodes, &url).await {
                    let elsewhere = matches!(error, ApiError::WrongNetwork(_));
                    return Err((elsewhere, SpectraBridgeError::from(error)));
                }
                read(Arc::new(vec![url]))
                    .await
                    .map_err(|error| (false, error))
            },
        )
        .await;
        let silent = asked.late > 0 || asked.failed.iter().any(|(elsewhere, _)| !elsewhere);
        if asked.given.len() == 1 && silent {
            return Err(crate::api::http::one_of_several().into());
        }
        let failure = asked
            .failed
            .into_iter()
            .min_by_key(|(elsewhere, _)| *elsewhere)
            .map_or_else(|| ApiError::NoEndpoint.into(), |(_, error)| error);
        asked.given.into_iter().min_by_key(height).ok_or(failure)
    }

    /// Refuse the one of `nodes` at `url` where it names another network than
    /// `chain`'s, or none: a server that names none may be ahead on another.
    async fn require_named(
        &self,
        chain: Chain,
        nodes: &[Endpoint],
        url: &str,
    ) -> Result<(), ApiError> {
        let node = nodes
            .iter()
            .find(|node| node.url == url)
            .ok_or(ApiError::NoEndpoint)?;
        if !self.network_checks.names(chain, node).await?
            && crate::api::network::asks_network(node.api)
        {
            return Err(ApiError::decode("The endpoint does not name its network"));
        }
        Ok(())
    }

    /// [`Self::agreed_expiry_among`] the nodes sends on `chain` are checked
    /// through.
    pub(super) async fn agreed_expiry<F, Fut>(
        &self,
        chain: Chain,
        expired: F,
    ) -> Result<bool, SpectraBridgeError>
    where
        F: Fn(Arc<Vec<String>>) -> Fut,
        Fut: std::future::Future<Output = Result<bool, ApiError>>,
    {
        let nodes = self
            .configured_chain_endpoints(chain, &[EndpointCapability::Verification])
            .await;
        self.agreed_expiry_among(chain, nodes, expired).await
    }

    /// Whether a signed send has expired, as `expired` reads it from one of
    /// `nodes`. One server's word that it has not is enough: the send is
    /// only held a little longer. That it has frees its coins and its nonce
    /// for another send, which the first could still double, so it takes two
    /// servers, or the only one there is.
    async fn agreed_expiry_among<F, Fut>(
        &self,
        chain: Chain,
        nodes: Vec<Endpoint>,
        expired: F,
    ) -> Result<bool, SpectraBridgeError>
    where
        F: Fn(Arc<Vec<String>>) -> Fut,
        Fut: std::future::Future<Output = Result<bool, ApiError>>,
    {
        let urls: Vec<String> = nodes.iter().map(|node| node.url.clone()).collect();
        let (nodes, expired) = (&nodes, &expired);
        let asked = crate::api::http::answers(
            &urls,
            crate::api::http::AGREED_WITHIN,
            |said: &[bool], _| said.len() > 1 || said.contains(&false),
            |url| async move {
                self.require_named(chain, nodes, &url).await?;
                expired(Arc::new(vec![url])).await
            },
        )
        .await;
        if asked.given.len() > 1 || asked.given.contains(&false) {
            return Ok(!asked.given.contains(&false));
        }
        Ok(asked.only()?)
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_protocols.rs"]
mod tests;
