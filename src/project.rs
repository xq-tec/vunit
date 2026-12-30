// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Libraries, source files and design units, and the dependencies between files.
//!
//! A port of `project.py`, `library.py`, `source_file.py` and `design_unit.py`. Differences
//! from VUnit:
//!
//! - An ambiguous direct entity instantiation is reported as a diagnostic instead of aborting.
//! - Missing libraries, units and architectures are only logged, as in VUnit.
//! - A component instantiation matches entities with the component's name in all libraries
//!   that the file's context clauses make visible, not only in the file's own library. Other
//!   primary units with that name don't match, apart from SystemVerilog modules, which a
//!   component binds to too. See `Project::component_dependencies`.
//! - Recompilation isn't decided here (see the `compile` module).
//!
//! SystemVerilog and Verilog files register their definitions (modules, interfaces, programs,
//! and primitives) and packages in name spaces of their own, which are case-sensitive
//! (IEEE 1800 3.13), so an entity and a module of the same name coexist.
//! Each library with such files searches other libraries for the packages it imports, the
//! interfaces it uses, and the definitions, entities, and VHDL configurations it instantiates:
//! those of its `sv-libraries` option, or else those that [`Project::finish`] derives from the
//! scans, and always `vunit_lib` last ([`Library::sv_dependencies`]).
//! An instance adds a library to the derived ones only if that library is the only other one
//! that defines the name and the library itself doesn't, so that no library is picked
//! arbitrarily and an instance of a unit of the library itself keeps binding to it; a
//! configuration counts only if nothing else has the name.
//! Their analysis edges go to imported and referenced packages and used interfaces, searched as
//! hydrolyze searches them; instances of other definitions and of VHDL entities and
//! configurations are implementation edges only, searched as hydrolyze's binding searches them.
//!
//! Each language sees units of the other through views that hydrolyze generates
//! (`doc/mixed_language.md` MX3.6, MX10.1, MX10.3), which are analysis edges here: a VHDL entity
//! aspect, use clause, or selected name that finds no VHDL primary unit of its name in its
//! library goes to the module or SystemVerilog package of that library that its spelling
//! matches by the case rule of MX3.2 (`Project::sv_name_match`), and an SV import or package
//! reference that finds no SystemVerilog package in its search goes to the VHDL package spelled
//! exactly so. Libraries that depend on each other in a cycle through SystemVerilog dependencies
//! and such VHDL references are an error ([`Project::finish`]).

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
    /// The name of an entity, a package, or a context in the case it is declared with,
    /// backslashes of an extended identifier kept; [`name`](Self::name) for other units.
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
    /// Design units of a VHDL file, in the order VUnit registers them.
    pub design_units: Vec<DesignUnit>,
    /// References of a VHDL file to other units, with `work` replaced by the file's library.
    pub dependencies: Vec<VhdlReference>,
    /// The scan of a SystemVerilog or Verilog file.
    pub sv_file: Option<Arc<SvDesignFile>>,
    /// The hashes of the contents of the files that the scan's
    /// [`includes`](SvDesignFile::includes) found, in the same order; `None` for an include that
    /// wasn't found.
    pub include_hashes: Vec<Option<ContentHash>>,
}

impl SourceFile {
    /// The component instantiations, in source order.
    pub fn component_instantiations(&self) -> &[VhdlComponentInstantiation] {
        self.design_file
            .as_ref()
            .map_or(&[], |design_file| &design_file.component_instantiations)
    }

    /// The libraries that the library clauses of a VHDL file name, lowercase, in source order.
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
    /// The name, in the case it was defined with, which is a valid library name
    /// ([`library_name::parse`]).
    pub name: String,
    /// The [scan key](LibraryName::scan_key) of the name.
    scan_key: String,
    /// The default standard of the library's files.
    pub vhdl_standard: VhdlStandard,
    /// For a precompiled library, its directory.
    pub external_path: Option<Utf8PathBuf>,
    /// The effective options of the library's files, which give their `risim analyze`
    /// arguments ([`Project::analyze_args`]); the default unless
    /// [`Project::set_library_options`] sets them.
    pub options: Options,
    files: FxHashMap<Utf8PathBuf, FileId>,
    primary_units: FxHashMap<String, PrimaryUnit>,
    /// The [spellings](DesignUnit::spelling) of the primary units, by their lowercase names.
    primary_spellings: FxHashMap<String, String>,
    /// Architectures per entity name, in the order they were added.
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
    /// The libraries that the SystemVerilog files search after this one, with the first use
    /// that added each; set by [`Project::finish`].
    sv_dependencies: Vec<(LibraryId, SvDependencyUse)>,
}

