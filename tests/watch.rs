//! Runs that probe their cards several times before they start.

mod common;

use anyhow::Result;
use common::{Holder, TempDir, code, job, run, send, text, wait_for_exit, wait_until, write_stub};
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
