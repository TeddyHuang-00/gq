//! Forgets jobs that have ended.

use anyhow::Result;

use super::{Exit, notice, status};
use crate::{
    options::cli::Clean,
    queue::{Queue, State},
};

impl Clean {
    pub fn execute(&self) -> Result<Exit> {
        let queue = Queue::find()?;
        let jobs = if self.all {
            queue.all()?
        } else {
            queue.select(&self.jobs)?
        };
        let needed = queue.needed();
        let mut forgotten = Vec::new();
        for job in jobs {
            let id = job.record.id;
            if matches!(job.state, State::Waiting | State::Running) {
                if !self.all {
                    notice!("{}", status::sentence(&queue, &job));
                }
            } else if needed.contains(&id) {
                notice!("job {id} is still needed by one that starts after it");
            } else {
                queue.forget(id);
                forgotten.push(id);
            }
        }
        match forgotten.as_slice() {
            [] => notice!("there is nothing to clean up"),
            [id] => notice!("removed job {id}"),
            _ => notice!("removed {} jobs", forgotten.len()),
        }
        Ok(Exit::OK)
    }
}
