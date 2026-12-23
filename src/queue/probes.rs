//! What jobs have seen of the cards.
//!
//! Of similar jobs in the queue, only the first one watches the cards. It
//! leaves its probes to the next one, which goes on from there once the first
//! one has started or was cancelled. If every job had to watch the cards from
//! the beginning, jobs would start one by one, even with free cards for all of
//! them.

use std::{collections::BTreeMap, fs, io, path::PathBuf};

use super::{Locked, Queue, record};
use crate::{data::Watcher, options::filter::Filter};

/// The last probes that jobs have left, by filter.
type Probes = BTreeMap<String, Watcher>;

impl Queue {
    fn probes_path(&self) -> PathBuf {
        self.locks.join("probes.json")
    }

    fn probes(&self) -> Probes {
        let path = self.probes_path();
        let probes = match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(io::Error::from),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Probes::new()),
            Err(err) => Err(err),
        };
        probes.unwrap_or_else(|err| {
            log::debug!("ignoring {}: {err}", path.display());
            Probes::new()
        })
    }

    /// Lets `watcher` go on from the last probes of a job with the same
    /// `filter`.
    pub fn take_probes(&self, filter: &Filter, watcher: &mut Watcher) {
        if filter.probe_count > 1
            && let Some(probes) = self.probes().remove(&key(filter))
        {
            watcher.learn(probes);
        }
    }
}

impl Locked<'_> {
    /// Leaves the probes of a job to others with the same `filter`.
    pub fn leave_probes(&self, filter: &Filter, watcher: &Watcher) {
        if filter.probe_count < 2 {
            return;
        }
        let mut probes = self.queue.probes();
        probes.retain(|_, watcher| watcher.is_recent());
        probes.insert(key(filter), watcher.clone());
        let written = serde_json::to_string(&probes)
            .map_err(Into::into)
            .and_then(|text| record::write(&self.queue.probes_path(), &text));
        if let Err(err) = written {
            // The next job has to watch the cards from the beginning.
            log::debug!("{err:#}");
        }
    }
}

fn key(filter: &Filter) -> String {
    format!("{filter:?}")
}
