//! Tezos: the network's chain id, the protocols whose operation encoding
//! `send::tezos` forges, the constants of each that size a transfer's
//! limits, burn and expiry, and the fee bakers take by default.
//!
//! A protocol is known by its hash. One is listed here once its
//! manager-operation encoding has been checked against Taquito's forger and
//! the network's own operations. Under one that is not, `send::tezos` signs
//! only bytes the network's nodes forge alike from the same operations, and
//! the constants they state are held to the newest listed protocol's
//! ([`TezosNetwork::unlisted`]). The sources and the dated readings that
//! confirm each value are in `audits/networks/notes.md`.

use super::*;

/// The constants of a protocol that a transfer's limits, burn and expiry are
/// sized by, all of which a node states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TezosConstants {
    /// How many blocks after it an operation's branch stays live for: a
    /// block includes an operation whose branch is at level `L` while its
    /// predecessor is at most at level `L + max_operations_ttl`, so the last
    /// that can is at level `L + max_operations_ttl + 1`.
    pub max_operations_ttl: u64,
    /// The mutez burned for each byte of storage an operation adds.
    pub cost_per_byte: u64,
    /// The storage bytes a transfer burns for when it creates the implicit
    /// account it pays.
    pub origination_size: u64,
    /// The most gas and storage one operation may name, and the most gas a
    /// block, so a batch, holds.
    pub hard_gas_limit_per_operation: u64,
    pub hard_storage_limit_per_operation: u64,
    pub hard_gas_limit_per_block: u64,
}

/// One Tezos protocol whose reveal and transaction encoding `send::tezos`
/// writes, with what a transfer under it is sized by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TezosProtocol {
    /// The protocol hash a node's `/chains/main/blocks/head/protocols`
    /// names.
    pub hash: &'static str,
    pub constants: TezosConstants,
    /// The gas an Ed25519 key's reveal uses as the first operation of a
    /// reveal-and-transfer batch, the batch's signature check included.
    pub reveal_gas: u64,
    /// The gas a transfer to an implicit account uses when it is not the
    /// first operation of its batch, and so bears no signature check.
    pub implicit_transfer_gas: u64,
}

/// Protocol 026, Ushuaia2, active on mainnet since level 16,046,689: the
/// emergency successor of 025 (`PsUshuai…`), whose manager-operation
/// encoding, gas costs and mempool filter it keeps. 025 applies no block
/// again, so it is not listed.
const USHUAIA2: TezosProtocol = TezosProtocol {
    hash: "PtUSHuaiA2pg9vB3Lruk6qkuvu55J41qxECxUuNRXj3HDFmykQy",
    constants: TezosConstants {
        max_operations_ttl: 600,
        cost_per_byte: 250,
        origination_size: 257,
        hard_gas_limit_per_operation: 1_040_000,
        hard_storage_limit_per_operation: 60_000,
        hard_gas_limit_per_block: 1_040_000,
    },
    reveal_gas: 171,
    implicit_transfer_gas: 2_101,
};

/// A Tezos network and the fee rule its bakers apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TezosNetwork {
    /// The chain id a node's `/chains/main/chain_id` answers, which every
    /// operation is checked against before it is signed.
    pub chain_id: &'static str,
    /// The protocols whose encoding `send::tezos` is checked against, the
    /// newest first.
    pub protocols: &'static [TezosProtocol],
    /// The default mempool filter of an Octez node: a batch pays at least
    /// `minimal_fee_mutez`, plus `nanotez_per_gas` for each unit of its gas
    /// limits and `nanotez_per_byte` for each byte of the signed operation.
    pub minimal_fee_mutez: u64,
    pub nanotez_per_gas: u64,
    pub nanotez_per_byte: u64,
    /// What a batch pays above that minimum.
    pub fee_margin_mutez: u64,
    /// The gas each operation may use beyond what a simulation used:
    /// octez-client's safety guard.
    pub gas_headroom: u64,
    /// The storage bytes a contract's own storage may grow beyond what a
    /// simulation saw. An account a transfer creates always takes
    /// `origination_size` exactly.
    pub storage_headroom: u64,
    /// How many blocks below the head an operation's branch is taken: a
    /// block two levels down is final under Tenderbake, so the branch cannot
    /// be reorganized away.
    pub branch_depth: u64,
}

