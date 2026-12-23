//! Waiting runs take their turn in the order they were started.

mod common;

use std::{
    fs, thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use common::{Holder, TempDir, code, run, send, shrink_first_card, text, wait_until, write_stub};
use rustix::process::Signal;

/// A poll interval that no test waits for: only a change in the queue can wake
/// up a job in time.
const NEVER: [&str; 2] = ["--poll", "3600"];

#[test]
fn waiting_runs_start_in_order_as_soon_as_a_card_is_free() -> Result<()> {
    let dir = TempDir::new("fifo")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let mut running = Holder::start(&stub, "job0", &NEVER)?;
    running.wait_started()?;
    let mut waiting = Vec::new();
    for name in ["job1", "job2", "job3"] {
        let job = Holder::start(&stub, name, &NEVER)?;
        job.wait_queued()?;
        waiting.push(job);
    }
    // Their pauses between two looks have grown well beyond this test's
    // patience by now, if nothing wakes them up.
    thread::sleep(Duration::from_millis(1500));

    for next in waiting {
        assert_eq!(running.finish()?, Some(0));
        let freed = Instant::now();
        next.wait_started()?;
        assert!(
            freed.elapsed() < Duration::from_millis(900),
            "started only after {:?}",
            freed.elapsed()
        );
        running = next;
    }
    assert!(
        running
            .messages()
            .contains("gq: job 4 starts on GPU 0 after"),
        "messages: {}",
        running.messages()
    );
    running.finish()?;
    let left = fs::read_dir(dir.path().join("state"))?
        .flatten()
        .filter_map(|host| fs::read_dir(host.path().join("queue")).ok())
        .map(Iterator::count)
        .sum::<usize>();
    assert_eq!(left, 0, "finished jobs are still in the queue");
    Ok(())
}

#[test]
fn small_jobs_do_not_starve_a_wide_one() -> Result<()> {
    let dir = TempDir::new("starve")?;
    let stub = write_stub(&dir, &[(0, false), (1, false)], &[])?;
    let first = Holder::start(&stub, "first", &[])?;
    assert_eq!(first.wait_started()?, "0");
    let wide = Holder::start(&stub, "wide", &["-k", "2"])?;
    wide.wait_queued()?;

    // Card 1 is idle, but the wide job was here first.
    let output = run(&stub, &["run", "--no-wait", "--", "true"])?;
    assert_eq!(code(&output), 75);
    assert!(
        text(&output.stderr)
            .contains("needs 1 of 2 GPUs, 0 free (1 reserved, 1 kept for jobs ahead)"),
        "stderr: {}",
        text(&output.stderr)
    );
    assert_eq!(
        text(&run(&stub, &["run", "--dry-run"])?.stdout),
        "no GPUs match the current constraints\n"
    );

    first.finish()?;
    assert_eq!(wide.wait_started()?, "0,1");
    wide.finish()?;
    Ok(())
}

#[test]
fn a_job_waiting_for_one_card_does_not_block_the_others() -> Result<()> {
    let dir = TempDir::new("pinned")?;
    let stub = write_stub(&dir, &[(0, false), (1, false)], &[])?;
    let first = Holder::start(&stub, "first", &["-i", "0"])?;
    first.wait_started()?;
    let pinned = Holder::start(&stub, "pinned", &["-i", "0"])?;
    pinned.wait_queued()?;
    let other = Holder::start(&stub, "other", &[])?;
    assert_eq!(other.wait_started()?, "1");

    other.finish()?;
    first.finish()?;
    assert_eq!(pinned.wait_started()?, "0");
    pinned.finish()?;
    Ok(())
}

#[test]
fn a_job_does_not_wait_behind_one_that_needs_a_larger_card() -> Result<()> {
    let dir = TempDir::new("mixed-cards")?;
    let stub = write_stub(&dir, &[(0, false), (1, false)], &[])?;
    shrink_first_card(&stub)?;
    let on_small = Holder::start(&stub, "small", &["-i", "0"])?;
    on_small.wait_started()?;
    let on_large = Holder::start(&stub, "large", &["-i", "1"])?;
    on_large.wait_started()?;
    let ahead = Holder::start(&stub, "ahead", &["--share", "30G"])?;
    ahead.wait_queued()?;
    let behind = Holder::start(&stub, "behind", &[])?;
    behind.wait_queued()?;

    on_small.finish()?;
    assert_eq!(behind.wait_started()?, "0");
    on_large.finish()?;
    assert_eq!(ahead.wait_started()?, "1");
    ahead.finish()?;
    behind.finish()?;
    Ok(())
}

#[test]
fn a_failed_card_only_holds_up_the_jobs_that_need_it() -> Result<()> {
    let dir = TempDir::new("failed-card")?;
    let stub = write_stub(&dir, &[(0, false), (1, false)], &[])?;
    let first = Holder::start(&stub, "first", &["-i", "0"])?;
    first.wait_started()?;
    let wide = Holder::start(&stub, "wide", &["-k", "2"])?;
    wide.wait_queued()?;
    let narrow = Holder::start(&stub, "narrow", &[])?;
    narrow.wait_queued()?;

    write_stub(&dir, &[(0, false)], &[])?;
    first.finish()?;
    assert_eq!(narrow.wait_started()?, "0");
    assert_eq!(wide.cards(), None);

    write_stub(&dir, &[(0, false), (1, false)], &[])?;
    narrow.finish()?;
    assert_eq!(wide.wait_started()?, "0,1");
    wide.finish()?;
    Ok(())
}

#[test]
fn nobody_waits_for_a_suspended_or_killed_job() -> Result<()> {
    let dir = TempDir::new("suspended")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let first = Holder::start(&stub, "first", &[])?;
    first.wait_started()?;
    let mut killed = Holder::start(&stub, "killed", &[])?;
    killed.wait_queued()?;
    let suspended = Holder::start(&stub, "suspended", &[])?;
    suspended.wait_queued()?;
    let last = Holder::start(&stub, "last", &["--poll", "1"])?;
    last.wait_queued()?;

    killed.child.kill()?;
    killed.child.wait()?;
    send(&suspended.child, Signal::STOP)?;
    first.finish()?;
    assert_eq!(last.wait_started()?, "0");

    send(&suspended.child, Signal::CONT)?;
    last.finish()?;
    assert_eq!(suspended.wait_started()?, "0");
    suspended.finish()?;
    Ok(())
}

#[test]
fn a_waiting_run_reports_why_unless_quiet() -> Result<()> {
    let dir = TempDir::new("notice")?;
    let stub = write_stub(&dir, &[(0, false), (1, true)], &[])?;
    let first = Holder::start(&stub, "first", &[])?;
    first.wait_started()?;
    assert_eq!(first.messages(), "", "a run that need not wait is silent");

    let timeout = ["run", "--timeout", "1", "--", "true"];
    let output = run(&stub, &timeout)?;
    assert_eq!(code(&output), 75);
    assert!(
        text(&output.stderr)
            .starts_with("gq: job 2 is queued: needs 1 of 2 GPUs, 0 free (1 reserved, 1 in use)\n"),
        "stderr: {}",
        text(&output.stderr)
    );
    let output = run(&stub, &[&["-q"][..], &timeout[..]].concat())?;
    assert_eq!(code(&output), 75);
    assert_eq!(text(&output.stderr), "");

    // Runs that gave up are not in anybody's way.
    first.finish()?;
    wait_until(
        || run(&stub, &["run", "--no-wait", "--", "true"]).is_ok_and(|output| code(&output) == 0),
        5,
    )
}
