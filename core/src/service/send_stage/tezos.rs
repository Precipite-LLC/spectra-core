//! Tezos: building, revalidating, signing and expiring a transfer of tez,
//! and its send preview.
//!
//! A transfer's gas and storage come from a node's simulation of it. An
//! account whose key is not on chain cannot be simulated until its reveal
//! names that key, which only signing has: its first transfer is limited by
//! the protocol's own costs for a reveal and for a transfer to an implicit
//! account, and is simulated with its key just before it is signed.
//!
//! Under a protocol `registry` does not list, what a node states is taken
//! only where two servers state it alike, or the only one there is: the
//! protocol's constants, held to the listed ones, and its forge of the exact
//! operations, which must be the bytes `send::tezos` forges.
use super::protocols::{StagedAmount, protocol_u64, require_reviewed_fee};
use super::*;
use crate::api::tezos_rpc::{
    TEZOS_UPGRADING, TezosAccount, TezosBlock, TezosClient, TezosConsumption, TezosContent,
};
use crate::derivation::tezos::decode_address;
use crate::registry::{TezosConstants, TezosNetwork};
use crate::send::payload::SignedPayload;
use crate::send::preview_types::SendPreview;
use crate::send::tezos::{PreparedTezosTransfer, TezosTransferTerms};

/// The storage an operation that consumed `used` needs: the origination size
/// of every account or contract it creates, exactly, and what the contracts
/// it calls add to their storage, with headroom.
fn storage_needed(
    network: &TezosNetwork,
    constants: &TezosConstants,
    used: &TezosConsumption,
) -> Option<u64> {
    let created = used.allocations.checked_mul(constants.origination_size)?;
    let paid = match used.paid_storage {
        0 => 0,
        paid => paid.checked_add(network.storage_headroom)?,
    };
    created.checked_add(paid)
}

/// What a node says a transfer needs before it is built: the protocol it is
/// forged for and the constants it is held to under it, its branch, the
/// sender's account and the limits each of its operations takes.
struct TezosPlan {
    protocol: String,
    constants: TezosConstants,
    branch: TezosBlock,
    account: TezosAccount,
    reveal_gas_limit: Option<u64>,
    gas_limit: u64,
    storage_limit: u64,
}

impl TezosPlan {
    /// Set the limits a transfer of `amount` mutez from `sender` to
    /// `destination` takes from this plan's branch and account.
    async fn limit(
        &mut self,
        client: &TezosClient,
        chain: Chain,
        sender: &str,
        destination: &str,
        amount: u64,
    ) -> Result<(), SpectraBridgeError> {
        let network = chain.tezos_network()?;
        let constants = self.constants;
        let counter = self
            .account
            .counter
            .checked_add(1)
            .ok_or_else(|| SpectraBridgeError::failure("Tezos counter overflows"))?;
        let headroom = |gas: u64| {
            gas.checked_add(network.gas_headroom)
                .ok_or_else(|| SpectraBridgeError::failure("Tezos gas overflows"))
        };
        if self.account.revealed {
            if self.account.balance < u128::from(amount) {
                return Err(SpectraBridgeError::failed(
                    "Insufficient %@ for the amount plus the network fee.",
                    [chain.coin_symbol()],
                ));
            }
            let simulated = client
                .simulate(
                    network.chain_id,
                    &self.branch.hash,
                    &[TezosContent::Transaction {
                        source: sender.to_string(),
                        fee: 0,
                        counter,
                        gas_limit: constants.hard_gas_limit_per_operation,
                        storage_limit: constants.hard_storage_limit_per_operation,
                        amount,
                        destination: destination.to_string(),
                    }],
                )
                .await?;
            let used = simulated
                .first()
                .ok_or_else(|| SpectraBridgeError::failure("Tezos simulation answered nothing"))?;
            self.reveal_gas_limit = None;
            self.gas_limit = headroom(used.gas())?;
            self.storage_limit = storage_needed(network, &constants, used)
                .ok_or_else(|| SpectraBridgeError::failure("Tezos storage overflows"))?;
            return Ok(());
        }
        // The reveal names the key, which only signing has: no node can
        // simulate the batch yet. A transfer to an implicit account costs the
        // protocol's fixed gas and, when that account is empty, its creation;
        // a contract's code could cost anything.
        if !decode_address(destination)?.is_implicit() {
            return Err(SpectraBridgeError::refused(
                "%@ has not revealed its key yet, which its first transfer does. Send that one to a tz address; a contract can be paid after.",
                [sender],
            ));
        }
        let empty = client.fetch_account(destination).await?.balance == 0;
        let protocol = network.protocol_or_newest(&self.protocol);
        self.reveal_gas_limit = Some(headroom(protocol.reveal_gas)?);
        self.gas_limit = headroom(protocol.implicit_transfer_gas)?;
        self.storage_limit = if empty { constants.origination_size } else { 0 };
        Ok(())
    }
}

