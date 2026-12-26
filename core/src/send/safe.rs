//! Safe (safe-global, formerly Gnosis Safe) multisig accounts on EVM
//! networks: a proxy contract whose owners sign a `SafeTx` (EIP-712) and
//! whose `execTransaction` runs it once a threshold of them has.
//!
//! Only a proxy Safe's own factories deploy, delegating to an official
//! singleton of a supported version, is accepted: its owners, threshold and
//! nonce are what the contract says, and what it runs is what they signed.
//! Signatures are verified here before they count: an ECDSA signature over
//! the transaction's hash (`v` 27 or 28) or over its `eth_sign` digest (`v`
//! 31 or 32), recovered to an owner. Approved-hash (`v` 1) and contract
//! (`v` 0) signatures only the Safe itself can check, so they are refused.
//!
//! A batch is a delegate call to one of Safe's own batch contracts
//! ([`BATCH_CONTRACTS`]), read into the plain calls it makes, each held to
//! what a single one is; every other delegate call is refused.
//!
//! A Safe changes its owners and threshold by calling itself: such calls are
//! read, and held to what the contract would accept, by running each on the
//! list it keeps ([`OwnerCall`]). Any other call to the Safe itself is
//! refused. A new Safe is deployed through Safe's own factory
//! ([`SafeDeployment`]).
//!
//! Signed transactions travel as data, in the shape Safe's own SDK holds
//! one: the Safe, its network, its version, the `SafeTransactionData` and
//! the signatures by signer. Safe's hosted Transaction Service, which needs
//! an API key, is never asked.

use num_bigint::BigUint;
use serde::{Deserialize, Serialize};

use crate::api::evm_safe::{EvmAddress, SENTINEL, SafeState, is_official_proxy};
use crate::derivation::evm::keccak256;
use crate::send::error::SendError;

/// The Safe versions accepted, each with its singletons: `Safe` and
/// `SafeL2`, at every address `safe-deployments` 1.37.63 lists for them
/// (canonical, eip155 and zkSync deployments). Each address is a CREATE2
/// address committing to the official bytecode, so code found there on any
/// network is that code.
const SINGLETONS: [(&str, &str); 10] = [
    ("1.3.0", "d9db270c1b5e3bd161e8c8503c55ceabee709552"),
    ("1.3.0", "69f4d1788e39c87893c980c06edf4b7f686e2938"),
    ("1.3.0", "b00ce5cccdef57e539ddced01df43a13855d9910"),
    ("1.3.0", "3e5c63644e683549055b9be8653de26e0b4cd36e"),
    ("1.3.0", "fb1bffc9d739b8d520daf37df666da4c687191ea"),
    ("1.3.0", "1727c2c531cf966f902e5927b98490fdfb3b2b70"),
    ("1.4.1", "41675c099f32341bf84bfc5382af534df5c7461a"),
    ("1.4.1", "c35f063962328ac65ced5d4c3fc5def8dec68dfa"),
    ("1.4.1", "29fcb43b46531bca003ddc8fcb67ffe91900c762"),
    ("1.4.1", "610fca2e0279fa1f8c00c8c2f71df522ad469380"),
];

/// One of Safe's own batch contracts.
struct BatchContract {
    version: &'static str,
    /// `MultiSendCallOnly`, which delegates no call of a batch further.
    call_only: bool,
    address: &'static str,
    /// Keccak-256 of its code.
    code_hash: &'static str,
}

const fn batch_contract(
    version: &'static str,
    call_only: bool,
    address: &'static str,
    code_hash: &'static str,
) -> BatchContract {
    BatchContract {
        version,
        call_only,
        address,
        code_hash,
    }
}

/// Safe's batch contracts, `MultiSend` and `MultiSendCallOnly` of the same
/// versions, at every address `safe-deployments` lists for them (canonical,
/// eip155 and zkSync deployments).
const BATCH_CONTRACTS: [BatchContract; 10] = [
    batch_contract(
        "1.3.0",
        false,
        "a238cbeb142c10ef7ad8442c6d1f9e89e07e7761",
        "0208282bd262360d0320862c5ac70f375f5ed3b9d89a83a615b4d398415bdc83",
    ),
    batch_contract(
        "1.3.0",
        false,
        "998739bfdaadde7c933b942a68053933098f9eda",
        "81db0e4afdf5178583537b58c5ad403bd47a4ac7f9bde2442ef3e341d433126a",
    ),
    batch_contract(
        "1.3.0",
        false,
        "0dfcccb95225ffb03c6fbb2559b530c2b7c8a912",
        "d9aa004a59b3738a108e747e578ae409b84e9f3ffd689d81b10f4d96000c5f5c",
    ),
    batch_contract(
        "1.3.0",
        true,
        "40a2accbd92bca938b02010e17a5b8929b49130d",
        "a9865ac2d9c7a1591619b188c4d88167b50df6cc0c5327fcbd1c8c75f7c066ad",
    ),
    batch_contract(
        "1.3.0",
        true,
        "a1dabef33b3b82c7814b6d82a79e50f4ac44102b",
        "a9865ac2d9c7a1591619b188c4d88167b50df6cc0c5327fcbd1c8c75f7c066ad",
    ),
    batch_contract(
        "1.3.0",
        true,
        "f220d3b4dfb23c4ade8c88e526c1353abacbc38f",
        "064ddbf252714bcd4cb79f679e8c12df96d998ce07bbb13b3118c1dbf4a31942",
    ),
    batch_contract(
        "1.4.1",
        false,
        "38869bf66a61cf6bdb996a6ae40d5853fd43b526",
        "0e4f7fc66550a322d1e7688e181b75e217e662a4f3f4d6a29b22bc61217c4b77",
    ),
    batch_contract(
        "1.4.1",
        false,
        "309d0b190fecca8e1d5d8309a16f7e3cb133e885",
        "cb372f27aba6983e7b54997ebb4a75c35876b2a279238ab914c5415de1e95137",
    ),
    batch_contract(
        "1.4.1",
        true,
        "9641d764fc13c8b624c04430c7356c1c7c8102e2",
        "ecd5bd14a08c5d2122379900b2f272bdf107a7e92423c10dd5fe3254386c9939",
    ),
    batch_contract(
        "1.4.1",
        true,
        "0408ef011960d02349d50286d20531229bcef773",
        "44c70b30fed5c3a07358a52c2fb028f651031010ef99e4d8c3b45c208e88a264",
    ),
];

