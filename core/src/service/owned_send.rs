//! Send decisions over owned wallet identity. UI inputs contain only user edits.
use super::*;
use crate::send::preview_types::{SendFeeTerms, SendPreview};

/// A quote bound to the stored holding that produced it. Clients render these
/// derived values; they never supply asset metadata to reinterpret a preview.
#[derive(Debug, Clone, serde::Serialize, uniffi::Record)]
pub struct OwnedSendPreview {
    pub wallet_id: String,
    pub holding_key: String,
    pub chain_id: crate::registry::Chain,
    /// The amount quoted, exactly as it was asked for. A value or fee shown
    /// beside a different amount field belongs to another quote.
    pub amount: String,
    /// The fee is cut to the gas asset's precision, the balance and the
    /// maximum to the sent asset's, never rounded up.
    pub preview: SendPreview,
    /// What leaves the wallet in the sent asset: the amount and the fee, when
    /// the fee is paid in that asset too. `None` for a token, whose fee is
    /// the gas asset's, and while the fee is unknown.
    #[uniffi(default = None)]
    pub total: Option<String>,
    /// That fee in the display currency, when the gas asset has a quote.
    pub network_fee_value: Option<f64>,
    /// The amount being quoted, in the display currency.
    pub amount_value: Option<f64>,
    pub shortcuts: HashMap<u32, String>,
    /// What the destination is, checked beside the quote. `None` when no
    /// destination was given.
    pub recipient: Option<RecipientCheck>,
    /// Why this amount cannot be sent as quoted — more than the balance, or
    /// too little left for the fee — as the build would refuse it. `None`
    /// when the amount and the fee fit, or when the gas balance is unknown.
    #[uniffi(default = None)]
    pub amount_refusal: Option<crate::error::LocalizableMessage>,
}

/// The share of the fee-adjusted maximum each amount shortcut fills in; 100
/// is the maximum itself. Every quote carries an amount for each of these
/// that it can afford.
const SEND_AMOUNT_SHORTCUT_PERCENTAGES: [u32; 4] = [25, 50, 75, 100];

/// What a shortcut fills in. The maximum is exact to the last unit, since
/// anything less leaves dust behind. A share is cut to the asset's display
/// precision instead: "0.012490233065563998" is not an amount anyone meant,
/// and cutting only ever lowers it, so it stays affordable.
fn shortcut_amount(exact: String, percent: u32, asset_decimals: u32) -> String {
    if percent >= 100 {
        return exact;
    }
    match crate::amount::presentation::format_asset_amount(exact.clone(), asset_decimals) {
        Some(text) if !text.below_threshold => text.value,
        _ => exact,
    }
}

/// The share of the holding a quote is made for before an amount is typed.
const PROVISIONAL_QUOTE_PERCENT: u32 = 10;

/// What a composer is quoted for while its amount field is empty: a tenth of
/// the holding, enough to price the fee and the maximum, and never filled in
/// as the amount. A holding too small for a tenth to count is quoted at its
/// smallest unit, so the fee is still priced.
fn provisional_amount(balance: &str, decimals: u32) -> String {
    crate::amount::input::send_amount_shortcut(
        balance.to_string(),
        decimals,
        PROVISIONAL_QUOTE_PERCENT,
    )
    .unwrap_or_else(|| crate::amount::decimal::from_units(1, decimals))
}

/// The amount shortcuts a composer offers, in order, whether or not a quote
/// has priced them yet — so the controls exist before the first quote does.
#[uniffi::export]
pub fn send_amount_shortcut_percentages() -> Vec<u32> {
    SEND_AMOUNT_SHORTCUT_PERCENTAGES.to_vec()
}

/// What a quote knows about its destination before anything is built.
#[derive(Debug, Clone, Default, serde::Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct RecipientCheck {
    /// Whether the destination has been used, from raw smallest-unit
    /// balances. `None` when its balance or history could not be read.
    pub activity: Option<super::SendDestinationActivity>,
    /// The destination is an address of one of the user's own wallets on
    /// this network. Read from local state, so a failed activity read does
    /// not hide it; the build review asks for confirmation on the same fact.
    pub is_own_address: bool,
    /// Neither the address book nor this wallet's history has sent here:
    /// the build's `NewAddress` or `Lookalike` warning, known before anything
    /// is built. Never set for an own address.
    #[uniffi(default = false)]
    pub is_new_to_wallet: bool,
    /// The address the user knows that this new one looks like: the build's
    /// `Lookalike` warning.
    #[uniffi(default = None)]
    pub lookalike: Option<crate::send::lookalike::KnownAddress>,
    /// The send is a large part of what the wallet holds, to an address it
    /// has never sent to: what a person being told to move their money by a
    /// scammer does. `None` on a test network, whose coins are worth nothing.
    #[uniffi(default = None)]
    pub large_first_payment: Option<LargeFirstPayment>,
}

/// A first payment to an address that takes much of what the wallet holds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct LargeFirstPayment {
    /// The part of the holding sent, in percent.
    pub percent: u64,
    /// The symbol of what is sent.
    pub symbol: String,
}

impl RecipientCheck {
    /// What `warnings` say of a destination on `chain` that is none of the
    /// user's own.
    pub(super) fn of_stranger(
        chain: Chain,
        warnings: Vec<crate::send::flow::HighRiskSendWarning>,
    ) -> Self {
        use crate::send::flow::HighRiskSendWarning as Warning;
        let mut check = Self::default();
        let mut large = None;
        for warning in warnings {
            match warning {
                Warning::NewAddress => check.is_new_to_wallet = true,
                Warning::Lookalike { known, .. } => {
                    check.is_new_to_wallet = true;
                    check.lookalike = Some(known);
                }
                Warning::LargeSend { percent, symbol } => {
                    large = Some(LargeFirstPayment { percent, symbol });
                }
                _ => {}
            }
        }
        check.large_first_payment = large.filter(|_| check.is_new_to_wallet && !chain.is_testnet());
        check
    }
}

