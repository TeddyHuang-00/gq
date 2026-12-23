//! Who holds which card.
//!
//! Every job has a record and a lock. The record names the cards that are
//! reserved for the job. The lock is held for as long as the job lives, and the
//! kernel releases it with the last process that holds it, so a killed job
//! never leaves a card reserved and there is nothing to clean up by hand.

mod lock;
mod paths;
mod plan;

use std::{
    cell::Cell,
    env,
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    process::{Child, Command},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use rustix::{
    io::{FdFlags, fcntl_setfd},
    process::Signal,
};
use serde::{Deserialize, Serialize};

pub use self::plan::{Claim, Claims, Links, Shortage, claim, decide};
use crate::{
    options::cli::{Cli, Commands, Request},
    process::Process,
};

/// How often a job shows that its lock file is not a leftover.
pub const REFRESH: Duration = Duration::from_secs(3600);

/// How many ended `gq run` jobs to remember. Background jobs, which have a log,
/// are never forgotten without being asked to.
const FOREGROUND_HISTORY: usize = 100;

/// What gq remembers about a job.
#[derive(Debug, Deserialize, Serialize)]
struct Record {
    id: u32,
    /// The arguments of the gq command that made the job. They say what it
    /// asks for, so there is no second format to keep in step with the options.
    args: Vec<String>,
    /// Where that command was run, if known.
    dir: Option<String>,
    /// Whether it was `gq add`, so that the output is in a log file.
    background: bool,
    /// The gq process that looks after the job.
    gq: Process,
    /// Cards reserved for the job, once it runs.
    gpus: Option<Vec<usize>>,
    /// When the job entered the queue, in seconds since the epoch.
    submitted: u64,
    /// When the command started.
    started: Option<u64>,
    /// How the job ended.
    ended: Option<Ending>,
}

/// How a job ended.
#[derive(Debug, Deserialize, Serialize)]
struct Ending {
    at: u64,
    /// The exit code of the command, or that of gq if the command never ran.
    code: u8,
    /// What went wrong, if the code does not say it all.
    note: Option<String>,
}

impl Record {
    /// What the job asks for, unless another version of gq wrote the record.
    fn request(&self) -> Option<Request> {
        let program = std::iter::once("gq");
        let cli = Cli::try_parse_from(program.chain(self.args.iter().map(String::as_str)));
        match cli.map(|cli| cli.command) {
            Ok(Commands::Run(run)) => Some(run.request),
            Ok(Commands::Add(add)) => Some(add.request),
            _ => {
                log::debug!("cannot tell what job {} asks for", self.id);
                None
            }
        }
    }
}

/// The jobs that are alive, at one moment.
pub struct Jobs {
    /// Cards reserved for running jobs.
    pub reserved: Claims,
    /// Jobs that wait for cards, first come first.
    pub waiting: Vec<Waiting>,
}

/// A job that waits for cards.
pub struct Waiting {
    pub id: u32,
    pub request: Request,
    gq: Process,
}

impl Jobs {
    /// The jobs that wait ahead of the job `id`.
    pub fn ahead_of(&self, id: u32) -> &[Waiting] {
        let position = self.waiting.iter().position(|job| job.id == id);
        &self.waiting[..position.unwrap_or(self.waiting.len())]
    }
}

/// The last of the jobs `ahead` that leaves nothing for `request`.
pub fn blocker(ahead: &[Waiting], request: &Request) -> Option<u32> {
    ahead
        .iter()
        .rev()
        .find(|job| plan::blocks(&job.request, request))
        .map(|job| job.id)
}

/// The jobs of this user on this host.
#[derive(Clone)]
pub struct Queue {
    state: PathBuf,
    locks: PathBuf,
}

impl Queue {
    /// Locates the queue without creating anything.
    pub fn find() -> Result<Self> {
        let state = paths::state()?;
        // Different spellings of one directory must lead to the same locks.
        let state = fs::canonicalize(&state).unwrap_or(state);
        let locks = paths::locks(&state);
        Ok(Self { state, locks })
    }

    /// Locates the queue, creating its directories when needed.
    pub fn open() -> Result<Self> {
        let state = paths::state()?;
        for directory in ["queue", "history", "logs"] {
            paths::create(&state.join(directory))
                .context("cannot use the job queue; set GQ_STATE_DIR to a writable directory")?;
        }
        let queue = Self::find()?;
        paths::create_locks(&queue.locks)?;
        Ok(queue)
    }

    /// Adds a job that waits for cards.
    ///
    /// `args` are the arguments of the gq command that asked for it.
    pub fn submit(&self, args: Vec<String>, background: bool) -> Result<Job> {
        let gq = Process::current().context("cannot read /proc")?;
        let dir = env::current_dir().ok();
        let locked = self.lock()?;
        for record in self.records()? {
            let never_ran = !record.background && record.gpus.is_none();
            if never_ran && !self.is_alive(record.id) {
                log::debug!("job {} is gone; forgetting it", record.id);
                remove(&self.record_path(record.id));
            }
        }
        let id = locked.next_id()?;
        // Take the lock first: a record without one belongs to a dead job.
        let job = Job {
            queue: self.clone(),
            lock: lock::acquire(&self.lock_path(id))?,
            refreshed: Cell::new(Instant::now()),
            keep: false,
            record: Record {
                id,
                args,
                dir: dir.map(|dir| dir.to_string_lossy().into_owned()),
                background,
                gq,
                gpus: None,
                submitted: now(),
                started: None,
                ended: None,
            },
        };
        job.save()?;
        Ok(job)
    }

    /// Takes over the job `id` from the gq process that submitted it and
    /// passed on its `lock`.
    pub fn adopt(&self, id: u32, lock: File) -> Result<Job> {
        let path = self.record_path(id);
        let mut record = read(&path)?.with_context(|| format!("there is no job {id}"))?;
        ensure!(
            lock::is_ours(&lock, &self.lock_path(id)),
            "job {id} belongs to another process"
        );
        record.gq = Process::current().context("cannot read /proc")?;
        let job = Job {
            queue: self.clone(),
            lock,
            refreshed: Cell::new(Instant::now()),
            keep: true,
            record,
        };
        job.save()?;
        Ok(job)
    }

    /// Keeps every other gq process from reserving cards until the result is
    /// dropped. Hold it only for a moment, never while probing the cards.
    pub fn lock(&self) -> Result<Locked<'_>> {
        Ok(Locked {
            queue: self,
            _lock: lock::acquire(&self.locks.join("queue.lock"))?,
        })
    }

    /// The jobs that are alive now.
    pub fn jobs(&self) -> Result<Jobs> {
        let mut jobs = Jobs {
            reserved: Claims::new(),
            waiting: Vec::new(),
        };
        for record in self.records()? {
            let id = record.id;
            if !self.is_alive(id) {
                continue;
            }
            if let Some(cards) = &record.gpus {
                jobs.reserved
                    .extend(cards.iter().map(|&card| (card, Claim::Running(id))));
            } else if !record.gq.is_stopped()
                // A suspended job cannot take its turn, so nobody waits for it.
                && let Some(request) = record.request()
            {
                jobs.waiting.push(Waiting {
                    id,
                    request,
                    gq: record.gq,
                });
            }
        }
        jobs.waiting.sort_unstable_by_key(|job| job.id);
        Ok(jobs)
    }

    /// Whether the job `id` still waits for cards.
    pub fn is_waiting(&self, id: u32) -> bool {
        self.is_alive(id)
            && matches!(
                read(&self.record_path(id)),
                Ok(Some(record)) if record.gpus.is_none() && !record.gq.is_stopped()
            )
    }

    /// Tells the waiting jobs that may be able to start to look again.
    pub fn wake(&self) {
        let jobs = match self.jobs() {
            Ok(jobs) => jobs,
            Err(err) => {
                // They also look by themselves now and then.
                log::debug!("cannot wake up waiting jobs: {err:#}");
                return;
            }
        };
        for (position, job) in jobs.waiting.iter().enumerate() {
            if blocker(&jobs.waiting[..position], &job.request).is_none() {
                job.gq.signal(Signal::URG);
            }
        }
    }

    /// All records of jobs that have not ended, including killed ones.
    fn records(&self) -> Result<Vec<Record>> {
        let directory = self.state.join("queue");
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("cannot read the job queue {}", directory.display()));
            }
        };
        let mut records = Vec::new();
        for entry in entries {
            let path = entry
                .with_context(|| format!("cannot read the job queue {}", directory.display()))?
                .path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            match read(&path) {
                Ok(Some(record)) => records.push(record),
                // The job ended after the directory was listed.
                Ok(None) => {}
                Err(err) => log::warn!("ignoring a job record: {err:#}"),
            }
        }
        Ok(records)
    }

    /// Whether a job's gq process, or the command it started, still runs.
    fn is_alive(&self, id: u32) -> bool {
        lock::is_held(&self.lock_path(id))
    }

    fn record_path(&self, id: u32) -> PathBuf {
        self.state.join("queue").join(format!("{id}.json"))
    }

    fn history_path(&self, id: u32) -> PathBuf {
        self.state.join("history").join(format!("{id}.json"))
    }

    fn log_path(&self, id: u32) -> PathBuf {
        self.state.join("logs").join(format!("{id}.log"))
    }

    fn lock_path(&self, id: u32) -> PathBuf {
        self.locks.join(format!("{id}.lock"))
    }

    /// Forgets old `gq run` jobs. A long series of them should not pile up.
    fn trim_history(&self) {
        let mut ids = fs::read_dir(self.state.join("history"))
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok()?.path().file_stem()?.to_str()?.parse().ok())
            .filter(|&id: &u32| !self.log_path(id).exists())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        let excess = ids.len().saturating_sub(FOREGROUND_HISTORY);
        for &id in &ids[..excess] {
            remove(&self.history_path(id));
        }
    }
}

