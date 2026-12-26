//! A multisig account: its signers, and its spends — create one, read one
//! a signer or another coordinator wrote (joining its signatures to an
//! open session of the same transaction), sign it as one of the signers,
//! finalize and submit it, build the transaction in which a Safe's owner
//! executes it, the one that deploys a new Safe, or the one that cancels a
//! Substrate multisig's. Core reviews every session against the account's
//! policy; this only forwards.

use clap::{Args, Subcommand};
use serde::Serialize;
use spectra_core::send::stages::ReviewWarning;
use spectra_core::service::{
    MultisigAccount, MultisigPolicyChange, MultisigSession, MultisigSigner, MultisigSignerChange,
    MultisigSignerWeight, MultisigSpend,
};

use crate::ctx::{Ctx, PasswordArgs, WalletArg};
use crate::error::{CliError, CliResult};
use crate::out::{self, Done, Out, Report};

#[derive(Subcommand)]
pub enum MultisigCommand {
    /// The account's signers, their weights and thresholds.
    Account(WalletArg),
    /// Spend from a multisig account: a session for its signers to sign.
    Create(CreateArgs),
    /// Change who signs for the account: the whole set it is to have, as a
    /// session its present signers sign.
    ChangeSigners(ChangeSignersArgs),
    /// Read a session a signer or coordinator wrote; one of a transaction
    /// an open session holds joins it.
    Import(ImportArgs),
    /// Sign a session as one of the account's signers.
    Sign(SignArgs),
    /// A session as core reviews it, with its data to hand on.
    Show { id: String },
    /// An account's sessions.
    List(WalletArg),
    /// The finished transaction, once enough signers signed.
    Finalize { id: String },
    /// Submit a session's transaction to its network.
    Submit {
        id: String,
        #[arg(long)]
        yes: bool,
    },
    /// Build the transaction in which one of a Safe's owners executes a
    /// session, paying its gas: review it, then `send sign` and
    /// `send broadcast-signed`.
    Execute(ExecuteArgs),
    /// Build the transaction that deploys a new Safe on the deployer's
    /// network, whose address it names: review it, then `send sign` and
    /// `send broadcast-signed`, which adds the new Safe as a watched wallet.
    DeploySafe(DeploySafeArgs),
    /// Build the transaction that cancels a Substrate multisig's transfer
    /// while its approvals are pending, from the wallet of the signatory
    /// whose approval came first, whose deposit it returns: review it, then
    /// `send sign` and `send broadcast-signed`.
    Cancel { id: String },
    /// Forget a session.
    Discard {
        id: String,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Args)]
pub struct CreateArgs {
    /// Multisig wallet id, name or address.
    wallet: String,
    #[arg(long)]
    to: String,
    /// Amount in the coin or token paid.
    #[arg(long)]
    amount: String,
    /// The token to pay, by its contract or id, one the wallet tracks
    /// (default: the network's coin).
    #[arg(long)]
    asset: Option<String>,
    /// A UTXO network's fee rate per virtual byte (default: the network's).
    #[arg(long)]
    fee_rate: Option<String>,
    /// How long signatures may be gathered, in seconds, where the network
    /// bounds it (default: the scheme's).
    #[arg(long)]
    expires_in: Option<u64>,
    #[command(flatten)]
    memo: super::send::MemoArgs,
}

#[derive(Args)]
pub struct ChangeSignersArgs {
    /// Multisig wallet id, name or address.
    wallet: String,
    /// The permission to change, as `multisig account` names it, where the
    /// account has several.
    #[arg(long)]
    permission: Option<String>,
    /// A signer the account is to have, and its weight (default: 1). Give
    /// one for each; none, with a threshold of 0, removes the set where the
    /// network lets an account have none.
    #[arg(long = "signer", value_name = "ADDRESS[:WEIGHT]")]
    signers: Vec<String>,
    /// The weight a payment is to need.
    #[arg(long)]
    threshold: u64,
    /// The weight a later change of signers is to need, where the network
    /// keeps one apart (default: the threshold).
    #[arg(long)]
    high_threshold: Option<u64>,
    /// As for `create`.
    #[arg(long)]
    expires_in: Option<u64>,
}

