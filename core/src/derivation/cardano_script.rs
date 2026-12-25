//! A Cardano native script: the account whose address is the script's
//! hash, and whose spends carry the script and the signatures it asks for.
//! `sig` names a key hash, `all`, `any` and `atLeast` combine scripts, and
//! `after` and `before` bound the slots a spend is valid in. A bound binds
//! only the branch it sits in: under `any` or `atLeast`, a spend need meet
//! only the bounds of the branches it satisfies.
//!
//! A script is evaluated as cardano-ledger's `evalTimelock` evaluates it:
//! against the set of keys whose vkey witnesses the transaction carries, so
//! one signature satisfies every `sig` naming its key, and against the
//! transaction's validity interval, an open end failing the bound it meets.
//!
//! The policy is written as cardano-cli writes a simple script:
//! `{"type": "atLeast", "required": 2, "scripts": [{"type": "sig",
//! "keyHash": "…"}, …]}`. Each cosigner's key is derived along CIP-1854
//! (`m/1854'/1815'/account'/role/index`).

use serde::{Deserialize, Serialize};

use crate::derivation::error::DerivationError;
use crate::registry::Chain;

/// How deep scripts may nest: deeper than any wallet writes.
const MAX_DEPTH: usize = 8;
/// The most keys a script may name, each counted once. The fewest keys that
/// satisfy a script is found exactly by a search over sets of them, at most
/// 2^17 steps of two evaluations each.
const MAX_KEYS: usize = 16;
/// The most parts a script may have, each `sig`, `all`, `any`, `atLeast`,
/// `after` and `before` counted once. An evaluation reads each part once
/// and an `atLeast`'s parts once for each signature it counts up to; its
/// time bounds name at most 63 slots, so the stretches of slots between
/// them fit one 64-bit set.
const MAX_PARTS: usize = 64;

/// A native script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum NativeScript {
    Sig {
        #[serde(rename = "keyHash")]
        key_hash: String,
    },
    All {
        scripts: Vec<NativeScript>,
    },
    Any {
        scripts: Vec<NativeScript>,
    },
    AtLeast {
        required: u64,
        scripts: Vec<NativeScript>,
    },
    /// Valid from this slot on (`InvalidBefore`).
    After {
        slot: u64,
    },
    /// Valid before this slot (`InvalidHereafter`).
    Before {
        slot: u64,
    },
}