/// The last level a block can include `prepared` at: one above its
/// `expires_at_level`. Octez validates a block only when each of its
/// operations' branches is among its predecessor's live blocks, which are
/// the predecessor and the `max_operations_ttl` blocks before it
/// (`Block_validator_process.validate_block`, `Block_validation.check_liveness`
/// and `Store.Chain.compute_live_blocks`, whose window is one more than
/// `max_operations_ttl`). Every use holds an operation to this level: the
/// check before signing and before a first broadcast against the node's
/// head, since no node holds the operation yet and refusing it early costs a
/// rebuild; a signed operation's expiry and the proof that it never landed
/// against a final block, since a block that includes it can still replace
/// the head.
fn last_including_level(prepared: &PreparedTezosTransfer) -> Result<u64, SpectraBridgeError> {
    prepared
        .expires_at_level
        .checked_add(1)
        .ok_or_else(|| SpectraBridgeError::failure("Tezos level overflows"))
}

/// The transfer `plan` describes.
fn prepared_from(
    chain: Chain,
    plan: &TezosPlan,
    sender: &str,
    destination: &str,
    amount: u128,
) -> Result<PreparedTezosTransfer, SpectraBridgeError> {
    Ok(crate::send::tezos::prepare_transfer(
        chain,
        TezosTransferTerms {
            source: sender,
            destination,
            amount,
            protocol: &plan.protocol,
            constants: &plan.constants,
            branch: &plan.branch.hash,
            branch_level: plan.branch.level,
            counter: plan.account.counter,
            reveal_gas_limit: plan.reveal_gas_limit,
            gas_limit: plan.gas_limit,
            storage_limit: plan.storage_limit,
        },
    )?)
}

/// What the batch costs the sender beyond the amount: its fees and the most
/// it burns for storage. This is the fee a Tezos send reviews.
fn network_cost(
    chain: Chain,
    prepared: &PreparedTezosTransfer,
) -> Result<u128, SpectraBridgeError> {
    prepared
        .total_fee()
        .checked_add(prepared.max_burn(chain)?)
        .ok_or_else(|| SpectraBridgeError::failure("Tezos fee overflows"))
}

impl WalletService {
    async fn tezos_client(
        &self,
        chain: Chain,
        needs: &[EndpointCapability],
    ) -> Result<TezosClient, SpectraBridgeError> {
        Ok(TezosClient::new(self.endpoints_for(chain, needs).await?))
    }

