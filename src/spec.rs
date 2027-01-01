// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The description of a project: its libraries, VUnit features, options, and configurations.
//!
//! The [`config`](crate::config) module creates a [`ProjectSpec`] from a `risim-config.toml`.
//! Tests and other programs can also build one directly.
//! The spec replaces the setters of VUnit's Python API (`ui/__init__.py`, `ui/library.py`, and
//! `ui/testbench.py`).
//!
//! # Options of analysis
//!
//! Both the project and each library can have [`Options`].
//! [`Options::for_library`] merges them: a key of the library replaces the same key of the project,
//! except that `defines` and `vhdl_defines` are merged by name.
//!
//! Not all options apply to every library:
//!
//! - The built-in libraries only have the option `relaxed`; see [`Options::for_builtins`].
//! - A library without SystemVerilog or Verilog files doesn't have the options that only concern
//!   these languages; see [`Options::without_sv_keys`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use camino::Utf8PathBuf;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::diagnostics::Diagnostic;
use crate::diagnostics::Range;
use crate::simulator::RunOptions;
use crate::simulator::overlay_run_options;
use crate::vhdl_standard::VhdlStandard;

/// The whole project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectSpec {
    /// The standard of all VHDL files for which neither the library nor a pattern sets another one.
    pub vhdl_standard: VhdlStandard,
    /// The width of the type `INTEGER` (`integer-bits`), or `None` for the default of the standard.
    ///
    /// [`Self::integer_width`] returns the width that applies.
    pub integer_width: Option<IntegerWidth>,
    /// Optional parts of VUnit.
    pub features: BTreeSet<Feature>,
    /// The user's libraries, in the order in which they are added to the project.
    pub libraries: Vec<LibrarySpec>,
    /// The options of the project (`[options]`), which the options of a library can override.
    pub options: Options,
    /// Options for elaboration and simulation.
    pub sim_options: SimOptions,
    /// Configurations of testbenches and tests.
    pub test_configs: Vec<TestConfigSpec>,
}

impl ProjectSpec {
    /// Creates an empty VHDL-2008 project.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the width of the type `INTEGER` in all libraries.
    ///
    /// This is the configured width, or else the default of the project's standard.
    pub fn integer_width(&self) -> IntegerWidth {
        self.integer_width
            .unwrap_or_else(|| IntegerWidth::default_of(self.vhdl_standard))
    }

    /// Adds a library with the source files that match `patterns`.
    pub fn add_library<P: Into<String>>(
        &mut self,
        name: impl Into<String>,
        patterns: impl IntoIterator<Item = P>,
    ) -> &mut Self {
        self.libraries.push(LibrarySpec::Sources {
            name: name.into(),
            files: patterns.into_iter().map(FilePattern::new).collect(),
            vhdl_standard: None,
            options: Options::default(),
        });
        self
    }

    /// Adds a precompiled library.
    pub fn add_external_library(
        &mut self,
        name: impl Into<String>,
        path: impl Into<Utf8PathBuf>,
    ) -> &mut Self {
        self.libraries.push(LibrarySpec::External {
            name: name.into(),
            path: path.into(),
        });
        self
    }

    /// Enables an optional VUnit feature.
    pub fn add_feature(&mut self, feature: Feature) -> &mut Self {
        self.features.insert(feature);
        self
    }
}

/// An optional part of VUnit.
///
/// VUnit's core packages, its package `com`, and OSVVM don't need a feature; see
/// [`builtins::select`](crate::builtins::select).
/// VUnit 5 no longer has the former features `array_util` and `json4vhdl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Feature {
    /// The random package (`vunit_lib.random_pkg`), which requires OSVVM.
    Random,
    /// The library of verification components, which requires `com` and OSVVM.
    VerificationComponents,
}

impl Feature {
    /// All features.
    pub const ALL: [Self; 2] = [Self::Random, Self::VerificationComponents];

    /// The name used in configuration files.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Random => "random",
            Self::VerificationComponents => "verification_components",
        }
    }
}

impl fmt::Display for Feature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A string that doesn't name a [`Feature`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unknown VUnit feature '{0}'")]
pub struct UnknownFeature(pub String);

impl FromStr for Feature {
    type Err = UnknownFeature;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|feature| feature.name() == name)
            .ok_or_else(|| UnknownFeature(name.to_owned()))
    }
}

/// A library of the project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibrarySpec {
    /// A library that is compiled from source files.
    ///
    /// If its name is `vunit_lib`, the files are added to VUnit's own library.
    Sources {
        /// The library name.
        name: String,
        /// The patterns of the source files.
        files: Vec<FilePattern>,
        /// The standard of the library's files, if it differs from the project's.
        vhdl_standard: Option<VhdlStandard>,
        /// The library's own options (`[libraries.NAME.options]`), not merged with those of the
        /// project.
        ///
        /// [`Options::for_library`] merges them.
        options: Options,
    },
    /// A precompiled library, which is never compiled and only passed to `risim analyze` and
    /// risim-runner.
    External {
        /// The library name.
        name: String,
        /// The directory of the compiled library.
        path: Utf8PathBuf,
    },
}

