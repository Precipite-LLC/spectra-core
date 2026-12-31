//! Send eligibility, asset routing, recipient warnings and what a review's
//! figures are worth, from owned state.
use crate::error::SpectraBridgeError;
use crate::registry::Chain;
use crate::send::lookalike::{KnownAddress, KnownAddressHolder, looks_alike};
use crate::service::WalletService;

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// Read a scanned `payload` as a payment on `chain` of the asset
    /// `token_contract` names, the network's coin when `None`. A code that
    /// asks for a token counts in its smallest units; the decimals are those
    /// of the token this install tracks at that contract, and the amount is
    /// the payer's to enter where it tracks none.
    pub async fn read_scanned_payment(
        &self,
        chain: Chain,
        token_contract: Option<String>,
        payload: String,
    ) -> Result<crate::send::scanned_payment::ScannedPayment, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let state = this.wallet_state.read().await;
            let decimals = token_contract
                .as_deref()
                .and_then(|contract| {
                    crate::store::token_preferences::tracked_token(&state, chain, contract)
                })
                .map(|entry| entry.token.decimals);
            crate::send::scanned_payment::read_scanned_payment(
                chain,
                token_contract,
                decimals,
                &payload,
            )
        })
        .await
    }
}

impl WalletService {
    /// Can this send be made?
    pub async fn send_submit_preflight(
        &self,
        wallet_id: String,
        holding_key: String,
        destination_address: String,
        amount_input: String,
    ) -> Result<crate::send::SendPreflight, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let state = this.wallet_state.read().await;
            let wallet = state.wallets.iter().find(|w| w.id == wallet_id);
            let holding = wallet.and_then(|wallet| {
                wallet
                    .holdings
                    .iter()
                    .find(|h| h.deployment_id() == holding_key)
            });
            let asset = holding
                .and_then(|holding| crate::send::SendAsset::of(holding, &state.token_preferences));
            let preflight = crate::send::validate_send_preflight(
                wallet.is_some(),
                asset.as_ref(),
                holding.map_or("0", |h| h.amount.as_str()),
                &destination_address,
                &amount_input,
            )?;
            // An ENS name is judged by the address it resolves to, when the
            // send is built.
            crate::send::flow::refuse_lost_payment(
                preflight.chain,
                &preflight.normalized_destination_address,
                preflight.token_contract_address.as_deref(),
            )?;
            Ok(preflight)
        })
        .await
    }
}

/// A send to one of the user's own wallets is not to a stranger. Its review
/// asks to confirm the self-send; "a new destination with no history", or one
/// that only looks like a known one, says the opposite about the same
/// address, so it goes.
pub(super) fn without_new_address_for_self_send(
    warnings: Vec<crate::send::flow::HighRiskSendWarning>,
    is_self_send: bool,
) -> Vec<crate::send::flow::HighRiskSendWarning> {
    if !is_self_send {
        return warnings;
    }
    warnings
        .into_iter()
        .filter(|warning| {
            !matches!(
                warning,
                crate::send::flow::HighRiskSendWarning::NewAddress
                    | crate::send::flow::HighRiskSendWarning::Lookalike { .. }
            )
        })
        .collect()
}

impl WalletService {
    /// Reasons this send looks risky, as codes the platform localizes.
    pub async fn high_risk_send_reasons(
        &self,
        wallet_id: String,
        holding_key: String,
        amount: String,
        destination_address: String,
        destination_input: String,
        used_ens_resolution: bool,
    ) -> Vec<crate::send::flow::HighRiskSendWarning> {
        let state = self.wallet_state.read().await;
        let Some(wallet) = state.wallets.iter().find(|w| w.id == wallet_id) else {
            return Vec::new();
        };
        let Some(holding) = wallet
            .holdings
            .iter()
            .find(|h| h.deployment_id() == holding_key)
        else {
            return Vec::new();
        };
        let chain_id = holding.chain_id;
        let symbol = holding.symbol.clone();
        let holding_amount = holding.amount.clone();
        let wallet_chain_id = wallet.chain_id;
        let address_book_entries: Vec<_> = state
            .address_book
            .iter()
            .map(|entry| crate::send::flow::HighRiskChainAddress {
                chain_id: entry.chain_id,
                address: entry.address.clone(),
            })
            .collect();
        drop(state);

        let paid_before = self
            .has_paid(chain_id, &destination_address)
            .await
            .unwrap_or(false);
        let lookalike = self
            .known_lookalike(chain_id, &destination_address)
            .await
            .unwrap_or_default();

        crate::send::flow::evaluate_high_risk_send_reasons(crate::send::flow::HighRiskSendRequest {
            chain_id,
            symbol,
            amount,
            holding_amount,
            destination_address,
            destination_input,
            used_ens_resolution,
            wallet_chain_id,
            address_book_entries,
            paid_before,
            lookalike,
        })
    }

