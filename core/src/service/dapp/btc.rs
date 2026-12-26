//! A Bitcoin wallet connected to dapps, through the providers Bitcoin dapps
//! call: Sats Connect's `request` and Babylon's `window.btcwallet`, both of
//! which `dapp_bitcoin_provider.js` turns
//! into the calls here.
//!
//! A connected page sees one account: the wallet's own address and its
//! public key. It may ask the wallet to sign a message from one of its
//! addresses, or a PSBT. A PSBT is judged by the outputs its inputs spend
//! as the network gives them; the wallet signs only inputs paying its own
//! addresses, and only a coin the Ordinals indexer lists as plain, so a
//! dapp's transaction never hands away an inscription or a rune the review
//! does not show. A coin that carries one is signed for only to list it for
//! sale, as [`super::listing`] reviews it. A script path is signed only for
//! a Babylon stake's own transactions, as [`super::babylon`] reviews them.

use super::*;
use crate::send::bitcoin_dapp::{self, SignatureHash, WalletInput};
use crate::send::message::MessageScheme;
use crate::staking::babylon::dapp::AskedTransaction;
use bitcoin::psbt::Psbt;
use bitcoin::{Transaction, TxOut, Txid};
use std::collections::BTreeSet;

/// Sats Connect's JSON-RPC codes.
const METHOD_NOT_FOUND: i64 = -32601;
pub(super) const INVALID_PARAMS: i64 = -32602;
const INTERNAL: i64 = -32603;
const USER_REJECTION: i64 = -32000;
const ACCESS_DENIED: i64 = -32002;

/// `error` with JSON-RPC's code for CIP-30's, which the requests both
/// kinds of page share give.
pub(super) fn rpc_error(error: PageError) -> PageError {
    match error {
        PageError::Api(code, info) => PageError::Api(
            match code {
                INVALID_REQUEST => INVALID_PARAMS,
                INTERNAL_ERROR => INTERNAL,
                REFUSED => ACCESS_DENIED,
                code => code,
            },
            info,
        ),
        other => other,
    }
}

/// A dapp's PSBT as it touches the wallet. Amounts are BTC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappPsbtReview {
    /// The id of the transaction it builds.
    pub transaction_id: String,
    /// The wallet's coin after it less before: negative where it pays.
    pub coin_change: String,
    /// What its inputs spend less what its outputs pay.
    pub fee: String,
    /// Its outputs to scripts that are not the wallet's.
    pub outputs: Vec<DappPaymentReview>,
    /// How many of its inputs the wallet signs, and how many it does not:
    /// another wallet's, or its own the page did not ask it to sign.
    pub signed_inputs: u32,
    pub unsigned_inputs: u32,
    /// Whether a signature lets others add inputs (ALL|ANYONECANPAY).
    pub anyone_can_pay: bool,
    /// Whether the signed inputs are finalized, and the transaction
    /// broadcast once signed.
    pub finalizes: bool,
    pub broadcasts: bool,
}

/// An output to a script that is not the wallet's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappPaymentReview {
    /// The address it pays; `None` for a script no address names.
    pub address: Option<String>,
    pub amount: String,
    /// An `OP_RETURN` output's data, hex.
    pub data: Option<String>,
    /// Whether that data is a runestone, which moves runes.
    pub runestone: bool,
}

/// A message a page asks the wallet to sign.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct DappMessageReview {
    pub address: String,
    pub message: String,
    pub scheme: MessageScheme,
    /// The Babylon Genesis address, the connected wallet's, the message
    /// proves the wallet's Bitcoin key for; `None` for any other message.
    pub genesis_address: Option<String>,
}

/// A PSBT, reviewed and ready to sign.
pub(super) struct PsbtPlan {
    pub(super) psbt: Psbt,
    /// The output each input spends; a listing reads its own alone.
    pub(super) prevouts: Vec<Option<TxOut>>,
    pub(super) inputs: Vec<WalletInput>,
    /// The address each signed input's output pays, or whose key signs a
    /// script.
    pub(super) sources: Vec<String>,
    pub(super) finalize: bool,
    pub(super) broadcast: bool,
    pub(super) approval: DappApprovalRequest,
    /// The spend of a Babylon stake's script it is, signed in place of
    /// `inputs`.
    pub(super) script: Option<crate::staking::babylon::tx::ScriptSpend>,
}