impl LibrarySpec {
    /// The library name.
    pub fn name(&self) -> &str {
        match self {
            Self::Sources { name, .. } | Self::External { name, .. } => name,
        }
    }
}

/// A glob pattern for source files.
///
/// A relative pattern is resolved against the workspace root.
/// The syntax consists of `*`, `?`, `[…]`, `{…}`, and `**` for any number of directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePattern {
    /// The pattern as written.
    pub pattern: String,
    /// The standard of the VHDL files that match the pattern, if it differs from the standard of
    /// their library.
    ///
    /// It applies even to files that an earlier pattern of the library matches too.
    pub vhdl_standard: Option<VhdlStandard>,
    /// The location of the pattern in the configuration file, for diagnostics.
    pub location: Option<PatternLocation>,
}

impl FilePattern {
    /// Creates a pattern that isn't from a configuration file.
    pub fn new(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            vhdl_standard: None,
            location: None,
        }
    }

    /// Returns `diagnostic`, which describes a problem with the pattern, with the pattern's
    /// location.
    pub(crate) fn locate(&self, diagnostic: Diagnostic) -> Diagnostic {
        match &self.location {
            Some(location) => diagnostic.in_file(&location.file).at(Some(location.range)),
            None => diagnostic,
        }
    }
}

/// The width of the type `INTEGER` (`integer-bits`, `--integer-bits`).
///
/// It is the same for all libraries of a project, because libraries that were analyzed with
/// different widths can't be combined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegerWidth {
    /// 32 bits.
    #[default]
    Bits32,
    /// 64 bits.
    Bits64,
}

impl IntegerWidth {
    /// Returns the default width of `standard`, which is the same as in `risim analyze`.
    pub const fn default_of(standard: VhdlStandard) -> Self {
        match standard {
            VhdlStandard::Vhdl1993 | VhdlStandard::Vhdl2002 | VhdlStandard::Vhdl2008 => {
                Self::Bits32
            },
            VhdlStandard::Vhdl2019 => Self::Bits64,
        }
    }

    /// Returns the number of bits.
    pub const fn bits(self) -> u32 {
        match self {
            Self::Bits32 => 32,
            Self::Bits64 => 64,
        }
    }
}

/// The location of a [`FilePattern`] or an [`IncludeDir`] in a configuration file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PatternLocation {
    /// The configuration file.
    pub file: Utf8PathBuf,
    /// The range of the string that contains the pattern or the directory.
    pub range: Range,
}

/// The options of analysis, for the project (`[options]`) or for a library
/// (`[libraries.NAME.options]`).
///
/// Only the keys `relaxed`, `max_nesting_depth`, `psl_comments`, `vhdl_defines`, and `encoding`
/// concern VHDL files.
/// All others are only for SystemVerilog and Verilog files, and `risim analyze` gets them only for
/// libraries with such files; see [`Options::without_sv_keys`].
///
/// These options are elsewhere:
///
/// - The run options in the same table, such as `opt-level`, are in [`SimOptions::run_options`].
/// - The standard of the VHDL files can differ between files, so it is in
///   [`ProjectSpec::vhdl_standard`], [`LibrarySpec::Sources`], and [`FilePattern::vhdl_standard`].
/// - The width of `INTEGER` is the same in all libraries, so it is in
///   [`ProjectSpec::integer_width`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    /// Whether analysis is relaxed (`--relaxed`); only for the project.
    ///
    /// This doesn't affect elaboration, which has the run option `relaxed`.
    /// The key `relaxed` in `[options]` sets both, but code that builds a [`ProjectSpec`] has to
    /// set the run option itself.
    pub relaxed: bool,
    /// The maximum nesting depth of VHDL constructs (`max-nesting-depth`, `--max-nesting-depth`),
    /// from 64 to 10000; only for the project.
    ///
    /// With `None`, the default of `risim analyze` applies, which is 64.
    pub max_nesting_depth: Option<u32>,
    /// Whether the PSL text in `-- psl` comments of VHDL files is analyzed (`psl-comments`,
    /// `--psl-comments`).
    ///
    /// A library can also turn the option of the project off, with `false`.
    pub psl_comments: Option<bool>,
    /// The identifiers that the conditional analysis of VHDL files can use (`vhdl-defines`,
    /// `--vhdl-define`), with their values.
    ///
    /// The names are in lowercase, because VHDL ignores their case.
    /// A library can replace an identifier of the project, or remove it with the value `None`.
    /// [`check_define`](crate::vhdl_conditional::check_define) checks whether an identifier is
    /// valid.
    pub vhdl_defines: BTreeMap<String, Option<String>>,
    /// The directories that a quoted `` `include `` searches (`include-dirs`), in order.
    ///
    /// The list of a library replaces the list of the project.
    pub include_dirs: Option<Vec<IncludeDir>>,
    /// The macros that are defined at the start of every compilation unit (`defines`), by their
    /// names without formal arguments.
    ///
    /// A library can replace a macro of the project, or remove it with [`Define::Removed`].
    pub defines: BTreeMap<String, Define>,
    /// How the library's files form compilation units (`compilation-unit`).
    pub compilation_unit: Option<CompilationUnit>,
    /// The keywords with which each file starts (`keywords`).
    ///
    /// With `None`, they depend on the extension of the file.
    pub keywords: Option<KeywordVersion>,
    /// The time unit and precision of design elements that don't set their own
    /// (`default-timescale`).
    ///
    /// With `None`, they are 1ns/1ns.
    pub default_timescale: Option<TimeScale>,
    /// The encoding of the library's files in all languages, and of their include files
    /// (`encoding`).
    pub encoding: Option<Encoding>,
    /// The libraries in which the library's SystemVerilog files search for packages and definitions
    /// (`sv-libraries`), in order; only for a library.
    pub sv_libraries: Option<Vec<String>>,
}

