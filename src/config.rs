// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Reading `risim-config.toml` into a [`ProjectSpec`].
//!
//! ```toml
//! # The options of the project: relaxed analysis and elaboration, the IEEE assertions that
//! # simulations report, the optimization preset, and rows or groups of optimizations over it,
//! # where dotted names are quoted, the snapshots, the budgets of every run, and its wave file;
//! # then the options of SystemVerilog and Verilog files, the encoding of all files, and PSL in
//! # the comments and identifiers for the conditional analysis of VHDL files.
//! # Only tables follow, since bare keys after the header would belong to `[options]`.
//! [options]
//! relaxed = true
//! ieee-asserts = "warnings-off"
//! opt-level = "full"
//! snapshots = "on"
//! snapshot-interval = 0.5
//! timeout = 60
//! max-time = "10 ms"
//! max-deltas = 100000
//! wave = "vcd"
//! wave-signals = ["tb.dut.*", "tb.clk"]
//! wave-depth = 3
//! include-dirs = ["inc"]
//! defines = { WIDTH = "8", DEBUG = true, "MAX(a,b)" = "((a)>(b)?(a):(b))" }
//! compilation-unit = "file"
//! keywords = "1800-2017"
//! default-timescale = "1ns/1ps"
//! encoding = "utf-8"
//! psl-comments = true
//! vhdl-defines = { BOARD = "arty", DEBUG_LEVEL = "2" }
//!
//! [options.opt]
//! wake-guards = "off"
//! "mir.cse" = "off"
//!
//! # Optional VUnit features on top of the defaults (VUnit core, com, OSVVM).
//! [vunit]
//! features = ["random", "verification_components"]
//!
//! # One table per library, with source globs relative to the workspace root, and the library's
//! # own options over the project's. A glob can also be a table with the standard of its files.
//! [libraries.my_lib]
//! files = ["src/**/*.vhd", "tb/*.vhd", { path = "ip/*.vhd", vhdl-standard = "2008" }]
//!
//! [libraries.my_lib.options]
//! defines = { DEBUG = false }
//! keywords = "1364-2005"
//! psl-comments = false
//! vhdl-defines = { DEBUG_LEVEL = false }
//! vhdl-standard = "2008"
//!
//! # The riSim toolchain that the launcher runs for the workspace; ignored here.
//! [toolchain]
//! version = "1.4"
//! ```
//!
//! `[options]` can also be written inline, `options = { relaxed = true }`, which stays correct
//! anywhere above the tables.
//! It becomes [`ProjectSpec::options`] for analysis, and the run options `relaxed`, `opt-level`,
//! `snapshots`, `snapshot-interval`, `snapshot-keep`, `snapshot-memory`, `unbuffered-reads`,
//! `skipped-constructs`, `program-finish`, `sv-assertions`, `sv-evaluation-limits` (a table of
//! limits, which a later layer replaces as a whole), `vunits` (a list of PSL verification units
//! `[LIBRARY.]NAME`), `no-vunits`, `timeout`, `max-time`, `max-deltas`, `max-stack-size`,
//! `max-call-depth`, `max-solver-steps`, `wave`, `wave-signals`, `wave-depth`, and `opt.<name>` of
//! every simulation ([`SimOptions::run_options`]); the run options of a configuration go over them
//! ([`SimOptions::overridden_by`]).
//! The snapshot keys, the budgets, `max-stack-size`, `max-call-depth`, `max-solver-steps`, and the
//! wave keys have the JSON types of their run options: `timeout` is a number of seconds,
//! `max-time` a time as a string, `max-deltas`, `max-stack-size`, `max-call-depth`,
//! `max-solver-steps`, and `wave-depth` integers, and `wave` a format, such as `"vcd"`.
//! `wave-signals` is a string of comma-separated globs, or a list of globs, which becomes that
//! string.
//! `wave-path` is no key: every simulation with `wave` writes `wave.<format>` into its output
//! directory ([`crate::simulator::wave_file`]).
//! `relaxed = false`, `unbuffered-reads = false`, and `no-vunits = false` are the same as no key.
//! `max-nesting-depth`, an integer from 64 to 10000, is the nesting limit of VHDL analysis
//! ([`Options::max_nesting_depth`]), and no run option.
//! `ieee-asserts`, `"enable"`, `"warnings-off"`, or `"disable"`, sets which IEEE assertions every
//! simulation reports ([`SimOptions::ieee_asserts`]), and is no run option either, since every
//! simulation sets the run option of that name.
//!
//! `include-dirs`, `defines`, `compilation-unit`, `keywords`, `default-timescale`, `encoding`,
//! `psl-comments`, `vhdl-standard`, and `vhdl-defines` can be set in `[libraries.NAME.options]`
//! too, where they go over the project's ([`Options::for_library`]):
//! - `include-dirs` is a list of directories relative to the workspace root;
//! - `defines` is a table of macros by name, optionally with formal arguments (`"MAX(a,b)"`),
//!   whose values are their texts, or `true` for an empty one; `false` in a library removes the
//!   project's macro, and is an error in `[options]`;
//! - `compilation-unit` is `"file"` or `"library"`, `keywords` one of [`KEYWORD_VERSIONS`], and
//!   `encoding` `"utf-8"` or `"latin-1"`;
//! - `default-timescale` is a time unit and precision as `` `timescale `` takes them, such as
//!   `"1ns/1ps"` ([`TimeScale`]);
//! - `psl-comments`, `true` or `false`, is `--psl-comments` for the VHDL files: a line comment that
//!   starts with the word `psl` contributes the rest of its line as source
//!   ([`Options::psl_comments`]); `false` in a library turns the project's off; verification
//!   units in such comments don't add their files to the compile set, since
//!   [`crate::vhdl_parser`] doesn't read comments;
//! - `vhdl-standard`, `"2008"` or `"2019"`, is the standard of the VHDL files
//!   ([`ProjectSpec::vhdl_standard`], [`LibrarySpec::Sources`]); a value that
//!   [`simulator::check_standard`] rejects is an error, so VHDL-2019 is only available in builds
//!   with debug assertions, until riSim's support is complete;
//! - `integer-bits`, 32 or 64, is the number of bits of the type `INTEGER` in all libraries
//!   ([`ProjectSpec::integer_width`]), project level only, by default that of the project's
//!   `vhdl-standard`; 64 is only available where VHDL-2019 is ([`simulator::check_integer_width`]);
//! - `vhdl-defines` is a table of the identifiers that the conditional analysis of the VHDL files
//!   compares, whose values are strings ([`Options::vhdl_defines`], [`crate::vhdl_conditional`]);
//!   `false` in a library removes the project's identifier, and is an error in `[options]`; names
//!   ignore case, and the standard identifiers, such as `TOOL_NAME`, can't be defined.
//!
//! An element of `files` is a glob or a table `{ path = "…", vhdl-standard = "…" }`, whose standard
//! goes over the library's for the VHDL files that match, also for those that another glob of the
//! list collects ([`FilePattern::vhdl_standard`]).
//!
//! `sv-libraries`, a list of the project's libraries, is library level only, and the other keys
//! of `[options]` are project level only.
//! `sv-libraries` can't name the library itself, and accepts `vunit_lib`, a library of every
//! project.
//! Invalid names are errors and left out; a list without any valid name is left out as a whole,
//! so that the library keeps the libraries derived from its files.
//! `[libraries.vunit_lib.options]` has no valid keys, since the files of `vunit_lib` take the
//! options of VUnit's library.
//!
//! Unknown keys and wrong types in the options tables are errors at their spans, also a table
//! in `[options.opt]`, which names the quoted form.
//! The former list `options = ["-frelaxed"]` and the former `[run]` table are errors that give
//! the new spelling, and nothing of them is applied.
//! Unknown keys elsewhere are warnings.
//!
//! Problems become diagnostics with ranges in the file. Only syntax and type errors prevent a
//! [`ProjectSpec`]; invalid libraries, features, and options are left out of it, also the run
//! options that the check of [`load`] rejects.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::ops;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use serde::Deserialize;
use thiserror::Error;
use toml::Spanned;
use toml::de::DeTable;
use toml::de::DeValue;

use crate::builtins;
use crate::diagnostics::Diagnostic;
use crate::diagnostics::LineIndex;
use crate::diagnostics::Severity;
use crate::library_name;
use crate::project::LibraryNames;
use crate::simulator;
use crate::simulator::CheckRunOptions;
use crate::simulator::RunOptions;
use crate::spec::CompilationUnit;
use crate::spec::Define;
use crate::spec::Encoding;
use crate::spec::Feature;
use crate::spec::FilePattern;
use crate::spec::IeeeAsserts;
use crate::spec::IncludeDir;
use crate::spec::IntegerWidth;
use crate::spec::KEYWORD_VERSIONS;
use crate::spec::LibrarySpec;
use crate::spec::Options;
use crate::spec::PatternLocation;
use crate::spec::ProjectSpec;
use crate::spec::SV_DIRECTIVES;
use crate::spec::SimOptions;
use crate::spec::TimeScale;
use crate::vhdl_conditional;
use crate::vhdl_standard::VhdlStandard;

/// The result of reading a configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The project, unless the file has syntax or type errors.
    pub spec: Option<ProjectSpec>,
    /// Errors and warnings about the file.
    pub diagnostics: Vec<Diagnostic>,
}

/// The configuration file can't be read at all.
#[derive(Debug, Error)]
#[error("failed to read {path}")]
pub struct ReadError {
    /// The configuration file.
    pub path: Utf8PathBuf,
    /// The underlying error.
    #[source]
    pub source: io::Error,
}

/// Reads and parses the configuration file at `path`.
///
/// `check_run_options` checks the run options of its `[options]` table (`relaxed`,
/// `opt-level`, `opt`, the snapshot keys, `unbuffered-reads`, `skipped-constructs`,
/// `program-finish`, `sv-assertions`, `sv-evaluation-limits`, `vunits`, `no-vunits`, the budgets,
/// and the wave keys), one key at a time; a key that it rejects is an error and isn't applied.
///
/// # Errors
///
/// Fails only if the file can't be read; problems with its contents, including invalid UTF-8,
/// are diagnostics.
pub fn load(
    path: &Utf8Path,
    check_run_options: Option<CheckRunOptions>,
) -> Result<Config, ReadError> {
    let content = fs::read(path).map_err(|source| ReadError {
        path: path.to_owned(),
        source,
    })?;
    Ok(match str::from_utf8(&content) {
        Ok(content) => parse(path, content, check_run_options),
        Err(error) => {
            let offset = error.valid_up_to();
            let range = LineIndex::new(&content).range(offset..offset);
            Config {
                spec: None,
                diagnostics: vec![
                    Diagnostic::error("the file isn't valid UTF-8")
                        .in_file(path)
                        .at(Some(range)),
                ],
            }
        },
    })
}

/// Parses `content`, the configuration file at `path`, as [`load`] does.
pub fn parse(path: &Utf8Path, content: &str, check_run_options: Option<CheckRunOptions>) -> Config {
    let mut parser = Parser {
        path,
        lines: LineIndex::new(content.as_bytes()),
        diagnostics: Vec::new(),
        check_run_options,
    };
    let spec = parser.parse(content);
    Config {
        spec,
        diagnostics: parser.diagnostics,
    }
}

/// The keys of `[options]` that are project level only: the run options, `max-nesting-depth`,
/// and `integer-bits`, which only analysis takes, and `ieee-asserts`, which every simulation sets.
const PROJECT_KEYS: [&str; 26] = [
    "relaxed",
    MAX_NESTING_DEPTH,
    INTEGER_BITS,
    "opt-level",
    "opt",
    "snapshots",
    "snapshot-interval",
    "snapshot-keep",
    "snapshot-memory",
    "unbuffered-reads",
    SKIPPED_CONSTRUCTS,
    PROGRAM_FINISH,
    SV_ASSERTIONS,
    SV_EVALUATION_LIMITS,
    VUNITS,
    "no-vunits",
    "timeout",
    "max-time",
    "max-deltas",
    "max-stack-size",
    "max-call-depth",
    "max-solver-steps",
    "wave",
    WAVE_SIGNALS,
    "wave-depth",
    IEEE_ASSERTS,
];

/// The simulation option of the IEEE assertions that a simulation reports
/// ([`SimOptions::ieee_asserts`]): `"enable"`, `"warnings-off"`, or `"disable"`.
const IEEE_ASSERTS: &str = "ieee-asserts";

/// The analysis option of the deepest nesting of VHDL constructs, an integer from 64 to 10000.
const MAX_NESTING_DEPTH: &str = "max-nesting-depth";

/// The analysis option of the number of bits of the type `INTEGER`, 32 or 64.
const INTEGER_BITS: &str = "integer-bits";

/// The lowest value of [`MAX_NESTING_DEPTH`], that of hydrolyze's `AnalysisOptions`.
const LOWEST_MAX_NESTING_DEPTH: i64 = 64;

/// The highest value of [`MAX_NESTING_DEPTH`], that of hydrolyze's `AnalysisOptions`.
const HIGHEST_MAX_NESTING_DEPTH: i64 = 10_000;

/// The run option of the globs of the signals in the wave file, a string of comma-separated
/// globs.
const WAVE_SIGNALS: &str = "wave-signals";

/// The run option of the wave file's path, which every simulation sets itself.
const WAVE_PATH: &str = "wave-path";

/// The run option of what riSim does with the SystemVerilog verification constructs that it
/// skips, `"warn"`, `"error"`, or `"strict"`, which also rejects specify blocks,
/// `$sdf_annotate`, and dump tasks.
const SKIPPED_CONSTRUCTS: &str = "skipped-constructs";

/// The run option of whether the end of all SystemVerilog programs ends a simulation, `"always"`
/// or `"sv-tops"`, only one whose tops are all SystemVerilog.
const PROGRAM_FINISH: &str = "program-finish";

/// The run option of whether every simulation checks concurrent SystemVerilog assertions, `"on"` or
/// `"off"`.
const SV_ASSERTIONS: &str = "sv-assertions";

/// The run option of the limits of riSim's constant evaluation of SystemVerilog elaboration, a
/// table of [`SV_EVALUATION_LIMIT_NAMES`].
const SV_EVALUATION_LIMITS: &str = "sv-evaluation-limits";

/// The run option of the PSL verification units that every simulation binds besides the bound
/// ones, a list of names `[LIBRARY.]NAME`.
const VUNITS: &str = "vunits";

/// The limits of [`SV_EVALUATION_LIMITS`].
const SV_EVALUATION_LIMIT_NAMES: [&str; 4] = ["statements", "calls", "elements", "iterations"];

/// The keys of `[options]` that a library can set too.
const SHARED_KEYS: [&str; 9] = [
    "include-dirs",
    "defines",
    "compilation-unit",
    "keywords",
    "default-timescale",
    "encoding",
    "psl-comments",
    VHDL_STANDARD,
    VHDL_DEFINES,
];

/// The standard of the VHDL files, `"2008"` or `"2019"`, also a key of the tables in `files`.
const VHDL_STANDARD: &str = "vhdl-standard";

/// The identifiers of the conditional analysis of the VHDL files, a table of strings.
const VHDL_DEFINES: &str = "vhdl-defines";

/// The key of `[libraries.NAME.options]` that is library level only.
const SV_LIBRARIES: &str = "sv-libraries";

/// The elements of the former list `options` that make the project relaxed.
const LEGACY_RELAXED: [&str; 3] = ["--relaxed", "-frelaxed", "-frelaxed-rules"];

/// The fields of the options tables and of the former `[run]` take any value, so that a wrong
/// type is a diagnostic of ours and not a serde error that drops the spec.
#[derive(Deserialize)]
struct RawConfig {
    /// `[options]`.
    options: Option<Spanned<toml::Value>>,
    #[serde(default)]
    vunit: RawVunit,
    #[serde(default)]
    libraries: BTreeMap<String, RawLibrary>,
    /// The former `[run]` table, which is an error.
    run: Option<Spanned<toml::Value>>,
    /// Read by the riSim launcher, which selects the toolchain by it; accepted here so that it
    /// isn't an unknown key.
    #[serde(default)]
    #[expect(dead_code, reason = "only the launcher uses the toolchain version")]
    toolchain: Option<RawToolchain>,
}

/// The `[toolchain]` table.
#[derive(Deserialize)]
struct RawToolchain {
    /// The toolchain's version, version prefix or `latest`.
    #[expect(dead_code, reason = "only the launcher uses the toolchain version")]
    version: Option<String>,
}

#[derive(Default, Deserialize)]
struct RawVunit {
    #[serde(default)]
    features: Vec<Spanned<String>>,
}

/// The type of the value of a typed run option key of `[options]`: a snapshot key, a budget, or
/// a wave key.
#[derive(Clone, Copy)]
enum RunValue {
    /// A string, such as `"on"`.
    Text,
    /// A file format as a string, such as `"vcd"`.
    Format,
    /// A time as a string, such as `"1 ms"`.
    Time,
    /// A number of seconds, integer or not, such as `10` or `0.5`.
    Seconds,
    /// An integer.
    Integer,
}

impl RunValue {
    /// The type of the key `key`, one of `snapshots`, `snapshot-interval`, `snapshot-keep`,
    /// `snapshot-memory`, `timeout`, `max-time`, `max-deltas`, `max-stack-size`,
    /// `max-call-depth`, `max-solver-steps`, `wave`, and `wave-depth`.
    fn of(key: &str) -> Self {
        match key {
            "snapshots" => Self::Text,
            "wave" => Self::Format,
            "max-time" => Self::Time,
            "snapshot-interval" | "timeout" => Self::Seconds,
            _ => Self::Integer,
        }
    }

