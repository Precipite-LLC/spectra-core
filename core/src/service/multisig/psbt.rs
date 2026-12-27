//! A `sortedmulti` account's sessions on a UTXO network, judged against the
//! wallet's descriptor whenever shown, signed or broadcast: a P2WSH
//! account's (Bitcoin, Litecoin) a PSBT as its signatures have gathered
//! (`send::psbt`), a P2SH account's (Bitcoin Cash, Dogecoin) the unsigned
//! transaction with its inputs' amounts and signatures, passed between
//! signers in the network's own form (`send::p2sh_multisig`). The account
//! wallet signs as the cosigner whose phrase was added to it.
use super::*;
use super::{
    MultisigAccount, MultisigInput, MultisigOutput, MultisigPermission, MultisigScheme,
    MultisigSigner, MultisigSpend, SessionBody, SessionReview, StoredSession,
};
use crate::api::utxo::{Txid, UtxoInput};
use crate::derivation::multisig::{MultisigPolicy, Place, UtxoMultisigScript};
use crate::registry::cash_token::{CashToken, parse_category};
use crate::send::account_utxo::valid_beside;
use crate::send::p2sh_multisig::{self as p2sh, P2shSpend};
use crate::send::payload::SignedPayload;
use crate::send::psbt;
use crate::send::stages::{ReviewWarning, UtxoPreparedInput, UtxoSendSource};
use crate::service::send_stage::cash_tokens::covering;
use crate::service::send_stage::utxo::{
    FeePolicy, LeftOut, PaidInputs, Unlisted, fee_or_static, select,
};
use crate::store::state::{WalletSigning, WalletState};

fn policy(wallet: &WalletState) -> Result<MultisigPolicy, SpectraBridgeError> {
    Ok(MultisigPolicy::parse(
        wallet.chain_id,
        wallet
            .multisig_policy
            .as_deref()
            .ok_or_else(|| SpectraBridgeError::invalid("Only a multisig wallet keeps PSBTs."))?,
    )?)
}

/// The cosigners, each named by its key fingerprint, `signed` when it
/// signed every input.
fn cosigners(policy: &MultisigPolicy, signed: &[usize]) -> Vec<MultisigSigner> {
    policy
        .cosigners
        .iter()
        .enumerate()
        .map(|(index, cosigner)| MultisigSigner {
            signer: cosigner.fingerprint.to_string(),
            weight: 1,
            signed: signed.contains(&index),
            wallet_id: None,
        })
        .collect()
}

pub(super) fn account(wallet: &WalletState) -> Result<MultisigAccount, SpectraBridgeError> {
    let policy = policy(wallet)?;
    Ok(MultisigAccount {
        wallet_id: wallet.id.clone(),
        chain: wallet.chain_id,
        scheme: MultisigScheme::SortedMulti,
        address: policy.address(wallet.chain_id, (0, 0))?,
        permissions: vec![MultisigPermission {
            name: "sortedmulti".into(),
            threshold: policy.threshold as u64,
            signers: cosigners(&policy, &[]),
            covers: Vec::new(),
        }],
        warnings: Vec::new(),
        submission: MultisigScheme::SortedMulti.submission(),
        pays_tokens: MultisigScheme::SortedMulti.pays_tokens(wallet.chain_id),
        signer_rules: MultisigScheme::SortedMulti.signer_rules(),
        signer_sets: Vec::new(),
        signer_wallet_ids: Vec::new(),
    })
}

/// `encoded` reviewed against the wallet's descriptor. An output at one of
/// the account's own scripts is change only below `tracked`, the first
/// index on the receive and the change branch that the wallet's address
/// discovery does not read: past it the wallet would not see the coins, so
/// a signer is shown the output as a payment.
pub(super) fn review(
    wallet: &WalletState,
    encoded: &str,
    tracked: [u32; 2],
) -> Result<SessionReview, SpectraBridgeError> {
    let policy = policy(wallet)?;
    let decoded = psbt::decode(encoded)?;
    let mut review = psbt::review(&policy, wallet.chain_id, &decoded)?;
    change_within(&mut review, tracked);
    Ok(session_review(
        wallet.chain_id,
        &policy,
        review,
        encoded.to_string(),
    ))
}

