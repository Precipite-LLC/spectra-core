//! Exact fee units and durable signed-submission journaling.

fn invalid_fee() -> crate::error::SpectraBridgeError {
    crate::error::SpectraBridgeError::InvalidInput {
        reason: "fee must be a positive decimal that fits its precision and integer range".into(),
    }
}

/// Interpret the shortest decimal representation of a UI fee exactly. Floats
/// remain at the existing boundary; no rounding or saturating cast crosses it.
///
/// For a network whose transaction carries its fee as a `u64` of smallest
/// units, or none; a fee that does not fit is refused. One whose protocol
/// sets no such bound is read by [`wide_fee_units`].
pub fn fee_units(amount: &str, decimals: u32) -> Result<u64, crate::error::SpectraBridgeError> {
    u64::try_from(wide_fee_units(amount, decimals)?).map_err(|_| invalid_fee())
}

/// [`fee_units`] for a fee no protocol holds to a `u64`: gas priced in an
/// 18-decimal coin, as VTHO on VeChainThor and an EVM network's coin are,
/// whose `u64` ends at about 18.4 of it.
pub fn wide_fee_units(
    amount: &str,
    decimals: u32,
) -> Result<u128, crate::error::SpectraBridgeError> {
    crate::amount::decimal::to_units(amount, decimals)
        .filter(|&units| units > 0)
        .ok_or_else(invalid_fee)
}

#[cfg(test)]
mod fee_tests {
    use super::*;
    #[test]
    fn fees_never_round_or_saturate() {
        assert_eq!(fee_units("0.17", 6).unwrap(), 170000);
        assert_eq!(fee_units("0.01", 9).unwrap(), 10000000);
        assert_eq!(fee_units("0.000000001", 9).unwrap(), 1);
        for value in [
            "",
            "NaN",
            "-1",
            "0",
            "0.0000000001",
            "18446744073.709551616",
        ] {
            assert!(fee_units(value, 9).is_err(), "{value}");
        }
        assert!(fee_units("18446744073710", 6).is_err());
    }

    /// 20 VTHO is 2 × 10^19 of its smallest unit, past a `u64`, and a fee the
    /// network can charge. What no fee is stays refused.
    #[test]
    fn a_fee_past_u64_is_read_where_no_protocol_bounds_it() {
        assert!(fee_units("20", 18).is_err());
        assert_eq!(wide_fee_units("20", 18).unwrap(), 20 * 10u128.pow(18));
        assert_eq!(wide_fee_units("0.17", 6).unwrap(), 170_000);
        for value in ["", "NaN", "-1", "0", "0.0000000000000000001"] {
            assert!(wide_fee_units(value, 18).is_err(), "{value}");
        }
        assert!(wide_fee_units("340282366920938463464", 18).is_err());
    }
}

/// A signed transaction ready to submit, with the hash and nonce it will
/// land under, as its send record keeps it for a rebroadcast. Never include
/// the wallet seed or wallet signing keys.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PreparedSubmission {
    pub payload: SignedPayload,
    pub transaction_hash: Option<String>,
    pub nonce: Option<u64>,
}

/// A signed transaction in the form its network's nodes take it. The
/// endpoint's API names the form; a broadcast refuses any other.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SignedPayload {
    /// The transaction's bytes in hex, `0x`-prefixed where the network
    /// writes them so (EVM, Substrate): an Aptos transaction's BCS, a Tron
    /// transaction's protobuf, an ICP transfer's CBOR.
    Hex(String),
    /// The transaction's bytes in standard base64.
    Base64(String),
    /// A signed Kaspa transaction, which kaspa-rest takes as JSON.
    Kaspa(crate::api::kaspa_rest::KaspaTransaction),
    /// One that spends the coins of another the nodes may hold, which is
    /// submitted as its replacement.
    KaspaReplacement(crate::api::kaspa_rest::KaspaTransaction),
    /// A signed Filecoin message, which a Lotus node takes as JSON.
    Filecoin(crate::api::lotus_json_rpc::FilecoinSignedMessage),
    /// A Sui transaction's bytes and its signature, both base64.
    Sui {
        transaction: String,
        signature: String,
    },
    /// ICP staking's signed ingress calls, submitted in turn.
    IcpStaking(Vec<super::icp_staking::SignedIcpStakingCall>),
    /// A Starknet transfer, behind its account's deployment when it has
    /// none, submitted in turn.
    Starknet(Box<crate::api::starknet_json_rpc::StarknetSignedTransfer>),
    /// Zcash transactions in hex, each submitted once the one before is
    /// accepted: a TEX payment's hop to its ephemeral address, then the
    /// payment from there (ZIP-320).
    ZcashTransactions(Vec<String>),
    /// An inscription's two Bitcoin transactions in hex: the commit, and the
    /// reveal spending it, which is sent once a node has the commit.
    Inscription { commit: String, reveal: String },
    /// A Bitcoin stake: its staking transaction's bytes in hex, which a
    /// Bitcoin node takes once Babylon Genesis has the stake, and the
    /// Babylon Genesis transaction registering it, its `TxRaw` in standard
    /// base64.
    BabylonStake {
        staking_tx: String,
        registration: String,
    },
}

impl SignedPayload {
    /// The raw transaction a hex payload carries.
    pub(crate) fn raw_hex(&self) -> Result<&str, super::error::SendError> {
        match self {
            Self::Hex(raw)
            | Self::BabylonStake {
                staking_tx: raw, ..
            } => Ok(raw),
            _ => Err(super::error::SendError::invalid(
                "Signed transaction is not raw bytes",
            )),
        }
    }
}

/// What a person is shown, and what a sign-only send hands out: the signed
/// transaction as its network's tools take it.
impl std::fmt::Display for SignedPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hex(text) | Self::Base64(text) => f.write_str(text),
            // As `sui client execute-signed-tx` names its two parts.
            Self::Sui {
                transaction,
                signature,
            } => write!(
                f,
                "{}",
                serde_json::json!({ "tx_bytes": transaction, "signatures": [signature] })
            ),
            Self::Kaspa(transaction) | Self::KaspaReplacement(transaction) => {
                write!(f, "{}", transaction.request_body())
            }
            // What `Filecoin.MpoolPush` takes.
            Self::Filecoin(message) => write!(f, "{}", message.lotus_json()),
            Self::IcpStaking(calls) => {
                f.write_str(&serde_json::to_string(calls).map_err(|_| std::fmt::Error)?)
            }
            // As the submissions' parameters name each transaction.
            Self::Starknet(transfer) => write!(f, "{}", transfer.request_bodies()),
            // One raw transaction a line, in the order they are sent.
            Self::ZcashTransactions(raws) => f.write_str(&raws.join("\n")),
            Self::Inscription { commit, reveal } => write!(f, "{commit}\n{reveal}"),
            Self::BabylonStake {
                staking_tx,
                registration,
            } => write!(
                f,
                "{}",
                serde_json::json!({ "staking_tx": staking_tx, "registration_tx": registration })
            ),
        }
    }
}

pub(crate) fn bitcoin_transaction_id(raw: &str) -> Option<String> {
    let bytes = hex::decode(raw).ok()?;
    let tx: bitcoin::Transaction = bitcoin::consensus::deserialize(&bytes).ok()?;
    Some(tx.compute_txid().to_string())
}