/// A `--signer`: an address, and the weight after its last colon where that
/// is a short number, which the hash of a raw TON address never is.
fn signer_weight(text: &str) -> MultisigSignerWeight {
    let (signer, weight) = text
        .rsplit_once(':')
        .filter(|(_, weight)| weight.len() <= 10)
        .and_then(|(signer, weight)| Some((signer, weight.parse().ok()?)))
        .unwrap_or((text, 1));
    MultisigSignerWeight {
        signer: signer.to_string(),
        weight,
    }
}

#[derive(Args)]
pub struct ImportArgs {
    /// Multisig wallet id, name or address.
    wallet: String,
    /// The session's data: a PSBT (base64), or the network's own form.
    #[arg(long, required_unless_present = "file", conflicts_with = "file")]
    data: Option<String>,
    /// A file holding the session's data.
    #[arg(long)]
    file: Option<String>,
}

#[derive(Args)]
pub struct SignArgs {
    id: String,
    /// The review digest `multisig show` printed: what is signed for.
    #[arg(long)]
    review_digest: String,
    /// The wallet that signs, one of the account's signers; a UTXO
    /// account signs as the cosigner whose phrase was added to it.
    #[arg(long)]
    signer: Option<String>,
    #[command(flatten)]
    password: PasswordArgs,
}

#[derive(Args)]
pub struct ExecuteArgs {
    id: String,
    /// The owner's wallet that executes the session and pays its gas.
    #[arg(long)]
    executor: String,
}

#[derive(Args)]
pub struct DeploySafeArgs {
    /// The wallet that deploys the Safe and pays its gas, an owner or not.
    #[arg(long)]
    deployer: String,
    /// An owner's address. Give one for each: their order is part of what
    /// the Safe's address follows from.
    #[arg(long = "owner", value_name = "ADDRESS", required = true)]
    owners: Vec<String>,
    /// How many owners sign each of the Safe's transactions.
    #[arg(long)]
    threshold: u64,
}

fn signer_line(signer: &MultisigSigner) -> String {
    format!(
        "{}  weight {}{}{}",
        signer.signer,
        signer.weight,
        if signer.signed { "  signed" } else { "" },
        signer
            .wallet_id
            .as_ref()
            .map_or(String::new(), |id| format!("  (wallet {id})"))
    )
}

/// An amount in its coin or token, or the raw count where the token's
/// decimals are not known, with the token's own id beside it.
fn amount_text(
    value: &str,
    amount: Option<&str>,
    symbol: Option<&str>,
    asset: Option<&str>,
) -> String {
    let mut text = match (amount, symbol) {
        (Some(amount), Some(symbol)) => format!("{amount} {symbol}"),
        _ => value.to_string(),
    };
    if let Some(asset) = asset {
        text.push_str(&format!("  [{asset}]"));
    }
    text
}

/// A multisig account's permissions: who signs, with what weight, toward
/// which threshold.
#[derive(Serialize)]
struct AccountReport {
    account: MultisigAccount,
}

impl Report for AccountReport {
    fn render(&self) {
        let account = &self.account;
        println!();
        println!("  {}", account.address);
        for permission in &account.permissions {
            println!(
                "  {}  threshold {}{}",
                permission.name,
                permission.threshold,
                if permission.covers.is_empty() {
                    String::new()
                } else {
                    format!("  covers {}", permission.covers.join(", "))
                }
            );
            for signer in &permission.signers {
                println!("    {}", signer_line(signer));
            }
        }
        for warning in &account.warnings {
            println!("  {} {warning}", out::accent("!"));
        }
    }
}

/// What a session makes of the account's signers: each permission it writes,
/// and every signer's weight before and after.
fn render_change(change: &MultisigPolicyChange) {
    let count = |count: Option<u64>| count.map_or("none".to_string(), |count| count.to_string());
    for permission in &change.permissions {
        println!(
            "  changes  {}  threshold {} -> {}",
            permission.name,
            count(permission.threshold_before),
            count(permission.threshold)
        );
        for signer in &permission.signers {
            println!(
                "    {}  {}  weight {} -> {}{}",
                match (signer.weight_before, signer.weight) {
                    (0, _) => "+",
                    (_, 0) => "-",
                    (before, after) if before != after => "~",
                    _ => " ",
                },
                signer.signer,
                signer.weight_before,
                signer.weight,
                signer
                    .wallet_id
                    .as_ref()
                    .map_or(String::new(), |id| format!("  (wallet {id})"))
            );
        }
    }
    for warning in &change.warnings {
        println!("  {} {warning}", out::accent("!"));
    }
}