/// `keccak256("EIP712Domain(uint256 chainId,address verifyingContract)")`,
/// the domain of every Safe from 1.3.0.
const DOMAIN_TYPEHASH: &str = "47e79534a245952e8b16893a336b85a3d9ea9fa8c573f3d803afb92a79469218";
/// `keccak256("SafeTx(address to,uint256 value,bytes data,uint8 operation,
/// uint256 safeTxGas,uint256 baseGas,uint256 gasPrice,address gasToken,
/// address refundReceiver,uint256 nonce)")`.
const SAFE_TX_TYPEHASH: &str = "bb8310d486368db6bd6f849402fdd73ad53d316b5a4b2644ad6efe0f941286d8";
/// `execTransaction(address,uint256,bytes,uint8,uint256,uint256,uint256,
/// address,address,bytes)`.
const SEL_EXEC_TRANSACTION: [u8; 4] = [0x6a, 0x76, 0x12, 0x02];
/// `multiSend(bytes)`.
const SEL_MULTI_SEND: [u8; 4] = [0x8d, 0x80, 0xff, 0x0a];

/// `addOwnerWithThreshold(address,uint256)`.
const SEL_ADD_OWNER: [u8; 4] = [0x0d, 0x58, 0x2f, 0x13];
/// `removeOwner(address,address,uint256)`.
const SEL_REMOVE_OWNER: [u8; 4] = [0xf8, 0xdc, 0x5d, 0xd9];
/// `swapOwner(address,address,address)`.
const SEL_SWAP_OWNER: [u8; 4] = [0xe3, 0x18, 0xb5, 0x2b];
/// `changeThreshold(uint256)`.
const SEL_CHANGE_THRESHOLD: [u8; 4] = [0x69, 0x4e, 0x80, 0xc3];
/// `enableModule(address)`.
const SEL_ENABLE_MODULE: [u8; 4] = [0x61, 0x0b, 0x59, 0x25];
/// `disableModule(address,address)`.
const SEL_DISABLE_MODULE: [u8; 4] = [0xe0, 0x09, 0xcf, 0xde];
/// `setGuard(address)`.
const SEL_SET_GUARD: [u8; 4] = [0xe1, 0x9a, 0x9d, 0xd9];
/// `setFallbackHandler(address)`.
const SEL_SET_FALLBACK_HANDLER: [u8; 4] = [0xf0, 0x8a, 0x03, 0x23];
/// `setup(address[],uint256,address,bytes,address,address,uint256,address)`.
const SEL_SETUP: [u8; 4] = [0xb6, 0x3e, 0x80, 0x0d];
/// `createProxyWithNonce(address,bytes,uint256)`.
const SEL_CREATE_PROXY: [u8; 4] = [0x16, 0x88, 0xf0, 0xb9];

/// The version an official singleton runs, or `None` for any other address.
pub(crate) fn official_singleton(singleton: &EvmAddress) -> Option<&'static str> {
    let hex = hex::encode(singleton);
    SINGLETONS
        .iter()
        .find(|(_, address)| *address == hex)
        .map(|(version, _)| *version)
}

/// The policy a Safe enforces, once its proxy and singleton are official.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SafePolicy {
    pub version: String,
    /// Lowercase `0x…` addresses, as the Safe lists them.
    pub owners: Vec<String>,
    pub threshold: u64,
}

/// The Safe's policy, refused unless the account is an official proxy
/// delegating to an official singleton of a supported version, which
/// reports that version and a threshold its owners can meet.
pub(crate) fn policy(state: &SafeState) -> Result<SafePolicy, SendError> {
    if state.code.is_empty() {
        return Err(SendError::invalid(
            "This address holds no contract: it is not a Safe.",
        ));
    }
    if !is_official_proxy(&state.code) {
        return Err(SendError::invalid(
            "This contract is not an official Safe proxy of version 1.3.0 or 1.4.1.",
        ));
    }
    let version = official_singleton(&state.singleton).ok_or_else(|| {
        SendError::invalid(
            "This Safe runs a singleton that is not an official Safe 1.3.0 or 1.4.1 deployment.",
        )
    })?;
    if state.version != version {
        return Err(SendError::invalid(
            "The Safe reports another version than its singleton's.",
        ));
    }
    if state.threshold == 0 || state.threshold > state.owners.len() as u64 {
        return Err(SendError::invalid(
            "The Safe's threshold is not one its owners can meet.",
        ));
    }
    Ok(SafePolicy {
        version: version.to_string(),
        owners: state.owners.iter().map(address_text).collect(),
        threshold: state.threshold,
    })
}

/// What can move or block the Safe's funds beside its owners: each
/// enabled module and a guard.
pub(crate) fn warnings(state: &SafeState) -> Vec<crate::error::LocalizableMessage> {
    let mut warnings: Vec<crate::error::LocalizableMessage> = state
        .modules
        .iter()
        .map(|module| {
            crate::error::LocalizableMessage::new(
                "Module %@ can move this Safe's funds without its owners' signatures.",
                [address_text(module)],
            )
        })
        .collect();
    if state.more_modules {
        warnings.push("More modules are enabled than were read.".into());
    }
    if let Some(guard) = state.guard {
        warnings.push(crate::error::LocalizableMessage::new(
            "Guard %@ checks every transaction and can block it.",
            [address_text(&guard)],
        ));
    }
    warnings
}

pub(crate) fn address_text(address: &EvmAddress) -> String {
    format!("0x{}", hex::encode(address))
}

pub(crate) fn parse_address(text: &str) -> Result<EvmAddress, SendError> {
    let digits = text.trim().strip_prefix("0x").unwrap_or(text.trim());
    hex::decode(digits)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| SendError::invalid("Not an EVM address."))
}

/// A whole number as Safe's SDK writes one: a decimal string, or a JSON
/// number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum Number {
    Text(String),
    Integer(u64),
}

impl Number {
    fn value(&self) -> Result<BigUint, SendError> {
        let invalid = || SendError::invalid("A Safe transaction's numbers are whole numbers.");
        match self {
            Self::Integer(value) => Ok(BigUint::from(*value)),
            Self::Text(text) if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) => {
                text.parse().map_err(|_| invalid())
            }
            Self::Text(_) => Err(invalid()),
        }
    }
}

