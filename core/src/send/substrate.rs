//! Shared Substrate hash and signing primitives. Runtime contracts are decoded from metadata.

use crate::send::error::SendError;

pub(super) fn decode_hash_hex(hex_str: &str) -> Result<[u8; 32], SendError> {
    let s = hex_str.strip_prefix("0x").unwrap_or(hex_str);
    let bytes =
        hex::decode(s).map_err(|e| SendError::Invalid(format!("hash decode: {e}").into()))?;
    bytes
        .try_into()
        .map_err(|_| SendError::Invalid(format!("hash wrong length: {}", hex_str).into()))
}

/// A mortal transaction's era, `sp_runtime::generic::Era::Mortal`: a period
/// and the phase within it of the block it is born at. The runtime counts
/// the era `current` falls in from `birth(current)`, signs that block's hash
/// (`CheckMortality`), and takes the transaction only while the birth block
/// is the one signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MortalEra {
    pub period: u64,
    pub phase: u64,
}

impl MortalEra {
    /// `Era::mortal(period, current)`: `period` rounded up to a power of two
    /// within 4..=65536, and `current`'s place in it, rounded down to a
    /// multiple of `period / 4096` where that is above one.
    pub(crate) fn new(period: u64, current: u64) -> Self {
        let period = period
            .checked_next_power_of_two()
            .unwrap_or(1 << 16)
            .clamp(4, 1 << 16);
        let quantize = (period >> 12).max(1);
        Self {
            period,
            phase: current % period / quantize * quantize,
        }
    }

    /// The block the era `current` falls in starts at.
    pub(crate) fn birth(self, current: u64) -> u64 {
        (current.max(self.phase) - self.phase) / self.period * self.period + self.phase
    }

    /// Its two bytes, little-endian: the period's power of two less one in
    /// the low four bits, the phase in units of `period / 4096` above them.
    pub(crate) fn encode(self) -> [u8; 2] {
        let quantize = (self.period >> 12).max(1);
        let exponent = (self.period.trailing_zeros().saturating_sub(1)).clamp(1, 15) as u16;
        (exponent | ((self.phase / quantize) << 4) as u16).to_le_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// Each era @polkadot/types builds from a period and a block, decoded
    /// back from its bytes (`substrate-transfers.json`, from
    /// tests/vectors/generate-substrate-transfer-vectors.cjs): the period
    /// rounded and clamped, the phase quantized above 4096, and the birth.
    #[test]
    fn eras_encode_as_polkadot_js_does() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/substrate-transfers.json"
        ))
        .unwrap();
        let eras = fixture["eras"].as_array().unwrap();
        for vector in eras {
            let number = |key: &str| vector[key].as_u64().unwrap();
            let era = MortalEra::new(number("requestedPeriod"), number("current"));
            let context = format!("{vector}");
            assert_eq!(
                format!("0x{}", hex::encode(era.encode())),
                vector["encoded"],
                "{context}"
            );
            assert_eq!(
                (era.period, era.phase),
                (number("period"), number("phase")),
                "{context}"
            );
            assert_eq!(era.birth(number("current")), number("birth"), "{context}");
        }
        assert!(eras.len() >= 12);
    }
}
