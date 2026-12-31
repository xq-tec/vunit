// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The macro `bug!`, which reports an internal error of this crate.
//!
//! The macro creates an event at level ERROR with the target [`TARGET`].
//! riSim recognizes internal errors by this target, and stores a record of each one.
//! This crate has its own copy of riSim's macro, because it must not depend on riSim's proprietary
//! crates.

use std::fmt;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use tracing::Dispatch;
use tracing::Event;
use tracing::Metadata;
use tracing::Subscriber;
use tracing::dispatcher;
use tracing::field::Field;
use tracing::field::Visit;
use tracing::span;
use tracing::subscriber::NoSubscriber;

/// The target of the events of `bug!`.
///
/// It must be the same as `risim_internal_errors::TARGET`.
pub(crate) const TARGET: &str = "internal_error";

/// Reports an internal error of this crate, such as a broken invariant.
///
/// The syntax is that of `tracing::error!`, but without a target.
/// The process continues after the macro, so the code must still handle the situation.
///
/// External conditions, such as invalid input or a full disk, aren't internal errors.
/// They are logged with `tracing::error!` or `tracing::warn!`.
///
/// The field `crash = true` marks the crash of a child process, for which riSim's record gets a kind
/// of its own.
///
/// # Panics
///
/// In a debug build, the macro panics if the current thread has no `tracing` subscriber.
/// Unit tests usually have none, and would otherwise not notice the internal error.
macro_rules! bug {
    ($($event:tt)+) => {
        $crate::bug::emit(|| {
            ::tracing::event!(
                target: $crate::bug::TARGET,
                ::tracing::Level::ERROR,
                $($event)+
            );
        })
    };
}

pub(crate) use bug;

/// Runs `event`, which creates the event of `bug!`.
///
/// # Panics
///
/// Panics with the text of the event in a debug build if this thread has no subscriber.
#[inline(never)]
#[track_caller]
pub(crate) fn emit(event: impl FnOnce()) {
    // `dispatcher::has_been_set` isn't enough: it stays `true` after a test on any thread has used
    // a subscriber for a while.
    if cfg!(debug_assertions) && dispatcher::get_default(Dispatch::is::<NoSubscriber>) {
        panic_with(event);
    }
    event();
}

/// Panics with the text of the event that `event` creates.
#[track_caller]
fn panic_with(event: impl FnOnce()) -> ! {
    let text = Arc::new(Mutex::new(Text::default()));
    dispatcher::with_default(&Dispatch::new(TextOfEvent(Arc::clone(&text))), event);
    let text = text.lock().unwrap_or_else(PoisonError::into_inner);
    #[expect(clippy::panic, reason = "a test must not miss the internal error")]
    {
        panic!("internal error: {}{}", text.message, text.fields);
    }
}

/// The message and the other fields of an event.
#[derive(Default)]
struct Text {
    message: String,
    /// The fields in the form ` name=value`.
    fields: String,
}

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        // Writing to a string doesn't fail.
        let _ok = if field.name() == "message" {
            write!(self.message, "{value:?}")
        } else {
            write!(self.fields, " {}={value:?}", field.name())
        };
    }
}

/// A subscriber that stores the text of an event.
struct TextOfEvent(Arc<Mutex<Text>>);

impl Subscriber for TextOfEvent {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}

    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

    fn event(&self, event: &Event<'_>) {
        event.record(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
    }

    fn enter(&self, _span: &span::Id) {}

    fn exit(&self, _span: &span::Id) {}
}

#[cfg(test)]
mod tests {
    use std::panic;

    use super::*;

    /// A subscriber that stores the level and the target of an event.
    struct Origin(Arc<Mutex<Option<(tracing::Level, String)>>>);

    impl Subscriber for Origin {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }

        fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}

        fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

        fn event(&self, event: &Event<'_>) {
            let metadata = event.metadata();
            *self.0.lock().unwrap() = Some((*metadata.level(), metadata.target().to_owned()));
        }

        fn enter(&self, _span: &span::Id) {}

        fn exit(&self, _span: &span::Id) {}
    }

    /// Without a subscriber, `bug!` panics with its message and its fields.
    #[test]
    fn panics_without_a_subscriber() {
        let payload = panic::catch_unwind(|| bug!(id = 3, "no slot for {}", "v3")).unwrap_err();
        let message = payload.downcast_ref::<String>().unwrap();
        assert_eq!(message, "internal error: no slot for v3 id=3");
    }

    /// With a subscriber, `bug!` creates the event by which riSim recognizes an internal error.
    #[test]
    fn creates_an_event_with_the_target_of_internal_errors() {
        let origin = Arc::new(Mutex::new(None));
        tracing::subscriber::with_default(Origin(Arc::clone(&origin)), || bug!("broken"));
        let origin = origin.lock().unwrap().take();
        assert_eq!(
            origin,
            Some((tracing::Level::ERROR, "internal_error".to_owned()))
        );
    }
}
