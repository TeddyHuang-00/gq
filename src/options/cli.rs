//! clap-facing command-line definitions.

use std::{ops::Range, path::PathBuf};

use clap::{
    ArgAction, Args, Parser, Subcommand,
    builder::{Styles, styling::AnsiColor},
};

use super::{filter::Filter, output::OutputMode, select::Select};
use crate::units::range;

/// Controls how to obtain the cards
#[derive(Args, Debug)]
pub struct Waiting {
    /// Longest interval between queries of GPU availability.
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = 10,
        value_parser = clap::value_parser!(u64).range(1..=86400)
    )]
    pub poll: u64,
    /// Exit with code 75 after this many seconds; 0 waits forever.
    #[arg(long, value_name = "SECONDS", default_value_t = 0)]
    pub timeout: u64,
    /// Start only once these jobs have succeeded, for example `3,5-7`.
    ///
    /// If one of them does not succeed, this job fails without starting.
    #[arg(
        long,
        value_name = "JOB",
        value_parser = range::parse,
        value_delimiter = ','
    )]
    pub after: Vec<Range<usize>>,
    /// Start ahead of all waiting jobs with a lower priority.
    ///
    /// Jobs of the same priority start first come, first served. No job is
    /// stopped to make room for another one.
    #[arg(
        long,
        value_name = "NUMBER",
        default_value_t = 0,
        allow_negative_numbers = true
    )]
    pub priority: i32,
}

/// Controls the execution of commands
#[derive(Args, Debug)]
pub struct Execute {
    /// Change the working directory before executing the command
    #[arg(
        long,
        visible_aliases = ["change-directory", "cd"],
        value_name = "DIRECTORY"
    )]
    pub dir: Option<PathBuf>,
    /// Set an environment variable for the command; repeatable.
    ///
    /// `CUDA_VISIBLE_DEVICES`, `GQ_CARDS`, and `GQ_JOB_ID` are reserved: gq
    /// sets them for the command and rejects them here. It also sets
    /// `CUDA_DEVICE_ORDER` to `PCI_BUS_ID`, so that CUDA numbers the cards like
    /// `nvidia-smi`.
    #[arg(short = 'e', long, value_name = "KEY=VALUE", value_parser = parse_env)]
    pub env: Vec<(String, String)>,
    /// Actual commands to run.
    ///
    /// You can optionally insert `--` before the commands for better
    /// readability.
    #[arg(trailing_var_arg = true)]
    pub command: Vec<String>,
}

// What a job asks for, and what it runs.
#[derive(Args, Debug)]
pub struct Request {
    #[command(flatten, next_help_heading = "Filtering cards")]
    pub filter: Filter,

    #[command(flatten, next_help_heading = "Selecting cards")]
    pub select: Select,

    #[command(flatten, next_help_heading = "Waiting for cards")]
    pub wait: Waiting,

    #[command(flatten, next_help_heading = "Execution")]
    pub execute: Execute,
}

/// Queries and waits for available GPUs, then starts the job with selected
/// cards
#[derive(Args, Debug)]
#[allow(
    clippy::struct_field_names,
    reason = "`dry_run` is named after its flag"
)]
pub struct Run {
    #[command(flatten)]
    pub request: Request,

    /// Make one round of probes; exit with code 75 if no matching idle GPUs
    /// are found or the probe fails.
    #[arg(
        long,
        visible_alias = "no-waiting",
        conflicts_with_all = ["poll", "timeout", "after"],
        help_heading = "Waiting for cards"
    )]
    pub no_wait: bool,

    /// Probe and select once, print the decision, then exit; no command runs.
    #[arg(long, conflicts_with = "after", help_heading = "Execution")]
    pub dry_run: bool,
}

/// Queues a command to run in the background, and prints the id of its job
///
/// The job starts when it is its turn on the cards, even after you log out. It
/// keeps the environment and the directory of this shell. Its output goes to a
/// log file.
#[derive(Args, Debug)]
pub struct Add {
    #[command(flatten)]
    pub request: Request,
}

/// Shows the jobs, and why some of them wait
#[derive(Args, Debug)]
pub struct Status {
    /// Show everything about these jobs, for example `3,5-7`
    #[arg(value_name = "JOB", value_parser = range::parse, value_delimiter = ',')]
    pub jobs: Vec<Range<usize>>,

    /// Show every job, also those far back in the queue or in the past
    #[arg(short, long, conflicts_with = "jobs")]
    pub all: bool,

    /// Output format; JSON and CSV always contain every job
    #[arg(short, long, default_value = "pretty")]
    pub format: OutputMode,
}

/// Prints the output of a background job
#[derive(Args, Debug)]
pub struct Log {
    /// The id of the job; the newest background job by default
    #[arg(value_name = "JOB")]
    pub job: Option<u32>,

    /// Print new output as it arrives, until the job ends
    #[arg(short, long)]
    pub follow: bool,

    /// Start with the last lines instead of the beginning
    #[arg(short = 'n', long, value_name = "COUNT")]
    pub lines: Option<usize>,
}

