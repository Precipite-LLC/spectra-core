//! Babylon's own dapp in a Bitcoin wallet's browser: the transactions of a
//! stake it has the wallet sign by a script, through `window.btcwallet`, and
//! the Babylon Genesis wallet it connects beside it, through
//! `window.bbnwallet`.
//!
//! A script path is signed only for a transaction Babylon's rules make: the
//! staking output's or the unbonding output's slashing under the parameters
//! in force, or the unbonding or withdrawal of a stake Babylon holds for the
//! wallet's key. A staking transaction is the one Babylon holds and its
//! covenant committee has signed for. The dapp sends each to Bitcoin itself,
//! and a transaction of its Genesis wallet to Babylon Genesis, so nothing
//! here broadcasts.
//!
//! A page has one Babylon Genesis wallet beside each Bitcoin wallet, which
//! the user picks among those that sign. It is part of that Bitcoin wallet's
//! connection and ends with it. Its address and public key are kept with it,
//! so the page reads them again without the wallet's password; everything
//! the Genesis wallet signs is asked for.

use super::btc::{INVALID_PARAMS, PsbtPlan, btc, flag};
use super::*;
use crate::api::cosmos_rest::{
    BabylonStakingParams, BtcDelegation, CosmosClient, DelegationStatus,
};
use crate::send::bitcoin_dapp;
use crate::send::cosmos::proto::SignDoc;
use crate::send::error::SendError;
use crate::service::staking_babylon::delegation_terms;
use crate::staking::babylon::dapp::{self as rules, AskedTransaction, Registrant};
use crate::staking::babylon::genesis::{DappDocument, GenesisMessage};
use crate::staking::babylon::tx::{DelegationTerms, ScriptSpend};
use bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};
use bitcoin::{OutPoint, Txid};

/// How far a withdrawal's coin is from its staking transaction, at most: the
/// change of a slashing of an unbonding.
const LONGEST_PATH: usize = 3;

/// A Babylon Genesis wallet a page can be connected to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappGenesisWallet {
    pub wallet_id: String,
    pub name: String,
    pub address: String,
    /// What `approve_dapp_request` takes back to connect this wallet.
    pub digest: String,
}

/// The Babylon Genesis wallet a page has beside a Bitcoin wallet.
pub(super) struct ConnectedGenesis {
    wallet: WalletState,
    address: String,
    public_key: PublicKey,
}

impl ConnectedGenesis {
    /// What the page reads of it.
    pub(super) fn account(&self) -> Value {
        json!({
            "address": self.address,
            "publicKey": hex::encode(self.public_key.serialize()),
        })
    }
}

/// Which of a stake's Bitcoin transactions a page has the wallet sign.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, uniffi::Enum)]
#[serde(rename_all = "camelCase")]
pub enum DappBabylonAction {
    /// Locks the bitcoin. Babylon holds the stake and its covenant committee
    /// has signed.
    Stake,
    /// Agrees, before a stake, that part of it is burned if its finality
    /// provider signs two blocks at one height.
    AllowSlashing,
    /// Agrees to the same while the stake is unbonding.
    AllowUnbondingSlashing,
    /// Ends the stake; its bitcoin unlocks after the unbonding time.
    Unbond,
    /// Takes unlocked bitcoin back.
    Withdraw,
}

/// One of a stake's Bitcoin transactions. Amounts are BTC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappBabylonReview {
    pub action: DappBabylonAction,
    pub transaction_id: String,
    /// What it locks, or what the output it spends holds.
    pub amount: String,
    /// What it pays Bitcoin's miners, of `amount` but for a new stake.
    pub fee: String,
    /// What a slashing burns of `amount`; `None` for any other action.
    pub burned: Option<String>,
    /// The wallet's address a withdrawal pays, and what it receives.
    pub pays_address: Option<String>,
    pub receives: Option<String>,
    /// The finality providers staked with, by their keys.
    pub finality_providers: Vec<String>,
    /// How many blocks the bitcoin is locked for; `None` where the
    /// transaction does not say.
    pub staking_blocks: Option<u32>,
    /// How many blocks an unbonding waits.
    pub unbonding_blocks: u32,
}

