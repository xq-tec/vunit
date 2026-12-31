// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The VUnit frontend of riSim: it finds, compiles, and runs the testcases of VUnit projects.
//!
//! This crate is a Rust port of VUnit's Python frontend, which the comments call *upstream*.
//! It runs the testcases with riSim.
//! It finds testbenches by the same rules as upstream, so existing test suites work with both
//! frontends.
//! The VHDL libraries under `vunit/vhdl` are upstream's sources; `UPSTREAM.md` lists our changes to
//! them.
//!
//! The entry point is [`Workspace`], which loads a project, watches its files, and compiles and
//! runs its testcases on request.
//! All workspaces of a process share one [`Runtime`].
//!
//! # Crate organization
//!
//! - [`config`] reads `risim-config.toml` into the description of a project, which [`spec`]
//!   defines.
//! - [`sources`] collects, reads, and scans the source files. The scanners are [`vhdl_parser`] and
//!   [`verilog_parser`], and [`vhdl_conditional`] handles the conditional analysis of VHDL.
//!   [`vhdl_standard`] has the revisions of the VHDL standard.
//! - [`builtins`] contains the built-in libraries.
//! - [`project`] has the libraries, files, and design units of a project, and the dependencies
//!   between the files. It uses [`dependency_graph`] and [`library_name`].
//! - [`discovery`] finds the testbenches and their tests. [`configuration`] describes the
//!   configurations of a test, and [`pattern`] the patterns that select testcases.
//! - [`compile`] compiles the files that have changed, in parallel if possible.
//! - [`runner`] runs the testcases and stores their results. [`threads`] limits the threads of the
//!   simulations, and [`digest`] extracts from the output of a failed testcase why it failed.
//! - [`simulator`] builds the command lines of `risim analyze` and risim-runner, and [`process`]
//!   runs them.
//! - [`store`] manages the `risim-out/` directory.
//! - [`diagnostics`] defines the diagnostics that clients receive.
//! - [`workspace`], [`watch`], and [`runtime`] keep projects open and up to date.
//! - `bug` has the macro `bug!`, which reports an internal error of this crate. [`crash`] finds out
//!   whether a child process has crashed.

mod bug;
pub mod builtins;
pub mod compile;
pub mod config;
pub mod configuration;
pub mod crash;
pub mod dependency_graph;
pub mod diagnostics;
pub mod digest;
pub mod discovery;
pub mod library_name;
pub mod pattern;
pub mod process;
pub mod project;
pub mod runner;
pub mod runtime;
pub mod simulator;
pub mod sources;
mod spans;
pub mod spec;
pub mod store;
mod sync;
#[cfg(test)]
mod test_support;
pub mod threads;
pub mod verilog_parser;
pub mod vhdl_conditional;
pub mod vhdl_parser;
pub mod vhdl_standard;
pub mod watch;
pub mod workspace;

pub use crate::diagnostics::Diagnostic;
pub use crate::diagnostics::DiagnosticNote;
pub use crate::diagnostics::DiagnosticSource;
pub use crate::diagnostics::INTERNAL_ERROR;
pub use crate::diagnostics::error_chain;
pub use crate::digest::TestDigest;
pub use crate::discovery::Testcase;
pub use crate::runtime::Runtime;
pub use crate::runtime::RuntimeError;
pub use crate::runtime::RuntimeOptions;
pub use crate::store::AssertionResults;
pub use crate::store::CoverResult;
pub use crate::store::SkippedCount;
pub use crate::store::SkippedResults;
pub use crate::store::TestCounts;
pub use crate::store::TestOutcome;
pub use crate::store::TestResult;
pub use crate::threads::Lease;
pub use crate::threads::LeaseProvider;
pub use crate::threads::ThreadBudget;
pub use crate::threads::ThreadState;
pub use crate::threads::WaitReason;
pub use crate::workspace::DiagnosticSets;
pub use crate::workspace::OpenError;
pub use crate::workspace::ProjectSource;
pub use crate::workspace::RequestTag;
pub use crate::workspace::SeedChoice;
pub use crate::workspace::SimulationRequest;
pub use crate::workspace::Snapshot;
pub use crate::workspace::Workspace;
pub use crate::workspace::WorkspaceEvent;
pub use crate::workspace::WorkspaceEventKind;
