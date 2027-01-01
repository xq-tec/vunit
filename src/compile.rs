// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Compiling the files that the testbenches need.
//!
//! [`compile`] does this in three steps:
//!
//! 1. It removes the design units of deleted files from the compiled libraries.
//! 2. [`CompilePlan::new`] selects the files that the test runs need, and decides which of them
//!    have to be compiled again.
//! 3. [`execute`] compiles these files with `risim analyze`.
//!
//! The module replaces `compile_source_files` of `sim_if/__init__.py` and the recompile logic of
//! `project.py`.
//!
//! # Compile set
//!
//! The *compile set* contains the files that must be up to date before the test runs can start.
//! It consists of the [`targets`], the PSL verification units that the runs bind
//! ([`VunitSelection`]), and everything that these files need ([`Project::needed_files`]).
//! This includes files that are only needed to run the design, such as those with package bodies.
//! VHDL files that no testbench needs aren't compiled.
//! SystemVerilog and Verilog files are always in the set, because the scan of the sources doesn't
//! find all of their dependencies.
//!
//! # Compile keys
//!
//! Every file has a *compile key*, which is a hash over everything that determines the result of
//! its compilation.
//! This includes the contents of the file and of its include files, its standard, the options of
//! its library, the simulator, and the compile keys of its direct dependencies.
//! A change in a file therefore changes the keys of all files that depend on it, directly or
//! indirectly.
//!
//! A file is compiled in three cases:
//!
//! - Its key differs from the one that was stored when it was last compiled, or none is stored.
//! - The archive of its library is missing.
//! - One of its dependencies is compiled.
//!
//! A compile can also affect files that it doesn't compile.
//! It removes the stored keys of the following files, so that they are compiled again when they are
//! needed:
//!
//! - Files outside the compile set that depend on a compiled file. If they are in the same library,
//!   `risim analyze` makes their design units obsolete (LRM 13.5). If they are in another library,
//!   their design units are dropped when that library is loaded the next time.
//! - Files with a design unit that `risim analyze` reports as obsolete, even if the dependency
//!   graph doesn't contain the dependency. The report itself is dropped, because it is about
//!   another file than the compiled ones. If a later batch compiles the file, it keeps its key.
//! - Failed and canceled files, and all files that depend on them, because the analysis may have
//!   made their design units obsolete.
//!
//! # Removed design units
//!
//! `risim analyze` keeps the design units of a file until a later call names the file.
//! Every call has the option `--prune`, so that a file also loses the design units that it no
//! longer defines.
//! A deleted file isn't compiled anymore, so a separate call has to name it before the compile
//! (`prune_deleted_files`).
//! A file that has left the project but still exists keeps its design units.
//!
//! # Groups
//!
//! If a library has the option `compilation-unit = "library"`, its SystemVerilog and Verilog files
//! form one compilation unit, and every call of `risim analyze` needs all of them.
//! These files are a *group* ([`PlannedFile::group`]).
//! A group is a single node in the compile order and has one compile key, so its files are compiled
//! or skipped together.
//!
//! VHDL files of the library join the group if they are in a dependency cycle with it.
//! Such a cycle is possible because VHDL can use SystemVerilog packages, and SystemVerilog can use
//! VHDL packages.
//! A single call of `risim analyze` can compile the whole cycle, because it orders design units
//! instead of files.
//!
//! # Scheduling
//!
//! Libraries that depend on each other form one *scheduling unit*.
//! A unit starts when the units that it depends on have finished, and independent units run in
//! parallel.
//!
//! Within a unit, the files are compiled in compile order.
//! Consecutive files of one library that need compiling form a *batch*, which one call of
//! `risim analyze` compiles.
//! This saves time, because every call loads and saves the archives of the libraries.
//! The VHDL files of a batch can have different standards, because `risim analyze` accepts a
//! standard per file.
//! The reports of the call are assigned to the files by their locations.
//!
//! # Errors
//!
//! If a file fails, all files that depend on it are skipped, and all others are still compiled.
//! If a skipped file was in the same batch as the failed one, its reports are dropped.
//!
//! Some errors prevent the whole compile: a dependency cycle between files, a VHDL standard that
//! riSim doesn't support, and a cycle between the SystemVerilog dependencies of libraries, whose
//! archives `risim analyze` couldn't load.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;
use tracing::info_span;

use crate::crash::ChildProcess;
use crate::crash::ProcessOutput;
use crate::dependency_graph::CircularDependency;
use crate::dependency_graph::DependencyGraph;
use crate::diagnostics::AnalysisReport;
use crate::diagnostics::Diagnostic;
use crate::diagnostics::INTERNAL_ERROR;
use crate::diagnostics::ReportLine;
use crate::diagnostics::Severity;
use crate::discovery::Discovery;
use crate::discovery::Testbench;
use crate::library_name;
use crate::process;
use crate::project::FileId;
use crate::project::LibraryId;
use crate::project::Project;
use crate::project::SourceFile;
use crate::project::UnitKind;
use crate::runtime::ProcessLimit;
use crate::simulator;
use crate::simulator::CompileArgs;
use crate::simulator::RunOptions;
use crate::simulator::Simulator;
use crate::simulator::SimulatorIdentity;
use crate::simulator::overlay_run_options;
use crate::sources::ContentHash;
use crate::sources::FileKind;
use crate::spec::CompilationUnit;
use crate::spec::IntegerWidth;
use crate::spec::SimOptions;
use crate::store::CompileKey;
use crate::store::CompileState;
use crate::store::FileKey;
use crate::store::FileState;
use crate::store::OutputLayout;
use crate::vhdl_standard::VhdlStandard;

#[cfg(test)]
mod tests;

/// Returns the files from which a compile starts.
///
/// These are:
///
/// - the files with the entities, architectures, and modules of all testbenches
/// - the files that declare the VHDL configurations of the test runs. The testbenches don't depend
///   on these declarations, so nothing else would add the files to the compile set.
/// - all SystemVerilog and Verilog files, including those of the built-in libraries, but not those
///   of precompiled libraries. The scan of the sources doesn't find every dependency on such a
///   file. For example, it misses packages that are used through `$unit`, and dependencies through
///   macros.
pub fn targets(project: &Project, discovery: &Discovery) -> Vec<FileId> {
    let mut seen = FxHashSet::default();
    let testbench_files = discovery.testbenches.iter().flat_map(Testbench::files);
    let configuration_files = discovery.runs.iter().filter_map(|run| {
        let name = run.configuration.vhdl_configuration_name.as_deref()?;
        let library = discovery.testbenches.get(run.testbench)?.library;
        let unit = project
            .library(library)
            .primary_unit(&name.to_ascii_lowercase())
            .filter(|unit| unit.kind == UnitKind::Configuration);
        if unit.is_none() {
            tracing::debug!(name, "VHDL configuration not found");
        }
        unit.map(|unit| unit.file)
    });
    let sv_files = project
        .files()
        .filter(|(_, file)| file.kind.is_sv() && !project.library(file.library).is_external())
        .map(|(id, _)| id);
    testbench_files
        .chain(configuration_files)
        .chain(sv_files)
        .filter(|&file| seen.insert(file))
        .collect()
}

/// The PSL verification units that the test runs bind, as far as this depends on their run options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VunitSelection {
    /// Whether verification units join the compile set if their headers bind them to a design unit
    /// in it ([`Project::needed_files`]).
    ///
    /// This is `false` only if the project's run options and those of every run set `no-vunits`.
    pub automatic: bool,
    /// The files of the verification units that the run option `vunits` of a run names.
    ///
    /// They join the compile set in the same way as the [`targets`].
    pub files: Vec<FileId>,
}

impl Default for VunitSelection {
    /// Selects the verification units that are bound by their headers, and no others.
    fn default() -> Self {
        Self {
            automatic: true,
            files: Vec::new(),
        }
    }
}