/// Why a library is one of the [SystemVerilog dependencies](Library::sv_dependencies) of
/// another: the first use that added it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SvDependencyUse {
    /// The library's `sv-libraries` option names it.
    Listed,
    /// `import package::…` in a file.
    Import { file: FileId, package: String },
    /// `package::name` in a file.
    PackageReference { file: FileId, package: String },
    /// The interface `interface` used in a file, as an instance or a port.
    Interface { file: FileId, interface: String },
    /// An instance `name` in a file of a module, program, primitive, or VHDL entity or
    /// configuration that only the other library defines.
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

    /// The architectures of the entity `name` (lowercase), in the order they were added.
    ///
    /// Empty if `name` isn't an entity.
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

    /// The SystemVerilog definition (module, interface, program, or primitive) `name`, which is
    /// case-sensitive, with the file that defines it.
    pub fn sv_definition(&self, name: &str) -> Option<(SvDefinitionKind, FileId)> {
        self.sv_definitions.get(name).copied()
    }

    /// The file with the SystemVerilog package `name`, which is case-sensitive.
    pub fn sv_package(&self, name: &str) -> Option<FileId> {
        self.sv_packages.get(name).copied()
    }

    /// The libraries that the library's SystemVerilog files search for packages and
    /// definitions after the library itself, in order, as `risim analyze` gets them
    /// (`--sv-library`).
    ///
    /// They are those of the `sv-libraries` option as written, or else those that the imports,
    /// package references, interface uses, and instances of the files find in other libraries,
    /// in the order of their first use: file by file, and in a file the imports, the package
    /// references, and then the interface uses and instances.
    /// An import or a package reference finds none if this library has a SystemVerilog package
    /// of the name or a VHDL package spelled exactly so, else the first other library with such
    /// a SystemVerilog package, else the first other library with such a VHDL package
    /// (`doc/mixed_language.md` MX10.3).
    /// An instance finds a library only if the name is neither a definition nor an entity of
    /// this library nor an interface of any library, and exactly one other library than
    /// `vunit_lib` defines it as a module, program, or primitive (case-sensitive) or as an
    /// entity (case-insensitive), and that library's VHDL files don't name this one in a
    /// library clause, which would form a cycle; precompiled libraries, whose units aren't
    /// scanned, don't count.
    /// A VHDL configuration of the name (case-insensitive) counts likewise, but only if no
    /// library, this one included, defines the name in one of these ways.
    /// In a project with SystemVerilog or Verilog files, `vunit_lib` comes last, also when the
    /// files use its packages, unless the option names it elsewhere; it isn't repeated.
    /// Empty for a library without SystemVerilog or Verilog files, and until
    /// [`Project::finish`].
    pub fn sv_dependencies(&self) -> impl ExactSizeIterator<Item = LibraryId> + '_ {
        self.sv_dependencies.iter().map(|&(library, _)| library)
    }

    /// The VHDL entity or configuration `name` (lowercase) of the library, to which an SV instance
    /// of the name binds.
    fn instantiable_unit(&self, name: &str) -> Option<PrimaryUnit> {
        self.primary_unit(name)
            .filter(|unit| matches!(unit.kind, UnitKind::Entity | UnitKind::Configuration))
    }

    /// Whether the library has a primary unit of the kind `kind` whose name equals `name`
    /// case-insensitively.
    fn has_primary_unit(&self, kind: UnitKind, name: &str) -> bool {
        self.primary_unit(&name.to_ascii_lowercase())
            .is_some_and(|unit| unit.kind == kind)
    }

    /// Whether an SV instance `name` binds to a definition or an entity of the library: a
    /// definition of that name other than an interface, or an entity whose name equals it
    /// case-insensitively.
    fn has_definition_or_entity(&self, name: &str) -> bool {
        matches!(
            self.sv_definitions.get(name),
            Some(&(kind, _)) if kind != SvDefinitionKind::Interface
        ) || self.has_primary_unit(UnitKind::Entity, name)
    }

    /// The file of the SystemVerilog unit `name` of `space`, which is case-sensitive.
    fn sv_unit(&self, space: SvNameSpace, name: &str) -> Option<FileId> {
        match space {
            SvNameSpace::Definitions => self.sv_definition(name).map(|(_, file)| file),
            SvNameSpace::Packages => self.sv_package(name),
        }
    }

    /// The files of the SystemVerilog units of `space` whose names equal `name`
    /// case-insensitively, sorted by name.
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

    /// The lowercase name and the file of the VHDL package that SystemVerilog names `name`: the
    /// package declared with exactly that spelling, as a basic identifier in the case of its
    /// declaration, else as an extended identifier without its backslashes
    /// (`doc/mixed_language.md` MX10.3).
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