/// A transaction of Babylon Genesis a page asks its wallet there to sign.
/// The page sends it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappGenesisReview {
    /// The Babylon Genesis wallet that signs, whose password approving it
    /// takes.
    pub wallet_id: String,
    pub wallet_name: String,
    pub address: String,
    /// The most it pays in fees, BABY.
    pub fee: String,
    pub memo: Option<String>,
    pub messages: Vec<DappGenesisMessage>,
}

/// What a Babylon Genesis transaction does. BABY amounts are decimal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Enum)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "kind"
)]
pub enum DappGenesisMessage {
    /// Registers a stake of the Bitcoin wallet's, whose rewards the Genesis
    /// wallet earns: `amount` BTC, sent to Bitcoin only after another
    /// approval.
    RegisterStake {
        transaction_id: String,
        amount: String,
        finality_providers: Vec<String>,
        staking_blocks: u32,
        unbonding_blocks: u32,
    },
    /// Claims what the wallet's Bitcoin stakes have earned.
    ClaimStakeRewards,
    /// Stakes BABY with a validator.
    Delegate { validator: String, amount: String },
    /// Takes BABY back from a validator.
    Undelegate { validator: String, amount: String },
    /// Claims what BABY staked with a validator has earned.
    ClaimDelegationRewards { validator: String },
}

/// A stake Babylon holds for the wallet's key, with the parameters it was
/// registered under and what they make of it.
struct HeldStake {
    delegation: BtcDelegation,
    params: BabylonStakingParams,
    terms: DelegationTerms,
    /// Where its staking transaction locks the bitcoin.
    staked: OutPoint,
}

impl HeldStake {
    /// `delegation`, staked by the transaction `txid`, refused unless it is
    /// `staker`'s.
    async fn read(
        client: &CosmosClient,
        delegation: BtcDelegation,
        staker: [u8; 32],
        txid: Txid,
    ) -> Result<Self, PageError> {
        if delegation.staker_key != staker {
            return Err(page_error("This stake is not this wallet's"));
        }
        let version = delegation.params_version;
        let params = client
            .agreed(
                |one: &BabylonStakingParams, other| one == other,
                |node| async move { node.fetch_babylon_params(version).await },
            )
            .await?;
        let (terms, _) = delegation_terms(&delegation, &params, txid.into())?;
        Ok(Self {
            staked: OutPoint {
                txid,
                vout: delegation.staking_output_index,
            },
            delegation,
            params,
            terms,
        })
    }

    /// Its unbonding transaction, as a spend of the staking output.
    fn unbonding(&self) -> Result<ScriptSpend, PageError> {
        self.terms
            .unbonding(self.staked, self.delegation.total)
            .map_err(invalid)
    }
}

fn page_error(info: &str) -> PageError {
    PageError::Api(INVALID_PARAMS, info.into())
}

fn invalid(error: SendError) -> PageError {
    PageError::Api(INVALID_PARAMS, error.to_string())
}

fn baby(units: u128) -> String {
    crate::amount::decimal::from_units(units, u32::from(Chain::Babylon.native_decimals()))
}

fn named(keys: &[[u8; 32]]) -> Vec<String> {
    keys.iter().map(hex::encode).collect()
}

/// Which of a stake's transactions a `signPsbt` names, by the contracts
/// beside it; `None` for a PSBT that names none.
pub(super) fn asked(request: &PageRequest) -> Result<Option<AskedTransaction>, PageError> {
    match request.param(4) {
        None => Ok(None),
        Some(Value::Array(contracts)) if contracts.is_empty() => Ok(None),
        Some(contracts) => AskedTransaction::read(contracts).map(Some).map_err(invalid),
    }
}

/// The digest that connects the Genesis wallet `id`, at `address`.
fn choice(wallet_id: &str, origin: &str, request: &PageRequest, id: &str, address: &str) -> String {
    digest(wallet_id, origin, request, &(id, address))
}

