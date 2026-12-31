// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Runs a project with the real analyzer and risim-runner through the public workspace API.
//!
//! [`simulate_all`] runs all testcases of a project, and [`Outcome`] checks the results.
//! The runners use a free plan and a slot directory of their own; see [`isolate_slots`].

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use risim_vunit_frontend::DiagnosticSource;
use risim_vunit_frontend::ProjectSource;
use risim_vunit_frontend::RequestTag;
use risim_vunit_frontend::Runtime;
use risim_vunit_frontend::RuntimeOptions;
use risim_vunit_frontend::SimulationRequest;
use risim_vunit_frontend::TestDigest;
use risim_vunit_frontend::TestOutcome;
use risim_vunit_frontend::Workspace;
use risim_vunit_frontend::WorkspaceEvent;
use risim_vunit_frontend::WorkspaceEventKind;
use risim_vunit_frontend::diagnostics::Severity;
use risim_vunit_frontend::simulator::RunOptions;
use risim_vunit_frontend::spec::ConfigurationSpec;
use risim_vunit_frontend::spec::ProjectSpec;
use risim_vunit_frontend::spec::TestConfigSpec;
use risim_vunit_frontend::threads::NoLeases;
use risim_vunit_frontend::threads::ThreadBudget;
use risim_vunit_frontend::vhdl_conditional::ToolIdentifiers;
use tokio::sync::mpsc;

/// The environment variable naming the risim-runner executable.
pub const RISIM_RUNNER: &str = "RISIM_RUNNER";

/// The environment variable naming the analyzer, the riSim CLI `risim`.
pub const RISIM_ANALYZER: &str = "RISIM_ANALYZER";

/// The environment variable that sets the threads of the free plan in debug builds of risim-runner.
const RISIM_FREE_THREADS: &str = "RISIM_FREE_THREADS";

/// The environment variable that sets the slot directory in debug builds of risim-runner.
const RISIM_SLOT_DIR: &str = "RISIM_SLOT_DIR";

/// How long a whole simulate operation may take.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(900);

const TAG: &str = "acceptance";

/// The directory of the upstream VHDL libraries.
pub fn vhdl_dir() -> Utf8PathBuf {
    Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("vunit/vhdl")
}

/// The directory of the acceptance fixtures.
pub fn fixtures_dir() -> Utf8PathBuf {
    Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/acceptance")
}

/// A temporary workspace root.
///
/// As in `test_artificial.py`, its name contains a space, to check that such paths work.
pub struct Root {
    _temp: tempfile::TempDir,
    pub path: Utf8PathBuf,
}

impl Root {
    pub fn new() -> Self {
        let temp = tempfile::Builder::new()
            .disable_cleanup(env::var_os("ACCEPTANCE_KEEP").is_some())
            .prefix("risim acceptance ")
            .tempdir()
            .expect("create a temporary directory");
        let path = Utf8Path::from_path(temp.path())
            .expect("UTF-8 path")
            .to_owned();
        Self { _temp: temp, path }
    }
}

/// The number of logical cores, which a runtime uses as its limit of simulations and compiles that
/// run at once.
fn parallelism() -> NonZeroUsize {
    std::thread::available_parallelism().unwrap_or(NonZeroUsize::new(4).expect("non-zero"))
}

/// Gives the runners of this process a free plan and a slot directory of their own.
///
/// The free plan normally has 2 threads, which all riSim processes on the machine share.
/// Without this function, the runners would wait for each other and for other processes, and other
/// processes would wait for them.
/// The function therefore sets `RISIM_FREE_THREADS` to the number of simulations that a runtime
/// runs at once ([`parallelism`]), and `RISIM_SLOT_DIR` to a new temporary directory.
/// The directory is deleted when the returned value is dropped.
///
/// Only debug builds of risim-runner read these variables.
/// With a release build, the tests share the 2 threads of the machine.
///
/// # Safety
///
/// No other threads may exist, as for [`env::set_var`].
pub unsafe fn isolate_slots() -> tempfile::TempDir {
    let slots = tempfile::Builder::new()
        .prefix("risim-acceptance-slots-")
        .tempdir()
        .expect("create the slot directory");
    // SAFETY: The caller guarantees that no other threads exist.
    // The runners inherit the variables.
    unsafe {
        env::set_var(RISIM_FREE_THREADS, parallelism().to_string());
    }
    // SAFETY: As above.
    unsafe {
        env::set_var(RISIM_SLOT_DIR, slots.path());
    }
    slots
}

/// Creates a runtime with the risim-runner that [`RISIM_RUNNER`] names and the analyzer that
/// [`RISIM_ANALYZER`] names.
pub async fn runtime() -> Runtime {
    let runner = Utf8PathBuf::from(env::var(RISIM_RUNNER).expect("RISIM_RUNNER"));
    let analyzer = Utf8PathBuf::from(env::var(RISIM_ANALYZER).expect("RISIM_ANALYZER"));
    let parallelism = parallelism();
    Runtime::new(RuntimeOptions {
        analyzer,
        runner,
        run_defaults: RunOptions::new(),
        check_run_options: None,
        threads: ThreadBudget::new(
            NonZeroU32::try_from(u32::try_from(parallelism.get()).unwrap_or(u32::MAX))
                .expect("non-zero"),
        ),
        max_threads_per_test: NonZeroU32::MIN,
        max_parallel_compiles: parallelism,
        leases: Arc::new(NoLeases),
        lock_owner: r#"{"acceptance": true}"#.to_owned(),
        tool_identifiers: ToolIdentifiers::default(),
    })
    .await
    .expect("create the runtime")
}

