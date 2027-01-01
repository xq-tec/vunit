// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The digest of a failed testcase.
//!
//! A *digest* is a short extract of a testcase's output that says why the testcase failed.
//! It contains the report that stopped the simulation (the *stop*), the VUnit log entry that caused
//! the stop, what ended the run, the report counts, and the length of the output.
//!
//! # With a run summary
//!
//! The simulator normally writes a run summary (`run_summary.json`; see [`crate::runner`]), and
//! `read_digest_with` takes the digest from it, except for two parts:
//!
//! - The number of lines is counted in `output.txt`.
//! - The summary has no field for the log entry. If VUnit stopped the simulation, the message of
//!   the stop only says at which log level this happened. The log entry is the last one of that
//!   level in the text that the process wrote before the stop, which is part of the summary. If
//!   there is none, it is the last one of that level in `output.txt`.
//!
//! A run can also end with an error but without a stop, for example if the elaboration fails.
//! The digest then has an execution error with the message of the summary as its stop.
//!
//! # Without a run summary
//!
//! After a crash or a kill during the simulation, there is no summary, and the digest is read from
//! the lines of `output.txt`.
//! Two kinds of lines matter: the reports of the simulator, and VUnit's log entries.
//!
//! The simulator prints its reports in two forms:
//!
//! - Reports and assertions look like
//!   `[<file>:<line>:<column>:]@<n> fs:(<kind> <severity>): <message>[ (<design unit>)]`. They are
//!   counted by severity. If the message has several lines, only the first one is kept.
//! - Execution errors look like `…@<n> fs:(error): <message>…`. They aren't counted.
//!
//! The stop is the first execution error, or the first report or assertion whose severity reaches
//! the stop level (VUnit's `vhdl_assert_stop_level`).
//! The end time is the time of the last report, because the file contains nothing more exact.
//!
//! VUnit's log entries are read in its verbose format, `<time> - <logger> - <LEVEL> - <message>`.
//! The first line can end with the location of the log call, ` (<file>:<line>)`, and indented
//! continuation lines can follow.
//!
//! If the stop is VUnit's `Stop simulation on log level <level>`, the last entry of that level
//! before the stop becomes the [`log_entry`](TestDigest::log_entry).
//! It isn't necessarily the last entry of all, because other processes may write to the output in
//! between.
//!
//! # After a crash
//!
//! If the simulator has [crashed](crate::crash), the digest has the end
//! [`DigestEnd::InternalError`] with the exit status.
//! A simulator can also crash after it has written its summary.
//! Everything except the end then still comes from the summary.
//!
//! # Limits
//!
//! Messages are cut to [`MAX_MESSAGE_BYTES`], and log entries to [`MAX_CONTINUATION_LINES`]
//! continuation lines.
//! Only the first 64 KiB of each line are read.

use std::fs::File;
use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::sync::LazyLock;

use camino::Utf8Path;
use regex::Regex;
use rustc_hash::FxHashMap;
use serde::Deserialize;
use serde::Serialize;

use crate::runner::summary::RunSummary;
use crate::runner::summary::StopKind;
use crate::runner::summary::StopRecord;
use crate::runner::summary::SummaryBudget;
use crate::runner::summary::SummaryEnd;
use crate::runner::summary::SummaryTime;

#[cfg(test)]
mod tests;

/// The maximum length of a message in a digest, in bytes; a longer message is cut and ends with
/// `…`.
pub const MAX_MESSAGE_BYTES: usize = 4096;

/// The maximum number of continuation lines of a log entry in a digest.
pub const MAX_CONTINUATION_LINES: usize = 20;

/// The maximum number of bytes that are read of a line.
///
/// The rest of a longer line is skipped, so that a huge output without line breaks doesn't have to
/// fit in memory.
const MAX_LINE_BYTES: u64 = 64 * 1024;

