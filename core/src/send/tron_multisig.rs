//! Tron account permissions and transactions several keys sign.
//!
//! A Tron account's owner permission (id 0) and its active permissions (id
//! 2 and up) each name up to five keys with weights and a threshold their
//! summed weights must meet; an active permission covers only the contract
//! types its `operations` bits name. A transaction names the permission it
//! is signed under (`Permission_id`, absent for the owner's), and each of
//! that permission's keys signs the transaction id, the SHA-256 of its
//! `raw_data`.
//!
//! A transaction read from elsewhere is decoded from its `raw_data` bytes
//! and encoded again as `send::tron` writes it: one that does not come out
//! byte for byte the same carries something no review here shows, and is
//! refused: a second contract, a memo, TRX or a TRC-10 token sent with a
//! contract call, call data other than `transfer(address,uint256)` as
//! TronWeb encodes it (the recipient's word without its 0x41 prefix). So
//! is one that expires more than a day after its timestamp, or not after
//! it.
//! The JSON a node reads is the one written from those bytes, never the
//! JSON that came with them.
//!
//! An `AccountPermissionUpdateContract` writes every permission of the
//! account at once: one it leaves out is gone. [`PermissionUpdate`] is one,
//! held to the rules java-tron's `AccountPermissionUpdateActuator` checks
//! before anything signs it. java-tron numbers the permissions by their
//! place whatever ids the update states, so one that states none, as
//! TronWeb's builder writes it, is read too.

use secp256k1::{Message, Secp256k1, SecretKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::api::tron_http::{BlockReference, TronKey, TronPermission, TronPermissions};
use crate::send::error::SendError;
use crate::send::leb128;
use crate::send::tron::{PreparedTronTransfer, RawReference, Transfer, address, bytes, integer};

/// `TransferContract`, `TransferAssetContract` and `TriggerSmartContract`.
pub(crate) const TRANSFER_CONTRACT: u64 = 1;
pub(crate) const TRANSFER_ASSET_CONTRACT: u64 = 2;
pub(crate) const TRIGGER_SMART_CONTRACT: u64 = 31;
/// `AccountPermissionUpdateContract`.
pub(crate) const PERMISSION_UPDATE_CONTRACT: u64 = 46;
/// The most active permissions an account has, and the longest name one
/// takes, in UTF-16 units (`AccountPermissionUpdateActuator`).
const MAX_ACTIVES: usize = 8;
const MAX_NAME: usize = 32;
/// `Permission.PermissionType`.
const OWNER: u64 = 0;
const WITNESS: u64 = 1;
const ACTIVE: u64 = 2;
/// The longest a Tron transaction may wait between its timestamp and its
/// expiration: java-tron takes none that expires more than a day after its
/// head block (`MAXIMUM_TIME_UNTIL_EXPIRATION` in `Manager.validateCommon`).
pub(crate) const MAX_LIFETIME_MS: u64 = 24 * 60 * 60 * 1000;

/// What a transaction pays, decoded from its contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TronPayment {
    Trx {
        to: [u8; 21],
        amount: u64,
    },
    Trc10 {
        asset_id: String,
        to: [u8; 21],
        amount: u64,
    },
    Trc20 {
        contract: [u8; 21],
        to: [u8; 21],
        amount: u128,
        fee_limit: u64,
    },
}

impl TronPayment {
    pub(crate) fn contract_type(&self) -> u64 {
        match self {
            Self::Trx { .. } => TRANSFER_CONTRACT,
            Self::Trc10 { .. } => TRANSFER_ASSET_CONTRACT,
            Self::Trc20 { .. } => TRIGGER_SMART_CONTRACT,
        }
    }
}

/// A transaction decoded from its `raw_data`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecodedTronTransaction {
    pub owner: [u8; 21],
    pub payment: TronPayment,
    pub reference: RawReference,
}

impl DecodedTronTransaction {
    pub(crate) fn owner_address(&self) -> String {
        base58(&self.owner)
    }
}

