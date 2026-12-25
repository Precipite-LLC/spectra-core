//! Starknet: building, revalidating, signing and expiring an ERC-20
//! transfer from a Ready account — behind the account's deployment while it
//! has none — and its send preview.
use std::sync::Arc;

use starknet_crypto::Felt;

use super::nonce_replacement::NONCE_USED;
use super::protocols::{StagedAmount, fee_within_review};
use super::*;
use crate::api::starknet_json_rpc::{FeeEstimate, ResourceBounds, StarknetClient};
use crate::derivation::starknet::{decode_address, felt_hex, parse_felt};
use crate::send::payload::SignedPayload;
use crate::send::preview_types::SendPreview;
use crate::send::starknet::{PreparedStarknetTransfer, StarknetTransferTerms};

/// Where a sending account stands on chain.
enum StarknetAccount {
    /// Deployed, with the nonce its next transaction takes.
    Deployed { nonce: u64 },
    /// Not deployed yet: a send deploys it first, under this public key.
    Undeployed { public_key: Felt },
}

/// The account a send must come from: a Ready account Spectra signs for,
/// deployed with no guardian whose co-signature it cannot add and owned by
/// the wallet's key, or one not deployed yet whose public key the wallet
/// recorded.
async fn sending_account(
    client: &StarknetClient,
    chain: Chain,
    sender: &Felt,
    public_key: Option<&str>,
) -> Result<StarknetAccount, SpectraBridgeError> {
    let network = chain.starknet_network()?;
    let public_key = public_key.and_then(parse_felt);
    match client.fetch_class_hash(sender).await? {
        Some(class) => {
            if Some(class) != parse_felt(network.account_class_hash) {
                return Err(SpectraBridgeError::refused(
                    "This Starknet account is a contract Spectra does not sign for (class %@).",
                    [felt_hex(&class)],
                ));
            }
            let (owner, guardian) = client.fetch_signers(sender).await?;
            if guardian != Felt::ZERO {
                return Err(SpectraBridgeError::refused(
                    "This %@ account has a guardian, whose co-signature Spectra cannot add.",
                    [chain.chain_display_name()],
                ));
            }
            if public_key.is_some_and(|key| key != owner) {
                return Err(SpectraBridgeError::refused(
                    "This wallet's key no longer owns its %@ account.",
                    [chain.chain_display_name()],
                ));
            }
            Ok(StarknetAccount::Deployed {
                nonce: client.fetch_nonce(sender).await?,
            })
        }
        None => public_key
            .map(|public_key| StarknetAccount::Undeployed { public_key })
            .ok_or_else(|| {
                SpectraBridgeError::refused(
                    "This %@ account is not deployed yet, and only a wallet holding its key can deploy it.",
                    [chain.chain_display_name()],
                )
            }),
    }
}

/// The headroom above an estimate's amounts, and above its prices.
const HEADROOM_PERCENT: u128 = crate::registry::STARKNET_FEE_HEADROOM_PERCENT;

/// The least headroom above an estimate's prices a transfer is signed with.
/// A block runs a transaction only while every price is within its bounds,
/// and a price moves a little from one block to the next.
const LEAST_PRICE_HEADROOM_PERCENT: u128 = HEADROOM_PERCENT / 2;

/// A node's estimates of a transfer: its own, and that of the deployment
/// before it when there is one.
struct TransferEstimate {
    transfer: FeeEstimate,
    deployment: Option<FeeEstimate>,
}

/// The node's estimates of `unpriced`.
async fn estimate(
    client: &StarknetClient,
    unpriced: &PreparedStarknetTransfer,
) -> Result<TransferEstimate, SpectraBridgeError> {
    let (deploy, invoke) = unpriced.unsigned(ResourceBounds::ZERO, ResourceBounds::ZERO);
    let requests: Vec<serde_json::Value> = deploy
        .iter()
        .map(|deploy| deploy.request_body(true))
        .chain([invoke.request_body(true)])
        .collect();
    let (transfer, deployment) = match client.estimate_fees(&requests).await?.as_slice() {
        [transfer] if deploy.is_none() => (*transfer, None),
        [deployment, transfer] if deploy.is_some() => (*transfer, Some(*deployment)),
        _ => {
            return Err(SpectraBridgeError::failure(
                "Starknet fee estimate: one estimate per transaction",
            ));
        }
    };
    Ok(TransferEstimate {
        transfer,
        deployment,
    })
}

