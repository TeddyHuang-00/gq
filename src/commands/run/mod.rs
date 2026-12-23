//! Select, wait to obtain, and execute commands smartly

mod exec;
mod selection;
mod signals;
mod turn;

use std::env;

use anyhow::Result;
use itertools::Itertools;

use self::{signals::Signals, turn::Turn};
use super::{Exit, USAGE_ERROR};
use crate::{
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
        let mut turn = Turn::new(request, &signals, self.no_wait);
        if self.dry_run {
            return turn.preview(&Queue::find()?);
        }
        let args = env::args_os()
            .skip(1)
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let mut job = Queue::open()?.submit(args)?;
        if let Some(exit) = turn.wait(&mut job)? {
            return Ok(exit);
        }
        exec::run(&request.execute, &job, &signals)
    }
}

impl Request {
    /// Checks the request before any probe; returns a user-facing problem.
    fn problem(&self) -> Option<String> {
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
            if key == "CUDA_VISIBLE_DEVICES" || key == "GQ_CARDS" {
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

    /// Warns about options that cannot work well together.
    fn warn_contradictions(&self) {
        let sampling = u64::from(self.filter.probe_count - 1);
        if self.wait.timeout > 0 && sampling >= self.wait.timeout {
            log::warn!(
                "`--probe-count {}` cannot fit in `--timeout {}s`; raise --timeout or lower \
                 --probe-count",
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

/// Formats cards as a comma-separated list.
fn join_cards(cards: &[usize]) -> String {
    cards.iter().join(",")
}

/// Names cards in a sentence: `GPU 0` or `GPUs 0,1`.
fn name_cards(cards: &[usize]) -> String {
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
    }
}
