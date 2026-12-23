//! Waits until jobs have ended.

use std::{env, thread, time::Duration};

use anyhow::Result;

use super::{Exit, status};
use crate::{
    options::cli::Wait,
    queue::{Queue, State},
};

/// How often to look whether a job has ended.
const INTERVAL: Duration = Duration::from_millis(200);

/// The exit code for a job whose own exit code nobody knows.
const UNKNOWN: u8 = 1;

impl Wait {
    pub fn execute(&self) -> Result<Exit> {
        let queue = Queue::find()?;
        let jobs = if self.jobs.is_empty() {
            // A job that waits for itself would wait forever.
            let own = env::var("GQ_JOB_ID").ok().and_then(|id| id.parse().ok());
            let mut jobs = queue.all()?;
            jobs.retain(|job| {
                matches!(job.state, State::Waiting | State::Running) && Some(job.record.id) != own
            });
            jobs
        } else {
            queue.select(&self.jobs)?
        };
        let mut left = jobs.iter().map(|job| job.record.id).collect::<Vec<_>>();
        let mut exit = Exit::OK;
        loop {
            for entry in status::take_ended(&queue, &mut left) {
                let ended = entry.and_then(|entry| entry.record.ended);
                let code = ended.map_or(UNKNOWN, |ending| ending.code);
                if exit.code == 0 {
                    exit = Exit::code(code);
                }
            }
            if left.is_empty() {
                return Ok(exit);
            }
            thread::sleep(INTERVAL);
        }
    }
}
