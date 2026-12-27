//! The files a view-only Monero wallet and the wallet that holds its spend
//! key pass between them, byte for byte as monero-wallet-cli and
//! monero-wallet-rpc write them: the outputs the one found
//! (`export_outputs`), the key images the other answers with
//! (`export_key_images`), the transactions to sign (`unsigned_monero_tx`)
//! and those signed (`signed_monero_tx`).
//!
//! Every one is encrypted and signed with the private view key both wallets
//! hold, and its content is wallet2's `binary_archive`: integers in fixed
//! little-endian bytes or as varints, lists after their length.

use super::leb128;
use super::monero_proof::{Signature, sign, verify};
use crate::send::error::SendError;
use curve25519_dalek::{constants::ED25519_BASEPOINT_TABLE, scalar::Scalar};
use monero_wallet::{primitives::keccak256, transaction::Transaction};
use zeroize::Zeroizing;

/// A compressed point or a scalar.
pub(crate) type Key = [u8; 32];

/// Which of the files one is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum MoneroFile {
    Outputs,
    KeyImages,
    Unsigned,
    Signed,
}

impl MoneroFile {
    /// What the file starts with; its last byte is the format's version.
    fn magic(self) -> &'static [u8] {
        match self {
            Self::Outputs => b"Monero output export\x04",
            Self::KeyImages => b"Monero key image export\x03",
            Self::Unsigned => b"Monero unsigned tx set\x05",
            Self::Signed => b"Monero signed tx set\x05",
        }
    }

    fn not_one(self) -> SendError {
        SendError::invalid(match self {
            Self::Outputs => "This is not a Monero output file",
            Self::KeyImages => "This is not a Monero key image file",
            Self::Unsigned => "This is not an unsigned Monero transaction file",
            Self::Signed => "This is not a signed Monero transaction file",
        })
    }

    /// ChaCha20 under `cn_slow_hash(view key)`, its own inverse.
    fn cipher(self, view: &Scalar, iv: &[u8; 8], text: &mut [u8]) {
        use chacha20::cipher::{KeyIvInit, StreamCipher};
        let key = Zeroizing::new(cuprate_cryptonight::cryptonight_hash_v0(view.as_bytes()));
        chacha20::ChaCha20Legacy::new((&*key).into(), iv.into()).apply_keystream(text);
    }

    /// What `file` holds, opened with the wallet's private view key.
    fn open(self, file: &[u8], view: &Scalar) -> Result<Zeroizing<Vec<u8>>, SendError> {
        let body = file
            .strip_prefix(self.magic())
            .filter(|body| body.len() >= 8 + 64)
            .ok_or_else(|| self.not_one())?;
        let (signed, signature) = body.split_at(body.len() - 64);
        let signature: Signature = signature.try_into().map_err(|_| self.not_one())?;
        let public = (view * ED25519_BASEPOINT_TABLE).compress().to_bytes();
        if !verify(&keccak256(signed), &public, &signature) {
            return Err(SendError::invalid(
                "This Monero file was not written for this wallet",
            ));
        }
        let (iv, encrypted) = signed.split_at(8);
        let iv = iv.try_into().map_err(|_| self.not_one())?;
        let mut plain = Zeroizing::new(encrypted.to_vec());
        self.cipher(view, iv, &mut plain);
        Ok(plain)
    }

    /// The file that holds `plain`, for the wallet of this view key.
    fn seal(self, plain: &[u8], view: &Scalar) -> Vec<u8> {
        let iv: [u8; 8] = rand::random();
        let mut signed = iv.to_vec();
        signed.extend(plain);
        self.cipher(view, &iv, &mut signed[8..]);
        let signature = sign(&keccak256(&signed), view);
        [self.magic(), &signed, &signature].concat()
    }

    /// `read` what `file` holds, to its last byte.
    fn parse<T>(
        self,
        file: &[u8],
        view: &Scalar,
        read: impl FnOnce(&mut Reader<'_>) -> Option<T>,
    ) -> Result<T, SendError> {
        let plain = self.open(file, view)?;
        let mut reader = Reader(&plain);
        read(&mut reader)
            .filter(|_| reader.0.is_empty())
            .ok_or_else(|| self.not_one())
    }
}

