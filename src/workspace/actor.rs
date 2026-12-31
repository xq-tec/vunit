// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The task that owns the state of a workspace.
//!
//! The [`Actor`] handles the commands of the [`Workspace`](super::Workspace) handles, the progress
//! reports of its compile and simulation tasks, and file system events.
//! After every change, it publishes a new [`Snapshot`] and sends the events.
//! Before each event of an operation, it sends the diagnostics that have changed, so that clients
//! see both in the right order.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::io;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::OpenError;
use super::Opened;
use super::Reopened;
use super::RequestTag;
use super::Snapshot;
use super::WorkspaceEvent;
use super::WorkspaceEventKind;
use super::loader::Loaded;
use super::loader::Loader;
use super::loader::Model;
use super::operation::Operation;
use super::reopen_output;
use crate::bug::bug;
use crate::builtins;
use crate::compile;
use crate::compile::CompileContext;
use crate::compile::CompileEvent;
use crate::compile::CompileReport;
use crate::compile::CompileStatus;
use crate::compile::FileStatus;
use crate::compile::PlanInput;
use crate::compile::VunitSelection;
use crate::diagnostics::Diagnostic;
use crate::diagnostics::DiagnosticSource;
use crate::diagnostics::error_chain;
use crate::discovery::Testcase;
use crate::runner;
use crate::runner::SimulationContext;
use crate::runner::SimulationEvent;
use crate::runner::SimulationEvents;
use crate::runner::SimulationInput;
use crate::runner::SimulationPlan;
use crate::runner::SimulationRequest;
use crate::runner::TestcaseLocks;
use crate::runtime::ProcessLimit;
use crate::runtime::Runtime;
use crate::simulator::RunOptions;
use crate::store::CompileState;
use crate::store::FileKey;
use crate::store::OutputLayout;
use crate::store::OutputLock;
use crate::store::ResultStore;
use crate::store::TestCounts;
use crate::sync::lock_unpoisoned;
use crate::threads::SimulationLimit;
use crate::threads::ThreadBudget;
use crate::watch::Change;
use crate::watch::Debouncer;
use crate::watch::DirectoryWatcher;
use crate::watch::OUTPUT_QUIET;
use crate::watch::classify;
use crate::watch::may_remove_output;
use crate::watch::removes_from_output;

/// A request from a [`Workspace`](super::Workspace) handle.
#[derive(Debug)]
pub(super) enum Command {
    Compile {
        tag: Option<RequestTag>,
        max_parallel: Option<NonZeroUsize>,
    },
    Simulate {
        requests: Vec<SimulationRequest>,
        tag: Option<RequestTag>,
        max_parallel: Option<NonZeroUsize>,
        threads: Option<NonZeroU32>,
    },
    CancelAll,
    Cancel(RequestTag),
    Close(oneshot::Sender<()>),
}

/// A report from a compile or simulation task.
#[derive(Debug)]
enum Internal {
    Compile(CompileEvent),
    /// The compile task has ended; `None` if it panicked.
    CompileDone(Option<Box<(CompileState, CompileReport)>>),
    Simulation {
        id: u64,
        event: SimulationEvent,
    },
    /// The simulation task has ended, normally or with a panic.
    SimulationDone {
        id: u64,
    },
}

/// The running compile, which belongs to a compile operation or to a simulate operation.
#[derive(Debug)]
struct RunningCompile {
    operation: Operation,
    /// The project that is compiled.
    ///
    /// A simulate operation runs the testcases of this project, even if the project changes during
    /// the compile.
    model: Arc<Model>,
    /// Limits the processes of the operation, if it has a limit of its own.
    ///
    /// If it is a simulate operation, its simulations use the same semaphore.
    operation_semaphore: Option<Arc<Semaphore>>,
    cancel: CancellationToken,
}

/// A simulate operation that runs its tests.
#[derive(Debug)]
struct RunningSimulation {
    tags: Vec<RequestTag>,
    /// The number of tests to run.
    total: usize,
    finished: bool,
    counts: TestCounts,
    cancel: CancellationToken,
}

/// The state of an actor that is shutting down.
#[derive(Debug, Default)]
struct Closing {
    replies: Vec<oneshot::Sender<()>>,
}

/// How [`Actor::reopen_output`] ended.
#[derive(Debug)]
enum Reopen {
    /// `risim-out/` is open again.
    Done,
    /// The directory couldn't be set up; an output diagnostic says why.
    Failed,
    /// Another process holds the lock of the directory.
    Taken {
        /// The lock file.
        lock: Utf8PathBuf,
        /// The owner record of that process, if it wrote one.
        owner: Option<String>,
    },
}

pub(super) struct Actor {
    root: Arc<Utf8Path>,
    layout: OutputLayout,
    runtime: Runtime,
    events: mpsc::UnboundedSender<WorkspaceEvent>,
    snapshot: watch::Sender<Arc<Snapshot>>,
    commands: mpsc::UnboundedReceiver<Command>,
    commands_closed: bool,
    internal_sender: mpsc::UnboundedSender<Internal>,
    internal: mpsc::UnboundedReceiver<Internal>,

