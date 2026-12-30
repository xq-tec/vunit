// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Discovery of testbenches and their tests, and of the testcases to run.
//!
//! A *testbench* is an entity with a generic `runner_cfg`, or a module (or macromodule) with a
//! parameter `runner_cfg`, which the macro `` `TEST_SUITE `` of `vunit_defines.svh` declares.
//! Each of its tests is run in one or more [configurations](crate::configuration), and each
//! combination of a test and a configuration is a [`Testcase`].
//! A testbench without explicit tests has one *implicit test*.
//!
//! Discovery has two steps:
//!
//! - When a source file is parsed, the VHDL parser and the SystemVerilog scanner record its test
//!   markers in a [`TestScan`].
//! - [`discover`] works on these parse results, and doesn't read files. It finds the testbenches of
//!   a [`Project`], takes the tests and attributes from the file of the architecture or module, and
//!   applies the [`TestConfigSpec`]s of the project to them.
//!
//! This is a port of `test/bench.py`, `test/bench_list.py`, and the naming in `test/suites.py`.
//! Names in parentheses in the comments below, such as `_find_tests`, are those of the ported
//! Python code.
//!
//! # Differences from VUnit
//!
//! - Problems are reported as diagnostics. A testbench with errors, such as duplicate tests,
//!   invalid attributes, or several architectures, is skipped, and the others still run.
//! - Every test runs in a simulation of its own. `run_all_in_same_sim` is accepted and ignored.
//! - Testcase names keep the case of the entity declaration, whereas VUnit converts them to
//!   lowercase.
//! - Test names that differ only in case cause a warning, because testcase patterns can't tell them
//!   apart.
//! - For the same reason, a module that has the name of an entity testbench in its library is an
//!   error, and isn't run.
//! - An interface or program with a parameter `runner_cfg` causes a warning, because only modules
//!   can be testbenches.
//! - A VHDL configuration for a module testbench causes a warning, and is ignored.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::LazyLock;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use regex::bytes::Regex;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use serde::Deserialize;
use serde::Serialize;

use crate::configuration::Configuration;
use crate::configuration::ConfigurationError;
use crate::configuration::ConfigurationSet;
use crate::configuration::FAIL_ON_WARNING;
use crate::configuration::RUN_ALL_IN_SAME_SIM;
use crate::configuration::TestbenchInfo;
use crate::configuration::is_user_attribute;
use crate::diagnostics::Diagnostic;
use crate::diagnostics::LineIndex;
use crate::diagnostics::Position;
use crate::diagnostics::Range;
use crate::diagnostics::Severity;
use crate::project::FileId;
use crate::project::LibraryId;
use crate::project::Project;
use crate::spec::AssertLevel;
use crate::spec::SimOptions;
use crate::spec::TestConfigSpec;
use crate::verilog_parser::SvDefinition;
use crate::verilog_parser::SvDefinitionKind;
use crate::vhdl_parser::NO_FLAGS;
use crate::vhdl_parser::VhdlEntity;
use crate::vhdl_parser::latin1;
use crate::vhdl_parser::python_regex;
use crate::vhdl_standard::VhdlStandard;

#[cfg(test)]
mod tests;

/// A test in a configuration, as clients see it.
///
/// It is the unit that clients select and run.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Testcase {
    /// The full name, `library.testbench[.configuration].test`.
    ///
    /// For a testbench without explicit tests, it is `library.testbench.configuration`, or
    /// `library.testbench.all` in the default configuration.
    pub name: String,
    /// The absolute path of the file that contains the test.
    pub file: Utf8PathBuf,
    /// The location of the test name in `run("…")` or `` `TEST_CASE("…") ``.
    ///
    /// For a testbench without explicit tests, it is the location of the marker of the test suite,
    /// `test_runner_setup` or `` `TEST_SUITE ``.
    pub range: Range,
    /// The names of the user attributes of the test and its configuration, sorted.
    pub attributes: Vec<String>,
}

// -------------------------------------------------------------------------------------------------
// Scanning
// -------------------------------------------------------------------------------------------------

/// The test markers of a VHDL, SystemVerilog, or Verilog file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestScan {
    /// The explicit tests, `run("…")` or `` `TEST_CASE("…") ``, in file order.
    pub tests: Vec<ScannedTest>,
    /// The first call of `test_runner_setup`, or the first `` `TEST_SUITE ``.
    ///
    /// An implicit test has the location of this marker.
    pub suite: Option<ScannedTest>,
    /// The attributes: first every legacy `vunit_pragma`, and then every `vunit:` attribute.
    pub attributes: Vec<ScannedAttribute>,
}

/// A test, or the marker of a test suite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedTest {
    /// The name of the test, or the marker of the test suite as written.
    pub name: String,
    /// The byte offset of the name.
    pub offset: usize,
    /// The location of the name.
    pub range: Range,
}

/// An attribute in a comment: `-- vunit: name` or the legacy `vunit_pragma name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedAttribute {
    /// The attribute name, which starts with `.` for a user attribute.
    pub name: String,
    /// Whether this is a legacy `vunit_pragma`, which always applies to the whole file.
    pub legacy: bool,
    /// The byte offset of the name.
    pub offset: usize,
    /// The location of the name.
    pub range: Range,
}

