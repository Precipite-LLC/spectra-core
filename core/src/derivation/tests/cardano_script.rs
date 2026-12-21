//! A native script's keys and time bounds, against an evaluation of its JSON
//! written here from cardano-ledger's `evalTimelock`: a spend valid from
//! `start` (inclusive) until `ttl` (exclusive) meets `after s` when it has a
//! start of at least `s`, and `before s` when it has an end of at most `s`;
//! a set of keys meets every `sig` naming one of them. And against the
//! ledger's own cases and CSL's encoding (`cardano-multisig.json`'s
//! `evaluation`, from tests/vectors/generate-cardano-multisig-vectors.cjs).

use super::*;
use serde_json::{Value, json};

fn key(name: char) -> String {
    name.to_string().repeat(56)
}

fn sig(name: char) -> Value {
    json!({"type": "sig", "keyHash": key(name)})
}

fn after(slot: u64) -> Value {
    json!({"type": "after", "slot": slot})
}

fn before(slot: u64) -> Value {
    json!({"type": "before", "slot": slot})
}

fn all(scripts: Vec<Value>) -> Value {
    json!({"type": "all", "scripts": scripts})
}

fn any(scripts: Vec<Value>) -> Value {
    json!({"type": "any", "scripts": scripts})
}

fn at_least(required: u64, scripts: Vec<Value>) -> Value {
    json!({"type": "atLeast", "required": required, "scripts": scripts})
}

fn parse(script: &Value) -> NativeScript {
    NativeScript::parse(&script.to_string()).unwrap()
}

/// Whether `script` holds for a spend `signed` by those keys and valid from
/// `start` until `ttl`, an end open when unset.
fn evaluate(script: &Value, signed: &[String], start: Option<u64>, ttl: Option<u64>) -> bool {
    let holding = || {
        script["scripts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|inner| evaluate(inner, signed, start, ttl))
            .count()
    };
    let slot = || script["slot"].as_u64().unwrap();
    match script["type"].as_str().unwrap() {
        "sig" => signed
            .iter()
            .any(|key| Some(key.as_str()) == script["keyHash"].as_str()),
        "after" => start.is_some_and(|start| slot() <= start),
        "before" => ttl.is_some_and(|ttl| ttl <= slot()),
        "all" => holding() == script["scripts"].as_array().unwrap().len(),
        "any" => holding() >= 1,
        "atLeast" => holding() as u64 >= script["required"].as_u64().unwrap(),
        other => panic!("{other}"),
    }
}

/// Every set of the keys `script` names, each key once.
fn key_sets(script: &Value) -> Vec<Vec<String>> {
    fn named(script: &Value, keys: &mut Vec<String>) {
        if let Some(key) = script["keyHash"].as_str()
            && !keys.iter().any(|named| named == key)
        {
            keys.push(key.to_string());
        }
        for inner in script["scripts"].as_array().into_iter().flatten() {
            named(inner, keys);
        }
    }
    let mut keys = Vec::new();
    named(script, &mut keys);
    (0..1usize << keys.len())
        .map(|mask| {
            (0..keys.len())
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| keys[i].clone())
                .collect()
        })
        .collect()
}

fn hashes(keys: &[String]) -> Vec<[u8; 28]> {
    keys.iter()
        .map(|key| hex::decode(key).unwrap().try_into().unwrap())
        .collect()
}

/// The keys a `sig` names whose every enclosing part `holds` for every key.
fn live_keys(script: &Value, holds: &dyn Fn(&Value) -> bool, found: &mut Vec<[u8; 28]>) {
    if !holds(script) {
        return;
    }
    if let Some(key) = script["keyHash"].as_str() {
        let key = hashes(&[key.to_string()])[0];
        if !found.contains(&key) {
            found.push(key);
        }
    }
    for inner in script["scripts"].as_array().into_iter().flatten() {
        live_keys(inner, holds, found);
    }
}

/// The smallest set of keys that satisfies `script` for a spend valid from
/// `start` until `ttl`, every set tried.
fn fewest(script: &Value, start: Option<u64>, ttl: Option<u64>) -> Option<u64> {
    key_sets(script)
        .iter()
        .filter(|signed| evaluate(script, signed, start, ttl))
        .map(|signed| signed.len() as u64)
        .min()
}

