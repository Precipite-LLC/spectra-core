//! Cardano: address decoding, BIP-32-Ed25519 (Icarus / CIP-3 + CIP-1852)
//! key derivation, and CIP-19 Shelley address encoding
//!
//! - [`CardanoAddress`] reads an address: Shelley's bech32 and Byron's
//!   base58, one spelling each. A recipient must be a payment address of its
//!   network (`validation/address.rs`).
//! - Derivation uses CIP-3 Icarus + CIP-1852: BIP-39 entropy → PBKDF2 root
//!   xprv → BIP-32-Ed25519 (Khovratovich-Law) child walk → ed25519 keypair.
//! - A phrase derives a CIP-19 base address (header type 0): the payment key
//!   hash, then the hash of its account's stake key at role 2, index 0, as
//!   every mainstream wallet derives it. A raw extended key holds no stake
//!   key and derives the enterprise address (header type 6). Both are
//!   bech32-encoded under HRP `addr` (mainnet) or `addr_test` (Cardano
//!   Preprod testnet).

use crate::derivation::error::DerivationError;

use crate::derivation::primitives::{mnemonic_entropy, parse_mnemonic};
use zeroize::Zeroizing;

// ── Address decoding ─────────────────────────────────────────────────────

/// A credential a Shelley address names: the hash of a key, or of a script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Credential {
    Key([u8; 28]),
    Script([u8; 28]),
}

impl Credential {
    fn hash(&self) -> &[u8; 28] {
        match self {
            Self::Key(hash) | Self::Script(hash) => hash,
        }
    }

    fn is_script(&self) -> bool {
        matches!(self, Self::Script(_))
    }
}

/// What a Cardano address names, by the type its first four bits give
/// (CIP-19).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardanoAddress {
    /// Types 0 to 7: whose output it is, and in a base address (types 0 to
    /// 3) who stakes it. A pointer address (4 and 5) names its stake
    /// credential by where its registration is, an enterprise address (6
    /// and 7) has none.
    Payment {
        mainnet: bool,
        payment: Credential,
        stake: Option<Credential>,
    },
    /// Types 14 and 15: a stake credential's reward account, which no output
    /// pays.
    Reward { mainnet: bool, stake: Credential },
    /// Type 8, Byron: the protocol magic it names, `None` on mainnet.
    Byron { magic: Option<u32> },
}

impl CardanoAddress {
    /// The address `bytes` are, read whole: a Shelley header whose network
    /// is 1 (mainnet) or 0 (a test network) and as many bytes after it as
    /// its type has, or a Byron address as [`byron_magic`] reads it.
    pub(crate) fn read(bytes: &[u8]) -> Result<Self, DerivationError> {
        let invalid = || DerivationError::invalid("Invalid Cardano address");
        let (header, rest) = bytes.split_first().ok_or_else(invalid)?;
        let kind = header >> 4;
        if kind == 8 {
            return Ok(Self::Byron {
                magic: byron_magic(bytes)?,
            });
        }
        let mainnet = match header & 0x0f {
            0 => false,
            1 => true,
            _ => return Err(invalid()),
        };
        let (hash, rest) = rest.split_first_chunk::<28>().ok_or_else(invalid)?;
        let credential = |script: bool, hash: &[u8; 28]| {
            if script {
                Credential::Script(*hash)
            } else {
                Credential::Key(*hash)
            }
        };
        let first = credential(kind & 1 == 1, hash);
        let stake = match kind {
            0..=3 => {
                let hash = rest.try_into().map_err(|_| invalid())?;
                Some(credential(kind & 2 == 2, hash))
            }
            4 | 5 if is_pointer(rest) => None,
            6 | 7 if rest.is_empty() => None,
            14 | 15 if rest.is_empty() => {
                return Ok(Self::Reward {
                    mainnet,
                    stake: first,
                });
            }
            _ => return Err(invalid()),
        };
        Ok(Self::Payment {
            mainnet,
            payment: first,
            stake,
        })
    }

    /// The address `text` spells, in its one spelling ([`address_text`]).
    pub(crate) fn parse(text: &str) -> Result<Self, DerivationError> {
        Self::read(&address_bytes(text)?)
    }