    /// Returns the JSON value of `value` if it has this type.
    fn json(self, value: &toml::Value) -> Option<serde_json::Value> {
        match (self, value) {
            (Self::Text | Self::Format | Self::Time, toml::Value::String(text)) => {
                Some(text.clone().into())
            },
            (Self::Seconds | Self::Integer, toml::Value::Integer(integer)) => {
                Some((*integer).into())
            },
            (Self::Seconds, toml::Value::Float(float)) => {
                serde_json::Number::from_f64(*float).map(Into::into)
            },
            _ => None,
        }
    }

    /// Describes the type, for the error of a value of another one.
    const fn description(self) -> &'static str {
        match self {
            Self::Text => "a string, such as \"on\"",
            Self::Format => "a format, such as \"vcd\"",
            Self::Time => "a time, such as \"1 ms\"",
            Self::Seconds => "a number of seconds, such as 10 or 0.5",
            Self::Integer => "an integer",
        }
    }
}

#[derive(Deserialize)]
struct RawLibrary {
    /// Globs, or tables with a glob and the standard of its files.
    files: Vec<Spanned<toml::Value>>,
    /// `[libraries.NAME.options]`.
    options: Option<Spanned<toml::Value>>,
}

/// A library of `sv-libraries`, with the span of its name.
type ListedLibrary = (String, Option<ops::Range<usize>>);

/// What the options table of a library sets.
#[derive(Default)]
struct LibraryOptions {
    /// The options of analysis, without `sv-libraries`.
    options: Options,
    /// `vhdl-standard`.
    vhdl_standard: Option<VhdlStandard>,
    /// `sv-libraries`, unchecked.
    sv_libraries: Option<Vec<ListedLibrary>>,
}

/// A step in the path of an ignored key.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PathSegment {
    Key(String),
    Index(usize),
}

struct Parser<'config> {
    path: &'config Utf8Path,
    lines: LineIndex<'config>,
    diagnostics: Vec<Diagnostic>,
    check_run_options: Option<CheckRunOptions>,
}

