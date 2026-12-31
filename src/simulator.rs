// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The two executables of riSim and their command lines.
//!
//! - The *analyzer* is the riSim CLI `risim`. `risim analyze` compiles a library into the archive
//!   `<library dir>/<stem>.hlib`, where `<stem>` is the [file
//!   stem](crate::library_name::LibraryName::file_stem) of the library name.
//! - The *runner* is risim-runner. `risim-runner run` reads the archives and simulates one design.
//!
//! Both take the library name as it is configured, as a basic or an extended identifier, for
//! example `--work=\My Lib\` and `"work": "\\My Lib\\"`.
//! Of the VHDL standards, they support only VHDL-2008 and VHDL-2019.
//!
//! The runner takes the options of a simulation as one JSON object ([`RunOptions`]).
//! The format of this object has a number, [`RUN_OPTIONS_FORMAT`], which the runner prints with
//! `--version`.
//! [`Simulator::detect`] rejects a runner that reads another format.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::sync::LazyLock;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use regex::Regex;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use thiserror::Error;

use crate::process;
use crate::spec::AssertLevel;
use crate::spec::IeeeAsserts;
use crate::spec::IntegerWidth;
use crate::vhdl_standard::VhdlStandard;

/// The format of the run options that [`Simulator::simulate_command`] writes, as the key `format`.
///
/// The `--version` output of risim-runner contains the format that it reads, in the line
/// `run options format N`.
pub const RUN_OPTIONS_FORMAT: u32 = 3;

/// Options of risim-runner, as keys and values of the JSON object of a run, such as
/// `{"relaxed": true}`.
///
/// The keys are the long option names of `risim run`.
/// riSim's crate `risim-run-options` describes them.
pub type RunOptions = serde_json::Map<String, Value>;

/// A function that checks a single layer of a run's options, such as riSim's
/// `risim_run_options::validate_partial`.
///
/// Such a layer doesn't have to be a complete set of options.
/// The function returns the message of the first problem.
pub type CheckRunOptions = fn(&RunOptions) -> Result<(), String>;

/// The key of the optimization preset in the run options.
pub(crate) const OPT_LEVEL_KEY: &str = "opt-level";

/// The prefix of the run option keys that set an optimization row or group, such as
/// `opt.wake-guards`.
const OPT_PREFIX: &str = "opt.";

/// Puts the run options `layer` over `options`, which come from earlier layers.
///
/// A key of `layer` replaces the same key of `options`, and it can drop others:
///
/// - `opt-level` drops all `opt.*` keys of `options`.
/// - `opt.<name>` drops the keys `opt.<name>.*` of `options`, which are the rows of the group
///   `<name>`.
///
/// Without this, a row that an earlier layer sets would partly undo the preset or group of a later
/// layer.
/// riSim's `risim-run-options` merges layers by the same rule.
pub fn overlay_run_options(options: &mut RunOptions, layer: &RunOptions) {
    if layer.contains_key(OPT_LEVEL_KEY) {
        options.retain(|key, _| !key.starts_with(OPT_PREFIX));
    }
    for key in layer.keys().filter(|key| key.starts_with(OPT_PREFIX)) {
        let rows = format!("{key}.");
        options.retain(|earlier, _| !earlier.starts_with(&rows));
    }
    options.extend(layer.clone());
}

/// The run option keys that [`Simulator::simulate_command`] sets itself.
///
/// The run options of a configuration can't set them.
/// All keys are set for every simulation, except `wave-path`, which is set only together with the
/// run option `wave`; see [`wave_file`].
pub const SIMULATION_KEYS: [&str; 13] = [
    "format",
    "work",
    "workdir",
    "library-paths",
    "tops",
    "generics",
    "assert-level",
    "ieee-asserts",
    "paused",
    "name",
    "seed",
    "summary-path",
    "wave-path",
];

/// The name of the wave file in a test's output directory, without its extension.
///
/// It is the same as `DEFAULT_WAVE_STEM` in `risim-run-options`.
const WAVE_STEM: &str = "wave";

/// Returns the wave file of a simulation with the run options `options` and the output directory
/// `dir`.
///
/// It is `dir/wave.<format>`, where the format is the value of the run option `wave`, such as
/// `"vcd"`.
/// Without this option, there is no wave file.
///
/// There is also none if the format can't be a file extension.
/// The runner then reports an error, because `wave` requires `wave-path`.
pub fn wave_file(options: &RunOptions, dir: &Utf8Path) -> Option<Utf8PathBuf> {
    let format = options.get("wave")?.as_str()?;
    let extension = !format.is_empty() && format.bytes().all(|byte| byte.is_ascii_alphanumeric());
    extension.then(|| dir.join(format!("{WAVE_STEM}.{format}")))
}

