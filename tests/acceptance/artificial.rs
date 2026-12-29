// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The projects in `tests/acceptance/artificial/vhdl` and `tests/acceptance/artificial/verilog`.
//!
//! The tests are ported from VUnit's `test_artificial.py`, and the `run.py` scripts of the projects
//! are translated into project specs.

use risim_vunit_frontend::TestOutcome;
use risim_vunit_frontend::digest::ReportKind;
use risim_vunit_frontend::digest::ReportSeverity;
use risim_vunit_frontend::spec::AssertLevel;
use risim_vunit_frontend::spec::ConfigurationSpec;
use risim_vunit_frontend::spec::Define;
use risim_vunit_frontend::spec::IeeeAsserts;
use risim_vunit_frontend::spec::ProjectSpec;
use risim_vunit_frontend::spec::SimOptions;
use risim_vunit_frontend::spec::TestConfigSpec;

use crate::harness;
use crate::harness::RisimDeviations;
use crate::harness::config;
use crate::harness::generics;
use crate::harness::target;

/// Compiles and runs all testcases, and compares the outcomes with those in `test_artificial.py`.
pub async fn artificial() {
    let runtime = harness::runtime().await;
    let root = harness::Root::new();
    let mut spec = ProjectSpec::new();
    artificial_spec(&mut spec);
    let outcome = harness::simulate_all(&runtime, &root.path, &spec).await;
    outcome.assert_outcomes(
        &harness::outcomes(ARTIFICIAL_EXPECTED),
        RisimDeviations::None,
    );

    // The digest of a failed testcase has a log entry if VUnit stopped the test, but not if an
    // assertion stopped it.
    let digest = |name: &str| {
        outcome
            .digests
            .get(name)
            .expect("a failed testcase has a digest")
    };
    let failing_check = digest("lib.tb_with_checks.Test failing check");
    assert_eq!(
        failing_check
            .log_entry
            .as_ref()
            .map(|entry| entry.level.as_str()),
        Some("ERROR"),
        "{failing_check:?}"
    );
    let assertion = digest("lib.tb_with_vhdl_runner.fail");
    let stop = assertion.stop.as_ref().expect("the assertion stops");
    assert_eq!(
        (stop.kind, stop.severity),
        (ReportKind::Assertion, ReportSeverity::Error),
        "{assertion:?}"
    );
    assert_eq!(assertion.log_entry, None);
    let timeout = digest("lib.tb_with_vhdl_runner.Test that timeouts");
    assert!(
        timeout
            .log_entry
            .as_ref()
            .is_some_and(|entry| entry.message.starts_with("Test runner timeout after")),
        "{timeout:?}"
    );
    assert!(!outcome.digests.contains_key("lib.tb_pass.all"));
}

/// Compiles and runs all testcases of the SystemVerilog project.
///
/// The expected outcomes are those of `test_artificial_verilog` in `test_artificial.py`.
pub async fn artificial_verilog() {
    let runtime = harness::runtime().await;
    let root = harness::Root::new();
    let mut spec = ProjectSpec::new();
    artificial_verilog_spec(&mut spec);
    let outcome = harness::simulate_all(&runtime, &root.path, &spec).await;
    outcome.assert_outcomes(
        &harness::outcomes(ARTIFICIAL_VERILOG_EXPECTED),
        RisimDeviations::None,
    );

    // The digests contain the stop by an `$error` at the stop level, and the failure by `$fatal`.
    let digest = |name: &str| {
        outcome
            .digests
            .get(name)
            .expect("a failed testcase has a digest")
    };
    let error = digest("lib.tb_with_runner.fail");
    let stop = error.stop.as_ref().expect("the error stops");
    assert_eq!(
        (stop.kind, stop.severity),
        (ReportKind::Report, ReportSeverity::Error),
        "{error:?}"
    );
    let fatal = digest("lib.tb_fail_on_fatal_and_early_finish.fatal1");
    let fatal_stop = fatal.stop.as_ref().expect("the fatal stops");
    assert!(fatal_stop.message.contains("fatal1"), "{fatal:?}");
    assert!(!outcome.digests.contains_key("lib.tb_with_runner.pass"));
}

