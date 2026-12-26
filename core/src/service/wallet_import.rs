//! Import and secret-store adapters.
use super::*;
use crate::derivation::import::{ImportedAddress, WalletImportCommit, WalletImportKind};
use crate::secrets::Redacted;
use zeroize::{Zeroize, Zeroizing};

#[uniffi::export(async_runtime = "tokio")]
impl WalletService {
    /// Reveal a wallet's seed phrase, and whether it takes a passphrase or a
    /// custom HMAC key as well ([`Self::reveal_passphrase`]).
    ///
    /// The password is passed as typed: core applies its one rule for
    /// passwords (surrounding whitespace is not part of one, and a blank one
    /// is refused; no password is `None`). The answer says why a phrase was
    /// not revealed, so a front end words the reason rather than guessing it
    /// from an error string.
    ///
    /// This is the reveal path. Derivation does not need it — core derives
    /// from the phrase without it leaving the crate.
    pub fn reveal_seed_phrase(
        &self,
        wallet_id: String,
        password: Option<String>,
    ) -> Result<SeedPhraseReveal, SpectraBridgeError> {
        Ok(match self.revealed_mnemonic(&wallet_id, password)? {
            Ok(mnemonic) => SeedPhraseReveal::Phrase {
                phrase: mnemonic.phrase.to_string(),
                has_passphrase: !mnemonic.overrides.0.is_empty(),
            },
            Err(reason) => SeedPhraseReveal::Refused { reason },
        })
    }

    /// Reveal what a wallet's seed phrase needs beside it: the BIP-39
    /// passphrase, the custom HMAC key, or both. Under the same password, and
    /// a request of its own, so showing a phrase does not show these with it.
    pub fn reveal_passphrase(
        &self,
        wallet_id: String,
        password: Option<String>,
    ) -> Result<PassphraseReveal, SpectraBridgeError> {
        Ok(match self.revealed_mnemonic(&wallet_id, password)? {
            Ok(mnemonic) if mnemonic.overrides.0.is_empty() => PassphraseReveal::Refused {
                reason: RevealRefusal::NotStored,
            },
            Ok(mnemonic) => PassphraseReveal::Passphrase {
                passphrase: mnemonic.overrides.passphrase().map(str::to_string),
                hmac_key: mnemonic.overrides.hmac_key().map(str::to_string),
            },
            Err(reason) => PassphraseReveal::Refused { reason },
        })
    }

    /// The name an import given none would take now: the first "Wallet N"
    /// no wallet holds. A form shows it where the name is typed, so leaving
    /// the field blank is not a guess.
    pub async fn default_wallet_name(&self) -> Result<String, SpectraBridgeError> {
        let this = self.clone();
        crate::service::worker::run(async move {
            let used: std::collections::HashSet<String> = this
                .wallet_state
                .read()
                .await
                .wallets
                .iter()
                .map(|wallet| wallet.name.clone())
                .collect();
            free_wallet_name(&used)
        })
        .await
    }

    /// What `import_wallets` would store for `commit`, without sealing or
    /// storing anything: the planning the import runs, so the two cannot
    /// disagree. Only a Hedera key's account is read from the network, since
    /// no key alone names one. The password is the import's to judge, not
    /// the preview's.
    pub async fn preview_wallet_import(
        &self,
        commit: WalletImportCommit,
    ) -> Result<crate::derivation::import::WalletImportPreview, SpectraBridgeError> {
        let this = self.clone();
        let commit = SecretCommit(commit);
        crate::service::worker::run(async move {
            let mut plan = plan_import(commit)?;
            this.resolve_key_account(&mut plan).await?;
            let stored = this.wallet_state.read().await.wallets.clone();
            let placed = place_import(plan, &stored)?;
            Ok(crate::derivation::import::WalletImportPreview {
                addresses: placed
                    .plan
                    .wallets
                    .iter()
                    .map(preview_address)
                    .collect::<Result<_, _>>()?,
                rejected_addresses: placed.plan.rejected_addresses,
                upgrades_wallet: placed.upgrade.map(|wallet| wallet.name),
            })
        })
        .await
    }

