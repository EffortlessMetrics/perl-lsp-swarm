//! Stopping where an uncaught `die` or a `warn` happens (#9081).
//!
//! perl5db has no such stop: by the time the message of an uncaught `die` is
//! printed, the frames it came from are gone. The launch prelude therefore
//! enters the debugger from the `__DIE__` and `__WARN__` handlers, while the
//! statement that raised the exception is still running.
//!
//! - [`ExceptionFilterFile`] tells the handlers which filters are on. The
//!   debugger only reads commands while it is stopped, so a filter changed
//!   while the program runs has to reach it another way.
//! - [`RaisedException`] is what the handler reports just before it stops.

use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Names the filter file to the prelude, which opens it, and removes the name
/// from the environment before the program can see it.
pub(super) const FILTER_FILE_ENV: &str = "PERL_DAP_EXCEPTION_FILTERS";
const REPORT_PREFIX: &str = "\x1eraised ";

/// Two bytes, `die` then `warn`, each `1` when the program should stop there.
pub(in crate::debug_adapter) struct ExceptionFilterFile {
    /// `None` only while dropping: Windows removes a file once it is closed.
    file: Option<File>,
    path: PathBuf,
}

impl ExceptionFilterFile {
    pub(super) fn create(die: bool, warn: bool) -> Result<Self, String> {
        let describe = |error: &dyn std::fmt::Display| {
            format!("Cannot create the exception filter file for this debug session: {error}")
        };
        let mut token = [0_u8; 16];
        getrandom::fill(&mut token).map_err(|error| describe(&error))?;
        let token: String = token.iter().map(|byte| format!("{byte:02x}")).collect();
        let path = std::path::absolute(std::env::temp_dir())
            .map_err(|error| describe(&error))?
            .join(format!("perl-dap-{token}"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(&path).map_err(|error| describe(&error))?;
        let mut filters = Self { file: Some(file), path };
        filters.set(die, warn).map_err(|error| describe(&error))?;
        Ok(filters)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// One write of a fixed length, so perl never reads a half-made change.
    pub(in crate::debug_adapter) fn set(&mut self, die: bool, warn: bool) -> std::io::Result<()> {
        let Some(file) = self.file.as_mut() else { return Ok(()) };
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&[b'0' + u8::from(die), b'0' + u8::from(warn)])
    }
}

impl Drop for ExceptionFilterFile {
    fn drop(&mut self) {
        self.file = None;
        // Usually gone already: perl removes the name once it has the file open.
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(%error, "Could not remove the exception filter file");
        }
    }
}

/// An exception the program is about to stop at.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct RaisedException {
    /// The sub that raised it, or empty in the main program.
    pub(super) function: String,
    pub(super) message: String,
}

impl RaisedException {
    /// Parse `\x1eraised <sub or -> <message in hex>`.
    pub(super) fn parse(record: &str) -> Option<Self> {
        let report = record.split_once(REPORT_PREFIX)?.1;
        // The reader trims records, so an empty message leaves no second space.
        let (function, message) = report.split_once(' ').unwrap_or((report, ""));
        let digits = message.trim_end().as_bytes();
        let bytes = digits
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
            .collect::<Option<Vec<u8>>>()?;
        Some(Self {
            function: if function == "-" { String::new() } else { function.to_string() },
            message: String::from_utf8_lossy(&bytes).trim_end().to_string(),
        })
    }
}

/// Parse `\x1eexit <code>`, the program's exit code.
pub(super) fn parse_exit_code(record: &str) -> Option<i64> {
    record.split_once("\x1eexit ")?.1.trim().parse().ok()
}

/// The exit code of a process that ended without reporting one itself, as a
/// shell would show it: 128 plus the signal number when a signal ended it.
pub(super) fn process_exit_code(status: std::process::ExitStatus) -> Option<i64> {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return Some(128 + i64::from(signal));
    }
    status.code().map(i64::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_are_parsed_and_other_text_is_not() {
        assert_eq!(
            RaisedException::parse("  DB<1> \x1eraised main::f 626164206172670a0962790a"),
            Some(RaisedException {
                function: "main::f".to_string(),
                message: "bad arg\n\tby".to_string()
            })
        );
        for text in ["\x1eraised - ", "\x1eraised -"] {
            assert_eq!(
                RaisedException::parse(text),
                Some(RaisedException { function: String::new(), message: String::new() })
            );
        }
        for text in ["\x1eraised main::f 6g", "raised - 61", "main::(a.pl:1):\t1"] {
            assert_eq!(RaisedException::parse(text), None, "{text}");
        }
        assert_eq!(parse_exit_code("\x1eexit 255"), Some(255));
        assert_eq!(parse_exit_code("\x1eexit x"), None);
    }

    #[test]
    fn the_filter_file_follows_changes_and_is_removed() -> Result<(), Box<dyn std::error::Error>> {
        let mut filters = ExceptionFilterFile::create(true, false)?;
        let path = filters.path().to_path_buf();
        assert_eq!(std::fs::read(&path)?, b"10");
        filters.set(false, true)?;
        assert_eq!(std::fs::read(&path)?, b"01");
        drop(filters);
        assert!(!path.exists());
        Ok(())
    }
}
