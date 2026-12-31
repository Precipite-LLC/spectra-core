//! Using a wallet's keys: printing its phrase or one of its keys, and
//! signing a message to prove it holds its address.

use clap::Args;
use colored::Colorize as _;
use serde::Serialize;
use spectra_core::derivation::setup::WalletSecretFormat;
use spectra_core::service::{
    PassphraseReveal, RevealRefusal, SeedPhraseReveal, UnreadableStore, WalletKeyKind,
};
use spectra_core::store::state::WalletSigning;

use super::{render_scam_warning, render_secret_warning, render_words};
use crate::ctx::{Ctx, PasswordArgs, WalletArg};
use crate::error::{CliError, CliResult};
use crate::out::{self, Out, Report};

#[derive(Args)]
pub struct ExportArgs {
    #[command(flatten)]
    wallet: WalletArg,
    /// The key to print, in the encoding its network's wallets import:
    /// `private-key`, `spend-key` or `view-key` (Monero), `account-key` (an
    /// account's public key), or `viewing-key` (a Zcash account's unified
    /// full viewing key). `wallet actions` lists what a wallet has.
    #[arg(long, value_name = "KIND")]
    key: Option<String>,
    /// Print what the seed phrase needs beside it, its passphrase or custom
    /// HMAC key, instead of the phrase.
    #[arg(long, conflicts_with = "key")]
    passphrase: bool,
    /// Confirm printing the wallet's secret in plain text.
    #[arg(long)]
    yes: bool,
    #[command(flatten)]
    password: PasswordArgs,
}

#[derive(Args)]
pub struct SalvageArgs {
    /// Print this wallet's seed phrase or private key; without an id, list
    /// the wallets.
    #[arg(value_name = "WALLET_ID")]
    wallet_id: Option<String>,
    /// Print what this wallet's seed phrase needs beside it, its passphrase
    /// or custom HMAC key, instead of the phrase.
    #[arg(long, requires = "wallet_id")]
    passphrase: bool,
    /// Confirm printing the wallet's secret in plain text.
    #[arg(long)]
    yes: bool,
    #[command(flatten)]
    password: PasswordArgs,
}

#[derive(Args)]
pub struct SignMessageArgs {
    #[command(flatten)]
    wallet: WalletArg,
    /// The message, as text.
    #[arg(long)]
    message: String,
    #[command(flatten)]
    password: PasswordArgs,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PhraseReport {
    seed_phrase: String,
    /// Whether the phrase alone restores another wallet.
    has_passphrase: bool,
}

impl Report for PhraseReport {
    fn render(&self) {
        render_scam_warning("seed phrase");
        render_words(&self.seed_phrase);
        if self.has_passphrase {
            println!();
            println!(
                "  {} This wallet also has a passphrase or a custom HMAC key: the phrase alone \
                 restores a different wallet. Print it with --passphrase.",
                out::accent("!").bold()
            );
        }
        render_secret_warning();
    }
}

/// What a phrase needs beside it, exactly as the wallet was imported with it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PassphraseReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    passphrase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hmac_key: Option<String>,
}

impl Report for PassphraseReport {
    fn render(&self) {
        render_scam_warning("passphrase");
        for (label, value) in [
            ("passphrase", &self.passphrase),
            ("hmac key", &self.hmac_key),
        ] {
            let Some(value) = value else { continue };
            out::wide_field(10, label, &value.bold().to_string());
            if value.trim() != value {
                println!("  it starts or ends with a space, which is part of it");
            }
        }
        render_secret_warning();
    }
}

/// One of a wallet's keys, under the field that names its kind.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KeyReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    private_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    spend_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    view_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    viewing_key: Option<String>,
    format: WalletSecretFormat,
    #[serde(skip)]
    kind: WalletKeyKind,
    #[serde(skip)]
    value: String,
}

/// What a key is called, and whether it spends the wallet's funds.
const fn key_name(kind: WalletKeyKind) -> (&'static str, bool) {
    match kind {
        WalletKeyKind::PrivateKey => ("private key", true),
        WalletKeyKind::MoneroSpendKey => ("spend key", true),
        WalletKeyKind::MoneroViewKey => ("view key", false),
        WalletKeyKind::AccountPublicKey => ("account key", false),
        WalletKeyKind::ZcashViewingKey => ("viewing key", false),
    }
}

