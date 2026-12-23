//! `gq cancel` ends jobs, with everything that they have started.

mod common;

use std::{
    path::Path,
    time::{Duration, Instant},
};

use anyhow::Result;
use common::{
    Holder, TempDir, add, code, ended, gq, job, kill_gq, run, send, text, wait_for_exit,
    wait_for_pid, wait_until, write_stub,
};
use rustix::process::{Pid, Signal, test_kill_process};

fn is_running(pid: u32) -> bool {
    i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .is_some_and(|pid| test_kill_process(pid).is_ok())
}

/// Waits until the log of the job `id` contains `expected`.
fn wait_for_log(stub: &Path, id: u32, expected: &str) -> Result<()> {
    let id = id.to_string();
    wait_until(
        || run(stub, &["log", &id]).is_ok_and(|output| text(&output.stdout).contains(expected)),
        10,
    )
}

#[test]
fn ends_every_job_and_all_of_its_processes() -> Result<()> {
    let dir = TempDir::new("cancel-all")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let pid = dir.path().join("pid");
    let never = dir.path().join("never");
    // The inner process is out of reach for a signal to the process group.
    let script = r#"setsid sh -c 'echo $$ > "$0"; exec sleep 60' "$0" & sleep 60"#;
    add(&stub, &["--", "sh", "-c", script, &pid.to_string_lossy()])?;
    let pid = wait_for_pid(&pid, 10)?;
    for _ in 0..3 {
        add(&stub, &["--", "touch", &never.to_string_lossy()])?;
    }

    let output = run(&stub, &["cancel", "--all"])?;
    let stderr = text(&output.stderr);
    assert_eq!(code(&output), 0, "stderr: {stderr}");
    assert_eq!(text(&output.stdout), "");
    assert_eq!(stderr.matches("was cancelled").count(), 4, "{stderr}");
    assert!(!is_running(pid), "a process of the job is left");
    for id in 1..=4 {
        assert_eq!(job(&stub, id)?["state"], "cancelled");
    }
    assert!(!never.exists(), "a job started because another one ended");

    let again = text(&run(&stub, &["cancel", "--all"])?.stderr);
    assert_eq!(again, "gq: there is nothing to cancel\n");
    let again = run(&stub, &["cancel", "1"])?;
    assert_eq!(code(&again), 0);
    assert!(text(&again.stderr).starts_with("gq: job 1 was cancelled on GPU 0 after"));
    assert_eq!(code(&run(&stub, &["cancel", "9"])?), 1);
    assert_eq!(code(&run(&stub, &["cancel"])?), 64);
    Ok(())
}

#[test]
fn gives_a_command_time_unless_it_is_forced() -> Result<()> {
    let dir = TempDir::new("cancel-grace")?;
    let stub = write_stub(&dir, &[(0, false), (1, false)], &[])?;
    let wait = "echo ready; while :; do sleep 0.02; done";
    let polite = format!("trap 'sleep 0.3; echo saved; exit 0' TERM; {wait}");
    let stubborn = format!("trap '' TERM; {wait}");
    add(&stub, &["--", "sh", "-c", &polite])?;
    add(&stub, &["--", "sh", "-c", &stubborn])?;
    wait_for_log(&stub, 1, "ready")?;
    wait_for_log(&stub, 2, "ready")?;

    let output = run(&stub, &["cancel", "1"])?;
    assert_eq!(code(&output), 0, "stderr: {}", text(&output.stderr));
    let log = text(&run(&stub, &["log", "1"])?.stdout);
    assert_eq!(log, "ready\nsaved\ngq: job 1 was cancelled\n");
    let cancelled = job(&stub, 1)?;
    assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
    assert_eq!(cancelled["exit_code"], 143, "{cancelled}");

    // It would be killed after 30 seconds.
    let mut patient = gq(&stub).args(["cancel", "2"]).spawn()?;
    wait_until(
        || job(&stub, 2).is_ok_and(|job| job["note"] == "being cancelled"),
        5,
    )?;
    let start = Instant::now();
    let output = run(&stub, &["cancel", "--force", "2"])?;
    assert_eq!(code(&output), 0, "stderr: {}", text(&output.stderr));
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(wait_for_exit(&mut patient, 5)?.code(), Some(0));
    assert_eq!(job(&stub, 2)?["state"], "cancelled");
    Ok(())
}

#[test]
fn reaches_a_run_in_another_terminal() -> Result<()> {
    let dir = TempDir::new("cancel-run")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let mut running = Holder::start(&stub, "running", &[])?;
    running.wait_started()?;
    let mut waiting = Holder::start(&stub, "waiting", &[])?;
    waiting.wait_queued()?;
    // A run that was suspended with Ctrl-Z has to notice, too.
    send(&running.child, Signal::STOP)?;

    let output = run(&stub, &["cancel", "1-2"])?;
    assert_eq!(code(&output), 0, "stderr: {}", text(&output.stderr));
    for (id, holder) in [(1, &mut running), (2, &mut waiting)] {
        assert_eq!(wait_for_exit(&mut holder.child, 5)?.code(), Some(143));
        let message = format!("gq: job {id} was cancelled\n");
        assert!(holder.messages().ends_with(&message), "{id}");
    }
    assert_eq!(waiting.cards(), None, "the waiting run started");
    Ok(())
}

#[test]
fn stops_a_job_that_has_lost_its_gq() -> Result<()> {
    let dir = TempDir::new("cancel-orphan")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let pid = dir.path().join("pid");
    // Python closes other files in the processes that it starts, so the inner
    // process does not hold the lock of the job.
    let script = r#"sh -c 'exec 3>&- 4>&- 5>&- 6>&- 7>&- 8>&- 9>&-
        echo $$ > "$0"; exec sleep 60' "$0"; :"#;
    let id = add(&stub, &["--", "sh", "-c", script, &pid.to_string_lossy()])?;
    let pid = wait_for_pid(&pid, 10)?;
    kill_gq(&stub, id)?;
    assert_eq!(job(&stub, id)?["state"], "running");

    let output = run(&stub, &["cancel", "1"])?;
    assert_eq!(code(&output), 0, "stderr: {}", text(&output.stderr));
    assert!(!is_running(pid), "a process of the job is left");
    assert_eq!(job(&stub, id)?["state"], "cancelled");
    Ok(())
}

#[test]
fn a_background_job_takes_its_processes_along() -> Result<()> {
    let dir = TempDir::new("cancel-leftovers")?;
    let stub = write_stub(&dir, &[(0, false), (1, false)], &[])?;
    let pid = dir.path().join("pid");
    let gq_path = env!("CARGO_BIN_EXE_gq");
    // A job can add jobs. Those are no leftovers.
    let script = r#"sleep 60 & echo $! > "$0"; "$1" add -- sh -c 'sleep 0.5; echo later'"#;
    let file = pid.to_string_lossy();
    let id = add(&stub, &["--", "sh", "-c", script, &file, gq_path])?;
    let done = ended(&stub, id)?;
    assert_eq!(done["state"], "done", "{done}");
    assert!(!is_running(wait_for_pid(&pid, 1)?), "a process is left");
    let log = text(&run(&stub, &["log", "1"])?.stdout);
    let message = "gq: stopping processes that the command left behind (1)\n";
    assert_eq!(log, format!("2\n{message}"));

    let later = ended(&stub, 2)?;
    assert_eq!(later["state"], "done", "{later}");
    assert_eq!(text(&run(&stub, &["log", "2"])?.stdout), "later\n");
    Ok(())
}