/// The identity of a riSim installation: its two executables, and the `--version` output of the
/// runner.
///
/// Libraries that were compiled with another identity are discarded.
/// The `--version` output contains the archive format, but doesn't change with every build.
/// A rebuilt risim-runner with the same format therefore keeps the libraries.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SimulatorIdentity {
    /// The runner executable.
    pub path: Utf8PathBuf,
    /// The analyzer executable.
    ///
    /// It is empty in old state files, which don't contain it.
    /// Such an identity differs from every detected one, so the libraries are compiled again.
    #[serde(default)]
    pub analyzer: Utf8PathBuf,
    /// The output of the runner's `--version`.
    pub version_output: String,
}

/// The version of risim-runner, from the line `risim-runner <major>.<minor>` of `--version`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    /// The major version.
    pub major: u32,
    /// The minor version.
    pub minor: u32,
}

/// The reason why risim-runner can't be used.
#[derive(Debug, Error)]
pub enum DetectError {
    /// The executable can't be run.
    #[error("failed to run {path}")]
    Io {
        /// The executable.
        path: Utf8PathBuf,
        /// The cause.
        source: io::Error,
    },
    /// `--version` failed or printed something unexpected.
    #[error("could not determine the risim-runner version from '{path} --version':\n{output}")]
    Version {
        /// The executable.
        path: Utf8PathBuf,
        /// What the executable printed.
        output: String,
    },
    /// risim-runner reads another format of run options than [`RUN_OPTIONS_FORMAT`].
    #[error(
        "{path} reads run options format {format}, but this build writes format {RUN_OPTIONS_FORMAT}"
    )]
    Format {
        /// The executable.
        path: Utf8PathBuf,
        /// The format that `--version` names.
        format: String,
    },
    /// The `--version` output of risim-runner doesn't contain a format of run options.
    ///
    /// This is a risim-runner that doesn't take its options as a JSON object yet.
    #[error(
        "{path} names no run options format in `--version`, so it reads none, but this build \
         writes format {RUN_OPTIONS_FORMAT}"
    )]
    NoFormat {
        /// The executable.
        path: Utf8PathBuf,
    },
}

/// The reason why a command line can't be built.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CommandError {
    /// riSim doesn't support the VHDL standard ([`check_standard`]).
    #[error("risim supports only VHDL-2008 and VHDL-2019, not VHDL-{standard}")]
    UnsupportedStandard {
        /// The standard.
        standard: VhdlStandard,
    },
    /// The run options of a configuration set one of [`SIMULATION_KEYS`].
    #[error("the run options can't set `{key}`, which every simulation sets itself")]
    SimulationKey {
        /// The key.
        key: &'static str,
    },
}

/// Checks that riSim supports `standard`.
///
/// # Errors
///
/// Fails for all standards except VHDL-2008 and VHDL-2019.
pub const fn check_standard(standard: VhdlStandard) -> Result<(), CommandError> {
    match standard {
        VhdlStandard::Vhdl2008 | VhdlStandard::Vhdl2019 => Ok(()),
        VhdlStandard::Vhdl1993 | VhdlStandard::Vhdl2002 => {
            Err(CommandError::UnsupportedStandard { standard })
        },
    }
}

/// A detected risim-runner, together with the analyzer that compiles for it.
///
/// It is small enough to be cloned for every simulation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Simulator {
    identity: SimulatorIdentity,
    version: Version,
}

static VERSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::unwrap_used, reason = "the regex is a valid constant")]
    Regex::new(r"^risim-runner ([0-9]+)\.([0-9]+)").unwrap()
});

/// The start of the line in the `--version` output that contains the format of the run options.
const RUN_OPTIONS_FORMAT_LINE: &str = "run options format ";

/// Checks that a runner reads the format of the run options that this build writes,
/// [`RUN_OPTIONS_FORMAT`].
///
/// `output` is the `--version` output of the runner at `path`.
fn check_run_options_format(path: &Utf8Path, output: &str) -> Result<(), DetectError> {
    let format = output
        .lines()
        .find_map(|line| line.strip_prefix(RUN_OPTIONS_FORMAT_LINE))
        .map(str::trim);
    match format {
        Some(format) if format.parse() == Ok(RUN_OPTIONS_FORMAT) => Ok(()),
        Some(format) => Err(DetectError::Format {
            path: path.to_owned(),
            format: format.to_owned(),
        }),
        None => Err(DetectError::NoFormat {
            path: path.to_owned(),
        }),
    }
}

/// Finds the major and minor version in the `--version` output `output`.
fn parse_version(output: &str) -> Option<Version> {
    let captures = VERSION_RE.captures(output)?;
    Some(Version {
        major: captures.get(1)?.as_str().parse().ok()?,
        minor: captures.get(2)?.as_str().parse().ok()?,
    })
}