pub(crate) fn base58(address: &[u8; 21]) -> String {
    bs58::encode(address).with_check().into_string()
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn varint(&mut self) -> Result<u64, SendError> {
        leb128::read(&mut self.bytes).map_err(|error| match error {
            leb128::ReadError::EndsEarly => {
                SendError::invalid("The transaction's bytes end early.")
            }
            leb128::ReadError::Overlong => {
                SendError::invalid("The transaction holds an overlong number.")
            }
        })
    }

    /// The next field: its number, and its value as a number (wire type 0)
    /// or bytes (wire type 2). Any other wire type is refused.
    fn field(&mut self) -> Result<Option<(u64, Field<'a>)>, SendError> {
        if self.bytes.is_empty() {
            return Ok(None);
        }
        let tag = self.varint()?;
        let value = match tag & 7 {
            0 => Field::Number(self.varint()?),
            2 => {
                let length = usize::try_from(self.varint()?).map_err(SendError::invalid)?;
                if length > self.bytes.len() {
                    return Err(SendError::invalid("The transaction's bytes end early."));
                }
                let (value, rest) = self.bytes.split_at(length);
                self.bytes = rest;
                Field::Bytes(value)
            }
            _ => {
                return Err(SendError::invalid(
                    "The transaction holds a field no review reads.",
                ));
            }
        };
        Ok(Some((tag >> 3, value)))
    }
}

enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

fn unread() -> SendError {
    SendError::invalid(
        "The transaction is not a TRX, TRC-10 or TRC-20 transfer or a permission change as Spectra writes one.",
    )
}

fn address_field(bytes: &[u8]) -> Result<[u8; 21], SendError> {
    let address: [u8; 21] = bytes.try_into().map_err(|_| unread())?;
    if address[0] != 0x41 {
        return Err(unread());
    }
    Ok(address)
}

/// A transaction's `raw_data`, the value of its one contract still encoded.
struct Frame<'a> {
    kind: u64,
    value: &'a [u8],
    fee_limit: u64,
    reference: RawReference,
}

/// `raw`'s fields around its contract's value, refused where one is unknown
/// or it does not expire within [`MAX_LIFETIME_MS`] of its timestamp. That
/// each is written as Spectra writes it is for whoever reads the value to
/// check, by encoding the whole again.
fn frame(raw: &[u8]) -> Result<Frame<'_>, SendError> {
    let mut reader = Reader { bytes: raw };
    let (mut ref_bytes, mut ref_hash, mut expiration, mut timestamp) = (None, None, None, None);
    let (mut contract, mut fee_limit) = (None, 0u64);
    while let Some((number, value)) = reader.field()? {
        match (number, value) {
            (1, Field::Bytes(bytes)) => {
                ref_bytes = Some(<[u8; 2]>::try_from(bytes).map_err(|_| unread())?)
            }
            (4, Field::Bytes(bytes)) => {
                ref_hash = Some(<[u8; 8]>::try_from(bytes).map_err(|_| unread())?)
            }
            (8, Field::Number(value)) => expiration = Some(value),
            (11, Field::Bytes(bytes)) if contract.is_none() => contract = Some(bytes),
            (14, Field::Number(value)) => timestamp = Some(value),
            (18, Field::Number(value)) => fee_limit = value,
            _ => return Err(unread()),
        }
    }
    let contract = contract.ok_or_else(unread)?;
    let mut reader = Reader { bytes: contract };
    let (mut kind, mut parameter, mut permission_id) = (None, None, 0u64);
    while let Some((number, value)) = reader.field()? {
        match (number, value) {
            (1, Field::Number(value)) => kind = Some(value),
            (2, Field::Bytes(bytes)) => parameter = Some(bytes),
            (5, Field::Number(value)) => permission_id = value,
            _ => return Err(unread()),
        }
    }
    let mut reader = Reader {
        bytes: parameter.ok_or_else(unread)?,
    };
    let (mut type_url, mut value) = (None, None);
    while let Some((number, field)) = reader.field()? {
        match (number, field) {
            (1, Field::Bytes(bytes)) => type_url = Some(bytes),
            (2, Field::Bytes(bytes)) => value = Some(bytes),
            _ => return Err(unread()),
        }
    }
    let (kind, value) = (kind.ok_or_else(unread)?, value.ok_or_else(unread)?);
    let _ = type_url.ok_or_else(unread)?;
    let (expiration, timestamp) = (
        expiration.ok_or_else(unread)?,
        timestamp.ok_or_else(unread)?,
    );
    if expiration <= timestamp || expiration - timestamp > MAX_LIFETIME_MS {
        return Err(SendError::invalid(
            "A Tron transaction expires within a day of being built.",
        ));
    }
    Ok(Frame {
        kind,
        value,
        fee_limit,
        reference: RawReference {
            ref_bytes: ref_bytes.ok_or_else(unread)?,
            ref_hash: ref_hash.ok_or_else(unread)?,
            expiration,
            timestamp,
            permission_id: u8::try_from(permission_id).map_err(|_| unread())?,
        },
    })
}

