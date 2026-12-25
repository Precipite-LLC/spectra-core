// The send preview: one record for every chain, carrying what a quote costs
// and how much it can move, plus the fee terms a chain's signed transaction
// repeats.
//
// Every amount — fee, balance, maximum — is an exact decimal string. Nothing
// on the send path is a float.

use serde::Serialize;

/// A quote for a transfer of one asset.
#[derive(Debug, Clone, Default, Serialize, PartialEq, uniffi::Record)]
pub struct SendPreview {
    /// The fee, in the chain's gas asset.
    pub estimated_network_fee: String,
    /// What the sent asset holds, in its own unit.
    pub spendable_balance: String,
    /// The most of the sent asset that can go once the fee is paid.
    pub max_sendable: String,
    /// What the fee is based on: the rate it pays, or what it covers and how
    /// it was estimated, as a sentence each front end translates. None where
    /// the fee and its terms say it all: an EVM fee's terms are its rate.
    pub fee_basis: Option<crate::error::LocalizableMessage>,
    /// The transaction's size, where the builder measured it.
    pub estimated_transaction_bytes: Option<i64>,
    pub terms: SendFeeTerms,
}

impl SendPreview {
    /// The most the quoted transaction can cost: the budget it signs, where
    /// its terms state one, and otherwise its fee.
    pub(crate) fn maximum_fee(&self) -> &str {
        match &self.terms {
            SendFeeTerms::Budget { maximum_fee } => maximum_fee,
            _ => &self.estimated_network_fee,
        }
    }
}

/// What the fee is made of, where a chain's transaction states more than its
/// amount.
#[derive(Debug, Clone, Default, Serialize, PartialEq, uniffi::Enum)]
pub enum SendFeeTerms {
    /// The fee amount is all there is to it.
    #[default]
    Flat,
    /// The EIP-1559 fields the signed transaction carries; review and
    /// replacement start from them.
    Evm { terms: EvmFeeTerms },
    /// The coins a UTXO send selects, at the rate it pays.
    Utxo {
        fee_rate_sat_vb: u64,
        selected_input_count: i64,
        uses_change_output: bool,
        /// What the wallet's other coins are worth, in the chain's coin, that
        /// neither the balance nor the maximum counts: its Ordinals indexer
        /// lists only so many, and these may carry inscriptions or runes.
        unlisted_balance: Option<String>,
    },
    /// The transaction signs a budget the network charges its fee within:
    /// `maximum_fee`, in the chain's gas asset, is the most it can cost, and
    /// what the wallet has to hold beside the amount.
    Budget { maximum_fee: String },
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, uniffi::Record)]
pub struct EvmFeeTerms {
    pub nonce: i64,
    pub gas_limit: i64,
    pub max_fee_per_gas_gwei: String,
    pub max_priority_fee_per_gas_gwei: String,
}
