// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Running testcases: one simulation per test.
//!
//! A port of `test/suites.py` (`TestRun`, `encode_dict`) and the output paths of
//! `test/runner.py`, for a single test per simulation:
//!
//! - **Resolution:** [`SimulationPlan::new`] matches the requested patterns against the
//!   testcases and prepares a [`PlannedTest`] per match, with the run options and the seed
//!   choice of the first request that matches it.
//! - **Run:** each test first takes its testcase lock, so the same testcase never runs twice at
//!   once, has the lease provider end a simulator of the testcase that it holds
//!   ([`LeaseProvider::release_held`]), then takes a permit of the simulation limit with its
//!   threads ([`crate::threads`]), and then the lease of its threads. Tests whose lock is free
//!   get permits in name order; a test whose lock is held by another simulation waits for it
//!   without holding up the others. Each test with a lease recreates its output directory, gets
//!   a seed and its `runner_cfg` generic, and runs the simulator (`risim-runner run`, with the
//!   lease's run options) with stdout and stderr redirected to `output.txt`.
//! - **Top and generics:** the top is the testbench's entity and architecture, its VHDL
//!   configuration, or its module.
//!   A module's `runner_cfg`, `output_path`, and `tb_path`, and the values of the parameters
//!   that it declares `parameter string NAME`, are passed as SystemVerilog string literals
//!   ([`sv_string_literal`]); every other value is passed as written ([`PlannedTest::generics`]).
//! - **Seed:** the seed of a run is its request's choice ([`SeedChoice`]), else the
//!   configuration's `seed` simulation option, else a new one ([`generate_seed`]).
//!   The run option `seed`, which seeds SystemVerilog's `$random` and `$urandom` and the random
//!   generators of processes and objects, follows from it ([`random_seed`]).
//! - **Outcome:** an explicit test passed if `vunit_results` records its start and the end of
//!   the test suite; a testbench without explicit tests passed if the test suite ended.
//!   A non-zero exit code fails a passed test of a module, and of an entity from VHDL-2008 on
//!   ([`outcome`]).
//! - **Held end:** a simulation whose lease holds its simulator at the end
//!   ([`Lease::with_ended`]) finishes when the lease reports the end, with the reported exit
//!   status, while the simulator lives on; its results are complete by then. After
//!   [`SimulationEvent::TestFinished`], the lease provider adopts the simulator, the lease's
//!   guard and one thread of the budget ([`LeaseProvider::adopt`]); the operation's process
//!   permit and thread cap are released, and so is the testcase lock.
//! - **Results:** every finished test is recorded in the [`ResultStore`]. A test cancelled
//!   before it started keeps its previous result, since its output directory is unchanged.
//!   The recorded duration is that of the last run that completed (passed or failed), so it can
//!   predict the next run.
//!   A result keeps the seed of its run, which the first line of its `output.txt` names; a run
//!   whose simulator didn't start has none.
//!   A failed test records a digest (`read_digest_with`) of the run summary that the simulator
//!   writes at its end into `run_summary.json` (the run option `summary-path`,
//!   `runner::summary`) and of its `output.txt`, or of `output.txt` alone without a summary,
//!   with the stop level of its `vhdl_assert_stop_level`.
//!   A test whose run options have `wave` writes `wave.<format>` into its output directory
//!   ([`wave_file`]), which a passed or failed result names if the file exists.
//!
//! Differences from VUnit:
//!
//! - A test that never started counts as failed (VUnit: skipped).
//! - No `pre_config`/`post_check` hooks, no elaborate-only mode.
//! - The seed `last` (the seed of the testcase's last result) instead of `repeat`.
//! - Problems that prevent a simulation (unsupported standard, spawn failure, output directory
//!   errors) fail the test, are written to its `output.txt`, and are reported as diagnostics.

use std::any::Any;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::io::Write as _;
use std::num::NonZeroU32;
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

use crate::compile;
use crate::configuration::Configuration;
use crate::configuration::directory_generic;
use crate::diagnostics::Diagnostic;
use crate::diagnostics::Severity;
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
use crate::simulator::RunOptions;
use crate::simulator::SimulateArgs;
use crate::simulator::Simulator;
use crate::simulator::Top;
use crate::simulator::overlay_run_options;
use crate::simulator::sv_string_literal;
use crate::simulator::wave_file;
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

