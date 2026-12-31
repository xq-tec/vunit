// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Diagnostics that are reported to clients.
//!
//! [`LineIndex`] converts byte offsets into the positions of diagnostics.
//! [`ReportLine`] parses the output of `risim analyze --message-format=json`, and
//! [`AnalysisReport::to_diagnostics`] converts the reports in it to diagnostics.

use std::error::Error;
use std::fmt;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use serde::Deserialize;
use serde::Serialize;

/// The severity of a [`Diagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Something is broken, and the affected item is skipped or fails.
    Error,
    /// Something is suspicious, but processing continues.
    Warning,
    /// Additional information.
    Note,
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Note => "note",
        })
    }
}

/// The producer of a set of diagnostics.
///
/// A new set replaces only the previous set of the same producer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSource {
    /// The configuration file or the project specification.
    Config,
    /// Source collection, parsing, dependency analysis, and test discovery.
    Project,
    /// Compilation of source files.
    Compile,
    /// Simulation runs.
    Simulation,
}

impl DiagnosticSource {
    /// All sources.
    pub const ALL: [Self; 4] = [Self::Config, Self::Project, Self::Compile, Self::Simulation];
}

/// A line and column in a file, both counted from 1.
///
/// If the line is valid UTF-8, columns count UTF-16 code units, otherwise bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Position {
    /// The line number, from 1.
    pub line: u32,
    /// The column number, from 1.
    pub column: u32,
}

impl Position {
    /// Creates the position at `line` and `column`, both counted from 1.
    pub const fn new(line: u32, column: u32) -> Self {
        Self { line, column }
    }
}

/// A range in a file, which includes its last character.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Range {
    /// The position of the first character.
    pub start: Position,
    /// The position of the last character, not the position after it.
    pub end: Position,
}

/// The [`Diagnostic::code`] of an error that a crash of the analyzer has caused.
///
/// The cause is then a bug in the analyzer and not in the sources.
pub const INTERNAL_ERROR: &str = "internal-error";

/// A message about a file, or about the project as a whole.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Diagnostic {
    /// How serious the problem is.
    pub severity: Severity,
    /// The human-readable message.
    pub message: String,
    /// The file the message refers to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<Utf8PathBuf>,
    /// The range in `file` the message refers to, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<Range>,
    /// The analyzer's code, such as `type-mismatch`; `None` for checks of this crate.
    ///
    /// The only code that this crate itself sets is [`INTERNAL_ERROR`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Whether the diagnostic is *relaxable*, which means that relaxed mode reports it as a warning
    /// instead of an error.
    ///
    /// This is also `true` for a warning that relaxed mode made of an error.
    /// It is `None` if the producer doesn't know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relaxable: Option<bool>,
    /// The notes of the report that have a location on disk.
    ///
    /// Each of them also follows this diagnostic as a separate [`Severity::Note`] diagnostic, for
    /// clients that don't read this field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<DiagnosticNote>,
}

/// A note of a [`Diagnostic`] with a location, such as the previous declaration of a duplicate one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DiagnosticNote {
    /// The human-readable message.
    pub message: String,
    /// The file the note points to.
    pub file: Utf8PathBuf,
    /// The range in `file` the note points to, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<Range>,
}

impl Diagnostic {
    /// Creates an error that isn't tied to a file.
    pub fn error(message: impl Into<String>) -> Self {
        Self::new(Severity::Error, message)
    }

    /// Creates a warning that isn't tied to a file.
    pub fn warning(message: impl Into<String>) -> Self {
        Self::new(Severity::Warning, message)
    }

    /// Creates a diagnostic that isn't tied to a file.
    pub fn new(severity: Severity, message: impl Into<String>) -> Self {
        Self {
            severity,
            message: message.into(),
            file: None,
            range: None,
            code: None,
            relaxable: None,
            related: Vec::new(),
        }
    }

    /// Attaches the diagnostic to `file`.
    #[must_use]
    pub fn in_file(mut self, file: impl Into<Utf8PathBuf>) -> Self {
        self.file = Some(file.into());
        self
    }

    /// Attaches the diagnostic to `range` in its file.
    #[must_use]
    pub const fn at(mut self, range: Option<Range>) -> Self {
        self.range = range;
        self
    }

    /// Sets the [code](Self::code).
    #[must_use]
    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    /// Sets whether the diagnostic is [relaxable](Self::relaxable).
    #[must_use]
    pub const fn with_relaxable(mut self, relaxable: bool) -> Self {
        self.relaxable = Some(relaxable);
        self
    }

