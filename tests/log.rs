//! `gq log` prints what background jobs write.

mod common;

use std::{
    fs,
    io::{BufRead, BufReader, Read},
    process::Stdio,
};

use anyhow::{Context, Result};
use common::{Holder, TempDir, add, code, ended, gq, run, text, wait_for_exit, write_stub};

#[test]
fn prints_the_newest_or_the_given_log() -> Result<()> {
    let dir = TempDir::new("log")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let print = |args: &[&str]| -> Result<String> {
        let output = gq(&stub).arg("log").args(args).output()?;
        assert_eq!(code(&output), 0, "stderr: {}", text(&output.stderr));
        Ok(text(&output.stdout))
    };
    add(&stub, &["--", "echo", "old"])?;
    add(&stub, &["--", "seq", "20000"])?;
    let id = add(&stub, &["--", "printf", "%s", "a\nb\nc"])?;
    ended(&stub, id)?;
    run(&stub, &["run", "--", "true"])?;

    assert_eq!(print(&[])?, "a\nb\nc");
    assert_eq!(print(&["1"])?, "old\n");
    assert_eq!(print(&["2"])?.lines().count(), 20_000);
    assert_eq!(print(&["2", "-n", "3"])?, "19998\n19999\n20000\n");
    assert_eq!(print(&["2", "-n", "19999"])?.lines().next(), Some("2"));
    assert_eq!(print(&["2", "-n", "30000"])?.lines().next(), Some("1"));
    assert_eq!(print(&["3", "-n", "2"])?, "b\nc");
    assert_eq!(print(&["3", "-n", "0"])?, "");

    for (args, message) in [
        (["log", "4"], "job 4 was started with `gq run`"),
        (["log", "5"], "there is no job 5"),
    ] {
        let output = run(&stub, &args)?;
        assert_eq!(code(&output), 1);
        assert!(text(&output.stderr).contains(message), "{args:?}");
    }
    Ok(())
}

#[test]
fn follows_a_job_from_the_queue_to_the_end() -> Result<()> {
    let dir = TempDir::new("log-follow")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let holder = Holder::start(&stub, "holder", &[])?;
    holder.wait_started()?;
    let go = dir.path().join("go");
    let script = r#"echo one; until [ -e "$0" ]; do sleep 0.02; done; echo two; exit 3"#;
    add(&stub, &["--", "sh", "-c", script, &go.to_string_lossy()])?;

    let mut follower = gq(&stub)
        .args(["log", "-f"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = BufReader::new(follower.stdout.take().context("no stdout")?);
    let mut stderr = BufReader::new(follower.stderr.take().context("no stderr")?);
    let mut message = || -> Result<String> {
        let mut line = String::new();
        stderr.read_line(&mut line)?;
        Ok(line)
    };
    let waiting = message()?;
    assert!(
        waiting.starts_with("gq: job 2 is waiting for "),
        "{waiting}"
    );
    let reason = ": needs 1 of 1 GPUs, 0 free (1 reserved)\n";
    assert!(waiting.ends_with(reason), "{waiting}");
    holder.finish()?;
    let running = message()?;
    let expected = "gq: job 2 is running on GPU 0 for ";
    assert!(running.starts_with(expected), "{running}");

    let mut output = String::new();
    stdout.read_line(&mut output)?;
    assert_eq!(output, "one\n");
    fs::write(&go, "")?;
    stdout.read_to_string(&mut output)?;
    assert_eq!(output, "one\ntwo\n");
    let failed = message()?;
    let expected = "gq: job 2 failed with exit code 3 on GPU 0 after ";
    assert!(failed.starts_with(expected), "{failed}");
    assert_eq!(message()?, "");
    assert_eq!(wait_for_exit(&mut follower, 5)?.code(), Some(0));
    Ok(())
}

#[test]
fn a_reader_that_has_seen_enough_is_no_error() -> Result<()> {
    let dir = TempDir::new("log-pipe")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let id = add(&stub, &["--", "sh", "-c", "seq 100000; sleep 1"])?;
    let mut follower = gq(&stub)
        .args(["log", "-f"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut line = String::new();
    BufReader::new(follower.stdout.take().context("no stdout")?).read_line(&mut line)?;
    assert_eq!(line, "1\n");
    assert_eq!(wait_for_exit(&mut follower, 3)?.code(), Some(0));
    let mut messages = String::new();
    follower
        .stderr
        .take()
        .context("no stderr")?
        .read_to_string(&mut messages)?;
    assert_eq!(messages, "");
    ended(&stub, id)?;
    Ok(())
}