/// A P2SH spend reviewed against the wallet's descriptor, its change
/// counted as [`review`] counts it; what travels is its network's form.
pub(super) fn review_p2sh(
    wallet: &WalletState,
    spend: &P2shSpend,
    tracked: [u32; 2],
) -> Result<SessionReview, SpectraBridgeError> {
    let policy = policy(wallet)?;
    let mut review = p2sh::review(&policy, wallet.chain_id, spend)?;
    change_within(&mut review, tracked);
    let data = p2sh::encode(&policy, wallet.chain_id, spend)?;
    Ok(session_review(wallet.chain_id, &policy, review, data))
}

/// The warning that a session's transaction is valid on another network too,
/// as a single-key review gives it.
pub(super) fn replayable(stored: &StoredSession) -> Option<ReviewWarning> {
    let SessionBody::P2sh(spend) = &stored.body else {
        return None;
    };
    let outputs = &spend.transaction.output;
    let networks = valid_beside(
        stored.chain,
        stored.newest_input,
        outputs.iter().map(|output| output.script_pubkey.as_bytes()),
    );
    (!networks.is_empty()).then_some(ReviewWarning::Replayable { networks })
}

/// Keep an output as change only at an index below `tracked` on its branch.
fn change_within(review: &mut psbt::Review, tracked: [u32; 2]) {
    for output in &mut review.outputs {
        output.change = output
            .change
            .filter(|(branch, index)| *index < tracked[*branch as usize]);
    }
}

/// An output as a signer reads it. One that pays a CashToken is a payment of
/// it, and the coin beside it says that it goes with the token; change that
/// holds one is its coin, then the token.
fn output_rows(chain: Chain, output: &psbt::ReviewedOutput) -> Vec<MultisigOutput> {
    let mut coin = MultisigOutput {
        address: output.address.clone(),
        value: output.value.to_string(),
        is_change: output.change.is_some(),
        ..Default::default()
    };
    let Some(token) = &output.token else {
        return vec![coin];
    };
    let token = MultisigOutput {
        value: token.amount.to_string(),
        asset: Some(token.identifier()),
        ..coin.clone()
    };
    if output.change.is_some() {
        return vec![coin, token];
    }
    coin.warnings.push(crate::error::LocalizableMessage::new(
        "The token goes with %@ %@, which the recipient keeps.",
        [
            crate::amount::decimal::from_units(
                u128::from(output.value),
                u32::from(chain.native_decimals()),
            ),
            chain.coin_symbol().to_string(),
        ],
    ));
    vec![token, coin]
}

fn session_review(
    chain: Chain,
    policy: &MultisigPolicy,
    review: psbt::Review,
    data: String,
) -> SessionReview {
    SessionReview {
        change: None,
        transaction_id: review.txid.clone(),
        digest: review.digest.clone(),
        threshold: policy.threshold as u64,
        signers: cosigners(policy, &review.signed_by()),
        inputs: review
            .inputs
            .iter()
            .flat_map(|input| {
                // The coin, then the CashToken the output holds.
                let row = MultisigInput {
                    outpoint: input.outpoint.to_string(),
                    address: input.address.clone(),
                    value: input.value.to_string(),
                    signatures: input.signed_by.len() as u32,
                    ..Default::default()
                };
                let token = input.token.as_ref().map(|token| MultisigInput {
                    value: token.amount.to_string(),
                    asset: Some(token.identifier()),
                    ..row.clone()
                });
                std::iter::once(row).chain(token)
            })
            .collect(),
        outputs: review
            .outputs
            .iter()
            .flat_map(|output| output_rows(chain, output))
            .collect(),
        fee: review.fee.to_string(),
        sequence: None,
        expires_at: None,
        expires_at_height: None,
        complete: review.complete,
        data,
    }
}