/// The first character of a file.
const FILE_START: Range = Range {
    start: Position::new(1, 1),
    end: Position::new(1, 1),
};

static TEST_CASE_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r#"(\s|\()+run\s*\(\s*"(?P<name>.*?)"\s*\)"#, NO_FLAGS));

static TEST_SUITE_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"(?P<name>test_runner_setup)\s*\(", NO_FLAGS));

static ATTRIBUTE_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"vunit:\s*(?P<name>\.?[a-zA-Z0-9_\-]+)", NO_FLAGS));

static PRAGMA_LEGACY_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"vunit_pragma\s+(?P<name>[a-zA-Z0-9_\-]+)", NO_FLAGS));

/// Matches a test in SystemVerilog (`_RE_VERILOG_TEST_CASE`); it is case-sensitive, as in VUnit.
static SV_TEST_CASE_RE: LazyLock<Regex> =
    LazyLock::new(|| sv_regex(r#"`TEST_CASE\s*\(\s*"(?P<name>.*?)"\s*\)"#, false));

/// Matches the marker of a test suite in SystemVerilog (`_RE_VERILOG_TEST_SUITE`).
///
/// The group `name`, from which [`scan_markers`] takes the location, contains the whole marker.
static SV_TEST_SUITE_RE: LazyLock<Regex> =
    LazyLock::new(|| sv_regex(r"(?P<name>`TEST_SUITE)\b", false));

/// Matches line and block comments (`VERILOG_REMOVE_COMMENT_RE`), even those in string literals.
static SV_COMMENT_RE: LazyLock<Regex> = LazyLock::new(|| sv_regex(r"(//[^\n]*)|(/\*.*?\*/)", true));

/// Compiles a case-sensitive regular expression for bytes.
///
/// `dot_all` says whether `.` also matches line breaks.
#[expect(
    clippy::unwrap_used,
    reason = "the patterns are constants; a broken one fails every test"
)]
fn sv_regex(pattern: &str, dot_all: bool) -> Regex {
    regex::bytes::RegexBuilder::new(pattern)
        .unicode(false)
        .dot_matches_new_line(dot_all)
        .build()
        .unwrap()
}

/// Scans a VHDL file for tests (`_find_tests`) and attributes (`_find_attributes`).
///
/// `code` is `source` with its comments replaced by spaces.
/// Tests are searched in `code`, but attributes in `source`, because they are written in comments.
pub(crate) fn scan_tests(source: &[u8], code: &[u8], lines: &LineIndex<'_>) -> TestScan {
    scan_markers(source, code, lines, (&TEST_CASE_RE, &TEST_SUITE_RE), latin1)
}

/// Scans a SystemVerilog or Verilog file for tests and attributes.
///
/// Tests are searched in `source` without its comments, and attributes in the whole of `source`.
/// Test names are decoded as UTF-8, like the string literals that `vunit_pkg` compares them with.
pub(crate) fn scan_sv_tests(source: &[u8], lines: &LineIndex<'_>) -> TestScan {
    let mut code = source.to_vec();
    for found in SV_COMMENT_RE.find_iter(source) {
        for byte in &mut code[found.range()] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    }
    scan_markers(
        source,
        &code,
        lines,
        (&SV_TEST_CASE_RE, &SV_TEST_SUITE_RE),
        |bytes| String::from_utf8_lossy(bytes).into_owned(),
    )
}

/// Scans `code` for tests and the first test suite, and `source` for attributes.
///
/// `decode` converts the bytes of a name to text.
fn scan_markers(
    source: &[u8],
    code: &[u8],
    lines: &LineIndex<'_>,
    (test_case, test_suite): (&Regex, &Regex),
    decode: fn(&[u8]) -> String,
) -> TestScan {
    let scanned = |captures: &regex::bytes::Captures<'_>| {
        captures.name("name").map(|name| ScannedTest {
            name: decode(name.as_bytes()),
            offset: name.start(),
            range: lines.range(name.range()),
        })
    };
    let tests = test_case
        .captures_iter(code)
        .filter_map(|captures| scanned(&captures))
        .collect();
    let suite = test_suite
        .captures(code)
        .and_then(|captures| scanned(&captures));
    let mut attributes = Vec::new();
    for (regex, legacy) in [(&*PRAGMA_LEGACY_RE, true), (&*ATTRIBUTE_RE, false)] {
        attributes.extend(regex.captures_iter(source).filter_map(|captures| {
            scanned(&captures).map(|found| ScannedAttribute {
                name: found.name,
                legacy,
                offset: found.offset,
                range: found.range,
            })
        }));
    }
    TestScan {
        tests,
        suite,
        attributes,
    }
}

// -------------------------------------------------------------------------------------------------
// Tests of a testbench
// -------------------------------------------------------------------------------------------------

