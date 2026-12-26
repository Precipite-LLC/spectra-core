use super::*;
use zeroize::Zeroizing;

/// What is said of a send that was submitted and that no node said it took,
/// by its id: where one call sends, and where the same payment is made again.
pub(super) const UNRESOLVED: &str =
    "Submission not accepted or uncertain; inspect transaction %@ before retrying.";

/// Whether two sends of one wallet on one network do the same thing twice:
/// pay the same amounts of the same asset to the same recipients with the
/// same memo and references, or repeat one staking action, wallet operation
/// or EVM call.
/// What they pay the network, and the coins or nonce they spend, do not
/// count.
pub(super) fn same_payment(
    a: &crate::send::stages::StoredSend,
    b: &crate::send::stages::StoredSend,
) -> bool {
    let chain = a.view.chain_id;
    let paid = |address: &str, amount: &str, memo: Option<&String>| {
        (
            crate::send::flow::account_spelling(chain, address),
            crate::amount::decimal::canonical(amount),
            memo.cloned(),
        )
    };
    let payments = |send: &crate::send::stages::StoredSend| -> Vec<_> {
        std::iter::once(paid(&send.view.recipient, &send.view.amount, None))
            .chain(
                send.view
                    .additional_payments
                    .iter()
                    .map(|payment| paid(&payment.address, &payment.amount, payment.memo.as_ref())),
            )
            .collect()
    };
    let asset = |send: &crate::send::stages::StoredSend| {
        crate::catalog::tokens::normalize_token_identifier(
            send.request.contract_address.clone(),
            chain,
        )
    };
    let call = |send: &crate::send::stages::StoredSend| {
        let overrides = send.request.evm_overrides.as_ref()?;
        let data = overrides.calldata_hex.as_deref()?.to_ascii_lowercase();
        Some(data.trim_start_matches("0x").to_string()).filter(|data| !data.is_empty())
    };
    a.view.staking == b.view.staking
        && a.view.operation == b.view.operation
        && a.view.memo == b.view.memo
        && a.request.references == b.request.references
        && asset(a) == asset(b)
        && call(a) == call(b)
        && payments(a) == payments(b)
}

/// Validate before keys or network reads; token precision is checked again
/// after metadata resolution. Native precision belongs to the registry.
pub(super) fn validate_execution_amount(
    chain: Chain,
    request: &crate::send::SendExecutionRequest,
) -> Result<(), SpectraBridgeError> {
    match request.contract_address.as_deref() {
        Some(identifier) => {
            let standard = crate::catalog::tokens::resolve_token_standard(
                chain,
                request.token_standard,
                identifier,
            )?;
            crate::catalog::tokens::validate_protocol_identifier(chain, standard, identifier)?;
            if !chain.sends_token_standard(standard) {
                return Err(SpectraBridgeError::refused(
                    "Sending %@ tokens is not supported on %@.",
                    [standard.to_string(), chain.chain_display_name().to_string()],
                ));
            }
        }
        None if request.token_standard.is_some() => {
            return Err(SpectraBridgeError::invalid(
                "token protocol requires an identifier",
            ));
        }
        None => {}
    }
    if !chain.is_evm() && request.evm_overrides.is_some() {
        return Err(SpectraBridgeError::failure(
            "EVM overrides require an EVM network",
        ));
    }
    if let Some(overrides) = &request.evm_overrides {
        overrides.resolve(chain)?;
    }
    if request.fee_sat == Some(0) {
        return Err(SpectraBridgeError::failure("Fee must be positive"));
    }
    if chain.mainnet_counterpart() == Chain::Ton {
        crate::derivation::ton::parse_ton_address(&request.to_address)
            .and_then(|a| a.for_network(chain.is_testnet()))?;
    }
    // A Tron transfer that free bandwidth pays for is quoted at nothing. A
    // network that carries its fee in fewer bits reads it so in its stage.
    if let Some(fee) = &request.fee_amount
        && !crate::amount::decimal::is_zero(fee)
    {
        crate::send::payload::wide_fee_units(fee, u32::from(chain.native_decimals()))?;
    }
    if let Some(budget) = &request.gas_budget {
        crate::send::payload::fee_units(budget, u32::from(chain.native_decimals()))?;
    }
    if let Some(rate) = &request.fee_rate_svb {
        crate::send::payload::fee_units(rate, 8)?;
    }
    let offered = if request.contract_address.is_none() {
        chain.send_options_offered()
    } else {
        crate::registry::SendOptionsOffered::default()
    };
    if (request.fee_priority.is_some() && !offered.fee_priority)
        || (!request.additional_payments.is_empty() && !offered.further_recipients)
        || (!request.coins.is_empty() && !offered.coins)
        || request
            .additional_payments
            .iter()
            .any(|payment| payment.memo.is_some())
    {
        return Err(SpectraBridgeError::invalid(
            "This send does not take that option",
        ));
    }
    let decimals = if request.contract_address.is_none() {
        u32::from(chain.native_decimals())
    } else {
        request
            .amount_str
            .trim()
            .split_once('.')
            .map_or(0, |(_, f)| f.len() as u32)
    };
    let raw = crate::amount::input::parse_raw_amount(&request.amount_str, decimals)?;
    if chain.mainnet_counterpart() == Chain::Peercoin {
        if raw < u128::from(chain.peercoin_min_output_units()?)
            || raw > u128::from(chain.peercoin_max_money()?)
        {
            return Err(SpectraBridgeError::invalid(
                "Peercoin amount must be between 0.01 and 21000000 PPC",
            ));
        }
        if request.fee_rate_svb.is_some() {
            return Err(SpectraBridgeError::invalid(
                "Peercoin uses a protocol fee; supply a total fee in atomic units",
            ));
        }
        if request
            .fee_sat
            .is_some_and(|fee| fee < chain.peercoin_min_fee_units().unwrap_or(u64::MAX))
        {
            return Err(SpectraBridgeError::invalid(
                "Peercoin fee is below the protocol minimum",
            ));
        }
    }
    if chain.mainnet_counterpart() == Chain::Xrp && request.contract_address.is_none() {
        crate::send::xrp::validate_drops(raw)?;
    }
    if raw == 0 && (!chain.is_evm() || request.contract_address.is_some()) {
        return Err(SpectraBridgeError::InvalidInput {
            reason: "amount must be positive".into(),
        });
    }
    Ok(())
}

