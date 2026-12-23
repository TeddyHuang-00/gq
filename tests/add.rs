//! `gq add` runs jobs in the background.

mod common;

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use common::{Holder, TempDir, Terminal, code, gq, run, text, wait_until, write_stub};

/// The file `<directory>/<name>` of this test's queue.
fn state(dir: &TempDir, directory: &str, name: &str) -> Result<PathBuf> {
    let mut hosts = fs::read_dir(dir.path().join("state"))?;
    let host = hosts.next().context("no queue")??;
    Ok(host.path().join(directory).join(name))
}

/// Waits until the job `id` has ended, and returns its record and its log.
fn ended(dir: &TempDir, id: u32) -> Result<(String, String)> {
    let record = state(dir, "history", &format!("{id}.json"))?;
    wait_until(|| record.exists(), 10).with_context(|| format!("job {id} never ended"))?;
    let log = fs::read_to_string(state(dir, "logs", &format!("{id}.log"))?)?;
    Ok((fs::read_to_string(record)?, log))
}

#[test]
fn runs_in_the_background_and_keeps_output_and_exit_code() -> Result<()> {
    let dir = TempDir::new("add")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let script = r#"
        cat # Standard input is empty, so this ends at once.
        echo "job $GQ_JOB_ID on $CUDA_VISIBLE_DEVICES in $(basename "$PWD"), $FOO $PYTHONUNBUFFERED"
        echo oops >&2
        sleep 0.5
        exit 3
    "#;
    let work = dir.path().join("work");
    fs::create_dir(&work)?;
    let start = Instant::now();
    let output = gq(&stub)
        .args(["add", "--", "sh", "-c", script])
        .env("FOO", "inherited")
        .current_dir(&work)
        .output()?;
    assert_eq!(code(&output), 0, "stderr: {}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "1\n");
    assert_eq!(text(&output.stderr), "");
    assert!(start.elapsed() < Duration::from_millis(500), "it blocked");

    let (record, log) = ended(&dir, 1)?;
    assert_eq!(log, "job 1 on 0 in work, inherited 1\noops\n");
    assert!(record.contains(r#""code":3"#), "{record}");
    assert!(!state(&dir, "queue", "1.json")?.exists());
    Ok(())
}

#[test]
fn a_job_survives_the_terminal_it_was_started_from() -> Result<()> {
    let dir = TempDir::new("add-hangup")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let mut command = gq(&stub);
    command.args(["add", "--", "sh", "-c", "sleep 0.5; echo survived"]);
    let mut terminal = Terminal::start(&command)?;
    terminal.wait_for("job 1 is queued", 5)?;
    terminal.child.wait()?;
    drop(terminal); // hangs up

    let (record, log) = ended(&dir, 1)?;
    assert_eq!(log, "survived\n");
    assert!(record.contains(r#""code":0"#), "{record}");
    Ok(())
}

#[test]
fn background_jobs_share_the_queue_with_foreground_runs() -> Result<()> {
    let dir = TempDir::new("add-queue")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let first = Holder::start(&stub, "first", &[])?;
    first.wait_started()?;
    let order = dir.path().join("order");
    let script = r#"mkdir "$1.running" && echo $GQ_JOB_ID >> "$1" && rmdir "$1.running""#;
    for id in 2..=4 {
        let output = gq(&stub)
            .args(["add", "--poll", "3600", "--", "sh", "-c", script, "sh"])
            .arg(&order)
            .output()?;
        assert_eq!(text(&output.stdout), format!("{id}\n"));
    }
    assert!(!order.exists(), "a job started on a reserved card");

    first.finish()?;
    for id in 2..=4 {
        let (record, log) = ended(&dir, id)?;
        assert!(record.contains(r#""code":0"#), "{record} {log}");
        assert_eq!(log, "", "a waiting job wrote to its log");
    }
    assert_eq!(fs::read_to_string(&order)?, "2\n3\n4\n");
    Ok(())
}

#[test]
fn refuses_what_cannot_work_right_away() -> Result<()> {
    let dir = TempDir::new("add-refuse")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let plain = dir.path().join("plain.txt");
    fs::write(&plain, "")?;
    fs::set_permissions(&plain, fs::Permissions::from_mode(0o644))?;
    let plain = plain.to_string_lossy();

    for (args, expected, message) in [
        (&["add"][..], 64, "no command to run"),
        (&["add", "-k", "2", "--", "true"], 64, "requested 2 GPUs"),
        (&["add", "-i", "7", "--", "true"], 64, "no GPUs match"),
        (&["add", "--cd", "/no", "--", "true"], 64, "not a directory"),
        (&["add", "--", "no-such-program"], 127, "cannot find"),
        (&["add", "--cd", "/", "--", "./usr"], 127, "cannot find"),
        (&["add", "--", &plain], 126, "not executable"),
    ] {
        let output = run(&stub, args)?;
        let stderr = text(&output.stderr);
        assert_eq!(code(&output), expected, "{args:?}: {stderr}");
        assert!(stderr.contains(message), "{args:?}: {stderr}");
        assert_eq!(text(&output.stdout), "");
    }
    assert!(!dir.path().join("state").exists(), "a job was queued");

    // A relative program counts from the directory of the command.
    let output = run(&stub, &["add", "--cd", "/", "--", "bin/true"])?;
    assert_eq!(code(&output), 0, "stderr: {}", text(&output.stderr));
    ended(&dir, 1)?;
    Ok(())
}

#[test]
fn a_job_that_gives_up_leaves_the_reason() -> Result<()> {
    let dir = TempDir::new("add-timeout")?;
    let stub = write_stub(&dir, &[(0, true)], &[])?;
    let output = run(&stub, &["add", "--timeout", "1", "--", "true"])?;
    assert_eq!(code(&output), 0, "stderr: {}", text(&output.stderr));
    let (record, log) = ended(&dir, 1)?;
    assert!(
        record.contains(r#""code":75,"note":"timed out"#),
        "{record}"
    );
    assert!(log.contains("timed out after 1s"), "{log}");
    assert!(Path::new(&state(&dir, "logs", "1.log")?).exists());
    Ok(())
}
