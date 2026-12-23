//! Signals that end a wait or are meant for the command.

use std::{
    io::Read,
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
};
use signal_hook::{
    consts::signal::{SIGCHLD, SIGHUP, SIGINT, SIGTERM, SIGURG, SIGUSR1, SIGUSR2},
    low_level::pipe,
};

/// Why a sleep ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wakeup {
    /// The time is over.
    Elapsed,
    /// Another gq process changed the queue.
    Queue,
    /// SIGHUP, SIGINT, SIGTERM, or one from `gq cancel` arrived.
    Stop(i32),
}

/// Sent by `gq cancel`: stop the job.
pub const CANCEL: i32 = SIGUSR1;

/// Sent by `gq cancel --force`: kill the job.
pub const KILL: i32 = SIGUSR2;

/// The signals that end a wait or the job, captured into one flag.
/// Process-global: install once.
pub struct Signals {
    flag: Arc<AtomicUsize>,
    /// Set for good once the job was cancelled.
    cancelled: Arc<AtomicBool>,
    /// Set by SIGURG, which gq processes send each other when a job starts or
    /// ends. By default that signal does nothing, so it can do no harm.
    queue: Arc<AtomicBool>,
    /// Becomes readable with every handled signal, so one that lands just
    /// before a wait still ends it.
    wakeups: UnixStream,
}

impl Signals {
    /// Installs the handlers. The one for SIGCHLD only wakes up a waiting gq.
    ///
    /// # Errors
    ///
    /// Registration failure from the signal-hook registry.
    pub fn install() -> Result<Self> {
        let flag = Arc::new(AtomicUsize::new(0));
        let (wakeups, sender) = UnixStream::pair().context("cannot create a signal pipe")?;
        wakeups
            .set_nonblocking(true)
            .context("cannot set up the signal pipe")?;
        // Actions run in the order they are registered: set the flag, then
        // wake up whoever reads it.
        for signal in [SIGHUP, SIGINT, SIGTERM, CANCEL, KILL] {
            let value = usize::try_from(signal)
                .with_context(|| format!("invalid signal number {signal}"))?;
            signal_hook::flag::register_usize(signal, Arc::clone(&flag), value)
                .with_context(|| format!("cannot install handler for signal {signal}"))?;
        }
        let queue = Arc::new(AtomicBool::new(false));
        signal_hook::flag::register(SIGURG, Arc::clone(&queue))
            .context("cannot install handler for SIGURG")?;
        let cancelled = Arc::new(AtomicBool::new(false));
        for signal in [CANCEL, KILL] {
            signal_hook::flag::register(signal, Arc::clone(&cancelled))
                .with_context(|| format!("cannot install handler for signal {signal}"))?;
        }
        for signal in [SIGHUP, SIGINT, SIGTERM, CANCEL, KILL, SIGURG, SIGCHLD] {
            sender
                .try_clone()
                .and_then(|sender| pipe::register(signal, sender))
                .with_context(|| format!("cannot install handler for signal {signal}"))?;
        }
        Ok(Self {
            flag,
            cancelled,
            queue,
            wakeups,
        })
    }

    /// Whether `gq cancel` has asked for the end of the job.
    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Takes and clears the pending signal, if any.
    pub fn take(&self) -> Option<i32> {
        let raw = self.flag.swap(0, Ordering::SeqCst);
        i32::try_from(raw).ok().filter(|&signal| signal != 0)
    }

    /// Sleeps for `duration`, returning early on a signal that ends the job or
    /// a change in the queue.
    pub fn sleep(&self, duration: Duration) -> Wakeup {
        let deadline = Instant::now() + duration;
        loop {
            if let Some(signal) = self.take() {
                return Wakeup::Stop(signal);
            }
            if self.queue.swap(false, Ordering::SeqCst) {
                return Wakeup::Queue;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Wakeup::Elapsed;
            }
            self.wait(Some(left));
        }
    }

    /// Waits until any handled signal arrives, for at most `timeout`.
    pub fn wait(&self, timeout: Option<Duration>) {
        let timeout = timeout.and_then(|timeout| Timespec::try_from(timeout).ok());
        let mut fds = [PollFd::new(&self.wakeups, PollFlags::IN)];
        match poll(&mut fds, timeout.as_ref()) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(err) => {
                log::debug!("cannot wait for signals: {err}");
                // Callers wait in a loop, so do not return at once.
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        let mut bytes = [0; 64];
        while matches!((&self.wakeups).read(&mut bytes), Ok(1..)) {}
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn a_finished_child_does_not_cut_a_sleep_short() -> Result<()> {
        let signals = Signals::install()?;
        let start = Instant::now();
        // Every probe ends with a SIGCHLD, before and during the sleep.
        Command::new("true").status()?;
        let mut late = Command::new("sleep").arg("0.05").spawn()?;
        assert_eq!(signals.sleep(Duration::from_millis(200)), Wakeup::Elapsed);
        assert!(start.elapsed() >= Duration::from_millis(200));
        late.wait()?;
        Ok(())
    }
}