/// Refuse to print `what` until it is confirmed. Of a secret that spends, the
/// refusal says who never asks for it, before anything is on screen.
fn confirm_printing(yes: bool, (what, spends): (&str, bool)) -> CliResult<()> {
    if yes {
        return Ok(());
    }
    let never_asked = if spends {
        ", which no one from Spectra will ever ask for"
    } else {
        ""
    };
    Err(CliError::unconfirmed(format!(
        "prints your {what} in plain text{never_asked}"
    )))
}

impl Report for KeyReport {
    fn render(&self) {
        match key_name(self.kind) {
            (name, true) => render_scam_warning(name),
            (_, false) => println!(),
        }
        println!("  {}", self.value.bold());
        render_secret_warning();
    }
}

pub fn export(ctx: &Ctx, out: Out, args: ExportArgs) -> CliResult<()> {
    use WalletKeyKind as Kind;
    let wallet = args.wallet.find(ctx)?;
    // A wallet imported from a raw key has no phrase: its export is its key,
    // written as its network's wallets read it (a Monero wallet's spend key).
    let key = match args.key.as_deref() {
        Some("private-key") => Some(Kind::PrivateKey),
        Some("spend-key") => Some(Kind::MoneroSpendKey),
        Some("view-key") => Some(Kind::MoneroViewKey),
        Some("viewing-key") => Some(Kind::ZcashViewingKey),
        Some("account-key") => Some(Kind::AccountPublicKey),
        Some(other) => return Err(CliError::usage(format!("unknown key kind {other:?}"))),
        None if args.passphrase => None,
        None if matches!(wallet.signing, WalletSigning::PrivateKey { .. }) => ctx
            .rt
            .block_on(ctx.service()?.wallet_key_exports(wallet.id.clone()))?
            .first()
            .copied(),
        None if wallet.is_watch_only() => {
            return Err(CliError::rejected(
                "a watch-only wallet has no signing material to export",
            ));
        }
        None => None,
    };
    let what = match key {
        None if args.passphrase => ("passphrase", true),
        None => ("seed phrase", true),
        Some(kind) => key_name(kind),
    };
    confirm_printing(args.yes, what)?;

    let password = args.password.for_wallet(&wallet)?;
    let service = ctx.service()?;
    service.set_secret_store(ctx.secrets.clone());

    if let Some(kind) = key {
        let export = ctx
            .rt
            .block_on(service.export_wallet_key(wallet.id, kind, password))?;
        return report_key(out, kind, export.format.format, export.value);
    }
    if args.passphrase {
        return report_passphrase(out, service.reveal_passphrase(wallet.id, password)?);
    }
    report_phrase(out, service.reveal_seed_phrase(wallet.id, password)?)
}

fn report_key(
    out: Out,
    kind: WalletKeyKind,
    format: WalletSecretFormat,
    value: String,
) -> CliResult<()> {
    use WalletKeyKind as Kind;
    let named = |wanted: Kind| (kind == wanted).then(|| value.clone());
    out.report(&KeyReport {
        private_key: named(Kind::PrivateKey),
        spend_key: named(Kind::MoneroSpendKey),
        view_key: named(Kind::MoneroViewKey),
        account_key: named(Kind::AccountPublicKey),
        viewing_key: named(Kind::ZcashViewingKey),
        format,
        kind,
        value,
    })
}

fn report_phrase(out: Out, reveal: SeedPhraseReveal) -> CliResult<()> {
    match reveal {
        SeedPhraseReveal::Phrase {
            phrase: seed_phrase,
            has_passphrase,
        } => out.report(&PhraseReport {
            seed_phrase,
            has_passphrase,
        }),
        SeedPhraseReveal::Refused { reason } => Err(refused(reason, "seed phrase")),
    }
}

fn report_passphrase(out: Out, reveal: PassphraseReveal) -> CliResult<()> {
    match reveal {
        PassphraseReveal::Passphrase {
            passphrase,
            hmac_key,
        } => out.report(&PassphraseReport {
            passphrase,
            hmac_key,
        }),
        PassphraseReveal::Refused { reason } => Err(refused(reason, "passphrase")),
    }
}

/// Core answers why `what` is not revealed; the words are the CLI's.
fn refused(reason: RevealRefusal, what: &str) -> CliError {
    match reason {
        RevealRefusal::NotStored => CliError::rejected(format!("this wallet stores no {what}")),
        RevealRefusal::PasswordRequired => CliError::usage("this wallet needs its password"),
        RevealRefusal::IncorrectPassword => CliError::rejected("incorrect password"),
        RevealRefusal::PasswordNotRequired => CliError::rejected("this wallet has no password"),
    }
}

