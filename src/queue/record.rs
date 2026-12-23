//! What is written down about jobs.

use std::{fmt, fs, io, path::Path, time::SystemTime};

use anyhow::{Context, Result};
use clap::Parser;
use serde::{Deserialize, Serialize};

use crate::{
    options::cli::{Cli, Commands, Request},
    process::Process,
    units::quantity::Vram,
};

/// What gq remembers about a job.
#[derive(Debug, Deserialize, Serialize)]
pub struct Record {
    pub id: u32,
    /// The arguments of the gq command that made the job. They say what it
    /// asks for, so there is no second format to keep in step with the options.
    pub args: Vec<String>,
    /// Where that command was run, if known.
    pub dir: Option<String>,
    /// Whether it was `gq add`, so that the output is in a log file.
    pub background: bool,
    /// The jobs that have to succeed before this one starts.
    pub after: Vec<u32>,
    /// The job that this one was started in. It shares the cards of that one.
    pub inside: Option<u32>,
    /// The gq process that looks after the job.
    pub gq: Process,
    /// Cards reserved for the job, once it runs.
    pub gpus: Option<Vec<usize>>,
    /// When the job entered the queue, in seconds since the epoch.
    pub submitted: u64,
    /// When the command started.
    pub started: Option<u64>,
    /// Whether the user has cancelled the job. It may take a while to end.
    pub cancelled: bool,
    /// How the job ended.
    pub ended: Option<Ending>,
}

/// How a job ended.
#[derive(Debug, Deserialize, Serialize)]
pub struct Ending {
    pub at: u64,
    /// The exit code of the command, or that of gq if the command never ran.
    pub code: u8,
    /// What went wrong, if the code does not say it all.
    pub note: Option<String>,
}

impl Record {
    /// Whether nobody needs the record once the job is gone. A `gq run` that
    /// never started its command is like any interrupted command.
    pub const fn is_leftover(&self) -> bool {
        !self.background && self.gpus.is_none()
    }

    /// The state of the job, given whether some process still holds its lock.
    pub const fn state(&self, alive: bool) -> State {
        match &self.ended {
            _ if self.cancelled && (self.ended.is_some() || !alive) => State::Cancelled,
            Some(ending) if ending.code == 0 => State::Done,
            Some(_) => State::Failed,
            None if !alive => State::Lost,
            None if self.gpus.is_some() => State::Running,
            None => State::Waiting,
        }
    }

    /// How much of its cards the job uses, unless it does not share them.
    pub fn share(&self) -> Option<Vram> {
        self.request()?.select.share
    }

    /// What the job asks for, unless another version of gq wrote the record.
    pub fn request(&self) -> Option<Request> {
        let program = std::iter::once("gq");
        let cli = Cli::try_parse_from(program.chain(self.args.iter().map(String::as_str)));
        match cli.map(|cli| cli.command) {
            Ok(Some(Commands::Run(run))) => Some(run.request),
            Ok(Some(Commands::Add(add))) => Some(add.request),
            _ => {
                log::debug!("cannot tell what job {} asks for", self.id);
                None
            }
        }
    }

    /// The options that say what the job asks for, as the user wrote them.
    pub fn options(&self, request: &Request) -> Vec<String> {
        let command = request.execute.command.len();
        let words = &self.args[..self.args.len().saturating_sub(command)];
        // Only global flags can come before the name of the gq command.
        let mut options = words
            .iter()
            .skip_while(|word| word.starts_with('-'))
            .skip(1)
            .cloned()
            .collect::<Vec<_>>();
        options.pop_if(|word| word == "--");
        options
    }
}

/// Where a job is in its life.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// It waits for cards.
    Waiting,
    /// Its command runs.
    Running,
    /// Its command succeeded.
    Done,
    /// Its command failed, or could not be started.
    Failed,
    /// The user ended it with `gq cancel`.
    Cancelled,
    /// It disappeared with its gq process, for example in a reboot.
    Lost,
}

impl State {
    pub const ALL: [Self; 6] = [
        Self::Waiting,
        Self::Running,
        Self::Done,
        Self::Failed,
        Self::Cancelled,
        Self::Lost,
    ];
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Lost => "lost",
        })
    }
}

/// The time in seconds since the epoch.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Reads a job record, if it exists.
pub fn read(path: &Path) -> Result<Option<Record>> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .with_context(|| format!("cannot parse {}", path.display())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Replaces `path` at once, so that readers never see half a file.
pub fn write(path: &Path, contents: &str) -> Result<()> {
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, contents)
        .and_then(|()| fs::rename(&temporary, path))
        .with_context(|| format!("cannot write {}", path.display()))
}

pub fn remove(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        log::warn!("cannot remove {}: {err}", path.display());
    }
}