/// Escapes commas in a test name, so that the VHDL runner doesn't split it
/// (`encode_test_case`).
pub fn encode_test_case(name: &str) -> String {
    name.replace(',', ",,")
}

/// Encodes a dictionary for VUnit's VHDL dictionary parser (`encode_dict`): entries sorted by
/// key, `key : value`, separated by commas, with `:` and `,` doubled in keys and values.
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

/// A new random seed: 16 hex digits.
pub fn generate_seed() -> String {
    format!("{:016x}", rand::random::<u64>())
}

/// The run option `seed`, which seeds SystemVerilog's `$random` and `$urandom` and the random
/// generators of processes and objects: the low 32 bits of `fnv_1a_64(seed & "$random")`.
///
/// That is what `get_seed(runner_cfg, "$random")` of VUnit's `run.vhd` derives from the seed.
pub fn random_seed(seed: &str) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the seed is the low 32 bits of the hash"
    )]
    let low = fnv_1a_64(&format!("{seed}$random")) as u32;
    low
}

/// FNV-1a 64 over the Latin-1 codes of `text`'s characters, as `run.vhd`'s `fnv_1a_64`
/// (`character'pos`).
///
/// A character beyond Latin-1 counts with its low 8 bits; hex seeds are ASCII.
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

/// Whether `vunit_results` shows that the test passed, ignoring the exit code
/// (`_read_test_results` for a single enabled test).
///
/// An explicit test passed if it started and the test suite completed; with a single enabled
/// test, no later test can start. A testbench without explicit tests passed if the test suite
/// completed.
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

/// The outcome of a finished simulation (`_check_results`): a non-zero exit code fails a passed
/// test if the testbench is a module (`standard` is `None`), or VHDL-2008 or later.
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
    /// A testcase pattern (`fnmatch`, case-insensitive).
    pub pattern: String,
    /// Whether to start the simulations paused, for a waveform viewer.
    pub gui: bool,
    /// The run options of the request, such as a GUI's optimizations, which go over those of the
    /// configuration by the layer rule of [`overlay_run_options`].
    ///
    /// They mustn't set a key of the simulation
    /// ([`SIMULATION_KEYS`](crate::simulator::SIMULATION_KEYS)); the caller checks them.
    pub options: RunOptions,
    /// The seed of every run of the request; `None` for the configuration's `seed` simulation
    /// option, else a new seed per run.
    pub seed: Option<SeedChoice>,
}

/// How a request chooses the seed of its runs.
///
/// A request without one, and `Last` without a stored seed, take the configuration's `seed`
/// simulation option, else a new seed per run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedChoice {
    /// The seed of the testcase's last result, if it has one.
    Last,
    /// This seed.
    Value(String),
}

/// Everything a simulation plan is made from.
#[derive(Debug, Clone, Copy)]
pub struct SimulationInput<'a> {
    /// The output directory.
    pub layout: &'a OutputLayout,
    /// The project.
    pub project: &'a Project,
    /// The testcases of the project.
    pub discovery: &'a Discovery,
    /// The project's simulation options; configurations override them.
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
    /// The parameters of a module that it declares `parameter string NAME`.
    string_parameters: Vec<String>,
    library: String,
    library_dir: Utf8PathBuf,
    library_dirs: Arc<[Utf8PathBuf]>,
    top: Top,
    /// The configuration's generics, without `runner_cfg`.
    generics: BTreeMap<String, String>,
    /// Whether the testbench declares an `output_path` generic that the configuration leaves
    /// unset.
    fill_output_path: bool,
    tb_path: Utf8PathBuf,
    run_options: RunOptions,
    assert_level: AssertLevel,
    ieee_asserts: IeeeAsserts,
    /// The configuration's `seed` simulation option.
    seed: Option<String>,
    /// The seed choice of the request that the test runs for.
    seed_choice: Option<SeedChoice>,
}

