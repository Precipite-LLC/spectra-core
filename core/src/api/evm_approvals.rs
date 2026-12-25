//! The approvals an EVM wallet grants, and whether each still stands: an
//! ERC-20 allowance, an allowance kept in Permit2, one NFT's, and an operator
//! over a whole NFT collection.
//!
//! A log says an approval was once given; only the contract keeping it says
//! what it allows now, since a spender may have used it, a Permit2 allowance
//! lapses on its own and a transfer clears an NFT's. Permit2 is Uniswap's
//! `AllowanceTransfer` (`src/AllowanceTransfer.sol` in Uniswap/permit2).

use crate::api::error::{ApiError, OrDecode};
use crate::api::evm_json_rpc::{
    EvmClient, MAX_BATCH_CALLS, SEL_APPROVE, SEL_SYMBOL, decode_abi_string_or_bytes32,
    parse_hex_u64,
};
use crate::api::evm_nft::{address_word, is_abi_true, owner_of_call, parse_uint256, uint256_word};
use crate::api::json_rpc::decode_hex;
use crate::registry::Chain;
use num_bigint::BigUint;
use serde_json::{Value, json};

const SEL_ALLOWANCE: [u8; 4] = [0xdd, 0x62, 0xed, 0x3e]; // allowance(address,address)
pub(crate) const SEL_PERMIT2_APPROVE: [u8; 4] = [0x87, 0x51, 0x7c, 0x45]; // approve(address,address,uint160,uint48)
const SEL_SET_APPROVAL_FOR_ALL: [u8; 4] = [0xa2, 0x2c, 0xb4, 0x65]; // setApprovalForAll(address,bool)
const SEL_PERMIT2_ALLOWANCE: [u8; 4] = [0x92, 0x7d, 0xa1, 0x05]; // allowance(address,address,address)
const SEL_IS_APPROVED_FOR_ALL: [u8; 4] = [0xe9, 0x85, 0xe9, 0xc5]; // isApprovedForAll(address,address)
const SEL_GET_APPROVED: [u8; 4] = [0x08, 0x18, 0x12, 0xfc]; // getApproved(uint256)

/// The largest `uint48`: a Permit2 allowance that never lapses.
pub(crate) const NEVER_LAPSES: u64 = (1 << 48) - 1;

/// What keeps an approval, and so what reads it and takes it back.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalKind {
    /// An ERC-20's own allowance: `approve(spender, amount)` on the token.
    Allowance,
    /// An allowance of a token kept in Permit2, which the token itself is
    /// approved to: it has an amount and a time it lapses.
    Permit2,
    /// The approval of the one ERC-721 token `token_id` names:
    /// `approve(spender, tokenId)` on its collection.
    Nft { token_id: String },
    /// An operator of an ERC-721 or ERC-1155 collection, who may move every
    /// token of it the wallet holds: `setApprovalForAll(operator, true)`.
    Operator,
}

impl ApprovalKind {
    /// The contract that keeps this kind of approval of `token`.
    pub(crate) fn keeper<'a>(&self, chain: Chain, token: &'a str) -> &'a str {
        match self {
            Self::Permit2 => chain.permit2_contract(),
            Self::Allowance | Self::Nft { .. } | Self::Operator => token,
        }
    }

    /// The call on [`Self::keeper`] that takes back `spender`'s approval of
    /// `token`: `approve(spender, 0)`, Permit2's
    /// `approve(token, spender, 0, 0)`, an NFT's `approve(0x0, tokenId)`, or
    /// `setApprovalForAll(spender, false)`.
    pub(crate) fn revocation_call(&self, token: &str, spender: &str) -> Result<Vec<u8>, ApiError> {
        let nothing = [0u8; 32];
        Ok(match self {
            Self::Allowance => call_data(SEL_APPROVE, &[address_word(spender)?, nothing]),
            Self::Permit2 => call_data(
                SEL_PERMIT2_APPROVE,
                &[
                    address_word(token)?,
                    address_word(spender)?,
                    nothing,
                    nothing,
                ],
            ),
            Self::Nft { token_id } => call_data(
                SEL_APPROVE,
                &[nothing, uint256_word(&parse_uint256(token_id)?)],
            ),
            Self::Operator => {
                call_data(SEL_SET_APPROVAL_FOR_ALL, &[address_word(spender)?, nothing])
            }
        })
    }
}

/// One approval an owner may have given: who may move which token or
/// collection.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Approval {
    pub kind: ApprovalKind,
    pub token: String,
    pub spender: String,
}

