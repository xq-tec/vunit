// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The run summary that risim-runner writes at its end into `run_summary.json` of the test's
//! output directory (the run option `summary-path`), from which the digest of a failed test is
//! built ([`crate::digest`]), and from which a passed or failed test takes the counts of its
//! assertions ([`AssertionResults`]) and of its skipped constructs ([`SkippedResults`]).
//!
//! These types mirror risim-runner's `src/summary.rs`, whose README § 5 documents the contract;
//! vunit doesn't depend on riSim's crates.
//! Keys are `snake_case` and kinds `kebab-case`; absent fields are left out.
//! A summary of another version, or one that isn't valid JSON, is ignored, and the digest falls
//! back to the output file.

use std::io;

use camino::Utf8Path;
use serde::Deserialize;

use crate::store::AssertionResults;
use crate::store::SkippedResults;

/// The version of the summary's format that this reader knows.
pub(crate) const SUMMARY_VERSION: u32 = 2;

/// The summary of a run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct RunSummary {
    /// The format's version, [`SUMMARY_VERSION`].
    pub version: u32,
    /// The exit status, after the final procedures.
    pub status: i32,
    /// What ended the run.
    pub end: SummaryEnd,
    /// The time of the end; absent before the simulation started.
    #[serde(default)]
    pub time: Option<SummaryTime>,
    /// The report or execution error that ended the simulation.
    #[serde(default)]
    pub stop: Option<StopRecord>,
    /// The text of an `error` end without a stop, such as an elaboration error.
    #[serde(default)]
    pub message: Option<String>,
    /// The printed reports per severity.
    pub counts: SummaryCounts,
    /// The counts of the assertions; absent for a design without assertions.
    #[serde(default)]
    pub assertions: Option<AssertionResults>,
    /// The counts of the SystemVerilog constructs that the run skipped; absent if it skipped none.
    #[serde(default)]
    pub skipped: Option<SkippedResults>,
}

/// What ended a run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(crate) enum SummaryEnd {
    /// The end of events, `finish`, or `finish-after`.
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
        budget: SummaryBudget,
        /// Its limit, as text.
        limit: String,
    },
    /// The client's stop.
    ClientStop,
    /// A stopping report, an execution error, or an error of the run.
    Error,
}

/// A budget of a run.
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
    /// Femtoseconds.
    pub fs: u64,
    /// The delta cycle, where known.
    #[serde(default)]
    pub delta: Option<u64>,
}

/// The kind of a stop.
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
    /// Its kind.
    pub kind: StopKind,
    /// `note`, `warning`, `error`, `failure`, or a number; absent for an execution error.
    #[serde(default)]
    pub severity: Option<String>,
    /// Its message.
    pub message: String,
    /// The source file.
    #[serde(default)]
    pub file: Option<String>,
    /// The line, from 1.
    #[serde(default)]
    pub line: Option<u32>,
    /// The column, from 1.
    #[serde(default)]
    pub column: Option<u32>,
    /// The design unit.
    #[serde(default)]
    pub design_unit: Option<String>,
    /// The instance path of the process, such as `:tb:test_runner:`.
    #[serde(default)]
    pub instance_path: Option<String>,
    /// The time of the stop.
    pub time: SummaryTime,
    /// The text that the process wrote before the stop in its cycle.
    #[serde(default)]
    pub preceding_text: Option<String>,
}

/// The printed reports of a run per severity.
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

/// Reads the summary at `path`; `None` if it is missing, unreadable, of another version, or not
/// valid JSON, which is logged at debug.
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

/// Parses the summary `bytes` of `path`, as [`read`] does.
fn parse(bytes: &[u8], path: &Utf8Path) -> Option<RunSummary> {
    #[derive(Deserialize)]
    struct Version {
        version: u32,
    }
    match serde_json::from_slice::<Version>(bytes) {
        Ok(Version { version }) if version == SUMMARY_VERSION => {},
        Ok(Version { version }) => {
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
