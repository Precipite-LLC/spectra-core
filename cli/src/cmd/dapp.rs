//! A Cardano or Bitcoin wallet's dapps: the calls a page makes (CIP-30's, or
//! those of the Bitcoin providers), handed to core as a front end's browser
//! hands them, the approvals they need and the sites the wallet is
//! connected to. Core decides every answer; this prints it.

use clap::{Args, Subcommand};
use colored::Colorize as _;
use serde::Serialize;
use spectra_core::service::{
    CardanoDrepKey, DappAnchor, DappApproval, DappApprovalRequest, DappAssetAmount,
    DappBabylonAction, DappBabylonReview, DappConnection, DappDataSigner, DappDrepAction,
    DappGenesisMessage, DappGovernanceItem, DappProposalKind, DappProposalReview, DappReply,
    DappStakeAction, DappVoteChoice, decline_dapp_request,
};

use crate::ctx::{Ctx, PasswordArgs, RegistrationPasswordArgs, WalletArg};
use crate::error::{CliError, CliResult};
use crate::out::{self, Done, Out, Report};

#[derive(Subcommand)]
pub enum DappCommand {
    /// Hand core a page's call, `{"id", "method", "params"}`, made
    /// from `--origin`: print the answer for the page, or the approval it
    /// needs first, with its review and digest.
    Request(RequestArgs),
    /// Approve a call with the digest its approval printed and print the
    /// answer for the page: the connection made, or the signature. Core
    /// reviews the call again first.
    Approve(ApproveArgs),
    /// Print the answer for a call the user declined.
    Decline(DeclineArgs),
    /// The sites a wallet is connected to.
    Connections(WalletArg),
    /// Disconnect a site from a wallet.
    Disconnect(DisconnectArgs),
    /// A Cardano wallet's DRep key and the ids others name it by.
    Drep(WalletArg),
}

#[derive(Args)]
pub struct RequestArgs {
    #[command(flatten)]
    wallet: WalletArg,
    /// The page's origin, `https://host[:port]`.
    #[arg(long)]
    origin: String,
    /// The call, as JSON.
    #[arg(long)]
    request: String,
}

#[derive(Args)]
pub struct ApproveArgs {
    #[command(flatten)]
    wallet: WalletArg,
    /// The page's origin, `https://host[:port]`.
    #[arg(long)]
    origin: String,
    /// The call, as JSON, as it was requested.
    #[arg(long)]
    request: String,
    /// The digest its approval printed; to connect a Babylon Genesis wallet,
    /// the one printed beside that wallet.
    #[arg(long)]
    digest: String,
    /// The Babylon Genesis wallet (id, name or address) the call connects or
    /// asks to sign, whose password it then takes.
    #[arg(long, value_name = "WALLET")]
    genesis_wallet: Option<String>,
    #[command(flatten)]
    password: PasswordArgs,
    #[command(flatten)]
    registration: RegistrationPasswordArgs,
}

#[derive(Args)]
pub struct DeclineArgs {
    /// The call, as JSON, as it was requested.
    #[arg(long)]
    request: String,
}

#[derive(Args)]
pub struct DisconnectArgs {
    #[command(flatten)]
    wallet: WalletArg,
    /// The site's origin.
    #[arg(long)]
    origin: String,
}

pub fn run(ctx: &Ctx, out: Out, command: DappCommand) -> CliResult<()> {
    match command {
        DappCommand::Request(args) => request(ctx, out, args),
        DappCommand::Approve(args) => approve(ctx, out, args),
        DappCommand::Decline(args) => {
            out.report(&AnswerReport::of(&decline_dapp_request(args.request))?)
        }
        DappCommand::Connections(args) => {
            let wallet = args.find(ctx)?;
            let connections = ctx
                .rt
                .block_on(ctx.service()?.dapp_connections(wallet.id))?;
            out.report(&ConnectionsReport { connections })
        }
        DappCommand::Disconnect(args) => {
            let wallet = args.wallet.find(ctx)?;
            ctx.rt.block_on(
                ctx.service()?
                    .disconnect_dapp(wallet.id, args.origin.clone()),
            )?;
            out.report(&Done::new(format!("disconnected {}", args.origin)))
        }
        DappCommand::Drep(args) => {
            let wallet = args.find(ctx)?;
            let drep = ctx
                .rt
                .block_on(ctx.service()?.cardano_drep_key(wallet.id))?;
            out.report(&DrepReport { drep })
        }
    }
}

/// The answer to hand the page, as JSON.
#[derive(Serialize)]
struct AnswerReport {
    answer: serde_json::Value,
}

