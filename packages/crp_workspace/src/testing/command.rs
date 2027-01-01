//! Synthetic command observations for pure component tests.

use std::io;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt as _;
#[cfg(windows)]
use std::os::windows::process::ExitStatusExt as _;
use std::process::ExitStatus;

use crate::command::CommandError;
use crate::{CommandFailedError, CommandIoError};

/// Creates a failed-command observation without starting a child process.
///
/// Component unit tests use this synthetic diagnostic to exercise consumers of the
/// subprocess boundary while retaining the actual `CommandError` source chain.
#[must_use]
pub fn command_failure(stderr: &str) -> CommandError {
    // Unix wait status encodes the exit code in the high byte; Windows accepts it directly.
    #[cfg(unix)]
    let status = {
        const FAILED_WAIT_STATUS: i32 = 0x0100;
        ExitStatus::from_raw(FAILED_WAIT_STATUS)
    };
    #[cfg(windows)]
    let status = ExitStatus::from_raw(1);

    CommandFailedError::new("cargo", status, stderr).into()
}

/// Creates an I/O command failure without requiring process execution to fail.
#[must_use]
pub fn command_io_failure() -> CommandError {
    CommandIoError::caused_by("cargo", io::Error::other("synthetic process failure")).into()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn command_failure_reports_nonzero_exit_and_stderr() {
        let error = command_failure("synthetic command failure");

        assert!(error.is_nonzero_exit());
        assert_eq!(error.stderr(), Some("synthetic command failure"));
    }

    #[test]
    fn command_io_failure_reports_non_exit_failure_without_stderr() {
        let error = command_io_failure();

        assert!(!error.is_nonzero_exit());
        assert!(error.stderr().is_none());
    }
}