impl Simulator {
    /// Runs `<runner> --version`, and records the identity of the runner and the analyzer.
    ///
    /// The analyzer isn't run.
    /// If it is missing, the first compile fails.
    ///
    /// # Errors
    ///
    /// Fails if the runner can't be run, if it isn't risim-runner, or if it reads another format of
    /// run options than [`RUN_OPTIONS_FORMAT`].
    pub async fn detect(runner: &Utf8Path, analyzer: &Utf8Path) -> Result<Self, DetectError> {
        let output = process::command(runner, ["--version"], None)
            .output()
            .await
            .map_err(|source| DetectError::Io {
                path: runner.to_owned(),
                source,
            })?;
        let mut version_output = String::from_utf8_lossy(&output.stdout).into_owned();
        if !output.status.success() {
            version_output.push_str(&String::from_utf8_lossy(&output.stderr));
            return Err(DetectError::Version {
                path: runner.to_owned(),
                output: version_output,
            });
        }
        let identity = SimulatorIdentity {
            path: runner.to_owned(),
            analyzer: analyzer.to_owned(),
            version_output,
        };
        let simulator = Self::from_identity(identity).map_err(|identity| DetectError::Version {
            path: runner.to_owned(),
            output: identity.version_output,
        })?;
        check_run_options_format(runner, &simulator.identity.version_output)?;
        Ok(simulator)
    }

    /// Creates a simulator from an identity, whose `--version` output contains the version.
    ///
    /// # Errors
    ///
    /// Returns the identity if the output doesn't contain a risim-runner version.
    pub fn from_identity(identity: SimulatorIdentity) -> Result<Self, SimulatorIdentity> {
        match parse_version(&identity.version_output) {
            Some(version) => Ok(Self { identity, version }),
            None => Err(identity),
        }
    }

    /// The identity of the riSim installation.
    pub const fn identity(&self) -> &SimulatorIdentity {
        &self.identity
    }

    /// The runner executable.
    pub fn path(&self) -> &Utf8Path {
        &self.identity.path
    }

    /// The analyzer executable.
    pub fn analyzer(&self) -> &Utf8Path {
        &self.identity.analyzer
    }

    /// The version of the runner.
    pub const fn version(&self) -> Version {
        self.version
    }

    /// Returns the command line with which the analyzer compiles files into one library.
    ///
    /// The analyzer prints its reports as JSON lines.
    ///
    /// - `--prune` removes the design units that a file no longer defines. If a file doesn't exist
    ///   anymore, it removes all of its design units. The option isn't one of
    ///   [`Project::analyze_args`](crate::project::Project::analyze_args), so compile keys and the
    ///   language server don't see it.
    /// - `--std` is the standard of the library. It is left out for VHDL-2008, the default of
    ///   `risim analyze`. Each file with another standard than the library gets a `--std-file`.
    /// - `--integer-bits` is the width of `INTEGER`. It is left out if it is the default of the
    ///   standard in `--std`.
    ///
    /// # Errors
    ///
    /// Fails if riSim doesn't support one of the VHDL standards.
    pub fn compile_command(&self, args: &CompileArgs<'_>) -> Result<Vec<String>, CommandError> {
        for &standard in args
            .vhdl_standard
            .iter()
            .chain(args.file_standards.iter().map(|(_, standard)| standard))
        {
            check_standard(standard)?;
        }
        let mut command = vec![
            self.analyzer().to_string(),
            "analyze".to_owned(),
            format!("--work={}", args.library),
            format!("--workdir={}", args.library_dir),
        ];
        for dir in args.library_dirs {
            command.extend(["-L".to_owned(), dir.to_string()]);
        }
        command.push("--message-format=json".to_owned());
        command.push("--prune".to_owned());
        if let Some(standard) = args.vhdl_standard
            && standard != VhdlStandard::Vhdl2008
        {
            command.push(format!("--std={}", standard.option_name()));
        }
        for (file, standard) in args.file_standards {
            command.push(format!("--std-file={}:{file}", standard.option_name()));
        }
        if args.integer_width != IntegerWidth::default_of(args.vhdl_standard.unwrap_or_default()) {
            command.push(format!("--integer-bits={}", args.integer_width.bits()));
        }
        command.extend(args.analyze_args.iter().cloned());
        command.extend(args.files.iter().map(ToString::to_string));
        Ok(command)
    }