/// A session as core reviews it against the account's policy, or why it
/// cannot be reviewed.
#[derive(Serialize)]
struct SessionReport {
    session: MultisigSession,
}

impl Report for SessionReport {
    fn render(&self) {
        let session = &self.session;
        println!();
        if let Some(problem) = &session.problem {
            println!("  {}", session.id);
            println!("  {} {problem}", out::accent("!"));
            return;
        }
        println!("  {}  {}", session.id, session.transaction_id);
        for input in &session.inputs {
            println!(
                "  in   {}  {}  {}/{} signed",
                input.address,
                amount_text(
                    &input.value,
                    input.amount.as_deref(),
                    input.symbol.as_deref(),
                    input.asset.as_deref()
                ),
                input.signatures,
                session.threshold
            );
        }
        for output in &session.outputs {
            println!(
                "  out  {}  {}{}{}",
                output.address,
                amount_text(
                    &output.value,
                    output.amount.as_deref(),
                    output.symbol.as_deref(),
                    output.asset.as_deref()
                ),
                match (output.is_change, output.is_allowance, output.unlimited) {
                    (true, ..) => "  (change)",
                    (_, true, true) => "  (unlimited allowance)",
                    (_, true, false) => "  (allowance)",
                    _ => "",
                },
                output
                    .data
                    .as_ref()
                    .map_or(String::new(), |data| format!("  data {data}"))
            );
            if let Some(expires_at) = output.expires_at {
                println!("       allowed until  {expires_at}");
            }
            for warning in &output.warnings {
                println!("       {} {warning}", out::accent("!"));
            }
        }
        if let Some(change) = &session.change {
            render_change(change);
        }
        println!("  fee  {}", session.fee);
        if let Some(attached) = &session.attached {
            println!(
                "  signing attaches  {attached} from the signer's own wallet, its network fee on top"
            );
        }
        for warning in &session.warnings {
            let text = match warning {
                ReviewWarning::Replayable { networks } => super::send::replayable_text(networks),
                ReviewWarning::HighFee {
                    amount,
                    symbol,
                    fee_value,
                    amount_value,
                    currency,
                    ..
                } => {
                    super::send::high_fee_text(amount, symbol, *fee_value, *amount_value, *currency)
                }
                _ => continue,
            };
            println!("  {} {text}", out::accent("!"));
        }
        if let Some(sequence) = &session.sequence {
            println!("  sequence  {sequence}");
        }
        if let Some(expires_at) = session.expires_at {
            println!("  expires at  {expires_at}");
        }
        if let Some(height) = session.expires_at_height {
            println!("  expires after  {height}");
        }
        if let Some(wallet) = &session.canceller_wallet_id {
            println!("  can be cancelled by  wallet {wallet}");
        }
        println!(
            "  signed  {}/{}{}",
            session.signed_weight,
            session.threshold,
            if session.complete { "  complete" } else { "" }
        );
        for signer in &session.signers {
            println!("    {}", signer_line(signer));
        }
        if let Some(txid) = &session.submitted_txid {
            println!("  submitted  {txid}");
        }
        if let Some(notice) = &session.notice {
            println!("  {} {notice}", out::accent("!"));
        }
        println!("  review digest  {}", session.review_digest);
        println!("  {}", session.data);
    }
}

#[derive(Serialize)]
struct SessionsReport {
    sessions: Vec<MultisigSession>,
}

impl Report for SessionsReport {
    fn render(&self) {
        println!();
        if self.sessions.is_empty() {
            println!("  {}", out::hint("no sessions"));
        }
        for session in &self.sessions {
            if let Some(problem) = &session.problem {
                println!("  {}  {} {problem}", session.id, out::accent("!"));
                continue;
            }
            println!(
                "  {}  {}  {}/{} signed{}",
                session.id,
                session.transaction_id,
                session.signed_weight,
                session.threshold,
                session
                    .submitted_txid
                    .as_ref()
                    .map_or(String::new(), |_| "  submitted".into())
            );
            if let Some(notice) = &session.notice {
                println!("    {} {notice}", out::accent("!"));
            }
        }
    }
}

/// The finished transaction, in its network's raw form.
#[derive(Serialize)]
struct RawReport {
    raw: String,
}

impl Report for RawReport {
    fn render(&self) {
        println!("{}", self.raw);
    }
}

