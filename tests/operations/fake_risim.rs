// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! A fake risim-runner and analyzer, which stands in for both executables.
//!
//! The test binary runs this code instead of the tests when `RISIM_FAKE` is set.
//! It understands these arguments:
//!
//! - `--version` prints a version line of risim-runner, the archive format, and the format of the
//!   run options.
//! - `--sleep <ms>` sleeps.
//! - `analyze … <file>…` pretends to analyze the files.
//! - `run <options>` pretends to simulate a testcase.
//!
//! # `analyze`
//!
//! For each file, `analyze` appends `start <work> <file name>` and `end <work> <file name>` to
//! `fake-risim.log` in the working directory.
//! In between, it follows the directives in the comments of the file, in order:
//!
//! - `-- fake: error <message>`, and the same with `warning` or `note`: print a JSON report for
//!   this line, like `--message-format=json` does.
//!   An error makes the exit code 1.
//! - `-- fake: obsolete <file>`: print the warning `obsolete-design-unit` at the start of `file`.
//! - `-- fake: include-error <header> <message>`: print an error as for an include file.
//!   It is at line 1 of `header` and has a note `included from here` at the line of the directive.
//! - `-- fake: output <text>`: print `text` to stderr.
//! - `-- fake: exit <code>`: set the exit code.
//! - `-- fake: sleep <ms>`: sleep.
//! - `-- fake: abort`: abort the process (`SIGABRT`), as after a fatal error.
//! - `-- fake: hang`: append `hang` to the log, and then sleep for an hour.
//! - `-- fake: spawn-sleeper <file>`: start a sleeping grandchild, and write its PID to `file`.
//!
//! In a SystemVerilog file, a directive is written as `// -- fake: …`.
//!
//! Each call also appends `<work> <file name>…` to `fake-calls.log`, and its arguments as a JSON
//! array to `fake-args.log`.
//! At its end, it writes the archive `<workdir>/<work>.hlib`.
//!
//! # `run`
//!
//! `options` is a JSON object, and its key `name` is the testcase.
//! `run` appends `simstart <testcase>` and `simend <testcase>` to `fake-risim.log`.
//! It writes the options to `options.json` in the output path, which it takes from the generic
//! `runner_cfg`.
//! If the options have the key `wave-path`, it writes `fake wave` into that file.
//!
//! By default, the enabled test passes: `vunit_results` then records its start and the end of the
//! test suite.
//! The file `fake-sim.txt` in the working directory can change this with directives, one per line
//! in the form `<testcase>\t<directive>`:
//!
//! - `fail`: the test starts, but the test suite doesn't complete, and the exit code is 1.
//! - `no-results`: don't write `vunit_results`.
//! - `exit <code>`: set the exit code.
//! - `print <text>`: print `text` to stdout.
//! - `sleep <ms>`, `abort`, `hang`: as for `analyze`.
//! - `hold`: act like a runner that holds at its end.
//!   After writing the results, append `held <testcase> <exit code>` to the log instead of
//!   `simend <testcase>`, and sleep for an hour.
//! - `no-wave`: don't write the wave file.
//! - `summary <json>`: write `json` as the run summary into the file of the key `summary-path`.
//! - `abort-at-exit`: abort the process after writing all files, instead of exiting.
//! - `unfinished-summary`: write only the start of a run summary, into the temporary file next to
//!   the one of the key `summary-path`, as if the disk were full.

#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a fake simulator talks through stdout and stderr"
)]

use std::env;
use std::fs;
use std::io::Write as _;
use std::process;
use std::process::Command;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use risim_vunit_frontend::simulator::RUN_OPTIONS_FORMAT;
use serde_json::Value;

/// The environment variable that turns the test binary into the fake simulator.
pub const ENV: &str = "RISIM_FAKE";

/// The log of the analyzed files and the simulations, in the working directory.
pub const LOG: &str = "fake-risim.log";

/// The log of the `analyze` calls, in the working directory.
pub const CALLS: &str = "fake-calls.log";

/// The log of the arguments of the `analyze` calls, in the working directory, with one JSON array
/// per call.
pub const ARGS: &str = "fake-args.log";

/// The file with the simulation directives, in the working directory.
pub const SIM_DIRECTIVES: &str = "fake-sim.txt";

pub fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => {
            println!(
                "risim-runner 0.1.0-fake\nhydrolyze archive format 1\nrun options format \
                 {RUN_OPTIONS_FORMAT}"
            );
            ExitCode::SUCCESS
        },
        Some("--sleep") => {
            let millis = args.get(1).and_then(|arg| arg.parse().ok()).unwrap_or(0);
            thread::sleep(Duration::from_millis(millis));
            ExitCode::SUCCESS
        },
        Some("analyze") => analyse(&args[1..]),
        Some("run") if args.len() == 2 => simulate(&args[1]),
        _ => {
            eprintln!("fake risim-runner: unsupported arguments {args:?}");
            ExitCode::from(2)
        },
    }
}

