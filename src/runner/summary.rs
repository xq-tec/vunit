// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Reading the run summary of a test.
//!
//! The *run summary* is the file `run_summary.json` in the test's output directory.
//! risim-runner writes it at the end of the run, because every simulation sets the run option
//! `summary-path`.
//! The digest of a failed test is built from it; see [`crate::digest`].
//! Failed and passed tests also take the counts of their assertions ([`AssertionResults`]) and of
//! their skipped constructs ([`SkippedResults`]) from it.
//!
//! The format is described in § 5 of the README of risim-runner.
//! The types here mirror those in its `src/summary.rs`, because this crate doesn't depend on
//! riSim's crates.
//!
//! A summary that has another version or isn't valid is ignored.
//! The digest is then built from the output file alone.

use std::io;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use serde::Deserialize;

use crate::store::AssertionResults;
use crate::store::SkippedResults;

/// The version of the format that this module can read.
pub(crate) const SUMMARY_VERSION: u32 = 3;

/// The summary of a run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct RunSummary {
    /// The version of the format, which is always [`SUMMARY_VERSION`].
    pub version: u32,
    /// The exit status, which includes the effect of the final procedures.
    pub status: i32,
    /// What ended the run.
    pub end: SummaryEnd,
    /// The time at which the run ended, or `None` if the simulation hadn't started.
    #[serde(default)]
    pub time: Option<SummaryTime>,
    /// The report or execution error that ended the simulation.
    #[serde(default)]
    pub stop: Option<StopRecord>,
    /// The message of the end [`SummaryEnd::Error`] or [`SummaryEnd::InternalError`] if there is
    /// no `stop`, such as an elaboration error.
    #[serde(default)]
    pub message: Option<String>,
    /// The number of printed reports by severity.
    pub counts: SummaryCounts,
    /// The counts of the assertions, or `None` if the design has none.
    #[serde(default)]
    pub assertions: Option<AssertionResults>,
    /// The counts of the skipped SystemVerilog constructs, or `None` if there are none.
    #[serde(default)]
    pub skipped: Option<SkippedResults>,
}

/// What ended a run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(crate) enum SummaryEnd {
    /// There were no more events, the design called `finish`, or the run option `finish-after` was
    /// reached.
    Finished {
        /// The exit status.
        status: i32,
    },
    /// The design called `std.env.stop` or `$stop`.
    Stopped {
        /// The exit status.
        status: i32,
    },
    /// The run used up one of its budgets.
    Budget {
        /// The budget.
        budget: SummaryBudget,
        /// The limit of the budget, as text.
        limit: String,
    },
    /// A client stopped the simulation.
    ClientStop,
    /// A report or an execution error stopped the simulation, or the run failed for another reason.
    Error,
    /// The run failed because of a bug in riSim.
    InternalError {
        /// The path of the record of the error, or `None` if it couldn't be written.
        #[serde(default)]
        record: Option<String>,
    },
}

/// A budget of a run, named after its run option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SummaryBudget {
    /// `timeout`.
    Timeout,
    /// `max-time`.
    MaxTime,
    /// `max-deltas`.
    MaxDeltas,
    /// `max-active-iterations`.
    MaxActiveIterations,
}

/// A simulation time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub(crate) struct SummaryTime {
    /// The time in femtoseconds.
    pub fs: u64,
    /// The number of the delta cycle, if it is known.
    #[serde(default)]
    pub delta: Option<u64>,
}

/// The kind of a [`StopRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum StopKind {
    /// A report statement.
    Report,
    /// A failed assertion.
    Assertion,
    /// An execution error.
    ExecutionError,
}