/// A PSBT another coordinator or cosigner wrote, refused unless it is the
/// wallet's. A copy of a transaction an open session holds joins it.
pub(super) fn import(
    wallet: &WalletState,
    open: Vec<StoredSession>,
    data: &str,
) -> Result<StoredSession, SpectraBridgeError> {
    let policy = policy(wallet)?;
    let chain = wallet.chain_id;
    let imported = psbt::decode(data)?;
    psbt::review(&policy, chain, &imported)?;
    let held = open.into_iter().find_map(|stored| match &stored.body {
        SessionBody::Psbt { psbt: held } => psbt::decode(held)
            .ok()
            .filter(|held| held.unsigned_tx == imported.unsigned_tx)
            .map(|held| (stored.clone(), held)),
        _ => None,
    });
    Ok(match held {
        Some((mut stored, mut held)) => {
            psbt::combine(&policy, chain, &mut held, imported)?;
            stored.body = SessionBody::Psbt {
                psbt: psbt::encode(&held),
            };
            stored
        }
        None => StoredSession::new(
            wallet,
            SessionBody::Psbt {
                psbt: psbt::encode(&imported),
            },
        ),
    })
}

/// The finished transaction, hex.
pub(super) fn finalize(wallet: &WalletState, encoded: &str) -> Result<String, SpectraBridgeError> {
    let tx = psbt::finalize(&policy(wallet)?, wallet.chain_id, &psbt::decode(encoded)?)?;
    Ok(hex::encode(bitcoin::consensus::serialize(&tx)))
}

/// A P2SH spend's finished transaction, hex.
pub(super) fn finalize_p2sh(
    wallet: &WalletState,
    spend: &P2shSpend,
) -> Result<String, SpectraBridgeError> {
    let policy = policy(wallet)?;
    p2sh::review(&policy, wallet.chain_id, spend)?;
    Ok(hex::encode(bitcoin::consensus::serialize(&p2sh::finalize(
        &policy, spend,
    )?)))
}

/// The account's address at `place` as a source of coins.
fn multisig_source(
    chain: Chain,
    policy: &MultisigPolicy,
    place: Place,
) -> Result<UtxoSendSource, SpectraBridgeError> {
    Ok(UtxoSendSource {
        address: policy.address(chain, place)?,
        derivation_path: None,
        script_pubkey: policy.script_pubkey(place)?.into_bytes(),
    })
}

/// The outpoints an open session spends.
fn spent_by(stored: StoredSession) -> Vec<bitcoin::OutPoint> {
    match stored.body {
        SessionBody::Psbt { psbt } => psbt::decode(&psbt)
            .map(|held| {
                held.unsigned_tx
                    .input
                    .into_iter()
                    .map(|input| input.previous_output)
                    .collect()
            })
            .unwrap_or_default(),
        SessionBody::P2sh(spend) => spend
            .transaction
            .input
            .into_iter()
            .map(|input| input.previous_output)
            .collect(),
        _ => Vec::new(),
    }
}

/// A P2SH account's unspent outputs (amount and place) and its own
/// scripts' places.
type Holdings = (
    std::collections::HashMap<bitcoin::OutPoint, (u64, Place)>,
    std::collections::HashMap<Vec<u8>, Place>,
);

/// The CashToken a Bitcoin Cash output's script field carries.
fn token_of(field: &[u8]) -> Result<Option<CashToken>, SpectraBridgeError> {
    Ok(CashToken::read(field)?.0)
}

/// The coin a reviewed input says it spends.
fn spent_coin(
    policy: &MultisigPolicy,
    input: &psbt::ReviewedInput,
) -> Result<UtxoInput, SpectraBridgeError> {
    let script = policy.script_pubkey(input.place)?.into_bytes();
    Ok(UtxoInput {
        txid: input.outpoint.txid.into(),
        vout: input.outpoint.vout,
        value: input.value,
        script_pubkey: match &input.token {
            Some(token) => token.before(&script),
            None => script,
        },
    })
}

