// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Integration tests of workspaces, which use the fake simulator.
//!
//! They cover the opening of workspaces, the merging and canceling of requests, testcase locks,
//! watching, the lock of the output directory, and the recovery from a crash.

use std::fs;
use std::io;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use libtest_mimic::Trial;
use risim_vunit_frontend::DiagnosticSource;
use risim_vunit_frontend::OpenError;
use risim_vunit_frontend::ProjectSource;
use risim_vunit_frontend::RequestTag;
use risim_vunit_frontend::Runtime;
use risim_vunit_frontend::RuntimeOptions;
use risim_vunit_frontend::SimulationRequest;
use risim_vunit_frontend::TestCounts;
use risim_vunit_frontend::TestOutcome;
use risim_vunit_frontend::Workspace as Handle;
use risim_vunit_frontend::WorkspaceEvent;
use risim_vunit_frontend::WorkspaceEventKind;
use risim_vunit_frontend::builtins;
use risim_vunit_frontend::diagnostics::Severity;
use risim_vunit_frontend::simulator::CheckRunOptions;
use risim_vunit_frontend::simulator::RunOptions;
use risim_vunit_frontend::store::CompileState;
use risim_vunit_frontend::store::OutputLock;
use risim_vunit_frontend::threads::NoLeases;
use risim_vunit_frontend::threads::ThreadBudget;
use risim_vunit_frontend::vhdl_conditional::ToolIdentifiers;
use risim_vunit_frontend::watch::OUTPUT_QUIET;
use tokio::sync::mpsc;

use crate::Workspace;
use crate::run_options;
use crate::simulation_project;
use crate::testbench;
use crate::trial::trial;

pub fn trials() -> Vec<Trial> {
    vec![
        trial(
            "workspace_compiles_and_simulates_with_events",
            workspace_compiles_and_simulates_with_events,
        ),
        trial(
            "workspace_testcases_have_spans",
            workspace_testcases_have_spans,
        ),
        trial("workspace_lock_excludes_a_second_open", workspace_lock),
        trial(
            "workspace_merges_requests_while_compiling",
            workspace_merges_requests_while_compiling,
        ),
        trial(
            "workspace_queues_simulates_with_other_options",
            workspace_queues_simulates_with_other_options,
        ),
        trial(
            "workspace_limits_processes_per_request",
            workspace_limits_processes_per_request,
        ),
        trial(
            "workspace_limits_threads_per_request",
            workspace_limits_threads_per_request,
        ),
        trial("workspace_cancel_all", workspace_cancel_all),
        trial(
            "workspace_cancels_one_request",
            workspace_cancels_one_request,
        ),
        trial(
            "workspace_simulates_the_compiled_project",
            workspace_simulates_the_compiled_project,
        ),
        trial(
            "workspace_keeps_diagnostics_of_files_not_compiled",
            workspace_keeps_diagnostics_of_files_not_compiled,
        ),
        trial(
            "workspace_runs_a_testcase_once_at_a_time",
            workspace_runs_a_testcase_once_at_a_time,
        ),
        trial(
            "workspace_watches_config_and_sources",
            workspace_watches_config_and_sources,
        ),
        trial(
            "workspace_rewatches_a_recreated_directory",
            workspace_rewatches_a_recreated_directory,
        ),
        trial(
            "workspace_recovers_from_a_crash",
            workspace_recovers_from_a_crash,
        ),
        trial(
            "workspace_reopens_a_deleted_output_directory",
            workspace_reopens_a_deleted_output_directory,
        ),
        trial(
            "workspace_cancels_a_compile_when_the_output_directory_goes",
            workspace_cancels_a_compile_when_the_output_directory_goes,
        ),
        trial(
            "workspace_runs_queued_requests_after_the_output_directory_goes",
            workspace_runs_queued_requests_after_the_output_directory_goes,
        ),
        trial(
            "workspace_cancels_simulations_when_the_output_directory_goes",
            workspace_cancels_simulations_when_the_output_directory_goes,
        ),
        trial(
            "workspace_extracts_deleted_builtins",
            workspace_extracts_deleted_builtins,
        ),
        trial(
            "workspace_leaves_a_deleted_root_alone",
            workspace_leaves_a_deleted_root_alone,
        ),
        trial(
            "workspace_closes_when_another_process_takes_the_output",
            workspace_closes_when_another_process_takes_the_output,
        ),
        trial(
            "workspace_reports_config_errors",
            workspace_reports_config_errors,
        ),
        trial(
            "workspace_close_cancels_simulations",
            workspace_close_cancels_simulations,
        ),
        trial(
            "workspace_sees_edits_right_before_a_compile",
            workspace_sees_edits_right_before_a_compile,
        ),
        trial(
            "workspace_without_handles_finishes_and_closes",
            workspace_without_handles_finishes_and_closes,
        ),
        trial(
            "workspace_simulates_with_the_compiled_libraries",
            workspace_simulates_with_the_compiled_libraries,
        ),
        trial(
            "workspace_checks_the_run_options_of_the_config",
            workspace_checks_the_run_options_of_the_config,
        ),
    ]
}

// -------------------------------------------------------------------------------------------------
// Fixture
// -------------------------------------------------------------------------------------------------

/// How long to wait for an event before failing.
const TIMEOUT: Duration = Duration::from_secs(20);

const CONFIG: &str = "risim-config.toml";

/// The owner record that the runtime of the tests writes when it locks an output directory.
const LOCK_OWNER: &str = r#"{"test": true}"#;

/// Creates a runtime with the fake risim-runner.
async fn runtime() -> Runtime {
    runtime_with_defaults(RunOptions::new()).await
}

/// Creates a runtime like [`runtime`] whose simulations all have the run options `run_defaults`.
async fn runtime_with_defaults(run_defaults: RunOptions) -> Runtime {
    runtime_with_check(run_defaults, None).await
}

/// Creates a runtime like [`runtime_with_defaults`] that checks the run options of a configuration
/// with `check_run_options`.
async fn runtime_with_check(
    run_defaults: RunOptions,
    check_run_options: Option<CheckRunOptions>,
) -> Runtime {
    let exe = Utf8PathBuf::from_path_buf(std::env::current_exe().expect("current exe"))
        .expect("UTF-8 path");
    let four = NonZeroUsize::new(4).expect("non-zero");
    Runtime::new(RuntimeOptions {
        analyzer: exe.clone(),
        runner: exe,
        run_defaults,
        check_run_options,
        threads: ThreadBudget::new(NonZeroU32::new(4).expect("non-zero")),
        max_threads_per_test: NonZeroU32::MIN,
        max_parallel_compiles: four,
        leases: Arc::new(NoLeases),
        lock_owner: LOCK_OWNER.to_owned(),
        tool_identifiers: ToolIdentifiers::default(),
    })
    .await
    .expect("create the runtime")
}

/// An open workspace with its events.
struct Session {
    handle: Handle,
    events: mpsc::UnboundedReceiver<WorkspaceEvent>,
}

async fn try_open(
    runtime: &Runtime,
    fixture: &Workspace,
    source: ProjectSource,
) -> Result<Session, OpenError> {
    let (sender, events) = mpsc::unbounded_channel();
    let handle = runtime
        .open_workspace(&fixture.root, source, sender)
        .await?;
    Ok(Session { handle, events })
}

