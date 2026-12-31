// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Tests ported from `tests/unit/test_test_suites.py`, and tests of the simulation plan and the run
//! summary.
//!
//! The ported tests are adapted, because each test runs in a simulation of its own.

use serde_json::Value;
use serde_json::json;

use super::*;
use crate::discovery;
use crate::simulator::RUN_OPTIONS_FORMAT;
use crate::spec::ConfigurationSpec;
use crate::spec::IeeeAsserts;
use crate::spec::TestConfigSpec;
use crate::store::CoverResult;
use crate::store::SkippedCount;
use crate::test_support::TempRoot;
use crate::test_support::add_sv;
use crate::test_support::add_vhdl;
use crate::test_support::simulator;
use crate::threads::NoLeases;
use crate::threads::ThreadBudget;

// -------------------------------------------------------------------------------------------------
// runner_cfg and seeds
// -------------------------------------------------------------------------------------------------

#[test]
fn encode_dict_sorts_and_escapes() {
    assert_eq!(encode_dict([]), "");
    assert_eq!(
        encode_dict([("b", "x,y"), ("a:b", "c:d")]),
        "a::b : c::d,b : x,,y"
    );
}

#[test]
fn runner_cfg_of_an_explicit_test() {
    let cfg = RunnerCfg {
        test: Some("Test 1, with comma"),
        output_path: Utf8Path::new("/ws/risim-out/test_output/x"),
        seed: "0123456789abcdef",
        tb_path: Utf8Path::new("/ws/tb"),
    };
    assert_eq!(
        cfg.encode(),
        "active python runner : true,\
         enabled_test_cases : Test 1,,,, with comma,\
         output path : /ws/risim-out/test_output/x/,\
         seed : 0123456789abcdef,\
         tb path : /ws/tb/,\
         use_color : false"
    );
}

