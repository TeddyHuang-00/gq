//! A card belongs to one `gq run` at a time, whatever `nvidia-smi` shows.
//!
//! The stub always reports the same usage, like a card whose job is still
//! loading its data.

mod common;

use std::path::Path;

use anyhow::{Context, Result};
use common::{Holder, TempDir, code, gq, run, text, wait_for_pid, wait_until, write_stub};
use rustix::process::{Pid, Signal, kill_process};

#[test]
fn simultaneous_runs_get_different_cards() -> Result<()> {
    let dir = TempDir::new("simultaneous")?;
    let stub = write_stub(&dir, &[(0, false), (1, false), (2, false), (3, false)], &[])?;
    let jobs = ["a", "b", "c", "d"].map(|name| Holder::start(&stub, name, &[]));
    let jobs = jobs.into_iter().collect::<Result<Vec<_>>>()?;
    let mut cards = jobs
        .iter()
        .map(Holder::wait_started)
        .collect::<Result<Vec<_>>>()?;
    cards.sort();
    assert_eq!(cards, ["0", "1", "2", "3"]);

    // All cards still look idle, but none is left.
    let output = run(&stub, &["run", "--no-wait", "--", "true"])?;
    assert_eq!(code(&output), 75);
    assert!(
        text(&output.stderr).contains("needs 1 of 4 GPUs, 0 free (4 reserved)"),
        "stderr: {}",
        text(&output.stderr)
    );

    for job in jobs {
        assert_eq!(job.finish()?, Some(0));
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

    let job = Holder::start(&stub, "job", &[])?;
    assert_eq!(job.wait_started()?, "0");
    for _ in 0..2 {
        assert_eq!(text(&run(&stub, &preview)?.stdout), "would run on GPUs 1\n");
    }
    assert_eq!(job.finish()?, Some(0));
    Ok(())
}

#[test]
fn list_names_the_job_that_holds_a_card() -> Result<()> {
    let dir = TempDir::new("list-reserved")?;
    let stub = write_stub(&dir, &[(0, false), (1, false), (2, true)], &[])?;
    let job = Holder::start(&stub, "job", &[])?;
    assert_eq!(job.wait_started()?, "0");
    let listed = |format| run(&stub, &["list", "--format", format]);
    let statuses = || -> Result<Vec<String>> {
        let table = text(&listed("pretty")?.stdout);
        let cells = table
            .lines()
            .filter(|line| line.contains('%'))
            .filter_map(|line| line.split('│').nth(5));
        Ok(cells.map(|cell| cell.trim().to_owned()).collect())
    };
    assert_eq!(statuses()?, ["Job 1", "Available", "In use"]);

    assert_eq!(
        text(&listed("csv")?.stdout),
        "index,memory_total_mib,memory_used_mib,memory_free_mib,utilization_percent,status,jobs\n\
         0,49140.0,5.0,48536.0,0.0,Reserved,1\n\
         1,49140.0,5.0,48536.0,0.0,Available,\n\
         2,49140.0,1024.0,48116.0,0.0,In use,\n"
    );
    let json = text(&listed("json")?.stdout);
    assert!(
        json.contains(r#""status":"Reserved","jobs":[1]}"#),
        "{json}"
    );
    assert!(
        json.contains(r#""status":"Available","jobs":[]}"#),
        "{json}"
    );

    // An idle card is not free for all while a job ahead collects cards.
    let wide = Holder::start(&stub, "wide", &["-k", "2", "-i", "0-1"])?;
    wide.wait_queued()?;
    assert_eq!(statuses()?, ["Job 1", "For job 2", "In use"]);

    job.finish()?;
    wide.finish()?;
    assert_eq!(statuses()?, ["Available", "Available", "In use"]);
    Ok(())
}

#[test]
fn refuses_a_queue_that_depends_on_the_directory() -> Result<()> {
    let dir = TempDir::new("relative-queue")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    for variable in ["GQ_STATE_DIR", "GQ_RUNTIME_DIR"] {
        for args in [&["run", "--", "true"][..], &["status"]] {
            let output = gq(&stub).env(variable, "queue").args(args).output()?;
            assert_eq!(code(&output), 1, "{variable} {args:?}");
            let expected = format!("Error: {variable} must be an absolute path\n");
            assert_eq!(text(&output.stderr), expected);
        }
    }
    Ok(())
}

#[test]
fn cards_stay_reserved_while_the_command_outlives_a_killed_gq() -> Result<()> {
    let dir = TempDir::new("killed-gq")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let mut job = Holder::start(&stub, "job", &[])?;
    assert_eq!(job.wait_started()?, "0");
    job.child.kill()?;
    job.child.wait()?;

    let attempt = || run(&stub, &["run", "--no-wait", "--", "true"]).map(|output| code(&output));
    assert_eq!(attempt()?, 75, "the command still runs on the card");
    job.release()?;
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
