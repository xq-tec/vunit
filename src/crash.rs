// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Finds out whether risim-runner or the analyzer has crashed.
//!
//! Both programs normally record their internal errors themselves, and print a *report* that starts
//! with `REPORT_PREFIX`.
//! They can't do this if a signal ends them, for example after an invalid memory access.
//! The parent process therefore examines how its child process ended ([`ChildProcess`]), and calls
//! `bug!` for a crash without a report.
//!
//! # What counts as a crash
//!
//! A child process has *crashed* if all of these conditions hold:
//!
//! - The parent didn't end it. The callers check this, because only they know it.
//! - Its exit status is that of a panic or of a fatal error, such as `SIGSEGV`; see `abnormal_end`.
//! - For a simulator, the run summary doesn't explain the exit status; see
//!   `runner::summary::explains`.
//!
//! The last condition is necessary because the design can end risim-runner with any exit code from
//! 0 to 255, for example with `std.env.finish(101)`.
//! risim-runner has then written a run summary.
//! It also writes one after a panic that it catches, so such a panic isn't a crash here.
//! `risim analyze` has no summary, but it never uses such an exit code itself, even if it reports
//! errors.
//!
//! A summary doesn't explain a signal, because a design can't request one.
//! A simulator can therefore also crash after its run summary: while it exits, or while it is held
//! at its end, for example during a rewind.
//! If its test has already ended, the result of the test stays the same.
//!
//! # Which crashes are reported
//!
//! A report in the output explains only the ends that a panic can have: exit code 101 and an abort.
//! After any other signal, the parent calls `bug!` in spite of the report.
//! The report can be that of an earlier `bug!`, after which the process has continued.
//!
//! Two kinds of ends have an external cause.
//! They aren't internal errors, so they don't count as crashes, and are only logged with `error!`:
//!
//! - Another process ended the child process, such as the OOM killer with `SIGKILL`.
//! - The child process couldn't allocate memory. Rust aborts the process then, but the cause is
//!   usually a design that needs too much memory.
//!
//! The parent process has one record for all crashes of the same kind, because the crashes of many
//! testcases usually have the same cause.
//! Its log has a message for each crash, with the output file and the end of the output.
//!
//! riSim's hub also uses this module, for its standalone runs and for held simulators.

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufReader;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt as _;
use std::process::ExitStatus;

use camino::Utf8Path;
use camino::Utf8PathBuf;
#[cfg(unix)]
use nix::sys::signal::Signal;

use crate::bug::bug;
use crate::digest::for_each_line;
use crate::runner::summary;
use crate::runner::summary::SummaryEnd;
use crate::spans::spawn_blocking;

/// The start of the first line of a report of an internal error.
///
/// It must be the same as `risim_internal_errors::REPORT_PREFIX`.
/// The tests of `risim-hub` check this for all three prefixes.
pub const REPORT_PREFIX: &str = "riSim internal error: ";

/// The start of the line of a report that names the file with the record of the internal error.
///
/// It must be the same as `risim_internal_errors::RECORD_PREFIX`.
pub const RECORD_PREFIX: &str = "  recorded in ";

/// The start of the line of a report that says why there is no record.
///
/// It must be the same as `risim_internal_errors::NOT_RECORDED_PREFIX`.
/// Each report has either this line or the one with [`RECORD_PREFIX`].
pub const NOT_RECORDED_PREFIX: &str = "  not recorded: ";

/// The exit code of a Rust program whose main thread has panicked.
const PANIC_EXIT_CODE: i32 = 101;

/// The exit code of a program that Ctrl+C has ended on Windows (`STATUS_CONTROL_C_EXIT`).
const CONTROL_C_EXIT_CODE: i32 = 0xC000_013A_u32.cast_signed();

/// The exit code of a Rust program that has aborted on Windows (`STATUS_STACK_BUFFER_OVERRUN`).
const ABORT_EXIT_CODE: i32 = 0xC000_0409_u32.cast_signed();

/// The maximum number of lines from the end of the output that an internal error contains.
const LAST_LINES: usize = 100;

/// The maximum length of all these lines together in bytes.
///
/// The limit matters because the log contains the lines for each crash, and many testcases can
/// crash.
const MAX_LAST_LINES_LENGTH: usize = 16 * 1024;

/// The maximum length of each of these lines in bytes.
const MAX_LINE_LENGTH: usize = 2000;