/// `raw` as a transfer, refused unless encoding the decoded fields again
/// gives `raw` byte for byte and it expires within [`MAX_LIFETIME_MS`] of
/// its timestamp.
pub(crate) fn decode(raw: &[u8]) -> Result<DecodedTronTransaction, SendError> {
    decode_transfer(raw, &frame(raw)?)
}

fn decode_transfer(raw: &[u8], frame: &Frame<'_>) -> Result<DecodedTronTransaction, SendError> {
    let mut fields: Vec<(u64, Field)> = Vec::new();
    let mut reader = Reader { bytes: frame.value };
    while let Some(field) = reader.field()? {
        fields.push(field);
    }
    let bytes_of = |wanted: u64| {
        fields.iter().find_map(|(number, field)| match field {
            Field::Bytes(bytes) if *number == wanted => Some(*bytes),
            _ => None,
        })
    };
    let number_of = |wanted: u64| {
        fields.iter().find_map(|(number, field)| match field {
            Field::Number(value) if *number == wanted => Some(*value),
            _ => None,
        })
    };
    let (owner, payment) = match frame.kind {
        TRANSFER_CONTRACT => (
            address_field(bytes_of(1).ok_or_else(unread)?)?,
            TronPayment::Trx {
                to: address_field(bytes_of(2).ok_or_else(unread)?)?,
                amount: number_of(3).ok_or_else(unread)?,
            },
        ),
        TRANSFER_ASSET_CONTRACT => (
            address_field(bytes_of(2).ok_or_else(unread)?)?,
            TronPayment::Trc10 {
                asset_id: String::from_utf8(bytes_of(1).ok_or_else(unread)?.to_vec())
                    .map_err(|_| unread())?,
                to: address_field(bytes_of(3).ok_or_else(unread)?)?,
                amount: number_of(4).ok_or_else(unread)?,
            },
        ),
        TRIGGER_SMART_CONTRACT => {
            let data = bytes_of(4).ok_or_else(unread)?;
            if data.len() != 68
                || data[..4] != [0xa9, 0x05, 0x9c, 0xbb]
                || data[4..16] != [0; 12]
                || data[36..52] != [0; 16]
            {
                return Err(unread());
            }
            let mut to = [0x41; 21];
            to[1..].copy_from_slice(&data[16..36]);
            (
                address_field(bytes_of(1).ok_or_else(unread)?)?,
                TronPayment::Trc20 {
                    contract: address_field(bytes_of(2).ok_or_else(unread)?)?,
                    to,
                    amount: u128::from_be_bytes(data[52..68].try_into().expect("16 bytes")),
                    fee_limit: frame.fee_limit,
                },
            )
        }
        _ => return Err(unread()),
    };
    let decoded = DecodedTronTransaction {
        owner,
        payment,
        reference: frame.reference,
    };
    // Fields `send::tron` refuses to write (nothing sent, an asset ID not
    // in its canonical form, a TRC-10 transfer to its sender) are not one.
    if decoded.prepared().map_err(|_| unread())?.0.raw != raw {
        return Err(unread());
    }
    Ok(decoded)
}