    /// Import a wallet on one network: derive or validate its address, build
    /// it, and store it. A watch import of several addresses stores one wallet
    /// per address. A signing import whose address or account key a
    /// watch-only wallet on the network already holds gives that wallet its
    /// keys instead; every other duplicate is refused (`place_import`).
    ///
    /// Core seals secrets, then commits the wallets atomically, and removes
    /// the sealed secrets again if the commit fails.
    pub async fn import_wallets(
        &self,
        commit: WalletImportCommit,
    ) -> Result<crate::derivation::import::WalletImportOutcome, SpectraBridgeError> {
        let this = self.clone();
        let commit = SecretCommit(commit);
        crate::service::worker::run(async move {
            let this = &this;
            // `None` is the choice of no password; a `Some` shorter than the
            // minimum, blank included, is refused before anything is planned
            // or stored, rather than left to the secret store after the
            // wallets were built.
            if commit
                .password
                .as_deref()
                .is_some_and(crate::validation::wallet_password_is_too_short)
            {
                return Err(
                    crate::secrets::wallet::WalletSecretError::PasswordTooShort {
                        min_chars: crate::validation::MIN_WALLET_PASSWORD_CHARS,
                    }
                    .into(),
                );
            }
            let mut plan = plan_import(commit)?;
            // A Hedera key's account is the one the network holds for it.
            this.resolve_key_account(&mut plan).await?;
            // A named account is held only once the network confirms it.
            if let Some((account, public_key)) = &plan.named_account_key {
                this.confirm_named_account(plan.commit.request.chain, account, public_key)
                    .await?;
            }
            let is_watch_only = plan.commit.request.kind.is_watch_only();
            this.write_persisted(move |service| async move {
                let database = service.bound_database().await?;
                let source = database.clone();
                let pending = tokio::task::spawn_blocking(move || {
                    crate::wallet_db::pending_secret_deletions(&source)
                })
                .await
                .map_err(SpectraBridgeError::failure)??;
                let mut snapshot = service.wallet_state.read().await.clone();
                // Placed against the state this write commits over, so a
                // duplicate cannot slip in between a check and the commit.
                let Placed { plan, upgrade } = place_import(plan, &snapshot.wallets)?;
                let ImportPlan {
                    mut commit,
                    mut wallets,
                    rejected_addresses,
                    scan_key,
                    ..
                } = plan;
                let seed = commit.seed_phrase.take().map(zeroize::Zeroizing::new);
                let private_key = commit.private_key.take().map(zeroize::Zeroizing::new);
                let password = commit.password.take().map(zeroize::Zeroizing::new);
                if wallets.iter().any(|wallet| pending.contains(&wallet.id)) {
                    return Err(SpectraBridgeError::failure(
                        "Import ID still has pending secret cleanup",
                    ));
                }
                if upgrade.is_none()
                    && wallets
                        .iter()
                        .any(|w| snapshot.wallets.iter().any(|old| old.id == w.id))
                {
                    return Err(SpectraBridgeError::failure("Import ID already exists"));
                }
                if upgrade.is_none() && commit.request.wallet_name.trim().is_empty() {
                    let mut used: std::collections::HashSet<String> = snapshot
                        .wallets
                        .iter()
                        .map(|wallet| wallet.name.clone())
                        .collect();
                    for wallet in &mut wallets {
                        wallet.name = free_wallet_name(&used)?;
                        used.insert(wallet.name.clone());
                    }
                }
                let previous = snapshot.clone();
                // A Zcash account watched by its viewing key and given its
                // phrase scans again from the seed, from the height it was
                // watched from unless the phrase names one: the view-only
                // account it scanned cannot spend.
                let mut upgrade = upgrade;
                let rescan = upgrade.as_mut().and_then(|upgraded| {
                    let watched = previous.wallets.iter().find(|old| {
                        old.id == upgraded.id
                            && old.chain_id.mainnet_counterpart() == Chain::Zcash
                            && old.is_watch_only()
                            && old.restore_height.is_some()
                    })?;
                    if commit.restore_height.is_none() {
                        upgraded.restore_height = watched.restore_height;
                        upgraded.restore_height_estimated = watched.restore_height_estimated;
                    }
                    Some(upgraded.id.clone())
                });
                if let (Some(upgraded), Some(_)) = (&upgrade, &rescan) {
                    wallets = vec![upgraded.clone()];
                }
                let states = match &upgrade {
                    Some(upgraded) => vec![upgraded.clone()],
                    None => wallets.clone(),
                };
                for wallet in states {
                    crate::store::state::upsert_wallet_in_place(&mut snapshot, wallet);
                }
                let mut changes =
                    crate::wallet_db::AppStateChanges::between(Some(&previous), &snapshot)?;
                let secrets = if is_watch_only && scan_key.is_none() {
                    None
                } else {
                    Some(service.secrets()?)
                };
                // The viewing key it was watched by, kept should the upgrade
                // fail.
                let watched_scan_key = match (&secrets, &rescan) {
                    (Some(store), Some(id)) => crate::secrets::wallet::load_scan_key(&**store, id)?,
                    _ => None,
                };
                // The new wallets' secrets are to be deleted until the save
                // that names those wallets, so an import cut off in between
                // leaves none behind. An upgraded wallet is saved already,
                // and what is stored for it goes with it.
                if secrets.is_some() && upgrade.is_none() {
                    let ids: Vec<String> = wallets.iter().map(|wallet| wallet.id.clone()).collect();
                    changes.finish_import(ids.clone());
                    let target = database.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::wallet_db::expect_import(&target, &ids)
                    })
                    .await
                    .map_err(SpectraBridgeError::failure)??;
                }
                let result: Result<(), SpectraBridgeError> = async {
                    if let Some(id) = &rescan {
                        let shielded = crate::wallet_db::zcash::zcash_db_path(&database, id)?;
                        tokio::task::spawn_blocking(move || {
                            crate::wallet_db::zcash::delete_zcash_db(&shielded)
                        })
                        .await??;
                    }
                    if let (Some(store), Some(view)) = (&secrets, &scan_key) {
                        for wallet in &wallets {
                            crate::secrets::wallet::store_scan_key(&**store, &wallet.id, view)?;
                        }
                    }
                    if let Some(store) = secrets.as_ref().filter(|_| !is_watch_only) {
                        for wallet in &wallets {
                            let result = if commit.request.kind == WalletImportKind::PrivateKey {
                                crate::secrets::wallet::store_private_key(
                                    &**store,
                                    &wallet.id,
                                    private_key.as_ref().unwrap().as_str(),
                                    password.as_ref().map(|s| s.as_str()),
                                )
                            } else {
                                crate::secrets::wallet::store_seed_phrase(
                                    &**store,
                                    &wallet.id,
                                    seed.as_ref().unwrap().as_str(),
                                    &commit.derivation_overrides,
                                    password.as_ref().map(|s| s.as_str()),
                                )
                            };
                            result.map_err(SpectraBridgeError::failure)?;
                        }
                    }
                    tokio::task::spawn_blocking(move || changes.save(&database))
                        .await
                        .map_err(SpectraBridgeError::failure)??;
                    Ok(())
                }
                .await;
                if let Err(error) = result {
                    let mut cleanup_errors = Vec::new();
                    if let Some(store) = &secrets {
                        for wallet in &wallets {
                            if let Err(e) = crate::secrets::wallet::delete(&**store, &wallet.id) {
                                cleanup_errors.push(format!("{}: {e}", wallet.id));
                            }
                            // A watched Monero wallet, or Zcash account, the
                            // import would have upgraded keeps its view key.
                            if let (Some(_), Some(view)) =
                                (&upgrade, scan_key.as_ref().or(watched_scan_key.as_ref()))
                                && let Err(e) = crate::secrets::wallet::store_scan_key(
                                    &**store, &wallet.id, view,
                                )
                            {
                                cleanup_errors.push(format!("{}: {e}", wallet.id));
                            }
                        }
                    }
                    return Err(SpectraBridgeError::failure(format!(
                        "{error}; import not committed; secret cleanup failures: {}",
                        cleanup_errors.join(", ")
                    )));
                }
                service.publish_state(snapshot).await;
                Ok(crate::derivation::import::WalletImportOutcome {
                    wallets,
                    rejected_addresses,
                    upgraded: upgrade.is_some(),
                })
            })
            .await
        })
        .await
    }
}

/// An import's commit, its secrets wiped wherever it is dropped: a plan that
/// is refused, a preview, a stored import. The record a front end fills has
/// no `Drop` of its own, which UniFFI's lowering cannot move fields out of.
pub(super) struct SecretCommit(pub(super) WalletImportCommit);

