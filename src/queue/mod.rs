//! Who holds which card.
//!
//! Every job has a record and a lock. The record names the cards that are
//! reserved for the job. The lock is held for as long as the job lives, and the
//! kernel releases it with the last process that holds it, so a killed job
//! never leaves a card reserved and there is nothing to clean up by hand.

mod job;
mod lock;
mod paths;
mod plan;
mod probes;
mod record;

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, DirEntry, File},
    io, iter,
    ops::Range,
    path::PathBuf,
};

use anyhow::{Context, Result, bail, ensure};
use itertools::Itertools;
use rustix::process::Signal;

pub use self::{
    job::{Job, REFRESH},
    plan::{Claim, Claims, Decision, Links, Shortage, claim, decide},
    record::{Record, State, now},
};
use crate::{data::AllUsage, options::cli::Request, process::Process};

/// How many ended `gq run` jobs to remember. Background jobs, which have a log,
/// are never forgotten without being asked to.
const FOREGROUND_HISTORY: usize = 100;

/// The jobs that compete for the same cards, at one moment.
#[derive(Default)]
pub struct Jobs {
    /// The job that these were started in. All other jobs compete for the cards
    /// of the host.
    pub inside: Option<Outer>,
    /// Cards reserved for the running ones.
    pub reserved: Claims,
    /// Jobs that wait for cards, in the order in which they take turns.
    pub waiting: Vec<Waiting>,
    /// Jobs that wait for others to succeed, and which of those have not done
    /// so yet.
    pub held: Vec<(Waiting, Vec<u32>)>,
}

/// A running job that others can be started in.
pub struct Outer {
    pub id: u32,
    cards: Vec<usize>,
    /// Whether other jobs use its cards as well.
    shares: bool,
}

/// A job that waits.
pub struct Waiting {
    pub id: u32,
    pub request: Request,
    gq: Process,
}

impl Waiting {
    /// The most urgent job goes first, then the oldest one.
    const fn turn(&self) -> (Reverse<i32>, u32) {
        (Reverse(self.request.wait.priority), self.id)
    }

    /// Makes the job look at the queue and the cards again.
    pub fn wake(&self) {
        self.gq.signal(Signal::URG);
    }
}

/// A job as any gq process sees it, at one moment.
pub struct Entry {
    pub record: Record,
    pub state: State,
    /// The file with the output of a background job.
    pub log: Option<PathBuf>,
}

impl Jobs {
    /// The jobs that wait ahead of the job `id`.
    pub fn ahead_of(&self, id: u32) -> &[Waiting] {
        let position = self.waiting.iter().position(|job| job.id == id);
        &self.waiting[..position.unwrap_or(self.waiting.len())]
    }

    /// The jobs that would wait ahead of a new one for `request`.
    pub fn ahead_of_new(&self, request: &Request) -> &[Waiting] {
        let urgent = |job: &Waiting| job.request.wait.priority >= request.wait.priority;
        &self.waiting[..self.waiting.partition_point(urgent)]
    }