    /// `None` if `risim-out/` couldn't be locked again after it was lost.
    lock: Option<OutputLock>,
    /// Whether `risim-out/` was deleted or replaced, so that the next operation has to open it
    /// again.
    output_lost: bool,
    /// Whether the loss of `risim-out/` canceled running operations.
    output_cancelled: bool,
    /// Whether the builtins are missing from `risim-out/`, so that the next operation has to
    /// extract them.
    builtins_missing: bool,
    /// The time before which no operation may repair `risim-out/`.
    ///
    /// It is [`OUTPUT_QUIET`] after the last event that may have been part of a deletion, or after
    /// an operation has noticed the loss without such an event.
    /// It is `None` if neither has happened recently.
    output_quiet_at: Option<Instant>,
    /// Whether the first queued operation waits to repair `risim-out/`; see [`start`](Self::start).
    deferred: bool,
    loader: Arc<Mutex<Loader>>,
    model: Option<Arc<Model>>,
    testcases: Vec<Testcase>,
    /// The state of the last compile, or `None` while a compile runs, because the compile task then
    /// owns it.
    compile_state: Option<CompileState>,
    results: Arc<ResultStore>,
    testcase_locks: Arc<TestcaseLocks>,

    /// Cancels everything when the workspace closes.
    cancel: CancellationToken,
    /// Cancels the current operations.
    ///
    /// Once it is canceled, a new child of `cancel` replaces it.
    operations_cancel: CancellationToken,
    running_compile: Option<RunningCompile>,
    /// The operations that wait for the running compile or for the repair of `risim-out/`, in
    /// request order.
    queued: VecDeque<Operation>,
    /// The running simulate operations by ID, and therefore in the order in which they started.
    simulations: BTreeMap<u64, RunningSimulation>,
    next_simulation_id: u64,
    closing: Option<Closing>,

    watcher: Option<DirectoryWatcher>,
    watch_events: mpsc::UnboundedReceiver<notify::Result<notify::Event>>,
    debouncer: Debouncer,
    /// Whether the watcher has failed, which is then reported in `watcher_diagnostics`.
    watch_failed: bool,

    config_diagnostics: Vec<Diagnostic>,
    project_diagnostics: Vec<Diagnostic>,
    /// The errors and warnings of the last compile that belong to [`DiagnosticSource::Project`],
    /// such as those of its plan.
    plan_diagnostics: Vec<Diagnostic>,
    watcher_diagnostics: Vec<Diagnostic>,
    /// Why `risim-out/` can't be opened again, or why the builtins can't be extracted.
    ///
    /// These diagnostics also belong to [`DiagnosticSource::Project`].
    output_diagnostics: Vec<Diagnostic>,
    compile_diagnostics: BTreeMap<FileKey, Vec<Diagnostic>>,
    /// The problems per testcase; `None` has the problems with the patterns of the last simulate
    /// operation.
    simulation_diagnostics: BTreeMap<Option<String>, Vec<Diagnostic>>,

    /// The diagnostic sets that have changed since the last [`publish`](Self::publish).
    dirty: BTreeSet<DiagnosticSource>,
    results_dirty: bool,
    testcases_dirty: bool,
    /// The snapshot that was published last.
    published: Snapshot,
    testcases_sent: bool,
}

