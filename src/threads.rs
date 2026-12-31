// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The threads of simulations: how many each simulation gets, and the permission to use them.
//!
//! A *test* in this module is one testcase of a simulate operation, which runs in a simulation of
//! its own.
//! Before a test starts its simulator, it needs two things:
//!
//! - a permit of the operation's [`SimulationLimit`], which determines the number of threads
//! - a [`Lease`] for these threads from the [`LeaseProvider`] of the [`Runtime`](crate::Runtime)
//!
//! # Thread budget
//!
//! The *thread budget* ([`ThreadBudget`]) is the number of threads that the simulations of all
//! workspaces of a process share.
//! A test waits until one thread is free.
//! It then takes more free threads without waiting, up to its *share*: the free threads divided by
//! the tests of its operation that haven't started yet.
//! For example, 5 tests on 10 threads get 2 threads each, and 100 tests get 1 thread each.
//! A share is at least one thread, and at most
//! [`RuntimeOptions::max_threads_per_test`](crate::RuntimeOptions::max_threads_per_test).
//! A test in GUI mode takes only one thread, because its simulation starts paused.
//!
//! The budget can be resized while simulations run.
//! A running simulation keeps its threads, so a smaller size may take effect only when simulations
//! end.
//!
//! An operation can have two limits of its own: the number of its processes (`max_parallel`), and
//! its *thread cap*, which limits the threads of its simulations.
//! The thread cap is a [`ThreadBudget`] too.
//!
//! # Leases
//!
//! The owner of the runtime provides a [`LeaseProvider`], which gives each simulation the
//! permission to use its threads.
//! A lease consists of run options for the simulator, and of a guard, which the test keeps until
//! the simulator exits.
//! The provider can let a test wait, and reports the reason through [`LeaseEvents`].
//! [`NoLeases`] is a provider that grants an empty lease immediately.
//!
//! # Held runners
//!
//! A *held runner* is a simulator that keeps running after the end of its simulation, so that a
//! waveform viewer can still use it.
//! A lease asks for this with [`Lease::with_ended`]:
//!
//! 1. When the simulation ends, the test finishes with the exit status that the simulator reported.
//! 2. The provider takes over the running simulator with [`LeaseProvider::adopt`].
//!    It also gets the guard of the lease and one thread of the budget.
//!    The other threads and the limits of the operation are released.
//! 3. The provider ends the simulator when it is no longer needed.
//!    It must do so at the latest in [`LeaseProvider::release_held`], which the next run of the
//!    same testcase calls before it prepares its output directory.
//!
//! A held runner occupies a thread for which other tests may be waiting.
//! The provider can watch [`ThreadBudget::waiters`] and end held runners in this case.
//!
//! # Reported waits
//!
//! The event [`SimulationEvent::TestThreads`] tells what a test waits for.
//! The test itself reports [`WaitReason::Budget`], and the provider reports all other states.

use std::any::Any;
use std::fmt;
use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use tokio::sync::AcquireError;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;
use tokio::sync::watch;

use crate::crash::SimulatorProcess;
use crate::process::Process;
use crate::runner::SimulationEvent;
use crate::runner::SimulationEvents;
use crate::simulator::RunOptions;
use crate::sync::lock_unpoisoned;

// -------------------------------------------------------------------------------------------------
// States
// -------------------------------------------------------------------------------------------------

/// What a test does with its threads, as reported by [`SimulationEvent::TestThreads`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadState {
    /// The test waits for threads.
    Waiting(WaitReason),
    /// The simulation runs with `threads` threads.
    Running {
        /// The number of threads.
        threads: u32,
    },
}

/// The reason why a test waits for threads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitReason {
    /// All threads of the runtime's [`ThreadBudget`] are in use.
    Budget {
        /// The size of the budget.
        threads: u32,
    },
    /// The simulations of all processes together use all threads of the machine.
    ///
    /// The [`LeaseProvider`] reports this.
    MachineSlots {
        /// The number of threads of the machine.
        threads: u32,
    },
    /// All threads of a pool that several machines share are in use.
    ///
    /// The [`LeaseProvider`] reports this.
    FloatingPool {
        /// The size of the pool.
        pool: u32,
    },
}

