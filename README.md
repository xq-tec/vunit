<!--
This Source Code Form is subject to the terms of the Mozilla Public
License, v. 2.0. If a copy of the MPL was not distributed with this file,
You can obtain one at http://mozilla.org/MPL/2.0/.
-->

# risim-vunit-frontend

A Rust replacement for the Python frontend of [VUnit](https://github.com/VUnit/vunit), built for the riSim simulator.

This is a fork of VUnit. The VHDL libraries under `vunit/vhdl` (the testbench runner, logging, checks, data types, com, and verification components) are unchanged upstream sources, apart from fixes to a few of their testbenches and an order of declarations in the body of `log_handler_pkg` that riSim needs, and OSVVM 2023.04, which upstream no longer bundles, is a submodule of the fork ([`UPSTREAM.md`](UPSTREAM.md)). The Python frontend is replaced by this crate, so existing VUnit testbenches run as they are and need no Python at build time or at runtime.

## Scope

The scope of this crate is intentionally limited:

- riSim has two executables: the riSim CLI `risim` analyses all libraries with `risim analyze`, and the runner `risim-runner` simulates with `risim-runner run`.
  `risim-runner` simulates VHDL-2008, SystemVerilog, and Verilog.
- VHDL and SystemVerilog testbenches.
  SystemVerilog and Verilog files (`.sv`, `.v`, `.vo`) are scanned for their design elements, imports, includes, and VUnit's test markers, and compiled with VUnit's SystemVerilog package and include directory, which projects with such files get; VHDL testbenches simulate the modules they instantiate, and VUnit's SystemVerilog testbenches, modules with a `runner_cfg` parameter, run like VHDL ones.
  Include files (`.svh`, `.vh`) are read only where a file includes them, and encrypted and Verilog-AMS files are skipped with a warning.
- There is no command-line interface. Callers open a `Runtime` and drive workspaces through the library API.

The crate provides:

- the project model: libraries, source globs, VHDL parsing and SystemVerilog scanning, dependency analysis and compile order;
- test discovery, with VUnit's testbench conventions (`runner_cfg`, `run("…")` and `` `TEST_CASE("…") ``, `-- vunit:` and `// vunit:` attributes, configurations, and generics or parameters);
- incremental, parallel compilation, with recompilation decided by content hashes instead of timestamps;
- simulation runs, one simulation per test, with results persisted in `risim-out/`;
- workspaces that watch their sources, merge requests, support cancellation, and report progress and diagnostics as events.

[`UPSTREAM.md`](UPSTREAM.md) lists every intentional deviation from VUnit's behaviour, and maps each Rust module to the Python code it was ported from.

## Usage

A workspace is opened from a `risim-config.toml`:

```toml
# The options of the project: relaxed analysis and elaboration, the IEEE assertions that
# simulations report, the optimization preset, and rows or groups of optimizations over it, the
# snapshots, the budgets of every run, and its wave file; then the options of SystemVerilog and
# Verilog files, the encoding of all files, and PSL in the comments and the identifiers of the
# conditional analysis of VHDL files. Only tables follow the header.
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

`[options]` holds the options of the project, which the `config` module turns into `ProjectSpec::options` for analysis and into run options of every simulation (riSim's `risim-run-options`):

- `relaxed = true` is `--relaxed` for analysis (`Options::analyze_args`) and the run option `relaxed` for elaboration; `relaxed = false` is the same as no key.
- `max-nesting-depth` is `--max-nesting-depth` for analysis, an integer from 64 to 10000, and no run option.
- `integer-bits` is the width of the type `INTEGER` in all libraries, VUnit's included, 32 or 64, by default 64 with the project's `vhdl-standard` `"2019"` and 32 otherwise: `--integer-bits` for analysis, if it differs from the default of the call's `--std`, and no run option, since the simulator reads it from the libraries (`ProjectSpec::integer_width`).
  Libraries of different widths can't be combined, so changing it discards all compiled libraries (`CompileState::use_simulator`).
  Until riSim's support of VHDL-2019 is complete, only builds with debug assertions take 64 (`simulator::check_integer_width`).
- `ieee-asserts` is `"enable"`, `"warnings-off"`, or `"disable"`: which failed assertions of library `ieee` every simulation reports, all, errors and failures only, or none.
  It sets `SimOptions::ieee_asserts`, which a configuration's simulation options override, and is no run option of `[options]`, since every simulation sets the run option `ieee-asserts`; upstream's `disable_ieee_warnings = true` is `"warnings-off"`.
- `opt-level` is the run option `opt-level`, a preset name or its number.
- `snapshots`, `snapshot-interval`, `snapshot-keep`, and `snapshot-memory` are the run options of the same name: `snapshots` is a string, `snapshot-interval` a number of seconds, and `snapshot-keep` and `snapshot-memory` integers.
- `unbuffered-reads = true` is the run option `unbuffered-reads`, which turns off the buffer of file reads; `unbuffered-reads = false` is the same as no key.
- `skipped-constructs` is the run option of the same name, `"warn"`, `"error"`, or `"strict"`: whether the SystemVerilog verification constructs that riSim skips, such as checkers, warn or are elaboration errors; with `"strict"`, specify blocks, `$sdf_annotate`, and dump tasks are errors too.
- `sv-assertions` is the run option of the same name, `"on"` or `"off"`: whether every simulation checks concurrent SystemVerilog assertions.
- `program-finish` is the run option of the same name, `"always"` or `"sv-tops"`: whether the end of all SystemVerilog programs ends every simulation, or only one whose tops are all SystemVerilog, as those of SystemVerilog testbenches are.
- `sv-evaluation-limits` is the run option of the same name, a table of the limits of riSim's constant evaluation of SystemVerilog elaboration that it raises or lowers, `statements`, `calls`, `elements`, and `iterations`, each an integer from 1 to 4294967295, such as `sv-evaluation-limits = { statements = 4000000 }` or `[options.sv-evaluation-limits]`.
  An unknown limit or a value out of range is an error and is left out; a later layer of run options, such as those of a configuration, replaces the table as a whole.
- `vunits` is the run option of the same name, a list of the PSL verification units that each run binds besides the automatic ones, such as `vunits = ["lib.checks"]`, and `no-vunits = true` the run option `no-vunits`, which turns the automatic binding off; `no-vunits = false` is the same as no key.
- `timeout`, `max-time`, and `max-deltas` are the budgets of every run, the run options of the same name: `timeout` is a number of seconds of running time, `max-time` a simulation time as a string (`"10 ms"`), and `max-deltas` an integer, the most delta cycles of one time step.
  A run that exceeds one fails, and its digest's `end` names the budget.
- `max-stack-size` is the run option of the same name, an integer: the most memory of the call stack of each process in MiB, beyond which a subprogram call is an error, such as a recursion without end.
- `max-call-depth` is the run option of the same name, an integer: the most frames of recursive subprograms on the call stack of each process, beyond which a call is an error, such as one of a recursion without end.
- `max-solver-steps` is the run option of the same name, an integer: the most steps of the constraint solver for one call of SystemVerilog's `randomize()`, after which a call that has found no solution is an error.
- `wave`, `wave-signals`, and `wave-depth` are the run options of the same name: `wave` is the format of a wave file of every run, such as `"vcd"`, `wave-signals` a string of comma-separated globs of signal paths or a list of globs, which becomes that string, and `wave-depth` an integer.
  Each run with `wave` writes `wave.<format>` into its test output directory (`simulator::wave_file`, the run option `wave-path`, which `[options]` can't set).
- Each key `NAME` of `[options.opt]` (or `opt = { … }`) is the run option `opt.NAME`, with a string mode.
  A dotted name is quoted (`"mir.cse" = "off"`); a table in `[options.opt]`, such as `mir.cse = "off"` or `[options.opt.mir]`, is an error that names the quoted form.

- `include-dirs` is a list of directories, relative to the workspace root, that a quoted `` `include `` searches; a directory that doesn't exist gives a warning.
- `defines` is a table of macros, defined at the start of every compilation unit: a name, optionally with formal arguments (`"MAX(a,b)" = "…"`), and its text, or `true` for an empty macro.
  A macro named like a directive, and an integer as text, are errors.
- `compilation-unit` is `"file"` (the default: each file is a compilation unit) or `"library"` (the files of a library form one, in the order of collection).
- `keywords` is a version specifier of `` `begin_keywords `` (IEEE 1800 22.14), such as `"1800-2017"`, which replaces the default of the file's extension.
- `default-timescale` is a time unit and precision in the form of the arguments of `` `timescale ``, such as `"1ns/1ps"`, for the design elements that set none, instead of 1ns/1ns; it reaches `risim analyze` normalized (`--default-timescale=1ns/1ps`), so equal values give equal compile keys.
- `encoding` is `"utf-8"` or `"latin-1"`, the encoding of the library's files of both languages and of their include files; by default, VHDL files are Latin-1 and the others UTF-8.
- `psl-comments = true` is `--psl-comments` for analysis: in the library's VHDL files, a line comment that starts with the word `psl` contributes the rest of its line as source (hydrolyze's `doc/parsing.md`); `false` in a library turns the project's off.
  Verification units in such comments don't add their files to the compile set (see below).