/// An amount of satoshis in BTC.
pub(super) fn btc(sats: u128) -> String {
    crate::amount::decimal::from_units(sats, 8)
}

pub(super) fn flag(request: &PageRequest, index: usize, what: &str) -> Result<bool, PageError> {
    match request.param(index) {
        None => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| PageError::Api(INVALID_PARAMS, format!("{what} is true or false"))),
    }
}

/// The network as dapps name it.
pub(super) fn network_name(chain: Chain) -> &'static str {
    match chain {
        Chain::BitcoinTestnet => "testnet",
        Chain::BitcoinTestnet4 => "testnet4",
        Chain::BitcoinSignet => "signet",
        _ => "mainnet",
    }
}

/// The script kind a dapp names an address by.
fn address_type(script: &[u8]) -> &'static str {
    let script = bitcoin::Script::from_bytes(script);
    if script.is_p2pkh() {
        "p2pkh"
    } else if script.is_p2sh() {
        "p2sh"
    } else if script.is_p2tr() {
        "p2tr"
    } else {
        "p2wpkh"
    }
}

/// Read into `prevouts` the output each input of `psbt` at `indices`
/// spends, from the transaction it is in.
async fn read_prevouts(
    client: &crate::api::utxo::UtxoClient,
    psbt: &Psbt,
    indices: &[usize],
    prevouts: &mut [Option<TxOut>],
) -> Result<(), PageError> {
    let mut previous: BTreeMap<Txid, Transaction> = BTreeMap::new();
    for index in indices {
        let (Some(txin), Some(prevout)) =
            (psbt.unsigned_tx.input.get(*index), prevouts.get_mut(*index))
        else {
            continue;
        };
        if prevout.is_some() {
            continue;
        }
        let outpoint = txin.previous_output;
        if let std::collections::btree_map::Entry::Vacant(entry) = previous.entry(outpoint.txid) {
            entry.insert(
                client
                    .fetch_verified_transaction(outpoint.txid.into())
                    .await?,
            );
        }
        let output = previous[&outpoint.txid]
            .output
            .get(outpoint.vout as usize)
            .ok_or_else(|| PageError::Api(INVALID_PARAMS, "An input spends no output".into()))?;
        *prevout = Some(output.clone());
    }
    Ok(())
}

