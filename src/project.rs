// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The libraries, source files, and design units of a project, and the dependencies between files.
//!
//! This module is a port of `project.py`, `library.py`, `source_file.py`, and `design_unit.py`.
//! [`Project`] collects the scans of all files.
//! [`Project::finish`] completes it, and then [`Project::dependency_graph`] finds out which files
//! depend on each other.
//!
//! # Dependencies between files
//!
//! A file can have two kinds of dependencies on other files:
//!
//! - *Analysis dependencies* are the files that must be compiled before it, such as the files of
//!   the packages that it uses. They determine the compile order.
//! - *Implementation dependencies* are files that only the elaboration needs, such as the
//!   architectures of an instantiated entity or the body of a package. A testbench needs the files
//!   of both kinds.
//!
//! A SystemVerilog or Verilog file has analysis dependencies on the packages that it imports or
//! refers to, and on the interfaces that it uses.
//! Its instances of other definitions, and of VHDL entities and configurations, are only
//! implementation dependencies.
//!
//! # SystemVerilog dependencies
//!
//! SystemVerilog names are case-sensitive, and packages have a name space separate from that of the
//! *definitions*, which are modules, interfaces, programs, and primitives (IEEE 1800 3.13).
//! Both are also separate from the names of VHDL units, so a library can have an entity and a
//! module of the same name.
//!
//! The SystemVerilog and Verilog files of a library search the library itself, and then its
//! *SystemVerilog dependencies*, a list of other libraries ([`Library::sv_dependencies`]).
//! The library's option `sv-libraries` sets this list.
//! Without the option, [`Project::finish`] derives the list from the scans of the files, in the
//! order in which they first use the libraries.
//! In each file, the imports come first, then the package references, and then the instances:
//!
//! - An import or a package reference adds the first library with a SystemVerilog package of the
//!   name. If there is none, it adds the first library with a VHDL package of exactly this
//!   spelling.
//! - A use of an interface adds the first library that defines the interface.
//! - Any other instance adds a library only if it is the only one that defines the name, as a
//!   module, program, primitive, or VHDL entity. If there are several, picking one would be
//!   arbitrary.
//!
//! A name that the library itself defines adds nothing, so that it keeps binding to the library's
//! own unit.
//! There is one exception: an entity of the library doesn't hide an interface of the same name in
//! another library.
//! A VHDL configuration counts as a definition of an instance's name only if no library defines the
//! name in another way.
//! An instance also adds no library whose VHDL files name this one in a library clause, because the
//! two libraries would then depend on each other.
//!
//! `vunit_lib` always comes last, unless the option names it at another place.
//!
//! # Names of the other language
//!
//! Each language sees the units of the other through *views*, which hydrolyze generates from these
//! units (`doc/mixed_language.md` MX3.6, MX10.1, and MX10.3).
//! A name that refers to a view is therefore an analysis dependency:
//!
//! - An entity aspect, a use clause, or a selected name in VHDL refers to a module or a
//!   SystemVerilog package if its library has no VHDL primary unit of the name. The case rule of
//!   MX3.2 decides which spellings match (`Project::sv_name_match`).
//! - An import or a package reference in SystemVerilog refers to a VHDL package if none of the
//!   searched libraries has a SystemVerilog package of the name. The spelling must match exactly.
//!
//! Libraries can't depend on each other in a cycle through SystemVerilog dependencies and such VHDL
//! references.
//! [`Project::finish`] reports these cycles as errors.
//!
//! # Differences from upstream
//!
//! - An ambiguous direct entity instantiation is reported as a diagnostic, and doesn't abort.
//! - A component instantiation matches the entities with the component's name in all libraries that
//!   the context clauses of the file make visible, not only in the file's own library. Without such
//!   an entity, it can match a SystemVerilog module (`Project::component_dependencies`).
//! - This module doesn't decide which files to recompile; see [`compile`](crate::compile).
//!
//! Missing libraries, units, and architectures are only logged, as in upstream.

use std::fmt;
use std::sync::Arc;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use thiserror::Error;

use crate::builtins;
use crate::dependency_graph::CircularDependency;
use crate::dependency_graph::DependencyGraph;
use crate::diagnostics::Diagnostic;
use crate::diagnostics::Range;
use crate::library_name;
use crate::library_name::LibraryName;
use crate::library_name::LibraryNameError;
use crate::sources::ContentHash;
use crate::sources::FileKind;
use crate::spec::IntegerWidth;
use crate::spec::Options;
use crate::verilog_parser::SvDefinitionKind;
use crate::verilog_parser::SvDesignFile;
use crate::vhdl_parser::ReferenceType;
use crate::vhdl_parser::VhdlComponentInstantiation;
use crate::vhdl_parser::VhdlDesignFile;
use crate::vhdl_parser::VhdlReference;
use crate::vhdl_standard::VhdlStandard;

#[cfg(test)]
mod tests;

/// Identifies a library of a [`Project`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LibraryId(u32);

/// Identifies a source file of a [`Project`].
///
/// A file that is part of two libraries has two IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(u32);

impl LibraryId {
    const fn index(self) -> usize {
        self.0 as usize
    }
}

impl FileId {
    const fn index(self) -> usize {
        self.0 as usize
    }
}

#[expect(
    clippy::unwrap_used,
    reason = "a project with more than u32::MAX entries can't be built in memory anyway"
)]
fn id_from_index(index: usize) -> u32 {
    u32::try_from(index).unwrap()
}

/// The kind of a design unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnitKind {
    /// An entity declaration.
    Entity,
    /// A package declaration or instantiation.
    Package,
    /// A context declaration.
    Context,
    /// A configuration declaration.
    Configuration,
    /// A PSL verification unit: `vunit`, `vprop`, or `vmode`.
    VerificationUnit,
    /// An architecture body.
    Architecture,
    /// A package body.
    PackageBody,
}

impl UnitKind {
    /// Whether this is a primary unit, which is visible in its library by name.
    pub const fn is_primary(self) -> bool {
        match self {
            Self::Entity
            | Self::Package
            | Self::Context
            | Self::Configuration
            | Self::VerificationUnit => true,
            Self::Architecture | Self::PackageBody => false,
        }
    }
}

impl fmt::Display for UnitKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Entity => "entity",
            Self::Package => "package",
            Self::Context => "context",
            Self::Configuration => "configuration",
            Self::VerificationUnit => "verification unit",
            Self::Architecture => "architecture",
            Self::PackageBody => "package body",
        })
    }
}

/// A design unit in a source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesignUnit {
    /// The lowercase unit name; for a package body, the package name.
    pub name: String,
    /// The name as the unit declares it, including the backslashes of an extended identifier.
    ///
    /// It is recorded for entities, packages, contexts, and verification units.
    /// For other units, it is the same as [`name`](Self::name).
    pub spelling: String,
    /// The kind of unit.
    pub kind: UnitKind,
    /// For secondary units, the lowercase name of the primary unit.
    pub primary_unit: Option<String>,
    /// The location of the name.
    pub range: Range,
}

/// A source file in a library: a VHDL, SystemVerilog, or Verilog file.
///
/// The VHDL fields stay empty for a SystemVerilog or Verilog file.
#[derive(Debug, Clone)]
pub struct SourceFile {
    /// The absolute path.
    pub path: Utf8PathBuf,
    /// The library the file is compiled into.
    pub library: LibraryId,
    /// The kind of file: [`FileKind::Vhdl`], [`FileKind::SystemVerilog`], or
    /// [`FileKind::Verilog`].
    pub kind: FileKind,
    /// The standard the file is compiled with, if it is a VHDL file.
    pub vhdl_standard: VhdlStandard,
    /// The hash of the raw file contents.
    pub content_hash: ContentHash,
    /// The parse result of a VHDL file; `None` if the file couldn't be parsed.
    pub design_file: Option<Arc<VhdlDesignFile>>,
    /// The design units of a VHDL file, in the order in which upstream registers them.
    pub design_units: Vec<DesignUnit>,
    /// The references of a VHDL file to other units.
    ///
    /// The name `work` is replaced by the [scan key](LibraryName::scan_key) of the file's library.
    pub dependencies: Vec<VhdlReference>,
    /// The scan of a SystemVerilog or Verilog file.
    pub sv_file: Option<Arc<SvDesignFile>>,
    /// The content hashes of the files that the scan's [`includes`](SvDesignFile::includes) found,
    /// in the same order.
    ///
    /// An include that wasn't found has `None`.
    pub include_hashes: Vec<Option<ContentHash>>,
}

impl SourceFile {
    /// The component instantiations, in source order.
    pub fn component_instantiations(&self) -> &[VhdlComponentInstantiation] {
        self.design_file
            .as_ref()
            .map_or(&[], |design_file| &design_file.component_instantiations)
    }

    /// The lowercase names of the libraries in the library clauses of a VHDL file, in source order.
    pub fn library_clauses(&self) -> &[String] {
        self.design_file
            .as_ref()
            .map_or(&[], |design_file| &design_file.library_clauses)
    }
}

/// Where a primary unit is defined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrimaryUnit {
    /// The kind of unit.
    pub kind: UnitKind,
    /// The file defining it.
    pub file: FileId,
}

/// A library of a [`Project`].
#[derive(Debug, Clone)]
pub struct Library {
    /// The name as it was defined, which is a valid library name ([`library_name::parse`]).
    pub name: String,
    /// The [scan key](LibraryName::scan_key) of the name.
    scan_key: String,
    /// The default standard of the library's files.
    pub vhdl_standard: VhdlStandard,
    /// For a precompiled library, its directory.
    pub external_path: Option<Utf8PathBuf>,
    /// The effective options of the library's files, which determine their `risim analyze`
    /// arguments ([`Project::analyze_args`]).
    ///
    /// These are the defaults until [`Project::set_library_options`] sets others.
    pub options: Options,
    files: FxHashMap<Utf8PathBuf, FileId>,
    primary_units: FxHashMap<String, PrimaryUnit>,
    /// The [spellings](DesignUnit::spelling) of the primary units, by their lowercase names.
    primary_spellings: FxHashMap<String, String>,
    /// The architectures by the name of their entity, in the order in which they were added.
    architectures: FxHashMap<String, Vec<(String, FileId)>>,
    package_bodies: FxHashMap<String, FileId>,
    /// Whether the library has SystemVerilog or Verilog files.
    has_sv: bool,
    /// The SystemVerilog definitions by name.
    sv_definitions: FxHashMap<String, (SvDefinitionKind, FileId)>,
    /// The names of [`sv_definitions`](Self::sv_definitions) by their lowercase form.
    sv_definition_names: FxHashMap<String, Vec<String>>,
    /// The SystemVerilog packages by name.
    sv_packages: FxHashMap<String, FileId>,
    /// The names of [`sv_packages`](Self::sv_packages) by their lowercase form.
    sv_package_names: FxHashMap<String, Vec<String>>,
    /// The libraries that the SystemVerilog files search after this one, with the reason for each.
    ///
    /// [`Project::finish`] sets them.
    sv_dependencies: Vec<(LibraryId, SvDependencyUse)>,
}

