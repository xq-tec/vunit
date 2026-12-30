<!--
This Source Code Form is subject to the terms of the Mozilla Public
License, v. 2.0. If a copy of the MPL was not distributed with this file,
You can obtain one at http://mozilla.org/MPL/2.0/.
-->

# Upstream sync

The VHDL and Verilog trees match upstream VUnit commit `5d6ff35471fcd9e1441aadbc4717358c6b558984` (`fix(docs): sort release notes by version`, 2026-11-16).

The fork adds `2ad0add1c51798c4c7d117e585125221ea337ff7`, which rewrites the OSVVM submodule URL from the relative `../../OSVVM/OSVVM.git` to `https://github.com/OSVVM/OSVVM`. Keep that URL on later syncs.

Upstream has removed OSVVM as a submodule in favor of its separate `vunit-osvvm` package (`b8da9ecf`).
The fork embeds OSVVM in its builtins (`build.rs`, `builtins.rs`), so it keeps the submodule `vunit/vhdl/osvvm` at OSVVM 2023.04 (`2104430dbbd2c7c1fff2ee02e1996944c59b62c2`), its entry in `.gitmodules`, and the OSVVM paragraph of `LICENSE.rst`.
The selection of the OSVVM files in `builtins.rs` ports `_add_osvvm` of `vunit/builtins.py` as it was before `b8da9ecf`.

The fork also fixes seven testcases of `vunit/vhdl/verification_components/test` (`tb_axi_read_slave.vhd`, `tb_axi_write_slave.vhd`, `tb_axi_stream_protocol_checker.vhd`). Each called `check_only_log` in the same delta cycle in which a process of the verification component logs the expected item to the mocked logger, so it passed only when the simulator resumed that process first (§ 14.7.5.3 leaves the order open). They now wait one delta cycle for the item first (`wait until mock_queue_length > 0 for 0 ns;`), like their sibling testcases, and still fail when nothing is logged. Keep these fixes on later syncs until upstream has them.
It also declares the function `to_sl` of `tb_axi_stream.vhd` impure: it calls `check_failed`, which calls impure functions, so as a pure function it would be their parent (§ 4.3).
Keep this fix on later syncs until upstream has it.

The fork moves the display handler of `vunit/vhdl/logging/src/log_handler_pkg-body.vhd` (its comment, the constant `p_display_handler`, and the function `display_handler`) after the body of `set_format`.
The constant's initial value calls `new_log_handler`, which calls `set_format`, whose body follows the constant upstream: a call of a subprogram before its body is elaborated (§ 14.4.2.1), which riSim rejects without `--relaxed`.
`set_format` reads only constants declared before it, so the move changes no value.
Keep the move on later syncs until upstream has it.

The fork patches VUnit's VHDL for a 64-bit `INTEGER`, which riSim has by default with VHDL-2019; upstream assumes 32 bits.
With 32 bits, results, encodings, and files are those of upstream.
Keep the patch on later syncs until upstream supports 64 bits, and check new code of upstream for the same assumptions:

- **Encoding** (`codec*.vhd` and `codec_builder*.vhd` of `data_types/src`): `integer_code_length` is 4 or 8 bytes, depending on `integer'high`, and the array header has the length `array_header_code_length` instead of 9.
  Queues, dictionaries, and `com` messages use this encoding.
- **`integer_array_pkg`:** `bit_width` can be up to 64 signed and 63 unsigned, and by default it is the width of `INTEGER`.
  So a default array takes 8 bytes per word with 64 bits, and 4 with 32 bits, in raw files and in the memory model.
  A raw file doesn't record its width: to exchange it between the two widths of `INTEGER`, pass the same `bit_width` on both sides.
- **`memory_pkg` and `memory_utils_pkg`:** `bytes_per_word` can be up to 8, and is still 4 by default.
  An integer in the 32-bit range that doesn't fit in the word loses its upper bytes with both widths, as in upstream, so that a project can switch the width without changing its results.
  An integer beyond that range that doesn't fit is a failure, and nothing is written.
- **Testbenches** (`data_types`, `com`, `random`, and `verification_components`): cases at the limits of both widths, and expectations that depended on 32 bits.
  `tb_com_deprecated.vhd` received string messages as `msg_t`, which decodes them as a queue reference and only worked by chance; it now uses `message_ptr_t`.

New VHDL code must also be valid for simulators with a 32-bit `INTEGER`, so it can't contain larger literals.

## Sync procedure