    /// Sets the notes that have a location.
    #[must_use]
    pub fn with_related(mut self, related: Vec<DiagnosticNote>) -> Self {
        self.related = related;
        self
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(file) = &self.file {
            write!(f, "{file}")?;
            if let Some(range) = &self.range {
                write!(f, ":{}:{}", range.start.line, range.start.column)?;
            }
            f.write_str(": ")?;
        }
        write!(f, "{}: {}", self.severity, self.message)
    }
}

/// Converts byte offsets in a text to [`Position`]s.
#[derive(Debug, Clone)]
pub struct LineIndex<'text> {
    text: &'text [u8],
    /// The byte offset of the start of every line.
    line_starts: Vec<usize>,
}

impl<'text> LineIndex<'text> {
    /// Indexes the line starts of `text`.
    pub fn new(text: &'text [u8]) -> Self {
        let line_starts = std::iter::once(0)
            .chain(
                text.iter()
                    .enumerate()
                    .filter(|&(_, &byte)| byte == b'\n')
                    .map(|(offset, _)| offset + 1),
            )
            .collect();
        Self { text, line_starts }
    }

    /// Returns the position of the byte at `offset`.
    ///
    /// An offset past the end of the text counts as its end.
    pub fn position(&self, offset: usize) -> Position {
        let offset = offset.min(self.text.len());
        let line_index = self
            .line_starts
            .partition_point(|&start| start <= offset)
            .saturating_sub(1);
        let line_start = self.line_starts.get(line_index).copied().unwrap_or(0);
        let line_end = self
            .line_starts
            .get(line_index + 1)
            .copied()
            .unwrap_or(self.text.len());
        let line = self.text.get(line_start..line_end).unwrap_or_default();
        let prefix_len = offset - line_start;
        // An offset inside a character gives the position of that character.
        let column = match std::str::from_utf8(line) {
            Ok(line) => line
                .char_indices()
                .take_while(|&(start, ch)| start + ch.len_utf8() <= prefix_len)
                .map(|(_, ch)| ch.len_utf16())
                .sum(),
            Err(_) => prefix_len,
        };
        Position {
            line: saturating_u32(line_index + 1),
            column: saturating_u32(column + 1),
        }
    }

    /// Returns the range of the bytes in `span`.
    ///
    /// An empty span gives the one character at its start, because a [`Range`] can't be empty.
    pub fn range(&self, span: std::ops::Range<usize>) -> Range {
        Range {
            start: self.position(span.start),
            end: self.position(span.end.saturating_sub(1).max(span.start)),
        }
    }
}

fn saturating_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Returns the message of `error` and those of all its causes on one line, separated by `: `.
///
/// The error types of this crate don't repeat the cause in their message, so this function is
/// needed for a complete message.
pub fn error_chain(error: &dyn Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// A line of the output of `risim analyze --message-format=json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportLine {
    /// A diagnostic record.
    Diagnostic(AnalysisReport),
    /// A JSON record of a type that this version doesn't know, or a malformed diagnostic record.
    Other,
    /// A line that isn't a JSON object, such as a crash message.
    Text,
}

impl ReportLine {
    /// Parses a line of output.
    pub fn parse(line: &str) -> Self {
        let Ok(record) = serde_json::from_str::<serde_json::Value>(line) else {
            return Self::Text;
        };
        if !record.is_object() {
            return Self::Text;
        }
        if record.get("type").and_then(serde_json::Value::as_str) != Some("diagnostic") {
            return Self::Other;
        }
        serde_json::from_value(record).map_or(Self::Other, Self::Diagnostic)
    }
}

/// A diagnostic record of `risim analyze`.
///
/// The format is described in riSim's `crates/hydrolyze/doc/diagnostics.md`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AnalysisReport {
    /// The severity.
    pub severity: Severity,
    /// The code, such as `type-mismatch`.
    #[serde(default)]
    pub code: Option<String>,
    /// The message.
    pub message: String,
    /// Where the problem is; `None` for problems of a library or an archive.
    #[serde(default)]
    pub location: Option<ReportLocation>,
    /// Further information, each with an optional location.
    #[serde(default)]
    pub notes: Vec<ReportNote>,
    /// Whether the diagnostic is [relaxable](Diagnostic::relaxable); the analyzer always writes
    /// this field.
    #[serde(default)]
    pub relaxable: bool,
}

