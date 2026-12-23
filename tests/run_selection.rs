//! `gq run` selection waiting: busy cards, timeouts, and bounded probes.

mod common;

use std::{
    fs,
    time::{Duration, Instant},
};

use anyhow::Result;
use common::{TempDir, code, gq, run, text, write_slow_stub, write_stub};

#[test]
fn busy_gpu_with_no_wait_exits_75() -> Result<()> {
    let dir = TempDir::new("busy")?;
    let stub = write_stub(&dir, &[(0, true)], &[])?;
    let output = run(&stub, &["run", "--no-wait", "--", "true"])?;

    assert_eq!(code(&output), 75, "stderr: {}", text(&output.stderr));
    assert!(
        text(&output.stderr).contains("no matching GPUs available after one attempt"),
        "stderr: {}",
        text(&output.stderr)
    );
    Ok(())
}

/// Waiting would not help.
#[test]
fn refuses_to_wait_for_more_memory_than_the_cards_have() -> Result<()> {
    let dir = TempDir::new("too-large")?;
    let stub = write_stub(&dir, &[(0, false), (1, false)], &[])?;
    // Card 0 is a smaller one.
    let (large, small) = ("49140 MiB, 48536 MiB", "24564 MiB, 23960 MiB");
    let script = fs::read_to_string(&stub)?;
    assert!(script.contains(large), "{script}");
    fs::write(&stub, script.replacen(large, small, 1))?;

    for (options, expected) in [
        (
            &["--min-vram", "48G"][..],
            "--min-vram asks for 49152 MiB, but the largest GPU has 49140 MiB\n",
        ),
        (
            &["-k", "2", "--min-vram", "40G"],
            "requested 2 GPUs, but at most 1 can be used; lower -k or --min-vram \
             (present: [0, 1])\n",
        ),
        (
            &["-i", "0", "--min-vram", "40G"],
            "no GPUs match the filter; present: [0, 1]; check --min-vram, --include/--exclude\n",
        ),
    ] {
        for command in ["run", "add"] {
            // The timeout only matters if this ever waits again.
            let args = [&[command, "--timeout", "5"], options, &["--", "true"]].concat();
            let output = run(&stub, &args)?;
            let stderr = text(&output.stderr);
            assert_eq!(code(&output), 64, "{command} {options:?}: {stderr}");
            assert!(
                stderr.ends_with(expected),
                "{command} {options:?}: {stderr}"
            );
        }
    }
    let print = [
        "run",
        "--min-vram",
        "40G",
        "--",
        "sh",
        "-c",
        "echo $GQ_CARDS",
    ];
    assert_eq!(text(&run(&stub, &print)?.stdout), "1\n");
    Ok(())
}

#[test]
fn timeout_exits_75() -> Result<()> {
    let dir = TempDir::new("timeout")?;
    let stub = write_stub(&dir, &[(0, true)], &[])?;
    let output = run(
        &stub,
        &["run", "--poll", "1", "--timeout", "1", "--", "true"],
    )?;

    assert_eq!(code(&output), 75, "stderr: {}", text(&output.stderr));
    assert!(
        text(&output.stderr).contains("timed out"),
        "stderr: {}",
        text(&output.stderr)
    );
    Ok(())
}

#[test]
fn probe_timeout_is_honored() -> Result<()> {
    let dir = TempDir::new("probe-timeout")?;
    let stub = write_slow_stub(&dir, 8)?;
    let sentinel = dir.path().join("sentinel");
    let started = Instant::now();
    let output = gq(&stub)
        .args([
            "run",
            "--poll",
            "1",
            "--timeout",
            "1",
            "--",
            "sh",
            "-c",
            r#"touch "$1""#,
            "sh",
        ])
        .arg(&sentinel)
        .output()?;
    let elapsed = started.elapsed();

    assert_eq!(code(&output), 75, "stderr: {}", text(&output.stderr));
    assert!(!sentinel.exists(), "job ran after the probe deadline");
    assert!(
        elapsed < Duration::from_secs(3),
        "probe was not bounded: {elapsed:?}"
    );
    Ok(())
}