/// `SafeTransactionData`, field for field as protocol-kit names them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SafeTransactionData {
    pub to: String,
    value: Number,
    pub data: String,
    pub operation: u8,
    safe_tx_gas: Number,
    base_gas: Number,
    gas_price: Number,
    gas_token: String,
    refund_receiver: String,
    nonce: Number,
}

/// One owner's signature, as `0x…` 65 bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SafeSignatureData {
    pub signer: String,
    pub data: String,
}

/// A Safe transaction and its signatures, as one owner hands them to the
/// next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SafeSessionData {
    pub safe: String,
    pub chain_id: u64,
    pub version: String,
    pub transaction: SafeTransactionData,
    pub signatures: Vec<SafeSignatureData>,
}

/// A Safe transaction's fields, each read and range-checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SafeTx {
    pub to: EvmAddress,
    pub value: BigUint,
    pub data: Vec<u8>,
    pub operation: u8,
    pub safe_tx_gas: BigUint,
    pub base_gas: BigUint,
    pub gas_price: BigUint,
    pub gas_token: EvmAddress,
    pub refund_receiver: EvmAddress,
    pub nonce: u64,
}

fn below_2_256(value: BigUint) -> Result<BigUint, SendError> {
    if value.bits() > 256 {
        return Err(SendError::invalid(
            "A Safe transaction's number is past 2^256.",
        ));
    }
    Ok(value)
}

fn hex_bytes(text: &str) -> Result<Vec<u8>, SendError> {
    let digits = text.trim().strip_prefix("0x").unwrap_or(text.trim());
    hex::decode(digits).map_err(|_| SendError::invalid("Not hex data."))
}

impl SafeTransactionData {
    pub(crate) fn parse(&self) -> Result<SafeTx, SendError> {
        if self.operation > 1 {
            return Err(SendError::invalid(
                "A Safe transaction is a call (0) or a delegate call (1).",
            ));
        }
        let nonce = self.nonce.value()?;
        Ok(SafeTx {
            to: parse_address(&self.to)?,
            value: below_2_256(self.value.value()?)?,
            data: hex_bytes(&self.data)?,
            operation: self.operation,
            safe_tx_gas: below_2_256(self.safe_tx_gas.value()?)?,
            base_gas: below_2_256(self.base_gas.value()?)?,
            gas_price: below_2_256(self.gas_price.value()?)?,
            gas_token: parse_address(&self.gas_token)?,
            refund_receiver: parse_address(&self.refund_receiver)?,
            nonce: u64::try_from(&nonce)
                .map_err(|_| SendError::invalid("The Safe nonce is out of range."))?,
        })
    }
}

impl SafeTx {
    /// A plain call: `value` wei and `data` to `to`, no refund, at `nonce`.
    pub(crate) fn call(to: EvmAddress, value: u128, data: Vec<u8>, nonce: u64) -> Self {
        Self {
            to,
            value: BigUint::from(value),
            data,
            operation: 0,
            safe_tx_gas: BigUint::ZERO,
            base_gas: BigUint::ZERO,
            gas_price: BigUint::ZERO,
            gas_token: [0; 20],
            refund_receiver: [0; 20],
            nonce,
        }
    }

    /// A batch of `calls`, plain ones, which the Safe runs whole or not at
    /// all by delegating to `contract` ([`batch_contracts`]), at `nonce`.
    pub(crate) fn batch(contract: EvmAddress, calls: &[SafeTx], nonce: u64) -> Self {
        let mut packed = Vec::new();
        for call in calls {
            packed.push(call.operation);
            packed.extend(call.to);
            packed.extend(uint_word(&call.value));
            packed.extend(uint_word(&BigUint::from(call.data.len())));
            packed.extend(&call.data);
        }
        let mut data = SEL_MULTI_SEND.to_vec();
        data.extend(uint_word(&BigUint::from(32u8)));
        data.extend(bytes_argument(&packed));
        Self {
            operation: 1,
            ..Self::call(contract, 0, data, nonce)
        }
    }

    /// Whether any of the refund fields is set. With `gasPrice` zero the
    /// Safe pays nothing, but `safeTxGas` and `baseGas` still change how a
    /// failed inner call ends, and core builds every one of them zero.
    fn pays_refund(&self) -> bool {
        self.safe_tx_gas != BigUint::ZERO
            || self.base_gas != BigUint::ZERO
            || self.gas_price != BigUint::ZERO
            || self.gas_token != [0; 20]
            || self.refund_receiver != [0; 20]
    }

    /// Whether this changes who controls the Safe `safe`: one of its calls,
    /// all of them read ([`Self::calls`]), goes to the Safe itself with data.
    pub(crate) fn changes_control(&self, safe: &EvmAddress) -> Result<bool, SendError> {
        Ok(self
            .calls()?
            .iter()
            .any(|call| call.to == *safe && !call.data.is_empty()))
    }

    /// The calls the Safe makes when it runs this, in order, each a plain
    /// one: its own, or those of the batch it delegates to one of Safe's own
    /// batch contracts. Any other delegate call, one within a batch
    /// included, and a batch not written as the contract's ABI has it, is
    /// refused.
    pub(crate) fn calls(&self) -> Result<Vec<SafeTx>, SendError> {
        if self.operation == 0 {
            return Ok(vec![self.clone()]);
        }
        let delegate = || {
            SendError::invalid(
                "A delegate call runs other code as the Safe itself; Spectra does not sign one.",
            )
        };
        let unread = || {
            SendError::invalid("Spectra cannot read this batch of calls, so it signs none of it.")
        };
        // The Safe drops a delegate call's value.
        let to = hex::encode(self.to);
        if BATCH_CONTRACTS
            .iter()
            .all(|contract| contract.address != to)
            || self.value != BigUint::ZERO
        {
            return Err(delegate());
        }
        let mut packed = batch(&self.data).ok_or_else(unread)?;
        if packed.is_empty() {
            return Err(unread());
        }
        let mut calls = Vec::new();
        while !packed.is_empty() {
            let (call, rest) = packed_call(packed).ok_or_else(unread)?;
            if call.operation != 0 {
                return Err(delegate());
            }
            calls.push(SafeTx {
                nonce: self.nonce,
                ..call
            });
            packed = rest;
        }
        Ok(calls)
    }