fn owned_preview(
    state: &ResidentState,
    wallet_id: String,
    holding: &crate::store::wallet_domain::AssetHolding,
    amount: &str,
    chain: Chain,
    decimals: Option<u32>,
    mut preview: SendPreview,
) -> Result<OwnedSendPreview, SpectraBridgeError> {
    let holding_key = holding.deployment_id();
    let pays_own_fee = chain.pays_own_fee(holding.contract_address.as_deref());
    let fee_asset = chain.fee_holding_template();
    let gas_decimals = u32::from(chain.native_decimals());
    let asset_decimals = decimals.unwrap_or(gas_decimals);
    let cut = |value: &str, places: u32| {
        crate::amount::decimal::truncate(value, places)
            .ok_or_else(|| SpectraBridgeError::failure("Send quote is not an exact amount"))
    };
    preview.estimated_network_fee = cut(&preview.estimated_network_fee, gas_decimals)?;
    preview.spendable_balance = cut(&preview.spendable_balance, asset_decimals)?;
    preview.max_sendable = cut(&preview.max_sendable, asset_decimals)?;
    let network_fee = preview.estimated_network_fee.clone();
    // The network takes no send the wallet cannot pay at its most.
    let maximum_fee = preview.maximum_fee().to_string();
    let network_fee_value = super::valuation::display_value_of(state, &fee_asset, &network_fee);
    let amount_value = super::valuation::display_value_of(state, holding, amount);
    // No fallback to the portfolio's balance: a quote without a maximum
    // offers no shortcut rather than the whole holding.
    let shortcuts = SEND_AMOUNT_SHORTCUT_PERCENTAGES
        .into_iter()
        .filter_map(|percent| {
            let exact = crate::amount::input::send_amount_shortcut(
                preview.max_sendable.clone(),
                asset_decimals,
                percent,
            )?;
            Some((percent, shortcut_amount(exact, percent, asset_decimals)))
        })
        .collect();
    let total = send_total(pays_own_fee, amount, Some(&network_fee));
    let amount_refusal = state
        .wallets
        .iter()
        .find(|w| w.id == wallet_id)
        .and_then(|wallet| {
            amount_refusal(&crate::send::send_affordability(
                crate::send::SendAffordabilityInput {
                    pays_own_fee,
                    chain_id: chain,
                    symbol: holding.symbol.clone(),
                    amount: amount.to_string(),
                    network_fee: maximum_fee,
                    holding_balance: holding.amount.clone(),
                    gas_balance: gas_balance(wallet, &fee_asset),
                },
            ))
        });
    Ok(OwnedSendPreview {
        wallet_id,
        holding_key,
        chain_id: chain,
        amount: amount.to_string(),
        preview,
        total,
        network_fee_value,
        amount_value,
        shortcuts,
        recipient: None,
        amount_refusal,
    })
}

/// What the wallet holds of `fee_asset`, the asset its network's fees are
/// paid in, where it holds any.
fn gas_balance(
    wallet: &crate::store::wallet_domain::WalletState,
    fee_asset: &crate::store::wallet_domain::AssetHolding,
) -> Option<String> {
    let fee_asset = fee_asset.deployment_id();
    wallet
        .holdings
        .iter()
        .find(|h| h.deployment_id() == fee_asset)
        .map(|h| h.amount.clone())
}

/// The amount and the fee together, when both are the sent asset: a coin
/// that pays its own fees, or VTHO; anything else pays the gas asset's.
pub(super) fn send_total(
    pays_own_fee: bool,
    amount: &str,
    network_fee: Option<&str>,
) -> Option<String> {
    if !pays_own_fee {
        return None;
    }
    crate::amount::decimal::add(amount, network_fee?)
}

/// Why an amount does not fit, as a person reads it. `Unavailable` is not a
/// refusal of the amount: the gas balance is unknown, which the build checks
/// for itself.
fn amount_refusal(
    verdict: &crate::send::SendAffordability,
) -> Option<crate::error::LocalizableMessage> {
    use crate::send::SendAffordability;
    match verdict {
        SendAffordability::Affordable | SendAffordability::Unavailable => None,
        SendAffordability::AmountPlusFeeExceedsBalance { symbol, required } => {
            Some(crate::error::LocalizableMessage::new(
                "Insufficient %@ for the amount plus the network fee (requires %@ %@).",
                [symbol.as_str(), required.as_str(), symbol.as_str()],
            ))
        }
        SendAffordability::AmountExceedsBalance { symbol } => Some(
            crate::error::LocalizableMessage::new("Insufficient %@ balance.", [symbol]),
        ),
        SendAffordability::FeeExceedsGasBalance {
            gas_symbol,
            fee,
            chain_id,
        } => Some(crate::error::LocalizableMessage::new(
            "Insufficient %@ for the %@ network fee (%@ %@).",
            [
                gas_symbol.as_str(),
                chain_id.chain_display_name(),
                fee.as_str(),
                gas_symbol.as_str(),
            ],
        )),
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// Quote a send and, alongside it, check whether the destination has been
    /// used. A recipient read that fails leaves the quote standing. An empty
    /// `amount` is quoted provisionally, for a share of the holding; the
    /// quote's `amount` says what it was made for. `memo` is the destination
    /// tag or memo entered, `None` for none: a fee that grows with it (a
    /// Cosmos SDK transfer's gas) is priced for it, and for the longest the
    /// network takes when the build would refuse it.
    pub async fn preview_owned_send(
        &self,
        wallet_id: String,
        holding_key: String,
        amount: String,
        destination: String,
        explicit_nonce: Option<i64>,
        custom_fees: Option<crate::send::ethereum::EvmCustomFeeConfiguration>,
        memo: Option<crate::send::payment_memo::PaymentMemo>,
    ) -> Result<Option<OwnedSendPreview>, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let recipient = async {
                if destination.trim().is_empty() {
                    return None;
                }
                let risk = this.send_destination_risk(
                    wallet_id.clone(),
                    holding_key.clone(),
                    destination.clone(),
                );
                // Whose address it is, whether this wallet has sent here and
                // how much of the holding goes, by the rules the build's
                // review applies.
                let known = async {
                    let (chain, _) = this
                        .destination_probe_target(&wallet_id, &holding_key)
                        .await?;
                    let resolved = this
                        .resolve_send_destination(chain, destination.clone())
                        .await?;
                    if this.is_own_address(chain, &resolved.address).await? {
                        return Ok::<_, SpectraBridgeError>(RecipientCheck {
                            is_own_address: true,
                            ..RecipientCheck::default()
                        });
                    }
                    let warnings = this
                        .high_risk_send_reasons(
                            wallet_id.clone(),
                            holding_key.clone(),
                            amount.clone(),
                            resolved.address,
                            destination.clone(),
                            resolved.used_ens,
                        )
                        .await;
                    Ok(RecipientCheck::of_stranger(chain, warnings))
                };
                let (risk, known) = tokio::join!(risk, known);
                Some(RecipientCheck {
                    activity: risk.ok().map(|risk| risk.activity),
                    ..known.unwrap_or_default()
                })
            };
            let quote = this.preview_quote_only(
                wallet_id.clone(),
                holding_key.clone(),
                amount.clone(),
                destination.clone(),
                explicit_nonce,
                custom_fees,
                memo,
            );
            let (quote, recipient) = tokio::join!(quote, recipient);
            Ok(quote?.map(|preview| OwnedSendPreview {
                recipient,
                ..preview
            }))
        })
        .await
    }
}

