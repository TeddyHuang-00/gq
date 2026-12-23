//! `gq clean` forgets jobs that have ended.

mod common;

use std::{fs, path::Path};

use anyhow::{Context, Result};
use common::{
    Holder, TempDir, add, code, ended, gq, job, kill_gq, run, status, text, wait_for_pid,
    wait_until, write_stub,
};
use rustix::process::{Pid, Signal, kill_process};

fn clean(stub: &Path, jobs: &str) -> Result<String> {
    let output = run(stub, &["clean", jobs])?;
    assert_eq!(code(&output), 0, "stderr: {}", text(&output.stderr));
    Ok(text(&output.stderr))
}

fn ids(stub: &Path) -> Result<Vec<u64>> {
    let jobs = status(stub, &["--all"])?;
    Ok(jobs.iter().filter_map(|job| job["id"].as_u64()).collect())
}

/// The files below `dir`, without the directories.
fn files(dir: &Path) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            found.extend(files(&path)?);
        } else {
            let name = path.file_name().context("no name")?;
            found.push(name.to_string_lossy().into_owned());
        }
    }
    found.sort();
    Ok(found)
}

#[test]
fn removes_everything_about_jobs_that_have_ended() -> Result<()> {
    let dir = TempDir::new("clean")?;
    let stub = write_stub(&dir, &[(0, false), (1, false)], &[])?;
    add(&stub, &["--", "echo", "one"])?;
    add(&stub, &["--", "false"])?;
    assert_eq!(ended(&stub, 1)?["state"], "done");
    assert_eq!(ended(&stub, 2)?["state"], "failed");
    let holder = Holder::start(&stub, "holder", &[])?;
    holder.wait_started()?;
    let last = add(&stub, &["--after", "1,3", "--", "true"])?;

    // How the first job ended still matters to the last one.
    assert_eq!(
        clean(&stub, "--all")?,
        "gq: job 1 is still needed by one that starts after it\ngq: removed job 2\n"
    );
    assert_eq!(ids(&stub)?, [1, 3, 4]);
    assert_eq!(text(&run(&stub, &["log", "1"])?.stdout), "one\n");
    let refusal = clean(&stub, "3-4")?;
    assert!(
        refusal.starts_with("gq: job 3 is running on GPU 0 for"),
        "{refusal}"
    );
    assert!(
        refusal.ends_with("gq: there is nothing to clean up\n"),
        "{refusal}"
    );

    holder.finish()?;
    assert_eq!(ended(&stub, last)?["state"], "done");
    assert_eq!(clean(&stub, "1-4")?, "gq: removed 3 jobs\n");
    assert_eq!(ids(&stub)?, [0; 0]);
    assert_eq!(files(&dir.path().join("state"))?, ["last-id"]);
    assert_eq!(files(&dir.path().join("locks"))?, ["queue.lock"]);

    // Ids are never used twice.
    assert_eq!(add(&stub, &["--", "true"])?, 5);
    assert_eq!(code(&run(&stub, &["clean", "1"])?), 1);
    assert_eq!(code(&run(&stub, &["clean"])?), 64);
    Ok(())
}

#[test]
fn removes_a_job_that_was_killed_with_its_gq() -> Result<()> {
    let dir = TempDir::new("clean-lost")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let pid = dir.path().join("pid");
    let script = r#"echo $$ > "$0"; exec sleep 60"#;
    let id = add(&stub, &["--", "sh", "-c", script, &pid.to_string_lossy()])?;
    let pid = i32::try_from(wait_for_pid(&pid, 10)?)?;
    kill_gq(&stub, id)?;
    kill_process(Pid::from_raw(pid).context("no pid")?, Signal::KILL)?;
    wait_until(|| job(&stub, id).is_ok_and(|job| job["state"] == "lost"), 5)?;

    assert_eq!(clean(&stub, "1")?, "gq: removed job 1\n");
    assert_eq!(ids(&stub)?, [0; 0]);
    let output = gq(&stub).args(["clean", "--all"]).output()?;
    assert_eq!(text(&output.stderr), "gq: there is nothing to clean up\n");
    Ok(())
}