    pub(crate) fn data(&self) -> SafeTransactionData {
        SafeTransactionData {
            to: address_text(&self.to),
            value: Number::Text(self.value.to_string()),
            data: format!("0x{}", hex::encode(&self.data)),
            operation: self.operation,
            safe_tx_gas: Number::Text(self.safe_tx_gas.to_string()),
            base_gas: Number::Text(self.base_gas.to_string()),
            gas_price: Number::Text(self.gas_price.to_string()),
            gas_token: address_text(&self.gas_token),
            refund_receiver: address_text(&self.refund_receiver),
            nonce: Number::Integer(self.nonce),
        }
    }

    /// The Safe's domain separator on `chain_id`.
    pub(crate) fn domain_separator(chain_id: u64, safe: &EvmAddress) -> [u8; 32] {
        let mut encoded = Vec::with_capacity(96);
        encoded.extend(hex::decode(DOMAIN_TYPEHASH).expect("constant"));
        encoded.extend(uint_word(&BigUint::from(chain_id)));
        encoded.extend(address_word(safe));
        keccak256(&encoded)
    }

    /// `keccak256(abi.encode(SAFE_TX_TYPEHASH, …))`.
    pub(crate) fn struct_hash(&self) -> [u8; 32] {
        let mut encoded = Vec::with_capacity(352);
        encoded.extend(hex::decode(SAFE_TX_TYPEHASH).expect("constant"));
        encoded.extend(address_word(&self.to));
        encoded.extend(uint_word(&self.value));
        encoded.extend(keccak256(&self.data));
        encoded.extend(uint_word(&BigUint::from(self.operation)));
        encoded.extend(uint_word(&self.safe_tx_gas));
        encoded.extend(uint_word(&self.base_gas));
        encoded.extend(uint_word(&self.gas_price));
        encoded.extend(address_word(&self.gas_token));
        encoded.extend(address_word(&self.refund_receiver));
        encoded.extend(uint_word(&BigUint::from(self.nonce)));
        keccak256(&encoded)
    }

    /// The hash the owners sign and `execTransaction` checks: EIP-712's
    /// `keccak256(0x1901 ‖ domainSeparator ‖ structHash)`.
    pub(crate) fn hash(&self, chain_id: u64, safe: &EvmAddress) -> [u8; 32] {
        let mut encoded = vec![0x19, 0x01];
        encoded.extend(Self::domain_separator(chain_id, safe));
        encoded.extend(self.struct_hash());
        keccak256(&encoded)
    }

    /// `execTransaction` with `signatures`, the owners' signatures in
    /// ascending owner order.
    pub(crate) fn exec_calldata(&self, signatures: &[u8]) -> Vec<u8> {
        let data = bytes_argument(&self.data);
        let mut out = SEL_EXEC_TRANSACTION.to_vec();
        out.extend(address_word(&self.to));
        out.extend(uint_word(&self.value));
        out.extend(uint_word(&BigUint::from(10u32 * 32)));
        out.extend(uint_word(&BigUint::from(self.operation)));
        out.extend(uint_word(&self.safe_tx_gas));
        out.extend(uint_word(&self.base_gas));
        out.extend(uint_word(&self.gas_price));
        out.extend(address_word(&self.gas_token));
        out.extend(address_word(&self.refund_receiver));
        out.extend(uint_word(&BigUint::from(10 * 32 + data.len())));
        out.extend(data);
        out.extend(bytes_argument(signatures));
        out
    }
}

/// The `MultiSendCallOnly` contracts, those of `version` first, each with
/// Keccak-256 of its code: which of them a network has is its own to say.
pub(crate) fn batch_contracts(version: &str) -> Vec<(EvmAddress, &'static str)> {
    let mut contracts: Vec<&BatchContract> = BATCH_CONTRACTS
        .iter()
        .filter(|contract| contract.call_only)
        .collect();
    contracts.sort_by_key(|contract| contract.version != version);
    contracts
        .into_iter()
        .map(|contract| (constant_address(contract.address), contract.code_hash))
        .collect()
}

/// A listed contract's address.
fn constant_address(digits: &str) -> EvmAddress {
    let mut address = [0; 20];
    hex::decode_to_slice(digits, &mut address).expect("constant");
    address
}

/// `bytes` as the ABI writes a `bytes` argument: its length in a word, then
/// itself, padded with zeros to a whole one.
fn bytes_argument(bytes: &[u8]) -> Vec<u8> {
    let mut out = uint_word(&BigUint::from(bytes.len())).to_vec();
    out.extend(bytes);
    out.resize(32 + bytes.len().div_ceil(32) * 32, 0);
    out
}

/// `data`'s selector and its `N` argument words, or `None` where it is any
/// other length: what a contract makes of bytes missing or left over is its
/// own to say.
pub(crate) fn arguments<const N: usize>(data: &[u8]) -> Option<([u8; 4], [&[u8]; N])> {
    let (selector, words) = data.split_first_chunk::<4>()?;
    let words: Vec<&[u8]> = words.chunks(32).collect();
    (data.len() == 4 + N * 32).then_some((*selector, words.try_into().ok()?))
}

/// The address an argument word holds, or `None` where its upper bytes are
/// not zero.
pub(crate) fn address_argument(word: &[u8]) -> Option<EvmAddress> {
    let (padding, address) = word.split_at_checked(12)?;
    if padding.iter().any(|byte| *byte != 0) {
        return None;
    }
    address.try_into().ok()
}

/// A word that counts bytes, or `None` past what memory holds.
fn length(word: &[u8]) -> Option<usize> {
    usize::try_from(&BigUint::from_bytes_be(word)).ok()
}

/// The packed calls `data` gives `multiSend(bytes)`: its one argument, at the
/// offset every encoder writes and padded with zeros to a whole word, with
/// nothing after it.
fn batch(data: &[u8]) -> Option<&[u8]> {
    let arguments = data.strip_prefix(&SEL_MULTI_SEND)?;
    let (offset, arguments) = arguments.split_first_chunk::<32>()?;
    let (size, padded) = arguments.split_first_chunk::<32>()?;
    let size = length(size)?;
    if length(offset)? != 32 || padded.len() != size.checked_next_multiple_of(32)? {
        return None;
    }
    let (packed, padding) = padded.split_at(size);
    padding.iter().all(|byte| *byte == 0).then_some(packed)
}