async fn open(runtime: &Runtime, fixture: &Workspace, source: ProjectSource) -> Session {
    try_open(runtime, fixture, source)
        .await
        .expect("open the workspace")
}

fn config_source() -> ProjectSource {
    ProjectSource::ConfigFile(CONFIG.into())
}

fn spec_source(fixture: &Workspace) -> ProjectSource {
    ProjectSource::Spec(fixture.spec.clone())
}

#[expect(clippy::unnecessary_wraps, reason = "requests take optional tags")]
fn tag(name: &str) -> Option<RequestTag> {
    Some(RequestTag(name.to_owned()))
}

fn requests(patterns: &[&str]) -> Vec<SimulationRequest> {
    patterns
        .iter()
        .map(|pattern| SimulationRequest {
            pattern: (*pattern).to_owned(),
            gui: false,
            ..SimulationRequest::default()
        })
        .collect()
}

fn has_tag(tags: &[RequestTag], name: &str) -> bool {
    tags.iter().any(|tag| tag.0 == name)
}

impl Session {
    async fn next(&mut self) -> WorkspaceEventKind {
        tokio::time::timeout(TIMEOUT, self.events.recv())
            .await
            .expect("timed out waiting for an event")
            .expect("the event channel is closed")
            .kind
    }

    /// Collects events up to and including the first one for which `done` returns true.
    async fn until(
        &mut self,
        done: impl Fn(&WorkspaceEventKind) -> bool,
    ) -> Vec<WorkspaceEventKind> {
        let mut events = Vec::new();
        loop {
            let event = self.next().await;
            let stop = done(&event);
            events.push(event);
            if stop {
                return events;
            }
        }
    }

    /// Collects events up to the end of the operation tagged `name`; see [`WorkspaceEventKind`].
    async fn operation(&mut self, name: &str) -> Vec<WorkspaceEventKind> {
        self.until(|event| match event {
            WorkspaceEventKind::SimulationFinished { tags, .. } => has_tag(tags, name),
            WorkspaceEventKind::CompileFinished {
                tags,
                success,
                simulation_patterns,
            } => has_tag(tags, name) && (!success || simulation_patterns.is_none()),
            _ => false,
        })
        .await
    }
}

fn tags_text(tags: &[RequestTag]) -> String {
    tags.iter()
        .map(|tag| tag.0.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

/// Returns the events as text, without changes of testcases and diagnostics, and without thread
/// states.
fn summary(events: &[WorkspaceEventKind]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            WorkspaceEventKind::TestcasesChanged(_)
            | WorkspaceEventKind::DiagnosticsChanged { .. }
            | WorkspaceEventKind::TestThreads { .. } => None,
            WorkspaceEventKind::CompileStarted { tags, total } => {
                Some(format!("compile_started {} {total}", tags_text(tags)))
            },
            WorkspaceEventKind::FileCompiling { file, .. } => Some(format!(
                "compiling {}",
                file.file_name().unwrap_or_default()
            )),
            WorkspaceEventKind::CompileFinished {
                tags,
                success,
                simulation_patterns,
            } => Some(format!(
                "compile_finished {} {success} {simulation_patterns:?}",
                tags_text(tags)
            )),
            WorkspaceEventKind::SimulationStarted { tags, testcases } => Some(format!(
                "simulation_started {} [{}]",
                tags_text(tags),
                testcases.join("; ")
            )),
            WorkspaceEventKind::TestStarted { name, .. } => Some(format!("test_started {name}")),
            WorkspaceEventKind::TestFinished { name, outcome, .. } => {
                Some(format!("test_finished {name} {outcome:?}"))
            },
            WorkspaceEventKind::SimulationFinished {
                tags,
                counts:
                    TestCounts {
                        passed,
                        failed,
                        cancelled,
                    },
            } => Some(format!(
                "simulation_finished {} {passed}/{failed}/{cancelled}",
                tags_text(tags)
            )),
            WorkspaceEventKind::OutputTaken { owner, .. } => {
                Some(format!("output_taken {}", owner.as_deref().unwrap_or("-")))
            },
        })
        .collect()
}

fn testcase_names(event: &WorkspaceEventKind) -> Option<Vec<&str>> {
    match event {
        WorkspaceEventKind::TestcasesChanged(testcases) => Some(
            testcases
                .iter()
                .map(|testcase| testcase.name.as_str())
                .collect(),
        ),
        _ => None,
    }
}

fn simulation_log(fixture: &Workspace) -> Vec<String> {
    fixture
        .take_log()
        .into_iter()
        .filter(|line| line.starts_with("sim"))
        .collect()
}

/// Returns the largest number of processes that ran at once, by their start and end lines in `log`.
fn max_running(log: &[String], start: &str, end: &str) -> usize {
    let mut running = 0_usize;
    let mut max = 0;
    for line in log {
        if line.starts_with(start) {
            running += 1;
            max = max.max(running);
        } else if line.starts_with(end) {
            running = running.saturating_sub(1);
        }
    }
    max
}

fn lock_contents(fixture: &Workspace) -> String {
    fs::read_to_string(fixture.layout.lock_file()).expect("read the lock file")
}

/// Whether the workspace has locked `risim-out/`, and the built-in files in it are complete.
fn output_is_open(fixture: &Workspace) -> bool {
    let builtins = fixture.layout.builtins_root().join(builtins::hash());
    fs::read_to_string(fixture.layout.owner_file()).is_ok_and(|owner| owner == LOCK_OWNER)
        && fs::read_to_string(fixture.layout.lock_file())
            .is_ok_and(|pid| pid.trim() == std::process::id().to_string())
        && builtins::is_complete(&builtins)
}

/// Returns the summary of a compile, tagged `name`, of both files of the simulation project.
fn full_compile(name: &str) -> Vec<String> {
    vec![
        format!("compile_started {name} 2"),
        "compiling tb_implicit.vhd".to_owned(),
        "compiling tb_tests.vhd".to_owned(),
        format!("compile_finished {name} true None"),
    ]
}