    /// What two of `chain`'s nodes give alike, or the only one there is
    /// ([`crate::api::http::agreed`]).
    async fn agreed_tezos_read<T, Fut>(
        &self,
        chain: Chain,
        read: impl Fn(TezosClient) -> Fut,
    ) -> Result<T, SpectraBridgeError>
    where
        T: PartialEq,
        Fut: std::future::Future<Output = Result<T, crate::api::error::ApiError>>,
    {
        let nodes: Vec<String> = self
            .configured_chain_endpoints(chain, &[EndpointCapability::Verification])
            .await
            .into_iter()
            .map(|node| node.url)
            .collect();
        let read = &read;
        Ok(crate::api::http::agreed(
            &nodes,
            |one, other| one == other,
            |url| async move {
                let node = TezosClient::new(Arc::new(vec![url]));
                node.verify_network(chain).await?;
                read(node).await
            },
        )
        .await?)
    }

    /// The protocol a verified node runs and the constants a transfer is
    /// held to under it. Refused when the next block will run another, and
    /// when `registry` does not list it and its constants, as the network's
    /// nodes state them, are not within those of the newest it lists.
    async fn current_tezos_protocol(
        &self,
        client: &TezosClient,
        chain: Chain,
    ) -> Result<(String, TezosConstants), SpectraBridgeError> {
        let network = chain.tezos_network()?;
        let (protocol, next) = client.fetch_protocols("head").await?;
        if next != protocol {
            return Err(SpectraBridgeError::failure(TEZOS_UPGRADING));
        }
        if let Some(listed) = network.protocol(&protocol) {
            return Ok((protocol, listed.constants));
        }
        let hash = protocol.as_str();
        let stated = self
            .agreed_tezos_read(
                chain,
                |node| async move { node.fetch_constants(hash).await },
            )
            .await?;
        match network.unlisted(&stated) {
            Some(constants) => Ok((protocol, constants)),
            None => Err(SpectraBridgeError::refused(
                "Tezos runs protocol %@, whose operations Spectra does not yet sign.",
                [protocol],
            )),
        }
    }

    /// What the network's nodes forge `prepared` into with `public_key` in
    /// its reveal, asked only under a protocol `registry` does not list
    /// ([`PreparedTezosTransfer::forge_confirmed`]).
    async fn tezos_forged(
        &self,
        chain: Chain,
        prepared: &PreparedTezosTransfer,
        public_key: &[u8; 32],
    ) -> Result<Option<Vec<u8>>, SpectraBridgeError> {
        if chain
            .tezos_network()?
            .protocol(&prepared.protocol)
            .is_some()
        {
            return Ok(None);
        }
        let contents = prepared.contents(public_key);
        let contents = contents.as_slice();
        let forged = self
            .agreed_tezos_read(chain, |node| async move {
                node.fetch_forged(&prepared.protocol, &prepared.branch, contents)
                    .await
            })
            .await?;
        Ok(Some(forged))
    }

    /// Refuse a transfer whose bytes could not be signed. An unrevealed
    /// sender's key is not at hand until signing, which checks the batch
    /// with it: a reveal is laid out alike for every Ed25519 key, so zeros
    /// stand in for it here.
    async fn check_tezos_encoding(
        &self,
        chain: Chain,
        prepared: &PreparedTezosTransfer,
    ) -> Result<(), SpectraBridgeError> {
        let key = [0; 32];
        let forged = self.tezos_forged(chain, prepared, &key).await?;
        prepared.forge_confirmed(chain, &key, forged.as_deref())?;
        Ok(())
    }

    /// Plan a transfer of `amount` mutez from `sender` to `destination` on a
    /// verified node.
    async fn plan_tezos_transfer(
        &self,
        client: &TezosClient,
        chain: Chain,
        sender: &str,
        destination: &str,
        amount: u64,
    ) -> Result<TezosPlan, SpectraBridgeError> {
        let (protocol, constants) = self.current_tezos_protocol(client, chain).await?;
        let branch = client
            .fetch_block(chain.tezos_network()?.branch_depth)
            .await?;
        let account = client.fetch_account(sender).await?;
        let mut plan = TezosPlan {
            protocol,
            constants,
            branch,
            account,
            reveal_gas_limit: None,
            gas_limit: 0,
            storage_limit: 0,
        };
        plan.limit(client, chain, sender, destination, amount)
            .await?;
        Ok(plan)
    }