/// The first of a batch's packed calls and what follows it: the operation in
/// a byte, `to` in 20, the value and the data's length in 32 each, the data
/// (`MultiSend.sol`).
fn packed_call(packed: &[u8]) -> Option<(SafeTx, &[u8])> {
    let ([operation], packed) = packed.split_first_chunk::<1>()?;
    let (to, packed) = packed.split_first_chunk::<20>()?;
    let (value, packed) = packed.split_first_chunk::<32>()?;
    let (size, packed) = packed.split_first_chunk::<32>()?;
    let (data, rest) = packed.split_at_checked(length(size)?)?;
    Some((
        SafeTx {
            value: BigUint::from_bytes_be(value),
            operation: *operation,
            ..SafeTx::call(*to, 0, data.to_vec(), 0)
        },
        rest,
    ))
}

fn uint_word(value: &BigUint) -> [u8; 32] {
    let bytes = value.to_bytes_be();
    let mut word = [0; 32];
    word[32 - bytes.len()..].copy_from_slice(&bytes);
    word
}

fn address_word(address: &EvmAddress) -> [u8; 32] {
    let mut word = [0; 32];
    word[12..].copy_from_slice(address);
    word
}

/// A call a Safe makes to itself to change its owners or threshold
/// (`OwnerManager.sol`, the same in 1.3.0 and 1.4.1). The contract keeps its
/// owners as a list in which each names the next, so a call that takes one
/// out names the owner before it, [`SENTINEL`] before the first.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OwnerCall {
    /// Puts `owner` first in the list.
    Add {
        owner: EvmAddress,
        threshold: BigUint,
    },
    Remove {
        previous: EvmAddress,
        owner: EvmAddress,
        threshold: BigUint,
    },
    /// Puts `new` where `old` was.
    Swap {
        previous: EvmAddress,
        old: EvmAddress,
        new: EvmAddress,
    },
    Threshold(BigUint),
}

impl OwnerCall {
    /// The change `data` asks of the Safe, `None` where it is another
    /// function's call. One whose arguments are not all there, or not
    /// written as the ABI has them, is refused.
    fn read(data: &[u8]) -> Result<Option<Self>, SendError> {
        let read = match data.first_chunk::<4>() {
            Some(&SEL_ADD_OWNER) => arguments::<2>(data).and_then(|(_, [owner, threshold])| {
                Some(Self::Add {
                    owner: address_argument(owner)?,
                    threshold: BigUint::from_bytes_be(threshold),
                })
            }),
            Some(&SEL_REMOVE_OWNER) => {
                arguments::<3>(data).and_then(|(_, [previous, owner, threshold])| {
                    Some(Self::Remove {
                        previous: address_argument(previous)?,
                        owner: address_argument(owner)?,
                        threshold: BigUint::from_bytes_be(threshold),
                    })
                })
            }
            Some(&SEL_SWAP_OWNER) => arguments::<3>(data).and_then(|(_, [previous, old, new])| {
                Some(Self::Swap {
                    previous: address_argument(previous)?,
                    old: address_argument(old)?,
                    new: address_argument(new)?,
                })
            }),
            Some(&SEL_CHANGE_THRESHOLD) => arguments::<1>(data)
                .map(|(_, [threshold])| Self::Threshold(BigUint::from_bytes_be(threshold))),
            _ => return Ok(None),
        };
        read.map(Some).ok_or_else(|| {
            SendError::invalid(
                "Spectra cannot read this change of the Safe's owners, so it does not sign it.",
            )
        })
    }

    fn data(&self) -> Vec<u8> {
        let (selector, words) = match self {
            Self::Add { owner, threshold } => (
                SEL_ADD_OWNER,
                vec![address_word(owner), uint_word(threshold)],
            ),
            Self::Remove {
                previous,
                owner,
                threshold,
            } => (
                SEL_REMOVE_OWNER,
                vec![
                    address_word(previous),
                    address_word(owner),
                    uint_word(threshold),
                ],
            ),
            Self::Swap { previous, old, new } => (
                SEL_SWAP_OWNER,
                vec![address_word(previous), address_word(old), address_word(new)],
            ),
            Self::Threshold(threshold) => (SEL_CHANGE_THRESHOLD, vec![uint_word(threshold)]),
        };
        let mut data = selector.to_vec();
        data.extend(words.concat());
        data
    }
}

/// Refuse an owner no Safe takes (`GS203`): the zero address, the list's
/// sentinel, and the Safe itself.
fn refuse_owner(safe: &EvmAddress, owner: &EvmAddress) -> Result<(), SendError> {
    if *owner == [0; 20] || *owner == SENTINEL || owner == safe {
        return Err(SendError::refused(
            "%@ cannot be an owner of this Safe.",
            [address_text(owner)],
        ));
    }
    Ok(())
}

/// A Safe's owners, in its list's order, and threshold, as the contract
/// changes them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnerList {
    safe: EvmAddress,
    owners: Vec<EvmAddress>,
    threshold: u64,
}

impl OwnerList {
    fn of(safe: &EvmAddress, policy: &SafePolicy) -> Result<Self, SendError> {
        Ok(Self {
            safe: *safe,
            owners: policy
                .owners
                .iter()
                .map(|owner| parse_address(owner))
                .collect::<Result<_, _>>()?,
            threshold: policy.threshold,
        })
    }

    /// The owner the list names before the one at `index`.
    fn before(&self, index: usize) -> EvmAddress {
        index
            .checked_sub(1)
            .and_then(|before| self.owners.get(before))
            .copied()
            .unwrap_or(SENTINEL)
    }

    /// Where the list has `owner` right after `previous`; anything else the
    /// contract refuses (`GS205`).
    fn position(&self, previous: &EvmAddress, owner: &EvmAddress) -> Result<usize, SendError> {
        self.owners
            .iter()
            .position(|known| known == owner)
            .filter(|index| self.before(*index) == *previous)
            .ok_or_else(|| {
                SendError::refused(
                    "The Safe does not list %@ right after %@, so it would refuse this change of its owners.",
                    [address_text(owner), address_text(previous)],
                )
            })
    }

    fn refuse_new(&self, owner: &EvmAddress) -> Result<(), SendError> {
        refuse_owner(&self.safe, owner)?;
        if self.owners.contains(owner) {
            return Err(SendError::refused(
                "%@ is already one of the Safe's owners, so the Safe would refuse this change.",
                [address_text(owner)],
            ));
        }
        Ok(())
    }

