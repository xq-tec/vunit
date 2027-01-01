// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Lets a test binary fail if there was an internal error while its trials ran.
//!
//! [`InternalErrors`] collects three kinds:
//!
//! - the events of the crate's macro `bug!`, which have the target `internal_error`
//! - the panics in the crate, which don't always fail a trial, because the crate catches those in
//!   its tasks
//! - the records that the analyzer and risim-runner write, if the trials run the real ones
//!
//! A trial that provokes an internal error must remove its text from [`MESSAGES`], or delete its
//! record.
//!
//! The check is at the end of the process and not in each trial, because not every event tells to
//! which trial it belongs, and the trials run in parallel.

use std::env;
use std::fmt;
use std::fmt::Write as _;
use std::fs;
use std::panic;
use std::path::Path;
use std::path::PathBuf;
use std::process;
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::PoisonError;

use tempfile::TempDir;
use tracing::Event;
use tracing::Subscriber;
use tracing::field::Field;
use tracing::field::Visit;
use tracing::span;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::registry::Scope;

/// The target of the events of `bug!`.
const TARGET: &str = "internal_error";

/// The environment variable that names the directory for the records of riSim's processes.
pub const DIRECTORY_VARIABLE: &str = "RISIM_INTERNAL_ERROR_DIR";

/// The start of a line that names the file of an internal error, as in the reports of riSim.
pub const RECORD_PREFIX: &str = "  recorded in ";

/// The texts of the events and the panics so far.
pub static MESSAGES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The internal errors of this process and its child processes.
pub struct InternalErrors {
    /// The directory of the records.
    records: TempDir,
}

impl InternalErrors {
    /// Starts to collect the internal errors.
    ///
    /// The function installs a `tracing` subscriber and a panic hook for the whole process, and sets
    /// [`DIRECTORY_VARIABLE`], which the child processes inherit.
    ///
    /// # Safety
    ///
    /// No other threads may exist, as for [`env::set_var`].
    pub unsafe fn collect() -> Self {
        let subscriber = tracing_subscriber::registry().with(Collector);
        tracing::subscriber::set_global_default(subscriber).expect("the only subscriber");
        collect_panics();
        let records = tempfile::Builder::new()
            .prefix("internal-errors-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .expect("create the directory of the records");
        // SAFETY: The caller guarantees that no other threads exist.
        unsafe {
            env::set_var(DIRECTORY_VARIABLE, records.path());
        }
        Self { records }
    }

    /// Returns `status`, the exit status of the trials, if there was no internal error.
    ///
    /// Otherwise, the function prints the internal errors, and returns a failure.
    /// It also copies the records to [`kept_dir`], and writes the texts of the events and the
    /// panics into a file there.
    #[expect(clippy::print_stderr, reason = "the output of the test binary")]
    pub fn finish(self, status: ExitCode) -> ExitCode {
        let messages = MESSAGES.lock().unwrap_or_else(PoisonError::into_inner);
        let mut records: Vec<_> = fs::read_dir(self.records.path())
            .expect("read the directory of the records")
            .map(|entry| entry.expect("a record").path())
            .collect();
        if messages.is_empty() && records.is_empty() {
            return status;
        }
        let kept = kept_dir();
        fs::create_dir_all(&kept).expect("create the directory for unexpected internal errors");
        eprintln!("internal errors during the trials:");
        if !messages.is_empty() {
            for message in &*messages {
                eprintln!("  {message}");
            }
            let path = kept.join(format!("vunit-{}.txt", process::id()));
            fs::write(&path, messages.join("\n")).expect("write the internal errors");
            eprintln!("{RECORD_PREFIX}{}", path.display());
        }
        records.sort();
        for record in &records {
            let path = kept.join(record.file_name().expect("the name of a record"));
            fs::copy(record, &path).expect("copy the record");
            eprintln!("  {}", summary(&path));
            eprintln!("{RECORD_PREFIX}{}", path.display());
        }
        ExitCode::FAILURE
    }
}

/// Returns the directory for the records of the internal errors that made a test binary fail.
///
/// It is `internal-errors/` in the target directory.
/// The CI of riSim fails if there is a file in it, so that it also notices an internal error that
/// doesn't occur again when a trial is repeated.
fn kept_dir() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).with_file_name("internal-errors")
}

/// Returns the component and the message of the record `path`.
///
/// If the record is incomplete, the function returns a general text instead.
/// This happens if a process was killed while it wrote the record.
fn summary(path: &Path) -> String {
    let record: Option<serde_json::Value> = fs::read(path)
        .ok()
        .and_then(|content| serde_json::from_slice(&content).ok());
    let field = |name| record.as_ref()?.get(name)?.as_str();
    match (field("component"), field("message")) {
        (Some(component), Some(message)) => format!("{component}: {message}"),
        _ => "an internal error with an incomplete record".to_owned(),
    }
}

/// Installs a panic hook that adds the panics to [`MESSAGES`] and then calls the previous hook.
///
/// Panics in the code of the trials are left out, because they already fail their trials.
fn collect_panics() {
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let in_trial = info.location().is_some_and(|location| {
            Path::new(location.file())
                .components()
                .any(|component| component.as_os_str() == "tests")
        });
        if !in_trial {
            MESSAGES
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(info.to_string());
        }
        previous(info);
    }));
}

/// The name and the fields of a span, such as ` test{name="lib.tb.all"}`.
///
/// The [`Collector`] stores it as an extension of the span.
struct SpanText(String);

/// A layer that stores the texts of the events of `bug!`, each with the spans around it.
struct Collector;

impl<S: Subscriber + for<'span> LookupSpan<'span>> Layer<S> for Collector {
    fn on_new_span(
        &self,
        attributes: &span::Attributes<'_>,
        id: &span::Id,
        context: Context<'_, S>,
    ) {
        let mut fields = String::new();
        attributes.record(&mut Text(&mut fields));
        let text = format!(
            " {}{{{}}}",
            attributes.metadata().name(),
            fields.trim_start()
        );
        let span = context.span(id).expect("the new span");
        span.extensions_mut().insert(SpanText(text));
    }

    fn on_event(&self, event: &Event<'_>, context: Context<'_, S>) {
        let metadata = event.metadata();
        if metadata.target() != TARGET {
            return;
        }
        let mut text = format!(
            "{}:{}:",
            metadata.file().unwrap_or_default(),
            metadata.line().unwrap_or_default()
        );
        event.record(&mut Text(&mut text));
        for span in context
            .event_scope(event)
            .into_iter()
            .flat_map(Scope::from_root)
        {
            if let Some(SpanText(span)) = span.extensions().get() {
                text.push_str(span);
            }
        }
        MESSAGES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(text);
    }
}

/// Appends the fields of an event to a text.
struct Text<'text>(&'text mut String);

impl Visit for Text<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        // Writing to a string doesn't fail.
        let _ok = if field.name() == "message" {
            write!(self.0, " {value:?}")
        } else {
            write!(self.0, " {}={value:?}", field.name())
        };
    }
}