    /// Whether it is a mainnet address. A Byron address naming any protocol
    /// magic is a test network's, as the ledger reads it.
    pub(crate) fn is_mainnet(&self) -> bool {
        match self {
            Self::Payment { mainnet, .. } | Self::Reward { mainnet, .. } => *mainnet,
            Self::Byron { magic } => magic.is_none(),
        }
    }

    /// Whether it is an address of `chain`'s network. Shelley's name a test
    /// network without saying which; Byron's name the one whose protocol
    /// magic they carry.
    pub(crate) fn is_on(&self, chain: Chain) -> bool {
        let names_another = match self {
            Self::Byron { magic: Some(magic) } => {
                chain.cardano_network_magic().ok() != Some(u64::from(*magic))
            }
            _ => false,
        };
        self.is_mainnet() != chain.is_testnet() && !names_another
    }

    /// The credential that witnesses for it: its payment part's, or a reward
    /// account's stake credential. `None` for a Byron address, whose
    /// witness is another kind.
    pub(crate) fn credential(&self) -> Option<Credential> {
        match self {
            Self::Payment { payment, .. } => Some(*payment),
            Self::Reward { stake, .. } => Some(*stake),
            Self::Byron { .. } => None,
        }
    }
}

/// Whether `bytes` are a pointer address's pointer, whole: the slot, the
/// transaction index and the certificate index of a stake registration.
fn is_pointer(bytes: &[u8]) -> bool {
    let mut at = 0;
    [32, 16, 16]
        .into_iter()
        .all(|bits| pointer_natural(bytes, &mut at, bits))
        && at == bytes.len()
}

/// Whether one of a pointer's naturals is at `at`, which moves past it, as
/// cardano-ledger reads it since protocol version 9: seven bits a byte, most
/// significant first, the top bit set on every byte but the last, in no more
/// bytes than `bits` need and no larger than `bits` hold.
fn pointer_natural(bytes: &[u8], at: &mut usize, bits: u32) -> bool {
    let mut value = 0u64;
    for _ in 0..bits.div_ceil(7) {
        let Some(byte) = bytes.get(*at) else {
            return false;
        };
        *at += 1;
        value = value << 7 | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            return value >> bits == 0;
        }
    }
    false
}

/// The one spelling of the address `bytes` are: bech32 under `addr`, or
/// `stake` for a reward address, with `_test` on a test network; base58 for
/// a Byron address.
pub(crate) fn address_text(bytes: &[u8]) -> Result<String, DerivationError> {
    let prefix = match CardanoAddress::read(bytes)? {
        CardanoAddress::Byron { .. } => return Ok(bs58::encode(bytes).into_string()),
        CardanoAddress::Payment { mainnet: true, .. } => "addr",
        CardanoAddress::Payment { .. } => "addr_test",
        CardanoAddress::Reward { mainnet: true, .. } => "stake",
        CardanoAddress::Reward { .. } => "stake_test",
    };
    let hrp = bech32::Hrp::parse(prefix).map_err(DerivationError::invalid)?;
    bech32::encode::<bech32::Bech32>(hrp, bytes).map_err(DerivationError::invalid)
}

/// The bytes `text` spells: refused where they are no address, or are
/// spelled another way than [`address_text`] writes them, such as under the
/// other network's prefix or with bech32m's checksum.
pub(crate) fn address_bytes(text: &str) -> Result<Vec<u8>, DerivationError> {
    let bytes = match bech32::decode(text) {
        Ok((_, bytes)) => bytes,
        Err(_) => bs58::decode(text)
            .into_vec()
            .map_err(|_| DerivationError::invalid("Invalid Cardano address"))?,
    };
    if address_text(&bytes)? != text {
        return Err(DerivationError::invalid("Invalid Cardano address"));
    }
    Ok(bytes)
}

/// The bytes of the address `address`, one an output can pay: Shelley or
/// Byron, not a reward address.
pub(crate) fn decode_cardano_addr_bytes(address: &str) -> Result<Vec<u8>, DerivationError> {
    let bytes = address_bytes(address)?;
    match CardanoAddress::read(&bytes)? {
        CardanoAddress::Reward { .. } => Err(DerivationError::invalid("Invalid Cardano address")),
        _ => Ok(bytes),
    }
}