// -------------------------------------------------------------------------------------------------
// Budget
// -------------------------------------------------------------------------------------------------

/// A resizable number of simulation threads.
///
/// Clones are cheap and share the threads.
#[derive(Debug, Clone)]
pub struct ThreadBudget {
    inner: Arc<BudgetInner>,
}

#[derive(Debug)]
struct BudgetInner {
    semaphore: Arc<Semaphore>,
    state: Mutex<BudgetState>,
    /// The number of acquisitions that wait for a thread.
    waiters: watch::Sender<u32>,
}

#[derive(Debug)]
struct BudgetState {
    /// The size of the budget.
    threads: NonZeroU32,
    /// The number of threads that still have to be removed after the budget was made smaller.
    ///
    /// These threads were in use at that time.
    /// Threads that are returned pay off this debt before they become free again.
    debt: usize,
}

impl ThreadBudget {
    /// Creates a budget of `threads` threads.
    pub fn new(threads: NonZeroU32) -> Self {
        Self {
            inner: Arc::new(BudgetInner {
                semaphore: Arc::new(Semaphore::new(to_usize(threads.get()))),
                state: Mutex::new(BudgetState { threads, debt: 0 }),
                waiters: watch::Sender::new(0),
            }),
        }
    }

    /// Returns the size of the budget.
    pub fn threads(&self) -> NonZeroU32 {
        lock_unpoisoned(&self.inner.state).threads
    }

    /// Returns the number of threads that are free now.
    pub fn available(&self) -> usize {
        self.inner.semaphore.available_permits()
    }

    /// Returns a receiver for the number of acquisitions that wait for a thread of this budget.
    ///
    /// A test that waits for the process limit or the thread cap of its operation doesn't count.
    pub fn waiters(&self) -> watch::Receiver<u32> {
        self.inner.waiters.subscribe()
    }

    /// Changes the size of the budget to `threads`.
    ///
    /// If the budget grows, the new threads are free immediately.
    /// If it shrinks, free threads are removed immediately, and threads in use when they are
    /// returned.
    /// Running simulations therefore keep their threads.
    pub fn resize(&self, threads: NonZeroU32) {
        let mut state = lock_unpoisoned(&self.inner.state);
        let old = to_usize(state.threads.get());
        let new = to_usize(threads.get());
        if new < old {
            let shrink = old - new;
            let taken = self.inner.semaphore.forget_permits(shrink);
            state.debt += shrink - taken;
        } else {
            let grow = new - old;
            let paid = grow.min(state.debt);
            state.debt -= paid;
            self.inner.semaphore.add_permits(grow - paid);
        }
        state.threads = threads;
    }

    /// Waits for one thread, and then takes free threads without waiting, up to `share` in total.
    ///
    /// # Errors
    ///
    /// Fails if the budget is closed, which never happens.
    pub async fn acquire(&self, share: NonZeroU32) -> Result<ThreadPermit, AcquireError> {
        let mut permit = self.acquire_one().await?;
        self.extend(&mut permit, share.get());
        Ok(permit)
    }

    /// Waits for one thread, and counts as a waiter during this time.
    async fn acquire_one(&self) -> Result<ThreadPermit, AcquireError> {
        if let Some(permit) = self.try_acquire_one() {
            return Ok(permit);
        }
        let _waiter = Waiter::new(&self.inner.waiters);
        let permit = Arc::clone(&self.inner.semaphore).acquire_owned().await?;
        Ok(self.permit(permit))
    }

    /// Takes one thread without waiting, if one is free.
    fn try_acquire_one(&self) -> Option<ThreadPermit> {
        let permit = Arc::clone(&self.inner.semaphore).try_acquire_owned().ok()?;
        Some(self.permit(permit))
    }

    /// Adds free threads to `permit` without waiting, up to `threads` in total.
    fn extend(&self, permit: &mut ThreadPermit, threads: u32) {
        let wanted = threads.saturating_sub(permit.threads());
        let free = u32::try_from(self.available()).unwrap_or(u32::MAX);
        let extra = wanted.min(free);
        if extra == 0 {
            return;
        }
        // If another acquisition takes some of the free threads first, the permit stays as it is.
        if let Ok(more) = Arc::clone(&self.inner.semaphore).try_acquire_many_owned(extra)
            && let Some(held) = &mut permit.permit
        {
            held.merge(more);
        }
    }

