// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! `tests/acceptance/mixed_views`: VHDL and SystemVerilog that name each other's design units
//! through their views, across libraries.
//!
//! AI NOTICE: Generated, minimally reviewed.

use risim_vunit_frontend::TestOutcome;
use risim_vunit_frontend::spec::ProjectSpec;

use crate::harness;
use crate::harness::RisimDeviations;

/// A VHDL testbench in library `tb` instantiates the module `rtl.Counter` as
/// `entity rtl.counter` and uses the SystemVerilog package `rtl.types_pkg`; the module imports
/// the VHDL package `cfg.Cfg_Pkg`.
///
/// No `sv-libraries` option names `cfg`, so the testbench passes only if VUnit derives it for
/// `rtl` and compiles the libraries in the order that the views need: `cfg`, `rtl`, `tb`.
pub async fn mixed_views() {
    let runtime = harness::runtime().await;
    let root = harness::Root::new();
    let dir = harness::fixtures_dir().join("mixed_views");
    let mut spec = ProjectSpec::new();
    spec.add_library("tb", [dir.join("tb_mixed_views.vhd").to_string()])
        .add_library(
            "rtl",
            [
                dir.join("counter.sv").to_string(),
                dir.join("types_pkg.sv").to_string(),
            ],
        )
        .add_library("cfg", [dir.join("cfg_pkg.vhd").to_string()]);
    let outcome = harness::simulate_all(&runtime, &root.path, &spec).await;
    outcome.assert_outcomes(
        &harness::outcomes(&[("tb.tb_mixed_views.all", TestOutcome::Passed)]),
        RisimDeviations::None,
    );
}
