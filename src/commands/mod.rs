pub mod add;
pub mod cancel;
pub mod clean;
pub mod list;
pub mod logs;
pub mod retry;
pub mod run;
pub mod status;
pub mod topo;
pub mod wait;

mod filtering;

/// Tells the user what gq is doing, unless `--quiet` is set.
///
/// Unlike a log line, it is shown by default and does not mean trouble.
macro_rules! notice {
    ($($message:tt)*) => {
        if log::log_enabled!(log::Level::Error) {
            eprintln!("gq: {}", format_args!($($message)*));
        }
    };
}
use notice;

/// Exit code for a request that cannot be satisfied (usage error).
pub const USAGE_ERROR: u8 = 64;

/// Exit code signaling a transient failure worth retrying later.
pub const TEMPORARY_FAILURE: u8 = 75;

/// How a gq command ends.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Exit {
    pub code: u8,
    /// What went wrong, unless the code says it all.
    pub reason: Option<String>,
}

impl Exit {
    /// The command succeeded.
    pub const OK: Self = Self::code(0);

    /// The command ends with `code`, which needs no explanation.
    pub const fn code(code: u8) -> Self {
        Self { code, reason: None }
    }

    /// The command ends with `code` because of a problem to report.
    pub fn because(code: u8, reason: impl Into<String>) -> Self {
        Self {
            code,
            reason: Some(reason.into()),
        }
    }

    /// Tells the user what went wrong, if there is anything to tell.
    pub fn report(&self) {
        if let Some(reason) = &self.reason {
            let level = if self.code == TEMPORARY_FAILURE {
                log::Level::Warn
            } else {
                log::Level::Error
            };
            log::log!(level, "{reason}");
        }
    }
}