impl WalletService {
    /// Everything a Bitcoin page reads or asks; an approval for what
    /// needs one.
    pub(super) async fn bitcoin_dapp_answer(
        &self,
        wallet_id: &str,
        origin: &str,
        context: &DappContext,
        request: &PageRequest,
    ) -> Result<Result<Value, DappApproval>, PageError> {
        let connected = self.dapp_connected(wallet_id, origin).await?;
        let method = request.method.as_str();
        match method {
            "isConnected" => return Ok(Ok(Value::Bool(connected))),
            "getNetwork" => return Ok(Ok(json!(network_name(context.chain)))),
            "connect" if connected => return Ok(Ok(self.bitcoin_dapp_accounts(context).await?)),
            "connect" => {
                return Ok(Err(self.dapp_approval(
                    wallet_id,
                    origin,
                    request,
                    DappApprovalRequest::Connect,
                )));
            }
            "connectGenesis" => {
                if let Some(genesis) = self.genesis_connection(wallet_id, origin).await? {
                    return Ok(Ok(genesis.account()));
                }
                let approval = self
                    .genesis_connect_approval(wallet_id, origin, request)
                    .await?;
                return Ok(Err(self.dapp_approval(wallet_id, origin, request, approval)));
            }
            _ if !connected => {
                return Err(PageError::Api(
                    ACCESS_DENIED,
                    "This page is not connected to the wallet".into(),
                ));
            }
            _ => {}
        }
        Ok(Ok(match method {
            "getAccounts" => self.bitcoin_dapp_accounts(context).await?,
            "getBalance" => {
                let balance = self
                    .utxo_client(context.chain, &[EndpointCapability::Balance])
                    .await?
                    .fetch_balance(&context.address)
                    .await?;
                let total =
                    i128::from(balance.confirmed_sats) + i128::from(balance.unconfirmed_sats);
                json!({
                    "confirmed": balance.confirmed_sats.to_string(),
                    "unconfirmed": balance.unconfirmed_sats.to_string(),
                    "total": total.to_string(),
                })
            }
            "getInscriptions" => {
                let listed = self
                    .ordinals_client(context.chain)
                    .await?
                    .fetch_inscribed_outputs(&context.address)
                    .await?;
                if !listed.complete {
                    return Err(PageError::Api(
                        INTERNAL,
                        "The Ordinals indexer lists more inscribed coins than it pages".into(),
                    ));
                }
                Value::Array(
                    listed
                        .items
                        .iter()
                        .flat_map(|output| {
                            output.inscriptions.iter().map(|inscription| {
                                json!({
                                    "inscriptionId": inscription.id,
                                    "inscriptionNumber": inscription.number,
                                    "contentType": inscription.content_type,
                                    "offset": inscription.offset,
                                    "txid": output.txid.to_string(),
                                    "vout": output.vout,
                                    "value": output.value,
                                })
                            })
                        })
                        .collect(),
                )
            }
            "disconnect" => {
                self.disconnect_dapp(wallet_id.to_string(), origin.to_string())
                    .await?;
                Value::Null
            }
            "signMessage" => {
                let review = self
                    .bitcoin_dapp_message(wallet_id, origin, context, request)
                    .await?;
                return Ok(Err(self.dapp_approval(
                    wallet_id,
                    origin,
                    request,
                    DappApprovalRequest::SignMessage { review },
                )));
            }
            "signPsbt" => {
                let plan = self
                    .planned_psbt(wallet_id, origin, context, request)
                    .await?;
                return Ok(Err(self.dapp_approval(
                    wallet_id,
                    origin,
                    request,
                    plan.approval,
                )));
            }
            "signGenesis" => {
                let (_, _, review) = self
                    .genesis_dapp_document(wallet_id, origin, context, request)
                    .await?;
                return Ok(Err(self.dapp_approval(
                    wallet_id,
                    origin,
                    request,
                    DappApprovalRequest::SignGenesis { review },
                )));
            }
            _ => {
                return Err(PageError::Api(
                    METHOD_NOT_FOUND,
                    format!("Spectra does not offer {method}"),
                ));
            }
        }))
    }