    fn permit(&self, permit: OwnedSemaphorePermit) -> ThreadPermit {
        ThreadPermit {
            budget: Arc::clone(&self.inner),
            permit: Some(permit),
        }
    }
}

/// Counts an acquisition as a waiter of a [`ThreadBudget`] until it is dropped.
///
/// Because it is a guard, a canceled acquisition stops counting too.
struct Waiter<'a>(&'a watch::Sender<u32>);

impl<'a> Waiter<'a> {
    fn new(waiters: &'a watch::Sender<u32>) -> Self {
        waiters.send_modify(|count| *count = count.saturating_add(1));
        Self(waiters)
    }
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count = count.saturating_sub(1));
    }
}

/// Threads that were taken from a [`ThreadBudget`], and are returned when the permit is dropped.
#[derive(Debug)]
pub struct ThreadPermit {
    budget: Arc<BudgetInner>,
    /// The permit of the semaphore; it is `None` only during the drop.
    permit: Option<OwnedSemaphorePermit>,
}

impl ThreadPermit {
    /// Returns the number of threads.
    pub fn threads(&self) -> u32 {
        self.permit.as_ref().map_or(0, |permit| {
            u32::try_from(permit.num_permits()).unwrap_or(u32::MAX)
        })
    }

    /// Gives threads back to the budget, so that at most `threads` remain.
    fn shrink_to(&mut self, threads: u32) {
        let Some(permit) = &mut self.permit else {
            return;
        };
        let surplus = permit.num_permits().saturating_sub(to_usize(threads));
        if surplus > 0
            && let Some(returned) = permit.split(surplus)
        {
            self.budget.release(returned);
        }
    }
}

impl Drop for ThreadPermit {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            self.budget.release(permit);
        }
    }
}

impl BudgetInner {
    /// Takes back the threads of `permit`.
    ///
    /// They pay off the debt of a shrink first, and only the rest becomes free.
    fn release(&self, mut permit: OwnedSemaphorePermit) {
        let mut state = lock_unpoisoned(&self.state);
        let paid = state.debt.min(permit.num_permits());
        if paid > 0
            && let Some(forgotten) = permit.split(paid)
        {
            forgotten.forget();
            state.debt -= paid;
        }
        drop(permit);
    }
}

/// Returns the share of a test: `free` divided by the number of `waiting` tests, but at least one
/// thread.
pub fn share(free: usize, waiting: usize) -> NonZeroU32 {
    let share = free.checked_div(waiting).unwrap_or(free);
    u32::try_from(share)
        .ok()
        .and_then(NonZeroU32::new)
        .unwrap_or(NonZeroU32::MIN)
}

/// Converts a thread count; this never fails on the supported platforms.
fn to_usize(threads: u32) -> usize {
    usize::try_from(threads).unwrap_or(usize::MAX)
}

// -------------------------------------------------------------------------------------------------
// Limit of an operation
// -------------------------------------------------------------------------------------------------

/// The limits for the simulations of an operation.
///
/// The [`ThreadBudget`] of the runtime always applies.
/// The operation can also have a maximum number of processes, and a thread cap.
/// Clones are cheap and share the limits.
#[derive(Debug, Clone)]
pub struct SimulationLimit {
    budget: ThreadBudget,
    processes: Option<Arc<Semaphore>>,
    threads: Option<ThreadBudget>,
}

/// The permission to run a simulation with [`threads`](Self::threads) threads.
///
/// Dropping it releases the threads and the limits of the operation.
#[derive(Debug)]
pub struct SimulationPermit {
    _process: Option<OwnedSemaphorePermit>,
    _cap: Option<ThreadPermit>,
    threads: ThreadPermit,
}

impl SimulationPermit {
    /// Returns the number of threads.
    pub fn threads(&self) -> u32 {
        self.threads.threads()
    }

    /// Releases everything except one thread of the budget, and returns this thread.
    ///
    /// A held runner uses this: it keeps one thread, but the limits of its operation are free for
    /// the other tests.
    pub fn into_budget_permit(self) -> ThreadPermit {
        let mut threads = self.threads;
        threads.shrink_to(1);
        threads
    }
}