async fn open(
    runtime: &Runtime,
    root: &Utf8Path,
    spec: &ProjectSpec,
) -> (Workspace, mpsc::UnboundedReceiver<WorkspaceEvent>) {
    let (sender, events) = mpsc::unbounded_channel();
    let workspace = runtime
        .open_workspace(root, ProjectSource::Spec(spec.clone()), sender)
        .await
        .expect("open the workspace");
    (workspace, events)
}

/// Returns the names of the testcases of `spec`.
///
/// They are those that VUnit's `get_tests()` returns before any configuration is added.
pub async fn testcase_names(runtime: &Runtime, root: &Utf8Path, spec: &ProjectSpec) -> Vec<String> {
    let (workspace, _events) = open(runtime, root, spec).await;
    let names = workspace
        .snapshot()
        .testcases
        .iter()
        .map(|testcase| testcase.name.clone())
        .collect();
    workspace.close().await;
    names
}

/// Returns the tests of the testbench `testbench` (`lib.tb`) among `names`, without the prefix of
/// the testbench.
pub fn tests_of<'name>(names: &'name [String], testbench: &str) -> Vec<&'name str> {
    let prefix = format!("{testbench}.");
    names
        .iter()
        .filter_map(|name| name.strip_prefix(&prefix))
        .collect()
}

/// Testcases whose outcome with riSim differs from the one that upstream VUnit expects.
///
/// The lists of such testcases give the reason in a comment that starts with `risim:`.
/// There is one reason at the moment:
///
/// - **instance name:** the testcase seeds its random generator with `'INSTANCE_NAME`.
///   The name differs from the one for which upstream chose the expected outcome, so the testcase
///   draws other values.
#[derive(Debug, Clone, Copy)]
pub enum RisimDeviations {
    /// Every testcase has its upstream outcome.
    None,
    /// These testcases fail, and all others have their upstream outcome.
    ///
    /// An entry that ends with `.`, such as `lib.tb.`, stands for all testcases of the testbench.
    Failing(&'static [&'static str]),
}

impl RisimDeviations {
    /// Changes the outcomes in `expected` from the upstream ones to those of riSim.
    fn apply(self, expected: &mut BTreeMap<String, TestOutcome>) {
        match self {
            Self::None => {},
            Self::Failing(names) => {
                for (name, outcome) in expected.iter_mut() {
                    let listed = |entry: &&str| {
                        if entry.ends_with('.') {
                            name.starts_with(entry)
                        } else {
                            name == entry
                        }
                    };
                    if names.iter().any(listed) {
                        *outcome = TestOutcome::Failed;
                    }
                }
            },
        }
    }
}

/// The results of a simulate operation for all testcases.
pub struct Outcome {
    /// The outcome of every testcase that ran.
    pub outcomes: BTreeMap<String, TestOutcome>,
    /// The simulator output file of every testcase that ran.
    pub output_paths: BTreeMap<String, Utf8PathBuf>,
    /// The digest of every testcase that ran and has one.
    pub digests: BTreeMap<String, TestDigest>,
    /// Errors of all sources, and warnings of the configuration and simulation sets.
    pub problems: Vec<String>,
}

/// Opens a workspace at `root` with `spec`, compiles and simulates all testcases, and closes it.
pub async fn simulate_all(runtime: &Runtime, root: &Utf8Path, spec: &ProjectSpec) -> Outcome {
    let (workspace, mut events) = open(runtime, root, spec).await;
    workspace.simulate(
        vec![SimulationRequest {
            pattern: "*".to_owned(),
            gui: false,
            ..SimulationRequest::default()
        }],
        Some(RequestTag(TAG.to_owned())),
        None,
        None,
    );

    let mut outcome = Outcome {
        outcomes: BTreeMap::new(),
        output_paths: BTreeMap::new(),
        digests: BTreeMap::new(),
        problems: Vec::new(),
    };
    let deadline = tokio::time::Instant::now() + OPERATION_TIMEOUT;
    let mut running = BTreeMap::new();
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv()).await;
        if event.is_err() {
            workspace.cancel_all();
        }
        assert!(
            event.is_ok(),
            "timed out; still running: {:?}",
            running.keys().collect::<Vec<_>>()
        );
        let event = event
            .expect("checked above")
            .expect("the workspace closed early");
        match event.kind {
            WorkspaceEventKind::TestStarted {
                name, output_path, ..
            } => {
                running.insert(name, output_path);
            },
            WorkspaceEventKind::TestFinished {
                name,
                outcome: test_outcome,
                output_path,
                digest,
                ..
            } => {
                running.remove(&name);
                if let Some(digest) = digest {
                    outcome.digests.insert(name.clone(), *digest);
                }
                outcome.output_paths.insert(name.clone(), output_path);
                outcome.outcomes.insert(name, test_outcome);
            },
            WorkspaceEventKind::CompileFinished { tags, success, .. }
                if !success && has_tag(&tags) =>
            {
                break;
            },
            WorkspaceEventKind::SimulationFinished { tags, .. } if has_tag(&tags) => break,
            _ => {},
        }
    }

    let snapshot = workspace.snapshot();
    for (source, diagnostics) in snapshot.diagnostics.iter() {
        let warnings_count = matches!(
            source,
            DiagnosticSource::Config | DiagnosticSource::Simulation
        );
        for diagnostic in diagnostics {
            if diagnostic.severity == Severity::Error
                || (warnings_count && diagnostic.severity == Severity::Warning)
            {
                outcome.problems.push(format!("{source:?}: {diagnostic}"));
            }
        }
    }
    workspace.close().await;
    outcome
}

