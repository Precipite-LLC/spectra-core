//! Sending a BRC-20 token in its two steps: inscribe a transfer at the
//! wallet's own address, then send that inscription. Each builds a staged
//! transaction, signed and broadcast as any other.

use clap::{Args, Subcommand};
use colored::Colorize as _;
use serde::Serialize;
use spectra_core::service::{Brc20TransferState, Brc20Transfers};

use crate::ctx::Ctx;
use crate::error::CliResult;
use crate::out::{self, Out, Report};

#[derive(Subcommand)]
pub enum Brc20Command {
    /// Build the two transactions that inscribe a transfer of a BRC-20 token
    /// at the wallet's address holding it. Nothing goes to anyone yet: once
    /// they confirm, `send brc20 send` sends the inscription.
    Inscribe(InscribeArgs),
    /// Build the send of a transfer inscription, and the tokens with it, to
    /// a recipient.
    Send(SendArgs),
    /// Build the transaction that uses a transfer inscription up without
    /// sending its tokens, which can then be inscribed again.
    Cancel(CancelArgs),
    /// Build the transaction that takes back what the first of an
    /// inscription's two transactions paid, when the second was lost before
    /// it was sent. Give the ticker and the amount the inscription was for.
    TakeBack(InscribeArgs),
    /// List the wallet's transfer inscriptions and where each stands.
    List(crate::ctx::WalletArg),
}

#[derive(Args)]
pub struct InscribeArgs {
    #[command(flatten)]
    wallet: crate::ctx::WalletArg,
    /// The token's ticker, 4 or 5 bytes.
    #[arg(long)]
    ticker: String,
    /// How much of the token the inscription sends.
    #[arg(long)]
    amount: String,
    /// What each transaction pays, in sat/vB; the network's current rate
    /// without it.
    #[arg(long)]
    fee_rate: Option<String>,
}

#[derive(Args)]
pub struct SendArgs {
    #[command(flatten)]
    wallet: crate::ctx::WalletArg,
    /// The transfer inscription, as `send brc20 list` shows it.
    inscription: String,
    /// The address the tokens go to.
    #[arg(long)]
    to: String,
}

#[derive(Args)]
pub struct CancelArgs {
    #[command(flatten)]
    wallet: crate::ctx::WalletArg,
    /// The transfer inscription, as `send brc20 list` shows it.
    inscription: String,
}

pub fn run(ctx: &Ctx, out: Out, command: Brc20Command) -> CliResult<()> {
    let artifact = match command {
        Brc20Command::Inscribe(args) => {
            let wallet = args.wallet.find(ctx)?;
            ctx.rt.block_on(ctx.service()?.build_brc20_inscription(
                wallet.id,
                args.ticker,
                args.amount,
                args.fee_rate,
            ))?
        }
        Brc20Command::TakeBack(args) => {
            let wallet = args.wallet.find(ctx)?;
            ctx.rt.block_on(ctx.service()?.build_brc20_commit_return(
                wallet.id,
                args.ticker,
                args.amount,
                args.fee_rate,
            ))?
        }
        Brc20Command::Send(args) => {
            let wallet = args.wallet.find(ctx)?;
            ctx.rt.block_on(ctx.service()?.build_brc20_transfer(
                wallet.id,
                args.inscription,
                args.to,
            ))?
        }
        Brc20Command::Cancel(args) => {
            let wallet = args.wallet.find(ctx)?;
            ctx.rt.block_on(
                ctx.service()?
                    .build_brc20_transfer_cancel(wallet.id, args.inscription),
            )?
        }
        Brc20Command::List(wallet) => {
            let wallet = wallet.find(ctx)?;
            let listed = ctx.rt.block_on(ctx.service()?.brc20_transfers(wallet.id))?;
            return out.report(&TransfersReport { listed });
        }
    };
    out.report(&super::ArtifactReport { artifact })
}

/// A wallet's transfer inscriptions.
#[derive(Serialize)]
struct TransfersReport {
    #[serde(flatten)]
    listed: Brc20Transfers,
}

impl Report for TransfersReport {
    fn render(&self) {
        println!();
        if self.listed.transfers.is_empty() {
            println!("  {}", out::hint("no transfer inscriptions"));
        }
        for transfer in &self.listed.transfers {
            let state = match transfer.state {
                Brc20TransferState::WaitingForConfirmation => "waiting for confirmation",
                Brc20TransferState::Ready => "ready to send",
                Brc20TransferState::RevealMissing => "second transaction missing",
                Brc20TransferState::NotCounted => "not counted by the indexer",
            };
            println!(
                "  {} {}  {state}  {}",
                transfer.amount.bold(),
                out::tint(&transfer.ticker, self.listed.chain),
                out::hint(&transfer.inscription),
            );
            if let (Brc20TransferState::RevealMissing, Some(id)) =
                (transfer.state, &transfer.transaction_id)
            {
                println!(
                    "      {}",
                    out::hint(&format!("`send rebroadcast {id}` submits it again"))
                );
            }
        }
        if !self.listed.complete {
            println!("  {}", out::hint("the indexer lists more than these"));
        }
    }
}