    pub(super) async fn prepare_tezos(
        &self,
        chain: Chain,
        request: &mut crate::send::SendExecutionRequest,
        sender: &str,
        staged: StagedAmount,
    ) -> Result<PreparedPayload, SpectraBridgeError> {
        if request.contract_address.is_some() {
            return Err(SpectraBridgeError::failure(
                "Tezos sends carry tez only; FA1.2 and FA2 tokens are not sent",
            ));
        }
        let amount = protocol_u64(staged.amount)?;
        let client = self
            .tezos_client(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::Balance,
                    EndpointCapability::Fee,
                ],
            )
            .await?;
        let decimals = u32::from(chain.native_decimals());
        let symbol = chain.coin_symbol();
        let plan = self
            .plan_tezos_transfer(&client, chain, sender, &request.to_address, amount)
            .await?;
        let prepared = prepared_from(chain, &plan, sender, &request.to_address, staged.amount)?;
        self.check_tezos_encoding(chain, &prepared).await?;
        let required = prepared.most_debited(chain)?;
        if plan.account.balance < required {
            let required = crate::amount::decimal::from_units(required, decimals);
            return Err(SpectraBridgeError::failed(
                "Insufficient %@ for the amount plus the network fee (requires %@ %@).",
                [symbol, required.as_str(), symbol],
            ));
        }
        // The quote priced this transfer and the costliest one the account
        // could send, so only the network's state can have raised it.
        let cost = network_cost(chain, &prepared)?;
        require_reviewed_fee(chain, request, cost)?;
        request.fee_amount = Some(crate::amount::decimal::from_units(cost, decimals));
        Ok(PreparedPayload::Tezos(prepared))
    }

    /// Recheck a prepared transfer against the chain before it is signed:
    /// the same network and protocol, its branch still live, the sender's
    /// counter and key where the batch left them, and the tez to pay for
    /// it all.
    pub(super) async fn validate_tezos_state(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<(), SpectraBridgeError> {
        let PreparedPayload::Tezos(prepared) = &stored.prepared else {
            return Ok(());
        };
        prepared.validate(chain)?;
        let client = self
            .tezos_client(
                chain,
                &[
                    EndpointCapability::Verification,
                    EndpointCapability::Balance,
                ],
            )
            .await?;
        let (protocol, _) = self.current_tezos_protocol(&client, chain).await?;
        if protocol != prepared.protocol {
            return Err(SpectraBridgeError::failure(
                "Tezos changed protocol; build and review again",
            ));
        }
        if client.fetch_head_level().await? >= last_including_level(prepared)? {
            return Err(SpectraBridgeError::failure(
                "Tezos operation expired; build and review again",
            ));
        }
        let account = client.fetch_account(&prepared.source).await?;
        let first = prepared
            .reveal
            .map_or(prepared.transaction.counter, |reveal| reveal.counter);
        if account.counter.checked_add(1) != Some(first)
            || account.revealed != prepared.reveal.is_none()
        {
            return Err(SpectraBridgeError::failure(
                "Tezos account counter changed; build and review again",
            ));
        }
        if account.balance < prepared.most_debited(chain)? {
            return Err(SpectraBridgeError::failed(
                "Insufficient %@ for the amount plus the network fee.",
                [chain.coin_symbol()],
            ));
        }
        Ok(())
    }

    /// Simulate the exact batch, its reveal naming the signing key, and sign
    /// it only when every operation fits the limits it was reviewed with
    /// and its bytes may be signed.
    pub(super) async fn sign_staged_tezos(
        &self,
        chain: Chain,
        stored: &StoredSend,
        signer: &crate::service::send_identity::ResolvedSendIdentity,
    ) -> Result<(SignedPayload, Option<String>), SpectraBridgeError> {
        let PreparedPayload::Tezos(prepared) = &stored.prepared else {
            return Err(SpectraBridgeError::failure("Not a Tezos transaction"));
        };
        let constants = prepared.validate(chain)?;
        let key = crate::send::keys::Ed25519Seed::from_hex(&signer.private_key_hex)?;
        let client = self
            .tezos_client(
                chain,
                &[EndpointCapability::Verification, EndpointCapability::Fee],
            )
            .await?;
        let network = chain.tezos_network()?;
        let public_key = key.public_key();
        let used = client
            .simulate(
                network.chain_id,
                &prepared.branch,
                &prepared.contents(&public_key),
            )
            .await?;
        let limits = prepared
            .reveal
            .iter()
            .chain(std::iter::once(&prepared.transaction));
        for (used, limits) in used.iter().zip(limits) {
            let storage = storage_needed(network, constants, used)
                .ok_or_else(|| SpectraBridgeError::failure("Tezos storage overflows"))?;
            if used.gas() > limits.gas_limit || storage > limits.storage_limit {
                return Err(SpectraBridgeError::failure(
                    "Tezos operation needs more gas or storage than reviewed; build and review again",
                ));
            }
        }
        let forged = self.tezos_forged(chain, prepared, &public_key).await?;
        let (signed, hash) = prepared.sign(chain, &key, forged.as_deref())?;
        Ok((SignedPayload::Hex(hex::encode(signed)), Some(hash)))
    }

    /// Whether a signed Tezos operation can no longer be included: a final
    /// block, as deep below the head as a branch is taken, is at or past the
    /// last level that can include it ([`last_including_level`]). Until then
    /// its counter stays reserved and it may be sent again.
    pub(super) async fn tezos_signature_expired(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<bool, SpectraBridgeError> {
        let PreparedPayload::Tezos(prepared) = &stored.prepared else {
            return Ok(false);
        };
        let depth = chain.tezos_network()?.branch_depth;
        let last = last_including_level(prepared)?;
        self.agreed_expiry(chain, |node| async move {
            let settled = TezosClient::new(node).fetch_block(depth).await?;
            Ok(settled.level >= last)
        })
        .await
    }

    /// Whether a signed transfer that a status read did not find landed: a
    /// verified node's final block (as deep below its head as a branch is
    /// taken) at or past the last level that can include the batch
    /// ([`last_including_level`]), whose state holds the source's counter
    /// below the batch's first, proves it never landed: a batch that pays
    /// its fees moves the counter to its last operation's, applied or
    /// failed, and the counter read is pinned to that block by its hash.
    /// Open while the final block is short of that level, and while the
    /// counter has reached the batch's.
    pub(in crate::service) async fn tezos_unlanded(
        &self,
        chain: Chain,
        stored: &StoredSend,
    ) -> Result<crate::service::pending_status::UnlandedSend, SpectraBridgeError> {
        use crate::api::error::ApiError;
        use crate::service::pending_status::UnlandedSend;
        let PreparedPayload::Tezos(prepared) = &stored.prepared else {
            return Ok(UnlandedSend::Open);
        };
        let last = last_including_level(prepared)?;
        let depth = chain.tezos_network()?.branch_depth;
        let first = prepared
            .reveal
            .map_or(prepared.transaction.counter, |reveal| reveal.counter);
        let nodes = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        Ok(UnlandedSend::prove(&nodes, |endpoint| async move {
            let node = TezosClient::new(Arc::new(vec![endpoint]));
            let settled = node.fetch_block(depth).await?;
            if settled.level < last {
                return Err(ApiError::rejected(
                    "Tezos node has not finalized the operation's last level",
                ));
            }
            if node
                .fetch_counter_at(&settled.hash, &prepared.source)
                .await?
                >= first
            {
                return Err(ApiError::rejected(
                    "Tezos source's counter reached the operation's",
                ));
            }
            Ok(UnlandedSend::Expired)
        })
        .await?)
    }

    /// A Tezos send's quote: what the transfer of the most `address` can
    /// send to `destination` costs beyond its amount — its fees and the most
    /// it burns — and what is left to send after it. The amount's Zarith
    /// encoding, and with it the fee and the simulated gas, grows with the
    /// amount, so the transfer priced is the one of what is left after the
    /// cheapest. With no recipient named, the transfer to `address` itself
    /// prices the gas and creating an empty recipient the storage: the most
    /// a transfer to a tz address costs, which one to a contract can exceed.
    /// A contract is priced once named, and the fee basis says which.
    pub(in crate::service) async fn preview_tezos_send(
        &self,
        chain: Chain,
        address: &str,
        destination: Option<&str>,
    ) -> Result<SendPreview, SpectraBridgeError> {
        self.quote_tezos_send(chain, address, destination, None)
            .await
    }

    /// [`Self::preview_tezos_send`] for a transfer of `amount` mutez. What a
    /// contract's code costs can turn on the amount it is paid, so one paid
    /// less than the most the account can send is priced at that amount too.
    pub(in crate::service) async fn quote_tezos_send(
        &self,
        chain: Chain,
        address: &str,
        destination: Option<&str>,
        amount: Option<u128>,
    ) -> Result<SendPreview, SpectraBridgeError> {
        let client = self
            .tezos_client(
                chain,
                &[
                    EndpointCapability::Fee,
                    EndpointCapability::Balance,
                    EndpointCapability::Verification,
                ],
            )
            .await?;
        let named = destination.filter(|d| !d.trim().is_empty());
        let destination = named.unwrap_or(address);
        let cost_of = |plan: &mut TezosPlan, amount: u128| {
            if named.is_none() {
                plan.storage_limit = plan.storage_limit.max(plan.constants.origination_size);
            }
            network_cost(
                chain,
                &prepared_from(chain, plan, address, destination, amount)?,
            )
        };
        let mut plan = self
            .plan_tezos_transfer(&client, chain, address, destination, 1)
            .await?;
        self.check_tezos_encoding(
            chain,
            &prepared_from(chain, &plan, address, destination, 1)?,
        )
        .await?;
        let balance = plan.account.balance;
        let least = cost_of(&mut plan, 1)?;
        let cost = match balance.saturating_sub(least) {
            0 => least,
            most => {
                plan.limit(&client, chain, address, destination, protocol_u64(most)?)
                    .await?;
                // At least the cheapest transfer's cost, so the maximum is
                // never more than the amount just priced.
                cost_of(&mut plan, most)?.max(least)
            }
        };
        let most = balance.saturating_sub(cost);
        let cost = match amount.filter(|amount| (2..most).contains(amount)) {
            Some(amount) if named.is_some() && !decode_address(destination)?.is_implicit() => {
                plan.limit(&client, chain, address, destination, protocol_u64(amount)?)
                    .await?;
                cost_of(&mut plan, amount)?.max(cost)
            }
            _ => cost,
        };
        let units = |amount: u128| {
            crate::amount::decimal::from_units(amount, u32::from(chain.native_decimals()))
        };
        Ok(SendPreview {
            estimated_network_fee: units(cost),
            spendable_balance: units(balance),
            max_sendable: units(most),
            // A contract's code could cost anything, so the quote with none
            // named holds for a tz address only, and the build prices the
            // recipient itself.
            fee_basis: Some(match named {
                Some(_) => crate::error::LocalizableMessage::sentence(
                    "Gas and storage burn of this transfer at the network's minimal fee",
                ),
                None => crate::error::LocalizableMessage::sentence(
                    "Gas at the network's minimal fee, and the storage burn of creating an empty tz recipient; a contract is priced once entered",
                ),
            }),
            ..Default::default()
        })
    }
}

#[cfg(test)]
#[path = "../tests/send_stage_tezos.rs"]
mod tests;
