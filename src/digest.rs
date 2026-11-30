// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The digest of a failed test's output: the report that stopped it, VUnit's log entry that
//! caused the stop, what ended the run, the report counts, and the size of the output.
//!
//! The digest comes from the simulator's run summary (`run_summary.json`,
//! [`crate::runner`]) where there is one ([`read_digest_with`]):
//!
//! - **From the summary:** the end, the stop with its whole message, its instance path, the
//!   text that its process wrote before it, and its delta cycle, the end time with its delta
//!   cycle, and the counts.
//!   An `error` end without a stop, such as an elaboration error, gives an execution error with
//!   the end's message as the stop.
//! - **The log entry** of VUnit's stop is the last entry of its level in the text before the
//!   stop, else in `output.txt`.
//! - **From `output.txt`:** the number of lines.
//!
//! Without a summary, after a crash or a kill, the digest is read from the lines of
//! `output.txt` alone:
//!
//! - **Reports** of the simulator, `[<file>:<line>:<column>:]@<n> fs:(<kind> <severity>):
//!   <message>[ (<design unit>)]`, and its execution errors, `…@<n> fs:(error): <message>…`.
//!   Every report or assertion counts by its severity; execution errors don't count.
//!   Of a multi-line report message, only the first line is kept.
//! - **The stop** is the first execution error, or the first report or assertion at or above the
//!   stop level (VUnit's `vhdl_assert_stop_level`); later ones are ignored.
//! - **VUnit log entries** in the verbose format, `<time> - <logger> - <LEVEL> - <message>`, with
//!   their indented continuation lines and the location ` (<file>:<line>)` that VUnit writes at
//!   the end of the first line when it knows it.
//!   The last entry of every level before the stop is kept.
//! - **Promotion:** if the stop is VUnit's `Stop simulation on log level <level>`, the last entry
//!   of that level before it becomes the digest's [`log_entry`](TestDigest::log_entry).
//!   Lines of other processes may come between the two, so the entry is found by its level.
//! - **End time:** the time of the last report line; `output.txt` has nothing more exact.
//!
//! Messages are capped at [`MAX_MESSAGE_BYTES`], and log entries at
//! [`MAX_CONTINUATION_LINES`] continuation lines.
//! Of a line, only the first 64 KiB are read.
//!
//! AI NOTICE: Generated, minimally reviewed.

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

/// The most bytes of a message that a digest keeps; longer ones are cut and end with `…`.
pub const MAX_MESSAGE_BYTES: usize = 4096;

/// The most continuation lines of a log entry that a digest keeps.
pub const MAX_CONTINUATION_LINES: usize = 20;

/// The most bytes of a line that a digest reads; the rest of a longer line is skipped, so that
/// a huge line without a line break doesn't have to fit in memory.
const MAX_LINE_BYTES: u64 = 64 * 1024;

/// What a failed test's output shows: the stopping report, VUnit's message, counts, and size.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestDigest {
    /// The report that stopped the simulation, if any.
    ///
    /// Boxed, like [`log_entry`](Self::log_entry), so that a digest stays small in events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Box<StopReport>>,
    /// The VUnit log entry that made VUnit stop the simulation, if the stop is VUnit's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_entry: Option<Box<LogEntry>>,
    /// The report and assertion lines per severity.
    #[serde(default)]
    pub counts: ReportCounts,
    /// The time of the last report line, in fs; `None` without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time_fs: Option<u64>,
    /// The number of lines of `output.txt`, its header and a final unterminated line included.
    #[serde(default)]
    pub output_lines: u64,
    /// What ended the run, from the run summary; `None` without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<DigestEnd>,
    /// The delta cycle of the end time, from the run summary; `None` without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_delta: Option<u64>,
}