impl DecodedTronTransaction {
    /// The transaction as `send::tron` writes it: its bytes and the JSON
    /// TronWeb reads.
    pub(crate) fn prepared(&self) -> Result<(PreparedTronTransfer, Value), SendError> {
        let owner = base58(&self.owner);
        let (to, asset, contract);
        let transfer = match &self.payment {
            TronPayment::Trx {
                to: recipient,
                amount,
            } => {
                to = base58(recipient);
                Transfer::Native {
                    to: &to,
                    amount: *amount,
                }
            }
            TronPayment::Trc10 {
                asset_id,
                to: recipient,
                amount,
            } => {
                to = base58(recipient);
                asset = asset_id.clone();
                Transfer::Trc10 {
                    asset_id: &asset,
                    to: &to,
                    amount: *amount,
                }
            }
            TronPayment::Trc20 {
                contract: token,
                to: recipient,
                amount,
                fee_limit,
            } => {
                to = base58(recipient);
                contract = base58(token);
                Transfer::Token {
                    contract: &contract,
                    to: &to,
                    amount: *amount,
                    fee_limit: *fee_limit,
                }
            }
        };
        crate::send::tron::encode_with_json(&owner, transfer, &self.reference)
    }
}

/// An `AccountPermissionUpdateContract`: every permission the account is to
/// have, those it keeps included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PermissionUpdate {
    owner: [u8; 21],
    /// Each permission as the bytes state it, its id 0 where they state
    /// none. [`Self::permissions`] numbers them as the network does.
    written: TronPermissions,
    pub reference: RawReference,
}

impl PermissionUpdate {
    /// The update giving `account` `permissions`, signed under permission
    /// `permission_id` and expiring `lifetime_ms` after `block`; refused
    /// where the network takes no such permissions.
    pub(crate) fn new(
        account: &str,
        permissions: TronPermissions,
        block: &BlockReference,
        permission_id: u8,
        lifetime_ms: u64,
    ) -> Result<Self, SendError> {
        let update = Self {
            owner: address(account)?,
            written: permissions,
            reference: RawReference::to(block, permission_id, lifetime_ms)?,
        };
        update.check()?;
        Ok(update)
    }

    pub(crate) fn owner_address(&self) -> String {
        base58(&self.owner)
    }

    /// The account's permissions once the update lands: the owner's under
    /// id 0, a super representative's under 1 and the active ones from 2 in
    /// the order written, whatever ids the update states
    /// (`AccountCapsule.updatePermissions`).
    pub(crate) fn permissions(&self) -> TronPermissions {
        let mut permissions = self.written.clone();
        permissions.owner.id = 0;
        if let Some(witness) = &mut permissions.witness {
            witness.id = 1;
        }
        for (id, active) in (2..).zip(&mut permissions.actives) {
            active.id = id;
        }
        permissions
    }

    /// The rules of java-tron's `AccountPermissionUpdateActuator` that the
    /// update alone decides, and that an id it states is the one its place
    /// gives the permission. Whether the account is a super representative,
    /// which alone has a witness permission, is for whoever read it to say.
    fn check(&self) -> Result<(), SendError> {
        let TronPermissions {
            owner,
            witness,
            actives,
        } = &self.written;
        let numbered =
            |permission: &TronPermission, id: u8| permission.id == 0 || permission.id == id;
        let unlimited = |permission: &TronPermission| permission.operations.is_none();
        let limited = |permission: &TronPermission| {
            permission.operations.as_deref().is_some_and(
                |operations| matches!(hex::decode(operations), Ok(bits) if bits.len() == 32),
            )
        };
        let taken = (1..=MAX_ACTIVES).contains(&actives.len())
            && numbered(owner, 0)
            && unlimited(owner)
            && takes_keys(owner)
            && witness.as_ref().is_none_or(|witness| {
                numbered(witness, 1)
                    && unlimited(witness)
                    && witness.keys.len() == 1
                    && takes_keys(witness)
            })
            && (2..)
                .zip(actives)
                .all(|(id, active)| numbered(active, id) && limited(active) && takes_keys(active));
        if !taken {
            return Err(SendError::invalid(
                "The network takes no such permissions: an account has an owner permission and 1 to 8 active ones, each with 1 to 5 keys named once whose weights meet its threshold.",
            ));
        }
        Ok(())
    }