impl Options {
    /// Returns the arguments of `risim analyze` for these options.
    ///
    /// Options that aren't set are left out.
    /// The same applies to `psl_comments` with the value `false`, to [`CompilationUnit::File`], and
    /// to removed identifiers and macros.
    /// The order of the arguments is fixed, so that equal options have equal arguments.
    pub fn analyze_args(&self) -> Vec<String> {
        let Self {
            relaxed,
            max_nesting_depth,
            psl_comments,
            vhdl_defines,
            include_dirs,
            defines,
            compilation_unit,
            keywords,
            default_timescale,
            encoding,
            sv_libraries,
        } = self;
        let mut args = Vec::new();
        if *relaxed {
            args.push("--relaxed".to_owned());
        }
        if let Some(depth) = max_nesting_depth {
            args.push(format!("--max-nesting-depth={depth}"));
        }
        if *psl_comments == Some(true) {
            args.push("--psl-comments".to_owned());
        }
        for (name, value) in vhdl_defines {
            if let Some(value) = value {
                args.push(format!("--vhdl-define={name}={value}"));
            }
        }
        if let Some(encoding) = encoding {
            args.push(format!("--encoding={}", encoding.name()));
        }
        if let Some(keywords) = keywords {
            args.push(format!("--keywords={keywords}"));
        }
        if *compilation_unit == Some(CompilationUnit::Library) {
            args.push("--compilation-unit=library".to_owned());
        }
        if let Some(time_scale) = default_timescale {
            args.push(format!("--default-timescale={time_scale}"));
        }
        for directory in include_dirs.iter().flatten() {
            args.push(format!("--include-dir={}", directory.path));
        }
        for (name, define) in defines {
            match define {
                Define::Defined { formals, text } => {
                    let formals = formals.as_deref().unwrap_or_default();
                    if text.is_empty() {
                        args.push(format!("--define={name}{formals}"));
                    } else {
                        args.push(format!("--define={name}{formals}={text}"));
                    }
                },
                Define::Removed => {},
            }
        }
        for library in sv_libraries.iter().flatten() {
            args.push(format!("--sv-library={library}"));
        }
        args
    }

    /// Returns the options that apply to a library.
    ///
    /// `self` contains the options of the project, and `library` those that the library sets
    /// itself.
    ///
    /// A key of the library replaces the same key of the project.
    /// There are two kinds of exceptions:
    ///
    /// - `defines` and `vhdl_defines` are merged by name. [`Define::Removed`] and `None` remove the
    ///   project's entry with this name.
    /// - `relaxed` and `max_nesting_depth` always come from the project, and `sv_libraries` from
    ///   the library, because they can be set only there.
    #[must_use]
    pub fn for_library(&self, library: &Self) -> Self {
        let Self {
            relaxed: _,
            max_nesting_depth: _,
            psl_comments,
            vhdl_defines,
            include_dirs,
            defines,
            compilation_unit,
            keywords,
            default_timescale,
            encoding,
            sv_libraries,
        } = library;
        let mut merged = self.defines.clone();
        for (name, define) in defines {
            match define {
                Define::Defined { .. } => {
                    merged.insert(name.clone(), define.clone());
                },
                Define::Removed => {
                    merged.remove(name);
                },
            }
        }
        let mut merged_vhdl = self.vhdl_defines.clone();
        for (name, value) in vhdl_defines {
            if value.is_some() {
                merged_vhdl.insert(name.clone(), value.clone());
            } else {
                merged_vhdl.remove(name);
            }
        }
        Self {
            relaxed: self.relaxed,
            max_nesting_depth: self.max_nesting_depth,
            psl_comments: psl_comments.or(self.psl_comments),
            vhdl_defines: merged_vhdl,
            include_dirs: include_dirs.clone().or_else(|| self.include_dirs.clone()),
            defines: merged,
            compilation_unit: compilation_unit.or(self.compilation_unit),
            keywords: keywords.or(self.keywords),
            default_timescale: default_timescale.or(self.default_timescale),
            encoding: encoding.or(self.encoding),
            sv_libraries: sv_libraries.clone(),
        }
    }