#[cfg(test)]
impl WalletService {
    /// Build, sign and broadcast a request in one call, as the owned flow's
    /// confirmed send does, without its review: the tests' route through the
    /// whole stored-wallet pipeline. Front ends send through the owned flow or
    /// the separate stages.
    pub(crate) async fn execute_send(
        &self,
        request: crate::send::SendExecutionRequest,
    ) -> Result<crate::send::SendExecutionResult, SpectraBridgeError> {
        self.execute_send_owned(request, None, None).await
    }
}

impl WalletService {
    pub(super) async fn execute_confirmed_send(
        &self,
        request: crate::send::SendExecutionRequest,
        password: Option<Zeroizing<String>>,
        sender: String,
        automatic_nonce: bool,
    ) -> Result<crate::send::SendExecutionResult, SpectraBridgeError> {
        let service = self.clone();
        tokio::spawn(async move {
            service
                .execute_send_owned(request, password, Some((sender, automatic_nonce)))
                .await
        })
        .await
        .map_err(SpectraBridgeError::failure)?
    }

    async fn execute_send_owned(
        &self,
        request: crate::send::SendExecutionRequest,
        password: Option<Zeroizing<String>>,
        confirmation: Option<(String, bool)>,
    ) -> Result<crate::send::SendExecutionResult, SpectraBridgeError> {
        // Compose the very same durable operations exposed to CLI and Swift.
        let _execution = self.send_execute_lock.lock().await;
        let chain = request.chain_id;
        validate_execution_amount(chain, &request)?;
        if let Some(overrides) = &request.evm_overrides {
            overrides.resolve(chain)?;
        }
        if let Some((sender, automatic_nonce)) = confirmation {
            let state = self.app_state().await;
            let current = state
                .wallets
                .iter()
                .find(|w| w.id == request.wallet_id)
                .and_then(|w| w.address_on(chain))
                .ok_or_else(|| SpectraBridgeError::failure("Sending wallet removed"))?;
            if crate::send::flow::normalize_address(chain, current)
                != crate::send::flow::normalize_address(chain, &sender)
            {
                return Err(SpectraBridgeError::failure(
                    "Sending identity changed; review again",
                ));
            }
            if chain.is_evm()
                && automatic_nonce
                && request
                    .evm_overrides
                    .as_ref()
                    .and_then(|o| o.nonce)
                    .and_then(|n| u64::try_from(n).ok())
                    != Some(self.next_send_nonce(chain, &sender).await?)
            {
                return Err(SpectraBridgeError::failure(
                    "Send nonce changed; review again",
                ));
            }
        }
        let prepared = self.build_send(request).await?;
        let signed = self
            .sign_send(
                prepared.id.clone(),
                prepared.review_digest,
                password.as_ref().map(|p| p.to_string()),
                None,
            )
            .await?;
        let (stored, completed) = match self.submit_signed(&signed.id).await {
            Ok(submitted) => submitted,
            Err(cause) => return Err(self.failed_after_signing(chain, signed.id, cause).await),
        };
        let submission = stored
            .submission
            .ok_or_else(|| SpectraBridgeError::failure("Signed content missing"))?;
        if !completed
            .attempts
            .iter()
            .any(|a| a.outcome == crate::send::stages::SubmissionOutcome::Accepted)
        {
            return Err(SpectraBridgeError::failed(UNRESOLVED, [&completed.id]));
        }
        let hash = completed
            .attempts
            .iter()
            .find_map(|a| a.transaction_hash.clone())
            .or(completed.transaction_hash.clone())
            .unwrap_or_default();
        let evm = match stored.prepared {
            crate::send::stages::PreparedPayload::Evm(p) => {
                Some(crate::send::ethereum::EvmSendDetails {
                    txid: hash.clone(),
                    raw_tx_hex: submission.payload.to_string(),
                    nonce: i64::try_from(p.nonce).map_err(|_| {
                        SpectraBridgeError::failure("Nonce exceeds supported range")
                    })?,
                    gas_limit: i64::try_from(p.gas_limit).map_err(|_| {
                        SpectraBridgeError::failure("Gas limit exceeds supported range")
                    })?,
                })
            }
            _ => None,
        };
        Ok(crate::send::SendExecutionResult {
            transaction_hash: hash,
            evm,
        })
    }
}

