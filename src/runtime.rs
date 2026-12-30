// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The resources that all workspaces of a process share.
//!
//! All workspaces of a process should be opened through the same [`Runtime`], because its limits on
//! compile processes and simulation threads apply to all of them together.
//! An operation can lower these limits for its own processes with a [`ProcessLimit`] or a
//! [`SimulationLimit`].
//!
//! The runtime also holds what is the same for every workspace: the detected risim-runner and the
//! analyzer, the default run options, and the provider of the simulations' leases
//! ([`crate::threads`]).

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use thiserror::Error;
use tokio::sync::AcquireError;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;

use crate::simulator::CheckRunOptions;
use crate::simulator::DetectError;
use crate::simulator::RunOptions;
use crate::simulator::Simulator;
use crate::threads::LeaseProvider;
use crate::threads::SimulationLimit;
use crate::threads::ThreadBudget;
use crate::vhdl_conditional::ToolIdentifiers;
use crate::workspace;
use crate::workspace::OpenError;
use crate::workspace::ProjectSource;
use crate::workspace::Workspace;
use crate::workspace::WorkspaceEvent;

/// The settings of a [`Runtime`].
#[derive(Debug, Clone)]
pub struct RuntimeOptions {
    /// The *analyzer*: the riSim CLI `risim`, whose command `risim analyze` compiles the sources.
    pub analyzer: Utf8PathBuf,
    /// The risim-runner executable, which runs the simulations (`risim-runner run`).
    pub runner: Utf8PathBuf,
    /// The run options that every simulation gets unless the options of its configuration override
    /// them.
    ///
    /// The application can use them for defaults from its environment.
    /// [`Simulator::simulate_command`] merges the options.
    pub run_defaults: RunOptions,
    /// Checks the run options in the `[options]` table of `risim-config.toml`.
    ///
    /// [`config::load`](crate::config::load) calls it for one key at a time.
    /// If the check fails, the error becomes a configuration diagnostic, and the key is left out.
    ///
    /// With `None`, the options aren't checked before risim-runner reads them.
    pub check_run_options: Option<CheckRunOptions>,
    /// The identifiers of the VHDL conditional analysis that describe the tool, such as
    /// `TOOL_VERSION`.
    ///
    /// They must have the same values as in the analyzer, so that the scan of the VHDL files sees
    /// the same text as the analysis; see [`crate::vhdl_conditional`].
    pub tool_identifiers: ToolIdentifiers,
    /// The threads that the simulations of all workspaces share.
    ///
    /// A simulation in GUI mode keeps its threads while it is paused.
    /// The caller may keep a clone of the budget to resize it later.
    pub threads: ThreadBudget,
    /// The maximum number of threads that one simulation takes from the budget.
    ///
    /// This should be the number of threads that a simulation can use.
    /// It limits the share of a simulation; see [`crate::threads`].
    pub max_threads_per_test: NonZeroU32,
    /// The maximum number of compile processes that run at the same time in all workspaces.
    pub max_parallel_compiles: NonZeroUsize,
    /// Grants the leases of the simulations.
    ///
    /// [`NoLeases`](crate::threads::NoLeases) is a provider that grants empty leases.
    pub leases: Arc<dyn LeaseProvider>,
    /// The *owner record*: a text that describes this process, by convention a JSON object.
    ///
    /// Every open workspace writes it to `risim-out/owner.json` while it holds the lock.
    /// Another process that finds the workspace locked gets the text in [`OpenError::Locked`].
    pub lock_owner: String,
}

/// The reason why a [`Runtime`] can't be created.
#[derive(Debug, Error)]
pub enum RuntimeError {
    /// risim-runner can't be run, or its version can't be determined.
    #[error(transparent)]
    Simulator(#[from] DetectError),
}

#[derive(Debug)]
struct Inner {
    simulator: Simulator,
    run_defaults: Arc<RunOptions>,
    check_run_options: Option<CheckRunOptions>,
    tool_identifiers: ToolIdentifiers,
    lock_owner: String,
    threads: ThreadBudget,
    max_threads_per_test: NonZeroU32,
    leases: Arc<dyn LeaseProvider>,
    compile_semaphore: Arc<Semaphore>,
}

/// The resources that all workspaces of a process share; cheap to clone.
#[derive(Debug, Clone)]
pub struct Runtime {
    inner: Arc<Inner>,
}

impl Runtime {
    /// Creates a runtime, and detects the version of risim-runner with `--version`.
    ///
    /// # Errors
    ///
    /// Fails if risim-runner can't be run, if its version can't be determined, or if it reads
    /// another format of run options; see [`Simulator::detect`].
    pub async fn new(options: RuntimeOptions) -> Result<Self, RuntimeError> {
        let simulator = Simulator::detect(&options.runner, &options.analyzer).await?;
        tracing::info!(
            path = %simulator.path(),
            analyzer = %simulator.analyzer(),
            version = ?simulator.version(),
            "detected risim-runner"
        );
        Ok(Self {
            inner: Arc::new(Inner {
                simulator,
                run_defaults: Arc::new(options.run_defaults),
                check_run_options: options.check_run_options,
                tool_identifiers: options.tool_identifiers,
                lock_owner: options.lock_owner,
                threads: options.threads,
                max_threads_per_test: options.max_threads_per_test,
                leases: options.leases,
                compile_semaphore: Arc::new(Semaphore::new(options.max_parallel_compiles.get())),
            }),
        })
    }

