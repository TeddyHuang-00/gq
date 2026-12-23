#![forbid(unsafe_code)]

mod commands;
mod data;
mod dirs;
mod options;
mod process;
mod queue;
mod units;
mod writer;

use std::{
    io::{IsTerminal, stderr},
    process::ExitCode,
};

use anyhow::Result;
use clap::{CommandFactory, Parser};
use clap_complete::CompleteEnv;
use simple_logger::SimpleLogger;

use self::options::cli::Commands;

fn main() -> ExitCode {
    CompleteEnv::with_factory(options::cli::Cli::command)
        .var("GQ_COMPLETE")
        .complete();

    let args = match options::cli::Cli::try_parse() {
        Ok(args) => args,
        Err(error) => {
            let code = if error.use_stderr() { 64 } else { 0 };
            let _ = error.print();
            return ExitCode::from(code);
        }
    };

    let log_level = if args.quiet {
        log::LevelFilter::Off
    } else {
        match args.verbose {
            0 => log::LevelFilter::Warn,
            1 => log::LevelFilter::Info,
            2 => log::LevelFilter::Debug,
            3.. => log::LevelFilter::Trace,
        }
    };
    let colors = stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let logger = SimpleLogger::new().with_level(log_level);
    // RUST_LOG could override the quiet level, so only read it when not quiet.
    let logger = if args.quiet { logger } else { logger.env() };
    if let Err(error) = logger.with_colors(colors).init() {
        eprintln!("Error: {error}");
        return ExitCode::FAILURE;
    }

    match dispatch(&args) {
        Ok(exit) => {
            if let Some(reason) = exit.reason {
                let level = if exit.code == commands::TEMPORARY_FAILURE {
                    log::Level::Warn
                } else {
                    log::Level::Error
                };
                log::log!(level, "{reason}");
            }
            ExitCode::from(exit.code)
        }
        Err(error) => {
            if !args.quiet {
                eprintln!("Error: {error:#}");
            }
            ExitCode::FAILURE
        }
    }
}

fn dispatch(args: &options::cli::Cli) -> Result<commands::Exit> {
    if let Ok(job) = std::env::var(commands::add::SUPERVISE) {
        return commands::add::supervise(&job);
    }
    match &args.command {
        None => commands::status::overview(),
        Some(Commands::Run(command)) => command.execute(),
        Some(Commands::Add(command)) => command.execute(),
        Some(Commands::Status(command)) => command.execute(),
        Some(Commands::Log(command)) => command.execute(),
        Some(Commands::Cancel(command)) => command.execute(),
        Some(Commands::Wait(command)) => command.execute(),
        Some(Commands::Retry(command)) => command.execute(),
        Some(Commands::Clean(command)) => command.execute(),
        Some(Commands::List(command)) => command.execute(),
        Some(Commands::Topo(command)) => command.execute(),
    }
}