    /// Returns the options of the built-in libraries (VUnit's and OSVVM).
    ///
    /// `self` contains the options of the project, of which only `relaxed` applies.
    #[must_use]
    pub fn for_builtins(&self) -> Self {
        Self {
            relaxed: self.relaxed,
            ..Self::default()
        }
    }

    /// Returns these options without the keys that only concern SystemVerilog and Verilog files,
    /// such as `keywords`.
    ///
    /// A library without such files is analyzed with the result.
    /// Its arguments, and therefore its compile keys, then don't change if one of the other keys
    /// does.
    #[must_use]
    pub fn without_sv_keys(&self) -> Self {
        Self {
            relaxed: self.relaxed,
            max_nesting_depth: self.max_nesting_depth,
            psl_comments: self.psl_comments,
            vhdl_defines: self.vhdl_defines.clone(),
            encoding: self.encoding,
            ..Self::default()
        }
    }
}

/// A directory of `include-dirs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncludeDir {
    /// The path of the directory.
    ///
    /// In the spec, it is as written, and may be relative to the workspace root.
    /// In the options of a [`CollectedLibrary`](crate::sources::CollectedLibrary), it is absolute.
    pub path: Utf8PathBuf,
    /// The location of the directory in the configuration file, for diagnostics.
    pub location: Option<PatternLocation>,
}

impl IncludeDir {
    /// Creates a directory that isn't from a configuration file.
    pub fn new(path: impl Into<Utf8PathBuf>) -> Self {
        Self {
            path: path.into(),
            location: None,
        }
    }
}

/// A macro in `defines`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Define {
    /// A macro that is defined.
    Defined {
        /// The formal arguments in parentheses, such as `(a,b)`, if the macro has any.
        formals: Option<String>,
        /// The text of the macro.
        ///
        /// It is empty if the configuration file has the value `true` or `""`.
        text: String,
    },
    /// The value `false` in a library: the project's macro with this name isn't defined in the
    /// library.
    Removed,
}

impl Define {
    /// Creates a macro without formal arguments, with the text `text`.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Defined {
            formals: None,
            text: text.into(),
        }
    }
}

/// How the SystemVerilog and Verilog files of a library form compilation units
/// (`compilation-unit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompilationUnit {
    /// Each file is a compilation unit of its own; the default.
    File,
    /// All files of the library together form one compilation unit, in the order in which they were
    /// collected.
    Library,
}

impl CompilationUnit {
    /// All modes.
    pub const ALL: [Self; 2] = [Self::File, Self::Library];

    /// The name used in configuration files and by `--compilation-unit`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Library => "library",
        }
    }
}

/// The encoding of source files (`encoding`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Encoding {
    /// UTF-8, the default of SystemVerilog and Verilog files.
    Utf8,
    /// ISO 8859-1, the default of VHDL files.
    Latin1,
}

impl Encoding {
    /// All encodings.
    pub const ALL: [Self; 2] = [Self::Utf8, Self::Latin1];

    /// The name used in configuration files and by `--encoding`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Latin1 => "latin-1",
        }
    }
}

/// The valid values of the option `keywords`.
///
/// These are the version specifiers of `` `begin_keywords `` (IEEE 1800 22.14).
pub const KEYWORD_VERSIONS: [&str; 9] = [
    "1364-1995",
    "1364-2001",
    "1364-2001-noconfig",
    "1364-2005",
    "1800-2005",
    "1800-2009",
    "1800-2012",
    "1800-2017",
    "1800-2023",
];

/// The names of the compiler directives without `` ` ``, as listed in IEEE 1800-2023 22.1.
///
/// A macro of `defines` can't have one of these names (22.5.1).
///
/// The list is a copy, because this crate doesn't depend on hydrolyze.
/// A test in `risim-lsp` checks that all of them are directives for hydrolyze
/// (`hydrolyze::is_sv_directive`).
pub const SV_DIRECTIVES: [&str; 22] = [
    "__FILE__",
    "__LINE__",
    "begin_keywords",
    "celldefine",
    "default_nettype",
    "define",
    "else",
    "elsif",
    "end_keywords",
    "endcelldefine",
    "endif",
    "ifdef",
    "ifndef",
    "include",
    "line",
    "nounconnected_drive",
    "pragma",
    "resetall",
    "timescale",
    "unconnected_drive",
    "undef",
    "undefineall",
];