/// The wallets a store that does not open still names.
#[derive(Serialize)]
struct SalvageReport {
    #[serde(flatten)]
    store: UnreadableStore,
}

impl Report for SalvageReport {
    fn render(&self) {
        println!();
        for wallet in &self.store.wallets {
            println!(
                "  {}  {}",
                wallet.name.as_deref().unwrap_or("(name lost)").bold(),
                wallet
                    .chain_id
                    .map_or_else(|| out::hint("(network lost)"), out::chain),
            );
            let secret = match wallet.signing {
                WalletSigning::SeedPhrase { .. } => "seed phrase",
                WalletSigning::PrivateKey { .. } => "private key",
                WalletSigning::WatchOnly => "none stored",
            };
            let password = if wallet.signing.requires_password() {
                ", under its password"
            } else {
                ""
            };
            let passphrase = if wallet.has_passphrase {
                "; its passphrase is needed too (--passphrase)"
            } else {
                ""
            };
            out::wide_field(7, "id", &wallet.id);
            if let Some(address) = &wallet.address {
                out::wide_field(7, "address", &out::info(address).to_string());
            }
            let phrase = matches!(wallet.signing, WalletSigning::SeedPhrase { .. });
            match &wallet.derivation_path {
                Some(path) => out::wide_field(7, "path", &out::hint(path).to_string()),
                None if phrase && wallet.chain_id.is_none() => out::wide_field(
                    7,
                    "path",
                    "(lost) the phrase restores this wallet only on the path it had",
                ),
                None => {}
            }
            out::wide_field(7, "secret", &format!("{secret}{password}{passphrase}"));
        }
        println!("  {}", out::count(self.store.wallets.len(), "wallet"));
        if !self.store.complete {
            println!(
                "  {} the stored data may hold wallets that are not listed here",
                out::fail_mark()
            );
        }
    }
}

/// List the wallets of a store `open_state` cannot read, or print one's
/// secret, from the files as they are: nothing opens or changes the store.
pub fn salvage(ctx: &Ctx, out: Out, args: SalvageArgs) -> CliResult<()> {
    let service = ctx.unopened_service()?;
    let store = ctx.rt.block_on(service.unreadable_store(ctx.db_path()))?;
    let Some(id) = args.wallet_id else {
        return out.report(&SalvageReport { store });
    };
    let signing = store
        .wallets
        .iter()
        .find(|wallet| wallet.id == id)
        .ok_or_else(|| CliError::rejected(format!("the stored data names no wallet {id:?}")))?
        .signing;
    let what = match signing {
        _ if args.passphrase => "passphrase",
        WalletSigning::SeedPhrase { .. } => "seed phrase",
        WalletSigning::PrivateKey { .. } => "private key",
        WalletSigning::WatchOnly => {
            return Err(CliError::rejected("nothing is stored to sign with it"));
        }
    };
    confirm_printing(args.yes, (what, true))?;
    let password = signing
        .requires_password()
        .then(|| args.password.resolve())
        .transpose()?;
    if args.passphrase {
        return report_passphrase(out, service.reveal_passphrase(id, password)?);
    }
    if matches!(signing, WalletSigning::SeedPhrase { .. }) {
        return report_phrase(out, service.reveal_seed_phrase(id, password)?);
    }
    let export =
        ctx.rt
            .block_on(service.export_unreadable_wallet_key(ctx.db_path(), id, password))?;
    report_key(out, export.kind, export.format.format, export.value)
}

#[derive(Serialize)]
struct SignedReport {
    address: String,
    scheme: spectra_core::send::message::MessageScheme,
    message: String,
    signature: String,
}

impl Report for SignedReport {
    fn render(&self) {
        println!();
        out::wide_field(9, "address", &out::info(&self.address).to_string());
        out::wide_field(9, "scheme", &out::serde_name(&self.scheme));
        out::wide_field(9, "signature", &self.signature.bold().to_string());
    }
}

pub fn sign_message(ctx: &Ctx, out: Out, args: SignMessageArgs) -> CliResult<()> {
    let wallet = args.wallet.find(ctx)?;
    let password = args.password.for_wallet(&wallet)?;
    let service = ctx.service()?;
    service.set_secret_store(ctx.secrets.clone());
    let signed = ctx
        .rt
        .block_on(service.sign_wallet_message(wallet.id, args.message, password))?;
    out.report(&SignedReport {
        address: signed.address,
        scheme: signed.scheme,
        message: signed.message,
        signature: signed.signature,
    })
}
