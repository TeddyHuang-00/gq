//! `gq add` runs jobs in the background.

mod common;

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use common::{Holder, TempDir, Terminal, add, code, ended, gq, run, text, write_stub};
use serde_json::Value;

/// Reads the log file of a job, given its status.
fn log(job: &Value) -> Result<String> {
    let path = job["log"].as_str().context("the job has no log")?;
    fs::read_to_string(path).with_context(|| format!("cannot read {path}"))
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

    let job = ended(&stub, 1)?;
    assert_eq!(log(&job)?, "job 1 on 0 in work, inherited 1\noops\n");
    assert_eq!(job["exit_code"], 3, "{job}");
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

    let job = ended(&stub, 1)?;
    assert_eq!(log(&job)?, "survived\n");
    assert_eq!(job["state"], "done", "{job}");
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
    let file = order.to_string_lossy();
    for id in 2..=4 {
        let args = ["--poll", "3600", "--", "sh", "-c", script, "sh", &file];
        assert_eq!(add(&stub, &args)?, id);
    }
    assert!(!order.exists(), "a job started on a reserved card");

    first.finish()?;
    for id in 2..=4 {
        let job = ended(&stub, id)?;
        assert_eq!(job["state"], "done", "{job}");
        assert_eq!(log(&job)?, "", "a waiting job wrote to its log");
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
    let id = add(&stub, &["--cd", "/", "--", "bin/true"])?;
    assert_eq!(ended(&stub, id)?["state"], "done");
    Ok(())
}

#[test]
fn a_job_that_gives_up_leaves_the_reason() -> Result<()> {
    let dir = TempDir::new("add-timeout")?;
    let stub = write_stub(&dir, &[(0, true)], &[])?;
    let id = add(&stub, &["--timeout", "1", "--", "true"])?;
    let job = ended(&stub, id)?;
    assert_eq!(job["state"], "failed", "{job}");
    assert_eq!(job["exit_code"], 75, "{job}");
    let reason = "timed out after 1s waiting for available GPUs";
    assert_eq!(job["note"], reason, "{job}");
    assert!(log(&job)?.contains(reason), "{}", log(&job)?);
    Ok(())
}