/// The report or execution error that ended a simulation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct StopRecord {
    /// What stopped the simulation.
    pub kind: StopKind,
    /// The severity: `note`, `warning`, `error`, `failure`, or the number of a higher one.
    ///
    /// An execution error has none.
    #[serde(default)]
    pub severity: Option<String>,
    /// The complete message.
    pub message: String,
    /// The path of the source file.
    #[serde(default)]
    pub file: Option<String>,
    /// The line, starting at 1.
    #[serde(default)]
    pub line: Option<u32>,
    /// The column, starting at 1.
    #[serde(default)]
    pub column: Option<u32>,
    /// The design unit, such as `vunit_lib.core_pkg`.
    #[serde(default)]
    pub design_unit: Option<String>,
    /// The instance path of the process, such as `:tb:test_runner:`.
    #[serde(default)]
    pub instance_path: Option<String>,
    /// The time of the stop.
    pub time: SummaryTime,
    /// The last text that the process wrote to `OUTPUT` in the same cycle before the stop.
    ///
    /// Only VHDL processes have it.
    #[serde(default)]
    pub preceding_text: Option<String>,
}

/// The number of printed reports by severity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct SummaryCounts {
    /// Notes.
    pub note: u64,
    /// Warnings.
    pub warning: u64,
    /// Errors.
    pub error: u64,
    /// Failures and higher severities.
    pub failure: u64,
    /// Execution errors.
    #[serde(default)]
    pub execution_error: u64,
}

/// Reads the summary at `path`.
///
/// Returns `None` if the file is missing or unreadable, has another version, or isn't valid.
/// The reason is only logged, at the level `debug`.
pub(crate) fn read(path: &Utf8Path) -> Option<RunSummary> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            tracing::debug!(%path, "no run summary");
            return None;
        },
        Err(error) => {
            tracing::debug!(%path, %error, "failed to read the run summary");
            return None;
        },
    };
    parse(&bytes, path)
}

/// Returns whether the simulator has written a summary to `path`, even one of a version that
/// [`read`] can't read.
pub(crate) fn exists(path: &Utf8Path) -> bool {
    read_header(path).is_some()
}

/// Returns whether the summary at `path` explains the exit code `code`, which is that of a panic or
/// of a fatal error.
///
/// A simulator with an explained exit code hasn't crashed; see [`crate::crash`].
///
/// - Exit code 101: every summary explains it, even if it contains another status. A simulator can
///   be rewound after its summary, and the design can then request this code, but the simulator
///   doesn't write a second summary. risim-runner also exits with this code after a panic that it
///   has caught, which it reports itself.
/// - Negative exit codes, which fatal errors have on Windows: a summary explains them only if it
///   contains the same status. risim-runner replaces a requested status outside 0 to 255 by 255, so
///   a design can't cause them.
///
/// If the summary has no status, or if the simulator couldn't finish writing it, the intended exit
/// code is unknown.
/// Every code then counts as explained.
pub(crate) fn explains(path: &Utf8Path, code: i32) -> bool {
    read_header(path).map_or_else(
        || is_unfinished(path),
        |header| code >= 0 || header.status.is_none_or(|status| status == code),
    )
}

/// Returns whether the simulator couldn't finish writing its summary to `path`, for example because
/// the disk was full.
///
/// The simulator first writes the summary to `<path>.tmp`, and leaves this file there if it fails.
fn is_unfinished(path: &Utf8Path) -> bool {
    Utf8PathBuf::from(format!("{path}.tmp")).exists()
}

/// Reads the header of the summary at `path`, or returns `None` if there is no summary.
fn read_header(path: &Utf8Path) -> Option<Header> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The part of a summary that is read for every version of the format.
#[derive(Deserialize)]
struct Header {
    version: u32,
    /// The exit status, like [`RunSummary::status`].
    #[serde(default)]
    status: Option<i32>,
}

/// Parses the contents of a summary, with the same result as [`read`].
fn parse(bytes: &[u8], path: &Utf8Path) -> Option<RunSummary> {
    match serde_json::from_slice::<Header>(bytes) {
        Ok(Header { version, .. }) if version == SUMMARY_VERSION => {},
        Ok(Header { version, .. }) => {
            tracing::debug!(%path, version, "a run summary of an unknown version");
            return None;
        },
        Err(error) => {
            tracing::debug!(%path, %error, "an invalid run summary");
            return None;
        },
    }
    serde_json::from_slice(bytes)
        .inspect_err(|error| tracing::debug!(%path, %error, "an invalid run summary"))
        .ok()
}