/// A child process whose end is examined.
#[derive(Debug, Clone, Copy)]
pub struct ChildProcess<'a> {
    /// What the process is, as the subject of a message, such as `risim analyze`.
    ///
    /// The internal errors of one parent process that differ only in digits and quoted texts share
    /// one record, so the name should tell the uses of the same program apart.
    pub name: &'a str,
    /// What the process worked on, such as the name of the testcase.
    pub subject: &'a str,
    /// The command that repeats what the process did.
    pub command: &'a str,
    /// The working directory.
    pub directory: &'a Utf8Path,
    /// The file with its stdout and stderr.
    pub output_file: &'a Utf8Path,
}

/// The crash of a child process, which is an internal error of riSim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crash {
    /// The exit status as text, such as `signal: 11 (SIGSEGV)`.
    pub status: String,
    /// The path of the record that the process itself has written, if its output names one.
    pub record: Option<String>,
}

impl ChildProcess<'_> {
    /// Examines how the process ended, and logs the cause if it didn't exit in a regular way.
    ///
    /// `status` is its exit status, and `output` is what it wrote.
    /// The caller must not have ended the process itself.
    ///
    /// Returns the crash if the process has crashed because of an internal error.
    pub(crate) fn examine(&self, status: ExitStatus, output: &ProcessOutput) -> Option<Crash> {
        self.examine_at(status, output, "")
    }

    /// Does the work of [`Self::examine`].
    ///
    /// `when` is the part of the message that says when the process ended, such as
    /// ` after its run summary`.
    /// It can be empty.
    fn examine_at(&self, status: ExitStatus, output: &ProcessOutput, when: &str) -> Option<Crash> {
        let Self {
            name,
            subject,
            command,
            directory,
            output_file,
        } = self;
        let crash = |record: Option<&String>| Crash {
            status: status.to_string(),
            record: record.cloned(),
        };
        if abnormal_end(status)? == AbnormalEnd::Killed {
            tracing::error!(
                subject, command, %directory, %output_file,
                "{name} was killed{when} ({status})",
            );
            return None;
        }
        match &output.explanation {
            Some(Explanation::Reported { record }) if ends_after_panic(status) => {
                tracing::info!(
                    subject, %output_file,
                    "{name} crashed{when} ({status}); see its internal error",
                );
                Some(crash(record.as_ref()))
            },
            Some(Explanation::OutOfMemory) if has_aborted(status) => {
                tracing::error!(
                    subject, command, %directory, %output_file,
                    "{name} couldn't allocate memory{when} ({status})",
                );
                None
            },
            _ => {
                let last_lines = output.last_lines();
                bug!(
                    crash = true, subject, command, %directory, %output_file, last_lines,
                    "{name} crashed{when} ({status})",
                );
                Some(crash(None))
            },
        }
    }
}

/// The description of a simulator, with which its end can be examined.
///
/// It owns its texts, because a held simulator can end long after its run.
#[derive(Debug, Clone)]
pub struct SimulatorProcess {
    /// Like [`ChildProcess::name`].
    pub name: &'static str,
    /// Like [`ChildProcess::subject`].
    pub subject: String,
    /// Like [`ChildProcess::command`].
    pub command: String,
    /// The working directory.
    pub directory: Utf8PathBuf,
    /// The file with its stdout and stderr.
    pub output_file: Utf8PathBuf,
    /// The file into which it writes its run summary.
    pub summary_file: Utf8PathBuf,
}

impl SimulatorProcess {
    /// Examines the simulator like [`Self::examine`], and returns whether an internal error of
    /// riSim ended its run.
    ///
    /// An internal error can also end a run without a crash.
    /// The run summary shows this.
    pub async fn had_internal_error(&self, status: ExitStatus) -> bool {
        if self.examine(status).await.is_some() {
            return true;
        }
        let summary_file = self.summary_file.clone();
        spawn_blocking(move || {
            summary::read(&summary_file)
                .is_some_and(|summary| matches!(summary.end, SummaryEnd::InternalError { .. }))
        })
        .await
        .unwrap_or_default()
    }