/// What is left to read of a file; every read is `None` past its end.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(taken)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn byte(&mut self) -> Option<u8> {
        self.array::<1>().map(|[byte]| byte)
    }

    /// A bool is written as 0 or 1.
    fn bool(&mut self) -> Option<bool> {
        self.byte().filter(|byte| *byte < 2).map(|byte| byte == 1)
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }

    fn varint(&mut self) -> Option<u64> {
        leb128::read(&mut self.0).ok()
    }

    fn varint_u32(&mut self) -> Option<u32> {
        self.varint()?.try_into().ok()
    }

    /// A structure's version, or a tuple's length: `expected` or nothing.
    fn exactly(&mut self, expected: u64) -> Option<()> {
        (self.varint()? == expected).then_some(())
    }

    /// A list, whose length is never more than the bytes left.
    fn list<T>(&mut self, mut read: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        let count = usize::try_from(self.varint()?).ok()?;
        if count > self.0.len() {
            return None;
        }
        (0..count).map(|_| read(self)).collect()
    }

    fn keys(&mut self) -> Option<Vec<Key>> {
        self.list(Self::array)
    }

    fn bytes(&mut self) -> Option<Vec<u8>> {
        let count = usize::try_from(self.varint()?).ok()?;
        self.take(count).map(<[u8]>::to_vec)
    }
}

/// A file's content as it is written.
#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    fn raw(&mut self, bytes: &[u8]) {
        self.0.extend(bytes);
    }

    fn varint(&mut self, value: impl Into<u128>) {
        leb128::write(value, &mut self.0);
    }

    fn list<T>(&mut self, items: &[T], mut write: impl FnMut(&mut Self, &T)) {
        self.varint(items.len() as u64);
        for item in items {
            write(self, item);
        }
    }

    fn keys(&mut self, keys: &[Key]) {
        self.list(keys, |out, key| out.raw(key));
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.varint(bytes.len() as u64);
        self.raw(bytes);
    }
}

/// An output as `export_outputs` states it (`exported_transfer_details`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct ExportedOutput {
    pub key: Key,
    pub index_in_transaction: u64,
    /// Its index among the chain's RingCT outputs.
    pub index_on_blockchain: u64,
    /// The key of the transaction that made it.
    pub tx_key: Key,
    pub flags: u8,
    pub amount: u64,
    /// That transaction's additional keys, one per output, where it has them.
    pub additional_tx_keys: Vec<Key>,
    pub account: u32,
    pub address: u32,
}

impl ExportedOutput {
    pub const SPENT: u8 = 1;
    pub const RINGCT: u8 = 1 << 2;
    pub const KEY_IMAGE_KNOWN: u8 = 1 << 3;

    fn read(from: &mut Reader<'_>) -> Option<Self> {
        from.exactly(1)?;
        Some(Self {
            key: from.array()?,
            index_in_transaction: from.varint()?,
            index_on_blockchain: from.varint()?,
            tx_key: from.array()?,
            flags: from.byte()?,
            amount: from.varint()?,
            additional_tx_keys: from.keys()?,
            account: from.varint_u32()?,
            address: from.varint_u32()?,
        })
    }

    fn write(&self, out: &mut Writer) {
        out.varint(1u8);
        out.raw(&self.key);
        out.varint(self.index_in_transaction);
        out.varint(self.index_on_blockchain);
        out.raw(&self.tx_key);
        out.raw(&[self.flags]);
        out.varint(self.amount);
        out.keys(&self.additional_tx_keys);
        out.varint(self.account);
        out.varint(self.address);
    }
}

/// The outputs a wallet found, from its `offset`th on, of `total`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct ExportedOutputs {
    pub offset: u64,
    pub total: u64,
    pub outputs: Vec<ExportedOutput>,
}

impl ExportedOutputs {
    fn read(from: &mut Reader<'_>) -> Option<Self> {
        from.exactly(3)?;
        Some(Self {
            offset: from.varint()?,
            total: from.varint()?,
            outputs: from.list(ExportedOutput::read)?,
        })
    }