impl WalletService {
    async fn preview_quote_only(
        &self,
        wallet_id: String,
        holding_key: String,
        amount: String,
        destination: String,
        explicit_nonce: Option<i64>,
        custom_fees: Option<crate::send::ethereum::EvmCustomFeeConfiguration>,
        memo: Option<crate::send::payment_memo::PaymentMemo>,
    ) -> Result<Option<OwnedSendPreview>, SpectraBridgeError> {
        let state = self.app_state().await;
        let wallet = state
            .wallets
            .iter()
            .find(|w| w.id == wallet_id)
            .ok_or_else(|| SpectraBridgeError::failure("wallet does not exist"))?;
        let holding = wallet
            .holdings
            .iter()
            .find(|h| h.deployment_id() == holding_key)
            .ok_or_else(|| SpectraBridgeError::failure("holding does not exist"))?;
        let (network, token) =
            super::send_destination::destination_probe_asset(holding, &state.token_preferences)?;
        let chain = super::send_execution::send_chain_for(&state, &wallet_id, network)?;
        if !crate::send::SendAsset::of(holding, &state.token_preferences)
            .is_some_and(|asset| asset.is_sendable())
        {
            return Ok(None);
        }
        let token_decimals = token.as_ref().map(|t| u32::from(t.decimals));
        let amount = if amount.trim().is_empty() {
            provisional_amount(
                &holding.amount,
                token_decimals.unwrap_or(u32::from(chain.native_decimals())),
            )
        } else {
            amount
        };
        let wrap = |preview| {
            owned_preview(
                &state,
                wallet_id.clone(),
                holding,
                &amount,
                chain,
                token_decimals,
                preview,
            )
        };
        if chain.is_evm() {
            let preview = self
                .preview_owned_evm_send(
                    wallet_id.clone(),
                    holding_key.clone(),
                    amount.clone(),
                    destination,
                    explicit_nonce,
                    custom_fees,
                )
                .await?;
            return wrap(preview).map(Some);
        }
        if explicit_nonce.is_some() || custom_fees.is_some() {
            return Err(SpectraBridgeError::failure(
                "EVM fee inputs require an EVM asset",
            ));
        }
        let decimals = token
            .as_ref()
            .map(|t| u32::from(t.decimals))
            .unwrap_or(u32::from(chain.native_decimals()));
        if crate::amount::input::parse_raw_amount(&amount, decimals)? == 0 {
            return Err(SpectraBridgeError::failure("amount must be positive"));
        }
        let address = wallet
            .address_on(chain)
            .ok_or_else(|| {
                SpectraBridgeError::failure("wallet has no address on selected network")
            })?
            .to_string();
        let destination = if destination.trim().is_empty() {
            String::new()
        } else {
            self.resolve_send_destination(chain, destination)
                .await?
                .address
        };
        // VeChainThor prices VET and its tokens alike, in VTHO.
        if chain.is_vechain() {
            let preview = self
                .preview_vechain_send(
                    chain,
                    &address,
                    if destination.is_empty() {
                        &address
                    } else {
                        &destination
                    },
                    token.as_ref().map(|t| (t.contract.as_str(), t.decimals)),
                    crate::amount::input::parse_raw_amount(&amount, decimals)?,
                )
                .await?;
            return wrap(preview).map(Some);
        }
        // Tron reads its tokens in its own preview; every other network that
        // sends tokens quotes its coin's fee here and the token's balance.
        if let Some(token) = token.as_ref()
            && chain.mainnet_counterpart() != Chain::Tron
        {
            let real_decimals = self
                .token_decimals(chain, &token.contract, MetadataRead::Fresh)
                .await?;
            if real_decimals != token.decimals {
                return Err(SpectraBridgeError::invalid(
                    "Token precision differs from the stored deployment",
                ));
            }
            let reads = self
                .fetch_token_balances(
                    chain,
                    address.clone(),
                    vec![TokenDescriptor {
                        standard: chain.token_standard_for_identifier(&token.contract),
                        contract: token.contract.clone(),
                        symbol: holding.symbol.clone(),
                        decimals: token.decimals,
                        name: None,
                    }],
                )
                .await?;
            let balance = reads
                .into_iter()
                .next()
                .ok_or_else(|| SpectraBridgeError::failure("Token balance unavailable"))?;
            if balance.decimals != real_decimals {
                return Err(SpectraBridgeError::invalid(
                    "Token balance precision changed",
                ));
            }
            let mut preview = match chain.mainnet_counterpart() {
                Chain::Near => {
                    self.preview_near_send(
                        chain,
                        &address,
                        &destination,
                        crate::amount::input::parse_raw_amount(&amount, u32::from(real_decimals))?,
                        Some(&token.contract),
                    )
                    .await?
                }
                Chain::Polkadot => {
                    self.preview_asset_hub_asset_send(chain, &address, &token.contract)
                        .await?
                }
                Chain::Aptos => {
                    let sent =
                        crate::amount::input::parse_raw_amount(&amount, u32::from(real_decimals))?;
                    priced_for(&destination, |named| {
                        self.preview_aptos_send(
                            chain,
                            &address,
                            named,
                            Some((&token.contract, sent)),
                        )
                    })
                    .await?
                }
                Chain::Starknet => {
                    let sent =
                        crate::amount::input::parse_raw_amount(&amount, u32::from(real_decimals))?;
                    priced_for(&destination, |named| {
                        self.preview_starknet_send(
                            chain,
                            &address,
                            named,
                            Some(&token.contract),
                            sent,
                        )
                    })
                    .await?
                }
                // The token's output carries the minimum ADA its size
                // needs, which leaves the sender with it.
                Chain::Cardano => {
                    let transfer = crate::send::cardano::CardanoTransfer::Asset {
                        asset: crate::registry::cardano_asset::CardanoAssetId::parse(
                            &token.contract,
                        )?,
                        quantity: u64::try_from(crate::amount::input::parse_raw_amount(
                            &amount,
                            u32::from(real_decimals),
                        )?)
                        .map_err(|_| {
                            SpectraBridgeError::invalid("Amount exceeds protocol range")
                        })?,
                    };
                    self.quote_cardano_send(chain, &address, &destination, &transfer, memo.as_ref())
                        .await?
                }
                Chain::Ton => {
                    self.preview_ton_send(chain, &address, &destination, true, memo.as_ref())
                        .await?
                }
                Chain::Sui => {
                    let sent =
                        crate::amount::input::parse_raw_amount(&amount, u32::from(real_decimals))?;
                    priced_for(&destination, |named| {
                        self.preview_sui_send(chain, &address, named, Some(&token.contract), sent)
                    })
                    .await?
                }
                _ if chain.carries_ordinals() => {
                    self.preview_rune_send(
                        chain,
                        &wallet_id,
                        &address,
                        &token.contract,
                        crate::amount::input::parse_raw_amount(&amount, u32::from(real_decimals))?,
                        &destination,
                    )
                    .await?
                }
                Chain::BitcoinCash => {
                    self.preview_cash_token_send(
                        chain,
                        &wallet_id,
                        &address,
                        &token.contract,
                        crate::amount::input::parse_raw_amount(&amount, u32::from(real_decimals))?,
                        &destination,
                    )
                    .await?
                }
                _ => {
                    self.fetch_shared_send_preview(chain, address.clone())
                        .await?
                }
            };
            // An XRP Ledger issuer's transfer rate takes its share on top of
            // what arrives, so the most that can arrive is the balance over
            // the rate.
            let max_sendable = if chain.mainnet_counterpart() == Chain::Xrp {
                let issue = crate::registry::xrpl_amount::XrplIssue::parse(&token.contract)?;
                let rate = XrplClient::new(
                    self.endpoints_for(chain, &[EndpointCapability::Verification])
                        .await?,
                )
                .fetch_issue_state(&address, &issue, None)
                .await?
                .issuer
                .map_or(1_000_000_000, |issuer| issuer.transfer_rate);
                let places = u32::from(balance.decimals);
                let units = crate::amount::decimal::to_units(&balance.balance_display, places)
                    .ok_or_else(|| SpectraBridgeError::failure("Token balance unavailable"))?;
                crate::amount::decimal::from_units(units * 1_000_000_000 / u128::from(rate), places)
            } else {
                balance.balance_display.clone()
            };
            preview.spendable_balance = balance.balance_display.clone();
            preview.max_sendable = max_sendable;
            // A payment to a recipient with no account for the token opens
            // one, whose rent goes with the token. A quote that cannot read
            // whether it does fails: without the rent it would state less
            // than the send costs, and the build would be refused for it.
            if chain.mainnet_counterpart() == Chain::Solana
                && !destination.is_empty()
                && let Some(rent) = self
                    .solana_account_rent(chain, &destination, &token.contract)
                    .await?
            {
                let rent = crate::amount::decimal::from_units(
                    u128::from(rent),
                    u32::from(chain.native_decimals()),
                );
                preview.estimated_network_fee =
                    crate::amount::decimal::add(&preview.estimated_network_fee, &rent)
                        .ok_or_else(|| SpectraBridgeError::failure("Invalid fee estimate"))?;
                preview.fee_basis = Some(crate::error::LocalizableMessage::sentence(
                    "Network fee and the rent that opens the recipient's token account",
                ));
            }
            return wrap(preview).map(Some);
        }
        let preview = match chain.mainnet_counterpart() {
            Chain::Near => {
                self.preview_near_send(
                    chain,
                    &address,
                    &destination,
                    crate::amount::input::parse_raw_amount(&amount, decimals)?,
                    None,
                )
                .await?
            }
            Chain::Cardano => {
                let transfer = crate::send::cardano::CardanoTransfer::Ada(
                    u64::try_from(crate::amount::input::parse_raw_amount(&amount, decimals)?)
                        .map_err(|_| {
                            SpectraBridgeError::invalid("Amount exceeds protocol range")
                        })?,
                );
                self.quote_cardano_send(chain, &address, &destination, &transfer, memo.as_ref())
                    .await?
            }
            Chain::Tezos => {
                let sent = crate::amount::input::parse_raw_amount(&amount, decimals)?;
                self.quote_tezos_send(chain, &address, Some(&destination), Some(sent))
                    .await?
            }
            Chain::Ton => {
                self.preview_ton_send(chain, &address, &destination, false, memo.as_ref())
                    .await?
            }
            Chain::Litecoin => {
                match self
                    .preview_litecoin_owned_send(chain, &wallet_id, &amount, &destination)
                    .await?
                {
                    Some(preview) => preview,
                    None => return Ok(None),
                }
            }
            Chain::Peercoin => {
                self.preview_peercoin_owned_send(chain, &wallet_id, &amount, &destination)
                    .await?
            }
            _ if chain.uses_account_utxo() => {
                self.preview_account_send(chain, &wallet_id, &amount, &destination, memo.as_ref())
                    .await?
            }
            Chain::Monero => {
                self.preview_monero_send(
                    chain,
                    &wallet_id,
                    &amount,
                    &destination,
                    crate::send::FeePriority::Normal,
                    &[],
                )
                .await?
            }
            Chain::Tron => {
                let contract = token.map(|t| t.contract).unwrap_or_default();
                let sent = crate::amount::input::parse_raw_amount(&amount, decimals)?;
                priced_for(&destination, |named| {
                    self.fetch_tron_send_preview(
                        chain,
                        address.clone(),
                        holding.symbol.clone(),
                        contract.clone(),
                        named.map(|to| (to, sent)),
                    )
                })
                .await?
            }
            // A recipient the quote cannot price is quoted at the most any
            // message may pay, saying so.
            Chain::Filecoin => {
                let sent = crate::amount::input::parse_raw_amount(&amount, decimals)?;
                let transfer = (!destination.is_empty()).then_some((destination.as_str(), sent));
                self.preview_filecoin_send(chain, &address, transfer)
                    .await?
            }
            Chain::Starknet => {
                let sent = crate::amount::input::parse_raw_amount(&amount, decimals)?;
                priced_for(&destination, |named| {
                    self.preview_starknet_send(chain, &address, named, None, sent)
                })
                .await?
            }
            Chain::Sui => {
                let sent = crate::amount::input::parse_raw_amount(&amount, decimals)?;
                priced_for(&destination, |named| {
                    self.preview_sui_send(chain, &address, named, None, sent)
                })
                .await?
            }
            // The memo entered, none being the empty text; one the build
            // refuses is priced as the longest.
            _ if chain.is_cosmos() => {
                let memo = crate::send::payment_memo::PaymentMemo::text(memo.as_ref(), chain).ok();
                let sent = crate::amount::input::parse_raw_amount(&amount, decimals)?;
                priced_for(&destination, |named| {
                    self.preview_cosmos_send(chain, &address, named.map(|to| (to, sent)), memo)
                })
                .await?
            }
            Chain::Algorand => {
                let note = crate::send::payment_memo::PaymentMemo::text(memo.as_ref(), chain).ok();
                self.preview_algorand_send(chain, &address, note).await?
            }
            _ => self.fetch_shared_send_preview(chain, address).await?,
        };
        wrap(preview).map(Some)
    }
}