#[test]
fn runner_cfg_of_an_implicit_test_enables_nothing() {
    let cfg = RunnerCfg {
        test: None,
        output_path: Utf8Path::new(r"C:\ws\out"),
        seed: "1",
        tb_path: Utf8Path::new(r"C:\ws\tb\"),
    };
    let encoded = cfg.encode();
    assert!(encoded.contains("enabled_test_cases : ,"), "{encoded}");
    assert!(encoded.contains("output path : C::/ws/out/,"), "{encoded}");
    assert!(encoded.contains("tb path : C::/ws/tb/,"), "{encoded}");
}

#[test]
fn generated_seeds_are_16_hex_digits_and_differ() {
    let seed = generate_seed();
    assert_eq!(seed.len(), 16);
    assert!(
        seed.chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
    );
    assert_ne!(generate_seed(), seed);
}

/// The run option `seed` has the same bits as `get_seed(runner_cfg, "$random")` in VUnit's VHDL
/// code.
///
/// These are the low 32 bits of the FNV-1a hash of the seed and the salt `$random`.
#[test]
fn random_seed_is_fnv_1a_of_the_seed_and_salt() {
    assert_eq!(fnv_1a_64(""), 0xcbf2_9ce4_8422_2325);
    assert_eq!(fnv_1a_64("a"), 0xaf63_dc4c_8601_ec8c);
    for seed in ["1", "0123456789abcdef"] {
        let hash = fnv_1a_64(&format!("{seed}$random"));
        assert_eq!(u64::from(random_seed(seed)), hash & 0xffff_ffff);
    }
    assert_ne!(random_seed("1"), random_seed("2"));
    // In a simulation by risim-runner, `get_seed(runner_cfg, "$random")` returns the integer
    // -1467280116 for this seed, which has the same bits.
    assert_eq!(random_seed("0123456789abcdef"), 2_827_687_180);

    let mut fixture = Fixture::new();
    fixture.add("/ws/tb_a.vhd", &testbench("tb_a", "", &[]));
    let plan = fixture.plan(&[("*", false)]);
    assert_eq!(
        run_options(&plan.tests[0], "1")["seed"],
        json!(random_seed("1"))
    );
}

// -------------------------------------------------------------------------------------------------
// Results
// -------------------------------------------------------------------------------------------------

#[test]
fn missing_results_fail() {
    assert!(!results_show_pass("", Some("test1")));
    assert!(!results_show_pass("", None));
}

#[test]
fn started_test_passes_when_the_suite_is_done() {
    let results = "test_start:test1\ntest_suite_done\n";
    assert!(results_show_pass(results, Some("test1")));
    // CRLF line endings are accepted.
    assert!(results_show_pass(
        "test_start:test1\r\ntest_suite_done\r\n",
        Some("test1")
    ));
}

#[test]
fn started_test_fails_when_the_suite_is_not_done() {
    assert!(!results_show_pass("test_start:test1\n", Some("test1")));
}

#[test]
fn test_that_never_started_fails() {
    // Upstream reports this test as skipped.
    let results = "test_start:test1\ntest_suite_done\n";
    assert!(!results_show_pass(results, Some("test2")));
    // Names are compared exactly.
    assert!(!results_show_pass(results, Some("Test1")));
    assert!(!results_show_pass(results, Some("test")));
}

#[test]
fn implicit_test_passes_when_the_suite_is_done() {
    assert!(results_show_pass("test_suite_done\n", None));
    assert!(!results_show_pass("\n", None));
}

#[test]
fn non_zero_exit_code_fails_from_vhdl_2008_and_for_modules() {
    use TestOutcome::Failed;
    use TestOutcome::Passed;

    for (results_pass, exit_success, standard, expected) in [
        (true, true, Some(VhdlStandard::Vhdl2008), Passed),
        (true, false, Some(VhdlStandard::Vhdl2008), Failed),
        (true, false, Some(VhdlStandard::Vhdl2019), Failed),
        (true, false, Some(VhdlStandard::Vhdl2002), Passed),
        (true, false, Some(VhdlStandard::Vhdl1993), Passed),
        (false, true, Some(VhdlStandard::Vhdl2008), Failed),
        (false, true, Some(VhdlStandard::Vhdl1993), Failed),
        // A module.
        (true, true, None, Passed),
        (true, false, None, Failed),
        (false, true, None, Failed),
    ] {
        assert_eq!(
            outcome(results_pass, exit_success, standard),
            expected,
            "{results_pass} {exit_success} {standard:?}"
        );
    }
}

// -------------------------------------------------------------------------------------------------
// Planning
// -------------------------------------------------------------------------------------------------

struct Fixture {
    project: Project,
    layout: OutputLayout,
    sim_options: SimOptions,
    test_configs: Vec<TestConfigSpec>,
}

impl Fixture {
    fn new() -> Self {
        let mut project = Project::new();
        project
            .add_library("Lib", VhdlStandard::Vhdl2008, None)
            .unwrap();
        project
            .add_library("other", VhdlStandard::Vhdl2008, None)
            .unwrap();
        Self {
            project,
            layout: OutputLayout::new(Utf8Path::new("/ws")),
            sim_options: SimOptions::default(),
            test_configs: Vec::new(),
        }
    }

    fn add(&mut self, path: &str, code: &str) {
        add_vhdl(&mut self.project, "Lib", Utf8Path::new(path), code);
    }

    fn plan(&self, requests: &[(&str, bool)]) -> SimulationPlan {
        let requests: Vec<SimulationRequest> = requests
            .iter()
            .map(|&(pattern, gui)| SimulationRequest {
                pattern: pattern.to_owned(),
                gui,
                ..SimulationRequest::default()
            })
            .collect();
        self.plan_requests(&requests)
    }

    fn plan_requests(&self, requests: &[SimulationRequest]) -> SimulationPlan {
        let discovery = discovery::discover(&self.project, &self.test_configs);
        assert_eq!(discovery.project_diagnostics, []);
        assert_eq!(discovery.config_diagnostics, []);
        SimulationPlan::new(
            &SimulationInput {
                layout: &self.layout,
                project: &self.project,
                discovery: &discovery,
                sim_options: &self.sim_options,
            },
            requests,
        )
    }
}

/// Returns the code of a testbench with additional generics and the given explicit tests.
fn testbench(name: &str, generics: &str, tests: &[&str]) -> String {
    let body = if tests.is_empty() {
        String::new()
    } else {
        tests.iter().fold(String::new(), |mut body, test| {
            body.push_str("    if run(\"");
            body.push_str(test);
            body.push_str("\") then end if;\n");
            body
        })
    };
    format!(
        "entity {name} is generic (runner_cfg : string{generics}); end entity;\n\
         architecture A of {name} is\nbegin\n  main : process\n  begin\n    \
         test_runner_setup(runner, runner_cfg);\n{body}    test_runner_cleanup(runner);\n  \
         end process;\nend architecture;\n"
    )
}

/// Returns the run options in the command line of `test`, without any defaults of the runtime.
fn run_options(test: &PlannedTest, seed: &str) -> Value {
    let command = test
        .command(&simulator(), seed, &RunOptions::new())
        .unwrap();
    assert_eq!(command[..2], ["/bin/risim-runner", "run"]);
    assert_eq!(command.len(), 3, "{command:?}");
    serde_json::from_str(&command[2]).unwrap()
}

/// Returns the value of the generic `name` in the run options `options`.
fn generic<'options>(options: &'options Value, name: &str) -> Option<&'options str> {
    let prefix = format!("{name}=");
    options["generics"]
        .as_array()?
        .iter()
        .find_map(|generic| generic.as_str()?.strip_prefix(prefix.as_str()))
}

#[test]
fn plan_resolves_patterns_and_merges_gui() {
    let mut fixture = Fixture::new();
    fixture.add("/ws/tb_b.vhd", &testbench("tb_b", "", &[]));
    fixture.add("/ws/tb_a.vhd", &testbench("tb_a", "", &["t1", "t2"]));
    let plan = fixture.plan(&[("lib.tb_a.*", false), ("*.T1", true), ("nothing", false)]);
    let entries: Vec<(&str, bool)> = plan
        .tests
        .iter()
        .map(|test| (test.name.as_str(), test.gui))
        .collect();
    assert_eq!(entries, [("Lib.tb_a.t1", true), ("Lib.tb_a.t2", false)]);
    assert_eq!(plan.testcases(), ["Lib.tb_a.t1", "Lib.tb_a.t2"]);
    assert_eq!(plan.diagnostics.len(), 1);
    assert_eq!(plan.diagnostics[0].message, "no testcase matches 'nothing'");

    let implicit = fixture.plan(&[("lib.tb_b.all", false)]);
    assert_eq!(implicit.testcases(), ["Lib.tb_b.all"]);
}