    fn write(&self, out: &mut Writer) {
        out.varint(3u8);
        out.varint(self.offset);
        out.varint(self.total);
        out.list(&self.outputs, |out, output| output.write(out));
    }
}

/// A wallet's public keys, which an output or key image file starts with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Account {
    pub spend: Key,
    pub view: Key,
}

impl Account {
    fn read(from: &mut Reader<'_>) -> Option<Self> {
        Some(Self {
            spend: from.array()?,
            view: from.array()?,
        })
    }
}

/// What `export_outputs` wrote, and whose it is.
pub(crate) fn read_outputs(
    file: &[u8],
    view: &Scalar,
) -> Result<(Account, ExportedOutputs), SendError> {
    MoneroFile::Outputs.parse(file, view, |from| {
        Some((Account::read(from)?, ExportedOutputs::read(from)?))
    })
}

/// The file `import_outputs` reads.
pub(crate) fn write_outputs(account: Account, outputs: &ExportedOutputs, view: &Scalar) -> Vec<u8> {
    let mut out = Writer::default();
    out.raw(&account.spend);
    out.raw(&account.view);
    outputs.write(&mut out);
    MoneroFile::Outputs.seal(&out.0, view)
}

/// What `export_key_images` writes: the offset of the first output it
/// covers in the wallet's order, and each output's key image with its
/// signature.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct SignedKeyImages {
    pub offset: u32,
    pub account: Account,
    pub images: Vec<(Key, Signature)>,
}

pub(crate) fn read_key_images(file: &[u8], view: &Scalar) -> Result<SignedKeyImages, SendError> {
    MoneroFile::KeyImages.parse(file, view, |from| {
        let offset = from.u32()?;
        let account = Account::read(from)?;
        let mut images = Vec::new();
        while !from.0.is_empty() {
            images.push((from.array()?, from.array()?));
        }
        Some(SignedKeyImages {
            offset,
            account,
            images,
        })
    })
}

/// The file `import_key_images` reads.
pub(crate) fn write_key_images(images: &SignedKeyImages, view: &Scalar) -> Vec<u8> {
    let mut out = Writer::default();
    out.raw(&images.offset.to_le_bytes());
    out.raw(&images.account.spend);
    out.raw(&images.account.view);
    for (image, signature) in &images.images {
        out.raw(image);
        out.raw(signature);
    }
    MoneroFile::KeyImages.seal(&out.0, view)
}

/// Whom a transaction pays, and how much (`tx_destination_entry`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Destination {
    /// The recipient as it was typed: an address, or whatever named one.
    pub typed: Vec<u8>,
    pub amount: u64,
    pub account: Account,
    pub subaddress: bool,
    pub integrated: bool,
}

impl Destination {
    fn read(from: &mut Reader<'_>) -> Option<Self> {
        Some(Self {
            typed: from.bytes()?,
            amount: from.varint()?,
            account: Account::read(from)?,
            subaddress: from.bool()?,
            integrated: from.bool()?,
        })
    }

    fn write(&self, out: &mut Writer) {
        out.bytes(&self.typed);
        out.varint(self.amount);
        out.raw(&self.account.spend);
        out.raw(&self.account.view);
        out.raw(&[u8::from(self.subaddress), u8::from(self.integrated)]);
    }
}

/// A member of a ring: its index among the chain's RingCT outputs, its key
/// and its commitment.
pub(crate) type RingMember = (u64, Key, Key);

/// An output a transaction spends, in its ring (`tx_source_entry`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Source {
    pub ring: Vec<RingMember>,
    /// Which member is the output spent.
    pub real: u64,
    pub tx_key: Key,
    pub additional_tx_keys: Vec<Key>,
    pub index_in_transaction: u64,
    pub amount: u64,
    pub ringct: bool,
    /// Its commitment's mask.
    pub mask: Key,
}

/// The multisig keys (`multisig_kLRki`) an ordinary source carries, all zero.
const NO_MULTISIG: [u8; 128] = [0; 128];