    /// Returns the command line with which the runner elaborates and simulates a testbench.
    ///
    /// It is `<runner> run <options>`, where the options are one JSON object.
    /// The object consists of these layers, from the lowest to the highest precedence:
    ///
    /// 1. the defaults of the runtime
    /// 2. the run options of the configuration; see [`overlay_run_options`]
    /// 3. the run options of the simulation's lease
    /// 4. the keys that every simulation sets ([`SIMULATION_KEYS`])
    ///
    /// If the first three layers have the option `wave`, `wave-path` is the [`wave_file`] in the
    /// output directory.
    ///
    /// # Errors
    ///
    /// Fails if riSim doesn't support the VHDL standard, or if the run options of the configuration
    /// set one of [`SIMULATION_KEYS`].
    pub fn simulate_command(&self, args: &SimulateArgs<'_>) -> Result<Vec<String>, CommandError> {
        if let Some(standard) = args.vhdl_standard {
            check_standard(standard)?;
        }
        if let Some(&key) = SIMULATION_KEYS
            .iter()
            .find(|&&key| args.run_options.contains_key(key))
        {
            return Err(CommandError::SimulationKey { key });
        }
        // The prefix is the language of the top.
        // Without it, the name would be ambiguous if the library also has a design unit of the
        // other language with this name.
        // The runner looks the name up in the library `work`.
        let top = match args.top {
            Top::Configuration(name) => format!("vhdl:{name}"),
            Top::Entity {
                entity,
                architecture,
            } => format!("vhdl:{entity}({architecture})"),
            Top::Module(name) => format!("sv:{name}"),
        };
        let generics: Vec<String> = args
            .generics
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        let mut options = args.run_defaults.clone();
        overlay_run_options(&mut options, args.run_options);
        options.extend(args.lease_options.clone());
        options.extend(
            [
                ("format", json!(RUN_OPTIONS_FORMAT)),
                ("work", json!(args.library)),
                ("workdir", json!(args.library_dir)),
                ("library-paths", json!(args.library_dirs)),
                ("tops", json!([top])),
                ("generics", json!(generics)),
                ("assert-level", json!(args.assert_level.name())),
                ("ieee-asserts", json!(args.ieee_asserts.name())),
                ("paused", json!(args.wait)),
                ("name", json!(args.name)),
                ("seed", json!(args.random_seed)),
                ("summary-path", json!(args.summary_path)),
            ]
            .map(|(key, value)| (key.to_owned(), value)),
        );
        if let Some(wave) = wave_file(&options, args.output_dir) {
            options.insert("wave-path".to_owned(), json!(wave));
        }
        Ok(vec![
            self.path().to_string(),
            "run".to_owned(),
            Value::Object(options).to_string(),
        ])
    }
}

/// The arguments of [`Simulator::compile_command`].
#[derive(Debug, Clone)]
pub struct CompileArgs<'a> {
    /// The library to compile into.
    pub library: &'a str,
    /// The directory of the library's archive.
    pub library_dir: &'a Utf8Path,
    /// The standard of the library, which applies to all VHDL files that aren't in
    /// `file_standards`.
    ///
    /// It is `None` if there are only SystemVerilog and Verilog files.
    pub vhdl_standard: Option<VhdlStandard>,
    /// The VHDL files in `files` with another standard than the library, and their standards.
    pub file_standards: &'a [(&'a Utf8Path, VhdlStandard)],
    /// The width of the type `INTEGER` in all libraries.
    pub integer_width: IntegerWidth,
    /// The directories of all libraries, passed with `-L`.
    pub library_dirs: &'a [Utf8PathBuf],
    /// The arguments for the options of the library; see [`Project::analyze_args`].
    ///
    /// [`Project::analyze_args`]: crate::project::Project::analyze_args
    pub analyze_args: &'a [String],
    /// The files to compile, in compile order.
    pub files: &'a [&'a Utf8Path],
}

/// The top-level unit of a simulation, which is in the library of the run option `work`.
///
/// [`Simulator::simulate_command`] writes it as the only element of the run option `tops`, with the
/// prefix `vhdl:` or `sv:`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Top {
    /// A VHDL configuration.
    Configuration(String),
    /// An entity and its architecture.
    Entity {
        /// The entity name.
        entity: String,
        /// The architecture name.
        architecture: String,
    },
    /// A SystemVerilog or Verilog module, with its name as declared.
    Module(String),
}

/// Returns `value` as a SystemVerilog string literal (IEEE 1800 5.9.1), for example for a string
/// parameter of the top module.
///
/// The characters `\` and `"` are escaped with a backslash.
/// Control characters (below 0x20, and 0x7f) become octal escapes `\ooo`.
/// All other characters stay as they are.
pub fn sv_string_literal(value: &str) -> String {
    let mut literal = String::with_capacity(value.len() + 2);
    literal.push('"');
    for character in value.chars() {
        match character {
            '\\' => literal.push_str("\\\\"),
            '"' => literal.push_str("\\\""),
            '\0'..='\x1f' | '\x7f' => {
                write!(literal, "\\{:03o}", u32::from(character))
                    .expect("writing to a String succeeds");
            },
            _ => literal.push(character),
        }
    }
    literal.push('"');
    literal
}

