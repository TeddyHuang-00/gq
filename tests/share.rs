//! Jobs with `--share` can use a card together.

mod common;

use std::path::Path;

use anyhow::Result;
use common::{Holder, TempDir, add, code, ended, job, run, text, write_stub};

/// What `gq list` says about each card.
fn cards(stub: &Path) -> Result<Vec<String>> {
    let table = text(&run(stub, &["list"])?.stdout);
    let cells = table
        .lines()
        .filter(|line| line.contains('%'))
        .filter_map(|line| line.split('│').nth(5));
    Ok(cells.map(|cell| cell.trim().to_owned()).collect())
}

/// The stub reports cards with 48 GiB that always look idle.
#[test]
fn fills_a_card_before_it_uses_the_next_one() -> Result<()> {
    let dir = TempDir::new("share")?;
    let stub = write_stub(&dir, &[(0, false), (1, false), (2, false)], &[])?;
    let small = &["--share", "20G"];
    let first = Holder::start(&stub, "first", small)?;
    assert_eq!(first.wait_started()?, "0");
    let others = ["second", "third", "fourth"].map(|name| {
        let job = Holder::start(&stub, name, small)?;
        Ok((job.wait_started()?, job))
    });
    let others = others.into_iter().collect::<Result<Vec<_>>>()?;
    let used = others.iter().map(|(card, _)| card.as_str());
    assert_eq!(used.collect::<Vec<_>>(), ["0", "1", "1"]);
    assert_eq!(cards(&stub)?, ["Jobs 1,2", "Jobs 3,4", "Available"]);

    // A job that does not share gets a card of its own.
    let alone = Holder::start(&stub, "alone", &[])?;
    assert_eq!(alone.wait_started()?, "2");
    let output = run(&stub, &["run", "--no-wait", "--share", "10G", "--", "true"])?;
    let stderr = text(&output.stderr);
    assert_eq!(code(&output), 75, "{stderr}");
    assert!(
        stderr.contains("needs 1 of 3 GPUs, 0 free (3 reserved)"),
        "{stderr}"
    );
    let output = run(&stub, &["run", "--no-wait", "--share", "7G", "--", "true"])?;
    assert_eq!(code(&output), 0, "{}", text(&output.stderr));

    first.finish()?;
    let output = run(&stub, &["run", "--no-wait", "--share", "10G", "--", "true"])?;
    assert_eq!(code(&output), 0, "{}", text(&output.stderr));
    for (_, job) in others {
        job.finish()?;
    }
    alone.finish()?;
    assert_eq!(cards(&stub)?, ["Available"; 3]);
    Ok(())
}

#[test]
fn a_whole_card_is_not_out_of_reach() -> Result<()> {
    let dir = TempDir::new("share-whole")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    let first = Holder::start(&stub, "first", &["--share", "50%"])?;
    first.wait_started()?;
    let whole = add(&stub, &["--", "sleep", "0.3"])?;
    // There is room for this one, but it would keep the other one waiting.
    let second = add(&stub, &["--share", "50%", "--", "true"])?;
    assert_eq!(
        job(&stub, whole)?["note"],
        "needs 1 of 1 GPUs, 0 free (1 reserved)"
    );
    assert_eq!(
        job(&stub, second)?["note"],
        "needs 1 of 1 GPUs, 0 free (1 reserved)"
    );
    first.finish()?;
    let (whole, second) = (ended(&stub, whole)?, ended(&stub, second)?);
    assert!(
        whole["ended"].as_u64() <= second["started"].as_u64(),
        "{whole} {second}"
    );
    Ok(())
}

#[test]
fn a_run_inside_a_job_that_shares_does_not_mind_the_others() -> Result<()> {
    let dir = TempDir::new("share-nested")?;
    // More is in use than an idle card may have.
    let stub = write_stub(&dir, &[(0, true)], &[])?;
    let options = ["run", "--max-vram", "2G", "--share", "2G", "--"];
    let inner = [
        env!("CARGO_BIN_EXE_gq"),
        "run",
        "--no-wait",
        "--",
        "echo",
        "inside",
    ];
    let output = run(&stub, &[&options[..], &inner].concat())?;
    assert_eq!(text(&output.stdout), "inside\n", "{}", text(&output.stderr));
    Ok(())
}

#[test]
fn refuses_a_share_that_makes_no_sense() -> Result<()> {
    let dir = TempDir::new("share-refused")?;
    let stub = write_stub(&dir, &[(0, false)], &[])?;
    for (share, expected) in [
        ("0", "the job needs some memory"),
        ("much", "expected a number"),
        (
            "50G",
            "--share asks for 51200 MiB, but the largest GPU has 49140 MiB",
        ),
    ] {
        for command in ["run", "add"] {
            let output = run(&stub, &[command, "--share", share, "--", "true"])?;
            let stderr = text(&output.stderr);
            assert_eq!(code(&output), 64, "{share}: {stderr}");
            assert!(stderr.contains(expected), "{share}: {stderr}");
        }
    }
    Ok(())
}