/// A test of a testbench, with the attributes that belong to it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BenchTest {
    /// The name; `None` for the implicit test.
    name: Option<String>,
    range: Range,
    /// The names of its user attributes.
    attributes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BenchTests {
    /// The explicit tests, or the implicit one.
    tests: Vec<BenchTest>,
    fail_on_warning: bool,
}

/// Finds out to which test each attribute belongs, and checks tests and attributes.
///
/// Returns `None` if there are errors, which are added to `diagnostics`.
/// `suite` is the marker of a test suite in the language of the file, for the warning about a file
/// without tests.
/// This is `_find_tests_and_attributes` and `TestBench.scan_tests_from_file` of VUnit.
fn bench_tests(
    scan: &TestScan,
    file: &Utf8Path,
    suite: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<BenchTests> {
    let errors_before = count_errors(diagnostics);
    let report = |sink: &mut Vec<Diagnostic>, diagnostic: Diagnostic, range| {
        sink.push(diagnostic.in_file(file).at(Some(range)));
    };

    for attribute in &scan.attributes {
        if !is_user_attribute(&attribute.name) && !is_builtin_attribute(&attribute.name) {
            report(
                diagnostics,
                Diagnostic::error(format!("invalid attribute '{}'", attribute.name)),
                attribute.range,
            );
        }
    }

    check_duplicate_tests(&scan.tests, file, diagnostics);

    // These are in file order.
    let mut tests: Vec<LocatedTest<'_>> = if scan.tests.is_empty() {
        let (offset, range) = scan.suite.as_ref().map_or_else(
            || {
                report(
                    diagnostics,
                    Diagnostic::warning(format!("found no tests or test suite ({suite})")),
                    FILE_START,
                );
                (0, FILE_START)
            },
            |suite| (suite.offset, suite.range),
        );
        vec![LocatedTest {
            offset,
            test: BenchTest {
                name: None,
                range,
                attributes: Vec::new(),
            },
            attributes: Vec::new(),
        }]
    } else {
        scan.tests
            .iter()
            .map(|test| LocatedTest {
                offset: test.offset,
                test: BenchTest {
                    name: Some(test.name.clone()),
                    range: test.range,
                    attributes: Vec::new(),
                },
                attributes: Vec::new(),
            })
            .collect()
    };

    // An attribute belongs to the closest test before it, or is global if there is none.
    // Legacy pragmas are always global.
    let mut global = Vec::new();
    for attribute in &scan.attributes {
        let index = tests.partition_point(|test| test.offset <= attribute.offset);
        match index.checked_sub(1) {
            Some(test_index) if !attribute.legacy => tests[test_index].attributes.push(attribute),
            _ => global.push(attribute),
        }
    }

    for located in &tests {
        check_duplicate_attributes(&located.attributes, Some(&located.test), file, diagnostics);
    }
    check_duplicate_attributes(&global, None, file, diagnostics);

    let mut fail_on_warning = false;
    for attribute in &global {
        if is_user_attribute(&attribute.name) {
            report(
                diagnostics,
                Diagnostic::error(format!(
                    "file global attributes are not yet supported: {}",
                    attribute.name
                )),
                attribute.range,
            );
        } else if attribute.name == FAIL_ON_WARNING {
            fail_on_warning = true;
        }
    }
    for LocatedTest {
        test, attributes, ..
    } in &mut tests
    {
        for attribute in attributes.iter() {
            if is_builtin_attribute(&attribute.name) {
                report(
                    diagnostics,
                    Diagnostic::error(format!(
                        "attribute {} is global and can't be associated with {}",
                        attribute.name,
                        describe_test(test)
                    )),
                    attribute.range,
                );
            } else if is_user_attribute(&attribute.name) {
                test.attributes.push(attribute.name.clone());
            }
        }
    }

    (count_errors(diagnostics) == errors_before).then(|| BenchTests {
        tests: tests.into_iter().map(|located| located.test).collect(),
        fail_on_warning,
    })
}

/// A test in a file, with its position and the attributes that belong to it.
struct LocatedTest<'scan> {
    /// The byte offset of the test in the file.
    offset: usize,
    test: BenchTest,
    attributes: Vec<&'scan ScannedAttribute>,
}

fn is_builtin_attribute(name: &str) -> bool {
    name == FAIL_ON_WARNING || name == RUN_ALL_IN_SAME_SIM
}

fn count_errors(diagnostics: &[Diagnostic]) -> usize {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Error)
        .count()
}

fn describe_test(test: &BenchTest) -> String {
    test.name.as_ref().map_or_else(
        || "the implicit test".to_owned(),
        |name| format!("test '{name}'"),
    )
}

