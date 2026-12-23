//! `gq status` shows what became of the jobs.

mod common;

use anyhow::Result;
use common::{
    Holder, TempDir, add, code, ended, gq, job, kill_gq, run, status, text, wait_for_exit,
    write_stub,
};
use serde_json::json;

#[test]
fn tells_why_jobs_wait() -> Result<()> {
    let dir = TempDir::new("status-reasons")?;
    let stub = write_stub(&dir, &[(0, false), (1, true), (2, false)], &[])?;
    let holder = Holder::start(&stub, "holder", &["-i", "0"])?;
    holder.wait_started()?;
    add(&stub, &["-k", "3", "--", "true"])?;
    add(&stub, &["--", "true"])?;
    add(&stub, &["--", "true"])?;
    add(&stub, &["-i", "2", "--", "sleep", "5"])?;

    let jobs = status(&stub, &[])?;
    let seen = jobs
        .iter()
        .map(|job| json!([job["id"], job["state"], job["gpus"], job["note"]]))
        .collect::<Vec<_>>();
    assert_eq!(
        seen,
        [
            json!([1, "running", [0], null]),
            json!([
                2,
                "waiting",
                [],
                "needs 3 of 3 GPUs, 1 free (1 reserved, 1 in use)"
            ]),
            json!([
                3,
                "waiting",
                [],
                "needs 1 of 3 GPUs, 0 free (1 reserved, 1 kept for jobs ahead, 1 in use)"
            ]),
            json!([4, "waiting", [], "behind job 3"]),
            json!([
                5,
                "waiting",
                [],
                "needs 1 of 1 GPUs, 0 free (1 kept for jobs ahead)"
            ]),
        ]
    );
    let csv = text(&run(&stub, &["status", "--format", "csv", "2,4"])?.stdout);
    let lines = csv.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 3, "{csv}");
    assert!(
        lines[2].starts_with("4,waiting,0,,,,behind job 3,"),
        "{csv}"
    );
    assert!(lines[1].contains(",,,-k 3,true,"), "{csv}");
    assert!(lines[2].contains(",,,,true,"), "{csv}");
    let details = text(&run(&stub, &["status", "5"])?.stdout);
    let expected = "\n  Options    -i 2\n  Command    sleep 5\n";
    assert!(details.contains(expected), "{details}");
    holder.finish()?;
    Ok(())
}

#[test]
fn remembers_runs_that_started() -> Result<()> {
    let dir = TempDir::new("status-history")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let options = ["-q", "run", "--env", "NAME=a b"];
    let output = run(&stub, &[&options[..], &["sh", "-c", "exit 7"]].concat())?;
    assert_eq!(code(&output), 7);
    // This one has nothing to run, and that one finds no card.
    run(&stub, &["run", "--dry-run"])?;
    run(
        &stub,
        &["run", "--no-wait", "--max-vram", "1M", "--", "true"],
    )?;

    let jobs = status(&stub, &[])?;
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    let job = &jobs[0];
    assert_eq!(job["state"], "failed", "{job}");
    assert_eq!(job["exit_code"], 7, "{job}");
    assert_eq!(job["command"], json!(["sh", "-c", "exit 7"]), "{job}");
    assert_eq!(job["log"], json!(null), "{job}");
    assert!(job["ended"].as_u64() >= job["started"].as_u64(), "{job}");

    let details = text(&run(&stub, &["status", "1"])?.stdout);
    assert!(
        details.contains("failed with exit code 7 on GPU 0 after"),
        "{details}"
    );
    let expected = "\n  Options    --env 'NAME=a b'\n  Command    sh -c 'exit 7'\n";
    assert!(details.contains(expected), "{details}");
    Ok(())
}

#[test]
fn notices_jobs_that_were_killed() -> Result<()> {
    let dir = TempDir::new("status-lost")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let mut holder = Holder::start(&stub, "holder", &[])?;
    holder.wait_started()?;
    let id = add(&stub, &["--", "true"])?;
    assert_eq!(job(&stub, id)?["state"], "waiting");

    // The command of a killed gq goes on, and so does its reservation.
    kill_gq(&stub, 1)?;
    wait_for_exit(&mut holder.child, 5)?;
    let orphan = job(&stub, 1)?;
    assert_eq!(orphan["state"], "running", "{orphan}");
    let note = "gq was killed, so the exit code will be unknown";
    assert_eq!(orphan["note"], note);
    assert_eq!(job(&stub, id)?["state"], "waiting");

    // A background job that dies while it waits is not forgotten.
    kill_gq(&stub, id)?;
    let lost = ended(&stub, id)?;
    assert_eq!(lost["state"], "lost", "{lost}");
    assert_eq!(
        lost["note"],
        "killed together with gq, or the host went down"
    );
    assert_eq!(lost["gpus"], json!([]), "{lost}");

    holder.release()?;
    let lost = ended(&stub, 1)?;
    assert_eq!(lost["state"], "lost", "{lost}");
    assert_eq!(lost["gpus"], json!([0]), "{lost}");
    Ok(())
}

#[test]
fn bare_gq_shows_cards_and_jobs() -> Result<()> {
    let dir = TempDir::new("status-overview")?;
    let stub = write_stub(&dir, &[(0, false), (1, false)], &[])?;
    let empty = gq(&stub).output()?;
    assert_eq!(code(&empty), 0);
    assert!(text(&empty.stdout).contains("Available"));
    assert!(text(&empty.stderr).contains("`gq --help`"));

    let holder = Holder::start(&stub, "holder", &[])?;
    holder.wait_started()?;
    let screen = text(&gq(&stub).output()?.stdout);
    assert!(screen.contains("│   Job 1   │"), "{screen}");
    assert!(screen.contains("│ 1   │ running │ 0    │"), "{screen}");
    holder.finish()?;

    // Without the driver there is nothing to say about the cards.
    let output = gq(&stub).env("GQ_NVIDIA_SMI", "/bin/false").output()?;
    assert_eq!(code(&output), 1);
    let screen = text(&output.stdout);
    assert!(screen.contains("│ 1   │ done  │ 0    │"), "{screen}");
    assert!(text(&output.stderr).starts_with("Error: "));
    Ok(())
}