    /// The part of `usage` that these jobs may see.
    pub fn limit(&self, usage: &AllUsage) -> AllUsage {
        let mut usage = usage.clone();
        if let Some(outer) = &self.inside {
            usage.retain(|card, stats| {
                if outer.shares {
                    // That may well be the memory of the other jobs.
                    stats.memory_used_mib = 0.0;
                }
                outer.cards.contains(&card)
            });
        }
        usage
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
        let locks = paths::locks(&state)?;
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
    /// `args` are the arguments of the gq command that asked for it. The job
    /// only starts once the jobs `after` have succeeded.
    ///
    /// In the foreground of another job, it would wait forever for cards that
    /// this one keeps until it has ended. So it uses those instead.
    pub fn submit(&self, args: Vec<String>, background: bool, after: Vec<u32>) -> Result<Job> {
        let gq = Process::current().context("cannot read /proc")?;
        let dir = env::current_dir().ok();
        let inside = self.outer_jobs().first().filter(|_| !background).copied();
        let locked = self.lock()?;
        for record in self.records()? {
            if record.is_leftover() && !self.is_alive(record.id) {
                log::debug!("job {} is gone; forgetting it", record.id);
                record::remove(&self.record_path(record.id));
            }
        }
        let id = locked.next_id()?;
        // Take the lock first: a record without one belongs to a dead job.
        let lock = lock::acquire(&self.lock_path(id))?;
        let record = Record {
            id,
            args,
            dir: dir.map(|dir| dir.to_string_lossy().into_owned()),
            background,
            after,
            inside,
            gq,
            gpus: None,
            submitted: now(),
            started: None,
            cancelled: false,
            ended: None,
        };
        Job::new(self, lock, record, false)
    }

    /// Takes over the job `id` from the gq process that submitted it and
    /// passed on its `lock`.
    pub fn adopt(&self, id: u32, lock: File) -> Result<Job> {
        let path = self.record_path(id);
        let mut record = record::read(&path)?.with_context(|| format!("there is no job {id}"))?;
        ensure!(
            lock::is_ours(&lock, &self.lock_path(id)),
            "job {id} belongs to another process"
        );
        record.gq = Process::current().context("cannot read /proc")?;
        Job::new(self, lock, record, true)
    }

    /// Keeps every other gq process from reserving cards until the result is
    /// dropped. Hold it only for a moment, never while probing the cards.
    pub fn lock(&self) -> Result<Locked<'_>> {
        Ok(Locked {
            queue: self,
            _lock: lock::acquire(&self.locks.join("queue.lock"))?,
        })
    }

    /// The jobs that are alive now and compete with those that were started
    /// `inside` a job. Without one, or if it has ended, that is with all jobs
    /// on the host.
    pub fn jobs(&self, inside: Option<u32>) -> Result<Jobs> {
        let mut groups = self.groups()?;
        let nested = inside.and_then(|_| groups.remove(&inside));
        Ok(nested.or_else(|| groups.remove(&None)).unwrap_or_default())
    }

    /// All jobs that are alive now, by the job that they were started in.
    pub fn groups(&self) -> Result<BTreeMap<Option<u32>, Jobs>> {
        let mut records = self.records()?;
        records.retain(|record| self.is_alive(record.id));
        records.sort_unstable_by_key(|record| record.id);
        let mut groups = BTreeMap::from([(None, Jobs::default())]);
        for record in &records {
            if let Some(cards) = &record.gpus {
                let outer = Outer {
                    id: record.id,
                    cards: cards.clone(),
                    shares: record.share().is_some(),
                };
                let jobs = Jobs {
                    inside: Some(outer),
                    ..Jobs::default()
                };
                groups.insert(Some(record.id), jobs);
            }
        }
        for record in records {
            let id = record.id;
            // A job that has outlived the one around it is on its own.
            let inside = record.inside.filter(|id| groups.contains_key(&Some(*id)));
            let Some(jobs) = groups.get_mut(&inside) else {
                continue;
            };
            if let Some(cards) = &record.gpus {
                let share = record.share();
                for &card in cards {
                    jobs.reserved.add(card, Claim::Running(id), share);
                }
                continue;
            }
            // A suspended job cannot take its turn, so nobody waits for it.
            if record.gq.is_stopped() {
                continue;
            }
            let Some(request) = record.request() else {
                continue;
            };
            let gq = record.gq;
            let job = Waiting { id, request, gq };
            let mut after = record.after;
            after.retain(|&id| !self.has_succeeded(id));
            if after.is_empty() {
                jobs.waiting.push(job);
            } else {
                jobs.held.push((job, after));
            }
        }
        for jobs in groups.values_mut() {
            jobs.waiting.sort_unstable_by_key(Waiting::turn);
        }
        Ok(groups)
    }