/// `[{bodyBytes, authInfoBytes, chainId, accountNumber}]`, its bytes hex and
/// its number text.
fn sign_document(request: &PageRequest) -> Result<SignDoc, PageError> {
    let document = request.param(0).unwrap_or(&Value::Null);
    let bytes = |name: &str| {
        document[name]
            .as_str()
            .and_then(|text| hex::decode(text).ok())
    };
    match (
        bytes("bodyBytes"),
        bytes("authInfoBytes"),
        document["chainId"].as_str(),
        document["accountNumber"]
            .as_str()
            .and_then(|number| number.parse().ok()),
    ) {
        (Some(body_bytes), Some(auth_info_bytes), Some(chain_id), Some(account_number)) => {
            Ok(SignDoc {
                body_bytes,
                auth_info_bytes,
                chain_id: chain_id.to_string(),
                account_number,
            })
        }
        _ => Err(page_error(
            "A sign document has a body, signer info, a chain and an account number",
        )),
    }
}

impl WalletService {
    /// The user's Babylon Genesis wallets that sign, with their addresses.
    pub(super) async fn genesis_wallets(&self) -> Vec<(WalletState, String)> {
        self.wallet_state
            .read()
            .await
            .wallets
            .iter()
            .filter(|wallet| wallet.chain_id == Chain::Babylon && !wallet.signing.is_watch_only())
            .filter_map(|wallet| Some((wallet.clone(), wallet.address.clone()?)))
            .collect()
    }

    /// The Babylon Genesis wallet `origin` has beside the Bitcoin wallet
    /// `wallet_id`: none once it no longer signs, or its address is not the
    /// kept key's.
    pub(super) async fn genesis_connection(
        &self,
        wallet_id: &str,
        origin: &str,
    ) -> Result<Option<ConnectedGenesis>, SpectraBridgeError> {
        let db = self.bound_database().await?;
        let id = wallet_id.to_string();
        let Some(row) = tokio::task::spawn_blocking(move || {
            crate::wallet_db::dapp_genesis_for_wallet(&db, &id)
        })
        .await
        .map_err(SpectraBridgeError::failure)??
        .into_iter()
        .find(|row| row.origin == origin) else {
            return Ok(None);
        };
        let Ok(public_key) = PublicKey::from_slice(&row.public_key) else {
            return Ok(None);
        };
        let derived =
            crate::derivation::cosmos::address_from_public_key(Chain::Babylon, &public_key)?;
        Ok(self
            .genesis_wallets()
            .await
            .into_iter()
            .find(|(wallet, address)| wallet.id == row.genesis_wallet_id && *address == derived)
            .map(|(wallet, address)| ConnectedGenesis {
                wallet,
                address,
                public_key,
            }))
    }

    async fn connected_genesis(
        &self,
        wallet_id: &str,
        origin: &str,
    ) -> Result<ConnectedGenesis, PageError> {
        self.genesis_connection(wallet_id, origin)
            .await?
            .ok_or_else(|| page_error("This page is not connected to a Babylon Genesis wallet"))
    }

    /// What connecting a Babylon Genesis wallet asks: which one.
    pub(super) async fn genesis_connect_approval(
        &self,
        wallet_id: &str,
        origin: &str,
        request: &PageRequest,
    ) -> Result<DappApprovalRequest, PageError> {
        let wallets: Vec<DappGenesisWallet> = self
            .genesis_wallets()
            .await
            .into_iter()
            .map(|(wallet, address)| DappGenesisWallet {
                digest: choice(wallet_id, origin, request, &wallet.id, &address),
                wallet_id: wallet.id,
                name: wallet.name,
                address,
            })
            .collect();
        if wallets.is_empty() {
            return Err(page_error(
                "Staking through Babylon needs a Babylon Genesis wallet that signs; add one first",
            ));
        }
        Ok(DappApprovalRequest::ConnectGenesis { wallets })
    }

