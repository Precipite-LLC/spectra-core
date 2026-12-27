//! Sending a BRC-20 token from a Bitcoin wallet, in the protocol's two
//! steps, each a send of its own through the ordinary stages.
//!
//! 1. **Inscribe.** A commit and a reveal leave a transfer inscription of
//!    the amount at the wallet's address that holds the token
//!    ([`crate::send::inscription`]). The indexers move the amount from what
//!    that address can still inscribe to what its inscriptions send.
//! 2. **Send.** Once the Ordinals indexer lists the inscription as a valid
//!    transfer, the output holding it goes whole to the recipient, as any
//!    inscription's does, and the tokens with it. Paid back to the address
//!    it is at instead, it is used up and the amount can be inscribed again.
//!
//! A balance belongs to an address, not to the wallet: a transfer is
//! inscribed at one Taproot address that holds enough by itself. An
//! inscription of more than its address can inscribe is ignored by every
//! indexer while its fees are paid, so what a signed inscription will take
//! counts against the address before the indexer has counted it.
//!
//! The commit and the reveal are signed together and both stored. Where the
//! store is lost with the commit paid and the reveal unsent, the address the
//! commit paid follows from the ticker, the amount and the wallet's own
//! address, and the wallet's key takes the coins back
//! ([`WalletService::build_brc20_commit_return`]).

use super::send_identity::ResolvedSendIdentity;
use super::send_stage::utxo::{FeePolicy, change_dust, fee_for_vsize, select};
use super::*;
use crate::api::unisat_open_api::{Brc20Token, InscriptionLocation, UnisatOpenApiClient};
use crate::api::utxo::{Txid, UtxoInput};
use crate::registry::TokenStandard;
use crate::send::account_utxo::{AccountProtocol, PreparedAccountTransfer, source_script};
use crate::send::inscription::{
    POSTAGE, PreparedCommitReturn, PreparedInscription, commit_output, funds_a_commit,
    transfer_content,
};
use crate::send::payload::PreparedSubmission;
use crate::send::stages::{
    AssetTransferTerms, NewArtifact, PreparedPayload, SendArtifact, SendArtifactReview, StoredSend,
    UtxoPreparedInput, UtxoSendSource, WalletOperation,
};
use crate::store::wallet_domain::TransactionStatus;
use std::collections::BTreeSet;
use zeroize::Zeroizing;

const BRC20_REFUSAL: &str = "Only a Bitcoin or Fractal Bitcoin wallet holds BRC-20 tokens.";

/// Where a BRC-20 transfer inscription stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, uniffi::Enum)]
#[serde(rename_all = "camelCase")]
pub enum Brc20TransferState {
    /// Its reveal is on the network and in no block, or in one the Ordinals
    /// indexer has yet to count.
    WaitingForConfirmation,
    /// The indexer lists it as a valid transfer: it can be sent.
    Ready,
    /// Its commit is on the network and no server lists its reveal. Sending
    /// [`Brc20TransferInscription::transaction_id`] again submits the stored
    /// reveal.
    RevealMissing,
    /// It is in a block and the indexer does not count it as a transfer: its
    /// address could not inscribe that much when it was made. It moves no
    /// tokens.
    NotCounted,
}

/// A BRC-20 transfer inscription at one of the wallet's addresses that no
/// signed send spends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct Brc20TransferInscription {
    /// The inscription's id, which sending it takes.
    pub inscription: String,
    /// The token's ticker.
    pub ticker: String,
    /// How much of the token it sends, an exact decimal.
    pub amount: String,
    /// The wallet's address holding it.
    pub address: String,
    pub state: Brc20TransferState,
    /// The transaction that made it.
    pub reveal_txid: String,
    /// The transaction before that, for one this device inscribed.
    pub commit_txid: Option<String>,
    /// The stored send that inscribed it, for one this device did.
    pub transaction_id: Option<String>,
}