/// Why a library is one of the [SystemVerilog dependencies](Library::sv_dependencies) of another.
///
/// If several uses need the library, this is the first one.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SvDependencyUse {
    /// The library's `sv-libraries` option names it.
    Listed,
    /// `import package::…` in a file.
    Import { file: FileId, package: String },
    /// `package::name` in a file.
    PackageReference { file: FileId, package: String },
    /// A use of the interface `interface` in a file, as an instance or as a port.
    Interface { file: FileId, interface: String },
    /// An instance of `name` in a file, which isn't an interface.
    ///
    /// The other library defines the name as a module, program, primitive, VHDL entity, or VHDL
    /// configuration.
    Instance { file: FileId, name: String },
    /// `vunit_lib`, which every library with SystemVerilog or Verilog files searches.
    VunitLib,
}

impl Library {
    /// Whether the library is precompiled.
    pub const fn is_external(&self) -> bool {
        self.external_path.is_some()
    }

    /// The primary unit `name` (lowercase).
    pub fn primary_unit(&self, name: &str) -> Option<PrimaryUnit> {
        self.primary_units.get(name).copied()
    }

    /// The architectures of the entity `name` (lowercase), in the order in which they were added.
    ///
    /// The slice is empty if `name` isn't an entity.
    pub fn architectures(&self, name: &str) -> &[(String, FileId)] {
        match self.primary_units.get(name) {
            Some(unit) if unit.kind == UnitKind::Entity => {
                self.architectures.get(name).map_or(&[], Vec::as_slice)
            },
            _ => &[],
        }
    }

    /// The file with the body of package `name` (lowercase), if it has one.
    pub fn package_body(&self, name: &str) -> Option<FileId> {
        self.package_bodies.get(name).copied()
    }

    /// The ID of the file at `path` in this library.
    pub fn file(&self, path: &Utf8Path) -> Option<FileId> {
        self.files.get(path).copied()
    }

    /// Whether the library has SystemVerilog or Verilog files.
    pub const fn has_sv(&self) -> bool {
        self.has_sv
    }

    /// The SystemVerilog definition `name` with the file that defines it.
    ///
    /// A definition is a module, interface, program, or primitive.
    /// The name is case-sensitive.
    pub fn sv_definition(&self, name: &str) -> Option<(SvDefinitionKind, FileId)> {
        self.sv_definitions.get(name).copied()
    }

    /// The file with the SystemVerilog package `name`, which is case-sensitive.
    pub fn sv_package(&self, name: &str) -> Option<FileId> {
        self.sv_packages.get(name).copied()
    }

    /// The other libraries that the library's SystemVerilog files search for packages and
    /// definitions.
    ///
    /// The order is that of the search, after the library itself.
    /// `risim analyze` gets the libraries as `--sv-library` arguments.
    /// The [module documentation](self#systemverilog-dependencies) describes where they come from.
    ///
    /// The iterator is empty for a library without SystemVerilog or Verilog files, and before
    /// [`Project::finish`] is called.
    pub fn sv_dependencies(&self) -> impl ExactSizeIterator<Item = LibraryId> + '_ {
        self.sv_dependencies.iter().map(|&(library, _)| library)
    }

    /// The VHDL entity or configuration `name` (lowercase), to which a SystemVerilog instance can
    /// bind.
    fn instantiable_unit(&self, name: &str) -> Option<PrimaryUnit> {
        self.primary_unit(name)
            .filter(|unit| matches!(unit.kind, UnitKind::Entity | UnitKind::Configuration))
    }

    /// Returns `true` if the library has a primary unit `name` of the kind `kind`, regardless of
    /// case.
    fn has_primary_unit(&self, kind: UnitKind, name: &str) -> bool {
        self.primary_unit(&name.to_ascii_lowercase())
            .is_some_and(|unit| unit.kind == kind)
    }

    /// Returns `true` if the library has a definition or an entity to which an instance `name`
    /// binds.
    ///
    /// Interfaces don't count.
    /// The case of the name matters for a definition, but not for an entity.
    fn has_definition_or_entity(&self, name: &str) -> bool {
        matches!(
            self.sv_definitions.get(name),
            Some(&(kind, _)) if kind != SvDefinitionKind::Interface
        ) || self.has_primary_unit(UnitKind::Entity, name)
    }

    /// The file of the SystemVerilog unit `name` (case-sensitive) in the name space `space`.
    fn sv_unit(&self, space: SvNameSpace, name: &str) -> Option<FileId> {
        match space {
            SvNameSpace::Definitions => self.sv_definition(name).map(|(_, file)| file),
            SvNameSpace::Packages => self.sv_package(name),
        }
    }

    /// The files of the SystemVerilog units in `space` with the name `name` in any case, sorted by
    /// name.
    fn sv_units_folded(&self, space: SvNameSpace, name: &str) -> Vec<FileId> {
        let names = match space {
            SvNameSpace::Definitions => &self.sv_definition_names,
            SvNameSpace::Packages => &self.sv_package_names,
        };
        let mut found: Vec<&String> = names
            .get(&name.to_ascii_lowercase())
            .into_iter()
            .flatten()
            .collect();
        found.sort_unstable();
        found
            .into_iter()
            .filter_map(|candidate| self.sv_unit(space, candidate))
            .collect()
    }

    /// The lowercase name and the file of the VHDL package that the SystemVerilog name `name`
    /// refers to.
    ///
    /// The spelling must be exactly that of the package's declaration (`doc/mixed_language.md`
    /// MX10.3).
    /// A package that is declared with an extended identifier is found by the name without the
    /// backslashes, but a basic identifier wins.
    fn vhdl_package_by_spelling(&self, name: &str) -> Option<(String, FileId)> {
        let basic = is_basic_identifier(name).then(|| name.to_owned());
        let extended = format!("\\{}\\", name.replace('\\', "\\\\"));
        basic.into_iter().chain([extended]).find_map(|spelling| {
            let key = spelling.to_ascii_lowercase();
            let unit = self.primary_units.get(&key)?;
            (unit.kind == UnitKind::Package && self.primary_spellings.get(&key) == Some(&spelling))
                .then_some((key, unit.file))
        })
    }
}

/// Returns the error message for the library cycle `path`, whose edges `edges` describes.
///
/// `sv_edge` tells whether one of the edges is a SystemVerilog dependency.
/// Only then does the message suggest an explicit `sv-libraries` list, because the list can't
/// remove an edge that comes from a VHDL reference.
/// `view_edge` tells whether one of the edges comes from a VHDL reference.
fn library_cycle_message(path: &str, edges: &str, sv_edge: bool, view_edge: bool) -> String {
    let what = if view_edge {
        "Libraries"
    } else {
        "SystemVerilog libraries"
    };
    let hint = if sv_edge {
        "; an explicit 'sv-libraries' list in [libraries.NAME.options] breaks the cycle"
    } else {
        ""
    };
    format!(
        "{what} depend on each other in a cycle, which can't be compiled: {path}; {edges}{hint}"
    )
}

/// The name space in which a VHDL name looks for a SystemVerilog unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SvNameSpace {
    /// Modules, macromodules, interfaces, programs, and primitives.
    Definitions,
    /// Packages.
    Packages,
}

/// The result of matching a VHDL name with SystemVerilog units ([`Project::sv_name_match`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum SvMatch {
    /// The unit with exactly this spelling.
    Exact(FileId),
    /// The only unit of a library that matches if case is ignored.
    Folded(FileId),
    /// Several units of one library that match only if case is ignored, sorted by name.
    Ambiguous(Vec<FileId>),
}

impl SvMatch {
    /// The files of the matched units.
    fn files(&self) -> &[FileId] {
        match self {
            Self::Exact(file) | Self::Folded(file) => std::slice::from_ref(file),
            Self::Ambiguous(files) => files,
        }
    }
}

/// Converts the VHDL identifier `spelling` into the SystemVerilog name that it stands for.
///
/// The second result tells whether it is an extended identifier.
/// The name of an extended identifier doesn't have the enclosing backslashes, and its doubled
/// backslashes become single ones.
fn sv_name_of(spelling: &str) -> (String, bool) {
    match spelling
        .strip_prefix('\\')
        .and_then(|rest| rest.strip_suffix('\\'))
    {
        Some(inner) => (inner.replace("\\\\", "\\"), true),
        None => (spelling.to_owned(), false),
    }
}

/// Returns `true` if `name` is a VHDL basic identifier (LRM 15.4.2) that consists of ASCII
/// characters.
fn is_basic_identifier(name: &str) -> bool {
    let bytes = name.as_bytes();
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && bytes.last() != Some(&b'_')
        && !name.contains("__")
        && rest
            .iter()
            .all(|&byte| byte == b'_' || byte.is_ascii_alphanumeric())
}

/// The reason why a library can't be added.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LibraryError {
    /// The name isn't a valid library name.
    #[error(transparent)]
    Invalid(#[from] LibraryNameError),
    /// The name is `work`, which refers to the current library.
    #[error("a library can't be named 'work', which refers to the current library")]
    Work,
    /// The name is the same as that of another library; the case of a basic identifier doesn't
    /// matter.
    #[error(
        "library name '{name}' isn't unique: library names are case-insensitive, and '{existing}' \
         is already defined"
    )]
    Duplicate {
        /// The rejected name.
        name: String,
        /// The name of the existing library.
        existing: String,
    },
    /// The name is an extended identifier that differs from that of another library only in case.
    ///
    /// VHDL distinguishes such names, but the dependency scan can't, because it reads VHDL in
    /// lowercase.
    #[error(
        "library name '{name}' differs from '{existing}' only in case, which VUnit can't tell \
         apart: its dependency scan reads VHDL in lowercase"
    )]
    CaseOnly {
        /// The rejected name.
        name: String,
        /// The name of the existing library.
        existing: String,
    },
}