impl Parser<'_> {
    fn diagnostic(&mut self, severity: Severity, message: String, span: Option<ops::Range<usize>>) {
        self.diagnostics.push(
            Diagnostic::new(severity, message)
                .in_file(self.path)
                .at(span.map(|span| self.lines.range(span))),
        );
    }

    fn parse(&mut self, content: &str) -> Option<ProjectSpec> {
        let table = match DeTable::parse(content) {
            Ok(table) => table,
            Err(error) => {
                self.diagnostic(Severity::Error, error.message().to_owned(), error.span());
                return None;
            },
        };

        let mut ignored = Vec::new();
        let raw: RawConfig =
            match serde_ignored::deserialize(toml::Deserializer::from(table.clone()), |path| {
                ignored.push(path_segments(&path));
            }) {
                Ok(raw) => raw,
                Err(error) => {
                    self.diagnostic(Severity::Error, error.message().to_owned(), error.span());
                    return None;
                },
            };
        // The table iterates keys by name; report them in file order.
        let mut ignored: Vec<_> = ignored
            .into_iter()
            .map(|path| (key_span(table.get_ref(), &path), path))
            .collect();
        ignored.sort_by_key(|(span, _)| span.as_ref().map(|span| span.start));
        for (span, path) in ignored {
            let name = path
                .iter()
                .map(|segment| match segment {
                    PathSegment::Key(key) => key.clone(),
                    PathSegment::Index(index) => index.to_string(),
                })
                .collect::<Vec<_>>()
                .join(".");
            self.diagnostic(
                Severity::Warning,
                format!("unknown key '{name}' is ignored"),
                span,
            );
        }

        Some(self.build_spec(raw, table.get_ref()))
    }

    fn build_spec(&mut self, raw: RawConfig, table: &DeTable<'_>) -> ProjectSpec {
        let mut spec = ProjectSpec::new();

        for feature in raw.vunit.features {
            match feature.get_ref().parse::<Feature>() {
                Ok(parsed) => {
                    spec.features.insert(parsed);
                },
                Err(error) => {
                    let message = format!(
                        "{error}; expected one of: {}",
                        Feature::ALL.map(Feature::name).join(", ")
                    );
                    self.diagnostic(Severity::Error, message, Some(feature.span()));
                },
            }
        }

        // Keep the libraries in the order of the file; the map sorts them by name.
        let mut libraries: Vec<_> = raw
            .libraries
            .into_iter()
            .map(|(name, library)| {
                let span = key_span(
                    table,
                    &[
                        PathSegment::Key("libraries".to_owned()),
                        PathSegment::Key(name.clone()),
                    ],
                );
                (span, name, library)
            })
            .collect();
        libraries.sort_by_key(|(span, _, _)| span.as_ref().map(|span| span.start));
        let mut names = LibraryNames::new();
        // The libraries of `sv-libraries`, checked once every name is known: the index of the
        // library in the spec, and each name with its span.
        let mut sv_libraries = Vec::new();
        for (span, name, library) in libraries {
            if let Err(error) = names.insert(&name) {
                self.diagnostic(Severity::Error, error.to_string(), span);
                continue;
            }

            let files = library
                .files
                .into_iter()
                .enumerate()
                .filter_map(|(index, entry)| self.file_pattern(&name, index, entry, table))
                .collect();
            let LibraryOptions {
                options,
                vhdl_standard,
                sv_libraries: listed,
            } = library
                .options
                .map(|options| self.library_options(&name, options, table))
                .unwrap_or_default();
            if let Some(listed) = listed {
                sv_libraries.push((spec.libraries.len(), listed));
            }
            spec.libraries.push(LibrarySpec::Sources {
                name,
                files,
                vhdl_standard,
                options,
            });
        }

        for (index, listed) in sv_libraries {
            let LibrarySpec::Sources { name, options, .. } = &mut spec.libraries[index] else {
                unreachable!("a configuration file has source libraries only");
            };
            let name = name.clone();
            options.sv_libraries = self.sv_libraries(&name, listed, &names);
        }

        let mut run_options = RunOptions::new();
        let mut ieee_asserts = None;
        if let Some(options) = raw.options {
            spec.options = self.options(
                options,
                table,
                &mut run_options,
                &mut ieee_asserts,
                &mut spec.vhdl_standard,
                &mut spec.integer_width,
            );
        }
        if raw.run.is_some() {
            self.diagnostic(
                Severity::Error,
                "[run] is part of [options] now: write opt-level and the snapshot keys there, and \
                 [options.opt] for [run.opt]"
                    .to_owned(),
                key_span(table, &[PathSegment::Key("run".to_owned())]),
            );
        }
        spec.sim_options = SimOptions {
            run_options: Some(run_options),
            ieee_asserts,
            ..SimOptions::default()
        };
        spec
    }

    /// Reads the element `index` of `files` of the library `library`, a glob, or a table with a
    /// glob and the standard of its files; reports an invalid one and returns `None`.
    ///
    /// An invalid standard is an error too, but the glob still counts.
    fn file_pattern(
        &mut self,
        library: &str,
        index: usize,
        entry: Spanned<toml::Value>,
        table: &DeTable<'_>,
    ) -> Option<FilePattern> {
        const PATH: &str = "path";
        let what = format!("an element of 'files' in [libraries.{library}]");
        let mut base = key_path(&["libraries", library, "files"], &[]);
        base.push(PathSegment::Index(index));
        let path = |key: &str| {
            let mut path = base.clone();
            path.push(PathSegment::Key(key.to_owned()));
            path
        };
        let span = entry.span();
        let mut vhdl_standard = None;
        let (pattern, span) = match entry.into_inner() {
            toml::Value::String(pattern) => (pattern, span),
            toml::Value::Table(mut keys) => {
                let pattern = keys.remove(PATH);
                for (key, value) in in_file_order(table, keys, path) {
                    if key == VHDL_STANDARD {
                        let what = format!("'{key}' of {what}");
                        let value_span = value_span(table, &path(&key));
                        vhdl_standard = self.vhdl_standard_option(&value, &what, value_span);
                    } else {
                        self.diagnostic(
                            Severity::Warning,
                            format!(
                                "unknown key 'libraries.{library}.files.{index}.{key}' is ignored"
                            ),
                            key_span(table, &path(&key)),
                        );
                    }
                }
                let pattern_span = value_span(table, &path(PATH));
                match pattern {
                    Some(toml::Value::String(pattern)) => (pattern, pattern_span.unwrap_or(span)),
                    Some(other) => {
                        let message = format!("'{PATH}' of {what} is a string, not {other}");
                        self.diagnostic(Severity::Error, message, pattern_span);
                        return None;
                    },
                    None => {
                        let message = format!(
                            "{what} has no '{PATH}'; write {{ {PATH} = \"src/*.vhd\", … }}"
                        );
                        self.diagnostic(Severity::Error, message, Some(span));
                        return None;
                    },
                }
            },
            other => {
                // The table form only serves `vhdl-standard`.
                let table_form = if simulator::vhdl_2019_available() {
                    format!(", or a table with a '{PATH}'")
                } else {
                    String::new()
                };
                let message =
                    format!("{what} is a pattern, such as \"src/*.vhd\"{table_form}, not {other}");
                self.diagnostic(Severity::Error, message, Some(span));
                return None;
            },
        };
        Some(FilePattern {
            pattern,
            vhdl_standard,
            location: Some(PatternLocation {
                file: self.path.to_owned(),
                range: self.lines.range(span),
            }),
        })
    }

    /// Reads `[options]` from `value`: its analysis options, its run options into `run_options`,
    /// those that the check accepts, `ieee-asserts` into `ieee_asserts`, `vhdl-standard` into
    /// `vhdl_standard`, and `integer-bits` into `integer_width`.
    fn options(
        &mut self,
        value: Spanned<toml::Value>,
        table: &DeTable<'_>,
        run_options: &mut RunOptions,
        ieee_asserts: &mut Option<IeeeAsserts>,
        vhdl_standard: &mut VhdlStandard,
        integer_width: &mut Option<IntegerWidth>,
    ) -> Options {
        let mut options = Options::default();
        let span = value.span();
        let keys = match value.into_inner() {
            toml::Value::Table(keys) => keys,
            toml::Value::Array(list) => {
                self.legacy_options(&list, table);
                return options;
            },
            _ => {
                self.diagnostic(
                    Severity::Error,
                    "`options` is a table, such as options = { relaxed = true }".to_owned(),
                    Some(span),
                );
                return options;
            },
        };
        let path = |key: &str| -> Vec<PathSegment> {
            vec![
                PathSegment::Key("options".to_owned()),
                PathSegment::Key(key.to_owned()),
            ]
        };
        for (key, entry) in in_file_order(table, keys, path) {
            let key_span = key_span(table, &path(&key));
            let value_span = value_span(table, &path(&key));
            match key.as_str() {
                "relaxed" => {
                    options.relaxed = self.flag_option(key, &entry, value_span, run_options);
                },
                MAX_NESTING_DEPTH => {
                    options.max_nesting_depth = self.nesting_depth_option(&entry, value_span);
                },
                INTEGER_BITS => *integer_width = self.integer_bits_option(&entry, value_span),
                IEEE_ASSERTS => *ieee_asserts = self.ieee_asserts_option(&entry, value_span),
                "unbuffered-reads" | "no-vunits" => {
                    self.flag_option(key, &entry, value_span, run_options);
                },
                "opt-level" => {
                    let level = match entry {
                        toml::Value::String(level) => Some(level),
                        // `-O 2` is a preset too.
                        toml::Value::Integer(level) => Some(level.to_string()),
                        other => {
                            let message = format!(
                                "'opt-level' in [options] is a preset, such as \"full\" or 2, \
                                 not {other}"
                            );
                            self.diagnostic(Severity::Error, message, value_span.clone());
                            None
                        },
                    };
                    if let Some(level) = level {
                        self.run_option(
                            "opt-level".to_owned(),
                            level.into(),
                            "'opt-level' in [options]",
                            value_span,
                            run_options,
                        );
                    }
                },
                "snapshots" | "snapshot-interval" | "snapshot-keep" | "snapshot-memory"
                | "timeout" | "max-time" | "max-deltas" | "max-stack-size" | "max-call-depth"
                | "max-solver-steps" | "wave" | "wave-depth" => {
                    self.typed_option(key, &entry, value_span, run_options);
                },
                WAVE_SIGNALS => self.wave_signals_option(key, entry, value_span, run_options),
                VUNITS => self.vunits_option(key, entry, value_span, run_options),
                WAVE_PATH => self.diagnostic(
                    Severity::Error,
                    format!(
                        "'{WAVE_PATH}' can't be set in [options]; every simulation with 'wave' \
                         writes wave.<format> into its output directory"
                    ),
                    key_span,
                ),
                SKIPPED_CONSTRUCTS => {
                    let modes = &["warn", "error", "strict"];
                    self.mode_option(key, entry, modes, value_span, run_options);
                },
                PROGRAM_FINISH => {
                    let modes = &["always", "sv-tops"];
                    self.mode_option(key, entry, modes, value_span, run_options);
                },
                SV_ASSERTIONS => {
                    let modes = &["on", "off"];
                    self.mode_option(key, entry, modes, value_span, run_options);
                },
                SV_EVALUATION_LIMITS => {
                    self.sv_evaluation_limits_option(key, entry, value_span, table, run_options);
                },
                "opt" => match entry {
                    toml::Value::Table(modes) => self.opt_modes(modes, table, run_options),
                    _ => self.diagnostic(
                        Severity::Error,
                        "'opt' in [options] is a table of modes, such as [options.opt] or opt = \
                         { wake-guards = \"off\" }"
                            .to_owned(),
                        value_span,
                    ),
                },
                VHDL_STANDARD => {
                    let what = format!("'{key}' in [options]");
                    if let Some(standard) = self.vhdl_standard_option(&entry, &what, value_span) {
                        *vhdl_standard = standard;
                    }
                },
                _ if SHARED_KEYS.contains(&key.as_str()) => {
                    self.shared_option(&key, entry, &["options"], table, &mut options);
                },
                SV_LIBRARIES => self.diagnostic(
                    Severity::Error,
                    format!(
                        "'{SV_LIBRARIES}' is a library option; set it in [libraries.NAME.options]"
                    ),
                    key_span,
                ),
                _ => self.diagnostic(Severity::Error, unknown_project_option(&key), key_span),
            }
        }
        options
    }

    /// Adds the boolean key `key` of `[options]` with the value `entry` at `span` to
    /// `run_options` as the run option of the same name if it is `true` and the check accepts it,
    /// and returns whether it did.
    ///
    /// `false` is the same as no key, so that it can't mask the key of a configuration.
    fn flag_option(
        &mut self,
        key: String,
        entry: &toml::Value,
        span: Option<ops::Range<usize>>,
        run_options: &mut RunOptions,
    ) -> bool {
        let what = format!("'{key}' in [options]");
        match entry {
            toml::Value::Boolean(true) => {
                self.run_option(key, serde_json::Value::Bool(true), &what, span, run_options)
            },
            toml::Value::Boolean(false) => false,
            other => {
                let message = format!("{what} is true or false, not {other}");
                self.diagnostic(Severity::Error, message, span);
                false
            },
        }
    }

    /// Returns the value `entry` of `ieee-asserts` in `[options]` at `span` if it is one of its
    /// modes, or reports it.
    fn ieee_asserts_option(
        &mut self,
        entry: &toml::Value,
        span: Option<ops::Range<usize>>,
    ) -> Option<IeeeAsserts> {
        let mode = entry.as_str().and_then(|mode| {
            [
                IeeeAsserts::Enable,
                IeeeAsserts::WarningsOff,
                IeeeAsserts::Disable,
            ]
            .into_iter()
            .find(|candidate| candidate.name() == mode)
        });
        if mode.is_none() {
            let message = format!(
                "'{IEEE_ASSERTS}' in [options] is \"enable\", \"warnings-off\", or \"disable\", \
                 not {entry}"
            );
            self.diagnostic(Severity::Error, message, span);
        }
        mode
    }

    /// Returns the standard that `entry`, the value of `what`, a key `vhdl-standard`, at `span`
    /// names, or reports it if it is none that riSim supports.
    fn vhdl_standard_option(
        &mut self,
        entry: &toml::Value,
        what: &str,
        span: Option<ops::Range<usize>>,
    ) -> Option<VhdlStandard> {
        let standard = match entry.as_str() {
            Some("2008") => Some(VhdlStandard::Vhdl2008),
            Some("2019") => Some(VhdlStandard::Vhdl2019),
            _ => None,
        };
        let message = match standard.map(simulator::check_standard) {
            Some(Ok(())) => return standard,
            Some(Err(error)) => format!("{what}: {error}"),
            None => {
                let expected = if simulator::vhdl_2019_available() {
                    "\"2008\" or \"2019\""
                } else {
                    "\"2008\""
                };
                format!("{what} is {expected}, not {entry}")
            },
        };
        self.diagnostic(Severity::Error, message, span);
        None
    }

    /// Returns the width that the value `entry` of `integer-bits` in `[options]` at `span` gives,
    /// or reports it if it is none that riSim supports.
    fn integer_bits_option(
        &mut self,
        entry: &toml::Value,
        span: Option<ops::Range<usize>>,
    ) -> Option<IntegerWidth> {
        let width = [IntegerWidth::Bits32, IntegerWidth::Bits64]
            .into_iter()
            .find(|width| entry.as_integer() == Some(i64::from(width.bits())));
        let message = match width.map(simulator::check_integer_width) {
            Some(Ok(())) => return width,
            Some(Err(error)) => format!("'{INTEGER_BITS}' in [options]: {error}"),
            None => {
                let expected = if simulator::vhdl_2019_available() {
                    "32 or 64"
                } else {
                    "32"
                };
                format!("'{INTEGER_BITS}' in [options] is {expected}, not {entry}")
            },
        };
        self.diagnostic(Severity::Error, message, span);
        None
    }

    /// Returns the value `entry` of `max-nesting-depth` in `[options]` at `span` if it is an
    /// integer in its range, or reports it.
    fn nesting_depth_option(
        &mut self,
        entry: &toml::Value,
        span: Option<ops::Range<usize>>,
    ) -> Option<u32> {
        let depth = match *entry {
            toml::Value::Integer(depth)
                if (LOWEST_MAX_NESTING_DEPTH..=HIGHEST_MAX_NESTING_DEPTH).contains(&depth) =>
            {
                u32::try_from(depth).ok()
            },
            _ => None,
        };
        if depth.is_none() {
            let message = format!(
                "'{MAX_NESTING_DEPTH}' in [options] is an integer from \
                 {LOWEST_MAX_NESTING_DEPTH} to {HIGHEST_MAX_NESTING_DEPTH}, not {entry}"
            );
            self.diagnostic(Severity::Error, message, span);
        }
        depth
    }

    /// Adds the snapshot, budget, `max-stack-size`, `max-call-depth`, `max-solver-steps`, or wave
    /// key `key` of `[options]` with the value `entry` at `span` to `run_options` as the run
    /// option of the same name, if it has the key's type ([`RunValue`]) and the check accepts it.
    fn typed_option(
        &mut self,
        key: String,
        entry: &toml::Value,
        span: Option<ops::Range<usize>>,
        run_options: &mut RunOptions,
    ) {
        let kind = RunValue::of(&key);
        let what = format!("'{key}' in [options]");
        if let Some(json) = kind.json(entry) {
            self.run_option(key, json, &what, span, run_options);
        } else {
            let message = format!("{what} is {}, not {entry}", kind.description());
            self.diagnostic(Severity::Error, message, span);
        }
    }

    /// Adds the key `key`, `wave-signals`, of `[options]` with the value `entry` at `span` to
    /// `run_options` as the run option of the same name, if it is a string or a list of strings,
    /// which become one string of comma-separated globs, and the check accepts it.
    fn wave_signals_option(
        &mut self,
        key: String,
        entry: toml::Value,
        span: Option<ops::Range<usize>>,
        run_options: &mut RunOptions,
    ) {
        let what = format!("'{key}' in [options]");
        let globs = match entry {
            toml::Value::String(globs) => Some(globs),
            toml::Value::Array(list) => list
                .iter()
                .map(|glob| glob.as_str())
                .collect::<Option<Vec<_>>>()
                .map(|globs| globs.join(",")),
            _ => None,
        };
        let Some(globs) = globs else {
            let message = format!(
                "{what} is a string of comma-separated globs or a list of globs, such as \
                 [\"tb.dut.*\"]"
            );
            self.diagnostic(Severity::Error, message, span);
            return;
        };
        self.run_option(key, globs.into(), &what, span, run_options);
    }

    /// Adds the key `key`, `vunits`, of `[options]` with the value `entry` at `span` to
    /// `run_options` as the run option of the same name, if it is a list of strings and the check
    /// accepts it.
    fn vunits_option(
        &mut self,
        key: String,
        entry: toml::Value,
        span: Option<ops::Range<usize>>,
        run_options: &mut RunOptions,
    ) {
        let what = format!("'{key}' in [options]");
        let names = match entry {
            toml::Value::Array(list) if list.iter().all(toml::Value::is_str) => list
                .into_iter()
                .filter_map(|name| name.as_str().map(|name| name.to_owned().into()))
                .collect::<Vec<serde_json::Value>>(),
            _ => {
                let message =
                    format!("{what} is a list of verification units, such as [\"lib.checks\"]");
                self.diagnostic(Severity::Error, message, span);
                return;
            },
        };
        self.run_option(key, names.into(), &what, span, run_options);
    }

    /// Adds the key `key` of `[options]` with the value `entry` at `span` to `run_options` as the
    /// run option of the same name, if it is one of `modes`, two or more, and the check accepts
    /// it.
    fn mode_option(
        &mut self,
        key: String,
        entry: toml::Value,
        modes: &[&str],
        span: Option<ops::Range<usize>>,
        run_options: &mut RunOptions,
    ) {
        let what = format!("'{key}' in [options]");
        match entry {
            toml::Value::String(mode) if modes.contains(&mode.as_str()) => {
                self.run_option(key, mode.into(), &what, span, run_options);
            },
            other => {
                let quoted: Vec<String> = modes.iter().map(|mode| format!("\"{mode}\"")).collect();
                let choice = match quoted.as_slice() {
                    [first, second] => format!("{first} or {second}"),
                    [others @ .., last] => format!("{}, or {last}", others.join(", ")),
                    [] => String::new(),
                };
                let message = format!("{what} is {choice}, not {other}");
                self.diagnostic(Severity::Error, message, span);
            },
        }
    }

    /// Adds the key `key`, `sv-evaluation-limits`, of `[options]` with the value `entry` at
    /// `span` to `run_options` as the run option of the same name, a table of the limits of
    /// [`SV_EVALUATION_LIMIT_NAMES`] whose values are integers from 1 to `u32::MAX`, if the check
    /// accepts it.
    ///
    /// An unknown limit or a value out of range is an error, and is left out of the table.
    fn sv_evaluation_limits_option(
        &mut self,
        key: String,
        entry: toml::Value,
        span: Option<ops::Range<usize>>,
        table: &DeTable<'_>,
        run_options: &mut RunOptions,
    ) {
        let toml::Value::Table(entries) = entry else {
            self.diagnostic(
                Severity::Error,
                format!(
                    "'{SV_EVALUATION_LIMITS}' in [options] is a table of limits, such as \
                     {SV_EVALUATION_LIMITS} = {{ statements = 4000000 }}"
                ),
                span,
            );
            return;
        };
        let path = |name: &str| -> Vec<PathSegment> {
            ["options", SV_EVALUATION_LIMITS, name]
                .iter()
                .map(|segment| PathSegment::Key((*segment).to_owned()))
                .collect()
        };
        let mut limits = serde_json::Map::new();
        for (name, value) in in_file_order(table, entries, path) {
            if !SV_EVALUATION_LIMIT_NAMES.contains(&name.as_str()) {
                let message = format!(
                    "unknown limit '{name}' in [options.{SV_EVALUATION_LIMITS}]; expected one \
                     of: {}",
                    SV_EVALUATION_LIMIT_NAMES.join(", ")
                );
                self.diagnostic(Severity::Error, message, key_span(table, &path(&name)));
                continue;
            }
            match value {
                toml::Value::Integer(limit) if (1..=i64::from(u32::MAX)).contains(&limit) => {
                    limits.insert(name, limit.into());
                },
                other => {
                    let message = format!(
                        "'{SV_EVALUATION_LIMITS}.{name}' in [options] is an integer from 1 to {}, \
                         not {other}",
                        u32::MAX
                    );
                    self.diagnostic(Severity::Error, message, value_span(table, &path(&name)));
                },
            }
        }
        self.run_option(
            key,
            limits.into(),
            "'sv-evaluation-limits' in [options]",
            span,
            run_options,
        );
    }

    /// Adds the run options `opt.<name>` of the modes `modes` of `[options.opt]` to
    /// `run_options`, those that the check accepts.
    fn opt_modes(&mut self, modes: toml::Table, table: &DeTable<'_>, run_options: &mut RunOptions) {
        let path = |keys: &[&str]| -> Vec<PathSegment> {
            ["options", "opt"]
                .iter()
                .chain(keys)
                .map(|key| PathSegment::Key((*key).to_owned()))
                .collect()
        };
        for (name, value) in in_file_order(table, modes, |name| path(&[name])) {
            let span = key_span(table, &path(&[&name]));
            match value {
                toml::Value::String(mode) => {
                    let what = format!("'{name}' in [options.opt]");
                    self.run_option(format!("opt.{name}"), mode.into(), &what, span, run_options);
                },
                nested @ toml::Value::Table(_) => {
                    let mut leaves = Vec::new();
                    nested_leaves(vec![name], &nested, &mut leaves);
                    for (keys, leaf) in leaves {
                        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
                        let leaf_span = key_span(table, &path(&keys));
                        let dotted = keys.join(".");
                        // An empty table has no leaf to quote.
                        let message = match leaf {
                            toml::Value::Table(_) => format!(
                                "a dotted name in [options.opt] is quoted, such as \
                                 \"{dotted}.NAME\" = \"off\""
                            ),
                            _ => format!(
                                "a dotted name in [options.opt] is quoted: \"{dotted}\" = {leaf}"
                            ),
                        };
                        self.diagnostic(Severity::Error, message, leaf_span);
                    }
                },
                other => {
                    let message = format!(
                        "the mode of '{name}' in [options.opt] is a string, such as \"on\" or \
                         \"off\", not {other}"
                    );
                    self.diagnostic(Severity::Error, message, value_span(table, &path(&[&name])));
                },
            }
        }
    }

    /// Reads `[libraries.NAME.options]` of the library `library` from `value`.
    ///
    /// Returns the options without `sv_libraries`, and the names of `sv-libraries` with their
    /// spans, if the table has that key, for [`Parser::sv_libraries`].
    /// The files of `vunit_lib` take the options of VUnit's library, so its table has no valid
    /// keys.
    fn library_options(
        &mut self,
        library: &str,
        value: Spanned<toml::Value>,
        table: &DeTable<'_>,
    ) -> LibraryOptions {
        let mut result = LibraryOptions::default();
        let base = ["libraries", library, "options"];
        let path = |key: &str| key_path(&base, &[key]);
        let span = value.span();
        let toml::Value::Table(keys) = value.into_inner() else {
            self.diagnostic(
                Severity::Error,
                format!("`options` of library '{library}' is a table, such as options = {{}}"),
                Some(span),
            );
            return result;
        };
        let is_vunit_lib = library.eq_ignore_ascii_case(builtins::VUNIT_LIB);
        for (key, entry) in in_file_order(table, keys, path) {
            let key_span = key_span(table, &path(&key));
            if PROJECT_KEYS.contains(&key.as_str()) {
                self.diagnostic(
                    Severity::Error,
                    format!("'{key}' is a project option; set it in [options]"),
                    key_span,
                );
            } else if is_vunit_lib {
                self.diagnostic(
                    Severity::Error,
                    format!(
                        "'{key}' can't be set for library '{library}', whose files take the \
                         options of VUnit's builtin library"
                    ),
                    key_span,
                );
            } else if key == SV_LIBRARIES {
                result.sv_libraries = self.library_list(library, entry, table);
            } else if key == VHDL_STANDARD {
                let what = format!("'{key}' in {}", table_name(&base));
                let value_span = value_span(table, &path(&key));
                result.vhdl_standard = self.vhdl_standard_option(&entry, &what, value_span);
            } else if SHARED_KEYS.contains(&key.as_str()) {
                self.shared_option(&key, entry, &base, table, &mut result.options);
            } else {
                let message = format!(
                    "unknown option '{key}' in [libraries.{library}.options]; expected one of: {}",
                    shared_keys()
                        .chain([SV_LIBRARIES])
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                self.diagnostic(Severity::Error, message, key_span);
            }
        }
        result
    }

    /// Reads the key `key` of [`SHARED_KEYS`], except `vhdl-standard`, which is no field of
    /// [`Options`], with the value `entry` of the options table at
    /// the key path `base` into `options`; an invalid value is an error and isn't applied.
    fn shared_option(
        &mut self,
        key: &str,
        entry: toml::Value,
        base: &[&str],
        table: &DeTable<'_>,
        options: &mut Options,
    ) {
        let what = format!("'{key}' in {}", table_name(base));
        let value_span = value_span(table, &key_path(base, &[key]));
        match key {
            "include-dirs" => {
                let toml::Value::Array(directories) = entry else {
                    let message =
                        format!("{what} is a list of directories, such as [\"inc\"], not {entry}");
                    self.diagnostic(Severity::Error, message, value_span);
                    return;
                };
                let mut include_dirs = Vec::new();
                for (index, directory) in directories.into_iter().enumerate() {
                    let mut path = key_path(base, &[key]);
                    path.push(PathSegment::Index(index));
                    let span = key_span(table, &path);
                    match directory {
                        toml::Value::String(directory) => include_dirs.push(IncludeDir {
                            path: directory.into(),
                            location: span.map(|span| PatternLocation {
                                file: self.path.to_owned(),
                                range: self.lines.range(span),
                            }),
                        }),
                        other => {
                            let message = format!("a directory of {what} is a string, not {other}");
                            self.diagnostic(Severity::Error, message, span);
                        },
                    }
                }
                options.include_dirs = Some(include_dirs);
            },
            "defines" => {
                let toml::Value::Table(defines) = entry else {
                    let message = format!(
                        "{what} is a table of macros, such as {{ WIDTH = \"8\", DEBUG = true }}, \
                         not {entry}"
                    );
                    self.diagnostic(Severity::Error, message, value_span);
                    return;
                };
                self.defines(defines, base, table, options);
            },
            "compilation-unit" => {
                let mode = CompilationUnit::ALL
                    .into_iter()
                    .find(|mode| entry.as_str() == Some(mode.name()));
                if mode.is_none() {
                    let message = format!("{what} is \"file\" or \"library\", not {entry}");
                    self.diagnostic(Severity::Error, message, value_span);
                }
                options.compilation_unit = mode.or(options.compilation_unit);
            },
            "keywords" => {
                if let Some(Ok(version)) = entry.as_str().map(str::parse) {
                    options.keywords = Some(version);
                } else {
                    let message = format!(
                        "{what} is a version of IEEE 1800 22.14, one of: {}; not {entry}",
                        KEYWORD_VERSIONS.join(", ")
                    );
                    self.diagnostic(Severity::Error, message, value_span);
                }
            },
            "default-timescale" => {
                if let Some(Ok(time_scale)) = entry.as_str().map(str::parse::<TimeScale>) {
                    options.default_timescale = Some(time_scale);
                } else {
                    let message = format!(
                        "{what} is a time unit and precision such as \"1ns/1ps\", each 1, 10, or \
                         100 s, ms, us, ns, ps, or fs, the precision not coarser than the unit; \
                         not {entry}"
                    );
                    self.diagnostic(Severity::Error, message, value_span);
                }
            },
            "encoding" => {
                let encoding = Encoding::ALL
                    .into_iter()
                    .find(|encoding| entry.as_str() == Some(encoding.name()));
                if encoding.is_none() {
                    let message = format!("{what} is \"utf-8\" or \"latin-1\", not {entry}");
                    self.diagnostic(Severity::Error, message, value_span);
                }
                options.encoding = encoding.or(options.encoding);
            },
            "psl-comments" => {
                if let toml::Value::Boolean(on) = entry {
                    options.psl_comments = Some(on);
                } else {
                    let message = format!("{what} is true or false, not {entry}");
                    self.diagnostic(Severity::Error, message, value_span);
                }
            },
            VHDL_DEFINES => {
                let toml::Value::Table(defines) = entry else {
                    let message = format!(
                        "{what} is a table of identifiers with strings, such as {{ BOARD = \
                         \"arty\" }}, not {entry}"
                    );
                    self.diagnostic(Severity::Error, message, value_span);
                    return;
                };
                self.vhdl_defines(defines, base, table, options);
            },
            _ => unreachable!("'{key}' isn't a shared option"),
        }
    }

    /// Reads the macros `defines` of the options table at the key path `base` into `options`.
    ///
    /// `false` removes the project's macro of the name from a library, and is an error in
    /// `[options]`; an integer is an error that names the string form.
    fn defines(
        &mut self,
        defines: toml::Table,
        base: &[&str],
        table: &DeTable<'_>,
        options: &mut Options,
    ) {
        let in_project = base == ["options"];
        let what = format!("'defines' in {}", table_name(base));
        let path = |name: &str| key_path(base, &["defines", name]);
        for (written, value) in in_file_order(table, defines, path) {
            let key_span = key_span(table, &path(&written));
            let value_span = value_span(table, &path(&written));
            let (name, formals) = match split_define(&written) {
                Ok(split) => split,
                Err(message) => {
                    self.diagnostic(Severity::Error, format!("{message} in {what}"), key_span);
                    continue;
                },
            };
            if options.defines.contains_key(&name) {
                let message = format!("macro '{name}' is defined twice in {what}");
                self.diagnostic(Severity::Error, message, key_span);
                continue;
            }
            let define = match value {
                toml::Value::String(text) => Define::Defined { formals, text },
                toml::Value::Boolean(true) => Define::Defined {
                    formals,
                    text: String::new(),
                },
                toml::Value::Boolean(false) if !in_project => Define::Removed,
                toml::Value::Boolean(false) => {
                    let message = format!(
                        "macro '{name}' in {what} is false, which only a library's 'defines' \
                         can be, to remove a macro of [options]; leave the macro out instead"
                    );
                    self.diagnostic(Severity::Error, message, value_span);
                    continue;
                },
                toml::Value::Integer(number) => {
                    let message = format!(
                        "the text of macro '{name}' in {what} is a string: \"{written}\" = \
                         \"{number}\""
                    );
                    self.diagnostic(Severity::Error, message, value_span);
                    continue;
                },
                other => {
                    let message = format!(
                        "the text of macro '{name}' in {what} is a string, or true for an empty \
                         one, not {other}"
                    );
                    self.diagnostic(Severity::Error, message, value_span);
                    continue;
                },
            };
            options.defines.insert(name, define);
        }
    }

    /// Reads the conditional analysis identifiers `vhdl-defines` of the options table at the key
    /// path `base` into `options`.
    ///
    /// `false` removes the project's identifier of the name from a library, and is an error in
    /// `[options]`.
    fn vhdl_defines(
        &mut self,
        defines: toml::Table,
        base: &[&str],
        table: &DeTable<'_>,
        options: &mut Options,
    ) {
        let in_project = base == ["options"];
        let what = format!("'{VHDL_DEFINES}' in {}", table_name(base));
        let path = |name: &str| key_path(base, &[VHDL_DEFINES, name]);
        for (name, value) in in_file_order(table, defines, path) {
            let key_span = key_span(table, &path(&name));
            let value_span = value_span(table, &path(&name));
            if let Err(error) = vhdl_conditional::check_define_name(&name) {
                let message = format!("identifier '{name}' in {what}: {error}");
                self.diagnostic(Severity::Error, message, key_span);
                continue;
            }
            if options.vhdl_defines.contains_key(&name.to_lowercase()) {
                let message = format!(
                    "identifier '{name}' is defined twice in {what}, where case doesn't matter"
                );
                self.diagnostic(Severity::Error, message, key_span);
                continue;
            }
            let value = match value {
                toml::Value::String(value) => match vhdl_conditional::check_define(&name, &value) {
                    Ok(()) => Some(value),
                    Err(error) => {
                        let message = format!("identifier '{name}' in {what}: {error}");
                        self.diagnostic(Severity::Error, message, value_span);
                        continue;
                    },
                },
                toml::Value::Boolean(false) if !in_project => None,
                toml::Value::Boolean(false) => {
                    let message = format!(
                        "identifier '{name}' in {what} is false, which only a library's \
                         '{VHDL_DEFINES}' can be, to remove an identifier of [options]; leave it \
                         out instead"
                    );
                    self.diagnostic(Severity::Error, message, value_span);
                    continue;
                },
                other => {
                    let hint = match other {
                        toml::Value::Integer(_) | toml::Value::Boolean(_) => {
                            format!("; write {name} = \"{other}\"")
                        },
                        _ => String::new(),
                    };
                    let message = format!(
                        "the value of identifier '{name}' in {what} is a string, not {other}{hint}"
                    );
                    self.diagnostic(Severity::Error, message, value_span);
                    continue;
                },
            };
            options.vhdl_defines.insert(name.to_lowercase(), value);
        }
    }

    /// Reads the list `sv-libraries` of the library `library` from `entry`: the names with their
    /// spans, or `None` if it isn't a list, or if none of its elements is a string.
    fn library_list(
        &mut self,
        library: &str,
        entry: toml::Value,
        table: &DeTable<'_>,
    ) -> Option<Vec<ListedLibrary>> {
        let path = key_path(&["libraries", library, "options"], &[SV_LIBRARIES]);
        let what = format!("'{SV_LIBRARIES}' in [libraries.{library}.options]");
        let toml::Value::Array(names) = entry else {
            let message = format!("{what} is a list of library names, not {entry}");
            self.diagnostic(Severity::Error, message, value_span(table, &path));
            return None;
        };
        let had_names = !names.is_empty();
        let mut listed = Vec::new();
        for (index, name) in names.into_iter().enumerate() {
            let mut path = path.clone();
            path.push(PathSegment::Index(index));
            let span = key_span(table, &path);
            match name {
                toml::Value::String(name) => listed.push((name, span)),
                other => {
                    let message = format!("a library of {what} is a string, not {other}");
                    self.diagnostic(Severity::Error, message, span);
                },
            }
        }
        if listed.is_empty() && had_names {
            return None;
        }
        Some(listed)
    }

    /// Checks the names of `sv-libraries` of the library `library` against the libraries of the
    /// project, `names`, and returns the valid ones.
    ///
    /// `vunit_lib` is a library of every project, also when the configuration doesn't name it.
    /// A list whose names are all invalid gives `None`, so that the library keeps the libraries
    /// derived from its files rather than searching none.
    fn sv_libraries(
        &mut self,
        library: &str,
        listed: Vec<ListedLibrary>,
        names: &LibraryNames,
    ) -> Option<Vec<String>> {
        let had_names = !listed.is_empty();
        let what = format!("'{SV_LIBRARIES}' in [libraries.{library}.options]");
        let mut valid: Vec<String> = Vec::new();
        // library names compare by their keys
        let key = |name: &str| {
            library_name::parse(name)
                .ok()
                .map(|name| name.key().to_owned())
        };
        for (name, span) in listed {
            let message = if key(&name).is_some() && key(&name) == key(library) {
                format!("library '{library}' itself in {what}, which it searches first anyway")
            } else if !(names.contains(&name) || name.eq_ignore_ascii_case(builtins::VUNIT_LIB)) {
                format!("unknown library '{name}' in {what}")
            } else if valid.iter().any(|known| key(known) == key(&name)) {
                format!("library '{name}' is listed twice in {what}")
            } else {
                valid.push(name);
                continue;
            };
            self.diagnostic(Severity::Error, message, span);
        }
        if valid.is_empty() && had_names {
            None
        } else {
            Some(valid)
        }
    }

    /// Reports the former list `options`, with the table that replaces it; nothing of it is
    /// applied.
    fn legacy_options(&mut self, list: &[toml::Value], table: &DeTable<'_>) {
        let text = |element: &toml::Value| match element {
            toml::Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let relaxed = list
            .iter()
            .any(|element| LEGACY_RELAXED.contains(&text(element).as_str()));
        let mut parts = vec![if relaxed {
            "`options` is a table now: replace this list with options = { relaxed = true }"
                .to_owned()
        } else {
            "`options` is a table now: delete this list".to_owned()
        }];
        let mut seen = Vec::new();
        for element in list {
            let element = text(element);
            if LEGACY_RELAXED.contains(&element.as_str()) || seen.contains(&element) {
                continue;
            }
            parts.push(if element == "-fsynopsys" {
                "'-fsynopsys' isn't needed, since the Synopsys packages are always in IEEE"
                    .to_owned()
            } else {
                format!("'{element}' has no equivalent")
            });
            seen.push(element);
        }
        self.diagnostic(
            Severity::Error,
            parts.join("; "),
            key_span(table, &[PathSegment::Key("options".to_owned())]),
        );
    }

    /// Adds the run option `key` with `value` to `run_options` if the check accepts it, and
    /// reports it as `what` at `span` otherwise; returns whether it was added.
    fn run_option(
        &mut self,
        key: String,
        value: serde_json::Value,
        what: &str,
        span: Option<ops::Range<usize>>,
        run_options: &mut RunOptions,
    ) -> bool {
        let option = RunOptions::from_iter([(key, value)]);
        if let Some(check) = self.check_run_options
            && let Err(error) = check(&option)
        {
            self.diagnostic(Severity::Error, format!("invalid {what}: {error}"), span);
            return false;
        }
        run_options.extend(option);
        true
    }
}

/// Collects the values in `value` at the key path `keys`, with their key paths, by name: the
/// values in its tables, nested or not, where an empty table counts as a value.
fn nested_leaves<'value>(
    keys: Vec<String>,
    value: &'value toml::Value,
    leaves: &mut Vec<(Vec<String>, &'value toml::Value)>,
) {
    match value {
        toml::Value::Table(table) if !table.is_empty() => {
            for (key, nested) in table {
                let mut path = keys.clone();
                path.push(key.clone());
                nested_leaves(path, nested, leaves);
            }
        },
        _ => leaves.push((keys, value)),
    }
}

/// Returns the [`SHARED_KEYS`] for messages, without `vhdl-standard` where it has only one value.
fn shared_keys() -> impl Iterator<Item = &'static str> {
    SHARED_KEYS
        .into_iter()
        .filter(|&key| key != VHDL_STANDARD || simulator::vhdl_2019_available())
}