    /// Warnings about an EVM recipient, as codes the platform localizes.
    ///
    /// Core makes the two contract-code probes itself. They were already its
    /// own network calls — the caller made them, caught their errors, worked
    /// out which token the holding is from core's token list, and handed the
    /// three answers back for core to turn into warnings.
    pub async fn evm_recipient_preflight(
        &self,
        wallet_id: String,
        holding_key: String,
        destination_address: String,
    ) -> Vec<crate::send::flow::EvmRecipientPreflightWarning> {
        let state = self.wallet_state.read().await;
        let Some(holding) = state
            .wallets
            .iter()
            .find(|w| w.id == wallet_id)
            .and_then(|wallet| {
                wallet
                    .holdings
                    .iter()
                    .find(|h| h.deployment_id() == holding_key)
            })
        else {
            return Vec::new();
        };
        let Some(chain) = Some(holding.chain_id).filter(|chain| chain.is_evm()) else {
            return Vec::new();
        };
        let holding_symbol = holding.symbol.clone();
        let token = supported_evm_token(holding, &state.token_preferences);
        drop(state);

        // A probe that fails is `None`, not `false`: "we could not check" and
        // "it is not a contract" are different answers, and the evaluator
        // treats them differently.
        let chain_id = chain;
        let recipient_has_code = self
            .fetch_evm_has_contract_code(chain_id, destination_address)
            .await
            .ok();
        let token_has_code = match &token {
            Some((_, contract)) => self
                .fetch_evm_has_contract_code(chain_id, contract.clone())
                .await
                .ok(),
            None => None,
        };
        crate::send::flow::evm_recipient_preflight_warnings(
            crate::send::flow::EvmRecipientPreflightRequest {
                chain_id,
                holding_symbol,
                token_symbol: token.map(|(symbol, _)| symbol),
                recipient_has_code,
                token_has_code,
            },
        )
    }
}

/// The known EVM token a holding is, as `(symbol, contract)`.
///
/// `None` for a chain's own gas asset — a chain's native asset is never one of
/// its tokens — and for a token the user does not track.
fn supported_evm_token(
    holding: &crate::store::wallet_domain::AssetHolding,
    preferences: &[crate::store::wallet_domain::TokenPreferenceEntry],
) -> Option<(String, String)> {
    let chain = holding.chain_id;
    if !chain.is_evm() || holding.is_native() {
        return None;
    }
    preferences
        .iter()
        .find(|entry| entry.token.matches_holding(holding))
        .map(|entry| (entry.token.symbol.clone(), entry.token.contract.clone()))
}

/// What `fee` and everything `request` sends are worth now, by the prices the
/// portfolio is valued with: core's catalog and the user's own token list
/// say which market each asset is priced by, and a test coin has none. The
/// amount is worth nothing known while its token is not in that list.
pub(super) fn review_values(
    state: &crate::store::state::ResidentState,
    request: &crate::send::SendExecutionRequest,
    fee: &str,
) -> crate::send::stages::ReviewValues {
    use crate::catalog::tokens::normalize_token_identifier;
    use crate::send::stages::{ReviewValues, Worth};
    let chain = request.chain_id;
    let worth = |asset: Option<crate::store::wallet_domain::AssetHolding>, amount: String| {
        let usd = asset.and_then(|mut asset| {
            asset.amount = amount;
            super::valuation::value(state, &asset)
        });
        Worth {
            usd,
            display: usd.and_then(|usd| super::valuation::to_display(state, usd)),
        }
    };
    let sent = match &request.contract_address {
        None => Some(chain.native_holding_template()),
        Some(contract) => {
            let wanted = normalize_token_identifier(Some(contract.clone()), chain);
            state
                .token_preferences
                .iter()
                .map(|entry| &entry.token)
                .find(|token| {
                    token.chain_id == chain
                        && !token.is_native()
                        && normalize_token_identifier(Some(token.contract.clone()), chain) == wanted
                })
                .map(|token| token.holding_template())
        }
    };
    ReviewValues {
        fee: worth(Some(chain.fee_holding_template()), fee.to_string()),
        amount: worth(
            sent,
            crate::send::stages::sent_amount(request).unwrap_or_default(),
        ),
        currency: state.settings.fiat_currency,
    }
}