/// Waits until `line` appears in the log of the fake simulator.
async fn wait_for_log_line(fixture: &Workspace, line: &str) {
    let path = fixture.root.join(crate::fake_risim::LOG);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let log = fs::read_to_string(&path).unwrap_or_default();
        if log.lines().any(|entry| entry == line) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {line:?} in {log:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// -------------------------------------------------------------------------------------------------
// Trials
// -------------------------------------------------------------------------------------------------

async fn workspace_compiles_and_simulates_with_events() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    fixture.write(CONFIG, "[libraries.lib]\nfiles = [\"tb/*.vhd\"]\n");
    fixture.sim_directive("lib.tb_tests.fail, really", "fail");
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, config_source()).await;

    let first = session.next().await;
    assert_eq!(
        testcase_names(&first).expect("the testcases come first"),
        [
            "lib.tb_implicit.all",
            "lib.tb_tests.pass",
            "lib.tb_tests.fail, really",
            "lib.tb_tests.slow",
        ]
    );
    assert_eq!(session.handle.snapshot().testcases.len(), 4);

    session.handle.simulate(
        requests(&["lib.tb_tests.*", "nothing*"]),
        tag("s"),
        None,
        None,
    );
    let events = summary(&session.operation("s").await);
    assert_eq!(
        events[..5],
        [
            "compile_started s 2",
            "compiling tb_implicit.vhd",
            "compiling tb_tests.vhd",
            "compile_finished s true Some([\"lib.tb_tests.*\", \"nothing*\"])",
            "simulation_started s [lib.tb_tests.fail, really; lib.tb_tests.pass; lib.tb_tests.slow]",
        ]
    );
    // Tests run concurrently, so the order of their events varies.
    let mut tests = events[5..events.len() - 1].to_vec();
    tests.sort();
    assert_eq!(
        tests,
        [
            "test_finished lib.tb_tests.fail, really Failed",
            "test_finished lib.tb_tests.pass Passed",
            "test_finished lib.tb_tests.slow Passed",
            "test_started lib.tb_tests.fail, really",
            "test_started lib.tb_tests.pass",
            "test_started lib.tb_tests.slow",
        ]
    );
    assert_eq!(events[events.len() - 1], "simulation_finished s 2/1/0");

    let snapshot = session.handle.snapshot();
    let outcomes: Vec<(&str, TestOutcome)> = snapshot
        .results
        .iter()
        .map(|(name, result)| (name.as_str(), result.outcome))
        .collect();
    assert_eq!(
        outcomes,
        [
            ("lib.tb_tests.fail, really", TestOutcome::Failed),
            ("lib.tb_tests.pass", TestOutcome::Passed),
            ("lib.tb_tests.slow", TestOutcome::Passed),
        ]
    );
    let simulation = snapshot.diagnostics.get(DiagnosticSource::Simulation);
    assert_eq!(simulation.len(), 1, "{simulation:?}");
    assert_eq!(simulation[0].message, "no testcase matches 'nothing*'");

    session.handle.close().await;
    assert_eq!(lock_contents(&fixture), "");
    assert!(fixture.layout.results_file().is_file());
    assert!(fixture.layout.parse_cache_file().is_file());

    // The results survive a restart.
    let reopened = open(&runtime, &fixture, config_source()).await;
    assert_eq!(reopened.handle.snapshot().results.len(), 3);
    reopened.handle.close().await;
}

/// The messages of a testcase are in the span of its workspace and in its own.
///
/// The trial uses the message about a crash of the simulator.
async fn workspace_testcases_have_spans() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    let test = "lib.tb_tests.pass";
    fixture.sim_directive(test, "abort");
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;
    session
        .handle
        .simulate(requests(&[test]), tag("s"), None, None);
    let events = summary(&session.operation("s").await);
    assert_eq!(
        events.last().map(String::as_str),
        Some("simulation_finished s 0/1/0"),
        "{events:#?}"
    );
    session.handle.close().await;

    let errors = fixture.take_internal_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    let spans = format!(
        r#" workspace{{root="{}"}} test{{name="{test}"}}"#,
        fixture.root
    );
    assert!(errors[0].ends_with(&spans), "{errors:?}");
}

async fn workspace_lock() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    let runtime = runtime().await;
    let first = open(&runtime, &fixture, spec_source(&fixture)).await;
    let pid = lock_contents(&fixture);
    assert_eq!(pid.trim(), std::process::id().to_string());
    let owner_file = fixture.layout.owner_file();
    assert_eq!(
        fs::read_to_string(&owner_file).expect("read the owner record"),
        LOCK_OWNER
    );
    let second = try_open(&runtime, &fixture, spec_source(&fixture)).await;
    assert!(
        matches!(&second, Err(OpenError::Locked { owner: Some(owner), .. }) if owner == LOCK_OWNER),
        "{:?}",
        second.err()
    );
    // The failed open changed nothing.
    assert_eq!(lock_contents(&fixture), pid);
    first.handle.close().await;
    assert!(!owner_file.exists());
    let third = open(&runtime, &fixture, spec_source(&fixture)).await;
    third.handle.close().await;
}

async fn workspace_merges_requests_while_compiling() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    fixture.write(
        "tb/tb_implicit.vhd",
        &format!("-- fake: sleep 600\n{}", testbench("tb_implicit", "")),
    );
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;

    session.handle.compile(tag("a"), None);
    session
        .handle
        .simulate(requests(&["lib.tb_tests.pass"]), tag("b"), None, None);
    session.handle.compile(tag("c"), None);
    session.handle.compile(None, None);
    session.handle.simulate(
        requests(&["lib.tb_implicit.all", "lib.tb_tests.pass"]),
        tag("d"),
        None,
        None,
    );
    let events = summary(&session.operation("d").await);
    assert_eq!(
        events[..7],
        [
            "compile_started a 2",
            "compiling tb_implicit.vhd",
            "compiling tb_tests.vhd",
            "compile_finished a true None",
            "compile_started b,c,d 0",
            "compile_finished b,c,d true Some([\"lib.tb_tests.pass\", \"lib.tb_implicit.all\"])",
            "simulation_started b,c,d [lib.tb_implicit.all; lib.tb_tests.pass]",
        ]
    );
    assert_eq!(events.len(), 12, "{events:#?}");
    assert_eq!(events[11], "simulation_finished b,c,d 2/0/0");
    session.handle.close().await;
}

/// Simulate operations with different run options don't merge, and each runs with its own options.
async fn workspace_queues_simulates_with_other_options() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;
    let at = |pattern: &str, level: &str| {
        requests(&[pattern])
            .into_iter()
            .map(|request| SimulationRequest {
                options: RunOptions::from_iter([("opt-level".to_owned(), level.into())]),
                ..request
            })
            .collect()
    };

    // `d` runs another testcase, so that each run writes an `options.json` of its own.
    // The operations may overlap: `d` can compile and simulate while `b,c` still simulates, and
    // either of them can end first.
    session.handle.compile(tag("a"), None);
    session
        .handle
        .simulate(at("lib.tb_tests.pass", "off"), tag("b"), None, None);
    session
        .handle
        .simulate(at("lib.tb_tests.pass", "off"), tag("c"), None, None);
    session
        .handle
        .simulate(at("lib.tb_implicit.all", "full"), tag("d"), None, None);
    let mut events = Vec::new();
    let mut running = vec!["b", "d"];
    while !running.is_empty() {
        let event = session.next().await;
        if let WorkspaceEventKind::SimulationFinished { tags, .. } = &event {
            running.retain(|name| !has_tag(tags, name));
        }
        events.push(event);
    }
    let events = summary(&events);
    for expected in [
        "compile_started d 0",
        "simulation_finished b,c 1/0/0",
        "simulation_finished d 1/0/0",
    ] {
        assert!(events.contains(&expected.to_owned()), "{events:#?}");
    }
    assert_eq!(
        run_options(&fixture.layout, "lib.tb_tests.pass")["opt-level"],
        "off"
    );
    assert_eq!(
        run_options(&fixture.layout, "lib.tb_implicit.all")["opt-level"],
        "full"
    );
    session.handle.close().await;
}

async fn workspace_limits_processes_per_request() {
    let limited = limited_run(NonZeroUsize::new(1), None).await;
    assert_eq!(max_running(&limited, "start ", "end "), 1, "{limited:#?}");
    assert_eq!(
        max_running(&limited, "simstart ", "simend "),
        1,
        "{limited:#?}"
    );

    // Without a limit of the request, the runtime's limit of four applies.
    let unlimited = limited_run(None, None).await;
    assert!(
        max_running(&unlimited, "start ", "end ") > 1,
        "{unlimited:#?}"
    );
    assert!(
        max_running(&unlimited, "simstart ", "simend ") > 1,
        "{unlimited:#?}"
    );
}

