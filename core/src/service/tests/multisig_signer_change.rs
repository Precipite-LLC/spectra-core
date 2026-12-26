use super::*;

const RULES: MultisigSignerRules = MultisigSignerRules {
    max_signers: 3,
    max_weight: 10,
    has_high_threshold: false,
    removable: false,
};
const A: &str = "0x1111111111111111111111111111111111111111";
const B: &str = "0x2222222222222222222222222222222222222222";
const C: &str = "0x3333333333333333333333333333333333333333";

fn change(signers: &[(&str, u64)], threshold: u64) -> MultisigSignerChange {
    MultisigSignerChange {
        permission: None,
        signers: signers
            .iter()
            .map(|(signer, weight)| MultisigSignerWeight {
                signer: signer.to_string(),
                weight: *weight,
            })
            .collect(),
        threshold,
        high_threshold: None,
        expires_in_secs: None,
    }
}

fn refused(rules: &MultisigSignerRules, change: &MultisigSignerChange) -> String {
    checked(Chain::Ethereum, rules, change)
        .unwrap_err()
        .to_string()
}

#[test]
fn a_set_no_one_could_sign_for_is_refused() {
    assert!(refused(&RULES, &change(&[(A, 1), (B, 2)], 4)).contains("no one could sign"));
    assert!(refused(&RULES, &change(&[(A, 1)], 0)).contains("at least 1"));
    assert!(refused(&RULES, &change(&[], 0)).contains("at least one signer"));
    assert!(refused(&RULES, &change(&[], 1)).contains("no one could sign"));
    // One account in two spellings signs once.
    let upper = format!("0x{}", A[2..].to_uppercase());
    assert!(refused(&RULES, &change(&[(A, 1), (&upper, 1)], 2)).contains("named twice"));
    assert!(refused(&RULES, &change(&[("0x12", 1)], 1)).contains("Not an address"));
    let zero = "0x0000000000000000000000000000000000000000";
    assert!(refused(&RULES, &change(&[(A, 1), (zero, 1)], 1)).contains("belongs to no one"));
}

#[test]
fn a_set_is_held_to_the_networks_rules() {
    assert!(refused(&RULES, &change(&[(A, 0)], 1)).contains("from 1 to 10"));
    assert!(refused(&RULES, &change(&[(A, 11)], 1)).contains("from 1 to 10"));
    let few = MultisigSignerRules {
        max_signers: 1,
        ..RULES
    };
    assert!(refused(&few, &change(&[(A, 1), (B, 1)], 1)).contains("at most 1 signers"));
    let high = MultisigSignerChange {
        high_threshold: Some(2),
        ..change(&[(A, 1), (B, 1)], 1)
    };
    assert!(refused(&RULES, &high).contains("no separate threshold"));
    let rules = MultisigSignerRules {
        has_high_threshold: true,
        removable: true,
        ..RULES
    };
    assert!(checked(Chain::Ethereum, &rules, &high).is_ok());
    let low = MultisigSignerChange {
        high_threshold: Some(1),
        ..change(&[(A, 1), (B, 1)], 2)
    };
    assert!(refused(&rules, &low).contains("no lower"));
    let out_of_reach = MultisigSignerChange {
        high_threshold: Some(3),
        ..change(&[(A, 1), (B, 1)], 2)
    };
    assert!(refused(&rules, &out_of_reach).contains("no one could sign"));
    assert_eq!(
        checked(Chain::Ethereum, &rules, &change(&[], 0)).unwrap(),
        None
    );
}

#[test]
fn how_many_keys_can_be_lost_goes_by_the_heaviest() {
    let spare = |signers: &[(&str, u64)], threshold| {
        SignerSet {
            signers: signers.iter().map(|(s, w)| (s.to_string(), *w)).collect(),
            threshold,
        }
        .spare_signers()
    };
    assert_eq!(spare(&[(A, 1), (B, 1), (C, 1)], 2), 1);
    assert_eq!(spare(&[(A, 1), (B, 1), (C, 1)], 3), 0);
    assert_eq!(spare(&[(A, 1), (B, 1), (C, 1)], 1), 2);
    // A threshold of 0 still takes a signature.
    assert_eq!(spare(&[(A, 1), (B, 1), (C, 1)], 0), 2);
    // Losing the heavy key alone leaves too little.
    assert_eq!(spare(&[(A, 2), (B, 1), (C, 1)], 3), 0);
}

