//! The approvals an EVM wallet has granted, and revoking one; and an
//! Ethereum wallet's ENS primary name.
//!
//! An approval lets a contract move the wallet's tokens without asking
//! again, and outlives the dapp it was given to: an ERC-20's own allowance,
//! an allowance kept in Permit2, one NFT's approval, or an operator over a
//! whole NFT collection ([`ApprovalKind`]). Which approvals exist is not a
//! node question: the wallet's logs of them come from an address indexer, and
//! each is confirmed by a live read of the contract that keeps it, so a
//! spent, lapsed or replaced approval is not shown. Revoking is that
//! contract's own call, built, signed and broadcast through the ordinary send
//! stages under its own operation ([`WalletOperation::RevokeApproval`]).

use super::*;
use crate::api::endpoint::EndpointApi;
pub use crate::api::evm_approvals::ApprovalKind;
use crate::api::evm_approvals::{Approval, StandingApproval};
use crate::send::stages::{PreparedPayload, SendArtifact, SendArtifactReview, WalletOperation};

/// Whether an allowance is effectively without limit: 2⁹⁶ − 1 or more, where
/// the maximum allowances wallets grant sit. Permit2's largest, 2¹⁶⁰ − 1, is
/// one.
pub(in crate::service) fn is_unlimited_allowance(allowance: &num_bigint::BigUint) -> bool {
    *allowance >= (num_bigint::BigUint::from(1u8) << 96u32) - 1u8
}

/// One approval the wallet has granted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct TokenApproval {
    pub kind: ApprovalKind,
    /// The token's contract, or the NFT collection's.
    pub token: String,
    /// The token's or collection's symbol, or empty where the contract gives
    /// none.
    pub symbol: String,
    /// Who may move it.
    pub spender: String,
    /// What the spender may move, as an exact decimal of the token, or the
    /// raw integer where the token's decimals could not be read. `None` for
    /// the approval of one NFT, and for an operator, who may move every token
    /// of the collection.
    pub allowance: Option<String>,
    /// Whether nothing effectively bounds what the spender may move: an
    /// allowance of 2⁹⁶ − 1 or more, or an operator.
    pub unlimited: bool,
    /// The Unix second a Permit2 allowance lapses after; `None` where the
    /// approval stands until it is revoked.
    pub expires_at: Option<u64>,
}

