//! Takes jobs out of the queue and stops running ones.

use std::{
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use itertools::Itertools;
use rustix::process::Signal;

use super::{
    Exit, notice,
    run::stop::{GRACE, stop},
    status,
};
use crate::{
    options::cli::Cancel,
    queue::{Entry, Queue, State},
};

/// How often to look whether the jobs have ended.
const INTERVAL: Duration = Duration::from_millis(20);

/// How long jobs may take to end before it is worth a message.
const PATIENCE: Duration = Duration::from_secs(1);

/// How long to wait for jobs that have been killed.
const LAST: Duration = Duration::from_secs(10);

impl Cancel {
    pub fn execute(&self) -> Result<Exit> {
        let queue = Queue::find()?;
        let entries = if self.all {
            queue.all()?
        } else {
            queue.select(&self.jobs)?
        };
        let (active, ended): (Vec<_>, Vec<_>) = entries
            .into_iter()
            .partition(|entry| matches!(entry.state, State::Waiting | State::Running));
        if !self.all {
            for entry in ended {
                notice!("{}", status::sentence(&queue, entry));
            }
        } else if active.is_empty() {
            notice!("there is nothing to cancel");
        }
        let grace = if self.force { Duration::ZERO } else { GRACE };
        // The last job first, so that none starts because another one ends.
        for entry in active.iter().rev() {
            if entry.record.gq.is_running() {
                let signal = if self.force {
                    Signal::USR2
                } else {
                    Signal::USR1
                };
                entry.record.gq.signal(signal);
                // It may be suspended.
                entry.record.gq.signal(Signal::CONT);
            } else {
                stop_orphan(&queue, entry.record.id, grace);
            }
        }
        Ok(wait(&queue, active, grace))
    }
}

/// Stops a job whose gq process was killed, so that it cannot do that itself.
fn stop_orphan(queue: &Queue, id: u32, grace: Duration) {
    if let Err(err) = queue.note_cancel(id) {
        log::warn!("{err:#}");
    }
    let left = || {
        let holders = queue.holders(id);
        let children = holders.iter().flat_map(|holder| holder.descendants(&[]));
        children.chain(holders.iter().copied()).unique().collect()
    };
    stop(left, Instant::now() + grace);
}

/// Waits until `jobs` have ended.
fn wait(queue: &Queue, mut jobs: Vec<Entry>, grace: Duration) -> Exit {
    let start = Instant::now();
    let mut told = false;
    loop {
        jobs.retain(|job| {
            let id = job.record.id;
            let alive = queue.is_alive(id);
            if !alive {
                match queue.get(id) {
                    Ok(Some(entry)) => notice!("{}", status::sentence(queue, entry)),
                    // A `gq run` that never started its command.
                    _ => notice!("job {id} was cancelled"),
                }
            }
            alive
        });
        if jobs.is_empty() {
            return Exit::OK;
        }
        let ids = || jobs.iter().map(|job| job.record.id).join(",");
        if start.elapsed() >= grace + LAST {
            return Exit::because(1, format!("still running: {}", ids()));
        }
        if !told && start.elapsed() >= PATIENCE && !grace.is_zero() {
            told = true;
            let ids = ids();
            let plural = if jobs.len() == 1 { "" } else { "s" };
            notice!(
                "job{plural} {ids} may take {}s to stop; `gq cancel --force {ids}` does not wait",
                grace.as_secs()
            );
        }
        thread::sleep(INTERVAL);
    }
}