#[test]
fn a_change_names_who_stays_joins_and_leaves() {
    let set = |signers: &[(&str, u64)], threshold| SignerSet {
        signers: signers.iter().map(|(s, w)| (s.to_string(), *w)).collect(),
        threshold,
    };
    let (before, after) = (set(&[(A, 1), (B, 1)], 1), set(&[(C, 1), (B, 2)], 3));
    let change = MultisigPermissionChange::between("owners".into(), Some(&before), Some(&after));
    let rows: Vec<_> = change
        .signers
        .iter()
        .map(|row| (row.signer.as_str(), row.weight_before, row.weight))
        .collect();
    assert_eq!(rows, [(B, 1, 2), (C, 0, 1), (A, 1, 0)]);
    assert_eq!(
        (change.threshold_before, change.threshold),
        (Some(1), Some(3))
    );
    assert_eq!(change.after(), Some(set(&[(B, 2), (C, 1)], 3)));

    let mut policy = MultisigPolicyChange {
        permissions: vec![change],
        warnings: Vec::new(),
    };
    policy.warn_of_lockout();
    let warnings: Vec<_> = policy.warnings.iter().map(ToString::to_string).collect();
    assert!(warnings[0].contains("every signer's key is needed"));
    assert!(warnings[1].contains("no wallet on this device"));
}

/// A front end edits from the account's own sets: each names its permission
/// where the account has several, an XRP account with no signer list starts
/// from an empty one rather than from its own keys, and Stellar's two
/// thresholds are read from the two they stand in.
#[test]
fn an_accounts_sets_are_given_as_they_are() {
    let permission = |name: &str, threshold, signers: &[(&str, u64)]| MultisigPermission {
        name: name.into(),
        threshold,
        signers: signers
            .iter()
            .map(|(signer, weight)| MultisigSigner {
                signer: signer.to_string(),
                weight: *weight,
                signed: false,
                wallet_id: None,
            })
            .collect(),
        covers: Vec::new(),
    };
    let safe = editable(
        MultisigScheme::Safe,
        &[permission("Safe 1.4.1", 2, &[(A, 1), (B, 1)])],
    );
    assert_eq!(safe, [change(&[(A, 1), (B, 1)], 2)]);

    let tron = editable(
        MultisigScheme::TronPermissions,
        &[
            permission("owner (0)", 1, &[(A, 1)]),
            permission("active (2)", 3, &[(A, 2), (B, 1)]),
        ],
    );
    assert_eq!(tron.len(), 2);
    assert_eq!(tron[1].permission.as_deref(), Some("active (2)"));
    assert_eq!(tron[1].threshold, 3);

    let key = permission("master key", 1, &[(A, 1)]);
    let list = permission(xrp::SIGNER_LIST, 5, &[(B, 3), (C, 3)]);
    let none = editable(MultisigScheme::XrplSignerList, std::slice::from_ref(&key));
    assert_eq!(none, [change(&[], 0)]);
    let some = editable(MultisigScheme::XrplSignerList, &[key, list]);
    assert_eq!(some, [change(&[(B, 3), (C, 3)], 5)]);

    let key = crate::derivation::stellar::address_from_public_key(&[7; 32]);
    let stellar = |medium, high| {
        // A signer that is a hash stays whatever is asked for.
        let signers = [(key.as_str(), 1), ("XHASH", 1)];
        let sets = editable(
            MultisigScheme::StellarSigners,
            &[
                permission("low", 0, &signers),
                permission("medium", medium, &signers),
                permission("high", high, &signers),
            ],
        );
        assert_eq!(sets[0].signers, change(&[(key.as_str(), 1)], 1).signers);
        (sets[0].threshold, sets[0].high_threshold)
    };
    assert_eq!(stellar(2, 3), (2, Some(3)));
    // A new account's thresholds are 0, which one signature meets.
    assert_eq!(stellar(0, 0), (1, Some(1)));

    assert!(editable(MultisigScheme::SortedMulti, &[]).is_empty());
}