/// What a standing approval allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingApproval {
    /// The most the spender may move, in the token's units; `None` for one
    /// NFT's and for an operator, whom no amount bounds.
    pub allowance: Option<BigUint>,
    /// The Unix second a Permit2 allowance lapses after; `None` where it
    /// never does.
    pub expires_at: Option<u64>,
}

impl Approval {
    /// The calls on its keeper that read what it allows now: one, but for an
    /// NFT's, which asks who is approved for it and who owns it.
    fn read_calls(&self, owner: &str) -> Result<Vec<Vec<u8>>, ApiError> {
        let (owner, spender) = (address_word(owner)?, address_word(&self.spender)?);
        Ok(match &self.kind {
            ApprovalKind::Allowance => vec![call_data(SEL_ALLOWANCE, &[owner, spender])],
            ApprovalKind::Permit2 => vec![call_data(
                SEL_PERMIT2_ALLOWANCE,
                &[owner, address_word(&self.token)?, spender],
            )],
            ApprovalKind::Nft { token_id } => vec![
                call_data(SEL_GET_APPROVED, &[uint256_word(&parse_uint256(token_id)?)]),
                owner_of_call(token_id)?,
            ],
            ApprovalKind::Operator => {
                vec![call_data(SEL_IS_APPROVED_FOR_ALL, &[owner, spender])]
            }
        })
    }

    /// What the keeper's `replies` to `owner`'s [`Self::read_calls`] allow, at
    /// a block of time `now`; `None` where nothing is left of it.
    fn standing(
        &self,
        owner: &str,
        replies: Vec<Result<Value, ApiError>>,
        now: u64,
    ) -> Result<Option<StandingApproval>, ApiError> {
        let bytes = |reply: Value| -> Result<Vec<u8>, ApiError> {
            decode_hex(reply.as_str().or_decode("approval: expected hex")?)
        };
        if !matches!(self.kind, ApprovalKind::Nft { .. }) {
            let reply = replies.into_iter().next();
            return self.left(&bytes(reply.or_decode("approval: no answer")??)?, now);
        }
        let spender = address_word(&self.spender)?;
        // The zero address is what an NFT approved to nobody answers.
        if spender == [0; 32] {
            return Ok(None);
        }
        for (reply, expected) in replies.into_iter().zip([spender, address_word(owner)?]) {
            let answer = match reply {
                // A burned token's reads revert, and a contract that has no
                // such call approves nobody by it.
                Err(ApiError::Rejected(error)) if ran_and_failed(&error) => return Ok(None),
                reply => bytes(reply?)?,
            };
            if answer != expected {
                return Ok(None);
            }
        }
        Ok(Some(StandingApproval {
            allowance: None,
            expires_at: None,
        }))
    }

    /// What the one word or Permit2's three `answer` holds allow. Permit2
    /// answers an amount, an expiration and a nonce, and refuses a transfer
    /// once the block's time is past the expiration (`_transfer`).
    fn left(&self, answer: &[u8], now: u64) -> Result<Option<StandingApproval>, ApiError> {
        let words = match self.kind {
            ApprovalKind::Permit2 => 3,
            ApprovalKind::Allowance | ApprovalKind::Nft { .. } | ApprovalKind::Operator => 1,
        };
        if answer.len() != 32 * words {
            return Err(ApiError::Decode(format!("approval: not {words} words")));
        }
        let amount = BigUint::from_bytes_be(&answer[..32]);
        let nothing = amount == BigUint::ZERO;
        Ok(match self.kind {
            ApprovalKind::Allowance => (!nothing).then_some(StandingApproval {
                allowance: Some(amount),
                expires_at: None,
            }),
            ApprovalKind::Permit2 => {
                let expires_at = u64::try_from(BigUint::from_bytes_be(&answer[32..64]))
                    .map_err(|_| ApiError::decode("approval: expiration out of range"))?;
                (!nothing && now <= expires_at).then_some(StandingApproval {
                    allowance: Some(amount),
                    expires_at: (expires_at < NEVER_LAPSES).then_some(expires_at),
                })
            }
            ApprovalKind::Operator if is_abi_true(answer) => Some(StandingApproval {
                allowance: None,
                expires_at: None,
            }),
            ApprovalKind::Operator if nothing => None,
            ApprovalKind::Operator | ApprovalKind::Nft { .. } => {
                return Err(ApiError::decode("approval: not a boolean"));
            }
        })
    }
}