/// The digest of a failed testcase; see the [module documentation](self).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestDigest {
    /// The report that stopped the simulation, if any.
    ///
    /// This field and [`log_entry`](Self::log_entry) are boxed to keep the events that contain a
    /// digest small.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Box<StopReport>>,
    /// The VUnit log entry that made VUnit stop the simulation, if VUnit stopped it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_entry: Option<Box<LogEntry>>,
    /// The number of reports and assertions per severity.
    #[serde(default)]
    pub counts: ReportCounts,
    /// The simulation time at which the run ended, in fs, if known.
    ///
    /// Without a run summary, this is the time of the last report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time_fs: Option<u64>,
    /// The number of lines in `output.txt`, including its header and a last line without a line
    /// break.
    #[serde(default)]
    pub output_lines: u64,
    /// What ended the run.
    ///
    /// It is `None` if there is no run summary, unless the simulator has crashed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<DigestEnd>,
    /// The delta cycle of the end time, if the run summary has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_delta: Option<u64>,
}

/// What ended a run, from its run summary, or from the exit status after a crash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DigestEnd {
    /// The simulation ran out of events, or was ended by `std.env.finish`, `$finish`, or
    /// `finish-after`.
    Finished {
        /// The exit status.
        status: i32,
    },
    /// The simulation was stopped by `std.env.stop` or `$stop`.
    Stopped {
        /// The exit status.
        status: i32,
    },
    /// The run exceeded one of its budgets.
    Budget {
        /// The budget that was exceeded.
        budget: BudgetKind,
        /// The limit as text, such as `10000` or `30 s`.
        limit: String,
    },
    /// A client stopped the simulation.
    ClientStop,
    /// The run ended with an error: a stopping report, an execution error, or another error, such
    /// as one during elaboration.
    Error,
    /// The run ended because of a bug in riSim.
    InternalError {
        /// The path of the record of the error, if the simulator could write one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        record: Option<String>,
        /// The exit status of a simulator that crashed, as text, such as `signal: 11 (SIGSEGV)`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crash: Option<String>,
    },
}

/// A budget of a run, named after its run option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetKind {
    /// `timeout`, which limits the running time.
    Timeout,
    /// `max-time`, which limits the simulation time.
    MaxTime,
    /// `max-deltas`, which limits the delta cycles of one time slot.
    MaxDeltas,
    /// `max-active-iterations`, which limits the batches of the Active region in one cycle of a
    /// design with SystemVerilog.
    MaxActiveIterations,
}

/// The report or execution error that stopped the simulation of a testcase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopReport {
    /// Whether it is an assertion, a report, or an execution error.
    pub kind: ReportKind,
    /// The severity; [`ReportSeverity::Error`] for an execution error.
    pub severity: ReportSeverity,
    /// The message; without a run summary, only its first line.
    pub message: String,
    /// The simulation time, in fs; 0 for an error before the simulation started.
    pub time_fs: u64,
    /// The delta cycle, if the run summary has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<u64>,
    /// Where it was reported, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<SourceLocation>,
    /// The design unit that reported it, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_unit: Option<String>,
    /// The instance path of the process, such as `:tb:test_runner:`, if the run summary has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_path: Option<String>,
    /// The text that the process wrote before the stop in the same cycle.
    ///
    /// It is known only for VHDL processes, and only with a run summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preceding_text: Option<String>,
}

/// The kind of a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportKind {
    /// An assertion that failed.
    Assertion,
    /// A report statement.
    Report,
    /// An execution error of the simulator.
    Error,
}

/// The severity of a report, in increasing order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportSeverity {
    /// `note`.
    Note,
    /// `warning`.
    Warning,
    /// `error`, which is also the severity of every execution error.
    Error,
    /// `failure`.
    Failure,
}

/// A VUnit log entry in the verbose format.
///
/// The time, logger, and level are kept as text, because VUnit's time unit and decimals can be
/// configured, and because a design can define its own levels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    /// The time, such as `1000000 fs`.
    pub time: String,
    /// The logger, such as `check`.
    pub logger: String,
    /// The level in uppercase, such as `ERROR`.
    pub level: String,
    /// The message, including its continuation lines.
    ///
    /// The lines are separated by `\n`, and the indentation of the continuation lines is removed.
    pub message: String,
    /// The location of the log call, if VUnit knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<SourceLocation>,
}

