//! Select, wait to obtain, and execute commands smartly

pub(super) mod exec;
mod selection;
pub(super) mod signals;
pub(super) mod stop;
pub(super) mod turn;

use std::{env, iter};

use anyhow::Result;
use itertools::Itertools;

use self::{
    signals::Signals,
    turn::{Otherwise, Turn},
};
use super::{Exit, USAGE_ERROR, notice};
use crate::{
    data::AllUsage,
    options::{
        cli::{Request, Run},
        select::Strategy,
    },
    queue::Queue,
};

impl Run {
    /// Waits for cards, then runs the command on them.
    pub fn execute(&self) -> Result<Exit> {
        let request = &self.request;
        if !self.dry_run && request.execute.command.is_empty() {
            let problem = "no command to run; pass it after `--` or use --dry-run";
            return Ok(Exit::because(USAGE_ERROR, problem));
        }
        if let Some(problem) = request.problem() {
            return Ok(Exit::because(USAGE_ERROR, problem));
        }
        request.warn_contradictions();
        let signals = Signals::install()?;
        let otherwise = if self.no_wait {
            Otherwise::GiveUp
        } else {
            Otherwise::Announce
        };
        let mut turn = Turn::new(request, &signals, otherwise);
        if self.dry_run {
            return turn.preview(&Queue::find()?);
        }
        let args = env::args_os()
            .skip(1)
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let queue = Queue::open()?;
        let after = queue.prerequisites(&request.wait.after)?;
        let mut job = queue.submit(args, false, after)?;
        let waited = turn.wait(&mut job)?;
        let started = waited.is_none();
        let exit = match waited {
            Some(exit) => exit,
            None => exec::run(&request.execute, &mut job, &signals)?,
        };
        if signals.cancelled() {
            notice!("job {} was cancelled", job.id());
        }
        if started && let Err(error) = job.end(exit.code, exit.reason.clone()) {
            // The command ran, so its exit code matters more.
            log::warn!("{error:#}");
        }
        Ok(exit)
    }
}

impl Request {
    /// Checks the request before any probe; returns a user-facing problem.
    pub(super) fn problem(&self) -> Option<String> {
        if self.execute.command.first().is_some_and(String::is_empty) {
            return Some("the command's program name must not be empty".to_owned());
        }
        if let Some(dir) = &self.execute.dir
            && !dir.is_dir()
        {
            return Some(format!(
                "--dir {} is not a directory; pass an existing directory",
                dir.display()
            ));
        }
        for (key, value) in &self.execute.env {
            if ["CUDA_VISIBLE_DEVICES", "GQ_CARDS", "GQ_JOB_ID"].contains(&key.as_str()) {
                return Some(format!(
                    "--env {key} is reserved: gq sets it for the command, remove it"
                ));
            }
            let (order, by_bus_id) = exec::DEVICE_ORDER;
            if key == order && value != by_bus_id {
                return Some(format!(
                    "--env {order}={value} would renumber the selected cards: gq uses \
                     nvidia-smi's order, {by_bus_id}; remove it"
                ));
            }
        }
        None
    }

    /// Describes why the present cards can never satisfy the request.
    pub(super) fn shortfall(&self, usage: &AllUsage) -> Option<String> {
        let count = self.select.count();
        let candidates = self.candidates(usage).len();
        if candidates >= count {
            return None;
        }
        let totals = usage.iter().map(|(_, stats)| stats.memory_total_mib);
        let largest = totals.fold(0.0, f64::max);
        for (option, size) in self.sizes() {
            let size = size.mib(largest);
            if size > largest {
                return Some(format!(
                    "{option} asks for {size:.0} MiB, but the largest GPU has {largest:.0} MiB"
                ));
            }
        }
        let present = usage.iter().map(|(index, _)| index).collect::<Vec<_>>();
        let sizes = self.sizes().map(|(option, _)| option);
        let ranges = self.filter.has_index_filter();
        if candidates == 0 {
            let options = sizes
                .chain(ranges.then_some("--include/--exclude"))
                .join(", ");
            return Some(format!(
                "no GPUs match the filter; present: {present:?}; check {options}"
            ));
        }
        let mut hint = format!("lower {}", iter::once("-k").chain(sizes).join(" or "));
        if ranges {
            hint.push_str(" or widen --include/--exclude");
        }
        Some(format!(
            "requested {count} GPUs, but at most {candidates} can be used; {hint} \
             (present: {present:?})"
        ))
    }

    /// Warns about options that cannot work well together.
    pub(super) fn warn_contradictions(&self) {
        let time = self.filter.probe_time().as_secs();
        if self.wait.timeout > 0 && time >= self.wait.timeout {
            log::warn!(
                "`--probe-count {}` takes at least {time}s, which does not fit in `--timeout {}`; \
                 raise --timeout, or lower --probe-count or --probe-interval",
                self.filter.probe_count,
                self.wait.timeout
            );
        }
        if matches!(self.select.strategy, Strategy::TopologyAware) && self.select.count == 1 {
            log::warn!(
                "`--strategy topology-aware` has no effect with `-k 1`; selecting the first idle \
                 GPU (use `-k 2` or more, or `--strategy first`)"
            );
        }
    }
}

/// Names jobs in a sentence: `job 3` or `jobs 3,5`.
pub(super) fn name_jobs(jobs: &[u32]) -> String {
    let plural = if jobs.len() == 1 { "" } else { "s" };
    format!("job{plural} {}", jobs.iter().join(","))
}

/// Formats cards as a comma-separated list.
fn join_cards(cards: &[usize]) -> String {
    cards.iter().join(",")
}

/// Names cards in a sentence: `GPU 0` or `GPUs 0,1`.
pub(super) fn name_cards(cards: &[usize]) -> String {
    let plural = if cards.len() == 1 { "" } else { "s" };
    format!("GPU{plural} {}", join_cards(cards))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_cards_formats_a_comma_separated_list() {
        assert_eq!(join_cards(&[1, 2, 3]), "1,2,3");
        assert_eq!(name_cards(&[1, 2]), "GPUs 1,2");
        assert_eq!(name_cards(&[0]), "GPU 0");
        assert_eq!(name_jobs(&[3]), "job 3");
        assert_eq!(name_jobs(&[3, 5]), "jobs 3,5");
    }
}