/// Takes jobs out of the queue, or stops them if they run already
///
/// A running command gets a SIGTERM and 30 seconds to end by itself. Then all
/// processes that the job has started are killed.
#[derive(Args, Debug)]
pub struct Cancel {
    /// The jobs to cancel, for example `3,5-7`
    #[arg(
        value_name = "JOB",
        value_parser = range::parse,
        value_delimiter = ',',
        required_unless_present = "all"
    )]
    pub jobs: Vec<Range<usize>>,

    /// Cancel every job of yours
    #[arg(short, long, conflicts_with = "jobs")]
    pub all: bool,

    /// Kill running commands at once
    #[arg(short, long)]
    pub force: bool,
}

/// Waits until jobs have ended
///
/// Exits with the code of the first job that failed, or 0 if none did.
#[derive(Args, Debug)]
pub struct Wait {
    /// The jobs to wait for, for example `3,5-7`; by default all that wait or
    /// run now
    #[arg(value_name = "JOB", value_parser = range::parse, value_delimiter = ',')]
    pub jobs: Vec<Range<usize>>,
}

/// Queues jobs again that have failed, were cancelled, or got lost
///
/// Each one becomes a new background job with the same options, command, and
/// directory. It gets the environment of this shell.
#[derive(Args, Debug)]
pub struct Retry {
    /// The jobs to retry, for example `3,5-7`
    #[arg(
        value_name = "JOB",
        value_parser = range::parse,
        value_delimiter = ',',
        required = true
    )]
    pub jobs: Vec<Range<usize>>,

    /// Also repeat jobs that have succeeded
    #[arg(short, long)]
    pub force: bool,
}

/// Forgets jobs that have ended, and deletes their output
#[derive(Args, Debug)]
pub struct Clean {
    /// The jobs to forget, for example `3,5-7`
    #[arg(
        value_name = "JOB",
        value_parser = range::parse,
        value_delimiter = ',',
        required_unless_present = "all"
    )]
    pub jobs: Vec<Range<usize>>,

    /// Forget every job that has ended
    #[arg(short, long, conflicts_with = "jobs")]
    pub all: bool,
}

/// Splits a `KEY=VALUE` environment assignment.
fn parse_env(value: &str) -> Result<(String, String), String> {
    let (key, value) = value
        .split_once('=')
        .ok_or_else(|| format!("expected KEY=VALUE, got `{value}`"))?;
    if key.is_empty() {
        return Err("environment variable name must not be empty".to_owned());
    }
    if key.contains('\0') || value.contains('\0') {
        return Err("environment variable must not contain NUL".to_owned());
    }
    Ok((key.to_owned(), value.to_owned()))
}

/// List GPUs and their status. Alternative to `nvidia-smi`
#[derive(Args, Debug)]
pub struct List {
    /// Output format
    #[arg(short, long, default_value = "pretty")]
    pub format: OutputMode,

    #[command(flatten, next_help_heading = "Filter")]
    pub filter: Filter,
}

/// Queries all GPUs and build the topology.
#[derive(Args, Debug)]
pub struct Topology {
    /// Output format
    #[arg(short, long, default_value = "pretty")]
    pub format: OutputMode,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    Run(Run),
    Add(Add),
    Status(Status),
    #[command(visible_alias = "logs")]
    Log(Log),
    #[command(visible_alias = "kill")]
    Cancel(Cancel),
    Wait(Wait),
    Retry(Retry),
    Clean(Clean),
    List(List),
    Topo(Topology),
}

#[derive(Debug, Parser)]
#[command(
    name = "gq",
    author,
    version,
    about = env!("CARGO_PKG_DESCRIPTION"),
    after_help = "Without a command, gq shows the cards and the jobs.",
    styles = Styles::styled()
        .header(AnsiColor::BrightGreen.on_default().bold())
        .usage(AnsiColor::Yellow.on_default())
        .literal(AnsiColor::Cyan.on_default())
        .placeholder(AnsiColor::BrightCyan.on_default())
)]
pub struct Cli {
    /// Set the log verbosity level
    ///
    /// - 0 = Warn (default)
    /// - 1 = Info
    /// - 2 = Debug
    /// - 3+ = Trace
    #[arg(
        short,
        long,
        action = ArgAction::Count,
        global = true,
        verbatim_doc_comment
    )]
    pub verbose: u8,

    /// Suppress all logging. Command, list, topology, and dry-run data still
    /// print.
    #[arg(short, long, global = true, conflicts_with = "verbose")]
    pub quiet: bool,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_env_splits_once_and_rejects_malformed_assignments() {
        assert_eq!(
            parse_env("FOO=bar").ok(),
            Some(("FOO".to_owned(), "bar".to_owned()))
        );
        assert_eq!(
            parse_env("FOO=a=b").ok(),
            Some(("FOO".to_owned(), "a=b".to_owned()))
        );
        assert_eq!(
            parse_env("FOO=").ok(),
            Some(("FOO".to_owned(), String::new()))
        );
        assert!(parse_env("").is_err());
        assert!(parse_env("=bar").is_err());
        assert!(parse_env("FOO").is_err());
        assert!(parse_env("FOO=a\0b").is_err());
    }
}