fn has_tag(tags: &[RequestTag]) -> bool {
    tags.iter().any(|tag| tag.0 == TAG)
}

impl Outcome {
    /// Checks that there are no problems, and that all testcases passed except those in `failing`,
    /// which must have failed.
    ///
    /// `risim` changes the expected outcomes.
    pub fn assert_all_pass_except(&self, failing: &[&str], risim: RisimDeviations) {
        let expected: BTreeMap<String, TestOutcome> = self
            .outcomes
            .keys()
            .map(|name| {
                let outcome = if failing.contains(&name.as_str()) {
                    TestOutcome::Failed
                } else {
                    TestOutcome::Passed
                };
                (name.clone(), outcome)
            })
            .collect();
        for name in failing {
            assert!(
                self.outcomes.contains_key(*name),
                "expected failure {name} didn't run"
            );
        }
        self.assert_outcomes(&expected, risim);
    }

    /// Checks that there are no problems, and that exactly the testcases of `upstream` ran, with
    /// these outcomes.
    ///
    /// `risim` changes the expected outcomes.
    /// The panic message contains the end of the output of each testcase with an unexpected
    /// outcome.
    pub fn assert_outcomes(
        &self,
        upstream: &BTreeMap<String, TestOutcome>,
        risim: RisimDeviations,
    ) {
        let mut expected = upstream.clone();
        risim.apply(&mut expected);
        assert_eq!(self.problems, Vec::<String>::new(), "diagnostics");
        assert!(!self.outcomes.is_empty(), "no testcase ran");
        let mut report = String::new();
        let mut names: Vec<&String> = self.outcomes.keys().chain(expected.keys()).collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            let (actual, wanted) = (self.outcomes.get(name), expected.get(name));
            if actual != wanted {
                let tail = self
                    .output_paths
                    .get(name)
                    .map_or_else(String::new, |path| {
                        let contents = fs::read_to_string(path).unwrap_or_default();
                        let lines: Vec<&str> = contents.lines().collect();
                        lines[lines.len().saturating_sub(8)..].join("\n    ")
                    });
                writeln!(
                    report,
                    "{name}: expected {wanted:?}, got {actual:?}\n    {tail}"
                )
                .expect("write to a string");
            }
        }
        assert!(report.is_empty(), "unexpected outcomes:\n{report}");
    }
}

/// Returns a map from testcase names to outcomes.
pub fn outcomes(pairs: &[(&str, TestOutcome)]) -> BTreeMap<String, TestOutcome> {
    pairs
        .iter()
        .map(|&(name, outcome)| (name.to_owned(), outcome))
        .collect()
}

/// Returns generic values from `(name, value)` pairs.
pub fn generics(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

/// Returns a test configuration of `target` (`lib.tb` or `lib.tb.test`) that changes nothing yet.
pub fn target(target: &str) -> TestConfigSpec {
    TestConfigSpec {
        target: target.to_owned(),
        ..TestConfigSpec::default()
    }
}

/// Returns a configuration named `name` that changes nothing yet.
pub fn config(name: &str) -> ConfigurationSpec {
    ConfigurationSpec {
        name: name.to_owned(),
        ..ConfigurationSpec::default()
    }
}

/// Returns the sorted paths of the `.vhd` files in `dir`, without those for which `skip` is true.
pub fn vhd_files(dir: &Utf8Path, skip: impl Fn(&str) -> bool) -> Vec<String> {
    files_with_extension(dir, "vhd")
        .into_iter()
        .filter(|path| !skip(path.file_name().unwrap_or_default()))
        .map(String::from)
        .collect()
}

/// Returns the sorted paths of the files with `extension` in `dir`.
pub fn files_with_extension(dir: &Utf8Path, extension: &str) -> Vec<Utf8PathBuf> {
    let mut files: Vec<Utf8PathBuf> = fs::read_dir(dir)
        .expect("read the directory")
        .map(|entry| Utf8PathBuf::from_path_buf(entry.expect("entry").path()).expect("UTF-8"))
        .filter(|path| path.extension() == Some(extension))
        .collect();
    files.sort();
    files
}