/// The seed of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawnSeed {
    /// The seed.
    pub value: String,
    /// The request asked for the last result's seed, which had none, so the run fell back to the
    /// seed without a choice.
    pub missing_last: bool,
}

impl PlannedTest {
    /// The seed of a run, given the seed of the testcase's last result, which `last` reads.
    ///
    /// A request's [`SeedChoice::Value`] wins; [`SeedChoice::Last`] takes `last()`, if any.
    /// Otherwise, as without a choice, the seed is the configuration's `seed` simulation option,
    /// or a new random one; [`DrawnSeed::missing_last`] tells that `Last` fell back.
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

    /// The generics of a run with `seed`, including `runner_cfg` and `output_path`, with the
    /// values as the command writes them.
    ///
    /// Of a module, `runner_cfg`, `output_path`, `tb_path`, and the parameters declared
    /// `parameter string NAME`, compared case-insensitively, are SystemVerilog string literals
    /// ([`sv_string_literal`]); every other value is as written.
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

    /// The command line of a run with `seed` on `simulator`, with the run options `run_defaults`
    /// unless the configuration's set them.
    ///
    /// # Errors
    ///
    /// Fails if the simulator doesn't support the testbench's standard, or if the configuration's
    /// run options set a key of the simulation ([`Simulator::simulate_command`]).
    pub fn command(
        &self,
        simulator: &Simulator,
        seed: &str,
        run_defaults: &RunOptions,
    ) -> Result<Vec<String>, CommandError> {
        self.command_with(simulator, seed, run_defaults, &RunOptions::new())
    }

    /// The command line of a run with `seed` on `simulator`, with the run options `run_defaults`
    /// unless the configuration's set them, and the run options `lease_options` of its lease over
    /// all of them.
    ///
    /// # Errors
    ///
    /// Fails if the simulator doesn't support the testbench's standard, or if the configuration's
    /// run options set a key of the simulation ([`Simulator::simulate_command`]).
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

    /// The wave file that a run writes with the run options `run_defaults` unless the
    /// configuration's set them ([`wave_file`]); `None` if the run options have no `wave`.
    pub fn wave_file(&self, run_defaults: &RunOptions) -> Option<Utf8PathBuf> {
        let mut options = run_defaults.clone();
        overlay_run_options(&mut options, &self.run_options);
        wave_file(&options, &self.paths.dir)
    }

    /// The outcome of a finished simulation given the contents of `vunit_results`.
    pub fn outcome(&self, results: &str, exit_success: bool) -> TestOutcome {
        outcome(
            results_show_pass(results, self.test.as_deref()),
            exit_success,
            self.vhdl_standard,
        )
    }
}

/// The top of a run of `testbench` in `configuration`, the standard of a VHDL testbench, and the
/// string parameters of a module.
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
    /// Warnings about patterns that match no testcase, or that ask for GUI mode but match
    /// several, and about testcases that requests with different run options or seeds match.
    pub diagnostics: Vec<Diagnostic>,
}