/// The arguments of [`Simulator::simulate_command`].
#[derive(Debug, Clone)]
pub struct SimulateArgs<'a> {
    /// The standard of a VHDL testbench, or `None` for a module.
    pub vhdl_standard: Option<VhdlStandard>,
    /// The library of the testbench.
    pub library: &'a str,
    /// The directory of that library's archive.
    pub library_dir: &'a Utf8Path,
    /// The directories of all libraries (the run option `library-paths`).
    pub library_dirs: &'a [Utf8PathBuf],
    /// The unit to elaborate.
    pub top: &'a Top,
    /// The run options of the configuration, which can't contain any of [`SIMULATION_KEYS`].
    pub run_options: &'a RunOptions,
    /// The default run options of the runtime
    /// ([`RuntimeOptions::run_defaults`](crate::RuntimeOptions::run_defaults)).
    pub run_defaults: &'a RunOptions,
    /// The generics or parameters and their values.
    pub generics: &'a BTreeMap<String, String>,
    /// The assertion severity that stops the simulation.
    pub assert_level: AssertLevel,
    /// Which failed assertions of library `ieee` are reported.
    pub ieee_asserts: IeeeAsserts,
    /// Whether the simulation starts paused (GUI mode).
    pub wait: bool,
    /// The name of the testcase, which links the simulation to it.
    pub name: &'a str,
    /// The run option `seed`, which [`random_seed`](crate::runner::random_seed) derives from the
    /// seed of the run.
    ///
    /// It seeds SystemVerilog's `$random` and `$urandom`, and the random generators of processes
    /// and objects.
    pub random_seed: u32,
    /// The run options of the simulation's lease ([`crate::threads::Lease`]).
    ///
    /// They override the run options of the configuration and the defaults.
    pub lease_options: &'a RunOptions,
    /// The file into which the simulator writes its run summary (the run option `summary-path`).
    ///
    /// [`crate::runner`] reads it after the run.
    pub summary_path: &'a Utf8Path,
    /// The output directory of the test, in which the [`wave_file`] is written.
    pub output_dir: &'a Utf8Path,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::simulator;
    use crate::test_support::simulator_identity;

    #[test]
    fn parses_version() {
        assert_eq!(simulator().version(), Version { major: 0, minor: 1 });
        assert_eq!(simulator().path(), "/bin/risim-runner");
        assert_eq!(simulator().analyzer(), "/bin/risim");
    }

    #[test]
    fn rejects_other_programs() {
        for output in [
            "GHDL 6.4.0-risim (tarball) [simulation adapter]\n",
            "risim 0.1.0",
            " risim-runner 0.1.0",
            "",
        ] {
            Simulator::from_identity(simulator_identity(output)).unwrap_err();
        }
    }

    /// An old state file has an identity without an analyzer.
    /// It is read as an empty path, so that the identity differs from every detected one.
    #[test]
    fn identity_without_analyzer_loads() {
        let identity: SimulatorIdentity =
            serde_json::from_str(r#"{"path":"/bin/risim","version_output":"risim-runner 0.1.0"}"#)
                .unwrap();
        assert_eq!(identity.path, "/bin/risim");
        assert_eq!(identity.analyzer, "");
        assert_ne!(identity, simulator_identity("risim-runner 0.1.0"));
    }

    #[test]
    fn supported_standards() {
        assert_eq!(check_standard(VhdlStandard::Vhdl2008), Ok(()));
        assert_eq!(check_standard(VhdlStandard::Vhdl2019), Ok(()));
        for standard in [VhdlStandard::Vhdl1993, VhdlStandard::Vhdl2002] {
            let error = check_standard(standard).unwrap_err();
            assert_eq!(error, CommandError::UnsupportedStandard { standard });
            assert_eq!(
                error.to_string(),
                format!("risim supports only VHDL-2008 and VHDL-2019, not VHDL-{standard}")
            );
        }
    }

    #[test]
    fn compile_command() {
        let library_dirs = vec![
            Utf8PathBuf::from("/out/libraries/vunit_lib"),
            Utf8PathBuf::from("/out/libraries/lib"),
        ];
        let mut args = CompileArgs {
            library: "lib",
            library_dir: Utf8Path::new("/out/libraries/lib"),
            vhdl_standard: Some(VhdlStandard::Vhdl2008),
            file_standards: &[],
            integer_width: IntegerWidth::Bits32,
            library_dirs: &library_dirs,
            analyze_args: &["--relaxed".to_owned()],
            files: &[Utf8Path::new("/src/a.vhd"), Utf8Path::new("/src/b.vhd")],
        };
        assert_eq!(
            simulator().compile_command(&args).unwrap(),
            [
                "/bin/risim",
                "analyze",
                "--work=lib",
                "--workdir=/out/libraries/lib",
                "-L",
                "/out/libraries/vunit_lib",
                "-L",
                "/out/libraries/lib",
                "--message-format=json",
                "--prune",
                "--relaxed",
                "/src/a.vhd",
                "/src/b.vhd",
            ]
        );
        let unsupported = Err(CommandError::UnsupportedStandard {
            standard: VhdlStandard::Vhdl1993,
        });
        let file_standards = [(Utf8Path::new("/src/b.vhd"), VhdlStandard::Vhdl1993)];
        args.file_standards = &file_standards;
        assert_eq!(simulator().compile_command(&args), unsupported);
        args.file_standards = &[];
        args.vhdl_standard = Some(VhdlStandard::Vhdl1993);
        assert_eq!(simulator().compile_command(&args), unsupported);
        // SystemVerilog and Verilog files have no VHDL standard.
        args.vhdl_standard = None;
        simulator().compile_command(&args).unwrap();
    }

    /// `--integer-bits` is passed only if the width isn't the default of the standard in `--std`.
    #[test]
    fn integer_width_of_the_compile_command() {
        let command = |vhdl_standard, integer_width| {
            simulator().compile_command(&CompileArgs {
                library: "lib",
                library_dir: Utf8Path::new("/out/libraries/lib"),
                vhdl_standard,
                file_standards: &[],
                integer_width,
                library_dirs: &[],
                analyze_args: &["--relaxed".to_owned()],
                files: &[Utf8Path::new("/src/a.vhd")],
            })
        };
        for standard in [
            None,
            Some(VhdlStandard::Vhdl2008),
            Some(VhdlStandard::Vhdl2019),
        ] {
            let default = IntegerWidth::default_of(standard.unwrap_or_default());
            let plain = command(standard, default).unwrap();
            assert!(
                !plain
                    .iter()
                    .any(|argument| argument.starts_with("--integer-bits")),
                "{plain:?}"
            );
            let (other, option) = match default {
                IntegerWidth::Bits32 => (IntegerWidth::Bits64, "--integer-bits=64"),
                IntegerWidth::Bits64 => (IntegerWidth::Bits32, "--integer-bits=32"),
            };
            let command = command(standard, other).unwrap();
            assert_eq!(
                command[command.len() - 3..],
                [option, "--relaxed", "/src/a.vhd"]
            );
        }
    }

    /// A runner is rejected if `--version` contains another format of run options, or none.
    #[test]
    fn run_options_format_is_checked() {
        let path = Utf8Path::new("/bin/risim-runner");
        let version =
            |format: &str| format!("risim-runner 0.1.0\nhydrolyze archive format 4\n{format}");
        check_run_options_format(
            path,
            &version(&format!("run options format {RUN_OPTIONS_FORMAT}\n")),
        )
        .unwrap();
        let other = check_run_options_format(
            path,
            &version(&format!("run options format {}\n", RUN_OPTIONS_FORMAT + 1)),
        )
        .unwrap_err();
        assert_eq!(
            other.to_string(),
            format!(
                "/bin/risim-runner reads run options format {}, but this build writes format \
                 {RUN_OPTIONS_FORMAT}",
                RUN_OPTIONS_FORMAT + 1
            )
        );
        let none = check_run_options_format(path, &version("")).unwrap_err();
        assert!(matches!(none, DetectError::NoFormat { .. }), "{none}");
        assert!(
            none.to_string()
                .ends_with(&format!("writes format {RUN_OPTIONS_FORMAT}")),
            "{none}"
        );
    }

    /// Checks which keys of the earlier layer the keys `opt-level` and `opt.<name>` drop.
    #[test]
    fn overlay_run_options_by_the_layer_rule() {
        let overlaid = |earlier: &Value, layer: Value| {
            let (Value::Object(mut options), Value::Object(layer)) = (earlier.clone(), layer)
            else {
                unreachable!("objects");
            };
            overlay_run_options(&mut options, &layer);
            Value::Object(options)
        };
        let earlier = json!({
            "jit": "off",
            "opt-level": "full",
            "opt.wake-guards": "off",
            "opt.mir": "off",
            "opt.mir.cse": "on",
            "opt.mirror": "on",
        });
        assert_eq!(
            overlaid(&earlier, json!({"jit": "eager", "opt.wake-guards": "on"})),
            json!({
                "jit": "eager",
                "opt-level": "full",
                "opt.wake-guards": "on",
                "opt.mir": "off",
                "opt.mir.cse": "on",
                "opt.mirror": "on",
            })
        );
        assert_eq!(
            overlaid(&earlier, json!({"opt.mir": "on"})),
            json!({
                "jit": "off",
                "opt-level": "full",
                "opt.wake-guards": "off",
                "opt.mir": "on",
                "opt.mirror": "on",
            })
        );
        assert_eq!(
            overlaid(
                &earlier,
                json!({"opt-level": "off", "opt.collapse-signals": "on"})
            ),
            json!({"jit": "off", "opt-level": "off", "opt.collapse-signals": "on"})
        );
        // Within one layer, a group doesn't drop its own rows.
        assert_eq!(
            overlaid(&json!({}), json!({"opt.mir": "off", "opt.mir.cse": "on"})),
            json!({"opt.mir": "off", "opt.mir.cse": "on"})
        );
    }

    /// There is a wave file only if the run options have `wave`, with a format that can be an
    /// extension.
    #[test]
    fn wave_file_names_the_format() {
        let dir = Utf8Path::new("/out/t");
        let with = |wave: Value| RunOptions::from_iter([("wave".to_owned(), wave)]);
        assert_eq!(
            wave_file(&with(json!("vcd")), dir),
            Some(Utf8PathBuf::from("/out/t/wave.vcd"))
        );
        assert_eq!(
            wave_file(&with(json!("fst")), dir),
            Some(Utf8PathBuf::from("/out/t/wave.fst"))
        );
        assert_eq!(wave_file(&RunOptions::new(), dir), None);
        for wave in [json!("../x"), json!(""), json!(true)] {
            assert_eq!(wave_file(&with(wave), dir), None);
        }
    }

    /// The run options of a lease override those of the configuration, but not the keys that every
    /// simulation sets.
    #[test]
    fn lease_options_go_over_the_others() {
        let generics = BTreeMap::new();
        let run_options = RunOptions::from_iter([("initial-threads".to_owned(), json!(4))]);
        let lease_options = RunOptions::from_iter([
            ("lease-dir".to_owned(), json!("/leases/1")),
            ("initial-threads".to_owned(), json!(2)),
            ("name".to_owned(), json!("other")),
        ]);
        let args = SimulateArgs {
            vhdl_standard: Some(VhdlStandard::Vhdl2008),
            library: "lib",
            library_dir: Utf8Path::new("/out/libraries/lib"),
            library_dirs: &[],
            top: &Top::Configuration("cfg".to_owned()),
            run_options: &run_options,
            run_defaults: &RunOptions::new(),
            generics: &generics,
            assert_level: AssertLevel::Error,
            ieee_asserts: IeeeAsserts::Enable,
            wait: false,
            name: "lib.tb.test",
            random_seed: 7,
            lease_options: &lease_options,
            summary_path: Utf8Path::new("/out/test_output/t/run_summary.json"),
            output_dir: Utf8Path::new("/out/test_output/t"),
        };
        let command = simulator().simulate_command(&args).unwrap();
        let options: Value = serde_json::from_str(&command[2]).unwrap();
        assert_eq!(options["lease-dir"], "/leases/1");
        assert_eq!(options["initial-threads"], 2);
        assert_eq!(options["name"], "lib.tb.test");
    }

    /// Checks the whole JSON object of a run: the defaults, the run options of the configuration
    /// over them, and the keys that every simulation sets.
    #[test]
    fn simulate_command() {
        let library_dirs = vec![
            Utf8PathBuf::from("/out/libraries/vunit_lib"),
            Utf8PathBuf::from("/out/libraries/lib"),
        ];
        let generics = BTreeMap::from([
            ("a".to_owned(), "1".to_owned()),
            ("runner_cfg".to_owned(), "x : y,z \"q\"".to_owned()),
        ]);
        let run_options = RunOptions::from_iter([
            ("relaxed".to_owned(), json!(true)),
            ("finish-after".to_owned(), json!("1 ms")),
            ("opt-level".to_owned(), json!("off")),
        ]);
        let run_defaults = RunOptions::from_iter([
            ("jit".to_owned(), json!("off")),
            ("relaxed".to_owned(), json!(false)),
            ("opt.wake-guards".to_owned(), json!("off")),
        ]);
        let simulator = simulator();
        let mut args = SimulateArgs {
            vhdl_standard: Some(VhdlStandard::Vhdl2008),
            library: "lib",
            library_dir: Utf8Path::new("/out/libraries/lib"),
            library_dirs: &library_dirs,
            top: &Top::Entity {
                entity: "tb".to_owned(),
                architecture: "a".to_owned(),
            },
            run_options: &run_options,
            run_defaults: &run_defaults,
            generics: &generics,
            assert_level: AssertLevel::Error,
            ieee_asserts: IeeeAsserts::WarningsOff,
            wait: true,
            name: "lib.tb.test",
            random_seed: 7,
            lease_options: &RunOptions::new(),
            summary_path: Utf8Path::new("/out/test_output/t/run_summary.json"),
            output_dir: Utf8Path::new("/out/test_output/t"),
        };
        let parse = |command: Vec<String>| {
            let [runner, run, options] = command.as_slice() else {
                panic!("not a runner, `run` and the options: {command:?}");
            };
            assert_eq!(
                (runner.as_str(), run.as_str()),
                ("/bin/risim-runner", "run")
            );
            serde_json::from_str::<Value>(options).unwrap()
        };
        assert_eq!(
            parse(simulator.simulate_command(&args).unwrap()),
            json!({
                "format": RUN_OPTIONS_FORMAT,
                "work": "lib",
                "workdir": "/out/libraries/lib",
                "library-paths": ["/out/libraries/vunit_lib", "/out/libraries/lib"],
                "tops": ["vhdl:tb(a)"],
                "generics": ["a=1", "runner_cfg=x : y,z \"q\""],
                "assert-level": "error",
                "ieee-asserts": "warnings-off",
                "paused": true,
                "name": "lib.tb.test",
                "seed": 7,
                "summary-path": "/out/test_output/t/run_summary.json",
                "relaxed": true,
                "finish-after": "1 ms",
                "opt-level": "off",
                "jit": "off",
            })
        );

        let configuration = Top::Configuration("cfg".to_owned());
        let no_options = RunOptions::new();
        args.top = &configuration;
        args.assert_level = AssertLevel::Failure;
        args.ieee_asserts = IeeeAsserts::Enable;
        args.run_options = &no_options;
        args.run_defaults = &no_options;
        args.wait = false;
        let options_of =
            |changed: SimulateArgs<'_>| parse(simulator.simulate_command(&changed).unwrap());
        let options = options_of(args.clone());
        assert_eq!(options["tops"], json!(["vhdl:cfg"]));
        assert_eq!(options["assert-level"], "failure");
        assert_eq!(options["ieee-asserts"], "enable");
        assert_eq!(options["paused"], false);
        // `wave-path` only with `wave`.
        assert_eq!(
            options.as_object().unwrap().len(),
            SIMULATION_KEYS.len() - 1
        );
        let wave = RunOptions::from_iter([("wave".to_owned(), json!("vcd"))]);
        let with_wave = options_of(SimulateArgs {
            run_options: &wave,
            ..args.clone()
        });
        assert_eq!(with_wave["wave-path"], "/out/test_output/t/wave.vcd");
        assert_eq!(
            with_wave.as_object().unwrap().len(),
            SIMULATION_KEYS.len() + 1
        );
        // The run option `wave` can also come from the defaults.
        let from_defaults = options_of(SimulateArgs {
            run_defaults: &wave,
            ..args.clone()
        });
        assert_eq!(from_defaults["wave-path"], "/out/test_output/t/wave.vcd");

        for key in SIMULATION_KEYS {
            let setting_key = RunOptions::from_iter([(key.to_owned(), json!(true))]);
            let args = SimulateArgs {
                run_options: &setting_key,
                ..args.clone()
            };
            assert_eq!(
                simulator.simulate_command(&args),
                Err(CommandError::SimulationKey { key })
            );
        }

        args.run_options = &no_options;
        args.vhdl_standard = Some(VhdlStandard::Vhdl1993);
        assert_eq!(
            simulator.simulate_command(&args),
            Err(CommandError::UnsupportedStandard {
                standard: VhdlStandard::Vhdl1993
            })
        );

        // A module has no VHDL standard to check, and its prefix is `sv:`.
        let module = Top::Module("tb_Mod".to_owned());
        args.top = &module;
        args.vhdl_standard = None;
        assert_eq!(options_of(args.clone())["tops"], json!(["sv:tb_Mod"]));
    }

    /// Only `\`, `"`, and control characters are escaped in a string literal.
    #[test]
    fn sv_string_literals() {
        for (value, literal) in [
            ("", r#""""#),
            ("a : b,c", r#""a : b,c""#),
            (r#"C:\dir\"q""#, r#""C:\\dir\\\"q\"""#),
            (
                "tab\tline\nnul\0del\x7f",
                r#""tab\011line\012nul\000del\177""#,
            ),
            ("\u{e4}\u{1f600}", "\"\u{e4}\u{1f600}\""),
        ] {
            assert_eq!(sv_string_literal(value), literal, "{value:?}");
        }
    }
}
