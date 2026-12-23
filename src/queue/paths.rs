//! Where the queue lives.

use std::{
    env,
    fs::{self, DirBuilder},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use rustix::{process::getuid, system::uname};

use crate::dirs;

/// The directory with this user's jobs on this host. Home directories are
/// often shared between hosts, but cards are not.
pub fn state() -> Result<PathBuf> {
    let base = match configured("GQ_STATE_DIR")? {
        Some(dir) => dir,
        None => dirs::xdg("XDG_STATE_HOME", ".local/state")
            .context("cannot locate the job queue; set HOME or GQ_STATE_DIR")?
            .join("gq"),
    };
    let host = uname().nodename().to_string_lossy().into_owned();
    Ok(base.join(if host.is_empty() { "localhost" } else { &host }))
}

/// The directory with the locks for the jobs in `state`.
///
/// It is on a local disk, as locks on network file systems are unreliable, and
/// not in `XDG_RUNTIME_DIR`, which disappears when the user logs out. `TMPDIR`
/// is ignored because all processes must agree on one place.
pub fn locks(state: &Path) -> Result<PathBuf> {
    let base = configured("GQ_RUNTIME_DIR")?.unwrap_or_else(|| PathBuf::from("/tmp"));
    Ok(base
        .join(format!("gq-{}", getuid().as_raw()))
        .join(state.strip_prefix("/").unwrap_or(state)))
}

/// The directory that `variable` names, if it is set.
fn configured(variable: &str) -> Result<Option<PathBuf>> {
    let dir = env::var_os(variable).filter(|dir| !dir.is_empty());
    let dir = dir.map(PathBuf::from);
    // A relative path would lead gq to another queue in every directory, and
    // two queues do not know about each other's jobs.
    ensure!(
        dir.as_ref().is_none_or(|dir| dir.is_absolute()),
        "{variable} must be an absolute path"
    );
    Ok(dir)
}

/// Creates `path` and its missing parents for this user alone.
pub fn create(path: &Path) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("cannot create {}", path.display()))
}

/// Creates the lock directory. Everybody can write to `/tmp`, so somebody else
/// may have put a directory of theirs in its place.
pub fn create_locks(path: &Path) -> Result<()> {
    let user = format!("gq-{}", getuid().as_raw());
    if let Some(private) = path.ancestors().find(|dir| dir.ends_with(&user)) {
        if let Some(base) = private.parent() {
            create(base)?;
        }
        match DirBuilder::new().mode(0o700).create(private) {
            Err(err) if err.kind() != io::ErrorKind::AlreadyExists => {
                return Err(err).with_context(|| format!("cannot create {}", private.display()));
            }
            _ => {}
        }
        let metadata = fs::symlink_metadata(private)
            .with_context(|| format!("cannot inspect {}", private.display()))?;
        ensure!(
            metadata.is_dir()
                && metadata.uid() == getuid().as_raw()
                && metadata.mode() & 0o022 == 0,
            "{} is not a private directory of this user; remove it, or set GQ_RUNTIME_DIR to a \
             directory on a local disk",
            private.display()
        );
    }
    create(path)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    #[test]
    fn rejects_a_lock_directory_that_others_can_change() -> Result<()> {
        let base = env::temp_dir().join(format!("gq-paths-{}", std::process::id()));
        let private = base.join(format!("gq-{}", getuid().as_raw()));
        let locks = private.join("state/host");

        create_locks(&locks)?;
        assert_eq!(fs::metadata(&private)?.mode() & 0o777, 0o700);
        create_locks(&locks)?;

        fs::set_permissions(&private, fs::Permissions::from_mode(0o777))?;
        let writable = create_locks(&locks);
        fs::remove_dir_all(&private)?;
        symlink("/tmp", &private)?;
        let link = create_locks(&locks);
        fs::remove_dir_all(&base)?;

        for result in [writable, link] {
            let error = result.err().context("the directory was accepted")?;
            assert!(format!("{error}").contains("GQ_RUNTIME_DIR"), "{error}");
        }
        Ok(())
    }
}