impl std::ops::Deref for SecretCommit {
    type Target = WalletImportCommit;

    fn deref(&self) -> &WalletImportCommit {
        &self.0
    }
}

impl std::ops::DerefMut for SecretCommit {
    fn deref_mut(&mut self) -> &mut WalletImportCommit {
        &mut self.0
    }
}

impl Drop for SecretCommit {
    fn drop(&mut self) {
        self.password.zeroize();
        self.seed_phrase.zeroize();
        self.private_key.zeroize();
        self.derivation_overrides.zeroize_sensitive_fields();
        if let WalletImportKind::WatchViewKey { view_key, .. } = &mut self.request.kind {
            view_key.zeroize();
        }
    }
}

/// An import worked out without storing anything: the commit as core reads
/// it — the phrase canonical, the key in hex, the path resolved — the wallets
/// it builds and the typed addresses it refused. The preview and the import
/// both start here, so the address a page shows is the one the import stores.
pub(super) struct ImportPlan {
    commit: SecretCommit,
    wallets: Vec<crate::store::state::WalletState>,
    rejected_addresses: Vec<String>,
    /// The named account the wallet holds and the public key (hex) the
    /// network must list among its full-access keys before it is stored.
    named_account_key: Option<(String, String)>,
    /// A Monero wallet's private view key, hex, stored outside the password.
    scan_key: Option<Zeroizing<String>>,
    /// A Hedera signing import's account, still to be found on the network
    /// by its key or confirmed where it was named.
    key_account: Option<KeyAccountClaim>,
}

/// What a Hedera signing import claims before the network is asked: the
/// account it names, if any, and the keys its secret may be.
pub(super) struct KeyAccountClaim {
    named: Option<crate::derivation::hedera::HederaAccountId>,
    /// One key, or a bare 32-byte key's Ed25519 and secp256k1 readings.
    keys: Vec<crate::derivation::hedera::HederaPrivateKey>,
}