impl WalletService {
    /// The review of a send built without a quote (`build_send`, and the
    /// shielded payments): the same durable advisories as a quoted one's,
    /// even without a tracked holding. It states no network fee, which only
    /// the built transaction knows here: the fee, the total and a warning of
    /// a high fee join it when the artifact is made
    /// ([`crate::send::stages::StoredSend::prepared`]).
    pub(super) async fn staged_send_review(
        &self,
        request: &crate::send::SendExecutionRequest,
    ) -> Result<crate::send::stages::SendArtifactReview, SpectraBridgeError> {
        use crate::send::flow::{HighRiskChainAddress, HighRiskSendRequest};
        let chain = request.chain_id;
        let state = self.app_state().await;
        let wallet = state
            .wallets
            .iter()
            .find(|w| w.id == request.wallet_id)
            .ok_or_else(|| SpectraBridgeError::failure("Wallet removed"))?;
        let normalize_contract = |value: Option<String>| {
            crate::catalog::tokens::normalize_token_identifier(value, chain)
        };
        let holding = wallet.holdings.iter().find(|h| {
            h.chain_id == chain
                && normalize_contract(h.contract_address.clone())
                    == normalize_contract(request.contract_address.clone())
        });
        let symbol = holding.map(|h| h.symbol.clone()).unwrap_or_else(|| {
            request
                .contract_address
                .clone()
                .unwrap_or_else(|| chain.coin_symbol().into())
        });
        let warnings = crate::send::flow::evaluate_high_risk_send_reasons(HighRiskSendRequest {
            chain_id: chain,
            symbol: symbol.clone(),
            amount: crate::amount::decimal::canonical(&request.amount_str)
                .ok_or_else(|| SpectraBridgeError::failure("Invalid amount"))?,
            holding_amount: holding.map_or_else(|| "0".into(), |h| h.amount.clone()),
            destination_address: request.to_address.clone(),
            destination_input: request.to_address.clone(),
            used_ens_resolution: false,
            wallet_chain_id: wallet.chain_id,
            address_book_entries: state
                .address_book
                .iter()
                .map(|e| HighRiskChainAddress {
                    chain_id: e.chain_id,
                    address: e.address.clone(),
                })
                .collect(),
            paid_before: self.has_paid(chain, &request.to_address).await?,
            lookalike: self.known_lookalike(chain, &request.to_address).await?,
        });
        let recipient_warnings = if chain.is_evm() {
            let recipient_has_code = self
                .fetch_evm_has_contract_code(request.chain_id, request.to_address.clone())
                .await
                .ok();
            let token_has_code = if let Some(contract) = &request.contract_address {
                self.fetch_evm_has_contract_code(request.chain_id, contract.clone())
                    .await
                    .ok()
            } else {
                None
            };
            crate::send::flow::evm_recipient_preflight_warnings(
                crate::send::flow::EvmRecipientPreflightRequest {
                    chain_id: chain,
                    holding_symbol: symbol.clone(),
                    token_symbol: request.contract_address.as_ref().map(|_| symbol),
                    recipient_has_code,
                    token_has_code,
                },
            )
        } else {
            Vec::new()
        };
        let own_address = self.is_own_address(chain, &request.to_address).await?;
        let mut warnings = without_new_address_for_self_send(warnings, own_address);
        warnings.extend(self.further_lookalikes(request).await?);
        Ok(crate::send::stages::SendArtifactReview::of_transfer(
            warnings,
            recipient_warnings,
            own_address,
        ))
    }
}

impl WalletService {
    /// Whether the user's wallets have paid `address` on `chain`: it is the
    /// recipient of a stored send of a non-zero amount of the network's coin
    /// or of a token core lists.
    ///
    /// A send to one they have not warns of a new address. A row the wallet
    /// did not make is no evidence of one: anyone can pay the wallet from an
    /// address that looks like one it pays; a token contract will record a
    /// zero transfer from the wallet to any address a stranger names; and a
    /// contract a stranger deploys will record a transfer of any amount
    /// from it. Counting those let a poisoned history silence the warning it
    /// exists for. A listed token moves an amount out of the wallet only on
    /// the wallet's signature or its allowance.
    async fn has_paid(&self, chain: Chain, address: &str) -> Result<bool, SpectraBridgeError> {
        use crate::send::flow::account_spelling;
        let recipient = account_spelling(chain, address);
        Ok(self
            .paid_recipient(chain, move |paid| {
                account_spelling(chain, paid) == recipient
            })
            .await?
            .is_some())
    }