    /// The detected risim-runner.
    pub fn simulator(&self) -> &Simulator {
        &self.inner.simulator
    }

    /// The default run options of every simulation ([`RuntimeOptions::run_defaults`]).
    pub(crate) fn run_defaults(&self) -> &Arc<RunOptions> {
        &self.inner.run_defaults
    }

    /// The check of the run options of `risim-config.toml`
    /// ([`RuntimeOptions::check_run_options`]).
    pub(crate) fn check_run_options(&self) -> Option<CheckRunOptions> {
        self.inner.check_run_options
    }

    /// The conditional analysis identifiers that describe the tool
    /// ([`RuntimeOptions::tool_identifiers`]).
    pub(crate) fn tool_identifiers(&self) -> &ToolIdentifiers {
        &self.inner.tool_identifiers
    }

    /// The owner record of the workspace locks ([`RuntimeOptions::lock_owner`]).
    pub(crate) fn lock_owner(&self) -> &str {
        &self.inner.lock_owner
    }

    /// The simulation threads of all workspaces ([`RuntimeOptions::threads`]).
    pub fn threads(&self) -> &ThreadBudget {
        &self.inner.threads
    }

    /// The maximum number of threads of one simulation ([`RuntimeOptions::max_threads_per_test`]).
    pub fn max_threads_per_test(&self) -> NonZeroU32 {
        self.inner.max_threads_per_test
    }

    /// The provider of the simulations' leases ([`RuntimeOptions::leases`]).
    ///
    /// It also serves the simulations that the process runs outside of a workspace.
    pub fn leases(&self) -> &Arc<dyn LeaseProvider> {
        &self.inner.leases
    }

    /// Returns a limit by the shared thread budget alone ([`RuntimeOptions::threads`]).
    ///
    /// It is meant for simulations that the process runs outside of a workspace, so that they share
    /// the budget with the testcases.
    pub fn simulation_limit(&self) -> SimulationLimit {
        SimulationLimit::from(self.inner.threads.clone())
    }

    /// Limits the number of concurrent compile processes.
    pub(crate) fn compile_semaphore(&self) -> &Arc<Semaphore> {
        &self.inner.compile_semaphore
    }

    /// Opens the workspace at `root`.
    ///
    /// This locks `risim-out/` and writes the owner record, loads the stored state and the project,
    /// and starts to watch the files of the project.
    ///
    /// `events` receives every event of the workspace.
    /// The first ones contain the testcases and the diagnostics of the loaded project.
    ///
    /// # Errors
    ///
    /// Fails if another process holds the lock, if `risim-out/` can't be set up, or if the
    /// configuration file can't be read.
    /// If the configuration file has errors, the workspace still opens and reports them as
    /// diagnostics.
    pub async fn open_workspace(
        &self,
        root: &Utf8Path,
        source: ProjectSource,
        events: mpsc::UnboundedSender<WorkspaceEvent>,
    ) -> Result<Workspace, OpenError> {
        workspace::open(self.clone(), root, source, events).await
    }
}

/// The limit on the concurrent compile processes of one operation; cheap to clone.
///
/// It consists of the semaphore that all operations of a [`Runtime`] share, and optionally of a
/// second one for the operation alone.
#[derive(Debug, Clone)]
pub struct ProcessLimit {
    shared: Arc<Semaphore>,
    operation: Option<Arc<Semaphore>>,
}

/// The permission to run one process, which is released when it is dropped.
#[derive(Debug)]
pub struct ProcessPermit {
    _operation: Option<OwnedSemaphorePermit>,
    _shared: OwnedSemaphorePermit,
}

impl ProcessLimit {
    /// Creates a limit by `shared` and, if given, also by `operation`.
    pub const fn new(shared: Arc<Semaphore>, operation: Option<Arc<Semaphore>>) -> Self {
        Self { shared, operation }
    }

    /// Waits for a permit from each semaphore.
    ///
    /// The permit of the operation comes first.
    /// Otherwise, a process that waits for it would hold a shared permit that other operations
    /// could use.
    ///
    /// # Errors
    ///
    /// Fails if a semaphore is closed.
    pub async fn acquire(&self) -> Result<ProcessPermit, AcquireError> {
        let operation = match &self.operation {
            Some(semaphore) => Some(Arc::clone(semaphore).acquire_owned().await?),
            None => None,
        };
        let shared = Arc::clone(&self.shared).acquire_owned().await?;
        Ok(ProcessPermit {
            _operation: operation,
            _shared: shared,
        })
    }
}

impl From<Arc<Semaphore>> for ProcessLimit {
    /// Creates a limit by `shared` alone.
    fn from(shared: Arc<Semaphore>) -> Self {
        Self::new(shared, None)
    }
}