impl Source {
    fn read(from: &mut Reader<'_>) -> Option<Self> {
        let source = Self {
            ring: from.list(|from| {
                from.exactly(2)?;
                Some((from.varint()?, from.array()?, from.array()?))
            })?,
            real: from.u64()?,
            tx_key: from.array()?,
            additional_tx_keys: from.keys()?,
            index_in_transaction: from.u64()?,
            amount: from.u64()?,
            ringct: from.bool()?,
            mask: from.array()?,
        };
        (from.array()? == NO_MULTISIG).then_some(source)
    }

    fn write(&self, out: &mut Writer) {
        out.list(&self.ring, |out, (index, key, commitment)| {
            out.varint(2u8);
            out.varint(*index);
            out.raw(key);
            out.raw(commitment);
        });
        out.raw(&self.real.to_le_bytes());
        out.raw(&self.tx_key);
        out.keys(&self.additional_tx_keys);
        out.raw(&self.index_in_transaction.to_le_bytes());
        out.raw(&self.amount.to_le_bytes());
        out.raw(&[u8::from(self.ringct)]);
        out.raw(&self.mask);
        out.raw(&NO_MULTISIG);
    }
}

/// What a transaction is built from (`tx_construction_data`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Construction {
    pub sources: Vec<Source>,
    pub change: Destination,
    /// What it pays: `payments`, and `change` unless that is nothing.
    pub outputs: Vec<Destination>,
    /// The outputs spent, by their place in the wallet's order.
    pub selected: Vec<u64>,
    pub extra: Vec<u8>,
    pub unlock_time: u64,
    pub flags: u8,
    pub range_proof: u64,
    pub bulletproof: u64,
    pub payments: Vec<Destination>,
    /// The account it spends from.
    pub account: u32,
    /// That account's addresses whose outputs it spends, in order.
    pub addresses: Vec<u32>,
}

impl Construction {
    /// The `flags` and proof versions of the transactions the network takes:
    /// RingCT with view tags, Bulletproofs+.
    pub const FLAGS: u8 = 0b11;
    pub const RANGE_PROOF: u64 = 3;
    pub const BULLETPROOF: u64 = 4;

    fn read(from: &mut Reader<'_>) -> Option<Self> {
        Some(Self {
            sources: from.list(Source::read)?,
            change: Destination::read(from)?,
            outputs: from.list(Destination::read)?,
            selected: from.list(Reader::varint)?,
            extra: from.bytes()?,
            unlock_time: from.u64()?,
            flags: from.byte()?,
            range_proof: {
                from.exactly(0)?;
                from.varint()?
            },
            bulletproof: from.varint()?,
            payments: from.list(Destination::read)?,
            account: from.u32()?,
            addresses: from.list(Reader::varint_u32)?,
        })
    }

    fn write(&self, out: &mut Writer) {
        out.list(&self.sources, |out, source| source.write(out));
        self.change.write(out);
        out.list(&self.outputs, |out, output| output.write(out));
        out.list(&self.selected, |out, index| out.varint(*index));
        out.bytes(&self.extra);
        out.raw(&self.unlock_time.to_le_bytes());
        out.raw(&[self.flags]);
        out.varint(0u8);
        out.varint(self.range_proof);
        out.varint(self.bulletproof);
        out.list(&self.payments, |out, payment| payment.write(out));
        out.raw(&self.account.to_le_bytes());
        out.list(&self.addresses, |out, address| out.varint(*address));
    }
}

/// The transactions a view-only wallet asks to have signed
/// (`unsigned_tx_set`), and its outputs, which name what they spend.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct UnsignedSet {
    pub transactions: Vec<Construction>,
    pub outputs: ExportedOutputs,
}

impl UnsignedSet {
    pub(crate) fn read(file: &[u8], view: &Scalar) -> Result<Self, SendError> {
        MoneroFile::Unsigned.parse(file, view, |from| {
            from.exactly(2)?;
            Some(Self {
                transactions: from.list(Construction::read)?,
                outputs: ExportedOutputs::read(from)?,
            })
        })
    }

    pub(crate) fn write(&self, view: &Scalar) -> Vec<u8> {
        let mut out = Writer::default();
        out.varint(2u8);
        out.list(&self.transactions, |out, transaction| {
            transaction.write(out);
        });
        self.outputs.write(&mut out);
        MoneroFile::Unsigned.seal(&out.0, view)
    }
}