/// What ended a run, from its run summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DigestEnd {
    /// The end of events, `std.env.finish`, `$finish`, or `finish-after`.
    Finished {
        /// The exit status.
        status: i32,
    },
    /// `std.env.stop` or `$stop`.
    Stopped {
        /// The exit status.
        status: i32,
    },
    /// A budget of the run.
    Budget {
        /// Which budget.
        budget: BudgetKind,
        /// Its limit, as text, such as `10000` or `30 s`.
        limit: String,
    },
    /// The client's stop.
    ClientStop,
    /// A stopping report, an execution error, or an error of the run, such as an elaboration
    /// error.
    Error,
}

/// A budget of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetKind {
    /// `timeout`: the running time of the run.
    Timeout,
    /// `max-time`: the simulation time.
    MaxTime,
    /// `max-deltas`: the delta cycles of one time step.
    MaxDeltas,
    /// `max-active-iterations`: the Active iterations of one SystemVerilog cycle.
    MaxActiveIterations,
}

/// The report that stopped a test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopReport {
    /// Whether it is an assertion, a report, or an execution error.
    pub kind: ReportKind,
    /// Its severity; [`ReportSeverity::Error`] for an execution error.
    pub severity: ReportSeverity,
    /// Its message: the whole message from the run summary, else its first line.
    pub message: String,
    /// The simulation time, in fs.
    pub time_fs: u64,
    /// The delta cycle of the time, from the run summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<u64>,
    /// Where it was reported, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<SourceLocation>,
    /// The design unit that reported it, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_unit: Option<String>,
    /// The instance path of its process, such as `:tb:test_runner:`, from the run summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_path: Option<String>,
    /// The text that its process wrote before it in its cycle, from the run summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preceding_text: Option<String>,
}

/// The kind of a report line.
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

/// The severity of a report line, in increasing order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportSeverity {
    /// `note`.
    Note,
    /// `warning`.
    Warning,
    /// `error`; also every execution error.
    Error,
    /// `failure`.
    Failure,
}

/// A VUnit log entry, as printed in the verbose format.
///
/// The time, logger, and level are kept as printed, since VUnit's time unit and decimals are
/// configurable and custom levels exist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    /// The time, such as `1000000 fs`.
    pub time: String,
    /// The logger, such as `check`.
    pub logger: String,
    /// The level in upper case, such as `ERROR`.
    pub level: String,
    /// The message, with its continuation lines joined by `\n` and their indentation removed.
    pub message: String,
    /// The location of the log call, if VUnit knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<SourceLocation>,
}

/// A location in a source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLocation {
    /// The file, as printed, which may be absolute.
    pub file: String,
    /// The line, from 1.
    pub line: u32,
    /// The column, from 1; VUnit's log locations have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
}

/// The number of report and assertion lines per severity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportCounts {
    /// Notes.
    pub note: u64,
    /// Warnings.
    pub warning: u64,
    /// Errors.
    pub error: u64,
    /// Failures.
    pub failure: u64,
}

impl ReportCounts {
    /// Counts one line of `severity`.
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

/// A report line of the simulator.
static REPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::unwrap_used, reason = "the pattern is valid")]
    Regex::new(
        r"^(?:(?P<file>.+):(?P<line>\d+):(?P<column>\d+):)?@(?P<time>\d+) fs:\((?:(?P<kind>assertion|report) (?P<severity>note|warning|error|failure)|error)\): (?P<rest>.*)$",
    )
    .unwrap()
});

/// The design unit at the end of a report line.
static DESIGN_UNIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::unwrap_used, reason = "the pattern is valid")]
    Regex::new(r"^(?P<message>.*) \((?P<unit>[A-Za-z][\w.]*)\)$").unwrap()
});

/// The first line of a VUnit log entry in the verbose format.
static LOG_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::unwrap_used, reason = "the pattern is valid")]
    Regex::new(
        r"^\s*(?P<time>\d+(?:\.\d+)? (?:fs|ps|ns|us|ms|sec)) - (?P<logger>.+?)\s* - \s*(?P<level>[A-Z][A-Z0-9_]*) - (?P<message>.*)$",
    )
    .unwrap()
});

/// The location at the end of the first line of a VUnit log entry.
static LOG_LOCATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::unwrap_used, reason = "the pattern is valid")]
    Regex::new(r"^(?P<message>.*) \((?P<file>.+):(?P<line>\d+)\)$").unwrap()
});