/// The address of the outputs `payment` spends, staked by `stake`: a base
/// address (CIP-19 types 0 to 3), or without one an enterprise address (6
/// and 7).
pub(crate) fn payment_address(
    payment: Credential,
    stake: Option<Credential>,
    is_mainnet: bool,
) -> Result<String, DerivationError> {
    let staked = match stake {
        Some(stake) => u8::from(stake.is_script()) << 1,
        None => 6,
    };
    let kind = staked | u8::from(payment.is_script());
    let mut bytes = vec![kind << 4 | u8::from(is_mainnet)];
    bytes.extend(payment.hash());
    bytes.extend(stake.iter().flat_map(Credential::hash));
    address_text(&bytes)
}

/// The bytes of `stake`'s reward account, where its rewards and delegation
/// live (CIP-19 type 14 for a key, 15 for a script): what a withdrawal
/// names, and the reward address's.
pub(crate) fn reward_account(stake: Credential, is_mainnet: bool) -> Vec<u8> {
    let kind = 14 | u8::from(stake.is_script());
    [&[kind << 4 | u8::from(is_mainnet)][..], stake.hash()].concat()
}

/// The longest derivation-path payload an output's Byron address may carry:
/// the ledger's UTXO rule refuses an output whose bootstrap attributes are
/// longer (`OutputBootAddrAttrsTooBig`).
const BYRON_PAYLOAD_LIMIT: usize = 64;

/// The checksum a Byron address carries of its tagged bytes.
const BYRON_CRC: crc::Crc<u32> = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC);

/// The CBOR item `bytes` holds, refused unless it is all of `bytes` and
/// written the one canonical way: definite lengths, each as short as it can
/// be.
fn canonical_cbor(bytes: &[u8]) -> Option<ciborium::Value> {
    let value: ciborium::Value = ciborium::de::from_reader(bytes).ok()?;
    let mut written = Vec::with_capacity(bytes.len());
    ciborium::ser::into_writer(&value, &mut written).ok()?;
    (written == bytes).then_some(value)
}

/// The protocol magic a Byron address's bytes name, `None` for mainnet's,
/// which names none. Read as cardano-ledger reads the address of an output it
/// takes: `[#6.24(bytes .cbor [root, attributes, type]), crc32]`, the CRC-32
/// over the tagged bytes, a 28-byte root and nothing after the list.
/// Refused beyond what the ledger refuses: a type other than a key's (0;
/// a redeem address cannot be spent since Shelley), an attribute other than
/// the derivation path (1) and the protocol magic (2), each at most once and
/// in order, and anything not written canonically.
fn byron_magic(bytes: &[u8]) -> Result<Option<u32>, DerivationError> {
    use ciborium::Value;
    let invalid = || DerivationError::invalid("Invalid Byron address");
    let Some(Value::Array(outer)) = canonical_cbor(bytes) else {
        return Err(invalid());
    };
    let [Value::Tag(24, inner), Value::Integer(crc)] = outer.as_slice() else {
        return Err(invalid());
    };
    let Value::Bytes(inner) = inner.as_ref() else {
        return Err(invalid());
    };
    if u32::try_from(*crc).ok() != Some(BYRON_CRC.checksum(inner)) {
        return Err(invalid());
    }
    let Some(Value::Array(parts)) = canonical_cbor(inner) else {
        return Err(invalid());
    };
    let [
        Value::Bytes(root),
        Value::Map(attributes),
        Value::Integer(kind),
    ] = parts.as_slice()
    else {
        return Err(invalid());
    };
    if root.len() != 28 || u8::try_from(*kind).ok() != Some(0) {
        return Err(invalid());
    }
    let mut magic = None;
    let mut last = 0u8;
    for (key, value) in attributes {
        let (Value::Integer(key), Value::Bytes(value)) = (key, value) else {
            return Err(invalid());
        };
        let key = u8::try_from(*key).map_err(|_| invalid())?;
        if key <= last {
            return Err(invalid());
        }
        last = key;
        match (key, canonical_cbor(value)) {
            (1, Some(Value::Bytes(payload))) if payload.len() <= BYRON_PAYLOAD_LIMIT => {}
            (2, Some(Value::Integer(value))) => {
                magic = Some(u32::try_from(value).map_err(|_| invalid())?);
            }
            _ => return Err(invalid()),
        }
    }
    Ok(magic)
}

