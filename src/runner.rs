// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Running testcases, each in a simulation of its own.
//!
//! This module is a port of `test/suites.py` (`TestRun` and `encode_dict`), and of the output paths
//! in `test/runner.py`.
//! [`SimulationPlan::new`] finds the testcases that match the requested patterns, and prepares a
//! [`PlannedTest`] for each of them.
//! [`simulate`] runs these tests concurrently.
//!
//! A *test* in this module is one testcase of a simulate operation.
//! An *explicit test* is a test that the testbench names in its code, such as `run("…")`.
//! A testbench without explicit tests has one *implicit test*.
//!
//! # Running a test
//!
//! 1. The test takes its testcase lock, so that the same testcase never runs twice at the same
//!    time. A test whose lock is held by another simulation waits for it without holding up the
//!    others.
//! 2. The lease provider ends the held runner that an earlier run of the testcase may have left
//!    ([`LeaseProvider::release_held`]).
//! 3. The test gets a permit of the simulation limit, and then the lease of its threads; see
//!    [`crate::threads`]. The tests that don't have to wait for a testcase lock get their permits
//!    in the order of their names.
//! 4. The test recreates its output directory, chooses the seed, and runs the simulator
//!    (`risim-runner run`). The simulator's stdout and stderr go to `output.txt`.
//! 5. The test records its result in the [`ResultStore`].
//!
//! If the lease asks to hold the simulator ([`Lease::with_ended`]), the test finishes when the
//! simulation ends, although the simulator keeps running.
//! Its results are complete at this point.
//! After [`SimulationEvent::TestFinished`], the lease provider adopts the simulator; see [held
//! runners](crate::threads#held-runners).
//!
//! # Top and generics
//!
//! The top is the testbench's entity and architecture, its VHDL configuration, or its module.
//!
//! The generics of an entity are passed as written.
//! Of a module, `runner_cfg`, `output_path`, `tb_path`, and all parameters declared as
//! `parameter string NAME` are passed as SystemVerilog string literals ([`sv_string_literal`]), and
//! the other parameters as written.
//!
//! # Seeds
//!
//! The seed of a run is the one that the request chooses ([`SeedChoice`]), or else the simulation
//! option `seed` of the configuration, or else a new one ([`generate_seed`]).
//! It is written to the first line of `output.txt`, and is part of the result.
//!
//! [`random_seed`] derives the run option `seed` from it.
//! This option seeds SystemVerilog's `$random` and `$urandom`, and the random generators of
//! processes and objects.
//!
//! # Outcome and results
//!
//! An explicit test has passed if the file `vunit_results` records the start of the test and the
//! end of the test suite.
//! An implicit test has passed if the file records the end of the test suite.
//! A non-zero exit code turns a passed test into a failed one, except for entities in a standard
//! before VHDL-2008 ([`outcome`]).
//! A test whose simulator crashed has always failed; see [`crate::crash`].
//!
//! The [`TestResult`] also contains:
//!
//! - the duration of the last run that passed or failed, which predicts the duration of the next
//!   run
//! - the digest of a failed test, which is taken from the run summary and `output.txt`; see
//!   [`crate::digest`]. The simulator writes the run summary to `run_summary.json` at its end
//!   (`runner::summary`). After a crash, the digest contains the exit status, and says that riSim
//!   had an internal error.
//! - the wave file `wave.<format>` in the output directory, if the run options have `wave` and the
//!   file exists ([`wave_file`])
//! - the counts of the assertions and of the skipped constructs from the run summary
//!
//! A test that is canceled before it starts keeps its previous result, because its output directory
//! is unchanged.
//!
//! # Differences from upstream
//!
//! - A test that never started counts as failed, and not as skipped.
//! - There are no `pre_config` and `post_check` hooks, and there is no elaborate-only mode.
//! - A request can choose the seed `last`, which is the seed of the testcase's last result. It
//!   replaces upstream's `repeat`.
//! - A problem that prevents a simulation fails the test. It is written to the test's `output.txt`,
//!   and reported as a diagnostic. Examples are an unsupported standard, a simulator that can't be
//!   started, and an output directory that can't be created.

use std::any::Any;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::io::Write as _;
use std::num::NonZeroU32;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use rustc_hash::FxHashMap;
use tokio::sync::OwnedMutexGuard;
use tokio::sync::mpsc;
use tokio::task;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;
use tracing::Span;
use tracing::info_span;

use crate::compile;
use crate::configuration::Configuration;
use crate::configuration::directory_generic;
use crate::crash::Crash;
use crate::crash::SimulatorProcess;
use crate::diagnostics::Diagnostic;
use crate::diagnostics::Severity;
use crate::digest::DigestEnd;
use crate::digest::ReportSeverity;
use crate::digest::TestDigest;
use crate::digest::read_digest_with;
use crate::discovery::Discovery;
use crate::discovery::Testbench;
use crate::discovery::TestbenchUnit;
use crate::pattern;
use crate::pattern::Pattern;
use crate::process;
use crate::process::HeldOutcome;
use crate::process::Process;
use crate::project::Project;
use crate::simulator::CommandError;
use crate::simulator::OPT_LEVEL_KEY;
use crate::simulator::RunOptions;
use crate::simulator::SimulateArgs;
use crate::simulator::Simulator;
use crate::simulator::Top;
use crate::simulator::overlay_run_options;
use crate::simulator::sv_string_literal;
use crate::simulator::wave_file;
use crate::spans::spawn_blocking;
use crate::spec::AssertLevel;
use crate::spec::IeeeAsserts;
use crate::spec::SimOptions;
use crate::store::AssertionResults;
use crate::store::OutputLayout;
use crate::store::ResultStore;
use crate::store::SkippedResults;
use crate::store::TestCounts;
use crate::store::TestOutcome;
use crate::store::TestOutputPaths;
use crate::store::TestResult;
use crate::store::Timestamp;
use crate::sync::lock_unpoisoned;
use crate::threads::HeldRunner;
use crate::threads::Lease;
use crate::threads::LeaseEvents;
use crate::threads::LeaseProvider;
use crate::threads::SimulationLimit;
use crate::threads::SimulationPermit;
use crate::threads::ThreadState;
use crate::threads::WaitReason;
use crate::vhdl_parser::latin1;
use crate::vhdl_standard::VhdlStandard;

pub(crate) mod summary;
#[cfg(test)]
mod tests;

// -------------------------------------------------------------------------------------------------
// runner_cfg
// -------------------------------------------------------------------------------------------------

/// Doubles the commas in a test name, so that the VHDL runner doesn't split the name at them
/// (`encode_test_case`).
pub fn encode_test_case(name: &str) -> String {
    name.replace(',', ",,")
}

