//! `gq run` execution: dry runs, env, exit status, and SIGTERM.

mod common;

use std::{io::Read, path::PathBuf, process::Stdio};

use anyhow::{Context, Result, bail};
use common::{
    TempDir, Terminal, code, gq, in_new_session, run, send, text, wait_for_exit, wait_for_pid,
    wait_until, write_stub,
};
use rustix::process::Signal;

#[test]
fn dry_run_selects_without_executing() -> Result<()> {
    let dir = TempDir::new("dry-run")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let sentinel = dir.path().join("sentinel");
    let output = gq(&stub)
        .args(["run", "--dry-run", "--", "sh", "-c", r#"touch "$1""#, "sh"])
        .arg(&sentinel)
        .output()?;

    assert_eq!(code(&output), 0, "stderr: {}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        "would run on GPUs 0\n",
        "stdout: {}",
        text(&output.stdout)
    );
    assert!(
        text(&output.stderr).contains("add -v"),
        "stderr: {}",
        text(&output.stderr)
    );
    assert!(!sentinel.exists(), "command ran during dry run");

    let verbose = run(&stub, &["-v", "run", "--dry-run", "--", "true"])?;
    assert_eq!(code(&verbose), 0, "stderr: {}", text(&verbose.stderr));
    assert!(
        !text(&verbose.stderr).contains("add -v"),
        "stderr: {}",
        text(&verbose.stderr)
    );
    Ok(())
}

#[test]
fn executes_with_reserved_env_and_propagates_exit() -> Result<()> {
    let dir = TempDir::new("exec")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let output = gq(&stub)
        .env("CUDA_DEVICE_ORDER", "FASTEST_FIRST")
        .args([
            "run",
            "--no-wait",
            "-e",
            "FOO=bar",
            "--",
            "sh",
            "-c",
            r#"printf "%s|%s|%s|%s" "$CUDA_DEVICE_ORDER" "$CUDA_VISIBLE_DEVICES" "$GQ_CARDS" "$FOO"; exit 42"#,
        ])
        .output()?;

    assert_eq!(code(&output), 42, "stderr: {}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "PCI_BUS_ID|0|0|bar");
    Ok(())
}

#[test]
fn sigterm_forwards_to_child() -> Result<()> {
    let dir = TempDir::new("sigterm")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let pidfile = dir.path().join("child.pid");
    let mut child = gq(&stub)
        .args([
            "run",
            "--no-wait",
            "--",
            "sh",
            "-c",
            r#"echo $$ > "$1"; sleep 30"#,
            "sh",
        ])
        .arg(&pidfile)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot spawn gq")?;

    let child_pid = match wait_for_pid(&pidfile, 5) {
        Ok(pid) => pid,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{error:#}");
        }
    };
    send(&child, Signal::TERM)?;
    let status = wait_for_exit(&mut child, 5)?;
    let mut diagnostic = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut diagnostic);
    }

    assert_eq!(status.code(), Some(143), "stderr: {diagnostic}");
    let proc = PathBuf::from(format!("/proc/{child_pid}"));
    if let Err(error) = wait_until(|| !proc.exists(), 5) {
        let _ = child.kill();
        return Err(error).with_context(|| format!("child {child_pid} survived SIGTERM"));
    }
    Ok(())
}

/// Counts interrupts for a second, then exits 7.
const COUNT_INTERRUPTS: &str = r#"
    count=0
    trap 'count=$((count + 1))' INT
    echo ready
    for _ in 1 2 3 4 5 6 7 8 9 10; do sleep 0.1; done
    echo "interrupts: $count"
    exit 7
"#;

#[test]
fn ctrl_c_reaches_the_command_once() -> Result<()> {
    let dir = TempDir::new("ctrl-c")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let mut command = gq(&stub);
    command.args(["run", "--", "sh", "-c", COUNT_INTERRUPTS]);
    let mut terminal = Terminal::start(&command)?;
    terminal.wait_for("ready", 5)?;
    terminal.press("\x03")?;
    let status = wait_for_exit(&mut terminal.child, 5)?;

    // The terminal already interrupts every process in the foreground group.
    terminal.wait_for("interrupts: 1", 2)?;
    // The command handled the interrupt, so its own status counts.
    assert_eq!(status.code(), Some(7), "screen: {}", terminal.screen());
    Ok(())
}

#[test]
fn interrupt_sent_to_gq_alone_is_forwarded() -> Result<()> {
    let dir = TempDir::new("kill-int")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let ready = dir.path().join("ready");
    let mut command = gq(&stub);
    command
        .args(["run", "--", "sh", "-c"])
        .arg(r#"trap 'exit 3' INT; echo $$ > "$1"; while :; do sleep 0.05; done"#)
        .arg("sh")
        .arg(&ready);
    // Without a terminal nobody but gq can pass the signal on.
    let mut child = in_new_session(&command, &[]).spawn()?;
    wait_for_pid(&ready, 5)?;
    send(&child, Signal::INT)?;
    assert_eq!(wait_for_exit(&mut child, 5)?.code(), Some(130));
    Ok(())
}