#[test]
fn command_of_an_explicit_test() {
    let mut fixture = Fixture::new();
    fixture.add("/ws/tb/tb_a.vhd", &testbench("Tb_A", "", &["Test, 1"]));
    fixture.sim_options.run_options =
        Some(RunOptions::from_iter([("relaxed".to_owned(), true.into())]));
    let plan = fixture.plan(&[("*", true)]);
    let test = &plan.tests[0];
    assert_eq!(test.name, "Lib.Tb_A.Test, 1");
    assert_eq!(
        test.paths.dir,
        fixture.layout.test_output_dir("Lib.Tb_A.Test, 1")
    );
    let mut options = run_options(test, "abc");
    let runner_cfg = generic(&options, "runner_cfg").unwrap().to_owned();
    options.as_object_mut().unwrap().remove("generics");
    assert_eq!(
        options,
        json!({
            "format": RUN_OPTIONS_FORMAT,
            "work": "Lib",
            "workdir": "/ws/risim-out/libraries/lib",
            "library-paths": ["/ws/risim-out/libraries/lib", "/ws/risim-out/libraries/other"],
            "relaxed": true,
            "tops": ["vhdl:Tb_A(a)"],
            "assert-level": "error",
            "ieee-asserts": "enable",
            "paused": true,
            "name": "Lib.Tb_A.Test, 1",
            "seed": random_seed("abc"),
            "summary-path": test.paths.summary_file,
        })
    );
    assert_eq!(
        runner_cfg,
        RunnerCfg {
            test: Some("Test, 1"),
            output_path: &test.paths.dir,
            seed: "abc",
            tb_path: Utf8Path::new("/ws/tb"),
        }
        .encode()
    );
    assert!(runner_cfg.contains("enabled_test_cases : Test,,,, 1,"));
}

#[test]
fn output_path_generic_is_filled_unless_set() {
    let mut fixture = Fixture::new();
    fixture.add(
        "/ws/tb_out.vhd",
        &testbench("tb_out", "; output_path : string; tb_path : string", &[]),
    );
    let plan = fixture.plan(&[("*", false)]);
    let test = &plan.tests[0];
    let options = run_options(test, "1");
    let expected = directory_generic(&test.paths.dir);
    assert_eq!(generic(&options, "output_path"), Some(expected.as_str()));
    assert_eq!(generic(&options, "tb_path"), Some("/ws/"));
    assert_eq!(options["paused"], false);

    fixture.test_configs.push(TestConfigSpec {
        target: "lib.tb_out".to_owned(),
        generics: BTreeMap::from([("Output_Path".to_owned(), "/custom/".to_owned())]),
        ..TestConfigSpec::default()
    });
    let overridden = run_options(&fixture.plan(&[("*", false)]).tests[0], "1");
    assert_eq!(generic(&overridden, "Output_Path"), Some("/custom/"));
    assert_eq!(generic(&overridden, "output_path"), None);
}