/// Encodes a dictionary for the dictionary parser of VUnit's VHDL code (`encode_dict`).
///
/// The entries are sorted by key, written as `key : value`, and separated by commas.
/// In keys and values, each `:` and `,` is doubled.
pub fn encode_dict<'entry>(
    entries: impl IntoIterator<Item = (&'entry str, &'entry str)>,
) -> String {
    let escape = |text: &str| text.replace(':', "::").replace(',', ",,");
    let mut entries: Vec<(&str, &str)> = entries.into_iter().collect();
    entries.sort_unstable();
    entries
        .iter()
        .map(|(key, value)| format!("{} : {}", escape(key), escape(value)))
        .collect::<Vec<_>>()
        .join(",")
}

/// The `runner_cfg` generic of a test run.
#[derive(Debug, Clone, Copy)]
pub struct RunnerCfg<'a> {
    /// The test to run, or `None` for a testbench without explicit tests.
    pub test: Option<&'a str>,
    /// The test output directory.
    pub output_path: &'a Utf8Path,
    /// The seed.
    pub seed: &'a str,
    /// The directory of the testbench file.
    pub tb_path: &'a Utf8Path,
}

impl RunnerCfg<'_> {
    /// Encodes the configuration as `TestRun._simulate` does.
    pub fn encode(&self) -> String {
        let enabled = self.test.map(encode_test_case).unwrap_or_default();
        let output_path = directory_generic(self.output_path);
        let tb_path = directory_generic(self.tb_path);
        encode_dict([
            ("enabled_test_cases", enabled.as_str()),
            ("use_color", "false"),
            ("output path", output_path.as_str()),
            ("active python runner", "true"),
            ("tb path", tb_path.as_str()),
            ("seed", self.seed),
        ])
    }
}

/// Generates a random seed of 16 hex digits.
pub fn generate_seed() -> String {
    format!("{:016x}", rand::random::<u64>())
}

/// Returns the run option `seed` for a run with the seed `seed`.
///
/// It consists of the low 32 bits of `fnv_1a_64(seed & "$random")`.
/// The integer that `get_seed(runner_cfg, "$random")` of VUnit's `run.vhd` returns has the same
/// bits.
pub fn random_seed(seed: &str) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the seed is the low 32 bits of the hash"
    )]
    let low = fnv_1a_64(&format!("{seed}$random")) as u32;
    low
}

/// Returns the 64-bit FNV-1a hash of the Latin-1 codes of `text`, as `fnv_1a_64` in `run.vhd` does.
///
/// Of a character outside Latin-1, only the low 8 bits of its code count.
fn fnv_1a_64(text: &str) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    text.chars().fold(OFFSET_BASIS, |hash, character| {
        let code = u32::from(character) & 0xff;
        (hash ^ u64::from(code)).wrapping_mul(PRIME)
    })
}

// -------------------------------------------------------------------------------------------------
// Results
// -------------------------------------------------------------------------------------------------

/// Returns `true` if the contents of `vunit_results` show that the test passed
/// (`_read_test_results`).
///
/// An explicit test has passed if it started and the test suite completed.
/// This is sufficient because no other test is enabled in the simulation, so none can start after
/// it.
/// A testbench without explicit tests has passed if the test suite completed.
/// The exit code isn't considered here; see [`outcome`].
pub fn results_show_pass(results: &str, test: Option<&str>) -> bool {
    let mut started = false;
    let mut suite_done = false;
    for line in results.lines() {
        if let Some(name) = line.strip_prefix("test_start:") {
            started |= test == Some(name);
        } else if line.starts_with("test_suite_done") {
            suite_done = true;
        }
    }
    suite_done && (started || test.is_none())
}

/// Returns the outcome of a finished simulation (`_check_results`).
///
/// A non-zero exit code fails a test whose results show a pass, but not if `standard` is older than
/// VHDL-2008.
/// `standard` is `None` for a module.
pub fn outcome(
    results_pass: bool,
    exit_success: bool,
    standard: Option<VhdlStandard>,
) -> TestOutcome {
    let valid_exit_code = standard.is_none_or(|standard| standard >= VhdlStandard::Vhdl2008);
    if results_pass && (exit_success || !valid_exit_code) {
        TestOutcome::Passed
    } else {
        TestOutcome::Failed
    }
}

// -------------------------------------------------------------------------------------------------
// Planning
// -------------------------------------------------------------------------------------------------

/// A request to run the testcases matching `pattern`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SimulationRequest {
    /// The testcase pattern (`fnmatch`, case-insensitive).
    pub pattern: String,
    /// Whether to start the simulations paused, for a waveform viewer.
    pub gui: bool,
    /// The run options of the request, such as the optimizations that a GUI chooses.
    ///
    /// They override the options of the configuration by the layer rule of [`overlay_run_options`].
    /// The caller must make sure that they don't set a key of
    /// [`SIMULATION_KEYS`](crate::simulator::SIMULATION_KEYS).
    pub options: RunOptions,
    /// How to choose the seed of every run of the request.
    ///
    /// With `None`, it is the simulation option `seed` of the configuration, or else a new one for
    /// each run.
    pub seed: Option<SeedChoice>,
}

/// The seed that a request chooses for its runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedChoice {
    /// The seed of the testcase's last result.
    ///
    /// If there is none, the seed is chosen as for a request without a choice.
    Last,
    /// This seed.
    Value(String),
}

/// The input from which a simulation plan is made.
#[derive(Debug, Clone, Copy)]
pub struct SimulationInput<'a> {
    /// The output directory.
    pub layout: &'a OutputLayout,
    /// The project.
    pub project: &'a Project,
    /// The testcases of the project.
    pub discovery: &'a Discovery,
    /// The project's simulation options, which those of a configuration override.
    pub sim_options: &'a SimOptions,
}

/// A testcase ready to run.
#[derive(Debug, Clone)]
pub struct PlannedTest {
    /// The testcase name.
    pub name: String,
    /// Whether to start the simulation paused.
    pub gui: bool,
    /// The output directory and its files.
    pub paths: TestOutputPaths,
    /// The test name, or `None` for a testbench without explicit tests.
    test: Option<String>,
    /// The standard of a VHDL testbench; `None` for a module.
    vhdl_standard: Option<VhdlStandard>,
    /// The names of the module's parameters that are declared as `parameter string NAME`.
    string_parameters: Vec<String>,
    library: String,
    library_dir: Utf8PathBuf,
    library_dirs: Arc<[Utf8PathBuf]>,
    top: Top,
    /// The configuration's generics, without `runner_cfg`.
    generics: BTreeMap<String, String>,
    /// Whether the testbench has a generic `output_path` that the configuration doesn't set.
    fill_output_path: bool,
    tb_path: Utf8PathBuf,
    run_options: RunOptions,
    assert_level: AssertLevel,
    ieee_asserts: IeeeAsserts,
    /// The configuration's `seed` simulation option.
    seed: Option<String>,
    /// The seed choice of the request to which the test belongs.
    seed_choice: Option<SeedChoice>,
}