/// The thread cap of a request limits its simulations, but not its compile processes.
async fn workspace_limits_threads_per_request() {
    let limited = limited_run(None, NonZeroU32::new(1)).await;
    assert_eq!(
        max_running(&limited, "simstart ", "simend "),
        1,
        "{limited:#?}"
    );
    assert!(max_running(&limited, "start ", "end ") > 1, "{limited:#?}");
}

/// Runs a simulate operation with the given limits in a new workspace, and returns the log of its
/// processes.
///
/// It compiles two independent libraries and simulates three testcases, and every process takes at
/// least 300 ms.
async fn limited_run(
    max_parallel: Option<NonZeroUsize>,
    threads: Option<NonZeroU32>,
) -> Vec<String> {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    for name in ["tb_implicit", "tb_tests"] {
        let path = format!("tb/{name}.vhd");
        let contents = fs::read_to_string(fixture.root.join(&path)).expect("read the testbench");
        fixture.write(&path, &format!("-- fake: sleep 300\n{contents}"));
    }
    fixture.write(
        "other/tb_other.vhd",
        &format!("-- fake: sleep 300\n{}", testbench("tb_other", "")),
    );
    fixture.spec.add_library("other", ["other/*.vhd"]);
    for test in ["pass", "fail, really", "slow"] {
        fixture.sim_directive(&format!("lib.tb_tests.{test}"), "sleep 300");
    }
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;
    session.handle.simulate(
        requests(&["lib.tb_tests.*"]),
        tag("a"),
        max_parallel,
        threads,
    );
    let events = summary(&session.operation("a").await);
    assert_eq!(
        events.last().map(String::as_str),
        Some("simulation_finished a 3/0/0"),
        "{events:#?}"
    );
    session.handle.close().await;
    fixture.take_log()
}

async fn workspace_cancel_all() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    fixture.write(
        "tb/tb_implicit.vhd",
        &format!("-- fake: hang\n{}", testbench("tb_implicit", "")),
    );
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;

    // A hanging compile with a queued simulation.
    let started = Instant::now();
    session.handle.compile(tag("a"), None);
    session
        .handle
        .simulate(requests(&["*"]), tag("b"), None, None);
    session
        .until(|event| matches!(event, WorkspaceEventKind::FileCompiling { .. }))
        .await;
    session.handle.cancel_all();
    let compile_events = summary(&session.operation("a").await);
    assert_eq!(
        compile_events,
        [
            "compile_finished b false Some([\"*\"])",
            "compile_finished a false None",
        ]
    );
    assert!(started.elapsed() < Duration::from_secs(10));

    // The simulation of one test hangs; the other tests may finish before the cancellation.
    fixture.write("tb/tb_implicit.vhd", &testbench("tb_implicit", ""));
    fixture.sim_directive("lib.tb_tests.slow", "hang");
    session
        .handle
        .simulate(requests(&["lib.tb_tests.*"]), tag("c"), None, None);
    session
        .until(|event| {
            matches!(event, WorkspaceEventKind::TestStarted { name, .. } if name == "lib.tb_tests.slow")
        })
        .await;
    session.handle.cancel_all();
    let simulation_events = summary(&session.operation("c").await);
    assert!(
        simulation_events.contains(&"test_finished lib.tb_tests.slow Cancelled".to_owned()),
        "{simulation_events:#?}"
    );
    let finished = simulation_events.last().expect("events");
    assert!(
        finished.starts_with("simulation_finished c ") && !finished.ends_with("/0"),
        "{finished}"
    );

    // The workspace works after a cancel.
    fixture.write(crate::fake_risim::SIM_DIRECTIVES, "");
    session
        .handle
        .simulate(requests(&["lib.tb_tests.slow"]), tag("d"), None, None);
    let rerun_events = summary(&session.operation("d").await);
    assert_eq!(
        rerun_events.last().map(String::as_str),
        Some("simulation_finished d 1/0/0")
    );
    session.handle.close().await;
}

async fn workspace_cancels_one_request() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    fixture.write(
        "tb/tb_implicit.vhd",
        &format!("-- fake: hang\n{}", testbench("tb_implicit", "")),
    );
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;

    // A hanging compile, and three requests merged into the queued operation.
    session.handle.compile(tag("a"), None);
    session
        .handle
        .simulate(requests(&["*"]), tag("b"), None, None);
    session
        .handle
        .simulate(requests(&["lib.tb_tests.slow"]), tag("e"), None, None);
    session.handle.compile(tag("c"), None);
    session
        .until(|event| matches!(event, WorkspaceEventKind::FileCompiling { .. }))
        .await;

    // Canceling a request of the queued operation ends only that request.
    session.handle.cancel(RequestTag("c".to_owned()));
    assert_eq!(
        summary(&session.operation("c").await),
        ["compile_finished c false Some([\"*\", \"lib.tb_tests.slow\"])"]
    );

    // Canceling the only request of the running compile cancels it, and the queued operation
    // starts.
    // `FileCompiling` is sent before the process reads the file.
    // The test therefore waits until the process hangs: if it replaced the file earlier, this
    // compile would continue with the next file.
    wait_for_log_line(&fixture, "hang").await;
    fixture.write("tb/tb_implicit.vhd", &testbench("tb_implicit", ""));
    fixture.sim_directive("lib.tb_tests.slow", "hang");
    session.handle.cancel(RequestTag("a".to_owned()));
    assert_eq!(
        summary(&session.operation("a").await),
        ["compile_finished a false None"]
    );
    let started = session
        .until(|event| {
            matches!(event, WorkspaceEventKind::TestStarted { name, .. } if name == "lib.tb_tests.slow")
        })
        .await;
    assert!(
        matches!(
            started.last(),
            Some(WorkspaceEventKind::TestStarted { tags, gui: false, .. }) if tags_text(tags) == "b,e"
        ),
        "{started:#?}"
    );

    // Another request shares the simulation, so only the canceled request ends.
    session.handle.cancel(RequestTag("e".to_owned()));
    let detached = session.operation("e").await;
    assert!(
        matches!(
            detached.last(),
            Some(WorkspaceEventKind::SimulationFinished { tags, counts })
                if tags_text(tags) == "e"
                    && counts.cancelled >= 1
                    && counts.passed + counts.failed + counts.cancelled == 4
        ),
        "{detached:#?}"
    );

    // Canceling the last request cancels the simulation.
    session.handle.cancel(RequestTag("b".to_owned()));
    let cancelled = session.operation("b").await;
    for event in &cancelled {
        if let WorkspaceEventKind::TestFinished {
            tags: test_tags, ..
        } = event
        {
            assert_eq!(tags_text(test_tags), "b");
        }
    }
    let cancelled = summary(&cancelled);
    assert!(
        cancelled.contains(&"test_finished lib.tb_tests.slow Cancelled".to_owned()),
        "{cancelled:#?}"
    );
    let finished = cancelled.last().expect("events");
    assert!(
        finished.starts_with("simulation_finished b ") && !finished.ends_with("/0"),
        "{finished}"
    );

    // Canceling a request with an unknown tag, such as one of another client, changes nothing.
    fixture.write(crate::fake_risim::SIM_DIRECTIVES, "");
    fixture.sim_directive("lib.tb_tests.slow", "sleep 300");
    session
        .handle
        .simulate(requests(&["lib.tb_tests.slow"]), tag("f"), None, None);
    session.handle.cancel(RequestTag("other".to_owned()));
    assert_eq!(
        summary(&session.operation("f").await)
            .last()
            .map(String::as_str),
        Some("simulation_finished f 1/0/0")
    );
    session.handle.close().await;
}