impl VunitSelection {
    /// Returns the selection for the runs of `discovery`.
    ///
    /// The run options of a run come from several layers, and a later layer takes precedence.
    /// `defaults` are the defaults for every simulation, and `sim_options` the options of the
    /// project.
    /// The options of the run's configuration follow, and then those of a request.
    /// `requests` has the run options of all requests that are served by the same compile.
    ///
    /// The selection can contain more than the runs bind, for two reasons:
    ///
    /// - Each request is applied to every run, and not only to the runs that it matches. Each run
    ///   also counts without any request.
    /// - The project's options count even if no run uses them. They decide about `automatic` in a
    ///   project without runs.
    ///
    /// If a name in `vunits` has no library, it refers to the library of the run's testbench.
    /// Unknown names are ignored here, because the run reports them.
    pub fn of_runs(
        project: &Project,
        discovery: &Discovery,
        defaults: &RunOptions,
        sim_options: &SimOptions,
        requests: &[&RunOptions],
    ) -> Self {
        let mut project_options = defaults.clone();
        if let Some(layer) = &sim_options.run_options {
            overlay_run_options(&mut project_options, layer);
        }
        let mut selection = Self {
            automatic: binds_automatically(&project_options),
            files: Vec::new(),
        };
        let mut seen = FxHashSet::default();
        for run in &discovery.runs {
            let Some(testbench) = discovery.testbenches.get(run.testbench) else {
                continue;
            };
            let mut base = defaults.clone();
            if let Some(layer) = sim_options
                .overridden_by(&run.configuration.sim_options)
                .run_options
            {
                overlay_run_options(&mut base, &layer);
            }
            let requested = requests.iter().map(|&layer| {
                let mut options = base.clone();
                overlay_run_options(&mut options, layer);
                options
            });
            for options in std::iter::once(base.clone()).chain(requested) {
                selection.automatic |= binds_automatically(&options);
                let names = options
                    .get(VUNITS_KEY)
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(serde_json::Value::as_str);
                for name in names {
                    if let Some(file) = vunit_file(project, testbench.library, name)
                        && seen.insert(file)
                    {
                        selection.files.push(file);
                    }
                }
            }
        }
        selection
    }
}

/// The run option that names verification units, a list of `[LIBRARY.]NAME`.
const VUNITS_KEY: &str = "vunits";

/// The run option that turns off the binding of verification units by their headers.
const NO_VUNITS_KEY: &str = "no-vunits";

/// Returns whether a run with `options` binds verification units by their headers.
///
/// This is the default, which only `no-vunits: true` turns off.
fn binds_automatically(options: &RunOptions) -> bool {
    options.get(NO_VUNITS_KEY) != Some(&serde_json::Value::Bool(true))
}

/// Returns the file of the verification unit `name`, which has the form `[LIBRARY.]NAME`.
///
/// Both parts are basic or extended identifiers.
/// `work` is the library of the run's testbench.
/// It is used if `name` has no library, or the library `work`.
fn vunit_file(project: &Project, work: LibraryId, name: &str) -> Option<FileId> {
    let name = name.trim();
    // A dot outside an extended identifier separates the library.
    let mut extended = false;
    let separator = name.char_indices().find_map(|(index, character)| {
        match character {
            '\\' => extended = !extended,
            '.' if !extended => return Some(index),
            _ => {},
        }
        None
    });
    let (library, unit) = match separator {
        Some(index) => {
            let (library, unit) = name.split_at(index);
            let library = library_name::lowercase_latin1(library);
            let library = if library == "work" {
                work
            } else {
                project.find_library_reference(&library)?
            };
            (library, unit.strip_prefix('.').unwrap_or(unit))
        },
        None => (work, name),
    };
    project
        .library(library)
        .primary_unit(&library_name::lowercase_latin1(unit))
        .filter(|unit| unit.kind == UnitKind::VerificationUnit)
        .map(|unit| unit.file)
}

/// Everything a compile plan is made from.
#[derive(Debug, Clone, Copy)]
pub struct PlanInput<'a> {
    /// The output directory.
    pub layout: &'a OutputLayout,
    /// The project.
    pub project: &'a Project,
    /// The files from which the compile starts; see [`targets`].
    pub targets: &'a [FileId],
    /// The verification units that the runs bind.
    pub vunits: &'a VunitSelection,
    /// The simulator.
    pub simulator: &'a Simulator,
}

/// A file of the compile set.
#[derive(Debug, Clone)]
pub struct PlannedFile {
    /// The file in the project.
    pub id: FileId,
    /// The key of the file in the compile state and diagnostics.
    pub key: FileKey,
    /// The library name.
    pub library: String,
    /// The source file.
    pub path: Utf8PathBuf,
    /// The current compile key of the file.
    pub compile_key: CompileKey,
    /// Whether the file must be compiled; see [compile keys](self#compile-keys).
    pub needs_compile: bool,
    /// The kind of file: VHDL, SystemVerilog, or Verilog.
    pub kind: FileKind,
    /// The standard of a VHDL file, or the default standard of the library for any other file.
    pub vhdl_standard: VhdlStandard,
    /// The default standard of the library's files.
    library_standard: VhdlStandard,
    /// The index of the [group](self#groups) to which the file belongs, if any.
    ///
    /// The members of a group follow each other in the compile order.
    /// They are in the order of their collection, which is the text order of the compilation unit.
    /// All members have the same compile key, the same [`needs_compile`](Self::needs_compile), and
    /// the dependencies of the whole group, so that one batch contains all of them.
    pub group: Option<usize>,
    /// The file receiving the compiler output.
    pub output_file: Utf8PathBuf,
    library_dir: Utf8PathBuf,
    /// The `risim analyze` arguments of the library ([`Project::analyze_args`]), which its files
    /// share.
    ///
    /// `--sv-library` arguments for libraries that may have no archive are left out; see
    /// [`CompilePlan::add_files`].
    analyze_args: Arc<[String]>,
    /// Direct dependencies, as indices into [`CompilePlan::files`].
    dependencies: Vec<usize>,
    /// The files that the includes of a SystemVerilog or Verilog file found.
    includes: Vec<Utf8PathBuf>,
}

/// What a compile will do.
#[derive(Debug, Clone, Default)]
pub struct CompilePlan {
    files: Vec<PlannedFile>,
    /// Indices into `files` per scheduling unit, in compile order.
    units: Vec<Vec<usize>>,
    /// The units each unit depends on.
    unit_dependencies: Vec<Vec<usize>>,
    /// The analysis dependencies between all files of the project.
    ///
    /// The edges go from a dependency to its dependents.
    graph: DependencyGraph<FileId>,
    /// The keys of all files of the project.
    all_keys: FxHashMap<FileId, FileKey>,
    /// The directory with the extracted built-in files, whose warnings and notes are dropped.
    builtins_root: Utf8PathBuf,
    /// The simulator that compiles the files, or `None` if the plan has errors.
    simulator: Option<Simulator>,
    /// The width of the type `INTEGER` in all libraries.
    integer_width: IntegerWidth,
    /// The directories of all libraries.
    library_dirs: Vec<Utf8PathBuf>,
    /// Errors that prevent the compile: a dependency cycle between files, or an unsupported
    /// standard.
    pub errors: Vec<Diagnostic>,
    /// Cycles between the SystemVerilog dependencies of libraries, which also prevent the compile.
    ///
    /// They come from [`Project::sv_library_cycle_errors`].
    /// The compile doesn't report them, because the project's own diagnostics already contain them.
    pub project_errors: Vec<Diagnostic>,
    /// Problems with the dependencies that don't prevent compiling.
    pub warnings: Vec<Diagnostic>,
}

impl CompilePlan {
    /// The compile set, in compile order.
    pub fn files(&self) -> &[PlannedFile] {
        &self.files
    }

    /// The scheduling units, as indices into [`files`](Self::files).
    pub fn units(&self) -> &[Vec<usize>] {
        &self.units
    }

    /// The number of files to compile.
    pub fn compile_count(&self) -> usize {
        self.files.iter().filter(|file| file.needs_compile).count()
    }

    /// Returns the command line that compiles the files `batch` of one library.
    ///
    /// `batch` contains indices into [`files`](Self::files).
    /// The result is empty if the plan has errors or the batch is empty.
    pub fn compile_command(&self, batch: &[usize]) -> Vec<String> {
        let (Some(simulator), Some(&first)) = (&self.simulator, batch.first()) else {
            return Vec::new();
        };
        let file = &self.files[first];
        let paths: Vec<&Utf8Path> = batch
            .iter()
            .map(|&index| self.files[index].path.as_path())
            .collect();
        // `Self::new` has checked the standards, so building the command line below doesn't fail.
        let vhdl_files: Vec<&PlannedFile> = batch
            .iter()
            .map(|&index| &self.files[index])
            .filter(|member| member.kind == FileKind::Vhdl)
            .collect();
        let file_standards: Vec<(&Utf8Path, VhdlStandard)> = vhdl_files
            .iter()
            .filter(|member| member.vhdl_standard != member.library_standard)
            .map(|member| (member.path.as_path(), member.vhdl_standard))
            .collect();
        simulator
            .compile_command(&CompileArgs {
                library: &file.library,
                library_dir: &file.library_dir,
                vhdl_standard: vhdl_files.first().map(|member| member.library_standard),
                file_standards: &file_standards,
                integer_width: self.integer_width,
                library_dirs: &self.library_dirs,
                analyze_args: &file.analyze_args,
                files: &paths,
            })
            .unwrap_or_default()
    }