/// The transfer inscriptions a wallet holds, and whether every one is
/// listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct Brc20Transfers {
    pub chain: Chain,
    pub transfers: Vec<Brc20TransferInscription>,
    pub complete: bool,
}

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// The wallet's BRC-20 transfer inscriptions: every one the Ordinals
    /// indexer lists as valid at its addresses, then those this device
    /// inscribed that it does not list yet.
    pub async fn brc20_transfers(
        &self,
        wallet_id: String,
    ) -> Result<Brc20Transfers, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move { this.list_brc20_transfers(&wallet_id).await })
            .await
    }

    /// Build the two transactions that inscribe a transfer of `amount` of
    /// the BRC-20 token `ticker`, at `fee_rate` sat/vB or the network's
    /// current rate. Nothing is sent to anyone: the inscription stays at the
    /// wallet's address holding the token, and
    /// [`Self::build_brc20_transfer`] sends it once it has confirmed.
    /// Signing signs both, and broadcasting sends the first and then the
    /// second; broadcasting again finishes one that stopped between them.
    pub async fn build_brc20_inscription(
        &self,
        wallet_id: String,
        ticker: String,
        amount: String,
        fee_rate: Option<String>,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            this.inscribe_brc20(&wallet_id, &ticker, &amount, fee_rate.as_deref())
                .await
        })
        .await
    }

    /// Build the send of the BRC-20 tokens the transfer inscription
    /// `inscription` holds to `recipient`, which is another's address.
    pub async fn build_brc20_transfer(
        &self,
        wallet_id: String,
        inscription: String,
        recipient: String,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            this.spend_brc20_inscription(&wallet_id, &inscription, Some(recipient.trim()))
                .await
        })
        .await
    }

    /// Build the transaction that uses the transfer inscription
    /// `inscription` up without sending its tokens: paid back to the address
    /// it is at, which can then inscribe the amount again.
    pub async fn build_brc20_transfer_cancel(
        &self,
        wallet_id: String,
        inscription: String,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            this.spend_brc20_inscription(&wallet_id, &inscription, None)
                .await
        })
        .await
    }

    /// Build the transaction that takes back the coins the first transaction
    /// of an inscription paid, whose second is lost with the data it was
    /// stored in: `ticker` and `amount` are what was inscribed, and the coins
    /// go to the wallet's own address less the fee, at `fee_rate` sat/vB or
    /// the network's current rate. Refused where no such payment is unspent
    /// and confirmed, and where a signed send of this wallet's already spends
    /// it: an inscription still stored here is finished by broadcasting it
    /// again.
    pub async fn build_brc20_commit_return(
        &self,
        wallet_id: String,
        ticker: String,
        amount: String,
        fee_rate: Option<String>,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            this.return_brc20_commit(&wallet_id, &ticker, &amount, fee_rate.as_deref())
                .await
        })
        .await
    }
}

/// A transfer inscription the wallet can spend now.
struct ReadyTransfer {
    location: InscriptionLocation,
    /// The output holding it.
    input: UtxoPreparedInput,
    token: Brc20Token,
    /// How much of the token it sends, an exact decimal.
    amount: String,
    /// The scripts of the wallet's own addresses.
    own: Vec<Vec<u8>>,
}

/// `amount` as the text a transfer inscribes and in `token`'s smallest unit:
/// more than nothing, no more places than the token has, and no more than
/// the protocol's largest number.
fn transfer_amount(amount: &str, token: &Brc20Token) -> Result<(String, u128), SpectraBridgeError> {
    let decimals = u32::from(token.decimals);
    let units = crate::amount::input::parse_raw_amount(amount, decimals)?;
    if units == 0 {
        return Err(SpectraBridgeError::invalid(
            "Amount must be greater than zero",
        ));
    }
    if units > u128::from(u64::MAX) * 10u128.pow(decimals) {
        return Err(SpectraBridgeError::refused(
            "One BRC-20 transfer holds at most %@.",
            [u64::MAX],
        ));
    }
    Ok((crate::amount::decimal::from_units(units, decimals), units))
}

