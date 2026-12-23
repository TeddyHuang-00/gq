//! A card belongs to one `gq run` at a time, whatever `nvidia-smi` shows.
//!
//! The stub always reports the same usage, like a card whose job is still
//! loading its data.

mod common;

use std::{
    fs,
    path::Path,
    process::{Child, Stdio},
};

use anyhow::{Context, Result};
use common::{TempDir, code, gq, run, text, wait_for_exit, wait_for_pid, wait_until, write_stub};
use rustix::process::{Pid, Signal, kill_process};

/// Reports its cards, then runs until the test creates the `release` file.
const HOLD: &str = r#"
    echo "$GQ_CARDS" > "$1/$$.tmp" && mv "$1/$$.tmp" "$1/$$.cards"
    while [ ! -e "$1/release" ]; do sleep 0.02; done
"#;

/// Starts a job that holds its cards until [`release`].
fn hold(stub: &Path, dir: &TempDir) -> Result<Child> {
    gq(stub)
        .args(["run", "--", "sh", "-c", HOLD, "sh"])
        .arg(dir.path())
        .stderr(Stdio::inherit())
        .spawn()
        .context("cannot spawn gq")
}

/// Lets all jobs from [`hold`] end.
fn release(dir: &TempDir) -> Result<()> {
    Ok(fs::write(dir.path().join("release"), "")?)
}

/// The cards of the running [`hold`] jobs, once there are `jobs` of them.
fn held_cards(dir: &TempDir, jobs: usize) -> Result<Vec<String>> {
    let held = || -> Result<Vec<String>> {
        let mut cards = Vec::new();
        for entry in fs::read_dir(dir.path())? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "cards")
            {
                cards.push(fs::read_to_string(path)?.trim().to_owned());
            }
        }
        cards.sort();
        Ok(cards)
    };
    wait_until(|| held().is_ok_and(|cards| cards.len() >= jobs), 10)?;
    held()
}

#[test]
fn simultaneous_runs_get_different_cards() -> Result<()> {
    let dir = TempDir::new("simultaneous")?;
    let stub = write_stub(&dir, &[(0, false), (1, false), (2, false), (3, false)], &[])?;
    let mut jobs = (0..4)
        .map(|_| hold(&stub, &dir))
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(held_cards(&dir, 4)?, ["0", "1", "2", "3"]);

    // All cards still look idle, but none is left.
    let output = run(&stub, &["run", "--no-wait", "--", "true"])?;
    assert_eq!(code(&output), 75);
    assert!(
        text(&output.stderr).contains("0/4 candidate GPUs idle; need 1; 4 reserved"),
        "stderr: {}",
        text(&output.stderr)
    );

    release(&dir)?;
    for job in &mut jobs {
        assert!(wait_for_exit(job, 5)?.success());
    }
    let output = run(&stub, &["run", "--no-wait", "-k", "4", "--", "true"])?;
    assert_eq!(code(&output), 0, "stderr: {}", text(&output.stderr));
    Ok(())
}

#[test]
fn dry_run_skips_reserved_cards_and_reserves_none() -> Result<()> {
    let dir = TempDir::new("dry-run-reserved")?;
    let stub = write_stub(&dir, &[(0, false), (1, false)], &[])?;
    let preview = ["run", "--dry-run"];
    assert_eq!(text(&run(&stub, &preview)?.stdout), "would run on GPUs 0\n");
    assert!(!dir.path().join("state").exists(), "a dry run made a queue");

    let mut job = hold(&stub, &dir)?;
    assert_eq!(held_cards(&dir, 1)?, ["0"]);
    for _ in 0..2 {
        assert_eq!(text(&run(&stub, &preview)?.stdout), "would run on GPUs 1\n");
    }
    release(&dir)?;
    wait_for_exit(&mut job, 5)?;
    Ok(())
}

#[test]
fn cards_stay_reserved_while_the_command_outlives_a_killed_gq() -> Result<()> {
    let dir = TempDir::new("killed-gq")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let mut job = hold(&stub, &dir)?;
    assert_eq!(held_cards(&dir, 1)?, ["0"]);
    job.kill()?;
    job.wait()?;

    let attempt = || run(&stub, &["run", "--no-wait", "--", "true"]).map(|output| code(&output));
    assert_eq!(attempt()?, 75, "the command still runs on the card");
    release(&dir)?;
    wait_until(|| attempt().is_ok_and(|code| code == 0), 5)
        .context("the card stayed reserved after the command ended")
}

#[test]
fn a_process_left_behind_does_not_keep_the_card() -> Result<()> {
    let dir = TempDir::new("left-behind")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let pidfile = dir.path().join("pid");
    let status = gq(&stub)
        .args(["run", "--", "sh", "-c"])
        .arg(r#"sleep 30 > /dev/null 2>&1 & echo $! > "$1""#)
        .arg("sh")
        .arg(&pidfile)
        .status()?;
    assert!(status.success());
    let left = wait_for_pid(&pidfile, 5)?;
    let alive = Path::new("/proc").join(left.to_string()).exists();

    let output = run(&stub, &["run", "--no-wait", "--", "true"])?;
    let left = i32::try_from(left).ok().and_then(Pid::from_raw);
    kill_process(left.context("invalid pid")?, Signal::KILL)?;
    assert!(alive, "the background process ended early");
    assert_eq!(code(&output), 0, "stderr: {}", text(&output.stderr));
    Ok(())
}