- `vhdl-defines` is a table of identifiers with strings, which the conditional analysis of the library's VHDL files compares, as in `` `if BOARD = "arty" then `` (IEEE 1076-2019 24.2): `--vhdl-define=NAME=VALUE` for analysis.
  Names ignore case, an identifier without a definition is the empty string, and the standard identifiers (`VHDL_VERSION` and the `TOOL_*`, which come from `RuntimeOptions::tool_identifiers`) can't be defined.
  The scan of the files evaluates the directives too (`vhdl_conditional`), so that design units and tests in excluded text aren't found.
- `vhdl-standard` is the standard of the library's VHDL files, `"2008"` (the default) or `"2019"`: `--std` for analysis.
  An element of `files` can also be a table, `{ path = "ip/*.vhd", vhdl-standard = "2008" }`, whose standard goes over the library's for the VHDL files that match, also for those that another pattern of the library collects (`--std-file`); two tables that give a file different standards are an error.
  With `"2019"` for the project, VUnit's own files are VHDL-2019 too, and the messages of its logs and checks name the file and line of the call (`location_pkg-body-2019p.vhd`), as those of upstream do; a library's or file's `"2019"` doesn't change VUnit's files.
  Until riSim's support of VHDL-2019 is complete, only builds with debug assertions take `"2019"` (`simulator::check_standard`).

