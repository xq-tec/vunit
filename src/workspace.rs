// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! An open workspace: a project, its compiles and simulations, and its events.
//!
//! One actor task per workspace owns the project, the compile state, and the results.
//! The [`Workspace`] handles send commands to it.
//! After every change, the actor publishes a new [`Snapshot`], and it sends a [`WorkspaceEvent`]
//! for every step.
//!
//! # Project
//!
//! The project is loaded when the workspace is opened, and again when the watcher reports a change
//! of the configuration file or of the sources.
//! A changed file therefore updates the list of testcases, but it never starts a compile.
//! Every operation also loads the project first, because the watcher may not have reported a file
//! yet that was saved right before the request.
//! Each load reads only the files that have changed.
//!
//! # Operations
//!
//! A *workspace operation* is a compile or a simulate operation.
//! A simulate operation compiles first, and then runs the matching testcases.
//!
//! At most one compile runs per workspace.
//! A request that arrives in the meantime merges into the last queued operation, if there is one,
//! so usually at most one operation waits.
//! Only simulate operations with different run options or seeds aren't merged, but queue one behind
//! the other; see `operation.rs`.
//! After the compile of a simulate operation, its tests run while the next operation may already
//! compile.
//!
//! # Cancellation
//!
//! [`Workspace::cancel_all`] cancels the running compile, the queued operations, and all running
//! and waiting tests.
//! [`Workspace::cancel`] cancels only what one request asked for.
//! An operation that also serves other requests keeps running for them.
//!
//! # Output directory
//!
//! Someone may delete or replace `risim-out/` while the workspace is open.
//! The watcher reports this, and every operation also checks first whether the lock file is still
//! the one that the workspace has locked.
//!
//! When the directory is lost, the actor cancels the running compile and the simulations, because
//! their files are gone.
//! It also detaches the layout, so that no state files are written anymore; see
//! [`OutputLayout::detach`].
//!
//! The next operation sets the directory up again.
//! It first waits until the directory has been quiet for [`OUTPUT_QUIET`] and the canceled
//! simulations have ended.
//! Then it locks the directory again, and extracts the built-in files.
//! The workspace starts over at this point: it compiles everything, and the test results are those
//! that it finds in the directory.
//!
//! If only the built-in files are missing, the next operation just extracts them again.
//! A missing workspace root isn't created again.
//!
//! If the directory can't be set up, a project error says why, and the next operation tries again.
//! If another process has locked the directory in the meantime, the workspace closes with
//! [`WorkspaceEventKind::OutputTaken`].
//! A workspace that closes without its directory saves nothing.
//!
//! [`OUTPUT_QUIET`]: crate::watch::OUTPUT_QUIET

mod actor;
mod loader;
mod operation;

use std::collections::BTreeMap;
use std::io;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tracing::Instrument as _;
use tracing::info_span;

use self::actor::Actor;
use self::actor::Command;
use self::loader::Loader;
use self::loader::ProjectConfig;
use crate::builtins;
use crate::config;
use crate::diagnostics::Diagnostic;
use crate::diagnostics::DiagnosticSource;
use crate::digest::TestDigest;
use crate::discovery::Testcase;
pub use crate::runner::SeedChoice;
pub use crate::runner::SimulationRequest;
use crate::runtime::Runtime;
use crate::sources;
use crate::sources::SourceCache;
use crate::spans::spawn_blocking;
use crate::spec::ProjectSpec;
use crate::store;
use crate::store::AssertionResults;
use crate::store::CompileState;
use crate::store::LockError;
use crate::store::OutputLayout;
use crate::store::OutputLock;
use crate::store::ResultStore;
use crate::store::SkippedResults;
use crate::store::TestCounts;
use crate::store::TestOutcome;
use crate::store::TestResult;
use crate::threads::ThreadState;
use crate::vhdl_conditional::ToolIdentifiers;

/// Where the project of a workspace comes from.
#[expect(
    clippy::large_enum_variant,
    reason = "a workspace has one project source, which is moved rarely"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectSource {
    /// A `risim-config.toml`, whose path is absolute or relative to the workspace root.
    ///
    /// The file is watched, and read again when it changes.
    ConfigFile(Utf8PathBuf),
    /// A fixed project; only its source files are watched.
    Spec(ProjectSpec),
}

/// An opaque tag of a request, which the events of its operation repeat.
///
/// Clients use it for their request IDs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestTag(pub String);