    /// Plans the compile of the files that `input` selects.
    ///
    /// `state` has the compile keys of the previous compiles.
    pub fn new(input: &PlanInput<'_>, state: &CompileState) -> Self {
        let project = input.project;
        let mut plan = Self {
            builtins_root: input.layout.builtins_root(),
            ..Self::default()
        };

        let analysis = project.dependency_graph(false);
        let implementation = project.dependency_graph(true);
        let selected = project.needed_files(
            &implementation.graph,
            input.targets.iter().chain(&input.vunits.files).copied(),
            input.vunits.automatic,
        );
        let selected_paths: FxHashSet<&Utf8Path> = selected
            .iter()
            .map(|&id| project.file(id).path.as_path())
            .collect();
        plan.warnings = analysis
            .diagnostics
            .into_iter()
            .filter(|diagnostic| {
                diagnostic
                    .file
                    .as_deref()
                    .is_none_or(|path| selected_paths.contains(path))
            })
            .collect();
        plan.graph = analysis.graph;
        plan.all_keys = project
            .files()
            .map(|(id, file)| (id, file_key(project, id, &file.path)))
            .collect();

        plan.project_errors = project.sv_library_cycle_errors().to_vec();
        if !plan.project_errors.is_empty() {
            return plan;
        }
        let groups = groups(project, &plan.graph, &selected);
        let order = match compile_order(&plan.graph, &selected, &groups) {
            Ok(order) => order,
            Err(cycle) => {
                plan.errors.push(project.circular_dependency(&cycle));
                return plan;
            },
        };

        let standards: BTreeSet<VhdlStandard> = order
            .iter()
            .map(|&id| project.file(id))
            .filter(|file| file.kind == FileKind::Vhdl)
            .flat_map(|file| {
                [
                    file.vhdl_standard,
                    project.library(file.library).vhdl_standard,
                ]
            })
            .collect();
        plan.errors.extend(
            standards
                .into_iter()
                .filter_map(|standard| simulator::check_standard(standard).err())
                .map(|error| Diagnostic::error(error.to_string())),
        );
        if !plan.errors.is_empty() {
            return plan;
        }

        plan.add_files(input, state, &order, &groups);
        plan.schedule(project);
        plan
    }

    /// Adds the files of `order` with their compile keys.
    ///
    /// The members of each group in `groups` must follow each other in `order`.
    fn add_files(
        &mut self,
        input: &PlanInput<'_>,
        state: &CompileState,
        order: &[FileId],
        groups: &[Vec<FileId>],
    ) {
        let project = input.project;
        self.simulator = Some(input.simulator.clone());
        self.integer_width = project.integer_width();
        self.library_dirs = library_dirs(project, input.layout);
        let simulator_hash = identity_hash(input.simulator.identity());
        let mut analyze_args: FxHashMap<LibraryId, Arc<[String]>> = FxHashMap::default();
        let positions: FxHashMap<FileId, usize> = order
            .iter()
            .enumerate()
            .map(|(position, &id)| (id, position))
            .collect();
        let group_of: FxHashMap<FileId, usize> = groups
            .iter()
            .enumerate()
            .flat_map(|(group, members)| members.iter().map(move |&member| (member, group)))
            .collect();
        // `risim analyze` fails if a library of `--sv-library` has no archive, so the arguments
        // leave out the libraries that may have none.
        // A precompiled library has an archive, and so has a library with files in the plan,
        // because it is compiled first ([`Self::schedule`]).
        // Any other library can only come from an option `sv-libraries`.
        // SystemVerilog can't find anything in it: its SystemVerilog and Verilog files would be in
        // the plan, and so would an entity that a SystemVerilog file instantiates.
        let planned: FxHashSet<LibraryId> =
            order.iter().map(|&id| project.file(id).library).collect();
        let searched = |library: LibraryId| {
            planned.contains(&library) || project.library(library).is_external()
        };

        let mut position = 0;
        while position < order.len() {
            let id = order[position];
            let group = group_of.get(&id).copied();
            let members = &order[position..position + group.map_or(1, |group| groups[group].len())];
            position += members.len();
            let file = project.file(id);
            let library = &project.library(file.library).name;
            let library_standard = project.library(file.library).vhdl_standard;
            let library_args = Arc::clone(analyze_args.entry(file.library).or_insert_with(|| {
                project
                    .analyze_args_searching(file.library, searched)
                    .into()
            }));
            // The dependencies of all members, without those between them.
            let mut dependencies: Vec<usize> = Vec::new();
            for &member in members {
                for dependency in self.graph.direct_dependencies(member) {
                    if let Some(&index) = positions.get(&dependency)
                        && !members.contains(&dependency)
                        && !dependencies.contains(&index)
                    {
                        dependencies.push(index);
                    }
                }
            }
            let compile_key = compile_key(&CompileKeyInput {
                files: members
                    .iter()
                    .map(|&member| KeyedFile::of(project.file(member)))
                    .collect(),
                library,
                args: &library_args,
                integer_width: self.integer_width,
                simulator_hash,
                dependencies: dependencies
                    .iter()
                    .map(|&dependency| self.files[dependency].compile_key)
                    .collect(),
            });
            let library_dir = input.layout.library_dir(library);
            // If a dependency is compiled, the design units of the file may become obsolete even if
            // its compile key is unchanged.
            // For example, the dependency may be compiled only because its library archive was
            // deleted.
            let needs_compile = members.iter().any(|member| {
                state
                    .files
                    .get(&self.all_keys[member])
                    .is_none_or(|stored| stored.compile_key != compile_key)
            }) || !input.layout.library_archive(library).is_file()
                || dependencies
                    .iter()
                    .any(|&dependency| self.files[dependency].needs_compile);
            for &member in members {
                let member_file = project.file(member);
                self.files.push(PlannedFile {
                    id: member,
                    key: self.all_keys[&member].clone(),
                    library: library.clone(),
                    path: member_file.path.clone(),
                    compile_key,
                    needs_compile,
                    kind: member_file.kind,
                    vhdl_standard: member_file.vhdl_standard,
                    library_standard,
                    group,
                    output_file: input.layout.compile_output_file(library, &member_file.path),
                    library_dir: library_dir.clone(),
                    analyze_args: Arc::clone(&library_args),
                    dependencies: dependencies.clone(),
                    includes: member_file
                        .sv_file
                        .iter()
                        .flat_map(|sv_file| &sv_file.includes)
                        .filter_map(|include| include.path.clone())
                        .collect(),
                });
            }
        }
    }