impl WalletService {
    /// The quote for `transfer`: with a recipient named, of the very
    /// transaction the build makes. A memo the build refuses is priced as
    /// the longest.
    async fn quote_cardano_send(
        &self,
        chain: Chain,
        address: &str,
        destination: &str,
        transfer: &crate::send::cardano::CardanoTransfer,
        memo: Option<&crate::send::payment_memo::PaymentMemo>,
    ) -> Result<SendPreview, SpectraBridgeError> {
        let memo = crate::send::payment_memo::PaymentMemo::text(memo, chain).ok();
        priced_for(destination, |named| {
            self.preview_cardano_send(chain, address, named, Some(transfer), memo)
        })
        .await
    }
}

/// A quote priced for `destination`, the resolved address the person
/// entered, where it can be, and otherwise as with no recipient named: an
/// empty destination names none, and one the quote cannot price for (one
/// the build refuses, or a read about it that fails) leaves the costlier
/// quote standing, the build pricing or refusing the recipient itself.
async fn priced_for<'a, Quote>(
    destination: &'a str,
    quote: impl Fn(Option<&'a str>) -> Quote,
) -> Result<SendPreview, SpectraBridgeError>
where
    Quote: std::future::Future<Output = Result<SendPreview, SpectraBridgeError>>,
{
    if !destination.is_empty()
        && let Ok(preview) = quote(Some(destination)).await
    {
        return Ok(preview);
    }
    quote(None).await
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct OwnedSendQuote {
    pub request: crate::send::SendExecutionRequest,
    pub preview: Option<SendPreview>,
}

impl WalletService {
    /// Resolve fees, token identity and affordability using owned state. No signing.
    /// The memo is checked against the network and priced with the
    /// transfer, and so are the options: the fee the request carries is the
    /// one for the transaction they make.
    pub async fn quote_owned_send(
        &self,
        input: super::send_review::SendReviewInput,
    ) -> Result<OwnedSendQuote, SpectraBridgeError> {
        let super::send_review::SendReviewInput {
            wallet_id,
            holding_key,
            amount,
            destination,
            overrides,
            memo,
            options,
            expires_at,
            references,
        } = input;
        let preflight = self
            .send_submit_preflight(
                wallet_id.clone(),
                holding_key.clone(),
                destination.clone(),
                amount.clone(),
            )
            .await?;
        let state = self.app_state().await;
        let wallet = state
            .wallets
            .iter()
            .find(|w| w.id == wallet_id)
            .ok_or_else(|| SpectraBridgeError::failure("wallet does not exist"))?;
        let holding = wallet
            .holdings
            .iter()
            .find(|h| h.deployment_id() == holding_key)
            .ok_or_else(|| SpectraBridgeError::failure("holding does not exist"))?;
        let chain = holding.chain_id;
        super::send_execution::send_chain_for(&state, &wallet_id, chain)?;
        if let Some(input) = &overrides {
            input.resolve(chain)?;
        }
        let memo = memo
            .as_ref()
            .map(|memo| memo.validated(chain))
            .transpose()?;
        crate::send::solana::parse_references(chain, &references)?;
        let destination = self
            .resolve_send_destination(chain, destination)
            .await?
            .address;
        let mut preview = self
            .preview_owned_send(
                wallet_id.clone(),
                holding_key.clone(),
                amount.clone(),
                destination.clone(),
                overrides.as_ref().and_then(|o| o.nonce),
                overrides.as_ref().and_then(|o| o.custom_fees.clone()),
                memo.clone(),
            )
            .await?
            .map(|quote| quote.preview);
        let shape = chain.send_execution_shape();
        let fee = preview
            .as_ref()
            .map(|preview| preview.maximum_fee().to_string())
            .or_else(|| shape.fee_fallback.map(str::to_string))
            .or_else(|| {
                (shape.fee_field == crate::registry::SendFeeField::None).then(|| "0".into())
            })
            .ok_or_else(|| SpectraBridgeError::failure("Unable to estimate network fee"))?;
        let canonical_fee = |fee: &str| {
            crate::amount::decimal::canonical(fee)
                .ok_or_else(|| SpectraBridgeError::failure("invalid network fee"))
        };
        let mut fee = canonical_fee(&fee)?;
        let latest = self.app_state().await;
        let wallet = latest
            .wallets
            .iter()
            .find(|w| w.id == wallet_id)
            .ok_or_else(|| SpectraBridgeError::failure("wallet was removed"))?;
        super::send_execution::send_chain_for(&latest, &wallet_id, chain)?;
        let holding = wallet
            .holdings
            .iter()
            .find(|h| h.deployment_id() == holding_key)
            .ok_or_else(|| SpectraBridgeError::failure("holding was removed"))?;
        // A send of a token that coins hold, a rune or a CashToken, pays the
        // network's rate over those it is built from, so it carries no fee of
        // its own.
        let coins_hold_token = preflight.token_contract_address.is_some()
            && (chain.carries_ordinals() || chain.carries_cash_tokens());
        let fee_rate_svb = match preview.as_ref().map(|preview| &preview.terms) {
            Some(SendFeeTerms::Utxo {
                fee_rate_sat_vb, ..
            }) if (coins_hold_token && chain.carries_ordinals())
                || matches!(
                    chain.mainnet_counterpart(),
                    Chain::Bitcoin | Chain::Litecoin
                ) =>
            {
                Some(fee_rate_sat_vb.to_string())
            }
            _ => None,
        };
        use crate::registry::SendFeeField;
        // The fee the build is held to: a signed transaction pays at most
        // this, all a send costs beside its amount. Sui signs the most the
        // quote states as its gas budget.
        let holds_fee = (preview.is_some() || shape.fee_field != SendFeeField::None)
            && shape.fee_field != SendFeeField::GasBudget;
        let mut request = crate::send::SendExecutionRequest {
            token_standard: holding.token_standard,
            chain_id: chain,
            wallet_id,
            to_address: destination,
            amount_str: amount,
            contract_address: preflight.token_contract_address,
            token_decimals: preflight.token_decimals,
            fee_rate_svb,
            // Where a send chooses its coins (Bitcoin, Zcash, a rune's or a
            // CashToken's), its fee follows what it spends and pays: the build prices
            // it rather than paying the preview's.
            fee_sat: if shape.fee_field == SendFeeField::FeeSats
                && !chain.send_options_offered().coins
                && !coins_hold_token
            {
                Some(crate::send::payload::fee_units(
                    &fee,
                    chain.native_decimals().into(),
                )?)
            } else {
                None
            },
            gas_budget: (shape.fee_field == SendFeeField::GasBudget).then(|| fee.clone()),
            fee_amount: holds_fee.then(|| fee.clone()),
            evm_overrides: overrides,
            memo,
            coins: Vec::new(),
            additional_payments: Vec::new(),
            fee_priority: None,
            expires_at,
            references,
        };
        if let Some(options) = options.filter(|options| !options.is_empty()) {
            options.apply(&mut request)?;
            let sender = wallet.address_on(chain).ok_or_else(|| {
                SpectraBridgeError::failure("wallet has no address on selected network")
            })?;
            let quoted = preview
                .take()
                .ok_or_else(|| SpectraBridgeError::failure("Unable to estimate network fee"))?;
            let priced = self.price_options(&request, sender, quoted).await?;
            fee = canonical_fee(&priced.estimated_network_fee)?;
            request.fee_amount = Some(fee.clone());
            preview = Some(priced);
        }
        let verdict = crate::send::send_affordability(crate::send::SendAffordabilityInput {
            pays_own_fee: chain.pays_own_fee(holding.contract_address.as_deref()),
            chain_id: chain,
            symbol: holding.symbol.clone(),
            amount: crate::send::stages::sent_amount(&request)
                .ok_or_else(|| SpectraBridgeError::failure("Invalid amount"))?,
            network_fee: fee,
            holding_balance: holding.amount.clone(),
            gas_balance: gas_balance(wallet, &chain.fee_holding_template()),
        });
        if verdict == crate::send::SendAffordability::Unavailable {
            return Err(SpectraBridgeError::failure(
                "Unable to determine the available gas balance",
            ));
        }
        if let Some(message) = amount_refusal(&verdict) {
            return Err(SpectraBridgeError::Failure { reason: message });
        }
        Ok(OwnedSendQuote { request, preview })
    }

    /// `quoted`, for a send without options, as the one `request`'s options
    /// make: the fee is what the build of it pays, or on Monero the most it
    /// can pay.
    async fn price_options(
        &self,
        request: &crate::send::SendExecutionRequest,
        sender: &str,
        quoted: SendPreview,
    ) -> Result<SendPreview, SpectraBridgeError> {
        let chain = request.chain_id;
        if chain.mainnet_counterpart() == Chain::Monero {
            return self
                .preview_monero_send(
                    chain,
                    &request.wallet_id,
                    &request.amount_str,
                    &request.to_address,
                    request.fee_priority.unwrap_or_default(),
                    &request.additional_payments,
                )
                .await;
        }
        self.preview_planned_send(chain, request, sender, quoted)
            .await
    }
}

#[derive(Debug, Clone, serde::Serialize, uniffi::Record)]
pub struct OwnedReplacementDraft {
    pub wallet_id: String,
    pub holding_key: String,
    pub destination: String,
    pub amount: String,
    pub nonce: i64,
    pub max_fee_gwei: String,
    pub priority_fee_gwei: String,
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// A replacement of a pending send, from its signed bytes, never UI
    /// metadata. A speed-up pays the recipient and value those bytes pay,
    /// and is refused where they do anything but pay the network's coin; a
    /// cancel, a transfer of nothing to the wallet itself, never is.
    pub async fn replacement_draft(
        &self,
        transaction_id: String,
        cancel: bool,
    ) -> Result<OwnedReplacementDraft, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let this = &this;
            let pending = this
                .replaceable_sends()
                .await?
                .into_iter()
                .find(|p| p.transaction_id == transaction_id)
                .ok_or_else(|| {
                    SpectraBridgeError::failure("transaction is no longer replaceable")
                })?;
            if !pending.chain_id.is_evm() {
                return Err(SpectraBridgeError::invalid(
                    "Only an EVM send is replaced from a draft of its fees",
                ));
            }
            let state = this.app_state().await;
            let chain = pending.chain_id;
            let wallet = state
                .wallets
                .iter()
                .find(|w| w.id == pending.wallet_id)
                .ok_or_else(|| SpectraBridgeError::failure("wallet does not exist"))?;
            super::send_execution::send_chain_for(&state, &wallet.id, chain)?;
            let holding = wallet
                .holdings
                .iter()
                .find(|h| h.is_native() && h.chain_id == chain)
                .ok_or_else(|| {
                    SpectraBridgeError::failure(
                        "wallet has no native holding on transaction network",
                    )
                })?;
            let sender = wallet.address_on(chain).ok_or_else(|| {
                SpectraBridgeError::failure("wallet has no address on transaction network")
            })?;
            let replaced = this.replaced_evm_transaction(&pending, sender).await?;
            let (destination, amount) = if cancel {
                (sender.to_string(), "0".to_string())
            } else {
                let (to, value) = replaced.plain_transfer().ok_or_else(|| {
                    SpectraBridgeError::refused(
                        "Transaction %@ does more than pay its recipient, so it cannot be sped up; cancel it instead.",
                        [&pending.transaction_hash],
                    )
                })?;
                (
                    crate::derivation::evm::eip55_checksum(&to),
                    crate::amount::decimal::from_units(value, u32::from(chain.native_decimals())),
                )
            };
            let nonce = i64::try_from(replaced.nonce)
                .map_err(|_| SpectraBridgeError::failure("nonce exceeds supported range"))?;
            let preview = this
                .preview_owned_evm_send(
                    wallet.id.clone(),
                    holding.deployment_id(),
                    amount.clone(),
                    destination.clone(),
                    Some(nonce),
                    None,
                )
                .await?;
            let SendFeeTerms::Evm { terms } = &preview.terms else {
                return Err(SpectraBridgeError::failure(
                    "Unable to estimate replacement fees",
                ));
            };
            let bump = replacement_fees(
                chain,
                &terms.max_fee_per_gas_gwei,
                &terms.max_priority_fee_per_gas_gwei,
                &replaced.fees,
            )?;
            Ok(OwnedReplacementDraft {
                wallet_id: wallet.id.clone(),
                holding_key: holding.deployment_id(),
                destination,
                amount,
                nonce,
                max_fee_gwei: bump.max_fee_gwei,
                priority_fee_gwei: bump.priority_fee_gwei,
            })
        })
        .await
    }
}