/// Checks `name` as the name of a new library, and returns the parsed name.
///
/// `existing` returns the name of the library with a given [key](LibraryName::key), if there is
/// one.
/// `existing_scan` does the same for a [scan key](LibraryName::scan_key).
fn check_library_name(
    name: &str,
    existing: impl FnOnce(&str) -> Option<String>,
    existing_scan: impl FnOnce(&str) -> Option<String>,
) -> Result<LibraryName, LibraryError> {
    let parsed = library_name::parse(name)?;
    if parsed.key() == "work" {
        return Err(LibraryError::Work);
    }
    if let Some(existing) = existing(parsed.key()) {
        return Err(LibraryError::Duplicate {
            name: name.to_owned(),
            existing,
        });
    }
    if let Some(other) = existing_scan(parsed.scan_key()) {
        return Err(LibraryError::CaseOnly {
            name: name.to_owned(),
            existing: other,
        });
    }
    Ok(parsed)
}

/// The names of the libraries defined so far, for checking the names of new ones.
#[derive(Debug, Clone, Default)]
pub struct LibraryNames {
    /// The names by their [key](LibraryName::key).
    by_key: FxHashMap<String, String>,
    /// The names by their [scan key](LibraryName::scan_key).
    by_scan_key: FxHashMap<String, String>,
}

impl LibraryNames {
    /// Creates an empty set of names.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `name`.
    ///
    /// # Errors
    ///
    /// Fails for the same reasons as [`Project::add_library`], and doesn't add the name then.
    pub fn insert(&mut self, name: &str) -> Result<(), LibraryError> {
        let parsed = check_library_name(
            name,
            |key| self.by_key.get(key).cloned(),
            |scan_key| self.by_scan_key.get(scan_key).cloned(),
        )?;
        self.by_key.insert(parsed.key().to_owned(), name.to_owned());
        self.by_scan_key
            .insert(parsed.scan_key().to_owned(), name.to_owned());
        Ok(())
    }

    /// Returns `true` if the set contains `name`, by the comparison rules of library names.
    pub fn contains(&self, name: &str) -> bool {
        library_name::parse(name).is_ok_and(|name| self.by_key.contains_key(name.key()))
    }
}

/// The libraries and source files of a project.
#[derive(Debug, Clone, Default)]
pub struct Project {
    /// The width of the type `INTEGER` in all libraries.
    integer_width: IntegerWidth,
    libraries: Vec<Library>,
    /// The libraries by the [key](LibraryName::key) of their names.
    libraries_by_key: FxHashMap<String, LibraryId>,
    /// The libraries by the [scan key](LibraryName::scan_key) of their names.
    ///
    /// The dependency scan finds this form of a name in library clauses and references.
    libraries_by_scan_key: FxHashMap<String, LibraryId>,
    files: Vec<SourceFile>,
    diagnostics: Vec<Diagnostic>,
    /// The errors for cycles between libraries, which are also in `diagnostics`.
    sv_cycles: Vec<Diagnostic>,
}

/// A dependency graph and the problems found while building it.
#[derive(Debug, Clone)]
pub struct DependencyAnalysis {
    /// Edges point from dependencies to dependent files.
    pub graph: DependencyGraph<FileId>,
    /// Errors for ambiguous entity instantiations.
    pub diagnostics: Vec<Diagnostic>,
}

/// Files in compile order, and the problems found while ordering them.
#[derive(Debug, Clone)]
pub struct CompileOrder {
    /// The files in compile order, or the cycle that prevents ordering them.
    pub files: Result<Vec<FileId>, CircularDependency<FileId>>,
    /// Errors for ambiguous entity instantiations and dependency cycles.
    pub diagnostics: Vec<Diagnostic>,
}

/// Libraries that are never reported as missing.
const BUILTIN_LIBRARIES: [&str; 2] = ["ieee", "std"];

/// The name of the default verification unit of a library.
///
/// This is a `vmode` that applies to every verification unit of its library (PSL 7.2).
const DEFAULT_VMODE: &str = "default";

impl Project {
    /// Creates an empty project.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the width of the type `INTEGER`, with which every library is analyzed.
    pub const fn set_integer_width(&mut self, width: IntegerWidth) {
        self.integer_width = width;
    }

    /// The width of the type `INTEGER` in all libraries.
    pub const fn integer_width(&self) -> IntegerWidth {
        self.integer_width
    }

    /// Adds a library.
    ///
    /// # Errors
    ///
    /// Fails if the name isn't a valid library name ([`library_name::parse`]), if it is `work`, or
    /// if an existing library has the same name or one that differs only in case.
    pub fn add_library(
        &mut self,
        name: &str,
        vhdl_standard: VhdlStandard,
        external_path: Option<Utf8PathBuf>,
    ) -> Result<LibraryId, LibraryError> {
        let existing_name = |id: Option<&LibraryId>| {
            id.map(|existing| self.libraries[existing.index()].name.clone())
        };
        let parsed = check_library_name(
            name,
            |key| existing_name(self.libraries_by_key.get(key)),
            |scan_key| existing_name(self.libraries_by_scan_key.get(scan_key)),
        )?;
        let id = LibraryId(id_from_index(self.libraries.len()));
        self.libraries.push(Library {
            name: name.to_owned(),
            scan_key: parsed.scan_key().to_owned(),
            vhdl_standard,
            external_path,
            options: Options::default(),
            files: FxHashMap::default(),
            primary_units: FxHashMap::default(),
            primary_spellings: FxHashMap::default(),
            architectures: FxHashMap::default(),
            package_bodies: FxHashMap::default(),
            has_sv: false,
            sv_definitions: FxHashMap::default(),
            sv_definition_names: FxHashMap::default(),
            sv_packages: FxHashMap::default(),
            sv_package_names: FxHashMap::default(),
            sv_dependencies: Vec::new(),
        });
        self.libraries_by_key.insert(parsed.key().to_owned(), id);
        self.libraries_by_scan_key
            .insert(parsed.scan_key().to_owned(), id);
        Ok(id)
    }

    /// Sets the effective options of `library`'s files.
    pub fn set_library_options(&mut self, library: LibraryId, options: Options) {
        self.libraries[library.index()].options = options;
    }

    /// Adds a VHDL file to `library` and registers its design units.
    ///
    /// `design_file` is `None` if the file couldn't be parsed.
    /// If the library already has a file with this path, that file is returned.
    pub fn add_source_file(
        &mut self,
        library: LibraryId,
        path: &Utf8Path,
        vhdl_standard: Option<VhdlStandard>,
        content_hash: ContentHash,
        design_file: Option<Arc<VhdlDesignFile>>,
    ) -> FileId {
        if let Some(existing) = self.libraries[library.index()].file(path) {
            return existing;
        }
        let id = FileId(id_from_index(self.files.len()));
        // References contain the scan key of a library, so `work` is replaced by it.
        let library_name = self.libraries[library.index()].scan_key.clone();
        let design_units = design_file
            .as_deref()
            .map(design_units_of)
            .unwrap_or_default();
        let dependencies = design_file
            .as_deref()
            .map(|design_file| dependencies_of(design_file, &library_name))
            .unwrap_or_default();
        let file = SourceFile {
            path: path.to_owned(),
            library,
            kind: FileKind::Vhdl,
            vhdl_standard: vhdl_standard
                .unwrap_or_else(|| self.libraries[library.index()].vhdl_standard),
            content_hash,
            design_file,
            design_units,
            dependencies,
            sv_file: None,
            include_hashes: Vec::new(),
        };
        self.register_design_units(id, &file);
        self.libraries[library.index()]
            .files
            .insert(path.to_owned(), id);
        self.files.push(file);
        id
    }

    /// Adds a SystemVerilog or Verilog file to `library` and registers its definitions and
    /// packages.
    ///
    /// `sv_file` is `None` if the file couldn't be scanned.
    /// `include_hashes` becomes [`SourceFile::include_hashes`].
    /// If the library already has a file with this path, that file is returned.
    pub fn add_sv_file(
        &mut self,
        library: LibraryId,
        path: &Utf8Path,
        kind: FileKind,
        content_hash: ContentHash,
        sv_file: Option<Arc<SvDesignFile>>,
        include_hashes: Vec<Option<ContentHash>>,
    ) -> FileId {
        if let Some(existing) = self.libraries[library.index()].file(path) {
            return existing;
        }
        let id = FileId(id_from_index(self.files.len()));
        let file = SourceFile {
            path: path.to_owned(),
            library,
            kind,
            vhdl_standard: self.libraries[library.index()].vhdl_standard,
            content_hash,
            design_file: None,
            design_units: Vec::new(),
            dependencies: Vec::new(),
            sv_file,
            include_hashes,
        };
        self.register_sv_names(id, &file);
        let library = &mut self.libraries[library.index()];
        library.has_sv = true;
        library.files.insert(path.to_owned(), id);
        self.files.push(file);
        id
    }

    /// Registers the definitions and packages of a SystemVerilog or Verilog file, and warns about
    /// duplicates in each of the two name spaces.
    fn register_sv_names(&mut self, id: FileId, file: &SourceFile) {
        let Some(sv_file) = &file.sv_file else {
            return;
        };
        let library = &mut self.libraries[file.library.index()];
        let mut duplicates = Vec::new();
        for definition in &sv_file.definitions {
            let previous = library
                .sv_definitions
                .insert(definition.name.clone(), (definition.kind, id));
            let names = library
                .sv_definition_names
                .entry(definition.name.to_ascii_lowercase())
                .or_default();
            if !names.contains(&definition.name) {
                names.push(definition.name.clone());
            }
            if let Some((_, previous)) = previous {
                duplicates.push((
                    definition.kind.to_string(),
                    &definition.name,
                    definition.name_location,
                    previous,
                ));
            }
        }
        for package in &sv_file.packages {
            let names = library
                .sv_package_names
                .entry(package.name.to_ascii_lowercase())
                .or_default();
            if !names.contains(&package.name) {
                names.push(package.name.clone());
            }
            if let Some(previous) = library.sv_packages.insert(package.name.clone(), id) {
                duplicates.push((
                    "package".to_owned(),
                    &package.name,
                    package.name_location,
                    previous,
                ));
            }
        }
        for (kind, name, location, previous) in duplicates {
            let previous_path = if previous == id {
                &file.path
            } else {
                &self.files[previous.index()].path
            };
            self.diagnostics.push(
                Diagnostic::warning(format!(
                    "{kind} '{name}' previously defined in {previous_path}"
                ))
                .in_file(&file.path)
                .at(location),
            );
        }
    }