pub(super) fn plan_import(mut commit: SecretCommit) -> Result<ImportPlan, SpectraBridgeError> {
    // One validation rule for every address, derived or typed, applied
    // before anything is built so a malformed address cannot reach
    // storage.
    commit.request.check_shape()?;
    let chain = commit.request.chain;
    // A phrase generated now holds no account where accounts are created by
    // a transaction (the setup descriptor offers no creation there).
    if commit.created && chain.finds_accounts_by_key() {
        return Err(crate::derivation::error::DerivationError::refused(
            "%@ accounts are created by a transaction: import the phrase or key of one.",
            [chain.chain_display_name()],
        )
        .into());
    }
    // Canonicalize before both derivation and storage, regardless of caller.
    if let Some(typed) = commit.seed_phrase.take().map(Zeroizing::new) {
        let lowered = Zeroizing::new(typed.to_lowercase());
        commit.seed_phrase = Some(lowered.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    // The secret the kind names, and no other: a watch import that
    // carried a phrase, or a phrase import that carried a key, would
    // seal or drop material the caller did not mean to hand over.
    let has_seed = commit
        .seed_phrase
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let has_key = commit
        .private_key
        .as_deref()
        .is_some_and(|k| !k.trim().is_empty());
    match (&commit.request.kind, has_seed, has_key) {
        (WalletImportKind::Phrase, true, false) | (WalletImportKind::PrivateKey, false, true) => {}
        (kind, false, false) if kind.is_watch_only() => {}
        (WalletImportKind::Phrase, false, _) => {
            return Err(SpectraBridgeError::invalid(
                "A phrase import requires a seed phrase.",
            ));
        }
        (WalletImportKind::PrivateKey, _, false) => {
            return Err(SpectraBridgeError::invalid(
                "A private-key import requires a private key.",
            ));
        }
        _ => {
            return Err(SpectraBridgeError::invalid(
                "An import carries only the secret its kind names.",
            ));
        }
    }
    // A key in any of the chain's own encodings, read into the hex the
    // key is sealed and derived as.
    if commit.request.kind == WalletImportKind::PrivateKey {
        let typed = Zeroizing::new(commit.private_key.take().unwrap_or_default());
        commit.private_key =
            Some(crate::derivation::key_formats::parse_private_key(chain, &typed)?.to_string());
    }
    // A blank field is no override, whichever front end left it.
    commit.derivation_overrides = std::mem::take(&mut commit.derivation_overrides).normalized();
    if commit.request.kind != WalletImportKind::Phrase
        && (!commit.derivation_overrides.is_empty()
            || commit
                .derivation_path
                .as_deref()
                .is_some_and(|path| !path.trim().is_empty()))
    {
        return Err(SpectraBridgeError::failure(
            "Derivation overrides require a mnemonic wallet",
        ));
    }
    commit.derivation_overrides.validate_for_chain(chain)?;
    // A Hedera account is the network's, not the key's: a signing import
    // names it or finds it by the key, and either way the network confirms
    // it after planning.
    let hedera_named = if chain.finds_accounts_by_key() {
        match commit
            .named_account
            .take()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
        {
            None => None,
            Some(_) if commit.request.kind.is_watch_only() => {
                return Err(SpectraBridgeError::invalid(
                    "Only a key import takes a named account.",
                ));
            }
            Some(name) => Some(crate::derivation::hedera::HederaAccountId::parse(
                chain, &name,
            )?),
        }
    } else {
        None
    };
    // A named account is a NEAR key holder's, by name; read before deriving
    // so a malformed one is refused before any key work.
    let named_account = match commit
        .named_account
        .take()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
    {
        None => None,
        Some(name) => {
            if !chain.supports_named_sender_accounts()
                || !matches!(
                    commit.request.kind,
                    WalletImportKind::Phrase | WalletImportKind::PrivateKey
                )
            {
                return Err(SpectraBridgeError::invalid(
                    "Only a NEAR key import takes a named account.",
                ));
            }
            let normalized = crate::derivation::import::normalized_import_address(chain, &name)
                .filter(|account| {
                    !(account.len() == 64 && account.bytes().all(|b| b.is_ascii_hexdigit()))
                })
                .ok_or_else(|| {
                    SpectraBridgeError::from(crate::derivation::error::DerivationError::refused(
                        "Not a NEAR named account: %@",
                        [&name],
                    ))
                })?;
            Some(normalized)
        }
    };
    let mut named_account_key = None;
    // A TON key holds one account per wallet contract version; the import
    // names which, W5 unless it says otherwise.
    let ton_wallet = if chain.has_wallet_versions()
        && matches!(
            commit.request.kind,
            WalletImportKind::Phrase | WalletImportKind::PrivateKey
        ) {
        Some(commit.ton_wallet_version.unwrap_or_default())
    } else if commit.ton_wallet_version.is_some() {
        return Err(SpectraBridgeError::invalid(
            "Only a TON key import takes a wallet version.",
        ));
    } else {
        None
    };
    // A phrase in a format the chain's own wallets do not write — BIP-39
    // on Monero or TON — restores nothing those wallets would, so it is
    // refused here rather than read another way.
    if let Some(seed) = commit
        .seed_phrase
        .as_deref()
        .filter(|_| commit.request.kind == WalletImportKind::Phrase)
    {
        crate::derivation::phrase::check_phrase(
            chain,
            seed,
            commit.derivation_overrides.passphrase.as_deref(),
        )?;
    }
    // The wallet's one path, resolved before deriving so the path
    // stored is the one the address came from. Only a phrase walks
    // one, and not a phrase that is one account's key (Algorand's
    // 25-word mnemonic), which refuses one rather than ignoring it.
    commit.derivation_path = match commit
        .seed_phrase
        .as_deref()
        .filter(|_| commit.request.kind == WalletImportKind::Phrase)
    {
        Some(seed) if crate::derivation::phrase::is_single_key(chain, seed) => {
            if commit
                .derivation_path
                .as_deref()
                .is_some_and(|path| !path.trim().is_empty())
            {
                return Err(crate::derivation::error::DerivationError::refused(
                    "This %@ phrase is one account's key and derives without a derivation path.",
                    [chain.chain_display_name()],
                )
                .into());
            }
            None
        }
        Some(_) => crate::derivation::path::import_derivation_path(
            chain,
            commit.derivation_path.as_deref(),
        )?,
        None => None,
    };
    // A derived address is judged by the network it was derived for;
    // a typed one by the chain it was typed for. Typed addresses that
    // do not parse are reported, and the rest imported.
    let mut rejected_addresses = Vec::new();
    let mut key_account = None;
    let imported = match &commit.request.kind {
        WalletImportKind::Phrase | WalletImportKind::PrivateKey
            if chain.finds_accounts_by_key() =>
        {
            let keys = if commit.request.kind == WalletImportKind::PrivateKey {
                crate::derivation::hedera::import_key_candidates(
                    commit.private_key.as_deref().unwrap_or_default(),
                )?
            } else {
                vec![crate::derivation::hedera::phrase_key(
                    chain,
                    commit.seed_phrase.as_deref().unwrap_or_default(),
                    commit.derivation_path.as_deref().unwrap_or_default(),
                    commit.derivation_overrides.passphrase.as_deref(),
                )?]
            };
            key_account = Some(KeyAccountClaim {
                named: hedera_named,
                keys,
            });
            vec![ImportedAddress::KeyAccount]
        }
        WalletImportKind::Phrase | WalletImportKind::PrivateKey => {
            // The secret was matched to its kind above.
            let derived = if let Some(version) = ton_wallet {
                crate::derivation::import::derive_ton_import_address(&commit, version)?
            } else if commit.request.kind == WalletImportKind::PrivateKey {
                crate::derivation::import::derive_private_key_import_address(
                    commit.private_key.as_deref().unwrap_or_default(),
                    chain,
                )?
            } else {
                crate::derivation::import::derive_import_address(
                    commit.seed_phrase.as_deref().unwrap_or_default(),
                    chain,
                    commit.derivation_path.as_deref().unwrap_or_default(),
                    &commit.derivation_overrides,
                )?
            };
            if let Some(account) = &named_account {
                // NEAR's implicit account is the public key in hex.
                named_account_key = Some((account.clone(), derived.to_ascii_lowercase()));
            }
            let derived = named_account.clone().unwrap_or(derived);
            let address = crate::derivation::import::normalized_import_address(chain, &derived)
                .ok_or_else(|| {
                    SpectraBridgeError::from(crate::derivation::error::DerivationError::refused(
                        "Could not derive a %@ address from this secret.",
                        [chain.chain_display_name()],
                    ))
                })?;
            vec![ImportedAddress::Address(address)]
        }
        WalletImportKind::WatchAddresses { addresses } => {
            let (kept, rejected) =
                crate::derivation::import::validated_watch_addresses(chain, addresses);
            rejected_addresses.extend(rejected);
            if kept.is_empty() {
                return Err(if rejected_addresses.is_empty() {
                    SpectraBridgeError::invalid("Enter at least one valid address to import.")
                } else {
                    SpectraBridgeError::refused(
                        "Enter at least one valid address to import. Rejected: %@",
                        [rejected_addresses.join(", ")],
                    )
                });
            }
            kept.into_iter().map(ImportedAddress::Address).collect()
        }
        WalletImportKind::WatchAccountXpub { xpub } => vec![ImportedAddress::AccountXpub(
            crate::derivation::account_key::parse(chain, xpub)?.canonical,
        )],
        WalletImportKind::WatchViewKey { address, view_key } => {
            use crate::derivation::import::WatchedViewKey;
            vec![ImportedAddress::Address(
                match crate::derivation::import::watched_view_key(
                    chain,
                    address.as_deref(),
                    view_key,
                )? {
                    WatchedViewKey::Monero(keys) => keys.address.to_string(),
                    WatchedViewKey::Zcash(key) => key.address,
                },
            )]
        }
        WalletImportKind::WatchMultisig { policy } => {
            let policy = crate::derivation::multisig_policy::AccountPolicy::parse(chain, policy)?;
            vec![ImportedAddress::Multisig {
                address: policy.address(chain)?,
                descriptor: policy.canonical(),
            }]
        }
    };
    // A watched Zcash account's viewing key: its shielded account is made
    // from it at the first scan, and its transparent funds are read by the
    // account key it names.
    let zcash_viewing_key = match &commit.request.kind {
        WalletImportKind::WatchViewKey { address, view_key }
            if chain.mainnet_counterpart() == Chain::Zcash =>
        {
            match crate::derivation::import::watched_view_key(chain, address.as_deref(), view_key)?
            {
                crate::derivation::import::WatchedViewKey::Zcash(key) => Some(key),
                crate::derivation::import::WatchedViewKey::Monero(_) => None,
            }
        }
        _ => None,
    };
    // A Monero wallet's private view key is stored beside it, outside the
    // password: its subaddresses are derived from it, and a view-only
    // wallet scans with it alone. So is a watched Zcash account's viewing
    // key, which scans with it alone.
    let scan_key = match &commit.request.kind {
        _ if chain.mainnet_counterpart() != Chain::Monero => None,
        WalletImportKind::WatchViewKey { address, view_key } => Some(
            crate::derivation::monero::view_keys(
                chain,
                address.as_deref().unwrap_or_default(),
                view_key,
            )?
            .view,
        ),
        WalletImportKind::Phrase => {
            let derived = crate::derivation::dispatch::derive_for_chain(
                chain,
                commit.seed_phrase.as_deref().unwrap_or_default(),
                commit.derivation_path.as_deref().unwrap_or_default(),
                commit.derivation_overrides.passphrase.as_deref(),
                commit.derivation_overrides.hmac_key.as_deref(),
                None,
                crate::derivation::types::Wants::PRIVATE_KEY,
            )?;
            let private = derived.private_key_hex.unwrap_or_default();
            Some(crate::derivation::monero::ViewKeys::from_private(chain, &private)?.view)
        }
        WalletImportKind::PrivateKey => {
            let derived = crate::derivation::dispatch::derive_from_private_key(
                chain,
                commit.private_key.clone().unwrap_or_default(),
                false,
                false,
            )?;
            let private = derived.private_key_hex.unwrap_or_default();
            Some(crate::derivation::monero::ViewKeys::from_private(chain, &private)?.view)
        }
        _ => None,
    }
    .map(|view| Zeroizing::new(hex::encode(*view)))
    .or_else(|| {
        zcash_viewing_key
            .as_ref()
            .map(|key| Zeroizing::new(key.encoded.clone()))
    });
    // A Monero wallet, and a Zcash wallet's shielded pools, scan from its
    // restore height: the one typed or given for a created wallet, else a
    // Polyseed's birthday, else the chain's default (Monero's start,
    // Zcash's Sapling activation). A Zcash wallet without a phrase or a
    // viewing key has no shielded keys and scans nothing. No other chain
    // scans.
    let scans = crate::catalog::restore_heights::takes_restore_height(chain)
        && (chain.mainnet_counterpart() == Chain::Monero
            || commit.seed_phrase.is_some()
            || zcash_viewing_key.is_some());
    let restore_height = if scans {
        Some(match commit.restore_height {
            Some(height) => {
                crate::catalog::restore_heights::check_restore_height(chain, height)?;
                height
            }
            None if commit.created => crate::catalog::restore_heights::new_wallet_restore_height(
                chain,
            )
            .unwrap_or_else(|| crate::catalog::restore_heights::default_restore_height(chain)),
            None => commit
                .seed_phrase
                .as_deref()
                .and_then(crate::derivation::phrase::polyseed_birthday)
                .map_or(
                    crate::catalog::restore_heights::default_restore_height(chain),
                    |birthday| {
                        crate::catalog::restore_heights::height_at_or_before(chain, birthday)
                    },
                ),
        })
    } else if commit.restore_height.is_some() {
        return Err(SpectraBridgeError::invalid(
            "Only Monero wallets, and Zcash wallets restored from a phrase or watched by a viewing key, take a restore height.",
        ));
    } else {
        None
    };
    // A created wallet's height is core's estimate from the clock, which a
    // Zcash wallet's first sync holds below the tip; any other stands as it
    // was given.
    let estimated = restore_height.is_some() && commit.created && commit.restore_height.is_none();
    let mut wallets =
        crate::derivation::import::wallets_for_import(&commit, imported, restore_height);
    for wallet in &mut wallets {
        wallet.restore_height_estimated = estimated;
    }
    if let Some(key) = &zcash_viewing_key {
        for wallet in &mut wallets {
            wallet.xpub = Some(key.xpub.clone());
        }
    }
    // A named account signs with the key its secret derives, whatever other
    // keys the account holds; the import confirms it is a full-access one.
    if let Some((_, key_hex)) = &named_account_key {
        let key: [u8; 32] = hex::decode(key_hex)?
            .try_into()
            .map_err(|_| SpectraBridgeError::failure("Invalid NEAR public key"))?;
        let key = format!("ed25519:{}", bs58::encode(key).into_string());
        for wallet in &mut wallets {
            wallet.near_account_key = Some(key.clone());
        }
    }
    if let Some(seed) = commit
        .seed_phrase
        .as_deref()
        .filter(|_| commit.request.kind == WalletImportKind::Phrase)
        && chain.uses_account_utxo()
    {
        let path = commit
            .derivation_path
            .as_deref()
            .ok_or_else(|| SpectraBridgeError::invalid("UTXO wallet has no derivation path"))?;
        let xpub = super::address_discovery::UtxoDerivation::account_xpub(
            chain,
            seed,
            path,
            &commit.derivation_overrides,
        )?;
        for wallet in &mut wallets {
            wallet.xpub = Some(xpub.clone());
        }
    }
    // A Cardano phrase wallet holds its account's key: its balance, history
    // and spends cover every address of the account it has used.
    if let Some(seed) = commit
        .seed_phrase
        .as_deref()
        .filter(|_| commit.request.kind == WalletImportKind::Phrase)
        && chain.phrase_address_has_stake_key()
    {
        let path = crate::derivation::path::resolve_derivation_path(
            chain,
            commit.derivation_path.clone().unwrap_or_default(),
        )?;
        let key = crate::derivation::cardano::CardanoAccountKey::from_phrase(
            seed,
            commit
                .derivation_overrides
                .passphrase
                .as_deref()
                .unwrap_or_default(),
            &path,
        )?
        .encode()?;
        for wallet in &mut wallets {
            wallet.xpub = Some(key.clone());
        }
    }
    Ok(ImportPlan {
        commit,
        wallets,
        rejected_addresses,
        named_account_key,
        scan_key,
        key_account,
    })
}

/// The address a planned wallet shows: its own, or for a watched account the
/// first receive address of the key.
/// The first "Wallet N" that `used` does not hold.
fn free_wallet_name(
    used: &std::collections::HashSet<String>,
) -> Result<String, SpectraBridgeError> {
    (1u64..)
        .map(|index| format!("Wallet {index}"))
        .find(|name| !used.contains(name))
        .ok_or_else(|| SpectraBridgeError::failure("Wallet names exhausted"))
}

fn preview_address(
    wallet: &crate::store::state::WalletState,
) -> Result<String, SpectraBridgeError> {
    if let Some(address) = wallet.address.as_deref() {
        return Ok(address.to_string());
    }
    let xpub = wallet
        .xpub
        .as_deref()
        .ok_or_else(|| SpectraBridgeError::failure("a planned wallet has no address"))?;
    Ok(crate::derivation::account_key::first_receive_address(
        wallet.chain_id,
        xpub,
    )?)
}

/// A plan placed among the wallets already stored on its network.
struct Placed {
    plan: ImportPlan,
    /// The watch-only wallet a signing import gives its keys to, as it will
    /// be stored; `plan.wallets` is then that one wallet.
    upgrade: Option<crate::store::state::WalletState>,
}

/// Whether a transaction one key signs on `chain` is as valid on `other`, at
/// the same nonce: Filecoin's networks, whose message names none. A node
/// checks a secp256k1 signature over the message's CID alone (Lotus's
/// `AuthenticateMessage`), and neither its version, always 0, nor its
/// addresses' bytes tell the networks apart.
pub(super) fn signs_for_both(chain: Chain, other: Chain) -> bool {
    chain != other
        && chain.mainnet_counterpart() == Chain::Filecoin
        && other.mainnet_counterpart() == Chain::Filecoin
}

/// Refuse a key a stored wallet signs with on another network that would take
/// the same signed transaction (`signs_for_both`): spending test funds would
/// hand anyone who reads that network a payment to repeat with real ones. A
/// phrase derives another key on each network and meets this only along a
/// path chosen to give the same one; a watch-only wallet signs nothing.
fn refuse_key_of_another_network(
    chain: Chain,
    wallet: &crate::store::state::WalletState,
    stored: &[crate::store::state::WalletState],
) -> Result<(), SpectraBridgeError> {
    // The account a key holds, without the network's letter.
    let account = |wallet: &crate::store::state::WalletState| {
        crate::derivation::filecoin::decode_address(wallet.chain_id, wallet.address.as_deref()?)
            .ok()
            .map(|address| address.bytes().to_vec())
    };
    let holder = stored.iter().find(|held| {
        signs_for_both(chain, held.chain_id)
            && !held.is_watch_only()
            && account(held).is_some_and(|held| account(wallet) == Some(held))
    });
    match holder {
        None => Ok(()),
        Some(held) => Err(crate::derivation::error::DerivationError::refused(
            "The wallet “%@” already signs with this key on %@. A signed Filecoin payment names no network, so one made on either network could be repeated on the other. Use a different key here.",
            [held.name.as_str(), held.chain_id.chain_display_name()],
        )
        .into()),
    }
}

/// Where an import meets the stored wallets. A wallet holds its address,
/// and a watched account holds its key and the key's first receive address;
/// no two wallets on one network hold the same one.
///
/// - A signing import (a phrase or a key) whose address or account key a
///   watch-only wallet holds gives that wallet its keys: the wallet keeps its
///   id, name, settings and balances — so its history and labels, which hang
///   off the id — and is otherwise what the import would have stored.
/// - One a wallet already signs for is refused, naming that wallet, and so is
///   a key another network's wallet signs with where a signed transaction is
///   valid on both (`refuse_key_of_another_network`).
/// - A watched line already held, or typed twice, joins the refused lines;
///   a watch with no line left, and an account key watched again, is refused
///   naming the wallet that holds it.
fn place_import(
    mut plan: ImportPlan,
    stored: &[crate::store::state::WalletState],
) -> Result<Placed, SpectraBridgeError> {
    use crate::derivation::error::DerivationError;
    let chain = plan.commit.request.chain;
    // What each stored wallet on the network holds, worked out once.
    let held: Vec<_> = stored
        .iter()
        .filter(|wallet| wallet.chain_id == chain)
        .map(|wallet| {
            let mut addresses: Vec<String> = wallet.address.iter().cloned().collect();
            // A watched account's first address; a phrase wallet's stored
            // key is its own address's account, already listed.
            addresses.extend(
                wallet
                    .xpub
                    .as_deref()
                    .filter(|_| wallet.is_watch_only())
                    .and_then(|xpub| {
                        crate::derivation::account_key::first_receive_address(chain, xpub).ok()
                    }),
            );
            (wallet, addresses, wallet.xpub.clone())
        })
        .collect();
    // A phrase on a network that watches account keys holds the key of the
    // account it derives along, though only the account-UTXO networks store
    // it on the wallet; a watched account key meets it here either way.
    let phrase_account_key = (plan.commit.request.kind == WalletImportKind::Phrase
        && chain.accepts_account_xpub())
    .then(|| {
        super::address_discovery::UtxoDerivation::account_xpub(
            chain,
            plan.commit.seed_phrase.as_deref()?,
            plan.commit.derivation_path.as_deref()?,
            &plan.commit.derivation_overrides,
        )
        .ok()
    })
    .flatten();
    let holder = |wallet: &crate::store::state::WalletState| {
        let address = preview_address(wallet).ok();
        let key = wallet.xpub.as_deref().or(phrase_account_key.as_deref());
        held.iter()
            .find(|(_, addresses, stored_key)| {
                address.as_ref().is_some_and(|a| addresses.contains(a))
                    || key.zip(stored_key.as_deref()).is_some_and(|(key, stored)| {
                        crate::derivation::account_key::same_account(chain, key, stored)
                    })
            })
            .map(|(wallet, _, _)| *wallet)
    };
    let refused = |held_by: &crate::store::state::WalletState| -> SpectraBridgeError {
        DerivationError::refused("This is already in the wallet “%@”.", [&held_by.name]).into()
    };
    // An import bound to a watched wallet gives that wallet its keys or is
    // refused; it never becomes a wallet of its own.
    let bound = match plan.commit.upgrade_wallet_id.as_deref() {
        None => None,
        Some(id) => {
            let wallet = stored
                .iter()
                .find(|wallet| wallet.id == id)
                .ok_or_else(|| SpectraBridgeError::failure("Wallet removed"))?;
            if !wallet.is_watch_only() {
                return Err(DerivationError::refused(
                    "The wallet “%@” already has its keys.",
                    [&wallet.name],
                )
                .into());
            }
            Some(wallet)
        }
    };
    // A cosigner's phrase gives a watched multisig account that cosigner's
    // signature: the wallet keeps its policy and addresses, and signs
    // with the key at the cosigner's origin.
    if let Some(bound) = bound
        && let Some(descriptor) = bound.multisig_policy.as_deref()
    {
        let policy = crate::derivation::multisig::MultisigPolicy::parse(chain, descriptor)?;
        let seed = plan
            .commit
            .seed_phrase
            .as_deref()
            .filter(|_| plan.commit.request.kind == WalletImportKind::Phrase)
            .ok_or_else(|| {
                SpectraBridgeError::invalid("A multisig wallet takes a cosigner's phrase.")
            })?;
        if plan.commit.derivation_overrides.hmac_key.is_some() {
            return Err(SpectraBridgeError::invalid(
                "A multisig cosigner derives with BIP-32's own master key.",
            ));
        }
        let (cosigner, _) = policy.cosigner_of_phrase(
            chain,
            seed,
            plan.commit
                .derivation_overrides
                .passphrase
                .as_deref()
                .unwrap_or_default(),
        )?;
        let mut upgraded = bound.clone();
        upgraded.signing = plan.wallets[0].signing;
        upgraded.derivation_path = Some(format!("m/{}", policy.cosigners[cosigner].origin));
        upgraded.derivation_flags = plan.commit.derivation_overrides.flags();
        upgraded.xpub = None;
        plan.wallets = vec![upgraded.clone()];
        return Ok(Placed {
            plan,
            upgrade: Some(upgraded),
        });
    }
    match plan.commit.request.kind {
        WalletImportKind::Phrase | WalletImportKind::PrivateKey => {
            refuse_key_of_another_network(chain, &plan.wallets[0], stored)?;
            let holds_bound = |existing: Option<&crate::store::state::WalletState>| {
                bound.is_none_or(|bound| existing.is_some_and(|e| e.id == bound.id))
            };
            let existing = holder(&plan.wallets[0]);
            if !holds_bound(existing) {
                let bound = bound.map(|bound| bound.name.clone()).unwrap_or_default();
                return Err(DerivationError::refused(
                    "This secret does not hold the address the wallet “%@” watches.",
                    [&bound],
                )
                .into());
            }
            let Some(existing) = existing else {
                return Ok(Placed {
                    plan,
                    upgrade: None,
                });
            };
            if !existing.is_watch_only() {
                return Err(refused(existing));
            }
            let mut upgraded = plan.wallets[0].clone();
            upgraded.id = existing.id.clone();
            upgraded.name = existing.name.clone();
            upgraded.include_in_portfolio_total = existing.include_in_portfolio_total;
            upgraded.holdings = existing.holdings.clone();
            upgraded.hidden_holdings = existing.hidden_holdings.clone();
            plan.wallets = vec![upgraded.clone()];
            Ok(Placed {
                plan,
                upgrade: Some(upgraded),
            })
        }
        WalletImportKind::WatchAddresses { .. }
        | WalletImportKind::WatchAccountXpub { .. }
        | WalletImportKind::WatchViewKey { .. }
        | WalletImportKind::WatchMultisig { .. }
            if bound.is_some() =>
        {
            Err(SpectraBridgeError::invalid(
                "Only a phrase or a key gives a watched wallet its keys.",
            ))
        }
        WalletImportKind::WatchAddresses { .. } => {
            let mut kept: Vec<crate::store::state::WalletState> = Vec::new();
            let mut first_holder = None;
            for wallet in std::mem::take(&mut plan.wallets) {
                let address = wallet.address.as_deref().unwrap_or_default().to_string();
                let repeated = kept
                    .iter()
                    .any(|k| k.address.as_deref() == Some(address.as_str()));
                match holder(&wallet) {
                    Some(held_by) => {
                        first_holder.get_or_insert(held_by);
                        plan.rejected_addresses.push(address);
                    }
                    None if repeated => plan.rejected_addresses.push(address),
                    None => kept.push(wallet),
                }
            }
            if kept.is_empty() {
                return Err(match first_holder {
                    Some(held_by) => refused(held_by),
                    None => {
                        SpectraBridgeError::invalid("Enter at least one valid address to import.")
                    }
                });
            }
            // Numbered names follow the wallets that remain.
            let name = plan.commit.request.wallet_name.trim();
            let count = kept.len();
            for (index, wallet) in kept.iter_mut().enumerate() {
                wallet.name = if count > 1 && !name.is_empty() {
                    format!("{name} {}", index + 1)
                } else {
                    name.to_string()
                };
            }
            plan.wallets = kept;
            Ok(Placed {
                plan,
                upgrade: None,
            })
        }
        WalletImportKind::WatchAccountXpub { .. }
        | WalletImportKind::WatchViewKey { .. }
        | WalletImportKind::WatchMultisig { .. } => match holder(&plan.wallets[0]) {
            Some(held_by) => Err(refused(held_by)),
            None => Ok(Placed {
                plan,
                upgrade: None,
            }),
        },
    }
}

impl WalletService {
    /// Give a Hedera signing import its account: the one it named, once a
    /// verified mirror node shows that account holding one of the import's
    /// keys alone, or else the one account the network finds holding it. A
    /// payment to the wallet goes to that account, so where the network has
    /// two mirror nodes, two must say the same. A raw key is then sealed in
    /// the DER of the scheme the account holds.
    async fn resolve_key_account(&self, plan: &mut ImportPlan) -> Result<(), SpectraBridgeError> {
        use crate::api::hedera_mirror::{HederaAccountKey, HederaMirrorClient};
        use crate::derivation::error::DerivationError;
        let Some(claim) = plan.key_account.take() else {
            return Ok(());
        };
        let chain = plan.commit.request.chain;
        let publics: Vec<_> = claim.keys.iter().map(|key| key.public_key()).collect();
        let endpoints = self
            .endpoints_for(chain, &[EndpointCapability::Verification])
            .await?;
        type Held = Result<(crate::derivation::hedera::HederaAccountId, usize), DerivationError>;
        let same = |one: &Held, other: &Held| one == other;
        let (account, held) = crate::api::http::agreed(&endpoints, same, |endpoint| {
            let publics = &publics;
            let named = claim.named;
            async move {
                let client = HederaMirrorClient::new(std::sync::Arc::new(vec![endpoint]));
                if let Some(id) = named {
                    let account = client
                        .fetch_account(id)
                        .await?
                        .filter(|account| !account.deleted);
                    let Some(account) = account else {
                        return Ok(Err(DerivationError::refused(
                            "%@ has no account %@.",
                            [chain.chain_display_name().to_string(), id.to_string()],
                        )));
                    };
                    let held = match &account.key {
                        HederaAccountKey::Single(key) => publics.iter().position(|p| p == key),
                        HederaAccountKey::Other => None,
                    };
                    return Ok(held.map(|held| (id, held)).ok_or_else(|| {
                        DerivationError::refused(
                            "%@ is not held by this key alone.",
                            [id.to_string()],
                        )
                    }));
                }
                let mut found = Vec::new();
                for (index, public) in publics.iter().enumerate() {
                    for id in client.accounts_holding_key(public).await? {
                        found.push((id, index));
                    }
                }
                Ok(match found.as_slice() {
                    [one] => Ok(*one),
                    [] => Err(DerivationError::refused(
                        "No %@ account holds this key. A %@ account is created by a transaction: have an exchange or a funded wallet create one for this key first, or choose the derivation profile your wallet uses.",
                        [chain.chain_display_name(), chain.chain_display_name()],
                    )),
                    several => Err(DerivationError::refused(
                        "Several %@ accounts hold this key (%@): name the one to import.",
                        [
                            chain.chain_display_name().to_string(),
                            several
                                .iter()
                                .map(|(id, _)| id.to_string())
                                .collect::<Vec<_>>()
                                .join(", "),
                        ],
                    )),
                })
            }
        })
        .await??;
        for wallet in &mut plan.wallets {
            wallet.address = Some(account.to_string());
        }
        if plan.commit.request.kind == WalletImportKind::PrivateKey {
            plan.commit.private_key = Some(claim.keys[held].der_hex().to_string());
        }
        Ok(())
    }

    /// Confirm on the network that `account` lists `public_key_hex` among
    /// its full-access keys, the key a send from it will sign with.
    async fn confirm_named_account(
        &self,
        chain: Chain,
        account: &str,
        public_key_hex: &str,
    ) -> Result<(), SpectraBridgeError> {
        let client = crate::api::near_json_rpc::NearClient::new(
            self.endpoints_for(chain, &[EndpointCapability::Verification])
                .await?,
        );
        let key = hex::decode(public_key_hex)?;
        match client
            .fetch_full_access_key_nonce(account, &bs58::encode(key).into_string())
            .await
        {
            Ok(_) => Ok(()),
            Err(
                crate::api::error::ApiError::Rejected(_)
                | crate::api::error::ApiError::InvalidInput(_),
            ) => Err(crate::derivation::error::DerivationError::refused(
                "“%@” does not hold this key as a full-access key.",
                [account],
            )
            .into()),
            Err(error) => Err(error.into()),
        }
    }
}

impl WalletService {
    /// A wallet's phrase and what derives with it, opened for showing; the
    /// inner `Err` says why it is not.
    fn revealed_mnemonic(
        &self,
        wallet_id: &str,
        password: Option<String>,
    ) -> Result<Result<crate::secrets::wallet::Mnemonic, RevealRefusal>, SpectraBridgeError> {
        use crate::secrets::wallet::WalletSecretError as E;
        let password = password.map(Zeroizing::new);
        let password = password.as_deref().map(String::as_str);
        let store = self.secrets()?;
        match crate::secrets::wallet::load_mnemonic(&*store, wallet_id, password) {
            Ok(mnemonic) if !mnemonic.phrase.trim().is_empty() => Ok(Ok(mnemonic)),
            Ok(_) | Err(E::NotSealed) => Ok(Err(RevealRefusal::NotStored)),
            Err(E::PasswordRequired) => Ok(Err(RevealRefusal::PasswordRequired)),
            Err(E::IncorrectPassword) => Ok(Err(RevealRefusal::IncorrectPassword)),
            Err(E::PasswordNotRequired) => Ok(Err(RevealRefusal::PasswordNotRequired)),
            Err(error) => Err(error.into()),
        }
    }
}

/// Why a wallet's phrase, or its passphrase, was not revealed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum RevealRefusal {
    /// The wallet stores none: a watch-only wallet, one imported from a
    /// private key, or a phrase with no passphrase.
    NotStored,
    /// It is sealed and no password was given.
    PasswordRequired,
    IncorrectPassword,
    /// A password was given for a wallet that has none.
    PasswordNotRequired,
}

/// The answer to a seed-phrase reveal.
#[derive(PartialEq, Eq, uniffi::Enum)]
pub enum SeedPhraseReveal {
    Phrase {
        phrase: String,
        /// Whether a passphrase or custom HMAC key is sealed with the phrase.
        /// The phrase alone then restores another wallet, so a front end says
        /// so beside it and offers `reveal_passphrase`.
        has_passphrase: bool,
    },
    Refused {
        reason: RevealRefusal,
    },
}

/// Without the phrase.
impl std::fmt::Debug for SeedPhraseReveal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Phrase {
                phrase: _,
                has_passphrase,
            } => f
                .debug_struct("Phrase")
                .field("phrase", &Redacted)
                .field("has_passphrase", has_passphrase)
                .finish(),
            Self::Refused { reason } => f.debug_struct("Refused").field("reason", reason).finish(),
        }
    }
}

/// The answer to a passphrase reveal.
#[derive(PartialEq, Eq, uniffi::Enum)]
pub enum PassphraseReveal {
    /// Exactly as the wallet was imported with them, spaces included. At
    /// least one is present.
    Passphrase {
        passphrase: Option<String>,
        hmac_key: Option<String>,
    },
    Refused {
        reason: RevealRefusal,
    },
}

/// Which of them there are, not what they say.
impl std::fmt::Debug for PassphraseReveal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Passphrase {
                passphrase,
                hmac_key,
            } => f
                .debug_struct("Passphrase")
                .field("passphrase", &passphrase.as_ref().map(|_| Redacted))
                .field("hmac_key", &hmac_key.as_ref().map(|_| Redacted))
                .finish(),
            Self::Refused { reason } => f.debug_struct("Refused").field("reason", reason).finish(),
        }
    }
}
