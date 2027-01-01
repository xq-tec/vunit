<!--
This Source Code Form is subject to the terms of the Mozilla Public
License, v. 2.0. If a copy of the MPL was not distributed with this file,
You can obtain one at http://mozilla.org/MPL/2.0/.
-->

# risim-vunit-frontend

A Rust replacement for the Python frontend of [VUnit](https://github.com/VUnit/vunit), built for the riSim simulator.

This is a fork of VUnit.
This crate replaces VUnit's Python frontend, so existing VUnit testbenches run as they are, and need no Python at build time or at runtime.
The VHDL libraries under `vunit/vhdl` (the testbench runner, logging, checks, data types, com, and verification components) are upstream sources with a few changes, which [`UPSTREAM.md`](UPSTREAM.md#changes-to-vunits-sources) lists.
OSVVM 2023.04, which upstream no longer bundles, is a submodule of the fork.

## Scope

The scope of this crate is intentionally limited:

- The only simulator is riSim.
  It has two executables: the CLI `risim` analyzes the libraries (`risim analyze`), and `risim-runner` simulates (`risim-runner run`).
- Designs and testbenches can use VHDL-2008, VHDL-2019, SystemVerilog, and Verilog.
  A SystemVerilog testbench is a module with a `runner_cfg` parameter, and runs like a VHDL testbench.
- There is no command-line interface.
  Callers open a `Runtime` and control workspaces through the library API.

The crate provides:

- the project model: libraries, source globs, VHDL parsing and SystemVerilog scanning, dependency analysis, and compile order;
- test discovery, with VUnit's testbench conventions (`runner_cfg`, `run("…")` and `` `TEST_CASE("…") ``, `-- vunit:` and `// vunit:` attributes, configurations, and generics or parameters);
- incremental, parallel compilation, with recompilation decided by content hashes instead of timestamps;
- simulation runs, one simulation per testcase, with results persisted in `risim-out/`;
- workspaces that watch their sources, merge requests, support cancellation, and report progress and diagnostics as events.

[`UPSTREAM.md`](UPSTREAM.md) describes the intentional deviations from VUnit's behavior, and maps each Rust module to the Python code from which it was ported.

## Usage

A workspace is opened from a `risim-config.toml`:

```toml
# Options of the project, and defaults for the options of the libraries.
[options]
relaxed = true
ieee-asserts = "warnings-off"
opt-level = "full"
snapshots = "on"
snapshot-interval = 0.5
timeout = 60
max-deltas = 100000
wave = "vcd"
wave-signals = ["tb.dut.*", "tb.clk"]
include-dirs = ["inc"]
defines = { WIDTH = "8", DEBUG = true, "MAX(a,b)" = "((a)>(b)?(a):(b))" }
encoding = "utf-8"
psl-comments = true
vhdl-defines = { BOARD = "arty", DEBUG_LEVEL = "2" }

# Single optimizations, which override the preset `opt-level`.
[options.opt]
wake-guards = "off"
"mir.cse" = "off"

# Optional VUnit features on top of the defaults (VUnit core, com, OSVVM).
[vunit]
features = ["random", "verification_components"]

# One table per library, with source globs relative to the workspace root, and its own options.
[libraries.my_lib]
files = ["src/**/*.vhd", "tb/*.vhd"]
options = { defines = { DEBUG = false }, keywords = "1800-2017", vhdl-defines = { DEBUG_LEVEL = false } }

# The riSim version that the `risim` launcher runs for the workspace; ignored here.
[toolchain]
version = "1.4"
```

riSim's user documentation (`site/docs/project_configuration.md`) explains what each key means.
The `config` module, which reads the file, documents the types and values that it accepts.
The next sections describe what this crate does with the keys.

### Options of the project

Most keys that only `[options]` can have are *run options*: they become keys of the JSON object that `risim-runner` reads for each simulation, with the same names and meanings as in riSim's crate `risim-run-options`.
These keys are:

- `relaxed`, `unbuffered-reads`, `skipped-constructs`, `program-finish`, and `sv-assertions`
- `opt-level`, and the table `opt`
- `snapshots`, `snapshot-interval`, `snapshot-keep`, and `snapshot-memory`
- `vunits` and `no-vunits`
- the budgets of each run: `timeout`, `max-time`, and `max-deltas`
- other limits: `max-stack-size`, `max-call-depth`, `max-solver-steps`, and `sv-evaluation-limits`
- `wave`, `wave-signals`, and `wave-depth`

Some of them have special rules:

- `relaxed = true` is also the option `--relaxed` of the analysis.
- `false` is the same as no key for `relaxed`, `unbuffered-reads`, and `no-vunits`.
- Each key `NAME` of `[options.opt]` becomes the run option `opt.NAME`.
  A name with a dot must be quoted, as in `"mir.cse" = "off"`, because TOML would otherwise read it as a nested table.
- `wave-signals` can be a list of globs, which is joined to one string with commas.
- `wave-path` can't be set, because each run writes its wave file into its own output directory.
- `sv-evaluation-limits` is a single run option, although it is a table.
  If a configuration sets it too, its table replaces the project's as a whole.

The remaining keys of the project aren't run options:

- `ieee-asserts` sets `SimOptions::ieee_asserts`, which the simulation options of a configuration can override.
  It isn't a run option of the project, because every simulation sets the run option of this name itself.
- `max-nesting-depth` is an option of the analysis only.
- `integer-bits` is the width of the type `INTEGER` in all libraries, including VUnit's.
  The default is 64 if the project's `vhdl-standard` is `"2019"`, and 32 otherwise.
  Only the analysis gets it, because the simulator reads the width from the libraries.
  Libraries with different widths can't be combined, so a change discards all compiled libraries.

### Options of the libraries

The other options control the analysis of source files.
They can be set in `[options]` for the whole project, and in `[libraries.NAME.options]` for one library:

- for VHDL files: `vhdl-standard`, `psl-comments`, and `vhdl-defines`
- for SystemVerilog and Verilog files: `include-dirs`, `defines`, `compilation-unit`, `keywords`, and `default-timescale`
- for all files: `encoding`

A key of the library replaces the project's.
Only `defines` and `vhdl-defines` are merged by name, and the value `false` removes the project's definition from the library.
`Project::analyze_args` converts the result into arguments of `risim analyze`, except for the VHDL standard.
A library without SystemVerilog and Verilog files doesn't get the options for them, so changing these options doesn't recompile it.

The following rules may be surprising:

- An element of `files` can be a table, such as `{ path = "ip/*.vhd", vhdl-standard = "2008" }`.
  Its standard applies to all VHDL files that match, even if another pattern of the library matches them too.
  Two tables that give the same file different standards are an error.
- If `vhdl-standard` is `"2019"` for the whole project, VUnit's own files are compiled as VHDL-2019 too.
  The messages of its logs and checks then contain the file and line of the call.
  The standard of a single library or file doesn't affect VUnit's files.
- PSL verification units in `-- psl` comments (`psl-comments`) don't add their file to the compile set, because the VHDL parser ignores comments.
- The conditional analysis with `vhdl-defines` also applies when the crate scans the VHDL files, so design units and tests in excluded text aren't found.
  The standard identifiers, such as `VHDL_VERSION` and `TOOL_NAME`, can't be defined.
  Those that describe the tool come from `RuntimeOptions::tool_identifiers`.

The built-in libraries, `vunit_lib` and `osvvm`, only get the project's `relaxed`, `vhdl-standard`, and `integer-bits`.
A user library `vunit_lib` can't have options, because its files are added to VUnit's library.

### SystemVerilog libraries

The SystemVerilog and Verilog files of a library also find packages and definitions in other libraries.
The crate derives these *SystemVerilog dependencies* of the library from its files, and passes them to `risim analyze` as `--sv-library` arguments.
The option `sv-libraries` of a library replaces the derived list, for example if a name is ambiguous, or if the list leads to a cycle of libraries.
Such a cycle is an error, and nothing is compiled.
The `project` module documents how the list is derived.

A project with SystemVerilog or Verilog files also gets VUnit's SystemVerilog package and include directory.

### Library names

A library name is a VHDL identifier.
An extended identifier must be quoted, as in `[libraries.'\My Lib\']`.
Two names that differ only in case are an error, even for extended identifiers, because the VHDL parser converts the text to lowercase.
The library's directory and archive have an escaped form of the name, which the `library_name` module describes.

### Errors in the configuration

In the options tables, unknown keys and wrong types are errors at their keys or values, and the rest of the file still loads.
Elsewhere, unknown keys are only warnings.
In TOML, all keys after the header `[options]` belong to this table, up to the next header.
The inline form `options = { relaxed = true }` avoids this pitfall.

`RuntimeOptions::check_run_options` checks each run option when the file is read, so riSim's hub reports an invalid value before anything runs.
A rejected key is left out.

The former list `options = ["-frelaxed"]` and the former table `[run]` are errors, whose messages contain the new spelling.

### Projects without a configuration file

Instead of a `ProjectSource::ConfigFile`, a workspace can be opened with a `ProjectSource::Spec`.
Its `ProjectSpec` describes the same project in code, and has a few more features: precompiled libraries, and configurations, generics, and simulation options for single testbenches and tests.
For relaxed elaboration, such a spec must set the run option `relaxed` in addition to `Options::relaxed`, which only applies to the analysis.

```rust
use std::num::NonZeroU32;
use std::sync::Arc;

use risim_vunit_frontend::{ProjectSource, Runtime, RuntimeOptions, SimulationRequest, ThreadBudget};
use risim_vunit_frontend::threads::NoLeases;
use risim_vunit_frontend::vhdl_conditional::ToolIdentifiers;

let runtime = Runtime::new(RuntimeOptions {
    analyzer: "/path/to/risim".into(),
    runner: "/path/to/risim-runner".into(),
    run_defaults: Default::default(),
    check_run_options: None,
    threads: ThreadBudget::new(threads),
    max_threads_per_test: NonZeroU32::MIN,
    max_parallel_compiles: parallelism,
    leases: Arc::new(NoLeases),
    lock_owner: owner,
    // `TOOL_NAME` and the others, with the values that the analyzer gives them
    tool_identifiers: ToolIdentifiers::default(),
})
.await?;
let (events, mut receiver) = tokio::sync::mpsc::unbounded_channel();
let workspace = runtime
    .open_workspace(root, ProjectSource::ConfigFile("risim-config.toml".into()), events)
    .await?;
workspace.simulate(
    vec![SimulationRequest { pattern: "my_lib.tb_*".into(), gui: false, ..Default::default() }],
    None,
    None,
    None,
);
while let Some(event) = receiver.recv().await {
    // CompileStarted, FileCompiling, TestStarted, TestFinished, SimulationFinished, …
}
```

### The output directory

Everything that a workspace generates is in `<root>/risim-out/`: the extracted sources of VUnit and OSVVM, the compiled libraries, the output of compiles and tests, and the state files in JSON.
The `store` module documents the layout.

A lock file keeps other processes from using the directory at the same time, and `owner.json` describes the process that holds the lock (`RuntimeOptions::lock_owner`).
If the directory is deleted or replaced while the workspace is open, the workspace cancels its operations and writes nothing more to the directory.
The next operation locks the directory again and compiles everything; see the documentation of the `workspace` module.

`results.json` keeps the last result of each testcase (`TestResult`).
Besides the outcome, it contains the seed of the run, the path of its wave file, the results of its assertions, and the counts of the SystemVerilog constructs that the simulator skipped.
The result of a failed testcase also has a *digest*, which says why it failed; see the `digest` module.
The digest and the counts come from the *run summary* `run_summary.json`, which `risim-runner` writes at the end of each run in the format of § 5 of its README.
After a [crash](#crashes) during the simulation, there is no run summary.
The digest is then taken from the output `output.txt` and the exit status, and the counts are missing.
If `results.json` contains a digest that this version of the crate can't read, for example one from a newer version, only the digest is left out when the file is loaded.

### Compiling

A compile operation compiles only the files that are needed and have changed.
The `compile` module documents all rules.
The most important ones are:

- The *compile set* consists of the testbenches and everything they need, the PSL verification units that apply to them, and all SystemVerilog and Verilog files.
  The latter are always included, because the scanner can't find all dependencies between them, for example those through macros and `$unit`.
- A file is compiled again if its *compile key* changes.
  This is a hash of its contents, the files that it includes, its options, the simulator, and the compile keys of its dependencies.
- The compiled libraries are discarded if the path of one of the two executables or the output of `risim-runner --version` changes.
  This output contains the version of the archive format.
- Consecutive files of a library are compiled by one call of `risim analyze`, and independent libraries are compiled in parallel.
- With `compilation-unit = "library"`, all SystemVerilog and Verilog files of a library are always compiled together, in the order in which they were collected.

VHDL and SystemVerilog files can depend on each other.
A VHDL file that names a SystemVerilog module or package depends on its file, and so does a SystemVerilog file that imports a VHDL package.
If the body of the module changes, the VHDL file is compiled again, although `risim analyze` would keep it analyzed.
On the other hand, a SystemVerilog file that instantiates a VHDL entity isn't compiled again when the entity changes, because the instance is only bound during the elaboration.
It is compiled again if it also imports a package from the entity's file.

### Simulating

A simulate operation compiles first, and then runs the testcases that match its requests.
The `runner` module documents the steps of a run.

`risim-runner run` gets its options as one JSON object, whose keys are the long option names of `risim run`.
The object is merged from several *layers*, where a later one overrides the earlier ones:

1. the defaults of the runtime (`RuntimeOptions::run_defaults`), which riSim's hub takes from its environment
2. the run options of the project
3. the run options of the test configuration
4. the run options of the request (`SimulationRequest::options`), such as the optimizations that a user chooses in riSim's GUI
5. the run options of the lease; see [below](#threads-and-leases)
6. the keys that every simulation sets itself (`simulator::SIMULATION_KEYS`), such as the top, the generics, and the seed

`simulator::overlay_run_options` merges the first four layers by the rule of `risim-run-options`.
A key replaces the same key of the earlier layers, and two kinds of keys also drop others from them: `opt-level` drops all keys `opt.*`, and `opt.<name>` drops the keys `opt.<name>.*`.
A run fails if the project, the configuration, or the request sets a key of `SIMULATION_KEYS`.

The format of the object has a version, which `risim-runner --version` prints as `run options format N`.
`Runtime::new` fails if it isn't the same as `simulator::RUN_OPTIONS_FORMAT`.

A request can also choose the seed of its runs (`SeedChoice`): a given one, or that of the testcase's last result.

Requests with different run options or seeds aren't merged into one operation.
However, a single call of `Workspace::simulate` can contain several such requests.
If they match the same testcase, it runs only once, with the options and the seed of the first of them, and there is a warning.

### Threads and leases

The simulations of all workspaces share a *thread budget* (`RuntimeOptions::threads`), which can be resized at any time.
An operation can also have a *thread cap*, which limits the threads of its own simulations.
Each simulation gets a share of the free threads, up to `RuntimeOptions::max_threads_per_test`.

Before it starts, it also needs a *lease* for these threads, which the `LeaseProvider` of the runtime grants.
In riSim, the hub is the provider, and the lease contains run options for the simulator.
The provider can also ask to hold the simulator at the end of its simulation, so that a waveform viewer can still use it.
The testcase then finishes with complete results, while the simulator lives on, and the provider becomes responsible for ending it.

An application can also run simulations outside of a workspace, such as the standalone runs of riSim's hub.
To share the budget with the testcases, it uses `Runtime::simulation_limit` and `Runtime::leases`, and starts the simulator with `process::run_to_file_held`.

The `threads` module documents the rules.

## Logging

The crate logs through `tracing`, and leaves it to the caller to install a subscriber.

- `error!` and `warn!` are for external conditions, such as a file that can't be read.
- `bug!` in the module `bug` is for *internal errors*, which are bugs of the crate itself, such as a state that its logic excludes.
  It creates an event at level ERROR with the target `internal_error`, by which riSim recognizes internal errors and stores records of them.
  The process continues after the macro, so the code must still handle the situation.

In a debug build, `bug!` panics if the thread has no subscriber, so that a unit test fails if it reaches one.

### Spans

Three spans at level INFO show what a message is about, so that the message doesn't have to repeat it:

- `workspace{root}` contains everything that an open workspace does.
- `compile_unit{unit}` is the task that compiles a group of files.
  `unit` is the key of its first file, such as `lib:/home/me/p/src/fifo.vhd`.
- `test{name}` is the task that runs a testcase.

`compile_unit` and `test` are inside `workspace`, unless the application compiles or simulates without a workspace.
A thread or task doesn't inherit the span of its creator, so the crate uses `spans::spawn_blocking` for blocking work, and `in_current_span` for tasks.

### Crashes

`risim-runner` and `risim analyze` record their internal errors themselves, but not if a signal such as `SIGSEGV` ends them.
The module `crash` therefore examines how they ended, and calls `bug!` for a crash that the process hasn't reported.
The internal error has the command, the exit status, and the last 100 lines of the output, but at most 16 KiB of them.
Crashes of the same kind share one record.
For example, all simulators of testcases that `SIGSEGV` ends during the simulation have one record, and those that it ends after the run summary have another one.
The log has a message for each crash.

- A testcase whose simulator crashed has failed.
  Its digest has the end `InternalError` with the exit status, and with the path of the record if the simulator wrote one.
- The design can request any exit code from 0 to 255, for example with `std.env.finish(101)`, although 101 is also the exit code of a panic.
  An exit with this code isn't a crash if the simulator has written a run summary.
  This includes a panic that `risim-runner` catches, because it then writes a summary with the end `internal-error`.
- On Windows, a fatal error ends a process with a negative exit code.
  This is a crash even if there is a summary, unless the summary contains the same status.
- A summary doesn't explain a signal, because a design can't request one.
  A simulator that crashes while it exits therefore fails its testcase too, and the digest keeps everything else from the summary.
- A simulator that is held at its end can also crash after its testcase has ended.
  The result then stays the same, and only the record and the log show the crash.
- If the process has reported an internal error itself, this explains only the two ends of a panic, which are exit code 101 and an abort.
  After any other signal, there is a second record, because the process may have continued after the first error.
- After a crash of the analyzer, all files of the call have failed, or are skipped if they depend on a failed one.
  Each failed file has the error "risim analyze crashed" with the code `internal-error` (`INTERNAL_ERROR`), in addition to its own errors.
- If the process was killed, for example by the OOM killer, or couldn't allocate memory, this is only logged with `error!`.

A caller that starts simulators itself or takes over held ones, as riSim's hub does, uses `SimulatorProcess::examine`, or `SimulatorProcess::had_internal_error` if it also wants to know about an internal error without a crash.
It must not call these functions for a process that it has ended itself.

## Building

The OSVVM submodule is needed:

```sh
git submodule update --init --recursive
cargo build
```

## Tests

```sh
cargo test
```

The unit tests and the integration tests in `operations` need no simulator, because the `operations` test binary doubles as a fake simulator and analyzer.
The only exception is the trial `real_risim_compiles_uart` in `operations`, which compiles VUnit's UART example with the real analyzer.
Like the `acceptance` tests, it is ignored unless the environment variables below are set.

The `acceptance` tests run with the real simulator.
They consist of VUnit's acceptance projects for VHDL and Verilog, the testbenches of VUnit's VHDL libraries, and a few projects of our own.
The trials `vhdl_lib_integer_64_bits_*` repeat the testbenches of the libraries whose code depends on the width of `INTEGER`, with 64 bits.
From the verification components, they only run the testbenches of the memory model.
Most of these run as VHDL-2019, and those that expect log entries without a location as VHDL-2008.
The code of the trials lists the testcases that are expected to fail with riSim, with the reason.

To run these tests, set `RISIM_RUNNER` to the path of a `risim-runner` executable, and `RISIM_ANALYZER` to that of a `risim` executable:

```sh
RISIM_RUNNER=/path/to/risim-runner RISIM_ANALYZER=/path/to/risim cargo test --test acceptance
```

Use a debug build of `risim-runner`.
riSim's free plan has only 2 threads, which all riSim processes on the machine share.
The tests therefore give their runners a free plan with as many threads as logical cores (`RISIM_FREE_THREADS`), and a slot directory of their own (`RISIM_SLOT_DIR`), so that they don't have to wait for other processes.
Only debug builds read these variables.
With a release build, only 2 simulations run at the same time, and the trials may time out.

A unit test that reaches a `bug!` normally fails, because the macro panics if there is no subscriber.
The binaries of `operations` and `acceptance` instead collect the internal errors while their trials run, and fail at the end if there was one, even if all trials passed.
They then print the text of each `bug!` and of each panic in the crate, and the messages of the records that the real analyzer and `risim-runner` wrote.
The texts and the records stay in `internal-errors/` in the target directory.
`tests/common/internal_errors.rs` has the details.

## License

The Rust code and VUnit's VHDL libraries are licensed under the [Mozilla Public License, v. 2.0](LICENSE.rst).
OSVVM (`vunit/vhdl/osvvm`) is redistributed under the Apache License, v. 2.0; see [`LICENSE.rst`](LICENSE.rst).

VUnit is © 2014-2026 Lars Asplund and contributors.
OSVVM is © SynthWorks Design Inc.