/// The seed of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawnSeed {
    /// The seed.
    pub value: String,
    /// Whether the request chose the seed of the last result, but no such seed is stored.
    ///
    /// The seed is then the one that the run gets without a choice.
    pub missing_last: bool,
}

impl PlannedTest {
    /// Returns the seed of a run by the rules of [`SeedChoice`] and [`SimulationRequest::seed`].
    ///
    /// `last` reads the seed of the testcase's last result.
    /// It is called only for [`SeedChoice::Last`].
    pub fn seed(&self, last: impl FnOnce() -> Option<String>) -> DrawnSeed {
        let mut missing_last = false;
        let chosen = match &self.seed_choice {
            Some(SeedChoice::Value(value)) => Some(value.clone()),
            Some(SeedChoice::Last) => {
                let seed = last();
                missing_last = seed.is_none();
                seed
            },
            None => None,
        };
        let value = chosen
            .or_else(|| self.seed.clone())
            .unwrap_or_else(generate_seed);
        DrawnSeed {
            value,
            missing_last,
        }
    }

    /// Returns the generics of a run with the seed `seed`, as the command line contains them.
    ///
    /// They include `runner_cfg` and `output_path`.
    ///
    /// For a module, `runner_cfg`, `output_path`, `tb_path`, and the parameters declared as
    /// `parameter string NAME` are SystemVerilog string literals ([`sv_string_literal`]).
    /// Their names are compared regardless of case.
    pub fn generics(&self, seed: &str) -> BTreeMap<String, String> {
        let mut generics = self.generics.clone();
        if self.fill_output_path {
            generics.insert("output_path".to_owned(), directory_generic(&self.paths.dir));
        }
        let runner_cfg = RunnerCfg {
            test: self.test.as_deref(),
            output_path: &self.paths.dir,
            seed,
            tb_path: &self.tb_path,
        };
        generics.insert("runner_cfg".to_owned(), runner_cfg.encode());
        if self.vhdl_standard.is_none() {
            let is_string = |name: &str| {
                ["runner_cfg", "output_path", "tb_path"]
                    .iter()
                    .copied()
                    .chain(self.string_parameters.iter().map(String::as_str))
                    .any(|string| string.eq_ignore_ascii_case(name))
            };
            for (name, value) in &mut generics {
                if is_string(name) {
                    *value = sv_string_literal(value);
                }
            }
        }
        generics
    }

    /// Returns the command line of a run with the seed `seed`.
    ///
    /// `run_defaults` are the run options that apply unless the configuration or the request sets
    /// others.
    ///
    /// # Errors
    ///
    /// Fails if the simulator doesn't support the standard of the testbench, or if the run options
    /// of the configuration or the request set a key of the simulation; see
    /// [`Simulator::simulate_command`].
    pub fn command(
        &self,
        simulator: &Simulator,
        seed: &str,
        run_defaults: &RunOptions,
    ) -> Result<Vec<String>, CommandError> {
        self.command_with(simulator, seed, run_defaults, &RunOptions::new())
    }

    /// Returns the same command line as [`Self::command`], with the run options of a lease in
    /// addition.
    ///
    /// `lease_options` override all other run options.
    ///
    /// # Errors
    ///
    /// Fails for the same reasons as [`Self::command`].
    pub fn command_with(
        &self,
        simulator: &Simulator,
        seed: &str,
        run_defaults: &RunOptions,
        lease_options: &RunOptions,
    ) -> Result<Vec<String>, CommandError> {
        let generics = self.generics(seed);
        simulator.simulate_command(&SimulateArgs {
            vhdl_standard: self.vhdl_standard,
            library: &self.library,
            library_dir: &self.library_dir,
            library_dirs: &self.library_dirs,
            top: &self.top,
            run_options: &self.run_options,
            run_defaults,
            generics: &generics,
            assert_level: self.assert_level,
            ieee_asserts: self.ieee_asserts,
            wait: self.gui,
            name: &self.name,
            random_seed: random_seed(seed),
            lease_options,
            summary_path: &self.paths.summary_file,
            output_dir: &self.paths.dir,
        })
    }

    /// Returns a command line that repeats a run without a waveform viewer.
    ///
    /// This is the command line of [`Self::command`], unless the test runs in GUI mode.
    /// For a test in GUI mode, the returned command doesn't start the simulation paused, but has
    /// the same optimizations.
    fn batch_command(
        &self,
        simulator: &Simulator,
        seed: &str,
        run_defaults: &RunOptions,
    ) -> Result<Vec<String>, CommandError> {
        if !self.gui {
            return self.command(simulator, seed, run_defaults);
        }
        let mut test = self.clone();
        test.gui = false;
        let mut run_defaults = run_defaults.clone();
        // The preset `on` is the default of a paused simulation, but not of others.
        run_defaults
            .entry(OPT_LEVEL_KEY.to_owned())
            .or_insert_with(|| "on".into());
        test.command(simulator, seed, &run_defaults)
    }

    /// Returns the path of the wave file that a run writes, or `None` if the run options have no
    /// `wave`.
    ///
    /// `run_defaults` are the run options that apply unless the configuration or the request sets
    /// others.
    pub fn wave_file(&self, run_defaults: &RunOptions) -> Option<Utf8PathBuf> {
        let mut options = run_defaults.clone();
        overlay_run_options(&mut options, &self.run_options);
        wave_file(&options, &self.paths.dir)
    }

    /// Returns the outcome of a finished simulation, where `results` are the contents of
    /// `vunit_results`.
    pub fn outcome(&self, results: &str, exit_success: bool) -> TestOutcome {
        outcome(
            results_show_pass(results, self.test.as_deref()),
            exit_success,
            self.vhdl_standard,
        )
    }
}

/// Returns the top of a run, the standard of a VHDL testbench, and the string parameters of a
/// module.
fn testbench_top(
    testbench: &Testbench,
    configuration: &Configuration,
) -> (Top, Option<VhdlStandard>, Vec<String>) {
    match &testbench.unit {
        TestbenchUnit::Entity {
            architecture,
            vhdl_standard,
            ..
        } => (
            configuration.vhdl_configuration_name.clone().map_or_else(
                || Top::Entity {
                    entity: testbench.name.clone(),
                    architecture: architecture.clone(),
                },
                Top::Configuration,
            ),
            Some(*vhdl_standard),
            Vec::new(),
        ),
        TestbenchUnit::Module {
            string_parameters, ..
        } => (
            Top::Module(testbench.name.clone()),
            None,
            string_parameters.clone(),
        ),
    }
}