    /// The first address the user's wallets have paid on `chain`, by the rule
    /// of [`Self::has_paid`], that `matches`.
    async fn paid_recipient(
        &self,
        chain: Chain,
        matches: impl Fn(&str) -> bool + Send + 'static,
    ) -> Result<Option<String>, SpectraBridgeError> {
        let mut assets: std::collections::HashSet<String> = self
            .wallet_state
            .read()
            .await
            .token_preferences
            .iter()
            .map(|entry| entry.token.deployment_id.clone())
            .collect();
        assets.extend(crate::catalog::tokens::deployment_id_for(chain, None));
        let database = self.bound_database().await?;
        Ok(tokio::task::spawn_blocking(move || {
            crate::wallet_db::history_find_recipient(&database, chain, |asset, amount, paid| {
                assets.contains(asset) && !crate::amount::decimal::is_zero(amount) && matches(paid)
            })
        })
        .await??)
    }

    /// The address the user knows on `chain` that `address` looks like: a
    /// contact's, else one of their wallets', else one their wallets have
    /// paid. `None` where `address` is itself one they know.
    async fn known_lookalike(
        &self,
        chain: Chain,
        address: &str,
    ) -> Result<Option<KnownAddress>, SpectraBridgeError> {
        use crate::send::flow::account_spelling;
        let state = self.app_state().await;
        let contacts = state
            .address_book
            .iter()
            .filter(|entry| entry.chain_id == chain)
            .map(|entry| {
                let name = entry.name.clone();
                (entry.address.as_str(), KnownAddressHolder::Contact { name })
            });
        let wallets = state.wallets.iter().filter_map(|wallet| {
            let name = wallet.name.clone();
            Some((
                wallet.address_on(chain)?,
                KnownAddressHolder::Wallet { name },
            ))
        });
        let account = account_spelling(chain, address);
        let mut lookalike = None;
        for (known, holder) in contacts.chain(wallets) {
            if account_spelling(chain, known) == account {
                return Ok(None);
            }
            if lookalike.is_none() && looks_alike(chain, known, address) {
                lookalike = Some(KnownAddress {
                    address: known.to_string(),
                    holder,
                });
            }
        }
        if lookalike.is_none() {
            let typed = address.to_string();
            lookalike = self
                .paid_recipient(chain, move |paid| looks_alike(chain, paid, &typed))
                .await?
                .map(|address| KnownAddress {
                    address,
                    holder: KnownAddressHolder::PaidBefore,
                });
        }
        if lookalike.is_none()
            || self.has_paid(chain, address).await?
            || self.is_own_address(chain, address).await?
        {
            return Ok(None);
        }
        Ok(lookalike)
    }