impl AnswerReport {
    fn of(json: &str) -> CliResult<Self> {
        Ok(Self {
            answer: serde_json::from_str(json)
                .map_err(|error| CliError::failure(format!("core's answer: {error}")))?,
        })
    }
}

impl Report for AnswerReport {
    fn render(&self) {
        println!();
        out::wide_field(8, "answer", &self.answer.to_string());
    }
}

#[derive(Serialize)]
struct ApprovalReport {
    approval: DappApproval,
}

impl Report for ApprovalReport {
    fn render(&self) {
        let approval = &self.approval;
        println!();
        match &approval.request {
            DappApprovalRequest::Connect => {
                out::wide_field(12, "asks", "to connect: read the wallet and ask it to sign");
            }
            DappApprovalRequest::ConnectGovernance => {
                out::wide_field(
                    12,
                    "asks",
                    "to connect with governance: read the wallet, its DRep key and its stake key, and ask it to sign transactions, votes, proposals and DRep certificates",
                );
            }
            DappApprovalRequest::SignTransaction { review } => {
                out::wide_field(12, "asks", "to sign a transaction");
                out::wide_field(12, "id", &review.transaction_id);
                out::wide_field(12, "ADA change", &review.ada_change.bold().to_string());
                for asset in &review.asset_changes {
                    out::wide_field(
                        12,
                        "asset change",
                        &format!("{} {}", asset.amount, asset_label(asset)),
                    );
                }
                out::wide_field(12, "fee", &format!("{} ADA", review.fee));
                for output in &review.outputs {
                    let to = if output.is_script { "contract" } else { "to" };
                    out::wide_field(12, to, &format!("{} ADA  {}", output.ada, output.address));
                    for asset in &output.assets {
                        out::wide_field(
                            12,
                            "",
                            &format!("{} {}", asset.amount, asset_label(asset)),
                        );
                    }
                }
                // Not the wallet's, and its signature may be what unlocks it.
                for held in &review.script_spends {
                    out::wide_field(
                        12,
                        "from script",
                        &format!("{} ADA  {}", held.ada, held.address),
                    );
                    for asset in &held.assets {
                        out::wide_field(
                            12,
                            "",
                            &format!("{} {}", asset.amount, asset_label(asset)),
                        );
                    }
                }
                if let Some(collateral) = &review.collateral {
                    out::wide_field(12, "collateral", &format!("{collateral} ADA at risk"));
                }
                for asset in &review.mint {
                    out::wide_field(
                        12,
                        "mints",
                        &format!("{} {}", asset.amount, asset_label(asset)),
                    );
                }
                for action in &review.stake_actions {
                    out::wide_field(12, "stake key", &stake_action(action));
                }
                for item in &review.governance {
                    governance(item);
                }
                if let Some(message) = &review.message {
                    out::wide_field(12, "message", message);
                }
                if review.runs_scripts {
                    out::wide_field(12, "scripts", "runs smart contracts");
                }
                if review.others_sign {
                    out::wide_field(12, "others", "other keys sign it too");
                }
                for address in &review.signs_with {
                    out::wide_field(12, "signs with", address);
                }
            }
            DappApprovalRequest::SignData { review } => {
                out::wide_field(12, "asks", "to sign data");
                let signer = match review.key {
                    DappDataSigner::Payment => "address",
                    DappDataSigner::Stake => "stake key",
                    DappDataSigner::Drep => "DRep key",
                };
                out::wide_field(12, signer, &review.address);
                out::wide_field(
                    12,
                    "data",
                    review.text.as_deref().unwrap_or(review.hex.as_str()),
                );
            }
            DappApprovalRequest::SignPsbt { review } => {
                out::wide_field(12, "asks", "to sign a PSBT");
                out::wide_field(12, "id", &review.transaction_id);
                out::wide_field(12, "BTC change", &review.coin_change.bold().to_string());
                out::wide_field(12, "fee", &format!("{} BTC", review.fee));
                for output in &review.outputs {
                    let to = match (&output.address, &output.data) {
                        (Some(address), _) => address.clone(),
                        (None, Some(data)) if output.runestone => format!("runestone {data}"),
                        (None, Some(data)) => format!("data {data}"),
                        (None, None) => "a script with no address".into(),
                    };
                    out::wide_field(12, "to", &format!("{} BTC  {to}", output.amount));
                }
                out::wide_field(
                    12,
                    "inputs",
                    &format!(
                        "signs {}, leaves {} to others",
                        review.signed_inputs, review.unsigned_inputs
                    ),
                );
                if review.anyone_can_pay {
                    out::wide_field(12, "others", "may add inputs");
                }
                if review.broadcasts {
                    out::wide_field(12, "then", "broadcasts it");
                } else if review.finalizes {
                    out::wide_field(12, "then", "finalizes its inputs");
                }
            }
            DappApprovalRequest::SignListing { review } => {
                out::wide_field(12, "asks", "to list coins for sale");
                for coin in &review.coins {
                    out::wide_field(12, "sells", &coin.outpoint);
                    for held in &coin.inscriptions {
                        out::wide_field(
                            12,
                            "inscription",
                            &format!("#{} {} {}", held.number, held.content_type, held.id),
                        );
                    }
                    if coin.unnamed_inscriptions > 0 {
                        out::wide_field(
                            12,
                            "inscriptions",
                            &format!("{} the indexer does not name", coin.unnamed_inscriptions),
                        );
                    }
                    for rune in &coin.runes {
                        out::wide_field(
                            12,
                            "rune",
                            &format!("{} {} ({})", rune.amount, rune.name, rune.id),
                        );
                    }
                    out::wide_field(
                        12,
                        "for",
                        &format!(
                            "{} BTC to {}, over the coin's own {} BTC",
                            coin.pays, coin.pays_address, coin.value
                        ),
                    );
                    out::wide_field(
                        12,
                        "nets",
                        &format!("{} BTC", coin.price).bold().to_string(),
                    );
                }
                if review.coins.len() > 1 {
                    out::wide_field(12, "nets in all", &format!("{} BTC", review.price));
                }
                if review.unsigned_inputs > 0 {
                    out::wide_field(
                        12,
                        "inputs",
                        &format!("leaves {} to others", review.unsigned_inputs),
                    );
                }
                out::wide_field(
                    12,
                    "then",
                    "anyone holding the signature can buy at that price at any later time, until the coin is spent",
                );
                out::wide_field(12, "to end it", "spend the coin");
            }
            DappApprovalRequest::SignMessage { review } => {
                out::wide_field(12, "asks", "to sign a message");
                out::wide_field(12, "address", &review.address);
                out::wide_field(12, "message", &review.message);
                if let Some(genesis) = &review.genesis_address {
                    out::wide_field(
                        12,
                        "proves",
                        &format!("its key stakes for the Babylon Genesis address {genesis}"),
                    );
                }
            }
            DappApprovalRequest::ConnectGenesis { wallets } => {
                out::wide_field(
                    12,
                    "asks",
                    "to connect a Babylon Genesis wallet: approve with the digest of one",
                );
                for wallet in wallets {
                    out::wide_field(12, "wallet", &format!("{} {}", wallet.name, wallet.address));
                    out::wide_field(12, "digest", &wallet.digest.bold().to_string());
                }
                return;
            }
            DappApprovalRequest::SignBabylon { review } => render_babylon(review),
            DappApprovalRequest::SignGenesis { review } => {
                out::wide_field(12, "asks", "to sign a Babylon Genesis transaction");
                out::wide_field(
                    12,
                    "wallet",
                    &format!("{} {}", review.wallet_name, review.address),
                );
                for message in &review.messages {
                    out::wide_field(12, "does", &genesis_message(message));
                }
                out::wide_field(12, "fee", &format!("{} BABY", review.fee));
                if let Some(memo) = &review.memo {
                    out::wide_field(12, "memo", memo);
                }
            }
        }
        out::wide_field(12, "digest", &approval.digest.bold().to_string());
    }
}

