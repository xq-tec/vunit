// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Keeps the `tracing` span of the caller on other threads.

use tokio::task;
use tokio::task::JoinHandle;
use tracing::Span;

/// Runs `work` on a blocking thread, within the current span of the caller.
///
/// `tokio::task::spawn_blocking` doesn't pass the span on, so the messages and panics of `work`
/// wouldn't show which workspace or testcase they belong to.
#[track_caller]
pub(crate) fn spawn_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<T> {
    let span = Span::current();
    task::spawn_blocking(move || span.in_scope(work))
}