/// The approvals a wallet has granted, and whether the list holds every one
/// the wallet logged: the indexer's scan reached the end of them and each
/// was read from the contract keeping it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct TokenApprovals {
    pub chain: Chain,
    pub approvals: Vec<TokenApproval>,
    pub complete: bool,
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// The approvals the wallet has granted and that still stand.
    /// A network with no address indexer is refused rather than answered
    /// with an empty list, which would read as "none".
    pub async fn wallet_token_approvals(
        &self,
        wallet_id: String,
    ) -> Result<TokenApprovals, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let (_, chain, owner) = this
                .action_wallet(&wallet_id, WalletAction::TokenApprovals, APPROVALS_REFUSAL)
                .await?;
            let owner = owner.to_ascii_lowercase();
            let indexers: Vec<String> = this
                .api_endpoints(chain, EndpointApi::Blockscout, &[EndpointCapability::History])
                .await?
                .into_iter()
                .filter(|base| crate::api::blockscout::serves_approval_logs(base))
                .collect();
            if indexers.is_empty() {
                return Err(SpectraBridgeError::refused(
                    "%@ needs an address indexer to find token approvals. Add a Blockscout-compatible endpoint for it.",
                    [chain.chain_display_name()],
                ));
            }
            let client = crate::api::blockscout::BlockscoutClient::new();
            let logs = crate::api::http::race(&indexers, |base| {
                let client = &client;
                let owner = &owner;
                async move {
                    client
                        .fetch_approval_logs(owner, chain.permit2_contract(), &base)
                        .await
                }
            })
            .await?;
            let granted = logs.approvals;
            let rpc = EvmClient::new(
                this.endpoints_for(chain, &[EndpointCapability::TokenBalance]).await?,
                chain.evm_chain_id()?,
            );
            let mut reads = rpc.fetch_standing_approvals(chain, &owner, &granted).await?;
            // A read that failed is asked once more.
            let failed: Vec<usize> = (0..reads.len())
                .filter(|index| reads[*index].is_err())
                .collect();
            if !failed.is_empty() {
                let again: Vec<Approval> =
                    failed.iter().map(|index| granted[*index].clone()).collect();
                if let Ok(answers) = rpc.fetch_standing_approvals(chain, &owner, &again).await {
                    for (index, answer) in failed.into_iter().zip(answers) {
                        reads[index] = answer;
                    }
                }
            }
            // Only a live read says an approval stands, so one that cannot be
            // read is not shown; the list then says it is incomplete, since
            // that approval may stand unlimited.
            let unread = reads.iter().any(Result::is_err);
            let standing: Vec<(Approval, StandingApproval)> = granted
                .into_iter()
                .zip(reads)
                .filter_map(|(approval, read)| Some((approval, read.ok()??)))
                .collect();
            let (mut tokens, mut collections) = (Vec::new(), Vec::new());
            for (approval, _) in &standing {
                let contracts = match approval.kind {
                    ApprovalKind::Nft { .. } | ApprovalKind::Operator => &mut collections,
                    ApprovalKind::Allowance | ApprovalKind::Permit2 => &mut tokens,
                };
                if !contracts.contains(&approval.token) {
                    contracts.push(approval.token.clone());
                }
            }
            let metadata: HashMap<String, Option<crate::api::evm_json_rpc::Erc20Metadata>> = tokens
                .iter()
                .cloned()
                .zip(rpc.fetch_erc20_metadata_many(&tokens).await?)
                .collect();
            let symbols: HashMap<String, String> = collections
                .iter()
                .cloned()
                .zip(rpc.fetch_symbols(&collections).await?)
                .collect();
            let approvals = standing
                .into_iter()
                .map(|(approval, standing)| {
                    let Approval { kind, token, spender } = approval;
                    let meta = metadata.get(&token).cloned().flatten();
                    TokenApproval {
                        unlimited: match &standing.allowance {
                            Some(allowance) => is_unlimited_allowance(allowance),
                            None => kind == ApprovalKind::Operator,
                        },
                        allowance: standing.allowance.map(|allowance| {
                            let units = allowance.to_string();
                            meta.as_ref()
                                .and_then(|meta| {
                                    crate::amount::decimal::from_unit_digits(
                                        &units,
                                        u32::from(meta.decimals),
                                    )
                                })
                                .unwrap_or(units)
                        }),
                        symbol: meta
                            .map(|meta| meta.symbol)
                            .or_else(|| symbols.get(&token).cloned())
                            .unwrap_or_default(),
                        kind,
                        token,
                        spender,
                        expires_at: standing.expires_at,
                    }
                })
                .collect();
            Ok(TokenApprovals {
                chain,
                approvals,
                complete: logs.complete && !unread,
            })
        })
        .await
    }

    /// Build the transaction that takes back the wallet's `approval` of
    /// `token` to `spender`, prepared and stored like any send, to be signed
    /// and broadcast through the same stages. Refuses one that no longer
    /// stands.
    pub async fn build_approval_revocation(
        &self,
        wallet_id: String,
        token: String,
        spender: String,
        approval: ApprovalKind,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let (_, chain, owner) = this
                .action_wallet(&wallet_id, WalletAction::TokenApprovals, APPROVALS_REFUSAL)
                .await?;
            let owner = owner.to_ascii_lowercase();
            let state = this.app_state().await;
            if state
                .wallets
                .iter()
                .find(|wallet| wallet.id == wallet_id)
                .is_some_and(|wallet| wallet.is_watch_only())
            {
                return Err(SpectraBridgeError::invalid(
                    "a watch-only wallet cannot send",
                ));
            }
            for address in [&token, &spender] {
                if !crate::send::flow::is_valid_send_address(chain, address.clone()) {
                    return Err(SpectraBridgeError::refused(
                        "Not an address on %@: %@",
                        [chain.chain_display_name(), address.as_str()],
                    ));
                }
            }
            let token = token.to_ascii_lowercase();
            let spender = spender.to_ascii_lowercase();
            let approval = match approval {
                ApprovalKind::Nft { token_id } => ApprovalKind::Nft {
                    token_id: crate::api::evm_nft::parse_uint256(token_id.trim())?.to_string(),
                },
                approval => approval,
            };
            let rpc = EvmClient::new(
                this.endpoints_for(chain, &[EndpointCapability::TokenBalance])
                    .await?,
                chain.evm_chain_id()?,
            );
            let granted = Approval {
                kind: approval.clone(),
                token: token.clone(),
                spender: spender.clone(),
            };
            let standing = rpc
                .fetch_standing_approvals(chain, &owner, std::slice::from_ref(&granted))
                .await?
                .pop()
                .ok_or_else(|| SpectraBridgeError::failure("approval read returned nothing"))??;
            if standing.is_none() {
                return Err(SpectraBridgeError::invalid(
                    "Nothing to revoke: this approval no longer stands.",
                ));
            }
            let keeper = approval.keeper(chain, &token).to_string();
            let request = crate::send::SendExecutionRequest {
                chain_id: chain,
                wallet_id: wallet_id.clone(),
                to_address: keeper.clone(),
                amount_str: "0".into(),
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
            let data = approval.revocation_call(&token, &spender)?;
            let overrides = crate::send::evm::EvmSendOverrides {
                nonce: Some(this.next_send_nonce(chain, &owner).await?),
                ..Default::default()
            };
            let client = this.evm_build_client(chain).await?;
            let prepared =
                crate::send::evm::prepare_transfer(&client, &owner, &keeper, 0, &data, &overrides)
                    .await?;
            this.validate_evm_funds(chain, &owner, &prepared).await?;
            let symbol = rpc
                .fetch_symbols(std::slice::from_ref(&token))
                .await
                .ok()
                .and_then(|mut symbols| symbols.pop())
                .filter(|symbol| !symbol.is_empty())
                .unwrap_or_else(|| {
                    super::send_records::send_asset_names(&state, chain, Some(&token)).0
                });
            let prepared = PreparedPayload::Evm(prepared);
            let signing_payload_hex = match &prepared {
                PreparedPayload::Evm(p) => hex::encode(p.signing_payload()?),
                _ => unreachable!("the revocation was prepared as an EVM call"),
            };
            this.save_prepared_send(crate::send::stages::NewArtifact {
                sender: owner,
                asset: token.clone(),
                symbol,
                staking: None,
                operation: Some(WalletOperation::RevokeApproval {
                    token,
                    spender,
                    approval,
                }),
                review: SendArtifactReview::default(),
                signing_payload_hex,
                request,
                prepared,
            })
            .await
        })
        .await
    }

    /// The Ethereum wallet's ENS primary name, shown only when it resolves
    /// back to the wallet's address. `None` on every other network.
    pub async fn wallet_ens_name(
        &self,
        wallet_id: String,
    ) -> Result<Option<String>, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let wallet = this.stored_wallet(&wallet_id).await?;
            let chain = wallet.chain_id;
            if !chain.resolves_ens_names() {
                return Ok(None);
            }
            let owner = wallet
                .address_on(chain)
                .ok_or_else(|| {
                    SpectraBridgeError::failure("Wallet has no address on this network")
                })?
                .to_ascii_lowercase();
            let rpc = EvmClient::new(
                this.endpoints_for(chain, &[EndpointCapability::Verification])
                    .await?,
                chain.evm_chain_id()?,
            );
            Ok(rpc.fetch_ens_primary_name(&owner).await?)
        })
        .await
    }
}

const APPROVALS_REFUSAL: &str = "Only an EVM wallet grants token approvals.";

#[cfg(test)]
#[path = "tests/wallet_approvals.rs"]
mod tests;
