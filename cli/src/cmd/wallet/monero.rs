//! Monero's proofs, made from a wallet and checked against the network's
//! daemon as monero-wallet-cli makes and checks them, the key images a
//! view-only wallet imports, and the files it passes to the wallet that signs
//! its sends.

use clap::Args;
use serde::Serialize;
use spectra_core::service::{
    MoneroKeyImageImport, MoneroOfflineReview, MoneroOfflineSignature, MoneroPaymentCheck,
    MoneroReserve, MoneroReserveCheck,
};

use crate::cmd::resolve_chain;
use crate::ctx::{Ctx, PasswordArgs, WalletArg};
use crate::error::{CliError, CliResult};
use crate::out::{self, Out, Report};

#[derive(Args)]
pub struct ProveTransactionArgs {
    #[command(flatten)]
    wallet: WalletArg,
    /// The transaction's id.
    #[arg(long)]
    txid: String,
    /// The address it paid: one of the wallet's own for an `InProof`,
    /// anyone else's for an `OutProof` of a send this device signed.
    #[arg(long)]
    address: String,
    /// A message the proof signs, which the check must be given too.
    #[arg(long, default_value = "")]
    message: String,
}

#[derive(Args)]
pub struct ProveSpendArgs {
    #[command(flatten)]
    wallet: WalletArg,
    /// The transaction's id.
    #[arg(long)]
    txid: String,
    /// A message the proof signs, which the check must be given too.
    #[arg(long, default_value = "")]
    message: String,
    #[command(flatten)]
    password: PasswordArgs,
}

#[derive(Args)]
pub struct ProveReserveArgs {
    #[command(flatten)]
    wallet: WalletArg,
    /// Prove only that this account holds `--amount`, with the fewest of
    /// its largest outputs; without it, prove every unspent output.
    #[arg(long, requires = "amount")]
    account: Option<u32>,
    /// The least the account holds, in XMR.
    #[arg(long, requires = "account")]
    amount: Option<String>,
    /// A message the proof signs, which the check must be given too.
    #[arg(long, default_value = "")]
    message: String,
    #[command(flatten)]
    password: PasswordArgs,
}

#[derive(Args)]
pub struct CheckTransactionArgs {
    /// The Monero network.
    #[arg(long)]
    chain: String,
    #[arg(long)]
    txid: String,
    #[arg(long)]
    address: String,
    #[arg(long, default_value = "")]
    message: String,
    /// The proof: `OutProofV2…` or `InProofV2…`.
    #[arg(long)]
    signature: String,
}

#[derive(Args)]
pub struct CheckSpendArgs {
    /// The Monero network.
    #[arg(long)]
    chain: String,
    #[arg(long)]
    txid: String,
    #[arg(long, default_value = "")]
    message: String,
    /// The proof: `SpendProofV1…`.
    #[arg(long)]
    signature: String,
}

#[derive(Args)]
pub struct CheckReserveArgs {
    /// The Monero network.
    #[arg(long)]
    chain: String,
    /// The address the proof is for.
    #[arg(long)]
    address: String,
    #[arg(long, default_value = "")]
    message: String,
    /// The proof: `ReserveProofV2…`.
    #[arg(long)]
    signature: String,
}

#[derive(Args)]
pub struct ImportKeyImagesArgs {
    #[command(flatten)]
    wallet: WalletArg,
    /// The file monero-wallet-cli's `export_key_images` wrote.
    #[arg(long, value_name = "PATH")]
    file: String,
}

#[derive(Serialize)]
struct SignatureReport {
    signature: String,
}

impl Report for SignatureReport {
    fn render(&self) {
        println!("{}", self.signature);
    }
}

#[derive(Serialize)]
struct PaymentCheckReport {
    #[serde(skip)]
    symbol: &'static str,
    check: MoneroPaymentCheck,
}

impl Report for PaymentCheckReport {
    fn render(&self) {
        let check = &self.check;
        out::field("good", if check.good { "yes" } else { "no" });
        if check.good {
            out::field("received", &format!("{} {}", check.received, self.symbol));
            out::field(
                "state",
                &if check.in_pool {
                    "in the pool".to_string()
                } else {
                    format!("{} confirmations", check.confirmations)
                },
            );
        }
    }

    fn failure(&self) -> Option<String> {
        (!self.check.good).then(|| "the proof does not hold".into())
    }
}

#[derive(Serialize)]
struct SpendCheckReport {
    good: bool,
}

impl Report for SpendCheckReport {
    fn render(&self) {
        out::field("good", if self.good { "yes" } else { "no" });
    }

    fn failure(&self) -> Option<String> {
        (!self.good).then(|| "the proof does not hold".into())
    }
}

#[derive(Serialize)]
struct ReserveCheckReport {
    #[serde(skip)]
    symbol: &'static str,
    check: MoneroReserveCheck,
}

