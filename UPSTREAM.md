<!--
This Source Code Form is subject to the terms of the Mozilla Public
License, v. 2.0. If a copy of the MPL was not distributed with this file,
You can obtain one at http://mozilla.org/MPL/2.0/.
-->

# Upstream sync

*Upstream* is the original [VUnit](https://github.com/VUnit/vunit), of which this repository is a fork.
The VHDL and Verilog trees (`vunit/vhdl` and `vunit/verilog`) match upstream commit `5d6ff35471fcd9e1441aadbc4717358c6b558984` (`fix(docs): sort release notes by version`, 2026-11-16), apart from the following changes.

## Changes to VUnit's sources

Keep these changes on later syncs.
A change can be dropped once upstream has an equivalent one.

### OSVVM

Upstream has removed the OSVVM submodule in favor of its separate `vunit-osvvm` package (`b8da9ecf`).
The fork keeps it, because it embeds the OSVVM files in its built-in libraries (`build.rs`, `builtins.rs`):

- The submodule `vunit/vhdl/osvvm` is at OSVVM 2023.04 (`2104430dbbd2c7c1fff2ee02e1996944c59b62c2`).
- `.gitmodules` has its entry, with the URL `https://github.com/OSVVM/OSVVM`.
  Upstream used the relative URL `../../OSVVM/OSVVM.git`; commit `2ad0add1c51798c4c7d117e585125221ea337ff7` changed it.
- `LICENSE.rst` has a paragraph on OSVVM.

The selection of the OSVVM files in `builtins.rs` is a port of `_add_osvvm` in `vunit/builtins.py` as it was before `b8da9ecf`.

### Testbenches of the verification components

Six testcases in `tb_axi_read_slave.vhd`, `tb_axi_write_slave.vhd`, and `tb_axi_stream_protocol_checker.vhd` depended on the order in which the simulator resumes processes, which the standard leaves open (LRM 14.7.5.3).
They called `check_only_log` in the same delta cycle in which a process of the verification component logs the expected item to the mocked logger.
Now they first wait one delta cycle for the item with `wait until mock_queue_length > 0 for 0 ns;`, as similar testcases of the AXI slaves already did.
They still fail if nothing is logged.

In `tb_axi_stream.vhd`, the function `to_sl` is now declared impure.
It calls `check_failed`, which calls impure functions, and a pure function must not be a parent of an impure one (LRM 4.3).

### Display handler of the logging library

In `vunit/vhdl/logging/src/log_handler_pkg-body.vhd`, the constant `p_display_handler`, its comment, and the function `display_handler` are now after the body of `set_format`.
The initial value of the constant calls `new_log_handler`, which calls `set_format`.
Upstream declares the constant before the body of `set_format`, so this body isn't elaborated yet at the time of the call.
That is an error (LRM 14.4.2.1), which riSim only accepts with `--relaxed`.
The move doesn't change any value, because `set_format` only reads constants that are declared before it.

### 64-bit `INTEGER`

By default, riSim has a 64-bit `INTEGER` with VHDL-2019, but upstream assumes 32 bits.
The fork supports both widths.
With 32 bits, all results, encodings, and files are the same as with upstream.
The changes are:

- **Encoding** (`codec*.vhd` and `codec_builder*.vhd` in `data_types/src`): `integer_code_length` is 4 or 8 bytes, depending on `integer'high`, and the array header has the length `array_header_code_length` instead of 9.
  Queues, dictionaries, and `com` messages use this encoding.
- **`integer_array_pkg`:** `bit_width` can be up to 64 for signed and 63 for unsigned arrays.
  Its default is the width of `INTEGER`, so a word of a default array has 8 bytes with 64 bits, and 4 with 32 bits.
  This also applies to raw files and to the memory model.
  A raw file doesn't contain its width, so to exchange it between simulations with different widths of `INTEGER`, both must pass the same `bit_width`.
- **`memory_pkg` and `memory_utils_pkg`:** `bytes_per_word` can be up to 8, but the default is still 4.
  An integer in the 32-bit range that doesn't fit in the word loses its upper bytes with both widths, as in upstream, so that a project can change the width without changing its results.
  If an integer outside of the 32-bit range doesn't fit, this is a failure, and nothing is written.
- **Testbenches** of `data_types`, `com`, `random`, and `verification_components`: they have new cases at the limits of both widths, and no longer expect 32 bits.
  `tb_com_deprecated.vhd` received string messages as `msg_t`, which decodes them as a queue reference and only worked by chance.
  It now uses `message_ptr_t`.

When you sync, check new code from upstream for the assumption of 32 bits.
New VHDL code must also be valid for simulators with a 32-bit `INTEGER`, so it can't contain larger literals.

## Sync procedure

1. Merge upstream `master` into the fork.
2. Take `vunit/vhdl/**` and `vunit/verilog/**` from upstream, including their unused `run.py` and `tools/*.py` files, but keep the [changes](#changes-to-vunits-sources) above.
3. Resolve conflicts on deleted files by keeping the deletion.
   This applies to the Python package outside `vunit/vhdl` and `vunit/verilog`, the Python tests, `docs/`, `examples/`, `tools/`, `setup.py`, `pyproject.toml`, and the Python workflows.
   Keep this fork's `README.md`, `.gitignore`, and `.github/workflows/ci.yml`.

   Files that upstream adds outside `vunit/vhdl` and `vunit/verilog` don't cause conflicts, and git's directory rename detection may move them, for example from `tests/unit/` to the root.
   Delete them too, wherever they are.

   Merges keep the OSVVM submodule, `.gitmodules`, and the OSVVM paragraph of `LICENSE.rst`, unless upstream changes these paths again.
   If a merge changes `LICENSE.rst`, keep upstream's changes together with the OSVVM paragraph.
   If it deletes `.gitmodules` or the gitlink, restore them:

   ```bash
   git checkout HEAD -- .gitmodules
   git update-index --add --cacheinfo 160000,2104430dbbd2c7c1fff2ee02e1996944c59b62c2,vunit/vhdl/osvvm
   ```
4. Review `git diff <recorded>..<new> -- vunit/*.py vunit/**/*.py` for logic to port, using the [mapping](#module-mapping) below.
   Also review the changes to `vunit/vhdl/*/run.py` and `tests/acceptance/test_artificial.py`, and update their translations in `tests/acceptance/`.
5. Run the acceptance tests with `RISIM_RUNNER` and `RISIM_ANALYZER` set, and update the expected failures and the deviations of riSim in the tests.
6. Update the recorded commit in this file.

## Tests

The `acceptance` test target contains two ports from upstream: the tests in VUnit's `tests/acceptance` (the artificial VHDL and Verilog testbenches, and the package body dependency test), and the `run.py` of every VUnit VHDL library with a test directory.

It leaves out what needs unsupported features: `add_package`, `scan_tests_from_file`, test history, the check and location preprocessors, com codec generation, and the testbenches that `run.py` generates with Python.

The expected outcomes are those of VUnit (for the Verilog testbenches, those of `test_artificial_verilog`), adapted to the deviations below.
`tests/acceptance/vhdl_libraries.rs` lists the tests that only fail because every test runs in a simulation of its own.

## Module mapping

The paths are relative to the upstream `vunit/` Python package.

| Module             | Ported from                                                         | Responsibility                                                                                            |
| ------------------ | ------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------- |
| `config`           | — (new)                                                             | `risim-config.toml` → `ProjectSpec`, with spans for diagnostics                                           |
| `spec`             | `ui/__init__.py`, `ui/library.py`, `ui/testbench.py` (setters only) | Programmatic `ProjectSpec` (libraries, options, configurations, features)                                 |
| `library_name`     | — (new)                                                             | Validation and comparison of library names, names of the archive files                                    |
| `sources`          | `ui/common.py` (globs), `ostools.py` (file reading), `cached.py`    | Glob expansion, file kinds, content hashing, parse cache, SystemVerilog scan cache                        |
| `vhdl_parser`      | `vhdl_parser.py`                                                    | Regex-based extraction of design units, references, and generics                                          |
| `vhdl_conditional` | — (new)                                                             | Conditional analysis: blanks out directives and excluded text before the parser                           |
| `vhdl_standard`    | `vhdl_standard.py`                                                  | `VhdlStandard` and file-name tags (`2008p`, `93m`, …)                                                     |
| `verilog_parser`   | `parsing/verilog/*`, `parsing/tokenizer.py`                         | Token-level preprocessing and scanning of SystemVerilog design elements, imports, instances, and includes |
| `project`          | `project.py`, `library.py`, `source_file.py`, `design_unit.py`      | Libraries, source files, design units, dependency extraction                                              |
| `dependency_graph` | `dependency_graph.py`                                               | Graph, topological sorting, dependents and dependencies, cycle reporting                                  |
| `builtins`         | `builtins.py`                                                       | Selection of the VHDL files of VUnit and OSVVM, and of VUnit's SystemVerilog package                      |
| `discovery`        | `test/bench.py`, `test/bench_list.py`, `test/list.py`               | Testbenches, tests, attributes, pragmas, locations                                                        |
| `configuration`    | `configuration.py`                                                  | Configurations (generics, simulation options, attributes, VHDL configuration name)                        |
| `pattern`          | `fnmatch` usage in `ui/__init__.py`                                 | Testcase pattern matching                                                                                 |
| `simulator`        | `sim_if/__init__.py`, `sim_if/ghdl.py`                              | Command lines of `risim` and `risim-runner`, version and run options format of `risim-runner`             |
| `compile`          | `sim_if/__init__.py` (`compile_source_files`), `project.py`         | Compile set, recompile decision, library scheduling, cancellation                                         |
| `runner`           | `test/suites.py`, `test/runner.py`, `ui/__init__.py` (output paths) | `runner_cfg`, seed, output directories, `vunit_results` parsing, outcomes, run summary                    |
| `digest`           | — (new)                                                             | Digest of a failed testcase, from the run summary and the output                                          |
| `diagnostics`      | — (new)                                                             | `Diagnostic` type, parsing of the JSON reports of `risim analyze`                                         |
| `process`          | — (new)                                                             | Spawning, output capture, process-tree termination                                                        |
| `store`            | `database.py`, `hashing.py` (replaced)                              | `risim-out/` layout, JSON state files, atomic writes, lock                                                |
| `watch`            | — (new)                                                             | `notify` watcher, debouncing, change classification                                                       |
| `workspace`        | — (new)                                                             | Per-workspace actor: state, request merging, operations, events                                           |
| `runtime`          | — (new)                                                             | Limits that all workspaces share, risim-runner detection                                                  |
| `threads`          | — (new)                                                             | Thread budget, shares, thread cap of an operation, leases, held runners                                   |

## Intentional deviations

This list describes the deviations that are visible to users, or that concern several modules.
The comments of the modules list further ones, especially those of `project`, `vhdl_parser`, and the submodules of `verilog_parser`.

### Features that don't exist

- Test history, xUnit and JUnit reports, and an elaborate-only mode.
- The hooks `pre_config` and `post_check`.
- The option `repeat` for the seed.
  Instead, a request can choose the seed `last`, which is the seed of the testcase's last result.
- The attribute `run_all_in_same_sim`, which is ignored: every test runs in a simulation of its own.
- The path of the run script in `runner_cfg`, so `run_script_path(runner_cfg)` is empty.
- The generation of com codecs.
  The VHDL parser therefore skips enumeration, record, and array types, which VUnit only uses for this.

### Project and libraries

- A project is described by a `risim-config.toml` or a `ProjectSpec` instead of a `run.py`.
- Test configurations are declarative.
  Each `TestConfigSpec` first sets its generics, simulation options, and VHDL configuration in all configurations of its target.
  Then it adds its own configurations as copies of the target's default configuration.
- The standard of a VHDL file can come from its pattern in `files`.
  A library can contain files of both supported standards.
- The include directories and macros of SystemVerilog and Verilog files are options of the project or of a library, because `risim analyze` takes them per call.
  In upstream, they are arguments of `add_source_file`.
- A library name must be a VHDL identifier.
  Basic identifiers are compared case-insensitively, and the name `work` is an error.
- The files of a user library named `vunit_lib` are added to the VUnit library, as with `ui.library("vunit_lib").add_source_files(…)`.
  A precompiled library can't have this name.
- A user library named `osvvm` replaces the built-in OSVVM library, with a warning.
- com is always added from VHDL-2008 on.
  With older standards, it is left out without an error.
- VUnit's SystemVerilog package and include directory are added automatically if the project has SystemVerilog or Verilog files, without a call of `add_verilog_builtins`.
- In file patterns, `*` also matches hidden files, and `risim-out/` and `.git/` directories are never searched.
- The extension of a file determines its kind (`sources::FileKind`).
  Upstream adds all Verilog extensions as sources, but here, `.svh` and `.vh` files are only read where another file includes them.
  Encrypted files, Verilog-AMS files, and files with an unknown extension are skipped with a warning.

### Dependencies

- The VHDL parser evaluates the directives of the conditional analysis (`` `if BOARD = "arty" then ``), and ignores the excluded text.
  Upstream finds the design units and tests of every branch.
- The VHDL parser finds PSL verification units, their bindings and inherit specifications, and the `use vunit` of configurations, which upstream doesn't know.
- The VHDL parser takes a selected name `lib.pkg.x` outside a use clause as a reference to the package.
  Upstream misses it, even in projects with only VHDL files.
- VHDL files depend on the SystemVerilog modules and packages that they name, and SystemVerilog files on the VHDL packages that they import.
  Upstream doesn't know these dependencies.
- If no entity matches a component instantiation in VHDL, the file depends on the SystemVerilog modules to which the component can be bound.
- The SystemVerilog and Verilog files of a library find packages and definitions only in the library itself and in its SystemVerilog dependencies (see the `project` module).
  In upstream, an instance depends on a definition of its name in any library.
- Libraries can't depend on each other in a cycle through these SystemVerilog dependencies, or through VHDL files that name SystemVerilog units, because riSim can't load such libraries.
- An ambiguous direct entity instantiation is an error in the instantiating file, and doesn't abort.
- Dependency cycles between files are only reported if they involve files of the compile set.

The scanner of SystemVerilog and Verilog files follows the standard more closely than upstream's.
For example, it finds interfaces, programs, and primitives, reads Verilog files with the keywords of IEEE 1364-2005, and searches included files in the directory of the including file first.
The comments of `verilog_parser/preprocessor.rs` and `verilog_parser/parser.rs` list all differences.

### Compiling

- riSim supports only VHDL-2008 and VHDL-2019.
  Other standards are an error only if a file of the compile set or its library uses them.
- Compile keys, which are hashes, replace the timestamps for the decision what to compile again.
  The key of a file includes the contents of the files that it includes.
  It also records if an include file wasn't found, so that creating the file has an effect.
- Independent libraries compile in parallel, and a failure doesn't stop the compilation of unrelated files.
- Consecutive files of a library are analyzed by one process.
- Files that are independent of each other compile in the order in which they were added; VUnit sorts them by path.
- With `compilation-unit = "library"`, all SystemVerilog and Verilog files of a library are compiled together.
- The compile set also contains files that nothing depends on, and that upstream's `--minimal` therefore misses:
  - the files with the VHDL configurations that the test runs elaborate
  - the files of the PSL verification units that apply to the design
  - all SystemVerilog and Verilog files, because the scanner can't find all of their dependencies
- Warnings and notes in the files of VUnit and OSVVM are dropped, but not errors.
- If a compile fails without an error message that can be parsed, the output of the compiler becomes an error diagnostic, even if there were warnings.
- The directory and the archive of a library have an escaped form of its name (see the `library_name` module).

### Testbenches and testcases

- Duplicate tests, invalid attributes, and a testbench without an architecture or with several ones only disable the affected testbench.
  Upstream aborts.
  An invalid configuration, for example one with a duplicate or empty name, is skipped alone.
- An interface or a program with a `runner_cfg` parameter causes a warning, because only modules can be testbenches.
- A module testbench is an error if an entity testbench of its library has the same name, regardless of case, because testcase names and patterns couldn't tell them apart.
- A VHDL configuration for a module testbench is ignored, with a warning.
- Testcase names keep the case of the entity declaration, whereas VUnit converts entity names to lowercase.
- Test names that differ only in case cause a warning, because testcase patterns are case-insensitive on all platforms.
  In upstream, this is so only on Windows, because of Python's `fnmatch`.
- The names of generics and parameters are compared case-insensitively.
  If a configuration sets one that the testbench doesn't declare, there is a warning, and the value is ignored.
- The attribute `fail_on_warning` of a configuration only affects this configuration, and not the whole testbench.

### Simulating

- A configuration sets riSim's run options (`SimOptions::run_options`) instead of simulator flags such as `ghdl.sim_flags`.
  It can't set the keys that every simulation sets itself (`SIMULATION_KEYS`).
  In GUI mode, it must not set `pause-after` or `websocket: disable` either, because the runner rejects them for a paused simulation.
- The run option `seed` seeds SystemVerilog's `$random` and `$urandom`, and the random generators of processes and objects.
  Its value is that of `get_seed(runner_cfg, "$random")`, so it follows from the seed of the run.
- For a module, `runner_cfg`, `output_path`, `tb_path`, and all parameters declared as `parameter string NAME` are passed as SystemVerilog string literals, so string values can be written without quotes, as in existing `run.py` files.
  The values of all other parameters must be SystemVerilog expressions.
- `vhdl_assert_stop_level` also applies to SystemVerilog.
  Its default is `error`, so a failed check of VUnit's macros, which call `$error`, stops the run.
  With `fail_on_warning`, `$warning` does too.
- A test that never started counts as failed, and not as skipped.
- A test that was canceled before it started keeps its previous result.
- Tests start in the order of their names.
- If riSim's hub holds the simulator at the end of a simulation for a waveform viewer, the test finishes when the simulation ends, and not when the simulator exits.
- The working directory of compile and simulation processes is the workspace root.