impl WalletService {
    async fn submit_signed(
        &self,
        id: &str,
    ) -> Result<
        (
            crate::send::stages::StoredSend,
            crate::send::stages::SendArtifact,
        ),
        SpectraBridgeError,
    > {
        let stored = self.load_send_artifact(id.into()).await?;
        let endpoints = self.send_endpoints(id.into()).await?;
        let completed = self.broadcast_send(id.into(), endpoints).await?;
        Ok((stored, completed))
    }

    /// What a one-call send that failed after it was signed says. When
    /// nothing was submitted, the signed transaction is discarded, and with
    /// it what it reserved: the call left nothing behind, and `cause` is all
    /// there is to say. Otherwise a node may have it, and the error names it:
    /// `cause`, which goes to the log, would read as if nothing was sent.
    async fn failed_after_signing(
        &self,
        chain: Chain,
        id: String,
        cause: SpectraBridgeError,
    ) -> SpectraBridgeError {
        if self.discard_stored_send(id.clone()).await.is_ok() {
            return cause;
        }
        self.record_event(
            crate::service::DiagnosticLogLevel::Error,
            "Broadcast",
            format!("Broadcast of transaction {id} failed: {cause}"),
            Some(chain),
            None,
        )
        .await;
        SpectraBridgeError::failed(UNRESOLVED, [id])
    }
}

/// The chain a send is signed for: the network the wallet is on, within the
/// family the request named.
///
/// A wallet with no record of its own follows the app's selection. A request
/// naming a different family — which `resolve_send_identity` refuses anyway —
/// keeps the requested chain, so this cannot move a send onto another chain.
pub(crate) fn send_chain_for(
    state: &crate::store::state::ResidentState,
    wallet_id: &str,
    requested: Chain,
) -> Result<Chain, SpectraBridgeError> {
    let wallet = state
        .wallets
        .iter()
        .find(|w| w.id == wallet_id)
        .ok_or_else(|| SpectraBridgeError::InvalidInput {
            reason: "send wallet does not exist".into(),
        })?;
    let selected = wallet.chain_id;
    if selected.mainnet_counterpart() == requested.mainnet_counterpart() && selected != requested {
        return Err(crate::error::SpectraBridgeError::failure(
            "selected asset network differs from wallet network; select an asset on that network",
        ));
    }
    Ok(requested)
}

#[cfg(test)]
#[path = "tests/send_execution.rs"]
mod tests;