/// The reason why a workspace can't be opened.
#[derive(Debug, Error)]
pub enum OpenError {
    /// Another process holds the lock on `risim-out/`.
    #[error("{path} is locked by another process")]
    Locked {
        /// The lock file.
        path: Utf8PathBuf,
        /// The owner record of the process that holds the lock, if it wrote one; see
        /// [`RuntimeOptions::lock_owner`](crate::RuntimeOptions::lock_owner).
        owner: Option<String>,
    },
    /// `risim-out/` can't be set up.
    #[error("failed to set up {path}")]
    Io {
        /// The file or directory that couldn't be set up.
        path: Utf8PathBuf,
        /// The cause.
        source: io::Error,
    },
    /// The configuration file can't be read at all.
    #[error(transparent)]
    Config(#[from] config::ReadError),
}

impl From<LockError> for OpenError {
    fn from(error: LockError) -> Self {
        match error {
            LockError::Locked { path, owner } => Self::Locked { path, owner },
            LockError::Io { path, source } => Self::Io { path, source },
        }
    }
}

/// The diagnostics of a workspace, one set per [`DiagnosticSource`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiagnosticSets {
    sets: BTreeMap<DiagnosticSource, Vec<Diagnostic>>,
}

impl DiagnosticSets {
    /// Returns the diagnostics of `source`.
    pub fn get(&self, source: DiagnosticSource) -> &[Diagnostic] {
        self.sets.get(&source).map_or(&[], Vec::as_slice)
    }

    /// Returns all sets, including empty ones, in the order of [`DiagnosticSource::ALL`].
    pub fn iter(&self) -> impl Iterator<Item = (DiagnosticSource, &[Diagnostic])> {
        DiagnosticSource::ALL
            .into_iter()
            .map(|source| (source, self.get(source)))
    }

    fn set(&mut self, source: DiagnosticSource, diagnostics: Vec<Diagnostic>) {
        self.sets.insert(source, diagnostics);
    }
}

/// The state of a workspace at one point in time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// The testcases, ordered by testbench, then by test, and then by configuration.
    pub testcases: Vec<Testcase>,
    /// The diagnostics.
    pub diagnostics: DiagnosticSets,
    /// The last result of every testcase that has run.
    pub results: BTreeMap<String, TestResult>,
}

/// Something that happened in a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceEvent {
    /// The root of the workspace.
    pub workspace_root: Arc<Utf8Path>,
    /// What happened.
    pub kind: WorkspaceEventKind,
}

