//! The job of this process.

use std::{
    cell::Cell,
    fs::{File, OpenOptions},
    io,
    path::PathBuf,
    process::{Child, Command},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result};
use rustix::io::{FdFlags, fcntl_setfd};

use super::{
    Queue, lock,
    record::{self, Ending, Record},
};
use crate::options::cli::Request;

/// How often a job shows that its lock file is not a leftover.
pub const REFRESH: Duration = Duration::from_secs(3600);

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
    /// Writes down a job that this process looks after, and whose `lock` it
    /// holds.
    pub(super) fn new(queue: &Queue, lock: File, record: Record, keep: bool) -> Result<Self> {
        let job = Self {
            queue: queue.clone(),
            record,
            lock,
            refreshed: Cell::new(Instant::now()),
            keep,
        };
        job.save()?;
        Ok(job)
    }

    /// Notes that the command starts on `gpus`.
    pub(super) fn start(&mut self, gpus: Vec<usize>) -> Result<()> {
        self.record.gpus = Some(gpus);
        self.record.started = Some(record::now());
        self.save()
    }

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

    /// The jobs that have to succeed before this one starts.
    pub fn after(&self) -> &[u32] {
        &self.record.after
    }

    /// The job that this one was started in.
    pub const fn inside(&self) -> Option<u32> {
        self.record.inside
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

    /// Notes that the user wants the job to end.
    pub fn cancel(&mut self) {
        if !self.record.cancelled {
            self.record.cancelled = true;
            if let Err(err) = self.save() {
                log::warn!("{err:#}");
            }
        }
    }

    pub const fn is_cancelled(&self) -> bool {
        self.record.cancelled
    }

    /// Moves the job to the history.
    pub fn end(mut self, code: u8, note: Option<String>) -> Result<()> {
        self.record.ended = Some(Ending {
            at: record::now(),
            code,
            note,
        });
        record::write(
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
        record::write(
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
            record::remove(&self.queue.record_path(self.id()));
        }
        // Release explicitly: a background process that the command left
        // behind can still hold the inherited lock file open.
        lock::release(&self.lock);
        record::remove(&self.queue.lock_path(self.id()));
        self.queue.wake();
    }
}