fn render_babylon(review: &DappBabylonReview) {
    let asks = match review.action {
        DappBabylonAction::Stake => "to stake bitcoin through Babylon",
        DappBabylonAction::AllowSlashing => {
            "to let part of a stake be burned if its finality provider signs two blocks at one height"
        }
        DappBabylonAction::AllowUnbondingSlashing => {
            "to let the same be burned while the stake is unbonding"
        }
        DappBabylonAction::Unbond => "to unbond a stake",
        DappBabylonAction::Withdraw => "to withdraw unlocked bitcoin",
    };
    out::wide_field(12, "asks", asks);
    out::wide_field(12, "id", &review.transaction_id);
    out::wide_field(
        12,
        "amount",
        &format!("{} BTC", review.amount).bold().to_string(),
    );
    out::wide_field(12, "fee", &format!("{} BTC", review.fee));
    if let Some(burned) = &review.burned {
        out::wide_field(12, "burns", &format!("{burned} BTC"));
    }
    if let (Some(address), Some(receives)) = (&review.pays_address, &review.receives) {
        out::wide_field(12, "to", &format!("{receives} BTC  {address}"));
    }
    for provider in &review.finality_providers {
        out::wide_field(12, "provider", provider);
    }
    if let Some(blocks) = review.staking_blocks {
        out::wide_field(12, "locked for", &format!("{blocks} blocks"));
    }
    out::wide_field(
        12,
        "unbonding",
        &format!("{} blocks", review.unbonding_blocks),
    );
}