/// The request a BRC-20 step is stored with, which names the token.
fn token_request(
    chain: Chain,
    wallet_id: &str,
    recipient: &str,
    amount: &str,
    (identifier, decimals): (&str, u8),
) -> crate::send::SendExecutionRequest {
    crate::send::SendExecutionRequest {
        chain_id: chain,
        wallet_id: wallet_id.to_string(),
        to_address: recipient.to_string(),
        amount_str: amount.to_string(),
        contract_address: Some(identifier.to_string()),
        token_standard: Some(TokenStandard::Brc20),
        token_decimals: Some(u32::from(decimals)),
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

/// The token `ticker` names on `chain`, as its tokens are identified.
fn brc20_identifier(chain: Chain, ticker: &str) -> Result<String, SpectraBridgeError> {
    crate::catalog::tokens::validate_protocol_identifier(chain, TokenStandard::Brc20, ticker)
}

fn changed() -> SpectraBridgeError {
    SpectraBridgeError::failure("The BRC-20 transfer changed; build and review again")
}

impl WalletService {
    /// The network and own address of a wallet that sends BRC-20 tokens.
    async fn brc20_sender(&self, wallet_id: &str) -> Result<(Chain, String), SpectraBridgeError> {
        let (wallet, chain, owner) = self
            .action_wallet(wallet_id, WalletAction::Brc20Transfers, BRC20_REFUSAL)
            .await?;
        if wallet.is_watch_only() {
            return Err(SpectraBridgeError::invalid(
                "a watch-only wallet cannot send",
            ));
        }
        if wallet.multisig_policy.is_some() {
            return Err(SpectraBridgeError::invalid(
                "A multisig wallet spends from its Multisig page, where its signers sign.",
            ));
        }
        Ok((chain, owner))
    }

    /// How much of `token` `address` can still inscribe, in its smallest
    /// unit: what the indexer says, less what this wallet's signed
    /// inscriptions there will take that it has not counted, but for the
    /// stored send `except`. Refused while the address holds an inscription
    /// from a block the indexer has yet to count.
    async fn inscribable_brc20(
        &self,
        ordinals: &UnisatOpenApiClient,
        (chain, wallet_id): (Chain, &str),
        address: &str,
        token: &Brc20Token,
        except: Option<&str>,
    ) -> Result<u128, SpectraBridgeError> {
        let indexed = ordinals.fetch_indexed_height().await?;
        let newest = ordinals
            .fetch_inscribed_outputs(address)
            .await?
            .whole()?
            .iter()
            .filter_map(|output| output.height)
            .max();
        if let Some(newest) = newest.filter(|newest| *newest > indexed) {
            return Err(SpectraBridgeError::refused(
                "The Ordinals indexer has counted BRC-20 balances up to block %@, and this wallet has an inscription from block %@. Try again once it catches up.",
                [indexed, newest],
            ));
        }
        let mut available = ordinals.fetch_brc20_available(address, token).await?;
        for send in self.signed_brc20_sends(chain, wallet_id).await? {
            let Some(WalletOperation::InscribeBrc20Transfer {
                ticker,
                amount,
                inscription,
                ..
            }) = &send.view.operation
            else {
                continue;
            };
            if except == Some(send.view.id.as_str())
                || *ticker != token.ticker
                || send.view.recipient != address
                || self.is_confirmed_by(&send, indexed).await?
            {
                continue;
            }
            // One that has moved on was in a block before what moved it.
            let counted = ordinals
                .fetch_inscription(inscription)
                .await?
                .is_some_and(|location| {
                    !inscription.starts_with(&location.txid.to_string())
                        || location
                            .output
                            .height
                            .is_some_and(|height| height <= indexed)
                });
            if !counted {
                let taken = crate::amount::decimal::to_units(amount, u32::from(token.decimals))
                    .ok_or_else(changed)?;
                available = available.saturating_sub(taken);
            }
        }
        Ok(available)
    }

    /// The wallet's signed sends on `chain` of either BRC-20 step.
    async fn signed_brc20_sends(
        &self,
        chain: Chain,
        wallet_id: &str,
    ) -> Result<Vec<StoredSend>, SpectraBridgeError> {
        let db = self.bound_database().await?;
        let wallet_id = wallet_id.to_string();
        let sends = tokio::task::spawn_blocking(move || {
            crate::wallet_db::signed_sends_for_wallet(&db, chain, &wallet_id)
        })
        .await??;
        Ok(sends
            .into_iter()
            .filter(|send| {
                matches!(
                    send.view.operation,
                    Some(
                        WalletOperation::InscribeBrc20Transfer { .. }
                            | WalletOperation::TransferBrc20 { .. }
                    )
                )
            })
            .collect())
    }

    /// Whether `send`'s history record puts it in a block no later than
    /// `indexed`. One confirmed past it is still to be counted.
    async fn is_confirmed_by(
        &self,
        send: &StoredSend,
        indexed: u64,
    ) -> Result<bool, SpectraBridgeError> {
        Ok(self
            .history_record(&send.view.id)
            .await?
            .filter(|record| record.status == TransactionStatus::Confirmed)
            .and_then(|record| u64::try_from(record.receipt_block_number?).ok())
            .is_some_and(|block| block <= indexed))
    }

    /// The wallet's Taproot addresses, which alone inscribe.
    async fn brc20_holders(
        &self,
        wallet_id: &str,
        chain: Chain,
    ) -> Result<Vec<UtxoSendSource>, SpectraBridgeError> {
        let holders: Vec<UtxoSendSource> = self
            .account_utxo_send_sources(wallet_id, chain)
            .await?
            .into_iter()
            .filter(|source| bitcoin::Script::from_bytes(&source.script_pubkey).is_p2tr())
            .collect();
        if holders.is_empty() {
            return Err(SpectraBridgeError::invalid(
                "A BRC-20 transfer is inscribed by a Taproot address, and this wallet has none.",
            ));
        }
        Ok(holders)
    }

    async fn inscribe_brc20(
        &self,
        wallet_id: &str,
        ticker: &str,
        amount: &str,
        fee_rate: Option<&str>,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let (chain, owner) = self.brc20_sender(wallet_id).await?;
        let holders = self.brc20_holders(wallet_id, chain).await?;
        let identifier = brc20_identifier(chain, ticker)?;
        let ordinals = self.ordinals_client(chain).await?;
        let token = named_brc20(&ordinals, &identifier, ticker).await?;
        let (amount, units) = transfer_amount(amount, &token)?;
        let mut most = 0;
        let mut found = None;
        for source in holders {
            let available = self
                .inscribable_brc20(&ordinals, (chain, wallet_id), &source.address, &token, None)
                .await?;
            most = most.max(available);
            if available >= units {
                found = Some(source);
                break;
            }
        }
        let holder = found.ok_or_else(|| short_of_brc20(&amount, &token, most))?;

        let content = transfer_content(&token.ticker, &amount);
        let (script, reveal_vsize) = commit_output(&holder.script_pubkey, &content)?;
        let policy = self.account_fee_policy(chain, fee_rate).await?;
        let FeePolicy::Rate(rate) = &policy else {
            return Err(SpectraBridgeError::failure("Invalid fee rate"));
        };
        let reveal_fee = fee_for_vsize(rate, reveal_vsize)?;
        let committed = POSTAGE
            .checked_add(reveal_fee)
            .ok_or_else(|| SpectraBridgeError::failure("Invalid fee rate"))?;
        let change_script = source_script(chain, &owner)?;
        let least_change = change_dust(chain, &change_script)?;
        let (mut plain, mut left_out) = self.free_and_held_inputs(chain, wallet_id).await?;
        let selection = self
            .select_reading_unlisted(&mut plain, &mut left_out, |mut coins| {
                coins.retain(|coin| funds_a_commit(&coin.utxo.script_pubkey));
                select(
                    Vec::new(),
                    coins,
                    &[(script.clone(), committed)],
                    &policy,
                    &change_script,
                    least_change,
                    None,
                )
            })
            .await?;
        let mut outputs = vec![(script, committed)];
        if selection.change > 0 {
            outputs.push((change_script, selection.change));
        }
        let prepared = PreparedInscription {
            commit: PreparedAccountTransfer {
                inputs: selection.inputs,
                outputs,
                fee: selection.fee,
                protocol: AccountProtocol::Bitcoin,
                silent_payments: Vec::new(),
            },
            holder,
            content,
            reveal_fee,
        };
        prepared.validate(chain)?;
        let coins = |sats: u64| {
            crate::amount::decimal::from_units(u128::from(sats), u32::from(chain.native_decimals()))
        };
        self.save_prepared_send(NewArtifact {
            request: token_request(
                chain,
                wallet_id,
                &prepared.holder.address,
                &amount,
                (&identifier, token.decimals),
            ),
            sender: owner,
            asset: identifier,
            symbol: token.ticker.clone(),
            staking: None,
            operation: Some(WalletOperation::InscribeBrc20Transfer {
                ticker: token.ticker,
                amount,
                content: prepared.content.clone(),
                inscription: prepared.inscription_id()?,
                commit_txid: prepared.commit_txid().to_string(),
                postage: coins(POSTAGE),
                commit_fee: coins(prepared.commit.fee),
                reveal_fee: coins(prepared.reveal_fee),
            }),
            review: SendArtifactReview::default(),
            signing_payload_hex: String::new(),
            prepared: PreparedPayload::Inscription(Box::new(prepared)),
        })
        .await
    }

    /// The confirmed outputs paying the script a commit inscribing `content`
    /// at `holder` pays, but for what is too small to be one.
    async fn committed_coins(
        &self,
        chain: Chain,
        holder: &UtxoSendSource,
        content: &str,
    ) -> Result<Vec<UtxoInput>, SpectraBridgeError> {
        let (script_pubkey, _) = commit_output(&holder.script_pubkey, content)?;
        let source = UtxoSendSource {
            address: committed_address(chain, &script_pubkey)?,
            derivation_path: None,
            script_pubkey,
        };
        let coins = self.inputs_paying(chain, vec![source]).await?;
        Ok(coins
            .plain
            .into_iter()
            .map(|coin| coin.utxo)
            .filter(|coin| coin.value > POSTAGE)
            .collect())
    }

    async fn return_brc20_commit(
        &self,
        wallet_id: &str,
        ticker: &str,
        amount: &str,
        fee_rate: Option<&str>,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let (chain, owner) = self.brc20_sender(wallet_id).await?;
        let holders = self.brc20_holders(wallet_id, chain).await?;
        let identifier = brc20_identifier(chain, ticker)?;
        let ordinals = self.ordinals_client(chain).await?;
        let token = named_brc20(&ordinals, &identifier, ticker).await?;
        let (inscribed, _) = transfer_amount(amount, &token)?;
        let content = transfer_content(&token.ticker, &inscribed);
        let mut spender = None;
        let mut found = None;
        for holder in holders {
            let mut coins = self.committed_coins(chain, &holder, &content).await?;
            let held = self
                .held_outpoints(chain, coins.iter().map(|coin| (coin.txid, coin.vout)))
                .await?;
            coins.retain(|coin| !held.contains_key(&(coin.txid, coin.vout)));
            if !coins.is_empty() {
                found = Some((holder, coins));
                break;
            }
            spender = spender.or(held.into_values().next());
        }
        let (holder, coins) = found.ok_or_else(|| match spender {
            Some(id) => SpectraBridgeError::refused(
                "The signed transaction %@ of this wallet already spends that payment. Submit it again instead.",
                [id],
            ),
            None => SpectraBridgeError::refused(
                "No confirmed first transaction of an inscription of %@ %@ is waiting at this wallet's addresses. Enter the ticker and amount it was made for.",
                [inscribed.as_str(), token.ticker.as_str()],
            ),
        })?;

        let recipient_script = source_script(chain, &owner)?;
        let FeePolicy::Rate(rate) = self.account_fee_policy(chain, fee_rate).await? else {
            return Err(SpectraBridgeError::failure("Invalid fee rate"));
        };
        let vsize = crate::send::bitcoin::estimate_vsize(
            coins.iter().map(|coin| coin.script_pubkey.as_slice()),
            [recipient_script.len()],
        )?;
        let fee = fee_for_vsize(&rate, vsize)?;
        let held: u64 = coins.iter().map(|coin| coin.value).sum();
        let units = |sats: u64| {
            crate::amount::decimal::from_units(u128::from(sats), u32::from(chain.native_decimals()))
        };
        let least = change_dust(chain, &recipient_script)?;
        let returned = held
            .checked_sub(fee)
            .filter(|returned| *returned >= least)
            .ok_or_else(|| {
                SpectraBridgeError::refused(
                    "That payment holds %@ %@, too little to pay the %@ %@ fee of taking it back.",
                    [
                        units(held).as_str(),
                        chain.coin_symbol(),
                        units(fee).as_str(),
                        chain.coin_symbol(),
                    ],
                )
            })?;
        let address = committed_address(chain, &coins[0].script_pubkey)?;
        let prepared = PreparedCommitReturn {
            holder,
            content,
            coins,
            recipient_script,
            amount: returned,
            fee,
        };
        prepared.validate(chain)?;
        let symbol = super::send_records::send_asset_names(&self.app_state().await, chain, None).0;
        self.save_prepared_send(NewArtifact {
            request: crate::send::SendExecutionRequest {
                contract_address: None,
                token_standard: None,
                token_decimals: None,
                fee_rate_svb: Some(rate),
                ..token_request(
                    chain,
                    wallet_id,
                    &owner,
                    &units(returned),
                    (&identifier, token.decimals),
                )
            },
            sender: owner,
            asset: chain.coin_symbol().into(),
            symbol,
            staking: None,
            operation: Some(WalletOperation::ReturnBrc20Commit {
                ticker: token.ticker,
                amount: inscribed,
                address,
            }),
            review: SendArtifactReview {
                total: Some(units(fee)),
                ..SendArtifactReview::default()
            },
            signing_payload_hex: String::new(),
            prepared: PreparedPayload::CommitReturn(prepared),
        })
        .await
    }

    /// The token and how much of it the inscription at `location`, held by
    /// `address`, moves when it is sent: `None` where it is no BRC-20
    /// transfer, or not one the indexer lists there as valid.
    pub(in crate::service) async fn listed_brc20_transfer(
        &self,
        chain: Chain,
        location: &InscriptionLocation,
        address: &str,
    ) -> Result<Option<(Brc20Token, String)>, SpectraBridgeError> {
        let Some(ticker) = &location.brc20_transfer else {
            return Ok(None);
        };
        let ordinals = self.ordinals_client(chain).await?;
        let Some(token) = ordinals.fetch_brc20_token(ticker).await? else {
            return Ok(None);
        };
        Ok(ordinals
            .fetch_brc20_transfers(address, &token)
            .await?
            .whole()?
            .into_iter()
            .find(|listed| {
                listed.inscription == location.id && listed.confirmed && listed.amount > 0
            })
            .map(|listed| {
                let places = u32::from(token.decimals);
                (
                    token,
                    crate::amount::decimal::from_units(listed.amount, places),
                )
            }))
    }

    /// The transfer inscription `id`, where the wallet can spend it now: at
    /// one of its addresses, in a confirmed output that holds nothing else,
    /// and listed by the indexer as a valid transfer.
    async fn ready_brc20_transfer(
        &self,
        chain: Chain,
        wallet_id: &str,
        id: &str,
    ) -> Result<ReadyTransfer, SpectraBridgeError> {
        let unknown = || {
            SpectraBridgeError::refused("The Ordinals indexer does not know inscription %@.", [id])
        };
        let not_a_transfer = || {
            SpectraBridgeError::refused(
                "The Ordinals indexer does not list inscription %@ as a BRC-20 transfer that can be sent.",
                [id],
            )
        };
        let id = crate::api::unisat_open_api::inscription_id(id).ok_or_else(unknown)?;
        let ordinals = self.ordinals_client(chain).await?;
        let location = ordinals.fetch_inscription(&id).await?.ok_or_else(unknown)?;
        if location.brc20_transfer.is_none() {
            return Err(not_a_transfer());
        }
        let sources = self.account_utxo_send_sources(wallet_id, chain).await?;
        let input = self
            .holding_input(wallet_id, chain, &sources, &location)
            .await?;
        let (token, amount) = self
            .listed_brc20_transfer(chain, &location, &input.source.address)
            .await?
            .ok_or_else(not_a_transfer)?;
        Ok(ReadyTransfer {
            location,
            input,
            amount,
            token,
            own: sources
                .into_iter()
                .map(|source| source.script_pubkey)
                .collect(),
        })
    }

    /// Build the spend of the transfer inscription `id` to `recipient`, or
    /// with none back to the address it is at.
    async fn spend_brc20_inscription(
        &self,
        wallet_id: &str,
        id: &str,
        recipient: Option<&str>,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        let (chain, owner) = self.brc20_sender(wallet_id).await?;
        if let Some(recipient) = recipient {
            if crate::send::silent_payment::parse(chain, recipient).is_some() {
                return Err(SpectraBridgeError::invalid(
                    "A BRC-20 token cannot be sent to a silent payment address.",
                ));
            }
            if !crate::send::flow::is_valid_send_address(chain, recipient.to_string()) {
                return Err(SpectraBridgeError::refused(
                    "Not an address on %@: %@",
                    [chain.chain_display_name(), recipient],
                ));
            }
        }
        let ready = self.ready_brc20_transfer(chain, wallet_id, id).await?;
        let script = match recipient {
            Some(recipient) => crate::send::account_utxo::recipient_script(chain, recipient)?,
            None => ready.input.source.script_pubkey.clone(),
        };
        if recipient.is_some() && ready.own.contains(&script) {
            return Err(SpectraBridgeError::invalid(
                "The recipient is this wallet's own address.",
            ));
        }
        let recipient = recipient.map_or_else(
            || ready.input.source.address.clone(),
            std::string::ToString::to_string,
        );
        let postage = ready.input.utxo.value;
        let prepared = self
            .paying_whole(wallet_id, chain, &owner, ready.input, script)
            .await?;
        prepared.validate()?;
        let identifier = brc20_identifier(chain, &ready.token.ticker)?;
        self.save_prepared_send(NewArtifact {
            request: token_request(
                chain,
                wallet_id,
                &recipient,
                &ready.amount,
                (&identifier, ready.token.decimals),
            ),
            sender: owner,
            asset: identifier,
            symbol: ready.token.ticker.clone(),
            staking: None,
            review: SendArtifactReview {
                transfer_terms: Some(AssetTransferTerms {
                    debited: ready.amount.clone(),
                    received: ready.amount.clone(),
                    fee: "0".into(),
                    hook_program: None,
                    carried_native: Some(crate::amount::decimal::from_units(
                        u128::from(postage),
                        u32::from(chain.native_decimals()),
                    )),
                    recipient_registration: None,
                }),
                ..SendArtifactReview::default()
            },
            operation: Some(WalletOperation::TransferBrc20 {
                ticker: ready.token.ticker,
                amount: ready.amount,
                inscription: ready.location.id,
                number: ready.location.number.to_string(),
                cancel: script_is_own(&prepared),
            }),
            signing_payload_hex: String::new(),
            prepared: PreparedPayload::AccountTransfer(prepared),
        })
        .await
    }

    /// Before signing either BRC-20 step, and before it is first sent: the
    /// address can still inscribe the amount, or the inscription is still
    /// where it was, a valid transfer of the reviewed amount.
    pub(in crate::service) async fn validate_brc20_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let wallet_id = &stored.view.wallet_id;
        match (&stored.view.operation, &stored.prepared) {
            (
                Some(WalletOperation::InscribeBrc20Transfer { ticker, amount, .. }),
                PreparedPayload::Inscription(prepared),
            ) => {
                let ordinals = self.ordinals_client(chain).await?;
                let token = ordinals
                    .fetch_brc20_token(ticker)
                    .await?
                    .filter(|token| {
                        token.ticker == *ticker
                            && stored.request.token_decimals == Some(u32::from(token.decimals))
                    })
                    .ok_or_else(changed)?;
                let (_, units) = transfer_amount(amount, &token)?;
                let available = self
                    .inscribable_brc20(
                        &ordinals,
                        (chain, wallet_id),
                        &prepared.holder.address,
                        &token,
                        Some(&stored.view.id),
                    )
                    .await?;
                if available < units {
                    return Err(short_of_brc20(amount, &token, available));
                }
                Ok(())
            }
            (
                Some(WalletOperation::TransferBrc20 {
                    ticker,
                    amount,
                    inscription,
                    cancel,
                    ..
                }),
                PreparedPayload::AccountTransfer(prepared),
            ) => {
                let ready = self
                    .ready_brc20_transfer(chain, wallet_id, inscription)
                    .await?;
                let spends_it = prepared.inputs.first().is_some_and(|first| {
                    first.utxo == ready.input.utxo && first.source == ready.input.source
                });
                let pays_own = prepared
                    .outputs
                    .first()
                    .is_none_or(|(script, _)| ready.own.contains(script));
                if !spends_it
                    || ready.token.ticker != *ticker
                    || ready.amount != *amount
                    || pays_own != *cancel
                {
                    return Err(changed());
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Sign the commit, each coin still the wallet's and unspent, and the
    /// reveal with the key of the address holding the token.
    pub(in crate::service) async fn sign_brc20_inscription(
        &self,
        chain: Chain,
        prepared: &PreparedInscription,
        signer: &ResolvedSendIdentity,
    ) -> Result<PreparedSubmission, SpectraBridgeError> {
        prepared.validate(chain)?;
        let holder_key = holder_key(&prepared.holder, signer)?;
        let keys = self
            .unspent_input_keys(chain, &prepared.commit.inputs, signer, &BTreeSet::new())
            .await?;
        let signed = prepared.sign(chain, &keys, &holder_key)?;
        Ok(PreparedSubmission {
            payload: signed.payload,
            transaction_hash: signed.transaction_hash,
            nonce: None,
        })
    }

    /// Sign the transaction taking a lost inscription's first payment back,
    /// each of its coins still unspent, with the key of the address the
    /// inscription was made for.
    pub(in crate::service) async fn sign_brc20_commit_return(
        &self,
        chain: Chain,
        prepared: &PreparedCommitReturn,
        signer: &ResolvedSendIdentity,
    ) -> Result<PreparedSubmission, SpectraBridgeError> {
        prepared.validate(chain)?;
        let holder_key = holder_key(&prepared.holder, signer)?;
        let unspent = self
            .committed_coins(chain, &prepared.holder, &prepared.content)
            .await?;
        if !prepared.coins.iter().all(|coin| unspent.contains(coin)) {
            return Err(SpectraBridgeError::failure(
                "Input changed or was spent; build and review again",
            ));
        }
        let signed = prepared.sign(chain, &holder_key)?;
        Ok(PreparedSubmission {
            payload: signed.payload,
            transaction_hash: signed.transaction_hash,
            nonce: None,
        })
    }

    /// Sign the send of a transfer inscription, each coin still the wallet's
    /// and unspent. What its first coin holds was read again just before
    /// ([`Self::validate_brc20_state`]).
    pub(in crate::service) async fn sign_brc20_transfer(
        &self,
        chain: Chain,
        prepared: &PreparedAccountTransfer,
        signer: &ResolvedSendIdentity,
    ) -> Result<PreparedSubmission, SpectraBridgeError> {
        let keys = self
            .unspent_input_keys(chain, &prepared.inputs, signer, &BTreeSet::new())
            .await?;
        let signed = prepared.sign(chain, &keys)?;
        Ok(PreparedSubmission {
            payload: signed.payload,
            transaction_hash: signed.transaction_hash,
            nonce: None,
        })
    }

    async fn list_brc20_transfers(
        &self,
        wallet_id: &str,
    ) -> Result<Brc20Transfers, SpectraBridgeError> {
        let (_, chain, _) = self
            .action_wallet(wallet_id, WalletAction::Brc20Transfers, BRC20_REFUSAL)
            .await?;
        let ordinals = self.ordinals_client(chain).await?;
        let mut transfers = Vec::new();
        let mut complete = true;
        for address in self
            .known_utxo_addresses(wallet_id.to_string(), chain)
            .await?
        {
            let held = ordinals.fetch_address_brc20(&address).await?;
            complete &= held.complete;
            for balance in held.items.iter().filter(|held| held.transferable > 0) {
                let token = Brc20Token {
                    ticker: balance.ticker.clone(),
                    decimals: balance.decimals,
                };
                let listed = ordinals.fetch_brc20_transfers(&address, &token).await?;
                complete &= listed.complete;
                for transfer in listed.items {
                    transfers.push(Brc20TransferInscription {
                        reveal_txid: reveal_of(&transfer.inscription),
                        inscription: transfer.inscription,
                        ticker: token.ticker.clone(),
                        amount: crate::amount::decimal::from_units(
                            transfer.amount,
                            u32::from(token.decimals),
                        ),
                        address: address.clone(),
                        state: if transfer.confirmed {
                            Brc20TransferState::Ready
                        } else {
                            Brc20TransferState::WaitingForConfirmation
                        },
                        commit_txid: None,
                        transaction_id: None,
                    });
                }
            }
        }
        let sends = self.signed_brc20_sends(chain, wallet_id).await?;
        // One a signed send spends is that send's.
        let used: BTreeSet<&str> = sends
            .iter()
            .filter_map(|send| match &send.view.operation {
                Some(WalletOperation::TransferBrc20 { inscription, .. }) => {
                    Some(inscription.as_str())
                }
                _ => None,
            })
            .collect();
        transfers.retain(|listed| !used.contains(listed.inscription.as_str()));
        for send in &sends {
            let Some(WalletOperation::InscribeBrc20Transfer {
                ticker,
                amount,
                inscription,
                commit_txid,
                ..
            }) = &send.view.operation
            else {
                continue;
            };
            if let Some(listed) = transfers
                .iter_mut()
                .find(|listed| listed.inscription == *inscription)
            {
                listed.commit_txid = Some(commit_txid.clone());
                listed.transaction_id = Some(send.view.id.clone());
                continue;
            }
            // One nothing was submitted of is a send to finish or discard,
            // and nothing on the network.
            if send.view.attempts.is_empty() || used.contains(inscription.as_str()) {
                continue;
            }
            if let Some(state) = self
                .unlisted_brc20_state(&ordinals, chain, inscription, commit_txid)
                .await?
            {
                transfers.push(Brc20TransferInscription {
                    inscription: inscription.clone(),
                    ticker: ticker.clone(),
                    amount: amount.clone(),
                    address: send.view.recipient.clone(),
                    state,
                    reveal_txid: reveal_of(inscription),
                    commit_txid: Some(commit_txid.clone()),
                    transaction_id: Some(send.view.id.clone()),
                });
            }
        }
        Ok(Brc20Transfers {
            chain,
            transfers,
            complete,
        })
    }

    /// Where an inscription this device submitted stands that the indexer
    /// does not list as a transfer; `None` for one already used, and for one
    /// neither of whose transactions any server lists.
    async fn unlisted_brc20_state(
        &self,
        ordinals: &UnisatOpenApiClient,
        chain: Chain,
        inscription: &str,
        commit_txid: &str,
    ) -> Result<Option<Brc20TransferState>, SpectraBridgeError> {
        let indexed = ordinals.fetch_indexed_height().await?;
        if let Some(location) = ordinals.fetch_inscription(inscription).await? {
            if location.txid.to_string() != reveal_of(inscription) || location.output.spent {
                return Ok(None);
            }
            return Ok(Some(
                if location
                    .output
                    .height
                    .is_some_and(|height| height <= indexed)
                {
                    Brc20TransferState::NotCounted
                } else {
                    Brc20TransferState::WaitingForConfirmation
                },
            ));
        }
        let client = self.utxo_client(chain, &[EndpointCapability::Utxo]).await?;
        if client
            .fetch_listing(stored_txid(&reveal_of(inscription))?)
            .await?
            .is_some()
        {
            return Ok(Some(Brc20TransferState::WaitingForConfirmation));
        }
        Ok(client
            .fetch_listing(stored_txid(commit_txid)?)
            .await?
            .map(|_| Brc20TransferState::RevealMissing))
    }
}

/// The token the indexer lists as `identifier`, which the user wrote as
/// `ticker`.
async fn named_brc20(
    ordinals: &UnisatOpenApiClient,
    identifier: &str,
    ticker: &str,
) -> Result<Brc20Token, SpectraBridgeError> {
    ordinals
        .fetch_brc20_token(identifier)
        .await?
        .ok_or_else(|| {
            SpectraBridgeError::refused("The Ordinals indexer lists no BRC-20 token %@.", [ticker])
        })
}

/// The private key of `holder`, the address a token is held at, as `signer`
/// has it now.
fn holder_key(
    holder: &UtxoSendSource,
    signer: &ResolvedSendIdentity,
) -> Result<Zeroizing<Vec<u8>>, SpectraBridgeError> {
    let key = signer
        .account_utxo_sources
        .iter()
        .find(|key| key.source == *holder)
        .ok_or_else(|| {
            SpectraBridgeError::invalid("Input source changed; build and review again")
        })?;
    Ok(Zeroizing::new(hex::decode(key.private_key_hex.as_str())?))
}

/// The address of `script`, a commit's output, on `chain`.
fn committed_address(chain: Chain, script: &[u8]) -> Result<String, SpectraBridgeError> {
    crate::derivation::utxo_address::script_address(chain, script)
        .ok_or_else(|| SpectraBridgeError::failure("An inscription's output has no address"))
}

/// The transaction that made `inscription`, whose id begins with its.
fn reveal_of(inscription: &str) -> String {
    inscription
        .split_once('i')
        .map_or(inscription, |(txid, _)| txid)
        .to_string()
}

/// A transaction id as a stored send names it.
fn stored_txid(text: &str) -> Result<Txid, SpectraBridgeError> {
    text.parse()
        .map_err(|_| SpectraBridgeError::failure("Transaction identity was altered"))
}

/// Whether the inscription goes back to the script it is at.
fn script_is_own(prepared: &PreparedAccountTransfer) -> bool {
    matches!(
        (prepared.inputs.first(), prepared.outputs.first()),
        (Some(input), Some((script, _))) if input.utxo.script_pubkey == *script
    )
}

/// The refusal of inscribing `amount` of `token` where no one address can
/// inscribe more than `most`.
fn short_of_brc20(amount: &str, token: &Brc20Token, most: u128) -> SpectraBridgeError {
    SpectraBridgeError::refused(
        "No Taproot address of this wallet can inscribe %@ %@. The most one can is %@.",
        [
            amount.to_string(),
            token.ticker.clone(),
            crate::amount::decimal::from_units(most, u32::from(token.decimals)),
        ],
    )
}

#[cfg(test)]
#[path = "tests/wallet_brc20.rs"]
mod tests;