/// The longest Byron address a recipient on `chain` can be: a derivation
/// path at the ledger's limit, the network's magic on a testnet, and a CRC
/// that takes four bytes. A quote priced for it never falls short.
pub(crate) fn longest_byron_address(chain: Chain) -> Result<String, DerivationError> {
    use ciborium::Value;
    let cbor = |value: &Value| {
        let mut out = Vec::new();
        ciborium::ser::into_writer(value, &mut out).map_err(DerivationError::invalid)?;
        Ok::<_, DerivationError>(out)
    };
    let mut attributes = vec![(
        Value::Integer(1.into()),
        Value::Bytes(cbor(&Value::Bytes(vec![0xff; BYRON_PAYLOAD_LIMIT]))?),
    )];
    if chain.is_testnet() {
        let magic = chain.cardano_network_magic()?;
        attributes.push((
            Value::Integer(2.into()),
            Value::Bytes(cbor(&Value::Integer(magic.into()))?),
        ));
    }
    // The root varies until the CRC takes its full four bytes.
    for seed in 0u8.. {
        let inner = cbor(&Value::Array(vec![
            Value::Bytes(vec![seed; 28]),
            Value::Map(attributes.clone()),
            Value::Integer(0.into()),
        ]))?;
        let crc = BYRON_CRC.checksum(&inner);
        if crc > u32::from(u16::MAX) {
            let bytes = cbor(&Value::Array(vec![
                Value::Tag(24, Box::new(Value::Bytes(inner))),
                Value::Integer(crc.into()),
            ]))?;
            return Ok(bs58::encode(bytes).into_string());
        }
    }
    unreachable!("a root whose CRC takes four bytes")
}

// ── BIP-32 path parsing ──────────────────────────────────────────────────

// A path's steps as indices, hardened or soft, read by BIP-32's one reader.
fn parse_bip32_path_segments(path: &str) -> Result<Vec<u32>, DerivationError> {
    Ok(crate::derivation::bip32::indices(
        &crate::derivation::bip32::parse_path(path)?,
    ))
}

// ── BIP-32-Ed25519 (Khovratovich-Law) ────────────────────────────────────

const HARDENED: u32 = 0x8000_0000;

// Walk `segments` down from a 96-byte root xprv; return the extended key and its public key.
fn derive_icarus_child_key(
    root: &[u8; 96],
    segments: &[u32],
) -> Result<([u8; 64], [u8; 32]), DerivationError> {
    let mut xprv: Zeroizing<[u8; 96]> = Zeroizing::new(*root);
    for index in segments {
        xprv = crate::derivation::ed25519_extended::derive_child(
            &xprv,
            *index,
            crate::derivation::ed25519_extended::KHOVRATOVICH_BITS,
        )?;
    }
    let mut private_key = [0u8; 64];
    private_key.copy_from_slice(&xprv[0..64]);
    let public_key = crate::derivation::ed25519_extended::public_key(&private_key)?;
    Ok((private_key, public_key))
}

/// The stake key path of a CIP-1852 payment path: its account's key at
/// role 2, index 0. Every address of an account shares that one stake key,
/// so a path of any other shape names none and is refused.
fn stake_key_path(payment: &[u32]) -> Result<[u32; 5], DerivationError> {
    match *payment {
        [purpose, coin, account, role, index]
            if purpose == 1852 | HARDENED
                && coin == 1815 | HARDENED
                && account & HARDENED != 0
                && role <= 1
                && index & HARDENED == 0 =>
        {
            Ok([purpose, coin, account, 2, 0])
        }
        _ => Err(DerivationError::invalid(
            "A Cardano path follows CIP-1852: m/1852'/1815'/account'/role/index, with role 0 or 1",
        )),
    }
}