pub fn run(ctx: &Ctx, out: Out, command: MultisigCommand) -> CliResult<()> {
    let service = ctx.service()?;
    let session = match command {
        MultisigCommand::Account(args) => {
            let wallet = args.find(ctx)?;
            let account = ctx.rt.block_on(service.multisig_account(wallet.id))?;
            return out.report(&AccountReport { account });
        }
        MultisigCommand::Create(args) => {
            let wallet = ctx.find_wallet(&args.wallet)?;
            ctx.rt.block_on(service.create_multisig(
                wallet.id,
                MultisigSpend {
                    asset: args.asset,
                    to_address: args.to,
                    amount: args.amount,
                    fee_rate: args.fee_rate,
                    expires_in_secs: args.expires_in,
                    memo: args.memo.memo(),
                },
            ))?
        }
        MultisigCommand::ChangeSigners(args) => {
            let wallet = ctx.find_wallet(&args.wallet)?;
            let change = MultisigSignerChange {
                permission: args.permission,
                signers: args
                    .signers
                    .iter()
                    .map(|text| signer_weight(text))
                    .collect(),
                threshold: args.threshold,
                high_threshold: args.high_threshold,
                expires_in_secs: args.expires_in,
            };
            ctx.rt
                .block_on(service.create_multisig_signer_change(wallet.id, change))?
        }
        MultisigCommand::Import(args) => {
            let wallet = ctx.find_wallet(&args.wallet)?;
            let data = match (args.data, args.file) {
                (Some(data), _) => data,
                (None, Some(file)) => std::fs::read_to_string(&file)
                    .map_err(|e| CliError::usage(format!("{file}: {e}")))?,
                (None, None) => return Err(CliError::usage("give --data or --file")),
            };
            ctx.rt.block_on(service.import_multisig(wallet.id, data))?
        }
        MultisigCommand::Sign(args) => {
            let stored = ctx.rt.block_on(service.multisig_session(args.id.clone()))?;
            let signer = match &args.signer {
                Some(signer) => Some(ctx.find_wallet(signer)?),
                None => None,
            };
            let password = match &signer {
                Some(signer) => args.password.for_wallet(signer)?,
                None => args
                    .password
                    .for_wallet(&ctx.find_wallet(&stored.wallet_id)?)?,
            };
            let signer = signer.map(|signer| signer.id);
            ctx.rt
                .block_on(service.sign_multisig(args.id, args.review_digest, signer, password))?
        }
        MultisigCommand::Show { id } => ctx.rt.block_on(service.multisig_session(id))?,
        MultisigCommand::List(args) => {
            let wallet = args.find(ctx)?;
            let sessions = ctx.rt.block_on(service.multisig_sessions(wallet.id))?;
            return out.report(&SessionsReport { sessions });
        }
        MultisigCommand::Finalize { id } => {
            let raw = ctx.rt.block_on(service.finalize_multisig(id))?;
            return out.report(&RawReport { raw });
        }
        MultisigCommand::Submit { id, yes } => {
            if !yes {
                return Err(CliError::unconfirmed("submits the spend to the network"));
            }
            ctx.rt.block_on(service.submit_multisig(id))?
        }
        MultisigCommand::Execute(args) => {
            let executor = ctx.find_wallet(&args.executor)?;
            let artifact = ctx
                .rt
                .block_on(service.build_safe_execution(args.id, executor.id))?;
            return out.report(&super::send::ArtifactReport { artifact });
        }
        MultisigCommand::DeploySafe(args) => {
            let deployer = ctx.find_wallet(&args.deployer)?;
            let artifact = ctx.rt.block_on(service.build_safe_deployment(
                deployer.id,
                args.owners,
                args.threshold,
            ))?;
            return out.report(&super::send::ArtifactReport { artifact });
        }
        MultisigCommand::Cancel { id } => {
            let artifact = ctx.rt.block_on(service.build_multisig_cancellation(id))?;
            return out.report(&super::send::ArtifactReport { artifact });
        }
        MultisigCommand::Discard { id, yes } => {
            if !yes {
                return Err(CliError::unconfirmed(
                    "discards the session and its signatures",
                ));
            }
            ctx.rt.block_on(service.discard_multisig(id.clone()))?;
            return out.report(&Done::new(format!("discarded {id}")));
        }
    };
    out.report(&SessionReport { session })
}