/// A transaction signed (`pending_tx`), and what it was built from.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct SignedTransaction {
    pub transaction: Transaction,
    pub fee: u64,
    /// The key image of each of its inputs, in their order.
    pub key_images: Vec<Key>,
    pub construction: Construction,
}

/// The identity as a scalar: what the wallet that signed writes where the
/// transaction key goes, which it keeps to itself.
const REDACTED: Key = {
    let mut one = [0; 32];
    one[0] = 1;
    one
};

impl SignedTransaction {
    fn read(from: &mut Reader<'_>) -> Option<Self> {
        from.exactly(1)?;
        let transaction = Transaction::read(&mut from.0).ok()?;
        let _dust = from.u64()?;
        let fee = from.u64()?;
        let _dust_added_to_fee = from.bool()?;
        let change = Destination::read(from)?;
        let selected = from.list(Reader::varint)?;
        // "<key image> " for each input.
        let key_images = String::from_utf8(from.bytes()?)
            .ok()?
            .split_whitespace()
            .map(|image| {
                let image = image.strip_prefix('<')?.strip_suffix('>')?;
                hex::decode(image).ok()?.try_into().ok()
            })
            .collect::<Option<Vec<Key>>>()?;
        let _tx_key: Key = from.array()?;
        let _additional_tx_keys = from.keys()?;
        let payments = from.list(Destination::read)?;
        let construction = Construction::read(from)?;
        // Multisig signatures, which an ordinary wallet's file has none of,
        // and the entropy of their transaction key.
        from.exactly(0)?;
        let _entropy: Key = from.array()?;
        // What it states twice has to agree.
        (construction.change == change
            && construction.selected == selected
            && construction.payments == payments)
            .then_some(Self {
                transaction,
                fee,
                key_images,
                construction,
            })
    }

    fn write(&self, out: &mut Writer) {
        out.varint(1u8);
        out.raw(&self.transaction.serialize());
        out.raw(&0u64.to_le_bytes());
        out.raw(&self.fee.to_le_bytes());
        out.raw(&[0]);
        self.construction.change.write(out);
        out.list(&self.construction.selected, |out, index| out.varint(*index));
        let images: String = self
            .key_images
            .iter()
            .map(|image| format!("<{}> ", hex::encode(image)))
            .collect();
        out.bytes(images.as_bytes());
        out.raw(&REDACTED);
        out.keys(&[]);
        out.list(&self.construction.payments, |out, payment| {
            payment.write(out);
        });
        self.construction.write(out);
        out.varint(0u8);
        out.raw(&[0; 32]);
    }
}

/// The signed transactions the wallet with the spend key gives back
/// (`signed_tx_set`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct SignedSet {
    pub transactions: Vec<SignedTransaction>,
    /// The key image of every output that wallet knows, in its order, or
    /// none where the view-only wallet knows those it spends.
    pub key_images: Vec<Key>,
    /// The key image of each output the transactions pay back to the wallet,
    /// by the output's key.
    pub returned: Vec<(Key, Key)>,
}

impl SignedSet {
    pub(crate) fn read(file: &[u8], view: &Scalar) -> Result<Self, SendError> {
        MoneroFile::Signed.parse(file, view, |from| {
            from.exactly(0)?;
            Some(Self {
                transactions: from.list(SignedTransaction::read)?,
                key_images: from.keys()?,
                returned: from.list(|from| {
                    from.exactly(2)?;
                    Some((from.array()?, from.array()?))
                })?,
            })
        })
    }

    pub(crate) fn write(&self, view: &Scalar) -> Vec<u8> {
        let mut out = Writer::default();
        out.varint(0u8);
        out.list(&self.transactions, |out, transaction| {
            transaction.write(out);
        });
        out.keys(&self.key_images);
        out.list(&self.returned, |out, (key, image)| {
            out.varint(2u8);
            out.raw(key);
            out.raw(image);
        });
        MoneroFile::Signed.seal(&out.0, view)
    }
}

#[cfg(test)]
#[path = "tests/monero_files.rs"]
mod tests;
