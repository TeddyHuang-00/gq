//! Queues jobs again that did not succeed.

use std::{collections::BTreeMap, env};

use anyhow::{Context, Result, ensure};

use super::{Exit, add, notice, status};
use crate::{
    data::AllUsage,
    options::cli::Retry,
    queue::{Queue, Record, State},
};

impl Retry {
    pub fn execute(&self) -> Result<Exit> {
        let queue = Queue::open()?;
        let mut jobs = Vec::new();
        for job in queue.select(&self.jobs)? {
            let again = match job.state {
                State::Waiting | State::Running => false,
                State::Done => self.force,
                State::Failed | State::Cancelled | State::Lost => true,
            };
            if again {
                jobs.push(job.record);
            } else {
                notice!("{}", status::sentence(&queue, &job));
            }
        }
        if jobs.is_empty() {
            let problem = "there is nothing to retry; --force also repeats jobs that succeeded";
            return Ok(Exit::because(1, problem));
        }

        // Check all of them first: half a chain of jobs helps nobody.
        let usage = AllUsage::query(1).context("cannot check the requests against the cards")?;
        let mut ids = jobs.iter().map(|job| (job.id, job.id)).collect();
        for job in &jobs {
            let context = || format!("cannot retry job {}", job.id);
            if let Some(exit) = obstacle(&queue, job, &ids, &usage).with_context(context)? {
                let reason = exit.reason.unwrap_or_default();
                return Ok(Exit::because(exit.code, format!("{}: {reason}", context())));
            }
        }
        // A job has a higher id than those that it starts after, so their new
        // ids are known by then.
        for job in jobs {
            enter_directory(&job)?;
            let after = prerequisites(&job, &ids);
            let id = add::enqueue(&queue, job.args, after)?;
            add::report(id, &format!("job {} is queued again as job {id}", job.id));
            ids.insert(job.id, id);
        }
        Ok(Exit::OK)
    }
}

/// Finds what would keep a repetition of `job` from starting.
fn obstacle(
    queue: &Queue,
    job: &Record,
    repeated: &BTreeMap<u32, u32>,
    usage: &AllUsage,
) -> Result<Option<Exit>> {
    let words = || job.args.iter().chain(&job.dir);
    ensure!(
        !words().any(|word| word.contains(char::REPLACEMENT_CHARACTER)),
        "its command is not valid UTF-8"
    );
    enter_directory(job)?;
    let mut after = prerequisites(job, repeated);
    after.retain(|id| !repeated.contains_key(id));
    queue.check_prerequisites(&after)?;
    let request = job.request().context("another version of gq has made it")?;
    Ok(add::mistake(&request).or_else(|| add::shortage(&request, usage)))
}

/// Goes to where the job comes from, as its command can have relative paths.
fn enter_directory(job: &Record) -> Result<()> {
    let dir = job.dir.as_ref().context("nobody knows its directory")?;
    env::set_current_dir(dir).with_context(|| format!("cannot change the directory to {dir}"))
}

/// The jobs that have to succeed before a repetition of `job`, given the new
/// ids of those that are `repeated` too.
fn prerequisites(job: &Record, repeated: &BTreeMap<u32, u32>) -> Vec<u32> {
    let new = |id: &u32| match repeated.get(id) {
        Some(&new) => Some(new),
        // That one has succeeded, or this job would not have started.
        None if job.started.is_some() => None,
        None => Some(*id),
    };
    job.after.iter().filter_map(new).collect()
}