    /// Connect the Genesis wallet `chosen` names beside `wallet_id`, in place
    /// of any other, and answer with its address and its public key.
    pub(super) async fn connect_genesis(
        &self,
        wallet_id: &str,
        origin: &str,
        request: &PageRequest,
        chosen: &str,
        password: Option<&str>,
    ) -> Result<Value, SpectraBridgeError> {
        let (wallet, address) = self
            .genesis_wallets()
            .await
            .into_iter()
            .find(|(wallet, address)| {
                choice(wallet_id, origin, request, &wallet.id, address) == chosen
            })
            .ok_or_else(|| {
                SpectraBridgeError::invalid(
                    "The request changed since it was reviewed; review it again",
                )
            })?;
        let key = self.genesis_key(&wallet, &address, password).await?;
        let connected = ConnectedGenesis {
            public_key: PublicKey::from_secret_key(&Secp256k1::signing_only(), &key),
            wallet,
            address,
        };
        let db = self.bound_database().await?;
        let (id, page) = (wallet_id.to_string(), origin.to_string());
        let (genesis, public_key) = (
            connected.wallet.id.clone(),
            connected.public_key.serialize(),
        );
        tokio::task::spawn_blocking(move || {
            crate::wallet_db::dapp_genesis_save(&db, &id, &page, &genesis, &public_key)
        })
        .await
        .map_err(SpectraBridgeError::failure)??;
        Ok(connected.account())
    }

    async fn genesis_key(
        &self,
        wallet: &WalletState,
        address: &str,
        password: Option<&str>,
    ) -> Result<SecretKey, SpectraBridgeError> {
        let identity = self
            .resolve_send_identity(Chain::Babylon, &wallet.id, password)
            .await?;
        if identity.from_address != address {
            return Err(SpectraBridgeError::failure(
                "Signer changed; build and review again",
            ));
        }
        SecretKey::from_slice(&identity.private_key()?).map_err(SpectraBridgeError::invalid)
    }

    /// The x-only key of the wallet's own address, refused unless that
    /// address stakes.
    async fn babylon_dapp_staker(&self, context: &DappContext) -> Result<[u8; 32], PageError> {
        let script = crate::send::account_utxo::source_script(context.chain, &context.address)
            .map_err(invalid)?;
        if context.chain != Chain::Bitcoin || !crate::staking::babylon::stakes_from(&script) {
            return Err(page_error(
                "Only a native SegWit or Taproot Bitcoin wallet stakes through Babylon",
            ));
        }
        Ok(self
            .bitcoin_dapp_public_key(context)
            .await?
            .x_only_public_key()
            .0
            .serialize())
    }

    /// The stake the transaction `spent` belongs to, as two of Babylon's
    /// servers hold it, found through the coins it came from.
    async fn babylon_dapp_delegation(
        &self,
        client: &CosmosClient,
        staker: [u8; 32],
        spent: Txid,
    ) -> Result<HeldStake, PageError> {
        let utxos = self
            .utxo_client(Chain::Bitcoin, &[EndpointCapability::Utxo])
            .await?;
        let mut txid = spent;
        for _ in 0..LONGEST_PATH {
            if let Some(delegation) = client
                .fetch_agreed_btc_delegation(&txid.to_string())
                .await?
            {
                return HeldStake::read(client, delegation, staker, txid).await;
            }
            let held = utxos.fetch_verified_transaction(txid.into()).await?;
            let [input] = held.input.as_slice() else {
                break;
            };
            txid = input.previous_output.txid;
        }
        Err(page_error("Babylon holds no such stake"))
    }