/// A location of a JSON report.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReportLocation {
    /// The file as given to `risim analyze`.
    ///
    /// A file that isn't on disk has a name in angle brackets, `<builtin:name>` or `<memory:name>`.
    pub file: String,
    /// The position of the first character.
    #[serde(default)]
    pub start: Option<ReportPosition>,
    /// The position after the last character.
    #[serde(default)]
    pub end: Option<ReportPosition>,
}

/// A position of a JSON report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct ReportPosition {
    /// The line, from 1.
    pub line: u32,
    /// The column in characters, from 1.
    pub column: u32,
    /// The byte offset in the file.
    pub offset: usize,
}

/// A note of a JSON report.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReportNote {
    /// The message.
    pub message: String,
    /// Where the note points to.
    #[serde(default)]
    pub location: Option<ReportLocation>,
}

impl ReportLocation {
    /// Returns the path of the file, resolved against `cwd`, or `None` if the file isn't on disk.
    pub fn path(&self, cwd: &Utf8Path) -> Option<Utf8PathBuf> {
        let is_virtual = self.file.starts_with('<') && self.file.ends_with('>');
        (!is_virtual && !self.file.is_empty()).then(|| cwd.join(&self.file))
    }

    /// Returns the range in the file, or `None` if the location has no positions.
    ///
    /// `source` is the contents of the file, with which the byte offsets are converted.
    /// Without it, the range uses the lines and columns of the report, whose columns count
    /// characters instead of UTF-16 code units.
    pub fn range(&self, source: Option<&[u8]>) -> Option<Range> {
        let (start, end) = (self.start?, self.end?);
        if let Some(source) = source {
            return Some(LineIndex::new(source).range(start.offset..end.offset));
        }
        let start_position = Position::new(start.line, start.column);
        // The end of the report is exclusive.
        let end_position = if (end.line, end.column) > (start.line, start.column + 1) {
            Position::new(end.line, end.column.saturating_sub(1).max(1))
        } else {
            start_position
        };
        Some(Range {
            start: start_position,
            end: end_position,
        })
    }
}