/// A phrase's payment key at `path` and the public stake key of its
/// account: the two keys a base address names.
pub(crate) fn derive_cardano_base_keys(
    seed_phrase: &str,
    passphrase: &str,
    derivation_path: &str,
) -> Result<([u8; 64], [u8; 32], [u8; 32]), DerivationError> {
    let payment_path = parse_bip32_path_segments(derivation_path)?;
    let stake_path = stake_key_path(&payment_path)?;
    let root = derive_cardano_icarus_xprv_root(seed_phrase, passphrase, None, 0)?;
    let (private_key, payment_public) = derive_icarus_child_key(&root, &payment_path)?;
    let (_, stake_public) = derive_icarus_child_key(&root, &stake_path)?;
    Ok((private_key, payment_public, stake_public))
}

/// A CIP-1852 account's extended public key, `m/1852'/1815'/account'`:
/// every address of the account follows from it without the phrase, the
/// payment keys at role 0 (receive) and 1 (change), the stake key at role 2
/// and CIP-105's DRep key at role 3, each at index 0. Written as CIP-5's
/// `acct_xvk` bech32.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CardanoAccountKey {
    public: [u8; 32],
    chain_code: [u8; 32],
}

const ACCOUNT_KEY_HRP: &str = "acct_xvk";

/// A CIP-1852 address's role and index under its account.
pub(crate) type CardanoKeyPath = (u32, u32);

impl CardanoAccountKey {
    /// The account the payment path `derivation_path` is on.
    pub(crate) fn from_phrase(
        seed_phrase: &str,
        passphrase: &str,
        derivation_path: &str,
    ) -> Result<Self, DerivationError> {
        let account = account_signing_key(seed_phrase, passphrase, derivation_path)?;
        let mut key = [0u8; 64];
        key.copy_from_slice(&account[..64]);
        let key = Zeroizing::new(key);
        Ok(Self {
            public: crate::derivation::ed25519_extended::public_key(&key)?,
            chain_code: account[64..96].try_into().expect("96-byte extended key"),
        })
    }

    pub(crate) fn parse(text: &str) -> Result<Self, DerivationError> {
        let (hrp, data) = bech32::decode(text.trim())
            .map_err(|_| DerivationError::invalid("A Cardano account key is acct_xvk bech32"))?;
        if hrp.as_str() != ACCOUNT_KEY_HRP || data.len() != 64 {
            return Err(DerivationError::invalid(
                "A Cardano account key is acct_xvk bech32",
            ));
        }
        Ok(Self {
            public: data[..32].try_into().expect("checked length"),
            chain_code: data[32..].try_into().expect("checked length"),
        })
    }

    pub(crate) fn encode(&self) -> Result<String, DerivationError> {
        let hrp = bech32::Hrp::parse(ACCOUNT_KEY_HRP).map_err(DerivationError::invalid)?;
        bech32::encode::<bech32::Bech32>(hrp, &[self.public, self.chain_code].concat())
            .map_err(DerivationError::invalid)
    }

    /// The public key at `role`, `index`.
    fn public_key(&self, (role, index): CardanoKeyPath) -> Result<[u8; 32], DerivationError> {
        use crate::derivation::ed25519_extended::{KHOVRATOVICH_BITS, derive_public_child};
        let (role_key, role_chain) =
            derive_public_child(&self.public, &self.chain_code, role, KHOVRATOVICH_BITS)?;
        Ok(derive_public_child(&role_key, &role_chain, index, KHOVRATOVICH_BITS)?.0)
    }

    /// The account's public stake key.
    pub(crate) fn stake_public_key(&self) -> Result<[u8; 32], DerivationError> {
        self.public_key((2, 0))
    }

    /// The account's public DRep key, `m/1852'/1815'/account'/3/0`
    /// (CIP-105).
    pub(crate) fn drep_public_key(&self) -> Result<[u8; 32], DerivationError> {
        self.public_key((3, 0))
    }

    /// The reward address of the account's stake key, where its rewards and
    /// delegation live (CIP-19 type 14).
    pub(crate) fn stake_address(&self, is_mainnet: bool) -> Result<String, DerivationError> {
        let stake = Credential::Key(verification_key_hash(&self.stake_public_key()?));
        address_text(&reward_account(stake, is_mainnet))
    }