    /// Distributes the files among the scheduling units.
    ///
    /// Libraries that depend on each other, directly or indirectly, form one unit.
    /// A library depends on another library with files in the plan in three cases:
    ///
    /// - One of its files depends on a file of the other library.
    /// - The other library is one of its [SystemVerilog
    ///   dependencies](crate::project::Library::sv_dependencies), because `risim analyze` loads
    ///   their archives (`--sv-library`).
    /// - A library clause in one of its VHDL files names the other library, because `risim analyze`
    ///   then needs the archive. This doesn't always imply a dependency between files. For example,
    ///   the scan finds none if a component is bound to a SystemVerilog module.
    ///
    /// The last two cases only affect how the units are formed and ordered.
    /// They don't make files depend on each other, so they don't cause a file to be skipped when a
    /// file of the other library fails.
    fn schedule(&mut self, project: &Project) {
        let mut libraries: Vec<LibraryId> = Vec::new();
        let mut library_index: FxHashMap<LibraryId, usize> = FxHashMap::default();
        let library_of: Vec<usize> = self
            .files
            .iter()
            .map(|file| {
                let library = project.file(file.id).library;
                *library_index.entry(library).or_insert_with(|| {
                    libraries.push(library);
                    libraries.len() - 1
                })
            })
            .collect();

        // For each library, the libraries of the plan that its `--sv-library` arguments and the
        // library clauses of its VHDL files name.
        let mut library_dependencies: Vec<Vec<usize>> = libraries
            .iter()
            .map(|&library| {
                project
                    .library(library)
                    .sv_dependencies()
                    .filter_map(|dependency| library_index.get(&dependency).copied())
                    .collect()
            })
            .collect();
        for (file, &library) in self.files.iter().zip(&library_of) {
            // `work` is the file's own library.
            for name in project.file(file.id).library_clauses() {
                if name != "work"
                    && let Some(&dependency) = project
                        .find_library_reference(name)
                        .and_then(|id| library_index.get(&id))
                    && dependency != library
                    && !library_dependencies[library].contains(&dependency)
                {
                    library_dependencies[library].push(dependency);
                }
            }
        }
        let mut library_graph = DependencyGraph::new();
        for library in 0..libraries.len() {
            library_graph.add_node(library);
        }
        for (index, file) in self.files.iter().enumerate() {
            for &dependency in &file.dependencies {
                if library_of[dependency] != library_of[index] {
                    library_graph.add_dependency(library_of[dependency], library_of[index]);
                }
            }
        }
        for (library, dependencies) in library_dependencies.iter().enumerate() {
            for &dependency in dependencies {
                library_graph.add_dependency(dependency, library);
            }
        }
        // `reachable[a]` holds library `a` and the libraries it depends on, directly or
        // indirectly.
        let reachable: Vec<FxHashSet<usize>> = (0..libraries.len())
            .map(|library| library_graph.dependencies([library]))
            .collect();

        // Two libraries belong to the same unit if each can reach the other.
        // The units are numbered in the order in which their first files appear in the compile
        // order.
        let mut unit_of_library: Vec<Option<usize>> = vec![None; libraries.len()];
        let mut unit_of_file = Vec::with_capacity(self.files.len());
        for &library in &library_of {
            let unit = if let Some(unit) = unit_of_library[library] {
                unit
            } else {
                let unit = self.units.len();
                self.units.push(Vec::new());
                for other in 0..libraries.len() {
                    if reachable[library].contains(&other) && reachable[other].contains(&library) {
                        unit_of_library[other] = Some(unit);
                    }
                }
                unit
            };
            unit_of_file.push(unit);
        }
        for (index, &unit) in unit_of_file.iter().enumerate() {
            self.units[unit].push(index);
        }
        self.unit_dependencies = self
            .units
            .iter()
            .enumerate()
            .map(|(unit, files)| {
                let file_dependencies = files
                    .iter()
                    .flat_map(|&file| &self.files[file].dependencies)
                    .map(|&dependency| unit_of_file[dependency]);
                let library_dependencies = files
                    .iter()
                    .flat_map(|&file| &library_dependencies[library_of[file]])
                    .filter_map(|&library| unit_of_library[library]);
                let dependencies: BTreeSet<usize> = file_dependencies
                    .chain(library_dependencies)
                    .filter(|&dependency| dependency != unit)
                    .collect();
                dependencies.into_iter().collect()
            })
            .collect();
    }
}

/// The directories of all libraries, passed to the simulator with `-L`.
pub(crate) fn library_dirs(project: &Project, layout: &OutputLayout) -> Vec<Utf8PathBuf> {
    project
        .libraries()
        .map(|(_, library)| {
            library
                .external_path
                .clone()
                .unwrap_or_else(|| layout.library_dir(&library.name))
        })
        .collect()
}

fn file_key(project: &Project, id: FileId, path: &Utf8Path) -> FileKey {
    let library = project.file(id).library;
    FileKey::new(&project.library(library).name, path)
}

/// Returns the [groups](self#groups) of the files in `selected`.
///
/// There is one group for each library with `compilation-unit = "library"` and selected
/// SystemVerilog or Verilog files.
/// Its members are in the order of their collection.
///
/// VHDL files of the library join the group if they are in a dependency cycle with it in `graph`.
/// For example, a VHDL package may use a SystemVerilog package of the library, while another
/// SystemVerilog file imports the VHDL package.
/// If any other file is part of the cycle, such as a file of another library, no file joins the
/// group.
/// [`compile_order`] then reports the cycle as an error.
fn groups(
    project: &Project,
    graph: &DependencyGraph<FileId>,
    selected: &FxHashSet<FileId>,
) -> Vec<Vec<FileId>> {
    let mut groups: Vec<(LibraryId, Vec<FileId>)> = Vec::new();
    for (id, file) in project.files() {
        let library = project.library(file.library);
        if !file.kind.is_sv()
            || library.options.compilation_unit != Some(CompilationUnit::Library)
            || !selected.contains(&id)
        {
            continue;
        }
        // Files are added in the order of their collection, so their IDs follow it.
        match groups.iter_mut().find(|(other, _)| *other == file.library) {
            Some((_, members)) => members.push(id),
            None => groups.push((file.library, vec![id])),
        }
    }
    groups
        .into_iter()
        .map(|(library, mut members)| {
            let dependencies = graph.dependencies(members.iter().copied());
            let cycle: Vec<FileId> = graph
                .dependents(members.iter().copied())
                .into_iter()
                .filter(|id| dependencies.contains(id) && !members.contains(id))
                .collect();
            let mergeable = cycle.iter().all(|&id| {
                let file = project.file(id);
                file.library == library && file.kind == FileKind::Vhdl && selected.contains(&id)
            });
            if mergeable && !cycle.is_empty() {
                members.extend(cycle);
                // Files are added in the order of their collection, so their IDs follow it.
                members.sort_unstable();
            }
            members
        })
        .collect()
}

/// Sorts `selected` in compile order, considering only dependencies within `selected`.
///
/// Each group in `groups` is sorted as a single node with the dependencies of all its members.
/// The members stay together in the result, in the order that they have in the group.
fn compile_order(
    graph: &DependencyGraph<FileId>,
    selected: &FxHashSet<FileId>,
    groups: &[Vec<FileId>],
) -> Result<Vec<FileId>, CircularDependency<FileId>> {
    // The node of each group is its first member.
    let mut node_of: FxHashMap<FileId, FileId> = FxHashMap::default();
    let mut group_of_node: FxHashMap<FileId, &[FileId]> = FxHashMap::default();
    for members in groups {
        if let Some(&first) = members.first() {
            group_of_node.insert(first, members);
            node_of.extend(members.iter().map(|&member| (member, first)));
        }
    }
    let node = |id: FileId| node_of.get(&id).copied().unwrap_or(id);
    let mut subgraph = DependencyGraph::new();
    for &id in graph.nodes() {
        if selected.contains(&id) {
            subgraph.add_node(node(id));
        }
    }
    for &id in graph.nodes() {
        if !selected.contains(&id) {
            continue;
        }
        for dependency in graph.direct_dependencies(id) {
            if selected.contains(&dependency) && node(dependency) != node(id) {
                subgraph.add_dependency(node(dependency), node(id));
            }
        }
    }
    let sorted = subgraph.toposort()?;
    Ok(sorted
        .into_iter()
        .flat_map(|id| {
            group_of_node
                .get(&id)
                .map_or_else(|| vec![id], |members| members.to_vec())
        })
        .collect())
}

/// The inputs of a compile key.
///
/// The `-L` paths of precompiled libraries aren't among them, because a configuration file can't
/// name such libraries yet.
/// Once it can, the key must change if such a path changes or the library is compiled again.
struct CompileKeyInput<'a> {
    /// The files that are compiled with this key: a single file, or the members of a group in
    /// order.
    files: Vec<KeyedFile<'a>>,
    library: &'a str,
    /// The `risim analyze` arguments of the files' library ([`Project::analyze_args`]).
    args: &'a [String],
    integer_width: IntegerWidth,
    simulator_hash: [u8; 32],
    dependencies: Vec<CompileKey>,
}

/// What a compile key takes from a file.
struct KeyedFile<'a> {
    content_hash: ContentHash,
    /// The standard of a VHDL file, `None` for any other.
    vhdl_standard: Option<VhdlStandard>,
    /// The includes of a SystemVerilog or Verilog file, each with its spelling and the hash of the
    /// file that it found.
    ///
    /// The hash is `None` if the include found no file, so that creating the file changes the key.
    includes: Vec<(&'a str, Option<ContentHash>)>,
}

impl<'a> KeyedFile<'a> {
    fn of(file: &'a SourceFile) -> Self {
        let includes = file
            .sv_file
            .iter()
            .flat_map(|sv_file| &sv_file.includes)
            .enumerate()
            .map(|(index, include)| {
                let hash = file.include_hashes.get(index).copied().flatten();
                (include.spelling.as_str(), hash)
            })
            .collect();
        Self {
            content_hash: file.content_hash,
            vhdl_standard: (file.kind == FileKind::Vhdl).then_some(file.vhdl_standard),
            includes,
        }
    }
}

fn update_str(hasher: &mut blake3::Hasher, text: &str) {
    hasher.update(&(text.len() as u64).to_le_bytes());
    hasher.update(text.as_bytes());
}