    /// The approved request's answer: the connection made, the message
    /// signed, or the PSBT signed and, where asked, broadcast. Reviewed
    /// again first.
    pub(super) async fn approve_bitcoin_dapp_request(
        &self,
        wallet_id: &str,
        origin: &str,
        context: &DappContext,
        request: &PageRequest,
        digest: &str,
        password: Option<&str>,
    ) -> Result<Value, SpectraBridgeError> {
        let changed = || {
            SpectraBridgeError::invalid(
                "The request changed since it was reviewed; review it again",
            )
        };
        let approved = |approval: DappApprovalRequest| {
            self.dapp_approval(wallet_id, origin, request, approval)
                .digest
                == digest
        };
        match request.method.as_str() {
            "connect" => {
                if !approved(DappApprovalRequest::Connect) {
                    return Err(changed());
                }
                self.save_dapp_connection(wallet_id, origin).await?;
                self.bitcoin_dapp_accounts(context)
                    .await
                    .map_err(PageError::refusal)
            }
            "connectGenesis" => {
                self.connect_genesis(wallet_id, origin, request, digest, password)
                    .await
            }
            "signGenesis" => {
                let (document, wallet, review) = self
                    .genesis_dapp_document(wallet_id, origin, context, request)
                    .await
                    .map_err(PageError::refusal)?;
                let address = review.address.clone();
                if !approved(DappApprovalRequest::SignGenesis { review }) {
                    return Err(changed());
                }
                self.sign_genesis_document(&document, &wallet, &address, password)
                    .await
            }
            "signMessage" => {
                let review = self
                    .bitcoin_dapp_message(wallet_id, origin, context, request)
                    .await
                    .map_err(PageError::refusal)?;
                if !approved(DappApprovalRequest::SignMessage {
                    review: review.clone(),
                }) {
                    return Err(changed());
                }
                let key = self
                    .bitcoin_dapp_keys(
                        context,
                        wallet_id,
                        password,
                        std::slice::from_ref(&review.address),
                    )
                    .await?
                    .remove(0);
                let (scheme, signature) = crate::send::message::sign_message(
                    context.chain,
                    &review.address,
                    &key,
                    &review.message,
                )?;
                Ok(json!({
                    "signature": signature,
                    "messageHash": hex::encode(crate::send::message::bitcoin_message_hash(
                        context.chain,
                        scheme,
                        &review.message,
                    )),
                    "address": review.address,
                    "protocol": match scheme {
                        MessageScheme::SignedMessage => "ECDSA",
                        _ => "BIP322",
                    },
                }))
            }
            "signPsbt" => {
                let mut plan = self
                    .planned_psbt(wallet_id, origin, context, request)
                    .await
                    .map_err(PageError::refusal)?;
                if !approved(plan.approval.clone()) {
                    return Err(changed());
                }
                let keys = self
                    .bitcoin_dapp_keys(context, wallet_id, password, &plan.sources)
                    .await?;
                let keys = keys
                    .iter()
                    .map(|key| hex::decode(key.as_str()).map(zeroize::Zeroizing::new))
                    .collect::<Result<Vec<_>, _>>()?;
                if let Some(spend) = &plan.script {
                    let secret = bitcoin::secp256k1::SecretKey::from_slice(&keys[0])
                        .map_err(SpectraBridgeError::invalid)?;
                    crate::staking::babylon::dapp::sign_psbt(
                        &mut plan.psbt,
                        spend,
                        &secret,
                        plan.finalize,
                    )?;
                } else {
                    bitcoin_dapp::sign(
                        &mut plan.psbt,
                        &plan.prevouts,
                        &plan.inputs,
                        &keys.iter().map(|key| key.as_slice()).collect::<Vec<_>>(),
                        plan.finalize,
                    )?;
                }
                let txid = if plan.broadcast {
                    let tx = bitcoin_dapp::extract(&plan.psbt)?;
                    Some(
                        self.utxo_client(context.chain, &[EndpointCapability::Broadcast])
                            .await?
                            .broadcast(&hex::encode(bitcoin::consensus::serialize(&tx)))
                            .await?,
                    )
                } else {
                    None
                };
                Ok(json!({
                    "psbt": crate::send::psbt::encode(&plan.psbt),
                    "hex": hex::encode(plan.psbt.serialize()),
                    "txid": txid,
                }))
            }
            _ => Err(SpectraBridgeError::invalid(
                "Nothing in this request needs approval",
            )),
        }
    }

    /// The review of a `signPsbt`: of a Babylon stake's transaction where the
    /// contracts beside the PSBT name one, else of a PSBT like any other.
    async fn planned_psbt(
        &self,
        wallet_id: &str,
        origin: &str,
        context: &DappContext,
        request: &PageRequest,
    ) -> Result<PsbtPlan, PageError> {
        match super::babylon::asked(request)? {
            None => self.bitcoin_dapp_psbt(wallet_id, context, request).await,
            Some(AskedTransaction::Stake) => {
                let mut plan = self.bitcoin_dapp_psbt(wallet_id, context, request).await?;
                plan.approval = self
                    .babylon_dapp_stake(wallet_id, origin, context, &plan)
                    .await?;
                Ok(plan)
            }
            Some(asked) => self.babylon_dapp_spend(context, request, asked).await,
        }
    }

    /// The public key of the wallet's own address.
    pub(super) async fn bitcoin_dapp_public_key(
        &self,
        context: &DappContext,
    ) -> Result<bitcoin::secp256k1::PublicKey, PageError> {
        self.utxo_derivation_context(&context.wallet.id, context.chain)
            .await?
            .map(|derivation| derivation.root_public_key())
            .transpose()?
            .flatten()
            .ok_or_else(|| {
                PageError::Api(
                    INTERNAL,
                    "The wallet's address has no public key it can share".into(),
                )
            })
    }