/// The testcases a simulation runs.
#[derive(Debug, Clone, Default)]
pub struct SimulationPlan {
    /// The tests, sorted by name.
    pub tests: Vec<PlannedTest>,
    /// Warnings about the requests.
    ///
    /// They report patterns that match no testcase, patterns that ask for GUI mode but match
    /// several testcases, and testcases that match several requests with different run options or
    /// seeds.
    pub diagnostics: Vec<Diagnostic>,
}

impl SimulationPlan {
    /// Finds the testcases that match `requests`.
    ///
    /// A testcase that matches several requests runs only once.
    /// Its run options and its seed choice are those of the first of these requests.
    /// It runs in GUI mode if any of them asks for it and matches no other testcase.
    pub fn new(input: &SimulationInput<'_>, requests: &[SimulationRequest]) -> Self {
        let discovery = input.discovery;
        let names: Vec<&str> = discovery
            .runs
            .iter()
            .map(|run| run.testcase.name.as_str())
            .collect();
        let resolution = pattern::resolve(
            requests
                .iter()
                .map(|request| (request.pattern.as_str(), request.gui)),
            &names,
        );
        let runs: FxHashMap<&str, usize> = names
            .iter()
            .enumerate()
            .map(|(index, &name)| (name, index))
            .collect();
        let library_dirs: Arc<[Utf8PathBuf]> =
            compile::library_dirs(input.project, input.layout).into();
        let mut request_options = RequestOptions::new(requests);

        let tests = resolution
            .entries
            .into_iter()
            .filter_map(|(name, gui)| {
                let run = &discovery.runs[*runs.get(name.as_str())?];
                let testbench = discovery.testbenches.get(run.testbench)?;
                let configuration = &run.configuration;
                let sim_options = input.sim_options.overridden_by(&configuration.sim_options);
                let mut run_options = sim_options.run_options.unwrap_or_default();
                let request = request_options.of(&name);
                if let Some(request) = request {
                    overlay_run_options(&mut run_options, &request.options);
                }
                let (top, vhdl_standard, string_parameters) =
                    testbench_top(testbench, configuration);
                let fill_output_path = testbench
                    .generic_names
                    .iter()
                    .any(|generic| generic == "output_path")
                    && !configuration
                        .generics
                        .keys()
                        .any(|generic| generic.eq_ignore_ascii_case("output_path"));
                let paths = TestOutputPaths::new(input.layout, &name);
                Some(PlannedTest {
                    name,
                    gui,
                    paths,
                    test: run.test.clone(),
                    vhdl_standard,
                    string_parameters,
                    library: testbench.library_name.clone(),
                    library_dir: input.layout.library_dir(&testbench.library_name),
                    library_dirs: Arc::clone(&library_dirs),
                    top,
                    generics: configuration.generics.clone(),
                    fill_output_path,
                    tb_path: configuration.tb_path.clone(),
                    run_options,
                    assert_level: sim_options
                        .vhdl_assert_stop_level
                        .unwrap_or(AssertLevel::Error),
                    ieee_asserts: sim_options.ieee_asserts.unwrap_or(IeeeAsserts::Enable),
                    seed: sim_options.seed,
                    seed_choice: request.and_then(|request| request.seed.clone()),
                })
            })
            .collect();
        let unmatched = resolution
            .unmatched
            .into_iter()
            .map(|pattern| Diagnostic::warning(format!("no testcase matches '{pattern}'")));
        let ambiguous_gui = resolution
            .ambiguous_gui
            .into_iter()
            .map(|(pattern, count)| {
                Diagnostic::warning(format!(
                    "GUI mode needs a pattern that matches one testcase, but '{pattern}' matches \
                     {count}; they run without GUI mode"
                ))
            });
        let conflicting_options = request_options.conflicts.into_iter().map(|(name, pattern)| {
            Diagnostic::warning(format!(
                "requests with different run options or seeds match '{name}'; it runs once, with \
                 those of '{pattern}'"
            ))
        });
        let diagnostics = unmatched
            .chain(ambiguous_gui)
            .chain(conflicting_options)
            .collect();
        Self { tests, diagnostics }
    }

    /// The testcase names, sorted.
    pub fn testcases(&self) -> Vec<String> {
        self.tests.iter().map(|test| test.name.clone()).collect()
    }
}

/// The requests of a plan, from which each testcase gets its run options and its seed choice.
struct RequestOptions<'a> {
    /// The requests, with their compiled patterns.
    requests: Vec<(&'a SimulationRequest, Pattern)>,
    /// The testcases that match several requests with different run options or seeds.
    ///
    /// Each has the pattern of the first of these requests, whose options and seed it gets.
    conflicts: Vec<(String, String)>,
}

impl<'a> RequestOptions<'a> {
    fn new(requests: &'a [SimulationRequest]) -> Self {
        Self {
            requests: requests
                .iter()
                .map(|request| (request, Pattern::new(&request.pattern)))
                .collect(),
            conflicts: Vec::new(),
        }
    }

    /// Returns the first request that matches the testcase `name`, which determines its run options
    /// and its seed choice.
    ///
    /// If a later matching request has other options or another seed choice, this is recorded as a
    /// conflict.
    fn of(&mut self, name: &str) -> Option<&'a SimulationRequest> {
        let mut matching = self
            .requests
            .iter()
            .filter(|(_, pattern)| pattern.matches(name))
            .map(|&(request, _)| request);
        let first = matching.next()?;
        if matching.any(|request| request.options != first.options || request.seed != first.seed) {
            self.conflicts
                .push((name.to_owned(), first.pattern.clone()));
        }
        Some(first)
    }
}

// -------------------------------------------------------------------------------------------------
// Execution
// -------------------------------------------------------------------------------------------------