/// Returns the [`PROJECT_KEYS`] for messages, without `integer-bits` where it has only one value.
fn project_keys() -> impl Iterator<Item = &'static str> {
    PROJECT_KEYS
        .into_iter()
        .filter(|&key| key != INTEGER_BITS || simulator::vhdl_2019_available())
}

/// Returns the message of the unknown key `key` of `[options]`.
fn unknown_project_option(key: &str) -> String {
    let mut message = format!(
        "unknown option '{key}' in [options]; expected one of: {}",
        project_keys()
            .chain(shared_keys())
            .collect::<Vec<_>>()
            .join(", ")
    );
    if ["libraries", "vunit", "toolchain"].contains(&key) {
        message.push_str(
            "; keys after the [options] header belong to it, so put them above the header, or \
             write options = { … }",
        );
    }
    message
}

/// Returns the key path of `keys` in the table at the key path `base`.
fn key_path(base: &[&str], keys: &[&str]) -> Vec<PathSegment> {
    base.iter()
        .chain(keys)
        .map(|key| PathSegment::Key((*key).to_owned()))
        .collect()
}

/// Returns the name of the options table at the key path `base` for messages, such as
/// `[options]`.
fn table_name(base: &[&str]) -> String {
    format!("[{}]", base.join("."))
}

/// Splits the key `written` of `defines` into the macro name and its formal arguments in their
/// parentheses, if it has them, such as `MAX` and `(a,b)` for `MAX(a,b)`.
///
/// # Errors
///
/// Fails with a message if the name isn't a simple identifier of IEEE 1800 5.6, names a
/// directive, or anything but formal arguments in balanced parentheses follows it.
fn split_define(written: &str) -> Result<(String, Option<String>), String> {
    let name_end = written
        .char_indices()
        .find(|&(index, character)| {
            !(character.is_ascii_alphabetic()
                || character == '_'
                || index > 0 && (character.is_ascii_digit() || character == '$'))
        })
        .map_or(written.len(), |(index, _)| index);
    let (name, formals) = written.split_at(name_end);
    let expected = "expected a name such as WIDTH, or MAX(a,b) with formal arguments";
    if name.is_empty() {
        return Err(format!("'{written}' is no macro name; {expected}"));
    }
    if SV_DIRECTIVES.contains(&name) {
        return Err(format!(
            "macro '{name}' is named like a directive, which a macro may not be"
        ));
    }
    if formals.is_empty() {
        return Ok((name.to_owned(), None));
    }
    // The formal arguments may have defaults in parentheses, such as `MAX(a=f(1),b)`.
    let mut depth = 0_usize;
    let mut close = None;
    for (index, character) in formals.char_indices() {
        match character {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            _ => {},
        }
        if depth == 0 {
            close = Some(index);
            break;
        }
    }
    match close {
        Some(close) if formals.starts_with('(') && close + 1 == formals.len() => {
            Ok((name.to_owned(), Some(formals.to_owned())))
        },
        _ => Err(format!("'{written}' is no macro name; {expected}")),
    }
}

fn path_segments(path: &serde_ignored::Path<'_>) -> Vec<PathSegment> {
    let mut segments = Vec::new();
    let mut current = path;
    loop {
        current = match current {
            serde_ignored::Path::Root => break,
            serde_ignored::Path::Seq { parent, index } => {
                segments.push(PathSegment::Index(*index));
                parent
            },
            serde_ignored::Path::Map { parent, key } => {
                segments.push(PathSegment::Key(key.clone()));
                parent
            },
            serde_ignored::Path::Some { parent }
            | serde_ignored::Path::NewtypeStruct { parent }
            | serde_ignored::Path::NewtypeVariant { parent } => parent,
        };
    }
    segments.reverse();
    segments
}

/// Returns the entries of `keys`, a table at the key paths `path(key)` of `table`, in file order.
///
/// A table iterates its entries by name.
fn in_file_order(
    table: &DeTable<'_>,
    keys: toml::Table,
    path: impl Fn(&str) -> Vec<PathSegment>,
) -> Vec<(String, toml::Value)> {
    let mut entries: Vec<_> = keys
        .into_iter()
        .map(|(key, value)| (key_span(table, &path(&key)), key, value))
        .collect();
    entries.sort_by_key(|(span, _, _)| span.as_ref().map(|span| span.start));
    entries
        .into_iter()
        .map(|(_, key, value)| (key, value))
        .collect()
}

/// Finds the span of the last key in `path`, or of the array element if it ends with an index.
fn key_span(table: &DeTable<'_>, path: &[PathSegment]) -> Option<ops::Range<usize>> {
    spans(table, path).map(|(key, _)| key)
}

/// Finds the span of the value at `path`.
fn value_span(table: &DeTable<'_>, path: &[PathSegment]) -> Option<ops::Range<usize>> {
    spans(table, path).map(|(_, value)| value)
}