/// Reports tests with the same name (`_check_duplicate_tests`), and warns about test names that
/// differ only in case.
fn check_duplicate_tests(
    tests: &[ScannedTest],
    file: &Utf8Path,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut known: FxHashMap<&str, &ScannedTest> = FxHashMap::default();
    let mut known_lowercase: FxHashMap<String, &ScannedTest> = FxHashMap::default();
    for test in tests {
        if let Some(previous) = known.get(test.name.as_str()) {
            diagnostics.push(
                Diagnostic::error(format!(
                    "duplicate test \"{}\", previously defined on line {}",
                    test.name, previous.range.start.line
                ))
                .in_file(file)
                .at(Some(test.range)),
            );
            continue;
        }
        known.insert(&test.name, test);
        let lowercase = test.name.to_ascii_lowercase();
        if let Some(previous) = known_lowercase.get(&lowercase) {
            diagnostics.push(
                Diagnostic::warning(format!(
                    "test \"{}\" differs from test \"{}\" on line {} only in case; testcase \
                     patterns can't tell them apart",
                    test.name, previous.name, previous.range.start.line
                ))
                .in_file(file)
                .at(Some(test.range)),
            );
        } else {
            known_lowercase.insert(lowercase, test);
        }
    }
}

/// Reports attributes that `test`, or the file if it is `None`, has more than once
/// (`_check_duplicates`).
fn check_duplicate_attributes(
    attributes: &[&ScannedAttribute],
    test: Option<&BenchTest>,
    file: &Utf8Path,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut previous: FxHashMap<&str, &ScannedAttribute> = FxHashMap::default();
    for &attribute in attributes {
        if let Some(earlier) = previous.get(attribute.name.as_str()) {
            let of = test.map_or_else(String::new, |test| format!(" of {}", describe_test(test)));
            diagnostics.push(
                Diagnostic::error(format!(
                    "duplicate attribute {}{of}, previously defined on line {}",
                    attribute.name, earlier.range.start.line
                ))
                .in_file(file)
                .at(Some(attribute.range)),
            );
        } else {
            previous.insert(&attribute.name, attribute);
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Testbenches and testcases
// -------------------------------------------------------------------------------------------------

/// A testbench: an entity with exactly one architecture and a generic `runner_cfg`, or a module
/// with a parameter `runner_cfg`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Testbench {
    /// The library of the testbench.
    pub library: LibraryId,
    /// The library name, in the case in which it was defined.
    pub library_name: String,
    /// The entity or module name, as declared.
    pub name: String,
    /// The design unit.
    pub unit: TestbenchUnit,
    /// The names of the generics or parameters, in lowercase.
    pub generic_names: Vec<String>,
}

/// The design unit of a [`Testbench`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestbenchUnit {
    /// A VHDL entity and its architecture.
    Entity {
        /// The file with the entity declaration.
        entity_file: FileId,
        /// The architecture name, in lowercase.
        architecture: String,
        /// The file with the architecture, which contains the tests.
        architecture_file: FileId,
        /// The VHDL standard of the file with the entity.
        vhdl_standard: VhdlStandard,
    },
    /// A SystemVerilog or Verilog module or macromodule.
    Module {
        /// The file with the module, which contains the tests.
        file: FileId,
        /// The names of the parameters that are declared as `parameter string NAME`.
        ///
        /// Their values are passed as string literals.
        string_parameters: Vec<String>,
    },
}

impl Testbench {
    /// Returns the files of the testbench: those of the entity and architecture, or that of the
    /// module.
    pub fn files(&self) -> Vec<FileId> {
        match self.unit {
            TestbenchUnit::Entity {
                entity_file,
                architecture_file,
                ..
            } => vec![entity_file, architecture_file],
            TestbenchUnit::Module { file, .. } => vec![file],
        }
    }

    /// Returns whether the testbench is a module.
    pub const fn is_module(&self) -> bool {
        matches!(self.unit, TestbenchUnit::Module { .. })
    }
}

/// One simulation run: a test of a testbench in one configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestRun {
    /// The testcase, as clients see it.
    pub testcase: Testcase,
    /// The index of the testbench in [`Discovery::testbenches`].
    pub testbench: usize,
    /// The test name, or `None` for a testbench without explicit tests.
    pub test: Option<String>,
    /// The configuration to run the test in.
    pub configuration: Configuration,
}

/// The testbenches and testcases of a project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Discovery {
    /// The testbenches, grouped by library in project order.
    pub testbenches: Vec<Testbench>,
    /// All runs, ordered by testbench, then by test, and then by configuration.
    pub runs: Vec<TestRun>,
    /// Problems with testbenches, tests, and attributes.
    pub project_diagnostics: Vec<Diagnostic>,
    /// Problems with test configurations.
    pub config_diagnostics: Vec<Diagnostic>,
}

impl Discovery {
    /// Returns the testcases in the order of [`runs`](Self::runs).
    pub fn testcases(&self) -> Vec<Testcase> {
        self.runs.iter().map(|run| run.testcase.clone()).collect()
    }

    /// Returns the run of the testcase `name`.
    pub fn run(&self, name: &str) -> Option<&TestRun> {
        self.runs.iter().find(|run| run.testcase.name == name)
    }
}

const TB_PATTERN: &str = "^(tb_.*)|(.*_tb)$";

/// Returns whether `name` matches [`TB_PATTERN`], ignoring case.
fn has_tb_name(name: &str) -> bool {
    let lowercase = name.to_ascii_lowercase();
    lowercase.starts_with("tb_") || lowercase.ends_with("_tb")
}