/// VUnit's stop report, with the name of the level.
static VUNIT_STOP_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::unwrap_used, reason = "the pattern is valid")]
    Regex::new(r"^Stop simulation on log level (?P<level>\S+)$").unwrap()
});

/// Builds a digest line by line, so that tests need no file.
#[derive(Debug)]
pub struct DigestBuilder {
    stop_level: ReportSeverity,
    stop: Option<Box<StopReport>>,
    log_entry: Option<Box<LogEntry>>,
    /// The entry whose continuation lines come next, until the stop.
    open: Option<OpenEntry>,
    /// The last complete entry per level, until the stop.
    entries: FxHashMap<String, LogEntry>,
    counts: ReportCounts,
    end_time_fs: Option<u64>,
    output_lines: u64,
}

impl DigestBuilder {
    /// Returns a builder whose reports stop the simulation from `stop_level` on.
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
            // The entries are frozen at the stop.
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

    /// Returns the digest of the lines read.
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

    /// Returns the last log entry of `level` (as printed, in upper case) in the lines read.
    fn last_entry(mut self, level: &str) -> Option<LogEntry> {
        self.close_entry();
        self.entries.remove(level)
    }

    /// Counts a report line, and takes it as the stop if it is the first at the stop level.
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

    /// Ends the open log entry, which becomes the last of its level.
    fn close_entry(&mut self) {
        if let Some(open) = self.open.take() {
            self.entries.insert(open.entry.level.clone(), open.entry);
        }
    }
}

/// A log entry whose continuation lines are being read.
#[derive(Debug)]
struct OpenEntry {
    /// The entry, with the continuation lines read so far.
    entry: LogEntry,
    /// The indentation of its continuation lines: the length of the first line's prefix.
    prefix: usize,
    /// The continuation lines read so far.
    continuations: usize,
}

/// Reads the output file `path` as a stream of lines (lossy UTF-8, `\r` stripped) into a
/// digest whose reports stop the simulation from `stop_level` on.
///
/// # Errors
///
/// Fails if the file can't be opened or read.
pub fn read_digest(path: &Utf8Path, stop_level: ReportSeverity) -> io::Result<TestDigest> {
    digest_of(BufReader::new(File::open(path)?), stop_level)
}

/// Reads the digest of a failed test from its run summary `summary` and its output file `path`
/// (module docs), or from the output file alone without a summary, whose reports stop the
/// simulation from `stop_level` on.
///
/// # Errors
///
/// Fails if the file can't be opened or read and there is no summary.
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

/// Replaces what `digest` read from the output file with what `summary` says, but for the
/// number of lines and, failing one in the text before the stop, VUnit's log entry.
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

/// Returns the stop report of an `error` end of a run summary without a stop, such as an
/// elaboration error: an execution error with the end's message, at the end's time if any.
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

/// Returns the stop report of the stop of a run summary.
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

/// Reads the lines of `reader` into a digest, each cut to [`MAX_LINE_BYTES`].
fn digest_of(mut reader: impl BufRead, stop_level: ReportSeverity) -> io::Result<TestDigest> {
    let mut builder = DigestBuilder::new(stop_level);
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
            // A cut line, or the last one without a line break.
            skip_line(&mut reader)?;
            &bytes
        };
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        builder.line(&String::from_utf8_lossy(line));
    }
    Ok(builder.finish())
}

/// Skips the rest of the current line of `reader`, its line break included.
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

/// Parses a report line of the simulator.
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

/// Parses the first line of a VUnit log entry; returns the entry and the length of the
/// prefix before its message.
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

/// The text of a continuation line indented by at least `prefix` spaces, without the
/// indentation.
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

/// Cuts `text` to [`MAX_MESSAGE_BYTES`] on a char boundary, ending with `…`.
fn cap(text: &mut String) {
    if text.len() > MAX_MESSAGE_BYTES {
        text.truncate(text.floor_char_boundary(MAX_MESSAGE_BYTES));
        text.push('…');
    }
}