    /// Examines how the simulator ended, and logs the cause if it didn't exit in a regular way.
    ///
    /// `status` is its exit status.
    /// The caller must not have ended the simulator itself, and must call this function only once.
    /// The output file must still be that of this simulator.
    ///
    /// Returns the crash if the simulator has crashed because of an internal error.
    pub async fn examine(&self, status: ExitStatus) -> Option<Crash> {
        abnormal_end(status)?;
        // The output can be large, so reading it must not block the runtime.
        let summary_file = self.summary_file.clone();
        let output_file = self.output_file.clone();
        let ended = spawn_blocking(move || {
            let requested = status
                .code()
                .is_some_and(|code| summary::explains(&summary_file, code));
            (!requested).then(|| {
                let output = ProcessOutput::read(&output_file);
                (output, summary::exists(&summary_file))
            })
        })
        .await
        .unwrap_or_else(|error| {
            tracing::info!(%error, "reading the output panicked; see the internal error");
            Some((ProcessOutput::default(), false))
        });
        let (output, has_summary) = ended?;
        let when = if has_summary {
            " after its run summary"
        } else {
            ""
        };
        ChildProcess {
            name: self.name,
            subject: &self.subject,
            command: &self.command,
            directory: &self.directory,
            output_file: &self.output_file,
        }
        .examine_at(status, &output, when)
    }
}

/// How a process ended that didn't exit in a regular way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AbnormalEnd {
    /// It panicked or had a fatal error.
    Crashed,
    /// Another process ended it.
    Killed,
}

/// Returns how a process with the exit status `status` ended.
///
/// The result is `None` if it exited in a regular way, which includes an exit with an error.
fn abnormal_end(status: ExitStatus) -> Option<AbnormalEnd> {
    #[cfg(unix)]
    if let Some(signal) = status.signal() {
        return Some(match Signal::try_from(signal) {
            Ok(
                Signal::SIGSEGV
                | Signal::SIGABRT
                | Signal::SIGBUS
                | Signal::SIGILL
                | Signal::SIGFPE
                | Signal::SIGTRAP,
            ) => AbnormalEnd::Crashed,
            _ => AbnormalEnd::Killed,
        });
    }
    status.code().and_then(abnormal_code)
}

/// Returns how a process with the exit code `code` ended, like [`abnormal_end`].
///
/// On Windows, the exit code after a fatal error is an `NTSTATUS`, which is negative.
/// On Unix, exit codes are never negative.
const fn abnormal_code(code: i32) -> Option<AbnormalEnd> {
    match code {
        CONTROL_C_EXIT_CODE => Some(AbnormalEnd::Killed),
        PANIC_EXIT_CODE | ..0 => Some(AbnormalEnd::Crashed),
        _ => None,
    }
}

/// Returns whether a process with the exit status `status` has aborted itself, as Rust does after a
/// failed allocation.
fn has_aborted(status: ExitStatus) -> bool {
    #[cfg(unix)]
    if status.signal() == Some(Signal::SIGABRT as i32) {
        return true;
    }
    status.code() == Some(ABORT_EXIT_CODE)
}

/// Returns whether `status` is one with which a Rust program ends after a panic.
///
/// It exits with [`PANIC_EXIT_CODE`], or aborts if the panic can't unwind.
fn ends_after_panic(status: ExitStatus) -> bool {
    status.code() == Some(PANIC_EXIT_CODE) || has_aborted(status)
}

/// Returns whether `line` is the message with which Rust aborts a process that can't allocate
/// memory.
pub fn is_failed_allocation(line: &str) -> bool {
    // The process may have written an incomplete line before.
    line.strip_suffix(" bytes failed")
        .and_then(|line| line.rsplit_once("memory allocation of "))
        .is_some_and(|(_, size)| size.parse::<u64>().is_ok())
}

/// What the output of a process says about its end.
#[derive(Debug, Default)]
pub(crate) struct ProcessOutput {
    /// The last [`LAST_LINES`] lines.
    last_lines: VecDeque<String>,
    /// Whether a report of an internal error has started, but not ended.
    in_report: bool,
    /// The last explanation of a crash.
    explanation: Option<Explanation>,
}

/// An explanation of a crash in the output of the process.
#[derive(Debug, PartialEq, Eq)]
enum Explanation {
    /// The process has reported an internal error.
    Reported {
        /// The path of the record, if the report names one.
        record: Option<String>,
    },
    /// An allocation has failed.
    OutOfMemory,
}

impl ProcessOutput {
    /// Reads the file `path`.
    fn read(path: &Utf8Path) -> Self {
        let mut output = Self::default();
        let result = File::open(path)
            .and_then(|file| for_each_line(BufReader::new(file), |line| output.push(line)));
        if let Err(error) = result {
            output.push(&format!("(can't read the output: {error})"));
        }
        output
    }