    /// Completes the project after all files have been added.
    ///
    /// It derives the [SystemVerilog dependencies](Library::sv_dependencies) of the libraries, and
    /// reports an error for each cycle that it finds between libraries.
    /// It must be called only once, because a second call would report the cycles again.
    pub fn finish(&mut self) {
        let has_sv = self.libraries.iter().any(|library| library.has_sv);
        let vunit_lib = self.find_library(builtins::VUNIT_LIB);
        for index in 0..self.libraries.len() {
            let id = LibraryId(id_from_index(index));
            let dependencies = if self.libraries[index].has_sv {
                self.sv_library_dependencies(id, vunit_lib.filter(|_| has_sv))
            } else {
                Vec::new()
            };
            self.libraries[index].sv_dependencies = dependencies;
        }
        for cycle in self.sv_library_cycles() {
            let diagnostic = self.sv_library_cycle(&cycle);
            self.sv_cycles.push(diagnostic.clone());
            self.diagnostics.push(diagnostic);
        }
    }

    /// Returns the SystemVerilog dependencies of `library`, with the first use of each.
    ///
    /// The [module documentation](self#systemverilog-dependencies) describes the rules.
    /// `vunit_lib` is the library to add last.
    ///
    /// The derivation doesn't look for names in `vunit_lib`, which is added in any case.
    /// The files search it last, so if another library has the name too, they find it there.
    /// Precompiled libraries are never derived, because their units aren't scanned.
    ///
    /// An instance must not add a library that would lead to a cycle through the library clauses of
    /// VHDL files, because [`Self::sv_library_cycles`] doesn't look at library clauses and so
    /// wouldn't report it.
    fn sv_library_dependencies(
        &self,
        library: LibraryId,
        vunit_lib: Option<LibraryId>,
    ) -> Vec<(LibraryId, SvDependencyUse)> {
        let mut dependencies: Vec<(LibraryId, SvDependencyUse)> = Vec::new();
        let mut add = |dependency: LibraryId, first_use: SvDependencyUse| {
            if dependency != library && !dependencies.iter().any(|&(other, _)| other == dependency)
            {
                dependencies.push((dependency, first_use));
            }
        };
        let own = self.library(library);
        if let Some(listed) = &own.options.sv_libraries {
            // Loading the configuration has already reported unknown names.
            for dependency in listed.iter().filter_map(|name| self.find_library(name)) {
                add(dependency, SvDependencyUse::Listed);
            }
        } else {
            let package_library =
                |package: &str| self.sv_package_library(library, vunit_lib, package);
            let interface_library = |name: &str| {
                self.libraries()
                    .find(|&(other, candidate)| {
                        other != library
                            && Some(other) != vunit_lib
                            && matches!(
                                candidate.sv_definitions.get(name),
                                Some((SvDefinitionKind::Interface, _))
                            )
                    })
                    .map(|(other, _)| other)
            };
            let naming_libraries = self.libraries_naming(library);
            for (file_id, file) in self.files() {
                let Some(sv_file) = file.sv_file.as_deref().filter(|_| file.library == library)
                else {
                    continue;
                };
                for package in &sv_file.imports {
                    if let Some(dependency) = package_library(package) {
                        let package = package.clone();
                        add(
                            dependency,
                            SvDependencyUse::Import {
                                file: file_id,
                                package,
                            },
                        );
                    }
                }
                for package in &sv_file.package_references {
                    if let Some(dependency) = package_library(package) {
                        let package = package.clone();
                        add(
                            dependency,
                            SvDependencyUse::PackageReference {
                                file: file_id,
                                package,
                            },
                        );
                    }
                }
                for name in &sv_file.instances {
                    if own.sv_definitions.contains_key(name) {
                        continue;
                    }
                    if let Some(dependency) = interface_library(name) {
                        add(
                            dependency,
                            SvDependencyUse::Interface {
                                file: file_id,
                                interface: name.clone(),
                            },
                        );
                    } else if !own.has_primary_unit(UnitKind::Entity, name)
                        && let Some(dependency) =
                            self.sv_instance_library(library, vunit_lib, &naming_libraries, name)
                    {
                        add(
                            dependency,
                            SvDependencyUse::Instance {
                                file: file_id,
                                name: name.clone(),
                            },
                        );
                    }
                }
            }
        }
        if let Some(vunit_lib) = vunit_lib {
            add(vunit_lib, SvDependencyUse::VunitLib);
        }
        dependencies
    }

    /// Returns the library that an import of `package`, or a reference to it, in a file of
    /// `library` adds to the derived SystemVerilog dependencies.
    ///
    /// There is none if `library` itself has a SystemVerilog or VHDL package of the name.
    /// Otherwise, a SystemVerilog package in any library wins over a VHDL package, which must have
    /// exactly the same spelling (`doc/mixed_language.md` MX10.3).
    /// `vunit_lib` isn't searched.
    fn sv_package_library(
        &self,
        library: LibraryId,
        vunit_lib: Option<LibraryId>,
        package: &str,
    ) -> Option<LibraryId> {
        let own = self.library(library);
        if own.sv_packages.contains_key(package) || own.vhdl_package_by_spelling(package).is_some()
        {
            return None;
        }
        let others = || {
            self.libraries()
                .filter(|&(other, _)| other != library && Some(other) != vunit_lib)
        };
        others()
            .find(|(_, candidate)| candidate.sv_packages.contains_key(package))
            .or_else(|| {
                others()
                    .find(|(_, candidate)| candidate.vhdl_package_by_spelling(package).is_some())
            })
            .map(|(other, _)| other)
    }

    /// Returns the other libraries whose VHDL files name `library` in a library clause.
    fn libraries_naming(&self, library: LibraryId) -> FxHashSet<LibraryId> {
        let name = &self.library(library).scan_key;
        self.files()
            .filter(|(_, file)| file.library != library && file.library_clauses().contains(name))
            .map(|(_, file)| file.library)
            .collect()
    }

    /// Returns the library that an instance `name` in `library` adds to the derived SystemVerilog
    /// dependencies.
    ///
    /// This is the only library other than `library` and `vunit_lib` with a definition or an entity
    /// to which the instance can bind.
    /// If there are several, none is added.
    /// Configurations count only if no such library exists and `library` has no configuration of
    /// the name itself.
    /// A configuration therefore never makes the name of another unit ambiguous.
    ///
    /// Two cases add nothing:
    ///
    /// - Another library defines an interface `name`.
    /// - The only library found is one of `naming_libraries`, whose VHDL files name `library` in a
    ///   library clause. The two libraries would depend on each other in a cycle, which hydrolyze
    ///   can't load.
    ///
    /// The caller has already checked that `library` itself has no definition or entity `name`.
    fn sv_instance_library(
        &self,
        library: LibraryId,
        vunit_lib: Option<LibraryId>,
        naming_libraries: &FxHashSet<LibraryId>,
        name: &str,
    ) -> Option<LibraryId> {
        if self.libraries().any(|(other, candidate)| {
            other != library
                && matches!(
                    candidate.sv_definitions.get(name),
                    Some((SvDefinitionKind::Interface, _))
                )
        }) {
            return None;
        }
        let others = |defines: &dyn Fn(&Library) -> bool| -> Vec<LibraryId> {
            self.libraries()
                .filter(|&(other, candidate)| {
                    other != library && Some(other) != vunit_lib && defines(candidate)
                })
                .map(|(other, _)| other)
                .collect()
        };
        let configures =
            |candidate: &Library| candidate.has_primary_unit(UnitKind::Configuration, name);
        let mut candidates = others(&|candidate| candidate.has_definition_or_entity(name));
        if candidates.is_empty() && !configures(self.library(library)) {
            candidates = others(&configures);
        }
        match *candidates.as_slice() {
            [other] if !naming_libraries.contains(&other) => Some(other),
            _ => None,
        }
    }

    /// Returns the other libraries whose SystemVerilog units the VHDL files of `library` refer to.
    ///
    /// Each library comes with the first reference to it, and the file of this reference.
    /// Only references for which [`Self::sv_unit_of_reference`] finds a unit count.
    fn view_dependencies(&self, library: LibraryId) -> Vec<(LibraryId, FileId, &VhdlReference)> {
        let mut dependencies: Vec<(LibraryId, FileId, &VhdlReference)> = Vec::new();
        for (file_id, file) in self.files() {
            if file.library != library {
                continue;
            }
            for reference in &file.dependencies {
                if let Some(dependency) = self.find_library_reference(&reference.library)
                    && dependency != library
                    && !dependencies.iter().any(|&(other, ..)| other == dependency)
                    && self.sv_unit_of_reference(dependency, reference).is_some()
                {
                    dependencies.push((dependency, file_id, reference));
                }
            }
        }
        dependencies
    }

