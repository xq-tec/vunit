// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Acceptance tests, which compile and simulate real projects with risim-runner through the
//! workspace API.
//!
//! Most of them are ported from VUnit's `tests/acceptance` and from the `run.py` scripts of its
//! VHDL libraries.
//!
//! The environment variables `RISIM_RUNNER` and `RISIM_ANALYZER` name the risim-runner executable
//! and the analyzer.
//! If one of them isn't set, the tests are ignored.
//! If `ACCEPTANCE_KEEP` is set, the temporary workspaces aren't deleted, which helps with
//! debugging.
//!
//! An internal error of the crate, the analyzer, or risim-runner makes the test binary fail, even if
//! all trials pass; see the module `internal_errors`.
//! The runners have a free plan and a slot directory of their own; see [`harness::isolate_slots`].

mod artificial;
mod component_binding;
mod dependencies;
mod harness;
#[path = "../common/internal_errors.rs"]
mod internal_errors;
mod mixed_views;
#[path = "../common/trial.rs"]
mod trial;
mod vhdl_libraries;

use std::env;
use std::future::Future;
use std::process::ExitCode;

use libtest_mimic::Arguments;
use libtest_mimic::Trial;

use self::internal_errors::InternalErrors;

fn main() -> ExitCode {
    // SAFETY: No other threads exist yet.
    let internal_errors = unsafe { InternalErrors::collect() };
    // SAFETY: As above.
    let _slots = unsafe { harness::isolate_slots() };
    let args = Arguments::from_args();
    let trials = [
        trials("artificial_vhdl", artificial::artificial),
        trials("artificial_verilog", artificial::artificial_verilog),
        trials("component_binding", component_binding::component_binding),
        trials("mixed_views", mixed_views::mixed_views),
        trials(
            "package_body_dependencies",
            dependencies::package_body_dependencies,
        ),
        trials("vhdl_lib_check", vhdl_libraries::check_lib),
        trials("vhdl_lib_com", vhdl_libraries::com),
        trials("vhdl_lib_data_types", vhdl_libraries::data_types),
        trials("vhdl_lib_dictionary", vhdl_libraries::dictionary),
        trials(
            "vhdl_lib_integer_64_bits_vhdl_2008",
            vhdl_libraries::integer_64_bits_vhdl_2008,
        ),
        trials(
            "vhdl_lib_integer_64_bits_vhdl_2019",
            vhdl_libraries::integer_64_bits_vhdl_2019,
        ),
        trials("vhdl_lib_logging", vhdl_libraries::logging),
        trials("vhdl_lib_path", vhdl_libraries::path),
        trials("vhdl_lib_random", vhdl_libraries::random),
        trials("vhdl_lib_run", vhdl_libraries::run),
        trials("vhdl_lib_string_ops", vhdl_libraries::string_ops),
        trials(
            "vhdl_lib_verification_components",
            vhdl_libraries::verification_components,
        ),
    ];
    let conclusion = libtest_mimic::run(&args, trials.into_iter().collect());
    internal_errors.finish(conclusion.exit_code())
}

/// Creates the trial `name`, which is ignored unless risim-runner and the analyzer are available.
fn trials<F: Future<Output = ()> + 'static>(name: &str, test: fn() -> F) -> Trial {
    let missing = [harness::RISIM_RUNNER, harness::RISIM_ANALYZER]
        .iter()
        .any(|variable| env::var_os(variable).is_none());
    trial::trial(name, test).with_ignored_flag(missing)
}
