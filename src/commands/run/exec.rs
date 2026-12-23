//! Child process execution with reserved GPU environment and signal forwarding.

use std::{
    fs::File,
    io::{self, Read},
    os::unix::{net::UnixStream, process::ExitStatusExt},
    path::Path,
    process::{Child, Command, ExitCode, ExitStatus},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    process::{Pid, Signal, getpgrp, kill_process},
    termios::tcgetpgrp,
};
use signal_hook::{
    consts::signal::{SIGCHLD, SIGHUP, SIGINT, SIGTERM},
    low_level::pipe,
};

use crate::{commands::Exit, queue::Job};

/// How often a running job shows that its lock file is not a leftover.
const REFRESH: Duration = Duration::from_secs(3600);

/// Makes CUDA number the cards the way `nvidia-smi` does. By default CUDA puts
/// the fastest card first, so on a host with mixed cards the same index can
/// name a different card.
pub const DEVICE_ORDER: (&str, &str) = ("CUDA_DEVICE_ORDER", "PCI_BUS_ID");

/// ENOEXEC, the same number on every unix platform gq runs on.
const ENOEXEC: i32 = 8;

/// SIGHUP/SIGINT/SIGTERM captured into one flag. Process-global: install once.
pub struct Signals {
    flag: Arc<AtomicUsize>,
    /// Becomes readable with every handled signal, so one that lands just
    /// before a wait still ends it.
    wakeups: UnixStream,
}