/// The smallest output the network relays to `script`.
fn dust(chain: Chain, script: &[u8]) -> Result<u64, SpectraBridgeError> {
    Ok(match chain.mainnet_counterpart() {
        Chain::Litecoin => crate::send::litecoin::litecoin_dust_threshold(chain, script)?,
        _ => crate::service::send_stage::utxo::change_dust(chain, script)?,
    })
}

impl WalletService {
    /// The account's addresses that may hold coins, each at its place:
    /// the first receive address and every one discovery found.
    async fn multisig_sources(
        &self,
        wallet: &WalletState,
        policy: &MultisigPolicy,
    ) -> Result<Vec<(UtxoSendSource, Place)>, SpectraBridgeError> {
        let chain = wallet.chain_id;
        let mut places = vec![(0, 0)];
        places.extend(
            self.keypool
                .read()
                .await
                .owned_on(chain)
                .iter()
                .filter(|row| row.wallet_id == wallet.id)
                .filter_map(|row| {
                    let branch = row.branch?.index();
                    Some((branch, u32::try_from(row.branch_index?).ok()?))
                }),
        );
        places.sort_unstable();
        places.dedup();
        places
            .into_iter()
            .map(|place| Ok((multisig_source(chain, policy, place)?, place)))
            .collect()
    }

    /// A spend another coordinator or cosigner wrote, in the network's
    /// form, refused unless it is the wallet's; a Dogecoin transaction's
    /// inputs must be the wallet's unspent outputs, whose amounts it does
    /// not carry. Where another network shares the account's coins, how old
    /// the ones it spends are is read from the indexer. A copy of a
    /// transaction an open session holds joins it.
    pub(super) async fn import_p2sh(
        &self,
        wallet: &WalletState,
        open: Vec<StoredSession>,
        data: &str,
    ) -> Result<StoredSession, SpectraBridgeError> {
        let policy = policy(wallet)?;
        let chain = wallet.chain_id;
        let mut held_outputs = std::collections::HashMap::new();
        let mut own_scripts = std::collections::HashMap::new();
        if chain.sighash_fork_id().is_none() {
            // An input at an address this device has not seen used yet is
            // found by discovering the account's addresses first.
            let spends: Vec<bitcoin::OutPoint> = hex::decode(data.trim())
                .ok()
                .and_then(|bytes| {
                    bitcoin::consensus::deserialize::<bitcoin::Transaction>(&bytes).ok()
                })
                .map(|tx| tx.input.iter().map(|input| input.previous_output).collect())
                .unwrap_or_default();
            let (held, scripts) = self.p2sh_holdings(wallet, &policy).await?;
            (held_outputs, own_scripts) =
                if spends.iter().all(|outpoint| held.contains_key(outpoint)) {
                    (held, scripts)
                } else {
                    self.discover_utxo_addresses(wallet.id.clone(), chain)
                        .await?;
                    self.p2sh_holdings(wallet, &policy).await?
                };
        }
        let unspent = |outpoint: &bitcoin::OutPoint| held_outputs.get(outpoint).copied();
        let change = |script: &bitcoin::ScriptBuf| own_scripts.get(script.as_bytes()).copied();
        let imported = p2sh::decode(
            &policy,
            chain,
            data,
            &p2sh::Holdings {
                unspent: &unspent,
                change: &change,
            },
        )?;
        let newest_input = if chain.networks_sharing(0).is_empty() {
            None
        } else {
            let review = p2sh::review(&policy, chain, &imported)?;
            let listed = self.listed_at_inputs(wallet, &policy, &review).await?.0;
            let spent: Vec<(Txid, Option<u64>)> = review
                .inputs
                .iter()
                .map(|input| {
                    let height = listed
                        .iter()
                        .find(|held| {
                            input.outpoint.txid == bitcoin::Txid::from(held.utxo.txid)
                                && input.outpoint.vout == held.utxo.vout
                        })
                        .and_then(|held| held.height);
                    (input.outpoint.txid.into(), height)
                })
                .collect();
            self.agreed_newest_block(chain, &spent).await
        };
        for mut stored in open {
            let SessionBody::P2sh(held) = &stored.body else {
                continue;
            };
            if held.transaction != imported.transaction {
                continue;
            }
            let mut held = held.clone();
            p2sh::combine(&policy, chain, &mut held, imported)?;
            stored.body = SessionBody::P2sh(held);
            stored.newest_input = newest_input.or(stored.newest_input);
            return Ok(stored);
        }
        Ok(StoredSession {
            newest_input,
            ..StoredSession::new(wallet, SessionBody::P2sh(imported))
        })
    }