/// A location in a source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLocation {
    /// The path of the file as printed, which can be absolute or relative.
    pub file: String,
    /// The line, from 1.
    pub line: u32,
    /// The column, from 1; `None` for the location of a log entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
}

/// The number of reports and assertions per severity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportCounts {
    /// Notes.
    pub note: u64,
    /// Warnings.
    pub warning: u64,
    /// Errors.
    pub error: u64,
    /// Failures, and in a run summary also higher severities.
    pub failure: u64,
}

impl ReportCounts {
    /// Counts one report of `severity`.
    const fn count(&mut self, severity: ReportSeverity) {
        let count = match severity {
            ReportSeverity::Note => &mut self.note,
            ReportSeverity::Warning => &mut self.warning,
            ReportSeverity::Error => &mut self.error,
            ReportSeverity::Failure => &mut self.failure,
        };
        *count += 1;
    }
}

/// Matches a report of the simulator.
static REPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::unwrap_used, reason = "the pattern is valid")]
    Regex::new(
        r"^(?:(?P<file>.+):(?P<line>\d+):(?P<column>\d+):)?@(?P<time>\d+) fs:\((?:(?P<kind>assertion|report) (?P<severity>note|warning|error|failure)|error)\): (?P<rest>.*)$",
    )
    .unwrap()
});

/// Matches the rest of a report that ends with a design unit.
static DESIGN_UNIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::unwrap_used, reason = "the pattern is valid")]
    Regex::new(r"^(?P<message>.*) \((?P<unit>[A-Za-z][\w.]*)\)$").unwrap()
});

/// Matches the first line of a VUnit log entry in the verbose format.
static LOG_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::unwrap_used, reason = "the pattern is valid")]
    Regex::new(
        r"^\s*(?P<time>\d+(?:\.\d+)? (?:fs|ps|ns|us|ms|sec)) - (?P<logger>.+?)\s* - \s*(?P<level>[A-Z][A-Z0-9_]*) - (?P<message>.*)$",
    )
    .unwrap()
});

/// Matches the message of a VUnit log entry that ends with a location.
static LOG_LOCATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::unwrap_used, reason = "the pattern is valid")]
    Regex::new(r"^(?P<message>.*) \((?P<file>.+):(?P<line>\d+)\)$").unwrap()
});

/// Matches the message with which VUnit stops the simulation, and captures the log level.
static VUNIT_STOP_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::unwrap_used, reason = "the pattern is valid")]
    Regex::new(r"^Stop simulation on log level (?P<level>\S+)$").unwrap()
});

/// Builds a digest from the lines of an output, which are passed to it one by one.
#[derive(Debug)]
pub struct DigestBuilder {
    stop_level: ReportSeverity,
    stop: Option<Box<StopReport>>,
    log_entry: Option<Box<LogEntry>>,
    /// The last log entry, as long as continuation lines may follow; `None` after the stop.
    open: Option<OpenEntry>,
    /// The last complete entry of each level; empty after the stop.
    entries: FxHashMap<String, LogEntry>,
    counts: ReportCounts,
    end_time_fs: Option<u64>,
    output_lines: u64,
}

impl DigestBuilder {
    /// Creates a builder for a simulation that stops on reports from `stop_level` on.
    pub fn new(stop_level: ReportSeverity) -> Self {
        Self {
            stop_level,
            stop: None,
            log_entry: None,
            open: None,
            entries: FxHashMap::default(),
            counts: ReportCounts::default(),
            end_time_fs: None,
            output_lines: 0,
        }
    }

    /// Reads the next line of the output, without its line terminator.
    pub fn line(&mut self, line: &str) {
        self.output_lines += 1;
        if let Some(report) = report(line) {
            self.close_entry();
            self.report(report);
        } else if self.stop.is_some() {
            // Entries after the stop can't have caused it.
        } else if let Some((entry, prefix)) = log_entry(line) {
            self.close_entry();
            self.open = Some(OpenEntry {
                entry,
                prefix,
                continuations: 0,
            });
        } else if let Some(open) = &mut self.open
            && let Some(continuation) = continuation(line, open.prefix)
        {
            if open.continuations < MAX_CONTINUATION_LINES {
                open.continuations += 1;
                open.entry.message.push('\n');
                open.entry.message.push_str(continuation);
                cap(&mut open.entry.message);
            }
        } else {
            self.close_entry();
        }
    }