/// Adds the project of `artificial/verilog/run.py` to `spec`.
///
/// It leaves out `post_check` and `scan_tests_from_file`, which aren't supported.
fn artificial_verilog_spec(spec: &mut ProjectSpec) {
    let dir = harness::fixtures_dir().join("artificial/verilog");
    let parameter_config = dir.join("tb_with_parameter_config.sv");
    let lib: Vec<String> = harness::files_with_extension(&dir, "sv")
        .into_iter()
        .filter(|path| *path != parameter_config)
        .map(String::from)
        .collect();
    spec.options.defines = [("DEFINE_FROM_RUN_PY".to_owned(), Define::text(""))].into();
    spec.add_library("lib", lib)
        .add_library("lib2", [parameter_config.to_string()]);

    let configs = &mut spec.test_configs;
    // configure_tb_with_parameter_config: `run.py` sets the first two parameters through the
    // library (`lib2` and `get_libraries("lib2")`), and the third one on the testbench.
    configs.push(TestConfigSpec {
        generics: generics(&[
            ("lib_parameter", "set-for-lib"),
            ("libs_parameter", "set-for-libs"),
            ("set_parameter", "set-for-module"),
        ]),
        ..target("lib2.tb_with_parameter_config")
    });
    configs.push(TestConfigSpec {
        configurations: vec![ConfigurationSpec {
            generics: generics(&[("config_parameter", "set-from-config")]),
            ..config("cfg")
        }],
        ..target("lib2.tb_with_parameter_config.Test 1")
    });
    configs.push(TestConfigSpec {
        generics: generics(&[("set_parameter", "set-for-test")]),
        ..target("lib2.tb_with_parameter_config.Test 2")
    });
    configs.push(TestConfigSpec {
        configurations: vec![ConfigurationSpec {
            generics: generics(&[
                ("set_parameter", "set-for-test"),
                ("config_parameter", "set-from-config"),
            ]),
            ..config("cfg")
        }],
        ..target("lib2.tb_with_parameter_config.Test 3")
    });
    configs.push(TestConfigSpec {
        configurations: vec![ConfigurationSpec {
            generics: generics(&[
                ("set_parameter", "set-from-config"),
                ("config_parameter", "set-from-config"),
            ]),
            ..config("cfg")
        }],
        ..target("lib2.tb_with_parameter_config.Test 4")
    });
    // configure_tb_same_sim_all_pass
    configs.push(TestConfigSpec {
        configurations: vec![config("cfg")],
        ..target("lib.tb_same_sim_all_pass")
    });
    configs.push(TestConfigSpec {
        configurations: vec![ConfigurationSpec {
            attributes: generics(&[("run_all_in_same_sim", "true")]),
            ..config("cfg")
        }],
        ..target("lib.tb_same_sim_from_python_all_pass")
    });
    // `run.py` sets two attributes. `run_all_in_same_sim` is ignored, and `fail_on_warning` becomes
    // the stop level.
    configs.push(TestConfigSpec {
        sim_options: SimOptions {
            vhdl_assert_stop_level: Some(AssertLevel::Warning),
            ..SimOptions::default()
        },
        ..target("lib.tb_fail_on_warning_from_python")
    });
}

