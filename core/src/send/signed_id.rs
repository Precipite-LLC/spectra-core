//! What a signed transaction's id vouches for.
//!
//! A row that fails its authentication, as every one does in a store moved to
//! a device without its key, is not a reviewed payment: nothing signs,
//! submits or shows it as one. Where the network names a transaction by a
//! hash of what was signed, though, the bytes in the row are still known to
//! be the transaction of its id, and what they state can be read by.
use super::payload::SignedPayload;
use super::stages::{PreparedPayload, StoredSend};
use super::sui::PreparedSuiTransfer;
use crate::registry::Chain;

/// Whether `stored`'s transaction id is the hash of signed bytes that state
/// what a proof that it never landed reads of it: its place in the sender's
/// order and when it expires. A Hedera id, which is no hash, states both
/// itself.
///
/// Never for a network where they do not state it:
/// - Solana's, Substrate's and Tezos's name the block the transaction
///   expires after by its hash, and not by its height.
/// - An Internet Computer transfer's id leaves out its ingress expiry.
/// - Zcash's and TON's are not read here. A TON transfer's status is told by
///   what the row says it pays, too.
pub(crate) fn vouches_for(stored: &StoredSend) -> bool {
    let Some(submission) = &stored.submission else {
        return false;
    };
    let chain = stored.view.chain_id;
    let sender = stored.view.sender.as_str();
    let id = match (&stored.prepared, &submission.payload) {
        // What settles an EVM send is read from its signed bytes alone.
        (PreparedPayload::Evm(_), SignedPayload::Hex(signed)) => {
            hex::decode(signed.trim_start_matches("0x"))
                .ok()
                .map(|signed| {
                    let hash = crate::derivation::evm::keccak256(&signed);
                    format!("0x{}", hex::encode(hash))
                })
        }
        (PreparedPayload::Algorand(sent), _) => sent.txid().ok(),
        (PreparedPayload::Cardano(sent), _) => sent.transaction_hash().ok().map(hex::encode),
        (PreparedPayload::Vechain(sent), _) => sent.id().ok(),
        (PreparedPayload::Starknet(sent), _) => {
            Some(crate::derivation::starknet::felt_hex(&sent.invoke_hash()))
        }
        (PreparedPayload::Filecoin(sent), SignedPayload::Filecoin(signed)) => {
            sent.signed_cid(chain, &signed.signature).ok()
        }
        (PreparedPayload::Tron(sent), _) => sent.states_reference().then(|| sent.txid()),
        (PreparedPayload::Sui(sent), _) => sui_digest(sent),
        (PreparedPayload::SuiMerge(merge), _) => sui_digest(&merge.transaction),
        (PreparedPayload::Hedera(sent), _) => submission.transaction_hash.clone().filter(|id| {
            id.strip_prefix(&sent.payer)
                .is_some_and(|start| start.starts_with('-'))
        }),
        (
            PreparedPayload::Xrp { sequence, .. }
            | PreparedPayload::XrpAccountDelete { sequence, .. },
            SignedPayload::Hex(signed),
        ) => xrp_id(signed, *sequence),
        (PreparedPayload::XrpIssuedPayment(sent), SignedPayload::Hex(signed)) => {
            xrp_id(signed, sent.sequence)
        }
        (PreparedPayload::XrpTrustSet(sent), SignedPayload::Hex(signed)) => {
            xrp_id(signed, sent.sequence)
        }
        (
            PreparedPayload::Stellar { sequence, .. }
            | PreparedPayload::StellarAccountMerge { sequence, .. },
            SignedPayload::Base64(signed),
        ) => stellar_hash(chain, signed, *sequence),
        (PreparedPayload::StellarAssetPayment(sent), SignedPayload::Base64(signed)) => {
            stellar_hash(chain, signed, sent.sequence)
        }
        (PreparedPayload::StellarChangeTrust(sent), SignedPayload::Base64(signed)) => {
            stellar_hash(chain, signed, sent.sequence)
        }
        (PreparedPayload::Aptos(sent), SignedPayload::Hex(signed)) => hex::decode(signed)
            .ok()
            .and_then(|signed| sent.hash_of_signed(&signed)),
        (PreparedPayload::Cosmos(sent), SignedPayload::Base64(signed)) => {
            from_base64(signed).and_then(|signed| sent.hash_of_signed(&signed))
        }
        (
            PreparedPayload::Near {
                public_key,
                nonce,
                block_hash,
                ..
            },
            SignedPayload::Base64(signed),
        ) => near_hash(signed, (sender, *public_key, *nonce, *block_hash)),
        (PreparedPayload::NearFunctionCall(sent), SignedPayload::Base64(signed)) => near_hash(
            signed,
            (
                sent.signer.as_str(),
                sent.public_key,
                sent.nonce,
                sent.block_hash,
            ),
        ),
        (PreparedPayload::NearDeleteKey(sent), SignedPayload::Base64(signed)) => near_hash(
            signed,
            (
                sent.signer.as_str(),
                sent.public_key,
                sent.nonce,
                sent.block_hash,
            ),
        ),
        _ => None,
    };
    id.is_some() && id == submission.transaction_hash && id == stored.view.transaction_hash
}

fn from_base64(text: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

/// The id of the blob `signed`, where it states `sequence`.
fn xrp_id(signed: &str, sequence: u32) -> Option<String> {
    (super::xrp::sequence(signed).ok()? == sequence)
        .then(|| super::xrp::transaction_id(signed).ok())
        .flatten()
}

/// The hash of the envelope `signed`, where it states `sequence`.
fn stellar_hash(chain: Chain, signed: &str, sequence: u64) -> Option<String> {
    let passphrase = chain.stellar_network_passphrase().ok()?;
    super::stellar::hash_of_signed(passphrase.as_bytes(), &from_base64(signed)?, sequence)
}

/// The digest of `sent`, whose bytes end in the last epoch it states.
fn sui_digest(sent: &PreparedSuiTransfer) -> Option<String> {
    /// A `TransactionExpiration::Epoch`: its variant and the epoch.
    const EXPIRATION: usize = 9;
    (sent.bytes.len() > EXPIRATION
        && sent.clone().expiring_after(sent.last_epoch).bytes == sent.bytes)
        .then(|| sent.transaction_digest())
}

/// The hash of `signed`, where its bytes state `reference`: the signer, its
/// key, the nonce and the block hash.
fn near_hash(signed: &str, reference: (&str, [u8; 32], u64, [u8; 32])) -> Option<String> {
    let signed = from_base64(signed)?;
    (super::near::signed_reference(&signed)? == reference)
        .then(|| super::near::signed_transaction_hash(&signed).ok())
        .flatten()
}