    /// Returns cycles of libraries that depend on each other.
    ///
    /// The edges are the SystemVerilog dependencies and the [view
    /// dependencies](Self::view_dependencies).
    /// A depth-first search adds a cycle whenever it reaches a library that is already on its
    /// current path, so it finds at least one cycle if there are any.
    /// A cycle starts with the library that the search reached first.
    fn sv_library_cycles(&self) -> Vec<Vec<LibraryId>> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum State {
            New,
            OnPath,
            Done,
        }
        fn visit(
            project: &Project,
            library: LibraryId,
            states: &mut [State],
            path: &mut Vec<LibraryId>,
            cycles: &mut Vec<Vec<LibraryId>>,
        ) {
            states[library.index()] = State::OnPath;
            path.push(library);
            let mut dependencies: Vec<LibraryId> =
                project.library(library).sv_dependencies().collect();
            for (dependency, ..) in project.view_dependencies(library) {
                if !dependencies.contains(&dependency) {
                    dependencies.push(dependency);
                }
            }
            for dependency in dependencies {
                match states[dependency.index()] {
                    State::New => visit(project, dependency, states, path, cycles),
                    State::OnPath => {
                        if let Some(start) = path.iter().position(|&other| other == dependency) {
                            cycles.push(path[start..].to_vec());
                        }
                    },
                    State::Done => {},
                }
            }
            path.pop();
            states[library.index()] = State::Done;
        }
        let mut states = vec![State::New; self.libraries.len()];
        let mut cycles = Vec::new();
        for (library, _) in self.libraries() {
            if states[library.index()] == State::New {
                visit(self, library, &mut states, &mut Vec::new(), &mut cycles);
            }
        }
        cycles
    }

    /// Returns the error for a cycle that [`Self::sv_library_cycles`] found.
    ///
    /// The message names the libraries, and the reason for each edge: the first use in a file, the
    /// `sv-libraries` list, or the VHDL reference.
    fn sv_library_cycle(&self, cycle: &[LibraryId]) -> Diagnostic {
        let mut edges = Vec::new();
        let mut first_file = None;
        let (mut sv_edge, mut view_edge) = (false, false);
        for (index, &library) in cycle.iter().enumerate() {
            let next = cycle[(index + 1) % cycle.len()];
            let name = &self.library(library).name;
            let next_name = &self.library(next).name;
            let first_use = self
                .library(library)
                .sv_dependencies
                .iter()
                .find(|&&(dependency, _)| dependency == next)
                .map(|(_, first_use)| first_use);
            sv_edge |= first_use.is_some();
            let file_path = |file: &FileId| self.file(*file).path.as_str();
            let view_use = || {
                self.view_dependencies(library)
                    .into_iter()
                    .find(|&(dependency, ..)| dependency == next)
                    .map(|(_, file, reference)| (file, reference))
            };
            let reason = match first_use {
                None if let Some((file, reference)) = view_use() => {
                    view_edge = true;
                    first_file.get_or_insert(file);
                    let what = if reference.is_entity_reference() {
                        "instantiates module"
                    } else {
                        "uses package"
                    };
                    format!(
                        "{} {what} '{}' of '{next_name}'",
                        file_path(&file),
                        reference.spelling
                    )
                },
                Some(SvDependencyUse::Listed) | None => {
                    format!("its 'sv-libraries' list names '{next_name}'")
                },
                Some(SvDependencyUse::Import { file, package }) => {
                    first_file.get_or_insert(*file);
                    format!(
                        "{} imports package '{package}' of '{next_name}'",
                        file_path(file)
                    )
                },
                Some(SvDependencyUse::PackageReference { file, package }) => {
                    first_file.get_or_insert(*file);
                    format!(
                        "{} refers to package '{package}' of '{next_name}'",
                        file_path(file)
                    )
                },
                Some(SvDependencyUse::Interface { file, interface }) => {
                    first_file.get_or_insert(*file);
                    format!(
                        "{} uses interface '{interface}' of '{next_name}'",
                        file_path(file)
                    )
                },
                Some(SvDependencyUse::Instance {
                    file,
                    name: instance,
                }) => {
                    first_file.get_or_insert(*file);
                    format!(
                        "{} instantiates '{instance}' of '{next_name}'",
                        file_path(file)
                    )
                },
                Some(SvDependencyUse::VunitLib) => {
                    format!("it searches '{next_name}' like every SystemVerilog library")
                },
            };
            edges.push(format!(
                "library '{name}' depends on '{next_name}': {reason}"
            ));
        }
        let names: Vec<&str> = cycle
            .iter()
            .chain(cycle.first())
            .map(|&library| self.library(library).name.as_str())
            .collect();
        let diagnostic = Diagnostic::error(library_cycle_message(
            &names.join(" -> "),
            &edges.join("; "),
            sv_edge,
            view_edge,
        ));
        match first_file {
            Some(file) => diagnostic.in_file(&self.file(file).path),
            None => diagnostic,
        }
    }

    /// The errors for cycles between libraries that [`Self::finish`] found.
    ///
    /// [`Self::diagnostics`] contains them too.
    pub fn sv_library_cycle_errors(&self) -> &[Diagnostic] {
        &self.sv_cycles
    }

    /// Returns the `risim analyze` arguments for the files of `library`, which follow from its
    /// options.
    ///
    /// For a library with SystemVerilog or Verilog files, its [SystemVerilog
    /// dependencies](Library::sv_dependencies) replace the option `sv-libraries`.
    /// Any other library gets only the options that apply to VHDL ([`Options::without_sv_keys`]).
    pub fn analyze_args(&self, library: LibraryId) -> Vec<String> {
        self.analyze_args_searching(library, |_| true)
    }

    /// Returns the same as [`Self::analyze_args`], but only with the SystemVerilog dependencies for
    /// which `searched` returns `true`.
    pub fn analyze_args_searching(
        &self,
        library: LibraryId,
        mut searched: impl FnMut(LibraryId) -> bool,
    ) -> Vec<String> {
        let library = self.library(library);
        if !library.has_sv {
            return library.options.without_sv_keys().analyze_args();
        }
        let mut options = library.options.clone();
        options.sv_libraries = Some(
            library
                .sv_dependencies()
                .filter(|&dependency| searched(dependency))
                .map(|dependency| self.library(dependency).name.clone())
                .collect(),
        );
        options.analyze_args()
    }

    /// Registers the design units of a VHDL file, and warns about duplicates
    /// (`Library.add_vhdl_design_units`).
    fn register_design_units(&mut self, id: FileId, file: &SourceFile) {
        let library = &mut self.libraries[file.library.index()];
        let mut duplicates = Vec::new();
        for unit in &file.design_units {
            let previous = match unit.kind {
                kind @ (UnitKind::Entity
                | UnitKind::Package
                | UnitKind::Context
                | UnitKind::Configuration
                | UnitKind::VerificationUnit) => {
                    library
                        .primary_spellings
                        .insert(unit.name.clone(), unit.spelling.clone());
                    library
                        .primary_units
                        .insert(unit.name.clone(), PrimaryUnit { kind, file: id })
                        .map(|previous| previous.file)
                },
                UnitKind::Architecture => {
                    let entity = unit.primary_unit.clone().unwrap_or_default();
                    let architectures = library.architectures.entry(entity).or_default();
                    if let Some((_, previous_file)) = architectures
                        .iter_mut()
                        .find(|(name, _)| *name == unit.name)
                    {
                        // A redefinition keeps the original position, as in the `dict` of upstream.
                        Some(std::mem::replace(previous_file, id))
                    } else {
                        architectures.push((unit.name.clone(), id));
                        None
                    }
                },
                UnitKind::PackageBody => library.package_bodies.insert(unit.name.clone(), id),
            };
            if let Some(previous) = previous {
                duplicates.push((unit, previous));
            }
        }
        for (unit, previous) in duplicates {
            let previous_path = if previous == id {
                &file.path
            } else {
                &self.files[previous.index()].path
            };
            self.diagnostics.push(
                Diagnostic::warning(format!(
                    "{} '{}' previously defined in {previous_path}",
                    unit.kind, unit.name
                ))
                .in_file(&file.path)
                .at(Some(unit.range)),
            );
        }
    }

    /// The libraries, in the order they were added.
    pub fn libraries(&self) -> impl ExactSizeIterator<Item = (LibraryId, &Library)> {
        self.libraries
            .iter()
            .enumerate()
            .map(|(index, library)| (LibraryId(id_from_index(index)), library))
    }

    /// The library `id`.
    pub fn library(&self, id: LibraryId) -> &Library {
        &self.libraries[id.index()]
    }

    /// The library with the name `name`, as written in a configuration.
    ///
    /// The case of a basic identifier doesn't matter, but that of an extended identifier does.
    pub fn find_library(&self, name: &str) -> Option<LibraryId> {
        let name = library_name::parse(name).ok()?;
        self.libraries_by_key.get(name.key()).copied()
    }

    /// The library that a library clause or a reference of the dependency scan names.
    ///
    /// `name` is a [scan key](LibraryName::scan_key), which is in lowercase.
    pub fn find_library_reference(&self, name: &str) -> Option<LibraryId> {
        self.libraries_by_scan_key.get(name).copied()
    }

    /// The source files, in the order they were added.
    pub fn files(&self) -> impl ExactSizeIterator<Item = (FileId, &SourceFile)> {
        self.files
            .iter()
            .enumerate()
            .map(|(index, file)| (FileId(id_from_index(index)), file))
    }

    /// The source file `id`.
    pub fn file(&self, id: FileId) -> &SourceFile {
        &self.files[id.index()]
    }

    /// The problems found in the project.
    ///
    /// These are warnings about duplicate design units, SystemVerilog definitions, and packages,
    /// and errors for cycles between libraries.
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Builds the dependency graph between the files (`Project.create_dependency_graph`).
    ///
    /// The graph always contains the analysis dependencies; see the [module
    /// documentation](self#dependencies-between-files).
    /// Among them are those of PSL:
    ///
    /// - A verification unit depends on the units that it inherits, on the default `vmode` of its
    ///   library, and on the entity that it is bound to. It also depends on the architecture that
    ///   the binding names, or else on all architectures of the entity.
    /// - A configuration depends on the verification units that its `use vunit` names, and on the
    ///   default `vmode` of their libraries.
    ///
    /// With `implementation_dependencies`, the graph also contains the implementation dependencies:
    ///
    /// - The user of a package depends on the body of the package.
    /// - An instantiation of an entity that names no architecture depends on all architectures of
    ///   the entity.
    /// - A component instantiation depends on the matching entities or SystemVerilog modules
    ///   (`component_dependencies`).
    /// - A SystemVerilog instance depends on the definitions, entities, and configurations of its
    ///   name (`sv_implementation_dependencies`).
    ///
    /// This larger graph shows which files a testbench needs.
    /// [`Self::needed_files`] uses it, and adds the verification units that apply to these files.
    pub fn dependency_graph(&self, implementation_dependencies: bool) -> DependencyAnalysis {
        let mut analysis = DependencyAnalysis {
            graph: DependencyGraph::new(),
            diagnostics: Vec::new(),
        };
        for (id, _) in self.files() {
            analysis.graph.add_node(id);
        }
        for (id, file) in self.files() {
            for dependency in self.reference_dependencies(
                file,
                implementation_dependencies,
                &mut analysis.diagnostics,
            ) {
                self.add_dependency(&mut analysis.graph, dependency, id);
            }
        }
        for (id, file) in self.files() {
            for dependency in self.secondary_unit_dependencies(file) {
                self.add_dependency(&mut analysis.graph, dependency, id);
            }
            for dependency in self.sv_analysis_dependencies(file) {
                self.add_dependency(&mut analysis.graph, dependency, id);
            }
            for dependency in self.default_vmode_dependencies(file) {
                self.add_dependency(&mut analysis.graph, dependency, id);
            }
        }
        if implementation_dependencies {
            for (id, file) in self.files() {
                for dependency in self.component_dependencies(id, file) {
                    self.add_dependency(&mut analysis.graph, dependency, id);
                }
                for dependency in self.sv_implementation_dependencies(file) {
                    self.add_dependency(&mut analysis.graph, dependency, id);
                }
            }
        }
        analysis
    }

    fn add_dependency(
        &self,
        graph: &mut DependencyGraph<FileId>,
        dependency: FileId,
        dependent: FileId,
    ) {
        // A file that is in two libraries doesn't depend on itself.
        if self.file(dependency).path == self.file(dependent).path {
            return;
        }
        if graph.add_dependency(dependency, dependent) {
            tracing::trace!(
                dependent = %self.file(dependent).path,
                dependency = %self.file(dependency).path,
                "adding dependency"
            );
        }
    }

    /// Returns the files of the units that the references of a VHDL file name
    /// (`_find_other_vhdl_design_unit_dependencies`).
    ///
    /// It adds an error to `diagnostics` for each entity that has several architectures, and that
    /// the file instantiates directly without naming one.
    /// With `implementation_dependencies`, such an instantiation depends on all architectures
    /// instead.
    fn reference_dependencies(
        &self,
        file: &SourceFile,
        implementation_dependencies: bool,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Vec<FileId> {
        let mut result = Vec::new();
        // Each ambiguous entity is reported once per file, however often it is instantiated.
        let mut ambiguous: FxHashSet<(&str, &str)> = FxHashSet::default();
        for reference in &file.dependencies {
            let Some(library_id) = self.find_library_reference(&reference.library) else {
                if !BUILTIN_LIBRARIES.contains(&reference.library.as_str()) {
                    tracing::warn!(file = %file.path, library = %reference.library, "failed to find library");
                }
                continue;
            };
            let library = self.library(library_id);
            let Some(primary_unit) = library.primary_unit(&reference.design_unit) else {
                if let Some(found) = self.sv_unit_of_reference(library_id, reference) {
                    result.extend_from_slice(found.files());
                    continue;
                }
                // A selected name may also be an element of a record object that has the name of a
                // library.
                if !library.is_external() && reference.reference_type != ReferenceType::SelectedName
                {
                    tracing::warn!(
                        file = %file.path,
                        unit = %reference.design_unit,
                        library = %library.name,
                        "failed to find a primary design unit"
                    );
                }
                continue;
            };
            result.push(primary_unit.file);

            if reference.is_entity_reference() {
                let architectures = library.architectures(&reference.design_unit);
                let names: Vec<Option<&str>> = if reference.references_all_names_within()
                    || (reference.name_within.is_none() && implementation_dependencies)
                {
                    architectures
                        .iter()
                        .map(|(name, _)| Some(name.as_str()))
                        .collect()
                } else {
                    vec![reference.name_within.as_deref()]
                };
                for name in names {
                    let Some(name) = name else {
                        if architectures.len() > 1
                            && ambiguous.insert((&reference.library, &reference.design_unit))
                        {
                            diagnostics.push(self.ambiguous_architecture(
                                file,
                                reference,
                                architectures,
                            ));
                        }
                        continue;
                    };
                    if let Some(&(_, architecture_file)) = architectures
                        .iter()
                        .find(|(candidate, _)| candidate == name)
                    {
                        result.push(architecture_file);
                    } else {
                        tracing::warn!(
                            file = %file.path,
                            architecture = %name,
                            entity = %format!("{}.{}", library.name, reference.design_unit),
                            "failed to find architecture"
                        );
                    }
                }
            } else if reference.is_package_reference()
                && implementation_dependencies
                && let Some(body) = library.package_body(&reference.design_unit)
            {
                result.push(body);
            }
        }
        result
    }

    /// Returns the files of the default `vmode`s that a file depends on.
    ///
    /// The default `vmode` of a library applies to every verification unit of the library (PSL
    /// 7.2).
    /// So the file depends on the default `vmode` of its own library if it has any other
    /// verification unit, and on that of each library with a verification unit that it names.
    fn default_vmode_dependencies(&self, file: &SourceFile) -> Vec<FileId> {
        let own = file.design_file.as_ref().is_some_and(|design_file| {
            design_file
                .verification_units
                .iter()
                .any(|unit| unit.identifier != DEFAULT_VMODE)
        });
        let named = file
            .dependencies
            .iter()
            .filter(|reference| reference.reference_type == ReferenceType::VerificationUnit)
            .filter_map(|reference| self.find_library_reference(&reference.library));
        let mut libraries: Vec<LibraryId> = own.then_some(file.library).into_iter().collect();
        for library in named {
            if !libraries.contains(&library) {
                libraries.push(library);
            }
        }
        libraries
            .into_iter()
            .filter_map(|library| self.library(library).primary_unit(DEFAULT_VMODE))
            .filter(|unit| unit.kind == UnitKind::VerificationUnit)
            .map(|unit| unit.file)
            .collect()
    }

    /// Returns the SystemVerilog unit, or the ambiguous units, that a VHDL reference into `library`
    /// names through a view.
    ///
    /// An entity aspect names a definition, and a use clause or a selected name names a package
    /// (`doc/mixed_language.md` MX3.6 and MX10.1).
    /// There is no result if `library` has a VHDL primary unit of the name.
    ///
    /// Like hydrolyze, this function searches only `library`, and compares the
    /// [spelling](VhdlReference::spelling) of the reference by the rule of [`Self::sv_name_match`].
    fn sv_unit_of_reference(
        &self,
        library: LibraryId,
        reference: &VhdlReference,
    ) -> Option<SvMatch> {
        let space = match reference.reference_type {
            ReferenceType::Entity => SvNameSpace::Definitions,
            ReferenceType::Package | ReferenceType::SelectedName => SvNameSpace::Packages,
            ReferenceType::Context
            | ReferenceType::Configuration
            | ReferenceType::VerificationUnit => return None,
        };
        if self
            .library(library)
            .primary_unit(&reference.design_unit)
            .is_some()
        {
            return None;
        }
        self.sv_name_match(&[library], &reference.spelling, space)
    }

    /// Returns the SystemVerilog units of `space` that a VHDL identifier matches
    /// (`doc/mixed_language.md` MX3.2).
    ///
    /// `spelling` is the identifier as written.
    /// The rule is the one by which hydrolyze binds a component by its name:
    ///
    /// 1. A unit with exactly this spelling wins, in the first of the `libraries` that has one.
    /// 2. Otherwise, the case of a basic identifier is ignored. The first library with matching
    ///    units decides, and all of them are returned if there are several.
    ///
    /// An extended identifier matches only by the first step, without its backslashes.
    fn sv_name_match(
        &self,
        libraries: &[LibraryId],
        spelling: &str,
        space: SvNameSpace,
    ) -> Option<SvMatch> {
        let (name, extended) = sv_name_of(spelling);
        if let Some(file) = libraries
            .iter()
            .find_map(|&library| self.library(library).sv_unit(space, &name))
        {
            return Some(SvMatch::Exact(file));
        }
        if extended {
            return None;
        }
        libraries.iter().find_map(|&library| {
            let mut found = self.library(library).sv_units_folded(space, &name);
            match found.len() {
                0 => None,
                1 => found.pop().map(SvMatch::Folded),
                _ => Some(SvMatch::Ambiguous(found)),
            }
        })
    }

    fn ambiguous_architecture(
        &self,
        file: &SourceFile,
        reference: &VhdlReference,
        architectures: &[(String, FileId)],
    ) -> Diagnostic {
        let choices: Vec<String> = architectures
            .iter()
            .map(|(name, architecture_file)| {
                format!("{name} ({})", self.file(*architecture_file).path)
            })
            .collect();
        Diagnostic::error(format!(
            "ambiguous direct entity instantiation of {}.{}: remove all but one architecture or \
             specify one of: {}",
            reference.library,
            reference.design_unit,
            choices.join(", ")
        ))
        .in_file(&file.path)
    }

    /// Returns the files that a SystemVerilog or Verilog file needs for its analysis.
    ///
    /// These are the files of the packages that it imports or refers to, and of the interfaces that
    /// it uses.
    /// The search order is that of [`Self::sv_search`], as in hydrolyze.
    /// If no searched library has a SystemVerilog package of the name, the name can refer to a VHDL
    /// package ([`Self::vhdl_package_of_sv_name`]).
    ///
    /// The scanner can't distinguish interface ports from instances, so it lists both as instances.
    /// Such a name counts as an interface if the first definition of this name is one.
    fn sv_analysis_dependencies(&self, file: &SourceFile) -> Vec<FileId> {
        let Some(sv_file) = &file.sv_file else {
            return Vec::new();
        };
        let search = self.sv_search(file.library);
        let packages = sv_file
            .imports
            .iter()
            .chain(&sv_file.package_references)
            .filter_map(|package| {
                search
                    .iter()
                    .find_map(|&library| self.library(library).sv_package(package))
                    .or_else(|| {
                        self.vhdl_package_of_sv_name(&search, package)
                            .map(|(_, _, found)| found)
                    })
            });
        let interfaces = sv_file.instances.iter().filter_map(|name| {
            match search
                .iter()
                .find_map(|&library| self.library(library).sv_definition(name))
            {
                Some((SvDefinitionKind::Interface, interface)) => Some(interface),
                _ => None,
            }
        });
        packages.chain(interfaces).collect()
    }

    /// Returns the libraries that the SystemVerilog files of `library` search, in order: the
    /// library itself, and then its [SystemVerilog dependencies](Library::sv_dependencies).
    fn sv_search(&self, library: LibraryId) -> Vec<LibraryId> {
        let mut search = vec![library];
        for dependency in self.library(library).sv_dependencies() {
            if !search.contains(&dependency) {
                search.push(dependency);
            }
        }
        search
    }

    /// Returns the VHDL package that an import or a package reference in SystemVerilog names
    /// through a view (`doc/mixed_language.md` MX10.3).
    ///
    /// This is the first package in the libraries `search` with exactly this spelling
    /// ([`Library::vhdl_package_by_spelling`]).
    /// The result consists of its library, its lowercase name, and its file.
    /// There is none if any of these libraries has a SystemVerilog package of the name.
    fn vhdl_package_of_sv_name(
        &self,
        search: &[LibraryId],
        package: &str,
    ) -> Option<(LibraryId, String, FileId)> {
        if search
            .iter()
            .any(|&library| self.library(library).sv_package(package).is_some())
        {
            return None;
        }
        search.iter().find_map(|&library| {
            self.library(library)
                .vhdl_package_by_spelling(package)
                .map(|(name, file)| (library, name, file))
        })
    }

    /// Returns the implementation dependencies of a SystemVerilog or Verilog file
    /// (`_find_verilog_module_dependencies`).
    ///
    /// An instance depends on every unit to which it may bind:
    ///
    /// - the first definition of its name
    /// - the first VHDL entity or configuration of its name, regardless of case, and all
    ///   architectures of the entity
    ///
    /// The imports and package references depend on the bodies of the VHDL packages that they name
    /// ([`Self::vhdl_package_of_sv_name`]).
    ///
    /// The search order is that of [`Self::sv_search`], as in the binding of hydrolyze.
    /// Upstream searches all libraries instead.
    fn sv_implementation_dependencies(&self, file: &SourceFile) -> Vec<FileId> {
        let Some(sv_file) = &file.sv_file else {
            return Vec::new();
        };
        let search = self.sv_search(file.library);
        let mut result = Vec::new();
        for package in sv_file.imports.iter().chain(&sv_file.package_references) {
            if let Some((library, name, _)) = self.vhdl_package_of_sv_name(&search, package)
                && let Some(body) = self.library(library).package_body(&name)
            {
                result.push(body);
            }
        }
        for name in &sv_file.instances {
            if let Some((_, definition)) = search
                .iter()
                .find_map(|&library| self.library(library).sv_definition(name))
            {
                result.push(definition);
            }
            let vhdl_name = name.to_ascii_lowercase();
            if let Some((library, unit)) = search.iter().find_map(|&library| {
                let library = self.library(library);
                Some((library, library.instantiable_unit(&vhdl_name)?))
            }) {
                result.push(unit.file);
                // A configuration has no architectures here. Its own file depends on those of its
                // entity.
                result.extend(library.architectures(&vhdl_name).iter().map(|&(_, id)| id));
            }
        }
        result
    }

    /// Returns the files of the primary units to which the secondary units of `file` belong
    /// (`_find_primary_secondary_design_unit_dependencies`).
    fn secondary_unit_dependencies(&self, file: &SourceFile) -> Vec<FileId> {
        let library = self.library(file.library);
        file.design_units
            .iter()
            .filter(|unit| !unit.kind.is_primary())
            .filter_map(|unit| {
                let primary_name = unit.primary_unit.as_deref().unwrap_or_default();
                let found = library.primary_unit(primary_name);
                if found.is_none() {
                    tracing::warn!(
                        file = %file.path,
                        unit = %primary_name,
                        library = %library.name,
                        "failed to find a primary design unit"
                    );
                }
                found.map(|primary| primary.file)
            })
            .collect()
    }

    /// Returns the files of the entities or modules to which the component instantiations of a file
    /// may bind (`_find_component_design_unit_dependencies`).
    ///
    /// A component matches the entities with its simple name in all [visible
    /// libraries](Self::visible_libraries), and the file depends on these entities and all their
    /// architectures.
    /// This also applies to `pkg.comp` and `lib.pkg.comp`, because the default binding first looks
    /// for a visible entity with the simple name of the component (LRM 7.3.3).
    /// The library of the package is visible in both cases: for `pkg`, there is a `use` clause, and
    /// for `lib.pkg.comp`, the parser adds a package reference.
    /// Other kinds of primary units don't match.
    ///
    /// Without such an entity, the component can match a SystemVerilog definition, as in the
    /// default binding of hydrolyze (`doc/mixed_language.md` MX3.1 to MX3.3).
    /// The [spelling in the component's declaration](Self::component_declaration) decides, by the
    /// rule of [`Self::sv_name_match`].
    /// The search covers the libraries of `use L.all` and `use L.name`, and then the library of the
    /// declaration.
    /// If several definitions match only in case, the file depends on all of them.
    fn component_dependencies(&self, file_id: FileId, file: &SourceFile) -> Vec<FileId> {
        let instantiations = file.component_instantiations();
        if instantiations.is_empty() {
            return Vec::new();
        }
        let references = self.context_references(file_id, file);
        let libraries = self.visible_libraries(file.library, &references);
        let use_libraries = self.use_libraries(&references);
        let mut result = Vec::new();
        for instantiation in instantiations {
            let component = instantiation.component.as_str();
            let mut found = false;
            for &library_id in &libraries {
                let library = self.library(library_id);
                if let Some(primary) = library.primary_unit(component)
                    && primary.kind == UnitKind::Entity
                {
                    found = true;
                    result.push(primary.file);
                    result.extend(library.architectures(component).iter().map(|&(_, id)| id));
                }
            }
            if !found {
                let (spelling, declaration_library) =
                    self.component_declaration(file_id, file, instantiation, &references);
                let mut search = use_libraries.clone();
                if !search.contains(&declaration_library) {
                    search.push(declaration_library);
                }
                if let Some(matched) =
                    self.sv_name_match(&search, &spelling, SvNameSpace::Definitions)
                {
                    found = true;
                    result.extend_from_slice(matched.files());
                }
            }
            if !found {
                tracing::debug!(
                    file = %file.path,
                    %component,
                    "failed to find a matching entity or module for component"
                );
            }
        }
        result
    }

    /// Returns the spelling of an instantiated component in its declaration, and the library of the
    /// file with the declaration.
    ///
    /// For `pkg.comp` and `lib.pkg.comp`, the declaration is in the named package.
    /// Otherwise, these files are searched, in this order:
    ///
    /// 1. the file itself
    /// 2. the files of the primary units to which its secondary units belong
    /// 3. the files of the packages in `references`, the [context
    ///    references](Self::context_references) of the file
    ///
    /// If no declaration is found, the result is the lowercase name in the instantiation, and the
    /// library of the file.
    fn component_declaration(
        &self,
        file_id: FileId,
        file: &SourceFile,
        instantiation: &VhdlComponentInstantiation,
        references: &[&VhdlReference],
    ) -> (String, LibraryId) {
        let declared_in = |id: FileId| {
            self.file(id)
                .design_file
                .as_deref()
                .into_iter()
                .flat_map(|design_file| &design_file.component_declarations)
                .find(|declaration| declaration.identifier == instantiation.component)
                .map(|declaration| (declaration.declared_name.clone(), self.file(id).library))
        };
        let package_file = |library: Option<LibraryId>, package: &str| {
            let library = library?;
            let unit = self.library(library).primary_unit(package)?;
            (unit.kind == UnitKind::Package).then_some(unit.file)
        };
        let library_of = |name: &str| {
            if name == "work" {
                Some(file.library)
            } else {
                self.find_library_reference(name)
            }
        };
        let candidates: Vec<FileId> = if let Some(package) = &instantiation.package {
            let library = match &instantiation.library {
                Some(library) => library_of(library),
                None => references
                    .iter()
                    .find(|reference| {
                        reference.is_package_reference() && reference.design_unit == *package
                    })
                    .and_then(|reference| self.find_library_reference(&reference.library))
                    .or(Some(file.library)),
            };
            package_file(library, package).into_iter().collect()
        } else {
            let own_library = self.library(file.library);
            let primary_files = file
                .design_units
                .iter()
                .filter(|unit| !unit.kind.is_primary())
                .filter_map(|unit| {
                    own_library
                        .primary_unit(unit.primary_unit.as_deref().unwrap_or_default())
                        .map(|primary| primary.file)
                });
            let package_files = references
                .iter()
                .filter(|reference| reference.reference_type == ReferenceType::Package)
                .filter_map(|reference| {
                    package_file(
                        self.find_library_reference(&reference.library),
                        &reference.design_unit,
                    )
                });
            std::iter::once(file_id)
                .chain(primary_files)
                .chain(package_files)
                .collect()
        };
        candidates
            .into_iter()
            .find_map(declared_in)
            .unwrap_or_else(|| (instantiation.component.clone(), file.library))
    }

    /// Returns the references of the context clauses that apply to a file.
    ///
    /// They come from the file itself, from the files with the primary units of its secondary
    /// units, and from the files with the context declarations that any of these reference.
    /// The scan works per file and not per design unit, so the result contains all references of
    /// these files.
    ///
    /// Context clauses of used packages don't apply (LRM 12.4, Note 2).
    fn context_references<'a>(
        &'a self,
        file_id: FileId,
        file: &'a SourceFile,
    ) -> Vec<&'a VhdlReference> {
        let own_library = self.library(file.library);
        let mut reference_lists: Vec<&[VhdlReference]> = vec![&file.dependencies];
        // The primary unit of a secondary unit is often in the same file.
        let mut visited: FxHashSet<FileId> = FxHashSet::from_iter([file_id]);
        for unit in file
            .design_units
            .iter()
            .filter(|unit| !unit.kind.is_primary())
        {
            let primary_name = unit.primary_unit.as_deref().unwrap_or_default();
            if let Some(primary) = own_library.primary_unit(primary_name)
                && visited.insert(primary.file)
            {
                reference_lists.push(&self.file(primary.file).dependencies);
            }
        }
        let mut references = Vec::new();
        let mut index = 0;
        while let Some(&list) = reference_lists.get(index) {
            index += 1;
            for reference in list {
                references.push(reference);
                if reference.reference_type == ReferenceType::Context
                    && let Some(library_id) = self.find_library_reference(&reference.library)
                    && let library = self.library(library_id)
                    && !library.is_external()
                    && let Some(primary) = library.primary_unit(&reference.design_unit)
                    && primary.kind == UnitKind::Context
                    && visited.insert(primary.file)
                {
                    reference_lists.push(&self.file(primary.file).dependencies);
                }
            }
        }
        references
    }

    /// Returns the libraries that the [context references](Self::context_references) of a file make
    /// visible.
    ///
    /// The first one is `library`, the file's own library.
    /// The others follow in the order of the first package or context reference that names them.
    /// Precompiled libraries are left out.
    ///
    /// The result can contain a library too many.
    /// Package instantiations also create package references, although they don't make their
    /// library visible.
    fn visible_libraries(
        &self,
        library: LibraryId,
        references: &[&VhdlReference],
    ) -> Vec<LibraryId> {
        let mut libraries = vec![library];
        for reference in references {
            if !matches!(
                reference.reference_type,
                ReferenceType::Package | ReferenceType::Context
            ) {
                continue;
            }
            let Some(library_id) = self.find_library_reference(&reference.library) else {
                continue;
            };
            if !self.library(library_id).is_external() && !libraries.contains(&library_id) {
                libraries.push(library_id);
            }
        }
        libraries
    }

    /// Returns the libraries of the use clauses `use L.all` and `use L.name`, in the order of
    /// `references`.
    ///
    /// A component without a matching entity searches them for a SystemVerilog definition
    /// (`doc/mixed_language.md` MX3.1).
    /// Precompiled libraries are left out.
    fn use_libraries(&self, references: &[&VhdlReference]) -> Vec<LibraryId> {
        let mut libraries = Vec::new();
        for reference in references {
            if reference.reference_type != ReferenceType::Package || reference.name_within.is_some()
            {
                continue;
            }
            if let Some(library) = self.find_library_reference(&reference.library)
                && !self.library(library).is_external()
                && !libraries.contains(&library)
            {
                libraries.push(library);
            }
        }
        libraries
    }

    /// Returns the files to compile, in compile order.
    ///
    /// Without `targets`, these are all files.
    /// Otherwise, they are the files that the targets need ([`Self::needed_files`]), as in
    /// upstream's `get_minimal_file_set_in_compile_order`.
    ///
    /// Only the analysis dependencies determine the order.
    /// A cycle of them anywhere in the project prevents ordering, even if the targets don't need
    /// its files.
    pub fn compile_order(&self, targets: Option<&[FileId]>) -> CompileOrder {
        let analysis = self.dependency_graph(false);
        let mut diagnostics = analysis.diagnostics;
        let selected: Option<FxHashSet<FileId>> = targets.map(|targets| {
            let implementation = self.dependency_graph(true);
            self.needed_files(&implementation.graph, targets.iter().copied(), true)
        });
        let files = analysis.graph.toposort().map(|sorted| match &selected {
            Some(selected) => sorted
                .into_iter()
                .filter(|id| selected.contains(id))
                .collect(),
            None => sorted,
        });
        if let Err(cycle) = &files {
            diagnostics.push(self.circular_dependency(cycle));
        }
        CompileOrder { files, diagnostics }
    }

    /// Returns the files that `targets` need.
    ///
    /// `implementation` is the graph of [`Self::dependency_graph`] with implementation
    /// dependencies.
    /// The result contains the targets and all their dependencies in this graph.
    ///
    /// It also contains the files of the verification units that apply to these files, with their
    /// dependencies.
    /// No file depends on a verification unit just because the unit is bound to it, so these units
    /// are found by rules of their own:
    ///
    /// - A verification unit applies if its header binds it to an architecture or an entity in a
    ///   needed file. The rule is off if `automatic_vunits` is `false`; see
    ///   [`VunitSelection::automatic`](crate::compile::VunitSelection::automatic).
    /// - The default `vmode` of a library applies if any file of the library is needed.
    ///
    /// The verification units that these units inherit, and those that the `use vunit` of a
    /// configuration names, are ordinary dependencies in the graph.
    pub fn needed_files(
        &self,
        implementation: &DependencyGraph<FileId>,
        targets: impl IntoIterator<Item = FileId>,
        automatic_vunits: bool,
    ) -> FxHashSet<FileId> {
        let bindings = if automatic_vunits {
            self.vunit_bindings()
        } else {
            Vec::new()
        };
        let mut needed = implementation.dependencies(targets);
        let mut libraries = FxHashSet::default();
        loop {
            let mut added: Vec<FileId> = bindings
                .iter()
                .filter(|&(unit, bound)| needed.contains(bound) && !needed.contains(unit))
                .map(|&(unit, _)| unit)
                .collect();
            #[expect(clippy::iter_over_hash_type, reason = "the files are added to a set")]
            for &file in &needed {
                let library = self.file(file).library;
                if libraries.insert(library)
                    && let Some(default) = self.library(library).primary_unit(DEFAULT_VMODE)
                    && default.kind == UnitKind::VerificationUnit
                    && !needed.contains(&default.file)
                {
                    added.push(default.file);
                }
            }
            if added.is_empty() {
                return needed;
            }
            needed.extend(implementation.dependencies(added));
        }
    }

    /// Returns the files of all bound verification units, each with the file of the design unit
    /// that it is bound to.
    ///
    /// This design unit is the architecture that the binding names, or else the entity.
    fn vunit_bindings(&self) -> Vec<(FileId, FileId)> {
        let mut bindings = Vec::new();
        for (id, file) in self.files() {
            let Some(design_file) = &file.design_file else {
                continue;
            };
            for binding in design_file
                .verification_units
                .iter()
                .filter_map(|unit| unit.binding.as_ref())
            {
                let library = match binding.library.as_deref() {
                    None | Some("work") => Some(file.library),
                    Some(library) => self.find_library_reference(library),
                };
                let Some(library) = library.map(|library| self.library(library)) else {
                    continue;
                };
                let bound = match &binding.architecture {
                    Some(architecture) => library
                        .architectures(&binding.entity)
                        .iter()
                        .find(|(name, _)| name == architecture)
                        .map(|&(_, architecture_file)| architecture_file),
                    None => library
                        .primary_unit(&binding.entity)
                        .filter(|unit| unit.kind == UnitKind::Entity)
                        .map(|unit| unit.file),
                };
                bindings.extend(bound.map(|bound| (id, bound)));
            }
        }
        bindings
    }

    /// Returns the error for a dependency cycle, which lists the files of the cycle.
    pub fn circular_dependency(&self, cycle: &CircularDependency<FileId>) -> Diagnostic {
        let path: Vec<&str> = cycle
            .path
            .iter()
            .map(|&id| self.file(id).path.as_str())
            .collect();
        let diagnostic =
            Diagnostic::error(format!("found circular dependency: {}", path.join(" -> ")));
        match cycle.path.first() {
            Some(&first) => diagnostic.in_file(&self.file(first).path),
            None => diagnostic,
        }
    }
}

