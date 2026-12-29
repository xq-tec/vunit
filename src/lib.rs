// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Rust replacement for the VUnit Python frontend, to be used with the riSim simulator.
//!
//! The testbench detection stays compatible with the original VUnit, so existing test suites are
//! usable with both frontends.
//! The VHDL libraries under `vunit/vhdl` stay upstream VUnit sources.
//!
//! # Crate organization
//!
//! - configuration: [`config`], [`spec`]
//! - collecting and parsing sources: [`sources`], [`vhdl_parser`], [`vhdl_standard`],
//!   [`verilog_parser`]
//! - builtin libraries: [`builtins`]
//! - project model with dependency analysis: [`project`], [`dependency_graph`], and the library
//!   names: [`library_name`]
//! - test discovery with configurations and testcase patterns: [`discovery`], [`configuration`], [`pattern`]
//! - diagnostics: [`diagnostics`]
//! - the digest of a failed test's output: [`digest`]
//! - `risim-out/` directory: [`store`]
//! - the simulator (the analyzer `risim` and risim-runner): [`simulator`], [`process`]
//! - incremental parallel compilation: [`compile`]
//! - simulation runs with persisted results: [`runner`]
//! - the simulation threads, their budget and leases: [`threads`]
//! - workspace management and monitoring: [`workspace`], [`watch`], [`runtime`]
//!
//! Entry points: a [`Runtime`] shared by all workspaces of a process,
//! and [`Workspace`]s that load and watch their project.
//!
//! AI NOTICE: Generated, minimally reviewed.

pub mod builtins;
pub mod compile;
pub mod config;
pub mod configuration;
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
pub use crate::diagnostics::error_chain;
pub use crate::digest::TestDigest;
pub use crate::discovery::Testcase;
pub use crate::runtime::Runtime;
pub use crate::runtime::RuntimeError;
pub use crate::runtime::RuntimeOptions;
pub use crate::store::CoverResult;
pub use crate::store::PslResults;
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