impl WalletService {
    /// The nonce and fees `pending` was signed with, proven by its signed
    /// bytes: stored with it when this wallet signed it, else a node's
    /// answer for its hash, or rebuilt from the fields a node gives for it.
    /// The bytes must hash to its hash, be signed for its network, and
    /// recover to `sender`, the address that signs the replacement; what a
    /// node says of a transaction is otherwise not trusted, since a nonce it
    /// misnames turns a speed-up into a second send. The proven nonce of a
    /// send signed elsewhere is kept in its record: once it is replaced no
    /// node need answer for it, and its settlement
    /// ([`Self::settle_nonce_sends`]) goes by its nonce.
    async fn replaced_evm_transaction(
        &self,
        pending: &crate::service::history_derived::ReplaceableSend,
        sender: &str,
    ) -> Result<crate::send::evm_signed::SignedEvmTransaction, SpectraBridgeError> {
        use crate::api::evm_json_rpc::SubmittedEvmTransaction;
        let chain = pending.chain_id;
        let hash = pending.transaction_hash.as_str();
        let unproven = || {
            SpectraBridgeError::refused(
                "What the network answers for transaction %@ does not prove its nonce and fees, so it is not replaced.",
                [hash],
            )
        };
        let raw = match self.stored_evm_bytes(pending).await? {
            Some(raw) => raw,
            None => {
                let client = EvmClient::new(
                    self.endpoints_for(chain, &[EndpointCapability::Verification])
                        .await?,
                    chain.evm_chain_id()?,
                );
                match client.fetch_submitted_transaction(hash).await? {
                    SubmittedEvmTransaction::Signed(raw) => raw,
                    SubmittedEvmTransaction::Fields(fields) => {
                        crate::send::evm_signed::rebuild(&fields).ok_or_else(unproven)?
                    }
                }
            }
        };
        let digest = format!("0x{}", hex::encode(crate::derivation::evm::keccak256(&raw)));
        if !digest.eq_ignore_ascii_case(hash) {
            return Err(unproven());
        }
        let signed = crate::send::evm_signed::decode(&raw)
            .filter(|signed| chain.evm_chain_id().ok() == Some(signed.chain_id))
            .ok_or_else(unproven)?;
        if crate::send::flow::normalize_address(chain, &format!("0x{}", hex::encode(signed.sender)))
            != crate::send::flow::normalize_address(chain, sender)
        {
            return Err(SpectraBridgeError::refused(
                "Transaction %@ was not signed by this wallet's address, so it is not replaced.",
                [hash],
            ));
        }
        if pending
            .recorded_nonce
            .and_then(|nonce| u64::try_from(nonce).ok())
            != Some(signed.nonce)
        {
            self.record_proven_nonce(pending, sender, signed.nonce)
                .await?;
        }
        Ok(signed)
    }