async fn workspace_simulates_the_compiled_project() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    fixture.write(
        "tb/tb_implicit.vhd",
        &format!("-- fake: sleep 3000\n{}", testbench("tb_implicit", "")),
    );
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;

    session
        .handle
        .simulate(requests(&["*"]), tag("a"), None, None);
    session
        .until(|event| matches!(event, WorkspaceEventKind::FileCompiling { .. }))
        .await;
    // A testbench added during the compile isn't compiled, so it doesn't run either.
    fixture.write("tb/tb_new.vhd", &testbench("tb_new", ""));
    let events = session.operation("a").await;
    assert!(
        events
            .iter()
            .any(|event| testcase_names(event)
                .is_some_and(|names| names.contains(&"lib.tb_new.all"))),
        "the watcher didn't report the new testbench during the compile: {events:#?}"
    );
    let events = summary(&events);
    assert!(
        events.contains(
            &"simulation_started a [lib.tb_implicit.all; lib.tb_tests.fail, really; \
              lib.tb_tests.pass; lib.tb_tests.slow]"
                .to_owned()
        ),
        "{events:#?}"
    );
    assert_eq!(
        events.last().map(String::as_str),
        Some("simulation_finished a 4/0/0")
    );

    // The next request compiles and runs it.
    session
        .handle
        .simulate(requests(&["lib.tb_new.*"]), tag("b"), None, None);
    assert_eq!(
        summary(&session.operation("b").await)
            .last()
            .map(String::as_str),
        Some("simulation_finished b 1/0/0")
    );
    session.handle.close().await;
}

async fn workspace_keeps_diagnostics_of_files_not_compiled() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    let tests_file = fixture.root.join("tb/tb_tests.vhd");
    let tests_source = fs::read_to_string(&tests_file).expect("read");
    fixture.write(
        "tb/tb_tests.vhd",
        &format!("-- fake: error broken\n{tests_source}"),
    );
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;
    let compile_messages = |current: &Session| {
        current
            .handle
            .snapshot()
            .diagnostics
            .get(DiagnosticSource::Compile)
            .iter()
            .map(|diagnostic| diagnostic.message.clone())
            .collect::<Vec<_>>()
    };

    session.handle.compile(tag("a"), None);
    session.operation("a").await;
    assert_eq!(compile_messages(&session), ["broken"]);

    // `tb_implicit` is compiled first and hangs.
    // The cancellation keeps `tb_tests` from being compiled, so its error stays.
    fixture.write(
        "tb/tb_implicit.vhd",
        &format!("-- fake: hang\n{}", testbench("tb_implicit", "")),
    );
    session.handle.compile(tag("b"), None);
    session
        .until(|event| matches!(event, WorkspaceEventKind::FileCompiling { .. }))
        .await;
    session.handle.cancel_all();
    session.operation("b").await;
    assert_eq!(compile_messages(&session), ["broken"]);

    // A compile that can't be planned keeps all compile diagnostics.
    fixture.write("tb/tb_implicit.vhd", &testbench("tb_implicit", ""));
    fixture.write(
        "tb/tb_tests.vhd",
        &format!("-- fake: error broken\nuse work.pkg_a.all;\n{tests_source}"),
    );
    fixture.write(
        "tb/pkg_a.vhd",
        "use work.pkg_b.all;\npackage pkg_a is end package;\n",
    );
    fixture.write(
        "tb/pkg_b.vhd",
        "use work.pkg_a.all;\npackage pkg_b is end package;\n",
    );
    session.handle.compile(tag("c"), None);
    assert_eq!(
        summary(&session.operation("c").await),
        ["compile_started c 0", "compile_finished c false None"]
    );
    assert!(
        session
            .handle
            .snapshot()
            .diagnostics
            .get(DiagnosticSource::Project)
            .iter()
            .any(|diagnostic| diagnostic.severity == Severity::Error),
        "the cycle isn't reported"
    );
    assert_eq!(compile_messages(&session), ["broken"]);
    session.handle.close().await;
}

async fn workspace_runs_a_testcase_once_at_a_time() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    fixture.sim_directive("lib.tb_tests.slow", "sleep 500");
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;

    session
        .handle
        .simulate(requests(&["lib.tb_tests.slow"]), tag("first"), None, None);
    session
        .until(|event| matches!(event, WorkspaceEventKind::TestStarted { .. }))
        .await;
    session
        .handle
        .simulate(requests(&["lib.tb_tests.slow"]), tag("second"), None, None);
    let events = summary(&session.operation("second").await);
    // The testcase lock is released when the test finishes, before its operation reports the end.
    let first_finished = events
        .iter()
        .position(|event| event == "test_finished lib.tb_tests.slow Passed")
        .expect("the first run finishes first");
    let second_started = events
        .iter()
        .rposition(|event| event == "test_started lib.tb_tests.slow")
        .expect("the second run starts");
    assert!(first_finished < second_started, "{events:#?}");
    assert_eq!(
        events.last().map(String::as_str),
        Some("simulation_finished second 1/0/0")
    );
    assert_eq!(
        simulation_log(&fixture),
        [
            "simstart lib.tb_tests.slow",
            "simend lib.tb_tests.slow",
            "simstart lib.tb_tests.slow",
            "simend lib.tb_tests.slow",
        ]
    );
    session.handle.close().await;
}

fn has_error(event: &WorkspaceEventKind, source: DiagnosticSource) -> bool {
    matches!(
        event,
        WorkspaceEventKind::DiagnosticsChanged { source: changed, diagnostics }
            if *changed == source
                && diagnostics.iter().any(|diagnostic| diagnostic.severity == Severity::Error)
    )
}

async fn workspace_watches_config_and_sources() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    fixture.write(CONFIG, "[libraries.lib]\nfiles = [\"tb/*.vhd\"]\n");
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, config_source()).await;
    let mut events = Vec::new();
    events.extend(session.until(|event| testcase_names(event).is_some()).await);

    // A new testbench.
    fixture.write("tb/tb_new.vhd", &testbench("tb_new", ""));
    events.extend(
        session
            .until(|event| {
                testcase_names(event).is_some_and(|names| names.contains(&"lib.tb_new.all"))
            })
            .await,
    );

    // A broken configuration keeps the last valid project.
    fixture.write(CONFIG, "[libraries.lib\n");
    events.extend(
        session
            .until(|event| has_error(event, DiagnosticSource::Config))
            .await,
    );
    assert_eq!(session.handle.snapshot().testcases.len(), 5);

    // A fixed configuration replaces it.
    fixture.write(CONFIG, "[libraries.lib]\nfiles = [\"tb/tb_tests.vhd\"]\n");
    events.extend(
        session
            .until(|event| {
                matches!(
                    event,
                    WorkspaceEventKind::DiagnosticsChanged { source: DiagnosticSource::Config, diagnostics }
                        if diagnostics.is_empty()
                )
            })
            .await,
    );
    assert_eq!(session.handle.snapshot().testcases.len(), 3);

    // A deleted configuration is an error.
    fs::remove_file(fixture.root.join(CONFIG)).expect("delete the configuration");
    events.extend(
        session
            .until(|event| has_error(event, DiagnosticSource::Config))
            .await,
    );
    assert_eq!(session.handle.snapshot().testcases.len(), 3);

    // Changes never compile anything.
    assert_eq!(summary(&events), Vec::<String>::new());
    session.handle.close().await;
}