    /// `[psbt, inputs, finalize, broadcast, contracts]`: a transaction of a
    /// stake the wallet signs by a script, made again from Babylon's rules
    /// and refused unless the PSBT is it.
    pub(super) async fn babylon_dapp_spend(
        &self,
        context: &DappContext,
        request: &PageRequest,
        asked: AskedTransaction,
    ) -> Result<PsbtPlan, PageError> {
        if flag(request, 3, "Broadcast")? {
            return Err(page_error(
                "Babylon's dapp broadcasts a stake's transactions",
            ));
        }
        if request
            .param(1)
            .is_some_and(|indices| *indices != json!([0]))
        {
            return Err(page_error("The transaction has one input to sign"));
        }
        let psbt = bitcoin_dapp::decode(request.text(0, "A PSBT")?).map_err(invalid)?;
        let staker = self.babylon_dapp_staker(context).await?;
        let (spent, value) = rules::spent_output(&psbt).map_err(invalid)?;
        let client = self
            .agreeing_babylon_client(&[EndpointCapability::Staking])
            .await?;
        let (action, spend, params, finality_providers, staking_blocks) = match asked {
            AskedTransaction::Slashing {
                finality_providers,
                staking_time,
            } => {
                let params = self.current_babylon_params(&client).await?;
                let spend = rules::staking_slashing(
                    &params,
                    staker,
                    finality_providers.clone(),
                    staking_time,
                    (spent, value),
                )
                .map_err(invalid)?;
                (
                    DappBabylonAction::AllowSlashing,
                    spend,
                    params,
                    finality_providers,
                    Some(staking_time),
                )
            }
            AskedTransaction::UnbondingSlashing { finality_providers } => {
                let params = self.current_babylon_params(&client).await?;
                let spend = rules::unbonding_slashing(
                    &params,
                    staker,
                    finality_providers.clone(),
                    (spent, value),
                )
                .map_err(invalid)?;
                (
                    DappBabylonAction::AllowUnbondingSlashing,
                    spend,
                    params,
                    finality_providers,
                    None,
                )
            }
            AskedTransaction::Unbonding => {
                let held = self
                    .babylon_dapp_delegation(&client, staker, spent.txid)
                    .await?;
                if held.delegation.status != DelegationStatus::Active {
                    return Err(page_error("Only an active stake unbonds"));
                }
                (
                    DappBabylonAction::Unbond,
                    held.unbonding()?,
                    held.params,
                    held.delegation.finality_providers,
                    Some(held.delegation.staking_time),
                )
            }
            AskedTransaction::Withdrawal => {
                let held = self
                    .babylon_dapp_delegation(&client, staker, spent.txid)
                    .await?;
                let spend = withdrawal(context, &psbt, &held, spent)?;
                let (_, unlocked, _) = self
                    .babylon_withdrawable(
                        context.chain,
                        &held.terms,
                        &held.delegation,
                        held.staked.txid,
                    )
                    .await?;
                if unlocked != spent {
                    return Err(page_error("This stake has nothing to withdraw"));
                }
                (
                    DappBabylonAction::Withdraw,
                    spend,
                    held.params,
                    held.delegation.finality_providers,
                    Some(held.delegation.staking_time),
                )
            }
            AskedTransaction::Stake => {
                return Err(page_error(
                    "A staking transaction spends the wallet's coins",
                ));
            }
        };
        rules::check_psbt(&psbt, &spend).map_err(invalid)?;
        let outputs = &spend.transaction.output;
        let paid: u64 = outputs.iter().map(|output| output.value.to_sat()).sum();
        let sats = |amount: u64| btc(u128::from(amount));
        let withdraws = action == DappBabylonAction::Withdraw;
        let slashes = matches!(
            action,
            DappBabylonAction::AllowSlashing | DappBabylonAction::AllowUnbondingSlashing
        );
        let review = DappBabylonReview {
            action,
            transaction_id: spend.transaction.compute_txid().to_string(),
            amount: sats(value),
            fee: sats(value.saturating_sub(paid)),
            burned: slashes.then(|| sats(outputs[0].value.to_sat())),
            pays_address: withdraws.then(|| context.address.clone()),
            receives: withdraws.then(|| sats(paid)),
            finality_providers: named(&finality_providers),
            staking_blocks,
            unbonding_blocks: params.unbonding_time,
        };
        Ok(PsbtPlan {
            psbt,
            prevouts: Vec::new(),
            inputs: Vec::new(),
            sources: vec![context.address.clone()],
            finalize: flag(request, 2, "Finalize")?,
            broadcast: false,
            approval: DappApprovalRequest::SignBabylon { review },
            script: Some(spend),
        })
    }