    /// Returns the digest of the lines that were read.
    pub fn finish(mut self) -> TestDigest {
        self.close_entry();
        TestDigest {
            stop: self.stop,
            log_entry: self.log_entry,
            counts: self.counts,
            end_time_fs: self.end_time_fs,
            output_lines: self.output_lines,
            end: None,
            end_delta: None,
        }
    }

    /// Returns the last log entry of `level`, which is in uppercase.
    ///
    /// This works only as long as there was no stop, because the stop discards the entries.
    fn last_entry(mut self, level: &str) -> Option<LogEntry> {
        self.close_entry();
        self.entries.remove(level)
    }

    /// Counts a report, and makes it the stop if it is the first one that stops the simulation.
    fn report(&mut self, report: StopReport) {
        self.end_time_fs = Some(report.time_fs);
        let stops = if report.kind == ReportKind::Error {
            true
        } else {
            self.counts.count(report.severity);
            report.severity >= self.stop_level
        };
        if !stops || self.stop.is_some() {
            return;
        }
        if let Some(captures) = VUNIT_STOP_RE.captures(&report.message) {
            let level = captures["level"].to_uppercase();
            self.log_entry = self.entries.remove(&level).map(Box::new);
        }
        self.entries.clear();
        self.stop = Some(Box::new(report));
    }

    /// Completes the open log entry, which becomes the last one of its level.
    fn close_entry(&mut self) {
        if let Some(open) = self.open.take() {
            self.entries.insert(open.entry.level.clone(), open.entry);
        }
    }
}

/// A log entry whose continuation lines are being read.
#[derive(Debug)]
struct OpenEntry {
    /// The entry, including the continuation lines read so far.
    entry: LogEntry,
    /// The indentation of the continuation lines, which is the length of the text before the
    /// message.
    prefix: usize,
    /// The number of continuation lines read so far.
    continuations: usize,
}

/// Reads the digest of a testcase from its output file `path` alone.
///
/// `stop_level` is the lowest severity at which a report stops the simulation.
/// Invalid UTF-8 is replaced, and a `\r` at the end of a line is ignored.
///
/// # Errors
///
/// Fails if the file can't be opened or read.
pub fn read_digest(path: &Utf8Path, stop_level: ReportSeverity) -> io::Result<TestDigest> {
    digest_of(BufReader::new(File::open(path)?), stop_level)
}

/// Reads the digest of a failed testcase from its run summary and its output file `path`.
///
/// Without a summary, the digest comes from the output file alone.
/// `stop_level` matters only in this case, because the summary says what stopped the simulation.
///
/// # Errors
///
/// Fails if there is no summary and the output file can't be opened or read.
pub(crate) fn read_digest_with(
    path: &Utf8Path,
    stop_level: ReportSeverity,
    summary: Option<&RunSummary>,
) -> io::Result<TestDigest> {
    let read = read_digest(path, stop_level);
    let Some(summary) = summary else {
        return read;
    };
    let mut digest = read
        .inspect_err(|error| tracing::debug!(%path, %error, "failed to read the output"))
        .unwrap_or_default();
    apply_summary(&mut digest, summary);
    Ok(digest)
}