impl SimulationLimit {
    /// Creates the limits of an operation.
    ///
    /// `processes` is a semaphore with one permit for each process that the operation may run at
    /// the same time, and `threads` is its thread cap.
    pub const fn new(
        budget: ThreadBudget,
        processes: Option<Arc<Semaphore>>,
        threads: Option<ThreadBudget>,
    ) -> Self {
        Self {
            budget,
            processes,
            threads,
        }
    }

    /// Waits for the permission to run one of `waiting` tests that haven't started yet.
    ///
    /// The test gets its share of the free threads, but at most `max_threads`.
    /// If no thread of the budget is free, `on_budget_wait` is called with the size of the budget
    /// before the wait starts.
    ///
    /// The function waits for the limits of the operation first.
    /// Otherwise, the test would hold threads of the budget during this wait, although other
    /// operations could use them.
    ///
    /// # Errors
    ///
    /// Fails if a semaphore is closed.
    pub async fn acquire(
        &self,
        waiting: usize,
        max_threads: NonZeroU32,
        on_budget_wait: impl FnOnce(NonZeroU32),
    ) -> Result<SimulationPermit, AcquireError> {
        let process = match &self.processes {
            Some(semaphore) => Some(Arc::clone(semaphore).acquire_owned().await?),
            None => None,
        };
        let mut cap = match &self.threads {
            Some(threads) => {
                let mut permit = threads.acquire_one().await?;
                let share = share(threads.available() + 1, waiting).min(max_threads);
                threads.extend(&mut permit, share.get());
                Some(permit)
            },
            None => None,
        };
        let limit = cap
            .as_ref()
            .and_then(|cap| NonZeroU32::new(cap.threads()))
            .unwrap_or(max_threads);
        let mut threads = if let Some(permit) = self.budget.try_acquire_one() {
            permit
        } else {
            on_budget_wait(self.budget.threads());
            self.budget.acquire_one().await?
        };
        let share = share(self.budget.available() + 1, waiting).min(limit);
        self.budget.extend(&mut threads, share.get());
        if let Some(cap) = &mut cap {
            cap.shrink_to(threads.threads());
        }
        Ok(SimulationPermit {
            _process: process,
            _cap: cap,
            threads,
        })
    }
}

impl From<ThreadBudget> for SimulationLimit {
    /// Creates a limit that consists only of `budget`.
    fn from(budget: ThreadBudget) -> Self {
        Self::new(budget, None, None)
    }
}

// -------------------------------------------------------------------------------------------------
// Leases
// -------------------------------------------------------------------------------------------------

/// The future of [`LeaseProvider::lease`].
pub type LeaseFuture<'a> = Pin<Box<dyn Future<Output = Result<Lease, String>> + Send + 'a>>;

/// The future of [`LeaseProvider::release_held`].
pub type ReleaseFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// Gives the simulations of a runtime the permission to use their threads.
pub trait LeaseProvider: Send + Sync + fmt::Debug {
    /// Grants the lease for the simulation of `test`, which has `threads` threads of the budget.
    ///
    /// The provider can let the test wait, and reports the reason through `events`.
    /// If the test is canceled during this time, the future is dropped.
    /// If the provider returns an error, the test fails, and its output contains the message.
    ///
    /// The guard of the lease can keep a clone of `events` to report states while the simulator
    /// runs.
    /// The test drops the guard before it sends [`SimulationEvent::TestFinished`].
    /// If the simulator is held, the guard is passed to [`adopt`](Self::adopt) instead.
    /// From the held end on, the provider must not report states of the test anymore, because the
    /// test has finished.
    fn lease<'a>(&'a self, test: &'a str, threads: u32, events: &'a LeaseEvents)
    -> LeaseFuture<'a>;

    /// Takes over the simulator of a test whose simulation has ended, but whose process is held.
    ///
    /// This happens only if the lease asked for it with [`Lease::with_ended`].
    /// The provider must keep the guard and the thread until the process exits.
    /// It must also end the process when [`release_held`](Self::release_held) is called for the
    /// same testcase.
    ///
    /// The method is called on the tokio runtime, after the test's
    /// [`SimulationEvent::TestFinished`].
    /// The test still holds its testcase lock at this point, so no other run of the testcase can
    /// start.
    ///
    /// If the process ends without being ended by the provider, the provider should call
    /// [`SimulatorProcess::examine`], because the test no longer notices a crash.
    /// It must do so before `release_held` returns, because the next run overwrites the output.
    ///
    /// The default implementation terminates the process.
    fn adopt(&self, mut held: HeldRunner) {
        tokio::spawn(async move {
            if let Err(error) = held.process.terminate().await {
                tracing::warn!(test = %held.test, %error, "failed to terminate a held simulator");
            }
        });
    }

    /// Ends the held runner of the testcase `test`, if there is one, and waits for its exit.
    ///
    /// `workspace_root` is the workspace of the testcase.
    /// A test calls this method before it prepares its output directory, because the held runner
    /// still writes to this directory.
    /// The test already holds its testcase lock at this point.
    /// If the test is canceled, the future is dropped.
    ///
    /// The default implementation returns immediately.
    #[expect(unused_variables, reason = "the default holds no simulators")]
    fn release_held<'a>(
        &'a self,
        workspace_root: &'a Utf8Path,
        test: &'a str,
    ) -> ReleaseFuture<'a> {
        Box::pin(std::future::ready(()))
    }
}