    /// The transaction's `raw_data` bytes and the JSON TronWeb reads them
    /// as.
    pub(crate) fn prepared(&self) -> Result<(Vec<u8>, Value), SendError> {
        let mut value = Vec::new();
        bytes(1, &self.owner, &mut value);
        let mut value_json = json!({ "owner_address": hex::encode(self.owner) });
        let (owner, owner_json) = encode_permission(&self.written.owner, OWNER)?;
        bytes(2, &owner, &mut value);
        value_json["owner"] = owner_json;
        if let Some(witness) = &self.written.witness {
            let (witness, witness_json) = encode_permission(witness, WITNESS)?;
            bytes(3, &witness, &mut value);
            value_json["witness"] = witness_json;
        }
        let mut actives_json = Vec::new();
        for active in &self.written.actives {
            let (active, active_json) = encode_permission(active, ACTIVE)?;
            bytes(4, &active, &mut value);
            actives_json.push(active_json);
        }
        value_json["actives"] = Value::Array(actives_json);

        let name = "AccountPermissionUpdateContract";
        let type_url = format!("type.googleapis.com/protocol.{name}");
        let mut any = Vec::new();
        bytes(1, type_url.as_bytes(), &mut any);
        bytes(2, &value, &mut any);
        let reference = &self.reference;
        let mut contract = Vec::new();
        integer(1, PERMISSION_UPDATE_CONTRACT, &mut contract);
        bytes(2, &any, &mut contract);
        integer(5, u64::from(reference.permission_id), &mut contract);
        let mut raw = Vec::new();
        bytes(1, &reference.ref_bytes, &mut raw);
        bytes(4, &reference.ref_hash, &mut raw);
        integer(8, reference.expiration, &mut raw);
        bytes(11, &contract, &mut raw);
        integer(14, reference.timestamp, &mut raw);

        let mut contract_json =
            json!({"type": name, "parameter": {"type_url": type_url, "value": value_json}});
        if reference.permission_id != 0 {
            contract_json["Permission_id"] = json!(reference.permission_id);
        }
        let body = json!({
            "visible": false,
            "raw_data": {
                "ref_block_bytes": hex::encode(reference.ref_bytes),
                "ref_block_hash": hex::encode(reference.ref_hash),
                "expiration": reference.expiration,
                "timestamp": reference.timestamp,
                "contract": [contract_json],
            },
            "raw_data_hex": hex::encode(&raw),
            "txID": hex::encode(transaction_id(&raw)),
        });
        Ok((raw, body))
    }
}

/// Whether the network takes `permission`'s name, keys and threshold: 1 to 5
/// keys, none twice, each weighing something, their weights meeting a
/// threshold above zero, all in `int64`.
fn takes_keys(permission: &TronPermission) -> bool {
    let keys = &permission.keys;
    let total = keys
        .iter()
        .try_fold(0u64, |total, key| total.checked_add(key.weight))
        .filter(|total| *total <= i64::MAX as u64);
    permission.name.encode_utf16().count() <= MAX_NAME
        && (1..=crate::api::tron_http::MAX_KEYS).contains(&keys.len())
        && keys.iter().enumerate().all(|(index, key)| {
            key.weight > 0
                && keys[..index]
                    .iter()
                    .all(|other| other.address != key.address)
        })
        && permission.threshold > 0
        && total.is_some_and(|total| total >= permission.threshold)
}

/// A `Permission` message of type `kind`, and TronWeb's JSON of it.
fn encode_permission(
    permission: &TronPermission,
    kind: u64,
) -> Result<(Vec<u8>, Value), SendError> {
    let mut out = Vec::new();
    integer(1, kind, &mut out);
    integer(2, u64::from(permission.id), &mut out);
    if !permission.name.is_empty() {
        bytes(3, permission.name.as_bytes(), &mut out);
    }
    integer(4, permission.threshold, &mut out);
    let mut body = json!({
        "permission_name": permission.name,
        "threshold": permission.threshold,
    });
    match kind {
        WITNESS => body["type"] = json!("Witness"),
        ACTIVE => body["type"] = json!("Active"),
        // TronWeb and java-tron leave the owner permission's type out.
        _ => {}
    }
    if permission.id != 0 {
        body["id"] = json!(permission.id);
    }
    if let Some(operations) = &permission.operations {
        bytes(6, &hex::decode(operations)?, &mut out);
        body["operations"] = json!(operations);
    }
    let mut keys = Vec::new();
    for key in &permission.keys {
        let address = address(&key.address)?;
        let mut encoded = Vec::new();
        bytes(1, &address, &mut encoded);
        integer(2, key.weight, &mut encoded);
        bytes(7, &encoded, &mut out);
        keys.push(json!({"address": hex::encode(address), "weight": key.weight}));
    }
    body["keys"] = Value::Array(keys);
    Ok((out, body))
}