    /// Adds a line, without its line terminator.
    pub(crate) fn push(&mut self, line: &str) {
        // The process may have written an incomplete line before its report.
        if line.contains(REPORT_PREFIX) {
            self.in_report = true;
        } else if is_failed_allocation(line) {
            self.explanation = Some(Explanation::OutOfMemory);
        } else if self.in_report {
            // A line of the design that only looks like the start of a report must not hide a
            // crash, so the report counts only once it is complete.
            let record = line.strip_prefix(RECORD_PREFIX);
            if record.is_some() || line.starts_with(NOT_RECORDED_PREFIX) {
                self.in_report = false;
                self.explanation = Some(Explanation::Reported {
                    record: record.map(str::to_owned),
                });
            }
        }
        if self.last_lines.len() == LAST_LINES {
            self.last_lines.pop_front();
        }
        let (line, _) = line.split_at(line.floor_char_boundary(MAX_LINE_LENGTH));
        self.last_lines.push_back(line.to_owned());
    }

    /// Returns the last lines as one text of at most [`MAX_LAST_LINES_LENGTH`] bytes.
    fn last_lines(&self) -> String {
        let mut length = 0;
        let count = self
            .last_lines
            .iter()
            .rev()
            .take_while(|line| {
                length += line.len() + 1;
                length <= MAX_LAST_LINES_LENGTH
            })
            .count();
        let lines: Vec<&str> = self
            .last_lines
            .iter()
            .skip(self.last_lines.len() - count)
            .map(String::as_str)
            .collect();
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempRoot;

    /// The signals of fatal errors are crashes, and any other signal comes from another process.
    #[cfg(unix)]
    #[test]
    fn the_ends_by_a_signal() {
        for (signal, end) in [
            (Signal::SIGSEGV, AbnormalEnd::Crashed),
            (Signal::SIGABRT, AbnormalEnd::Crashed),
            (Signal::SIGBUS, AbnormalEnd::Crashed),
            (Signal::SIGILL, AbnormalEnd::Crashed),
            (Signal::SIGFPE, AbnormalEnd::Crashed),
            (Signal::SIGTRAP, AbnormalEnd::Crashed),
            (Signal::SIGKILL, AbnormalEnd::Killed),
            (Signal::SIGTERM, AbnormalEnd::Killed),
            (Signal::SIGINT, AbnormalEnd::Killed),
            (Signal::SIGHUP, AbnormalEnd::Killed),
        ] {
            let status = ExitStatus::from_raw(signal as i32);
            assert_eq!(abnormal_end(status), Some(end), "{signal}");
            // The flag for a core dump doesn't change the result.
            let with_core = ExitStatus::from_raw(signal as i32 | 0x80);
            assert_eq!(abnormal_end(with_core), Some(end), "{signal}");
        }
        assert_eq!(abnormal_end(ExitStatus::from_raw(0)), None);
        assert_eq!(
            abnormal_end(ExitStatus::from_raw(PANIC_EXIT_CODE << 8)),
            Some(AbnormalEnd::Crashed)
        );
    }

    /// Of the exit codes, only that of a panic and those of Windows for fatal errors are crashes.
    #[test]
    fn the_ends_with_an_exit_code() {
        for code in [0, 1, 2, 3, 120, 134, 255] {
            assert_eq!(abnormal_code(code), None, "{code}");
        }
        let access_violation = 0xC000_0005_u32.cast_signed();
        let abort = 0xC000_0409_u32.cast_signed();
        for code in [PANIC_EXIT_CODE, access_violation, abort] {
            assert_eq!(abnormal_code(code), Some(AbnormalEnd::Crashed), "{code:#x}");
        }
        assert_eq!(
            abnormal_code(CONTROL_C_EXIT_CODE),
            Some(AbnormalEnd::Killed)
        );
    }

    /// The last complete report counts, even if it starts in the middle of a line.
    #[test]
    fn the_output_names_the_record() {
        let reported = |record: Option<&str>| {
            Some(Explanation::Reported {
                record: record.map(str::to_owned),
            })
        };
        let mut output = ProcessOutput::default();
        output.push("  recorded in a file of the design");
        output.push("riSim internal error: a text of the design");
        output.push("another text of the design");
        assert_eq!(output.explanation, None);
        output.push("riSim internal error: no slot");
        output.push("  component: risim-runner 1.2.0");
        output.push("  recorded in /store/a.json");
        assert_eq!(output.explanation, reported(Some("/store/a.json")));
        output.push("  recorded in a file of the design");
        assert_eq!(output.explanation, reported(Some("/store/a.json")));
        output.push("text of the designriSim internal error: panicked");
        output.push("  not recorded: the disk is full");
        assert_eq!(output.explanation, reported(None));
        output.push("memory allocation of 64 bytes failed");
        assert_eq!(output.explanation, Some(Explanation::OutOfMemory));
    }

    /// Of a long output, the last lines are kept, and long lines are cut.
    #[test]
    fn the_output_is_limited() {
        let temp = TempRoot::new();
        let mut lines: Vec<String> = (0..150).map(|number| format!("line {number}")).collect();
        lines.push("é".repeat(MAX_LINE_LENGTH));
        let text = lines.join("\n");
        let output = ProcessOutput::read(&temp.write("output.txt", text));
        let last_lines = output.last_lines();
        assert_eq!(last_lines.lines().count(), LAST_LINES);
        assert!(last_lines.starts_with("line 51\n"), "{last_lines}");
        assert_eq!(
            last_lines.lines().last().map(str::len),
            Some(MAX_LINE_LENGTH)
        );
        // Long lines together have a limit too.
        let mut long = ProcessOutput::default();
        for number in 0..LAST_LINES {
            long.push(&format!("{number:02}{}", "x".repeat(MAX_LINE_LENGTH)));
        }
        let limited = long.last_lines();
        assert!(limited.len() <= MAX_LAST_LINES_LENGTH);
        assert!(limited.len() > MAX_LAST_LINES_LENGTH - 2 * MAX_LINE_LENGTH);
        assert!(limited.lines().last().unwrap().starts_with("99x"));
        let missing = ProcessOutput::read(&temp.root.join("missing.txt"));
        assert!(missing.last_lines().starts_with("(can't read the output"));
    }

    #[test]
    fn a_failed_allocation_is_recognized() {
        assert!(is_failed_allocation("memory allocation of 64 bytes failed"));
        assert!(is_failed_allocation(
            "text of the designmemory allocation of 64 bytes failed"
        ));
        assert!(!is_failed_allocation("sending 64 bytes failed"));
        assert!(!is_failed_allocation(
            "memory allocation of all bytes failed"
        ));
    }

    /// A crash is an internal error only if it wasn't reported and has no external cause.
    ///
    /// Without a subscriber, `bug!` panics.
    #[cfg(unix)]
    #[test]
    fn only_an_unexplained_crash_is_reported() {
        let child = ChildProcess {
            name: "risim analyze",
            subject: "library lib",
            command: "risim analyze a.vhd",
            directory: Utf8Path::new("/ws"),
            output_file: Utf8Path::new("/ws/output.txt"),
        };
        let examine_status = |status: ExitStatus, lines: &[&str]| {
            let mut output = ProcessOutput::default();
            for line in lines {
                output.push(line);
            }
            child.examine(status, &output)
        };
        let examine = |signal: Signal, lines: &[&str]| {
            examine_status(ExitStatus::from_raw(signal as i32), lines)
        };
        let report = [
            "riSim internal error: panicked",
            "  recorded in /store/a.json",
        ];
        assert_eq!(
            examine(Signal::SIGABRT, &report),
            Some(Crash {
                status: "signal: 6 (SIGABRT)".to_owned(),
                record: Some("/store/a.json".to_owned()),
            })
        );
        let out_of_memory = ["memory allocation of 8 bytes failed"];
        assert_eq!(examine(Signal::SIGABRT, &out_of_memory), None);
        assert_eq!(examine(Signal::SIGKILL, &[]), None);

        assert_eq!(
            examine_status(ExitStatus::from_raw(PANIC_EXIT_CODE << 8), &report),
            Some(Crash {
                status: "exit status: 101".to_owned(),
                record: Some("/store/a.json".to_owned()),
            })
        );

        let unexplained = |lines: &[&str]| {
            let payload = std::panic::catch_unwind(|| examine(Signal::SIGSEGV, lines)).unwrap_err();
            payload.downcast_ref::<String>().unwrap().clone()
        };
        // A failed allocation aborts the process, so it doesn't explain another signal.
        unexplained(&out_of_memory);
        // Neither does the report of an earlier internal error, after which the process continued.
        unexplained(&report);
        let message = unexplained(&["loading"]);
        assert!(
            message.starts_with(
                "internal error: risim analyze crashed (signal: 11 (SIGSEGV)) \
                 crash=true subject=\"library lib\" command=\"risim analyze a.vhd\" directory=/ws output_file=/ws/output.txt \
                 last_lines=\"loading\""
            ),
            "{message}"
        );
    }
}
