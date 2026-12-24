//! `gq retry` queues jobs again.

mod common;

use std::fs;

use anyhow::Result;
use common::{Holder, TempDir, add, code, ended, gq, job, run, status, text, write_stub};

/// The ids that a command has printed.
fn ids(stdout: &[u8]) -> Vec<String> {
    text(stdout).lines().map(str::to_owned).collect()
}

#[test]
fn repeats_what_did_not_succeed() -> Result<()> {
    let dir = TempDir::new("retry")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let work = dir.path().join("work");
    fs::create_dir_all(work.join("sub"))?;
    let add = |options: &[&str], script: &str| -> Result<()> {
        let output = gq(&stub)
            .current_dir(&work)
            .env("VALUE", "old")
            .args([&["add"], options, &["--", "sh", "-c", script]].concat())
            .output()?;
        assert_eq!(code(&output), 0, "stderr: {}", text(&output.stderr));
        Ok(())
    };
    // The first job must not fail before the second one is queued.
    let first = "until [ -e ../go ]; do sleep 0.02; done; echo $VALUE; cat input";
    add(&["--dir", "sub"], first)?;
    add(&["--after", "1"], "echo second")?;
    add(&[], "echo third")?;
    fs::write(work.join("go"), "")?;
    assert_eq!(ended(&stub, 1)?["state"], "failed");
    assert_eq!(ended(&stub, 2)?["state"], "failed");
    assert_eq!(ended(&stub, 3)?["state"], "done");

    // The second job alone would not get far.
    let output = run(&stub, &["retry", "2"])?;
    assert_eq!(code(&output), 1);
    let expected = "Error: cannot retry job 2: cannot start after job 1, which did not succeed\n";
    assert_eq!(text(&output.stderr), expected);

    fs::write(work.join("sub/input"), "data\n")?;
    let output = gq(&stub)
        .env("VALUE", "new")
        .args(["retry", "1-3"])
        .output()?;
    let stderr = text(&output.stderr);
    assert_eq!(code(&output), 0, "stderr: {stderr}");
    assert_eq!(ids(&output.stdout), ["4", "5"]);
    assert!(
        stderr.starts_with("gq: job 3 is done on GPU 0 after"),
        "{stderr}"
    );
    assert_eq!(ended(&stub, 4)?["state"], "done");
    assert_eq!(ended(&stub, 5)?["state"], "done");
    assert_eq!(text(&run(&stub, &["log", "4"])?.stdout), "new\ndata\n");
    assert_eq!(job(&stub, 4)?["directory"], job(&stub, 1)?["directory"]);
    assert!(job(&stub, 5)?["started"].as_u64() >= job(&stub, 4)?["ended"].as_u64());

    let output = run(&stub, &["retry", "3-5"])?;
    assert_eq!((code(&output), ids(&output.stdout).len()), (1, 0));
    let output = run(&stub, &["retry", "--force", "5,3"])?;
    assert_eq!((code(&output), ids(&output.stdout).len()), (0, 2));
    assert_eq!(ended(&stub, 7)?["state"], "done");
    Ok(())
}

#[test]
fn repeats_a_run_in_the_background() -> Result<()> {
    let dir = TempDir::new("retry-run")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let flag = dir.path().join("flag");
    let script = r#"test -e "$0" && echo "GPU $GQ_CARDS""#;
    let options = ["run", "--no-wait", "--", "sh", "-c", script];
    let output = run(&stub, &[&options[..], &[&flag.to_string_lossy()]].concat())?;
    assert_eq!(code(&output), 1);
    let holder = Holder::start(&stub, "holder", &[])?;
    holder.wait_started()?;

    fs::write(&flag, "")?;
    let output = run(&stub, &["retry", "1-2"])?;
    let stderr = text(&output.stderr);
    assert_eq!(ids(&output.stdout), ["3"], "{stderr}");
    assert!(
        stderr.starts_with("gq: job 2 is running on GPU 0"),
        "{stderr}"
    );
    assert_eq!(job(&stub, 3)?["state"], "waiting");
    holder.finish()?;
    assert_eq!(ended(&stub, 3)?["state"], "done");
    assert_eq!(text(&run(&stub, &["log", "3"])?.stdout), "GPU 0\n");
    Ok(())
}

#[test]
fn queues_nothing_unless_every_job_can_run() -> Result<()> {
    let dir = TempDir::new("retry-problem")?;
    let stub = write_stub(&dir, &[(0, false), (1, false)], &[])?;
    let work = dir.path().join("work");
    fs::create_dir(&work)?;
    add(&stub, &["--", "false"])?;
    add(&stub, &["-k", "2", "--", "false"])?;
    let output = gq(&stub)
        .current_dir(&work)
        .args(["add", "--", "false"])
        .output()?;
    assert_eq!(code(&output), 0);
    for id in 1..=3 {
        assert_eq!(ended(&stub, id)?["state"], "failed");
    }

    // One of the cards has disappeared since, and so has a directory.
    let output = gq(&stub)
        .env("GQ_NVIDIA_SMI", write_stub(&dir, &[(0, false)], &[])?)
        .args(["retry", "1-2"])
        .output()?;
    let stderr = text(&output.stderr);
    assert_eq!(code(&output), 64, "{stderr}");
    assert!(
        stderr.contains("cannot retry job 2: requested 2 GPUs"),
        "{stderr}"
    );
    fs::remove_dir(&work)?;
    let output = run(&stub, &["retry", "1,3"])?;
    let stderr = text(&output.stderr);
    assert_eq!(code(&output), 1, "{stderr}");
    let expected = "Error: cannot retry job 3: cannot change the directory to";
    assert!(stderr.starts_with(expected), "{stderr}");

    assert_eq!(status(&stub, &["--all"])?.len(), 3);
    assert_eq!(code(&run(&stub, &["retry"])?), 64);
    Ok(())
}