    /// The running jobs that this process is part of, the innermost one first.
    pub fn outer_jobs(&self) -> Vec<u32> {
        let running = |id| {
            let job = self.get(id).ok().flatten()?;
            (job.state == State::Running).then_some(job.record)
        };
        let innermost = env::var("GQ_JOB_ID")
            .ok()
            .and_then(|id| running(id.parse().ok()?))
            // The variables may come from another queue.
            .filter(|job| {
                let cards = job.gpus.iter().flatten().join(",");
                env::var("GQ_CARDS").is_ok_and(|own| own == cards)
            });
        iter::successors(innermost, |job| running(job.inside?))
            .map(|job| job.id)
            .collect()
    }

    /// Whether the job `id` still waits for cards.
    pub fn is_waiting(&self, id: u32) -> bool {
        self.is_alive(id)
            && matches!(
                record::read(&self.record_path(id)),
                Ok(Some(record)) if record.gpus.is_none() && !record.gq.is_stopped()
            )
    }

    /// Tells the waiting jobs that may be able to start to look again.
    pub fn wake(&self) {
        let groups = self.groups().unwrap_or_else(|err| {
            // They also look by themselves now and then.
            log::debug!("cannot wake up waiting jobs: {err:#}");
            BTreeMap::new()
        });
        for jobs in groups.values() {
            for (position, job) in jobs.waiting.iter().enumerate() {
                if blocker(&jobs.waiting[..position], &job.request).is_none() {
                    job.wake();
                }
            }
            for (job, after) in &jobs.held {
                // It need not wait any longer for one that did not succeed.
                if !after.iter().all(|&id| self.is_alive(id)) {
                    job.wake();
                }
            }
        }
    }

    /// The jobs in `ranges`, for another one that starts after them.
    pub fn prerequisites(&self, ranges: &[Range<usize>]) -> Result<Vec<u32>> {
        let jobs = self.select(ranges).context("cannot start after that")?;
        let ids = jobs.iter().map(|job| job.record.id).collect::<Vec<_>>();
        self.check_prerequisites(&ids)?;
        Ok(ids)
    }

    /// Checks that none of `jobs` has already ended without success.
    pub fn check_prerequisites(&self, jobs: &[u32]) -> Result<()> {
        for &id in jobs {
            let problem = match self.get(id)?.map(|job| job.state) {
                Some(State::Waiting | State::Running | State::Done) => continue,
                Some(_) => "did not succeed",
                None => "does not exist any more",
            };
            bail!("cannot start after job {id}, which {problem}");
        }
        Ok(())
    }

    fn has_succeeded(&self, id: u32) -> bool {
        matches!(self.get(id), Ok(Some(entry)) if entry.state == State::Done)
    }

    /// Every job that gq remembers, by id.
    pub fn all(&self) -> Result<Vec<Entry>> {
        let mut ids = self.ids("queue")?;
        // A job that ends in between shows up twice.
        ids.extend(self.ids("history")?);
        ids.sort_unstable();
        ids.dedup();
        let entry = |id| skip_unreadable(self.get(id));
        Ok(ids.into_iter().filter_map(entry).collect())
    }

    /// The jobs in `ranges`, by id.
    pub fn select(&self, ranges: &[Range<usize>]) -> Result<Vec<Entry>> {
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        let ids = self.all()?;
        let contains = |range: &Range<usize>, entry: &Entry| {
            usize::try_from(entry.record.id).is_ok_and(|id| range.contains(&id))
        };
        for range in ranges {
            let last = range.end - 1;
            ensure!(
                ids.iter().any(|entry| contains(range, entry)),
                if range.start == last {
                    format!("there is no job {last}")
                } else {
                    format!("there are no jobs {}-{last}", range.start)
                }
            );
        }
        let wanted = |entry: &Entry| ranges.iter().any(|range| contains(range, entry));
        Ok(ids.into_iter().filter(wanted).collect())
    }

    /// The job `id`, if gq knows it.
    pub fn get(&self, id: u32) -> Result<Option<Entry>> {
        let entry = |record: Record, alive| Entry {
            state: record.state(alive),
            log: record.background.then(|| self.log_path(id)),
            record,
        };
        // A job that ends writes its history first, then removes its record,
        // and only then releases its lock. So look in the opposite order.
        let record = record::read(&self.record_path(id))?;
        if self.is_alive(id)
            && let Some(record) = record
        {
            return Ok(Some(entry(record, true)));
        }
        if let Some(record) = record::read(&self.history_path(id))? {
            return Ok(Some(entry(record, false)));
        }
        Ok(record
            .filter(|record| !record.is_leftover() && self.record_path(id).exists())
            .map(|record| entry(record, false)))
    }