/// The kind of a design unit that may be a testbench, which determines the words in messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitWords {
    /// A VHDL entity, with generics.
    Entity,
    /// A SystemVerilog or Verilog module, with parameters.
    Module,
}

impl UnitWords {
    /// Returns the word for the unit: `entity` or `module`.
    const fn kind(self) -> &'static str {
        match self {
            Self::Entity => "entity",
            Self::Module => "module",
        }
    }

    /// Returns the word for its generics: `generic` or `parameter`.
    const fn generic(self) -> &'static str {
        match self {
            Self::Entity => "generic",
            Self::Module => "parameter",
        }
    }
}

/// Returns whether an entity or module is a testbench, which is the case if it has `runner_cfg`
/// (`tb_filter`).
///
/// If `name` suggests the opposite, a warning at `range` is added to `diagnostics`.
fn tb_filter(
    words: UnitWords,
    name: &str,
    has_runner_cfg: bool,
    file: &Utf8Path,
    range: Option<Range>,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    let (kind, generic) = (words.kind(), words.generic());
    let message = match (has_runner_cfg, has_tb_name(name)) {
        (false, true) => Some(format!(
            "{kind} {name} matches the testbench name pattern {TB_PATTERN} but has no {generic} \
             runner_cfg and will therefore not be run"
        )),
        (true, false) => Some(format!(
            "{kind} {name} has a {generic} runner_cfg, but its name doesn't match the testbench \
             name pattern {TB_PATTERN}"
        )),
        _ => None,
    };
    if let Some(message) = message {
        diagnostics.push(Diagnostic::warning(message).in_file(file).at(range));
    }
    has_runner_cfg
}

/// Returns the [`TestbenchInfo`] of `testbench`, which is declared in the file `declaration_path`.
fn testbench_info<'a>(
    testbench: &'a Testbench,
    declaration_path: &'a Utf8Path,
) -> TestbenchInfo<'a> {
    let words = if testbench.is_module() {
        UnitWords::Module
    } else {
        UnitWords::Entity
    };
    TestbenchInfo {
        library: &testbench.library_name,
        name: &testbench.name,
        kind: words.kind(),
        generic_word: words.generic(),
        generic_names: &testbench.generic_names,
        file: declaration_path,
    }
}

/// A testbench whose configurations are still being built.
struct BenchState {
    testbench: Testbench,
    /// The file of the entity or module declaration.
    declaration_path: Utf8PathBuf,
    /// The file with the tests, which is that of the architecture or module.
    tests_path: Utf8PathBuf,
    tests: Vec<BenchTest>,
    /// One set per test.
    configurations: Vec<ConfigurationSet>,
}

impl BenchState {
    fn info(&self) -> TestbenchInfo<'_> {
        testbench_info(&self.testbench, &self.declaration_path)
    }

    fn is_implicit(&self) -> bool {
        self.tests.first().is_some_and(|test| test.name.is_none())
    }
}

/// Finds the testbenches and testcases of `project`, and applies `test_configs` in order.
pub fn discover(project: &Project, test_configs: &[TestConfigSpec]) -> Discovery {
    let mut discovery = Discovery::default();
    let candidates = find_testbench_units(project, &mut discovery.project_diagnostics);

    let mut benches: Vec<BenchState> = Vec::new();
    // The lowercase names of testbenches that were skipped because of errors.
    // Their errors are already reported, so configurations for them are ignored without a warning.
    let mut skipped: FxHashSet<(LibraryId, String)> = FxHashSet::default();
    for candidate in candidates {
        let diagnostics = &mut discovery.project_diagnostics;
        let (bench, file_id, name) = match candidate {
            Candidate::Entity(file_id, entity) => (
                bench_state(project, file_id, entity, diagnostics),
                file_id,
                &entity.identifier,
            ),
            Candidate::Module(file_id, definition) => (
                module_bench_state(project, file_id, definition, diagnostics),
                file_id,
                &definition.name,
            ),
        };
        match bench {
            Some(bench) => benches.push(bench),
            None => {
                skipped.insert((project.file(file_id).library, name.to_ascii_lowercase()));
            },
        }
    }

    for spec in test_configs {
        apply_test_config(
            project,
            &mut benches,
            &skipped,
            spec,
            &mut discovery.config_diagnostics,
        );
    }

    for (index, bench) in benches.into_iter().enumerate() {
        let prefix = format!("{}.{}", bench.testbench.library_name, bench.testbench.name);
        for (test, configurations) in bench.tests.iter().zip(&bench.configurations) {
            for configuration in configurations.to_run() {
                let mut name = prefix.clone();
                if let Some(configuration_name) = &configuration.name {
                    name.push('.');
                    name.push_str(configuration_name);
                }
                match &test.name {
                    Some(test_name) => {
                        name.push('.');
                        name.push_str(test_name);
                    },
                    None if configuration.is_default() => name.push_str(".all"),
                    None => {},
                }
                let attributes: BTreeSet<String> = test
                    .attributes
                    .iter()
                    .chain(configuration.attributes.keys())
                    .cloned()
                    .collect();
                discovery.runs.push(TestRun {
                    testcase: Testcase {
                        name,
                        file: bench.tests_path.clone(),
                        range: test.range,
                        attributes: attributes.into_iter().collect(),
                    },
                    testbench: index,
                    test: test.name.clone(),
                    configuration: configuration.clone(),
                });
            }
        }
        discovery.testbenches.push(bench.testbench);
    }
    discovery
}

