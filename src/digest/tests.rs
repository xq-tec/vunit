// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Tests of the digest of `output.txt`.

use std::fmt::Write as _;

use super::*;

/// Reads the digest of `text`, for a simulation that stops on reports from `stop_level` on.
fn digest_text(text: &str, stop_level: ReportSeverity) -> TestDigest {
    digest_of(text.as_bytes(), stop_level).unwrap()
}

/// The first line of every output file.
const HEADER: &str = "Seed for lib.tb.test: 0123456789abcdef\n";

/// The report with which VUnit stops the simulation (`core_failure`).
const VUNIT_STOP: &str = "/ws/risim-out/builtins/0123/vhdl/core/src/core_pkg.vhd:85:7:@28000156250000 fs:(report failure): Stop simulation on log level error (core_pkg)\n";

#[test]
fn the_vunit_stop_promotes_its_log_entry() {
    let text = format!(
        "{HEADER}  28000156250000 fs - check                -   ERROR - Match check failed - Got 0011. Expected 0101.\n{VUNIT_STOP}"
    );
    let digest = digest_text(&text, ReportSeverity::Error);
    assert_eq!(
        digest.log_entry,
        Some(Box::new(LogEntry {
            time: "28000156250000 fs".to_owned(),
            logger: "check".to_owned(),
            level: "ERROR".to_owned(),
            message: "Match check failed - Got 0011. Expected 0101.".to_owned(),
            location: None,
        }))
    );
    assert_eq!(
        digest.stop,
        Some(Box::new(StopReport {
            kind: ReportKind::Report,
            severity: ReportSeverity::Failure,
            message: "Stop simulation on log level error".to_owned(),
            time_fs: 28_000_156_250_000,
            delta: None,
            location: Some(SourceLocation {
                file: "/ws/risim-out/builtins/0123/vhdl/core/src/core_pkg.vhd".to_owned(),
                line: 85,
                column: Some(7),
            }),
            design_unit: Some("core_pkg".to_owned()),
            instance_path: None,
            preceding_text: None,
        }))
    );
    assert_eq!(
        digest.counts,
        ReportCounts {
            failure: 1,
            ..ReportCounts::default()
        }
    );
    assert_eq!(digest.end_time_fs, Some(28_000_156_250_000));
    assert_eq!(digest.output_lines, 3);
}

#[test]
fn a_log_entry_keeps_its_continuation_lines_and_location() {
    let prefix = "  1000000 fs - check - ERROR - ";
    let indent = " ".repeat(prefix.len());
    let text = format!(
        "{HEADER}{prefix}Equality check failed (tb.vhd:12)\n{indent}Got 1.\n{indent}  Expected 2.\n{VUNIT_STOP}"
    );
    let entry = digest_text(&text, ReportSeverity::Error).log_entry.unwrap();
    assert_eq!(
        entry.message,
        "Equality check failed\nGot 1.\n  Expected 2."
    );
    assert_eq!(
        entry.location,
        Some(SourceLocation {
            file: "tb.vhd".to_owned(),
            line: 12,
            column: None,
        })
    );
}

#[test]
fn continuation_lines_are_capped() {
    let prefix = "1 ns - check - ERROR - ";
    let indent = " ".repeat(prefix.len());
    let mut text = format!("{prefix}first\n");
    for index in 0..30 {
        writeln!(text, "{indent}{index}").unwrap();
    }
    text.push_str(VUNIT_STOP);
    let entry = digest_text(&text, ReportSeverity::Error).log_entry.unwrap();
    assert_eq!(entry.message.lines().count(), 1 + MAX_CONTINUATION_LINES);
    assert!(entry.message.ends_with("\n19"), "{}", entry.message);
}

#[test]
fn a_log_entry_of_another_level_is_not_promoted() {
    let text = format!(
        "{HEADER}1 ns - check - ERROR - the cause\n2 ns - other - INFO - between\nunrelated text\n{VUNIT_STOP}"
    );
    let digest = digest_text(&text, ReportSeverity::Error);
    assert_eq!(digest.log_entry.unwrap().message, "the cause");

    // Without an entry of the level that the stop names, the digest has no log entry.
    let other_level = format!(
        "{HEADER}1 ns - check - ERROR - not the cause\n{}",
        VUNIT_STOP.replace("level error", "level warning")
    );
    assert_eq!(
        digest_text(&other_level, ReportSeverity::Error).log_entry,
        None
    );
}

#[test]
fn log_entries_after_the_stop_are_ignored() {
    let text = format!(
        "{HEADER}1 ns - check - ERROR - the cause\n{VUNIT_STOP}2 ns - check - ERROR - later\n"
    );
    let digest = digest_text(&text, ReportSeverity::Error);
    assert_eq!(digest.log_entry.unwrap().message, "the cause");
}

#[test]
fn an_assertion_error_stops_at_the_error_level() {
    let text =
        format!("{HEADER}tb.vhd:10:5:@1000 fs:(assertion error): Assertion violation. (tb)\n");
    let digest = digest_text(&text, ReportSeverity::Error);
    let stop = digest.stop.unwrap();
    assert_eq!(stop.kind, ReportKind::Assertion);
    assert_eq!(stop.severity, ReportSeverity::Error);
    assert_eq!(stop.message, "Assertion violation.");
    assert_eq!(stop.design_unit.as_deref(), Some("tb"));
    assert_eq!(digest.log_entry, None);
    assert_eq!(digest.counts.error, 1);
}