/// Finds the spans of the last key in `path` and of its value, or of the array element twice if
/// it ends with an index.
fn spans(
    table: &DeTable<'_>,
    path: &[PathSegment],
) -> Option<(ops::Range<usize>, ops::Range<usize>)> {
    let mut value: Option<&DeValue<'_>> = None;
    let mut current_table = Some(table);
    let mut spans = None;
    for segment in path {
        match segment {
            PathSegment::Key(key) => {
                let (found_key, found_value) = current_table?
                    .iter()
                    .find(|(candidate, _)| candidate.get_ref().as_ref() == key.as_str())?;
                spans = Some((found_key.span(), found_value.span()));
                value = Some(found_value.get_ref());
            },
            PathSegment::Index(index) => {
                let element = value?.as_array()?.get(*index)?;
                spans = Some((element.span(), element.span()));
                value = Some(element.get_ref());
            },
        }
        current_table = value.and_then(DeValue::as_table);
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::Position;
    use crate::diagnostics::Range;
    use crate::test_support::TempRoot;

    const PATH: &str = "/proj/risim-config.toml";

    /// The part of a list of keys that names `vhdl-standard`: nothing in builds without VHDL-2019.
    #[cfg(debug_assertions)]
    macro_rules! vhdl_standard_key {
        () => {
            "vhdl-standard, "
        };
    }
    #[cfg(not(debug_assertions))]
    macro_rules! vhdl_standard_key {
        () => {
            ""
        };
    }

    /// The part of a list of keys that names `integer-bits`: nothing in builds without VHDL-2019.
    #[cfg(debug_assertions)]
    macro_rules! integer_bits_key {
        () => {
            "integer-bits, "
        };
    }
    #[cfg(not(debug_assertions))]
    macro_rules! integer_bits_key {
        () => {
            ""
        };
    }

    fn parse_str(content: &str) -> Config {
        parse(Utf8Path::new(PATH), content, None)
    }

    fn library_names(spec: &ProjectSpec) -> Vec<&str> {
        spec.libraries.iter().map(LibrarySpec::name).collect()
    }

    #[test]
    fn parses_libraries_in_file_order() {
        let config = parse_str(
            r#"
[vunit]
features = ["random"]

[libraries.zeta]
files = ["src/**/*.vhd"]

[libraries.alpha]
files = ["sim/model/*.vhd", "tb/*.vhd"]
"#,
        );
        assert_eq!(config.diagnostics, []);
        let spec = config.spec.unwrap();
        assert_eq!(library_names(&spec), ["zeta", "alpha"]);
        let LibrarySpec::Sources { files, .. } = &spec.libraries[1] else {
            panic!("expected a source library");
        };
        let patterns: Vec<_> = files.iter().map(|file| file.pattern.as_str()).collect();
        assert_eq!(patterns, ["sim/model/*.vhd", "tb/*.vhd"]);
        assert_eq!(
            files[0].location,
            Some(PatternLocation {
                file: PATH.into(),
                range: Range {
                    start: Position::new(9, 10),
                    end: Position::new(9, 26),
                },
            })
        );
        assert_eq!(spec.options, Options::default());
        assert_eq!(spec.sim_options.run_options, Some(RunOptions::new()));
        assert_eq!(
            spec.features.iter().copied().collect::<Vec<_>>(),
            [Feature::Random]
        );
    }

    /// The former list `options` is one error that gives the table, and nothing of it is
    /// applied.
    #[test]
    fn list_options_name_the_table() {
        let config = parse_str(
            "options = [\"-frelaxed\", \"-fsynopsys\", \"-Wno-hide\"]\n[libraries.lib]\nfiles = \
             []\n",
        );
        let spec = config.spec.clone().unwrap();
        assert_eq!(library_names(&spec), ["lib"]);
        assert_eq!(spec.options, Options::default());
        assert_eq!(spec.sim_options.run_options, Some(RunOptions::new()));
        assert_eq!(
            messages(&config),
            [(
                Severity::Error,
                "`options` is a table now: replace this list with options = { relaxed = true }; \
                 '-fsynopsys' isn't needed, since the Synopsys packages are always in IEEE; \
                 '-Wno-hide' has no equivalent",
                Some(Position::new(1, 1)),
            )]
        );

        let empty = parse_str("options = []\n");
        assert_eq!(
            messages(&empty),
            [(
                Severity::Error,
                "`options` is a table now: delete this list",
                Some(Position::new(1, 1)),
            )]
        );
    }

    #[test]
    fn options_table_sets_options_and_run_options() {
        let expected = RunOptions::from_iter([
            ("relaxed".to_owned(), true.into()),
            ("opt-level".to_owned(), "full".into()),
            ("snapshots".to_owned(), "on".into()),
            ("snapshot-interval".to_owned(), 0.5.into()),
            ("snapshot-keep".to_owned(), 4.into()),
            ("snapshot-memory".to_owned(), 64.into()),
            ("unbuffered-reads".to_owned(), true.into()),
            ("opt.wake-guards".to_owned(), "off".into()),
            ("opt.mir.cse".to_owned(), "off".into()),
        ]);
        let config = parse_str(
            r#"
[options]
relaxed = true
opt-level = "full"
snapshots = "on"
snapshot-interval = 0.5
snapshot-keep = 4
snapshot-memory = 64
unbuffered-reads = true

[options.opt]
wake-guards = "off"
"mir.cse" = "off"
"#,
        );
        assert_eq!(messages(&config), []);
        let spec = config.spec.unwrap();
        assert!(spec.options.relaxed);
        assert_eq!(spec.sim_options.run_options, Some(expected));

        // The inline form stays correct before dotted top-level keys.
        let inline = parse_str(
            r#"
options = { relaxed = true, opt = { wake-guards = "off" } }
libraries.lib.files = ["*.vhd"]
"#,
        );
        assert_eq!(messages(&inline), []);
        let inline_spec = inline.spec.unwrap();
        assert!(inline_spec.options.relaxed);
        assert_eq!(library_names(&inline_spec), ["lib"]);
        assert_eq!(
            inline_spec.sim_options.run_options,
            Some(RunOptions::from_iter([
                ("relaxed".to_owned(), true.into()),
                ("opt.wake-guards".to_owned(), "off".into()),
            ]))
        );
    }

    #[test]
    fn relaxed_and_unbuffered_reads_false_are_like_no_key() {
        let config = parse_str("options = { relaxed = false, unbuffered-reads = false }\n");
        assert_eq!(messages(&config), []);
        assert_eq!(config.spec, parse_str("").spec);
    }

    /// Each wrong key or value of `[options]` is an error at the key or value; the valid keys and
    /// the libraries still load.
    #[test]
    fn options_errors_have_ranges() {
        let config = parse_str(
            r#"[options]
colour = 1
top = "tb"
relaxed = "yes"
opt-level = true
unbuffered-reads = "yes"
[options.opt]
wake-guards = 1
"mir.cse" = "off"
[libraries.lib]
files = []
"#,
        );
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    concat!(
                        "unknown option 'colour' in [options]; expected one of: relaxed, \
                     max-nesting-depth, ",
                        integer_bits_key!(),
                        "opt-level, opt, snapshots, snapshot-interval, \
                     snapshot-keep, snapshot-memory, unbuffered-reads, skipped-constructs, \
                     program-finish, sv-assertions, sv-evaluation-limits, vunits, no-vunits, \
                     timeout, max-time, \
                     max-deltas, max-stack-size, max-call-depth, max-solver-steps, wave, \
                     wave-signals, wave-depth, ieee-asserts, include-dirs, defines, \
                     compilation-unit, keywords, default-timescale, encoding, psl-comments, ",
                        vhdl_standard_key!(),
                        "vhdl-defines"
                    ),
                    Some(Position::new(2, 1))
                ),
                (
                    Severity::Error,
                    concat!(
                        "unknown option 'top' in [options]; expected one of: relaxed, \
                     max-nesting-depth, ",
                        integer_bits_key!(),
                        "opt-level, opt, snapshots, snapshot-interval, \
                     snapshot-keep, snapshot-memory, unbuffered-reads, skipped-constructs, \
                     program-finish, sv-assertions, sv-evaluation-limits, vunits, no-vunits, \
                     timeout, max-time, \
                     max-deltas, max-stack-size, max-call-depth, max-solver-steps, wave, \
                     wave-signals, wave-depth, ieee-asserts, include-dirs, defines, \
                     compilation-unit, keywords, default-timescale, encoding, psl-comments, ",
                        vhdl_standard_key!(),
                        "vhdl-defines"
                    ),
                    Some(Position::new(3, 1))
                ),
                (
                    Severity::Error,
                    "'relaxed' in [options] is true or false, not \"yes\"",
                    Some(Position::new(4, 11))
                ),
                (
                    Severity::Error,
                    "'opt-level' in [options] is a preset, such as \"full\" or 2, not true",
                    Some(Position::new(5, 13))
                ),
                (
                    Severity::Error,
                    "'unbuffered-reads' in [options] is true or false, not \"yes\"",
                    Some(Position::new(6, 20))
                ),
                (
                    Severity::Error,
                    "the mode of 'wake-guards' in [options.opt] is a string, such as \"on\" or \
                     \"off\", not 1",
                    Some(Position::new(8, 15))
                ),
            ]
        );
        let spec = config.spec.unwrap();
        assert_eq!(library_names(&spec), ["lib"]);
        assert_eq!(
            spec.sim_options.run_options,
            Some(RunOptions::from_iter([(
                "opt.mir.cse".to_owned(),
                "off".into()
            )]))
        );
    }

    /// The errors of `[options]` in the inline and dotted forms, and of a scalar `options`, are at
    /// their keys or values, and a key after the `[options]` header names the pitfall.
    #[test]
    fn options_errors_in_other_forms() {
        let inline = parse_str("options = { relaxed = true, opt = \"off\" }\noptions2 = 1\n");
        assert_eq!(
            messages(&inline),
            [
                (
                    Severity::Warning,
                    "unknown key 'options2' is ignored",
                    Some(Position::new(2, 1))
                ),
                (
                    Severity::Error,
                    "'opt' in [options] is a table of modes, such as [options.opt] or opt = { \
                     wake-guards = \"off\" }",
                    Some(Position::new(1, 35))
                ),
            ]
        );
        assert!(inline.spec.unwrap().options.relaxed);

        let dotted = parse_str("options.relaxed = 2\noptions.opt.mir.cse = \"off\"\n");
        assert_eq!(
            messages(&dotted),
            [
                (
                    Severity::Error,
                    "'relaxed' in [options] is true or false, not 2",
                    Some(Position::new(1, 19))
                ),
                (
                    Severity::Error,
                    "a dotted name in [options.opt] is quoted: \"mir.cse\" = \"off\"",
                    Some(Position::new(2, 17))
                ),
            ]
        );

        let scalar = parse_str("options = 1\n[libraries.lib]\nfiles = []\n");
        assert_eq!(
            messages(&scalar),
            [(
                Severity::Error,
                "`options` is a table, such as options = { relaxed = true }",
                Some(Position::new(1, 11))
            )]
        );
        assert_eq!(library_names(&scalar.spec.unwrap()), ["lib"]);

        // Keys after the header belong to the table.
        let after_header = parse_str("[options]\nrelaxed = true\nlibraries.lib.files = []\n");
        assert_eq!(
            messages(&after_header),
            [(
                Severity::Error,
                concat!(
                    "unknown option 'libraries' in [options]; expected one of: relaxed, \
                 max-nesting-depth, ",
                    integer_bits_key!(),
                    "opt-level, opt, snapshots, snapshot-interval, snapshot-keep, \
                 snapshot-memory, unbuffered-reads, skipped-constructs, program-finish, \
                 sv-assertions, sv-evaluation-limits, vunits, no-vunits, \
                 timeout, max-time, max-deltas, \
                 max-stack-size, max-call-depth, max-solver-steps, wave, wave-signals, wave-depth, \
                 ieee-asserts, include-dirs, defines, compilation-unit, keywords, \
                 default-timescale, encoding, psl-comments, ",
                    vhdl_standard_key!(),
                    "vhdl-defines; keys after the [options] header belong to it, so put them \
                     above the header, or write options = { … }"
                ),
                Some(Position::new(3, 1))
            )]
        );
    }

    #[test]
    fn run_table_is_an_error() {
        let config = parse_str(
            "[run]\nopt-level = \"off\"\nsnapshots = \"on\"\n[run.opt]\nwake-guards = \"off\"\n",
        );
        assert_eq!(
            messages(&config),
            [(
                Severity::Error,
                "[run] is part of [options] now: write opt-level and the snapshot keys there, and \
                 [options.opt] for [run.opt]",
                Some(Position::new(1, 2))
            )]
        );
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::new())
        );
        let opt_only = parse_str("[run.opt]\nwake-guards = \"off\"\n");
        assert_eq!(opt_only.diagnostics.len(), 1);
        assert_eq!(
            opt_only.spec.unwrap().sim_options.run_options,
            Some(RunOptions::new())
        );
    }

    /// The project options are errors in `[libraries.NAME.options]`, and so are unknown keys and an
    /// `options` that isn't a table; the library loads with the default options.
    #[test]
    fn library_options() {
        let config = parse_str(
            r#"
[libraries.lib]
files = []
[libraries.lib.options]
relaxed = true
opt-level = "full"
snapshot-interval = 0.5
include = "inc"
[libraries.other]
files = []
options = 1
"#,
        );
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    "'relaxed' is a project option; set it in [options]",
                    Some(Position::new(5, 1))
                ),
                (
                    Severity::Error,
                    "'opt-level' is a project option; set it in [options]",
                    Some(Position::new(6, 1))
                ),
                (
                    Severity::Error,
                    "'snapshot-interval' is a project option; set it in [options]",
                    Some(Position::new(7, 1))
                ),
                (
                    Severity::Error,
                    concat!(
                        "unknown option 'include' in [libraries.lib.options]; expected one of: \
                         include-dirs, defines, compilation-unit, keywords, default-timescale, \
                         encoding, psl-comments, ",
                        vhdl_standard_key!(),
                        "vhdl-defines, sv-libraries"
                    ),
                    Some(Position::new(8, 1))
                ),
                (
                    Severity::Error,
                    "`options` of library 'other' is a table, such as options = {}",
                    Some(Position::new(11, 11))
                ),
            ]
        );
        let spec = config.spec.unwrap();
        assert_eq!(library_names(&spec), ["lib", "other"]);
        for library in &spec.libraries {
            let LibrarySpec::Sources { options, .. } = library else {
                panic!("expected a source library");
            };
            assert_eq!(*options, Options::default());
        }
        assert!(!spec.options.relaxed);
        assert_eq!(spec.sim_options.run_options, Some(RunOptions::new()));
    }

    /// The own options of the library `name` of `spec`.
    fn own_options<'spec>(spec: &'spec ProjectSpec, name: &str) -> &'spec Options {
        let Some(LibrarySpec::Sources { options, .. }) =
            spec.libraries.iter().find(|library| library.name() == name)
        else {
            panic!("no source library '{name}'");
        };
        options
    }

    #[test]
    fn sv_keys_are_valid_in_both_tables() {
        let config = parse_str(
            r#"
[options]
include-dirs = ["inc", "/abs/inc"]
defines = { WIDTH = "8", DEBUG = true, EMPTY = "", "MAX(a,b)" = "((a)>(b)?(a):(b))" }
compilation-unit = "library"
keywords = "1800-2017"
default-timescale = "1 ns / 1 ps"
encoding = "latin-1"

[libraries.a]
files = []

[libraries.b]
files = []
[libraries.b.options]
include-dirs = []
defines = { WIDTH = "16", DEBUG = false, "MIN(a, b=0)" = true }
compilation-unit = "file"
keywords = "1364-2005"
default-timescale = "10ns/10ns"
encoding = "utf-8"
sv-libraries = ["A", "vunit_lib"]
"#,
        );
        assert_eq!(config.diagnostics, []);
        let spec = config.spec.unwrap();
        let location = |line, start, end| {
            Some(PatternLocation {
                file: PATH.into(),
                range: Range {
                    start: Position::new(line, start),
                    end: Position::new(line, end),
                },
            })
        };
        assert_eq!(
            spec.options,
            Options {
                relaxed: false,
                max_nesting_depth: None,
                psl_comments: None,
                vhdl_defines: BTreeMap::new(),
                include_dirs: Some(vec![
                    IncludeDir {
                        path: "inc".into(),
                        location: location(3, 17, 21),
                    },
                    IncludeDir {
                        path: "/abs/inc".into(),
                        location: location(3, 24, 33),
                    },
                ]),
                defines: BTreeMap::from([
                    ("WIDTH".to_owned(), Define::text("8")),
                    ("DEBUG".to_owned(), Define::text("")),
                    ("EMPTY".to_owned(), Define::text("")),
                    (
                        "MAX".to_owned(),
                        Define::Defined {
                            formals: Some("(a,b)".to_owned()),
                            text: "((a)>(b)?(a):(b))".to_owned(),
                        }
                    ),
                ]),
                compilation_unit: Some(CompilationUnit::Library),
                keywords: Some("1800-2017".parse().unwrap()),
                default_timescale: Some("1ns/1ps".parse().unwrap()),
                encoding: Some(Encoding::Latin1),
                sv_libraries: None,
            }
        );
        assert_eq!(*own_options(&spec, "a"), Options::default());
        assert_eq!(
            *own_options(&spec, "b"),
            Options {
                relaxed: false,
                max_nesting_depth: None,
                psl_comments: None,
                vhdl_defines: BTreeMap::new(),
                include_dirs: Some(Vec::new()),
                defines: BTreeMap::from([
                    ("WIDTH".to_owned(), Define::text("16")),
                    ("DEBUG".to_owned(), Define::Removed),
                    (
                        "MIN".to_owned(),
                        Define::Defined {
                            formals: Some("(a, b=0)".to_owned()),
                            text: String::new(),
                        }
                    ),
                ]),
                compilation_unit: Some(CompilationUnit::File),
                keywords: Some("1364-2005".parse().unwrap()),
                default_timescale: Some("10ns/10ns".parse().unwrap()),
                encoding: Some(Encoding::Utf8),
                sv_libraries: Some(vec!["A".to_owned(), "vunit_lib".to_owned()]),
            }
        );
        // `vunit_lib` is known, also when the configuration doesn't name it.
        assert!(!library_names(&spec).contains(&"vunit_lib"));
    }

    /// `vhdl-defines` is valid in both tables, ignores the case of names, and `false` removes a
    /// name from a library.
    #[test]
    fn vhdl_defines_are_valid_in_both_tables() {
        let config = parse_str(
            r#"
[options]
vhdl-defines = { Board = "arty", DEBUG = "", "\u00c4" = "x" }
[libraries.a]
files = []
[libraries.b]
files = []
options = { vhdl-defines = { BOARD = "a=\"b\"", debug = false } }
[libraries.vunit_lib]
files = []
options.vhdl-defines.X = "1"
"#,
        );
        assert_eq!(
            messages(&config),
            [(
                Severity::Error,
                "'vhdl-defines' can't be set for library 'vunit_lib', whose files take the options \
                 of VUnit's builtin library",
                Some(Position::new(11, 9))
            )]
        );
        let spec = config.spec.unwrap();
        let defines = |options: &Options| -> Vec<(String, Option<String>)> {
            options.vhdl_defines.clone().into_iter().collect()
        };
        let define = |name: &str, value: Option<&str>| (name.to_owned(), value.map(str::to_owned));
        assert_eq!(
            defines(&spec.options),
            [
                define("board", Some("arty")),
                define("debug", Some("")),
                define("\u{e4}", Some("x")),
            ]
        );
        assert_eq!(defines(own_options(&spec, "a")), []);
        assert_eq!(
            defines(own_options(&spec, "b")),
            [define("board", Some("a=\"b\"")), define("debug", None)]
        );
    }

    #[test]
    fn invalid_vhdl_defines() {
        let config = parse_str(
            r#"
[options.vhdl-defines]
1a = "x"
entity = "x"
tool_name = "x"
WIDTH = 8
GONE = false
EURO = "\u20ac"
A = "1"
a = "2"
[libraries.lib]
files = []
options = { vhdl-defines = "A=1" }
"#,
        );
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    "'vhdl-defines' in [libraries.lib.options] is a table of identifiers with \
                     strings, such as { BOARD = \"arty\" }, not \"A=1\"",
                    Some(Position::new(13, 28))
                ),
                (
                    Severity::Error,
                    "identifier '1a' in 'vhdl-defines' in [options]: the name must be a VHDL \
                     identifier and no reserved word",
                    Some(Position::new(3, 1))
                ),
                (
                    Severity::Error,
                    "identifier 'entity' in 'vhdl-defines' in [options]: the name must be a VHDL \
                     identifier and no reserved word",
                    Some(Position::new(4, 1))
                ),
                (
                    Severity::Error,
                    "identifier 'tool_name' in 'vhdl-defines' in [options]: a standard identifier \
                     can't be redefined",
                    Some(Position::new(5, 1))
                ),
                (
                    Severity::Error,
                    "the value of identifier 'WIDTH' in 'vhdl-defines' in [options] is a string, \
                     not 8; write WIDTH = \"8\"",
                    Some(Position::new(6, 9))
                ),
                (
                    Severity::Error,
                    "identifier 'GONE' in 'vhdl-defines' in [options] is false, which only a \
                     library's 'vhdl-defines' can be, to remove an identifier of [options]; leave \
                     it out instead",
                    Some(Position::new(7, 8))
                ),
                (
                    Severity::Error,
                    "identifier 'EURO' in 'vhdl-defines' in [options]: the value may only have \
                     Latin-1 characters",
                    Some(Position::new(8, 8))
                ),
                (
                    Severity::Error,
                    "identifier 'a' is defined twice in 'vhdl-defines' in [options], where case \
                     doesn't matter",
                    Some(Position::new(10, 1))
                ),
            ]
        );
    }

    /// The standard at each level: the project, a library, and a pattern in both table forms.
    #[test]
    fn vhdl_standard_at_each_level() {
        let new_name = if cfg!(debug_assertions) {
            "2019"
        } else {
            "2008"
        };
        let content = r#"
[options]
vhdl-standard = "NEW"
[libraries.a]
files = ["a.vhd", { path = "b.vhd", vhdl-standard = "2008" }, { path = "c.vhd" }]
[libraries.b]
options = { vhdl-standard = "2008" }
[[libraries.b.files]]
path = "d.vhd"
vhdl-standard = "NEW"
"#
        .replace("NEW", new_name);
        let config = parse_str(&content);
        assert_eq!(messages(&config), []);
        let spec = config.spec.unwrap();
        let new = if cfg!(debug_assertions) {
            VhdlStandard::Vhdl2019
        } else {
            VhdlStandard::Vhdl2008
        };
        let old = VhdlStandard::Vhdl2008;
        assert_eq!(spec.vhdl_standard, new);
        let libraries: Vec<_> = spec
            .libraries
            .iter()
            .map(|library| match library {
                LibrarySpec::Sources {
                    files,
                    vhdl_standard,
                    ..
                } => {
                    let files: Vec<_> = files
                        .iter()
                        .map(|file| {
                            let start = file.location.as_ref().unwrap().range.start;
                            (file.pattern.as_str(), file.vhdl_standard, start)
                        })
                        .collect();
                    (*vhdl_standard, files)
                },
                LibrarySpec::External { .. } => unreachable!(),
            })
            .collect();
        assert_eq!(
            libraries,
            [
                (
                    None,
                    vec![
                        ("a.vhd", None, Position::new(5, 10)),
                        ("b.vhd", Some(old), Position::new(5, 28)),
                        ("c.vhd", None, Position::new(5, 72)),
                    ]
                ),
                (Some(old), vec![("d.vhd", Some(new), Position::new(9, 8))]),
            ]
        );
    }

    /// `integer-bits` takes 32 and 64, and is a project option.
    #[test]
    fn integer_bits() {
        let width = |options: &str| {
            let config = parse_str(options);
            let messages: Vec<String> = messages(&config)
                .iter()
                .map(|&(_, message, _)| message.to_owned())
                .collect();
            let spec = config.spec.unwrap();
            (spec.integer_width, spec.integer_width(), messages)
        };
        let (narrow, wide) = (IntegerWidth::Bits32, IntegerWidth::Bits64);
        assert_eq!(width(""), (None, narrow, Vec::new()));
        #[cfg(debug_assertions)]
        assert_eq!(
            width("options = { vhdl-standard = \"2019\" }"),
            (None, wide, Vec::new())
        );
        assert_eq!(
            width("options = { vhdl-standard = \"2008\", integer-bits = 32 }"),
            (Some(narrow), narrow, Vec::new())
        );
        #[cfg(debug_assertions)]
        assert_eq!(
            width("options = { vhdl-standard = \"2008\", integer-bits = 64 }"),
            (Some(wide), wide, Vec::new())
        );
        #[cfg(not(debug_assertions))]
        assert_eq!(
            width("options = { integer-bits = 64 }"),
            (
                None,
                narrow,
                vec![
                    "'integer-bits' in [options]: risim supports only a 32-bit INTEGER, not one \
                     of 64 bits"
                        .to_owned()
                ]
            )
        );
        let expected = if cfg!(debug_assertions) {
            "32 or 64"
        } else {
            "32"
        };
        for invalid in ["16", "\"64\"", "true"] {
            assert_eq!(
                width(&format!("options = {{ integer-bits = {invalid} }}")),
                (
                    None,
                    narrow,
                    vec![format!(
                        "'integer-bits' in [options] is {expected}, not {invalid}"
                    )]
                )
            );
        }
        assert_eq!(
            width("[libraries.lib]\nfiles = []\noptions = { integer-bits = 32 }").2,
            ["'integer-bits' is a project option; set it in [options]"]
        );
    }

    #[test]
    fn invalid_vhdl_standards_and_files() {
        let config = parse_str(
            r#"
[options]
vhdl-standard = "93"
[libraries.lib]
files = [
  { path = "a.vhd", vhdl-standard = 2008, colour = 1 },
  { vhdl-standard = "2008" },
  { path = 1 },
  5,
  "b.vhd",
]
options = { vhdl-standard = "2008a" }
"#,
        );
        let (expected, table_form) = if cfg!(debug_assertions) {
            ("\"2008\" or \"2019\"", ", or a table with a 'path'")
        } else {
            ("\"2008\"", "")
        };
        let element = "an element of 'files' in [libraries.lib]";
        let actual = messages(&config);
        let texts: Vec<_> = actual
            .iter()
            .map(|&(severity, message, start)| (severity, message.to_owned(), start.unwrap().line))
            .collect();
        assert_eq!(
            texts,
            [
                (
                    Severity::Error,
                    format!("'vhdl-standard' of {element} is {expected}, not 2008"),
                    6
                ),
                (
                    Severity::Warning,
                    "unknown key 'libraries.lib.files.0.colour' is ignored".to_owned(),
                    6
                ),
                (
                    Severity::Error,
                    format!("{element} has no 'path'; write {{ path = \"src/*.vhd\", … }}"),
                    7
                ),
                (
                    Severity::Error,
                    format!("'path' of {element} is a string, not 1"),
                    8
                ),
                (
                    Severity::Error,
                    format!("{element} is a pattern, such as \"src/*.vhd\"{table_form}, not 5"),
                    9
                ),
                (
                    Severity::Error,
                    format!(
                        "'vhdl-standard' in [libraries.lib.options] is {expected}, not \"2008a\""
                    ),
                    12
                ),
                (
                    Severity::Error,
                    format!("'vhdl-standard' in [options] is {expected}, not \"93\""),
                    3
                ),
            ]
        );
        // the valid patterns stay
        let spec = config.spec.unwrap();
        let LibrarySpec::Sources { files, .. } = &spec.libraries[0] else {
            unreachable!();
        };
        let patterns: Vec<&str> = files.iter().map(|file| file.pattern.as_str()).collect();
        assert_eq!(patterns, ["a.vhd", "b.vhd"]);
    }

    #[test]
    fn default_timescale_of_a_library_replaces_the_projects() {
        let config = parse_str(
            r#"
[options]
default-timescale = "1 ns / 1 ps"

[libraries.a]
files = []

[libraries.b]
files = []
options = { default-timescale = "10ns/10ns" }
"#,
        );
        assert_eq!(config.diagnostics, []);
        let spec = config.spec.unwrap();
        let time_scale = |library| {
            spec.options
                .for_library(own_options(&spec, library))
                .default_timescale
                .map(|time_scale| time_scale.to_string())
        };
        assert_eq!(time_scale("a").as_deref(), Some("1ns/1ps"));
        assert_eq!(time_scale("b").as_deref(), Some("10ns/10ns"));
        assert_eq!(spec.options.analyze_args(), ["--default-timescale=1ns/1ps"]);
    }

    fn keywords_message(table: &str, value: &str) -> String {
        format!(
            "'keywords' in {table} is a version of IEEE 1800 22.14, one of: {}; not {value}",
            KEYWORD_VERSIONS.join(", ")
        )
    }

    fn default_timescale_message(table: &str, value: &str) -> String {
        format!(
            "'default-timescale' in {table} is a time unit and precision such as \"1ns/1ps\", \
             each 1, 10, or 100 s, ms, us, ns, ps, or fs, the precision not coarser than the \
             unit; not {value}"
        )
    }

    #[test]
    fn sv_keys_errors_in_the_project() {
        let config = parse_str(
            r#"
[options]
include-dirs = "inc"
defines = ["WIDTH=8"]
compilation-unit = "unit"
keywords = "1800-2020"
default-timescale = "2ns/1ns"
encoding = "latin1"
"#,
        );
        let keywords = keywords_message("[options]", "\"1800-2020\"");
        let time_scale = default_timescale_message("[options]", "\"2ns/1ns\"");
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    "'include-dirs' in [options] is a list of directories, such as [\"inc\"], not \
                     \"inc\"",
                    Some(Position::new(3, 16))
                ),
                (
                    Severity::Error,
                    "'defines' in [options] is a table of macros, such as { WIDTH = \"8\", DEBUG \
                     = true }, not [\"WIDTH=8\"]",
                    Some(Position::new(4, 11))
                ),
                (
                    Severity::Error,
                    "'compilation-unit' in [options] is \"file\" or \"library\", not \"unit\"",
                    Some(Position::new(5, 20))
                ),
                (
                    Severity::Error,
                    keywords.as_str(),
                    Some(Position::new(6, 12))
                ),
                (
                    Severity::Error,
                    time_scale.as_str(),
                    Some(Position::new(7, 21))
                ),
                (
                    Severity::Error,
                    "'encoding' in [options] is \"utf-8\" or \"latin-1\", not \"latin1\"",
                    Some(Position::new(8, 12))
                ),
            ]
        );
        assert_eq!(config.spec.unwrap().options, Options::default());
    }

    #[test]
    fn sv_keys_errors_in_a_library() {
        let config = parse_str(
            r#"
[libraries.lib]
files = []
[libraries.lib.options]
include-dirs = ["inc", 1]
defines = 1
compilation-unit = 1
keywords = 2017
default-timescale = 5
encoding = true
sv-libraries = "other"
"#,
        );
        let keywords = keywords_message("[libraries.lib.options]", "2017");
        let time_scale = default_timescale_message("[libraries.lib.options]", "5");
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    "a directory of 'include-dirs' in [libraries.lib.options] is a string, not 1",
                    Some(Position::new(5, 24))
                ),
                (
                    Severity::Error,
                    "'defines' in [libraries.lib.options] is a table of macros, such as { WIDTH = \
                     \"8\", DEBUG = true }, not 1",
                    Some(Position::new(6, 11))
                ),
                (
                    Severity::Error,
                    "'compilation-unit' in [libraries.lib.options] is \"file\" or \"library\", \
                     not 1",
                    Some(Position::new(7, 20))
                ),
                (
                    Severity::Error,
                    keywords.as_str(),
                    Some(Position::new(8, 12))
                ),
                (
                    Severity::Error,
                    time_scale.as_str(),
                    Some(Position::new(9, 21))
                ),
                (
                    Severity::Error,
                    "'encoding' in [libraries.lib.options] is \"utf-8\" or \"latin-1\", not true",
                    Some(Position::new(10, 12))
                ),
                (
                    Severity::Error,
                    "'sv-libraries' in [libraries.lib.options] is a list of library names, not \
                     \"other\"",
                    Some(Position::new(11, 16))
                ),
            ]
        );
        // Nothing invalid is applied; the valid directory is.
        let mut options = own_options(&config.spec.unwrap(), "lib").clone();
        let directories = options.include_dirs.take().unwrap();
        assert_eq!(directories.len(), 1);
        assert_eq!(directories[0].path, "inc");
        assert_eq!(options, Options::default());
    }

    #[test]
    fn defines_errors() {
        let config = parse_str(
            r#"
[options]
defines = { WIDTH = 8, DEBUG = false, "1X" = "1", "MAX(a" = "", "F(a)b" = "", ifdef = "", A = 1.5 }

[libraries.lib]
files = []
[libraries.lib.options]
defines = { "MAX(a,b)" = "a", MAX = "b", DEBUG = false, DEPTH = 4 }
"#,
        );
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    "macro 'MAX' is defined twice in 'defines' in [libraries.lib.options]",
                    Some(Position::new(8, 31))
                ),
                (
                    Severity::Error,
                    "the text of macro 'DEPTH' in 'defines' in [libraries.lib.options] is a \
                     string: \"DEPTH\" = \"4\"",
                    Some(Position::new(8, 65))
                ),
                (
                    Severity::Error,
                    "the text of macro 'WIDTH' in 'defines' in [options] is a string: \"WIDTH\" = \
                     \"8\"",
                    Some(Position::new(3, 21))
                ),
                (
                    Severity::Error,
                    "macro 'DEBUG' in 'defines' in [options] is false, which only a library's \
                     'defines' can be, to remove a macro of [options]; leave the macro out \
                     instead",
                    Some(Position::new(3, 32))
                ),
                (
                    Severity::Error,
                    "'1X' is no macro name; expected a name such as WIDTH, or MAX(a,b) with \
                     formal arguments in 'defines' in [options]",
                    Some(Position::new(3, 39))
                ),
                (
                    Severity::Error,
                    "'MAX(a' is no macro name; expected a name such as WIDTH, or MAX(a,b) with \
                     formal arguments in 'defines' in [options]",
                    Some(Position::new(3, 51))
                ),
                (
                    Severity::Error,
                    "'F(a)b' is no macro name; expected a name such as WIDTH, or MAX(a,b) with \
                     formal arguments in 'defines' in [options]",
                    Some(Position::new(3, 65))
                ),
                (
                    Severity::Error,
                    "macro 'ifdef' is named like a directive, which a macro may not be in \
                     'defines' in [options]",
                    Some(Position::new(3, 79))
                ),
                (
                    Severity::Error,
                    "the text of macro 'A' in 'defines' in [options] is a string, or true for an \
                     empty one, not 1.5",
                    Some(Position::new(3, 95))
                ),
            ]
        );
        let spec = config.spec.unwrap();
        assert_eq!(spec.options.defines, BTreeMap::new());
        assert_eq!(
            own_options(&spec, "lib").defines,
            BTreeMap::from([
                (
                    "MAX".to_owned(),
                    Define::Defined {
                        formals: Some("(a,b)".to_owned()),
                        text: "a".to_owned(),
                    }
                ),
                ("DEBUG".to_owned(), Define::Removed),
            ])
        );
    }

    /// `defines` as header tables, whose keys and values have their spans too.
    #[test]
    fn defines_in_header_tables() {
        let config = parse_str(
            r#"
[options.defines]
WIDTH = 8
"MAX(a,b)" = "x"

[libraries.lib]
files = []

[libraries.lib.options.defines]
WIDTH = false
"1X" = "1"
"#,
        );
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    "'1X' is no macro name; expected a name such as WIDTH, or MAX(a,b) with \
                     formal arguments in 'defines' in [libraries.lib.options]",
                    Some(Position::new(11, 1))
                ),
                (
                    Severity::Error,
                    "the text of macro 'WIDTH' in 'defines' in [options] is a string: \"WIDTH\" = \
                     \"8\"",
                    Some(Position::new(3, 9))
                ),
            ]
        );
        let spec = config.spec.unwrap();
        assert_eq!(
            spec.options.defines,
            BTreeMap::from([(
                "MAX".to_owned(),
                Define::Defined {
                    formals: Some("(a,b)".to_owned()),
                    text: "x".to_owned(),
                }
            )])
        );
        assert_eq!(
            own_options(&spec, "lib").defines,
            BTreeMap::from([("WIDTH".to_owned(), Define::Removed)])
        );
    }

    #[test]
    fn sv_libraries_errors() {
        let config = parse_str(
            r#"
[options]
sv-libraries = ["a"]

[libraries.a]
files = []
[libraries.a.options]
sv-libraries = ["b", "A", "missing", "B", "vunit_lib", 1, "later"]

[libraries.b]
files = []

[libraries.later]
files = []
"#,
        );
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    "a library of 'sv-libraries' in [libraries.a.options] is a string, not 1",
                    Some(Position::new(8, 56))
                ),
                (
                    Severity::Error,
                    "library 'a' itself in 'sv-libraries' in [libraries.a.options], which it \
                     searches first anyway",
                    Some(Position::new(8, 22))
                ),
                (
                    Severity::Error,
                    "unknown library 'missing' in 'sv-libraries' in [libraries.a.options]",
                    Some(Position::new(8, 27))
                ),
                (
                    Severity::Error,
                    "library 'B' is listed twice in 'sv-libraries' in [libraries.a.options]",
                    Some(Position::new(8, 38))
                ),
                (
                    Severity::Error,
                    "'sv-libraries' is a library option; set it in [libraries.NAME.options]",
                    Some(Position::new(3, 1))
                ),
            ]
        );
        let spec = config.spec.unwrap();
        assert_eq!(spec.options, Options::default());
        assert_eq!(
            own_options(&spec, "a").sv_libraries,
            Some(vec![
                "b".to_owned(),
                "vunit_lib".to_owned(),
                "later".to_owned()
            ])
        );
        // A list without a valid name keeps the derived libraries; an empty one searches none.
        let fallback = parse_str(
            r#"
[libraries.a]
files = []
options = { sv-libraries = ["typo", "a"] }
[libraries.b]
files = []
options = { sv-libraries = [1] }
[libraries.c]
files = []
options = { sv-libraries = [] }
"#,
        );
        assert_eq!(messages(&fallback).len(), 3);
        let fallback_spec = fallback.spec.unwrap();
        assert_eq!(own_options(&fallback_spec, "a").sv_libraries, None);
        assert_eq!(own_options(&fallback_spec, "b").sv_libraries, None);
        assert_eq!(
            own_options(&fallback_spec, "c").sv_libraries,
            Some(Vec::new())
        );
    }

    #[test]
    fn vunit_lib_takes_no_options() {
        let config = parse_str(
            r#"
[libraries.vunit_lib]
files = []
[libraries.vunit_lib.options]
encoding = "latin-1"
defines = { A = "1" }
sv-libraries = []
colour = 1
relaxed = true
"#,
        );
        let message = |key: &str| {
            format!(
                "'{key}' can't be set for library 'vunit_lib', whose files take the options of \
                 VUnit's builtin library"
            )
        };
        let (encoding, defines, sv_libraries, colour) = (
            message("encoding"),
            message("defines"),
            message("sv-libraries"),
            message("colour"),
        );
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    encoding.as_str(),
                    Some(Position::new(5, 1))
                ),
                (Severity::Error, defines.as_str(), Some(Position::new(6, 1))),
                (
                    Severity::Error,
                    sv_libraries.as_str(),
                    Some(Position::new(7, 1))
                ),
                (Severity::Error, colour.as_str(), Some(Position::new(8, 1))),
                (
                    Severity::Error,
                    "'relaxed' is a project option; set it in [options]",
                    Some(Position::new(9, 1))
                ),
            ]
        );
        assert_eq!(
            *own_options(&config.spec.unwrap(), "vunit_lib"),
            Options::default()
        );
    }

    #[test]
    fn empty_file_is_an_empty_project() {
        let config = parse_str("");
        assert_eq!(config.diagnostics, []);
        assert_eq!(config.spec.unwrap().libraries, []);
    }

    #[test]
    fn syntax_error_has_range() {
        let config = parse_str("[libraries.foo]\nfiles = [\n");
        assert!(config.spec.is_none());
        assert_eq!(config.diagnostics.len(), 1);
        let diagnostic = &config.diagnostics[0];
        assert_eq!(diagnostic.severity, Severity::Error);
        assert_eq!(diagnostic.file.as_deref(), Some(Utf8Path::new(PATH)));
        assert!(diagnostic.range.is_some());
    }

    #[test]
    fn type_error_has_range() {
        let config = parse_str("[libraries.foo]\nfiles = \"src/*.vhd\"\n");
        assert!(config.spec.is_none());
        assert_eq!(config.diagnostics.len(), 1);
        assert!(config.diagnostics[0].range.is_some());
    }

    #[test]
    fn invalid_library_names_are_errors() {
        let config = parse_str(
            r"
[libraries.Work]
files = []
[libraries.Lib]
files = []
[libraries.lib]
files = []
[libraries.a-b]
files = []
[libraries.'\My Lib\']
files = []
[libraries.'\my lib\']
files = []
",
        );
        let spec = config.spec.unwrap();
        assert_eq!(library_names(&spec), ["Lib", r"\My Lib\"]);
        let errors: Vec<_> = config
            .diagnostics
            .iter()
            .map(|diagnostic| (diagnostic.severity, diagnostic.range.unwrap().start))
            .collect();
        assert_eq!(
            errors,
            [
                (Severity::Error, Position::new(2, 12)),
                (Severity::Error, Position::new(6, 12)),
                (Severity::Error, Position::new(8, 12)),
                (Severity::Error, Position::new(12, 12)),
            ]
        );
        assert!(config.diagnostics[1].message.contains("'Lib'"));
        assert!(
            config.diagnostics[2]
                .message
                .contains("neither a basic nor an extended identifier"),
            "{}",
            config.diagnostics[2].message
        );
        assert!(
            config.diagnostics[3].message.contains("only in case"),
            "{}",
            config.diagnostics[3].message
        );
    }

    #[test]
    fn invalid_utf8_is_a_diagnostic() {
        let temp = TempRoot::new();
        let path = temp.write("risim-config.toml", b"[options]\n# caf\xe9\n");
        let config = load(&path, None).unwrap();
        assert!(config.spec.is_none());
        assert_eq!(config.diagnostics.len(), 1);
        assert_eq!(config.diagnostics[0].severity, Severity::Error);
        assert_eq!(
            config.diagnostics[0].range.unwrap().start,
            Position::new(2, 6)
        );
    }

    #[test]
    fn unknown_feature_is_an_error() {
        let config = parse_str("[vunit]\nfeatures = [\"random\", \"array_util\"]\n");
        assert_eq!(
            config
                .spec
                .unwrap()
                .features
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [Feature::Random]
        );
        assert_eq!(config.diagnostics.len(), 1);
        let diagnostic = &config.diagnostics[0];
        assert_eq!(diagnostic.severity, Severity::Error);
        assert_eq!(
            diagnostic.range,
            Some(Range {
                start: Position::new(2, 23),
                end: Position::new(2, 34),
            })
        );
    }

    #[test]
    fn unknown_keys_are_warnings() {
        let config = parse_str(
            r#"
optons = []
[libraries.lib]
files = []
standard = "2008"
"#,
        );
        assert!(config.spec.is_some());
        let warnings: Vec<_> = config
            .diagnostics
            .iter()
            .map(|diagnostic| {
                (
                    diagnostic.severity,
                    diagnostic.message.as_str(),
                    diagnostic.range.map(|range| range.start),
                )
            })
            .collect();
        assert_eq!(
            warnings,
            [
                (
                    Severity::Warning,
                    "unknown key 'optons' is ignored",
                    Some(Position::new(2, 1))
                ),
                (
                    Severity::Warning,
                    "unknown key 'libraries.lib.standard' is ignored",
                    Some(Position::new(5, 1))
                ),
            ]
        );
    }

    #[test]
    fn toolchain_version_is_accepted() {
        let config = parse_str(
            r#"
[toolchain]
version = "1.4"
other = 1
[libraries.lib]
files = []
"#,
        );
        assert!(config.spec.is_some());
        let warnings: Vec<_> = config
            .diagnostics
            .iter()
            .map(|diagnostic| (diagnostic.severity, diagnostic.message.as_str()))
            .collect();
        assert_eq!(
            warnings,
            [(
                Severity::Warning,
                "unknown key 'toolchain.other' is ignored"
            )]
        );
    }

    /// The diagnostics of `config` as severity, message and start position.
    fn messages(config: &Config) -> Vec<(Severity, &str, Option<Position>)> {
        config
            .diagnostics
            .iter()
            .map(|diagnostic| {
                (
                    diagnostic.severity,
                    diagnostic.message.as_str(),
                    diagnostic.range.map(|range| range.start),
                )
            })
            .collect()
    }

    #[test]
    fn options_table_becomes_run_options() {
        let config = parse_str(
            r#"
[options]
relaxed = true
opt-level = "full"
[options.opt]
wake-guards = "off"
"mir.cse" = "on"
"#,
        );
        assert_eq!(messages(&config), []);
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([
                ("relaxed".to_owned(), true.into()),
                ("opt-level".to_owned(), "full".into()),
                ("opt.wake-guards".to_owned(), "off".into()),
                ("opt.mir.cse".to_owned(), "on".into()),
            ]))
        );
    }

    /// An integer `opt-level` is the preset of that number, as with `-O 2`; another type is an
    /// error at the value, and the other keys still count.
    #[test]
    fn options_table_takes_an_integer_level() {
        let integer = parse_str("[options]\nopt-level = 2\n");
        assert_eq!(messages(&integer), []);
        assert_eq!(
            integer.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([(
                "opt-level".to_owned(),
                "2".into()
            )]))
        );
        let boolean =
            parse_str("[options]\nopt-level = true\n[options.opt]\nwake-guards = \"off\"\n");
        assert_eq!(
            messages(&boolean),
            [(
                Severity::Error,
                "'opt-level' in [options] is a preset, such as \"full\" or 2, not true",
                Some(Position::new(2, 13)),
            )]
        );
        assert_eq!(
            boolean.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([(
                "opt.wake-guards".to_owned(),
                "off".into()
            )]))
        );
    }

    /// The snapshot keys of `[options]` become the run options of the same name, with their
    /// JSON types: a string, a number of seconds, also an integer one, and integers.
    #[test]
    fn options_table_takes_the_snapshot_keys() {
        let config = parse_str(
            "[options]\nsnapshots = \"on\"\nsnapshot-interval = 0.5\nsnapshot-keep = 4\n\
             snapshot-memory = 64\n",
        );
        assert_eq!(messages(&config), []);
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([
                ("snapshots".to_owned(), "on".into()),
                ("snapshot-interval".to_owned(), 0.5.into()),
                ("snapshot-keep".to_owned(), 4.into()),
                ("snapshot-memory".to_owned(), 64.into()),
            ]))
        );
        let integer = parse_str("options = { snapshot-interval = 10 }\n");
        assert_eq!(
            integer.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([(
                "snapshot-interval".to_owned(),
                10.into()
            )]))
        );
    }

    /// A snapshot key of another type is an error at the value, in file order, and is left out.
    #[test]
    fn options_table_snapshot_errors() {
        let config = parse_str(
            "[options]\nsnapshot-memory = \"1 GiB\"\nsnapshots = true\nsnapshot-interval = \"10\"\n\
             snapshot-keep = 1.5\n",
        );
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    "'snapshot-memory' in [options] is an integer, not \"1 GiB\"",
                    Some(Position::new(2, 19))
                ),
                (
                    Severity::Error,
                    "'snapshots' in [options] is a string, such as \"on\", not true",
                    Some(Position::new(3, 13))
                ),
                (
                    Severity::Error,
                    "'snapshot-interval' in [options] is a number of seconds, such as 10 or 0.5, \
                     not \"10\"",
                    Some(Position::new(4, 21))
                ),
                (
                    Severity::Error,
                    "'snapshot-keep' in [options] is an integer, not 1.5",
                    Some(Position::new(5, 17))
                ),
            ]
        );
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::new())
        );
    }

    /// The budget keys of `[options]` become the run options of the same name, with their JSON
    /// types: a number of seconds, also an integer one, a time as a string, and an integer.
    #[test]
    fn options_table_takes_the_budget_keys() {
        let config =
            parse_str("[options]\ntimeout = 0.5\nmax-time = \"10 ms\"\nmax-deltas = 100000\n");
        assert_eq!(messages(&config), []);
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([
                ("timeout".to_owned(), 0.5.into()),
                ("max-time".to_owned(), "10 ms".into()),
                ("max-deltas".to_owned(), 100_000.into()),
            ]))
        );
        let integer = parse_str("options = { timeout = 30 }\n");
        assert_eq!(
            integer.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([("timeout".to_owned(), 30.into())]))
        );
    }

    /// A budget key of another type is an error at the value, in file order, and is left out;
    /// in a library's options, it is a project option.
    #[test]
    fn options_table_budget_errors() {
        let config =
            parse_str("[options]\ntimeout = \"30 s\"\nmax-time = 1000\nmax-deltas = 1.5\n");
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    "'timeout' in [options] is a number of seconds, such as 10 or 0.5, not \
                     \"30 s\"",
                    Some(Position::new(2, 11))
                ),
                (
                    Severity::Error,
                    "'max-time' in [options] is a time, such as \"1 ms\", not 1000",
                    Some(Position::new(3, 12))
                ),
                (
                    Severity::Error,
                    "'max-deltas' in [options] is an integer, not 1.5",
                    Some(Position::new(4, 14))
                ),
            ]
        );
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::new())
        );

        let library = parse_str(
            "[libraries.lib]\nfiles = []\noptions = { timeout = 30, max-time = \"1 ms\", \
             max-deltas = 10 }\n",
        );
        assert_eq!(
            messages(&library),
            [
                (
                    Severity::Error,
                    "'timeout' is a project option; set it in [options]",
                    Some(Position::new(3, 13))
                ),
                (
                    Severity::Error,
                    "'max-time' is a project option; set it in [options]",
                    Some(Position::new(3, 27))
                ),
                (
                    Severity::Error,
                    "'max-deltas' is a project option; set it in [options]",
                    Some(Position::new(3, 46))
                ),
            ]
        );
    }

    /// `max-stack-size` of `[options]` becomes the run option of the same name, an integer; a
    /// value of another type is an error at the value, and in a library's options, the key is a
    /// project option.
    #[test]
    fn options_table_takes_the_stack_size() {
        let config = parse_str("[options]\nmax-stack-size = 64\n");
        assert_eq!(messages(&config), []);
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([(
                "max-stack-size".to_owned(),
                64.into()
            )]))
        );
        let text = parse_str("[options]\nmax-stack-size = \"64\"\n");
        assert_eq!(
            messages(&text),
            [(
                Severity::Error,
                "'max-stack-size' in [options] is an integer, not \"64\"",
                Some(Position::new(2, 18))
            )]
        );
        let library = parse_str("[libraries.lib]\nfiles = []\noptions = { max-stack-size = 64 }\n");
        assert_eq!(
            messages(&library),
            [(
                Severity::Error,
                "'max-stack-size' is a project option; set it in [options]",
                Some(Position::new(3, 13))
            )]
        );
    }

    /// `max-call-depth` of `[options]` becomes the run option of the same name, an integer; a
    /// value of another type is an error at the value, and in a library's options, the key is a
    /// project option.
    #[test]
    fn options_table_takes_the_call_depth() {
        let config = parse_str("[options]\nmax-call-depth = 1000000\n");
        assert_eq!(messages(&config), []);
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([(
                "max-call-depth".to_owned(),
                1_000_000.into()
            )]))
        );
        let text = parse_str("[options]\nmax-call-depth = 1.5\n");
        assert_eq!(
            messages(&text),
            [(
                Severity::Error,
                "'max-call-depth' in [options] is an integer, not 1.5",
                Some(Position::new(2, 18))
            )]
        );
        let library = parse_str("[libraries.lib]\nfiles = []\noptions = { max-call-depth = 9 }\n");
        assert_eq!(
            messages(&library),
            [(
                Severity::Error,
                "'max-call-depth' is a project option; set it in [options]",
                Some(Position::new(3, 13))
            )]
        );
    }

    /// `max-solver-steps` of `[options]` becomes the run option of the same name, an integer, as
    /// `max-call-depth` does.
    #[test]
    fn options_table_takes_the_solver_steps() {
        let config = parse_str("[options]\nmax-solver-steps = 50000000\n");
        assert_eq!(messages(&config), []);
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([(
                "max-solver-steps".to_owned(),
                50_000_000.into()
            )]))
        );
        let text = parse_str("[options]\nmax-solver-steps = \"many\"\n");
        assert_eq!(
            messages(&text),
            [(
                Severity::Error,
                "'max-solver-steps' in [options] is an integer, not \"many\"",
                Some(Position::new(2, 20))
            )]
        );
    }

    /// `psl-comments` is a boolean of `[options]` and of a library's options, where it goes over
    /// the project's, and becomes `--psl-comments`; another value is an error at the value.
    #[test]
    fn psl_comments_are_valid_in_both_tables() {
        let config = parse_str(
            r"
[options]
psl-comments = true

[libraries.a]
files = []

[libraries.b]
files = []
options = { psl-comments = false }

[libraries.c]
files = []
options = { psl-comments = true }
",
        );
        assert_eq!(messages(&config), []);
        let spec = config.spec.unwrap();
        assert_eq!(spec.options.psl_comments, Some(true));
        assert_eq!(spec.options.analyze_args(), ["--psl-comments"]);
        assert_eq!(spec.sim_options.run_options, Some(RunOptions::new()));
        let merged = |name| spec.options.for_library(own_options(&spec, name));
        assert_eq!(merged("a").analyze_args(), ["--psl-comments"]);
        assert_eq!(merged("b").psl_comments, Some(false));
        assert_eq!(merged("b").analyze_args(), Vec::<String>::new());
        assert_eq!(merged("c").analyze_args(), ["--psl-comments"]);
        // The builtin libraries don't take it.
        assert_eq!(spec.options.for_builtins().psl_comments, None);

        let library = parse_str("[libraries.lib]\nfiles = []\noptions = { psl-comments = true }\n");
        assert_eq!(messages(&library), []);
        let library_spec = library.spec.unwrap();
        assert_eq!(library_spec.options.psl_comments, None);
        assert_eq!(
            library_spec
                .options
                .for_library(own_options(&library_spec, "lib"))
                .analyze_args(),
            ["--psl-comments"]
        );

        let invalid = parse_str("[options]\npsl-comments = \"yes\"\n");
        assert_eq!(
            messages(&invalid),
            [(
                Severity::Error,
                "'psl-comments' in [options] is true or false, not \"yes\"",
                Some(Position::new(2, 16))
            )]
        );
        assert_eq!(invalid.spec.unwrap().options.psl_comments, None);
    }

    /// `max-nesting-depth` of `[options]` becomes the analysis option, an integer from 64 to
    /// 10000, and no run option; another value is an error at the value, and in a library's
    /// options, the key is a project option.
    #[test]
    fn options_table_takes_the_nesting_depth() {
        let config = parse_str("[options]\nmax-nesting-depth = 1000\n");
        assert_eq!(messages(&config), []);
        let spec = config.spec.unwrap();
        assert_eq!(spec.options.max_nesting_depth, Some(1000));
        assert_eq!(spec.options.analyze_args(), ["--max-nesting-depth=1000"]);
        assert_eq!(spec.sim_options.run_options, Some(RunOptions::new()));
        for (value, column) in [("\"1000\"", 21), ("63", 21), ("10001", 21), ("64.0", 21)] {
            let invalid = parse_str(&format!("[options]\nmax-nesting-depth = {value}\n"));
            assert_eq!(
                messages(&invalid),
                [(
                    Severity::Error,
                    format!(
                        "'max-nesting-depth' in [options] is an integer from 64 to 10000, not \
                         {value}"
                    )
                    .as_str(),
                    Some(Position::new(2, column))
                )],
                "{value}"
            );
            assert_eq!(invalid.spec.unwrap().options.max_nesting_depth, None);
        }
        let library =
            parse_str("[libraries.lib]\nfiles = []\noptions = { max-nesting-depth = 100 }\n");
        assert_eq!(
            messages(&library),
            [(
                Severity::Error,
                "'max-nesting-depth' is a project option; set it in [options]",
                Some(Position::new(3, 13))
            )]
        );
    }

    /// `ieee-asserts` of `[options]` sets the simulation option of every simulation, and no run
    /// option; another value is an error at the value, and in a library's options, the key is a
    /// project option.
    #[test]
    fn options_table_takes_ieee_asserts() {
        for (mode, expected) in [
            ("enable", IeeeAsserts::Enable),
            ("warnings-off", IeeeAsserts::WarningsOff),
            ("disable", IeeeAsserts::Disable),
        ] {
            let config = parse_str(&format!("[options]\nieee-asserts = \"{mode}\"\n"));
            assert_eq!(messages(&config), [], "{mode}");
            let spec = config.spec.unwrap();
            assert_eq!(spec.sim_options.ieee_asserts, Some(expected));
            assert_eq!(spec.sim_options.run_options, Some(RunOptions::new()));
        }
        assert_eq!(parse_str("").spec.unwrap().sim_options.ieee_asserts, None);
        for value in ["\"off\"", "true"] {
            let invalid = parse_str(&format!("[options]\nieee-asserts = {value}\n"));
            assert_eq!(
                messages(&invalid),
                [(
                    Severity::Error,
                    format!(
                        "'ieee-asserts' in [options] is \"enable\", \"warnings-off\", or \
                         \"disable\", not {value}"
                    )
                    .as_str(),
                    Some(Position::new(2, 16))
                )],
                "{value}"
            );
            assert_eq!(invalid.spec.unwrap().sim_options.ieee_asserts, None);
        }
        let library = parse_str(
            "[libraries.lib]\nfiles = []\noptions = { ieee-asserts = \"warnings-off\" }\n",
        );
        assert_eq!(
            messages(&library),
            [(
                Severity::Error,
                "'ieee-asserts' is a project option; set it in [options]",
                Some(Position::new(3, 13))
            )]
        );
    }

    /// The wave keys of `[options]` become the run options of the same name: `wave` a string,
    /// `wave-depth` an integer, and `wave-signals` a string, also from a list of strings.
    #[test]
    fn options_table_takes_the_wave_keys() {
        let config = parse_str(
            "[options]\nwave = \"vcd\"\nwave-signals = \"tb.dut.*,tb.clk\"\nwave-depth = 3\n",
        );
        assert_eq!(messages(&config), []);
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([
                ("wave".to_owned(), "vcd".into()),
                ("wave-signals".to_owned(), "tb.dut.*,tb.clk".into()),
                ("wave-depth".to_owned(), 3.into()),
            ]))
        );
        let list = parse_str("options = { wave-signals = [\"tb.dut.*\", \"tb.clk\"] }\n");
        assert_eq!(messages(&list), []);
        assert_eq!(
            list.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([(
                "wave-signals".to_owned(),
                "tb.dut.*,tb.clk".into()
            )]))
        );
    }

    /// A wave key of another type is an error at the value and is left out; `wave-path` is an
    /// error at the key, since every simulation sets it; in a library's options, the wave keys
    /// are project options.
    #[test]
    fn options_table_wave_errors() {
        let config = parse_str(
            "[options]\nwave = true\nwave-signals = [\"tb.*\", 1]\nwave-depth = \"3\"\n\
             wave-path = \"w.vcd\"\n",
        );
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    "'wave' in [options] is a format, such as \"vcd\", not true",
                    Some(Position::new(2, 8))
                ),
                (
                    Severity::Error,
                    "'wave-signals' in [options] is a string of comma-separated globs or a list \
                     of globs, such as [\"tb.dut.*\"]",
                    Some(Position::new(3, 16))
                ),
                (
                    Severity::Error,
                    "'wave-depth' in [options] is an integer, not \"3\"",
                    Some(Position::new(4, 14))
                ),
                (
                    Severity::Error,
                    "'wave-path' can't be set in [options]; every simulation with 'wave' writes \
                     wave.<format> into its output directory",
                    Some(Position::new(5, 1))
                ),
            ]
        );
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::new())
        );

        let library = parse_str(
            "[libraries.lib]\nfiles = []\noptions = { wave = \"vcd\", wave-signals = \"x\", \
             wave-depth = 1 }\n",
        );
        assert_eq!(
            messages(&library),
            [
                (
                    Severity::Error,
                    "'wave' is a project option; set it in [options]",
                    Some(Position::new(3, 13))
                ),
                (
                    Severity::Error,
                    "'wave-signals' is a project option; set it in [options]",
                    Some(Position::new(3, 27))
                ),
                (
                    Severity::Error,
                    "'wave-depth' is a project option; set it in [options]",
                    Some(Position::new(3, 47))
                ),
            ]
        );
    }

    /// `skipped-constructs` becomes the run option of the same name; another value or type is an
    /// error at the value, and is left out.
    #[test]
    fn options_table_takes_skipped_constructs() {
        for mode in ["error", "strict"] {
            let config = parse_str(&format!("[options]\nskipped-constructs = \"{mode}\"\n"));
            assert_eq!(messages(&config), []);
            assert_eq!(
                config.spec.unwrap().sim_options.run_options,
                Some(RunOptions::from_iter([(
                    "skipped-constructs".to_owned(),
                    mode.into()
                )]))
            );
        }
        let warn = parse_str("options = { skipped-constructs = \"warn\" }\n");
        assert_eq!(messages(&warn), []);
        assert_eq!(
            warn.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([(
                "skipped-constructs".to_owned(),
                "warn".into()
            )]))
        );
        for (value, shown) in [("\"ignore\"", "\"ignore\""), ("true", "true")] {
            let wrong = parse_str(&format!("[options]\nskipped-constructs = {value}\n"));
            assert_eq!(
                messages(&wrong),
                [(
                    Severity::Error,
                    format!(
                        "'skipped-constructs' in [options] is \"warn\", \"error\", or \
                         \"strict\", not {shown}"
                    )
                    .as_str(),
                    Some(Position::new(2, 22))
                )]
            );
            assert_eq!(
                wrong.spec.unwrap().sim_options.run_options,
                Some(RunOptions::new())
            );
        }
        // A project-level key, as the other run options.
        let library = parse_str(
            "[libraries.lib]\nfiles = []\noptions = { skipped-constructs = \"error\" }\n",
        );
        assert_eq!(
            messages(&library),
            [(
                Severity::Error,
                "'skipped-constructs' is a project option; set it in [options]",
                Some(Position::new(3, 13))
            )]
        );
    }

    /// `program-finish` becomes the run option of the same name; another value or type is an error
    /// at the value, and is left out.
    #[test]
    fn options_table_takes_program_finish() {
        for mode in ["always", "sv-tops"] {
            let config = parse_str(&format!("[options]\nprogram-finish = \"{mode}\"\n"));
            assert_eq!(messages(&config), []);
            assert_eq!(
                config.spec.unwrap().sim_options.run_options,
                Some(RunOptions::from_iter([(
                    "program-finish".to_owned(),
                    mode.into()
                )]))
            );
        }
        for value in ["\"never\"", "true"] {
            let wrong = parse_str(&format!("[options]\nprogram-finish = {value}\n"));
            assert_eq!(
                messages(&wrong),
                [(
                    Severity::Error,
                    format!(
                        "'program-finish' in [options] is \"always\" or \"sv-tops\", not {value}"
                    )
                    .as_str(),
                    Some(Position::new(2, 18))
                )]
            );
            assert_eq!(
                wrong.spec.unwrap().sim_options.run_options,
                Some(RunOptions::new())
            );
        }
        // A project-level key, as the other run options.
        let library =
            parse_str("[libraries.lib]\nfiles = []\noptions = { program-finish = \"sv-tops\" }\n");
        assert_eq!(
            messages(&library),
            [(
                Severity::Error,
                "'program-finish' is a project option; set it in [options]",
                Some(Position::new(3, 13))
            )]
        );
    }

    /// `sv-assertions` becomes the run option of the same name; another value or type is an error
    /// at the value, and is left out.
    #[test]
    fn options_table_takes_sv_assertions() {
        for mode in ["on", "off"] {
            let config = parse_str(&format!("[options]\nsv-assertions = \"{mode}\"\n"));
            assert_eq!(messages(&config), []);
            assert_eq!(
                config.spec.unwrap().sim_options.run_options,
                Some(RunOptions::from_iter([(
                    "sv-assertions".to_owned(),
                    mode.into()
                )]))
            );
        }
        for value in ["\"warn\"", "false"] {
            let wrong = parse_str(&format!("[options]\nsv-assertions = {value}\n"));
            assert_eq!(
                messages(&wrong),
                [(
                    Severity::Error,
                    format!("'sv-assertions' in [options] is \"on\" or \"off\", not {value}")
                        .as_str(),
                    Some(Position::new(2, 17))
                )]
            );
            assert_eq!(
                wrong.spec.unwrap().sim_options.run_options,
                Some(RunOptions::new())
            );
        }
    }

    /// `vunits`, a list of names, and `no-vunits`, a flag, become the run options of the same
    /// names; a `vunits` that isn't a list of strings is an error at the value, and is left out.
    #[test]
    fn options_table_takes_vunits() {
        let config =
            parse_str("[options]\nvunits = [\"lib.checks\", \"props\"]\nno-vunits = true\n");
        assert_eq!(messages(&config), []);
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([
                (
                    "vunits".to_owned(),
                    serde_json::json!(["lib.checks", "props"])
                ),
                ("no-vunits".to_owned(), true.into()),
            ]))
        );
        for (value, column) in [("\"lib.checks\"", 10), ("[1]", 10)] {
            let wrong = parse_str(&format!("[options]\nvunits = {value}\n"));
            assert_eq!(
                messages(&wrong),
                [(
                    Severity::Error,
                    "'vunits' in [options] is a list of verification units, such as \
                     [\"lib.checks\"]",
                    Some(Position::new(2, column))
                )]
            );
            assert_eq!(
                wrong.spec.unwrap().sim_options.run_options,
                Some(RunOptions::new())
            );
        }
        let library = parse_str("[libraries.lib]\nfiles = []\noptions = { no-vunits = true }\n");
        assert_eq!(
            messages(&library),
            [(
                Severity::Error,
                "'no-vunits' is a project option; set it in [options]",
                Some(Position::new(3, 13))
            )]
        );
    }

    /// `sv-evaluation-limits` is a table of limits, inline or as `[options.sv-evaluation-limits]`,
    /// which becomes the run option of the same name; a value that isn't a table, an unknown
    /// limit, and a value that isn't an integer from 1 to 4294967295 are errors and are left out.
    #[test]
    fn options_table_takes_sv_evaluation_limits() {
        let limits = |config: Config| {
            serde_json::Value::Object(config.spec.unwrap().sim_options.run_options.unwrap())
        };
        let inline = parse_str("[options]\nsv-evaluation-limits = { statements = 4000000 }\n");
        assert_eq!(messages(&inline), []);
        assert_eq!(
            limits(inline),
            serde_json::json!({"sv-evaluation-limits": {"statements": 4_000_000}})
        );
        let table = parse_str(
            "[options.sv-evaluation-limits]\ncalls = 128\nelements = 2000000\niterations = 1\n",
        );
        assert_eq!(messages(&table), []);
        assert_eq!(
            limits(table),
            serde_json::json!({"sv-evaluation-limits": {
                "calls": 128,
                "elements": 2_000_000,
                "iterations": 1,
            }})
        );

        let scalar = parse_str("[options]\nsv-evaluation-limits = 4000000\n");
        assert_eq!(
            messages(&scalar),
            [(
                Severity::Error,
                "'sv-evaluation-limits' in [options] is a table of limits, such as \
                 sv-evaluation-limits = { statements = 4000000 }",
                Some(Position::new(2, 24))
            )]
        );
        assert_eq!(limits(scalar), serde_json::json!({}));

        let wrong = parse_str(
            "[options.sv-evaluation-limits]\nx = 3\ncalls = 0\nelements = 4294967296\n\
             iterations = \"8\"\nstatements = 4000000\n",
        );
        assert_eq!(
            messages(&wrong),
            [
                (
                    Severity::Error,
                    "unknown limit 'x' in [options.sv-evaluation-limits]; expected one of: \
                     statements, calls, elements, iterations",
                    Some(Position::new(2, 1))
                ),
                (
                    Severity::Error,
                    "'sv-evaluation-limits.calls' in [options] is an integer from 1 to \
                     4294967295, not 0",
                    Some(Position::new(3, 9))
                ),
                (
                    Severity::Error,
                    "'sv-evaluation-limits.elements' in [options] is an integer from 1 to \
                     4294967295, not 4294967296",
                    Some(Position::new(4, 12))
                ),
                (
                    Severity::Error,
                    "'sv-evaluation-limits.iterations' in [options] is an integer from 1 to \
                     4294967295, not \"8\"",
                    Some(Position::new(5, 14))
                ),
            ]
        );
        assert_eq!(
            limits(wrong),
            serde_json::json!({"sv-evaluation-limits": {"statements": 4_000_000}})
        );

        // A project-level key, as the other run options.
        let library = parse_str(
            "[libraries.lib]\nfiles = []\noptions = { sv-evaluation-limits = { calls = 8 } }\n",
        );
        assert_eq!(
            messages(&library),
            [(
                Severity::Error,
                "'sv-evaluation-limits' is a project option; set it in [options]",
                Some(Position::new(3, 13))
            )]
        );
    }

    /// A later layer of run options, such as those of a configuration, replaces the table of
    /// `sv-evaluation-limits` of `[options]` as a whole, as any other key.
    #[test]
    fn later_layer_replaces_sv_evaluation_limits() {
        let config = parse_str(
            "[options.sv-evaluation-limits]\nstatements = 4000000\niterations = 100000\n",
        );
        let project = config.spec.unwrap().sim_options;
        let layer = SimOptions {
            run_options: Some(RunOptions::from_iter([(
                "sv-evaluation-limits".to_owned(),
                serde_json::json!({"calls": 8}),
            )])),
            ..SimOptions::default()
        };
        assert_eq!(
            serde_json::Value::Object(project.overridden_by(&layer).run_options.unwrap()),
            serde_json::json!({"sv-evaluation-limits": {"calls": 8}})
        );
    }

    /// A table in `[options.opt]` is an error that names the quoted form, also an empty one, and
    /// a mode that isn't a string is an error at the mode; other keys of `[options]` are unknown,
    /// also those of other run options.
    #[test]
    fn options_table_errors() {
        let config = parse_str(
            r#"
[options]
finish-after = "1 ms"
[options.opt]
wake-guards = false
mir.cse = "off"
[options.opt.mir.licm]
loops = "on"
[options.opt.empty]
"#,
        );
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    concat!(
                        "unknown option 'finish-after' in [options]; expected one of: relaxed, \
                     max-nesting-depth, ",
                        integer_bits_key!(),
                        "opt-level, opt, snapshots, snapshot-interval, \
                     snapshot-keep, snapshot-memory, unbuffered-reads, skipped-constructs, \
                     program-finish, sv-assertions, sv-evaluation-limits, vunits, no-vunits, \
                     timeout, max-time, \
                     max-deltas, max-stack-size, max-call-depth, max-solver-steps, wave, \
                     wave-signals, wave-depth, ieee-asserts, include-dirs, defines, \
                     compilation-unit, keywords, default-timescale, encoding, psl-comments, ",
                        vhdl_standard_key!(),
                        "vhdl-defines"
                    ),
                    Some(Position::new(3, 1))
                ),
                (
                    Severity::Error,
                    "the mode of 'wake-guards' in [options.opt] is a string, such as \"on\" or \
                     \"off\", not false",
                    Some(Position::new(5, 15))
                ),
                (
                    Severity::Error,
                    "a dotted name in [options.opt] is quoted: \"mir.cse\" = \"off\"",
                    Some(Position::new(6, 5))
                ),
                (
                    Severity::Error,
                    "a dotted name in [options.opt] is quoted: \"mir.licm.loops\" = \"on\"",
                    Some(Position::new(8, 1))
                ),
                (
                    Severity::Error,
                    "a dotted name in [options.opt] is quoted, such as \"empty.NAME\" = \"off\"",
                    Some(Position::new(9, 14))
                ),
            ]
        );
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::new())
        );
    }

    /// Rejects `opt-level` `o3`, the row `bad`, `snapshot-keep` 0, `wave` `fst`, and an empty
    /// `wave-signals`, as riSim's hub rejects them.
    fn check(options: &RunOptions) -> Result<(), String> {
        if options.get("opt-level").is_some_and(|level| level == "o3") {
            return Err("unknown variant `o3`".to_owned());
        }
        if options.get("snapshot-keep").is_some_and(|keep| keep == 0) {
            return Err("`snapshot-keep` must be at least 1".to_owned());
        }
        if options.get("max-deltas").is_some_and(|deltas| deltas == 0) {
            return Err("`max-deltas` must be at least 1".to_owned());
        }
        if options.contains_key("opt.bad") {
            return Err("unknown optimization `bad`".to_owned());
        }
        if options.get("wave").is_some_and(|wave| wave == "fst") {
            return Err("unknown variant `fst`, expected `vcd`".to_owned());
        }
        if options.get("wave-signals").is_some_and(|globs| globs == "") {
            return Err("`wave-signals` has an empty glob".to_owned());
        }
        Ok(())
    }

    /// The check sees the wave keys too, `wave-signals` as the joined string of a list.
    #[test]
    fn wave_options_are_checked() {
        let config = parse(
            Utf8Path::new(PATH),
            "[options]\nwave = \"fst\"\nwave-signals = []\nwave-depth = 2\n",
            Some(check),
        );
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    "invalid 'wave' in [options]: unknown variant `fst`, expected `vcd`",
                    Some(Position::new(2, 8))
                ),
                (
                    Severity::Error,
                    "invalid 'wave-signals' in [options]: `wave-signals` has an empty glob",
                    Some(Position::new(3, 16))
                ),
            ]
        );
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([("wave-depth".to_owned(), 2.into())]))
        );
    }

    /// The check sees one key at a time; a key that it rejects is an error at the key, and is
    /// left out.
    #[test]
    fn run_options_are_checked() {
        let config = parse(
            Utf8Path::new(PATH),
            "[options]\nopt-level = \"o3\"\nsnapshot-keep = 0\nmax-deltas = 0\nsnapshots = \"on\"\n\
             [options.opt]\nbad = \"on\"\nmir = \"off\"\n",
            Some(check),
        );
        assert_eq!(
            messages(&config),
            [
                (
                    Severity::Error,
                    "invalid 'opt-level' in [options]: unknown variant `o3`",
                    Some(Position::new(2, 13))
                ),
                (
                    Severity::Error,
                    "invalid 'snapshot-keep' in [options]: `snapshot-keep` must be at least 1",
                    Some(Position::new(3, 17))
                ),
                (
                    Severity::Error,
                    "invalid 'max-deltas' in [options]: `max-deltas` must be at least 1",
                    Some(Position::new(4, 14))
                ),
                (
                    Severity::Error,
                    "invalid 'bad' in [options.opt]: unknown optimization `bad`",
                    Some(Position::new(7, 1))
                ),
            ]
        );
        assert_eq!(
            config.spec.unwrap().sim_options.run_options,
            Some(RunOptions::from_iter([
                ("snapshots".to_owned(), "on".into()),
                ("opt.mir".to_owned(), "off".into()),
            ]))
        );

        // A rejected `relaxed` makes neither the analysis nor the elaboration relaxed.
        let reject_relaxed = |options: &RunOptions| -> Result<(), String> {
            if options.contains_key("relaxed") {
                return Err("not here".to_owned());
            }
            Ok(())
        };
        let rejected = parse(
            Utf8Path::new(PATH),
            "options = { relaxed = true }\n",
            Some(reject_relaxed),
        );
        assert_eq!(
            messages(&rejected),
            [(
                Severity::Error,
                "invalid 'relaxed' in [options]: not here",
                Some(Position::new(1, 23))
            )]
        );
        let spec = rejected.spec.unwrap();
        assert!(!spec.options.relaxed);
        assert_eq!(spec.sim_options.run_options, Some(RunOptions::new()));
    }

    #[test]
    fn load_reports_missing_file() {
        let error = load(Utf8Path::new("/nonexistent/risim-config.toml"), None).unwrap_err();
        assert_eq!(error.source.kind(), io::ErrorKind::NotFound);
    }
}