async fn workspace_recovers_from_a_crash() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    let runtime = runtime().await;
    let compiled_files = async |name: &str| {
        let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;
        session.handle.compile(tag(name), None);
        let events = summary(&session.operation(name).await);
        session.handle.close().await;
        events
            .iter()
            .filter(|event| event.starts_with("compiling"))
            .count()
    };

    assert_eq!(compiled_files("a").await, 2);
    assert_eq!(compiled_files("b").await, 0);
    // A PID in the lock file means that the owner crashed.
    // The state that it saved after its last compile matches the libraries, so nothing is compiled
    // again.
    fs::write(fixture.layout.lock_file(), "12345\n").expect("write the lock file");
    assert_eq!(compiled_files("c").await, 0);
    // If the owner crashed while it compiled, everything is compiled again.
    let mut state = CompileState::load(&fixture.layout);
    state.compiling = true;
    state.save(&fixture.layout).expect("save the compile state");
    fs::write(fixture.layout.lock_file(), "12345\n").expect("write the lock file");
    assert_eq!(compiled_files("d").await, 2);
}

/// Deletes the directory `path` like `rm -rf`, and tries again if files were created in it
/// meanwhile.
///
/// That can happen when a save started before the workspace noticed the deletion.
/// An example is the save of the parse cache after a compile.
async fn delete(path: &Utf8Path) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match fs::remove_dir_all(path) {
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {
                assert!(
                    Instant::now() < deadline,
                    "failed to delete {path}: {error}"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            },
            result => {
                assert!(result.is_ok(), "failed to delete {path}: {result:?}");
                return;
            },
        }
    }
}

/// Waits long enough that a workspace would have repaired a lost `risim-out/` in the background.
///
/// Tests use it to check that the workspace doesn't do that.
async fn wait_past_the_quiet_period() {
    tokio::time::sleep(OUTPUT_QUIET + Duration::from_millis(500)).await;
}

/// After `risim-out/` was deleted, the next operation opens it again and compiles everything again.
///
/// To open the directory, the operation locks it and extracts the built-in files into it.
async fn workspace_reopens_a_deleted_output_directory() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;
    session
        .handle
        .simulate(requests(&["lib.tb_tests.pass"]), tag("a"), None, None);
    session.operation("a").await;
    assert_eq!(session.handle.snapshot().results.len(), 1);

    // The directory is deleted while the workspace is idle.
    // Nothing is written until the next operation.
    delete(fixture.layout.root()).await;
    wait_past_the_quiet_period().await;
    assert!(!fixture.layout.root().exists());
    session.handle.compile(tag("b"), None);
    assert_eq!(summary(&session.operation("b").await), full_compile("b"));
    assert!(output_is_open(&fixture));
    // The results went with the directory.
    assert!(session.handle.snapshot().results.is_empty());

    // The directory is deleted right before a request, as with `rm -rf risim-out && risim compile`.
    // The request waits until the directory is quiet, and then opens it again.
    delete(fixture.layout.root()).await;
    session.handle.compile(tag("c"), None);
    assert_eq!(summary(&session.operation("c").await), full_compile("c"));
    assert!(output_is_open(&fixture));

    // Only the lock file is deleted.
    fs::remove_file(fixture.layout.lock_file()).expect("delete the lock file");
    session.handle.compile(tag("d"), None);
    assert_eq!(summary(&session.operation("d").await), full_compile("d"));

    session.handle.close().await;
    assert_eq!(lock_contents(&fixture), "");
    assert!(!fixture.layout.owner_file().exists());
    // The state that was saved on closing matches the libraries.
    let mut reopened = open(&runtime, &fixture, spec_source(&fixture)).await;
    reopened.handle.compile(tag("e"), None);
    assert_eq!(
        summary(&reopened.operation("e").await),
        ["compile_started e 0", "compile_finished e true None"]
    );
    reopened.handle.close().await;
}

/// Deletes `risim-out/` and creates an empty one, as another process might do.
async fn replace_output(fixture: &Workspace) {
    delete(fixture.layout.root()).await;
    fs::create_dir_all(fixture.layout.root()).expect("create risim-out");
}