1. Merge upstream `master` into the fork.
2. Keep `vunit/vhdl/**` and `vunit/verilog/**` from upstream, including their unused `run.py` and `tools/*.py` files, except for the testbench fixes, the order of `log_handler_pkg-body.vhd`, the patch for a 64-bit `INTEGER`, and the OSVVM submodule above.
3. Resolve conflicts on deleted files (the Python package outside `vunit/vhdl` and `vunit/verilog`, the Python tests, `docs/`, `examples/`, `tools/`, `setup.py`, `pyproject.toml` and the Python workflows) by keeping the deletion. Keep this fork's `README.md`, `.gitignore` and `.github/workflows/ci.yml`.
   Files that upstream adds outside `vunit/vhdl` and `vunit/verilog` don't conflict, or are moved by git's directory rename detection (for example from `tests/unit/` to the root), so delete them too, wherever they land.
   Keep the OSVVM submodule, `.gitmodules`, and the OSVVM paragraph of `LICENSE.rst` (see above).
   Since the merge of `b8da9ecf`, merges keep them unless upstream changes these paths again.
   If a merge changes `LICENSE.rst`, keep upstream's changes together with the OSVVM paragraph; if it deletes `.gitmodules` or the gitlink, restore them:

   ```bash
   git checkout HEAD -- .gitmodules
   git update-index --add --cacheinfo 160000,2104430dbbd2c7c1fff2ee02e1996944c59b62c2,vunit/vhdl/osvvm
   ```
4. Review `git diff <recorded>..<new> -- vunit/*.py vunit/**/*.py` for logic to port, using the mapping below. Review the changes to `vunit/vhdl/*/run.py` and `tests/acceptance/test_artificial.py` too, and update their translations in `tests/acceptance/`.
5. Run the acceptance tests with `RISIM_RUNNER` and `RISIM_ANALYZER` set, and update the expected failures and the risim deviations.
6. Update the recorded commit in this file.

## Tests

The `acceptance` test target ports VUnit's `tests/acceptance` (the artificial VHDL and Verilog testbenches and the package body dependency test) and the `run.py` of every VUnit VHDL library with a test directory.
It leaves out what needs unsupported features: `add_package`, `scan_tests_from_file`, test history, the check and location preprocessors, com codec generation, and the testbenches that `run.py` generates with Python.
The expected outcomes follow VUnit (for the Verilog testbenches, `test_artificial_verilog`), adapted to the deviations below; `tests/acceptance/vhdl_libraries.rs` lists the tests that fail only because every test runs in its own simulation.

## Module mapping

Rust modules are added as the frontend is implemented. Paths are relative to the upstream `vunit/` Python package unless noted.

| Module             | Ported from                                                         | Responsibility                                                                                 |
| ------------------ | ------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| `config`           | — (new)                                                             | `risim-config.toml` → `ProjectSpec`, with spans for diagnostics                                |
| `spec`             | `ui/__init__.py`, `ui/library.py`, `ui/testbench.py` (setters only) | Programmatic `ProjectSpec` (libraries, options, configurations, features)                      |
| `sources`          | `ui/common.py` (globs), `ostools.py` (file reading), `cached.py`    | Glob expansion, file kinds, content hashing, parse cache, SystemVerilog scan cache             |
| `vhdl_parser`      | `vhdl_parser.py`                                                    | Regex-based design-unit/reference/generic extraction                                           |
| `vhdl_conditional` | — (new)                                                             | Conditional analysis: blanks out directives and excluded text before the parser                |
| `vhdl_standard`    | `vhdl_standard.py`                                                  | `VhdlStandard` and file-name tags (`2008p`, `93m`, …)                                          |
| `project`          | `project.py`, `library.py`, `source_file.py`, `design_unit.py`      | Libraries, source files, design units, dependency extraction                                   |
| `dependency_graph` | `dependency_graph.py`                                               | Graph, toposort, dependents/dependencies, cycle reporting                                      |
| `builtins`         | `builtins.py`                                                       | Selection of VUnit/OSVVM VHDL files and the Verilog builtins from the generated table          |
| `discovery`        | `test/bench.py`, `test/bench_list.py`, `test/list.py`               | Testbenches, tests, attributes, pragmas, locations                                             |
| `configuration`    | `configuration.py`                                                  | Configurations (generics, sim options, attributes, VHDL configuration name)                    |
| `pattern`          | `fnmatch` usage in `ui/__init__.py`                                 | Testcase pattern matching                                                                      |
| `simulator`        | `sim_if/__init__.py`, `sim_if/ghdl.py`, `sim_if/risim_ghdl.py` (\*) | risim-runner command lines and version                                                         |
| `compile`          | `sim_if/__init__.py` (`compile_source_files`), `project.py`         | Compile set, recompile decision, library scheduling, cancellation                              |
| `runner`           | `test/suites.py`, `test/runner.py`, `ui/__init__.py` (output paths) | `runner_cfg`, seed, output directories, `vunit_results` parsing, outcomes                      |
| `diagnostics`      | — (new)                                                             | `Diagnostic` type, parsing of the JSON reports of `risim analyze`                              |
| `process`          | — (new)                                                             | Spawning, output capture, process-tree termination                                             |
| `store`            | `database.py`, `hashing.py` (replaced)                              | `risim-out/` layout, JSON state files, atomic writes, lock                                     |
| `watch`            | — (new)                                                             | `notify` watcher, debouncing, change classification                                            |
| `workspace`        | — (new)                                                             | Per-workspace actor: state, request merging, operations, events                                |
| `runtime`          | — (new)                                                             | Shared limits, risim-runner detection across workspaces                                        |
| `threads`          | — (new)                                                             | Thread budget, shares, operation thread cap, leases, held simulators                           |
| `verilog_parser`   | `parsing/verilog/*`, `parsing/tokenizer.py`                         | Token-level preprocessing and scanning of SV design elements, imports, instances, and includes |