    /// Write the nonce its signed bytes prove, and the sender they recover
    /// to, to each of the wallet's records of `pending`'s transaction.
    async fn record_proven_nonce(
        &self,
        pending: &crate::service::history_derived::ReplaceableSend,
        sender: &str,
        nonce: u64,
    ) -> Result<(), SpectraBridgeError> {
        let nonce = i64::try_from(nonce)
            .map_err(|_| SpectraBridgeError::failure("nonce exceeds supported range"))?;
        let database = self.bound_database().await?;
        let (wallet, hash) = (pending.wallet_id.clone(), pending.transaction_hash.clone());
        let (chain, sender) = (pending.chain_id, sender.to_string());
        tokio::task::spawn_blocking(move || {
            crate::wallet_db::history_update_chain(&database, chain, |rows| {
                let writes = rows
                    .into_iter()
                    .filter(|row| {
                        row.wallet_id.as_deref() == Some(&wallet)
                            && row.kind.is_submitted()
                            && row
                                .transaction_hash
                                .as_deref()
                                .is_some_and(|row| row.trim().eq_ignore_ascii_case(&hash))
                    })
                    .map(|mut row| {
                        row.nonce = Some(nonce);
                        row.source_address = Some(sender.clone());
                        row
                    })
                    .collect();
                Ok::<_, SpectraBridgeError>((writes, ()))
            })
        })
        .await?
    }