fn compile_key(input: &CompileKeyInput<'_>) -> CompileKey {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"risim-vunit compile key 4\0");
    hasher.update(&(input.files.len() as u64).to_le_bytes());
    for file in &input.files {
        hasher.update(&file.content_hash.0);
        update_str(
            &mut hasher,
            file.vhdl_standard.map_or("", VhdlStandard::vunit_name),
        );
        hasher.update(&(file.includes.len() as u64).to_le_bytes());
        for &(spelling, hash) in &file.includes {
            update_str(&mut hasher, spelling);
            match hash {
                Some(hash) => {
                    hasher.update(&[1]);
                    hasher.update(&hash.0);
                },
                None => {
                    hasher.update(&[0]);
                },
            }
        }
    }
    // Equal library names can have different spellings, but they have the same key.
    let library = library_name::parse(input.library).map_or_else(
        |_| input.library.to_ascii_lowercase(),
        |name| name.key().to_owned(),
    );
    update_str(&mut hasher, &library);
    hasher.update(&(input.args.len() as u64).to_le_bytes());
    for arg in input.args {
        update_str(&mut hasher, arg);
    }
    hasher.update(&input.integer_width.bits().to_le_bytes());
    hasher.update(&input.simulator_hash);
    let mut dependencies = input.dependencies.clone();
    dependencies.sort_unstable();
    dependencies.dedup();
    hasher.update(&(dependencies.len() as u64).to_le_bytes());
    for dependency in dependencies {
        hasher.update(&dependency.0);
    }
    CompileKey(*hasher.finalize().as_bytes())
}

fn identity_hash(identity: &SimulatorIdentity) -> [u8; 32] {
    let json = serde_json::to_vec(identity).unwrap_or_default();
    *blake3::hash(&json).as_bytes()
}

// -------------------------------------------------------------------------------------------------
// Execution
// -------------------------------------------------------------------------------------------------

/// Progress of a compile, for live status reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompileEvent {
    /// The compile set is known; `total` files need compiling.
    Started {
        /// The number of files to compile.
        total: usize,
    },
    /// The compilation of a file has started, so its previous diagnostics are no longer valid.
    FileStarted {
        /// The file key.
        key: FileKey,
        /// The library name.
        library: String,
        /// The source file.
        file: Utf8PathBuf,
        /// The 1-based count of files whose compilation has started, including this one.
        index: usize,
        /// The number of files to compile.
        ///
        /// `index` may never reach it, because files that are skipped after a failure are never
        /// started.
        total: usize,
    },
    /// The compiler reported a diagnostic for the file being compiled.
    Diagnostic {
        /// The key of the file being compiled.
        key: FileKey,
        /// The diagnostic; it may refer to another file.
        diagnostic: Diagnostic,
    },
    /// A file was compiled, failed, was canceled, or was skipped.
    FileFinished {
        /// The file key.
        key: FileKey,
        /// What happened.
        status: FileStatus,
        /// All diagnostics of the file, replacing those reported before.
        diagnostics: Vec<Diagnostic>,
    },
}

/// What happened to a file of the compile set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileStatus {
    /// The stored compile key matched; the file wasn't compiled.
    UpToDate,
    /// The file was compiled successfully.
    Compiled,
    /// Compiling the file failed.
    Failed,
    /// The file wasn't compiled because a dependency failed or was skipped.
    Skipped,
    /// The compile process was terminated.
    Cancelled,
    /// The compile was canceled before the file was started.
    NotStarted,
}

/// The overall result of a compile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompileStatus {
    /// Every file of the compile set is up to date now.
    Succeeded,
    /// A file failed or was skipped, or the plan has errors.
    Failed,
    /// The compile was canceled before it finished.
    Cancelled,
}

/// The result of a compile.
#[derive(Debug, Clone)]
pub struct CompileReport {
    /// The overall result.
    pub status: CompileStatus,
    /// What happened to each file of the compile set, in compile order.
    pub files: Vec<(FileKey, FileStatus)>,
    /// The diagnostics of the files in the compile set.
    ///
    /// For an up-to-date file, these are the stored diagnostics of its last compilation.
    /// Files that were skipped or not started have no entry.
    pub diagnostics: BTreeMap<FileKey, Vec<Diagnostic>>,
    /// The errors and warnings that belong to the project diagnostics, such as those of the plan.
    pub project_diagnostics: Vec<Diagnostic>,
}

impl CompileReport {
    /// The number of files with `status`.
    pub fn count(&self, status: FileStatus) -> usize {
        self.files
            .iter()
            .filter(|(_, file_status)| *file_status == status)
            .count()
    }
}

/// The shared resources of a compile.
#[derive(Debug, Clone)]
pub struct CompileContext {
    /// The working directory of the compile processes.
    pub workspace_root: Utf8PathBuf,
    /// Limits the number of concurrent compile processes.
    pub limit: ProcessLimit,
    /// Receives the progress.
    pub events: mpsc::UnboundedSender<CompileEvent>,
    /// Cancels the compile.
    pub cancel: CancellationToken,
}

/// Compiles the files that `input` selects, and updates and saves `state`.
///
/// If the simulator or the width of `INTEGER` has changed since the last compile, all compiled
/// libraries are deleted first.
///
/// While compile processes run, the saved state has [`CompileState::compiling`] set.
/// After a crash in the meantime, the libraries are discarded when the output directory is opened
/// the next time.
pub async fn compile(
    input: &PlanInput<'_>,
    state: &mut CompileState,
    context: &CompileContext,
) -> CompileReport {
    let mut setup_errors = Vec::new();
    if let Err(error) = state.use_simulator(
        input.simulator.identity(),
        input.project.integer_width(),
        input.layout,
    ) {
        setup_errors.push(Diagnostic::error(format!(
            "failed to delete the libraries of the previous simulator or width of INTEGER: {error}"
        )));
    }
    let prune_diagnostics = prune_deleted_files(input, state, context).await;
    let plan = CompilePlan::new(input, state);
    if plan.compile_count() > 0 {
        // After a crash before the end of the compile, this flag causes the libraries to be
        // discarded.
        state.compiling = true;
        if let Err(error) = state.save(input.layout) {
            tracing::warn!(%error, "failed to save the compile state");
        }
    }
    let mut report = execute(plan, state, context).await;
    prune_state(state, input.project);
    state.compiling = false;
    if let Err(error) = state.save(input.layout) {
        tracing::warn!(%error, "failed to save the compile state");
    }
    if !setup_errors.is_empty() {
        report.status = CompileStatus::Failed;
        report.project_diagnostics.extend(setup_errors);
    }
    report.project_diagnostics.extend(prune_diagnostics);
    report
}

/// Removes the design units of deleted files from the library archives, and returns the errors.
///
/// `risim analyze` keeps the design units of a file until a call with `--prune` names the file.
/// The compile only names files of the project, so this function names the deleted ones, in one
/// call per library.
/// It finds them in `state`, which still has their keys, because [`prune_state`] runs after the
/// compile.
/// A file that has left the project but still exists isn't pruned.
///
/// SystemVerilog and Verilog files of a library with `compilation-unit = "library"` are left out,
/// because the change of their group causes the remaining files to be compiled again.
/// `risim analyze` then drops the design units of all SystemVerilog files that the call doesn't
/// name.
/// Precompiled libraries and libraries without an archive are left out too.
///
/// The function doesn't send [`CompileEvent::FileStarted`] events.
async fn prune_deleted_files(
    input: &PlanInput<'_>,
    state: &mut CompileState,
    context: &CompileContext,
) -> Vec<Diagnostic> {
    let project = input.project;
    let layout = input.layout;
    let keys: FxHashSet<FileKey> = project
        .files()
        .map(|(id, file)| file_key(project, id, &file.path))
        .collect();
    // The key prefix of each library, longest first.
    let mut prefixes: Vec<(String, LibraryId)> = project
        .libraries()
        .map(|(id, library)| {
            let prefix = FileKey::new(&library.name, Utf8Path::new(""));
            (prefix.as_str().to_owned(), id)
        })
        .collect();
    prefixes.sort_by_key(|(prefix, _)| std::cmp::Reverse(prefix.len()));
    let mut deleted: BTreeMap<LibraryId, Vec<Utf8PathBuf>> = BTreeMap::new();
    for key in state.files.keys().filter(|key| !keys.contains(key)) {
        let Some((path, library)) = prefixes.iter().find_map(|(prefix, library)| {
            Some((Utf8Path::new(key.as_str().strip_prefix(prefix)?), *library))
        }) else {
            continue;
        };
        let entry = project.library(library);
        let library_mode = entry.options.compilation_unit == Some(CompilationUnit::Library);
        let grouped = library_mode && FileKind::from_path(path).is_some_and(FileKind::is_sv);
        if path.exists()
            || grouped
            || entry.is_external()
            || !layout.library_archive(&entry.name).is_file()
        {
            continue;
        }
        deleted.entry(library).or_default().push(path.to_owned());
    }
    let mut diagnostics = Vec::new();
    for (library, paths) in deleted {
        diagnostics.extend(prune_library(input, state, context, library, &paths).await);
    }
    diagnostics
}