/// The outcomes that `test_artificial_verilog` expects, adapted to our intentional deviations.
const ARTIFICIAL_VERILOG_EXPECTED: &[(&str, TestOutcome)] = {
    use TestOutcome::Failed;
    use TestOutcome::Passed;
    &[
        // `scan_tests_from_file` isn't supported, so the tests in `other_file_tests.sv` aren't
        // found.
        // The testbench then runs as one test without enabled tests, and `vunit_pkg` fails because
        // the test case "" is missing.
        // Upstream, `.pass` passes and `.fail` fails.
        ("lib.tb_other_file_tests.all", Failed),
        ("lib.tb_magic_paths.Test magic paths are correct", Passed),
        ("lib.tb_with_define.test 1", Passed),
        ("lib.tb_fail_on_warning.fail", Failed),
        ("lib.tb_fail_on_warning_from_python.fail", Failed),
        ("lib.tb_fail_on_fatal_and_early_finish.fatal0", Failed),
        ("lib.tb_fail_on_fatal_and_early_finish.fatal1", Failed),
        ("lib.tb_fail_on_fatal_and_early_finish.finish0", Failed),
        ("lib.tb_fail_on_fatal_and_early_finish.finish1", Failed),
        ("lib2.tb_with_parameter_config.Test 0", Passed),
        ("lib2.tb_with_parameter_config.cfg.Test 1", Passed),
        ("lib2.tb_with_parameter_config.Test 2", Passed),
        ("lib2.tb_with_parameter_config.cfg.Test 3", Passed),
        ("lib2.tb_with_parameter_config.cfg.Test 4", Passed),
        ("lib.tb_same_sim_all_pass.cfg.Test 1", Passed),
        // Tests 2 and 3 rely on Test 1 running before them in the same simulation.
        ("lib.tb_same_sim_all_pass.cfg.Test 2", Failed),
        ("lib.tb_same_sim_all_pass.cfg.Test 3", Failed),
        ("lib.tb_same_sim_some_fail.Test 1", Passed),
        ("lib.tb_same_sim_some_fail.Test 2", Failed),
        // This test runs in its own simulation, so the failure of Test 2 doesn't skip it.
        ("lib.tb_same_sim_some_fail.Test 3", Passed),
        ("lib.tb_same_sim_from_python_all_pass.cfg.Test 1", Passed),
        // Tests 2 and 3 rely on Test 1 running before them in the same simulation.
        ("lib.tb_same_sim_from_python_all_pass.cfg.Test 2", Failed),
        ("lib.tb_same_sim_from_python_all_pass.cfg.Test 3", Failed),
        ("lib.tb_same_sim_from_python_some_fail.Test 1", Passed),
        ("lib.tb_same_sim_from_python_some_fail.Test 2", Failed),
        // This test runs in its own simulation, so the failure of Test 2 doesn't skip it.
        ("lib.tb_same_sim_from_python_some_fail.Test 3", Passed),
        ("lib.tb_with_runner.pass", Passed),
        ("lib.tb_with_runner.fail", Failed),
    ]
};