/// Returns the names of the entries of the directory `path`.
fn entries(path: &Utf8Path) -> Vec<String> {
    fs::read_dir(path)
        .expect("read the directory")
        .map(|entry| {
            entry
                .expect("read an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// A compile is canceled if `risim-out/` is replaced while it runs, and writes nothing into the
/// new directory.
///
/// The next request opens the new directory and compiles everything.
async fn workspace_cancels_a_compile_when_the_output_directory_goes() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    fixture.write(
        "tb/tb_implicit.vhd",
        &format!("-- fake: hang\n{}", testbench("tb_implicit", "")),
    );
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;
    session.handle.compile(tag("a"), None);
    session
        .until(|event| matches!(event, WorkspaceEventKind::FileCompiling { .. }))
        .await;
    wait_for_log_line(&fixture, "hang").await;
    fixture.write("tb/tb_implicit.vhd", &testbench("tb_implicit", ""));

    replace_output(&fixture).await;
    let cancelled = session.operation("a").await;
    assert_eq!(summary(&cancelled), ["compile_finished a false None"]);
    // The canceled compile saved neither its state nor the parse cache.
    wait_past_the_quiet_period().await;
    assert_eq!(entries(fixture.layout.root()), Vec::<String>::new());

    session.handle.compile(tag("b"), None);
    let events = session.operation("b").await;
    assert_eq!(summary(&events), full_compile("b"));
    let explained = events.iter().any(|event| {
        matches!(
            event,
            WorkspaceEventKind::DiagnosticsChanged { source: DiagnosticSource::Project, diagnostics }
                if diagnostics.iter().any(|diagnostic| {
                    diagnostic.severity == Severity::Warning
                        && diagnostic.message.contains("cancelled the running compile")
                })
        )
    });
    assert!(explained, "{events:#?}");
    // The next compile removes the warning.
    session.handle.compile(tag("c"), None);
    session.operation("c").await;
    assert!(
        session
            .handle
            .snapshot()
            .diagnostics
            .get(DiagnosticSource::Project)
            .is_empty()
    );
    assert!(output_is_open(&fixture));
    session.handle.close().await;
}

/// If the deletion of `risim-out/` cancels a compile, the request that is queued behind it still
/// runs.
///
/// It opens the directory again first.
async fn workspace_runs_queued_requests_after_the_output_directory_goes() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    fixture.write(
        "tb/tb_implicit.vhd",
        &format!("-- fake: hang\n{}", testbench("tb_implicit", "")),
    );
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;
    session.handle.compile(tag("a"), None);
    session
        .until(|event| matches!(event, WorkspaceEventKind::FileCompiling { .. }))
        .await;
    wait_for_log_line(&fixture, "hang").await;
    session.handle.compile(tag("b"), None);
    fixture.write("tb/tb_implicit.vhd", &testbench("tb_implicit", ""));

    delete(fixture.layout.root()).await;
    let mut expected = vec!["compile_finished a false None".to_owned()];
    expected.extend(full_compile("b"));
    assert_eq!(summary(&session.operation("b").await), expected);
    assert!(output_is_open(&fixture));
    session.handle.close().await;
}

/// Simulations are canceled if `risim-out/` is replaced while they run, and don't save their
/// results.
async fn workspace_cancels_simulations_when_the_output_directory_goes() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    fixture.sim_directive("lib.tb_tests.slow", "hang");
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;
    session
        .handle
        .simulate(requests(&["lib.tb_tests.slow"]), tag("a"), None, None);
    session
        .until(|event| matches!(event, WorkspaceEventKind::TestStarted { .. }))
        .await;
    wait_for_log_line(&fixture, "hang").await;
    // The parse cache is saved after the compile, and nothing stops that save once it has started.
    // The test therefore waits for the file before it replaces the directory.
    let parse_cache = fixture.layout.parse_cache_file();
    let deadline = Instant::now() + TIMEOUT;
    while !parse_cache.is_file() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the parse cache"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    replace_output(&fixture).await;
    assert_eq!(
        summary(&session.operation("a").await),
        [
            "test_finished lib.tb_tests.slow Cancelled",
            "simulation_finished a 0/0/1",
        ]
    );
    wait_past_the_quiet_period().await;
    assert_eq!(entries(fixture.layout.root()), Vec::<String>::new());
    session.handle.compile(tag("b"), None);
    assert_eq!(summary(&session.operation("b").await), full_compile("b"));
    assert!(session.handle.snapshot().results.is_empty());
    session.handle.close().await;
}

/// The next operation extracts deleted built-in files again, but doesn't compile anything again.
async fn workspace_extracts_deleted_builtins() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;
    session.handle.compile(tag("a"), None);
    assert_eq!(summary(&session.operation("a").await), full_compile("a"));

    let builtins_root = fixture.layout.builtins_root();
    delete(&builtins_root).await;
    wait_past_the_quiet_period().await;
    assert!(!builtins_root.exists());
    session.handle.compile(tag("b"), None);
    assert_eq!(
        summary(&session.operation("b").await),
        ["compile_started b 0", "compile_finished b true None"]
    );
    assert!(output_is_open(&fixture));

    // The built-in files are deleted right before a request.
    delete(&builtins_root).await;
    session.handle.compile(tag("c"), None);
    assert_eq!(
        summary(&session.operation("c").await),
        ["compile_started c 0", "compile_finished c true None"]
    );
    assert!(output_is_open(&fixture));

    // Only a part of the built-in files is deleted, as after an interrupted deletion.
    let builtins = builtins_root.join(builtins::hash());
    delete(&builtins.join("vhdl/check")).await;
    session.handle.compile(tag("d"), None);
    assert_eq!(
        summary(&session.operation("d").await),
        ["compile_started d 0", "compile_finished d true None"]
    );
    assert!(builtins::is_complete(&builtins));
    session.handle.close().await;
}

/// A workspace doesn't create its deleted root directory again; its operations fail and say why.
async fn workspace_leaves_a_deleted_root_alone() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;
    session.handle.compile(tag("a"), None);
    session.operation("a").await;

    delete(&fixture.root).await;
    wait_past_the_quiet_period().await;
    assert!(
        !fixture.root.exists(),
        "{:?}",
        walkdir::WalkDir::new(&fixture.root)
            .into_iter()
            .filter_map(Result::ok)
            .map(|entry| entry.path().to_owned())
            .collect::<Vec<_>>()
    );
    session.handle.compile(tag("b"), None);
    let events = session.operation("b").await;
    assert_eq!(
        summary(&events),
        ["compile_started b 0", "compile_finished b false None"]
    );
    let project = session.handle.snapshot();
    let project = project.diagnostics.get(DiagnosticSource::Project);
    assert!(
        project.iter().any(|diagnostic| {
            diagnostic.severity == Severity::Error
                && diagnostic.message.contains("the workspace root is gone")
        }),
        "{project:#?}"
    );
    session.handle.close().await;
    assert!(!fixture.root.exists());
}

/// A workspace closes if another process locks its `risim-out/` after a deletion.
///
/// The last event names the owner of the lock.
async fn workspace_closes_when_another_process_takes_the_output() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;
    session.handle.compile(tag("a"), None);
    session.operation("a").await;

    delete(fixture.layout.root()).await;
    let (other, _) = OutputLock::acquire(&fixture.layout, "other").expect("take the lock");
    session.handle.compile(tag("b"), None);
    let mut events = Vec::new();
    while let Some(event) = tokio::time::timeout(TIMEOUT, session.events.recv())
        .await
        .expect("timed out waiting for the workspace to close")
    {
        events.push(event.kind);
    }
    assert_eq!(
        summary(&events),
        [
            "compile_started b 0",
            "compile_finished b false None",
            "output_taken other"
        ]
    );
    // The other owner's files are untouched.
    assert_eq!(
        fs::read_to_string(fixture.layout.owner_file()).expect("read the owner record"),
        "other"
    );
    other.release();
    // The workspace can be opened again after the other process has released the lock.
    let reopened = open(&runtime, &fixture, spec_source(&fixture)).await;
    reopened.handle.close().await;
}

async fn workspace_reports_config_errors() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    let runtime = runtime().await;

    let missing = try_open(&runtime, &fixture, config_source()).await;
    assert!(
        matches!(missing, Err(OpenError::Config(_))),
        "{:?}",
        missing.err()
    );
    assert!(!fixture.layout.lock_file().exists());

    let missing_root = fixture.root.join("missing");
    let (sender, _events) = mpsc::unbounded_channel();
    let without_root = runtime
        .open_workspace(&missing_root, spec_source(&fixture), sender)
        .await;
    assert!(
        matches!(without_root, Err(OpenError::Io { .. })),
        "{:?}",
        without_root.err()
    );
    assert!(!missing_root.exists());

    fixture.write(CONFIG, "[libraries.lib\n");
    let mut session = open(&runtime, &fixture, config_source()).await;
    let opened = session
        .until(|event| has_error(event, DiagnosticSource::Config))
        .await;
    assert_eq!(testcase_names(&opened[0]), Some(Vec::new()));
    session.handle.compile(tag("a"), None);
    assert_eq!(
        summary(&session.operation("a").await),
        ["compile_started a 0", "compile_finished a false None"]
    );
    session.handle.close().await;
}