/// Prunes the deleted files `paths` of `library` with `risim analyze --prune`, and returns the
/// errors.
///
/// Design units of other files that depend on the removed ones become obsolete.
/// `risim analyze` reports them, and the keys of their files are removed from `state`, so that the
/// plan compiles these files again.
async fn prune_library(
    input: &PlanInput<'_>,
    state: &mut CompileState,
    context: &CompileContext,
    library: LibraryId,
    paths: &[Utf8PathBuf],
) -> Vec<Diagnostic> {
    let project = input.project;
    let layout = input.layout;
    let name = &project.library(library).name;
    // `risim analyze` fails if a library of `--sv-library` has no archive.
    let analyze_args = project.analyze_args_searching(library, |dependency| {
        let dependency = project.library(dependency);
        dependency.is_external() || layout.library_archive(&dependency.name).is_file()
    });
    let library_dirs = library_dirs(project, layout);
    let files: Vec<&Utf8Path> = paths.iter().map(Utf8PathBuf::as_path).collect();
    let command = match input.simulator.compile_command(&CompileArgs {
        library: name,
        library_dir: &layout.library_dir(name),
        vhdl_standard: None,
        file_standards: &[],
        integer_width: project.integer_width(),
        library_dirs: &library_dirs,
        analyze_args: &analyze_args,
        files: &files,
    }) {
        Ok(command) => command,
        Err(error) => return vec![Diagnostic::error(error.to_string())],
    };
    if context.cancel.is_cancelled() {
        return Vec::new();
    }
    let _permit = tokio::select! {
        permit = context.limit.acquire() => match permit {
            Ok(permit) => permit,
            Err(_closed) => return Vec::new(),
        },
        () = context.cancel.cancelled() => return Vec::new(),
    };
    let root = &context.workspace_root;
    let mut obsolete = Vec::new();
    let mut diagnostics = Vec::new();
    let output_file = layout.compile_output_file(name, &paths[0]);
    let result = process::run_piped(&command, root, &output_file, &context.cancel, |line| {
        let ReportLine::Diagnostic(report) = ReportLine::parse(line) else {
            return;
        };
        let path = report
            .location
            .as_ref()
            .and_then(|location| location.path(root));
        if report.code.as_deref() == Some(OBSOLETE_DESIGN_UNIT)
            && let Some(path) = path
        {
            obsolete.push(FileKey::new(name, &path));
        } else if report.code.as_deref() == Some(IO) {
            // The archive doesn't know the file, for example because the file had no design units.
            // There is nothing to prune then.
        } else if report.severity == Severity::Error {
            diagnostics.push(Diagnostic::error(format!(
                "pruning the deleted files of library {name}: {}",
                report.message
            )));
        }
    })
    .await;
    if let Err(error) = result {
        diagnostics.push(Diagnostic::error(format!(
            "failed to run risim analyze to prune the deleted files of library {name}: {error}"
        )));
    }
    for key in obsolete {
        state.files.remove(&key);
    }
    diagnostics
}

/// Removes the state of files that aren't part of the project anymore.
fn prune_state(state: &mut CompileState, project: &Project) {
    let keys: FxHashSet<FileKey> = project
        .files()
        .map(|(id, file)| file_key(project, id, &file.path))
        .collect();
    state.files.retain(|key, _| keys.contains(key));
}

/// What the tasks of a compile share.
struct Shared {
    plan: CompilePlan,
    context: CompileContext,
    started: AtomicUsize,
    total: usize,
    /// The number of batches that have started, from which each batch gets its own number.
    ///
    /// The batches of one library run one after the other, so their numbers show their order.
    batches: AtomicUsize,
    /// The files whose design units a batch reported as obsolete, with the number of the batch.
    obsolete: Mutex<Vec<(FileKey, usize)>>,
    /// The files that a batch compiled, with the number of the last such batch.
    compiled_in: Mutex<FxHashMap<FileKey, usize>>,
}

struct FileResult {
    status: FileStatus,
    diagnostics: Vec<Diagnostic>,
}

impl FileResult {
    const fn without_diagnostics(status: FileStatus) -> Self {
        Self {
            status,
            diagnostics: Vec::new(),
        }
    }
}

/// Runs the compile processes of `compile_plan`, and updates `state` without saving it.
pub async fn execute(
    compile_plan: CompilePlan,
    state: &mut CompileState,
    context: &CompileContext,
) -> CompileReport {
    let total = compile_plan.compile_count();
    emit(&context.events, CompileEvent::Started { total });
    let mut project_diagnostics = compile_plan.warnings.clone();
    if !compile_plan.errors.is_empty() || !compile_plan.project_errors.is_empty() {
        project_diagnostics.extend(compile_plan.errors.iter().cloned());
        return CompileReport {
            status: CompileStatus::Failed,
            files: Vec::new(),
            diagnostics: BTreeMap::new(),
            project_diagnostics,
        };
    }

    let shared = Arc::new(Shared {
        plan: compile_plan,
        context: context.clone(),
        started: AtomicUsize::new(0),
        total,
        batches: AtomicUsize::new(0),
        obsolete: Mutex::new(Vec::new()),
        compiled_in: Mutex::new(FxHashMap::default()),
    });
    let plan = &shared.plan;
    let mut results: Vec<Option<FileResult>> = (0..plan.files.len()).map(|_| None).collect();
    let mut bad: FxHashSet<usize> = FxHashSet::default();
    let mut missing: Vec<usize> = plan.unit_dependencies.iter().map(Vec::len).collect();
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); plan.units.len()];
    for (unit, dependencies) in plan.unit_dependencies.iter().enumerate() {
        for &dependency in dependencies {
            dependents[dependency].push(unit);
        }
    }

    let mut tasks = JoinSet::new();
    for (unit, &count) in missing.iter().enumerate() {
        if count == 0 {
            spawn_unit(&mut tasks, &shared, unit, &bad);
        }
    }
    while let Some(joined) = tasks.join_next().await {
        let (unit, unit_results) = match joined {
            Ok(result) => result,
            Err(error) => {
                // The task of a unit panicked. Its files have no result, so they count as failed.
                tracing::info!(%error, "a compile task panicked; see the internal error");
                continue;
            },
        };
        for (index, result) in unit_results {
            if !matches!(result.status, FileStatus::UpToDate | FileStatus::Compiled) {
                bad.insert(index);
            }
            results[index] = Some(result);
        }
        for &dependent in &dependents[unit] {
            missing[dependent] -= 1;
            if missing[dependent] == 0 {
                spawn_unit(&mut tasks, &shared, dependent, &bad);
            }
        }
    }

    let report = finish(plan, results, state, project_diagnostics);
    forget_obsolete(&shared, state);
    report
}

/// Removes the stored keys of the files with design units that a batch reported as obsolete, so
/// that these files are compiled again.
///
/// A file that a later batch has compiled keeps its key.
fn forget_obsolete(shared: &Shared, state: &mut CompileState) {
    let compiled_in = shared
        .compiled_in
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let obsolete = shared
        .obsolete
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (key, batch) in obsolete.iter() {
        if compiled_in.get(key).is_none_or(|compiled| compiled < batch) {
            state.files.remove(key);
        }
    }
}

/// The index of a scheduling unit, and the results of its files with their indices into
/// [`CompilePlan::files`].
type UnitResults = (usize, Vec<(usize, FileResult)>);

/// Starts a task that compiles the scheduling unit `unit`.
///
/// `failed` has the files that weren't compiled successfully, whose dependents must be skipped.
fn spawn_unit(
    tasks: &mut JoinSet<UnitResults>,
    shared: &Arc<Shared>,
    unit: usize,
    failed: &FxHashSet<usize>,
) {
    let shared = Arc::clone(shared);
    let failed = failed.clone();
    // A unit has no name of its own, so the span has the key of its first file.
    let first = shared.plan.units[unit]
        .first()
        .map(|&file| shared.plan.files[file].key.as_str());
    let span = info_span!("compile_unit", unit = first);
    tasks.spawn(async move { run_unit(&shared, unit, failed).await }.instrument(span));
}

fn emit(events: &mpsc::UnboundedSender<CompileEvent>, event: CompileEvent) {
    if events.send(event).is_err() {
        tracing::trace!("nobody listens to compile events");
    }
}