/// A held runner that a test passes to [`LeaseProvider::adopt`].
pub struct HeldRunner {
    /// The full name of the testcase.
    pub test: String,
    /// The root of the test's workspace, or `None` for a simulation outside of a workspace.
    pub workspace_root: Option<Utf8PathBuf>,
    /// The running simulator.
    pub process: Process,
    /// The description of the simulator, with which the provider examines its end; see
    /// [`LeaseProvider::adopt`].
    pub simulator: SimulatorProcess,
    /// The guard of the test's lease ([`Lease::guard`]).
    pub guard: Box<dyn Any + Send>,
    /// The thread of the budget that the held runner occupies.
    pub threads: ThreadPermit,
}

impl fmt::Debug for HeldRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeldRunner")
            .field("test", &self.test)
            .field("workspace_root", &self.workspace_root)
            .field("process", &self.process)
            .field("threads", &self.threads)
            .finish_non_exhaustive()
    }
}

/// The permission of a simulation to use its threads.
pub struct Lease {
    /// Run options for the simulator, such as `lease-dir`.
    ///
    /// They override the other run options of the simulation; see
    /// [`SimulateArgs::lease_options`](crate::simulator::SimulateArgs::lease_options).
    pub options: RunOptions,
    /// A value that is dropped when the simulation no longer uses its threads.
    ///
    /// The test keeps it until the simulator has exited or was killed.
    /// If the simulator is held, the test passes the guard on in [`HeldRunner::guard`].
    pub guard: Box<dyn Any + Send>,
}

impl Lease {
    /// Creates a lease without run options and without a guard.
    pub fn empty() -> Self {
        Self {
            options: RunOptions::new(),
            guard: Box::new(()),
        }
    }

    /// Asks to hold the simulator when its simulation ends.
    ///
    /// When the simulator reports that its simulation has ended and that it keeps running, the
    /// provider sends the exit status of the simulation to `ended`.
    /// The test then finishes with this status, and calls [`LeaseProvider::adopt`].
    /// If the sender is dropped instead, the test waits for the simulator's exit as usual.
    #[must_use]
    pub fn with_ended(self, ended: oneshot::Receiver<i32>) -> Self {
        Self {
            options: self.options,
            guard: Box::new(HoldingGuard {
                ended,
                guard: self.guard,
            }),
        }
    }

    /// Takes the receiver that was passed to [`with_ended`](Self::with_ended), if any.
    ///
    /// This also restores the original guard of the lease.
    pub(crate) fn take_ended(&mut self) -> Option<oneshot::Receiver<i32>> {
        let guard = std::mem::replace(&mut self.guard, Box::new(()));
        match guard.downcast::<HoldingGuard>() {
            Ok(holding) => {
                self.guard = holding.guard;
                Some(holding.ended)
            },
            Err(guard) => {
                self.guard = guard;
                None
            },
        }
    }
}