/// The progress of a simulation, for live status reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimulationEvent {
    /// The testcases to run are known.
    Started {
        /// The testcase names, sorted.
        testcases: Vec<String>,
    },
    /// A testcase waits for threads, or the threads of its simulation have changed.
    ///
    /// If a test has to wait for a thread of the budget, the event is sent for this test and for
    /// all tests that are queued behind it, with [`WaitReason::Budget`].
    /// The [`LeaseProvider`] reports all other states.
    ///
    /// A wait before the start ends with [`TestStarted`](Self::TestStarted), and a wait while the
    /// simulator runs ends with [`ThreadState::Running`].
    /// If the test is canceled, both end with [`TestFinished`](Self::TestFinished).
    TestThreads {
        /// The testcase name.
        name: String,
        /// The state of its threads.
        state: ThreadState,
    },
    /// The simulator of a testcase is about to be spawned.
    TestStarted {
        /// The testcase name.
        name: String,
        /// The simulator output file (`output.txt`).
        output_path: Utf8PathBuf,
        /// Whether the simulation starts paused ([`PlannedTest::gui`]).
        gui: bool,
    },
    /// A testcase finished, failed to start, or was canceled.
    TestFinished {
        /// The testcase name.
        name: String,
        /// How it ended.
        outcome: TestOutcome,
        /// The simulator output file (`output.txt`).
        ///
        /// If the test was canceled before it started, the file belongs to an earlier run, or
        /// doesn't exist.
        output_path: Utf8PathBuf,
        /// How long the simulator ran; zero if it didn't start.
        duration: Duration,
        /// The seed of the run, or `None` if the simulator didn't start.
        seed: Option<String>,
        /// The digest, if the test failed and its run summary or `output.txt` could be read.
        digest: Option<TestDigest>,
        /// The wave file, if the run passed or failed and wrote one ([`PlannedTest::wave_file`]).
        wave_path: Option<Utf8PathBuf>,
        /// The assertion counts from the run summary, if the run passed or failed and its design
        /// has assertions.
        assertions: Option<Box<AssertionResults>>,
        /// The counts of the skipped constructs from the run summary, if the run passed or failed
        /// and skipped any.
        skipped: Option<Box<SkippedResults>>,
    },
    /// A problem with a simulation or with a request.
    ///
    /// Examples are a simulator that can't be started, an unreadable results file, and a pattern
    /// that matches no testcase.
    Diagnostic {
        /// The testcase the problem belongs to; `None` for a problem with a pattern.
        testcase: Option<String>,
        /// The problem.
        diagnostic: Diagnostic,
    },
    /// All testcases are done.
    Finished {
        /// The number of testcases per outcome.
        counts: TestCounts,
    },
}

/// The result of a simulation.
#[derive(Debug, Clone, Default)]
pub struct SimulationReport {
    /// The outcome of every testcase, sorted by name.
    pub outcomes: Vec<(String, TestOutcome)>,
    /// The problems reported during the simulation.
    pub diagnostics: Vec<Diagnostic>,
}

impl SimulationReport {
    /// The number of testcases per outcome.
    pub fn counts(&self) -> TestCounts {
        self.outcomes.iter().map(|&(_, outcome)| outcome).collect()
    }
}

/// The locks of the testcases, which all simulations of a workspace share.
///
/// They make sure that the same testcase never runs twice at the same time.
#[derive(Debug, Default)]
pub struct TestcaseLocks {
    locks: Mutex<FxHashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl TestcaseLocks {
    /// Returns the lock of `testcase`.
    fn get(&self, testcase: &str) -> Arc<tokio::sync::Mutex<()>> {
        // The map stays consistent even if a thread panics while it holds the mutex, because every
        // change is a single insertion.
        Arc::clone(
            lock_unpoisoned(&self.locks)
                .entry(testcase.to_owned())
                .or_default(),
        )
    }
}

/// Receives the events of a simulation, synchronously and in the order in which they occur.
///
/// This is a callback and not a channel, so that a listener can merge the events of several
/// simulations into one ordered stream.
/// With a channel for each simulation, the listener could see the start of a testcase's second run
/// before the end of its first run.
#[derive(Clone)]
pub struct SimulationEvents(Arc<dyn Fn(SimulationEvent) + Send + Sync>);

impl SimulationEvents {
    /// Calls `listener` for every event.
    pub fn new(listener: impl Fn(SimulationEvent) + Send + Sync + 'static) -> Self {
        Self(Arc::new(listener))
    }

    pub(crate) fn send(&self, event: SimulationEvent) {
        (self.0)(event);
    }
}

impl From<mpsc::UnboundedSender<SimulationEvent>> for SimulationEvents {
    fn from(sender: mpsc::UnboundedSender<SimulationEvent>) -> Self {
        Self::new(move |event| {
            if sender.send(event).is_err() {
                tracing::trace!("nobody listens to simulation events");
            }
        })
    }
}

impl fmt::Debug for SimulationEvents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SimulationEvents")
    }
}

/// The resources that the tests of a simulation share.
#[derive(Debug, Clone)]
pub struct SimulationContext {
    /// The working directory of the simulator processes.
    pub workspace_root: Utf8PathBuf,
    /// The simulator.
    pub simulator: Simulator,
    /// The run options of every simulation; see
    /// [`RuntimeOptions::run_defaults`](crate::RuntimeOptions::run_defaults).
    pub run_defaults: Arc<RunOptions>,
    /// Limits the concurrent simulations and their threads.
    ///
    /// A simulation in GUI mode keeps its permit while it is paused.
    /// A held runner keeps one thread of the budget.
    pub limit: SimulationLimit,
    /// The maximum number of threads that a test takes from the budget, even if its share is
    /// larger.
    pub max_threads_per_test: NonZeroU32,
    /// Grants the simulations the permission to use their threads.
    pub leases: Arc<dyn LeaseProvider>,
    /// Receives the results.
    pub results: Arc<ResultStore>,
    /// The testcase locks of the workspace.
    pub testcase_locks: Arc<TestcaseLocks>,
    /// Receives the progress.
    pub events: SimulationEvents,
    /// Cancels the simulation.
    pub cancel: CancellationToken,
}

impl SimulationContext {
    fn emit(&self, event: SimulationEvent) {
        self.events.send(event);
    }
}

