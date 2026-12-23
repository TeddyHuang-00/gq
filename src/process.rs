//! Processes, as seen through `/proc`.

use std::{collections::HashMap, fs, path::Path, process::Child};

use rustix::process::{Pid, Signal, getpid, kill_process};
use serde::{Deserialize, Serialize};

/// A process, told apart from a later one with the same id by its start time.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct Process {
    pid: i32,
    /// When it started, in clock ticks since boot.
    start: u64,
}

impl Process {
    /// The calling process.
    pub fn current() -> Option<Self> {
        Self::with_pid(getpid())
    }

    /// A child of the calling process.
    pub fn of(child: &Child) -> Option<Self> {
        Self::with_pid(Pid::from_child(child))
    }

    fn with_pid(pid: Pid) -> Option<Self> {
        let pid = pid.as_raw_nonzero().get();
        Some(Self {
            pid,
            start: Stat::read(pid)?.start,
        })
    }

    /// The processes that have the file at `path` open, as far as this user is
    /// allowed to know.
    pub fn holding(path: &Path) -> Vec<Self> {
        let holds = |pid: i32| {
            fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|files| {
                files
                    .flatten()
                    .any(|file| fs::read_link(file.path()).is_ok_and(|target| target == path))
            })
        };
        let this = getpid().as_raw_nonzero().get();
        Stat::all()
            .into_iter()
            .filter(|&(pid, _)| pid != this && holds(pid))
            .map(|(pid, stat)| Self {
                pid,
                start: stat.start,
            })
            .collect()
    }

    /// The running processes that this one has started, directly or not,
    /// leaving out `except` and what those have started.
    pub fn descendants(self, except: &[Self]) -> Vec<Self> {
        let mut children: HashMap<i32, Vec<(Self, Stat)>> = HashMap::new();
        for (pid, stat) in Stat::all() {
            let start = stat.start;
            let process = Self { pid, start };
            if !except.contains(&process) {
                children
                    .entry(stat.parent)
                    .or_default()
                    .push((process, stat));
            }
        }
        let mut found = Vec::new();
        let mut parents = vec![self.pid];
        while let Some(parent) = parents.pop() {
            for (process, stat) in children.remove(&parent).unwrap_or_default() {
                parents.push(process.pid);
                if stat.is_running() {
                    found.push(process);
                }
            }
        }
        found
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

    /// Whether the process has not ended yet.
    pub fn is_running(self) -> bool {
        self.stat().is_some_and(|stat| stat.is_running())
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
    parent: i32,
    start: u64,
}

impl Stat {
    /// All processes that exist now, by id.
    fn all() -> Vec<(i32, Self)> {
        fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let pid = entry.ok()?.file_name().to_str()?.parse().ok()?;
                Some((pid, Self::read(pid)?))
            })
            .collect()
    }

    /// An ended process stays around until its parent asks for its status.
    const fn is_running(&self) -> bool {
        !matches!(self.state, 'Z' | 'X')
    }

    fn read(pid: i32) -> Option<Self> {
        Self::parse(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
    }

    /// The second field is the program name in parentheses. It can contain
    /// anything, including spaces and more parentheses.
    fn parse(line: &str) -> Option<Self> {
        let (_, rest) = line.rsplit_once(')')?;
        let mut fields = rest.split_ascii_whitespace();
        let state = fields.next()?.chars().next()?;
        let parent = fields.next()?.parse().ok()?;
        // The start time is field 22, and the parent was field 4.
        let start = fields.nth(17)?.parse().ok()?;
        Some(Self {
            state,
            parent,
            start,
        })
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
                parent: 1,
                start: 98765
            })
        );
        assert_eq!(Stat::parse("42 (a) S 1 2 3"), None);
        assert_eq!(Stat::parse(""), None);
    }

    #[test]
    fn signals_only_the_process_that_was_recorded() -> Result<()> {
        let mut child = Command::new("sleep").arg("30").spawn()?;
        let Process { pid, start } = Process::of(&child).context("no such process")?;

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

    #[test]
    fn finds_whole_families() -> Result<()> {
        let mut child = Command::new("sh")
            .args(["-c", "setsid sh -c 'sleep 30 & wait' & wait"])
            .spawn()?;
        let shell = Process::of(&child).context("no such process")?;
        // The shell, the one in a session of its own, and what that has
        // started.
        let family = || shell.descendants(&[]);
        while family().len() < 2 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let this = Process::current().context("no /proc")?;
        assert!(this.descendants(&[]).contains(&shell));
        assert!(!this.descendants(&[shell]).contains(&shell));

        let relatives = family();
        shell.signal(Signal::KILL);
        child.wait()?;
        assert!(!shell.is_running());
        assert!(relatives.iter().all(|process| process.is_running()));
        for process in relatives {
            process.signal(Signal::KILL);
        }
        Ok(())
    }
}