fn genesis_message(message: &DappGenesisMessage) -> String {
    match message {
        DappGenesisMessage::RegisterStake {
            transaction_id,
            amount,
            finality_providers,
            staking_blocks,
            unbonding_blocks,
        } => format!(
            "registers a stake of {amount} BTC with {} for {staking_blocks} blocks, {unbonding_blocks} to unbond: {transaction_id}",
            finality_providers.join(", ")
        ),
        DappGenesisMessage::ClaimStakeRewards => "claims what its Bitcoin stakes earned".into(),
        DappGenesisMessage::Delegate { validator, amount } => {
            format!("stakes {amount} BABY with {validator}")
        }
        DappGenesisMessage::Undelegate { validator, amount } => {
            format!("takes {amount} BABY back from {validator}")
        }
        DappGenesisMessage::ClaimDelegationRewards { validator } => {
            format!("claims what BABY staked with {validator} earned")
        }
    }
}

fn asset_label(asset: &DappAssetAmount) -> String {
    asset
        .name
        .clone()
        .unwrap_or_else(|| format!("{}.{}", asset.policy_id, asset.asset_name))
}

fn stake_action(action: &DappStakeAction) -> String {
    match action {
        DappStakeAction::Register { deposit } => match deposit {
            Some(deposit) => format!("registers it, paying a {deposit} ADA deposit"),
            None => "registers it, paying the protocol's deposit".into(),
        },
        DappStakeAction::Deregister { refund } => match refund {
            Some(refund) => format!("deregisters it, refunding {refund} ADA"),
            None => "deregisters it, refunding its deposit".into(),
        },
        DappStakeAction::DelegateStake { pool } => format!("delegates its stake to {pool}"),
        DappStakeAction::DelegateVote { drep } => format!("delegates its vote to {drep}"),
        DappStakeAction::Withdraw { amount } => format!("withdraws {amount} ADA of rewards"),
    }
}

/// `id`, marked where it is this wallet's.
fn drep_label(id: &str, own: bool) -> String {
    if own {
        format!("{id}, this wallet's DRep")
    } else {
        id.to_string()
    }
}

fn anchor(anchor: &DappAnchor) {
    out::wide_field(12, "", &format!("{}  hash {}", anchor.url, anchor.hash));
}

fn governance(item: &DappGovernanceItem) {
    match item {
        DappGovernanceItem::Vote { vote } => {
            let choice = match vote.choice {
                DappVoteChoice::Yes => "yes",
                DappVoteChoice::No => "no",
                DappVoteChoice::Abstain => "abstain",
            };
            out::wide_field(
                12,
                "votes",
                &format!("{} on {}", choice.bold(), vote.action),
            );
            out::wide_field(12, "as", &drep_label(&vote.drep, vote.own));
            if let Some(about) = &vote.anchor {
                anchor(about);
            }
        }
        DappGovernanceItem::Proposal { proposal } => propose(proposal),
        DappGovernanceItem::Drep { change } => {
            let (does, about) = match &change.action {
                DappDrepAction::Register { deposit, anchor } => {
                    (format!("registers, paying a {deposit} ADA deposit"), anchor)
                }
                DappDrepAction::Deregister { refund } => {
                    (format!("retires, refunding {refund} ADA"), &None)
                }
                DappDrepAction::Update { anchor } => ("updates its anchor".into(), anchor),
            };
            out::wide_field(12, "DRep", &does);
            out::wide_field(12, "", &drep_label(&change.drep, change.own));
            if let Some(about) = about {
                anchor(about);
            }
        }
        DappGovernanceItem::Donation { amount } => {
            out::wide_field(12, "donates", &format!("{amount} ADA to the treasury"));
        }
        DappGovernanceItem::TreasuryValue { amount } => {
            out::wide_field(12, "states", &format!("the treasury holds {amount} ADA"));
        }
    }
}