/// Adds the project of `artificial/vhdl/run.py` to `spec`.
///
/// It leaves out hooks, the test history, `scan_tests_from_file`, and `add_package`, which aren't
/// supported.
fn artificial_spec(spec: &mut ProjectSpec) {
    let root = harness::fixtures_dir().join("artificial/vhdl");
    // `tb_vunit_pkg` needs `add_package`, which isn't supported.
    let lib = harness::vhd_files(&root, |name| {
        name == "tb_set_generic.vhd" || name == "tb_vunit_pkg.vhd"
    });
    spec.add_library("lib", lib)
        .add_library("lib2", [root.join("tb_set_generic.vhd").to_string()]);

    let configs = &mut spec.test_configs;
    // configure_tb_with_generic_config
    configs.push(TestConfigSpec {
        generics: generics(&[("set_generic", "set-for-entity")]),
        ..target("lib.tb_with_generic_config")
    });
    configs.push(TestConfigSpec {
        configurations: vec![ConfigurationSpec {
            generics: generics(&[("config_generic", "set-from-config")]),
            ..config("cfg")
        }],
        ..target("lib.tb_with_generic_config.Test 1")
    });
    configs.push(TestConfigSpec {
        generics: generics(&[("set_generic", "set-for-test")]),
        ..target("lib.tb_with_generic_config.Test 2")
    });
    configs.push(TestConfigSpec {
        configurations: vec![ConfigurationSpec {
            generics: generics(&[
                ("set_generic", "set-for-test"),
                ("config_generic", "set-from-config"),
            ]),
            ..config("cfg")
        }],
        ..target("lib.tb_with_generic_config.Test 3")
    });
    configs.push(TestConfigSpec {
        configurations: vec![ConfigurationSpec {
            generics: generics(&[
                ("set_generic", "set-from-config"),
                ("config_generic", "set-from-config"),
            ]),
            ..config("cfg")
        }],
        ..target("lib.tb_with_generic_config.Test 4")
    });
    // configure_tb_same_sim_all_pass
    configs.push(TestConfigSpec {
        configurations: vec![config("cfg")],
        ..target("lib.tb_same_sim_all_pass")
    });
    configs.push(TestConfigSpec {
        configurations: vec![ConfigurationSpec {
            attributes: generics(&[("run_all_in_same_sim", "true")]),
            ..config("cfg")
        }],
        ..target("lib.tb_same_sim_from_python_all_pass")
    });
    // configure_tb_set_generic: `is_ghdl` makes the testbench skip the real and time generics,
    // which this port doesn't set.
    let long_value = "0123456789abcdef".repeat(512);
    configs.push(TestConfigSpec {
        generics: generics(&[
            ("is_ghdl", "True"),
            ("true_boolean", "True"),
            ("false_boolean", "False"),
            ("negative_integer", "-10000"),
            ("positive_integer", "99999"),
            ("str_val", "4ns"),
            ("str_space_val", "1 2 3"),
            ("str_quote_val", "a\"b"),
            ("str_long_num", "512"),
            ("str_long_val", &long_value),
        ]),
        ..target("lib2.tb_set_generic")
    });
    // configure_tb_assert_stop_level
    let levels = [
        ("warning", AssertLevel::Warning),
        ("error", AssertLevel::Error),
        ("failure", AssertLevel::Failure),
    ];
    for (stop_level, level) in levels {
        for (report_level, _) in levels {
            configs.push(TestConfigSpec {
                sim_options: SimOptions {
                    vhdl_assert_stop_level: Some(level),
                    ..SimOptions::default()
                },
                ..target(&format!(
                    "lib.tb_assert_stop_level.Report {report_level} when VHDL assert stop level \
                     = {stop_level}"
                ))
            });
        }
    }
    // configure_tb_with_vhdl_configuration
    configs.push(TestConfigSpec {
        vhdl_configuration_name: Some("cfg1".to_owned()),
        ..target("lib.tb_with_vhdl_configuration")
    });
    configs.push(TestConfigSpec {
        vhdl_configuration_name: Some("cfg2".to_owned()),
        configurations: vec![config("cfg2")],
        ..target("lib.tb_with_vhdl_configuration.test 2")
    });
    configs.push(TestConfigSpec {
        configurations: vec![ConfigurationSpec {
            vhdl_configuration_name: Some("cfg3".to_owned()),
            ..config("cfg3")
        }],
        ..target("lib.tb_with_vhdl_configuration.test 3")
    });
    // configure_tb_no_fail_on_warning
    configs.push(TestConfigSpec {
        configurations: vec![
            ConfigurationSpec {
                attributes: generics(&[("fail_on_warning", "False")]),
                ..config("cfg1")
            },
            config("cfg2"),
        ],
        ..target("lib.tb_no_fail_on_warning")
    });
    // configure_tb_test_prio, without the `pre_config` hooks, which aren't supported
    configs.push(TestConfigSpec {
        configurations: (1..=4)
            .map(|index| config(&format!("test_{index}")))
            .collect(),
        ..target("lib.tb_test_prio_1")
    });
    configs.push(TestConfigSpec {
        configurations: (1..=2)
            .map(|index| config(&format!("test_{index}")))
            .collect(),
        ..target("lib.tb_test_prio_2")
    });
    configs.push(TestConfigSpec {
        generics: generics(&[("g_val", "False")]),
        ..target("lib.tb_no_generic_override")
    });
    configs.push(TestConfigSpec {
        sim_options: SimOptions {
            ieee_asserts: Some(IeeeAsserts::WarningsOff),
            ..SimOptions::default()
        },
        ..target("lib.tb_ieee_warning.pass")
    });
    // `run.py` sets the attribute `fail_on_warning` on the testbench.
    configs.push(TestConfigSpec {
        sim_options: SimOptions {
            vhdl_assert_stop_level: Some(AssertLevel::Warning),
            ..SimOptions::default()
        },
        ..target("lib.tb_fail_on_warning_from_python")
    });
}

