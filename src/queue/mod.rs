//! Who holds which card.
//!
//! Every job has a record and a lock. The record names the cards that are
//! reserved for the job. The lock is held for as long as the job lives, and the
//! kernel releases it with the last process that holds it, so a killed job
//! never leaves a card reserved and there is nothing to clean up by hand.

mod lock;
mod paths;

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::{Child, Command},
    time::SystemTime,
};

use anyhow::{Context, Result};
use rustix::io::{FdFlags, fcntl_setfd};
use serde::{Deserialize, Serialize};

/// What other gq processes need to know about a job.
#[derive(Debug, Deserialize, Serialize)]
struct Record {
    id: u32,
    /// Cards reserved for the job.
    gpus: Vec<usize>,
}

/// The jobs of this user on this host.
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
        paths::create(&paths::state()?.join("queue"))
            .context("cannot use the job queue; set GQ_STATE_DIR to a writable directory")?;
        let queue = Self::find()?;
        paths::create_locks(&queue.locks)?;
        Ok(queue)
    }

    /// Keeps every other gq process from reserving cards until the result is
    /// dropped. Hold it only for a moment, never while probing the cards.
    pub fn lock(&self) -> Result<Locked<'_>> {
        Ok(Locked {
            queue: self,
            _lock: lock::acquire(&self.locks.join("queue.lock"))?,
        })
    }

    /// The reserved cards, each with the job that holds it.
    pub fn reserved(&self) -> Result<BTreeMap<usize, u32>> {
        let mut reserved = BTreeMap::new();
        for record in self.records()? {
            if self.is_alive(record.id) {
                reserved.extend(record.gpus.iter().map(|&card| (card, record.id)));
            }
        }
        Ok(reserved)
    }

    /// All records, including those left behind by killed jobs.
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
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                // The job ended after the directory was listed.
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(err).with_context(|| format!("cannot read {}", path.display()));
                }
            };
            match serde_json::from_str(&text) {
                Ok(record) => records.push(record),
                Err(err) => log::warn!("ignoring the job record {}: {err}", path.display()),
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

    fn lock_path(&self, id: u32) -> PathBuf {
        self.locks.join(format!("{id}.lock"))
    }
}

/// The queue while no other gq process can change it.
pub struct Locked<'queue> {
    queue: &'queue Queue,
    _lock: File,
}

impl Locked<'_> {
    /// Reserves `gpus` until the returned job is dropped.
    pub fn reserve(&self, gpus: &[usize]) -> Result<Job> {
        for record in self.queue.records()? {
            if !self.queue.is_alive(record.id) {
                log::debug!("job {} is gone; forgetting it", record.id);
                remove(&self.queue.record_path(record.id));
            }
        }
        let id = self.next_id()?;
        // Take the lock first: a record without one belongs to a dead job.
        let lock_path = self.queue.lock_path(id);
        let job = Job {
            record: Record {
                id,
                gpus: gpus.to_vec(),
            },
            path: self.queue.record_path(id),
            lock: lock::acquire(&lock_path)?,
            lock_path,
        };
        write(&job.path, &serde_json::to_string(&job.record)?)?;
        Ok(job)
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
        while self.queue.record_path(id).exists() || self.queue.is_alive(id) {
            id = id.checked_add(1).context("no job id left")?;
        }
        write(&path, &id.to_string())?;
        Ok(id)
    }
}

/// A job of this process. Dropping it ends its reservation.
pub struct Job {
    record: Record,
    path: PathBuf,
    lock: File,
    lock_path: PathBuf,
}

impl Job {
    /// Cards reserved for the job.
    pub fn gpus(&self) -> &[usize] {
        &self.record.gpus
    }

    /// Starts the job's command with a share in the job's lock. The cards then
    /// stay reserved until the command ends, even if gq is killed first.
    pub fn spawn(&self, command: &mut Command) -> io::Result<Child> {
        fcntl_setfd(&self.lock, FdFlags::empty())?;
        let child = command.spawn();
        fcntl_setfd(&self.lock, FdFlags::CLOEXEC)?;
        child
    }

    /// Keeps cleaners of old temporary files away from the lock.
    pub fn refresh(&self) {
        if let Err(err) = self.lock.set_modified(SystemTime::now()) {
            log::debug!("cannot refresh {}: {err}", self.lock_path.display());
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        remove(&self.path);
        // Release explicitly: a background process that the command left
        // behind can still hold the inherited lock file open.
        lock::release(&self.lock);
        remove(&self.lock_path);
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