    /// The signed bytes stored with `pending` when this wallet signed it.
    /// `None` for a send signed elsewhere, whose record names no stored send
    /// of this transaction.
    async fn stored_evm_bytes(
        &self,
        pending: &crate::service::history_derived::ReplaceableSend,
    ) -> Result<Option<Vec<u8>>, SpectraBridgeError> {
        let database = self.bound_database().await?;
        let id = pending.transaction_id.clone();
        let stored = tokio::task::spawn_blocking(move || {
            if !crate::wallet_db::send_exists(&database, &id)? {
                return Ok(None);
            }
            crate::wallet_db::send_load(&database, &id).map(Some)
        })
        .await??;
        let Some(stored) = stored else {
            return Ok(None);
        };
        let hash = &pending.transaction_hash;
        if stored.view.chain_id != pending.chain_id
            || !matches!(
                stored.prepared,
                crate::send::stages::PreparedPayload::Evm(_)
            )
            || !stored
                .view
                .transaction_hash
                .as_deref()
                .is_some_and(|stored| stored.eq_ignore_ascii_case(hash))
        {
            return Ok(None);
        }
        signed_evm_bytes(&stored, hash).map(Some)
    }
}

/// `stored`'s signed bytes, which must hash to `hash`.
pub(super) fn signed_evm_bytes(
    stored: &crate::send::stages::StoredSend,
    hash: &str,
) -> Result<Vec<u8>, SpectraBridgeError> {
    let mismatch =
        || SpectraBridgeError::failure("The stored transaction is not the one its record names");
    let raw = stored
        .submission
        .as_ref()
        .ok_or_else(mismatch)?
        .payload
        .raw_hex()?;
    let raw = hex::decode(raw.strip_prefix("0x").unwrap_or(raw))?;
    let digest = format!("0x{}", hex::encode(crate::derivation::evm::keccak256(&raw)));
    if !digest.eq_ignore_ascii_case(hash) {
        return Err(mismatch());
    }
    Ok(raw)
}