    /// The approval of `plan`, a PSBT of the wallet's own coins the page
    /// names a staking transaction: refused unless it is the very one
    /// Babylon holds for the page's two wallets, which the covenant
    /// committee has signed the unbonding of.
    pub(super) async fn babylon_dapp_stake(
        &self,
        wallet_id: &str,
        origin: &str,
        context: &DappContext,
        plan: &PsbtPlan,
    ) -> Result<DappApprovalRequest, PageError> {
        let DappApprovalRequest::SignPsbt { review } = &plan.approval else {
            return Err(page_error("A staking transaction spends plain coins alone"));
        };
        // The one output that is not the wallet's is the stake.
        if review.unsigned_inputs > 0 || review.outputs.len() != 1 || review.anyone_can_pay {
            return Err(page_error(
                "A staking transaction spends this wallet's coins alone and pays the stake alone",
            ));
        }
        let staker = self.babylon_dapp_staker(context).await?;
        let genesis = self.connected_genesis(wallet_id, origin).await?;
        let client = self
            .agreeing_babylon_client(&[EndpointCapability::Staking])
            .await?;
        let txid = plan.psbt.unsigned_tx.compute_txid();
        let held = client
            .fetch_agreed_btc_delegation(&txid.to_string())
            .await?
            .ok_or_else(|| page_error("Babylon holds no such stake"))?;
        let held = HeldStake::read(&client, held, staker, txid).await?;
        if held.delegation.staker_address != genesis.address {
            return Err(page_error(
                "Babylon holds this stake for another Babylon Genesis wallet than the connected one",
            ));
        }
        let signed = crate::staking::babylon::covenant_quorum(
            &held.params,
            &held.delegation.unbonding_signatures,
            held.unbonding()?.sighash().map_err(invalid)?,
        );
        if held.delegation.status != DelegationStatus::Verified || signed.is_none() {
            return Err(page_error(
                "Babylon's covenant committee has not signed this stake, or it is already on Bitcoin",
            ));
        }
        Ok(DappApprovalRequest::SignBabylon {
            review: DappBabylonReview {
                action: DappBabylonAction::Stake,
                transaction_id: txid.to_string(),
                amount: btc(u128::from(held.delegation.total)),
                fee: review.fee.clone(),
                burned: None,
                pays_address: None,
                receives: None,
                finality_providers: named(&held.delegation.finality_providers),
                staking_blocks: Some(held.delegation.staking_time),
                unbonding_blocks: held.params.unbonding_time,
            },
        })
    }

    /// The Babylon Genesis address a message asked of the Bitcoin wallet
    /// proves its key for: the connected one, or refused. `None` for a
    /// message that proves none.
    pub(super) async fn proven_genesis_address(
        &self,
        wallet_id: &str,
        origin: &str,
        message: &str,
    ) -> Result<Option<String>, PageError> {
        let Some(proven) = rules::proven_address(message) else {
            return Ok(None);
        };
        let ConnectedGenesis { address, .. } = self.connected_genesis(wallet_id, origin).await?;
        if proven != address {
            return Err(page_error(
                "This message binds the wallet's key to another Babylon Genesis address than the connected wallet's",
            ));
        }
        Ok(Some(address))
    }