/// Checks `script` in every slot to `horizon`, which lies past every bound
/// it names, so that whether it can be spent no longer changes there. Keys
/// count once each: the fewest signatures that satisfy it is the smallest
/// set of distinct keys that does.
fn check(script: &Value, horizon: u64) {
    let parsed = parse(script);
    let sets = key_sets(script);
    let every_key = sets.last().unwrap().clone();
    // A spend valid in `slot` can satisfy the script exactly when one valid
    // from `slot` until the next does with every key: no spend valid in
    // `slot` meets more bounds.
    let open = |slot: u64| evaluate(script, &every_key, Some(slot), Some(slot + 1));
    for now in 0..=horizon {
        for lifetime in [1, 7, 7_200] {
            let Some((start, ttl)) = parsed.spend_validity(now, now + lifetime) else {
                assert!(!open(now), "{script} in {now}");
                continue;
            };
            let context = format!("{script} in {now}: {start:?}..{ttl}");
            assert!(
                start.is_none_or(|start| start <= now) && now < ttl && ttl <= now + lifetime,
                "{context}"
            );
            for signed in &sets {
                let holds = evaluate(script, signed, start, Some(ttl));
                if evaluate(script, signed, Some(now), Some(now + 1)) {
                    assert!(holds, "{context} refuses {signed:?}");
                }
                assert_eq!(
                    parsed.satisfied(&hashes(signed), start, Some(ttl)),
                    holds,
                    "{context} {signed:?}"
                );
            }
            let fewest = fewest(script, start, Some(ttl));
            assert!(fewest.is_some(), "{context}");
            assert_eq!(parsed.fewest_signers(start, Some(ttl)), fewest, "{context}");
            let mut live = Vec::new();
            live_keys(
                script,
                &|part| evaluate(part, &every_key, start, Some(ttl)),
                &mut live,
            );
            let mut counting = parsed.counting_keys(start, Some(ttl));
            live.sort_unstable();
            counting.sort_unstable();
            assert_eq!(counting, live, "{context}");
        }
        assert_eq!(
            parsed.spendable_from(now),
            (now..=horizon).find(|slot| open(*slot)),
            "{script} from {now}"
        );
    }
    let open_slots: Vec<u64> = (0..=horizon).filter(|slot| open(*slot)).collect();
    let validity = match (open_slots.first(), open_slots.last()) {
        (Some(&first), Some(&last)) => (
            (first > 0).then_some(first),
            (last < horizon).then_some(last + 1),
        ),
        _ => (None, Some(0)),
    };
    assert_eq!(parsed.validity(), validity, "{script}");
    // The account's threshold: the fewest keys in the slot most favourable
    // to the script.
    let most_favourable = (0..=horizon)
        .filter_map(|slot| fewest(script, Some(slot), Some(slot + 1)))
        .min();
    assert_eq!(parsed.min_signers(), most_favourable, "{script}");
}

/// In every slot, a spend's validity meets the bounds of each branch that
/// can be satisfied then and no other: any set of signatures a spend valid
/// then could be satisfied by satisfies it, and its threshold is the fewest
/// that do.
#[test]
fn a_spend_meets_the_bounds_of_every_branch_it_can_satisfy() {
    for script in [
        any(vec![all(vec![sig('a'), before(100)]), sig('b')]),
        at_least(2, vec![sig('a'), sig('b'), after(50)]),
        all(vec![
            sig('c'),
            any(vec![
                all(vec![sig('a'), before(100)]),
                all(vec![sig('b'), after(50)]),
            ]),
        ]),
        any(vec![
            all(vec![sig('a'), before(100)]),
            all(vec![sig('b'), before(200)]),
        ]),
        any(vec![
            all(vec![sig('a'), before(100)]),
            all(vec![sig('b'), after(200)]),
        ]),
        at_least(
            2,
            vec![
                all(vec![sig('a'), after(20), before(120)]),
                any(vec![sig('b'), before(60)]),
                all(vec![sig('c'), after(80)]),
            ],
        ),
        sig('a'),
        // A key two branches name, under bounds of its own in each.
        all(vec![
            any(vec![sig('a'), sig('b')]),
            any(vec![sig('a'), sig('c')]),
        ]),
        at_least(
            2,
            vec![
                all(vec![sig('a'), sig('b')]),
                all(vec![sig('a'), sig('c')]),
                all(vec![sig('b'), sig('c')]),
            ],
        ),
        any(vec![
            all(vec![sig('a'), before(100)]),
            all(vec![sig('a'), sig('b'), after(200)]),
        ]),
        at_least(
            2,
            vec![
                any(vec![sig('a'), all(vec![sig('b'), before(100)])]),
                all(vec![sig('a'), after(50)]),
                at_least(1, vec![sig('b'), sig('c')]),
            ],
        ),
        any(vec![
            all(vec![sig('a'), after(200), before(100)]),
            all(vec![sig('a'), sig('b')]),
        ]),
    ] {
        check(&script, 300);
    }
}