    /// The first index on the receive and the change branch past what the
    /// wallet's address discovery reads: the gap limit past the last index
    /// in use.
    pub(super) async fn tracked_places(
        &self,
        wallet: &WalletState,
    ) -> Result<[u32; 2], SpectraBridgeError> {
        let state = self
            .keypool_state(wallet.id.clone(), wallet.chain_id)
            .await?;
        let end = |floor: i64| {
            u32::try_from(floor.max(0))
                .ok()
                .and_then(|floor| floor.checked_add(crate::service::address_discovery::GAP_LIMIT))
                .ok_or_else(|| SpectraBridgeError::failure("address index is out of range"))
        };
        Ok([
            end(state
                .next_external_index
                .max(state.reserved_receive_index.map_or(0, |index| index + 1)))?,
            end(state.next_change_index)?,
        ])
    }

    /// The account's unspent outputs with their amounts and places, and
    /// the scripts of its known addresses and next change address: what a
    /// Dogecoin transaction does not carry.
    async fn p2sh_holdings(
        &self,
        wallet: &WalletState,
        policy: &MultisigPolicy,
    ) -> Result<Holdings, SpectraBridgeError> {
        let chain = wallet.chain_id;
        let sources = self.multisig_sources(wallet, policy).await?;
        let mut own_scripts: std::collections::HashMap<Vec<u8>, Place> = sources
            .iter()
            .map(|(source, place)| (source.script_pubkey.clone(), *place))
            .collect();
        let next_change = (
            1,
            u32::try_from(
                self.keypool_state(wallet.id.clone(), chain)
                    .await?
                    .next_change_index,
            )
            .map_err(|_| SpectraBridgeError::failure("change index is out of range"))?,
        );
        own_scripts.insert(policy.script_pubkey(next_change)?.into_bytes(), next_change);
        let places: std::collections::HashMap<String, Place> = sources
            .iter()
            .map(|(source, place)| (source.address.clone(), *place))
            .collect();
        let mut held_outputs = std::collections::HashMap::new();
        let held = self
            .inputs_paying(
                chain,
                sources.into_iter().map(|(source, _)| source).collect(),
            )
            .await?;
        for input in held.plain {
            let outpoint = bitcoin::OutPoint {
                txid: input.utxo.txid.into(),
                vout: input.utxo.vout,
            };
            held_outputs.insert(outpoint, (input.utxo.value, places[&input.source.address]));
        }
        Ok((held_outputs, own_scripts))
    }

    /// The confirmed outputs the indexer lists at the addresses of the
    /// inputs reviewed, those that carry CashTokens among them, and those of
    /// them the Ordinals indexer does not list.
    async fn listed_at_inputs(
        &self,
        wallet: &WalletState,
        policy: &MultisigPolicy,
        review: &psbt::Review,
    ) -> Result<(Vec<UtxoPreparedInput>, Unlisted), SpectraBridgeError> {
        let mut sources: Vec<UtxoSendSource> = Vec::new();
        for input in &review.inputs {
            if sources.iter().all(|source| source.address != input.address) {
                sources.push(multisig_source(wallet.chain_id, policy, input.place)?);
            }
        }
        let PaidInputs {
            mut plain,
            unlisted,
            tokens,
        } = self.inputs_paying(wallet.chain_id, sources).await?;
        plain.extend(tokens);
        Ok((plain, unlisted))
    }