    /// All records of jobs that have not ended, including killed ones.
    fn records(&self) -> Result<Vec<Record>> {
        let ids = self.ids("queue")?.into_iter();
        // A job may end after the directory was listed.
        Ok(ids
            .filter_map(|id| skip_unreadable(record::read(&self.record_path(id))))
            .collect())
    }

    /// The ids of the records in `directory`, in no particular order.
    fn ids(&self, directory: &str) -> Result<Vec<u32>> {
        let directory = self.state.join(directory);
        let id = |entry: io::Result<DirEntry>| {
            let path = entry?.path();
            let name = path.file_stem().filter(|_| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            });
            Ok(name.and_then(|name| name.to_str()?.parse().ok()))
        };
        match fs::read_dir(&directory) {
            Ok(entries) => entries.filter_map(|entry| id(entry).transpose()).collect(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err),
        }
        .with_context(|| format!("cannot read the job queue {}", directory.display()))
    }

    /// Notes that the job `id` was cancelled, if its gq process cannot do so.
    pub fn note_cancel(&self, id: u32) -> Result<()> {
        let path = self.record_path(id);
        let Some(mut record) = record::read(&path)? else {
            return Ok(());
        };
        record.cancelled = true;
        record::write(&path, &serde_json::to_string(&record)?)
    }

    /// The processes that keep the job `id` alive.
    pub fn holders(&self, id: u32) -> Vec<Process> {
        Process::holding(&self.lock_path(id))
    }

    /// The gq processes that look after background jobs other than `id`.
    pub fn background_jobs(&self, id: u32) -> Vec<Process> {
        let mut records = self.records().unwrap_or_default();
        records.retain(|record| record.background && record.id != id);
        records.iter().map(|record| record.gq).collect()
    }

    /// Whether a job's gq process, or the command it started, still runs.
    pub fn is_alive(&self, id: u32) -> bool {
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
        let mut ids = self.ids("history").unwrap_or_default();
        ids.retain(|&id| !self.log_path(id).exists());
        ids.sort_unstable();
        ids.truncate(ids.len().saturating_sub(FOREGROUND_HISTORY));
        if ids.is_empty() {
            return;
        }
        let needed = self.needed();
        for id in ids.into_iter().filter(|id| !needed.contains(id)) {
            record::remove(&self.history_path(id));
        }
    }

    /// The jobs that others wait for. How they ended still matters.
    pub fn needed(&self) -> BTreeSet<u32> {
        let mut records = self.records().unwrap_or_default();
        records.retain(|record| self.is_alive(record.id));
        records.into_iter().flat_map(|job| job.after).collect()
    }

    /// Removes everything about a job that has ended.
    pub fn forget(&self, id: u32) {
        record::remove(&self.log_path(id));
        record::remove(&self.lock_path(id));
        record::remove(&self.record_path(id));
        record::remove(&self.history_path(id));
    }
}

/// Skips a job whose record cannot be read, so that it does not hide the
/// others.
fn skip_unreadable<T>(result: Result<Option<T>>) -> Option<T> {
    result.unwrap_or_else(|err| {
        log::warn!("ignoring a job record: {err:#}");
        None
    })
}

/// The queue while no other gq process can change it.
pub struct Locked<'queue> {
    queue: &'queue Queue,
    _lock: File,
}

impl Locked<'_> {
    /// Reserves `gpus` for `job` until it ends, and lets the next one decide.
    pub fn start(self, job: &mut Job, gpus: Vec<usize>) -> Result<()> {
        job.start(gpus)?;
        let queue = self.queue;
        drop(self);
        queue.wake();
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
        record::write(&path, &id.to_string())?;
        Ok(id)
    }
}