    fn set_threshold(&mut self, threshold: &BigUint) -> Result<(), SendError> {
        self.threshold = u64::try_from(threshold)
            .ok()
            .filter(|threshold| (1..=self.owners.len() as u64).contains(threshold))
            .ok_or_else(|| {
                SendError::refused(
                    "A threshold of %@ is not one the Safe's %@ owners can meet, so the Safe would refuse this change.",
                    [threshold.to_string(), self.owners.len().to_string()],
                )
            })?;
        Ok(())
    }

    /// Run `call` as the contract does, refused where it would revert.
    fn run(&mut self, call: &OwnerCall) -> Result<(), SendError> {
        match call {
            OwnerCall::Add { owner, threshold } => {
                self.refuse_new(owner)?;
                self.owners.insert(0, *owner);
                self.set_threshold(threshold)
            }
            OwnerCall::Remove {
                previous,
                owner,
                threshold,
            } => {
                let index = self.position(previous, owner)?;
                self.owners.remove(index);
                self.set_threshold(threshold)
            }
            OwnerCall::Swap { previous, old, new } => {
                self.refuse_new(new)?;
                let index = self.position(previous, old)?;
                self.owners[index] = *new;
                Ok(())
            }
            OwnerCall::Threshold(threshold) => self.set_threshold(threshold),
        }
    }
}

/// The calls the Safe `safe` makes to itself to go from `policy` to `owners`
/// and `threshold`, the fewest there are: an owner that leaves makes place
/// for one that joins, the rest are added or removed, and the threshold goes
/// with the last of those or, where there is none, in a call of its own. No
/// owner that stays moves, and after every call the owners there are can
/// meet the threshold.
pub(crate) fn owner_changes(
    safe: &EvmAddress,
    policy: &SafePolicy,
    owners: &[EvmAddress],
    threshold: u64,
    nonce: u64,
) -> Result<Vec<SafeTx>, SendError> {
    let mut list = OwnerList::of(safe, policy)?;
    let leaving: Vec<EvmAddress> = list
        .owners
        .iter()
        .filter(|owner| !owners.contains(owner))
        .copied()
        .collect();
    let joining: Vec<EvmAddress> = owners
        .iter()
        .filter(|owner| !list.owners.contains(owner))
        .copied()
        .collect();
    let swaps = leaving.len().min(joining.len());
    let mut calls = Vec::new();
    let mut run = |list: &mut OwnerList, call: OwnerCall| {
        list.run(&call)?;
        calls.push(SafeTx::call(*safe, 0, call.data(), nonce));
        Ok::<_, SendError>(())
    };
    let previous = |list: &OwnerList, owner: &EvmAddress| {
        list.owners
            .iter()
            .position(|known| known == owner)
            .map_or(SENTINEL, |index| list.before(index))
    };
    for (old, new) in leaving.iter().zip(&joining) {
        let call = OwnerCall::Swap {
            previous: previous(&list, old),
            old: *old,
            new: *new,
        };
        run(&mut list, call)?;
    }
    let added = &joining[swaps..];
    for (index, owner) in added.iter().enumerate() {
        // Until the last has joined, there may be too few owners for the
        // threshold asked for.
        let threshold = if index + 1 == added.len() {
            threshold
        } else {
            list.threshold
        };
        let call = OwnerCall::Add {
            owner: *owner,
            threshold: BigUint::from(threshold),
        };
        run(&mut list, call)?;
    }
    for owner in &leaving[swaps..] {
        let call = OwnerCall::Remove {
            previous: previous(&list, owner),
            owner: *owner,
            threshold: BigUint::from(threshold),
        };
        run(&mut list, call)?;
    }
    if list.threshold != threshold {
        run(&mut list, OwnerCall::Threshold(BigUint::from(threshold)))?;
    }
    if calls.is_empty() {
        return Err(SendError::invalid(
            "The account already has these signers and this threshold.",
        ));
    }
    Ok(calls)
}

/// The policy the Safe `safe` has once it ran `calls` under `policy`, `None`
/// where none of them changes it. Refused: a change the contract would
/// revert, and any other call that carries data to the Safe itself.
fn policy_after(
    safe: &EvmAddress,
    policy: &SafePolicy,
    calls: &[SafeTx],
) -> Result<Option<SafePolicy>, SendError> {
    let mut list = OwnerList::of(safe, policy)?;
    let mut changes = false;
    for tx in calls
        .iter()
        .filter(|call| call.to == *safe && !call.data.is_empty())
    {
        let call = OwnerCall::read(&tx.data)?.ok_or_else(|| undecoded_change(&tx.data))?;
        if tx.value != BigUint::ZERO {
            return Err(SendError::invalid(
                "A change of the Safe's owners takes no payment, so the Safe would refuse this one.",
            ));
        }
        list.run(&call)?;
        changes = true;
    }
    Ok(changes.then(|| SafePolicy {
        version: policy.version.clone(),
        owners: list.owners.iter().map(address_text).collect(),
        threshold: list.threshold,
    }))
}

/// Why a call to the Safe itself that is no change of its owners is not
/// signed: what it would do, where its function is known. Any data the Safe
/// has no function for reaches its fallback handler as the Safe.
fn undecoded_change(data: &[u8]) -> SendError {
    SendError::invalid(match data.first_chunk::<4>() {
        Some(&SEL_ENABLE_MODULE) => {
            "This enables a module, which could then move the Safe's funds without its owners' signatures; Spectra does not sign one."
        }
        Some(&SEL_DISABLE_MODULE) => {
            "This disables one of the Safe's modules; Spectra does not sign one."
        }
        Some(&SEL_SET_GUARD) => {
            "This sets the Safe's guard, a contract that could block every later transaction; Spectra does not sign one."
        }
        Some(&SEL_SET_FALLBACK_HANDLER) => {
            "This sets the Safe's fallback handler, a contract that answers for the Safe, signature checks included; Spectra does not sign one."
        }
        _ => {
            "Spectra does not decode this call to the Safe itself, which could change who controls it, so it does not sign it."
        }
    })
}

/// One of the official contracts a Safe is deployed with.
pub(crate) struct OfficialContract {
    address: &'static str,
    /// Keccak-256 of its code.
    pub code_hash: &'static str,
}

impl OfficialContract {
    pub(crate) fn address(&self) -> EvmAddress {
        constant_address(self.address)
    }
}