impl Report for ReserveCheckReport {
    fn render(&self) {
        let check = &self.check;
        out::field("good", if check.good { "yes" } else { "no" });
        if check.good {
            out::field("total", &format!("{} {}", check.total, self.symbol));
            out::field("spent", &format!("{} {}", check.spent, self.symbol));
        }
    }

    fn failure(&self) -> Option<String> {
        (!self.check.good).then(|| "the proof does not hold".into())
    }
}

#[derive(Serialize)]
struct KeyImageReport {
    import: MoneroKeyImageImport,
}

impl Report for KeyImageReport {
    fn render(&self) {
        out::field(
            "matched",
            &format!("{} of {}", self.import.matched, self.import.in_file),
        );
        println!(
            "  {}",
            out::hint("sync the wallet to see what its outputs spent")
        );
    }
}

fn monero_chain(chain: &str) -> CliResult<spectra_core::registry::Chain> {
    let chain = resolve_chain(chain)?;
    if chain.mainnet_counterpart() != spectra_core::registry::Chain::Monero {
        return Err(CliError::usage("this checks a Monero proof"));
    }
    Ok(chain)
}

pub fn prove_transaction(ctx: &Ctx, out: Out, args: ProveTransactionArgs) -> CliResult<()> {
    let wallet = args.wallet.find(ctx)?;
    let signature = ctx.rt.block_on(ctx.service()?.monero_transaction_proof(
        wallet.id,
        args.txid,
        args.address,
        args.message,
    ))?;
    out.report(&SignatureReport { signature })
}

pub fn prove_spend(ctx: &Ctx, out: Out, args: ProveSpendArgs) -> CliResult<()> {
    let wallet = args.wallet.find(ctx)?;
    let password = args.password.for_wallet(&wallet)?;
    let signature = ctx.rt.block_on(ctx.service()?.monero_spend_proof(
        wallet.id,
        args.txid,
        args.message,
        password,
    ))?;
    out.report(&SignatureReport { signature })
}

pub fn prove_reserve(ctx: &Ctx, out: Out, args: ProveReserveArgs) -> CliResult<()> {
    let wallet = args.wallet.find(ctx)?;
    let password = args.password.for_wallet(&wallet)?;
    let reserve = args
        .account
        .zip(args.amount)
        .map(|(account, amount)| MoneroReserve { account, amount });
    let signature = ctx.rt.block_on(ctx.service()?.monero_reserve_proof(
        wallet.id,
        reserve,
        args.message,
        password,
    ))?;
    out.report(&SignatureReport { signature })
}

pub fn check_transaction(ctx: &Ctx, out: Out, args: CheckTransactionArgs) -> CliResult<()> {
    let chain = monero_chain(&args.chain)?;
    let check = ctx
        .rt
        .block_on(ctx.service()?.check_monero_transaction_proof(
            chain,
            args.txid,
            args.address,
            args.message,
            args.signature,
        ))?;
    out.report(&PaymentCheckReport {
        symbol: chain.coin_symbol(),
        check,
    })
}

pub fn check_spend(ctx: &Ctx, out: Out, args: CheckSpendArgs) -> CliResult<()> {
    let chain = monero_chain(&args.chain)?;
    let good = ctx.rt.block_on(ctx.service()?.check_monero_spend_proof(
        chain,
        args.txid,
        args.message,
        args.signature,
    ))?;
    out.report(&SpendCheckReport { good })
}

pub fn check_reserve(ctx: &Ctx, out: Out, args: CheckReserveArgs) -> CliResult<()> {
    let chain = monero_chain(&args.chain)?;
    let check = ctx.rt.block_on(ctx.service()?.check_monero_reserve_proof(
        chain,
        args.address,
        args.message,
        args.signature,
    ))?;
    out.report(&ReserveCheckReport {
        symbol: chain.coin_symbol(),
        check,
    })
}

pub fn import_key_images(ctx: &Ctx, out: Out, args: ImportKeyImagesArgs) -> CliResult<()> {
    let wallet = args.wallet.find(ctx)?;
    let file = read(&args.file)?;
    let import = ctx
        .rt
        .block_on(ctx.service()?.import_monero_key_images(wallet.id, file))?;
    out.report(&KeyImageReport { import })
}

/// The bytes of a file another wallet wrote.
pub fn read(path: &str) -> CliResult<Vec<u8>> {
    std::fs::read(path).map_err(|error| CliError::usage(format!("cannot read {path}: {error}")))
}

/// Write a file for another wallet; one that exists is left as it is.
pub fn write(path: &str, bytes: &[u8]) -> CliResult<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, bytes))
        .map_err(|error| CliError::usage(format!("cannot write {path}: {error}")))
}