/// A design unit with `runner_cfg`, which becomes a testbench if it passes the checks.
#[derive(Debug, Clone, Copy)]
enum Candidate<'project> {
    /// An entity with a `runner_cfg` generic.
    Entity(FileId, &'project VhdlEntity),
    /// A module or macromodule with a `runner_cfg` parameter.
    Module(FileId, &'project SvDefinition),
}

/// Finds the entities and modules of `project` with `runner_cfg` (`TestBenchList`).
///
/// They are grouped by library in project order, and are in file order within a library.
/// If an entity or module is defined again in its library, the new definition takes the place of
/// the earlier one.
///
/// A module whose name equals that of an entity testbench in its library, ignoring case, is left
/// out with an error, because testcase names and patterns couldn't tell the two apart.
/// Interfaces and programs with `runner_cfg` are left out with a warning.
fn find_testbench_units<'project>(
    project: &'project Project,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<Candidate<'project>> {
    let mut files_by_library: FxHashMap<LibraryId, Vec<FileId>> = FxHashMap::default();
    for (file_id, file) in project.files() {
        files_by_library
            .entry(file.library)
            .or_default()
            .push(file_id);
    }

    let mut candidates = Vec::new();
    for (library_id, _) in project.libraries() {
        let start = candidates.len();
        let mut entity_positions: FxHashMap<&str, usize> = FxHashMap::default();
        let mut module_positions: FxHashMap<&str, usize> = FxHashMap::default();
        for &file_id in files_by_library.get(&library_id).into_iter().flatten() {
            let file = project.file(file_id);
            if let Some(design_file) = &file.design_file {
                for entity in &design_file.entities {
                    let has_runner_cfg = entity
                        .generics
                        .iter()
                        .any(|generic| generic.identifier == "runner_cfg");
                    if !tb_filter(
                        UnitWords::Entity,
                        &entity.declared_name,
                        has_runner_cfg,
                        &file.path,
                        Some(entity.range),
                        diagnostics,
                    ) {
                        continue;
                    }
                    let candidate = Candidate::Entity(file_id, entity);
                    place(
                        &mut candidates,
                        &mut entity_positions,
                        &entity.identifier,
                        candidate,
                    );
                }
            }
            for definition in file.sv_file.iter().flat_map(|sv_file| &sv_file.definitions) {
                let has_runner_cfg = definition
                    .parameters
                    .iter()
                    .any(|parameter| parameter.name == "runner_cfg");
                match definition.kind {
                    SvDefinitionKind::Module | SvDefinitionKind::Macromodule => {},
                    SvDefinitionKind::Interface | SvDefinitionKind::Program if has_runner_cfg => {
                        diagnostics.push(
                            Diagnostic::warning(format!(
                                "{} {} has a parameter runner_cfg, but only modules are \
                                 testbenches; it isn't run",
                                definition.kind, definition.name
                            ))
                            .in_file(&file.path)
                            .at(definition.name_location),
                        );
                        continue;
                    },
                    _ => continue,
                }
                if !tb_filter(
                    UnitWords::Module,
                    &definition.name,
                    has_runner_cfg,
                    &file.path,
                    definition.name_location,
                    diagnostics,
                ) {
                    continue;
                }
                let candidate = Candidate::Module(file_id, definition);
                place(
                    &mut candidates,
                    &mut module_positions,
                    &definition.name,
                    candidate,
                );
            }
        }

        let entity_names: FxHashSet<String> = entity_positions
            .keys()
            .map(|name| name.to_ascii_lowercase())
            .collect();
        drop_colliding_modules(
            project,
            library_id,
            &entity_names,
            &mut candidates,
            start,
            diagnostics,
        );
    }
    candidates
}

/// Removes each module with the name of an entity testbench, ignoring case, and reports an error
/// for it.
///
/// `candidates[start..]` are the candidates of `library`, and `entity_names` are the lowercase
/// names of its entity testbenches.
fn drop_colliding_modules(
    project: &Project,
    library: LibraryId,
    entity_names: &FxHashSet<String>,
    candidates: &mut Vec<Candidate<'_>>,
    start: usize,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut index = start;
    while index < candidates.len() {
        if let Candidate::Module(file_id, definition) = candidates[index]
            && entity_names.contains(&definition.name.to_ascii_lowercase())
        {
            diagnostics.push(
                Diagnostic::error(format!(
                    "module {} has the name of an entity testbench of library {}, which testcase \
                     names and patterns can't tell apart; it isn't run",
                    definition.name,
                    project.library(library).name
                ))
                .in_file(&project.file(file_id).path)
                .at(definition.name_location),
            );
            candidates.remove(index);
        } else {
            index += 1;
        }
    }
}

/// Adds `candidate` to `candidates`, or replaces the earlier candidate with the same name in its
/// place.
fn place<'project>(
    candidates: &mut Vec<Candidate<'project>>,
    positions: &mut FxHashMap<&'project str, usize>,
    name: &'project str,
    candidate: Candidate<'project>,
) {
    if let Some(&position) = positions.get(name) {
        candidates[position] = candidate;
    } else {
        positions.insert(name, candidates.len());
        candidates.push(candidate);
    }
}