async fn workspace_close_cancels_simulations() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    fixture.sim_directive("lib.tb_tests.slow", "hang");
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;
    session
        .handle
        .simulate(requests(&["lib.tb_tests.slow"]), tag("a"), None, None);
    session
        .until(|event| matches!(event, WorkspaceEventKind::TestStarted { .. }))
        .await;
    let started = Instant::now();
    let other_handle = session.handle.clone();
    let Session { handle, mut events } = session;
    handle.close().await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(lock_contents(&fixture), "");
    let mut remaining = Vec::new();
    while let Ok(event) = events.try_recv() {
        remaining.push(event.kind);
    }
    assert_eq!(
        summary(&remaining),
        [
            "test_finished lib.tb_tests.slow Cancelled",
            "simulation_finished a 0/0/1",
        ]
    );
    // Requests to a closed workspace are ignored.
    other_handle.compile(tag("b"), None);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), events.recv())
            .await
            .is_ok_and(|event| event.is_none())
    );
}

async fn workspace_sees_edits_right_before_a_compile() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;
    session.handle.compile(tag("a"), None);
    session.operation("a").await;

    // The compile follows immediately, so the watcher has no time to report the edit.
    fixture.write(
        "tb/tb_implicit.vhd",
        &format!("-- edited\n{}", testbench("tb_implicit", "")),
    );
    session.handle.compile(tag("b"), None);
    assert_eq!(
        summary(&session.operation("b").await),
        [
            "compile_started b 1",
            "compiling tb_implicit.vhd",
            "compile_finished b true None",
        ]
    );
    session.handle.close().await;
}

async fn workspace_without_handles_finishes_and_closes() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    fixture.sim_directive("lib.tb_tests.slow", "sleep 300");
    let runtime = runtime().await;
    let Session { handle, mut events } = open(&runtime, &fixture, spec_source(&fixture)).await;
    handle.simulate(requests(&["lib.tb_tests.slow"]), tag("a"), None, None);
    drop(handle);

    // The simulation isn't canceled, and the workspace closes when it is done.
    let mut remaining = Vec::new();
    while let Some(event) = tokio::time::timeout(TIMEOUT, events.recv())
        .await
        .expect("timed out waiting for the workspace to close")
    {
        remaining.push(event.kind);
    }
    assert_eq!(
        summary(&remaining).last().map(String::as_str),
        Some("simulation_finished a 1/0/0")
    );
    assert_eq!(lock_contents(&fixture), "");
}

async fn workspace_rewatches_a_recreated_directory() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    let runtime = runtime().await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;

    // The directory is deleted and created again within one debounce period, as by a branch switch.
    let tb = fixture.root.join("tb");
    fs::remove_dir_all(&tb).expect("delete tb");
    simulation_project(&mut fixture);
    tokio::time::sleep(Duration::from_secs(1)).await;

    // The recreated directory is watched again.
    fixture.write("tb/tb_new.vhd", &testbench("tb_new", ""));
    session
        .until(|event| testcase_names(event).is_some_and(|names| names.contains(&"lib.tb_new.all")))
        .await;
    session.handle.close().await;
}

/// Simulations use the libraries that the workspace compiled.
///
/// Their run options are those of the runtime, overridden by those of the project.
async fn workspace_simulates_with_the_compiled_libraries() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    fixture.spec.sim_options.run_options =
        Some(RunOptions::from_iter([("jit".to_owned(), "eager".into())]));
    let runtime = runtime_with_defaults(RunOptions::from_iter([
        ("jit".to_owned(), "off".into()),
        ("opt.mir".to_owned(), "off".into()),
    ]))
    .await;
    let mut session = open(&runtime, &fixture, spec_source(&fixture)).await;

    session
        .handle
        .simulate(requests(&["lib.tb_tests.pass"]), tag("a"), None, None);
    let first = summary(&session.operation("a").await);
    assert_eq!(
        first.last().map(String::as_str),
        Some("simulation_finished a 1/0/0")
    );
    let compiled = fixture.take_log();
    assert_eq!(
        compiled
            .iter()
            .filter(|line| line.starts_with("start "))
            .count(),
        2,
        "{compiled:?}"
    );

    session
        .handle
        .simulate(requests(&["lib.tb_tests.pass"]), tag("b"), None, None);
    let events = summary(&session.operation("b").await);
    assert_eq!(
        events,
        [
            "compile_started b 0",
            "compile_finished b true Some([\"lib.tb_tests.pass\"])",
            "simulation_started b [lib.tb_tests.pass]",
            "test_started lib.tb_tests.pass",
            "test_finished lib.tb_tests.pass Passed",
            "simulation_finished b 1/0/0",
        ]
    );
    // The libraries of the first simulation are up to date.
    let log = fixture.take_log();
    assert!(
        !log.iter().any(|line| line.starts_with("start ")),
        "{log:?}"
    );
    let options = run_options(&fixture.layout, "lib.tb_tests.pass");
    assert_eq!(
        options["workdir"],
        fixture.layout.library_dir("lib").as_str()
    );
    assert!(
        options["generics"]
            .as_array()
            .expect("the generics")
            .iter()
            .any(|generic| generic
                .as_str()
                .is_some_and(|generic| generic.starts_with("runner_cfg="))),
        "{options}"
    );
    assert_eq!(options["tops"], serde_json::json!(["vhdl:tb_tests(tb)"]));
    assert_eq!(options["jit"], "eager");
    assert_eq!(options["opt.mir"], "off");
    session.handle.close().await;
}

/// Rejects the run option `opt.bad`.
fn reject_bad(options: &RunOptions) -> Result<(), String> {
    if options.contains_key("opt.bad") {
        Err("unknown optimization `bad`".to_owned())
    } else {
        Ok(())
    }
}

/// The table `[options]` of the configuration overrides run options of the runtime.
///
/// A key that the runtime's check rejects is a configuration error and isn't used.
async fn workspace_checks_the_run_options_of_the_config() {
    let mut fixture = Workspace::new().await;
    simulation_project(&mut fixture);
    fixture.write(
        CONFIG,
        "[libraries.lib]\nfiles = [\"tb/*.vhd\"]\n\n[options]\nopt-level = \"off\"\n\n\
         [options.opt]\nwake-guards = \"on\"\nbad = \"on\"\n",
    );
    let runtime = runtime_with_check(
        RunOptions::from_iter([
            ("jit".to_owned(), "off".into()),
            ("opt.mir".to_owned(), "off".into()),
        ]),
        Some(reject_bad),
    )
    .await;
    let mut session = open(&runtime, &fixture, config_source()).await;
    session
        .until(|event| has_error(event, DiagnosticSource::Config))
        .await;
    let snapshot = session.handle.snapshot();
    let config = snapshot.diagnostics.get(DiagnosticSource::Config);
    let messages: Vec<&str> = config
        .iter()
        .map(|diagnostic| diagnostic.message.as_str())
        .collect();
    assert_eq!(
        messages,
        ["invalid 'bad' in [options.opt]: unknown optimization `bad`"]
    );

    session
        .handle
        .simulate(requests(&["lib.tb_tests.pass"]), tag("a"), None, None);
    let events = summary(&session.operation("a").await);
    assert_eq!(
        events.last().map(String::as_str),
        Some("simulation_finished a 1/0/0")
    );
    let options = run_options(&fixture.layout, "lib.tb_tests.pass");
    assert_eq!(options["jit"], "off");
    assert_eq!(options["opt-level"], "off");
    assert_eq!(options["opt.wake-guards"], "on");
    // The project's `opt-level` drops the runtime's `opt.mir`.
    assert_eq!(options.get("opt.mir"), None);
    assert_eq!(options.get("opt.bad"), None);
    session.handle.close().await;
}
