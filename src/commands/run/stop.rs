//! Ends processes, politely at first.

use std::{
    thread,
    time::{Duration, Instant},
};

use rustix::process::Signal;

use crate::process::Process;

/// How long a job has to end by itself after SIGTERM, for example to save a
/// checkpoint. Slurm waits just as long by default.
pub const GRACE: Duration = Duration::from_secs(30);

/// How long a killed process may take to disappear. It takes longer only if it
/// hangs in the kernel, and then nobody can end it.
const PATIENCE: Duration = Duration::from_secs(5);

/// The longest pause between two looks at the processes.
const LONGEST_PAUSE: Duration = Duration::from_millis(500);

/// Ends the processes that `left` finds until it finds none: with SIGTERM, and
/// from `kill_at` on with SIGKILL. Returns whether it was successful.
pub fn stop(mut left: impl FnMut() -> Vec<Process>, kill_at: Instant) -> bool {
    let mut asked = Vec::new();
    let mut pause = Duration::from_millis(10);
    loop {
        let processes = left();
        if processes.is_empty() {
            return true;
        }
        let now = Instant::now();
        if now >= kill_at + PATIENCE {
            return false;
        }
        for process in processes {
            if now >= kill_at {
                process.signal(Signal::KILL);
            } else if !asked.contains(&process) {
                ask(process);
                asked.push(process);
            }
        }
        thread::sleep(pause);
        pause = (pause * 2).min(LONGEST_PAUSE);
    }
}

/// Asks one process to end. A suspended one only notices once it goes on.
pub fn ask(process: Process) {
    process.signal(Signal::TERM);
    process.signal(Signal::CONT);
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
    };

    use anyhow::{Context, Result};

    use super::*;

    /// Starts a shell that has run `script` up to the word `ready`.
    fn shell(script: &str) -> Result<(std::process::Child, Process)> {
        let mut child = Command::new("sh")
            .args([
                "-c",
                &format!("{script}; echo ready; while :; do sleep 0.01; done"),
            ])
            .stdout(Stdio::piped())
            .spawn()?;
        let mut line = String::new();
        BufReader::new(child.stdout.take().context("no output")?).read_line(&mut line)?;
        let process = Process::of(&child).context("no such process")?;
        Ok((child, process))
    }

    #[test]
    fn kills_only_what_does_not_end_by_itself() -> Result<()> {
        for (script, grace, code) in [
            ("trap 'exit 7' TERM", 60_000, Some(7)),
            ("trap '' TERM", 50, None),
        ] {
            let (mut child, process) = shell(script)?;
            let kill_at = Instant::now() + Duration::from_millis(grace);
            let left = || match child.try_wait() {
                Ok(None) => vec![process],
                _ => Vec::new(),
            };
            assert!(stop(left, kill_at), "{script}");
            assert_eq!(child.wait()?.code(), code, "{script}");
        }
        Ok(())
    }
}