/// Runs all tests of `plan` concurrently, within the limits of `context`.
pub async fn simulate(plan: SimulationPlan, context: &SimulationContext) -> SimulationReport {
    context.emit(SimulationEvent::Started {
        testcases: plan.testcases(),
    });
    for diagnostic in &plan.diagnostics {
        context.emit(SimulationEvent::Diagnostic {
            testcase: None,
            diagnostic: diagnostic.clone(),
        });
    }

    let mut outcomes: Vec<(String, TestOutcome)> = plan
        .tests
        .iter()
        .map(|test| (test.name.clone(), TestOutcome::Failed))
        .collect();
    let output_files: Vec<Utf8PathBuf> = plan
        .tests
        .iter()
        .map(|test| test.paths.output_file.clone())
        .collect();
    let mut diagnostics = plan.diagnostics;
    let mut tasks = JoinSet::new();
    let mut task_indices = FxHashMap::default();
    // The number of tests that have no permit yet. They share the free threads.
    let waiting = Arc::new(AtomicUsize::new(plan.tests.len()));
    // If a test waits for the budget, all tests behind it in the queue wait too, and are reported
    // with it.
    // The tests before the index `reported` have already been reported.
    let names: Vec<String> = plan.tests.iter().map(|test| test.name.clone()).collect();
    let mut reported = 0;
    // Permits are handed out in the order of the plan, so the tests start in the order in which
    // they were announced.
    // A test whose testcase runs in another simulation waits in a task of its own, so that it
    // doesn't hold up the tests after it.
    let mut pending = plan.tests.into_iter().enumerate();
    while let Some((index, test)) = pending.next() {
        let lock = context.testcase_locks.get(&test.name);
        let context = context.clone();
        let Ok(guard) = Arc::clone(&lock).try_lock_owned() else {
            let waiting = Arc::clone(&waiting);
            let task = spawn_after_lock(&mut tasks, test, context, lock, waiting, index < reported);
            task_indices.insert(task, index);
            continue;
        };
        let queue = Queue {
            reported: index < reported,
            behind: &names[(index + 1).max(reported)..],
        };
        let permit = if release_held(&test, &context).await {
            let (permit, waited) = acquire_permit(&test, &context, &waiting, queue).await;
            if waited {
                reported = names.len();
            }
            permit
        } else {
            None
        };
        // A cancellation takes precedence over a free permit, so no test starts after it.
        let Some(permit) = permit else {
            drop(guard);
            for (skipped_index, skipped) in std::iter::once((index, test)).chain(pending.by_ref()) {
                outcomes[skipped_index].1 = cancelled_before_start(&skipped, &context).0;
            }
            break;
        };
        let span = test_span(&test);
        let handle = tasks.spawn(
            async move { run_locked(&test, &context, guard, permit).await }.instrument(span),
        );
        task_indices.insert(handle.id(), index);
    }
    while let Some(joined) = tasks.join_next_with_id().await {
        match joined {
            Ok((id, (outcome, test_diagnostics))) => {
                if let Some(&index) = task_indices.get(&id) {
                    outcomes[index].1 = outcome;
                }
                diagnostics.extend(test_diagnostics);
            },
            // A test whose task panicked keeps the outcome `Failed`. Listeners still have to see
            // that it finished.
            Err(error) => {
                tracing::info!(%error, "a simulation task panicked; see the internal error");
                if let Some(&index) = task_indices.get(&error.id()) {
                    context.emit(SimulationEvent::TestFinished {
                        name: outcomes[index].0.clone(),
                        outcome: TestOutcome::Failed,
                        output_path: output_files[index].clone(),
                        duration: Duration::ZERO,
                        seed: None,
                        digest: None,
                        wave_path: None,
                        assertions: None,
                        skipped: None,
                    });
                }
            },
        }
    }

    let report = SimulationReport {
        outcomes,
        diagnostics,
    };
    context.emit(SimulationEvent::Finished {
        counts: report.counts(),
    });
    report
}

/// Spawns a task that waits for the testcase lock of `test` and then runs the test.
///
/// Another simulation holds the lock.
/// `waiting` is the number of tests without a permit, which includes this one.
/// `reported` tells whether the test has already been reported as waiting for the budget.
fn spawn_after_lock(
    tasks: &mut JoinSet<(TestOutcome, Vec<Diagnostic>)>,
    test: PlannedTest,
    context: SimulationContext,
    lock: Arc<tokio::sync::Mutex<()>>,
    waiting: Arc<AtomicUsize>,
    reported: bool,
) -> task::Id {
    let span = test_span(&test);
    let run = async move {
        let guard = tokio::select! {
            biased;
            () = context.cancel.cancelled() => None,
            guard = lock.lock_owned() => Some(guard),
        };
        let Some(guard) = guard else {
            waiting.fetch_sub(1, Ordering::Relaxed);
            return cancelled_before_start(&test, &context);
        };
        if !release_held(&test, &context).await {
            waiting.fetch_sub(1, Ordering::Relaxed);
            return cancelled_before_start(&test, &context);
        }
        let queue = Queue {
            reported,
            behind: &[],
        };
        let (permit, _) = acquire_permit(&test, &context, &waiting, queue).await;
        let Some(permit) = permit else {
            return cancelled_before_start(&test, &context);
        };
        run_locked(&test, &context, guard, permit).await
    };
    tasks.spawn(run.instrument(span)).id()
}

/// Creates the span for the task that runs `test`.
fn test_span(test: &PlannedTest) -> Span {
    info_span!("test", name = test.name)
}

/// Lets the lease provider end the held runner of the testcase, if there is one.
///
/// This must happen before the output directory is prepared, because the held runner still uses the
/// directory.
/// Returns `false` if the simulation is canceled first.
async fn release_held(test: &PlannedTest, context: &SimulationContext) -> bool {
    tokio::select! {
        biased;
        () = context.cancel.cancelled() => false,
        () = context.leases.release_held(&context.workspace_root, &test.name) => true,
    }
}

/// The position of a test in the queue of its simulation for permits.
struct Queue<'a> {
    /// Whether the test has already been reported as waiting for the budget, together with a test
    /// before it.
    reported: bool,
    /// The names of the tests behind it that haven't been reported as waiting.
    behind: &'a [String],
}

/// Waits for a permit of the simulation limit.
///
/// Returns the permit, or `None` if the simulation is canceled first, and whether the test had to
/// wait for the budget.
/// If the test has to wait for the budget, the function reports this for the test and for the tests
/// behind it, except for those that `queue` marks as already reported.
///
/// `waiting` is the number of tests without a permit.
/// The function always removes this test from it, even if the test gets no permit.
///
/// A test in GUI mode takes only one thread, because its simulation starts paused.
async fn acquire_permit(
    test: &PlannedTest,
    context: &SimulationContext,
    waiting: &AtomicUsize,
    queue: Queue<'_>,
) -> (Option<SimulationPermit>, bool) {
    let max_threads = if test.gui {
        NonZeroU32::MIN
    } else {
        context.max_threads_per_test
    };
    let mut waited = false;
    let acquire = context
        .limit
        .acquire(waiting.load(Ordering::Relaxed), max_threads, |budget| {
            waited = true;
            let state = ThreadState::Waiting(WaitReason::Budget {
                threads: budget.get(),
            });
            let own = (!queue.reported).then_some(&test.name);
            for name in own.into_iter().chain(queue.behind) {
                context.emit(SimulationEvent::TestThreads {
                    name: name.clone(),
                    state: state.clone(),
                });
            }
        });
    let permit = tokio::select! {
        biased;
        () = context.cancel.cancelled() => None,
        permit = acquire => permit.ok(),
    };
    waiting.fetch_sub(1, Ordering::Relaxed);
    (permit, waited)
}

