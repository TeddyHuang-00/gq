//! A `gq run` inside a job uses the cards of that job.

mod common;

use anyhow::Result;
use common::{
    Holder, TempDir, add, code, ended, gq, job, run, status, text, wait_until, write_stub,
};
use serde_json::json;

const GQ: &str = env!("CARGO_BIN_EXE_gq");

#[test]
fn shares_the_cards_of_the_job_around_it() -> Result<()> {
    let dir = TempDir::new("nested")?;
    let stub = write_stub(&dir, &[(0, false), (1, false), (2, false)], &[])?;
    // Nothing is left for this one, but that does not concern a job inside.
    let holder = Holder::start(&stub, "holder", &["-i", "2"])?;
    holder.wait_started()?;
    let script = r#"
        "$0" run -k 3 -- true; echo "$?"
        "$0" run -k 2 --dry-run
        for _ in 1 2 3 4; do
            "$0" run -- sh -c 'mkdir "$0/$GQ_CARDS" && sleep 0.2 && rmdir "$0/$GQ_CARDS" &&
                echo "$CUDA_VISIBLE_DEVICES"' "$1" &
        done
        wait
    "#;
    let options = ["run", "-k", "2", "--", "sh", "-c", script, GQ];
    let output = run(
        &stub,
        &[&options[..], &[&dir.path().to_string_lossy()]].concat(),
    )?;
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    let mut lines = stdout.lines().collect::<Vec<_>>();
    assert_eq!(lines[..2], ["64", "would run on GPUs 0,1"], "{stderr}");
    lines[2..].sort_unstable();
    assert_eq!(lines[2..], ["0", "0", "1", "1"], "{stderr}");
    let expected = "a run inside job 2 can only use the GPUs of that job";
    assert!(stderr.contains(expected), "{stderr}");
    assert!(
        stderr.contains("is queued inside job 2: needs 1 of 2 GPUs"),
        "{stderr}"
    );
    holder.finish()?;

    // To wait for the jobs around it would take forever.
    let wait = [GQ, "run", "--", GQ, "run", "--", GQ, "wait"];
    assert_eq!(code(&run(&stub, &wait[1..])?), 0);
    Ok(())
}

#[test]
fn a_session_goes_ahead_of_the_queue_on_its_own_card() -> Result<()> {
    let dir = TempDir::new("nested-session")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let session = Holder::start(&stub, "session", &[])?;
    assert_eq!(session.wait_started()?, "0");
    let waiting = add(&stub, &["--", "true"])?;

    let inside = |args: &[&str]| {
        let mut command = gq(&stub);
        command
            .env("GQ_JOB_ID", "1")
            .env("GQ_CARDS", "0")
            .args(args);
        command
    };
    let mut nested = inside(&["run", "--", "sleep", "60"]).spawn()?;
    wait_until(
        || job(&stub, 3).is_ok_and(|job| job["state"] == "running"),
        5,
    )?;
    let jobs = status(&stub, &[])?;
    let inside_of = jobs.iter().map(|job| job["inside"].clone());
    assert_eq!(
        inside_of.collect::<Vec<_>>(),
        [json!(null), json!(null), json!(1)]
    );
    assert_eq!(jobs[1]["note"], "needs 1 of 1 GPUs, 0 free (1 reserved)");
    let table = text(&run(&stub, &["status"])?.stdout);
    assert!(table.contains("inside job 1"), "{table}");
    let second = inside(&["run", "--no-wait", "--", "true"]).output()?;
    assert_eq!(code(&second), 75, "two jobs inside share a card");
    // A background job stands on its own.
    let added = inside(&["add", "--", "true"]).output()?;
    assert_eq!(text(&added.stdout), "5\n");
    assert_eq!(job(&stub, 5)?["note"], "behind job 2");

    // A job that outlives the one around it keeps the card.
    session.finish()?;
    assert_eq!(job(&stub, waiting)?["state"], "waiting");
    run(&stub, &["cancel", "3"])?;
    nested.wait()?;
    assert_eq!(ended(&stub, waiting)?["state"], "done");
    // The session is over, so its variables mean nothing any more.
    let late = inside(&["run", "--", "true"]).output()?;
    assert_eq!(code(&late), 0, "stderr: {}", text(&late.stderr));
    assert_eq!(status(&stub, &["6"])?[0]["inside"], json!(null));
    Ok(())
}