    /// Every input still a confirmed output of its address, of the amount
    /// and CashToken reviewed: what an indexer says, not what the PSBT
    /// claims.
    async fn psbt_inputs_unspent(
        &self,
        wallet: &WalletState,
        policy: &MultisigPolicy,
        review: &psbt::Review,
    ) -> Result<(), SpectraBridgeError> {
        let (mut listed, mut unlisted) = self.listed_at_inputs(wallet, policy, review).await?;
        // A coin the Ordinals indexer did not list was read alone when the
        // PSBT was built, and is again.
        let reviewed: std::collections::BTreeSet<(Txid, u32)> = review
            .inputs
            .iter()
            .map(|input| (input.outpoint.txid.into(), input.outpoint.vout))
            .collect();
        listed.extend(self.read_unlisted(&mut unlisted, &reviewed).await?);
        let unspent: std::collections::HashSet<UtxoInput> =
            listed.into_iter().map(|input| input.utxo).collect();
        for input in &review.inputs {
            if !unspent.contains(&spent_coin(policy, input)?) {
                return Err(SpectraBridgeError::invalid(
                    "An input is spent, unconfirmed or not of the amount the PSBT says; build it again.",
                ));
            }
        }
        Ok(())
    }

    /// A PSBT paying `spend` from the wallet's confirmed outputs, largest
    /// first and none another open session spends, its change to the
    /// account's next change address, at the spend's fee rate or the
    /// network's. A CashToken is paid from the outputs that hold its
    /// category, what is left of them back to the same change address, as a
    /// single-key wallet's send pays one
    /// ([`crate::send::cash_tokens::transfer_outputs`]). With it, the block
    /// the newest coin it spends was confirmed in.
    pub(super) async fn create_psbt(
        &self,
        wallet: &WalletState,
        spend: &MultisigSpend,
    ) -> Result<(SessionBody, Option<u64>), SpectraBridgeError> {
        let policy = policy(wallet)?;
        let chain = wallet.chain_id;
        let to_address = spend.to_address.trim();
        if chain.mainnet_counterpart() == Chain::Litecoin
            && crate::send::litecoin_mweb::keys::StealthAddress::decode(chain, to_address).is_some()
        {
            return Err(SpectraBridgeError::invalid(
                "A PSBT cannot pay an MWEB address; pay its owner's transparent address.",
            ));
        }
        let recipient = crate::send::account_utxo::recipient_script(chain, to_address)?;
        if spend.asset.is_some() {
            crate::send::cash_tokens::require_token_address(chain, to_address)?;
        }
        let (token, units) = self.spent_units(wallet, spend).await?;
        // A P2SH network without a requested rate pays its static fee per
        // started kilobyte, as its ordinary sends do.
        let fee = FeePolicy::Multisig {
            base: Box::new(match (spend.fee_rate.as_deref(), policy.script) {
                (None, UtxoMultisigScript::Sh) => {
                    FeePolicy::PerKilobyte(fee_or_static(chain, None)?)
                }
                (rate, _) => FeePolicy::Rate(self.spend_fee_rate(chain, rate).await?),
            }),
            account: policy.clone(),
        };
        let change_place = (
            1,
            u32::try_from(
                self.keypool_state(wallet.id.clone(), chain)
                    .await?
                    .next_change_index,
            )
            .map_err(|_| SpectraBridgeError::failure("change index is out of range"))?,
        );
        let change_script = policy.script_pubkey(change_place)?;
        let change_dust = dust(chain, change_script.as_bytes())?;
        let pending: std::collections::HashSet<bitcoin::OutPoint> = self
            .multisig_open_sessions(&wallet.id)
            .await?
            .into_iter()
            .flat_map(spent_by)
            .collect();
        let sources = self.multisig_sources(wallet, &policy).await?;
        let places: std::collections::HashMap<String, Place> = sources
            .iter()
            .map(|(source, place)| (source.address.clone(), *place))
            .collect();
        let PaidInputs {
            plain: mut listed,
            unlisted,
            mut tokens,
        } = self
            .inputs_paying(
                chain,
                sources.into_iter().map(|(source, _)| source).collect(),
            )
            .await?;
        let mut left_out = LeftOut {
            signed: Default::default(),
            unlisted,
            tokens: Vec::new(),
        };
        let outpoint = |input: &UtxoPreparedInput| bitcoin::OutPoint {
            txid: input.utxo.txid.into(),
            vout: input.utxo.vout,
        };
        tokens.retain(|input| !pending.contains(&outpoint(input)));
        // What must be spent; the payment and, of a token, the rest of it
        // back to the account.
        let (forced, payments) = match &token {
            Some(token) => {
                let id = parse_category(&token.contract)
                    .ok_or_else(|| SpectraBridgeError::invalid("invalid CashToken category"))?;
                let (forced, held) = covering(tokens, &id, units)
                    .ok_or_else(crate::send::error::SendError::insufficient_funds)?;
                let payments = crate::send::cash_tokens::transfer_outputs(
                    chain,
                    &token.contract,
                    units,
                    held,
                    to_address,
                    change_script.as_bytes(),
                )?
                .into_iter()
                .map(|field| {
                    let least = dust(chain, &field)?;
                    Ok((field, least))
                })
                .collect::<Result<Vec<_>, SpectraBridgeError>>()?;
                (forced, payments)
            }
            None => {
                let amount = u64::try_from(units)
                    .map_err(|_| SpectraBridgeError::invalid("Invalid amount"))?;
                if amount < dust(chain, &recipient)? {
                    return Err(SpectraBridgeError::invalid(
                        "The amount is below the network's dust threshold",
                    ));
                }
                (Vec::new(), vec![(recipient, amount)])
            }
        };
        let spend = self
            .select_reading_unlisted(&mut listed, &mut left_out, |mut coins| {
                coins.retain(|input| !pending.contains(&outpoint(input)));
                select(
                    forced.clone(),
                    coins,
                    &payments,
                    &fee,
                    change_script.as_bytes(),
                    change_dust,
                    None,
                )
            })
            .await?;
        let heights: Vec<_> = spend
            .inputs
            .iter()
            .map(|input| (input.utxo.txid, input.height))
            .collect();
        let selected: Vec<(bitcoin::OutPoint, u64, Place)> = spend
            .inputs
            .iter()
            .map(|input| {
                let place = places[&input.source.address];
                (outpoint(input), input.utxo.value, place)
            })
            .collect();
        let coins: Vec<UtxoInput> = spend.inputs.into_iter().map(|input| input.utxo).collect();
        self.prove_coins(chain, &coins).await?;
        // The first output pays the recipient; a token's second is the
        // account's own.
        let mut change = Vec::new();
        let mut paid = Vec::new();
        for (index, (field, value)) in payments.into_iter().enumerate() {
            if index == 0 {
                paid.push((bitcoin::ScriptBuf::from(field), value));
            } else {
                change.push((change_place, value, token_of(&field)?));
            }
        }
        if spend.change > 0 {
            change.push((change_place, spend.change, None));
        }
        let body = match policy.script {
            UtxoMultisigScript::Wsh => SessionBody::Psbt {
                psbt: psbt::encode(&psbt::build(
                    &policy,
                    &selected,
                    &paid,
                    change.first().map(|(place, value, _)| (*place, *value)),
                )?),
            },
            UtxoMultisigScript::Sh => {
                let inputs = selected
                    .into_iter()
                    .zip(&coins)
                    .map(|((outpoint, value, place), coin)| {
                        let token = if chain.carries_cash_tokens() {
                            token_of(&coin.script_pubkey)?
                        } else {
                            None
                        };
                        Ok((outpoint, p2sh::SpentInput::new(value, place, token)))
                    })
                    .collect::<Result<Vec<_>, SpectraBridgeError>>()?;
                SessionBody::P2sh(p2sh::build(&policy, chain, inputs, &paid, &change)?)
            }
        };
        Ok((body, self.agreed_newest_block(chain, &heights).await))
    }