impl AnalysisReport {
    /// Returns the files on disk that the notes point to, in the order of the notes.
    ///
    /// Relative paths are resolved against `cwd`.
    /// A report in an include file has a note `included from here` for each include directive that
    /// led to it.
    /// These notes come first, starting with the innermost directive.
    pub fn note_files<'report>(
        &'report self,
        cwd: &'report Utf8Path,
    ) -> impl Iterator<Item = Utf8PathBuf> + 'report {
        self.notes
            .iter()
            .filter_map(move |note| note.location.as_ref()?.path(cwd))
    }

    /// Converts the report into a diagnostic, which is followed by its notes as separate
    /// diagnostics.
    ///
    /// Only notes with a location on disk become separate diagnostics.
    /// They are also in the field [`related`](Diagnostic::related) of the first diagnostic.
    /// The other notes are appended to its message.
    ///
    /// Relative paths are resolved against `cwd`.
    /// `source` returns the contents of a file, which are needed to convert byte offsets.
    /// A report without a location on disk is attached to `file`, the file that was analyzed,
    /// without a range.
    pub fn to_diagnostics<'source>(
        &self,
        cwd: &Utf8Path,
        file: &Utf8Path,
        mut source: impl FnMut(&Utf8Path) -> Option<&'source [u8]>,
    ) -> Vec<Diagnostic> {
        let mut message = self.message.clone();
        let mut related = Vec::new();
        for note in &self.notes {
            let located = note.location.as_ref().and_then(|location| {
                let path = location.path(cwd)?;
                let range = location.range(source(&path));
                Some((path, range))
            });
            if let Some((path, range)) = located {
                related.push(DiagnosticNote {
                    message: note.message.clone(),
                    file: path,
                    range,
                });
            } else {
                message.push('\n');
                message.push_str(&note.message);
            }
        }
        let notes: Vec<Diagnostic> = related
            .iter()
            .map(|note| {
                Diagnostic::new(Severity::Note, note.message.clone())
                    .in_file(note.file.clone())
                    .at(note.range)
            })
            .collect();
        let mut diagnostic = Diagnostic::new(self.severity, message)
            .with_relaxable(self.relaxable)
            .with_related(related);
        if let Some(code) = &self.code {
            diagnostic = diagnostic.with_code(code.clone());
        }
        let diagnostic = match self
            .location
            .as_ref()
            .and_then(|location| Some((location, location.path(cwd)?)))
        {
            Some((location, path)) => {
                let range = location.range(source(&path));
                diagnostic.in_file(path).at(range)
            },
            None => diagnostic.in_file(file),
        };
        std::iter::once(diagnostic).chain(notes).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_chain_joins_the_sources() {
        let error = crate::config::ReadError {
            path: "a.toml".into(),
            source: std::io::Error::other("gone"),
        };
        assert_eq!(error_chain(&error), "failed to read a.toml: gone");
    }

    #[test]
    fn positions_are_one_based() {
        let index = LineIndex::new(b"ab\ncd\n");
        assert_eq!(index.position(0), Position::new(1, 1));
        assert_eq!(index.position(1), Position::new(1, 2));
        assert_eq!(index.position(3), Position::new(2, 1));
        assert_eq!(index.position(5), Position::new(2, 3));
        assert_eq!(index.position(6), Position::new(3, 1));
        assert_eq!(index.position(100), Position::new(3, 1));
    }

    #[test]
    fn utf8_lines_count_utf16_code_units() {
        // "ä" has two bytes and one UTF-16 code unit, and "𝄞" has four bytes and two code units.
        let text = "äx𝄞y\n".as_bytes();
        let index = LineIndex::new(text);
        assert_eq!(index.position(2), Position::new(1, 2));
        assert_eq!(index.position(7), Position::new(1, 5));
    }

    #[test]
    fn non_utf8_lines_count_bytes() {
        let text = b"\xe4x\ny";
        let index = LineIndex::new(text);
        assert_eq!(index.position(1), Position::new(1, 2));
        assert_eq!(index.position(3), Position::new(2, 1));
    }

    #[test]
    fn range_end_is_last_character() {
        let index = LineIndex::new(b"entity foo is");
        let range = index.range(7..10);
        assert_eq!(range.start, Position::new(1, 8));
        assert_eq!(range.end, Position::new(1, 10));
    }

    #[test]
    fn report_lines() {
        assert_eq!(
            ReportLine::parse("thread 'main' panicked"),
            ReportLine::Text
        );
        assert_eq!(ReportLine::parse("42"), ReportLine::Text);
        assert_eq!(
            ReportLine::parse(r#"{"type":"summary"}"#),
            ReportLine::Other
        );
        assert_eq!(
            ReportLine::parse(r#"{"type":"diagnostic","message":"no severity"}"#),
            ReportLine::Other
        );
        assert_eq!(
            ReportLine::parse(
                r#"{"type":"diagnostic","severity":"warning","code":"x","message":"m","relaxable":false}"#
            ),
            ReportLine::Diagnostic(AnalysisReport {
                severity: Severity::Warning,
                code: Some("x".to_owned()),
                message: "m".to_owned(),
                location: None,
                notes: Vec::new(),
                relaxable: false,
            })
        );
        assert_eq!(
            ReportLine::parse(
                r#"{"type":"diagnostic","severity":"error","code":"x","message":"m","relaxable":true}"#
            ),
            ReportLine::Diagnostic(AnalysisReport {
                severity: Severity::Error,
                code: Some("x".to_owned()),
                message: "m".to_owned(),
                location: None,
                notes: Vec::new(),
                relaxable: true,
            })
        );
    }

    fn parse_report(line: &str) -> AnalysisReport {
        match ReportLine::parse(line) {
            ReportLine::Diagnostic(report) => report,
            other => panic!("not a diagnostic: {other:?}"),
        }
    }

    #[test]
    fn report_ranges_come_from_offsets() {
        // The tab and the "ä" make the columns of the report differ from those of the client.
        let source = "entity e is\n\tconstant \u{e4}: x;\nend;\n";
        let report = parse_report(
            r#"{"type":"diagnostic","severity":"error","code":"c","message":"bad","relaxable":false,"unit":"work.e","location":{"file":"src/e.vhd","start":{"line":2,"column":11,"offset":22},"end":{"line":2,"column":12,"offset":24}},"notes":[{"message":"declared here","location":{"file":"/abs/p.vhd","start":{"line":1,"column":1,"offset":0},"end":{"line":1,"column":3,"offset":2}}},{"message":"in the standard","location":{"file":"<builtin:standard>","start":{"line":1,"column":1,"offset":0},"end":{"line":1,"column":2,"offset":1}}},{"message":"no location"}]}"#,
        );
        let mut read = Vec::new();
        let diagnostics = report.to_diagnostics(
            Utf8Path::new("/root"),
            Utf8Path::new("/root/src/e.vhd"),
            |path| {
                read.push(path.to_owned());
                (path == "/root/src/e.vhd").then_some(source.as_bytes())
            },
        );
        let note_range = Some(Range {
            start: Position::new(1, 1),
            end: Position::new(1, 2),
        });
        assert_eq!(
            diagnostics,
            [
                Diagnostic::error("bad\nin the standard\nno location")
                    .in_file("/root/src/e.vhd")
                    .at(Some(Range {
                        start: Position::new(2, 11),
                        end: Position::new(2, 11),
                    }))
                    .with_code("c")
                    .with_relaxable(false)
                    .with_related(vec![DiagnosticNote {
                        message: "declared here".to_owned(),
                        file: "/abs/p.vhd".into(),
                        range: note_range,
                    }]),
                Diagnostic::new(Severity::Note, "declared here")
                    .in_file("/abs/p.vhd")
                    .at(note_range),
            ]
        );
        assert_eq!(read, ["/abs/p.vhd", "/root/src/e.vhd"]);
        assert_eq!(
            report
                .note_files(Utf8Path::new("/root"))
                .collect::<Vec<_>>(),
            ["/abs/p.vhd"]
        );
    }

    #[test]
    fn reports_without_location_belong_to_the_analysed_file() {
        let report = parse_report(
            r#"{"type":"diagnostic","severity":"error","code":"io","message":"cannot read","relaxable":false}"#,
        );
        let diagnostics =
            report.to_diagnostics(Utf8Path::new("/root"), Utf8Path::new("/root/a.vhd"), |_| {
                None
            });
        assert_eq!(
            diagnostics,
            [Diagnostic::error("cannot read")
                .in_file("/root/a.vhd")
                .with_code("io")
                .with_relaxable(false)]
        );
    }

    #[test]
    fn reports_carry_code_relaxable_and_located_notes() {
        let report = parse_report(
            r#"{"type":"diagnostic","severity":"error","code":"protected-type-required","message":"m","relaxable":true,"location":{"file":"a.vhd","start":{"line":1,"column":1,"offset":0},"end":{"line":1,"column":2,"offset":1}},"notes":[{"message":"here","location":{"file":"b.vhd"}}]}"#,
        );
        let diagnostics =
            report.to_diagnostics(Utf8Path::new("/root"), Utf8Path::new("/root/a.vhd"), |_| {
                None
            });
        let [main, note] = diagnostics.as_slice() else {
            panic!("expected two diagnostics: {diagnostics:?}");
        };
        assert_eq!(main.code.as_deref(), Some("protected-type-required"));
        assert_eq!(main.relaxable, Some(true));
        assert_eq!(
            main.related,
            [DiagnosticNote {
                message: "here".to_owned(),
                file: "/root/b.vhd".into(),
                range: None,
            }]
        );
        assert_eq!(
            *note,
            Diagnostic::new(Severity::Note, "here").in_file("/root/b.vhd")
        );
        assert_eq!(note.code, None);
    }

    #[test]
    fn report_ranges_without_source_use_lines_and_columns() {
        let location = |start: (u32, u32), end: (u32, u32)| ReportLocation {
            file: "a.vhd".to_owned(),
            start: Some(ReportPosition {
                line: start.0,
                column: start.1,
                offset: 0,
            }),
            end: Some(ReportPosition {
                line: end.0,
                column: end.1,
                offset: 0,
            }),
        };
        let range = |start: (u32, u32), end: (u32, u32)| {
            Some(Range {
                start: Position::new(start.0, start.1),
                end: Position::new(end.0, end.1),
            })
        };
        assert_eq!(location((2, 3), (2, 7)).range(None), range((2, 3), (2, 6)));
        assert_eq!(location((2, 3), (2, 4)).range(None), range((2, 3), (2, 3)));
        assert_eq!(location((2, 3), (3, 1)).range(None), range((2, 3), (3, 1)));
        let no_positions = ReportLocation {
            file: "a.vhd".to_owned(),
            start: None,
            end: None,
        };
        assert_eq!(no_positions.range(None), None);
    }

    #[test]
    fn display_includes_location() {
        let diagnostic = Diagnostic::warning("something")
            .in_file("/a/b.vhd")
            .at(Some(Range {
                start: Position::new(3, 4),
                end: Position::new(3, 5),
            }));
        assert_eq!(diagnostic.to_string(), "/a/b.vhd:3:4: warning: something");
    }
}