/// Whether a node's `error` for an `eth_call` is the contract's code failing,
/// as opposed to the node not running it: a revert, or the ways a contract
/// older than `revert` stops.
fn ran_and_failed(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    [
        "revert",
        "invalid opcode",
        "invalid jump",
        "vm execution error",
    ]
    .iter()
    .any(|words| error.contains(words))
}

impl EvmClient {
    /// What each of `owner`'s `approvals` allows now, `None` for one that no
    /// longer stands: its [`Approval::read_calls`], batched, each approval
    /// answering on its own. Whether a Permit2 allowance has lapsed is judged
    /// by the time of the network's latest block, as the contract judges it.
    pub(crate) async fn fetch_standing_approvals(
        &self,
        chain: Chain,
        owner: &str,
        approvals: &[Approval],
    ) -> Result<Vec<Result<Option<StandingApproval>, ApiError>>, ApiError> {
        let now = if approvals
            .iter()
            .any(|approval| approval.kind == ApprovalKind::Permit2)
        {
            let block = self
                .call("eth_getBlockByNumber", json!(["latest", false]))
                .await?;
            parse_hex_u64(
                block["timestamp"]
                    .as_str()
                    .or_decode("eth_getBlockByNumber: missing timestamp")?,
            )?
        } else {
            0
        };
        let (mut requests, mut asked) = (Vec::new(), Vec::with_capacity(approvals.len()));
        for approval in approvals {
            let calls = approval.read_calls(owner)?;
            let keeper = approval.kind.keeper(chain, &approval.token);
            asked.push(calls.len());
            requests.extend(calls.iter().map(|call| eth_call(keeper, call)));
        }
        let mut replies = Vec::with_capacity(requests.len());
        for chunk in requests.chunks(MAX_BATCH_CALLS) {
            replies.extend(self.call_batch_each(chunk.to_vec()).await?);
        }
        let mut replies = replies.into_iter();
        Ok(approvals
            .iter()
            .zip(asked)
            .map(|(approval, calls)| {
                approval.standing(owner, replies.by_ref().take(calls).collect(), now)
            })
            .collect())
    }

    /// Each contract's `symbol()`, batched, empty where it gives none: an NFT
    /// collection has no decimals, so it does not answer as an ERC-20.
    pub(crate) async fn fetch_symbols(
        &self,
        contracts: &[String],
    ) -> Result<Vec<String>, ApiError> {
        let mut symbols = Vec::with_capacity(contracts.len());
        for chunk in contracts.chunks(MAX_BATCH_CALLS) {
            let requests = chunk
                .iter()
                .map(|contract| eth_call(contract, &SEL_SYMBOL))
                .collect();
            symbols.extend(
                self.call_batch_each(requests)
                    .await?
                    .into_iter()
                    .map(|reply| {
                        reply
                            .ok()
                            .as_ref()
                            .and_then(Value::as_str)
                            .and_then(decode_abi_string_or_bytes32)
                            .unwrap_or_default()
                    }),
            );
        }
        Ok(symbols)
    }
}

/// A call of `selector` with `words` for its arguments.
fn call_data(selector: [u8; 4], words: &[[u8; 32]]) -> Vec<u8> {
    let mut data = selector.to_vec();
    data.extend(words.concat());
    data
}