/// Gives every test of `bench` the default configuration.
///
/// `fail_on_warning` says whether warnings stop the simulation.
fn default_configurations(bench: &mut BenchState, fail_on_warning: bool) {
    let mut default = Configuration::default_for(&bench.info());
    if fail_on_warning {
        default.sim_options = default.sim_options.overridden_by(&SimOptions {
            vhdl_assert_stop_level: Some(AssertLevel::Warning),
            ..SimOptions::default()
        });
    }
    bench.configurations = vec![ConfigurationSet::new(default); bench.tests.len()];
}

/// Checks the architecture of an entity testbench, and finds its tests.
///
/// Returns `None` if there are errors, which are added to `diagnostics`.
fn bench_state(
    project: &Project,
    entity_file: FileId,
    entity: &VhdlEntity,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<BenchState> {
    let file = project.file(entity_file);
    let library = project.library(file.library);
    let architectures = library.architectures(&entity.identifier);
    let error = |message: String| {
        Diagnostic::error(message)
            .in_file(&file.path)
            .at(Some(entity.range))
    };
    let (architecture, architecture_file) = match architectures {
        [single] => single.clone(),
        [] => {
            diagnostics.push(error(format!(
                "testbench '{}' has no architecture",
                entity.declared_name
            )));
            return None;
        },
        several => {
            let mut names: Vec<String> = several
                .iter()
                .map(|(name, id)| {
                    format!(
                        "{name}:{}",
                        project.file(*id).path.file_name().unwrap_or_default()
                    )
                })
                .collect();
            names.sort();
            diagnostics.push(error(format!(
                "testbench '{}' isn't allowed to have several architectures; it has {}",
                entity.declared_name,
                names.join(", ")
            )));
            return None;
        },
    };

    let architecture_path = project.file(architecture_file).path.clone();
    let scan = project
        .file(architecture_file)
        .design_file
        .as_ref()
        .map(|design_file| &design_file.tests)?;
    let bench_tests = bench_tests(scan, &architecture_path, "test_runner_setup", diagnostics)?;

    let mut bench = BenchState {
        testbench: Testbench {
            library: file.library,
            library_name: library.name.clone(),
            name: entity.declared_name.clone(),
            unit: TestbenchUnit::Entity {
                entity_file,
                architecture,
                architecture_file,
                vhdl_standard: file.vhdl_standard,
            },
            generic_names: entity
                .generics
                .iter()
                .map(|generic| generic.identifier.clone())
                .collect(),
        },
        declaration_path: file.path.clone(),
        tests_path: architecture_path,
        tests: bench_tests.tests,
        configurations: Vec::new(),
    };
    default_configurations(&mut bench, bench_tests.fail_on_warning);
    Some(bench)
}

/// Finds the tests of a module testbench in its file.
///
/// Returns `None` if there are errors, which are added to `diagnostics`.
fn module_bench_state(
    project: &Project,
    file_id: FileId,
    definition: &SvDefinition,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<BenchState> {
    let file = project.file(file_id);
    let scan = &file.sv_file.as_ref()?.tests;
    let bench_tests = bench_tests(scan, &file.path, "`TEST_SUITE", diagnostics)?;
    let mut bench = BenchState {
        testbench: Testbench {
            library: file.library,
            library_name: project.library(file.library).name.clone(),
            name: definition.name.clone(),
            unit: TestbenchUnit::Module {
                file: file_id,
                string_parameters: definition
                    .parameters
                    .iter()
                    .filter(|parameter| parameter.string)
                    .map(|parameter| parameter.name.clone())
                    .collect(),
            },
            generic_names: definition
                .parameters
                .iter()
                .map(|parameter| parameter.name.to_ascii_lowercase())
                .collect(),
        },
        declaration_path: file.path.clone(),
        tests_path: file.path.clone(),
        tests: bench_tests.tests,
        configurations: Vec::new(),
    };
    default_configurations(&mut bench, bench_tests.fail_on_warning);
    Some(bench)
}

/// Splits the configuration target `library.testbench[.test]` into its parts.
///
/// The library can be an extended identifier such as `\a.b\`, in which a `.` doesn't end the name.
/// The name of a test can also contain `.`, so it is everything after the testbench.
fn split_target(target: &str) -> Option<(&str, &str, Option<&str>)> {
    let library_end = if target.starts_with('\\') {
        // The library name ends at the first single backslash after the opening one.
        let bytes = target.as_bytes();
        let mut index = 1;
        loop {
            match bytes.get(index)? {
                b'\\' if bytes.get(index + 1) == Some(&b'\\') => index += 2,
                b'\\' => break index + 1,
                _ => index += 1,
            }
        }
    } else {
        target.find('.')?
    };
    let (library, rest) = target.split_at(library_end);
    let rest = rest.strip_prefix('.')?;
    let mut parts = rest.splitn(2, '.');
    let entity = parts.next()?;
    Some((library, entity, parts.next()))
}

/// Removes the VHDL configurations from `spec` if the target is a module.
///
/// Returns the resulting spec, and a warning for each VHDL configuration that was removed.
fn without_vhdl_configurations(
    spec: &TestConfigSpec,
    is_module: bool,
) -> (Cow<'_, TestConfigSpec>, Vec<Diagnostic>) {
    let has_any = spec.vhdl_configuration_name.is_some()
        || spec
            .configurations
            .iter()
            .any(|configuration| configuration.vhdl_configuration_name.is_some());
    if !is_module || !has_any {
        return (Cow::Borrowed(spec), Vec::new());
    }
    let mut spec = spec.clone();
    let names: Vec<String> = spec
        .vhdl_configuration_name
        .take()
        .into_iter()
        .chain(
            spec.configurations
                .iter_mut()
                .filter_map(|configuration| configuration.vhdl_configuration_name.take()),
        )
        .collect();
    let warnings = names
        .into_iter()
        .map(|name| {
            Diagnostic::warning(format!(
                "configuration target '{}': the VHDL configuration '{name}' is ignored, since the \
                 testbench is a module",
                spec.target
            ))
        })
        .collect();
    (Cow::Owned(spec), warnings)
}

/// Applies `spec` to its target, which is a testbench or a test.
///
/// The generics, simulation options, and VHDL configuration of `spec` apply to all configurations
/// that the target already has.
/// After that, the configurations in `spec` are added, each as a copy of the target's default
/// configuration.
///
/// If the target is a testbench, all of its tests get the configurations.
/// If a configuration can't be added to one of them, for example because the test already has a
/// configuration with this name, it is added to none.
fn apply_test_config(
    project: &Project,
    benches: &mut [BenchState],
    skipped: &FxHashSet<(LibraryId, String)>,
    spec: &TestConfigSpec,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let target_error = |message: &str| {
        Diagnostic::warning(format!("configuration target '{}': {message}", spec.target))
    };
    let Some((library_name, entity_name, test_name)) = split_target(&spec.target) else {
        diagnostics.push(target_error(
            "expected 'library.testbench' or 'library.testbench.test'",
        ));
        return;
    };
    let Some(library) = project.find_library(library_name) else {
        diagnostics.push(target_error("no such library"));
        return;
    };
    let name_lowercase = entity_name.to_ascii_lowercase();
    let Some(bench) = benches.iter_mut().find(|bench| {
        bench.testbench.library == library && bench.testbench.name.eq_ignore_ascii_case(entity_name)
    }) else {
        if !skipped.contains(&(library, name_lowercase)) {
            diagnostics.push(target_error("no such testbench"));
        }
        return;
    };

    let indices: Vec<usize> = match test_name {
        None => (0..bench.tests.len()).collect(),
        Some(_) if bench.is_implicit() => {
            diagnostics.push(target_error("the testbench has no explicit tests"));
            return;
        },
        Some(test_name) => {
            let Some(index) = bench
                .tests
                .iter()
                .position(|test| test.name.as_deref() == Some(test_name))
            else {
                diagnostics.push(target_error("no such test"));
                return;
            };
            vec![index]
        },
    };

    // A module has no VHDL configuration.
    let (spec, mut warnings) = without_vhdl_configurations(spec, bench.testbench.is_module());
    // This can't be `bench.info()`, because the configurations are borrowed mutably below.
    let info = testbench_info(&bench.testbench, &bench.declaration_path);
    for (name, value) in &spec.generics {
        for &index in &indices {
            if let Err(warning) = bench.configurations[index].set_generic(&info, name, value) {
                warnings.push(warning);
                break;
            }
        }
    }
    for &index in &indices {
        let set = &mut bench.configurations[index];
        set.set_sim_options(&spec.sim_options);
        if let Some(name) = &spec.vhdl_configuration_name {
            set.set_vhdl_configuration_name(name);
        }
    }
    for configuration in &spec.configurations {
        // The changed sets are applied only once the configuration was added to all tests.
        let mut updated = Vec::with_capacity(indices.len());
        let mut added_warnings = Vec::new();
        let result = indices.iter().try_for_each(|&index| {
            let mut set = bench.configurations[index].clone();
            added_warnings.extend(set.add(&info, configuration)?);
            updated.push((index, set));
            Ok::<_, ConfigurationError>(())
        });
        match result {
            Ok(()) => {
                for (index, set) in updated {
                    bench.configurations[index] = set;
                }
                warnings.extend(added_warnings);
            },
            Err(error) => diagnostics.push(Diagnostic::error(format!(
                "configuration target '{}': {error}",
                spec.target
            ))),
        }
    }
    // The same warning can come from every test of the testbench, so repeated ones are dropped.
    let mut seen = FxHashSet::default();
    diagnostics.extend(
        warnings
            .into_iter()
            .filter(|warning| seen.insert(warning.message.clone())),
    );
}