    /// The recipients `request` pays after its first that look like an
    /// address the user knows.
    pub(super) async fn further_lookalikes(
        &self,
        request: &crate::send::SendExecutionRequest,
    ) -> Result<Vec<crate::send::flow::HighRiskSendWarning>, SpectraBridgeError> {
        let mut found = Vec::new();
        for payment in &request.additional_payments {
            if let Some(known) = self
                .known_lookalike(request.chain_id, &payment.address)
                .await?
            {
                found.push(crate::send::flow::HighRiskSendWarning::Lookalike {
                    address: payment.address.clone(),
                    known,
                });
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod paid_address_tests {
    use crate::service::WalletService;
    use crate::store::persistence_models::TransactionRecord;
    use serde_json::json;

    fn row(id: &str, kind: &str, amount: &str, address: &str) -> TransactionRecord {
        asset_row(id, kind, amount, address, "ethereum:native")
    }

    fn asset_row(
        id: &str,
        kind: &str,
        amount: &str,
        address: &str,
        deployment: &str,
    ) -> TransactionRecord {
        serde_json::from_value(json!({
            "id": id, "walletId": "W", "walletName": "W", "kind": kind, "status": "confirmed",
            "deploymentId": deployment,
            "chainId": "ethereum", "transactionHash": format!("hash-{id}"), "amount": amount,
            "symbol": "ETH", "assetDisplayName": "Ether", "address": address,
            "createdAtUnix": 1.0
        }))
        .unwrap()
    }

    /// Only an address the wallet paid counts as one it has sent to. A
    /// payment received from a lookalike address, and a transfer of nothing
    /// a token contract records from the wallet to one, are rows anyone can
    /// put in a wallet's history, and so is a transfer of any amount from
    /// the wallet that a contract of the poisoner's own records. Counted,
    /// they silenced the new-address warning for exactly the address a
    /// poisoner wants paid.
    #[tokio::test]
    async fn only_an_address_the_wallet_paid_is_one_it_has_sent_to() {
        let service = WalletService::new(vec![]).unwrap();
        let database = crate::test_support::temp_path("paid-addresses.sqlite");
        service.opened(database.string()).await.unwrap();
        let usdc = crate::catalog::tokens::deployment_id_for(
            crate::registry::Chain::Ethereum,
            Some("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"),
        )
        .unwrap();
        assert!(crate::catalog::tokens::deployment(&usdc).is_some());
        service
            .upsert_history_records(vec![
                row(
                    "paid",
                    "send",
                    "0.5",
                    "0x742d35cc6634c0532925a3b844bc454e4438f44e",
                ),
                row("dust-in", "receive", "0.000001", "0xlookalike"),
                row("zero-out", "send", "0", "0xspoofed"),
                row("zero-out-decimal", "send", "0.000", "0xspoofed2"),
                row("staked", "stake", "3", "0xvalidator"),
                asset_row("listed", "send", "25", "0xpaidtoken", &usdc),
                asset_row(
                    "unlisted",
                    "send",
                    "25",
                    "0xfaketoken",
                    "ethereum:erc20:0x00000000000000000000000000000000000000aa",
                ),
            ])
            .await
            .unwrap();
        let has_paid = async |address: &str| {
            service
                .has_paid(crate::registry::Chain::Ethereum, address)
                .await
                .unwrap()
        };
        // Stored in lowercase and asked for with its checksum.
        assert!(has_paid("0x742d35Cc6634C0532925a3b844Bc454e4438f44e").await);
        assert!(has_paid("0xpaidtoken").await);
        for stranger in [
            "0xlookalike",
            "0xspoofed",
            "0xspoofed2",
            "0xvalidator",
            "0xfaketoken",
        ] {
            assert!(!has_paid(stranger).await, "{stranger}");
        }
        // The same address on another network is another account.
        assert!(
            !service
                .has_paid(crate::registry::Chain::Polygon, "0xpaidtoken")
                .await
                .unwrap()
        );
    }
}

#[cfg(test)]
mod self_send_warning_tests {
    use super::without_new_address_for_self_send;
    use crate::send::flow::HighRiskSendWarning;

    #[test]
    fn a_self_send_is_not_a_new_destination() {
        let warnings = vec![
            HighRiskSendWarning::NewAddress,
            HighRiskSendWarning::Lookalike {
                address: "0xa".into(),
                known: crate::send::lookalike::KnownAddress {
                    address: "0xb".into(),
                    holder: crate::send::lookalike::KnownAddressHolder::PaidBefore,
                },
            },
            HighRiskSendWarning::LargeSend {
                percent: 50,
                symbol: "ETH".into(),
            },
        ];
        assert_eq!(
            without_new_address_for_self_send(warnings.clone(), true),
            vec![HighRiskSendWarning::LargeSend {
                percent: 50,
                symbol: "ETH".into()
            }]
        );
        assert_eq!(
            without_new_address_for_self_send(warnings.clone(), false),
            warnings
        );
    }
}

#[cfg(test)]
mod preflight_tests {
    use super::*;
    use crate::registry::Chain;
    use crate::store::state::WalletState;
    use crate::store::wallet_domain::AssetHolding;
    use crate::store::wallet_domain::TokenPreferenceEntry;

    fn holding(
        chain: crate::registry::Chain,
        symbol: &str,
        standard: Option<crate::registry::TokenStandard>,
        contract: Option<&str>,
    ) -> AssetHolding {
        AssetHolding {
            id: String::new(),
            name: symbol.to_string(),
            symbol: symbol.to_string(),
            coingecko_id: String::new(),
            chain_id: chain,
            token_standard: standard,
            contract_address: contract.map(str::to_string),
            amount: "10".into(),
        }
    }

    fn known(
        chain: Chain,
        standard: crate::registry::TokenStandard,
        contract: &str,
    ) -> TokenPreferenceEntry {
        TokenPreferenceEntry {
            is_built_in: false,
            token: crate::catalog::tokens::TokenDeploymentEntry {
                deployment_id: crate::catalog::tokens::protocol_deployment_id(
                    chain, standard, contract,
                )
                .expect("valid protocol fixture"),
                token_id: "fixture:token".into(),
                chain_id: chain,
                name: "Token".into(),
                symbol: "TOK".into(),
                token_standard: Some(standard),
                contract: contract.to_string(),
                coingecko_id: String::new(),
                coinpaprika_id: String::new(),
                decimals: 6,
                tags: Vec::new(),
                color: None,
                artwork_name: String::new(),
            },
        }
    }

    /// Tracking a mint is what makes a Solana token sendable, from the token
    /// list core holds. The preview and submit paths each asked this on their
    /// own side before, and the send button a third time.
    #[tokio::test]
    async fn sendability_follows_the_token_list_core_holds() {
        let service = WalletService::new(Vec::new()).expect("service");
        // A mint the catalog does not ship.
        let mint = "9xQeWvG816bUx9EPjHmaT23yvVM2ZWbrrpZb9PusVFin";
        let standard = Chain::Solana.token_standard_for_identifier(mint).unwrap();
        {
            let mut state = service.wallet_state.write().await;
            let mut wallet = WalletState::single_address(
                "w1",
                "W",
                crate::registry::Chain::Solana,
                "SoLaddr",
                None,
                false,
            );
            wallet.holdings = vec![holding(
                crate::registry::Chain::Solana,
                "USDC",
                Some(standard),
                Some(mint),
            )];
            state.wallets.push(wallet);
        }
        let preflight = |to: &str| {
            service.send_submit_preflight(
                "w1".into(),
                format!("solana:spl:{mint}"),
                to.into(),
                "1".into(),
            )
        };
        let holder = "HAgk14JpMQLgt6rVgv7cBQFJWFto5Dqxi472uT3DKpqk";

        assert!(
            preflight(holder).await.is_err(),
            "an untracked mint is not sendable"
        );
        service.wallet_state.write().await.token_preferences =
            vec![known(Chain::Solana, standard, mint)];
        let known_now = preflight(holder).await.expect("a tracked mint is sendable");
        assert_eq!(known_now.token_contract_address.as_deref(), Some(mint));
        // Not to the mint itself, nor to an address no one can spend from.
        for (to, reason) in [
            (mint, "the token's own address"),
            ("11111111111111111111111111111111", "belongs to no one"),
        ] {
            let refusal = preflight(to).await.unwrap_err().to_string();
            assert!(refusal.contains(reason), "{refusal}");
        }
    }

    /// A scanned token amount is read by the decimals of the token core
    /// tracks at the code's contract, and left to the payer where it tracks
    /// none.
    #[tokio::test]
    async fn a_scanned_token_amount_takes_the_tracked_tokens_decimals() {
        let service = WalletService::new(Vec::new()).expect("service");
        let contract = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
        let read = || async {
            let code = format!(
                "ethereum:{contract}@1/transfer?address=0x{}&uint256=2500000",
                "11".repeat(20)
            );
            service
                .read_scanned_payment(Chain::Ethereum, Some(contract.to_lowercase()), code)
                .await
                .unwrap()
                .amount
        };
        service.wallet_state.write().await.token_preferences = Vec::new();
        assert_eq!(read().await, None);
        let standard = Chain::Ethereum
            .token_standard_for_identifier(contract)
            .unwrap();
        service.wallet_state.write().await.token_preferences =
            vec![known(Chain::Ethereum, standard, contract)];
        assert_eq!(read().await.as_deref(), Some("2.5"));
    }

    /// A wallet or holding core cannot find is refused, not guessed at.
    #[tokio::test]
    async fn a_send_for_an_unknown_wallet_is_refused() {
        let service = WalletService::new(Vec::new()).expect("service");
        let err = service
            .send_submit_preflight(
                "nope".into(),
                "bitcoin:native".into(),
                "bc1qexample".into(),
                "1".into(),
            )
            .await;
        assert!(err.is_err(), "no wallet, no send");
    }

    #[tokio::test]
    async fn a_send_resolves_its_holding_by_chain_and_symbol() {
        let service = WalletService::new(Vec::new()).expect("service");
        {
            let mut state = service.wallet_state.write().await;
            let mut wallet = WalletState::single_address(
                "w1",
                "W",
                crate::registry::Chain::Bitcoin,
                "bc1qowner",
                None,
                false,
            );
            wallet.holdings = vec![holding(crate::registry::Chain::Bitcoin, "BTC", None, None)];
            state.wallets.push(wallet);
        }
        let plan = service
            .send_submit_preflight(
                "w1".into(),
                "bitcoin:native".into(),
                "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4".into(),
                "1".into(),
            )
            .await
            .expect("a known wallet and holding");
        assert_eq!(plan.chain, Chain::Bitcoin);
        assert_eq!(plan.symbol, "BTC");
        assert_eq!(plan.amount, "1");
    }
}

#[cfg(test)]
mod review_value_tests {
    use super::review_values;
    use crate::registry::Chain;
    use crate::send::SendExecutionRequest;
    use crate::store::state::{FiatCurrency, ResidentState};

    const USDC: &str = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";

    fn request(chain: Chain, amount: &str, contract: Option<&str>) -> SendExecutionRequest {
        SendExecutionRequest {
            chain_id: chain,
            wallet_id: "w".into(),
            to_address: String::new(),
            amount_str: amount.into(),
            contract_address: contract.map(str::to_string),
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
        }
    }

    /// The fee is priced as the asset fees are paid in and the amount as the
    /// asset sent, in US dollars whatever the display currency is, and in
    /// that currency where its rate is known.
    #[test]
    fn a_reviews_figures_are_worth_what_the_portfolio_prices_them_at() {
        let mut state = ResidentState::default();
        let usdc = crate::catalog::tokens::deployment_id_for(Chain::Ethereum, Some(USDC)).unwrap();
        state
            .token_preferences
            .push(crate::store::wallet_domain::TokenPreferenceEntry {
                is_built_in: true,
                token: crate::catalog::tokens::deployment(&usdc).unwrap().clone(),
            });
        for (asset, price) in [
            ("ethereum:native", 3_000.0),
            ("ethereum-sepolia:native", 3_000.0),
            (usdc.as_str(), 1.0),
            ("vechain:native", 0.02),
        ] {
            state.quotes.prices.insert(asset.into(), price);
        }
        let vtho = Chain::Vechain.fee_holding_template().deployment_id();
        state.quotes.prices.insert(vtho, 0.001);
        let usd = |state: &ResidentState, chain, contract: Option<&str>| {
            let values = review_values(state, &request(chain, "20", contract), "2");
            (values.fee.usd, values.amount.usd)
        };
        assert_eq!(
            usd(&state, Chain::Ethereum, None),
            (Some(6_000.0), Some(60_000.0))
        );
        // However the contract is written.
        for contract in [USDC.to_string(), USDC.to_lowercase()] {
            assert_eq!(
                usd(&state, Chain::Ethereum, Some(&contract)),
                (Some(6_000.0), Some(20.0))
            );
        }
        // VET pays in VTHO.
        assert_eq!(usd(&state, Chain::Vechain, None), (Some(0.002), Some(0.4)));
        // A token no list has, a test coin and a network without a price.
        let unknown = "0x00000000000000000000000000000000000000aa";
        assert_eq!(
            usd(&state, Chain::Ethereum, Some(unknown)),
            (Some(6_000.0), None)
        );
        assert_eq!(usd(&state, Chain::EthereumSepolia, None), (None, None));
        assert_eq!(usd(&state, Chain::Bitcoin, None), (None, None));

        state.settings.fiat_currency = FiatCurrency::Eur;
        let send = request(Chain::Ethereum, "20", Some(USDC));
        let values = review_values(&state, &send, "2");
        assert_eq!(values.currency, FiatCurrency::Eur);
        assert_eq!((values.fee.usd, values.fee.display), (Some(6_000.0), None));
        state.fiat_rates_from_usd.insert("EUR".into(), 0.5);
        let values = review_values(&state, &send, "2");
        assert_eq!(
            (values.fee.usd, values.fee.display),
            (Some(6_000.0), Some(3_000.0))
        );
        assert_eq!(
            (values.amount.usd, values.amount.display),
            (Some(20.0), Some(10.0))
        );
    }
}