const MAINNET: TezosNetwork = TezosNetwork {
    chain_id: "NetXdQprcVkpaWU",
    protocols: &[USHUAIA2],
    minimal_fee_mutez: 100,
    nanotez_per_gas: 100,
    nanotez_per_byte: 1_000,
    fee_margin_mutez: 100,
    gas_headroom: 100,
    storage_headroom: 20,
    branch_depth: 2,
};

/// Shadownet, the long-running test network that replaced Ghostnet, runs
/// mainnet's protocol and fee rule; only its chain id differs
/// (audits/networks/notes.md#tezos-shadownet-2026-11-30).
const SHADOWNET: TezosNetwork = TezosNetwork {
    chain_id: "NetXsqzbfFenSTS",
    ..MAINNET
};

impl Chain {
    /// This network's Tezos facts, or `None` elsewhere.
    pub(crate) fn tezos(self) -> Option<&'static TezosNetwork> {
        match self {
            Self::Tezos => Some(&MAINNET),
            Self::TezosShadownet => Some(&SHADOWNET),
            _ => None,
        }
    }

    /// [`Chain::tezos`], or the refusal a caller outside Tezos gets.
    pub(crate) fn tezos_network(self) -> Result<&'static TezosNetwork, RegistryError> {
        self.tezos().ok_or_else(|| self.not_in("Tezos"))
    }
}

impl TezosNetwork {
    /// The protocol `hash` names, when it is listed.
    pub(crate) fn protocol(&self, hash: &str) -> Option<&'static TezosProtocol> {
        self.protocols.iter().find(|protocol| protocol.hash == hash)
    }

    /// The protocol `hash` names, or the newest listed, whose constants
    /// bound those of one that is not.
    pub(crate) fn protocol_or_newest(&self, hash: &str) -> &'static TezosProtocol {
        self.protocol(hash).unwrap_or(&self.protocols[0])
    }

    /// What a transfer under a protocol that is not listed is sized by, when
    /// its nodes state `stated`: `None` where a byte of storage or a new
    /// account burns more than under the newest listed protocol, or an
    /// operation stays live for over twice as long. The burn is counted at
    /// the listed cost, which it cannot exceed; a limit is the lower of the
    /// two; and an operation is taken to live no shorter than the listed
    /// time, since one called expired while it can still be included could
    /// be paid twice.
    pub(crate) fn unlisted(&self, stated: &TezosConstants) -> Option<TezosConstants> {
        let newest = self.protocols[0].constants;
        (stated.cost_per_byte <= newest.cost_per_byte
            && stated.origination_size <= newest.origination_size
            && stated.max_operations_ttl <= 2 * newest.max_operations_ttl)
            .then(|| TezosConstants {
                max_operations_ttl: stated.max_operations_ttl.max(newest.max_operations_ttl),
                hard_gas_limit_per_operation: stated
                    .hard_gas_limit_per_operation
                    .min(newest.hard_gas_limit_per_operation),
                hard_storage_limit_per_operation: stated
                    .hard_storage_limit_per_operation
                    .min(newest.hard_storage_limit_per_operation),
                hard_gas_limit_per_block: stated
                    .hard_gas_limit_per_block
                    .min(newest.hard_gas_limit_per_block),
                ..newest
            })
    }

    /// The least a batch with `gas` units of gas limits, `bytes` long once
    /// signed, pays bakers that run the default filter, in mutez.
    pub(crate) fn minimal_fee(&self, gas: u64, bytes: u64) -> Option<u64> {
        let nanotez = u128::from(gas)
            .checked_mul(u128::from(self.nanotez_per_gas))?
            .checked_add(u128::from(bytes).checked_mul(u128::from(self.nanotez_per_byte))?)?;
        u64::try_from(nanotez.div_ceil(1_000))
            .ok()?
            .checked_add(self.minimal_fee_mutez)
    }
}