/// The outcomes in `EXPECTED_REPORT` of `test_artificial.py`, adapted to our intentional
/// deviations.
const ARTIFICIAL_EXPECTED: &[(&str, TestOutcome)] = {
    use TestOutcome::Failed;
    use TestOutcome::Passed;
    &[
        // `scan_tests_from_file` isn't supported, so the tests in `other_file_tests.vhd` aren't
        // found.
        // The testbench then runs as one test without enabled tests, which passes.
        ("lib.tb_other_file_tests.all", Passed),
        ("lib.tb_pass.all", Passed),
        ("lib.tb_fail.all", Failed),
        ("lib.tb_infinite_events.all", Passed),
        ("lib.tb_fail_on_warning.all", Failed),
        ("lib.tb_fail_on_warning_from_python.all", Failed),
        ("lib.tb_no_fail_on_warning.cfg1", Passed),
        ("lib.tb_no_fail_on_warning.cfg2", Passed),
        ("lib.tb_with_vhdl_runner.pass", Passed),
        ("lib.tb_with_vhdl_runner.Test with spaces", Passed),
        ("lib.tb_with_vhdl_runner.fail", Failed),
        ("lib.tb_with_vhdl_runner.Test that timeouts", Failed),
        // There is no run script, so `run_script_path(runner_cfg)` is empty.
        ("lib.tb_magic_paths.all", Failed),
        ("lib.tb_no_fail_after_cleanup.all", Passed),
        ("lib.tb_elab_fail.all", Failed),
        ("lib.tb_same_sim_all_pass.cfg.Test 1", Passed),
        // Tests 2 and 3 rely on Test 1 running before them in the same simulation.
        ("lib.tb_same_sim_all_pass.cfg.Test 2", Failed),
        ("lib.tb_same_sim_all_pass.cfg.Test 3", Failed),
        ("lib.tb_same_sim_some_fail.Test 1", Passed),
        ("lib.tb_same_sim_some_fail.Test 2", Failed),
        // This test runs in its own simulation, so the failure of Test 2 doesn't skip it.
        ("lib.tb_same_sim_some_fail.Test 3", Passed),
        ("lib.tb_same_sim_from_python_all_pass.cfg.Test 1", Passed),
        // Tests 2 and 3 rely on Test 1 running before them in the same simulation.
        ("lib.tb_same_sim_from_python_all_pass.cfg.Test 2", Failed),
        ("lib.tb_same_sim_from_python_all_pass.cfg.Test 3", Failed),
        ("lib.tb_same_sim_from_python_some_fail.Test 1", Passed),
        ("lib.tb_same_sim_from_python_some_fail.Test 2", Failed),
        ("lib.tb_same_sim_from_python_some_fail.Test 3", Passed),
        ("lib.tb_with_checks.Test passing check", Passed),
        ("lib.tb_with_checks.Test failing check", Failed),
        ("lib.tb_with_checks.Test non-stopping failing check", Failed),
        ("lib2.tb_set_generic.all", Passed),
        ("lib.tb_with_generic_config.Test 0", Passed),
        ("lib.tb_with_generic_config.cfg.Test 1", Passed),
        ("lib.tb_with_generic_config.Test 2", Passed),
        ("lib.tb_with_generic_config.cfg.Test 3", Passed),
        ("lib.tb_with_generic_config.cfg.Test 4", Passed),
        ("lib.tb_no_generic_override.all", Passed),
        ("lib.tb_ieee_warning.pass", Passed),
        ("lib.tb_ieee_warning.fail", Failed),
        (
            "lib.tb_assert_stop_level.Report warning when VHDL assert stop level = warning",
            Failed,
        ),
        (
            "lib.tb_assert_stop_level.Report error when VHDL assert stop level = warning",
            Failed,
        ),
        (
            "lib.tb_assert_stop_level.Report failure when VHDL assert stop level = warning",
            Failed,
        ),
        (
            "lib.tb_assert_stop_level.Report warning when VHDL assert stop level = error",
            Passed,
        ),
        (
            "lib.tb_assert_stop_level.Report error when VHDL assert stop level = error",
            Failed,
        ),
        (
            "lib.tb_assert_stop_level.Report failure when VHDL assert stop level = error",
            Failed,
        ),
        (
            "lib.tb_assert_stop_level.Report warning when VHDL assert stop level = failure",
            Passed,
        ),
        (
            "lib.tb_assert_stop_level.Report error when VHDL assert stop level = failure",
            Passed,
        ),
        (
            "lib.tb_assert_stop_level.Report failure when VHDL assert stop level = failure",
            Failed,
        ),
        ("lib.tb_with_vhdl_configuration.test 1", Passed),
        ("lib.tb_with_vhdl_configuration.cfg2.test 2", Passed),
        ("lib.tb_with_vhdl_configuration.cfg3.test 3", Passed),
        // Upstream, `pre_config` hooks make some of these tests fail; without hooks, all of them
        // pass.
        ("lib.tb_test_prio_1.test_1", Passed),
        ("lib.tb_test_prio_1.test_2", Passed),
        ("lib.tb_test_prio_1.test_3", Passed),
        ("lib.tb_test_prio_1.test_4", Passed),
        ("lib.tb_test_prio_2.test_1", Passed),
        ("lib.tb_test_prio_2.test_2", Passed),
        ("lib.tb_seed.test_1", Passed),
        ("lib.tb_seed.test_2", Passed),
    ]
};
