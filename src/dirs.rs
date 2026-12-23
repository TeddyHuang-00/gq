//! XDG base directories.

use std::{env, ffi::OsString, path::PathBuf};

/// Returns `variable` when it holds an absolute path, otherwise `fallback`
/// under an absolute `HOME`.
pub fn xdg(variable: &str, fallback: &str) -> Option<PathBuf> {
    resolve(env::var_os(variable), env::var_os("HOME"), fallback)
}

fn resolve(xdg: Option<OsString>, home: Option<OsString>, fallback: &str) -> Option<PathBuf> {
    let absolute = |path: OsString| Some(PathBuf::from(path)).filter(|path| path.is_absolute());
    xdg.and_then(absolute)
        .or_else(|| home.and_then(absolute).map(|home| home.join(fallback)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn falls_back_to_a_directory_under_home() {
        let resolve = |xdg: Option<&str>, home: Option<&str>| {
            resolve(xdg.map(OsString::from), home.map(OsString::from), ".config")
        };
        assert_eq!(resolve(Some("/xdg"), Some("/home/u")), Some("/xdg".into()));
        for unusable in [None, Some(""), Some("relative")] {
            assert_eq!(
                resolve(unusable, Some("/home/u")),
                Some("/home/u/.config".into()),
                "xdg: {unusable:?}"
            );
            assert_eq!(resolve(None, unusable), None, "home: {unusable:?}");
        }
    }
}