/// Runs a test that holds its testcase lock and a permit, and releases both afterwards.
///
/// If the simulator is held at its end, the lease provider adopts it, together with one thread of
/// the permit, before the lock is released.
async fn run_locked(
    test: &PlannedTest,
    context: &SimulationContext,
    guard: OwnedMutexGuard<()>,
    permit: SimulationPermit,
) -> (TestOutcome, Vec<Diagnostic>) {
    let (outcome, diagnostics, handover) = run_test(test, context, permit.threads()).await;
    if let Some(handover) = handover {
        tracing::debug!("handing over the held simulator");
        context.leases.adopt(HeldRunner {
            test: test.name.clone(),
            workspace_root: Some(context.workspace_root.clone()),
            process: handover.process,
            simulator: handover.simulator,
            guard: handover.guard,
            threads: permit.into_budget_permit(),
        });
    } else {
        drop(permit);
    }
    drop(guard);
    (outcome, diagnostics)
}

/// Reports a test that was canceled before it started, whose previous result is kept.
fn cancelled_before_start(
    test: &PlannedTest,
    context: &SimulationContext,
) -> (TestOutcome, Vec<Diagnostic>) {
    context.emit(SimulationEvent::TestFinished {
        name: test.name.clone(),
        outcome: TestOutcome::Cancelled,
        output_path: test.paths.output_file.clone(),
        duration: Duration::ZERO,
        seed: None,
        digest: None,
        wave_path: None,
        assertions: None,
        skipped: None,
    });
    (TestOutcome::Cancelled, Vec::new())
}

/// Returns the lowest severity at which a report stops the simulation.
const fn stop_level(level: AssertLevel) -> ReportSeverity {
    match level {
        AssertLevel::Warning => ReportSeverity::Warning,
        AssertLevel::Error => ReportSeverity::Error,
        AssertLevel::Failure => ReportSeverity::Failure,
    }
}

/// Runs a test that holds a permit for `threads` threads, and records its result.
///
/// Returns the outcome, the problems found, and the simulator if it is held at its end.
///
/// The test first waits for the lease of its threads.
/// If it is canceled during this wait, it counts as canceled before the start.
///
/// If the simulator was spawned, the result and [`SimulationEvent::TestFinished`] contain the seed,
/// even if the test is canceled afterwards.
async fn run_test(
    test: &PlannedTest,
    context: &SimulationContext,
    threads: u32,
) -> (TestOutcome, Vec<Diagnostic>, Option<Handover>) {
    let events = LeaseEvents::new(test.name.clone(), context.events.clone())
        .with_workspace_root(context.workspace_root.clone());
    let lease = tokio::select! {
        biased;
        () = context.cancel.cancelled() => None,
        lease = context.leases.lease(&test.name, threads, &events) => Some(lease),
    };
    let Some(lease) = lease else {
        let (outcome, diagnostics) = cancelled_before_start(test, context);
        return (outcome, diagnostics, None);
    };
    let started_at = Timestamp::now();
    context.emit(SimulationEvent::TestStarted {
        name: test.name.clone(),
        output_path: test.paths.output_file.clone(),
        gui: test.gui,
    });
    let started = Instant::now();
    let mut diagnostics = Vec::new();
    // The duration of the test counts only if the simulator ran until there was an outcome.
    let Executed {
        outcome,
        seed,
        crash,
        handover,
    } = execute(test, context, lease).await;
    // A simulator that didn't run hasn't written a summary, so an existing file would be from an
    // earlier run.
    let ran = outcome.is_ok();
    let (outcome, completed) = match outcome {
        Ok(outcome) => (outcome, outcome != TestOutcome::Cancelled),
        Err(message) => {
            append_to_output(&test.paths.output_file, &message);
            diagnostics.push(Diagnostic::error(format!("{}: {message}", test.name)));
            (TestOutcome::Failed, false)
        },
    };
    let duration = started.elapsed();
    if seed.as_ref().is_some_and(|seed| seed.missing_last) {
        diagnostics.push(Diagnostic::new(
            Severity::Note,
            format!(
                "{}: the last result has no seed; it runs with a new one",
                test.name
            ),
        ));
    }
    let seed = seed.map(|seed| seed.value);

    let result = TestResult {
        outcome,
        started_at,
        finished_at: Timestamp::now(),
        output_path: test.paths.output_file.clone(),
        duration_ms: completed.then(|| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)),
        seed: seed.clone(),
        digest: None,
        wave_path: None,
        assertions: None,
        skipped: None,
    };
    let (
        recorded,
        Recorded {
            digest,
            wave_path,
            assertions,
            skipped,
        },
    ) = record_result(test, context, result, ran, crash).await;
    if let Err(error) = recorded {
        diagnostics.push(Diagnostic::warning(format!(
            "failed to save the test results: {error}"
        )));
    }
    for diagnostic in &diagnostics {
        context.emit(SimulationEvent::Diagnostic {
            testcase: Some(test.name.clone()),
            diagnostic: diagnostic.clone(),
        });
    }
    context.emit(SimulationEvent::TestFinished {
        name: test.name.clone(),
        outcome,
        output_path: test.paths.output_file.clone(),
        duration,
        seed,
        digest,
        wave_path,
        assertions,
        skipped,
    });
    (outcome, diagnostics, handover)
}

/// Completes and records the result of a run of `test`.
///
/// `ran` is `false` if a problem prevented the simulation, and `crash` is the crash of the
/// simulator, if it had one.
/// Returns whether recording succeeded, and what the function added to the result.
async fn record_result(
    test: &PlannedTest,
    context: &SimulationContext,
    mut result: TestResult,
    ran: bool,
    crash: Option<Crash>,
) -> (io::Result<()>, Recorded) {
    // This work must not block the runtime: it reads `output.txt`, and it writes and syncs
    // `results.json`.
    let results = Arc::clone(&context.results);
    let name = test.name.clone();
    let outcome = result.outcome;
    // A run that was canceled, or that the simulator didn't finish, may have left a partial file
    // and no summary.
    let finished = ran && matches!(outcome, TestOutcome::Passed | TestOutcome::Failed);
    let summary_path = finished.then(|| test.paths.summary_file.clone());
    let digest_of = (outcome == TestOutcome::Failed).then(|| {
        (
            test.paths.output_file.clone(),
            stop_level(test.assert_level),
        )
    });
    let wave_of = finished
        .then(|| test.wave_file(&context.run_defaults))
        .flatten();
    let recorded = spawn_blocking(move || {
        let summary = summary_path.as_deref().and_then(summary::read);
        result.wave_path = wave_of.filter(|path| path.is_file());
        result.digest = digest_of.and_then(|(path, level)| {
            read_digest_with(&path, level, summary.as_ref())
                .inspect_err(|error| tracing::debug!(%path, %error, "failed to read the digest"))
                .ok()
        });
        if let Some(Crash { status, record }) = crash {
            let digest = result.digest.get_or_insert_default();
            digest.end = Some(DigestEnd::InternalError {
                record,
                crash: Some(status),
            });
        }
        (result.assertions, result.skipped) = summary.map_or((None, None), |summary| {
            (summary.assertions, summary.skipped)
        });
        let extras = Recorded {
            digest: result.digest.clone(),
            wave_path: result.wave_path.clone(),
            assertions: result.assertions.clone().map(Box::new),
            skipped: result.skipped.clone().map(Box::new),
        };
        (results.record(&name, result), extras)
    })
    .await;
    match recorded {
        Ok(recorded) => recorded,
        Err(error) => (Err(io::Error::other(error)), Recorded::default()),
    }
}