/// A valid value of the option `keywords`, which is one of [`KEYWORD_VERSIONS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeywordVersion(&'static str);

impl KeywordVersion {
    /// The version specifier, such as `1800-2017`.
    pub const fn text(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for KeywordVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// A string that isn't one of [`KEYWORD_VERSIONS`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unknown keyword version '{0}'")]
pub struct UnknownKeywordVersion(pub String);

impl FromStr for KeywordVersion {
    type Err = UnknownKeywordVersion;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        KEYWORD_VERSIONS
            .into_iter()
            .find(|version| *version == text)
            .map(Self)
            .ok_or_else(|| UnknownKeywordVersion(text.to_owned()))
    }
}

/// The time units of `` `timescale `` (IEEE 1800 22.7), from the coarsest to the finest.
pub const TIME_UNITS: [&str; 6] = ["s", "ms", "us", "ns", "ps", "fs"];

/// A time unit and precision for `default-timescale`, such as `1ns/1ps`.
///
/// Each of them is 1, 10, or 100 of one of the [`TIME_UNITS`], and the precision can't be coarser
/// than the unit (IEEE 1800 3.14 and 22.7).
///
/// [`FromStr`] accepts what `` `timescale `` accepts.
/// There may be spaces around each number and unit, as in `1 ns / 1 ps`.
/// [`Display`](fmt::Display) writes the form without spaces, which `--default-timescale` gets.
/// This way, equal time scales give equal compile keys, however they are written.
///
/// The grammar is copied from `hydrolyze::TimeScale`, because this crate doesn't depend on
/// hydrolyze.
/// A test in `risim-lsp` checks that they agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimeScale {
    /// The time unit.
    unit: TimeValue,
    /// The time precision.
    precision: TimeValue,
}

/// A time unit or precision, which is a magnitude and a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TimeValue {
    /// The magnitude: 1, 10, or 100.
    magnitude: u8,
    /// The index of the unit in [`TIME_UNITS`].
    unit: u8,
}

impl TimeValue {
    /// Parses a time value such as `10 ns`.
    ///
    /// Spaces are allowed around it, and between the number and the unit.
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let split = text.find(|char: char| char.is_ascii_alphabetic())?;
        let (magnitude, unit) = text.split_at(split);
        let magnitude = match magnitude.trim_end() {
            "1" => 1,
            "10" => 10,
            "100" => 100,
            _ => return None,
        };
        let unit = TIME_UNITS.iter().position(|known| *known == unit)?;
        Some(Self {
            magnitude,
            unit: u8::try_from(unit).ok()?,
        })
    }

    /// Returns the value in seconds as an exponent of ten, for example -8 for `10ns`.
    fn exponent(self) -> i32 {
        let digits = match self.magnitude {
            100 => 2,
            10 => 1,
            _ => 0,
        };
        // Each unit is 1000 times smaller than the previous one, starting with 1 s.
        digits - 3 * i32::from(self.unit)
    }
}

impl fmt::Display for TimeValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}{}",
            self.magnitude,
            TIME_UNITS[usize::from(self.unit)]
        )
    }
}

impl fmt::Display for TimeScale {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.unit, self.precision)
    }
}

/// A string that isn't a valid [`TimeScale`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid time scale '{0}'")]
pub struct InvalidTimeScale(pub String);

impl FromStr for TimeScale {
    type Err = InvalidTimeScale;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidTimeScale(text.to_owned());
        let (unit, precision) = text.split_once('/').ok_or_else(invalid)?;
        let unit = TimeValue::parse(unit).ok_or_else(invalid)?;
        let precision = TimeValue::parse(precision).ok_or_else(invalid)?;
        if precision.exponent() > unit.exponent() {
            return Err(invalid());
        }
        Ok(Self { unit, precision })
    }
}

/// The options of elaboration and simulation (`risim-runner run`).
///
/// A test configuration overrides the options of the project.
/// A field that neither of them sets gets its default when the command line is built.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SimOptions {
    /// Run options of risim-runner, such as `relaxed` or `opt-level`.
    ///
    /// They override the defaults of the runtime.
    /// Those of a configuration are merged with those of the project by [`overlay_run_options`].
    /// The keys that every simulation sets itself aren't allowed; see
    /// [`SIMULATION_KEYS`](crate::simulator::SIMULATION_KEYS).
    pub run_options: Option<RunOptions>,
    /// The lowest assertion severity that stops the simulation; by default [`AssertLevel::Error`].
    pub vhdl_assert_stop_level: Option<AssertLevel>,
    /// Which failed assertions of the library `ieee` are reported (the run option `ieee-asserts`);
    /// by default [`IeeeAsserts::Enable`].
    ///
    /// `Some(WarningsOff)` corresponds to VUnit's `disable_ieee_warnings = true`.
    pub ieee_asserts: Option<IeeeAsserts>,
    /// The seed; by default, every run gets a new random one.
    pub seed: Option<String>,
}