impl TransferEstimate {
    /// `unpriced` bounded [`HEADROOM_PERCENT`] above the amounts estimated
    /// and `price_percent` above the prices, and the most it can then cost.
    fn priced(
        &self,
        unpriced: &PreparedStarknetTransfer,
        price_percent: u128,
    ) -> Result<(PreparedStarknetTransfer, u128), SpectraBridgeError> {
        let bounds = |estimate: &FeeEstimate| {
            estimate
                .bounds(HEADROOM_PERCENT, price_percent)
                .ok_or_else(|| SpectraBridgeError::failure("Starknet fee bounds overflow"))
        };
        let mut priced = unpriced.clone();
        priced.resource_bounds = bounds(&self.transfer)?;
        if let (Some(deployment), Some(estimate)) = (&mut priced.deployment, &self.deployment) {
            deployment.resource_bounds = bounds(estimate)?;
        }
        let fee = priced.max_fee()?;
        Ok((priced, fee))
    }
}

/// The wallet's recorded Stark public key.
fn wallet_public_key(
    state: &crate::store::state::ResidentState,
    wallet_id: &str,
) -> Option<String> {
    state
        .wallets
        .iter()
        .find(|wallet| wallet.id == wallet_id)
        .and_then(|wallet| wallet.starknet_public_key.clone())
}

/// Refuse where the account cannot pay `prepared`: what it moves of its
/// token, and in STRK the most its fees can be.
async fn require_funds(
    client: &StarknetClient,
    chain: Chain,
    prepared: &PreparedStarknetTransfer,
) -> Result<(), SpectraBridgeError> {
    let fee_token = parse_felt(chain.starknet_network()?.fee_token)
        .ok_or_else(|| SpectraBridgeError::failure("Invalid Starknet fee token"))?;
    let held = client
        .fetch_token_balance(&prepared.token, &prepared.sender)
        .await?;
    let strk = if prepared.token == fee_token {
        held
    } else {
        client.fetch_balance(chain, &prepared.sender).await?
    };
    let required = prepared
        .max_fee()?
        .checked_add(if prepared.token == fee_token {
            prepared.amount
        } else {
            0
        })
        .ok_or_else(|| SpectraBridgeError::failure("Amount overflow"))?;
    if held < prepared.amount || strk < required {
        return Err(SpectraBridgeError::failed(
            "Insufficient %@ for the amount plus the network fee.",
            [chain.coin_symbol()],
        ));
    }
    Ok(())
}

impl WalletService {
    async fn starknet_client(
        &self,
        chain: Chain,
        needs: &[EndpointCapability],
    ) -> Result<StarknetClient, SpectraBridgeError> {
        Ok(StarknetClient::new(self.endpoints_for(chain, needs).await?))
    }

    pub(super) async fn prepare_starknet(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        let network = chain.starknet_network()?;
        if request.memo.is_some() {
            return Err(SpectraBridgeError::failure(
                "A Starknet transfer carries no memo",
            ));
        }
        let client = StarknetClient::new(Arc::clone(&staged.eps));
        let sender_felt = decode_address(chain, sender)?;
        let fee_token = parse_felt(network.fee_token)
            .ok_or_else(|| SpectraBridgeError::failure("Invalid Starknet fee token"))?;
        let token = match &request.contract_address {
            Some(contract) => decode_address(chain, contract)?,
            None => fee_token,
        };
        let public_key = wallet_public_key(&self.app_state().await, &request.wallet_id);
        let account = sending_account(&client, chain, &sender_felt, public_key.as_deref()).await?;
        // What the transfer moves is there before anything is estimated: a
        // simulated transfer of more than the balance only fails.
        let held = client.fetch_token_balance(&token, &sender_felt).await?;
        if held < staged.amount {
            return Err(crate::send::error::SendError::insufficient_funds().into());
        }
        let token_hex = felt_hex(&token);
        let terms = |nonce, resource_bounds, deployment| StarknetTransferTerms {
            sender,
            token: &token_hex,
            recipient: &request.to_address,
            amount: staged.amount,
            nonce,
            resource_bounds,
            deployment,
        };
        let (nonce, deploying) = match account {
            StarknetAccount::Deployed { nonce } => (nonce, None),
            StarknetAccount::Undeployed { public_key } => (1, Some(public_key)),
        };
        let unpriced = crate::send::starknet::prepare_transfer(
            chain,
            terms(
                nonce,
                ResourceBounds::ZERO,
                deploying.map(|key| (key, ResourceBounds::ZERO)),
            ),
        )?;
        // The bounds take what the review leaves of the headroom above the
        // prices.
        let estimate = estimate(&client, &unpriced).await?;
        let budget = fee_within_review(
            chain,
            request,
            estimate.priced(&unpriced, HEADROOM_PERCENT)?.1,
            estimate.priced(&unpriced, LEAST_PRICE_HEADROOM_PERCENT)?.1,
        )?;
        let mut price_percent = HEADROOM_PERCENT;
        let (prepared, max_fee) = loop {
            let (prepared, fee) = estimate.priced(&unpriced, price_percent)?;
            if fee <= budget {
                break (prepared, fee);
            }
            price_percent -= 1;
        };
        let strk = if token == fee_token {
            held
        } else {
            client.fetch_balance(chain, &sender_felt).await?
        };
        let required = max_fee
            .checked_add(if token == fee_token { staged.amount } else { 0 })
            .ok_or_else(|| SpectraBridgeError::failure("Amount overflow"))?;
        if strk < required {
            let decimals = u32::from(chain.native_decimals());
            let symbol = chain.coin_symbol();
            let required = crate::amount::decimal::from_units(required, decimals);
            return Err(SpectraBridgeError::failed(
                "Insufficient %@ for the amount plus the network fee (requires %@ %@).",
                [symbol, required.as_str(), symbol],
            ));
        }
        request.fee_amount = Some(crate::amount::decimal::from_units(
            max_fee,
            u32::from(chain.native_decimals()),
        ));
        Ok(PreparedPayload::Starknet(prepared))
    }

