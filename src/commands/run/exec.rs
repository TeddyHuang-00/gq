//! Child process execution with reserved GPU environment and signal forwarding.

use std::{
    env,
    fs::File,
    io,
    os::unix::process::ExitStatusExt,
    path::Path,
    process::{Child, Command, ExitStatus},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use rustix::{
    process::{Pid, Signal, WaitOptions, getpgrp, getpid, kill_process, set_child_subreaper, wait},
    termios::tcgetpgrp,
};
use signal_hook::consts::signal::{SIGINT, SIGTERM};

use super::{
    signals::{CANCEL, KILL, Signals},
    stop::{GRACE, ask, stop},
};
use crate::{
    commands::{Exit, add::SUPERVISE, notice},
    options::cli::Execute,
    process::Process,
    queue::{Job, REFRESH},
};

/// Makes CUDA number the cards the way `nvidia-smi` does. By default CUDA puts
/// the fastest card first, so on a host with mixed cards the same index can
/// name a different card.
pub const DEVICE_ORDER: (&str, &str) = ("CUDA_DEVICE_ORDER", "PCI_BUS_ID");

/// ENOEXEC, the same number on every unix platform gq runs on.
const ENOEXEC: i32 = 8;

/// Runs a command on the cards of `job`, with inherited stdio.
///
/// `CUDA_VISIBLE_DEVICES` and `GQ_CARDS` are always set to the ascending card
/// list, `CUDA_DEVICE_ORDER` to the order those indices refer to, and
/// `GQ_JOB_ID` to the job, overriding whatever `execute` says.
///
/// # Errors
///
/// An empty command, a spawn failure other than a missing or non-executable
/// program, or an error from `wait`.
pub fn run(execute: &Execute, job: &mut Job, signals: &Signals) -> Result<Exit> {
    let Execute { dir, env, command } = execute;
    let dir = dir.as_deref();
    let mut prepared = prepare(command, dir, env, job.gpus())?;
    prepared
        .env("GQ_JOB_ID", job.id().to_string())
        .env_remove(SUPERVISE);
    let unbuffered = "PYTHONUNBUFFERED";
    if job.is_background()
        && env::var_os(unbuffered).is_none()
        && !env.iter().any(|(key, _)| key == unbuffered)
    {
        // Python holds back output that goes to a file, so the log would look
        // dead for minutes and miss the last lines of a killed job.
        prepared.env(unbuffered, "1");
    }
    // Whatever the command leaves behind becomes a child of this process
    // instead of getting lost.
    set_child_subreaper(Some(getpid())).context("cannot adopt processes")?;
    match job.spawn(&mut prepared) {
        Ok(child) => supervise(&child, job, signals)
            .with_context(|| format!("cannot wait for `{}`", command[0])),
        Err(err) => start_failure(&command[0], dir, err),
    }
}

/// Reports why `program` did not start, with the exit code a shell would use.
fn start_failure(program: &str, dir: Option<&Path>, err: io::Error) -> Result<Exit> {
    if err.raw_os_error() == Some(ENOEXEC) {
        return Ok(Exit::because(
            126,
            format!("cannot start `{program}`: {err}; the file is not an executable format"),
        ));
    }
    if err.kind() == io::ErrorKind::NotFound
        && let Some(dir) = dir
        && !dir.is_dir()
    {
        return Ok(Exit::because(
            1,
            format!(
                "cannot start `{program}`: working directory {} disappeared: {err}",
                dir.display()
            ),
        ));
    }
    let code = match err.kind() {
        io::ErrorKind::NotFound => 127,
        io::ErrorKind::PermissionDenied => 126,
        _ => return Err(err).with_context(|| format!("cannot start `{program}`")),
    };
    Ok(Exit::because(
        code,
        format!("cannot start `{program}`: {err}"),
    ))
}

/// Forwards signals to the job's command until it ends.
fn supervise(child: &Child, job: &mut Job, signals: &Signals) -> io::Result<Exit> {
    let mut forwarded = None;
    let mut kill_at: Option<Instant> = None;
    let status = loop {
        // Reap first: this shrinks the signal-vs-exit race window in which a
        // forwarded signal could turn the child's own code into 128+n. It
        // does not eliminate it: a signal can still hit a zombie between this
        // call and the kill below.
        if let Some(status) = reap(child)? {
            break status;
        }
        match signals.take() {
            Some(signal @ (CANCEL | KILL)) => {
                job.cancel();
                let grace = if signal == KILL {
                    Duration::ZERO
                } else {
                    GRACE
                };
                let deadline = Instant::now() + grace;
                kill_at = Some(kill_at.map_or(deadline, |at| at.min(deadline)));
                if let Some(command) = Process::of(child) {
                    // The rest of the job may be needed for a proper end, for
                    // example to save a checkpoint.
                    ask(command);
                }
                forwarded.get_or_insert(SIGTERM);
            }
            Some(signal) => note_forwarded(child, signal, &mut forwarded),
            None => {}
        }
        if kill_at.is_some_and(|at| Instant::now() >= at) {
            stop(|| relatives(job), Instant::now());
        }
        job.refresh();
        signals.wait(Some(
            kill_at.map_or(REFRESH, |at| at.saturating_duration_since(Instant::now())),
        ));
    };
    if job.is_background() || signals.cancelled() {
        stop_leftovers(job, kill_at);
    }
    Ok(forwarded.map_or_else(|| exit_from_status(status), signal_exit))
}

/// Collects ended children until the command is among them.
fn reap(command: &Child) -> io::Result<Option<ExitStatus>> {
    while let Some((pid, status)) = wait(WaitOptions::NOHANG)? {
        if pid == Pid::from_child(command) {
            return Ok(Some(ExitStatus::from_raw(status.as_raw())));
        }
    }
    Ok(None)
}

/// Ends what the command has left behind. It would keep the cards busy, and
/// nobody is there to notice.
fn stop_leftovers(job: &Job, kill_at: Option<Instant>) {
    let left = || {
        // Nobody else collects the status of an adopted child.
        while matches!(wait(WaitOptions::NOHANG), Ok(Some(_))) {}
        relatives(job)
    };
    let count = left().len();
    if count == 0 {
        return;
    }
    if !job.is_cancelled() {
        notice!("stopping processes that the command left behind ({count})");
    }
    if !stop(left, kill_at.unwrap_or_else(|| Instant::now() + GRACE)) {
        log::warn!("cannot stop all processes of the job");
    }
}

/// The processes of `job` other than this one. A job can add others to the
/// queue; those are on their own.
fn relatives(job: &Job) -> Vec<Process> {
    let others = job.queue().background_jobs(job.id());
    Process::current().map_or_else(Vec::new, |this| this.descendants(&others))
}

/// Maps a signalled process to the conventional 128+signal exit status.
#[must_use]
pub fn signal_exit(signal: i32) -> Exit {
    let signal = match signal {
        CANCEL | KILL => SIGTERM,
        signal => signal,
    };
    Exit::code(u8::try_from(signal).map_or(1, |signal| signal.saturating_add(128)))
}

fn exit_from_status(status: ExitStatus) -> Exit {
    status.code().map_or_else(
        || signal_exit(status.signal().unwrap_or(0)),
        |code| Exit::code(u8::try_from(code).unwrap_or(1)),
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
    fn failed_start(program: &str, dir: Option<&Path>) -> Result<u8> {
        match prepare(&[program.to_owned()], dir, &[], &[])?.spawn() {
            Ok(mut child) => bail!("{program} started and ended with {}", child.wait()?),
            Err(err) => Ok(start_failure(program, dir, err)?.code),
        }
    }

    #[test]
    fn maps_the_status_of_a_finished_child() -> Result<()> {
        for (script, code) in [("exit 0", 0), ("exit 42", 42), ("kill -9 $$", 137)] {
            let status = Command::new("/bin/sh").args(["-c", script]).status()?;
            assert_eq!(exit_from_status(status).code, code, "{script}");
        }
        Ok(())
    }

    #[test]
    fn maps_missing_program_to_127() -> Result<()> {
        let code = failed_start("gq-definitely-not-a-real-program", None)?;
        assert_eq!(code, 127);
        Ok(())
    }

    #[test]
    fn maps_permission_denied_to_126() -> Result<()> {
        let path = temp_path("no-exec");
        fs::write(&path, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;

        let code = failed_start(&path.to_string_lossy(), None);

        fs::remove_file(&path)?;
        assert_eq!(code?, 126);
        Ok(())
    }

    #[test]
    fn maps_exec_format_error_to_126() -> Result<()> {
        let path = temp_path("bad-format");
        // If this process wrote the file, a child that a parallel test has just
        // forked could keep it open, and Linux would call it busy.
        let write = "echo 'not an executable format' > \"$0\" && chmod 755 \"$0\"";
        let status = Command::new("sh").args(["-c", write]).arg(&path).status()?;
        assert!(status.success());

        let code = failed_start(&path.to_string_lossy(), None);

        fs::remove_file(&path)?;
        assert_eq!(code?, 126);
        Ok(())
    }

    #[test]
    fn maps_missing_working_directory_to_1() -> Result<()> {
        let code = failed_start("true", Some(&temp_path("missing-dir")))?;
        assert_eq!(code, 1);
        Ok(())
    }

    #[test]
    fn signal_exit_adds_128() {
        assert_eq!(signal_exit(SIGTERM), Exit::code(143));
        assert_eq!(signal_exit(SIGINT), Exit::code(130));
        assert_eq!(signal_exit(CANCEL), Exit::code(143));
    }
}
