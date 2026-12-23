//! Shared harness for the `gq run` end-to-end tests.
//!
//! Every test owns a private temporary directory and stub, so tests never touch
//! a real GPU or each other.

#![allow(dead_code)] // each test crate uses only part of the harness

use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use rustix::{
    process::{Pid, Signal, kill_process},
    pty::{OpenptFlags, grantpt, ioctl_tiocgptpeer, openpt, unlockpt},
};
use serde_json::Value;

/// Idle card memory columns: 5 MiB used, below the default 100 MiB threshold.
const IDLE: &str = ", 49140 MiB, 48536 MiB, 5 MiB, 0 %";
/// Busy card memory columns: 1024 MiB used, above the default threshold.
const BUSY: &str = ", 49140 MiB, 48116 MiB, 1024 MiB, 0 %";

/// UUID the stub reports for card `index`.
pub fn gpu_uuid(index: usize) -> String {
    format!("GPU-{index:08x}-0000-0000-0000-000000000000")
}

/// One usage row for card `index`, with the UUID column the probe expects.
fn usage_row(index: usize, busy: bool) -> String {
    format!(
        "{index}, {}{}",
        gpu_uuid(index),
        if busy { BUSY } else { IDLE }
    )
}

/// A per-test temporary directory. On drop, it ends the jobs of the test and
/// removes itself.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(label: &str) -> Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let path =
            std::env::temp_dir().join(format!("gq-cli-{}-{nanos}-{label}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if self.path.join("state").exists() {
            let stub = self.path.join("nvidia-smi");
            let _ = run(&stub, &["cancel", "--all", "--force"]);
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Writes an executable `nvidia-smi` stub reporting `cards` and `topo` rows.
pub fn write_stub(dir: &TempDir, cards: &[(usize, bool)], topo: &[&str]) -> Result<PathBuf> {
    write_app_stub(dir, cards, topo, "")
}

/// Like [`write_stub`], but the compute-apps query prints `apps` and exits 0.
///
/// `apps` is shell code, so it can refer to `$PPID` to report an app owned by
/// the running `gq` process.
pub fn write_app_stub(
    dir: &TempDir,
    cards: &[(usize, bool)],
    topo: &[&str],
    apps: &str,
) -> Result<PathBuf> {
    let usage = cards
        .iter()
        .map(|&(index, busy)| usage_row(index, busy))
        .collect::<Vec<_>>();
    let mut script = String::from("#!/bin/sh\ncase \" $* \" in\n  *\" topo \"*)\n");
    script.push_str(&printf_lines(topo.iter().copied()));
    script.push_str("    ;;\n  *\"--query-compute-apps\"*)\n");
    script.push_str(apps);
    script.push_str("    ;;\n  *)\n");
    script.push_str(&printf_lines(usage.iter().map(String::as_str)));
    script.push_str("    ;;\nesac\n");
    install(&dir.path().join("nvidia-smi"), &script)
}

/// Makes the first card of a stub a smaller one, with 24 GiB instead of 48.
pub fn shrink_first_card(stub: &Path) -> Result<()> {
    let (large, small) = ("49140 MiB, 48536 MiB", "24564 MiB, 23960 MiB");
    let script = fs::read_to_string(stub)?;
    ensure!(script.contains(large), "unexpected stub: {script}");
    install(stub, &script.replacen(large, small, 1)).map(drop)
}

/// Writes a stub that reports `cards` but fails `topo -m`.
pub fn write_failing_topo_stub(dir: &TempDir, cards: &[(usize, bool)]) -> Result<PathBuf> {
    let usage = cards
        .iter()
        .map(|&(index, busy)| usage_row(index, busy))
        .collect::<Vec<_>>();
    let mut script = String::from(
        "#!/bin/sh\ncase \" $* \" in\n  *\" topo \"*)\n    echo 'topo failed' >&2\n    exit 1\n    ;;\n  *\"--query-compute-apps\"*)\n    ;;\n  *)\n",
    );
    script.push_str(&printf_lines(usage.iter().map(String::as_str)));
    script.push_str("    ;;\nesac\n");
    install(&dir.path().join("nvidia-smi"), &script)
}

/// Writes a stub whose usage answer is delayed, to exercise probe bounds.
pub fn write_slow_stub(dir: &TempDir, seconds: u64) -> Result<PathBuf> {
    let script = format!(
        "#!/bin/sh\nsleep {seconds}\nprintf '%s\\n' '{}'\n",
        usage_row(0, false)
    );
    install(&dir.path().join("nvidia-smi"), &script)
}

/// Puts an executable `script` at `path`, in place of any that may be running.
///
/// Another process writes it. A child that a parallel test has just forked
/// would otherwise keep it open for writing, and Linux runs no such file.
fn install(path: &Path, script: &str) -> Result<PathBuf> {
    let write = r#"printf %s "$2" > "$1.new" && chmod 755 "$1.new" && mv "$1.new" "$1""#;
    let status = Command::new("sh")
        .args(["-c", write, "sh"])
        .arg(path)
        .arg(script)
        .status()?;
    ensure!(status.success(), "cannot write {}", path.display());
    Ok(path.to_owned())
}

fn printf_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> String {
    use std::fmt::Write as _;

    let mut script = String::from("    printf '%s\\n'");
    for line in lines {
        let _ = write!(script, " '{line}'");
    }
    script.push('\n');
    script
}

/// Returns the per-test config root, next to the stub.
pub fn config_home(stub: &Path) -> PathBuf {
    stub.parent().map_or_else(
        || std::env::temp_dir().join("gq-test-config"),
        |parent| parent.join("config"),
    )
}

/// Builds a `gq` invocation wired to this test's stub, with a job queue of its
/// own.
pub fn gq(stub: &Path) -> Command {
    let config_home = config_home(stub);
    fs::create_dir_all(&config_home)
        .unwrap_or_else(|error| panic!("cannot create {}: {error}", config_home.display()));
    let mut command = Command::new(env!("CARGO_BIN_EXE_gq"));
    command
        .env("GQ_NVIDIA_SMI", stub)
        .env("XDG_CONFIG_HOME", &config_home)
        .env_remove("GQ_JOB_ID")
        .env("GQ_STATE_DIR", config_home.with_file_name("state"))
        .env("GQ_RUNTIME_DIR", config_home.with_file_name("locks"))
        .env_remove("RUST_LOG")
        .env_remove("NO_COLOR");
    command
}

pub fn run(stub: &Path, args: &[&str]) -> Result<Output> {
    gq(stub).args(args).output().context("cannot run gq")
}

/// Adds a background job and returns its id.
pub fn add(stub: &Path, args: &[&str]) -> Result<u32> {
    let output = gq(stub).arg("add").args(args).output()?;
    let stderr = text(&output.stderr);
    text(&output.stdout)
        .trim()
        .parse()
        .with_context(|| format!("gq add {args:?} printed no id: {stderr}"))
}

/// What `gq status` says about the jobs in `selection`, or about all of them.
pub fn status(stub: &Path, selection: &[&str]) -> Result<Vec<Value>> {
    let output = gq(stub)
        .args(["status", "--format", "json"])
        .args(selection)
        .output()?;
    serde_json::from_slice(&output.stdout)
        .with_context(|| format!("no JSON from gq status: {}", text(&output.stderr)))
}

/// What `gq status` says about the job `id`.
pub fn job(stub: &Path, id: u32) -> Result<Value> {
    let mut jobs = status(stub, &[&id.to_string()])?;
    jobs.pop().context("gq status said nothing")
}

/// Kills the gq process that looks after the job `id`, which cannot react.
pub fn kill_gq(stub: &Path, id: u32) -> Result<()> {
    let host = fs::read_dir(stub.with_file_name("state"))?.next();
    let queue = host.context("there is no queue")??.path().join("queue");
    let record: Value = serde_json::from_slice(&fs::read(queue.join(format!("{id}.json")))?)?;
    let pid = record["gq"]["pid"].as_i64().context("no pid")?;
    let pid = Pid::from_raw(pid.try_into()?).context("not a pid")?;
    Ok(kill_process(pid, Signal::KILL)?)
}

/// Waits until the job `id` has ended, and returns its status.
pub fn ended(stub: &Path, id: u32) -> Result<Value> {
    let mut last = Value::Null;
    wait_until(
        || {
            last = job(stub, id).unwrap_or_default();
            !matches!(last["state"].as_str(), None | Some("waiting" | "running"))
        },
        10,
    )
    .with_context(|| format!("job {id} did not end: {last}"))?;
    Ok(last)
}

pub fn code(output: &Output) -> i32 {
    output
        .status
        .code()
        .unwrap_or_else(|| panic!("gq was killed by a signal: {:?}", output.status))
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

pub fn wait_until(mut condition: impl FnMut() -> bool, seconds: u64) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        if condition() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    bail!("condition not met within {seconds}s")
}

pub fn wait_for_exit(child: &mut Child, seconds: u64) -> Result<ExitStatus> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("gq did not exit within {seconds}s");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn wait_for_pid(path: &Path, seconds: u64) -> Result<u32> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Ok(contents) = fs::read_to_string(path)
            && let Ok(pid) = contents.trim().parse()
        {
            return Ok(pid);
        }
        if Instant::now() >= deadline {
            bail!("pid file {} never appeared", path.display());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn send(child: &Child, signal: Signal) -> Result<()> {
    kill_process(Pid::from_child(child), signal)
        .with_context(|| format!("cannot send {signal:?} to {}", child.id()))
}

/// Reports its cards, then keeps them until the test creates the release file.
/// It also ends with the test, whose directory is removed even on a panic.
const HOLD: &str = r#"
    echo "$GQ_CARDS" > "$1.tmp" && mv "$1.tmp" "$1.cards"
    while [ -e "$1.cards" ] && [ ! -e "$1.release" ]; do sleep 0.02; done
"#;

/// A `gq run` whose command keeps its cards until the test releases it.
pub struct Holder {
    pub child: Child,
    /// Prefix of the files that belong to this job.
    files: PathBuf,
}

impl Holder {
    /// Starts `gq run <options> -- <command that holds the cards>`.
    pub fn start(stub: &Path, name: &str, options: &[&str]) -> Result<Self> {
        let files = stub.with_file_name(name);
        let child = gq(stub)
            .arg("run")
            .args(options)
            .args(["--", "sh", "-c", HOLD, "sh"])
            .arg(&files)
            .stdout(Stdio::null())
            .stderr(File::create(files.with_extension("stderr"))?)
            .spawn()
            .context("cannot spawn gq")?;
        Ok(Self { child, files })
    }

    /// The cards of the job, or `None` while it waits.
    pub fn cards(&self) -> Option<String> {
        let cards = fs::read_to_string(self.files.with_extension("cards")).ok()?;
        Some(cards.trim().to_owned())
    }

    /// Waits until the job runs and returns its cards.
    pub fn wait_started(&self) -> Result<String> {
        wait_until(|| self.cards().is_some(), 10)
            .with_context(|| format!("the job never started: {}", self.messages()))?;
        self.cards().context("the job lost its cards")
    }

    /// Waits until gq says that the job is queued.
    pub fn wait_queued(&self) -> Result<()> {
        wait_until(|| self.messages().contains("is queued"), 10)
            .with_context(|| format!("the job was not queued: {}", self.messages()))
    }

    /// What gq printed to standard error so far.
    pub fn messages(&self) -> String {
        fs::read_to_string(self.files.with_extension("stderr")).unwrap_or_default()
    }

    /// Lets the command end.
    pub fn release(&self) -> Result<()> {
        Ok(fs::write(self.files.with_extension("release"), "")?)
    }

    /// Lets the command end and returns the exit code of `gq run`.
    pub fn finish(mut self) -> Result<Option<i32>> {
        self.release()?;
        Ok(wait_for_exit(&mut self.child, 10)?.code())
    }
}

/// The same command in a session of its own, so it has no controlling terminal.
/// With `--ctty`, its standard input becomes one.
pub fn in_new_session(command: &Command, options: &[&str]) -> Command {
    let mut session = Command::new("setsid");
    session
        .args(options)
        .arg(command.get_program())
        .args(command.get_args());
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => session.env(key, value),
            None => session.env_remove(key),
        };
    }
    session
}

/// A command running on a terminal of its own, as if a user had typed it.
pub struct Terminal {
    pub child: Child,
    master: File,
    screen: Arc<Mutex<String>>,
}

impl Terminal {
    /// Starts `command` as the foreground job of a new terminal session.
    pub fn start(command: &Command) -> Result<Self> {
        let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
        let master = openpt(flags)?;
        grantpt(&master)?;
        unlockpt(&master)?;
        let tty = File::from(ioctl_tiocgptpeer(&master, flags)?);

        let child = in_new_session(command, &["--ctty"])
            .stdin(tty.try_clone()?)
            .stdout(tty.try_clone()?)
            .stderr(tty)
            .spawn()
            .context("cannot run setsid")?;

        let master = File::from(master);
        let screen = Arc::new(Mutex::new(String::new()));
        let mut reader = master.try_clone()?;
        let output = Arc::clone(&screen);
        thread::spawn(move || {
            let mut chunk = [0; 1024];
            // Reading fails once the last process on the terminal is gone.
            while let Ok(read @ 1..) = reader.read(&mut chunk) {
                if let Ok(mut screen) = output.lock() {
                    screen.push_str(&String::from_utf8_lossy(&chunk[..read]));
                }
            }
        });
        Ok(Self {
            child,
            master,
            screen,
        })
    }

    /// Everything printed so far.
    pub fn screen(&self) -> String {
        self.screen
            .lock()
            .map_or_else(|_| String::new(), |screen| screen.clone())
    }

    /// Types `keys`, for example `"\x03"` for Ctrl-C.
    pub fn press(&mut self, keys: &str) -> Result<()> {
        self.master.write_all(keys.as_bytes())?;
        Ok(())
    }

    /// Waits until the screen shows `text`.
    pub fn wait_for(&self, text: &str, seconds: u64) -> Result<()> {
        wait_until(|| self.screen().contains(text), seconds)
            .with_context(|| format!("no {text:?} on screen: {:?}", self.screen()))
    }
}