    /// Sign every input as the cosigner whose phrase the wallet holds,
    /// once every input is still one of the wallet's unspent outputs, of
    /// the amount reviewed as its own transaction gives it too
    /// ([`WalletService::prove_coins`]).
    pub(super) async fn sign_psbt(
        &self,
        wallet: &WalletState,
        stored: &mut StoredSession,
        password: Option<zeroize::Zeroizing<String>>,
    ) -> Result<(), SpectraBridgeError> {
        let policy = policy(wallet)?;
        if !matches!(wallet.signing, WalletSigning::SeedPhrase { .. }) {
            return Err(SpectraBridgeError::invalid(
                "This wallet holds no cosigner's key: import a cosigner's phrase into it to sign.",
            ));
        }
        let review = match &stored.body {
            SessionBody::Psbt { psbt: encoded } => {
                psbt::review(&policy, stored.chain, &psbt::decode(encoded)?)?
            }
            SessionBody::P2sh(spend) => p2sh::review(&policy, stored.chain, spend)?,
            _ => return Err(SpectraBridgeError::failure("not a UTXO multisig session")),
        };
        self.psbt_inputs_unspent(wallet, &policy, &review).await?;
        let coins = review
            .inputs
            .iter()
            .map(|input| spent_coin(&policy, input))
            .collect::<Result<Vec<_>, _>>()?;
        self.prove_coins(stored.chain, &coins).await?;
        let mnemonic = crate::secrets::wallet::load_mnemonic(
            &*self.secrets()?,
            &wallet.id,
            password.as_deref().map(String::as_str),
        )?;
        let (cosigner, account) = policy.cosigner_of_phrase(
            stored.chain,
            &mnemonic.phrase,
            mnemonic.overrides.passphrase().unwrap_or_default(),
        )?;
        stored.body = match &stored.body {
            SessionBody::Psbt { psbt: encoded } => {
                let mut held = psbt::decode(encoded)?;
                psbt::sign(&policy, stored.chain, &mut held, &account)?;
                SessionBody::Psbt {
                    psbt: psbt::encode(&held),
                }
            }
            SessionBody::P2sh(spend) => {
                let mut spend = spend.clone();
                p2sh::sign(&policy, stored.chain, &mut spend, cosigner, &account)?;
                SessionBody::P2sh(spend)
            }
            _ => return Err(SpectraBridgeError::failure("not a UTXO multisig session")),
        };
        Ok(())
    }

    /// The finished transaction and its id, its inputs first checked
    /// unspent.
    pub(super) async fn finished_psbt(
        &self,
        wallet: &WalletState,
        body: &SessionBody,
    ) -> Result<(SignedPayload, String), SpectraBridgeError> {
        let policy = policy(wallet)?;
        let chain = wallet.chain_id;
        let (review, tx) = match body {
            SessionBody::Psbt { psbt: encoded } => {
                let held = psbt::decode(encoded)?;
                (
                    psbt::review(&policy, chain, &held)?,
                    psbt::finalize(&policy, chain, &held)?,
                )
            }
            SessionBody::P2sh(spend) => (
                p2sh::review(&policy, chain, spend)?,
                p2sh::finalize(&policy, spend)?,
            ),
            _ => return Err(SpectraBridgeError::failure("not a UTXO multisig session")),
        };
        self.psbt_inputs_unspent(wallet, &policy, &review).await?;
        Ok((
            SignedPayload::Hex(hex::encode(bitcoin::consensus::serialize(&tx))),
            tx.compute_txid().to_string(),
        ))
    }
}

#[cfg(test)]
#[path = "../tests/multisig_psbt.rs"]
mod tests;