    /// `transfer`, pending, again at its nonce, or for a `cancel` a transfer
    /// of no STRK from its sender to itself there: at the fees a node
    /// estimates now, and L2 gas prices that outbid every one of `held`, the
    /// wallet's signed sends, at that nonce. One that deploys its account
    /// does so again, until the deployment has run.
    pub(super) async fn replace_starknet(
        &self,
        chain: Chain,
        wallet_id: &str,
        transfer: &PreparedStarknetTransfer,
        held: &[StoredSend],
        cancel: bool,
    ) -> Result<PreparedStarknetTransfer, SpectraBridgeError> {
        let client = self
            .starknet_client(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::Balance,
                    EndpointCapability::Fee,
                ],
            )
            .await?;
        let mut unpriced = transfer.clone();
        unpriced.resource_bounds = ResourceBounds::ZERO;
        let public_key = wallet_public_key(&self.app_state().await, wallet_id);
        let account =
            sending_account(&client, chain, &transfer.sender, public_key.as_deref()).await?;
        match (account, &mut unpriced.deployment) {
            (StarknetAccount::Undeployed { public_key }, Some(deployment))
                if deployment.public_key == public_key =>
            {
                deployment.resource_bounds = ResourceBounds::ZERO;
            }
            (StarknetAccount::Deployed { nonce }, deployment) if nonce == transfer.nonce => {
                *deployment = None;
            }
            _ => return Err(SpectraBridgeError::failure(NONCE_USED)),
        }
        if cancel {
            unpriced.token = parse_felt(chain.starknet_network()?.fee_token)
                .ok_or_else(|| SpectraBridgeError::failure("Invalid Starknet fee token"))?;
            unpriced.recipient = unpriced.sender;
            unpriced.amount = 0;
        }
        // A simulated transfer of more than the balance only fails.
        if client
            .fetch_token_balance(&unpriced.token, &unpriced.sender)
            .await?
            < unpriced.amount
        {
            return Err(crate::send::error::SendError::insufficient_funds().into());
        }
        let (mut prepared, _) = estimate(&client, &unpriced)
            .await?
            .priced(&unpriced, HEADROOM_PERCENT)?;
        for held in held {
            if let PreparedPayload::Starknet(held) = &held.prepared
                && held.sender == prepared.sender
                && held.nonce == prepared.nonce
            {
                prepared
                    .bid_over(held)
                    .ok_or_else(|| SpectraBridgeError::failure("Starknet fee bounds overflow"))?;
            }
        }
        require_funds(&client, chain, &prepared).await?;
        Ok(prepared)
    }

    /// Recheck a prepared transfer against the chain: the same network, an
    /// account still undeployed where the transfer deploys it or still at
    /// the transfer's nonce where it does not, and the funds for the
    /// amount and the most the fees can be.
    pub(super) async fn validate_starknet_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let PreparedPayload::Starknet(prepared) = &stored.prepared else {
            return Ok(());
        };
        let network = chain.starknet_network()?;
        let client = self
            .starknet_client(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::Balance,
                ],
            )
            .await?;
        if prepared.chain_id != network.chain_id {
            return Err(SpectraBridgeError::failure(
                "Starknet transaction was prepared for another network",
            ));
        }
        let public_key = match &prepared.deployment {
            Some(deployment) => Some(felt_hex(&deployment.public_key)),
            None => wallet_public_key(&self.app_state().await, &stored.view.wallet_id),
        };
        match (
            sending_account(&client, chain, &prepared.sender, public_key.as_deref()).await?,
            &prepared.deployment,
        ) {
            (StarknetAccount::Undeployed { .. }, Some(_)) => {}
            (StarknetAccount::Deployed { nonce }, None) if nonce == prepared.nonce => {}
            _ => {
                return Err(SpectraBridgeError::failure(
                    "Starknet account nonce changed; build and review again",
                ));
            }
        }
        require_funds(&client, chain, prepared).await
    }

    pub(super) async fn sign_staged_starknet(
        &self,
        chain: Chain,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        let PreparedPayload::Starknet(prepared) = &stored.prepared else {
            return Err(SpectraBridgeError::failure("Not a Starknet transaction"));
        };
        let key =
            crate::derivation::starknet::private_key(signer.private_key_array::<32>()?.as_slice())?;
        let signed = prepared.sign(chain, &key)?;
        let hash = felt_hex(&signed.invoke_hash);
        Ok((SignedPayload::Starknet(Box::new(signed)), Some(hash)))
    }

    /// Whether a signed Starknet transfer can no longer land: a Starknet
    /// transaction has no expiry, but once the account's nonce has passed
    /// the transfer's, another transaction took it.
    pub(super) async fn starknet_signature_expired(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let PreparedPayload::Starknet(prepared) = &stored.prepared else {
            return Ok(false);
        };
        self.agreed_expiry(chain, |node| async move {
            let client = StarknetClient::new(node);
            Ok(client.fetch_nonce(&prepared.sender).await? > prepared.nonce)
        })
        .await
    }

    /// A Starknet send's quote: the most the transfer of `amount` of `token`
    /// (STRK with none named) from `address` to `recipient` can cost — with
    /// the account's deployment when it has none — and what its STRK can
    /// pay. The estimate is of the transfer the build makes, of what the
    /// account holds where that is less, so an empty account is quoted too.
    /// With no recipient named it pays an address that holds none of the
    /// token, whose balance it creates: the network charges for storage a
    /// transaction allocates.
    pub(in crate::service) async fn preview_starknet_send(
        &self,
        chain: Chain,
        address: &str,
        recipient: Option<&str>,
        token: Option<&str>,
        amount: u128,
    ) -> Result<SendPreview, SpectraBridgeError> {
        let network = chain.starknet_network()?;
        let client = self
            .starknet_client(
                chain,
                &[
                    EndpointCapability::Fee,
                    EndpointCapability::Balance,
                    EndpointCapability::Verification,
                ],
            )
            .await?;
        let sender = decode_address(chain, address)?;
        let fee_token = parse_felt(network.fee_token)
            .ok_or_else(|| SpectraBridgeError::failure("Invalid Starknet fee token"))?;
        let token = match token {
            Some(contract) => decode_address(chain, contract)?,
            None => fee_token,
        };
        let recipient = match recipient {
            Some(recipient) => decode_address(chain, recipient)?,
            None => Felt::from_bytes_be_slice(&rand::random::<[u8; 31]>()),
        };
        let public_key = self
            .app_state()
            .await
            .wallets
            .iter()
            .find(|wallet| wallet.chain_id == chain && wallet.address.as_deref() == Some(address))
            .and_then(|wallet| wallet.starknet_public_key.clone());
        let account = sending_account(&client, chain, &sender, public_key.as_deref()).await?;
        let balance = client.fetch_balance(chain, &sender).await?;
        let held = if token == fee_token {
            balance
        } else {
            client.fetch_token_balance(&token, &sender).await?
        };
        let (nonce, deployment) = match account {
            StarknetAccount::Deployed { nonce } => (nonce, None),
            StarknetAccount::Undeployed { public_key } => (
                1,
                Some(crate::send::starknet::PreparedStarknetDeployment {
                    public_key,
                    class_hash: parse_felt(network.account_class_hash).ok_or_else(|| {
                        SpectraBridgeError::failure("Invalid Starknet account class")
                    })?,
                    resource_bounds: ResourceBounds::ZERO,
                }),
            ),
        };
        let deploying = deployment.is_some();
        // Built directly rather than through `prepare_transfer`, which
        // refuses a zero amount: this transfer is only simulated.
        let quoted = PreparedStarknetTransfer {
            chain_id: network.chain_id.to_string(),
            sender,
            token,
            recipient,
            amount: amount.min(held),
            nonce,
            resource_bounds: ResourceBounds::ZERO,
            deployment,
        };
        let (_, fee) = estimate(&client, &quoted)
            .await?
            .priced(&quoted, HEADROOM_PERCENT)?;
        let units = |amount: u128| {
            crate::amount::decimal::from_units(amount, u32::from(chain.native_decimals()))
        };
        Ok(SendPreview {
            estimated_network_fee: units(fee),
            spendable_balance: units(balance),
            max_sendable: units(balance.saturating_sub(fee)),
            fee_basis: Some(if deploying {
                crate::error::LocalizableMessage::sentence(
                    "The most the network can charge, deploying the account and sending: estimates with 50% headroom on gas and its price",
                )
            } else {
                crate::error::LocalizableMessage::sentence(
                    "The most the network can charge: an estimate with 50% headroom on gas and its price",
                )
            }),
            ..Default::default()
        })
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_starknet.rs"]
mod tests;