/// A `Permission` message of type `kind`.
fn decode_permission(bytes: &[u8], kind: u64) -> Result<TronPermission, SendError> {
    let mut permission = TronPermission {
        id: 0,
        name: String::new(),
        threshold: 0,
        operations: None,
        keys: Vec::new(),
    };
    let mut stated = 0;
    let mut reader = Reader { bytes };
    while let Some((number, field)) = reader.field()? {
        match (number, field) {
            (1, Field::Number(value)) => stated = value,
            (2, Field::Number(value)) => {
                permission.id = u8::try_from(value).map_err(|_| unread())?
            }
            (3, Field::Bytes(name)) => {
                permission.name = String::from_utf8(name.to_vec()).map_err(|_| unread())?
            }
            (4, Field::Number(value)) => permission.threshold = value,
            (6, Field::Bytes(operations)) => permission.operations = Some(hex::encode(operations)),
            (7, Field::Bytes(key)) => {
                let (mut address, mut weight) = (None, 0);
                let mut reader = Reader { bytes: key };
                while let Some((number, field)) = reader.field()? {
                    match (number, field) {
                        (1, Field::Bytes(bytes)) => address = Some(address_field(bytes)?),
                        (2, Field::Number(value)) => weight = value,
                        _ => return Err(unread()),
                    }
                }
                permission.keys.push(TronKey {
                    address: base58(&address.ok_or_else(unread)?),
                    weight,
                });
            }
            // A parent (5), which the network takes only as the owner's.
            _ => return Err(unread()),
        }
    }
    if stated != kind {
        return Err(unread());
    }
    Ok(permission)
}

fn decode_update(raw: &[u8], frame: &Frame<'_>) -> Result<PermissionUpdate, SendError> {
    let (mut account, mut owner, mut witness, mut actives) = (None, None, None, Vec::new());
    let mut reader = Reader { bytes: frame.value };
    while let Some((number, field)) = reader.field()? {
        match (number, field) {
            (1, Field::Bytes(bytes)) => account = Some(address_field(bytes)?),
            (2, Field::Bytes(bytes)) => owner = Some(decode_permission(bytes, OWNER)?),
            (3, Field::Bytes(bytes)) => witness = Some(decode_permission(bytes, WITNESS)?),
            (4, Field::Bytes(bytes)) => actives.push(decode_permission(bytes, ACTIVE)?),
            _ => return Err(unread()),
        }
    }
    let update = PermissionUpdate {
        owner: account.ok_or_else(unread)?,
        written: TronPermissions {
            owner: owner.ok_or_else(unread)?,
            witness,
            actives,
        },
        reference: frame.reference,
    };
    if update.prepared()?.0 != raw {
        return Err(unread());
    }
    update.check()?;
    Ok(update)
}

/// A transaction a session gathers signatures for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TronTransaction {
    Payment(DecodedTronTransaction),
    Permissions(PermissionUpdate),
}

impl TronTransaction {
    pub(crate) fn owner_address(&self) -> String {
        match self {
            Self::Payment(payment) => payment.owner_address(),
            Self::Permissions(update) => update.owner_address(),
        }
    }

    pub(crate) fn reference(&self) -> &RawReference {
        match self {
            Self::Payment(payment) => &payment.reference,
            Self::Permissions(update) => &update.reference,
        }
    }

    pub(crate) fn contract_type(&self) -> u64 {
        match self {
            Self::Payment(payment) => payment.payment.contract_type(),
            Self::Permissions(_) => PERMISSION_UPDATE_CONTRACT,
        }
    }

    /// The JSON TronWeb reads the transaction as.
    pub(crate) fn json(&self) -> Result<Value, SendError> {
        Ok(match self {
            Self::Payment(payment) => payment.prepared()?.1,
            Self::Permissions(update) => update.prepared()?.1,
        })
    }
}