/// Replaces what `digest` read from the output file by the contents of `summary`.
///
/// Only the number of lines is always kept.
/// The VUnit log entry is kept if the summary doesn't contain it but says that VUnit stopped the
/// simulation.
fn apply_summary(digest: &mut TestDigest, summary: &RunSummary) {
    let counts = &summary.counts;
    digest.counts = ReportCounts {
        note: counts.note,
        warning: counts.warning,
        error: counts.error,
        failure: counts.failure,
    };
    digest.end = Some(match &summary.end {
        SummaryEnd::Finished { status } => DigestEnd::Finished { status: *status },
        SummaryEnd::Stopped { status } => DigestEnd::Stopped { status: *status },
        SummaryEnd::Budget { budget, limit } => DigestEnd::Budget {
            budget: match budget {
                SummaryBudget::Timeout => BudgetKind::Timeout,
                SummaryBudget::MaxTime => BudgetKind::MaxTime,
                SummaryBudget::MaxDeltas => BudgetKind::MaxDeltas,
                SummaryBudget::MaxActiveIterations => BudgetKind::MaxActiveIterations,
            },
            limit: limit.clone(),
        },
        SummaryEnd::ClientStop => DigestEnd::ClientStop,
        SummaryEnd::Error => DigestEnd::Error,
        SummaryEnd::InternalError { record } => DigestEnd::InternalError {
            record: record.clone(),
            // `record_result` in the module `runner` adds a crash after the summary.
            crash: None,
        },
    });
    let end_time = summary
        .time
        .or_else(|| summary.stop.as_ref().map(|stop| stop.time));
    digest.end_time_fs = end_time.map(|time| time.fs);
    digest.end_delta = end_time.and_then(|time| time.delta);
    let from_output = digest.log_entry.take();
    digest.stop = match (&summary.stop, &summary.message) {
        (Some(stop), _) => Some(Box::new(stop_report(stop))),
        (None, Some(message)) => Some(Box::new(error_end_report(message, end_time))),
        (None, None) => None,
    };
    digest.log_entry = summary.stop.as_ref().and_then(|stop| {
        let captures = VUNIT_STOP_RE.captures(&stop.message)?;
        let level = captures["level"].to_uppercase();
        let preceding = stop.preceding_text.as_deref().and_then(|text| {
            let mut builder = DigestBuilder::new(ReportSeverity::Failure);
            for line in text.lines() {
                builder.line(line);
            }
            builder.last_entry(&level)
        });
        preceding.map(Box::new).or(from_output)
    });
}

/// Returns the stop for a run that ended with an error but without a stop, such as an elaboration
/// error.
///
/// It is an execution error with the message of the run summary, at the end time of the run.
fn error_end_report(message: &str, time: Option<SummaryTime>) -> StopReport {
    StopReport {
        kind: ReportKind::Error,
        severity: ReportSeverity::Error,
        message: capped(message),
        time_fs: time.map_or(0, |time| time.fs),
        delta: time.and_then(|time| time.delta),
        location: None,
        design_unit: None,
        instance_path: None,
        preceding_text: None,
    }
}

/// Converts the stop of a run summary.
fn stop_report(stop: &StopRecord) -> StopReport {
    let (kind, severity) = match stop.kind {
        StopKind::ExecutionError => (ReportKind::Error, ReportSeverity::Error),
        kind => (
            if kind == StopKind::Assertion {
                ReportKind::Assertion
            } else {
                ReportKind::Report
            },
            match stop.severity.as_deref() {
                Some("note") => ReportSeverity::Note,
                Some("warning") => ReportSeverity::Warning,
                Some("error") => ReportSeverity::Error,
                _ => ReportSeverity::Failure,
            },
        ),
    };
    StopReport {
        kind,
        severity,
        message: capped(&stop.message),
        time_fs: stop.time.fs,
        delta: stop.time.delta,
        location: match (&stop.file, stop.line) {
            (Some(file), Some(line)) => Some(SourceLocation {
                file: file.clone(),
                line,
                column: stop.column,
            }),
            _ => None,
        },
        design_unit: stop.design_unit.clone(),
        instance_path: stop.instance_path.clone(),
        preceding_text: stop.preceding_text.as_deref().map(capped),
    }
}

/// Reads the lines of `reader` into a digest.
fn digest_of(reader: impl BufRead, stop_level: ReportSeverity) -> io::Result<TestDigest> {
    let mut builder = DigestBuilder::new(stop_level);
    for_each_line(reader, |line| builder.line(line))?;
    Ok(builder.finish())
}

/// Calls `on_line` for each line of `reader`, without its line terminator.
///
/// Each line is cut to [`MAX_LINE_BYTES`], and invalid UTF-8 is replaced.
///
/// # Errors
///
/// Fails if `reader` can't be read.
pub(crate) fn for_each_line(
    mut reader: impl BufRead,
    mut on_line: impl FnMut(&str),
) -> io::Result<()> {
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let read = (&mut reader)
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut bytes)?;
        if read == 0 {
            break;
        }
        let line = if let Some(line) = bytes.strip_suffix(b"\n") {
            line
        } else {
            // The line is longer than the limit, or it is the last one and has no line break.
            skip_line(&mut reader)?;
            &bytes
        };
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        on_line(&String::from_utf8_lossy(line));
    }
    Ok(())
}