    /// The base address of the payment key at `path` (role 0 or 1) and the
    /// account's stake key.
    pub(crate) fn base_address(
        &self,
        path: CardanoKeyPath,
        is_mainnet: bool,
    ) -> Result<String, DerivationError> {
        if path.0 > 1 {
            return Err(DerivationError::invalid(
                "A Cardano payment key is at role 0 or 1",
            ));
        }
        cardano_base_address(
            &self.public_key(path)?,
            &self.stake_public_key()?,
            is_mainnet,
        )
    }
}

/// The extended private key of the account the payment path
/// `derivation_path` is on.
pub(crate) fn account_signing_key(
    seed_phrase: &str,
    passphrase: &str,
    derivation_path: &str,
) -> Result<Zeroizing<[u8; 96]>, DerivationError> {
    let payment_path = parse_bip32_path_segments(derivation_path)?;
    stake_key_path(&payment_path)?;
    let mut xprv = derive_cardano_icarus_xprv_root(seed_phrase, passphrase, None, 0)?;
    for index in &payment_path[..3] {
        xprv = crate::derivation::ed25519_extended::derive_child(
            &xprv,
            *index,
            crate::derivation::ed25519_extended::KHOVRATOVICH_BITS,
        )?;
    }
    Ok(xprv)
}

/// The payment signing key at `path` under the account's extended private
/// key, and its public key.
pub(crate) fn payment_signing_key(
    account: &[u8; 96],
    path: CardanoKeyPath,
) -> Result<(Zeroizing<[u8; 64]>, [u8; 32]), DerivationError> {
    if path.0 > 1 || path.1 >= HARDENED {
        return Err(DerivationError::invalid(
            "A Cardano payment key is at role 0 or 1 and a soft index",
        ));
    }
    let (private, public) = derive_icarus_child_key(account, &[path.0, path.1])?;
    Ok((Zeroizing::new(private), public))
}

/// The account's stake signing key, at role 2 index 0 as CIP-11 places
/// it, and its public key.
pub(crate) fn stake_signing_key(
    account: &[u8; 96],
) -> Result<(Zeroizing<[u8; 64]>, [u8; 32]), DerivationError> {
    let (private, public) = derive_icarus_child_key(account, &[2, 0])?;
    Ok((Zeroizing::new(private), public))
}

/// The account's DRep signing key, at role 3 index 0 as CIP-105 places it,
/// and its public key.
pub(crate) fn drep_signing_key(
    account: &[u8; 96],
) -> Result<(Zeroizing<[u8; 64]>, [u8; 32]), DerivationError> {
    let (private, public) = derive_icarus_child_key(account, &[3, 0])?;
    Ok((Zeroizing::new(private), public))
}

// CIP-3 Icarus root xprv: PBKDF2-HMAC-SHA512(passphrase, entropy, 4096, 96) then Khovratovich-Law clamp.
pub(crate) fn derive_cardano_icarus_xprv_root(
    mnemonic: &str,
    passphrase: &str,
    wordlist: Option<&str>,
    iteration_count: u32,
) -> Result<Zeroizing<[u8; 96]>, DerivationError> {
    // CIP-3 Icarus / CIP-1852 root:
    //   entropy = BIP-39 entropy decoded from the mnemonic (not the PBKDF2
    //             seed; Daedalus uses a different legacy scheme)
    //   xprv    = PBKDF2-HMAC-SHA512(password = passphrase,
    //                                 salt = entropy,
    //                                 iterations = 4096,
    //                                 dklen = 96)
    //   Then clamp per Khovratovich-Law so kL is a valid ed25519 scalar
    //   multiple of 8 and < 2^254.
    // The entropy depends on the wordlist, so with none given the phrase is
    // read in its own language rather than assumed to be English.
    let entropy = mnemonic_entropy(&parse_mnemonic(mnemonic, wordlist)?);
    let iterations = if iteration_count == 0 {
        4096
    } else {
        iteration_count
    };
    let mut xprv = Zeroizing::new([0u8; 96]);
    crate::secrets::kdf::pbkdf2_sha512(passphrase.as_bytes(), &entropy, iterations, &mut *xprv);
    xprv[0] &= 0b1111_1000;
    xprv[31] &= 0b0001_1111;
    xprv[31] |= 0b0100_0000;
    Ok(xprv)
}