fn log(line: &str) {
    append(LOG, line);
}

/// Appends `line` to the file `path`.
fn append(path: &str, line: &str) {
    let mut file = fs::File::options()
        .create(true)
        .append(true)
        .open(path)
        .expect("open the log");
    // Each line is written with one call, so that the lines of concurrent processes don't mix.
    file.write_all(format!("{line}\n").as_bytes())
        .expect("write the log");
}

fn analyse(args: &[String]) -> ExitCode {
    let work = args
        .iter()
        .find_map(|arg| arg.strip_prefix("--work="))
        .unwrap_or("?");
    // The files are all arguments except the options and the directories that follow `-L`.
    let mut files = Vec::new();
    let mut arguments = args.iter();
    while let Some(arg) = arguments.next() {
        if arg == "-L" {
            arguments.next();
        } else if !arg.starts_with('-') {
            files.push(arg.as_str());
        }
    }
    let names: Vec<&str> = files.iter().map(|file| file_name(file)).collect();
    append(CALLS, &format!("{work} {}", names.join(" ")));
    append(
        ARGS,
        &serde_json::to_string(args).expect("serialize the arguments"),
    );
    let mut code = 0;
    for file in files {
        analyse_file(work, file, &mut code);
    }
    // A real analysis always saves the work library.
    if let Some(workdir) = args.iter().find_map(|arg| arg.strip_prefix("--workdir=")) {
        let archive = format!("{workdir}/{}.hlib", work.to_ascii_lowercase());
        fs::write(&archive, "").expect("write the archive");
    }
    ExitCode::from(code)
}

/// The file name of the path `file`.
fn file_name(file: &str) -> &str {
    file.rsplit(['/', '\\']).next().unwrap_or(file)
}

/// Pretends to analyze `file` into `work`, and changes `code` if a directive sets the exit code.
fn analyse_file(work: &str, file: &str, code: &mut u8) {
    let name = file_name(file);
    log(&format!("start {work} {name}"));

    let contents = String::from_utf8_lossy(&fs::read(file).unwrap_or_default()).into_owned();
    let mut offset = 0;
    for (number, line) in contents.split_inclusive('\n').enumerate() {
        let line_offset = offset;
        offset += line.len();
        let line = line.trim_end_matches(['\n', '\r']);
        let Some((_, directive)) = line.split_once("-- fake:") else {
            continue;
        };
        let directive = directive.trim();
        let (command, argument) = directive.split_once(' ').unwrap_or((directive, ""));
        let line_number = number + 1;
        match command {
            "error" | "warning" | "note" => {
                let position = |column: usize, at: usize| serde_json::json!({"line": line_number, "column": column, "offset": at});
                let report = serde_json::json!({
                    "type": "diagnostic",
                    "severity": command,
                    "code": "fake",
                    "message": argument,
                    "relaxable": false,
                    "location": {
                        "file": file,
                        "start": position(1, line_offset),
                        "end": position(line.chars().count() + 1, line_offset + line.len()),
                    },
                });
                println!("{report}");
                if command == "error" {
                    *code = 1;
                }
            },
            "obsolete" => {
                let start = serde_json::json!({"line": 1, "column": 1, "offset": 0});
                let report = serde_json::json!({
                    "type": "diagnostic",
                    "severity": "warning",
                    "code": "obsolete-design-unit",
                    "message": format!("design unit {work}.x of {argument} is obsolete"),
                    "relaxable": false,
                    "location": {"file": argument, "start": start, "end": start},
                });
                println!("{report}");
            },
            "include-error" => {
                let (header, message) = argument.split_once(' ').unwrap_or((argument, ""));
                let header_start = serde_json::json!({"line": 1, "column": 1, "offset": 0});
                let position = |column: usize, at: usize| serde_json::json!({"line": line_number, "column": column, "offset": at});
                let report = serde_json::json!({
                    "type": "diagnostic",
                    "severity": "error",
                    "code": "fake",
                    "message": message,
                    "relaxable": false,
                    "location": {"file": header, "start": header_start, "end": header_start},
                    "notes": [{
                        "message": "included from here",
                        "location": {
                            "file": file,
                            "start": position(1, line_offset),
                            "end": position(line.chars().count() + 1, line_offset + line.len()),
                        },
                    }],
                });
                println!("{report}");
                *code = 1;
            },
            "output" => eprintln!("{argument}"),
            "spawn-sleeper" => {
                #[expect(
                    clippy::zombie_processes,
                    reason = "the sleeper must outlive this process"
                )]
                let child = Command::new(env::current_exe().expect("current exe"))
                    .args(["--sleep", "60000"])
                    .spawn()
                    .expect("spawn the sleeper");
                fs::write(argument, child.id().to_string()).expect("write the PID");
            },
            _ if shared_directive(command, argument, code) => {},
            _ => eprintln!("fake risim-runner: unknown directive {directive}"),
        }
    }
    log(&format!("end {work} {name}"));
}