impl Signals {
    /// Installs handlers for SIGHUP, SIGINT, SIGTERM, and SIGCHLD. The last one
    /// only wakes up a waiting `gq`.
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
        for signal in [SIGHUP, SIGINT, SIGTERM] {
            let value = usize::try_from(signal)
                .with_context(|| format!("invalid signal number {signal}"))?;
            signal_hook::flag::register_usize(signal, Arc::clone(&flag), value)
                .with_context(|| format!("cannot install handler for signal {signal}"))?;
        }
        for signal in [SIGHUP, SIGINT, SIGTERM, SIGCHLD] {
            sender
                .try_clone()
                .and_then(|sender| pipe::register(signal, sender))
                .with_context(|| format!("cannot install handler for signal {signal}"))?;
        }
        Ok(Self { flag, wakeups })
    }

    /// Takes and clears the pending signal, if any.
    pub fn take(&self) -> Option<i32> {
        let raw = self.flag.swap(0, Ordering::SeqCst);
        i32::try_from(raw).ok().filter(|&signal| signal != 0)
    }

    /// Sleeps for `duration`, returning early on SIGHUP, SIGINT, or SIGTERM.
    pub fn sleep(&self, duration: Duration) -> Option<i32> {
        let deadline = Instant::now() + duration;
        loop {
            if let Some(signal) = self.take() {
                return Some(signal);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            self.wait(Some(left));
        }
    }

    /// Waits until any handled signal arrives, for at most `timeout`.
    fn wait(&self, timeout: Option<Duration>) {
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

/// Runs `command` on the cards of `job`, with inherited stdio.
///
/// `CUDA_VISIBLE_DEVICES` and `GQ_CARDS` are always set to the ascending card
/// list, and `CUDA_DEVICE_ORDER` to the order those indices refer to,
/// overriding whatever `env` says.
///
/// # Errors
///
/// An empty command, a spawn failure other than a missing or non-executable
/// program, or an error from `wait`.
pub fn run(
    command: &[String],
    dir: Option<&Path>,
    env: &[(String, String)],
    job: &Job,
    signals: &Signals,
) -> Result<Exit> {
    let mut prepared = prepare(command, dir, env, job.gpus())?;
    match job.spawn(&mut prepared) {
        Ok(child) => supervise(child, job, signals)
            .with_context(|| format!("cannot wait for `{}`", command[0])),
        Err(err) => start_failure(&command[0], dir, err),
    }
}

/// Reports why `program` did not start, with the exit code a shell would use.
fn start_failure(program: &str, dir: Option<&Path>, err: io::Error) -> Result<Exit> {
    if err.raw_os_error() == Some(ENOEXEC) {
        log::error!("cannot start `{program}`: {err}; the file is not an executable format");
        return Ok(Exit::Code(ExitCode::from(126)));
    }
    if err.kind() == io::ErrorKind::NotFound
        && let Some(dir) = dir
        && !dir.is_dir()
    {
        log::error!(
            "cannot start `{program}`: working directory {} disappeared: {err}",
            dir.display()
        );
        return Ok(Exit::Code(ExitCode::from(1)));
    }
    let code = match err.kind() {
        io::ErrorKind::NotFound => 127,
        io::ErrorKind::PermissionDenied => 126,
        _ => return Err(err).with_context(|| format!("cannot start `{program}`")),
    };
    log::error!("cannot start `{program}`: {err}");
    Ok(Exit::Code(ExitCode::from(code)))
}

/// Forwards signals to the job's command until it ends.
fn supervise(mut child: Child, job: &Job, signals: &Signals) -> io::Result<Exit> {
    let mut forwarded = None;
    let mut refreshed = Instant::now();
    let status = loop {
        // Reap first: this shrinks the signal-vs-exit race window in which a
        // forwarded signal could turn the child's own code into 128+n. It
        // does not eliminate it: a signal can still hit a zombie between this
        // try_wait and the kill below.
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if let Some(signal) = signals.take() {
            note_forwarded(&child, signal, &mut forwarded);
        }
        if refreshed.elapsed() >= REFRESH {
            job.refresh();
            refreshed = Instant::now();
        }
        signals.wait(Some(REFRESH));
    };

    Ok(forwarded.map_or_else(|| exit_from_status(status), signal_exit))
}

/// Maps a signalled process to the conventional 128+signal exit status.
#[must_use]
pub fn signal_exit(signal: i32) -> Exit {
    let Ok(signal) = u8::try_from(signal) else {
        return Exit::Code(ExitCode::from(1));
    };
    Exit::Code(ExitCode::from(signal.saturating_add(128)))
}

fn exit_from_status(status: ExitStatus) -> Exit {
    status.code().map_or_else(
        || signal_exit(status.signal().unwrap_or(0)),
        |code| Exit::Code(ExitCode::from(u8::try_from(code).unwrap_or(1))),
    )
}

fn prepare(
    command: &[String],
    dir: Option<&Path>,
    env: &[(String, String)],
    cards: &[usize],
) -> Result<Command> {
    let Some(program) = command.first() else {
        bail!("no command to run");
    };
    let mut cmd = Command::new(program);
    cmd.args(&command[1..])
        .envs(env.iter().map(|(key, value)| (key, value)));
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    let mut cards = cards.to_vec();
    cards.sort_unstable();
    let joined = cards
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(",");
    cmd.env(DEVICE_ORDER.0, DEVICE_ORDER.1)
        .env("CUDA_VISIBLE_DEVICES", &joined)
        .env("GQ_CARDS", &joined);
    Ok(cmd)
}

fn note_forwarded(child: &Child, signal: i32, first: &mut Option<i32>) {
    if signal == SIGINT && in_foreground() {
        // This is a Ctrl-C, and the terminal has interrupted the command too.
        // A second SIGINT would turn a graceful stop into a forced one.
        return;
    }
    if forward(child, signal) {
        first.get_or_insert(signal);
    }
}

/// Whether gq's process group, which the command shares, owns the terminal.
fn in_foreground() -> bool {
    File::open("/dev/tty")
        .is_ok_and(|terminal| tcgetpgrp(&terminal).is_ok_and(|group| group == getpgrp()))
}

/// Forwards `signal` to `child`; returns whether the kernel accepted it.
fn forward(child: &Child, raw: i32) -> bool {
    let Some(signal) = Signal::from_named_raw(raw) else {
        log::warn!(
            "cannot forward unknown signal {raw} to child {}",
            child.id()
        );
        return false;
    };
    match kill_process(Pid::from_child(child), signal) {
        Ok(()) => true,
        Err(err) => {
            log::warn!("cannot forward signal {raw} to child {}: {err}", child.id());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsStr,
        fs,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos());
        std::env::temp_dir().join(format!("gq-exec-{}-{nanos}-{name}", std::process::id()))
    }

    #[test]
    fn prepares_command_with_reserved_gpu_env_and_cwd() -> Result<()> {
        let dir = Path::new("/tmp");
        let env = vec![
            ("FOO".to_owned(), "bar".to_owned()),
            ("CUDA_VISIBLE_DEVICES".to_owned(), "0".to_owned()),
            ("GQ_CARDS".to_owned(), "9".to_owned()),
            ("CUDA_DEVICE_ORDER".to_owned(), "FASTEST_FIRST".to_owned()),
        ];
        let cmd = prepare(
            &["prog".to_owned(), "--flag".to_owned()],
            Some(dir),
            &env,
            &[5, 3],
        )?;

        assert_eq!(cmd.get_program(), OsStr::new("prog"));
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), [OsStr::new("--flag")]);
        assert_eq!(cmd.get_current_dir(), Some(dir));

        let value = |key: &str| {
            cmd.get_envs()
                .find(|(name, _)| *name == OsStr::new(key))
                .and_then(|(_, value)| value)
                .map(|value| value.to_string_lossy().into_owned())
        };
        assert_eq!(value("FOO").as_deref(), Some("bar"));
        assert_eq!(value("CUDA_VISIBLE_DEVICES").as_deref(), Some("3,5"));
        assert_eq!(value("GQ_CARDS").as_deref(), Some("3,5"));
        assert_eq!(value("CUDA_DEVICE_ORDER").as_deref(), Some("PCI_BUS_ID"));
        Ok(())
    }

    /// The exit code for a program that must not start.
    fn failed_start(program: &str, dir: Option<&Path>) -> Result<ExitCode> {
        match prepare(&[program.to_owned()], dir, &[], &[])?.spawn() {
            Ok(mut child) => bail!("{program} started and ended with {}", child.wait()?),
            Err(err) => Ok(start_failure(program, dir, err)?.code()),
        }
    }

    #[test]
    fn maps_the_status_of_a_finished_child() -> Result<()> {
        for (script, code) in [("exit 0", 0), ("exit 42", 42), ("kill -9 $$", 137)] {
            let status = Command::new("/bin/sh").args(["-c", script]).status()?;
            assert_eq!(
                exit_from_status(status).code(),
                ExitCode::from(code),
                "{script}"
            );
        }
        Ok(())
    }

    #[test]
    fn maps_missing_program_to_127() -> Result<()> {
        let code = failed_start("gq-definitely-not-a-real-program", None)?;
        assert_eq!(code, ExitCode::from(127));
        Ok(())
    }

    #[test]
    fn maps_permission_denied_to_126() -> Result<()> {
        let path = temp_path("no-exec");
        fs::write(&path, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;

        let code = failed_start(&path.to_string_lossy(), None);

        fs::remove_file(&path)?;
        assert_eq!(code?, ExitCode::from(126));
        Ok(())
    }

    #[test]
    fn maps_exec_format_error_to_126() -> Result<()> {
        let path = temp_path("bad-format");
        fs::write(&path, "not an executable format\n")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;

        let code = failed_start(&path.to_string_lossy(), None);

        fs::remove_file(&path)?;
        assert_eq!(code?, ExitCode::from(126));
        Ok(())
    }

    #[test]
    fn maps_missing_working_directory_to_1() -> Result<()> {
        let code = failed_start("true", Some(&temp_path("missing-dir")))?;
        assert_eq!(code, ExitCode::from(1));
        Ok(())
    }

    #[test]
    fn a_finished_child_does_not_cut_a_sleep_short() -> Result<()> {
        let signals = Signals::install()?;
        let start = Instant::now();
        // Every probe ends with a SIGCHLD, before and during the sleep.
        Command::new("true").status()?;
        let mut late = Command::new("sleep").arg("0.05").spawn()?;
        assert_eq!(signals.sleep(Duration::from_millis(200)), None);
        assert!(start.elapsed() >= Duration::from_millis(200));
        late.wait()?;
        Ok(())
    }

    #[test]
    fn signal_exit_adds_128() {
        assert_eq!(signal_exit(SIGTERM).code(), ExitCode::from(143));
        assert_eq!(signal_exit(SIGINT).code(), ExitCode::from(130));
    }
}