/// The queue while no other gq process can change it.
pub struct Locked<'queue> {
    queue: &'queue Queue,
    _lock: File,
}

impl Locked<'_> {
    /// Reserves `gpus` for `job` until it ends, and lets the next one decide.
    pub fn start(self, job: &mut Job, gpus: Vec<usize>) -> Result<()> {
        job.record.gpus = Some(gpus);
        job.record.started = Some(now());
        job.save()?;
        drop(self);
        job.queue.wake();
        Ok(())
    }

    /// Returns an unused id. Ids only grow, so none ever names two jobs.
    fn next_id(&self) -> Result<u32> {
        let path = self.queue.state.join("last-id");
        let last = match fs::read_to_string(&path) {
            Ok(text) => text.trim().parse().unwrap_or(0),
            Err(err) if err.kind() == io::ErrorKind::NotFound => 0,
            Err(err) => {
                return Err(err).with_context(|| format!("cannot read {}", path.display()));
            }
        };
        let mut id = u32::checked_add(last, 1).context("no job id left")?;
        // The counter may be gone while jobs still run.
        while self.queue.record_path(id).exists()
            || self.queue.history_path(id).exists()
            || self.queue.is_alive(id)
        {
            id = id.checked_add(1).context("no job id left")?;
        }
        write(&path, &id.to_string())?;
        Ok(id)
    }
}