    /// `[document, address]`: a transaction of the connected Genesis wallet,
    /// read, with the wallet that signs it and what the user approves.
    pub(super) async fn genesis_dapp_document(
        &self,
        wallet_id: &str,
        origin: &str,
        context: &DappContext,
        request: &PageRequest,
    ) -> Result<(DappDocument, WalletState, DappGenesisReview), PageError> {
        let ConnectedGenesis {
            wallet, address, ..
        } = self.connected_genesis(wallet_id, origin).await?;
        if request.text(1, "An address")? != address {
            return Err(page_error("The address is not the connected wallet's"));
        }
        let document = DappDocument::read(sign_document(request)?, &address).map_err(invalid)?;
        let mut messages = Vec::with_capacity(document.messages.len());
        for message in &document.messages {
            messages.push(match message {
                GenesisMessage::RegisterStake(message) => {
                    self.dapp_registration(context, &address, message).await?
                }
                GenesisMessage::ClaimStakeRewards => DappGenesisMessage::ClaimStakeRewards,
                GenesisMessage::Delegate { validator, amount } => DappGenesisMessage::Delegate {
                    validator: validator.clone(),
                    amount: baby(*amount),
                },
                GenesisMessage::Undelegate { validator, amount } => {
                    DappGenesisMessage::Undelegate {
                        validator: validator.clone(),
                        amount: baby(*amount),
                    }
                }
                GenesisMessage::ClaimDelegationRewards { validator } => {
                    DappGenesisMessage::ClaimDelegationRewards {
                        validator: validator.clone(),
                    }
                }
            });
        }
        let review = DappGenesisReview {
            wallet_id: wallet.id.clone(),
            wallet_name: wallet.name.clone(),
            address,
            fee: baby(document.fee),
            memo: Some(document.memo.clone()).filter(|memo| !memo.is_empty()),
            messages,
        };
        Ok((document, wallet, review))
    }

    /// A registration, held to the parameters in force and to finality
    /// providers that are active.
    async fn dapp_registration(
        &self,
        context: &DappContext,
        address: &str,
        message: &[u8],
    ) -> Result<DappGenesisMessage, PageError> {
        let key = self.babylon_dapp_staker(context).await?;
        let client = self
            .agreeing_babylon_client(&[EndpointCapability::Staking])
            .await?;
        let params = self.current_babylon_params(&client).await?;
        let stake = rules::check_registration(
            message,
            &params,
            &Registrant {
                bitcoin_address: &context.address,
                key,
                address,
            },
        )
        .map_err(invalid)?;
        for provider in &stake.finality_providers {
            self.check_finality_provider(&client, provider).await?;
        }
        Ok(DappGenesisMessage::RegisterStake {
            transaction_id: stake.staking.compute_txid().to_string(),
            amount: btc(u128::from(stake.amount)),
            finality_providers: named(&stake.finality_providers),
            staking_blocks: stake.staking_time,
            unbonding_blocks: params.unbonding_time,
        })
    }

    /// The connected Genesis wallet's signature over an approved document,
    /// as CosmJS's `signDirect` gives it.
    pub(super) async fn sign_genesis_document(
        &self,
        document: &DappDocument,
        wallet: &WalletState,
        address: &str,
        password: Option<&str>,
    ) -> Result<Value, SpectraBridgeError> {
        use base64::Engine as _;
        let key = self.genesis_key(wallet, address, password).await?;
        let signature = document.sign(&key)?;
        let public = PublicKey::from_secret_key(&Secp256k1::signing_only(), &key).serialize();
        let text = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        Ok(json!({
            "pub_key": {"type": "tendermint/PubKeySecp256k1", "value": text(&public)},
            "signature": text(&signature),
        }))
    }
}

/// The withdrawal `psbt` makes of `spent`, an output of `held`, to the
/// wallet's own address.
fn withdrawal(
    context: &DappContext,
    psbt: &bitcoin::psbt::Psbt,
    held: &HeldStake,
    spent: OutPoint,
) -> Result<ScriptSpend, PageError> {
    let (path, value) =
        rules::withdrawn_output(&held.terms, held.staked, held.delegation.total, spent)
            .map_err(invalid)?
            .ok_or_else(|| page_error("This stake has nothing to withdraw"))?;
    let own = crate::send::account_utxo::source_script(context.chain, &context.address)
        .map_err(invalid)?;
    let [paid] = psbt.unsigned_tx.output.as_slice() else {
        return Err(page_error(
            "A withdrawal pays the wallet's own address alone",
        ));
    };
    if paid.script_pubkey.as_bytes() != own {
        return Err(page_error(
            "A withdrawal pays the wallet's own address alone",
        ));
    }
    let fee = value
        .checked_sub(paid.value.to_sat())
        .ok_or_else(|| page_error("The PSBT pays more than its inputs spend"))?;
    held.terms
        .withdrawal(path, spent, value, paid.script_pubkey.clone(), fee)
        .map_err(invalid)
}
