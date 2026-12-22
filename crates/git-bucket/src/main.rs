use std::process::ExitCode;

use clap::{Parser, Subcommand};
use git_bucket::commands::{
    self, AddArgs, CheckArgs, CheckoutArgs, CliError, CreateArgs, DropArgs, InspectArgs, PinArgs,
    PinsArgs, PushArgs,
};
use squelch::SquelchArgs;

#[derive(Debug, Parser)]
#[command(
    name = "git-bucket",
    version,
    about = "Pure-Git stateless, order-independent branch bucket folding, conflict attribution, and bisection"
)]
struct Cli {
    #[command(flatten)]
    squelch: SquelchArgs,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Fold branches onto a base commit, attribute conflicts, and emit a compact gb1_ token.
    Create(CreateArgs),

    /// Decode and display the members, SHAs, and edges inside a gb1_ token.
    #[command(visible_alias = "decode")]
    Inspect(InspectArgs),

    /// Add a branch to an existing bucket token and refold immediately.
    Add(AddArgs),

    /// Drop a branch (and any stacked dependents) from a bucket token with zero rebases.
    Drop(DropArgs),

    /// Materialize a byte-identical combined tree from ONLY a token and verify `disk_tree_sha == token.tree_sha`.
    Checkout(CheckoutArgs),

    /// Verify order independence, optionally run a test command in an isolated checkout, and bisect failures.
    Check(CheckArgs),

    /// Save a named bucket token into `git-bucket.pins.json`.
    Pin(PinArgs),

    /// List pins in `git-bucket.pins.json` or diff two named pins.
    Pins(PinsArgs),

    /// Plan (or apply) batched `git push --force-with-lease` commands.
    Push(PushArgs),
}

fn run(cli: &Cli) -> Result<(), CliError> {
    let squelch = &cli.squelch;
    match &cli.command {
        Command::Create(args) => commands::run_create(args, squelch),
        Command::Inspect(args) => commands::run_inspect(args, squelch),
        Command::Add(args) => commands::run_add(args, squelch),
        Command::Drop(args) => commands::run_drop(args, squelch),
        Command::Checkout(args) => commands::run_checkout(args, squelch),
        Command::Check(args) => commands::run_check(args, squelch),
        Command::Pin(args) => commands::run_pin(args, squelch),
        Command::Pins(args) => commands::run_pins(args, squelch),
        Command::Push(args) => commands::run_push(args, squelch),
    }
}

fn main() -> ExitCode {
    let cli = squelch::parse::<Cli>();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
