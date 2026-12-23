//! Processes, as seen through `/proc`.

use std::fs;

use rustix::process::{Pid, Signal, getpid, kill_process};
use serde::{Deserialize, Serialize};

/// A process, told apart from a later one with the same id by its start time.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Process {
    pid: i32,
    /// When it started, in clock ticks since boot.
    start: u64,
}

impl Process {
    /// The calling process.
    pub fn current() -> Option<Self> {
        let pid = getpid().as_raw_nonzero().get();
        Some(Self {
            pid,
            start: Stat::read(pid)?.start,
        })
    }

    /// Sends `signal`, unless the process is gone.
    pub fn signal(self, signal: Signal) {
        if self.stat().is_some()
            && let Some(pid) = Pid::from_raw(self.pid)
            && let Err(err) = kill_process(pid, signal)
        {
            log::debug!("cannot signal process {}: {err}", self.pid);
        }
    }

    /// Whether the process still exists.
    pub fn is_running(self) -> bool {
        self.stat().is_some()
    }

    /// Whether the process is suspended, for example with Ctrl-Z.
    pub fn is_stopped(self) -> bool {
        self.stat()
            .is_some_and(|stat| matches!(stat.state, 'T' | 't'))
    }

    fn stat(self) -> Option<Stat> {
        Stat::read(self.pid).filter(|stat| stat.start == self.start)
    }
}

/// The used fields of `/proc/<pid>/stat`.
#[derive(Debug, Eq, PartialEq)]
struct Stat {
    state: char,
    start: u64,
}

impl Stat {
    fn read(pid: i32) -> Option<Self> {
        Self::parse(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
    }

    /// The second field is the program name in parentheses. It can contain
    /// anything, including spaces and more parentheses.
    fn parse(line: &str) -> Option<Self> {
        let (_, rest) = line.rsplit_once(')')?;
        let mut fields = rest.split_ascii_whitespace();
        let state = fields.next()?.chars().next()?;
        // The start time is field 22, and `state` was field 3.
        let start = fields.nth(18)?.parse().ok()?;
        Some(Self { state, start })
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use anyhow::{Context, Result};

    use super::*;

    #[test]
    fn stat_parser_survives_odd_program_names() {
        let line = "42 (a) R (b c)) S 1 42 42 0 -1 4194304 1 2 3 4 5 6 7 8 20 0 1 0 98765 10 20";
        assert_eq!(
            Stat::parse(line),
            Some(Stat {
                state: 'S',
                start: 98765
            })
        );
        assert_eq!(Stat::parse("42 (a) S 1 2 3"), None);
        assert_eq!(Stat::parse(""), None);
    }

    #[test]
    fn signals_only_the_process_that_was_recorded() -> Result<()> {
        let mut child = Command::new("sleep").arg("30").spawn()?;
        let pid = i32::try_from(child.id())?;
        let start = Stat::read(pid).context("no such process")?.start;

        Process {
            pid,
            start: start + 1,
        }
        .signal(Signal::KILL);
        assert!(child.try_wait()?.is_none(), "killed a reused pid");

        Process { pid, start }.signal(Signal::KILL);
        assert!(!child.wait()?.success());
        assert!(!Process { pid, start }.is_stopped());
        Ok(())
    }
}