/// `any[all[sig A, before 100], sig B]`: past slot 100, B still spends.
#[test]
fn an_expired_branch_beside_an_open_one_leaves_the_account_spendable() {
    let script = parse(&any(vec![all(vec![sig('a'), before(100)]), sig('b')]));
    assert_eq!(script.validity(), (None, None));
    let [a, b] = [hashes(&[key('a')]), hashes(&[key('b')])];
    // Before 100 either key spends, until 100.
    assert_eq!(script.spend_validity(50, 7_250), Some((None, 100)));
    assert!(script.satisfied(&a, None, Some(100)) && script.satisfied(&b, None, Some(100)));
    // From 100 on, B alone, for as long as asked.
    assert_eq!(script.spend_validity(150, 7_350), Some((None, 7_350)));
    assert_eq!(script.fewest_signers(None, Some(7_350)), Some(1));
    assert!(script.satisfied(&b, None, Some(7_350)) && !script.satisfied(&a, None, Some(7_350)));
    // A's signature counts for nothing there.
    assert_eq!(script.counting_keys(None, Some(7_350)), b);
    assert_eq!(script.counting_keys(None, Some(100)), [a[0], b[0]].to_vec());
}

/// `atLeast 2 of [sig A, sig B, after 50]`: before slot 50 both keys spend.
#[test]
fn a_start_not_yet_reached_asks_for_more_signatures_instead() {
    let script = parse(&at_least(2, vec![sig('a'), sig('b'), after(50)]));
    assert_eq!(script.validity(), (None, None));
    assert_eq!(script.spend_validity(10, 7_210), Some((None, 7_210)));
    assert_eq!(script.fewest_signers(None, Some(7_210)), Some(2));
    assert_eq!(script.spend_validity(60, 7_260), Some((Some(50), 7_260)));
    assert_eq!(script.fewest_signers(Some(50), Some(7_260)), Some(1));
}

/// `all[sig C, any[all[sig A, before 100], all[sig B, after 50]]]`: each
/// inner branch keeps its own bound.
#[test]
fn a_branch_inside_another_keeps_its_own_bounds() {
    let script = parse(&all(vec![
        sig('c'),
        any(vec![
            all(vec![sig('a'), before(100)]),
            all(vec![sig('b'), after(50)]),
        ]),
    ]));
    assert_eq!(script.validity(), (None, None));
    assert_eq!(script.spend_validity(10, 7_210), Some((None, 100)));
    assert_eq!(script.spend_validity(70, 7_270), Some((Some(50), 100)));
    assert_eq!(script.spend_validity(150, 7_350), Some((Some(50), 7_350)));
}

/// Once its last branch expires, a script is locked for good, and says so
/// with that branch's slot.
#[test]
fn a_script_whose_every_branch_has_expired_is_locked_for_good() {
    let script = parse(&any(vec![
        all(vec![sig('a'), before(100)]),
        all(vec![sig('b'), before(200)]),
    ]));
    assert_eq!(script.validity(), (None, Some(200)));
    assert_eq!(script.spend_validity(150, 7_350), Some((None, 200)));
    assert_eq!(script.spend_validity(250, 7_450), None);
    assert_eq!(script.spendable_from(250), None);
}

/// A script that cannot be spent yet names the first slot it can be.
#[test]
fn a_script_not_yet_spendable_names_its_first_slot() {
    let gap = parse(&any(vec![
        all(vec![sig('a'), before(100)]),
        all(vec![sig('b'), after(200)]),
    ]));
    assert_eq!(gap.validity(), (None, None));
    assert_eq!(gap.spend_validity(150, 7_350), None);
    assert_eq!(gap.spendable_from(150), Some(200));
    let later = parse(&all(vec![sig('a'), after(50)]));
    assert_eq!(later.validity(), (Some(50), None));
    assert_eq!(later.spendable_from(10), Some(50));
}

/// A key named in two branches counts once: `all[any[A, B], any[A, C]]` is
/// satisfied by A alone, and two of `all[A, B]`, `all[A, C]` and
/// `all[B, C]` by three keys.
#[test]
fn a_key_two_branches_name_counts_once() {
    let shared = parse(&all(vec![
        any(vec![sig('a'), sig('b')]),
        any(vec![sig('a'), sig('c')]),
    ]));
    assert_eq!(shared.fewest_signers(None, Some(100)), Some(1));
    assert_eq!(shared.min_signers(), Some(1));
    let pairs = parse(&at_least(
        2,
        vec![
            all(vec![sig('a'), sig('b')]),
            all(vec![sig('a'), sig('c')]),
            all(vec![sig('b'), sig('c')]),
        ],
    ));
    assert_eq!(pairs.fewest_signers(None, Some(100)), Some(3));
    assert_eq!(pairs.min_signers(), Some(3));
}