/// The message of the error for a cycle of libraries `path` with the edges `edges`.
///
/// `sv_edge` says whether an edge comes from the SystemVerilog dependencies, which an explicit
/// `sv-libraries` list can break, and `view_edge` whether one comes from a VHDL reference.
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

/// The name space of SystemVerilog units that a VHDL name looks into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SvNameSpace {
    /// Modules, macromodules, interfaces, programs, and primitives.
    Definitions,
    /// Packages.
    Packages,
}

/// The SystemVerilog unit or units that a VHDL name matches ([`Project::sv_name_match`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum SvMatch {
    /// The unit of the exact spelling.
    Exact(FileId),
    /// The only unit of a library that matches in case.
    Folded(FileId),
    /// The units of a library that match in case, none exactly, sorted by name.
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

/// The SystemVerilog name that the VHDL identifier `spelling`, as written, names, and whether
/// the identifier is an extended one, whose name has its backslashes removed and its doubled
/// ones undoubled.
fn sv_name_of(spelling: &str) -> (String, bool) {
    match spelling
        .strip_prefix('\\')
        .and_then(|rest| rest.strip_suffix('\\'))
    {
        Some(inner) => (inner.replace("\\\\", "\\"), true),
        None => (spelling.to_owned(), false),
    }
}

/// Returns `true` if `name` is a VHDL basic identifier (IEEE 1076-2008 15.4.2) of ASCII
/// characters: a letter, followed by letters and digits that single underlines may separate.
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

