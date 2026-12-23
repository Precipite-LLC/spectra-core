//! How addresses are named, and the ones nothing is sent to.

use super::*;

impl Chain {
    /// Does a name typed as a destination resolve to an address on this chain?
    ///
    /// ENS is a registry deployed on Ethereum mainnet, so that is the only
    /// chain a `.eth` name is looked up for. The address it returns is a plain
    /// EVM address that would spend anywhere, but a name pointing at a mainnet
    /// contract need not point at anything on an L2 — a destination reached by
    /// name is accepted only where the registry that named it lives, which is
    /// the stricter of the two readings.
    pub fn resolves_ens_names(self) -> bool {
        matches!(self, Chain::Ethereum)
    }

    /// The addresses of this network that no one can spend from, by its own
    /// rules or its own documents: what is sent to one is destroyed, so no
    /// send goes there. A short list of what is proven, not of every address
    /// believed to be lost.
    ///
    /// - EVM and VeChainThor: the zero address, which no key's hash is known
    ///   to give and which an ERC-20 burn is recorded to.
    /// - Solana: the System Program, whose all-zero key is of small order,
    ///   which signature verification refuses, and the incinerator, whose
    ///   lamports the runtime burns at the end of the block.
    /// - Tron: the four burn addresses its developer documentation lists.
    /// - TON: the zero address, and the `blackhole_addr` of the network's
    ///   configuration parameter 5, whose balance is burned.
    /// - NEAR: `system`, the runtime's own name, which is no account.
    /// - XRP Ledger: the special addresses its documentation calls black
    ///   holes, whose keys no one knows.
    /// - Algorand: the zero address, as ARC-12 calls it.
    /// - Filecoin: `f099`, the burnt funds actor.
    /// - Sui: `0x0`, the sender of system transactions alone.
    /// - Aptos: `0x0`, the reserved address of the virtual machine.
    pub(crate) fn unspendable_addresses(self) -> &'static [&'static str] {
        if self.is_evm() || self.is_vechain() {
            return &["0x0000000000000000000000000000000000000000"];
        }
        match self {
            Self::Filecoin => return &["f099"],
            Self::FilecoinCalibration => return &["t099"],
            _ => {}
        }
        match self.mainnet_counterpart() {
            Self::Solana => &[
                "11111111111111111111111111111111",
                "1nc1nerator11111111111111111111111111111111",
            ],
            Self::Tron => &[
                "T9yD14Nj9j7xAB4dbGeiX9h8unkKHxuWwb",
                "T9yD14Nj9j7xAB4dbGeiX9h8unkKLxmGkn",
                "T9yD14Nj9j7xAB4dbGeiX9h8unkKT76qbH",
                "T9yD14Nj9j7xAB4dbGeiX9h8upfCg3PBbY",
            ],
            Self::Ton => &[
                "0:0000000000000000000000000000000000000000000000000000000000000000",
                "-1:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
            ],
            Self::Near => &["system"],
            Self::Xrp => &[
                "rrrrrrrrrrrrrrrrrrrrrhoLvTp",
                "rrrrrrrrrrrrrrrrrrrrBZbvji",
                "rrrrrrrrrrrrrrrrrNAMEtxvNvQ",
                "rrrrrrrrrrrrrrrrrrrn5RM1rHd",
            ],
            Self::Algorand => &["AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAY5HFKQ"],
            Self::Sui | Self::Aptos => {
                &["0x0000000000000000000000000000000000000000000000000000000000000000"]
            }
            _ => &[],
        }
    }
}