/// A replacement's fees: each the pending transaction's raised as
/// [`crate::send::flow::evm_replacement_fee_bump`] raises it, above the 10%
/// a node's pool requires of a replacement (go-ethereum's `PriceBump`), or
/// the network's suggestion where that is more; then held to the ceilings
/// that suggestion is. The tip, or a legacy network's one gas price, is held
/// to the network's tip ceiling, and the max fee to twice its base-fee
/// ceiling and the tip ceiling, the most a suggested max fee can be. A
/// replacement above them is refused rather than drafted.
fn replacement_fees(
    chain: Chain,
    suggested_max_fee_gwei: &str,
    suggested_priority_fee_gwei: &str,
    pending: &crate::api::evm_json_rpc::EvmFeeEstimate,
) -> Result<crate::send::flow::EvmReplacementFeeBump, SpectraBridgeError> {
    let unable = || SpectraBridgeError::failure("Unable to estimate replacement fees");
    let bump = crate::send::flow::evm_replacement_fee_bump(
        suggested_max_fee_gwei,
        suggested_priority_fee_gwei,
        pending,
    )
    .ok_or_else(unable)?;
    let wei = |gwei: &str| crate::amount::decimal::to_units(gwei, 9).ok_or_else(unable);
    let gwei = |wei: u128| crate::amount::decimal::from_units(wei, 9);
    let (max_fee, priority_fee) = (wei(&bump.max_fee_gwei)?, wei(&bump.priority_fee_gwei)?);
    let tip_ceiling = chain.evm_max_priority_fee_wei();
    if chain.evm_legacy_transactions() {
        let price = max_fee.max(priority_fee);
        if price > tip_ceiling {
            return Err(SpectraBridgeError::refused(
                "The replacement's gas price is %@ gwei, above the %@ gwei Spectra pays at most.",
                [gwei(price), gwei(tip_ceiling)],
            ));
        }
        return Ok(bump);
    }
    if priority_fee > tip_ceiling {
        return Err(SpectraBridgeError::refused(
            "The replacement's priority fee is %@ gwei a gas, above the %@ gwei Spectra tips at most.",
            [gwei(priority_fee), gwei(tip_ceiling)],
        ));
    }
    let max_ceiling = chain
        .evm_max_base_fee_wei()
        .saturating_mul(2)
        .saturating_add(tip_ceiling);
    if max_fee > max_ceiling {
        return Err(SpectraBridgeError::refused(
            "The replacement's max fee is %@ gwei a gas, above the %@ gwei Spectra pays at most.",
            [gwei(max_fee), gwei(max_ceiling)],
        ));
    }
    Ok(bump)
}

impl WalletService {
    /// Whether a send to `destination` goes to one of the user's own
    /// addresses on the holding's network. The CLI's check; review asks
    /// [`Self::is_own_address`] directly with the address it resolved.
    pub async fn is_own_send_destination(
        &self,
        wallet_id: String,
        holding_key: String,
        destination: String,
    ) -> Result<bool, SpectraBridgeError> {
        let state = self.app_state().await;
        let holding = state
            .wallets
            .iter()
            .find(|w| w.id == wallet_id)
            .ok_or_else(|| SpectraBridgeError::failure("wallet does not exist"))?
            .holdings
            .iter()
            .find(|h| h.deployment_id() == holding_key)
            .ok_or_else(|| SpectraBridgeError::failure("holding does not exist"))?;
        let chain = holding.chain_id;
        super::send_execution::send_chain_for(&state, &wallet_id, chain)?;
        let destination = self
            .resolve_send_destination(chain, destination)
            .await?
            .address;
        self.is_own_address(chain, &destination).await
    }

    /// Whether `destination` is an address of the user's on `chain`, however
    /// either is spelled.
    pub(super) async fn is_own_address(
        &self,
        chain: Chain,
        destination: &str,
    ) -> Result<bool, SpectraBridgeError> {
        let account = |address: &str| crate::send::flow::account_spelling(chain, address);
        let destination = account(destination);
        Ok(self
            .send_owned_addresses(chain)
            .await?
            .iter()
            .any(|address| account(address) == destination))
    }

    pub(super) async fn send_owned_addresses(
        &self,
        chain: Chain,
    ) -> Result<Vec<String>, SpectraBridgeError> {
        let mut owned = Vec::new();
        for wallet in &self.app_state().await.wallets {
            if let Some(address) = wallet.address_on(chain) {
                owned.push(address.to_string());
            }
            owned.extend(
                self.owned_addresses_for_wallet(wallet.id.clone(), Some(chain))
                    .await,
            );
            if chain.uses_account_utxo() && wallet.chain_id == chain {
                owned.extend(self.known_utxo_addresses(wallet.id.clone(), chain).await?);
            }
        }
        Ok(owned)
    }
}

#[cfg(test)]
#[path = "tests/owned_send.rs"]
mod tests;