/// The guard of a lease that asks to hold its simulator; see [`Lease::with_ended`].
///
/// It contains the receiver, so that [`Lease`] doesn't need a third field.
/// Providers can therefore still build a lease from its two public fields.
struct HoldingGuard {
    ended: oneshot::Receiver<i32>,
    guard: Box<dyn Any + Send>,
}

impl fmt::Debug for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lease")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

/// A [`LeaseProvider`] that grants empty leases immediately.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoLeases;

impl LeaseProvider for NoLeases {
    fn lease<'a>(
        &'a self,
        _test: &'a str,
        _threads: u32,
        _events: &'a LeaseEvents,
    ) -> LeaseFuture<'a> {
        Box::pin(std::future::ready(Ok(Lease::empty())))
    }
}

/// Reports the thread states of one test on behalf of a [`LeaseProvider`].
#[derive(Debug, Clone)]
pub struct LeaseEvents {
    name: String,
    events: SimulationEvents,
    workspace_root: Option<Utf8PathBuf>,
}

impl LeaseEvents {
    /// Creates a reporter for the test `name`, which sends to `events`.
    pub const fn new(name: String, events: SimulationEvents) -> Self {
        Self {
            name,
            events,
            workspace_root: None,
        }
    }

    /// Sets the root of the test's workspace.
    #[must_use]
    pub fn with_workspace_root(self, workspace_root: Utf8PathBuf) -> Self {
        Self {
            workspace_root: Some(workspace_root),
            ..self
        }
    }

    /// Returns the root of the test's workspace, or `None` for a simulation outside of a workspace.
    pub fn workspace_root(&self) -> Option<&Utf8Path> {
        self.workspace_root.as_deref()
    }