/// Updates `state` from the results and builds the report.
fn finish(
    plan: &CompilePlan,
    results: Vec<Option<FileResult>>,
    state: &mut CompileState,
    project_diagnostics: Vec<Diagnostic>,
) -> CompileReport {
    let mut report = CompileReport {
        status: CompileStatus::Succeeded,
        files: Vec::with_capacity(plan.files.len()),
        diagnostics: BTreeMap::new(),
        project_diagnostics,
    };
    let mut invalid = Vec::new();
    let mut compiled = FxHashSet::default();
    for (file, result) in plan.files.iter().zip(results) {
        let result = result.unwrap_or(FileResult::without_diagnostics(FileStatus::Failed));
        match result.status {
            FileStatus::UpToDate => {
                if let Some(stored) = state.files.get(&file.key) {
                    report
                        .diagnostics
                        .insert(file.key.clone(), stored.diagnostics.clone());
                }
            },
            FileStatus::Compiled => {
                compiled.insert(file.id);
                state.files.insert(
                    file.key.clone(),
                    FileState {
                        compile_key: file.compile_key,
                        diagnostics: result.diagnostics.clone(),
                    },
                );
                report
                    .diagnostics
                    .insert(file.key.clone(), result.diagnostics);
            },
            FileStatus::Failed | FileStatus::Cancelled => {
                invalid.push(file.id);
                report
                    .diagnostics
                    .insert(file.key.clone(), result.diagnostics);
            },
            FileStatus::Skipped | FileStatus::NotStarted => {},
        }
        report.status = match (report.status, result.status) {
            (_, FileStatus::Cancelled | FileStatus::NotStarted) | (CompileStatus::Cancelled, _) => {
                CompileStatus::Cancelled
            },
            (_, FileStatus::Failed | FileStatus::Skipped) | (CompileStatus::Failed, _) => {
                CompileStatus::Failed
            },
            (status, _) => status,
        };
        report.files.push((file.key.clone(), result.status));
    }
    // The design units of files that depend on the compiled ones may be obsolete now.
    // Such a file loses its key unless it was compiled itself, so that it is compiled again.
    let obsolete = plan
        .graph
        .dependents(compiled.iter().copied())
        .into_iter()
        .filter(|id| !compiled.contains(id));
    for id in plan.graph.dependents(invalid).into_iter().chain(obsolete) {
        if let Some(key) = plan.all_keys.get(&id) {
            state.files.remove(key);
        }
    }
    report
}

/// Compiles the files of `unit` that need it, one batch after the other.
///
/// `bad` has the files of other units whose dependents must be skipped.
async fn run_unit(shared: &Shared, unit: usize, mut bad: FxHashSet<usize>) -> UnitResults {
    let plan = &shared.plan;
    let files = &plan.units[unit];
    let mut results = Vec::with_capacity(files.len());
    let mut position = 0;
    while position < files.len() {
        let first = files[position];
        let file = &plan.files[first];
        if !file.needs_compile {
            results.push((first, FileResult::without_diagnostics(FileStatus::UpToDate)));
            position += 1;
            continue;
        }
        if depends_on(file, &bad) {
            bad.insert(first);
            let status = if shared.context.cancel.is_cancelled() {
                FileStatus::NotStarted
            } else {
                emit(
                    &shared.context.events,
                    CompileEvent::FileFinished {
                        key: file.key.clone(),
                        status: FileStatus::Skipped,
                        diagnostics: Vec::new(),
                    },
                );
                FileStatus::Skipped
            };
            results.push((first, FileResult::without_diagnostics(status)));
            position += 1;
            continue;
        }
        // The batch: this file and the following ones of its library that need compiling.
        let mut batch = vec![first];
        position += 1;
        while let Some(&next) = files.get(position) {
            let candidate = &plan.files[next];
            if candidate.library != file.library
                || !candidate.needs_compile
                || depends_on(candidate, &bad)
            {
                break;
            }
            batch.push(next);
            position += 1;
        }
        for (member, result) in batch
            .iter()
            .copied()
            .zip(compile_batch(shared, &batch).await)
        {
            if !matches!(result.status, FileStatus::UpToDate | FileStatus::Compiled) {
                bad.insert(member);
            }
            results.push((member, result));
        }
    }
    (unit, results)
}

/// The code of the warning of `risim analyze` about a design unit of another file that the
/// call made obsolete.
const OBSOLETE_DESIGN_UNIT: &str = "obsolete-design-unit";

/// The code of the error of `risim analyze` about a named file that it can't read.
///
/// With `--prune`, a file that doesn't exist causes this error only if the library doesn't know it.
const IO: &str = "io";

/// The code of the warning of `risim analyze` that a call has changed the SystemVerilog options of
/// a library, which makes the design units of the library's other SystemVerilog files obsolete.
///
/// Users don't need this warning.
/// The options are part of the compile keys, so these files are compiled again anyway.
const SV_OPTIONS_CHANGED: &str = "sv-options-changed";

/// Whether `file` depends directly on one of the files `files`.
fn depends_on(file: &PlannedFile, files: &FxHashSet<usize>) -> bool {
    file.dependencies
        .iter()
        .any(|dependency| files.contains(dependency))
}

/// Whether `diagnostics` has an error.
fn has_errors(diagnostics: &[Diagnostic]) -> bool {
    diagnostics
        .iter()
        .any(|diagnostic| diagnostic.severity == Severity::Error)
}

/// Compiles the files `batch` of one library in one process, and returns their results in the
/// same order.
async fn compile_batch(shared: &Shared, batch: &[usize]) -> Vec<FileResult> {
    let context = &shared.context;
    let not_started = || {
        batch
            .iter()
            .map(|_| FileResult::without_diagnostics(FileStatus::NotStarted))
            .collect()
    };
    if context.cancel.is_cancelled() {
        return not_started();
    }
    let _permit = tokio::select! {
        permit = context.limit.acquire() => match permit {
            Ok(permit) => permit,
            Err(_closed) => return not_started(),
        },
        () = context.cancel.cancelled() => return not_started(),
    };

    let number = shared.batches.fetch_add(1, Ordering::Relaxed);
    let mut output = BatchOutput::new(shared, batch, number);
    let first = output.files[0];
    output.start(0);
    let result = async {
        fs::create_dir_all(&first.library_dir)?;
        process::run_piped(
            &shared.plan.compile_command(batch),
            &context.workspace_root,
            &first.output_file,
            &context.cancel,
            |line| output.push_line(line),
        )
        .await
    }
    .await;
    // Every file of the batch gets the whole output.
    for file in &output.files[1..] {
        if let Err(error) = fs::copy(&first.output_file, &file.output_file) {
            tracing::debug!(%error, file = %file.output_file, "failed to copy the compile output");
        }
    }
    output.finish(&result)
}

/// The progress and the reports of a batch.
struct BatchOutput<'a> {
    shared: &'a Shared,
    /// The number of the batch ([`Shared::batches`]).
    number: usize,
    /// The indices of the files into [`CompilePlan::files`].
    batch: &'a [usize],
    files: Vec<&'a PlannedFile>,
    /// Whether each file has been reported as started.
    ///
    /// The first file starts with the batch.
    /// Each other file starts with its first report, or at the end of the batch.
    /// If the batch is canceled, the files that haven't started by then count as
    /// [`FileStatus::NotStarted`].
    started: Vec<bool>,
    /// The diagnostics of each file.
    diagnostics: Vec<Vec<Diagnostic>>,
    /// The output that isn't in JSON, such as a crash message.
    text: FailureOutput,
    /// The last lines of the whole output and what it says about a crash, for
    /// [`Self::has_crashed`].
    output: ProcessOutput,
    /// The contents of the files that the reports refer to, for converting byte offsets.
    ///
    /// A file that can't be read has `None`.
    sources: FxHashMap<Utf8PathBuf, Option<Vec<u8>>>,
}

impl<'a> BatchOutput<'a> {
    fn new(shared: &'a Shared, batch: &'a [usize], number: usize) -> Self {
        Self {
            shared,
            number,
            batch,
            files: batch
                .iter()
                .map(|&index| &shared.plan.files[index])
                .collect(),
            started: vec![false; batch.len()],
            diagnostics: vec![Vec::new(); batch.len()],
            text: FailureOutput::default(),
            output: ProcessOutput::default(),
            sources: FxHashMap::default(),
        }
    }

    /// Reports that the file `member` of the batch has started, unless this was reported before.
    fn start(&mut self, member: usize) {
        if std::mem::replace(&mut self.started[member], true) {
            return;
        }
        let file = self.files[member];
        emit(
            &self.shared.context.events,
            CompileEvent::FileStarted {
                key: file.key.clone(),
                library: file.library.clone(),
                file: file.path.clone(),
                index: self.shared.started.fetch_add(1, Ordering::Relaxed) + 1,
                total: self.shared.total,
            },
        );
    }