    /// The one account a page sees: the wallet's address and its key.
    async fn bitcoin_dapp_accounts(&self, context: &DappContext) -> Result<Value, PageError> {
        let public_key = self.bitcoin_dapp_public_key(context).await?;
        let script = crate::send::account_utxo::source_script(context.chain, &context.address)
            .map_err(|error| PageError::Api(INTERNAL, error.to_string()))?;
        Ok(json!([{
            "address": context.address,
            "publicKey": hex::encode(public_key.serialize()),
            "addressType": address_type(&script),
            "network": network_name(context.chain),
        }]))
    }

    /// `[address, message, protocol]`: the message, from one of the
    /// wallet's addresses, in the scheme the address signs, which a named
    /// protocol must be.
    async fn bitcoin_dapp_message(
        &self,
        wallet_id: &str,
        origin: &str,
        context: &DappContext,
        request: &PageRequest,
    ) -> Result<DappMessageReview, PageError> {
        let address = request.text(0, "An address")?.trim().to_string();
        let message = request.text(1, "A message")?.to_string();
        if !self
            .account_utxo_send_sources(wallet_id, context.chain)
            .await?
            .iter()
            .any(|source| source.address == address)
        {
            return Err(PageError::Api(
                INVALID_PARAMS,
                "The address is not this wallet's".into(),
            ));
        }
        let scheme =
            crate::send::message::scheme_for(context.chain, &address).ok_or_else(|| {
                PageError::Api(INVALID_PARAMS, "This address signs no messages".into())
            })?;
        let asked = match request.param(2).and_then(Value::as_str) {
            None => None,
            Some(protocol) if protocol.eq_ignore_ascii_case("ecdsa") => {
                Some(MessageScheme::SignedMessage)
            }
            Some(protocol) if protocol.to_ascii_lowercase().starts_with("bip322") => {
                Some(MessageScheme::Bip322)
            }
            Some(_) => {
                return Err(PageError::Api(
                    INVALID_PARAMS,
                    "A message is signed with ECDSA or BIP-322".into(),
                ));
            }
        };
        if asked.is_some_and(|asked| asked != scheme) {
            return Err(PageError::Api(
                INVALID_PARAMS,
                match scheme {
                    MessageScheme::SignedMessage => "This address signs messages with ECDSA alone",
                    _ => "This address signs messages with BIP-322 alone",
                }
                .into(),
            ));
        }
        Ok(DappMessageReview {
            genesis_address: self
                .proven_genesis_address(wallet_id, origin, &message)
                .await?,
            address,
            message,
            scheme,
        })
    }