impl SimulationPlan {
    /// Matches `requests` against the testcases of `input.discovery`.
    ///
    /// A testcase matched by several requests runs once, paused if any of them asks for it, with
    /// the run options of the first of them over those of its configuration, and with the first's
    /// seed choice.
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

/// The run options and seed choices of the requests of a plan, by testcase.
struct RequestOptions<'a> {
    /// The requests, with their compiled patterns.
    requests: Vec<(&'a SimulationRequest, Pattern)>,
    /// The testcases that requests with different run options or seeds match, with the pattern
    /// of the first of them, whose options and seed they run with.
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

    /// Returns the request whose run options and seed choice the testcase `name` runs with: the
    /// first that matches it, if any; records a conflict if a later one has other options or
    /// another seed choice.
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

/// Progress of a simulation, for live status reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimulationEvent {
    /// The testcases to run are known.
    Started {
        /// The testcase names, sorted.
        testcases: Vec<String>,
    },
    /// A testcase waits for threads, or its simulation's threads changed.
    ///
    /// Sent when a test doesn't get a thread of the budget at once ([`WaitReason::Budget`],
    /// also for the tests queued behind it), and when the [`LeaseProvider`] reports a state.
    /// A wait before the start ends with [`TestStarted`](Self::TestStarted); one that the
    /// provider reports while the simulator runs ends with [`ThreadState::Running`].
    /// Either ends with [`TestFinished`](Self::TestFinished) if the test is cancelled.
    TestThreads {
        /// The testcase name.
        name: String,
        /// What its simulation does with its threads.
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
    /// A testcase finished, failed to start, or was cancelled.
    TestFinished {
        /// The testcase name.
        name: String,
        /// How it ended.
        outcome: TestOutcome,
        /// The simulator output file (`output.txt`). For a test cancelled before it started,
        /// the file belongs to an earlier run, if any.
        output_path: Utf8PathBuf,
        /// How long the simulator ran; zero if it didn't start.
        duration: Duration,
        /// The seed of the run, 16 hex digits; `None` if the simulator didn't start.
        seed: Option<String>,
        /// The digest of `output.txt`, for a failed test whose file could be read.
        digest: Option<TestDigest>,
        /// The wave file of a passed or failed run that wrote one ([`PlannedTest::wave_file`]).
        wave_path: Option<Utf8PathBuf>,
        /// The assertion counts of a passed or failed run of a design with assertions, from its run
        /// summary.
        assertions: Option<Box<AssertionResults>>,
        /// The counts of the constructs that a passed or failed run skipped, from its run
        /// summary.
        skipped: Option<Box<SkippedResults>>,
    },
    /// A problem with a simulation: a spawn failure, an unreadable results file, or a pattern
    /// that matches nothing or can't run in GUI mode.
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

/// One lock per testcase, shared by all simulations of a workspace, so that the same testcase
/// never runs twice at once.
#[derive(Debug, Default)]
pub struct TestcaseLocks {
    locks: Mutex<FxHashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl TestcaseLocks {
    /// The lock of `testcase`.
    fn get(&self, testcase: &str) -> Arc<tokio::sync::Mutex<()>> {
        // The map stays consistent even if a holder panicked: every change is one insert.
        Arc::clone(
            lock_unpoisoned(&self.locks)
                .entry(testcase.to_owned())
                .or_default(),
        )
    }
}

/// Receives the events of a simulation, synchronously and in emission order.
///
/// A callback rather than a channel, so that a listener of several simulations can merge their
/// events into one ordered stream: with a channel per simulation, the second run of a testcase
/// could be reported as started before the first run is reported as finished.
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

/// The shared resources of a simulation.
#[derive(Debug, Clone)]
pub struct SimulationContext {
    /// The working directory of the simulator processes.
    pub workspace_root: Utf8PathBuf,
    /// The simulator.
    pub simulator: Simulator,
    /// The run options of every simulation ([`RuntimeOptions::run_defaults`](crate::RuntimeOptions::run_defaults)).
    pub run_defaults: Arc<RunOptions>,
    /// Limits the concurrent simulations and their threads; a paused GUI simulation holds its
    /// permit, and a held simulator one thread of the budget.
    pub limit: SimulationLimit,
    /// The most threads of the budget that one test takes, which caps its share.
    pub max_threads_per_test: NonZeroU32,
    /// Grants the leases of the simulations' threads.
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

/// Runs all tests of `plan` concurrently, bounded by the limit of `context`.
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
    // The tests that have no permit yet, which the free threads are shared among.
    let waiting = Arc::new(AtomicUsize::new(plan.tests.len()));
    // When a test waits for the budget, the tests queued behind it wait too, and are reported
    // with it; the tests before this index have been reported.
    let names: Vec<String> = plan.tests.iter().map(|test| test.name.clone()).collect();
    let mut reported = 0;
    // Permits are handed out in plan order, so tests start in the order they were announced.
    // A test whose testcase runs in another simulation waits in its own task instead, so that it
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
        // Cancellation wins over a free permit, so no test starts after a cancel.
        let Some(permit) = permit else {
            drop(guard);
            for (skipped_index, skipped) in std::iter::once((index, test)).chain(pending.by_ref()) {
                outcomes[skipped_index].1 = cancelled_before_start(&skipped, &context).0;
            }
            break;
        };
        let handle = tasks.spawn(async move { run_locked(&test, &context, guard, permit).await });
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
            // A panicked test keeps the outcome `Failed`; listeners still see it finish.
            Err(error) => {
                tracing::error!(%error, "simulation task failed");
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

/// Spawns the task of `tasks` that runs `test` once it gets its testcase lock `lock`, which
/// another simulation holds, and returns the id of the task.
///
/// The test is one of the `waiting` tests; `reported` tells whether its wait for the budget was
/// reported.
fn spawn_after_lock(
    tasks: &mut JoinSet<(TestOutcome, Vec<Diagnostic>)>,
    test: PlannedTest,
    context: SimulationContext,
    lock: Arc<tokio::sync::Mutex<()>>,
    waiting: Arc<AtomicUsize>,
    reported: bool,
) -> task::Id {
    let handle = tasks.spawn(async move {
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
    });
    handle.id()
}

/// Has the lease provider end its held simulator of the testcase of `test`, if any, so that
/// preparing the output directory doesn't delete it from under the simulator; returns `false`
/// if the simulation is cancelled first.
async fn release_held(test: &PlannedTest, context: &SimulationContext) -> bool {
    tokio::select! {
        biased;
        () = context.cancel.cancelled() => false,
        () = context.leases.release_held(&context.workspace_root, &test.name) => true,
    }
}

/// Where a test that waits for its permit is in the queue of its simulation.
struct Queue<'a> {
    /// Whether the test was reported as waiting for the budget already, behind another test.
    reported: bool,
    /// The tests queued behind it that haven't been reported as waiting.
    behind: &'a [String],
}

/// A permit of the simulation limit for `test`, one of the `waiting` tests without a permit, or
/// `None` if the simulation is cancelled first; and whether it waited for the budget.
///
/// A test takes at most [`SimulationContext::max_threads_per_test`] threads, and a GUI test one,
/// since it starts paused.
/// A test that waits for the budget reports it, unless `queue` says that it was reported, and
/// the tests behind it in `queue`.
/// Either way, the test no longer counts as waiting afterwards.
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
/// A simulator held at the end passes to the lease provider, with one thread of the permit,
/// before the lock is released.
async fn run_locked(
    test: &PlannedTest,
    context: &SimulationContext,
    guard: OwnedMutexGuard<()>,
    permit: SimulationPermit,
) -> (TestOutcome, Vec<Diagnostic>) {
    let (outcome, diagnostics, handover) = run_test(test, context, permit.threads()).await;
    if let Some(handover) = handover {
        tracing::debug!(name = %test.name, "handing over the held simulator");
        context.leases.adopt(HeldRunner {
            test: test.name.clone(),
            workspace_root: Some(context.workspace_root.clone()),
            process: handover.process,
            guard: handover.guard,
            threads: permit.into_budget_permit(),
        });
    } else {
        drop(permit);
    }
    drop(guard);
    (outcome, diagnostics)
}

/// Reports a test that was cancelled before it started; its previous result is kept.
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

/// The severity from which reports stop a simulation with the assertion stop level `level`.
const fn stop_level(level: AssertLevel) -> ReportSeverity {
    match level {
        AssertLevel::Warning => ReportSeverity::Warning,
        AssertLevel::Error => ReportSeverity::Error,
        AssertLevel::Failure => ReportSeverity::Failure,
    }
}

/// Runs one test that holds a simulation permit of `threads` threads; returns its outcome, the
/// problems found, and its simulator if it ended held.
///
/// The test first gets the lease of its threads; a cancel while it waits for the lease counts
/// as a cancel before the start.
/// Its result and [`SimulationEvent::TestFinished`] carry the seed of the run once the simulator
/// was spawned, also if it is cancelled afterwards; a run that failed before has none.
/// A failed test's result and event carry the digest of its `output.txt`, which also holds the
/// message of a failure without an outcome.
/// A passed or failed run's result and event carry its wave file, if it wrote one, and from its
/// run summary the counts of its assertions, if its design has any, and those of its skipped
/// constructs, if it has any.
/// A run that asked for the last result's seed, which had none, adds a note to its diagnostics.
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
    // Only a simulator that ran to an outcome measures the duration of the test.
    let Executed {
        outcome,
        seed,
        handover,
    } = execute(test, context, lease).await;
    // A simulator that didn't run wrote no summary; the file would be an earlier run's.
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
    ) = record_result(test, context, result, ran).await;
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

/// Completes `result` of a run of `test` with the digest of a failed run, and the wave file, the
/// assertion counts, and the counts of the skipped constructs of a run that `ran` to a passed or
/// failed outcome, records it, and returns how recording went and what it added.
async fn record_result(
    test: &PlannedTest,
    context: &SimulationContext,
    mut result: TestResult,
    ran: bool,
) -> (io::Result<()>, Recorded) {
    // Reading `output.txt` and recording, which writes and syncs `results.json`, mustn't block
    // the runtime.
    let results = Arc::clone(&context.results);
    let name = test.name.clone();
    let outcome = result.outcome;
    // A run that the simulator didn't finish, or that was cancelled, may have left a partial file
    // and wrote no summary.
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
    let recorded = task::spawn_blocking(move || {
        let summary = summary_path.as_deref().and_then(summary::read);
        result.wave_path = wave_of.filter(|path| path.is_file());
        result.digest = digest_of.and_then(|(path, level)| {
            read_digest_with(&path, level, summary.as_ref())
                .inspect_err(|error| tracing::debug!(%path, %error, "failed to read the digest"))
                .ok()
        });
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

/// What [`record_result`] added to a result, for [`SimulationEvent::TestFinished`].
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

/// Prepares the output directory, runs the simulator with the run options of `lease`, and reads
/// the results; returns the outcome, the seed once the simulator was spawned, and the simulator
/// if it ended held.
///
/// The lease is kept until the simulator exits or is handed over; a lease that wasn't granted
/// fails the test.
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
                handover: None,
            };
        },
    };
    let (exit_success, handover) = match end {
        SimulatorEnd::Exited { success } => (success, None),
        SimulatorEnd::Held { success, handover } => (success, Some(*handover)),
        SimulatorEnd::Cancelled => {
            return Executed {
                outcome: Ok(TestOutcome::Cancelled),
                seed: Some(seed),
                handover: None,
            };
        },
    };
    Executed {
        outcome: read_outcome(test, exit_success),
        seed: Some(seed),
        handover,
    }
}

/// What [`execute`] learned about a run.
struct Executed {
    /// The outcome, or why the test failed without one.
    outcome: Result<TestOutcome, String>,
    /// The seed, once the simulator was spawned.
    seed: Option<DrawnSeed>,
    /// The simulator, if it ended held.
    handover: Option<Handover>,
}

/// How the simulator of a test ended.
enum SimulatorEnd {
    /// It exited, successfully or not.
    Exited { success: bool },
    /// Its simulation ended while it was held, successfully or not; it lives on.
    Held {
        success: bool,
        handover: Box<Handover>,
    },
    /// It was cancelled.
    Cancelled,
}

/// The simulator of a test that ended held, with the guard of its lease.
struct Handover {
    process: Process,
    guard: Box<dyn Any + Send>,
}

/// Prepares the output directory and runs the simulator with the run options of `lease`, until
/// it exits, is cancelled, or ends held; returns how it ended, with the seed of the run.
///
/// A failure to prepare, lease, build the command line, or spawn the simulator is an error, and
/// the run has no seed.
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
    // Read at the start, so that it is the seed of the result that this run replaces.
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
    tracing::debug!(name = %test.name, ?command, "starting simulation");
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
        HeldOutcome::Ended(process::Outcome::Exited(status)) => SimulatorEnd::Exited {
            success: status.success(),
        },
        HeldOutcome::Ended(process::Outcome::Cancelled) => SimulatorEnd::Cancelled,
        HeldOutcome::Held { status, process } => SimulatorEnd::Held {
            success: status == 0,
            handover: Box::new(Handover {
                process,
                guard: lease.guard,
            }),
        },
    };
    Ok((end, seed))
}

/// The outcome of a simulation of `test` that ended, given whether its exit status was a
/// success, from its `vunit_results`.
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

/// Appends a message to the output file, so that clients showing the output see it.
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