/// What happened in a workspace.
///
/// The snapshot is updated before the event is sent.
///
/// If the compile of a simulate operation fails or is canceled, the operation ends with
/// [`CompileFinished`](Self::CompileFinished) without success.
/// It then sends neither [`SimulationStarted`](Self::SimulationStarted) nor
/// [`SimulationFinished`](Self::SimulationFinished).
///
/// If a queued request is canceled, it also ends with `CompileFinished` without success, but there
/// is no [`CompileStarted`](Self::CompileStarted) before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceEventKind {
    /// The testcase list was loaded for the first time, or it has changed.
    TestcasesChanged(Vec<Testcase>),
    /// The diagnostics of `source` have changed.
    ///
    /// They replace only the set of this source.
    DiagnosticsChanged {
        /// The set that changed.
        source: DiagnosticSource,
        /// All diagnostics of the set.
        diagnostics: Vec<Diagnostic>,
    },
    /// The number of files that a compile has to compile is known.
    ///
    /// If an operation can't compile at all, for example because the project never had a valid
    /// configuration, the event has the `total` 0, and [`CompileFinished`](Self::CompileFinished)
    /// without success follows.
    CompileStarted {
        /// The tags of the operation.
        tags: Vec<RequestTag>,
        /// The number of files to compile.
        total: usize,
    },
    /// A compile process is about to start.
    FileCompiling {
        /// The library name.
        library: String,
        /// The source file.
        file: Utf8PathBuf,
        /// The 1-based count of files whose compilation has started, including this one.
        index: usize,
        /// The number of files to compile.
        total: usize,
    },
    /// A compile has ended, or the compile phase of a simulate operation.
    CompileFinished {
        /// The tags of the operation.
        tags: Vec<RequestTag>,
        /// Whether the compile succeeded, so that all files that it covers are up to date.
        success: bool,
        /// The patterns of a simulate operation; `None` for a compile operation.
        simulation_patterns: Option<Vec<String>>,
    },
    /// The testcases that a simulate operation will run are known.
    SimulationStarted {
        /// The tags of the operation.
        tags: Vec<RequestTag>,
        /// The testcases to run, sorted.
        testcases: Vec<String>,
    },
    /// A testcase waits for threads, or the threads of its simulation have changed; see
    /// [`SimulationEvent::TestThreads`](crate::runner::SimulationEvent::TestThreads).
    TestThreads {
        /// The tags of the simulate operation.
        tags: Vec<RequestTag>,
        /// The testcase name.
        name: String,
        /// The state of its threads.
        state: ThreadState,
    },
    /// The simulator of a testcase is about to be spawned.
    TestStarted {
        /// The tags of the simulate operation.
        tags: Vec<RequestTag>,
        /// The testcase name.
        name: String,
        /// The simulator output file.
        output_path: Utf8PathBuf,
        /// Whether the simulation starts paused (GUI mode).
        ///
        /// This is the effective mode, after the requests of the operation were merged.
        /// A request for GUI mode has no effect if its pattern matches several testcases.
        gui: bool,
    },
    /// A testcase finished, failed to start, or was canceled.
    TestFinished {
        /// The tags of the simulate operation.
        tags: Vec<RequestTag>,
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
        digest: Option<Box<TestDigest>>,
        /// The wave file, if the run passed or failed and wrote one (the run option `wave`).
        wave_path: Option<Utf8PathBuf>,
        /// The assertion counts, if the run passed or failed and its design has assertions.
        assertions: Option<Box<AssertionResults>>,
        /// The counts of the skipped constructs, if the run passed or failed and skipped any.
        skipped: Option<Box<SkippedResults>>,
    },
    /// All testcases of a simulate operation are done.
    SimulationFinished {
        /// The tags of the operation.
        tags: Vec<RequestTag>,
        /// The number of testcases per outcome.
        counts: TestCounts,
    },
    /// Another process has locked `risim-out/` after it was deleted or replaced, so the workspace
    /// closes.
    ///
    /// This is its last event.
    /// The fields are the same as in [`OpenError::Locked`], which opening the workspace again would
    /// return.
    OutputTaken {
        /// The lock file.
        lock: Utf8PathBuf,
        /// The owner record of the process that holds the lock, if it wrote one.
        owner: Option<String>,
    },
}

/// A handle to an open workspace, which is cheap to clone.
///
/// Dropping all handles doesn't cancel anything: the workspace finishes its operations, and then
/// closes itself.
/// [`close`](Self::close) cancels the operations and closes the workspace right away.
#[derive(Debug, Clone)]
pub struct Workspace {
    root: Arc<Utf8Path>,
    commands: mpsc::UnboundedSender<Command>,
    snapshot: watch::Receiver<Arc<Snapshot>>,
}

impl Workspace {
    /// Returns the workspace root.
    pub fn root(&self) -> &Utf8Path {
        &self.root
    }

