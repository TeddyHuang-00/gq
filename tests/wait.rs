//! `gq wait` blocks until jobs have ended.

mod common;

use std::{fs, process::Stdio};

use anyhow::Result;
use common::{
    Holder, TempDir, add, code, ended, gq, run, text, wait_for_exit, wait_until, write_stub,
};

#[test]
fn returns_the_code_of_the_first_failure() -> Result<()> {
    let dir = TempDir::new("wait-codes")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    add(&stub, &["--", "true"])?;
    let go = dir.path().join("go");
    let script = r#"until [ -e "$0" ]; do sleep 0.02; done; exit 5"#;
    add(&stub, &["--", "sh", "-c", script, &go.to_string_lossy()])?;
    add(&stub, &["--", "sh", "-c", "exit 6"])?;

    let mut waiting = gq(&stub).arg("wait").stderr(Stdio::null()).spawn()?;
    ended(&stub, 1)?;
    assert!(waiting.try_wait()?.is_none(), "it does not wait");
    fs::write(&go, "")?;
    assert_eq!(wait_for_exit(&mut waiting, 10)?.code(), Some(5));

    for (jobs, expected) in [("1", 0), ("3", 6), ("1-3", 5), ("4", 1)] {
        assert_eq!(code(&run(&stub, &["wait", jobs])?), expected, "{jobs}");
    }
    let output = run(&stub, &["wait", "2,3"])?;
    let messages = text(&output.stderr);
    let messages = messages.lines().collect::<Vec<_>>();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(messages[1].starts_with("gq: job 3 failed with exit code 6 on GPU 0 after"));

    // Nothing is left to wait for.
    let output = run(&stub, &["wait"])?;
    assert_eq!((code(&output), text(&output.stderr)), (0, String::new()));
    Ok(())
}

#[test]
fn a_run_that_gives_up_counts_as_a_failure() -> Result<()> {
    let dir = TempDir::new("wait-run")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let holder = Holder::start(&stub, "holder", &[])?;
    holder.wait_started()?;
    let impatient = Holder::start(&stub, "impatient", &["--timeout", "1"])?;
    impatient.wait_queued()?;
    let output = run(&stub, &["wait", "2"])?;
    assert_eq!(code(&output), 1);
    assert_eq!(text(&output.stderr), "gq: job 2 has left the queue\n");
    holder.finish()?;
    Ok(())
}

#[test]
fn a_job_does_not_wait_for_itself() -> Result<()> {
    let dir = TempDir::new("wait-self")?;
    let stub = write_stub(&dir, &[(0, false), (1, false)], &[])?;
    let script = r#""$0" -q add -- sh -c 'sleep 0.3; echo inner'; "$0" -q wait && echo outer"#;
    let gq_path = env!("CARGO_BIN_EXE_gq");
    let id = add(&stub, &["--", "sh", "-c", script, gq_path])?;
    assert_eq!(ended(&stub, id)?["state"], "done");
    assert_eq!(text(&run(&stub, &["log", "1"])?.stdout), "2\nouter\n");
    wait_until(
        || ended(&stub, 2).is_ok_and(|job| job["state"] == "done"),
        1,
    )?;
    Ok(())
}
