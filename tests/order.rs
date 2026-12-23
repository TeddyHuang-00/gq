//! Jobs that depend on each other, or that are more urgent than others.

mod common;

use std::fs;

use anyhow::Result;
use common::{Holder, TempDir, add, code, ended, job, run, status, text, write_stub};
use serde_json::json;

#[test]
fn a_job_starts_after_the_ones_it_needs() -> Result<()> {
    let dir = TempDir::new("after")?;
    let stub = write_stub(&dir, &[(0, false), (1, false), (2, false)], &[])?;
    let go = dir.path().join("go");
    let script = r#"until [ -e "$0" ]; do sleep 0.02; done"#;
    let file = go.to_string_lossy();
    add(&stub, &["--", "sh", "-c", script, &file])?;
    add(&stub, &["--", "sh", "-c", script, &file])?;
    let check = r#"test -e "$0""#;
    let options = ["--poll", "3600", "--after", "1-2"];
    let command = ["--", "sh", "-c", check, &file];
    let id = add(&stub, &[&options[..], &command[..]].concat())?;
    let chained = add(&stub, &["--after", "3", "--", "true"])?;

    assert_eq!(job(&stub, id)?["note"], "after jobs 1,2");
    assert_eq!(job(&stub, chained)?["note"], "after job 3");
    // It leaves the third card to others while it waits.
    let other = run(&stub, &["run", "--no-wait", "--", "true"])?;
    assert_eq!(code(&other), 0, "stderr: {}", text(&other.stderr));

    fs::write(&go, "")?;
    assert_eq!(ended(&stub, id)?["state"], "done");
    assert_eq!(ended(&stub, chained)?["state"], "done");
    Ok(())
}

#[test]
fn a_failure_ends_the_jobs_that_come_after() -> Result<()> {
    let dir = TempDir::new("after-failure")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let holder = Holder::start(&stub, "holder", &[])?;
    holder.wait_started()?;
    add(&stub, &["--", "false"])?;
    add(&stub, &["--after", "2", "--", "true"])?;
    add(&stub, &["--after", "3", "--", "true"])?;
    holder.finish()?;

    for (id, needed) in [(3, 2), (4, 3)] {
        let job = ended(&stub, id)?;
        assert_eq!(job["state"], "failed", "{job}");
        assert_eq!(job["started"], json!(null), "{job}");
        let note = format!("job {needed} had to succeed first, but it did not");
        assert_eq!(job["note"], note, "{job}");
    }
    // The first job is long done, the second one has failed, and there never
    // was a ninth one.
    for (command, after, expected) in [
        ("run", "1", ""),
        (
            "run",
            "1,2",
            "cannot start after job 2, which did not succeed",
        ),
        (
            "add",
            "2",
            "cannot start after job 2, which did not succeed",
        ),
        ("add", "1,9", "cannot start after that: there is no job 9"),
    ] {
        let output = run(&stub, &[command, "--after", after, "--", "true"])?;
        let stderr = text(&output.stderr);
        assert_eq!(code(&output), i32::from(!expected.is_empty()), "{stderr}");
        assert!(stderr.contains(expected), "{stderr}");
    }
    assert_eq!(
        status(&stub, &["--all"])?.len(),
        5,
        "a refused job is queued"
    );
    Ok(())
}

#[test]
fn a_failure_is_noticed_in_the_middle_of_the_queue() -> Result<()> {
    let dir = TempDir::new("after-doomed")?;
    let stub = write_stub(&dir, &[(0, false), (1, false)], &[])?;
    let holder = Holder::start(&stub, "holder", &[])?;
    holder.wait_started()?;
    let go = dir.path().join("go");
    let script = r#"until [ -e "$0" ]; do sleep 0.02; done; exit 3"#;
    let fails = add(&stub, &["--", "sh", "-c", script, &go.to_string_lossy()])?;
    // This one leaves nothing for the next one, which looks only once an hour.
    let wide = add(&stub, &["-k", "2", "--", "true"])?;
    let doomed = add(&stub, &["--poll", "3600", "--after", "2", "--", "true"])?;
    assert_eq!(job(&stub, doomed)?["note"], "after job 2");

    fs::write(&go, "")?;
    assert_eq!(ended(&stub, fails)?["exit_code"], 3);
    assert_eq!(ended(&stub, doomed)?["state"], "failed");
    assert_eq!(job(&stub, wide)?["state"], "waiting");
    holder.finish()?;
    assert_eq!(ended(&stub, wide)?["state"], "done");
    Ok(())
}
