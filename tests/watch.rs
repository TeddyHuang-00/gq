//! Runs that probe their cards several times before they start.

mod common;

use std::time::{Duration, Instant};

use anyhow::Result;
use common::{
    Holder, TempDir, code, gpu_uuid, job, run, send, text, wait_for_exit, wait_until,
    write_app_stub, write_stub,
};
use rustix::process::Signal;

#[test]
fn a_run_watches_its_card_before_it_starts() -> Result<()> {
    let dir = TempDir::new("watch")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let output = run(&stub, &["run", "--probe-count", "2", "--", "true"])?;
    assert_eq!(code(&output), 0);
    let messages = text(&output.stderr);
    let expected = "gq: job 1 is queued: watching GPU 0 for 1s first\n\
                    gq: job 1 starts on GPU 0 after ";
    assert!(messages.starts_with(expected), "{messages}");
    for options in [&["--dry-run"][..], &["--no-wait", "--", "true"]] {
        let output = run(&stub, &[&["run", "--probe-count", "2"], options].concat())?;
        assert_eq!(code(&output), 0, "{options:?}: {}", text(&output.stderr));
    }
    Ok(())
}

#[test]
fn the_user_decides_how_long_a_card_is_watched() -> Result<()> {
    let dir = TempDir::new("watch-timing")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let options = ["run", "--probe-count", "2", "--probe-interval", "2"];
    let start = Instant::now();
    let output = run(&stub, &[&options[..], &["--", "true"]].concat())?;
    let messages = text(&output.stderr);
    assert!(
        messages.contains("watching GPU 0 for 2s first"),
        "{messages}"
    );
    assert!(start.elapsed() >= Duration::from_secs(2));
    assert_eq!(code(&output), 0);

    let output = run(
        &stub,
        &[&options[..], &["--timeout", "2", "--", "true"]].concat(),
    )?;
    let messages = text(&output.stderr);
    assert!(
        messages.contains("does not fit in `--timeout 2`"),
        "{messages}"
    );
    assert_eq!(code(&output), 75);
    Ok(())
}

/// Without the signal, the run would watch the card for more than an hour.
#[test]
fn a_signal_ends_the_watch() -> Result<()> {
    let dir = TempDir::new("watch-signal")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let mut holder = Holder::start(&stub, "run", &["--probe-count", "5000"])?;
    holder.wait_queued()?;
    assert_eq!(job(&stub, 1)?["note"], "watching GPU 0 for 1h 23m first");
    send(&holder.child, Signal::INT)?;
    assert_eq!(wait_for_exit(&mut holder.child, 5)?.code(), Some(130));
    Ok(())
}

#[test]
fn a_card_that_is_in_use_is_not_watched_any_longer() -> Result<()> {
    let dir = TempDir::new("watch-busy")?;
    let stub = write_stub(&dir, &[(0, true)], &[])?;
    let options = ["--no-wait", "--probe-count", "5000"];
    let mut busy = Holder::start(&stub, "busy", &options)?;
    assert_eq!(wait_for_exit(&mut busy.child, 5)?.code(), Some(75));

    write_stub(&dir, &[(0, false)], &[])?;
    let mut idle = Holder::start(&stub, "idle", &options)?;
    let is_watching = || job(&stub, 2).is_ok_and(|job| job["state"] == "waiting");
    wait_until(is_watching, 5)?;
    write_stub(&dir, &[(0, true)], &[])?;
    assert_eq!(wait_for_exit(&mut idle.child, 5)?.code(), Some(75));
    let messages = idle.messages();
    assert!(messages.contains("0 free (1 in use)"), "{messages}");
    Ok(())
}

/// A job behind may use other cards, but not the one that is being watched.
#[test]
fn nobody_takes_a_card_that_another_run_watches() -> Result<()> {
    let dir = TempDir::new("watch-order")?;
    let stub = write_stub(&dir, &[(0, false), (1, false)], &[])?;
    let first = Holder::start(&stub, "first", &["--probe-count", "3"])?;
    first.wait_queued()?;
    let second = Holder::start(&stub, "second", &[])?;
    assert_eq!(second.wait_started()?, "1");
    assert_eq!(first.cards(), None, "{}", first.messages());
    assert_eq!(first.wait_started()?, "0");
    first.finish()?;
    second.finish()?;
    Ok(())
}

/// A run that waits notices a new program, even if the card still looks idle.
#[test]
fn a_new_program_gets_time_to_load() -> Result<()> {
    let dir = TempDir::new("watch-new")?;
    let stub = write_stub(&dir, &[(0, true)], &[])?;
    let holder = Holder::start(&stub, "run", &["-v"])?;
    holder.wait_queued()?;
    let program = format!("echo '{}, {}'\n", gpu_uuid(0), std::process::id());
    write_app_stub(&dir, &[(0, false)], &[], &program)?;
    assert_eq!(holder.wait_started()?, "0");
    let messages = holder.messages();
    assert!(
        messages.contains("watching GPU 0 for 1s first"),
        "{messages}"
    );
    holder.finish()?;
    // Nobody can tell how long it has been there when a run comes later.
    let output = run(&stub, &["run", "--no-wait", "-v", "--", "true"])?;
    let messages = text(&output.stderr);
    assert!(!messages.contains("watching"), "{messages}");
    assert_eq!(code(&output), 0, "{messages}");
    Ok(())
}

/// Every probe finds another program on the card: that of the stub itself.
#[test]
fn a_card_with_changing_programs_does_not_settle() -> Result<()> {
    let dir = TempDir::new("watch-change")?;
    let program = format!("echo \"{}, $$\"\n", gpu_uuid(0));
    let stub = write_app_stub(&dir, &[(0, false)], &[], &program)?;
    let allowed = ["--max-foreign-apps", "1"];
    let twice = ["--max-foreign-apps", "1", "--probe-count", "2"];

    let table = |options: &[&str]| run(&stub, &[&["list"], options].concat());
    assert!(text(&table(&allowed)?.stdout).contains("Available"));
    let settling = text(&table(&twice)?.stdout);
    assert!(settling.contains("Settling"), "{settling}");

    let start = |options: &[&str]| run(&stub, &[&["run"], &twice[..], options].concat());
    assert_eq!(code(&start(&["--dry-run"])?), 75);
    let output = start(&["--no-wait", "--", "true"])?;
    let messages = text(&output.stderr);
    assert!(
        messages.contains("GPU 0 changed in the meantime"),
        "{messages}"
    );
    assert_eq!(code(&output), 75);
    let output = start(&["--timeout", "3", "--", "true"])?;
    let messages = text(&output.stderr);
    assert!(messages.contains("timed out after 3s"), "{messages}");
    assert_eq!(code(&output), 75);
    Ok(())
}