/// The version a Safe is deployed at, with its canonical contracts as
/// `safe-deployments` 1.37.63 lists them.
pub(crate) const DEPLOYED_VERSION: &str = "1.4.1";
/// `SafeProxyFactory`.
pub(crate) const PROXY_FACTORY: OfficialContract = OfficialContract {
    address: "4e1dcf7ad4e460cfd30791ccc4f9c8a4f820ec67",
    code_hash: "50c3cdc4074750a7a974204a716c999edd37482f907608d960b2b025ee0b3317",
};
/// `CompatibilityFallbackHandler`.
const FALLBACK_HANDLER: OfficialContract = OfficialContract {
    address: "fd0732dc9e303f09fcef3a7388ad10a83459ec99",
    code_hash: "7c6007a5d711cea8dfd5d91f5940ec29c7f200fe511eb1fc1397b367af3c42f9",
};
/// `Safe`.
const SAFE_SINGLETON: OfficialContract = OfficialContract {
    address: "41675c099f32341bf84bfc5382af534df5c7461a",
    code_hash: "1fe2df852ba3299d6534ef416eefa406e56ced995bca886ab7a553e6d0c5e1c4",
};
/// `SafeL2`, which logs each transaction whole.
const SAFE_L2_SINGLETON: OfficialContract = OfficialContract {
    address: "29fcb43b46531bca003ddc8fcb67ffe91900c762",
    code_hash: "b1f926978a0f44a2c0ec8fe822418ae969bd8c3f18d61e5103100339894f81ff",
};
/// Keccak-256 of the code that creates a proxy: the factory's
/// `proxyCreationCode()`, then the singleton's address in a word.
const SAFE_INIT_CODE_HASH: &str =
    "76733d705f71b79841c0ee960a0ca880f779cde7ef446c989e6d23efc0a4adfb";
const SAFE_L2_INIT_CODE_HASH: &str =
    "e298282cefe913ab5d282047161268a8222e4bd4ed106300c547894bbefd31ee";
/// What protocol-kit hashes with the chain id's digits for a salt nonce.
const SALT_NONCE_SEED: &str = "0xb1073742015cbcf5a3a4d9d1ae33ecf619439710b89475f92e2abd2117e90f90";

/// A new Safe of the network `chain_id`, as protocol-kit 6.1.2 deploys one
/// where it is told the owners and threshold alone: `Safe` on Ethereum and
/// `SafeL2` elsewhere, the official fallback handler, no module, no payment
/// to whoever deploys it, and the network's own salt nonce. Its address
/// commits to all of it, so the same owners, in the same order, and
/// threshold are always the same Safe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SafeDeployment {
    chain_id: u64,
    owners: Vec<EvmAddress>,
    threshold: u64,
}

impl SafeDeployment {
    /// Refused where the contract's `setup` would revert.
    pub(crate) fn new(chain_id: u64, owners: &[String], threshold: u64) -> Result<Self, SendError> {
        let owners: Vec<EvmAddress> = owners
            .iter()
            .map(|owner| parse_address(owner))
            .collect::<Result<_, _>>()?;
        let deployment = Self {
            chain_id,
            owners,
            threshold,
        };
        let mut list = OwnerList {
            safe: deployment.address(),
            owners: Vec::new(),
            threshold: 0,
        };
        for owner in &deployment.owners {
            list.refuse_new(owner)?;
            list.owners.push(*owner);
        }
        list.set_threshold(&BigUint::from(threshold))?;
        Ok(deployment)
    }

    pub(crate) fn owners(&self) -> Vec<String> {
        self.owners.iter().map(address_text).collect()
    }

    fn on_ethereum(&self) -> bool {
        self.chain_id == 1
    }

    fn singleton(&self) -> OfficialContract {
        if self.on_ethereum() {
            SAFE_SINGLETON
        } else {
            SAFE_L2_SINGLETON
        }
    }

    /// The contracts it relies on: the factory, the singleton its proxy
    /// delegates to and the fallback handler.
    pub(crate) fn contracts(&self) -> [OfficialContract; 3] {
        [PROXY_FACTORY, self.singleton(), FALLBACK_HANDLER]
    }

    /// `setup`'s call, which the factory makes on the new proxy.
    fn initializer(&self) -> Vec<u8> {
        let word = |number: usize| uint_word(&BigUint::from(number));
        let owners = self.owners.len();
        let mut data = SEL_SETUP.to_vec();
        data.extend(word(8 * 32));
        data.extend(uint_word(&BigUint::from(self.threshold)));
        // Nothing is delegated to while it is set up: `to`, with empty data.
        data.extend(address_word(&[0; 20]));
        data.extend(word((8 + 1 + owners) * 32));
        data.extend(address_word(&FALLBACK_HANDLER.address()));
        // `paymentToken`, `payment` and `paymentReceiver`.
        data.extend([0u8; 3 * 32]);
        data.extend(word(owners));
        data.extend(self.owners.iter().flat_map(address_word));
        data.extend(bytes_argument(&[]));
        data
    }

    fn salt_nonce(&self) -> [u8; 32] {
        keccak256(format!("{SALT_NONCE_SEED}{}", self.chain_id).as_bytes())
    }

    /// `createProxyWithNonce`'s call to [`PROXY_FACTORY`].
    pub(crate) fn calldata(&self) -> Vec<u8> {
        let mut data = SEL_CREATE_PROXY.to_vec();
        data.extend(address_word(&self.singleton().address()));
        data.extend(uint_word(&BigUint::from(3u32 * 32)));
        data.extend(self.salt_nonce());
        data.extend(bytes_argument(&self.initializer()));
        data
    }

    /// The address the factory creates the proxy at (`CREATE2`), its salt
    /// `keccak256(keccak256(initializer) ‖ saltNonce)`.
    pub(crate) fn address(&self) -> EvmAddress {
        let init_code_hash = if self.on_ethereum() {
            SAFE_INIT_CODE_HASH
        } else {
            SAFE_L2_INIT_CODE_HASH
        };
        let salt = keccak256(&[keccak256(&self.initializer()), self.salt_nonce()].concat());
        let mut created = vec![0xff];
        created.extend(PROXY_FACTORY.address());
        created.extend(salt);
        created.extend(hex::decode(init_code_hash).expect("constant"));
        let mut address = [0; 20];
        address.copy_from_slice(&keccak256(&created)[12..]);
        address
    }
}