#[test]
fn under_the_failure_level_an_error_counts_but_does_not_stop() {
    let text = format!(
        "{HEADER}tb.vhd:10:5:@1000 fs:(assertion error): first (tb)\ntb.vhd:11:5:@2000 fs:(assertion warning): second (tb)\ntb.vhd:12:5:@3000 fs:(report failure): third (tb)\ntb.vhd:13:5:@4000 fs:(report failure): fourth (tb)\n"
    );
    let digest = digest_text(&text, ReportSeverity::Failure);
    let stop = digest.stop.unwrap();
    assert_eq!(stop.message, "third");
    assert_eq!(stop.time_fs, 3000);
    assert_eq!(
        digest.counts,
        ReportCounts {
            note: 0,
            warning: 1,
            error: 1,
            failure: 2,
        }
    );
    assert_eq!(digest.end_time_fs, Some(4000));
}

#[test]
fn an_execution_error_stops_without_counting() {
    let text = format!("{HEADER}tb.vhd:20:9:@5000 fs:(error): index out of range (tb)\n");
    let digest = digest_text(&text, ReportSeverity::Failure);
    assert_eq!(
        digest.stop,
        Some(Box::new(StopReport {
            kind: ReportKind::Error,
            severity: ReportSeverity::Error,
            message: "index out of range".to_owned(),
            time_fs: 5000,
            delta: None,
            location: Some(SourceLocation {
                file: "tb.vhd".to_owned(),
                line: 20,
                column: Some(9),
            }),
            design_unit: Some("tb".to_owned()),
            instance_path: None,
            preceding_text: None,
        }))
    );
    assert_eq!(digest.counts, ReportCounts::default());

    // Some execution errors have neither a location nor a design unit.
    let without_site = format!("{HEADER}@7 fs:(error): delta cycle limit exceeded\n");
    let stop = digest_of(without_site.as_bytes(), ReportSeverity::Error)
        .unwrap()
        .stop
        .unwrap();
    assert_eq!(stop.message, "delta cycle limit exceeded");
    assert_eq!(stop.location, None);
    assert_eq!(stop.design_unit, None);
    assert_eq!(stop.time_fs, 7);
}

#[test]
fn a_report_without_a_location() {
    let text = format!("{HEADER}@0 fs:(report note): hello (test)\n");
    let digest = digest_text(&text, ReportSeverity::Error);
    assert_eq!(digest.stop, None);
    assert_eq!(digest.counts.note, 1);
    assert_eq!(digest.end_time_fs, Some(0));
}

#[test]
fn a_multi_line_report_keeps_its_first_line() {
    let text = format!("{HEADER}tb.vhd:1:1:@9 fs:(report error): first line\nsecond line (tb)\n");
    let digest = digest_text(&text, ReportSeverity::Error);
    let stop = digest.stop.unwrap();
    assert_eq!(stop.message, "first line");
    assert_eq!(stop.design_unit, None);
    assert_eq!(digest.output_lines, 3);
}

#[test]
fn a_file_without_reports() {
    let text = format!("{HEADER}some output\n");
    let digest = digest_text(&text, ReportSeverity::Error);
    assert_eq!(
        digest,
        TestDigest {
            output_lines: 2,
            ..TestDigest::default()
        }
    );
}

#[test]
fn long_messages_are_truncated() {
    let long = "é".repeat(MAX_MESSAGE_BYTES);
    let text = format!("{HEADER}@1 fs:(report failure): {long}\n");
    let message = digest_text(&text, ReportSeverity::Error)
        .stop
        .unwrap()
        .message;
    assert!(message.ends_with('…'));
    assert!(message.len() <= MAX_MESSAGE_BYTES + '…'.len_utf8());
    assert!(message.starts_with("éé"));
}

#[test]
fn a_huge_line_is_cut_and_its_rest_skipped() {
    let huge = "x".repeat(3 * usize::try_from(MAX_LINE_BYTES).unwrap());
    let text = format!(
        "{HEADER}@1 fs:(report note): {huge} (tb)\n{huge}\n@2 fs:(report failure): stop (tb)\n{huge}"
    );
    let digest = digest_text(&text, ReportSeverity::Error);
    assert_eq!(digest.output_lines, 5);
    assert_eq!(digest.counts.note, 1);
    let stop = digest.stop.unwrap();
    assert_eq!(stop.message, "stop");
    assert_eq!(stop.time_fs, 2);
}

#[test]
fn output_lines_count_a_final_unterminated_line() {
    assert_eq!(digest_text("a\nb\n", ReportSeverity::Error).output_lines, 2);
    assert_eq!(digest_text("a\nb", ReportSeverity::Error).output_lines, 2);
    assert_eq!(
        digest_text("a\r\n\r\nb", ReportSeverity::Error).output_lines,
        3
    );
    assert_eq!(digest_text("", ReportSeverity::Error).output_lines, 0);
}

#[test]
fn the_digest_is_read_from_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = Utf8Path::from_path(dir.path()).unwrap().join("output.txt");
    let mut bytes = format!("{HEADER}@1 fs:(report failure): ").into_bytes();
    bytes.extend_from_slice(b"\xff done\r\n");
    std::fs::write(&path, bytes).unwrap();
    let digest = read_digest(&path, ReportSeverity::Error).unwrap();
    assert_eq!(digest.stop.unwrap().message, "\u{fffd} done");
    read_digest(&path.with_file_name("missing"), ReportSeverity::Error).unwrap_err();
}