The table can also be written inline, `options = { relaxed = true }`, which avoids the TOML pitfall that bare and dotted keys after the `[options]` header belong to it.

A library name, the `NAME` of `[libraries.NAME]` and a name of `sv-libraries`, is a VHDL identifier (`library_name` module): a basic one, which compares case-insensitively, also in its Latin-1 letters, or an extended one, which keeps its case and is quoted, such as `[libraries.'\My Lib\']`.
Another name is an error at its key.
Two names that differ only in case are an error, also two extended ones such as `\Lib\` and `\lib\`, which VHDL tells apart: the dependency scan reads VHDL in lowercase.
The library's directory under `risim-out/libraries/` and its archive have the file name that `risim analyze` gives the archive, such as `%E4lib` for `ÄLib` and `%5C%4Dy%20%4Cib%5C` for `\My Lib\`, and `risim analyze` and `risim-runner` get the name as configured.

`[libraries.NAME.options]` holds a library's own options, over the project's (`Options::for_library`): a key of the library replaces the project's, except `defines` and `vhdl-defines`, which merge by name, and where `false` removes the project's macro or identifier of that name.
`relaxed`, `max-nesting-depth`, `integer-bits`, `ieee-asserts`, `opt-level`, `opt`, the snapshot keys, `unbuffered-reads`, `skipped-constructs`, `program-finish`, `sv-assertions`, `sv-evaluation-limits`, `vunits`, `no-vunits`, the budgets, `max-stack-size`, `max-call-depth`, `max-solver-steps`, and the wave keys are project level only.
`sv-libraries` is library level only: the libraries, in order, that the library's SystemVerilog files search for packages and definitions after their own library.
It can't name the library itself, and accepts `vunit_lib`, a library of every project.
Without it, the libraries are derived from the packages that the library's files import or refer to, the interfaces they use, and the modules, programs, primitives, and VHDL entities and configurations they instantiate, that other libraries define, in the order of their first use; `vunit_lib` is added last either way, so naming it is optional.
A package is a SystemVerilog package of its name, else a VHDL package declared with exactly that spelling, such as `package Cfg_Pkg` for `import Cfg_Pkg::*`, and adds no library if the library itself has either.
An instantiated name adds a library only if that library is the only other one that defines the name, the library itself defines it neither as a SystemVerilog definition nor as an entity, and the other library's VHDL files don't name the library in a library clause, which would form a cycle; precompiled libraries, whose units aren't scanned, are named in `sv-libraries`.
A VHDL configuration counts likewise, but only if no library has a definition or an entity of its name.
Libraries that depend on each other in a cycle, also through VHDL files that name SystemVerilog units of another library, are a project error, which names the uses that formed it, and nothing is compiled; an explicit list breaks a cycle through the derived libraries.
Instead of upstream's `include_dirs` and `defines` per file (`add_source_file`), these options are per library, as `risim analyze` takes them per call.
The builtin libraries take the project's `relaxed` (`Options::for_builtins`), `vhdl-standard`, and `integer-bits` only, and keep the default nesting limit, no PSL comments, and no `vhdl-defines`, and the files of a user library `vunit_lib` join VUnit's library and take its options, so `[libraries.vunit_lib.options]` has no valid keys.
`Project::analyze_args` gives every library its arguments, for the files of both languages: a library without SystemVerilog or Verilog files gets `relaxed`, `max-nesting-depth`, `psl-comments`, `vhdl-defines`, and `encoding` only (`Options::without_sv_keys`), so that the other keys don't change its compile keys, and one with such files also gets the derived or listed libraries as `--sv-library`.

Unknown keys and wrong types in the options tables are configuration errors at their keys or values; the rest of the file still loads.
The former list `options = ["-frelaxed"]` and the former `[run]` table are errors that give the new spelling, and nothing of them is applied.
`RuntimeOptions::check_run_options` checks each run key of `[options]` when the file is read, as riSim's hub does with `risim_run_options::validate_partial`; a key that it rejects is a configuration error and is left out, and a rejected `relaxed` doesn't make the analysis relaxed either.
`[toolchain] version` is read by the riSim launcher, which selects the toolchain by it (riSim's `doc/installation.md`); this crate accepts it without a warning and otherwise ignores it.
Unknown keys outside the options tables, including other keys in `[toolchain]`, are warnings.

A `ProjectSpec` built in code describes the same project, and can also set external libraries, a VHDL standard per library, and configurations, generics and simulation options per testbench or test. Pass it as `ProjectSource::Spec` instead of `ProjectSource::ConfigFile`.
Such a spec sets the run option `relaxed` next to `Options::relaxed` for relaxed elaboration, as reading `relaxed = true` does.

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

Everything a workspace generates goes to `<root>/risim-out/`: the extracted VUnit and OSVVM sources, compiled libraries, compile and test output, and the JSON state files.
`results.json` keeps the last result of each testcase (`ResultStore`): its outcome, times, and output file, the duration of its last completed run, and the seed of its run, which the first line of its `output.txt` also names; a run whose simulator didn't start has no seed.
A result of a run that passed or failed and wrote a wave file (the run option `wave`) keeps its path, `wave.<format>` next to `output.txt`, which `TestFinished` carries too.
A failed test's result also keeps a digest of its output (`digest` module): what ended the run, the report that stopped the simulation, with the instance path of its process and the text that the process wrote before it, the VUnit log entry behind VUnit's stop, the report counts per severity, the end time, and the number of output lines.
The digest comes from the run summary that risim-runner writes into `run_summary.json` next to `output.txt` (the run option `summary-path`, `runner::summary`; risim-runner's README § 5 has the contract), and from `output.txt` alone where the simulator wrote none, as after a crash or a kill.
A result of a run that passed or failed keeps the counts of its PSL directives and concurrent SystemVerilog assertions from the same summary (`store::AssertionResults`): the failures of each kind, the hits of every cover, also of one that never matched, and the paths of the assertions that were never exercised, which `TestFinished` carries too; a design without assertions, or a run without a summary, has none.
The store still reads the results of earlier versions, which have the counts as `psl`, without the paths of the assertions that were never exercised.
It also keeps the counts of the SystemVerilog constructs that the simulator skipped (`store::SkippedResults`), by kind and as the simulator's text, which `TestFinished` carries too; a run that skipped none has none.
A lock file keeps other processes from using the same directory at the same time, and `owner.json` names the process that holds it (`RuntimeOptions::lock_owner`).
A workspace whose `risim-out/` is deleted or replaced while it is open cancels its running operations and writes nothing more to it; its next operation locks the directory again and compiles everything (the `workspace` module documents the details).

Simulations share a budget of threads (`RuntimeOptions::threads`, resizable), and a simulate request can cap its own threads.
Each simulation takes a share of the free threads, up to the threads that it can use (`RuntimeOptions::max_threads_per_test`), and asks the `LeaseProvider` of the runtime for a lease of them, whose run options go over the run options of the configuration and the defaults, but not over the keys that every simulation sets; a test waiting for threads reports it as `TestThreads`.
The `threads` module documents the rules.

A lease can hold its simulator at the end of the simulation (`Lease::with_ended`), so that riSim's hub can keep an ended simulation alive for its waveform viewer.
The test then finishes with the exit status that the simulation reported, with its results complete, while the simulator lives on; the `LeaseProvider` adopts the simulator with the lease's guard and one thread of the budget (`LeaseProvider::adopt`, which by default terminates it), and the operation's other tests no longer wait for it.
Before a test of the same testcase recreates its output directory, the provider ends that simulator (`LeaseProvider::release_held`), and `ThreadBudget::waiters` tells it when tests wait for threads, which held simulators may keep.

A simulation runs `risim-runner run <options>`, with its options as one JSON object, whose keys are the long option names of `risim run` (riSim's `risim-run-options`).
The object has the keys that every simulation sets (`simulator::SIMULATION_KEYS`: the libraries, the top-level unit as the one element of `tops`, tagged `vhdl:` or `sv:`, the generics, of a module with `runner_cfg`, `output_path`, `tb_path`, and the parameters that it declares `parameter string NAME` as SystemVerilog string literals, the assertion options `assert-level` and `ieee-asserts` (`SimOptions::ieee_asserts`, `enable` by default), the GUI option, the testcase name, `seed`, which seeds SystemVerilog's `$random` and `$urandom` and the random generators of processes and objects, and follows from the run's seed as `get_seed(runner_cfg, "$random")` does, `summary-path`, the test's `run_summary.json`, and, if the run options have `wave`, `wave-path`, the test's `wave.<format>`), the run options of the configuration (`SimOptions::run_options`, such as the run keys `relaxed`, `opt-level`, `opt`, the snapshot keys, `unbuffered-reads`, `skipped-constructs`, `program-finish`, `sv-assertions`, `sv-evaluation-limits`, the budgets, and the wave keys of the `[options]` of `risim-config.toml`), and the defaults of the runtime that these don't set (`RuntimeOptions::run_defaults`, such as those that riSim's hub takes from its environment).
The run options go over the defaults by the layer rule of riSim's `risim-run-options` (`simulator::overlay_run_options`), and those of a test configuration over the project's by the same rule: a later layer's `opt-level` drops the `opt.*` keys of the earlier ones, and its `opt.<name>` the keys `opt.<name>.*`.
The run options of a `SimulationRequest` (`options`, such as the optimizations that riSim's GUI chooses) go over those of the configuration by the same rule.
A `SimulationRequest` also chooses the seed of its runs (`seed`, a `SeedChoice`): a given seed, or `Last`, the seed of the testcase's last result; without a choice, or for `Last` without a stored seed, a run takes the configuration's `seed` simulation option, else a new seed, and `Last` without a stored seed adds a note to the test's diagnostics.
Simulates whose requests have different run options or seeds don't merge, and a testcase that several requests with different run options or seeds match runs once, with those of the first, and a warning.
Run options that set a key of the simulation fail the test.
The runner names the format of the object in `--version` (`run options format N`); a runner that reads another format than `simulator::RUN_OPTIONS_FORMAT`, or names none, can't be used, and `Runtime::new` fails.

`Runtime::simulation_limit` returns the shared budget of threads as a `SimulationLimit`, so that a simulation that the application runs outside of a workspace, such as a standalone run of riSim's hub, waits for it like a testcase; `Runtime::leases` grants it its lease, and `process::run_to_file_held` runs a simulator that its lease may hold.

The compile set is what the testbenches need, and every SystemVerilog and Verilog file, since the scan's names don't find every dependency of a SystemVerilog file, such as packages through `$unit` and macros.
It also has the files of the PSL verification units that apply to it, although nothing depends on them (`Project::needed_files`): the units bound in their headers to an entity, or an architecture, of the compile set, unless every run sets `no-vunits`, the units that `vunits` of a run names, the `vmode default` of each library of the compile set, and what these need, such as the units that they inherit; the `use vunit` of a configuration makes its file depend on the units it names.
The parser finds the units in the text without its comments and without the text that conditional analysis excludes (`vhdl_parser`, `vhdl_conditional`), so a unit written in `-- psl` comments (`psl-comments`) is compiled only if its file is in the compile set for another reason.
The consecutive files of one library that need compiling are analyzed by one `risim analyze`, with the library's arguments and `--prune`, which prints its reports as JSON lines (`--message-format=json`); a library's batches wait for the libraries of its `--sv-library` arguments, which leave out a library with neither files to compile nor a precompiled archive, since it has nothing for SystemVerilog to find, and for the libraries of the project that the library clauses of its VHDL files name, since analysis needs their archives even when no reference makes a file depend on theirs, as for a component bound to a SystemVerilog module.
Each report goes to the file of its location, or, for one in an include file, to the file of the batch that includes it, while keeping its location; a file whose design units the call made obsolete is compiled again.
With `--prune`, a file removes the design units that it no longer defines; and since `risim analyze` keeps the design units of a file that no call names, a compile first prunes the compiled files that were deleted and left the project, with one `--prune` call per library, while a file that left the project but still exists keeps its design units.
A file is compiled again when its compile key changes, a hash of its contents, the contents of the files its includes found (or that they found none), the standard of a VHDL file, its library's arguments, the simulator, and the keys of its dependencies.
The SystemVerilog and Verilog files of a library with `compilation-unit = "library"` form one compile item, with one key: a change of one of them compiles all of them, in one call, in the order of collection.
A VHDL file of the library that uses a package of that compilation unit and whose package one of its files imports joins the item, since one call orders their design units.
A VHDL file that names a module (`entity lib.m`) or a SystemVerilog package (`use lib.p.all`, `lib.p.x`) of a library without a VHDL design unit of the name depends on the module's or package's file, matched by its spelling as `risim analyze` matches it, and a SystemVerilog file on the file of a VHDL package that it imports; so a change of a module's body compiles its VHDL users again, although `risim analyze` would keep them analyzed.
A SystemVerilog file that instantiates a VHDL entity doesn't depend on the entity's file, which its instance binds to at elaboration, as an instance of a module of another file doesn't, so a change of the entity's file compiles the SystemVerilog file again only if it imports a VHDL package of that file, as in upstream VUnit.
The compiled libraries are kept as long as the paths of both executables and the `--version` output of `risim-runner` are the same, which names the archive format.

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

- The unit tests and the `operations` integration tests need no simulator. The `operations` test binary doubles as a fake risim-runner. Its trial `real_risim_compiles_uart` compiles VUnit's UART example with the risim-runner named by `RISIM_RUNNER` and the analyzer (`risim`) named by `RISIM_ANALYZER`, and is skipped without either.
- The `acceptance` tests run VUnit's acceptance projects, VUnit's Verilog acceptance testbenches included, the test benches of the VUnit VHDL libraries, and a few fixtures of riSim's own with a real simulator.
  The trials `vhdl_lib_integer_64_bits_*` repeat the test benches that depend on the width of `INTEGER` with 64 bits.
  Most of them run as VHDL-2019, and those that expect log entries without a location as VHDL-2008.
  All of them are skipped unless `RISIM_RUNNER` names a risim-runner executable and `RISIM_ANALYZER` a `risim` executable.
  Testcases that fail on risim are listed per trial, with the reason:

  ```sh
  RISIM_RUNNER=/path/to/risim-runner RISIM_ANALYZER=/path/to/risim cargo test --test acceptance
  ```

  The runners get a free plan of their own: as many threads as logical cores (`RISIM_FREE_THREADS`), in a temporary slot directory (`RISIM_SLOT_DIR`), so that they neither queue for the free plan's 2 threads nor wait for or take the slots of other riSim processes on the machine.
  Only debug builds of risim-runner honor these variables; with a release build, the trials run 2 simulations at a time, shared with the machine, and may time out.

## License

The Rust code and VUnit's VHDL libraries are licensed under the [Mozilla Public License, v. 2.0](LICENSE.rst). OSVVM (`vunit/vhdl/osvvm`) is redistributed under the Apache License, v. 2.0; see [`LICENSE.rst`](LICENSE.rst).

VUnit is © 2014-2026 Lars Asplund and contributors. OSVVM is © SynthWorks Design Inc.