/// The account's threshold reads the bounds: a branch no slot admits asks
/// for nothing, and one open only before a slot counts as its slots do.
#[test]
fn the_accounts_threshold_is_the_fewest_in_its_most_favourable_slot() {
    let impossible_branch = parse(&any(vec![
        all(vec![sig('a'), after(200), before(100)]),
        all(vec![sig('a'), sig('b')]),
    ]));
    assert_eq!(impossible_branch.min_signers(), Some(2));
    let early = parse(&any(vec![
        all(vec![sig('a'), before(100)]),
        all(vec![sig('a'), sig('b'), sig('c')]),
    ]));
    assert_eq!(early.min_signers(), Some(1));
    assert_eq!(early.fewest_signers(Some(150), Some(200)), Some(3));
}

/// Refused: a script past 16 keys or 64 parts, and one no keys satisfy in
/// any slot; the largest accepted is evaluated in full.
#[test]
fn a_script_past_its_bounds_or_never_satisfied_is_refused() {
    let key = |index: usize| json!({"type": "sig", "keyHash": format!("{index:056x}")});
    let refusal = |script: Value| {
        NativeScript::parse(&script.to_string())
            .unwrap_err()
            .to_string()
    };
    assert_eq!(
        refusal(all((0..17).map(key).collect())),
        "A Cardano multisig script names at most 16 keys in at most 64 parts."
    );
    let parts: Vec<Value> = (0..64).map(|index| key(index % 4)).collect();
    assert!(refusal(any(parts)).contains("at most 64 parts"));
    for never in [
        all(vec![sig('a'), after(100), before(50)]),
        all(vec![sig('a'), any(Vec::new())]),
    ] {
        assert_eq!(
            refusal(never),
            "No keys satisfy this script in any slot: its funds can never be spent."
        );
    }
    let widest = parse(&all((0..16).map(key).collect()));
    assert_eq!(widest.min_signers(), Some(16));
    let half = parse(&at_least(8, (0..16).map(key).collect()));
    assert_eq!(half.fewest_signers(None, None), Some(8));
    // One of each two neighbours on a ring of sixteen keys: no seven keys
    // do, as each covers two of the sixteen pairs.
    let ring = parse(&all((0..16)
        .map(|index| any(vec![key(index), key((index + 1) % 16)]))
        .collect()));
    assert_eq!(ring.min_signers(), Some(8));
}

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/cardano-multisig.json"
    ))
    .unwrap()
}

/// Each evaluation case is the ledger's: the key-only scripts are the
/// multi-signature cases of cardano-ledger's Shelley test suite, the rest
/// judged by `evalTimelock` against open and closed intervals; each script's
/// CBOR and hash are CSL's, and the fewest distinct keys within each
/// interval is the smallest set that satisfies it. A script no keys satisfy
/// in any slot is refused, though an interval that holds no slot satisfies
/// it.
#[test]
fn evaluation_is_the_ledgers() {
    let fixture = fixture();
    let keys = &fixture["evaluation"]["keys"];
    let number = |value: &Value| value.as_u64();
    for vector in fixture["evaluation"]["scripts"].as_array().unwrap() {
        let name = vector["name"].as_str().unwrap();
        let script: NativeScript = serde_json::from_value(vector["json"].clone()).unwrap();
        assert_eq!(hex::encode(script.cbor()), vector["cbor"], "{name}");
        assert_eq!(hex::encode(script.hash()), vector["hash"], "{name}");
        match NativeScript::parse(&vector["json"].to_string()) {
            Ok(parsed) => assert_eq!(parsed, script, "{name}"),
            Err(_) => assert_eq!(script.min_signers(), None, "{name}"),
        }
        for case in vector["cases"].as_array().unwrap() {
            let signed: Vec<[u8; 28]> = case["signers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|signer| hashes(&[keys[signer.as_str().unwrap()].as_str().unwrap().into()])[0])
                .collect();
            let (start, end) = (number(&case["start"]), number(&case["end"]));
            assert_eq!(
                script.satisfied(&signed, start, end),
                case["holds"].as_bool().unwrap(),
                "{name} {case}"
            );
            assert_eq!(
                script.fewest_signers(start, end),
                number(&case["fewest"]),
                "{name} {case}"
            );
        }
    }
}