impl SimOptions {
    /// Returns these options with the fields replaced that `overrides` sets.
    ///
    /// The run options are merged with [`overlay_run_options`] instead.
    #[must_use]
    pub fn overridden_by(&self, overrides: &Self) -> Self {
        let run_options = match (&self.run_options, &overrides.run_options) {
            (Some(earlier), Some(layer)) => {
                let mut options = earlier.clone();
                overlay_run_options(&mut options, layer);
                Some(options)
            },
            (earlier, layer) => layer.clone().or_else(|| earlier.clone()),
        };
        Self {
            run_options,
            vhdl_assert_stop_level: overrides
                .vhdl_assert_stop_level
                .or(self.vhdl_assert_stop_level),
            ieee_asserts: overrides.ieee_asserts.or(self.ieee_asserts),
            seed: overrides.seed.clone().or_else(|| self.seed.clone()),
        }
    }
}

/// Which failed assertions of the library `ieee` a simulation reports (the run option
/// `ieee-asserts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IeeeAsserts {
    /// All failed assertions.
    Enable,
    /// Only errors and failures, no notes and warnings.
    WarningsOff,
    /// No failed assertions.
    Disable,
}

impl IeeeAsserts {
    /// The name used in configuration files and by the run option `ieee-asserts`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Enable => "enable",
            Self::WarningsOff => "warnings-off",
            Self::Disable => "disable",
        }
    }
}

/// The lowest assertion severity that stops a simulation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssertLevel {
    /// Warnings, errors, and failures stop the simulation.
    Warning,
    /// Errors and failures stop the simulation.
    Error,
    /// Only failures stop the simulation.
    Failure,
}

impl AssertLevel {
    /// The name used in configuration files and by the run option `assert-level`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Failure => "failure",
        }
    }
}

impl fmt::Display for AssertLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The settings for a testbench or for one of its tests.
///
/// [`discover`](crate::discovery::discover) applies them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TestConfigSpec {
    /// The name of the target: `lib.tb` for a testbench, or `lib.tb.test` for a test.
    pub target: String,
    /// The named configurations that are added to the target.
    ///
    /// If there are any, the default configuration doesn't run.
    pub configurations: Vec<ConfigurationSpec>,
    /// Generics for all configurations of the target.
    ///
    /// They are set before `configurations` are added, so the added ones inherit them.
    pub generics: BTreeMap<String, String>,
    /// Simulation options for all configurations of the target; the added ones inherit them too.
    pub sim_options: SimOptions,
    /// The VHDL configuration that all configurations of the target elaborate; the added ones
    /// inherit it too.
    pub vhdl_configuration_name: Option<String>,
}