    /// Returns the current state.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.snapshot.borrow())
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_err() {
            tracing::debug!(root = %self.root, "the workspace is closed");
        }
    }

    /// Compiles the files that the testbenches need.
    ///
    /// `max_parallel` limits the compile processes of the request, in addition to the limit of the
    /// [`Runtime`].
    /// If requests are merged, the smallest limit applies.
    pub fn compile(&self, tag: Option<RequestTag>, max_parallel: Option<NonZeroUsize>) {
        self.send(Command::Compile { tag, max_parallel });
    }

    /// Compiles, and then runs the testcases that match `requests`.
    ///
    /// Two limits apply in addition to those of the [`Runtime`]:
    ///
    /// - `max_parallel` limits the compile and simulation processes of the request.
    /// - `threads` limits the simulation threads that its simulations use together (the *thread
    ///   cap*).
    ///
    /// If requests are merged, the smallest limits apply.
    pub fn simulate(
        &self,
        requests: Vec<SimulationRequest>,
        tag: Option<RequestTag>,
        max_parallel: Option<NonZeroUsize>,
        threads: Option<NonZeroU32>,
    ) {
        self.send(Command::Simulate {
            requests,
            tag,
            max_parallel,
            threads,
        });
    }

    /// Cancels the running compile, the queued operations, and all running and waiting tests.
    pub fn cancel_all(&self) {
        self.send(Command::CancelAll);
    }

    /// Cancels what the request with `tag` asked for.
    ///
    /// If `tag` is the only tag of an operation, the operation is canceled as by
    /// [`cancel_all`](Self::cancel_all).
    ///
    /// If the operation has other tags, too, it loses `tag` and keeps running for the other
    /// requests.
    /// For `tag`, it ends right away:
    ///
    /// - while it is queued or compiles, with
    ///   [`CompileFinished`](WorkspaceEventKind::CompileFinished) without success
    /// - while it runs its tests, with
    ///   [`SimulationFinished`](WorkspaceEventKind::SimulationFinished), which counts the
    ///   unfinished tests as canceled
    ///
    /// Operations without `tag` aren't affected.
    pub fn cancel(&self, tag: RequestTag) {
        self.send(Command::Cancel(tag));
    }

    /// Cancels everything, and closes the workspace.
    ///
    /// The workspace waits for its processes to end, saves its state, and releases the lock before
    /// this method returns.
    /// Other handles of the workspace stop working.
    ///
    /// A workspace that has lost `risim-out/` saves nothing, and only unlocks its lock.
    ///
    /// Returns whether this call has closed the workspace.
    /// Otherwise, the workspace had already ended, because another handle had closed it, another
    /// process had taken it ([`OutputTaken`](WorkspaceEventKind::OutputTaken)), or its task had
    /// panicked.
    pub async fn close(self) -> bool {
        let (reply, done) = oneshot::channel();
        self.send(Command::Close(reply));
        done.await.is_ok()
    }
}

/// Opens a workspace; see [`Runtime::open_workspace`].
pub(crate) async fn open(
    runtime: Runtime,
    root: &Utf8Path,
    source: ProjectSource,
    events: mpsc::UnboundedSender<WorkspaceEvent>,
) -> Result<Workspace, OpenError> {
    let absolute = |path: &Utf8Path| {
        camino::absolute_utf8(path)
            .map(|path| sources::normalize(&path))
            .map_err(|error| OpenError::Io {
                path: path.to_owned(),
                source: error,
            })
    };
    let root = absolute(root)?;
    if !root.is_dir() {
        return Err(OpenError::Io {
            path: root,
            source: io::Error::new(
                io::ErrorKind::NotFound,
                "the workspace root isn't a directory",
            ),
        });
    }
    let layout = OutputLayout::new(&root);
    let source = match source {
        ProjectSource::ConfigFile(path) => ProjectSource::ConfigFile(absolute(&root.join(path))?),
        ProjectSource::Spec(spec) => ProjectSource::Spec(spec),
    };
    let config = ProjectConfig::new(source, runtime.check_run_options());
    let prepare_root = root.clone();
    let owner = runtime.lock_owner().to_owned();
    let tool_identifiers = runtime.tool_identifiers().clone();
    // The workspace outlives the operation that opens it, so its span must not be inside that of
    // the operation.
    let span = info_span!(parent: None, "workspace", root = root.as_str());
    let work = move || prepare(prepare_root, layout, config, tool_identifiers, &owner);
    let opened = span
        .in_scope(|| spawn_blocking(work))
        .await
        .map_err(|error| OpenError::Io {
            path: root.clone(),
            source: io::Error::other(error),
        })??;

    let root: Arc<Utf8Path> = Arc::from(root.as_path());
    let (commands, command_receiver) = mpsc::unbounded_channel();
    let (actor, snapshot) =
        span.in_scope(|| Actor::new(runtime, Arc::clone(&root), opened, command_receiver, events));
    tokio::spawn(actor.run().instrument(span));
    Ok(Workspace {
        root,
        commands,
        snapshot,
    })
}

/// The state of a workspace that was just opened.
struct Opened {
    layout: OutputLayout,
    lock: OutputLock,
    loader: Loader,
    loaded: loader::Loaded,
    compile_state: CompileState,
    results: ResultStore,
}