    /// `[psbt, inputs, finalize, broadcast]`: the PSBT (hex or base64), the
    /// indices of the inputs to sign or null for every one of the wallet's,
    /// whether to finalize them and whether to broadcast the transaction.
    async fn bitcoin_dapp_psbt(
        &self,
        wallet_id: &str,
        context: &DappContext,
        request: &PageRequest,
    ) -> Result<PsbtPlan, PageError> {
        let chain = context.chain;
        let invalid = |error: crate::send::error::SendError| {
            PageError::Api(INVALID_PARAMS, error.to_string())
        };
        let psbt = bitcoin_dapp::decode(request.text(0, "A PSBT")?).map_err(invalid)?;
        let requested = match request.param(1) {
            None => None,
            Some(Value::Array(indices)) => Some(
                indices
                    .iter()
                    .map(|index| index.as_u64().and_then(|index| usize::try_from(index).ok()))
                    .collect::<Option<Vec<usize>>>()
                    .ok_or_else(|| {
                        PageError::Api(INVALID_PARAMS, "An input is named by its index".into())
                    })?,
            ),
            Some(_) => {
                return Err(PageError::Api(
                    INVALID_PARAMS,
                    "The inputs to sign are a list of indices".into(),
                ));
            }
        };
        let broadcast = flag(request, 3, "Broadcast")?;
        let finalize = flag(request, 2, "Finalize")? || broadcast;
        let client = self.utxo_client(chain, &[EndpointCapability::Utxo]).await?;
        let sources = self.account_utxo_send_sources(wallet_id, chain).await?;
        let owner = |script: &[u8]| {
            sources
                .iter()
                .find(|source| source.script_pubkey == script)
                .map(|source| source.address.clone())
        };
        let owned = |prevout: &Option<TxOut>| {
            prevout
                .as_ref()
                .is_some_and(|prevout| owner(prevout.script_pubkey.as_bytes()).is_some())
        };
        // A listing is read by the inputs it signs alone: the others may be
        // stand-ins for its buyer's, which exist nowhere. Asked for by no
        // index, an input is one the wallet lists where the coin is its own;
        // a buyer's PSBT holds its seller's.
        let count = psbt.unsigned_tx.input.len();
        let mut prevouts = vec![None; count];
        let listed: Vec<usize> = bitcoin_dapp::listing_inputs(&psbt)
            .into_iter()
            .filter(|index| requested.as_ref().is_none_or(|asked| asked.contains(index)))
            .collect();
        read_prevouts(&client, &psbt, &listed, &mut prevouts).await?;
        let rest: Vec<usize> = match &requested {
            Some(asked) if !listed.is_empty() => asked.clone(),
            None if prevouts.iter().any(owned) => Vec::new(),
            _ => (0..count).collect(),
        };
        read_prevouts(&client, &psbt, &rest, &mut prevouts).await?;
        let inputs = bitcoin_dapp::wallet_inputs(
            &psbt,
            &prevouts,
            |script| owner(script).is_some(),
            requested.as_deref(),
        )
        .map_err(invalid)?;
        let listing = inputs
            .iter()
            .any(|input| input.hash_type == SignatureHash::SingleAnyoneCanPay);
        if listing && broadcast {
            return Err(PageError::Api(
                INVALID_PARAMS,
                "A listing is completed and broadcast by its buyer, not by the wallet".into(),
            ));
        }
        if broadcast
            && psbt.inputs.iter().enumerate().any(|(index, input)| {
                input.final_script_sig.is_none()
                    && input.final_script_witness.is_none()
                    && !inputs.iter().any(|signed| signed.index == index)
            })
        {
            return Err(PageError::Api(
                INVALID_PARAMS,
                "The PSBT has inputs the wallet does not sign, so it is not broadcast".into(),
            ));
        }
        let prevout_script = |index: usize| {
            prevouts[index]
                .as_ref()
                .map(|prevout| prevout.script_pubkey.as_bytes())
                .unwrap_or_default()
        };
        let signed_sources: Vec<String> = inputs
            .iter()
            .map(|input| owner(prevout_script(input.index)).unwrap_or_default())
            .collect();
        if listing {
            let review = self
                .bitcoin_dapp_listing(chain, &psbt, &prevouts, &inputs, finalize, owner)
                .await?;
            return Ok(PsbtPlan {
                psbt,
                prevouts,
                inputs,
                sources: signed_sources,
                finalize,
                broadcast,
                approval: DappApprovalRequest::SignListing { review },
                script: None,
            });
        }
        // A signed coin of the wallet's carries nothing but bitcoin.
        let ordinals = self.ordinals_client(chain).await?;
        // Read before the lists, which are then at least as new.
        let indexed = ordinals.fetch_indexed_height().await?;
        let mut plain: BTreeMap<String, BTreeSet<(Txid, u32)>> = BTreeMap::new();
        for (input, address) in inputs.iter().zip(&signed_sources) {
            if !plain.contains_key(address) {
                let listed = ordinals
                    .fetch_indexed_plain_outpoints(address, indexed)
                    .await?;
                plain.insert(
                    address.clone(),
                    listed
                        .items
                        .into_iter()
                        .map(|(txid, vout)| (txid.into(), vout))
                        .collect(),
                );
            }
            let outpoint = psbt.unsigned_tx.input[input.index].previous_output;
            if !plain[address].contains(&(outpoint.txid, outpoint.vout)) {
                return Err(PageError::Api(
                    INVALID_PARAMS,
                    format!(
                        "Input {} spends a coin the Ordinals indexer does not list as plain: it may carry an inscription or a rune",
                        input.index
                    ),
                ));
            }
        }
        let spent: u128 = prevouts
            .iter()
            .flatten()
            .map(|out| u128::from(out.value.to_sat()))
            .sum();
        let paid: u128 = psbt
            .unsigned_tx
            .output
            .iter()
            .map(|out| u128::from(out.value.to_sat()))
            .sum();
        if paid > spent {
            return Err(PageError::Api(
                INVALID_PARAMS,
                "The PSBT pays more than its inputs spend".into(),
            ));
        }
        let own = |script: &bitcoin::ScriptBuf| owner(script.as_bytes()).is_some();
        let wallet_in: i128 = prevouts
            .iter()
            .flatten()
            .filter(|out| own(&out.script_pubkey))
            .map(|out| i128::from(out.value.to_sat()))
            .sum();
        let wallet_out: i128 = psbt
            .unsigned_tx
            .output
            .iter()
            .filter(|out| own(&out.script_pubkey))
            .map(|out| i128::from(out.value.to_sat()))
            .sum();
        let change = wallet_out - wallet_in;
        let outputs = psbt
            .unsigned_tx
            .output
            .iter()
            .filter(|out| !own(&out.script_pubkey))
            .map(|out| {
                let script = out.script_pubkey.as_bytes();
                let data = out.script_pubkey.is_op_return().then(|| {
                    hex::encode(
                        out.script_pubkey
                            .instructions()
                            .skip(1)
                            .filter_map(|instruction| match instruction {
                                Ok(bitcoin::script::Instruction::PushBytes(bytes)) => {
                                    Some(bytes.as_bytes().to_vec())
                                }
                                _ => None,
                            })
                            .flatten()
                            .collect::<Vec<u8>>(),
                    )
                });
                DappPaymentReview {
                    address: crate::derivation::utxo_address::script_address(chain, script),
                    amount: btc(u128::from(out.value.to_sat())),
                    runestone: script.starts_with(&[0x6a, 0x5d]),
                    data,
                }
            })
            .collect();
        let review = DappPsbtReview {
            transaction_id: psbt.unsigned_tx.compute_txid().to_string(),
            coin_change: format!(
                "{}{}",
                if change < 0 { "-" } else { "" },
                btc(change.unsigned_abs())
            ),
            fee: btc(spent - paid),
            outputs,
            signed_inputs: inputs.len() as u32,
            unsigned_inputs: (prevouts.len() - inputs.len()) as u32,
            anyone_can_pay: inputs
                .iter()
                .any(|input| input.hash_type == SignatureHash::AllAnyoneCanPay),
            finalizes: finalize,
            broadcasts: broadcast,
        };
        Ok(PsbtPlan {
            psbt,
            prevouts,
            inputs,
            sources: signed_sources,
            finalize,
            broadcast,
            approval: DappApprovalRequest::SignPsbt { review },
            script: None,
        })
    }

    /// The key of each of `addresses`, the wallet's own, in order.
    async fn bitcoin_dapp_keys(
        &self,
        context: &DappContext,
        wallet_id: &str,
        password: Option<&str>,
        addresses: &[String],
    ) -> Result<Vec<zeroize::Zeroizing<String>>, SpectraBridgeError> {
        let identity = self
            .resolve_send_identity(context.chain, wallet_id, password)
            .await?;
        addresses
            .iter()
            .map(|address| {
                identity
                    .account_utxo_sources
                    .iter()
                    .find(|key| key.source.address == *address)
                    .map(|key| key.private_key_hex.clone())
                    .ok_or_else(|| {
                        SpectraBridgeError::invalid("The wallet has no key for this address")
                    })
            })
            .collect()
    }
}

/// The answer a Bitcoin page gets when the user declines its request.
pub(super) fn declined() -> PageError {
    PageError::Api(USER_REJECTION, "User rejected the request".into())
}