/// Returns the design units of a parsed file (`VHDLSourceFile._find_design_units`).
fn design_units_of(design_file: &VhdlDesignFile) -> Vec<DesignUnit> {
    let primary = |name: &str, spelling: &str, kind, range| DesignUnit {
        name: name.to_owned(),
        spelling: spelling.to_owned(),
        kind,
        primary_unit: None,
        range,
    };
    let mut units: Vec<DesignUnit> = design_file
        .entities
        .iter()
        .map(|entity| {
            primary(
                &entity.identifier,
                &entity.declared_name,
                UnitKind::Entity,
                entity.range,
            )
        })
        .collect();
    for (kind, named) in [
        (UnitKind::Context, &design_file.contexts),
        (UnitKind::Package, &design_file.packages),
    ] {
        units.extend(
            named
                .iter()
                .map(|unit| primary(&unit.identifier, &unit.declared_name, kind, unit.range)),
        );
    }
    units.extend(
        design_file
            .architectures
            .iter()
            .map(|architecture| DesignUnit {
                name: architecture.identifier.clone(),
                spelling: architecture.identifier.clone(),
                kind: UnitKind::Architecture,
                primary_unit: Some(architecture.entity.clone()),
                range: architecture.range,
            }),
    );
    units.extend(design_file.configurations.iter().map(|configuration| {
        primary(
            &configuration.identifier,
            &configuration.identifier,
            UnitKind::Configuration,
            configuration.range,
        )
    }));
    units.extend(design_file.package_bodies.iter().map(|body| DesignUnit {
        name: body.identifier.clone(),
        spelling: body.identifier.clone(),
        kind: UnitKind::PackageBody,
        primary_unit: Some(body.identifier.clone()),
        range: body.range,
    }));
    units.extend(design_file.verification_units.iter().map(|unit| {
        primary(
            &unit.identifier,
            &unit.declared_name,
            UnitKind::VerificationUnit,
            unit.range,
        )
    }));
    units
}

