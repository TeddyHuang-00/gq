//! Jobs that run in the background.
//!
//! `gq add` starts a second gq process that outlives it and the login session.
//! That process does what `gq run` does, with a log file for a terminal. It
//! inherits the environment of the shell, so nothing about it has to be stored.

use std::{
    env,
    fs::{self, File},
    io::{self, IsTerminal, Read, Write},
    os::{fd::AsFd, unix::process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail};
use rustix::{
    fs::{Access, access},
    process::setsid,
    stdio::{dup2_stdin, dup2_stdout},
};

use super::{
    Exit, USAGE_ERROR, notice,
    run::{
        exec,
        signals::Signals,
        turn::{Otherwise, Turn},
    },
};
use crate::{
    data::AllUsage,
    options::cli::{Add, Execute, Request},
    queue::{Job, Queue},
};

/// Tells a gq process which background job to look after.
///
/// The process keeps the arguments of the command that made the job, so that
/// process listings show what it is there for.
pub const SUPERVISE: &str = "GQ_SUPERVISE";

/// What a background process reports once it is on its own.
const READY: &str = "ready";

impl Add {
    /// Queues the command and prints the id of its job.
    pub fn execute(&self) -> Result<Exit> {
        if let Some(exit) = mistake(&self.request) {
            return Ok(exit);
        }
        self.request.warn_contradictions();
        let usage = AllUsage::query().context("cannot check the request against the cards")?;
        if let Some(exit) = shortage(&self.request, &usage) {
            return Ok(exit);
        }
        let args = env::args_os()
            .skip(1)
            .map(|arg| arg.into_string().ok())
            .collect::<Option<Vec<_>>>()
            .context("the arguments of a background job must be valid UTF-8")?;
        let queue = Queue::open()?;
        let after = queue.prerequisites(&self.request.wait.after)?;
        let id = enqueue(&queue, args, after)?;
        report(id, &format!("job {id} is queued"));
        Ok(Exit::OK)
    }
}

/// Adds a job that runs in the background, in the present directory.
pub(super) fn enqueue(queue: &Queue, args: Vec<String>, after: Vec<u32>) -> Result<u32> {
    let job = queue.submit(args, true, after)?;
    let id = job.id();
    detach(job)?;
    Ok(id)
}

/// Prints the id of a new job, for the user with some more words.
pub(super) fn report(id: u32, sentence: &str) {
    if io::stdout().is_terminal() && log::log_enabled!(log::Level::Error) {
        println!("{sentence}; `gq log -f {id}` follows its output");
    } else {
        println!("{id}");
    }
}

/// Finds a mistake that would make a job fail later, when nobody is watching.
pub(super) fn mistake(request: &Request) -> Option<Exit> {
    if request.execute.command.is_empty() {
        let problem = "no command to run; pass it after `--`";
        return Some(Exit::because(USAGE_ERROR, problem));
    }
    if let Some(problem) = request.problem() {
        return Some(Exit::because(USAGE_ERROR, problem));
    }
    missing_program(&request.execute)
}

/// Checks that the host has the cards for a job, busy or not.
pub(super) fn shortage(request: &Request, usage: &AllUsage) -> Option<Exit> {
    let present = usage.iter().map(|(index, _)| index).collect::<Vec<_>>();
    request.filter.warn_absent(&present);
    request
        .shortfall(usage)
        .map(|problem| Exit::because(USAGE_ERROR, problem))
}

/// Looks up the program the way the system does when it starts the command.
fn missing_program(execute: &Execute) -> Option<Exit> {
    let program = execute.command.first()?;
    // Relative paths count from the directory of the command.
    let dir = execute.dir.as_deref().unwrap_or_else(|| Path::new("."));
    let paths: Vec<PathBuf> = if program.contains('/') {
        vec![dir.join(program)]
    } else {
        let given = execute.env.iter().rev().find(|(key, _)| key == "PATH");
        let path = given.map_or_else(|| env::var_os("PATH"), |(_, path)| Some(path.into()));
        env::split_paths(&path?)
            .map(|entry| dir.join(entry).join(program))
            .collect()
    };
    let files = || paths.iter().filter(|path| path.is_file());
    if files().next().is_none() {
        let problem = format!("cannot find the program `{program}`");
        return Some(Exit::because(127, problem));
    }
    if !files().any(|path| access(path, Access::EXEC_OK).is_ok()) {
        let problem = format!("the program `{program}` is not executable");
        return Some(Exit::because(126, problem));
    }
    None
}

/// Starts the process that looks after `job` and leaves the job to it.
fn detach(job: Job) -> Result<()> {
    let id = job.id();
    let mut process = Command::new("/proc/self/exe")
        .arg0("gq")
        .args(job.args())
        .env(SUPERVISE, id.to_string())
        // The lock changes hands without being free for a moment.
        .stdin(job.share_lock()?)
        .stdout(Stdio::piped())
        .stderr(job.open_log()?)
        .spawn()
        .context("cannot start a background process")?;
    let mut answer = String::new();
    if let Some(mut stdout) = process.stdout.take() {
        // Until it has left this session, closing the terminal would kill it.
        stdout
            .read_to_string(&mut answer)
            .context("cannot talk to the background process")?;
    }
    if answer != READY {
        let status = process.wait()?;
        let log = fs::read_to_string(job.log_path()).unwrap_or_default();
        let _ = fs::remove_file(job.log_path());
        bail!("the background process failed ({status}): {}", log.trim());
    }
    job.leave();
    Ok(())
}

/// Looks after a background job. This runs in the process that [`detach`]
/// starts.
pub fn supervise(id: &str) -> Result<Exit> {
    let id = id.parse().context("invalid job id in GQ_SUPERVISE")?;
    let lock = io::stdin().as_fd().try_clone_to_owned()?;
    let mut job = Queue::open()?.adopt(id, File::from(lock))?;
    setsid().context("cannot leave the session")?;
    let signals = Signals::install()?;
    dup2_stdin(File::open("/dev/null")?)?;
    io::stdout().write_all(READY.as_bytes())?;
    io::stdout().flush()?;
    // From here on, standard output is the log as well. This also closes the
    // pipe that `gq add` is reading from.
    dup2_stdout(io::stderr())?;

    let exit =
        run(&mut job, &signals).unwrap_or_else(|error| Exit::because(1, format!("{error:#}")));
    if signals.cancelled() {
        job.cancel();
        notice!("job {id} was cancelled");
    }
    // The log must be complete by the time that others see the job end.
    exit.report();
    job.end(exit.code, exit.reason)?;
    Ok(Exit::code(exit.code))
}

fn run(job: &mut Job, signals: &Signals) -> Result<Exit> {
    let request = job
        .request()
        .context("cannot parse the arguments of this job")?;
    if let Some(exit) = Turn::new(&request, signals, Otherwise::Wait).wait(job)? {
        return Ok(exit);
    }
    exec::run(&request.execute, job, signals)
}