/// Reads the configuration, locks `risim-out/` for `owner`, extracts the built-in files, and loads
/// the stored state and the project.
fn prepare(
    root: Utf8PathBuf,
    layout: OutputLayout,
    mut config: ProjectConfig,
    tool_identifiers: ToolIdentifiers,
    owner: &str,
) -> Result<Opened, OpenError> {
    config.read()?;
    let (lock, _previous) = OutputLock::acquire(&layout, owner)?;
    let builtins_root = layout.builtins_root();
    let builtins_dir = match builtins::extract(&builtins_root) {
        Ok(dir) => dir,
        Err(source) => {
            lock.release();
            return Err(OpenError::Io {
                path: builtins_root,
                source,
            });
        },
    };
    let cache = SourceCache::load_persisted(&layout.parse_cache_file());
    let mut loader = Loader::new(
        root,
        layout.clone(),
        config,
        builtins_dir,
        tool_identifiers,
        cache,
    );
    let initial = loader.load(false);
    let compile_state = CompileState::load(&layout);
    let results = ResultStore::load(&layout);
    if let Some(model) = &initial.model {
        let names = model
            .discovery
            .runs
            .iter()
            .map(|run| run.testcase.name.as_str());
        if let Err(error) = results.retain_testcases(names) {
            tracing::warn!(%error, "failed to save the test results");
        }
    }
    Ok(Opened {
        layout,
        lock,
        loader,
        loaded: initial,
        compile_state,
        results,
    })
}

/// The new lock and the results of a `risim-out/` that was opened again.
struct Reopened {
    lock: OutputLock,
    results: ResultStore,
}

/// Sets `risim-out/` up again after it was deleted or replaced while the workspace was open.
///
/// The function locks the directory for `owner`, extracts the built-in files, and
/// [attaches](OutputLayout::attach) `layout`.
/// The test results are read from the directory, as when a workspace is opened.
///
/// The function deletes the state file and the libraries, so that the next compile compiles
/// everything.
/// They may be the rest of the old directory, or operations may have written them into a new one
/// without the lock, so they don't match the compile state.
///
/// If the workspace root is gone, the function fails instead of creating it again.
fn reopen_output(layout: &OutputLayout, owner: &str) -> Result<Reopened, OpenError> {
    if let Some(workspace_root) = layout.root().parent()
        && !workspace_root.is_dir()
    {
        return Err(OpenError::Io {
            path: workspace_root.to_owned(),
            source: io::Error::new(io::ErrorKind::NotFound, "the workspace root is gone"),
        });
    }
    let (lock, _previous) = OutputLock::acquire(layout, owner)?;
    let set_up = || {
        for stale in [layout.state_file(), layout.libraries_dir()] {
            store::remove_path(&stale).map_err(|source| OpenError::Io {
                path: stale.clone(),
                source,
            })?;
        }
        let builtins_root = layout.builtins_root();
        builtins::extract(&builtins_root).map_err(|source| OpenError::Io {
            path: builtins_root,
            source,
        })
    };
    if let Err(error) = set_up() {
        lock.release();
        return Err(error);
    }
    layout.attach();
    Ok(Reopened {
        lock,
        results: ResultStore::load(layout),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_support::TempRoot;

    #[test]
    fn reopening_starts_the_output_over() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        let (lost, _) = OutputLock::acquire(&layout, "first").unwrap();
        // Operations that ran without the lock have written these files into a new directory.
        fs::remove_dir_all(layout.root()).unwrap();
        fs::create_dir_all(layout.root()).unwrap();
        CompileState::default().save(&layout).unwrap();
        let archive = temp.write("risim-out/libraries/lib/lib.hlib", "");
        let output = temp.write("risim-out/compile_output/lib/a.txt", "");
        layout.detach();

        let Reopened { lock, results } = reopen_output(&layout, "second").unwrap();
        lost.abandon();
        assert!(lock.is_current());
        assert!(layout.is_writable());
        assert_eq!(fs::read_to_string(layout.owner_file()).unwrap(), "second");
        assert!(!layout.state_file().exists());
        assert!(!archive.exists());
        assert!(output.exists());
        assert!(layout.builtins_root().join(builtins::hash()).is_dir());
        assert!(results.snapshot().is_empty());

        // Another process has locked the directory in the meantime.
        let error = reopen_output(&layout, "third").err();
        assert!(
            matches!(&error, Some(OpenError::Locked { owner: Some(owner), .. }) if owner == "second"),
            "{error:?}"
        );
        lock.release();

        // If the whole workspace was deleted, it isn't created again.
        let gone = TempRoot::new();
        let gone_layout = OutputLayout::new(&gone.root.join("workspace"));
        let gone_error = reopen_output(&gone_layout, "fourth").err();
        assert!(
            matches!(&gone_error, Some(OpenError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound),
            "{gone_error:?}"
        );
        assert!(!gone.root.join("workspace").exists());
    }
}