/// Returns the references of a parsed file (`VHDLSourceFile._find_dependencies`).
///
/// `library_name` is the [scan key](LibraryName::scan_key) of the file's library, and replaces
/// `work`.
///
/// Two kinds of units get an additional reference to an entity:
///
/// - A configuration refers to its entity and all its architectures.
/// - A bound verification unit refers to the entity of its binding, and to the architecture that
///   the binding names. If it names none, the unit refers to all architectures, because its
///   analysis uses the one that was analyzed last.
fn dependencies_of(design_file: &VhdlDesignFile, library_name: &str) -> Vec<VhdlReference> {
    let mut references: Vec<VhdlReference> = design_file
        .references
        .iter()
        .map(|reference| {
            let mut reference = reference.clone();
            if reference.library == "work" {
                library_name.clone_into(&mut reference.library);
            }
            reference
        })
        .collect();
    references.extend(design_file.configurations.iter().map(|configuration| {
        VhdlReference::new(
            ReferenceType::Entity,
            library_name,
            &configuration.entity,
            Some("all"),
        )
    }));
    references.extend(
        design_file
            .verification_units
            .iter()
            .filter_map(|unit| unit.binding.as_ref())
            .map(|binding| {
                let library = binding
                    .library
                    .as_deref()
                    .filter(|&library| library != "work")
                    .unwrap_or(library_name);
                VhdlReference::new(
                    ReferenceType::Entity,
                    library,
                    &binding.entity,
                    Some(binding.architecture.as_deref().unwrap_or("all")),
                )
                .with_spelling(binding.spelling.clone())
            }),
    );
    references
}
