//! File locks.
//!
//! `flock` locks belong to an open file, not to a process. A child that
//! inherits the file holds the lock too, and the kernel releases it when the
//! last holder is gone, however that happens.

use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use rustix::{
    fs::{FlockOperation, flock},
    io::Errno,
};

/// How long to wait for a lock that is only ever held for a moment.
const PATIENCE: Duration = Duration::from_secs(10);
/// Pause between two attempts to take a lock.
const RETRY: Duration = Duration::from_millis(2);

/// Opens `path`, creating it when needed, and takes its lock.
///
/// # Errors
///
/// The file cannot be opened or locked, or somebody else keeps the lock.
pub fn acquire(path: &Path) -> Result<File> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("cannot open lock file {}", path.display()))?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            // A cleaner of old temporary files can remove the file between
            // the two calls. A lock on a removed file excludes nobody.
            Ok(()) if is_current(&file, path) => return Ok(file),
            Ok(()) => {}
            Err(Errno::WOULDBLOCK) if Instant::now() < deadline => thread::sleep(RETRY),
            Err(Errno::WOULDBLOCK) => bail!(
                "another gq process has kept {} locked for {}s; is it stopped?",
                path.display(),
                PATIENCE.as_secs()
            ),
            Err(err) => {
                return Err(io::Error::from(err))
                    .with_context(|| format!("cannot lock {}", path.display()));
            }
        }
    }
}

/// Whether anybody holds the lock on `path`.
pub fn is_held(path: &Path) -> bool {
    File::open(path).is_ok_and(|file| {
        matches!(
            flock(&file, FlockOperation::NonBlockingLockShared),
            Err(Errno::WOULDBLOCK)
        )
    })
}

/// Whether `file` is the lock file at `path` and holds its lock.
pub fn is_ours(file: &File, path: &Path) -> bool {
    is_current(file, path) && flock(file, FlockOperation::NonBlockingLockExclusive).is_ok()
}

/// Releases the lock on `file` for every process that inherited it.
pub fn release(file: &File) {
    if let Err(err) = flock(file, FlockOperation::Unlock) {
        log::warn!("cannot release a lock: {err}");
    }
}

/// Whether `path` still names the open `file`.
fn is_current(file: &File, path: &Path) -> bool {
    let id = |metadata: fs::Metadata| (metadata.dev(), metadata.ino());
    matches!(
        (file.metadata().map(id), fs::metadata(path).map(id)),
        (Ok(open), Ok(named)) if open == named
    )
}