/// An `eth_call` of `data` on `to` at the latest block.
fn eth_call(to: &str, data: &[u8]) -> (&'static str, Value) {
    (
        "eth_call",
        json!([{"to": to, "data": format!("0x{}", hex::encode(data))}, "latest"]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "0x1111111111111111111111111111111111111111";
    const TOKEN: &str = "0x2222222222222222222222222222222222222222";
    const SPENDER: &str = "0x3333333333333333333333333333333333333333";

    fn approval(kind: ApprovalKind) -> Approval {
        Approval {
            kind,
            token: TOKEN.into(),
            spender: SPENDER.into(),
        }
    }

    /// Each kind's events, its reads and its revocation, as ethers.js encodes
    /// them from the contracts' signatures.
    #[test]
    fn events_reads_and_revocations_match_ethers() {
        use crate::api::blockscout::{
            APPROVAL_FOR_ALL_TOPIC, APPROVAL_TOPIC, PERMIT2_APPROVAL_TOPIC, PERMIT2_PERMIT_TOPIC,
        };
        let vectors: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/approval-vectors.json"))
                .unwrap();
        assert_eq!(
            [&vectors["owner"], &vectors["token"], &vectors["spender"]],
            [OWNER, TOKEN, SPENDER]
        );
        let hex = |data: Vec<u8>| format!("0x{}", hex::encode(data));
        for (kind, name, topics) in [
            (ApprovalKind::Allowance, "allowance", vec![APPROVAL_TOPIC]),
            (
                ApprovalKind::Permit2,
                "permit2",
                vec![PERMIT2_APPROVAL_TOPIC, PERMIT2_PERMIT_TOPIC],
            ),
            (
                ApprovalKind::Nft {
                    token_id: vectors["tokenId"].as_str().unwrap().into(),
                },
                "nft",
                vec![APPROVAL_TOPIC],
            ),
            (
                ApprovalKind::Operator,
                "operator",
                vec![APPROVAL_FOR_ALL_TOPIC],
            ),
        ] {
            let vector = &vectors[name];
            assert_eq!(vector["topics"], json!(topics), "{name}");
            let reads = approval(kind.clone()).read_calls(OWNER).unwrap();
            assert_eq!(
                json!(reads.into_iter().map(hex).collect::<Vec<_>>()),
                vector["reads"],
                "{name}"
            );
            assert_eq!(
                hex(kind.revocation_call(TOKEN, SPENDER).unwrap()),
                vector["revocation"],
                "{name}"
            );
        }
    }

    /// Permit2 lets a spender take from an allowance through the second it
    /// expires and not after (`block.timestamp > allowed.expiration`
    /// reverts), and takes the largest `uint48` for one that never does. An
    /// answer of another shape is an error, not "nothing left".
    #[test]
    fn a_permit2_allowance_stands_until_it_expires() {
        let answer = |amount: u64, expiration: u64| {
            call_data(
                [0; 4],
                &[amount, expiration, 9]
                    .map(|value| crate::api::evm_nft::uint256_word(&BigUint::from(value))),
            )[4..]
                .to_vec()
        };
        let standing = |answer: &[u8], now| approval(ApprovalKind::Permit2).left(answer, now);
        let left = StandingApproval {
            allowance: Some(BigUint::from(5u8)),
            expires_at: Some(1_000),
        };
        assert_eq!(standing(&answer(5, 1_000), 1_000).unwrap(), Some(left));
        assert_eq!(standing(&answer(5, 1_000), 1_001).unwrap(), None);
        assert_eq!(standing(&answer(0, 1_000), 1).unwrap(), None);
        assert_eq!(
            standing(&answer(5, NEVER_LAPSES), 1)
                .unwrap()
                .unwrap()
                .expires_at,
            None
        );
        assert!(standing(&answer(5, 1_000)[..32], 1).is_err());
        assert!(
            approval(ApprovalKind::Operator)
                .left(&answer(2, 0)[..32], 1)
                .is_err()
        );
    }

    /// One NFT's approval stands while its collection names the spender for
    /// it and the wallet its owner. A collection that reverts, as a burned
    /// token's does, has none, while a node that did not run the read has not
    /// said so.
    #[test]
    fn an_nfts_approval_stands_for_its_owner_and_spender_alone() {
        let nft = |spender: &str| Approval {
            spender: spender.into(),
            ..approval(ApprovalKind::Nft {
                token_id: "7".into(),
            })
        };
        let names = |address: &str| {
            Ok(json!(format!(
                "0x{}",
                hex::encode(address_word(address).unwrap())
            )))
        };
        let failed = |error: &str| Err(ApiError::rejected(error));
        let reverted = || failed(r#"rpc error: {"code":3,"message":"execution reverted"}"#);
        let nobody = format!("0x{}", "00".repeat(20));
        let stands = |spender: &str, replies| {
            let standing = nft(spender).standing(OWNER, replies, 0);
            standing.map(|standing| standing.is_some()).ok()
        };
        for (spender, replies, expected) in [
            (SPENDER, vec![names(SPENDER), names(OWNER)], Some(true)),
            (SPENDER, vec![names(TOKEN), names(OWNER)], Some(false)),
            (SPENDER, vec![names(SPENDER), names(TOKEN)], Some(false)),
            (SPENDER, vec![reverted(), reverted()], Some(false)),
            (SPENDER, vec![names(SPENDER), reverted()], Some(false)),
            (SPENDER, vec![Ok(json!("0x")), Ok(json!("0x"))], Some(false)),
            (
                nobody.as_str(),
                vec![names(&nobody), names(OWNER)],
                Some(false),
            ),
            (
                SPENDER,
                vec![names(SPENDER), failed("rpc error: rate limited")],
                None,
            ),
        ] {
            assert_eq!(stands(spender, replies.clone()), expected, "{replies:?}");
        }
    }
}