/// The parts that [`record_result`] added to a result, for [`SimulationEvent::TestFinished`].
#[derive(Default)]
struct Recorded {
    /// The digest of a failed run.
    digest: Option<TestDigest>,
    /// The wave file of a passed or failed run.
    wave_path: Option<Utf8PathBuf>,
    /// The assertion counts of a passed or failed run.
    assertions: Option<Box<AssertionResults>>,
    /// The counts of the constructs that a passed or failed run skipped.
    skipped: Option<Box<SkippedResults>>,
}

/// Runs the simulator of a test, and reads the results.
///
/// If the lease wasn't granted, the test fails.
/// Otherwise, the lease is kept until the simulator exits, or is handed over with it.
async fn execute(
    test: &PlannedTest,
    context: &SimulationContext,
    lease: Result<Lease, String>,
) -> Executed {
    let (end, seed) = match run_simulator(test, context, lease).await {
        Ok(ran) => ran,
        Err(message) => {
            return Executed {
                outcome: Err(message),
                seed: None,
                crash: None,
                handover: None,
            };
        },
    };
    let (exit_success, crash, handover) = match end {
        SimulatorEnd::Exited(status) => {
            let crash = simulator_process(test, context, &seed.value)
                .examine(status)
                .await;
            (status.success(), crash, None)
        },
        SimulatorEnd::Held { success, handover } => (success, None, Some(*handover)),
        SimulatorEnd::Cancelled => {
            return Executed {
                outcome: Ok(TestOutcome::Cancelled),
                seed: Some(seed),
                crash: None,
                handover: None,
            };
        },
    };
    let outcome = if crash.is_some() {
        Ok(TestOutcome::Failed)
    } else {
        read_outcome(test, exit_success)
    };
    Executed {
        outcome,
        seed: Some(seed),
        crash,
        handover,
    }
}

/// Returns the description of the simulator of `test` for examining its end.
///
/// `seed` is the seed of the run.
fn simulator_process(
    test: &PlannedTest,
    context: &SimulationContext,
    seed: &str,
) -> SimulatorProcess {
    // Without the options of the lease, the command also works outside of the application that
    // granted the lease.
    let command = test
        .batch_command(&context.simulator, seed, &context.run_defaults)
        .unwrap_or_default();
    SimulatorProcess {
        name: "the simulator of a testcase",
        subject: test.name.clone(),
        command: process::shell_command(&command),
        directory: context.workspace_root.clone(),
        output_file: test.paths.output_file.clone(),
        summary_file: test.paths.summary_file.clone(),
    }
}

/// The result of [`execute`].
struct Executed {
    /// The outcome, or the message of the problem that prevented one.
    outcome: Result<TestOutcome, String>,
    /// The seed, if the simulator was spawned.
    seed: Option<DrawnSeed>,
    /// The crash of the simulator, if it had one.
    crash: Option<Crash>,
    /// The simulator, if it is held at its end.
    handover: Option<Handover>,
}

/// How the simulator of a test ended.
enum SimulatorEnd {
    /// The simulator has exited, or a signal ended it.
    Exited(ExitStatus),
    /// The simulation has ended, but the simulator is held and keeps running.
    Held {
        success: bool,
        handover: Box<Handover>,
    },
    /// The run was canceled.
    Cancelled,
}

/// A simulator that is held at its end, with the guard of its lease.
struct Handover {
    process: Process,
    simulator: SimulatorProcess,
    guard: Box<dyn Any + Send>,
}

/// Prepares the output directory, and runs the simulator until it exits, is canceled, or is held at
/// its end.
///
/// Returns how it ended, and the seed of the run.
///
/// # Errors
///
/// Fails with a message if the output directory can't be prepared, the lease wasn't granted, the
/// command line can't be built, or the simulator can't be spawned.
async fn run_simulator(
    test: &PlannedTest,
    context: &SimulationContext,
    lease: Result<Lease, String>,
) -> Result<(SimulatorEnd, DrawnSeed), String> {
    test.paths.prepare().map_err(|error| {
        format!(
            "failed to prepare the output directory {}: {error}",
            test.paths.dir
        )
    })?;
    let mut lease =
        lease.map_err(|error| format!("failed to lease the simulation threads: {error}"))?;
    let ended = lease.take_ended();
    // The seed is read before the run, so it is that of the result that this run replaces.
    let seed = test.seed(|| context.results.seed_of(&test.name));
    let command = test
        .command_with(
            &context.simulator,
            &seed.value,
            &context.run_defaults,
            &lease.options,
        )
        .map_err(|error| error.to_string())?;
    let header = format!("Seed for {}: {}\n", test.name, seed.value);
    tracing::debug!(?command, "starting simulation");
    let outcome = process::run_to_file_held(
        &command,
        &context.workspace_root,
        &test.paths.output_file,
        header.as_bytes(),
        &context.cancel,
        ended,
    )
    .await
    .map_err(|error| format!("failed to run {}: {error}", context.simulator.path()))?;
    let end = match outcome {
        HeldOutcome::Ended(process::Outcome::Exited(status)) => SimulatorEnd::Exited(status),
        HeldOutcome::Ended(process::Outcome::Cancelled) => SimulatorEnd::Cancelled,
        HeldOutcome::Held { status, process } => SimulatorEnd::Held {
            success: status == 0,
            handover: Box::new(Handover {
                process,
                simulator: simulator_process(test, context, &seed.value),
                guard: lease.guard,
            }),
        },
    };
    Ok((end, seed))
}

/// Reads the outcome of a finished simulation from its `vunit_results`.
fn read_outcome(test: &PlannedTest, exit_success: bool) -> Result<TestOutcome, String> {
    let results = match fs::read(&test.paths.results_file) {
        Ok(contents) => latin1(&contents),
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(format!(
                "failed to read {}: {error}",
                test.paths.results_file
            ));
        },
    };
    Ok(test.outcome(&results, exit_success))
}

/// Appends a message to the output file, so that users see it when they look at the output.
fn append_to_output(path: &Utf8Path, message: &str) {
    let result = fs::File::options()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| writeln!(file, "{message}"));
    if let Err(error) = result {
        tracing::debug!(%path, %error, "failed to write the error to the output file");
    }
}