/// The cosigner keys a phrase holds for shared (multisig) wallets, per
/// CIP-1854: `m/1854'/1815'/0'/0/index` for `index` from 0 up to, not
/// including, `count`, each with its key hash.
pub(crate) fn cosigner_keys(
    seed_phrase: &str,
    passphrase: &str,
    count: u32,
) -> Result<Vec<(Zeroizing<[u8; 64]>, [u8; 32], [u8; 28])>, DerivationError> {
    let root = derive_cardano_icarus_xprv_root(seed_phrase, passphrase, None, 0)?;
    (0..count)
        .map(|index| {
            let (private, public) = derive_icarus_child_key(
                &root,
                &[1854 | HARDENED, 1815 | HARDENED, HARDENED, 0, index],
            )?;
            Ok((
                Zeroizing::new(private),
                public,
                verification_key_hash(&public),
            ))
        })
        .collect()
}

/// Blake2b-224 of a public key: the key hash an address names and a vkey
/// witness proves.
pub(crate) fn verification_key_hash(public_key: &[u8; 32]) -> [u8; 28] {
    crate::derivation::primitives::blake2b::<28>(&[public_key])
}

/// A CIP-19 Shelley enterprise address (type 6): the payment key hash
/// alone. What a raw extended key, which holds no stake key, derives.
pub(crate) fn derive_cardano_shelley_enterprise_address(
    public_key: &[u8; 32],
    is_mainnet: bool,
) -> Result<String, DerivationError> {
    payment_address(
        Credential::Key(verification_key_hash(public_key)),
        None,
        is_mainnet,
    )
}

/// A CIP-19 Shelley base address (type 0): the payment key hash, then the
/// stake key hash.
pub(crate) fn cardano_base_address(
    payment_public: &[u8; 32],
    stake_public: &[u8; 32],
    is_mainnet: bool,
) -> Result<String, DerivationError> {
    payment_address(
        Credential::Key(verification_key_hash(payment_public)),
        Some(Credential::Key(verification_key_hash(stake_public))),
        is_mainnet,
    )
}

/// The CIP-19 reward address of a base address's stake credential, where
/// its rewards and delegation live: type 14 (`stake1…`, `stake_test1…`) for
/// a key, as every phrase wallet's is, or 15 for a script. `None` for an
/// address with no stake credential of its own: enterprise, as a raw key
/// derives, pointer, reward and Byron.
pub(crate) fn cardano_stake_address(address: &str) -> Result<Option<String>, DerivationError> {
    match CardanoAddress::parse(address)? {
        CardanoAddress::Payment {
            mainnet,
            stake: Some(stake),
            ..
        } => address_text(&reward_account(stake, mainnet)).map(Some),
        _ => Ok(None),
    }
}

/// The stake key hash a base address names as its stake credential: types
/// 0 and 1, whose stake credential is a key. `None` for any other address,
/// whose stake credential is a script or that has none.
pub(crate) fn cardano_stake_key_hash(address: &str) -> Result<Option<[u8; 28]>, DerivationError> {
    Ok(match CardanoAddress::parse(address)? {
        CardanoAddress::Payment {
            stake: Some(Credential::Key(hash)),
            ..
        } => Some(hash),
        _ => None,
    })
}

/// Derive a phrase's Cardano base address on `chain`'s network, payment
/// public key and payment private key via CIP-3 Icarus + BIP-32-Ed25519.
pub(crate) fn derive_from_seed_phrase(
    chain: Chain,
    seed_phrase: &str,
    derivation_path: &str,
    passphrase: Option<&str>,
    wants: Wants,
) -> Result<DerivationResult, DerivationError> {
    let (private_key, public_key, stake_public) =
        derive_cardano_base_keys(seed_phrase, passphrase.unwrap_or(""), derivation_path)?;
    Ok(DerivationResult {
        address: wants
            .address
            .then(|| cardano_base_address(&public_key, &stake_public, !chain.is_testnet()))
            .transpose()?,
        public_key_hex: wants.public_key_hex(&public_key),
        private_key_hex: wants.private_key_hex(&private_key),
    })
}

use crate::derivation::types::{DerivationResult, Wants};
use crate::registry::Chain;

#[cfg(test)]
#[path = "tests/cardano.rs"]
mod tests;