/// Runs a directive that `analyse_file` and `simulate` have in common: `exit`, `sleep`, `abort`, or
/// `hang`.
///
/// Returns `false` for any other directive.
fn shared_directive(command: &str, argument: &str, code: &mut u8) -> bool {
    match command {
        "exit" => *code = argument.parse().unwrap_or(1),
        "sleep" => thread::sleep(Duration::from_millis(argument.parse().unwrap_or(0))),
        "abort" => process::abort(),
        "hang" => {
            // By now, the file with the directive has been read.
            // A test can therefore wait for this line and then rewrite the file, without releasing
            // the process that hangs.
            log("hang");
            thread::sleep(Duration::from_secs(3600));
        },
        _ => return false,
    }
    true
}

/// Decodes VUnit's dictionary encoding (`encode_dict`).
fn decode_dict(encoded: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut entry = String::new();
    let mut chars = encoded.chars().peekable();
    let mut push = |current: &mut String| {
        if let Some((key, value)) = current.split_once(" : ") {
            let unescape = |text: &str| text.replace("::", ":");
            entries.push((unescape(key), unescape(value)));
        }
        current.clear();
    };
    while let Some(ch) = chars.next() {
        if ch == ',' {
            if chars.peek() == Some(&',') {
                chars.next();
                entry.push(',');
            } else {
                push(&mut entry);
            }
        } else {
            entry.push(ch);
        }
    }
    push(&mut entry);
    entries
}

/// Pretends to simulate the testcase of the run options `options`, which are a JSON object.
fn simulate(options: &str) -> ExitCode {
    let Ok(options) = serde_json::from_str::<Value>(options) else {
        eprintln!("fake risim-runner: the run options aren't JSON: {options}");
        return ExitCode::from(2);
    };
    let name = options["name"].as_str().unwrap_or("?").to_owned();
    log(&format!("simstart {name}"));
    let runner_cfg = options["generics"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|generic| generic.as_str()?.strip_prefix("runner_cfg="))
        .map(decode_dict)
        .unwrap_or_default();
    let value = |key: &str| {
        runner_cfg
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value.clone())
            .unwrap_or_default()
    };
    let output_path = value("output path");
    fs::write(format!("{output_path}options.json"), options.to_string())
        .expect("write options.json");

    let directives = fs::read_to_string(SIM_DIRECTIVES).unwrap_or_default();
    let mut code = 0;
    let mut results = true;
    let mut suite_done = true;
    let mut hold = false;
    let mut wave = true;
    let mut abort_at_exit = false;
    let mut summary = None;
    for directive in directives.lines().filter_map(|line| {
        let (testcase, directive) = line.split_once('\t')?;
        (testcase == name).then_some(directive)
    }) {
        let (command, argument) = directive.split_once(' ').unwrap_or((directive, ""));
        match command {
            "fail" => {
                suite_done = false;
                code = 1;
            },
            "no-results" => results = false,
            "hold" => hold = true,
            "no-wave" => wave = false,
            "abort-at-exit" => abort_at_exit = true,
            "summary" => summary = Some(argument.to_owned()),
            "unfinished-summary" => {
                let path = options["summary-path"].as_str().expect("a summary path");
                fs::write(format!("{path}.tmp"), "{").expect("write the unfinished summary");
            },
            "print" => println!("{argument}"),
            _ if shared_directive(command, argument, &mut code) => {},
            _ => eprintln!("fake risim-runner: unknown directive {directive}"),
        }
    }
    if results {
        // The enabled test is still encoded with `encode_test_case`, which doubles commas.
        let enabled = value("enabled_test_cases").replace(",,", ",");
        let mut contents = String::new();
        if !enabled.is_empty() {
            contents.push_str("test_start:");
            contents.push_str(&enabled);
            contents.push('\n');
        }
        if suite_done {
            contents.push_str("test_suite_done\n");
        }
        let mut file = fs::File::options()
            .append(true)
            .open(format!("{output_path}vunit_results"))
            .expect("open vunit_results");
        file.write_all(contents.as_bytes())
            .expect("write vunit_results");
    }
    if wave && let Some(path) = options["wave-path"].as_str() {
        fs::write(path, "fake wave").expect("write the wave file");
    }
    if let Some(summary) = summary
        && let Some(path) = options["summary-path"].as_str()
    {
        fs::write(path, summary).expect("write the run summary");
    }
    if abort_at_exit {
        process::abort();
    }
    if hold {
        log(&format!("held {name} {code}"));
        thread::sleep(Duration::from_secs(3600));
    }
    log(&format!("simend {name}"));
    ExitCode::from(code)
}