#[derive(Args)]
pub struct ExportOutputsArgs {
    #[command(flatten)]
    wallet: WalletArg,
    /// Where to write the file; it must not exist.
    #[arg(long, value_name = "PATH")]
    out: String,
}

#[derive(Args)]
pub struct ExportKeyImagesArgs {
    #[command(flatten)]
    wallet: WalletArg,
    /// The view-only wallet's outputs: what `export-outputs`, or
    /// monero-wallet-cli's `export_outputs`, wrote.
    #[arg(long, value_name = "PATH")]
    outputs: String,
    /// Where to write the file; it must not exist.
    #[arg(long, value_name = "PATH")]
    out: String,
    #[command(flatten)]
    password: PasswordArgs,
}

#[derive(Args)]
pub struct ReviewUnsignedArgs {
    #[command(flatten)]
    wallet: WalletArg,
    /// The unsigned transaction: what `send export-unsigned`, or a view-only
    /// monero-wallet-cli's `transfer`, wrote.
    #[arg(long, value_name = "PATH")]
    file: String,
}

#[derive(Args)]
pub struct SignUnsignedArgs {
    #[command(flatten)]
    wallet: WalletArg,
    /// The unsigned transaction, as it was reviewed.
    #[arg(long, value_name = "PATH")]
    file: String,
    /// What `review-unsigned` gave for the file.
    #[arg(long)]
    review_digest: String,
    /// Where to write the signed transaction; it must not exist.
    #[arg(long, value_name = "PATH")]
    out: String,
    #[command(flatten)]
    password: PasswordArgs,
}

/// A file written for another wallet.
#[derive(Serialize)]
pub struct FileReport {
    pub file: String,
}

impl Report for FileReport {
    fn render(&self) {
        println!("{}", self.file);
    }
}

#[derive(Serialize)]
struct OfflineReviewReport {
    #[serde(skip)]
    symbol: &'static str,
    review: MoneroOfflineReview,
}

impl Report for OfflineReviewReport {
    fn render(&self) {
        let symbol = self.symbol;
        for transaction in &self.review.transactions {
            for payment in &transaction.payments {
                out::field("pays", &format!("{} {symbol}", payment.amount));
                out::field("to", &payment.address);
            }
            out::field("fee", &format!("{} {symbol}", transaction.fee));
            out::field("change", &format!("{} {symbol}", transaction.change));
            out::field("account", &transaction.account.to_string());
        }
        out::field("review digest", &self.review.review_digest);
    }
}

#[derive(Serialize)]
struct OfflineSignedReport {
    file: String,
    transactions: Vec<MoneroOfflineSignature>,
}

impl Report for OfflineSignedReport {
    fn render(&self) {
        out::field("file", &self.file);
        for signed in &self.transactions {
            out::field("transaction", &signed.txid);
            // It proves what was paid, and nothing keeps it.
            out::field("transaction key", &signed.tx_key);
        }
    }
}

pub fn export_outputs(ctx: &Ctx, out: Out, args: ExportOutputsArgs) -> CliResult<()> {
    let wallet = args.wallet.find(ctx)?;
    let file = ctx
        .rt
        .block_on(ctx.service()?.export_monero_outputs(wallet.id))?;
    write(&args.out, &file)?;
    out.report(&FileReport { file: args.out })
}

pub fn export_key_images(ctx: &Ctx, out: Out, args: ExportKeyImagesArgs) -> CliResult<()> {
    let wallet = args.wallet.find(ctx)?;
    let outputs = read(&args.outputs)?;
    let password = args.password.for_wallet(&wallet)?;
    let file = ctx.rt.block_on(
        ctx.service()?
            .export_monero_key_images(wallet.id, outputs, password),
    )?;
    write(&args.out, &file)?;
    out.report(&FileReport { file: args.out })
}

pub fn review_unsigned(ctx: &Ctx, out: Out, args: ReviewUnsignedArgs) -> CliResult<()> {
    let wallet = args.wallet.find(ctx)?;
    let symbol = wallet.chain_id.coin_symbol();
    let file = read(&args.file)?;
    let review = ctx
        .rt
        .block_on(ctx.service()?.review_monero_unsigned(wallet.id, file))?;
    out.report(&OfflineReviewReport { symbol, review })
}

pub fn sign_unsigned(ctx: &Ctx, out: Out, args: SignUnsignedArgs) -> CliResult<()> {
    let wallet = args.wallet.find(ctx)?;
    let file = read(&args.file)?;
    let password = args.password.for_wallet(&wallet)?;
    let signed = ctx.rt.block_on(ctx.service()?.sign_monero_unsigned(
        wallet.id,
        file,
        args.review_digest,
        password,
    ))?;
    write(&args.out, &signed.file)?;
    out.report(&OfflineSignedReport {
        file: args.out,
        transactions: signed.transactions,
    })
}