    /// Processes a line of the output.
    ///
    /// A report is added to the diagnostics of the file that [`Self::member_of`] returns.
    fn push_line(&mut self, line: &str) {
        self.output.push(line);
        let report = match ReportLine::parse(line) {
            ReportLine::Diagnostic(report) => report,
            ReportLine::Other => return,
            ReportLine::Text => {
                self.text.push(line);
                return;
            },
        };
        let root = &self.shared.context.workspace_root;
        let report_path = report
            .location
            .as_ref()
            .and_then(|location| location.path(root));
        if report.code.as_deref() == Some(SV_OPTIONS_CHANGED) {
            return;
        }
        // The batch has made a design unit of a file outside the batch obsolete.
        // [`forget_obsolete`] later makes sure that this file is compiled again.
        if report.code.as_deref() == Some(OBSOLETE_DESIGN_UNIT)
            && let Some(path) = &report_path
            && !self.files.iter().any(|file| file.path == *path)
        {
            let key = FileKey::new(&self.files[0].library, path);
            self.shared
                .obsolete
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((key, self.number));
            return;
        }
        // VUnit's and OSVVM's sources trigger warnings that users can't do anything about.
        if report.severity != Severity::Error
            && report_path
                .as_ref()
                .is_some_and(|path| path.starts_with(&self.shared.plan.builtins_root))
        {
            return;
        }
        let member = self.member_of(&report, report_path.as_deref());
        for location_path in report
            .location
            .iter()
            .chain(
                report
                    .notes
                    .iter()
                    .filter_map(|note| note.location.as_ref()),
            )
            .filter_map(|location| location.path(root))
        {
            self.sources
                .entry(location_path)
                .or_insert_with_key(|key| fs::read(key).ok());
        }
        let sources = &self.sources;
        let converted = report.to_diagnostics(root, &self.files[member].path, |source| {
            sources.get(source).and_then(Option::as_deref)
        });
        self.start(member);
        for diagnostic in converted {
            emit(
                &self.shared.context.events,
                CompileEvent::Diagnostic {
                    key: self.files[member].key.clone(),
                    diagnostic: diagnostic.clone(),
                },
            );
            self.diagnostics[member].push(diagnostic);
        }
    }

    /// Returns the member of the batch to which `report` is assigned.
    ///
    /// `report_path` is the file in which the report is located.
    /// The first of these rules that finds a member applies:
    ///
    /// 1. The member is the file `report_path` itself.
    /// 2. A note of the report is located in the member. For example, the note `included from here`
    ///    is in the file that includes an include file.
    /// 3. An include of the member has found the file `report_path`.
    /// 4. The member is the first of the batch.
    ///
    /// The diagnostic keeps its own location, even if that is in an include file.
    fn member_of(&self, report: &AnalysisReport, report_path: Option<&Utf8Path>) -> usize {
        let member = |path: &Utf8Path| self.files.iter().position(|file| file.path == path);
        let root = &self.shared.context.workspace_root;
        report_path
            .and_then(member)
            .or_else(|| report.note_files(root).find_map(|path| member(&path)))
            .or_else(|| {
                let path = report_path?;
                self.files
                    .iter()
                    .position(|file| file.includes.iter().any(|include| include == path))
            })
            .unwrap_or(0)
    }

    /// Returns the results of the files after the process has ended with `result`.
    ///
    /// A file with a reported error has failed, and the files of the batch that depend on it are
    /// skipped, without their reports.
    ///
    /// The process as a whole can also fail.
    /// This is the case if it couldn't be run, or if it exited with an error status that the
    /// reported errors don't explain.
    /// `risim analyze` exits with status 1 after it has reported an error, so any other error
    /// status, such as that of a crash, or status 1 without a reported error, is such a failure.
    /// All files without errors of their own then fail too, or are skipped if they depend on a
    /// failed one.
    ///
    /// A crash of the process is also an internal error; see [`crate::crash`].
    /// Its message has the code [`INTERNAL_ERROR`], and is added to the files with errors of their
    /// own too.
    /// Otherwise, nobody would see it if every file has such an error.
    fn finish(mut self, result: &io::Result<process::Outcome>) -> Vec<FileResult> {
        let first = self.files[0];
        let reported_errors = self.diagnostics.iter().any(|file| has_errors(file));
        let crashed = matches!(
            result,
            Ok(process::Outcome::Exited(status)) if self.has_crashed(*status)
        );
        let failure = match result {
            Ok(process::Outcome::Exited(status)) if crashed => {
                let text = self.text.message(&first.output_file);
                let text = text.map_or_else(String::new, |text| format!("\n{text}"));
                Some(format!("risim analyze crashed ({status}){text}"))
            },
            Ok(process::Outcome::Exited(status))
                if !status.success() && (status.code() != Some(1) || !reported_errors) =>
            {
                let text = self.text.message(&first.output_file);
                Some(text.unwrap_or_else(|| format!("risim analyze failed ({status})")))
            },
            Ok(_) => None,
            Err(error) => Some(format!("failed to run risim analyze: {error}")),
        };
        let cancelled = matches!(result, Ok(process::Outcome::Cancelled));
        let mut failed = FxHashSet::default();
        let mut results = Vec::with_capacity(self.files.len());
        for member in 0..self.files.len() {
            if cancelled && !self.started[member] {
                results.push(FileResult::without_diagnostics(FileStatus::NotStarted));
                continue;
            }
            self.start(member);
            let file = self.files[member];
            let mut file_diagnostics = std::mem::take(&mut self.diagnostics[member]);
            let status = if depends_on(file, &failed) {
                file_diagnostics.clear();
                FileStatus::Skipped
            } else if cancelled {
                FileStatus::Cancelled
            } else if let Some(message) = &failure
                && (crashed || !has_errors(&file_diagnostics))
            {
                let mut diagnostic = Diagnostic::error(message.clone()).in_file(&file.path);
                if crashed {
                    diagnostic = diagnostic.with_code(INTERNAL_ERROR);
                }
                file_diagnostics.push(diagnostic);
                FileStatus::Failed
            } else if has_errors(&file_diagnostics) {
                FileStatus::Failed
            } else {
                FileStatus::Compiled
            };
            if matches!(status, FileStatus::Skipped | FileStatus::Failed) {
                failed.insert(self.batch[member]);
            }
            if status == FileStatus::Compiled {
                self.shared
                    .compiled_in
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(file.key.clone(), self.number);
            }
            emit(
                &self.shared.context.events,
                CompileEvent::FileFinished {
                    key: file.key.clone(),
                    status,
                    diagnostics: file_diagnostics.clone(),
                },
            );
            results.push(FileResult {
                status,
                diagnostics: file_diagnostics,
            });
        }
        results
    }

    /// Returns whether the process has crashed because of an internal error.
    ///
    /// `status` is its exit status.
    /// If the process hasn't reported the crash itself, this function does so.
    fn has_crashed(&self, status: ExitStatus) -> bool {
        let command = self.shared.plan.compile_command(self.batch);
        ChildProcess {
            name: "risim analyze",
            subject: &format!("library {}", self.files[0].library),
            command: &process::shell_command(&command),
            directory: &self.shared.context.workspace_root,
            output_file: &self.files[0].output_file,
        }
        .examine(status, &self.output)
        .is_some()
    }
}

/// The beginning of the output of a compile process, without the reports.
///
/// It becomes the message of a failure that no report explains.
/// The output file contains the complete output.
#[derive(Debug, Default)]
struct FailureOutput {
    text: String,
    lines: usize,
    truncated: bool,
}

impl FailureOutput {
    /// The maximum number of lines that are kept.
    const MAX_LINES: usize = 50;
    /// The approximate maximum number of bytes that are kept.
    const MAX_BYTES: usize = 8 * 1024;

    fn push(&mut self, line: &str) {
        if self.truncated {
            return;
        }
        if self.lines == Self::MAX_LINES || self.text.len() + line.len() > Self::MAX_BYTES {
            self.truncated = true;
            return;
        }
        if self.lines > 0 {
            self.text.push('\n');
        }
        self.text.push_str(line);
        self.lines += 1;
    }

    /// Returns the trimmed output, or `None` if it is empty.
    ///
    /// If the output was cut off, the message refers to `output_file`.
    fn message(&self, output_file: &Utf8Path) -> Option<String> {
        let text = self.text.trim();
        if self.truncated {
            let separator = if text.is_empty() { "" } else { "\n" };
            Some(format!(
                "{text}{separator}… (see {output_file} for the full output)"
            ))
        } else {
            (!text.is_empty()).then(|| text.to_owned())
        }
    }
}