/// A job of this process. Dropping it takes it out of the queue, except for a
/// background job that has not ended properly.
pub struct Job {
    queue: Queue,
    record: Record,
    lock: File,
    /// When the lock was last shown to be in use.
    refreshed: Cell<Instant>,
    /// Whether the record outlives an unexpected end of this process.
    keep: bool,
}

impl Job {
    pub const fn id(&self) -> u32 {
        self.record.id
    }

    /// The arguments of the gq command that made the job.
    pub fn args(&self) -> &[String] {
        &self.record.args
    }

    /// What the job asks for, if this version of gq understands it.
    pub fn request(&self) -> Option<Request> {
        self.record.request()
    }

    /// Whether the job runs in the background, with its output in a log file.
    pub const fn is_background(&self) -> bool {
        self.record.background
    }

    pub fn log_path(&self) -> PathBuf {
        self.queue.log_path(self.id())
    }

    /// Opens the log file so that several processes can add to it.
    pub fn open_log(&self) -> Result<File> {
        let path = self.log_path();
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("cannot open the log file {}", path.display()))
    }

    /// The job's lock, for a process that is going to adopt the job.
    pub fn share_lock(&self) -> Result<File> {
        self.lock.try_clone().context("cannot share the job's lock")
    }

    /// Leaves the job to the process that has adopted it.
    pub const fn leave(self) {
        // Dropping the job would take it out of the queue.
        std::mem::forget(self);
    }

    /// Moves the job to the history.
    pub fn end(mut self, code: u8, note: Option<String>) -> Result<()> {
        self.record.ended = Some(Ending {
            at: now(),
            code,
            note,
        });
        write(
            &self.queue.history_path(self.id()),
            &serde_json::to_string(&self.record)?,
        )?;
        self.keep = false;
        if !self.is_background() {
            self.queue.trim_history();
        }
        Ok(())
    }

    /// Cards reserved for the job; none while it waits.
    pub fn gpus(&self) -> &[usize] {
        self.record.gpus.as_deref().unwrap_or_default()
    }

    pub const fn queue(&self) -> &Queue {
        &self.queue
    }

    fn save(&self) -> Result<()> {
        write(
            &self.queue.record_path(self.record.id),
            &serde_json::to_string(&self.record)?,
        )
    }

    /// Starts the job's command with a share in the job's lock. The cards then
    /// stay reserved until the command ends, even if gq is killed first.
    pub fn spawn(&self, command: &mut Command) -> io::Result<Child> {
        fcntl_setfd(&self.lock, FdFlags::empty())?;
        let child = command.spawn();
        fcntl_setfd(&self.lock, FdFlags::CLOEXEC)?;
        child
    }

    /// Keeps cleaners of old temporary files away from the lock. Call this
    /// often; it only does something every now and then.
    pub fn refresh(&self) {
        if self.refreshed.get().elapsed() < REFRESH {
            return;
        }
        self.refreshed.set(Instant::now());
        if let Err(err) = self.lock.set_modified(SystemTime::now()) {
            log::debug!("cannot refresh the lock of job {}: {err}", self.id());
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if !self.keep {
            remove(&self.queue.record_path(self.id()));
        }
        // Release explicitly: a background process that the command left
        // behind can still hold the inherited lock file open.
        lock::release(&self.lock);
        remove(&self.queue.lock_path(self.id()));
        self.queue.wake();
    }
}

/// The time in seconds since the epoch.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Reads a job record, if it exists.
fn read(path: &Path) -> Result<Option<Record>> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .with_context(|| format!("cannot parse {}", path.display())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Replaces `path` at once, so that readers never see half a file.
fn write(path: &Path, contents: &str) -> Result<()> {
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, contents)
        .and_then(|()| fs::rename(&temporary, path))
        .with_context(|| format!("cannot write {}", path.display()))
}

fn remove(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        log::warn!("cannot remove {}: {err}", path.display());
    }
}