/// Skips the rest of the current line of `reader`, including its line break.
fn skip_line(reader: &mut impl BufRead) -> io::Result<()> {
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(());
        }
        if let Some(index) = buffer.iter().position(|&byte| byte == b'\n') {
            reader.consume(index + 1);
            return Ok(());
        }
        let length = buffer.len();
        reader.consume(length);
    }
}

/// Parses a report of the simulator.
fn report(line: &str) -> Option<StopReport> {
    let captures = REPORT_RE.captures(line)?;
    let time_fs = captures["time"].parse().ok()?;
    let (kind, severity) = match captures.name("kind") {
        None => (ReportKind::Error, ReportSeverity::Error),
        Some(kind) => {
            let kind = if kind.as_str() == "assertion" {
                ReportKind::Assertion
            } else {
                ReportKind::Report
            };
            let severity = match &captures["severity"] {
                "note" => ReportSeverity::Note,
                "warning" => ReportSeverity::Warning,
                "error" => ReportSeverity::Error,
                _ => ReportSeverity::Failure,
            };
            (kind, severity)
        },
    };
    let location = match (
        captures.name("file"),
        captures.name("line"),
        captures.name("column"),
    ) {
        (Some(file), Some(line_number), Some(column)) => Some(SourceLocation {
            file: file.as_str().to_owned(),
            line: line_number.as_str().parse().ok()?,
            column: column.as_str().parse().ok(),
        }),
        _ => None,
    };
    let rest = &captures["rest"];
    let (message, design_unit) = match DESIGN_UNIT_RE.captures(rest) {
        Some(unit) => (
            unit.name("message").map_or("", |message| message.as_str()),
            Some(unit["unit"].to_owned()),
        ),
        None => (rest, None),
    };
    Some(StopReport {
        kind,
        severity,
        message: capped(message),
        time_fs,
        delta: None,
        location,
        design_unit,
        instance_path: None,
        preceding_text: None,
    })
}

/// Parses the first line of a VUnit log entry.
///
/// Returns the entry and the length of the text before its message.
fn log_entry(line: &str) -> Option<(LogEntry, usize)> {
    let captures = LOG_RE.captures(line)?;
    let message = captures.name("message")?;
    let (text, location) = match LOG_LOCATION_RE.captures(message.as_str()) {
        Some(located) => match located["line"].parse() {
            Ok(line_number) => (
                located.name("message").map_or("", |text| text.as_str()),
                Some(SourceLocation {
                    file: located["file"].to_owned(),
                    line: line_number,
                    column: None,
                }),
            ),
            Err(_) => (message.as_str(), None),
        },
        None => (message.as_str(), None),
    };
    let entry = LogEntry {
        time: captures["time"].to_owned(),
        logger: captures["logger"].to_owned(),
        level: captures["level"].to_owned(),
        message: capped(text),
        location,
    };
    Some((entry, message.start()))
}

/// Returns the text of a continuation line without its indentation.
///
/// Returns `None` if the line isn't indented by at least `prefix` spaces.
fn continuation(line: &str, prefix: usize) -> Option<&str> {
    let indentation = line.get(..prefix)?;
    indentation
        .bytes()
        .all(|byte| byte == b' ')
        .then(|| line.get(prefix..).unwrap_or_default())
}

/// Returns `text`, cut to [`MAX_MESSAGE_BYTES`].
fn capped(text: &str) -> String {
    let mut text = text.to_owned();
    cap(&mut text);
    text
}

/// Cuts `text` to [`MAX_MESSAGE_BYTES`] at a character boundary, and appends `…` if it was longer.
fn cap(text: &mut String) {
    if text.len() > MAX_MESSAGE_BYTES {
        text.truncate(text.floor_char_boundary(MAX_MESSAGE_BYTES));
        text.push('…');
    }
}