/// A module runs as a top with the prefix `sv:`, and without a check of the standard.
///
/// Its `runner_cfg`, `output_path`, `tb_path`, and string parameters are passed as string literals,
/// and all other values as written.
#[test]
fn command_of_a_module() {
    let mut fixture = Fixture::new();
    add_sv(
        &mut fixture.project,
        "Lib",
        Utf8Path::new("/ws/tb/tb_mod.sv"),
        "module tb_Mod;\n  parameter string runner_cfg = \"\";\n  parameter string output_path = \
         \"\";\n  parameter string tb_path = \"\";\n  parameter string Name = \"\";\n  parameter \
         int width = 1;\n  parameter bits = 1;\n  `TEST_SUITE begin\n    `TEST_CASE(\"a \\\"b\\\"\") \
         begin end\n  end\nendmodule\n",
    );
    fixture.test_configs.push(TestConfigSpec {
        target: "lib.tb_mod".to_owned(),
        generics: BTreeMap::from([
            ("name".to_owned(), "x\\y\"z\n".to_owned()),
            ("WIDTH".to_owned(), "8".to_owned()),
            ("bits".to_owned(), "\"as written\"".to_owned()),
        ]),
        ..TestConfigSpec::default()
    });
    let plan = fixture.plan(&[("*", false)]);
    let test = &plan.tests[0];
    assert_eq!(test.name, "Lib.tb_Mod.a \\\"b\\\"");
    let options = run_options(test, "abc");
    assert_eq!(options["tops"], json!(["sv:tb_Mod"]));
    let runner_cfg = RunnerCfg {
        test: Some("a \\\"b\\\""),
        output_path: &test.paths.dir,
        seed: "abc",
        tb_path: Utf8Path::new("/ws/tb"),
    }
    .encode();
    assert_eq!(
        generic(&options, "runner_cfg"),
        Some(sv_string_literal(&runner_cfg).as_str())
    );
    let output_path = sv_string_literal(&directory_generic(&test.paths.dir));
    assert_eq!(generic(&options, "output_path"), Some(output_path.as_str()));
    assert_eq!(generic(&options, "tb_path"), Some(r#""/ws/tb/""#));
    assert_eq!(generic(&options, "name"), Some(r#""x\\y\"z\012""#));
    assert_eq!(generic(&options, "WIDTH"), Some("8"));
    assert_eq!(generic(&options, "bits"), Some(r#""as written""#));
    // The exit status counts for a module.
    assert_eq!(
        test.outcome("test_start:a \\\"b\\\"\ntest_suite_done\n", false),
        TestOutcome::Failed
    );
    assert_eq!(
        test.outcome("test_start:a \\\"b\\\"\ntest_suite_done\n", true),
        TestOutcome::Passed
    );
}

#[test]
fn configurations_set_options_seed_and_vhdl_configuration() {
    let mut fixture = Fixture::new();
    fixture.add(
        "/ws/tb_cfg.vhd",
        &testbench("tb_cfg", "; value : integer", &["t"]),
    );
    fixture.sim_options = SimOptions {
        run_options: Some(RunOptions::from_iter([(
            "finish-after".to_owned(),
            "1 ms".into(),
        )])),
        ieee_asserts: Some(IeeeAsserts::WarningsOff),
        seed: Some("project-seed".to_owned()),
        ..SimOptions::default()
    };
    fixture.test_configs.push(TestConfigSpec {
        target: "lib.tb_cfg".to_owned(),
        configurations: vec![
            ConfigurationSpec {
                name: "warn".to_owned(),
                generics: BTreeMap::from([("value".to_owned(), "7".to_owned())]),
                sim_options: SimOptions {
                    vhdl_assert_stop_level: Some(AssertLevel::Warning),
                    seed: Some("config-seed".to_owned()),
                    ..SimOptions::default()
                },
                ..ConfigurationSpec::default()
            },
            ConfigurationSpec {
                name: "vhdl_cfg".to_owned(),
                vhdl_configuration_name: Some("cfg1".to_owned()),
                ..ConfigurationSpec::default()
            },
        ],
        ..TestConfigSpec::default()
    });
    let plan = fixture.plan(&[("*", false)]);
    assert_eq!(
        plan.testcases(),
        ["Lib.tb_cfg.vhdl_cfg.t", "Lib.tb_cfg.warn.t"]
    );

    let vhdl_cfg = &plan.tests[0];
    assert_eq!(vhdl_cfg.seed(|| None).value, "project-seed");
    let vhdl_cfg_options = run_options(vhdl_cfg, "s");
    assert_eq!(vhdl_cfg_options["tops"], json!(["vhdl:cfg1"]));
    assert_eq!(vhdl_cfg_options["finish-after"], "1 ms");
    assert_eq!(vhdl_cfg_options["assert-level"], "error");
    assert_eq!(vhdl_cfg_options["ieee-asserts"], "warnings-off");

    let warn = &plan.tests[1];
    assert_eq!(warn.seed(|| None).value, "config-seed");
    let warn_options = run_options(warn, "s");
    assert_eq!(warn_options["tops"], json!(["vhdl:tb_cfg(a)"]));
    assert_eq!(generic(&warn_options, "value"), Some("7"));
    assert_eq!(warn_options["assert-level"], "warning");
}

/// The run options of a configuration override the defaults of the runtime, by the layer rule of
/// `overlay_run_options`.
///
/// They can't set a key of the simulation.
#[test]
fn run_options_override_the_defaults() {
    let mut fixture = Fixture::new();
    fixture.add("/ws/tb_a.vhd", &testbench("tb_a", "", &[]));
    fixture.sim_options.run_options = Some(RunOptions::from_iter([
        ("jit".to_owned(), "eager".into()),
        ("opt.wake-guards".to_owned(), "on".into()),
    ]));
    let run_defaults = RunOptions::from_iter([
        ("jit".to_owned(), "off".into()),
        ("opt-level".to_owned(), "off".into()),
        ("opt.wake-guards".to_owned(), "off".into()),
    ]);
    let plan = fixture.plan(&[("*", false)]);
    let command = plan.tests[0]
        .command(&simulator(), "1", &run_defaults)
        .unwrap();
    let options: Value = serde_json::from_str(&command[2]).unwrap();
    assert_eq!(options["jit"], "eager");
    assert_eq!(options["opt-level"], "off");
    assert_eq!(options["opt.wake-guards"], "on");

    fixture.sim_options.run_options =
        Some(RunOptions::from_iter([("paused".to_owned(), true.into())]));
    let paused = fixture.plan(&[("*", false)]);
    assert_eq!(
        paused.tests[0].command(&simulator(), "1", &run_defaults),
        Err(CommandError::SimulationKey { key: "paused" })
    );
}

/// The run options of a request override those of the configuration, by the same layer rule.
///
/// A testcase that matches several requests with different options runs with those of the first
/// one.
#[test]
fn request_options_override_the_configuration() {
    let mut fixture = Fixture::new();
    fixture.add("/ws/tb_a.vhd", &testbench("tb_a", "", &["t1", "t2"]));
    fixture.sim_options.run_options = Some(RunOptions::from_iter([
        ("relaxed".to_owned(), true.into()),
        ("opt.wake-guards".to_owned(), "off".into()),
    ]));
    let request = |pattern: &str, options: &[(&str, &str)]| SimulationRequest {
        pattern: pattern.to_owned(),
        gui: false,
        options: options
            .iter()
            .map(|&(key, value)| (key.to_owned(), value.into()))
            .collect(),
        seed: None,
    };
    let plan = fixture.plan_requests(&[
        request("lib.tb_a.t1", &[("opt-level", "off")]),
        request("*", &[("opt.mir", "off")]),
    ]);
    let [t1, t2] = [&plan.tests[0], &plan.tests[1]].map(|test| run_options(test, "1"));
    assert_eq!(t1["relaxed"], true);
    assert_eq!(t1["opt-level"], "off");
    // The preset of the request drops the configuration's rows.
    assert_eq!(t1.get("opt.wake-guards"), None);
    assert_eq!(t1.get("opt.mir"), None);
    assert_eq!(t2.get("opt-level"), None);
    assert_eq!(t2["opt.wake-guards"], "off");
    assert_eq!(t2["opt.mir"], "off");
    assert_eq!(
        plan.diagnostics,
        [Diagnostic::warning(
            "requests with different run options or seeds match 'Lib.tb_a.t1'; it runs once, with \
             those of 'lib.tb_a.t1'"
        )]
    );
}

/// A request can choose the seed of its runs.
///
/// A given value takes precedence over the configuration's seed.
/// `last` takes the stored seed, or falls back to the configuration's.
/// If requests with different seeds match the same testcase, there is a warning.
#[test]
fn request_seeds_choose_the_seed() {
    let mut fixture = Fixture::new();
    fixture.add("/ws/tb_a.vhd", &testbench("tb_a", "", &["t1", "t2"]));
    fixture.sim_options.seed = Some("config-seed".to_owned());
    let request = |pattern: &str, seed: Option<SeedChoice>| SimulationRequest {
        pattern: pattern.to_owned(),
        seed,
        ..SimulationRequest::default()
    };
    let given = || Some(SeedChoice::Value("0123456789abcdef".to_owned()));
    let drawn = |seed: &str, missing_last: bool| DrawnSeed {
        value: seed.to_owned(),
        missing_last,
    };
    let stored = || Some("fedcba9876543210".to_owned());
    // Returns the first test of a plan for a single request with the seed choice `seed`.
    let first = |of: &Fixture, seed| {
        let mut plan = of.plan_requests(&[request("*", seed)]);
        assert_eq!(plan.diagnostics, []);
        plan.tests.remove(0)
    };

    assert_eq!(
        first(&fixture, given()).seed(stored),
        drawn("0123456789abcdef", false)
    );
    let last = first(&fixture, Some(SeedChoice::Last));
    assert_eq!(last.seed(stored), drawn("fedcba9876543210", false));
    assert_eq!(last.seed(|| None), drawn("config-seed", true));
    assert_eq!(
        first(&fixture, None).seed(stored),
        drawn("config-seed", false)
    );

    // Without a configured seed, `last` falls back to a new one.
    fixture.sim_options.seed = None;
    let fallback = first(&fixture, Some(SeedChoice::Last)).seed(|| None);
    assert!(fallback.missing_last);
    assert_eq!(fallback.value.len(), 16);

    let conflicting = fixture.plan_requests(&[
        request("lib.tb_a.t1", given()),
        request("*", Some(SeedChoice::Last)),
    ]);
    assert_eq!(conflicting.tests[0].seed(stored).value, "0123456789abcdef");
    assert_eq!(conflicting.tests[1].seed(stored).value, "fedcba9876543210");
    assert_eq!(
        conflicting.diagnostics,
        [Diagnostic::warning(
            "requests with different run options or seeds match 'Lib.tb_a.t1'; it runs once, with \
             those of 'lib.tb_a.t1'"
        )]
    );
}

#[test]
fn unsupported_standard_fails_the_command() {
    let mut fixture = Fixture::new();
    fixture.project = Project::new();
    fixture
        .project
        .add_library("Lib", VhdlStandard::Vhdl1993, None)
        .unwrap();
    fixture.add("/ws/tb_93.vhd", &testbench("tb_93", "", &[]));
    let plan = fixture.plan(&[("*", false)]);
    assert_eq!(
        plan.tests[0].command(&simulator(), "1", &RunOptions::new()),
        Err(CommandError::UnsupportedStandard {
            standard: VhdlStandard::Vhdl1993
        })
    );
}

#[test]
fn gui_requests_start_risim_paused() {
    let mut fixture = Fixture::new();
    fixture.add("/ws/tb_a.vhd", &testbench("tb_a", "", &["t1", "t2"]));
    let plan = fixture.plan(&[("lib.tb_a.t1", true), ("lib.tb_a.t2", false)]);
    assert_eq!(plan.diagnostics, []);
    let paused: Vec<Value> = plan
        .tests
        .iter()
        .map(|test| run_options(test, "1")["paused"].clone())
        .collect();
    assert_eq!(paused, [true, false]);
}

/// The command that repeats a run of a GUI request doesn't start paused, but has the same preset.
#[test]
fn batch_commands_do_not_start_paused() {
    let mut fixture = Fixture::new();
    fixture.add("/ws/tb_a.vhd", &testbench("tb_a", "", &["t1", "t2"]));
    let plan = fixture.plan(&[("lib.tb_a.t1", true), ("lib.tb_a.t2", false)]);
    let batch_options = |test: &PlannedTest, run_defaults: &RunOptions| -> Value {
        let command = test.batch_command(&simulator(), "1", run_defaults).unwrap();
        serde_json::from_str(&command[2]).unwrap()
    };
    for (test, preset) in plan.tests.iter().zip([json!("on"), Value::Null]) {
        let options = batch_options(test, &RunOptions::new());
        assert_eq!(options["paused"], false);
        assert_eq!(options["opt-level"], preset);
        let run_defaults = RunOptions::from_iter([("opt-level".to_owned(), "full".into())]);
        assert_eq!(batch_options(test, &run_defaults)["opt-level"], "full");
    }
}

// -------------------------------------------------------------------------------------------------
// Execution
// -------------------------------------------------------------------------------------------------

#[tokio::test]
async fn cancelled_simulation_starts_nothing_despite_free_permits() {
    let mut fixture = Fixture::new();
    fixture.add("/ws/tb_c.vhd", &testbench("tb_c", "", &["t1", "t2", "t3"]));
    let plan = fixture.plan(&[("*", false)]);
    let (events, mut receiver) = mpsc::unbounded_channel();
    let context = SimulationContext {
        workspace_root: "/ws".into(),
        simulator: simulator(),
        run_defaults: Arc::default(),
        limit: SimulationLimit::from(ThreadBudget::new(NonZeroU32::new(8).unwrap())),
        max_threads_per_test: NonZeroU32::MIN,
        leases: Arc::new(NoLeases),
        results: Arc::new(ResultStore::load(&fixture.layout)),
        testcase_locks: Arc::default(),
        events: events.into(),
        cancel: CancellationToken::new(),
    };
    context.cancel.cancel();
    // No simulation is started, so `/ws` is never accessed.
    let report = simulate(plan, &context).await;
    assert_eq!(report.counts().cancelled, 3);
    drop(context);
    let mut started = 0;
    while let Some(event) = receiver.recv().await {
        started += usize::from(matches!(event, SimulationEvent::TestStarted { .. }));
    }
    assert_eq!(started, 0);
}

/// The example of a run summary in § 5 of the README of risim-runner.
///
/// The tests of risim-runner check that it writes this example.
const SUMMARY_EXAMPLE: &str = r#"{
  "version": 3,
  "status": 1,
  "end": {"kind": "error"},
  "time": {"fs": 1000000, "delta": 2},
  "stop": {
    "kind": "report",
    "severity": "failure",
    "message": "Stop simulation on log level error",
    "file": "/abs/core_pkg.vhd", "line": 85, "column": 7,
    "design_unit": "vunit_lib.core_pkg",
    "instance_path": ":tb_fail:test_runner:",
    "time": {"fs": 1000000, "delta": 2},
    "preceding_text": "1000000 fs - check - ERROR - Equality check failed - Got 1. Expected 2."
  },
  "counts": {"note": 0, "warning": 0, "error": 1, "failure": 1, "execution_error": 0},
  "assertions": {
    "assertions": 5, "failures": 1, "assumption_failures": 0, "restriction_failures": 0,
    "covers": [{"path": ":tb_fail:c_burst", "hits": 4}, {"path": "tb_fail.dut.c1", "hits": 0}],
    "unexercised": ["tb_fail.dut.a1"]
  },
  "skipped": {
    "constructs": [{"kind": "checker", "count": 2}, {"kind": "covergroup", "count": 1}],
    "text": "2 checkers, 1 covergroup; they checked nothing"
  }
}"#;

#[test]
fn the_summary_example_is_read() {
    let temp = TempRoot::new();
    let path = temp.write("run_summary.json", SUMMARY_EXAMPLE);
    let read = summary::read(&path).expect("the summary");
    assert_eq!(read.version, 3);
    assert_eq!(read.status, 1);
    assert_eq!(read.end, summary::SummaryEnd::Error);
    assert_eq!(
        read.time,
        Some(summary::SummaryTime {
            fs: 1_000_000,
            delta: Some(2)
        })
    );
    let stop = read.stop.expect("the stop");
    assert_eq!(stop.kind, summary::StopKind::Report);
    assert_eq!(stop.severity.as_deref(), Some("failure"));
    assert_eq!(stop.instance_path.as_deref(), Some(":tb_fail:test_runner:"));
    assert_eq!(stop.line, Some(85));
    assert_eq!(read.counts.error, 1);
    assert_eq!(read.counts.failure, 1);
    assert_eq!(
        read.assertions,
        Some(AssertionResults {
            assertions: 5,
            failures: 1,
            assumption_failures: 0,
            restriction_failures: 0,
            covers: vec![
                CoverResult {
                    path: ":tb_fail:c_burst".to_owned(),
                    hits: 4,
                },
                CoverResult {
                    path: "tb_fail.dut.c1".to_owned(),
                    hits: 0,
                },
            ],
            unexercised: vec!["tb_fail.dut.a1".to_owned()],
        })
    );
    assert_eq!(
        read.skipped,
        Some(SkippedResults {
            constructs: vec![
                SkippedCount {
                    kind: "checker".to_owned(),
                    count: 2,
                },
                SkippedCount {
                    kind: "covergroup".to_owned(),
                    count: 1,
                },
            ],
            text: "2 checkers, 1 covergroup; they checked nothing".to_owned(),
        })
    );
}

/// A summary exists even if its version is unknown, but not if the file is damaged.
#[test]
fn summaries_of_other_versions_exist() {
    let temp = TempRoot::new();
    let path = temp.write("newer.json", r#"{"version": 1000, "end": 1}"#);
    assert!(summary::exists(&path));
    assert_eq!(summary::read(&path), None);

    let damaged = temp.write("damaged.json", r#"{"version": 3, "#);
    assert!(!summary::exists(&damaged));
    let unfinished = temp.write("full_disk.json.tmp", "").with_extension("");
    assert!(!summary::exists(&unfinished));
}

/// A summary explains exit code 101, but the exit code of a fatal error on Windows only if it has
/// the same status.
///
/// If the status is unknown, every code is explained.
#[test]
fn summaries_explain_exit_codes() {
    const ACCESS_VIOLATION: i32 = 0xC000_0005_u32.cast_signed();
    let temp = TempRoot::new();
    let missing = temp.root.join("missing.json");
    let damaged = temp.write("damaged.json", r#"{"version": 3, "#);
    let passed = temp.write("passed.json", r#"{"version": 3, "status": 0}"#);
    let requested = temp.write(
        "requested.json",
        format!(r#"{{"version": 3, "status": {ACCESS_VIOLATION}}}"#),
    );
    let without_status = temp.write("newer.json", r#"{"version": 1000}"#);
    let unfinished = temp.write("full_disk.json.tmp", "").with_extension("");
    for (path, panic, access_violation) in [
        (&missing, false, false),
        (&damaged, false, false),
        (&passed, true, false),
        (&requested, true, true),
        (&without_status, true, true),
        (&unfinished, true, true),
    ] {
        assert_eq!(summary::explains(path, 101), panic, "{path}");
        assert_eq!(
            summary::explains(path, ACCESS_VIOLATION),
            access_violation,
            "{path}"
        );
    }
}

#[test]
fn every_end_kind_is_read() {
    let temp = TempRoot::new();
    for (end, expected) in [
        (
            json!({"kind": "finished", "status": 3}),
            summary::SummaryEnd::Finished { status: 3 },
        ),
        (
            json!({"kind": "stopped", "status": 0}),
            summary::SummaryEnd::Stopped { status: 0 },
        ),
        (
            json!({"kind": "budget", "budget": "max-deltas", "limit": "10000"}),
            summary::SummaryEnd::Budget {
                budget: summary::SummaryBudget::MaxDeltas,
                limit: "10000".to_owned(),
            },
        ),
        (
            json!({"kind": "client-stop"}),
            summary::SummaryEnd::ClientStop,
        ),
        (json!({"kind": "error"}), summary::SummaryEnd::Error),
        (
            json!({"kind": "internal-error", "record": "/store/record.json"}),
            summary::SummaryEnd::InternalError {
                record: Some("/store/record.json".to_owned()),
            },
        ),
        (
            json!({"kind": "internal-error"}),
            summary::SummaryEnd::InternalError { record: None },
        ),
    ] {
        let text = json!({
            "version": 3,
            "status": 0,
            "end": end,
            "counts": {"note": 0, "warning": 0, "error": 0, "failure": 0, "execution_error": 0},
        });
        let path = temp.write("run_summary.json", text.to_string());
        assert_eq!(
            summary::read(&path).map(|read| (read.end, read.assertions, read.skipped)),
            Some((expected, None, None)),
            "{text}"
        );
    }
}

#[test]
fn a_missing_unknown_or_invalid_summary_is_none() {
    let temp = TempRoot::new();
    assert_eq!(summary::read(&temp.root.join("run_summary.json")), None);
    let version_2 = SUMMARY_EXAMPLE.replace(r#""version": 3"#, r#""version": 2"#);
    for (name, text) in [
        ("version_2.json", version_2.as_str()),
        ("invalid.json", "{\"version\": 3, \"status\":"),
        ("incomplete.json", r#"{"version": 3}"#),
    ] {
        assert_eq!(summary::read(&temp.write(name, text)), None, "{name}");
    }
}

#[test]
fn the_digest_comes_from_the_summary() {
    let temp = TempRoot::new();
    let summary_path = temp.write("run_summary.json", SUMMARY_EXAMPLE);
    // The stop and the counts in the output differ from those in the summary, so the test can tell
    // where each part of the digest comes from.
    let output = temp.write(
        "output.txt",
        "Seed for lib.tb.test: 1\n\
         @500 fs:(report note): hello (tb)\n\
         1000000 fs - check - ERROR - Equality check failed - Got 1. Expected 2.\n\
         /abs/core_pkg.vhd:85:7:@1000000 fs:(report failure): Stop simulation on log level error (core_pkg)\n",
    );
    let read = summary::read(&summary_path);
    let digest = read_digest_with(&output, ReportSeverity::Error, read.as_ref()).unwrap();
    assert_eq!(digest.end, Some(DigestEnd::Error));
    assert_eq!(digest.end_time_fs, Some(1_000_000));
    assert_eq!(digest.end_delta, Some(2));
    assert_eq!(digest.output_lines, 4);
    assert_eq!(
        digest.counts,
        crate::digest::ReportCounts {
            note: 0,
            warning: 0,
            error: 1,
            failure: 1,
        }
    );
    let stop = digest.stop.expect("the stop");
    assert_eq!(stop.design_unit.as_deref(), Some("vunit_lib.core_pkg"));
    assert_eq!(stop.instance_path.as_deref(), Some(":tb_fail:test_runner:"));
    assert_eq!(stop.delta, Some(2));
    assert_eq!(
        stop.preceding_text.as_deref(),
        Some("1000000 fs - check - ERROR - Equality check failed - Got 1. Expected 2.")
    );
    let entry = digest.log_entry.expect("the promoted log entry");
    assert_eq!(entry.logger, "check");
    assert_eq!(entry.message, "Equality check failed - Got 1. Expected 2.");
}

/// The digest has the stop and the counts even if the output contains no line that looks like a
/// report.
///
/// This happens if a VHDL-2019 testbench sets another format for the reports with
/// `SetVhdlAssertFormat`.
#[test]
fn the_summary_makes_up_for_reports_in_a_custom_format() {
    let temp = TempRoot::new();
    let summary_path = temp.write("run_summary.json", SUMMARY_EXAMPLE);
    let output = temp.write(
        "output.txt",
        "Seed for lib.tb.test: 1\n\
         1000000 fs - check - ERROR - Equality check failed - Got 1. Expected 2.\n\
         ** FAILURE: Stop simulation on log level error at 1 ns\n",
    );
    let read = summary::read(&summary_path);
    let digest = read_digest_with(&output, ReportSeverity::Error, read.as_ref()).unwrap();
    assert_eq!(digest.end_time_fs, Some(1_000_000));
    assert_eq!((digest.counts.error, digest.counts.failure), (1, 1));
    let stop = digest.stop.expect("the stop");
    assert_eq!(stop.message, "Stop simulation on log level error");
    let entry = digest.log_entry.expect("the promoted log entry");
    assert_eq!(entry.message, "Equality check failed - Got 1. Expected 2.");

    let without_summary = read_digest_with(&output, ReportSeverity::Error, None).unwrap();
    assert!(without_summary.stop.is_none());
}

#[test]
fn the_log_entry_falls_back_to_the_output() {
    let temp = TempRoot::new();
    let without_text = SUMMARY_EXAMPLE.replace(
        r#""preceding_text": "1000000 fs - check - ERROR - Equality check failed - Got 1. Expected 2.""#,
        r#""preceding_text": "unrelated""#,
    );
    let summary_path = temp.write("run_summary.json", without_text);
    let output = temp.write(
        "output.txt",
        "Seed for lib.tb.test: 1\n\
         1000000 fs - check - ERROR - From the output\n\
         /abs/core_pkg.vhd:85:7:@1000000 fs:(report failure): Stop simulation on log level error (core_pkg)\n",
    );
    let read = summary::read(&summary_path);
    let digest = read_digest_with(&output, ReportSeverity::Error, read.as_ref()).unwrap();
    assert_eq!(
        digest.log_entry.map(|entry| entry.message),
        Some("From the output".to_owned())
    );
}

#[test]
fn without_a_summary_the_digest_comes_from_the_output() {
    let temp = TempRoot::new();
    let output = temp.write(
        "output.txt",
        "Seed for lib.tb.test: 1\ntb.vhd:3:5:@700 fs:(report failure): broken (tb)\n",
    );
    let digest = read_digest_with(&output, ReportSeverity::Error, None).unwrap();
    assert_eq!(digest.end, None);
    assert_eq!(digest.end_time_fs, Some(700));
    assert_eq!(digest.stop.expect("the stop").message, "broken");
    // A summary is enough for a digest, even if the output file is missing.
    let summary_path = temp.write("run_summary.json", SUMMARY_EXAMPLE);
    let read = summary::read(&summary_path);
    let from_summary = read_digest_with(
        &temp.root.join("missing.txt"),
        ReportSeverity::Error,
        read.as_ref(),
    )
    .unwrap();
    assert_eq!(from_summary.output_lines, 0);
    assert_eq!(from_summary.end, Some(DigestEnd::Error));
}

#[test]
fn the_digest_keeps_the_whole_message_of_the_summary() {
    let temp = TempRoot::new();
    let text = json!({
        "version": 3,
        "status": 1,
        "end": {"kind": "error"},
        "time": {"fs": 5000, "delta": 1},
        "stop": {
            "kind": "execution-error",
            "message": "too many Active iterations in one cycle\nthe next batch runs top.p",
            "instance_path": "top",
            "time": {"fs": 5000, "delta": 1},
        },
        "counts": {"note": 0, "warning": 0, "error": 0, "failure": 0, "execution_error": 1},
    });
    let summary_path = temp.write("run_summary.json", text.to_string());
    let output = temp.write("output.txt", "Seed for lib.tb.test: 1\n");
    let read = summary::read(&summary_path);
    let digest = read_digest_with(&output, ReportSeverity::Error, read.as_ref()).unwrap();
    let stop = digest.stop.expect("the stop");
    assert_eq!(stop.kind, crate::digest::ReportKind::Error);
    assert_eq!(stop.severity, ReportSeverity::Error);
    assert_eq!(
        stop.message,
        "too many Active iterations in one cycle\nthe next batch runs top.p"
    );
    assert_eq!(stop.location, None);
    assert_eq!(digest.log_entry, None);
    assert_eq!(digest.counts, crate::digest::ReportCounts::default());
}

#[test]
fn the_message_of_an_error_end_without_a_stop_becomes_the_stop() {
    let temp = TempRoot::new();
    let text = json!({
        "version": 3,
        "status": 1,
        "end": {"kind": "error"},
        "message": "error: no entity named tb in library lib",
        "counts": {"note": 0, "warning": 0, "error": 0, "failure": 0, "execution_error": 0},
    });
    let summary_path = temp.write("run_summary.json", text.to_string());
    let output = temp.write("output.txt", "Seed for lib.tb.test: 1\n");
    let read = summary::read(&summary_path);
    let digest = read_digest_with(&output, ReportSeverity::Error, read.as_ref()).unwrap();
    let stop = digest.stop.expect("the stop");
    assert_eq!(stop.kind, crate::digest::ReportKind::Error);
    assert_eq!(stop.severity, ReportSeverity::Error);
    assert_eq!(stop.message, "error: no entity named tb in library lib");
    assert_eq!((stop.time_fs, stop.delta), (0, None));
}

/// The digest of an internal error has the path of the record, and the message as its stop.
#[test]
fn the_digest_of_an_internal_error_names_the_record() {
    let temp = TempRoot::new();
    let text = json!({
        "version": 3,
        "status": 101,
        "end": {"kind": "internal-error", "record": "/store/record.json"},
        "time": {"fs": 5000},
        "message": "risim-runner panicked: broken invariant",
        "counts": {"note": 0, "warning": 0, "error": 0, "failure": 0, "execution_error": 0},
    });
    let summary_path = temp.write("run_summary.json", text.to_string());
    let output = temp.write("output.txt", "Seed for lib.tb.test: 1\n");
    let read = summary::read(&summary_path);
    let digest = read_digest_with(&output, ReportSeverity::Error, read.as_ref()).unwrap();
    assert_eq!(
        digest.end,
        Some(DigestEnd::InternalError {
            record: Some("/store/record.json".to_owned()),
            crash: None,
        })
    );
    let stop = digest.stop.expect("the stop");
    assert_eq!(stop.message, "risim-runner panicked: broken invariant");
    assert_eq!((stop.time_fs, stop.delta), (5000, None));
}