/// A library can't be added.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LibraryError {
    /// The name is no library name.
    #[error(transparent)]
    Invalid(#[from] LibraryNameError),
    /// `work` refers to the current library.
    #[error("a library can't be named 'work', which refers to the current library")]
    Work,
    /// Basic library names are case-insensitive.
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
    /// Extended library names that differ only in case, which VHDL tells apart but VUnit's
    /// dependency scan doesn't.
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

/// Checks `name` as the name of a new library and returns it parsed.
///
/// `existing` returns the name of the library with the given [key](LibraryName::key), and
/// `existing_scan` the one with the given [scan key](LibraryName::scan_key), if there is one.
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
    /// Fails like [`Project::add_library`]; the name isn't added then.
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

    /// Returns `true` if `name` is one of the names, compared as library names.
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
    /// The libraries by the [scan key](LibraryName::scan_key) of their names, which library
    /// clauses and references of the dependency scan name.
    libraries_by_scan_key: FxHashMap<String, LibraryId>,
    files: Vec<SourceFile>,
    diagnostics: Vec<Diagnostic>,
    /// The errors for cycles between SystemVerilog dependencies, among `diagnostics`.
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

/// The name of the default verification unit, a `vmode` that applies to every verification unit
/// of its library (PSL 7.2).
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
    /// Fails if the name is no library name ([`library_name::parse`]), is `work`, equals an
    /// existing library's, or differs from an existing library's only in case.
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
    /// `design_file` is `None` if the file couldn't be parsed. Adding the same path to the
    /// same library again returns the existing file.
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
        // `work` becomes the scan key of the library, which references name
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

    /// Adds a SystemVerilog or Verilog file of `kind` to `library` and registers its
    /// definitions and packages.
    ///
    /// `sv_file` is the scan of the file, `None` if it couldn't be scanned, and `include_hashes`
    /// are the hashes of the files its includes found ([`SourceFile::include_hashes`]). Adding the
    /// same path to the same library again returns the existing file.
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

    /// Registers the definitions and packages of an SV file, and warns about duplicates in
    /// each name space, like [`Self::register_design_units`].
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

    /// Completes the project once all files are added: derives the SystemVerilog dependencies
    /// of the libraries ([`Library::sv_dependencies`]), and reports an error for each cycle
    /// between them.
    ///
    /// Call it once.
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

    /// The SystemVerilog dependencies of `library`, with their first use, as
    /// [`Library::sv_dependencies`] describes them; `vunit_lib` is the library to add last.
    ///
    /// The derivation doesn't search `vunit_lib`, which comes last anyway, so that a name is
    /// attributed to the library that the final search order finds it in.
    /// A package name of an import or a package reference takes none if the own library has a
    /// SystemVerilog package or a VHDL package of that name, else the first library with a
    /// SystemVerilog package of the name, else the first with a VHDL package spelled so.
    /// An interface use takes the first library that defines the interface; an instance takes a
    /// library only if it is the only one that defines the name, and none if the own library
    /// defines it, so that an instance of a unit of the own library keeps binding to it.
    /// An instance doesn't add a library whose VHDL files name this one in a library clause:
    /// the two would depend on each other, and [`Self::sv_library_cycles`] doesn't see
    /// library clauses.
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
            // Unknown names were reported with the configuration.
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

    /// The library that an import or a package reference of `package` in a file of `library`
    /// adds to the derived SystemVerilog dependencies ([`Self::sv_library_dependencies`]): none
    /// if `library` has a SystemVerilog package or a VHDL package of the name, else the first
    /// other library than `vunit_lib` with a SystemVerilog package of the name, which wins over a
    /// VHDL package in any library, else the first with a VHDL package spelled so
    /// (`doc/mixed_language.md` MX10.3).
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

    /// The libraries other than `library` whose VHDL files name it in a library clause.
    fn libraries_naming(&self, library: LibraryId) -> FxHashSet<LibraryId> {
        let name = &self.library(library).scan_key;
        self.files()
            .filter(|(_, file)| file.library != library && file.library_clauses().contains(name))
            .map(|(_, file)| file.library)
            .collect()
    }

    /// The library that an SV instance `name` in `library` adds to the derived SystemVerilog
    /// dependencies ([`Self::sv_library_dependencies`]): the only library other than `library`
    /// and `vunit_lib` that has a definition or an entity the instance can bind to, or if none
    /// has and `library` has no configuration `name`, the only one with such a configuration,
    /// so that a configuration makes no other unit of its name ambiguous.
    /// It adds none if a library other than `library` defines an interface `name`, or if the
    /// library is among `naming_libraries`, those whose VHDL files name `library` in a library
    /// clause, since the two libraries would then depend on each other in a cycle, which
    /// hydrolyze can't load.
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

    /// The libraries whose SystemVerilog units the VHDL files of `library` name through their
    /// views ([`Self::sv_unit_of_reference`]), other than `library` itself, with the first
    /// reference that names each, in the order of the files and their references.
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

    /// The cycles between the libraries along their SystemVerilog dependencies and their
    /// [view dependencies](Self::view_dependencies), each as the libraries along it, starting
    /// with the first one that the search reached.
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

    /// The error for the cycle `cycle` of [`Self::sv_library_cycles`]: the libraries, and for
    /// each edge the use, the `sv-libraries` list, or the VHDL reference that formed it.
    /// It suggests an explicit `sv-libraries` list only if an edge comes from the SystemVerilog
    /// dependencies, since a list can't break a cycle of VHDL references
    /// ([`library_cycle_message`]).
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

    /// The errors for cycles between the SystemVerilog dependencies of the libraries, which
    /// [`Self::finish`] found; they are among [`Self::diagnostics`], too.
    pub fn sv_library_cycle_errors(&self) -> &[Diagnostic] {
        &self.sv_cycles
    }

    /// The `risim analyze` arguments of the files of `library`, from its options.
    ///
    /// A library with SystemVerilog or Verilog files gets all of its options, with its
    /// [SystemVerilog dependencies](Library::sv_dependencies) as `sv-libraries`; any other gets
    /// only those that apply to VHDL ([`Options::without_sv_keys`]).
    pub fn analyze_args(&self, library: LibraryId) -> Vec<String> {
        self.analyze_args_searching(library, |_| true)
    }

    /// [`Self::analyze_args`], with only those SystemVerilog dependencies for which `searched`
    /// is true as `sv-libraries`.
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

    /// `Library.add_vhdl_design_units`, which warns about duplicate units.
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
                        // Like a Python dict, a redefinition keeps the original position.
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

    /// The library named `name`, as a configuration names it, compared as library names are:
    /// basic ones case-insensitively, extended ones exactly.
    pub fn find_library(&self, name: &str) -> Option<LibraryId> {
        let name = library_name::parse(name).ok()?;
        self.libraries_by_key.get(name.key()).copied()
    }

    /// The library that the name `name` of a library clause or reference of the dependency scan
    /// names, which is in lowercase ([scan key](LibraryName::scan_key)).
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

    /// Warnings about duplicate design units, SystemVerilog definitions, and packages, and
    /// errors for cycles between the SystemVerilog dependencies of libraries.
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Builds the dependency graph between files (`Project.create_dependency_graph`).
    ///
    /// A SystemVerilog file depends on the files of the packages it imports or refers to and of
    /// the interfaces it uses (`sv_analysis_dependencies`).
    /// With `implementation_dependencies`, users of a package also depend on its body, users of
    /// an entity on all its architectures, component instantiations on matching entities and
    /// SystemVerilog modules in the visible libraries, and SystemVerilog instances on the
    /// definitions and entities they name (`sv_implementation_dependencies`).
    /// This is the graph for deciding which files a testbench needs, together with the
    /// verification units that apply to them ([`Self::needed_files`]).
    /// A verification unit depends on the units it inherits, on the entity of its binding and
    /// the architecture that the binding names, or all of its architectures, and on the default
    /// `vmode` of its library, and a configuration on the units that its `use vunit` names and
    /// on the default `vmode` of their libraries.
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
        // A file in two libraries doesn't depend on itself.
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

    /// `_find_other_vhdl_design_unit_dependencies`.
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
                // A selected name may be a record element of an object named like a library.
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

    /// The files of the default `vmode`s that apply to the verification units of `file` and to
    /// those that its references name: of its own library if it has a verification unit other
    /// than the default one, and of the library of each verification unit that it names
    /// (PSL 7.2).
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

    /// The SystemVerilog unit that `reference`, a reference into `library` without a VHDL
    /// primary unit of its name, names through the unit's VHDL view: an entity aspect names a
    /// definition, a use clause or a selected name a package (`doc/mixed_language.md` MX3.6,
    /// MX10.1).
    ///
    /// Like hydrolyze, it matches the reference's [spelling](VhdlReference::spelling) by
    /// [`Self::sv_name_match`] in `library` alone.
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

    /// The SystemVerilog units of `space` that the VHDL identifier `spelling`, as written,
    /// matches in `libraries` (`doc/mixed_language.md` MX3.2), as hydrolyze's binding matches the
    /// name of a component: the unit of the exact spelling in the first library that has one,
    /// else, for a basic identifier, the only unit of any case in the first library that has any,
    /// or all of them there if there are several.
    /// An extended identifier matches only its exact spelling, without its backslashes.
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

    /// The files that an SV file needs for its analysis: those of the packages it imports or
    /// refers to, and those of the interfaces it uses, searched in its library and then in the
    /// library's SystemVerilog dependencies, in order, as hydrolyze searches them.
    /// A package that no library of the search has as a SystemVerilog package is the first VHDL
    /// package of the search spelled exactly so ([`Self::vhdl_package_of_sv_name`]).
    ///
    /// An instance name counts if the first definition of that name is an interface; the
    /// scanner can't tell interface ports from instances.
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

    /// The libraries that the SystemVerilog files of `library` search: the library, then its
    /// [SystemVerilog dependencies](Library::sv_dependencies), in order.
    fn sv_search(&self, library: LibraryId) -> Vec<LibraryId> {
        let mut search = vec![library];
        for dependency in self.library(library).sv_dependencies() {
            if !search.contains(&dependency) {
                search.push(dependency);
            }
        }
        search
    }

    /// The VHDL package that an SV import or package reference `package` names through its
    /// SystemVerilog view, searching `search` (`doc/mixed_language.md` MX10.3): none if a library
    /// of `search` has a SystemVerilog package of the name, else the first VHDL package spelled
    /// exactly so in `search` ([`Library::vhdl_package_by_spelling`]), with its library and
    /// lowercase name.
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

    /// The implementation dependencies of an SV file: for its instances
    /// (`_find_verilog_module_dependencies`), the first definition of each name, searched in the
    /// file's library and then in its SystemVerilog dependencies, in order, and the first VHDL
    /// entity or configuration whose name equals it case-insensitively, searched the same way, an
    /// entity with its architectures, while the file of a configuration depends on those of its
    /// entity itself; and the bodies of the VHDL packages that its imports and package references
    /// name ([`Self::vhdl_package_of_sv_name`]).
    ///
    /// These are the units that hydrolyze's binding searches, so an edge exists exactly where an
    /// instance may bind; unlike VUnit, other libraries aren't searched.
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
                // none for a configuration
                result.extend(library.architectures(&vhdl_name).iter().map(|&(_, id)| id));
            }
        }
        result
    }

    /// `_find_primary_secondary_design_unit_dependencies`.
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

    /// `_find_component_design_unit_dependencies`, extended to the libraries of the visible
    /// context and to SystemVerilog modules.
    ///
    /// A component matches an entity with its simple name, together with all the entity's
    /// architectures, in every library of [`Self::visible_libraries`]. This holds for `pkg.comp`
    /// and `lib.pkg.comp` too, because default binding first looks for a visible entity with
    /// the component's simple name (IEEE 1076-2008 §7.3.3 a, b). Their package and library are
    /// visible anyway: `pkg` through a `use` clause, and `lib` through the package reference the
    /// parser adds for `lib.pkg.comp`. Other primary units with the component's name don't
    /// match.
    /// Without such an entity, the component matches the SystemVerilog definitions that its
    /// declaration's spelling matches ([`Self::component_declaration`], [`Self::sv_name_match`])
    /// in the libraries of `use L.all` and `use L.name`, in their order, and then in the library
    /// of the declaration, as hydrolyze's default binding searches them
    /// (`doc/mixed_language.md` MX3.1 to MX3.3): an entity wins, and several definitions that
    /// match only in case are all dependencies.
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

    /// The spelling of the declaration of the component that `instantiation` in `file`
    /// instantiates, and the library of the file that declares it.
    ///
    /// The declaration is searched in the package of a prefix `pkg.comp` or `lib.pkg.comp`; else
    /// in the file itself, the files of the primary units of its secondary units, and the files
    /// of the packages that `references`, the file's [context
    /// references](Self::context_references), name, in order.
    /// Without one, it is the lowercase name of the instantiation in the file's library.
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

    /// The references of the context clauses of `file`: those of the file itself, of the files
    /// with the primary units of its secondary units, and, transitively, of the files with the
    /// context declarations they reference, in this order.
    ///
    /// `use` clauses inside used packages don't count (IEEE 1076-2008 §12.4, NOTE 2). Like the
    /// rest of the parser, this works per file, not per design unit.
    fn context_references<'a>(
        &'a self,
        file_id: FileId,
        file: &'a SourceFile,
    ) -> Vec<&'a VhdlReference> {
        let own_library = self.library(file.library);
        let mut reference_lists: Vec<&[VhdlReference]> = vec![&file.dependencies];
        // The primary unit of a secondary unit is often in the file itself.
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

    /// Collects the source libraries that the [context references](Self::context_references)
    /// `references` of a file of `library` make visible.
    ///
    /// The result starts with the file's own library, followed by every other non-external
    /// library named in a package or context reference, in first-reference order.
    ///
    /// Besides `use` clauses, package references come from `lib.pkg.comp` component
    /// instantiations and from package instantiations. The latter don't make their library
    /// visible, so they can add a library too many.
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

    /// The source libraries of the use clauses `use L.all` and `use L.name` among `references`,
    /// in their order, which a component without an entity searches for a SystemVerilog
    /// definition (`doc/mixed_language.md` MX3.1).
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

    /// Returns the files to compile in compile order.
    ///
    /// Without targets, these are all files. With targets, they are the targets and everything
    /// they need, following implementation dependencies (`get_minimal_file_set_in_compile_order`),
    /// with the verification units that apply to them ([`Self::needed_files`]).
    /// The order comes from the dependencies without implementation dependencies, so a
    /// dependency cycle anywhere in the project prevents ordering.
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

    /// The files that `targets` need: the targets and their dependencies in `implementation`,
    /// the graph of [`Self::dependency_graph`] with implementation dependencies, and the files of
    /// the verification units that apply to them, with their dependencies.
    ///
    /// Nothing depends on a verification unit, so its file joins by these rules:
    ///
    /// - a unit whose header binds it to a design unit of a needed file, an entity, or an
    ///   architecture if the binding names one, unless `automatic_vunits` is `false` (the run
    ///   option `no-vunits` of every run);
    /// - the default `vmode` of each library with a needed file.
    ///
    /// The units that a needed unit inherits, and those that the `use vunit` of a needed
    /// configuration names, are dependencies of its file.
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

    /// The bound verification units: the file of each, with the file of the design unit that
    /// its header binds it to, the architecture if the binding names one, else the entity.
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

    /// An error listing the files of a dependency cycle.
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

/// `VHDLSourceFile._find_design_units`.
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

/// `VHDLSourceFile._find_dependencies`: `work` becomes the file's library, `library_name`, its
/// [scan key](LibraryName::scan_key) like the other references, configurations reference
/// all architectures of their entity, and verification units the entity of their binding and its
/// architecture, or all its architectures, whose declarations their analysis sees.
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