(\*) Only on the fork's `risim` branch, which held the Python risim-ghdl support.

## Intentional deviations

- Every test runs in its own simulation (`run_all_in_same_sim` is ignored).
- No test history; no seed `repeat`, but `last` (the seed of the testcase's last result) on a request; no xUnit/JUnit reports; no elaborate-only mode; no `pre_config`/`post_check` hooks.
- A test that never started counts as failed (VUnit: skipped).
- A simulation whose lease holds its simulator at the end (riSim's hub, for a waveform viewer) finishes when the simulator reports the end of the simulation, not when it exits; the simulator passes to the lease provider.
- `runner_cfg` has no `run script path`, so `run_script_path(runner_cfg)` is empty. Simulations start in testcase name order. A test cancelled before it started keeps its previous result.
- The compile set includes the files declaring the VHDL configurations the test runs elaborate. VUnit's `--minimal` compiles only the testbench files and their dependencies, which misses them.
- The VHDL parser finds PSL verification units (`vunit`, `vprop`, `vmode`), their bindings and inherit specifications, and the `use vunit` of configurations, which upstream doesn't know.
  The compile set includes the files of the verification units bound to its design units (unless every run sets `no-vunits`), of those that the run option `vunits` names, and of the default `vmode` of its libraries, although nothing depends on them; a verification unit depends on its binding's entity and architectures, the units it inherits, and its library's default `vmode`.
- Recompilation uses compile keys instead of timestamps. Independent libraries compile in parallel and continue after unrelated failures.
- Duplicate tests, invalid attributes, and testbenches with no or several architectures disable only the affected testbench instead of aborting. Configuration errors (duplicate or empty names, invalid attributes) skip only that configuration.
- riSim analyses with its CLI (`risim analyze`) and simulates with its runner (`risim-runner run`); of VHDL, it supports VHDL-2008, and in builds with debug assertions VHDL-2019.
  The runner takes the options of a simulation as one JSON object; instead of the simulator flags of VUnit (`ghdl.elab_flags`, `ghdl.sim_flags`), a configuration sets run options, keys of that object (`SimOptions::run_options`), over those of the project by the layer rule of riSim's `risim-run-options`; `[options]` of `risim-config.toml` sets `relaxed`, `opt-level`, `opt`, the snapshot keys, `unbuffered-reads`, `skipped-constructs`, `program-finish`, `sv-assertions`, `sv-evaluation-limits`, `vunits`, `no-vunits`, the budgets `timeout`, `max-time`, and `max-deltas`, `max-stack-size`, `max-call-depth`, `max-solver-steps`, and the wave keys `wave`, `wave-signals`, and `wave-depth`; a run with `wave` writes `wave.<format>` into its output directory, which its result names.
  Run options can't set the keys that every simulation sets (`SIMULATION_KEYS`), among them `paused`, which GUI mode sets; with GUI mode, they must not set `pause-after` or `websocket: disable` either, which the runner rejects.
  Among those keys is `seed`, which seeds SystemVerilog's `$random` and `$urandom` and the random generators of processes and objects, and which riSim derives from the run's seed as `get_seed(runner_cfg, "$random")` does (the low 32 bits).
  The consecutive files of one library that need compiling are analysed by one process.
- The directives of the conditional analysis (`` `if BOARD = "arty" then ``) decide which design units and tests a file has; upstream finds those of every branch.
- The standard of a file can come from its pattern in `files`, and files of both standards in a library compile in one call.
- Testcase patterns are case-insensitive on all platforms (Python's `fnmatch` is case-insensitive only on Windows).
- Compile and simulation processes run with the workspace root as working directory.
- Files that are independent of each other compile in the order they were added. VUnit sorts them by path. Both orders respect the dependencies.
- An ambiguous direct entity instantiation is an error for the instantiating file instead of aborting. Dependency cycles are reported only when they involve files that a testbench needs.
- Unsupported standards are checked among the VHDL files to compile, not among all files of the project.
- Compiler warnings and notes in the files of VUnit and OSVVM themselves are dropped; errors are kept.
- A compile that fails without a parsable error message gets an error diagnostic with the compiler output, even if it printed parsable warnings.
- Library directories are `risim-out/libraries/<lowercase library name>`, each with the archive `<lowercase library name>.hlib`.
- The VHDL parser skips enumeration, record and array types, which VUnit only uses for com codec generation. Word boundaries (`\b`) only treat ASCII characters as word characters.
- The VHDL parser keeps the spelling of the referenced units' names and of package declarations, and finds component declarations, since riSim matches SystemVerilog names by their case.
  It also takes a selected name `lib.pkg.x` outside a use clause, whose `lib` is a library of the file's library clauses or `work`, as a reference to `lib.pkg`, which upstream misses; such a name of a VHDL package makes the file depend on it in pure VHDL too.
- The files of a user library named `vunit_lib` are added to the VUnit library, like `ui.library("vunit_lib").add_source_files(…)`; a precompiled library can't be named `vunit_lib`. A user library named `osvvm` replaces the builtin OSVVM library, with a warning. Library names, including `work`, are compared case-insensitively.
- The scanner of SystemVerilog and Verilog files (`verilog_parser`) has no parse cache of its own: `sources::SvScanCache` keeps its results in memory only (not in `parse_cache.json`), and reuses a scan while the file, its options, and every file that its includes tried to read are unchanged, as upstream's `_lookup_parse_cache` checks.
  The scanner deviates from `parsing/verilog/*` in these points:
  - A quoted `` `include `` searches the directory of the including file first, then the include directories, as hydrolyze does; upstream searches the directory of the top file, then the include directories.
  - Interfaces, programs, primitives, and `macromodule` are definitions too.
  - Upstream uses one keyword set for all files; the scanner has a second one (`KeywordSet::Verilog1364`), with the keywords of IEEE 1364-2005, for Verilog files (`.v`, `.vo`) and `keywords = "1364-…"`, in which SystemVerilog-only keywords such as `package`, `import`, and `interface` are identifiers.
  - The scan returns the macros at the end of the file, so that a library that is one compilation unit (`compilation-unit = "library"`) carries them into its next file.
  - `` `resetall `` doesn't undefine macros (IEEE 1800 22.3), a default of a formal argument may have several tokens and white space around `=` or be empty, and an empty actual argument takes the default (IEEE 1800 22.5.1).
  - `` `ifdef ``, `` `ifndef ``, and `` `elsif `` also take an expression in parentheses, such as `` `ifdef (A && !B) `` (IEEE 1800-2023 22.6).
  - `import a::x, b::y;` imports `b` too, a package reference `p::x` right after an identifier is found, `name.modport port` is an instance of `name`, and the name of a parameter is the last identifier before its default, not the type in `parameter int unsigned N`.
  - A few inputs on which upstream raises an uncaught exception are skipped instead, and macro expansions and includes stop at nesting and token limits.
- The include directories and macros of SystemVerilog and Verilog files are options of the project or of a library (`include-dirs` and `defines` of `[options]` and `[libraries.NAME.options]`), not of each file (`add_source_file(…, include_dirs=…, defines=…)`), since `risim analyze` takes them per call.
- File kinds come from one table of extensions, a copy of hydrolyze's that riSim's tests check against it (`sources::FileKind`): `.sv` (SystemVerilog), `.v` and `.vo` (Verilog) are sources; `.svh` and `.vh` are include files, which a pattern may match without a warning; `.svp`, `.vp` (encrypted), and `.vams` (Verilog-AMS) are skipped with a warning that names the reason.
  Upstream adds every Verilog extension as a source.
- The libraries that a library's SystemVerilog files search for packages and definitions are derived from the packages they import or refer to, SystemVerilog packages or else VHDL packages of the exact spelling, and the interfaces they use, in other libraries, and from the definitions and entities they instantiate that exactly one other library defines, or else from the VHDL configurations, in the order of their first use, with `vunit_lib` last; `sv-libraries` of `[libraries.NAME.options]` replaces the derived list.
  They become `--sv-library` arguments of `risim analyze`, and libraries that depend on each other in a cycle, also through VHDL files that name SystemVerilog units of another library, are a project error, since riSim can't load them.
  Upstream has no such list, since its simulators resolve these names across all libraries.
  For the same reason, upstream makes an instance depend on a definition of its name in any library; here, the instance depends only on the definitions, entities, and configurations in its library and the libraries of the list, which binding searches.
- The Verilog builtins (`vunit_pkg.sv` in `vunit_lib`, and the `verilog/include` directory before the include directories of each library with SystemVerilog or Verilog files) are added only when the project has such files, rather than by a call to `add_verilog_builtins`.
- A SystemVerilog or Verilog testbench is a module or `macromodule` with a `runner_cfg` parameter, as upstream's `tb_filter` decides; an interface or program with one gets a warning that only modules are testbenches.
  A module whose name equals that of an entity testbench of its library case-insensitively, which testcase names and patterns can't tell apart, is an error at the module, which isn't run.
  A VHDL configuration set on a module testbench is a warning and is ignored.
- Its tests are scanned in its own file only, as upstream does: `` `TEST_CASE("name") `` and `` `TEST_SUITE `` in the source with comments blanked (`VERILOG_REMOVE_COMMENT_RE`, not aware of strings), and attributes (`// vunit: name`) in the whole source; test names are UTF-8.
- A module runs as the top `sv:<name>` in its library.
  Its `runner_cfg`, `output_path`, and `tb_path`, and the values of the parameters that the scan sees declared `parameter string NAME`, are passed as SystemVerilog string literals, with `\`, `"`, and the control bytes escaped; every other value is passed as written, in SystemVerilog syntax.
  So `run.py`s that set string parameters work unchanged, as with ModelSim, and a value of another type is written as SystemVerilog.
- A module's run fails if it ends with a non-zero status, as a VHDL-2008 testbench's does; VUnit's `vunit_pkg` reports a failed check with `$error`, which stops the run at the default `vhdl_assert_stop_level` (`error`), as ModelSim's `BreakOnAssertion` does, and `fail_on_warning` stops it at `$warning`.
- The compile set has every SystemVerilog and Verilog file of the libraries that aren't precompiled, `vunit_pkg.sv` included, also those that no testbench needs, since the scan's names don't find every dependency of a SystemVerilog file, such as packages through `$unit` and macros; a VHDL component without an entity makes the files of the SV modules that it may bind to dependencies of the instantiating file, as an SV instance of a definition, entity, or configuration does.
- riSim's VHDL analysis sees SystemVerilog modules and packages through VHDL views, and SystemVerilog sees VHDL packages through SystemVerilog views, which upstream doesn't know: an entity aspect `entity lib.m`, a use clause, or a selected name without a VHDL design unit of its name makes the file depend on the module or package that riSim's case rules find, and an SV import of a VHDL package on the package, its body included for the compile set.
- A compile key hashes the contents of the files that a file's includes found (or that an include found none) instead of upstream's content hash with the includes, so that editing an include file recompiles its includers, and creating a missing one recompiles too.
- The SystemVerilog and Verilog files of a library with `compilation-unit = "library"` are one compile item: they are ordered as one node of the dependency graph, in the order of collection, share one compile key, and are compiled, or skipped, together in one `risim analyze`, which needs all of them for the compilation unit.
  The VHDL files of the library in a dependency cycle with them join the item.
- A report in an include file goes to the file of the batch that includes it, from its `included from here` notes or the includes of the scan, and keeps its location in the include file.
- com is always added from VHDL-2008 on, and left out for older standards instead of raising an error.
- In file patterns, `*` also matches hidden files, and `risim-out/` and `.git/` directories are never searched. Files with unknown extensions are skipped with a warning instead of raising an error.
- Testcase names keep the case of the entity declaration; VUnit uses the lowercase entity name.
  Module names are case-sensitive in both.
  Test names that differ only in case produce a warning.
- Test configurations are declarative: each `TestConfigSpec` first sets its generics, simulation options and VHDL configuration in all configurations of its target, then adds its configurations as copies of the target's default configuration.
  Generic and parameter names are compared case-insensitively, and generics of a configuration that the entity or module doesn't declare produce a warning and are skipped (VUnit sets them silently).
  A `fail_on_warning` attribute of a configuration only affects that configuration instead of the whole testbench.