fn cbor_uint(n: u64) -> Vec<u8> {
    let mut out = Vec::new();
    match n {
        0..=23 => out.push(n as u8),
        24..=0xff => out.extend([0x18, n as u8]),
        0x100..=0xffff => {
            out.push(0x19);
            out.extend((n as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(0x1a);
            out.extend((n as u32).to_be_bytes());
        }
        _ => {
            out.push(0x1b);
            out.extend(n.to_be_bytes());
        }
    }
    out
}

fn cbor_head(major: u8, length: usize) -> Vec<u8> {
    let mut head = cbor_uint(length as u64);
    head[0] |= major << 5;
    head
}

impl NativeScript {
    /// `text` as a native script: well formed, each key hash 28 bytes, each
    /// `atLeast` asking no more than it holds, nested at most eight deep,
    /// naming at most 16 keys in at most 64 parts, and satisfied by its
    /// keys in some slot.
    pub(crate) fn parse(text: &str) -> Result<Self, DerivationError> {
        let script: Self = serde_json::from_str(text.trim()).map_err(|_| {
            DerivationError::invalid(
                "A Cardano native script is cardano-cli's JSON: sig, all, any, atLeast, after and before.",
            )
        })?;
        script.check(0)?;
        let keys = script.key_hashes().len();
        if keys == 0 {
            return Err(DerivationError::invalid(
                "A Cardano multisig script names at least one key.",
            ));
        }
        if keys > MAX_KEYS || script.parts() > MAX_PARTS {
            return Err(DerivationError::refused(
                "A Cardano multisig script names at most %@ keys in at most %@ parts.",
                [MAX_KEYS, MAX_PARTS],
            ));
        }
        if script.min_signers().is_none() {
            return Err(DerivationError::invalid(
                "No keys satisfy this script in any slot: its funds can never be spent.",
            ));
        }
        Ok(script)
    }

    /// A script already on chain, as an indexer writes it: well formed,
    /// whether or not its keys can ever satisfy it.
    pub(crate) fn on_chain(json: &serde_json::Value) -> Option<Self> {
        let script = Self::deserialize(json).ok()?;
        script.check(0).ok()?;
        Some(script)
    }

    /// How many parts the script has, itself included.
    fn parts(&self) -> usize {
        match self {
            Self::All { scripts } | Self::Any { scripts } | Self::AtLeast { scripts, .. } => {
                1 + scripts.iter().map(Self::parts).sum::<usize>()
            }
            _ => 1,
        }
    }

    fn check(&self, depth: usize) -> Result<(), DerivationError> {
        if depth > MAX_DEPTH {
            return Err(DerivationError::invalid("The script nests too deep."));
        }
        match self {
            Self::Sig { key_hash } => {
                if hex::decode(key_hash)
                    .ok()
                    .filter(|bytes| bytes.len() == 28)
                    .is_none()
                {
                    return Err(DerivationError::invalid(
                        "A script's key hash is 28 bytes of hex.",
                    ));
                }
            }
            Self::All { scripts } | Self::Any { scripts } => {
                for script in scripts {
                    script.check(depth + 1)?;
                }
            }
            Self::AtLeast { required, scripts } => {
                if *required > scripts.len() as u64 {
                    return Err(DerivationError::invalid(
                        "An atLeast script asks for more than it holds.",
                    ));
                }
                for script in scripts {
                    script.check(depth + 1)?;
                }
            }
            Self::After { .. } | Self::Before { .. } => {}
        }
        Ok(())
    }

    /// The policy in the one spelling stored: key hashes lowercase.
    pub(crate) fn canonical(&self) -> String {
        serde_json::to_string(&self.lowercase()).expect("a script serializes")
    }

    fn lowercase(&self) -> Self {
        match self {
            Self::Sig { key_hash } => Self::Sig {
                key_hash: key_hash.to_ascii_lowercase(),
            },
            Self::All { scripts } => Self::All {
                scripts: scripts.iter().map(Self::lowercase).collect(),
            },
            Self::Any { scripts } => Self::Any {
                scripts: scripts.iter().map(Self::lowercase).collect(),
            },
            Self::AtLeast { required, scripts } => Self::AtLeast {
                required: *required,
                scripts: scripts.iter().map(Self::lowercase).collect(),
            },
            other => other.clone(),
        }
    }

    /// The script in CBOR: `[0, keyhash]`, `[1, scripts]`, `[2, scripts]`,
    /// `[3, n, scripts]`, `[4, slot]`, `[5, slot]`.
    pub(crate) fn cbor(&self) -> Vec<u8> {
        let list = |scripts: &[Self]| {
            let mut out = cbor_head(4, scripts.len());
            for script in scripts {
                out.extend(script.cbor());
            }
            out
        };
        let mut out = Vec::new();
        match self {
            Self::Sig { key_hash } => {
                out.extend([0x82, 0x00]);
                let bytes = hex::decode(key_hash).expect("checked");
                out.extend(cbor_head(2, bytes.len()));
                out.extend(bytes);
            }
            Self::All { scripts } => {
                out.extend([0x82, 0x01]);
                out.extend(list(scripts));
            }
            Self::Any { scripts } => {
                out.extend([0x82, 0x02]);
                out.extend(list(scripts));
            }
            Self::AtLeast { required, scripts } => {
                out.extend([0x83, 0x03]);
                out.extend(cbor_uint(*required));
                out.extend(list(scripts));
            }
            Self::After { slot } => {
                out.extend([0x82, 0x04]);
                out.extend(cbor_uint(*slot));
            }
            Self::Before { slot } => {
                out.extend([0x82, 0x05]);
                out.extend(cbor_uint(*slot));
            }
        }
        out
    }

    /// The script's hash: Blake2b-224 of the native-script tag (0) and its
    /// CBOR.
    pub(crate) fn hash(&self) -> [u8; 28] {
        crate::derivation::primitives::blake2b::<28>(&[&[0x00], &self.cbor()])
    }

    /// The account's address on `chain`: a Shelley enterprise address of the
    /// script's hash.
    pub(crate) fn address(&self, chain: Chain) -> Result<String, DerivationError> {
        crate::derivation::cardano::script_enterprise_address(&self.hash(), !chain.is_testnet())
    }

    /// Every key hash the script names, each once, in the order named.
    pub(crate) fn key_hashes(&self) -> Vec<[u8; 28]> {
        let mut found: Vec<[u8; 28]> = Vec::new();
        self.collect_keys(&mut found);
        found
    }

    fn collect_keys(&self, found: &mut Vec<[u8; 28]>) {
        match self {
            Self::Sig { key_hash } => {
                let hash: [u8; 28] = hex::decode(key_hash)
                    .expect("checked")
                    .try_into()
                    .expect("checked");
                if !found.contains(&hash) {
                    found.push(hash);
                }
            }
            Self::All { scripts } | Self::Any { scripts } | Self::AtLeast { scripts, .. } => {
                for script in scripts {
                    script.collect_keys(found);
                }
            }
            Self::After { .. } | Self::Before { .. } => {}
        }
    }

    /// The slots a spend can be valid in, each branch's bounds read on their
    /// own and every key signing: from the first (`None` for the chain's
    /// first) to before the one from which no spend ever is again (`None`
    /// when there is none). Slots between the two may admit none. A script
    /// no slot admits a spend in, which `parse` refuses, reads
    /// `(None, Some(0))`.
    pub(crate) fn validity(&self) -> (Option<u64>, Option<u64>) {
        let turns = self.turns();
        let open: Vec<usize> = (0..turns.len())
            .filter(|&i| self.holds_in(turns[i]))
            .collect();
        let (Some(&first), Some(&last)) = (open.first(), open.last()) else {
            return (None, Some(0));
        };
        (
            (turns[first] > 0).then_some(turns[first]),
            turns.get(last + 1).copied(),
        )
    }

    /// The first slot from `slot` on in which a spend can be valid, every
    /// key signing; `None` when none is.
    pub(crate) fn spendable_from(&self, slot: u64) -> Option<u64> {
        std::iter::once(slot)
            .chain(self.turns().into_iter().filter(|turn| *turn > slot))
            .find(|slot| self.holds_in(*slot))
    }

    /// The validity of a spend built in slot `now`, valid until `ttl` (after
    /// `now`) at the latest: `(start, ttl)`, or `None` when no spend valid in
    /// `now` can satisfy the script. Every key the script names counts as
    /// able to sign, and every bound of a branch that can be satisfied in
    /// `now` is met: the start is the latest such `after`, the end the
    /// earliest such `before` when sooner than `ttl`. So any of those
    /// branches completes the spend, and no spend valid in `now` accepts a
    /// set of signatures this one refuses. A branch that cannot be satisfied
    /// in `now` is left out, and so are its bounds.
    pub(crate) fn spend_validity(&self, now: u64, ttl: u64) -> Option<(Option<u64>, u64)> {
        if ttl <= now || !self.holds_in(now) {
            return None;
        }
        let (mut start, mut end) = (None, ttl);
        self.meet_bounds(now, &mut start, &mut end);
        Some((start, end))
    }

    fn meet_bounds(&self, now: u64, start: &mut Option<u64>, end: &mut u64) {
        if !self.holds_in(now) {
            return;
        }
        match self {
            Self::After { slot } => *start = (*start).max(Some(*slot)),
            Self::Before { slot } => *end = (*end).min(*slot),
            Self::Sig { .. } => {}
            Self::All { scripts } | Self::Any { scripts } | Self::AtLeast { scripts, .. } => {
                for script in scripts {
                    script.meet_bounds(now, start, end);
                }
            }
        }
    }

    /// Whether a spend valid in `slot` can satisfy the script, every key
    /// signing: one valid from `slot` until the next meets every bound any
    /// spend valid in `slot` can.
    fn holds_in(&self, slot: u64) -> bool {
        let gates = Gates::new(self, &[(Some(slot), slot.checked_add(1))]);
        gates.holds(gates.every_key()) != 0
    }

    /// The slots at which whether a spend can be valid may change: the
    /// chain's first and every slot a bound names, ascending.
    fn turns(&self) -> Vec<u64> {
        let mut slots = vec![0];
        self.collect_bounds(&mut slots);
        slots.sort_unstable();
        slots.dedup();
        slots
    }

    fn collect_bounds(&self, slots: &mut Vec<u64>) {
        match self {
            Self::After { slot } | Self::Before { slot } => slots.push(*slot),
            Self::Sig { .. } => {}
            Self::All { scripts } | Self::Any { scripts } | Self::AtLeast { scripts, .. } => {
                for script in scripts {
                    script.collect_bounds(slots);
                }
            }
        }
    }

    /// The validity a spend most favourable to the script has in each
    /// stretch of slots between its bounds: from the stretch's first slot
    /// until the next. No spend valid in a slot meets a bound this one
    /// misses, as `after` asks for a later start and `before` an earlier end.
    fn every_slot(&self) -> Vec<(Option<u64>, Option<u64>)> {
        self.turns()
            .into_iter()
            .map(|slot| (Some(slot), slot.checked_add(1)))
            .collect()
    }

    /// The fewest keys whose signatures satisfy the script for a transaction
    /// valid from `start` (inclusive) until `end` (exclusive), each open
    /// when unset; `None` when no keys' do. Each key counts once, however
    /// many `sig`s name it.
    pub(crate) fn fewest_signers(&self, start: Option<u64>, end: Option<u64>) -> Option<u64> {
        Gates::new(self, &[(start, end)]).fewest()
    }

    /// The fewest keys whose signatures satisfy the script in the slot most
    /// favourable to it: no spend in any slot takes fewer. `None` when no
    /// keys' do in any slot, which `parse` refuses.
    pub(crate) fn min_signers(&self) -> Option<u64> {
        Gates::new(self, &self.every_slot()).fewest()
    }

    /// Whether `signed` key hashes satisfy the script for a spend valid
    /// from `start` (inclusive) to `end` (exclusive), each open when unset:
    /// `evalTimelock`.
    pub(crate) fn satisfied(
        &self,
        signed: &[[u8; 28]],
        start: Option<u64>,
        end: Option<u64>,
    ) -> bool {
        let gates = Gates::new(self, &[(start, end)]);
        gates.holds(gates.key_set(signed)) != 0
    }

    /// The keys whose signatures count toward a spend valid from `start`
    /// (inclusive) to `end` (exclusive): those a `sig` names in a branch
    /// that can hold within it, every key signing. A key only branches the
    /// validity rules out name counts for nothing there.
    pub(crate) fn counting_keys(&self, start: Option<u64>, end: Option<u64>) -> Vec<[u8; 28]> {
        Gates::new(self, &[(start, end)]).counting()
    }

    /// The keys whose signatures count toward a spend in some slot.
    pub(crate) fn keys_counting_in_some_slot(&self) -> Vec<[u8; 28]> {
        Gates::new(self, &self.every_slot()).counting()
    }
}

/// A validity interval: its first slot and the slot it ends before, each
/// open when unset.
type Interval = (Option<u64>, Option<u64>);

/// A script ready to evaluate against some validity intervals at once, at
/// most 64: each key a bit of a key set, in the order `key_hashes` names
/// them, and each part the set of intervals in which it holds.
struct Gates {
    keys: Vec<[u8; 28]>,
    root: Gate,
    /// Every interval.
    every: u64,
}

enum Gate {
    /// A key's bit.
    Key(u32),
    /// The intervals a time bound holds in.
    Bound(u64),
    All(Vec<Gate>),
    Any(Vec<Gate>),
    AtLeast(usize, Vec<Gate>),
}

impl Gates {
    fn new(script: &NativeScript, intervals: &[Interval]) -> Self {
        let keys = script.key_hashes();
        let root = Self::gate(script, &keys, intervals);
        Self {
            keys,
            root,
            every: u64::MAX >> (64 - intervals.len().clamp(1, 64)),
        }
    }

    /// `script` as a gate. As `evalTimelock` reads a bound, `after s` holds
    /// for a start at or after `s` and `before s` for an end at or before
    /// it, an open start or end holding neither.
    fn gate(script: &NativeScript, keys: &[[u8; 28]], intervals: &[Interval]) -> Gate {
        let within = |holds: &dyn Fn(&Interval) -> bool| {
            intervals
                .iter()
                .take(64)
                .enumerate()
                .filter(|(_, interval)| holds(interval))
                .fold(0u64, |set, (index, _)| set | 1 << index)
        };
        let gates = |scripts: &[NativeScript]| {
            scripts
                .iter()
                .map(|script| Self::gate(script, keys, intervals))
                .collect()
        };
        match script {
            // `parse` holds every key to 28 bytes and a script to 16 keys;
            // a key outside them is one no witness can be.
            NativeScript::Sig { key_hash } => Gate::Key(
                hex::decode(key_hash)
                    .ok()
                    .and_then(|hash| keys.iter().position(|key| key.as_slice() == hash))
                    .and_then(|index| 1u32.checked_shl(u32::try_from(index).ok()?))
                    .unwrap_or(0),
            ),
            NativeScript::After { slot } => Gate::Bound(within(&|(start, _)| {
                start.is_some_and(|start| *slot <= start)
            })),
            NativeScript::Before { slot } => {
                Gate::Bound(within(&|(_, end)| end.is_some_and(|end| end <= *slot)))
            }
            NativeScript::All { scripts } => Gate::All(gates(scripts)),
            NativeScript::Any { scripts } => Gate::Any(gates(scripts)),
            NativeScript::AtLeast { required, scripts } => Gate::AtLeast(
                usize::try_from(*required).unwrap_or(usize::MAX),
                gates(scripts),
            ),
        }
    }

    fn every_key(&self) -> u32 {
        u32::MAX >> (32 - self.keys.len().clamp(1, 32))
    }

    /// The key set of `signed`, those the script names.
    fn key_set(&self, signed: &[[u8; 28]]) -> u32 {
        self.keys
            .iter()
            .enumerate()
            .filter(|(_, key)| signed.contains(key))
            .fold(0, |set, (index, _)| set | 1 << index)
    }

    /// The intervals in which the signatures of `keys` satisfy the script.
    fn holds(&self, keys: u32) -> u64 {
        self.holds_at(&self.root, keys)
    }

    fn holds_at(&self, gate: &Gate, keys: u32) -> u64 {
        match gate {
            Gate::Key(bit) if keys & bit != 0 => self.every,
            Gate::Key(_) => 0,
            Gate::Bound(within) => *within,
            Gate::All(gates) => gates
                .iter()
                .fold(self.every, |held, gate| held & self.holds_at(gate, keys)),
            Gate::Any(gates) => gates
                .iter()
                .fold(0, |held, gate| held | self.holds_at(gate, keys)),
            Gate::AtLeast(required, gates) => {
                // `reached[j]`: the intervals in which at least j of the
                // parts read so far hold.
                let mut reached = [0u64; MAX_PARTS];
                if *required >= reached.len() {
                    return 0;
                }
                reached[0] = self.every;
                for (read, gate) in gates.iter().enumerate() {
                    let held = self.holds_at(gate, keys);
                    for count in (1..=(*required).min(read + 1)).rev() {
                        reached[count] |= reached[count - 1] & held;
                    }
                }
                reached[*required]
            }
        }
    }

    /// The fewest keys whose signatures satisfy the script in some
    /// interval; `None` when every key's do not. A search over key sets,
    /// each key taken or left in turn, that stops a branch once its keys
    /// satisfy the script, once it cannot take fewer keys than a set found,
    /// and once its keys and every key still undecided do not satisfy it:
    /// a script asks for more keys, never fewer, as it is given more.
    fn fewest(&self) -> Option<u64> {
        let every_key = self.every_key();
        if self.holds(every_key) == 0 {
            return None;
        }
        let mut fewest = self.keys.len();
        self.search(0, 0, &mut fewest);
        Some(fewest as u64)
    }

    fn search(&self, next: usize, taken: u32, fewest: &mut usize) {
        let count = taken.count_ones() as usize;
        if count >= *fewest {
            return;
        }
        if self.holds(taken) != 0 {
            *fewest = count;
            return;
        }
        let decided = 1u32
            .checked_shl(next as u32)
            .map_or(u32::MAX, |bit| bit - 1);
        let undecided = self.every_key() & !decided;
        if next == self.keys.len() || count + 1 >= *fewest || self.holds(taken | undecided) == 0 {
            return;
        }
        self.search(next + 1, taken | 1 << next, fewest);
        self.search(next + 1, taken, fewest);
    }

    /// The keys a `sig` names whose every enclosing part holds, every key
    /// signing, in some interval.
    fn counting(&self) -> Vec<[u8; 28]> {
        let mut found = 0u32;
        self.live(&self.root, self.every, &mut found);
        self.keys
            .iter()
            .enumerate()
            .filter(|(index, _)| found & 1 << index != 0)
            .map(|(_, key)| *key)
            .collect()
    }

    fn live(&self, gate: &Gate, within: u64, found: &mut u32) {
        let within = within & self.holds_at(gate, self.every_key());
        if within == 0 {
            return;
        }
        match gate {
            Gate::Key(bit) => *found |= bit,
            Gate::Bound(_) => {}
            Gate::All(gates) | Gate::Any(gates) | Gate::AtLeast(_, gates) => {
                for gate in gates {
                    self.live(gate, within, found);
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/cardano_script.rs"]
mod tests;