    /// Reports `state` as [`SimulationEvent::TestThreads`].
    pub fn report(&self, state: ThreadState) {
        self.events.send(SimulationEvent::TestThreads {
            name: self.name.clone(),
            state,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn threads(count: u32) -> NonZeroU32 {
        NonZeroU32::new(count).expect("non-zero")
    }

    #[test]
    fn shares_divide_the_free_threads() {
        assert_eq!(share(10, 5), threads(2));
        assert_eq!(share(10, 100), threads(1));
        assert_eq!(share(10, 3), threads(3));
        assert_eq!(share(0, 3), threads(1));
        assert_eq!(share(4, 0), threads(4));
    }

    #[tokio::test]
    async fn acquire_takes_up_to_the_share_without_waiting() {
        let budget = ThreadBudget::new(threads(4));
        let first = budget.acquire(threads(3)).await.unwrap();
        assert_eq!(first.threads(), 3);
        let second = budget.acquire(threads(3)).await.unwrap();
        assert_eq!(second.threads(), 1);
        assert_eq!(budget.available(), 0);
        drop(first);
        assert_eq!(budget.available(), 3);
        drop(second);
        assert_eq!(budget.available(), 4);
    }

    #[tokio::test]
    async fn a_shrink_drains_as_permits_return() {
        let budget = ThreadBudget::new(threads(4));
        let held = budget.acquire(threads(3)).await.unwrap();
        budget.resize(threads(2));
        assert_eq!(budget.threads(), threads(2));
        // The free thread is removed immediately, and one of the held ones when they are returned.
        assert_eq!(budget.available(), 0);
        drop(held);
        assert_eq!(budget.available(), 2);

        // Growing the budget pays off a debt first.
        let again = budget.acquire(threads(2)).await.unwrap();
        budget.resize(threads(1));
        budget.resize(threads(3));
        assert_eq!(budget.available(), 1);
        drop(again);
        assert_eq!(budget.available(), 3);
    }

    #[tokio::test]
    async fn the_operation_cap_bounds_the_threads() {
        let budget = ThreadBudget::new(threads(8));
        let limit = SimulationLimit::new(budget.clone(), None, Some(ThreadBudget::new(threads(3))));
        let mut waited = false;
        let first = limit
            .acquire(1, NonZeroU32::MAX, |_| waited = true)
            .await
            .unwrap();
        assert_eq!(first.threads(), 3);
        assert_eq!(budget.available(), 5);
        assert!(!waited);
        drop(first);
        // A GUI test takes one thread.
        let gui = limit.acquire(1, NonZeroU32::MIN, |_| {}).await.unwrap();
        assert_eq!(gui.threads(), 1);
        assert_eq!(budget.available(), 7);
    }

    /// Waits until the number of waiters is `count`.
    async fn wait_for_waiters(waiters: &mut watch::Receiver<u32>, count: u32) {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            waiters.wait_for(|&waiting| waiting == count),
        )
        .await
        .expect("the waiters")
        .expect("the budget");
    }

    #[tokio::test]
    async fn waiters_count_budget_waits_only() {
        let budget = ThreadBudget::new(threads(1));
        let mut waiters = budget.waiters();
        // An acquisition that gets a free thread doesn't wait.
        let held = budget.acquire(threads(1)).await.unwrap();
        assert_eq!(*waiters.borrow(), 0);

        let waiting = tokio::spawn({
            let budget = budget.clone();
            async move {
                budget
                    .acquire(threads(1))
                    .await
                    .map(|permit| permit.threads())
            }
        });
        wait_for_waiters(&mut waiters, 1).await;

        // Tests that wait for the processes or the thread cap of an operation don't count.
        let processes = Arc::new(Semaphore::new(1));
        let process = Arc::clone(&processes).acquire_owned().await.unwrap();
        let cap = ThreadBudget::new(threads(1));
        let capped = cap.acquire(threads(1)).await.unwrap();
        let by_processes = SimulationLimit::new(budget.clone(), Some(processes), None);
        let by_cap = SimulationLimit::new(budget.clone(), None, Some(cap.clone()));
        let blocked = tokio::spawn(async move {
            tokio::join!(
                by_processes.acquire(1, NonZeroU32::MAX, |_| {}),
                by_cap.acquire(1, NonZeroU32::MAX, |_| {}),
            )
        });
        let mut cap_waiters = cap.waiters();
        wait_for_waiters(&mut cap_waiters, 1).await;
        assert_eq!(*waiters.borrow(), 1);
        blocked.abort();
        assert!(blocked.await.unwrap_err().is_cancelled());
        wait_for_waiters(&mut cap_waiters, 0).await;
        drop((process, capped));

        // A canceled acquisition stops counting.
        let cancelled = tokio::spawn({
            let budget = budget.clone();
            async move {
                budget
                    .acquire(threads(1))
                    .await
                    .map(|permit| permit.threads())
            }
        });
        wait_for_waiters(&mut waiters, 2).await;
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());
        wait_for_waiters(&mut waiters, 1).await;

        drop(held);
        assert_eq!(waiting.await.unwrap().unwrap(), 1);
        wait_for_waiters(&mut waiters, 0).await;
    }

    #[tokio::test]
    async fn a_budget_permit_keeps_one_thread() {
        let budget = ThreadBudget::new(threads(4));
        let processes = Arc::new(Semaphore::new(1));
        let cap = ThreadBudget::new(threads(3));
        let limit = SimulationLimit::new(
            budget.clone(),
            Some(Arc::clone(&processes)),
            Some(cap.clone()),
        );
        let permit = limit.acquire(1, NonZeroU32::MAX, |_| {}).await.unwrap();
        assert_eq!(permit.threads(), 3);
        let kept = permit.into_budget_permit();
        assert_eq!(kept.threads(), 1);
        assert_eq!(budget.available(), 3);
        assert_eq!(processes.available_permits(), 1);
        assert_eq!(cap.available(), 3);
        drop(kept);
        assert_eq!(budget.available(), 4);
    }

    #[tokio::test]
    async fn a_full_budget_reports_the_wait() {
        let budget = ThreadBudget::new(threads(1));
        let limit = SimulationLimit::from(budget.clone());
        let held = limit.acquire(1, NonZeroU32::MAX, |_| {}).await.unwrap();
        let (sender, receiver) = mpsc::channel();
        let waiting = tokio::spawn(async move {
            limit
                .acquire(1, NonZeroU32::MAX, move |size| {
                    sender.send(size).ok();
                })
                .await
                .map(|permit| permit.threads())
        });
        let size = loop {
            if let Ok(size) = receiver.try_recv() {
                break size;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(size, threads(1));
        // Growing the budget wakes the waiting test.
        budget.resize(threads(2));
        assert_eq!(waiting.await.unwrap().unwrap(), 1);
        drop(held);
    }
}