impl Actor {
    pub(super) fn new(
        runtime: Runtime,
        root: Arc<Utf8Path>,
        opened: Opened,
        commands: mpsc::UnboundedReceiver<Command>,
        events: mpsc::UnboundedSender<WorkspaceEvent>,
    ) -> (Self, watch::Receiver<Arc<Snapshot>>) {
        let Opened {
            layout,
            lock,
            loader,
            loaded,
            compile_state,
            results,
        } = opened;
        let (snapshot, snapshot_receiver) = watch::channel(Arc::new(Snapshot::default()));
        let (internal_sender, internal) = mpsc::unbounded_channel();
        let (watch_sender, watch_events) = mpsc::unbounded_channel();
        let mut watcher_diagnostics = Vec::new();
        let watcher = match DirectoryWatcher::new(watch_sender) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                watcher_diagnostics.push(watch_failure(&error));
                None
            },
        };
        let compile_diagnostics = compile_state
            .files
            .iter()
            .map(|(key, file)| (key.clone(), file.diagnostics.clone()))
            .collect();
        let cancel = CancellationToken::new();
        let operations_cancel = cancel.child_token();
        let watch_failed = watcher.is_none();
        let mut actor = Self {
            root,
            layout,
            runtime,
            events,
            snapshot,
            commands,
            commands_closed: false,
            internal_sender,
            internal,
            lock: Some(lock),
            output_lost: false,
            output_cancelled: false,
            builtins_missing: false,
            output_quiet_at: None,
            deferred: false,
            loader: Arc::new(Mutex::new(loader)),
            model: None,
            testcases: Vec::new(),
            compile_state: Some(compile_state),
            results: Arc::new(results),
            testcase_locks: Arc::default(),
            cancel,
            operations_cancel,
            running_compile: None,
            queued: VecDeque::new(),
            simulations: BTreeMap::new(),
            next_simulation_id: 0,
            closing: None,
            watcher,
            watch_events,
            debouncer: Debouncer::default(),
            watch_failed,
            config_diagnostics: Vec::new(),
            project_diagnostics: Vec::new(),
            plan_diagnostics: Vec::new(),
            watcher_diagnostics,
            output_diagnostics: Vec::new(),
            compile_diagnostics,
            simulation_diagnostics: BTreeMap::new(),
            dirty: DiagnosticSource::ALL.into_iter().collect(),
            results_dirty: true,
            testcases_dirty: true,
            published: Snapshot::default(),
            testcases_sent: false,
        };
        actor.apply_loaded(loaded);
        // The caller gets the workspace handle with a complete snapshot.
        actor.publish();
        (actor, snapshot_receiver)
    }

    fn loader(&self) -> MutexGuard<'_, Loader> {
        lock_loader(&self.loader)
    }

    pub(super) async fn run(mut self) {
        tracing::debug!(root = %self.root, "workspace opened");
        loop {
            if self.closing.is_some() && self.is_idle() {
                break;
            }
            let deadline = self.debouncer.deadline();
            tokio::select! {
                biased;
                Some(first) = self.internal.recv() => {
                    self.handle_internal(first).await;
                    // Handle a burst of progress reports before publishing the next snapshot.
                    for _ in 0..256 {
                        let Ok(next) = self.internal.try_recv() else {
                            break;
                        };
                        self.handle_internal(next).await;
                    }
                },
                command = self.commands.recv(), if !self.commands_closed => {
                    if let Some(command) = command {
                        self.handle_command(command).await;
                    } else {
                        // All handles are gone, so the workspace closes once its operations have
                        // finished.
                        self.commands_closed = true;
                        self.closing.get_or_insert_default();
                    }
                },
                Some(event) = self.watch_events.recv() => self.handle_watch_event(event),
                () = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)),
                    if deadline.is_some() =>
                {
                    if let Some(change) = self.debouncer.take() {
                        self.reload(change).await;
                    }
                },
                () = tokio::time::sleep_until(self.output_quiet_at.unwrap_or_else(Instant::now)),
                    if self.output_quiet_at.is_some() =>
                {
                    self.output_quiet_at = None;
                    self.check_output();
                },
            }
            self.resume_deferred().await;
            self.publish();
        }
        self.finish_close();
    }

    fn is_idle(&self) -> bool {
        self.running_compile.is_none() && self.queued.is_empty() && self.simulations.is_empty()
    }

    // ---------------------------------------------------------------------------------------------
    // Commands
    // ---------------------------------------------------------------------------------------------

    async fn handle_command(&mut self, command: Command) {
        match command {
            Command::Compile { tag, max_parallel } => {
                self.request(Operation::compile(tag, max_parallel)).await;
            },
            Command::Simulate {
                requests,
                tag,
                max_parallel,
                threads,
            } => {
                self.request(Operation::simulate(requests, tag, max_parallel, threads))
                    .await;
            },
            Command::CancelAll => self.cancel_all(),
            Command::Cancel(tag) => self.cancel_request(&tag),
            Command::Close(reply) => {
                self.cancel.cancel();
                self.drop_queued();
                self.closing.get_or_insert_default().replies.push(reply);
            },
        }
    }

    /// Starts `operation`, or queues it if another operation compiles or waits.
    ///
    /// A queued operation merges into the last queued one if [`Operation::merges_with`] allows it.
    async fn request(&mut self, operation: Operation) {
        if self.closing.is_some() {
            tracing::debug!(root = %self.root, "ignoring a request to a closing workspace");
            return;
        }
        if self.running_compile.is_none() && self.queued.is_empty() {
            self.start(operation).await;
            return;
        }
        let operation = match self.queued.pop_back() {
            Some(last) if last.merges_with(&operation) => last.merge(operation),
            Some(last) => {
                self.queued.push_back(last);
                operation
            },
            None => operation,
        };
        self.queued.push_back(operation);
    }

    fn cancel_all(&mut self) {
        tracing::debug!(root = %self.root, "cancelling all operations");
        self.operations_cancel.cancel();
        self.operations_cancel = self.cancel.child_token();
        self.drop_queued();
    }

    /// Cancels what the request with `tag` asked for; see [`Workspace::cancel`].
    ///
    /// [`Workspace::cancel`]: super::Workspace::cancel
    fn cancel_request(&mut self, tag: &RequestTag) {
        tracing::debug!(root = %self.root, ?tag, "cancelling a request");
        let only_tag = |tags: &[RequestTag]| tags.len() == 1 && tags[0] == *tag;
        let mut ended = Vec::new();
        let mut kept = VecDeque::with_capacity(self.queued.len());
        for mut queued in std::mem::take(&mut self.queued) {
            if queued.tags().contains(tag) {
                // If no other request needs the operation, it is dropped.
                let alone = only_tag(queued.tags());
                queued.remove_tag(tag);
                ended.push(WorkspaceEventKind::CompileFinished {
                    tags: vec![tag.clone()],
                    success: false,
                    simulation_patterns: queued.simulation_patterns(),
                });
                if alone {
                    continue;
                }
            }
            kept.push_back(queued);
        }
        self.queued = kept;
        if let Some(running) = &mut self.running_compile
            && running.operation.tags().contains(tag)
        {
            if only_tag(running.operation.tags()) {
                // When the compile ends, its `CompileFinished` has this tag.
                running.cancel.cancel();
            } else {
                running.operation.remove_tag(tag);
                ended.push(WorkspaceEventKind::CompileFinished {
                    tags: vec![tag.clone()],
                    success: false,
                    simulation_patterns: running.operation.simulation_patterns(),
                });
            }
        }
        for simulation in self.simulations.values_mut() {
            if simulation.finished || !simulation.tags.contains(tag) {
                continue;
            }
            if only_tag(&simulation.tags) {
                // When the simulation ends, its `SimulationFinished` has this tag.
                simulation.cancel.cancel();
            } else {
                simulation.tags.retain(|other| other != tag);
                let TestCounts {
                    passed,
                    failed,
                    cancelled,
                } = simulation.counts;
                let unfinished = simulation.total.saturating_sub(passed + failed + cancelled);
                ended.push(WorkspaceEventKind::SimulationFinished {
                    tags: vec![tag.clone()],
                    counts: TestCounts {
                        passed,
                        failed,
                        cancelled: cancelled + unfinished,
                    },
                });
            }
        }
        for kind in ended {
            self.emit(kind);
        }
    }

    /// Drops the queued operations, so that their requests end without success.
    fn drop_queued(&mut self) {
        for queued in std::mem::take(&mut self.queued) {
            self.emit(WorkspaceEventKind::CompileFinished {
                tags: queued.tags().to_vec(),
                success: false,
                simulation_patterns: queued.simulation_patterns(),
            });
        }
    }

    // ---------------------------------------------------------------------------------------------
    // Compile
    // ---------------------------------------------------------------------------------------------

    /// Starts the compile of `operation`; no compile may be running.
    ///
    /// If `risim-out/` was lost or its builtins are missing, the function repairs the directory
    /// first.
    /// The repair has to wait as long as events show that the directory may still be being deleted.
    /// After a loss, it also waits for the end of the simulations that the loss has canceled.
    /// In the meantime, the operation is at the front of the queue, and
    /// [`resume_deferred`](Self::resume_deferred) starts it again.
    async fn start(&mut self, operation: Operation) {
        // The watcher may have failed, or may not have reported yet that `risim-out/` was deleted.
        self.check_output();
        let reopen = self.output_lost || self.lock.is_none();
        if (reopen || self.builtins_missing)
            && (self.output_quiet_at.is_some() || (reopen && !self.simulations.is_empty()))
        {
            self.deferred = true;
            self.queued.push_front(operation);
            return;
        }
        if reopen {
            match self.reopen_output().await {
                Reopen::Done => {},
                Reopen::Failed => {
                    // The output diagnostics explain why.
                    self.fail(&operation);
                    return;
                },
                Reopen::Taken { lock, owner } => {
                    self.fail(&operation);
                    self.close_taken(lock, owner);
                    return;
                },
            }
        } else if self.builtins_missing {
            self.extract_builtins().await;
        }
        // The watcher may not have reported a file yet that was saved right before the request.
        // Every operation can load the project again, because this reads only the changed files.
        self.debouncer.take();
        self.reload(Change::Config).await;
        let Some(model) = self.model.clone() else {
            // There has never been a valid configuration; its diagnostics explain why.
            self.fail(&operation);
            return;
        };
        let mut state = self.compile_state.take().unwrap_or_else(|| {
            bug!("no compile state; loading it again");
            CompileState::load(&self.layout)
        });
        let cancel = self.operations_cancel.child_token();
        let (events, mut receiver) = mpsc::unbounded_channel();
        let compiled_model = Arc::clone(&model);
        let operation_semaphore = operation
            .max_parallel()
            .map(|max_parallel| Arc::new(Semaphore::new(max_parallel.get())));
        let context = CompileContext {
            workspace_root: self.root.to_path_buf(),
            limit: ProcessLimit::new(
                Arc::clone(self.runtime.compile_semaphore()),
                operation_semaphore.clone(),
            ),
            events,
            cancel: cancel.clone(),
        };
        let layout = self.layout.clone();
        let runtime = self.runtime.clone();
        let internal = self.internal_sender.clone();
        let request_options: Vec<&RunOptions> = operation
            .requests()
            .iter()
            .map(|request| &request.options)
            .collect();
        let vunits = VunitSelection::of_runs(
            &model.project,
            &model.discovery,
            runtime.run_defaults(),
            &model.spec.sim_options,
            &request_options,
        );
        tokio::spawn(async move {
            let mut done = DoneGuard {
                sender: internal.clone(),
                message: Some(Internal::CompileDone(None)),
            };
            let compile = async {
                let targets = compile::targets(&model.project, &model.discovery);
                let input = PlanInput {
                    layout: &layout,
                    project: &model.project,
                    targets: &targets,
                    vunits: &vunits,
                    simulator: runtime.simulator(),
                };
                let report = compile::compile(&input, &mut state, &context).await;
                // This drops the sender of the events, which ends the forwarding below.
                drop(context);
                report
            };
            let forward = async {
                while let Some(event) = receiver.recv().await {
                    send_internal(&internal, Internal::Compile(event));
                }
            };
            let (report, ()) = tokio::join!(compile, forward);
            done.message = Some(Internal::CompileDone(Some(Box::new((state, report)))));
        });
        self.running_compile = Some(RunningCompile {
            operation,
            model: compiled_model,
            operation_semaphore,
            cancel,
        });
    }

    /// Ends `operation` as a failed compile, without compiling anything.
    fn fail(&mut self, operation: &Operation) {
        self.emit(WorkspaceEventKind::CompileStarted {
            tags: operation.tags().to_vec(),
            total: 0,
        });
        self.emit(WorkspaceEventKind::CompileFinished {
            tags: operation.tags().to_vec(),
            success: false,
            simulation_patterns: operation.simulation_patterns(),
        });
    }

    fn handle_compile_event(&mut self, event: CompileEvent) {
        let tags = self
            .running_compile
            .as_ref()
            .map(|running| running.operation.tags().to_vec())
            .unwrap_or_default();
        match event {
            CompileEvent::Started { total } => {
                self.emit(WorkspaceEventKind::CompileStarted { tags, total });
            },
            CompileEvent::FileStarted {
                key,
                library,
                file,
                index,
                total,
            } => {
                self.compile_diagnostics.insert(key, Vec::new());
                self.dirty.insert(DiagnosticSource::Compile);
                self.emit(WorkspaceEventKind::FileCompiling {
                    library,
                    file,
                    index,
                    total,
                });
            },
            CompileEvent::Diagnostic { key, diagnostic } => {
                self.compile_diagnostics
                    .entry(key)
                    .or_default()
                    .push(diagnostic);
                self.dirty.insert(DiagnosticSource::Compile);
            },
            CompileEvent::FileFinished {
                key,
                status,
                diagnostics,
            } => {
                if status == FileStatus::Skipped {
                    self.compile_diagnostics.remove(&key);
                } else {
                    self.compile_diagnostics.insert(key, diagnostics);
                }
                self.dirty.insert(DiagnosticSource::Compile);
            },
        }
    }

    async fn handle_compile_done(&mut self, result: Option<Box<(CompileState, CompileReport)>>) {
        let Some(running) = self.running_compile.take() else {
            bug!("a compile ended that wasn't running");
            return;
        };
        let success = if let Some(result) = result {
            let (state, report) = *result;
            self.compile_state = Some(state);
            self.update_compile_diagnostics(&report);
            self.plan_diagnostics = report.project_diagnostics;
            report.status == CompileStatus::Succeeded && !running.cancel.is_cancelled()
        } else {
            tracing::info!(root = %self.root, "the compile task panicked; see the internal error");
            // The compile may already have analyzed files that the stored state doesn't know about,
            // and may have made their dependents obsolete.
            // Only an empty state is safe; it causes everything to be compiled again.
            self.compile_state = Some(CompileState::default());
            self.plan_diagnostics = vec![Diagnostic::error("the compile failed unexpectedly")];
            false
        };
        self.dirty.insert(DiagnosticSource::Compile);
        self.dirty.insert(DiagnosticSource::Project);
        // The parse cache is also saved when the workspace closes, but a crash would lose it.
        let loader = Arc::clone(&self.loader);
        tokio::task::spawn_blocking(move || lock_loader(&loader).save_cache());
        self.emit(WorkspaceEventKind::CompileFinished {
            tags: running.operation.tags().to_vec(),
            success,
            simulation_patterns: running.operation.simulation_patterns(),
        });
        if success
            && let Operation::Simulate {
                requests,
                tags,
                threads,
                ..
            } = running.operation
        {
            self.start_simulation(
                &running.model,
                &requests,
                tags,
                running.operation_semaphore,
                threads,
            );
        }
        self.start_queued().await;
    }

    /// Starts the queued operations one after the other, until one compiles or waits to repair
    /// `risim-out/`.
    ///
    /// An operation that can't compile ends right away, and the next one is started.
    async fn start_queued(&mut self) {
        while self.running_compile.is_none()
            && !self.deferred
            && let Some(queued) = self.queued.pop_front()
        {
            self.start(queued).await;
        }
    }

    /// Replaces the compile diagnostics with those of `report`.
    ///
    /// Files that the compile didn't reach keep their diagnostics, because their problems still
    /// exist.
    /// These are all files if the compile couldn't be planned, and the files that weren't started
    /// if it was canceled.
    fn update_compile_diagnostics(&mut self, report: &CompileReport) {
        if report.files.is_empty() && report.status != CompileStatus::Succeeded {
            return;
        }
        let mut diagnostics = report.diagnostics.clone();
        for (key, status) in &report.files {
            if *status == FileStatus::NotStarted
                && let Some(previous) = self.compile_diagnostics.remove(key)
            {
                diagnostics.insert(key.clone(), previous);
            }
        }
        self.compile_diagnostics = diagnostics;
    }

    // ---------------------------------------------------------------------------------------------
    // Simulation
    // ---------------------------------------------------------------------------------------------

    /// Runs the testcases of `model` that match `requests`.
    ///
    /// In addition to the limits of the runtime, `operation_semaphore` limits the processes of the
    /// operation, and `threads` its simulation threads.
    fn start_simulation(
        &mut self,
        model: &Model,
        requests: &[SimulationRequest],
        tags: Vec<RequestTag>,
        operation_semaphore: Option<Arc<Semaphore>>,
        threads: Option<NonZeroU32>,
    ) {
        let plan = SimulationPlan::new(
            &SimulationInput {
                layout: &self.layout,
                project: &model.project,
                discovery: &model.discovery,
                sim_options: &model.spec.sim_options,
            },
            requests,
        );
        let id = self.next_simulation_id;
        self.next_simulation_id += 1;
        let cancel = self.operations_cancel.child_token();
        self.simulations.insert(
            id,
            RunningSimulation {
                tags,
                total: plan.tests.len(),
                finished: false,
                counts: TestCounts::default(),
                cancel: cancel.clone(),
            },
        );
        let internal = self.internal_sender.clone();
        // The events go directly into the channel of the actor, so that the events of all
        // simulations stay in the order in which they were sent.
        let events = SimulationEvents::new({
            let internal = internal.clone();
            move |event| send_internal(&internal, Internal::Simulation { id, event })
        });
        let context = SimulationContext {
            workspace_root: self.root.to_path_buf(),
            simulator: self.runtime.simulator().clone(),
            run_defaults: Arc::clone(self.runtime.run_defaults()),
            limit: SimulationLimit::new(
                self.runtime.threads().clone(),
                operation_semaphore,
                threads.map(ThreadBudget::new),
            ),
            max_threads_per_test: self.runtime.max_threads_per_test(),
            leases: Arc::clone(self.runtime.leases()),
            results: Arc::clone(&self.results),
            testcase_locks: Arc::clone(&self.testcase_locks),
            events,
            cancel,
        };
        tokio::spawn(async move {
            let _done = DoneGuard {
                sender: internal,
                message: Some(Internal::SimulationDone { id }),
            };
            let _report = runner::simulate(plan, &context).await;
        });
    }

    fn handle_simulation_event(&mut self, id: u64, event: SimulationEvent) {
        let Some(simulation) = self.simulations.get_mut(&id) else {
            bug!(id, "an event of an unknown simulation");
            return;
        };
        match event {
            SimulationEvent::Started { testcases } => {
                let tags = simulation.tags.clone();
                if self.simulation_diagnostics.remove(&None).is_some() {
                    self.dirty.insert(DiagnosticSource::Simulation);
                }
                self.emit(WorkspaceEventKind::SimulationStarted { tags, testcases });
            },
            SimulationEvent::Diagnostic {
                testcase,
                diagnostic,
            } => {
                self.simulation_diagnostics
                    .entry(testcase)
                    .or_default()
                    .push(diagnostic);
                self.dirty.insert(DiagnosticSource::Simulation);
            },
            SimulationEvent::TestThreads { name, state } => {
                let tags = simulation.tags.clone();
                self.emit(WorkspaceEventKind::TestThreads { tags, name, state });
            },
            SimulationEvent::TestStarted {
                name,
                output_path,
                gui,
            } => {
                if self
                    .simulation_diagnostics
                    .remove(&Some(name.clone()))
                    .is_some()
                {
                    self.dirty.insert(DiagnosticSource::Simulation);
                }
                let tags = simulation.tags.clone();
                self.emit(WorkspaceEventKind::TestStarted {
                    tags,
                    name,
                    output_path,
                    gui,
                });
            },
            SimulationEvent::TestFinished {
                name,
                outcome,
                output_path,
                duration,
                seed,
                digest,
                wave_path,
                assertions,
                skipped,
            } => {
                simulation.counts.record(outcome);
                let tags = simulation.tags.clone();
                self.results_dirty = true;
                self.emit(WorkspaceEventKind::TestFinished {
                    tags,
                    name,
                    outcome,
                    output_path,
                    duration,
                    seed,
                    digest: digest.map(Box::new),
                    wave_path,
                    assertions,
                    skipped,
                });
            },
            SimulationEvent::Finished { counts } => {
                simulation.finished = true;
                let tags = simulation.tags.clone();
                self.emit(WorkspaceEventKind::SimulationFinished { tags, counts });
            },
        }
    }

    fn handle_simulation_done(&mut self, id: u64) {
        let Some(simulation) = self.simulations.remove(&id) else {
            return;
        };
        if !simulation.finished {
            tracing::info!(root = %self.root, "a simulation task panicked; see the internal error");
            self.results_dirty = true;
            self.emit(WorkspaceEventKind::SimulationFinished {
                tags: simulation.tags,
                counts: simulation.counts,
            });
        }
    }

    async fn handle_internal(&mut self, message: Internal) {
        match message {
            Internal::Compile(event) => self.handle_compile_event(event),
            Internal::CompileDone(result) => self.handle_compile_done(result).await,
            Internal::Simulation { id, event } => self.handle_simulation_event(id, event),
            Internal::SimulationDone { id } => self.handle_simulation_done(id),
        }
    }

    // ---------------------------------------------------------------------------------------------
    // Project
    // ---------------------------------------------------------------------------------------------

    fn handle_watch_event(&mut self, event: notify::Result<notify::Event>) {
        match event {
            Ok(event) => {
                let output = self.layout.root();
                let removes_output = may_remove_output(&event, output);
                if removes_output
                    || (self.output_quiet_at.is_some() && removes_from_output(&event, output))
                {
                    self.output_quiet_at = Some(Instant::now() + OUTPUT_QUIET);
                }
                if removes_output {
                    // If the directory is lost, this cancels the operations right away.
                    // Only the repair waits until the directory is quiet.
                    self.check_output();
                }
                if let Some(watcher) = &mut self.watcher {
                    if event.need_rescan() {
                        watcher.forget_all();
                    } else {
                        watcher.forget_removed(&event);
                    }
                }
                let change = if event.need_rescan() {
                    // Events were lost, so anything may have changed.
                    Some(Change::Config)
                } else {
                    let loader = self.loader();
                    classify(&event, loader.config_file(), self.layout.root())
                };
                if let Some(change) = change {
                    self.debouncer.add(change, Instant::now());
                }
            },
            Err(error) => {
                if !self.watch_failed {
                    self.watcher_diagnostics.push(watch_failure(&error));
                    self.dirty.insert(DiagnosticSource::Project);
                    self.watch_failed = true;
                }
            },
        }
    }

    /// Loads the project again.
    ///
    /// The configuration file is read only for [`Change::Config`].
    async fn reload(&mut self, change: Change) {
        let project_loader = Arc::clone(&self.loader);
        let read_config = change == Change::Config;
        let result =
            tokio::task::spawn_blocking(move || lock_loader(&project_loader).load(read_config))
                .await;
        match result {
            Ok(loaded) => self.apply_loaded(loaded),
            Err(error) => {
                tracing::info!(%error, "loading the project panicked; see the internal error");
            },
        }
    }

    fn apply_loaded(&mut self, loaded: Loaded) {
        if let Some(model) = loaded.model {
            let testcases = model.discovery.testcases();
            if testcases != self.testcases {
                self.testcases = testcases;
                self.testcases_dirty = true;
                let names: BTreeSet<&str> = self
                    .testcases
                    .iter()
                    .map(|testcase| testcase.name.as_str())
                    .collect();
                self.simulation_diagnostics.retain(|testcase, _| {
                    testcase.as_deref().is_none_or(|name| names.contains(name))
                });
                self.dirty.insert(DiagnosticSource::Simulation);
            }
            self.model = Some(model);
        }
        self.config_diagnostics = loaded.config_diagnostics;
        self.project_diagnostics = loaded.project_diagnostics;
        self.dirty.insert(DiagnosticSource::Config);
        self.dirty.insert(DiagnosticSource::Project);
        if let Some(watcher) = &mut self.watcher {
            let update = watcher.update(&loaded.watch_targets);
            if update.added {
                // A file may have been created in a newly watched directory after the load scanned
                // it, but before its watch started.
                // Neither the load nor the watcher reports such a file, so the sources are loaded
                // once more.
                self.debouncer.add(Change::Sources, Instant::now());
            }
            for (dir, error) in update.errors {
                if matches!(error.kind, notify::ErrorKind::PathNotFound) {
                    // The directory was deleted in the meantime; the watch of its parent reports
                    // the deletion.
                    tracing::debug!(%dir, "the directory to watch is gone");
                    continue;
                }
                tracing::warn!(%dir, %error, "failed to watch");
                if !self.watch_failed {
                    self.watcher_diagnostics.push(watch_failure(&error));
                    self.watch_failed = true;
                }
            }
        }
    }

    // ---------------------------------------------------------------------------------------------
    // Output directory
    // ---------------------------------------------------------------------------------------------

    /// Checks whether `risim-out/` is still the directory that the workspace has locked, and
    /// whether it has its builtins.
    ///
    /// Without a lock, there is nothing to check, because the next operation tries to lock the
    /// directory again.
    fn check_output(&mut self) {
        let Some(lock) = &self.lock else {
            return;
        };
        if !lock.is_current() {
            self.lose_output();
        } else if !builtins::is_complete(self.loader().builtins_dir()) {
            self.builtins_missing = true;
        }
    }

    /// Marks `risim-out/` as lost, and cancels the running compile and simulations, because their
    /// files are gone.
    ///
    /// The function [detaches](OutputLayout::detach) the layout, so that the canceled operations
    /// don't write their state.
    /// They could otherwise write into a directory that is still being deleted or that belongs to
    /// another process, or they could create the directory again.
    /// Nothing else is written until an operation opens the directory again, because the whole
    /// workspace may have been deleted.
    ///
    /// That operation waits until the directory is quiet, even if it has noticed the loss itself.
    fn lose_output(&mut self) {
        if self.output_lost {
            return;
        }
        tracing::warn!(
            path = %self.layout.root(),
            "the output directory was deleted or replaced; the next operation opens it again"
        );
        self.output_lost = true;
        self.layout.detach();
        // If an operation has noticed the loss, the deletion may still be running although no event
        // has been handled yet.
        self.output_quiet_at
            .get_or_insert_with(|| Instant::now() + OUTPUT_QUIET);
        if self.running_compile.is_some() || !self.simulations.is_empty() {
            self.output_cancelled = true;
            self.operations_cancel.cancel();
            self.operations_cancel = self.cancel.child_token();
        }
    }

    /// Starts the queued operations if the first one waits to repair `risim-out/` and the directory
    /// is quiet now.
    ///
    /// If simulations that the loss has canceled are still running, the operation goes back to
    /// waiting.
    async fn resume_deferred(&mut self) {
        if self.deferred && self.output_quiet_at.is_none() && self.running_compile.is_none() {
            self.deferred = false;
            self.start_queued().await;
        }
    }

    /// Opens `risim-out/` again with [`reopen_output`], and loads the project with the extracted
    /// builtins; no compile may be running.
    ///
    /// Afterwards, the workspace starts over: the next compile compiles everything, the results are
    /// those that the directory has, and the old compile and simulation diagnostics are gone.
    ///
    /// If the directory can't be set up, an output diagnostic says why, and [`lock`](Self::lock)
    /// stays `None`.
    async fn reopen_output(&mut self) -> Reopen {
        self.output_lost = false;
        self.builtins_missing = false;
        if let Some(lock) = self.lock.take() {
            lock.abandon();
        }
        let path = self.layout.root().to_owned();
        let layout = self.layout.clone();
        let lock_owner = self.runtime.lock_owner().to_owned();
        let result = tokio::task::spawn_blocking(move || reopen_output(&layout, &lock_owner))
            .await
            .unwrap_or_else(|error| {
                Err(OpenError::Io {
                    path: path.clone(),
                    source: io::Error::other(error),
                })
            });
        let cancelled = std::mem::take(&mut self.output_cancelled);
        self.dirty.extend([
            DiagnosticSource::Project,
            DiagnosticSource::Compile,
            DiagnosticSource::Simulation,
        ]);
        let Reopened { lock, results } = match result {
            Ok(reopened) => reopened,
            Err(OpenError::Locked { path: lock, owner }) => {
                tracing::warn!(%lock, "another process locked the output directory");
                return Reopen::Taken { lock, owner };
            },
            Err(error) => {
                let error = error_chain(&error);
                tracing::warn!(%path, %error, "failed to open the output directory again");
                self.output_diagnostics = vec![Diagnostic::error(format!(
                    "{path} was deleted or replaced, and opening it again failed: {error}"
                ))];
                return Reopen::Failed;
            },
        };
        tracing::info!(%path, "opened the output directory again");
        self.lock = Some(lock);
        self.output_diagnostics.clear();
        self.compile_state = Some(CompileState::default());
        self.compile_diagnostics.clear();
        self.simulation_diagnostics.clear();
        self.plan_diagnostics = if cancelled {
            vec![Diagnostic::warning(format!(
                "{path} was deleted or replaced, which cancelled the running compile and \
                 simulations"
            ))]
        } else {
            Vec::new()
        };
        let names = self.testcases.iter().map(|testcase| testcase.name.as_str());
        if let Err(error) = results.retain_testcases(names) {
            tracing::warn!(%error, "failed to save the test results");
        }
        self.results = Arc::new(results);
        self.results_dirty = true;
        if let Some(watcher) = &mut self.watcher {
            // The watch of the directory ended when it was deleted, even if no event said so.
            watcher.forget(&path);
        }
        self.reload(Change::Sources).await;
        Reopen::Done
    }

    /// Closes the workspace, because another process locked `risim-out/` after it was lost.
    ///
    /// The requests of the workspace end, and [`WorkspaceEventKind::OutputTaken`] is its last
    /// event.
    /// The embedder can then open the workspace again, or ask the owner to release it.
    fn close_taken(&mut self, lock: Utf8PathBuf, owner: Option<String>) {
        self.cancel.cancel();
        self.drop_queued();
        self.emit(WorkspaceEventKind::OutputTaken { lock, owner });
        self.closing.get_or_insert_default();
    }

    /// Extracts the builtins again, and loads the project with them.
    async fn extract_builtins(&mut self) {
        self.builtins_missing = false;
        let builtins_root = self.layout.builtins_root();
        let result = tokio::task::spawn_blocking({
            let builtins_root = builtins_root.clone();
            move || builtins::extract(&builtins_root)
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result.map_err(|error| error.to_string()));
        self.dirty.insert(DiagnosticSource::Project);
        if let Err(error) = result {
            tracing::warn!(path = %builtins_root, %error, "failed to extract the builtins");
            self.output_diagnostics = vec![Diagnostic::error(format!(
                "failed to extract the VUnit and OSVVM sources to {builtins_root}: {error}"
            ))];
            return;
        }
        tracing::info!(path = %builtins_root, "extracted the missing builtins");
        self.output_diagnostics.clear();
        self.reload(Change::Sources).await;
    }

    // ---------------------------------------------------------------------------------------------
    // Publishing
    // ---------------------------------------------------------------------------------------------

    fn diagnostics(&self, source: DiagnosticSource) -> Vec<Diagnostic> {
        match source {
            DiagnosticSource::Config => self.config_diagnostics.clone(),
            DiagnosticSource::Project => self
                .project_diagnostics
                .iter()
                .chain(&self.plan_diagnostics)
                .chain(&self.watcher_diagnostics)
                .chain(&self.output_diagnostics)
                .cloned()
                .collect(),
            DiagnosticSource::Compile => self
                .compile_diagnostics
                .values()
                .flatten()
                .cloned()
                .collect(),
            DiagnosticSource::Simulation => self
                .simulation_diagnostics
                .values()
                .flatten()
                .cloned()
                .collect(),
        }
    }

    /// Publishes a new snapshot if anything changed, and sends the events for the changes.
    ///
    /// The snapshot is updated first, so that a client that reads it after an event never sees an
    /// older state.
    fn publish(&mut self) {
        let mut events = Vec::new();
        if self.testcases_dirty {
            self.testcases_dirty = false;
            if !self.testcases_sent || self.published.testcases != self.testcases {
                self.testcases_sent = true;
                self.published.testcases.clone_from(&self.testcases);
                events.push(WorkspaceEventKind::TestcasesChanged(self.testcases.clone()));
            }
        }
        for source in std::mem::take(&mut self.dirty) {
            let diagnostics = self.diagnostics(source);
            if diagnostics != self.published.diagnostics.get(source) {
                self.published.diagnostics.set(source, diagnostics.clone());
                events.push(WorkspaceEventKind::DiagnosticsChanged {
                    source,
                    diagnostics,
                });
            }
        }
        let mut changed = !events.is_empty();
        if self.results_dirty {
            self.results_dirty = false;
            let results = self.results.snapshot();
            if results != self.published.results {
                self.published.results = results;
                changed = true;
            }
        }
        if changed {
            self.snapshot.send_replace(Arc::new(self.published.clone()));
        }
        for kind in events {
            self.send(kind);
        }
    }

    fn send(&self, kind: WorkspaceEventKind) {
        let event = WorkspaceEvent {
            workspace_root: Arc::clone(&self.root),
            kind,
        };
        if self.events.send(event).is_err() {
            tracing::trace!("nobody listens to workspace events");
        }
    }

    /// Publishes pending changes, then sends `kind`.
    fn emit(&mut self, kind: WorkspaceEventKind) {
        self.publish();
        self.send(kind);
    }

    // ---------------------------------------------------------------------------------------------
    // Close
    // ---------------------------------------------------------------------------------------------

    fn finish_close(mut self) {
        self.publish();
        self.watcher = None;
        match self.lock.take() {
            // Nothing has been saved since the layout was detached, and the state may be that of a
            // canceled compile.
            // So it is saved only if the layout isn't detached.
            Some(lock) if lock.is_current() && !self.layout.is_detached() => {
                if let Some(state) = &self.compile_state
                    && let Err(error) = state.save(&self.layout)
                {
                    tracing::warn!(%error, "failed to save the compile state");
                }
                self.loader().save_cache();
                lock.release();
            },
            Some(lock) => {
                // The directory and its files may belong to another owner by now.
                // An abandoned lock file keeps its PID, so that the next owner of the same
                // directory checks the state as after a crash.
                tracing::warn!(
                    path = %self.layout.root(),
                    "the output directory was deleted or replaced; saving nothing"
                );
                lock.abandon();
            },
            None => {},
        }
        tracing::debug!(root = %self.root, "workspace closed");
        if let Some(closing) = self.closing.take() {
            for reply in closing.replies {
                // The closing handle may have been dropped.
                let _dropped = reply.send(());
            }
        }
    }
}

fn lock_loader(loader: &Mutex<Loader>) -> MutexGuard<'_, Loader> {
    // A panic during a load leaves the loader usable, because every load starts over.
    lock_unpoisoned(loader)
}

fn send_internal(sender: &mpsc::UnboundedSender<Internal>, message: Internal) {
    if sender.send(message).is_err() {
        tracing::trace!("the workspace actor is gone");
    }
}

fn watch_failure(error: &notify::Error) -> Diagnostic {
    Diagnostic::warning(format!(
        "watching the files failed ({error}); changes show up at the next compile or simulation"
    ))
}

/// Sends its message when it is dropped, even if the task panics.
struct DoneGuard {
    sender: mpsc::UnboundedSender<Internal>,
    message: Option<Internal>,
}

impl Drop for DoneGuard {
    fn drop(&mut self) {
        if let Some(message) = self.message.take() {
            send_internal(&self.sender, message);
        }
    }
}