/// The owner a 65-byte signature of `hash` recovers to: plain ECDSA over
/// the hash (`v` 27 or 28) or over its `eth_sign` digest (`v` 31 or 32).
pub(crate) fn recover_signer(hash: &[u8; 32], signature: &[u8]) -> Result<EvmAddress, SendError> {
    use secp256k1::ecdsa::{RecoverableSignature, RecoveryId};
    let [compact @ .., v] = signature else {
        return Err(SendError::invalid("A Safe signature is 65 bytes."));
    };
    if signature.len() != 65 {
        return Err(SendError::invalid("A Safe signature is 65 bytes."));
    }
    let (digest, recovery) = match *v {
        27 | 28 => (*hash, v - 27),
        31 | 32 => {
            let mut prefixed = b"\x19Ethereum Signed Message:\n32".to_vec();
            prefixed.extend(hash);
            (keccak256(&prefixed), v - 31)
        }
        0 | 1 => {
            return Err(SendError::invalid(
                "Contract and approved-hash signatures only the Safe can check; sign with an owner's key.",
            ));
        }
        _ => return Err(SendError::invalid("Not a Safe signature.")),
    };
    let id = RecoveryId::from_i32(i32::from(recovery)).map_err(SendError::invalid)?;
    let signature = RecoverableSignature::from_compact(compact, id)
        .map_err(|_| SendError::invalid("Not a Safe signature."))?;
    let key = secp256k1::Secp256k1::verification_only()
        .recover_ecdsa(&secp256k1::Message::from_digest(digest), &signature)
        .map_err(|_| SendError::invalid("The signature recovers to no key."))?;
    let mut address = [0; 20];
    address.copy_from_slice(&keccak256(&key.serialize_uncompressed()[1..])[12..]);
    Ok(address)
}

/// Sign `hash` as an owner: ECDSA, `v` 27 or 28, as protocol-kit's
/// EIP-712 signatures are.
pub(crate) fn sign(hash: &[u8; 32], private_key: &[u8]) -> Result<Vec<u8>, SendError> {
    let secret = secp256k1::SecretKey::from_slice(private_key).map_err(SendError::invalid)?;
    let (recovery, compact) = secp256k1::Secp256k1::signing_only()
        .sign_ecdsa_recoverable(&secp256k1::Message::from_digest(*hash), &secret)
        .serialize_compact();
    let mut signature = compact.to_vec();
    signature.push(27 + recovery.to_i32() as u8);
    Ok(signature)
}

/// A session reviewed against the Safe's policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SafeReview {
    pub tx: SafeTx,
    pub hash: [u8; 32],
    /// The owners whose valid signature the session carries, ascending,
    /// each with its signature.
    pub signatures: Vec<(EvmAddress, Vec<u8>)>,
    /// The policy the Safe has once it ran this, where it changes it.
    pub change: Option<SafePolicy>,
}

impl SafeReview {
    pub(crate) fn complete(&self, policy: &SafePolicy) -> bool {
        self.signatures.len() as u64 >= policy.threshold
    }

    /// The threshold's signatures, ascending by owner, as `execTransaction`
    /// reads them.
    pub(crate) fn signature_bytes(&self, policy: &SafePolicy) -> Vec<u8> {
        self.signatures
            .iter()
            .take(policy.threshold as usize)
            .flat_map(|(_, signature)| signature.clone())
            .collect()
    }
}

/// `data` as the Safe `safe` on `chain_id` under `policy`: refused for
/// another Safe, network or version, a delegate call but one that runs a
/// batch of plain calls ([`SafeTx::calls`]), a call carrying data to the Safe
/// itself but a change of its owners the contract would take
/// ([`policy_after`]), a gas refund, a signature that is not a valid one by
/// an owner, or an owner twice.
pub(crate) fn review(
    policy: &SafePolicy,
    safe: &EvmAddress,
    chain_id: u64,
    data: &SafeSessionData,
) -> Result<SafeReview, SendError> {
    if parse_address(&data.safe)? != *safe || data.chain_id != chain_id {
        return Err(SendError::invalid(
            "This Safe transaction is another Safe's or another network's.",
        ));
    }
    if data.version != policy.version {
        return Err(SendError::invalid(
            "This Safe transaction names another Safe version than the Safe runs.",
        ));
    }
    let tx = data.transaction.parse()?;
    let change = policy_after(safe, policy, &tx.calls()?)?;
    // A gas refund is a second payment the Safe makes on execution:
    // `(gasUsed + baseGas) * gasPrice` of `gasToken` to `refundReceiver`,
    // which a review of `to`, `value` and `data` alone does not show.
    if tx.pays_refund() {
        return Err(SendError::invalid(
            "This Safe transaction pays a gas refund out of the Safe; Spectra does not sign one.",
        ));
    }
    let hash = tx.hash(chain_id, safe);
    let owners: Vec<EvmAddress> = policy
        .owners
        .iter()
        .map(|owner| parse_address(owner))
        .collect::<Result<_, _>>()?;
    let mut signatures: Vec<(EvmAddress, Vec<u8>)> = Vec::new();
    for entry in &data.signatures {
        let bytes = hex_bytes(&entry.data)?;
        let signer = recover_signer(&hash, &bytes)?;
        if signer != parse_address(&entry.signer)? {
            return Err(SendError::refused(
                "A signature named %@ is not that owner's signature of this transaction.",
                [entry.signer.as_str()],
            ));
        }
        if !owners.contains(&signer) {
            return Err(SendError::refused(
                "%@ signed, but is not one of the Safe's owners.",
                [address_text(&signer)],
            ));
        }
        if signatures.iter().any(|(known, _)| *known == signer) {
            return Err(SendError::refused(
                "%@ signed twice.",
                [address_text(&signer)],
            ));
        }
        signatures.push((signer, bytes));
    }
    signatures.sort_by_key(|(owner, _)| *owner);
    Ok(SafeReview {
        tx,
        hash,
        signatures,
        change,
    })
}

/// The session's data after `review`, its signatures in owner order.
pub(crate) fn session_data(
    safe: &EvmAddress,
    chain_id: u64,
    policy: &SafePolicy,
    tx: &SafeTx,
    signatures: &[(EvmAddress, Vec<u8>)],
) -> SafeSessionData {
    SafeSessionData {
        safe: address_text(safe),
        chain_id,
        version: policy.version.clone(),
        transaction: tx.data(),
        signatures: signatures
            .iter()
            .map(|(signer, signature)| SafeSignatureData {
                signer: address_text(signer),
                data: format!("0x{}", hex::encode(signature)),
            })
            .collect(),
    }
}

#[cfg(test)]
#[path = "tests/safe.rs"]
mod tests;