/// A named configuration of a testbench or test.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigurationSpec {
    /// The configuration name, which becomes part of the testcase names.
    pub name: String,
    /// The values of generics by name.
    pub generics: BTreeMap<String, String>,
    /// Simulation options that override those that the configuration inherits.
    pub sim_options: SimOptions,
    /// Attributes and their values.
    ///
    /// The names of user attributes start with `.`.
    /// Two other names are allowed:
    ///
    /// - `fail_on_warning` sets the assertion severity that stops the simulation to `warning`, or
    ///   to `error` if its value is `false`.
    /// - `run_all_in_same_sim` is ignored.
    pub attributes: BTreeMap<String, String>,
    /// A VHDL configuration to elaborate instead of the testbench entity.
    pub vhdl_configuration_name: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_names_round_trip() {
        for feature in Feature::ALL {
            assert_eq!(feature.name().parse(), Ok(feature));
        }
        assert_eq!(
            "array_util".parse::<Feature>(),
            Err(UnknownFeature("array_util".to_owned()))
        );
    }

    #[test]
    fn sim_options_override_set_fields() {
        let relaxed = RunOptions::from_iter([("relaxed".to_owned(), true.into())]);
        let base = SimOptions {
            run_options: Some(relaxed),
            seed: Some("1".to_owned()),
            ..SimOptions::default()
        };
        let overrides = SimOptions {
            ieee_asserts: Some(IeeeAsserts::WarningsOff),
            seed: Some("2".to_owned()),
            ..SimOptions::default()
        };
        let merged = base.overridden_by(&overrides);
        assert_eq!(merged.run_options, base.run_options);
        assert_eq!(merged.seed.as_deref(), Some("2"));
        assert_eq!(merged.ieee_asserts, Some(IeeeAsserts::WarningsOff));
        assert_eq!(merged.vhdl_assert_stop_level, None);

        // The run options of a configuration are merged with those of the project.
        // `opt-level` drops the project's `opt.*` keys.
        let project = SimOptions {
            run_options: Some(RunOptions::from_iter([
                ("relaxed".to_owned(), true.into()),
                ("opt.wake-guards".to_owned(), "off".into()),
            ])),
            ..SimOptions::default()
        };
        let configuration = SimOptions {
            run_options: Some(RunOptions::from_iter([
                ("finish-after".to_owned(), "1 ms".into()),
                ("opt-level".to_owned(), "on".into()),
            ])),
            ..SimOptions::default()
        };
        assert_eq!(
            project.overridden_by(&configuration).run_options,
            Some(RunOptions::from_iter([
                ("relaxed".to_owned(), true.into()),
                ("finish-after".to_owned(), "1 ms".into()),
                ("opt-level".to_owned(), "on".into()),
            ]))
        );
        assert_eq!(
            SimOptions::default()
                .overridden_by(&configuration)
                .run_options,
            configuration.run_options
        );
    }

    fn relaxed() -> Options {
        Options {
            relaxed: true,
            ..Options::default()
        }
    }

    fn vhdl_defines(defines: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
        defines
            .iter()
            .map(|&(name, value)| (name.to_owned(), value.map(str::to_owned)))
            .collect()
    }

    /// Returns options in which every key is set, also those that only a library can set.
    fn every_key() -> Options {
        Options {
            relaxed: true,
            max_nesting_depth: Some(1000),
            psl_comments: Some(true),
            vhdl_defines: vhdl_defines(&[("board", Some("a b")), ("gone", None)]),
            include_dirs: Some(vec![IncludeDir::new("/inc/b"), IncludeDir::new("/inc/a")]),
            defines: BTreeMap::from([
                ("WIDTH".to_owned(), Define::text("8")),
                ("DEBUG".to_owned(), Define::text("")),
                (
                    "MAX".to_owned(),
                    Define::Defined {
                        formals: Some("(a,b)".to_owned()),
                        text: "((a)>(b)?(a):(b))".to_owned(),
                    },
                ),
                ("GONE".to_owned(), Define::Removed),
            ]),
            compilation_unit: Some(CompilationUnit::Library),
            keywords: Some("1800-2017".parse().unwrap()),
            default_timescale: Some("10ns/1ps".parse().unwrap()),
            encoding: Some(Encoding::Latin1),
            sv_libraries: Some(vec!["b".to_owned(), "a".to_owned()]),
        }
    }

    #[test]
    fn options_become_analyze_args() {
        assert_eq!(Options::default().analyze_args(), Vec::<String>::new());
        assert_eq!(relaxed().analyze_args(), ["--relaxed"]);
        assert_eq!(
            every_key().analyze_args(),
            [
                "--relaxed",
                "--max-nesting-depth=1000",
                "--psl-comments",
                "--vhdl-define=board=a b",
                "--encoding=latin-1",
                "--keywords=1800-2017",
                "--compilation-unit=library",
                "--default-timescale=10ns/1ps",
                "--include-dir=/inc/b",
                "--include-dir=/inc/a",
                "--define=DEBUG",
                "--define=MAX(a,b)=((a)>(b)?(a):(b))",
                "--define=WIDTH=8",
                "--sv-library=b",
                "--sv-library=a",
            ]
        );
        // These values are the defaults, so they have no arguments.
        let defaults = Options {
            psl_comments: Some(false),
            include_dirs: Some(Vec::new()),
            compilation_unit: Some(CompilationUnit::File),
            sv_libraries: Some(Vec::new()),
            ..Options::default()
        };
        assert_eq!(defaults.analyze_args(), Vec::<String>::new());
    }

    #[test]
    fn libraries_and_builtins_keep_relaxed() {
        assert_eq!(relaxed().for_builtins(), relaxed());
        // The built-in libraries don't have the nesting limit.
        assert_eq!(every_key().for_builtins(), relaxed());
        assert_eq!(relaxed().for_library(&Options::default()), relaxed());
        assert_eq!(
            Options::default().for_library(&Options::default()),
            Options::default()
        );
    }

    #[test]
    fn library_keys_go_over_the_project() {
        let project = Options {
            relaxed: true,
            max_nesting_depth: Some(200),
            psl_comments: Some(true),
            vhdl_defines: vhdl_defines(&[
                ("board", Some("a")),
                ("debug", Some("")),
                ("keep", Some("1")),
            ]),
            include_dirs: Some(vec![IncludeDir::new("project")]),
            defines: BTreeMap::from([
                ("WIDTH".to_owned(), Define::text("8")),
                ("DEBUG".to_owned(), Define::text("")),
                ("KEEP".to_owned(), Define::text("1")),
            ]),
            compilation_unit: Some(CompilationUnit::Library),
            keywords: Some("1800-2017".parse().unwrap()),
            default_timescale: Some("1ns/1ps".parse().unwrap()),
            encoding: Some(Encoding::Latin1),
            sv_libraries: None,
        };

        // A library without keys of its own has those of the project.
        assert_eq!(project.for_library(&Options::default()), project);

        let library = Options {
            vhdl_defines: vhdl_defines(&[("board", Some("b")), ("debug", None), ("unknown", None)]),
            include_dirs: Some(vec![IncludeDir::new("library")]),
            defines: BTreeMap::from([
                ("WIDTH".to_owned(), Define::text("16")),
                ("DEBUG".to_owned(), Define::Removed),
                ("UNKNOWN".to_owned(), Define::Removed),
                ("NEW".to_owned(), Define::text("")),
            ]),
            keywords: Some("1364-2005".parse().unwrap()),
            default_timescale: Some("10ns/10ps".parse().unwrap()),
            sv_libraries: Some(vec!["other".to_owned()]),
            ..Options::default()
        };
        assert_eq!(
            project.for_library(&library),
            Options {
                relaxed: true,
                max_nesting_depth: Some(200),
                psl_comments: Some(true),
                vhdl_defines: vhdl_defines(&[("board", Some("b")), ("keep", Some("1"))]),
                include_dirs: Some(vec![IncludeDir::new("library")]),
                defines: BTreeMap::from([
                    ("WIDTH".to_owned(), Define::text("16")),
                    ("KEEP".to_owned(), Define::text("1")),
                    ("NEW".to_owned(), Define::text("")),
                ]),
                compilation_unit: Some(CompilationUnit::Library),
                keywords: Some("1364-2005".parse().unwrap()),
                default_timescale: Some("10ns/10ps".parse().unwrap()),
                encoding: Some(Encoding::Latin1),
                sv_libraries: Some(vec!["other".to_owned()]),
            }
        );

        // `psl_comments` of a library overrides the project's.
        let off = Options {
            psl_comments: Some(false),
            ..Options::default()
        };
        assert_eq!(project.for_library(&off).psl_comments, Some(false));
        assert_eq!(
            Options::default().for_library(&every_key()).psl_comments,
            Some(true)
        );

        // `relaxed` and `max_nesting_depth` always come from the project.
        assert!(!Options::default().for_library(&relaxed()).relaxed);
        assert_eq!(
            Options::default()
                .for_library(&every_key())
                .max_nesting_depth,
            None
        );
    }

    #[test]
    fn without_sv_keys_keeps_the_vhdl_keys() {
        assert_eq!(
            every_key().without_sv_keys(),
            Options {
                relaxed: true,
                max_nesting_depth: Some(1000),
                psl_comments: Some(true),
                vhdl_defines: every_key().vhdl_defines,
                encoding: Some(Encoding::Latin1),
                ..Options::default()
            }
        );
        assert_eq!(
            every_key().without_sv_keys().analyze_args(),
            [
                "--relaxed",
                "--max-nesting-depth=1000",
                "--psl-comments",
                "--vhdl-define=board=a b",
                "--encoding=latin-1"
            ]
        );
    }

    #[test]
    fn keyword_versions_parse() {
        for version in KEYWORD_VERSIONS {
            assert_eq!(version.parse::<KeywordVersion>().unwrap().text(), version);
        }
        assert_eq!(
            "1800-2020".parse::<KeywordVersion>(),
            Err(UnknownKeywordVersion("1800-2020".to_owned()))
        );
    }

    #[test]
    fn time_scales_parse_and_normalize() {
        for (text, normalized) in [
            ("1ns/1ps", "1ns/1ps"),
            ("1 ns / 1 ps", "1ns/1ps"),
            (" 100us/10fs ", "100us/10fs"),
            ("10ms/10ms", "10ms/10ms"),
            ("1s/1fs", "1s/1fs"),
            ("100ps/1ps", "100ps/1ps"),
        ] {
            assert_eq!(
                text.parse::<TimeScale>().unwrap().to_string(),
                normalized,
                "{text}"
            );
        }
        for invalid in [
            "",
            "1ns",
            "1ns/",
            "/1ns",
            "2ns/1ns",
            "1000ps/1ps",
            "1.0ns/1ps",
            "1ns/1us",
            "10ns/100ns",
            "1 0ns/1ns",
            "1NS/1ps",
            "1ns/1ps/1fs",
            "1min/1s",
        ] {
            assert_eq!(
                invalid.parse::<TimeScale>(),
                Err(InvalidTimeScale(invalid.to_owned())),
                "{invalid}"
            );
        }
    }

    #[test]
    fn builder_adds_libraries_in_order() {
        let mut spec = ProjectSpec::new();
        spec.add_library("b", ["b/*.vhd"])
            .add_library("a", ["a/*.vhd"])
            .add_external_library("ext", "/ext")
            .add_feature(Feature::Random);
        let names: Vec<_> = spec.libraries.iter().map(LibrarySpec::name).collect();
        assert_eq!(names, ["b", "a", "ext"]);
        assert!(spec.features.contains(&Feature::Random));
        assert_eq!(spec.vhdl_standard, VhdlStandard::Vhdl2008);
    }
}