/// `raw` as a transfer or a permission update, held to what [`decode`]
/// holds a transfer to.
pub(crate) fn decode_transaction(raw: &[u8]) -> Result<TronTransaction, SendError> {
    let frame = frame(raw)?;
    if frame.kind == PERMISSION_UPDATE_CONTRACT {
        decode_update(raw, &frame).map(TronTransaction::Permissions)
    } else {
        decode_transfer(raw, &frame).map(TronTransaction::Payment)
    }
}

/// The transaction id: SHA-256 of `raw`.
pub(crate) fn transaction_id(raw: &[u8]) -> [u8; 32] {
    Sha256::digest(raw).into()
}

/// The bandwidth points the transaction `raw` takes carrying `signatures`
/// signatures. java-tron sizes the signed `Transaction` without its `ret`,
/// each 65-byte signature included, and adds `MAX_RESULT_SIZE_IN_TX`, 64,
/// for its one contract (`BandwidthProcessor.consume`): every signature
/// gathered makes it 67 bytes larger.
pub(crate) fn bandwidth_bytes(raw: &[u8], signatures: usize) -> Result<u64, SendError> {
    let signed = crate::send::tron::signed_transaction(raw, &vec![[0; 65]; signatures]);
    u64::try_from(signed.len() + 64)
        .map_err(|_| SendError::invalid("Tron transaction size overflow"))
}

/// A key's signature of `raw`, as TronWeb writes one: `r ‖ s ‖ v`, `v` 27
/// or 28.
pub(crate) fn sign(raw: &[u8], key: &[u8]) -> Result<[u8; 65], SendError> {
    let secret = SecretKey::from_slice(key).map_err(|_| SendError::invalid("invalid Tron key"))?;
    let (recovery, compact) = Secp256k1::signing_only()
        .sign_ecdsa_recoverable(&Message::from_digest(transaction_id(raw)), &secret)
        .serialize_compact();
    let mut signature = [0; 65];
    signature[..64].copy_from_slice(&compact);
    signature[64] = 27 + recovery.to_i32() as u8;
    Ok(signature)
}

/// The account whose key made `signature` of `raw`.
pub(crate) fn signer(raw: &[u8], signature: &[u8]) -> Result<String, SendError> {
    use secp256k1::ecdsa::{RecoverableSignature, RecoveryId};
    let refused = || SendError::invalid("A signature in the transaction is not a valid one.");
    if signature.len() != 65 {
        return Err(refused());
    }
    let recovery = match signature[64] {
        v @ 27..=28 => v - 27,
        v @ 0..=1 => v,
        _ => return Err(refused()),
    };
    let signature = RecoverableSignature::from_compact(
        &signature[..64],
        RecoveryId::from_i32(i32::from(recovery)).map_err(|_| refused())?,
    )
    .map_err(|_| refused())?;
    let key = Secp256k1::verification_only()
        .recover_ecdsa(&Message::from_digest(transaction_id(raw)), &signature)
        .map_err(|_| refused())?;
    Ok(crate::derivation::tron::address_from_public_key(&key))
}

/// A transaction's signatures judged against `permission`: each a valid
/// signature by one of its keys, none twice. The signers, and their summed
/// weight.
pub(crate) fn signed_weight(
    raw: &[u8],
    permission: &TronPermission,
    signatures: &[Vec<u8>],
) -> Result<(Vec<String>, u64), SendError> {
    let mut signers: Vec<String> = Vec::new();
    for signature in signatures {
        let signer = signer(raw, signature)?;
        if permission.weight_of(&signer) == 0 {
            return Err(SendError::refused(
                "%@ signed, but holds no weight in the permission the transaction names.",
                [signer.as_str()],
            ));
        }
        if signers.contains(&signer) {
            return Err(SendError::refused("%@ signed twice.", [signer.as_str()]));
        }
        signers.push(signer);
    }
    let weight = signers
        .iter()
        .map(|signer| permission.weight_of(signer))
        .sum();
    Ok((signers, weight))
}

#[cfg(test)]
#[path = "tests/tron_multisig.rs"]
mod tests;