fn propose(proposal: &DappProposalReview) {
    let lines: Vec<String> = match &proposal.action {
        DappProposalKind::ParameterChange { parameters, .. } => {
            std::iter::once("new protocol parameters".to_string())
                .chain(
                    parameters
                        .iter()
                        .map(|parameter| format!("{} = {}", parameter.name, parameter.value)),
                )
                .collect()
        }
        DappProposalKind::HardFork { major, minor, .. } => {
            vec![format!("a hard fork to protocol version {major}.{minor}")]
        }
        DappProposalKind::TreasuryWithdrawals { withdrawals, .. } => {
            std::iter::once("treasury withdrawals".to_string())
                .chain(
                    withdrawals
                        .iter()
                        .map(|paid| format!("{} ADA to {}", paid.amount, paid.address)),
                )
                .collect()
        }
        DappProposalKind::NoConfidence { .. } => {
            vec!["no confidence in the constitutional committee".into()]
        }
        DappProposalKind::UpdateCommittee {
            removed,
            added,
            threshold,
            ..
        } => std::iter::once(format!("a new committee, deciding by {threshold}"))
            .chain(removed.iter().map(|member| format!("removes {member}")))
            .chain(
                added
                    .iter()
                    .map(|member| format!("adds {} until epoch {}", member.id, member.until_epoch)),
            )
            .collect(),
        DappProposalKind::NewConstitution { constitution, .. } => vec![
            "a new constitution".into(),
            format!("{}  hash {}", constitution.url, constitution.hash),
        ],
        DappProposalKind::Info => vec!["an info action".into()],
    };
    let mut label = "proposes";
    for line in &lines {
        out::wide_field(12, label, line);
        label = "";
    }
    let (previous, guardrails) = match &proposal.action {
        DappProposalKind::ParameterChange {
            previous,
            guardrails,
            ..
        }
        | DappProposalKind::NewConstitution {
            previous,
            guardrails,
            ..
        } => (previous.as_ref(), guardrails.as_ref()),
        DappProposalKind::HardFork { previous, .. }
        | DappProposalKind::NoConfidence { previous }
        | DappProposalKind::UpdateCommittee { previous, .. } => (previous.as_ref(), None),
        DappProposalKind::TreasuryWithdrawals { guardrails, .. } => (None, guardrails.as_ref()),
        DappProposalKind::Info => (None, None),
    };
    if let Some(previous) = previous {
        out::wide_field(12, "follows", previous);
    }
    if let Some(script) = guardrails {
        out::wide_field(12, "guardrails", script);
    }
    out::wide_field(12, "deposit", &format!("{} ADA", proposal.deposit));
    let returns = if proposal.returns_here {
        format!("{}, this wallet's", proposal.return_address)
    } else {
        format!("{}, not this wallet's", proposal.return_address)
    };
    out::wide_field(12, "returned to", &returns);
    anchor(&proposal.anchor);
}

#[derive(Serialize)]
struct DrepReport {
    drep: CardanoDrepKey,
}

impl Report for DrepReport {
    fn render(&self) {
        println!();
        out::wide_field(12, "DRep id", &self.drep.drep_id.bold().to_string());
        out::wide_field(12, "CIP-105 id", &self.drep.cip105_id);
        out::wide_field(12, "public key", &self.drep.public_key);
        out::wide_field(12, "path", &self.drep.path);
    }
}

#[derive(Serialize)]
struct ConnectionsReport {
    connections: Vec<DappConnection>,
}

impl Report for ConnectionsReport {
    fn render(&self) {
        println!();
        if self.connections.is_empty() {
            println!("  {}", "no connected sites".dimmed());
        }
        for connection in &self.connections {
            let given: Vec<_> = (connection.extensions.iter())
                .map(|cip| format!("CIP-{cip}"))
                .chain((connection.genesis_wallet.iter()).map(|name| format!("Genesis: {name}")))
                .collect();
            println!("  {}  {}", connection.origin, given.join(", ").dimmed());
        }
    }
}

fn request(ctx: &Ctx, out: Out, args: RequestArgs) -> CliResult<()> {
    let wallet = args.wallet.find(ctx)?;
    let reply = ctx.rt.block_on(
        ctx.service()?
            .dapp_request(wallet.id, args.origin, args.request),
    );
    match reply {
        DappReply::Answer { json } => out.report(&AnswerReport::of(&json)?),
        DappReply::Approval { approval } => out.report(&ApprovalReport { approval }),
    }
}

fn approve(ctx: &Ctx, out: Out, args: ApproveArgs) -> CliResult<()> {
    let wallet = args.wallet.find(ctx)?;
    let password = match &args.genesis_wallet {
        Some(genesis) => args.registration.for_wallet(&ctx.find_wallet(genesis)?)?,
        None => args.password.for_wallet(&wallet)?,
    };
    let service = ctx.service()?;
    service.set_secret_store(ctx.secrets.clone());
    let answer = ctx.rt.block_on(service.approve_dapp_request(
        wallet.id,
        args.origin,
        args.request,
        args.digest,
        password,
    ))?;
    out.report(&AnswerReport::of(&answer)?)
}
