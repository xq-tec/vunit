// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Collecting, reading, and parsing the source files of a project.
//!
//! [`build_project`] turns a [`ProjectSpec`] into a [`Project`] in three steps:
//!
//! 1. [`collect`] expands the file patterns of the spec, determines the kind of each file from its
//!    extension ([`FileKind`]), and adds the built-in libraries.
//! 2. The [`SourceCache`] reads and parses the VHDL files. Its [`SvScanCache`] scans the
//!    SystemVerilog and Verilog files with the [`verilog_parser`](crate::verilog_parser).
//! 3. The results become the files of the [`Project`].
//!
//! The cache reuses the parse result of a VHDL file if the contents of the file are unchanged.
//! If its modification time and size are unchanged, the cache assumes this without reading the
//! file.
//! The result of a file with conditional analysis directives also depends on its
//! [`ConditionalSettings`], which decide what text is excluded.
//! Such a file has one result for each of the settings that it is parsed with.
//!
//! This module replaces the globbing of VUnit's `ui/common.py`, the file reading of `ostools.py`,
//! and the caching of `cached.py`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::sync::Arc;
use std::time::SystemTime;

use camino::Utf8Component;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use globset::GlobBuilder;
use globset::GlobMatcher;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use serde::Deserialize;
use serde::Serialize;

use crate::builtins;
use crate::diagnostics::Diagnostic;
use crate::project::LibraryNames;
use crate::project::Project;
use crate::spec::CompilationUnit;
use crate::spec::Define;
use crate::spec::FilePattern;
use crate::spec::IncludeDir;
use crate::spec::KeywordVersion;
use crate::spec::LibrarySpec;
use crate::spec::Options;
use crate::spec::PatternLocation;
use crate::spec::ProjectSpec;
use crate::store;
use crate::store::FileTime;
use crate::verilog_parser::Defines;
use crate::verilog_parser::KeywordSet;
use crate::vhdl_conditional;
use crate::vhdl_conditional::ConditionalSettings;
use crate::vhdl_conditional::ToolIdentifiers;
use crate::vhdl_parser::PARSER_VERSION;
use crate::vhdl_parser::ParseError;
use crate::vhdl_parser::VhdlDesignFile;
use crate::vhdl_standard::VhdlStandard;

mod sv_scan;

pub use self::sv_scan::SvScanCache;

/// The directory in the workspace root that contains all generated files.
pub const OUTPUT_DIR: &str = "risim-out";

/// The blake3 hash of a file's raw contents.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ContentHash(#[serde(with = "store::hex32")] pub [u8; 32]);

impl ContentHash {
    /// Hashes `contents`.
    pub fn of(contents: &[u8]) -> Self {
        Self(*blake3::hash(contents).as_bytes())
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&blake3::Hash::from_bytes(self.0).to_hex())
    }
}

impl fmt::Debug for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ContentHash({self})")
    }
}

/// The kind of a file, which its extension determines.
///
/// The table of extensions is a copy of the one in hydrolyze (`hydrolyze::FileKind`), because this
/// crate doesn't depend on hydrolyze.
/// A test in `risim-lsp` checks that they agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    /// A VHDL source: `.vhd`, `.vhdl`, or `.vho`.
    Vhdl,
    /// A SystemVerilog source, `.sv`.
    SystemVerilog,
    /// A Verilog source, `.v` or `.vo`.
    Verilog,
    /// An include file, `.svh` or `.vh`, which isn't compiled on its own.
    Header,
    /// A file of the SystemVerilog family that riSim can't compile, with the reason.
    Skipped(SkipReason),
}

/// The reason why a [`FileKind::Skipped`] file isn't compiled.
///
/// Its [`Display`](fmt::Display) text is an adjective for the word "files", such as "encrypted".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SkipReason {
    /// An encrypted source, `.svp` or `.vp`.
    Encrypted,
    /// A Verilog-AMS source, `.vams`.
    VerilogAms,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Encrypted => "encrypted",
            Self::VerilogAms => "Verilog-AMS",
        })
    }
}

impl FileKind {
    /// The extensions and their kinds, in lowercase and without the dot.
    pub const EXTENSIONS: [(&'static str, Self); 11] = [
        ("vhd", Self::Vhdl),
        ("vhdl", Self::Vhdl),
        ("vho", Self::Vhdl),
        ("sv", Self::SystemVerilog),
        ("v", Self::Verilog),
        ("vo", Self::Verilog),
        ("svh", Self::Header),
        ("vh", Self::Header),
        ("svp", Self::Skipped(SkipReason::Encrypted)),
        ("vp", Self::Skipped(SkipReason::Encrypted)),
        ("vams", Self::Skipped(SkipReason::VerilogAms)),
    ];

    /// Returns the kind of the file `path`, or `None` if its extension isn't in
    /// [`Self::EXTENSIONS`].
    ///
    /// The case of the extension doesn't matter.
    pub fn from_path(path: &Utf8Path) -> Option<Self> {
        let extension = path.extension()?;
        Self::EXTENSIONS
            .iter()
            .find(|(candidate, _)| extension.eq_ignore_ascii_case(candidate))
            .map(|&(_, kind)| kind)
    }

    /// Whether the file is a SystemVerilog or Verilog source.
    pub const fn is_sv(self) -> bool {
        matches!(self, Self::SystemVerilog | Self::Verilog)
    }

    /// The default keywords of a SystemVerilog or Verilog source, which the option `keywords` can
    /// override.
    ///
    /// The value is one of [`KEYWORD_VERSIONS`](crate::spec::KEYWORD_VERSIONS).
    /// Files of other kinds have none.
    pub const fn default_keywords(self) -> Option<&'static str> {
        match self {
            Self::SystemVerilog => Some("1800-2023"),
            Self::Verilog => Some("1364-2005"),
            Self::Vhdl | Self::Header | Self::Skipped(_) => None,
        }
    }

    /// Returns the keywords with which the scanner reads a SystemVerilog or Verilog source.
    ///
    /// `keywords` is the value of the option `keywords`; without it, the kind decides.
    fn keyword_set(self, keywords: Option<KeywordVersion>) -> KeywordSet {
        let version = keywords
            .map(KeywordVersion::text)
            .or_else(|| self.default_keywords())
            .unwrap_or_default();
        if version.starts_with("1364-") {
            KeywordSet::Verilog1364
        } else {
            KeywordSet::Sv
        }
    }
}

/// A collected source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectedFile {
    /// The absolute path.
    pub path: Utf8PathBuf,
    /// The kind, which is always VHDL, SystemVerilog, or Verilog.
    pub kind: FileKind,
    /// The standard of a VHDL file if one of its patterns sets it; otherwise, `None`, which stands
    /// for the standard of the library.
    pub vhdl_standard: Option<VhdlStandard>,
}

/// A library with its expanded source files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectedLibrary {
    /// The library name.
    pub name: String,
    /// The standard of the VHDL files for which no pattern sets another one.
    pub vhdl_standard: VhdlStandard,
    /// The directory of a precompiled library, or `None` for a library with sources.
    pub external_path: Option<Utf8PathBuf>,
    /// The source files of all three languages, in the order of their patterns and without
    /// duplicates.
    ///
    /// Include files and skipped files aren't in the list.
    pub files: Vec<CollectedFile>,
    /// The options that apply to the library's files.
    ///
    /// - A user library has the options [`Options::for_library`], with the include directories
    ///   resolved against the workspace root. If it has SystemVerilog or Verilog files, VUnit's own
    ///   include directory ([`BUILTIN_INCLUDE_DIR`]) comes before the others, as in VUnit.
    /// - The built-in libraries have the options [`Options::for_builtins`]. This includes the files
    ///   that the project adds to `vunit_lib`.
    /// - A precompiled library has the default options.
    pub options: Options,
}

impl CollectedLibrary {
    /// Whether the library has SystemVerilog or Verilog files.
    pub fn has_sv(&self) -> bool {
        self.files.iter().any(|file| file.kind.is_sv())
    }
}

/// The libraries of a project with their files.
#[derive(Debug, Clone, Default)]
pub struct Collected {
    /// The built-in libraries, followed by the libraries of the spec.
    pub libraries: Vec<CollectedLibrary>,
    /// Problems with the spec, such as invalid libraries and patterns, or unsupported features.
    pub config_diagnostics: Vec<Diagnostic>,
    /// Warnings about files that are skipped because of their type.
    pub project_diagnostics: Vec<Diagnostic>,
}

/// The directory of VUnit's SystemVerilog include files, relative to the directory of the built-in
/// files.
pub const BUILTIN_INCLUDE_DIR: &str = "verilog/include";

/// Expands the file patterns of `spec` relative to `root`, and adds the built-in libraries.
///
/// The files of the built-in libraries are expected in `builtins_dir`; see [`builtins::extract`].
///
/// If a pattern matches a skipped file (`.svp`, `.vp`, or `.vams`) or a file with an unknown
/// extension, the file is left out with a warning.
/// Include files (`.svh` and `.vh`) are left out without a warning.
pub fn collect(root: &Utf8Path, spec: &ProjectSpec, builtins_dir: &Utf8Path) -> Collected {
    let mut collected = Collected::default();
    let excluded = root.join(OUTPUT_DIR);

    let (libraries, include_osvvm) = valid_libraries(spec, &mut collected.config_diagnostics);

    let mut user_libraries = Vec::new();
    // The files of a user library `vunit_lib`, which are added to the built-in library.
    let mut vunit_lib_files = Vec::new();
    // The missing include directories that already have a warning.
    let mut missing_dirs = FxHashSet::default();
    for library in libraries {
        match library {
            LibrarySpec::Sources {
                name,
                files,
                vhdl_standard,
                options,
            } => {
                let library_files = collect_files(root, files, &excluded, &mut collected);
                if name.eq_ignore_ascii_case(builtins::VUNIT_LIB) {
                    // VUnit does the same for `ui.library("vunit_lib").add_source_files(…)`.
                    if vhdl_standard.is_some_and(|standard| standard != spec.vhdl_standard) {
                        collected.config_diagnostics.push(Diagnostic::error(format!(
                            "library '{name}' must use the project's VHDL standard"
                        )));
                    } else {
                        vunit_lib_files.extend(library_files);
                    }
                    continue;
                }
                let mut collected_library = CollectedLibrary {
                    name: name.clone(),
                    vhdl_standard: vhdl_standard.unwrap_or(spec.vhdl_standard),
                    external_path: None,
                    files: library_files,
                    options: library_options(
                        root,
                        &spec.options,
                        options,
                        &mut missing_dirs,
                        &mut collected.config_diagnostics,
                    ),
                };
                if collected_library.has_sv() {
                    // As with VUnit's `add_verilog_include_dir`, VUnit's own directory comes first.
                    let builtin = IncludeDir::new(builtins_dir.join(BUILTIN_INCLUDE_DIR));
                    collected_library
                        .options
                        .include_dirs
                        .get_or_insert_default()
                        .insert(0, builtin);
                }
                user_libraries.push(collected_library);
            },
            LibrarySpec::External { name, path } => {
                let path = normalize(&root.join(path));
                if !path.is_dir() {
                    collected.config_diagnostics.push(Diagnostic::error(format!(
                        "the directory {path} of external library '{name}' doesn't exist"
                    )));
                    continue;
                }
                user_libraries.push(CollectedLibrary {
                    name: name.clone(),
                    vhdl_standard: spec.vhdl_standard,
                    external_path: Some(path),
                    files: Vec::new(),
                    options: Options::default(),
                });
            },
        }
    }

    // The built-in libraries are selected last, because VUnit's SystemVerilog package is needed
    // only if the project has SystemVerilog or Verilog files.
    let has_sv = user_libraries.iter().any(CollectedLibrary::has_sv)
        || vunit_lib_files.iter().any(|file| file.kind.is_sv());
    let selection = builtins::select(spec.vhdl_standard, &spec.features, include_osvvm, has_sv);
    collected.config_diagnostics.extend(selection.diagnostics);
    let builtin_options = spec.options.for_builtins();
    for library in selection.libraries {
        let mut files: Vec<CollectedFile> = library
            .files
            .iter()
            .filter_map(|file| {
                let path = builtins_dir.join(file.rel_path);
                let kind = FileKind::from_path(&path)?;
                Some(CollectedFile {
                    path,
                    kind,
                    vhdl_standard: None,
                })
            })
            .collect();
        if library.name == builtins::VUNIT_LIB {
            files.append(&mut vunit_lib_files);
        }
        collected.libraries.push(CollectedLibrary {
            name: library.name.to_owned(),
            vhdl_standard: spec.vhdl_standard,
            external_path: None,
            files,
            options: builtin_options.clone(),
        });
    }
    collected.libraries.extend(user_libraries);
    collected
}

/// Expands the patterns `files` of a library, and returns its source files without duplicates.
///
/// If several patterns match a file, the first one determines the file's place in the order.
/// The standard of a VHDL file can come from any of them.
/// If two patterns set different standards, this is an error, and the first one applies.
///
/// Problems with patterns are added to the configuration diagnostics of `collected`.
/// Skipped files and files with unknown extensions are added to its project diagnostics.
fn collect_files(
    root: &Utf8Path,
    files: &[FilePattern],
    excluded: &Utf8Path,
    collected: &mut Collected,
) -> Vec<CollectedFile> {
    let mut library_files: Vec<CollectedFile> = Vec::new();
    // The index of each file in `library_files`.
    let mut indices: FxHashMap<Utf8PathBuf, usize> = FxHashMap::default();
    // For each file, by its index, the pattern that set its standard.
    let mut standards: FxHashMap<usize, &FilePattern> = FxHashMap::default();
    for pattern in files {
        // The earlier patterns that contradict this one.
        // Each gets only one error, because the two can have many files in common.
        let mut contradicted: Vec<&str> = Vec::new();
        let paths = expand_pattern(root, pattern, excluded, &mut collected.config_diagnostics);
        for path in paths {
            match FileKind::from_path(&path) {
                Some(kind @ (FileKind::Vhdl | FileKind::SystemVerilog | FileKind::Verilog)) => {
                    let index = *indices.entry(path.clone()).or_insert_with(|| {
                        library_files.push(CollectedFile {
                            path,
                            kind,
                            vhdl_standard: None,
                        });
                        library_files.len() - 1
                    });
                    let (Some(standard), FileKind::Vhdl) = (pattern.vhdl_standard, kind) else {
                        continue;
                    };
                    let file = &mut library_files[index];
                    let earlier = *standards.entry(index).or_insert(pattern);
                    let first = *file.vhdl_standard.get_or_insert(standard);
                    if first != standard && !contradicted.contains(&earlier.pattern.as_str()) {
                        contradicted.push(&earlier.pattern);
                        collected
                            .config_diagnostics
                            .push(pattern.locate(Diagnostic::error(format!(
                                "the patterns '{}' and '{}' give {} different VHDL standards, \
                                 {first} and {standard}",
                                earlier.pattern, pattern.pattern, file.path
                            ))));
                    }
                },
                Some(FileKind::Header) => {},
                Some(FileKind::Skipped(reason)) => collected.project_diagnostics.push(
                    Diagnostic::warning(format!("{reason} files aren't supported; skipped"))
                        .in_file(path),
                ),
                None => collected
                    .project_diagnostics
                    .push(Diagnostic::warning("unknown file type; skipped").in_file(path)),
            }
        }
    }
    library_files
}

/// Returns the options that apply to a user library ([`Options::for_library`]).
///
/// `library` contains the options that the library sets itself, and `project` those of the project.
/// The include directories are resolved against `root`.
///
/// A missing include directory causes a warning, but stays in the options, because it may be
/// created later.
/// `missing_dirs` contains the directories that already have a warning.
/// This matters for the directories of the project, which many libraries can share.
fn library_options(
    root: &Utf8Path,
    project: &Options,
    library: &Options,
    missing_dirs: &mut FxHashSet<(Utf8PathBuf, Option<PatternLocation>)>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Options {
    let mut options = project.for_library(library);
    for directory in options.include_dirs.iter_mut().flatten() {
        directory.path = normalize(&root.join(&directory.path));
        if !directory.path.is_dir()
            && missing_dirs.insert((directory.path.clone(), directory.location.clone()))
        {
            let diagnostic = Diagnostic::warning(format!(
                "include directory {} doesn't exist",
                directory.path
            ));
            diagnostics.push(match &directory.location {
                Some(location) => diagnostic.in_file(&location.file).at(Some(location.range)),
                None => diagnostic,
            });
        }
    }
    options
}

/// Returns the libraries of `spec` with valid names, and whether the built-in OSVVM library is
/// needed.
///
/// A user library named `osvvm` replaces the built-in one.
/// A library named `vunit_lib` can't replace the built-in one, so a precompiled library with this
/// name is an error.
fn valid_libraries<'spec>(
    spec: &'spec ProjectSpec,
    diagnostics: &mut Vec<Diagnostic>,
) -> (Vec<&'spec LibrarySpec>, bool) {
    let mut libraries: Vec<&LibrarySpec> = Vec::new();
    let mut names = LibraryNames::new();
    let mut include_osvvm = true;
    for library in &spec.libraries {
        let name = library.name();
        if matches!(library, LibrarySpec::External { .. })
            && name.eq_ignore_ascii_case(builtins::VUNIT_LIB)
        {
            diagnostics.push(Diagnostic::error(format!(
                "library name '{name}' is reserved for the VUnit library"
            )));
            continue;
        }
        if let Err(error) = names.insert(name) {
            diagnostics.push(Diagnostic::error(error.to_string()));
            continue;
        }
        if name.eq_ignore_ascii_case(builtins::OSVVM_LIB) {
            include_osvvm = false;
            diagnostics.push(Diagnostic::warning(format!(
                "library '{name}' replaces the builtin OSVVM library"
            )));
        }
        libraries.push(library);
    }
    (libraries, include_osvvm)
}

/// Expands one pattern, and adds its problems to `diagnostics`.
fn expand_pattern(
    root: &Utf8Path,
    pattern: &FilePattern,
    excluded: &Utf8Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<Utf8PathBuf> {
    match expand_glob(root, &pattern.pattern, excluded) {
        Ok(paths) => {
            if paths.is_empty() {
                diagnostics.push(pattern.locate(Diagnostic::warning(format!(
                    "pattern '{}' doesn't match any file",
                    pattern.pattern
                ))));
            }
            paths
        },
        Err(error) => {
            diagnostics.push(pattern.locate(Diagnostic::error(format!(
                "invalid pattern '{}': {error}",
                pattern.pattern
            ))));
            Vec::new()
        },
    }
}

fn is_glob_component(component: &str) -> bool {
    component.contains(['*', '?', '[', '{'])
}

/// Splits `pattern` into its base directory and the remaining components.
///
/// The base directory is the longest prefix without glob characters, resolved against `root`.
/// If the pattern has no glob characters, the base is the file that the pattern names.
pub(crate) fn split_pattern<'pattern>(
    root: &Utf8Path,
    pattern: &'pattern str,
) -> (Utf8PathBuf, Vec<&'pattern str>) {
    let pattern_path = Utf8Path::new(pattern);
    let mut base = if pattern_path.is_absolute() {
        Utf8PathBuf::new()
    } else {
        root.to_owned()
    };
    let mut glob_components = Vec::new();
    for component in pattern_path.components() {
        if glob_components.is_empty() && !is_glob_component(component.as_str()) {
            base.push(component);
        } else {
            glob_components.push(component.as_str());
        }
    }
    (normalize(&base), glob_components)
}

/// Returns the files that match `pattern`, sorted by name within each directory.
///
/// The search starts at the longest directory prefix without glob characters.
/// It visits subdirectories without a limit only if the pattern contains `**`.
///
/// The directory `excluded`, `.git` directories, and the output directories of nested workspaces
/// are skipped.
///
/// # Errors
///
/// Fails if the pattern is invalid.
pub fn expand_glob(
    root: &Utf8Path,
    pattern: &str,
    excluded: &Utf8Path,
) -> Result<Vec<Utf8PathBuf>, globset::Error> {
    let (base, glob_components) = split_pattern(root, pattern);
    let matcher: Option<GlobMatcher> = if glob_components.is_empty() {
        None
    } else {
        Some(
            GlobBuilder::new(&glob_components.join("/"))
                .literal_separator(true)
                .build()?
                .compile_matcher(),
        )
    };
    // The output directory of a nested workspace contains extracted built-in files too.
    // Its lock file distinguishes it from an ordinary directory with this name.
    let is_excluded = |path: &Utf8Path| {
        path.starts_with(excluded)
            || path.file_name() == Some(".git")
            || (path.file_name() == Some(OUTPUT_DIR) && path.join(".lock").is_file())
    };
    if base.ancestors().any(is_excluded) {
        return Ok(Vec::new());
    }
    let Some(matcher) = matcher else {
        return Ok(if base.is_file() {
            vec![base]
        } else {
            Vec::new()
        });
    };
    let recursive = glob_components.contains(&"**");
    let mut walker = walkdir::WalkDir::new(&base)
        .min_depth(1)
        .follow_links(true)
        .sort_by_file_name();
    if !recursive {
        walker = walker.max_depth(glob_components.len());
    }

    let mut paths = Vec::new();
    let entries = walker.into_iter().filter_entry(|entry| {
        Utf8Path::from_path(entry.path()).is_some_and(|path| !is_excluded(path))
    });
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::debug!(%error, "skipping unreadable directory entry");
                continue;
            },
        };
        if entry.file_type().is_dir() {
            continue;
        }
        let Some(path) = Utf8Path::from_path(entry.path()) else {
            tracing::warn!(path = %entry.path().display(), "skipping non-UTF-8 path");
            continue;
        };
        let Ok(relative) = path.strip_prefix(&base) else {
            continue;
        };
        if matcher.is_match(relative.as_std_path()) {
            paths.push(path.to_owned());
        }
    }
    Ok(paths)
}

/// Removes `.` components, and resolves `..` components without looking at symlinks.
pub fn normalize(path: &Utf8Path) -> Utf8PathBuf {
    let mut normalized = Utf8PathBuf::new();
    for component in path.components() {
        match component {
            Utf8Component::CurDir => {},
            Utf8Component::ParentDir => {
                let can_pop = matches!(
                    normalized.components().next_back(),
                    Some(Utf8Component::Normal(_))
                );
                if can_pop {
                    normalized.pop();
                } else if !normalized.has_root() {
                    normalized.push("..");
                }
            },
            other => normalized.push(other),
        }
    }
    normalized
}

/// A VHDL file after reading and parsing.
#[derive(Debug, Clone)]
pub struct LoadedFile {
    /// The hash of the raw contents.
    pub content_hash: ContentHash,
    /// The parse result.
    pub design_file: Result<Arc<VhdlDesignFile>, ParseError>,
}

/// The parse result of a VHDL file, or why it can't be read.
pub type LoadResult = Result<Arc<LoadedFile>, Arc<io::Error>>;

/// The key that distinguishes the parse results of a file.
///
/// For a file with conditional analysis directives, it is the hash of the [`ConditionalSettings`].
/// Other files have the key `None`, because one result is enough for them.
type Variant = Option<ContentHash>;

#[derive(Debug, Clone)]
struct CacheEntry {
    modified: Option<SystemTime>,
    size: u64,
    content_hash: ContentHash,
    /// The parse results of these contents.
    variants: BTreeMap<Variant, Arc<LoadedFile>>,
}

impl CacheEntry {
    /// Returns the parse result for the settings with the hash `settings`.
    fn variant(&self, settings: ContentHash) -> Option<&Arc<LoadedFile>> {
        self.variants
            .get(&None)
            .or_else(|| self.variants.get(&Some(settings)))
    }
}

/// A cache entry of `parse_cache.json` for reading.
#[derive(Deserialize)]
struct PersistedEntry {
    modified: Option<FileTime>,
    size: u64,
    content_hash: ContentHash,
    variants: Vec<(Variant, Result<VhdlDesignFile, ParseError>)>,
}

/// A cache entry of `parse_cache.json` for writing.
///
/// It has the same JSON form as [`PersistedEntry`], but borrows the parse results instead of
/// copying them.
#[derive(Serialize)]
struct PersistedEntryRef<'cache> {
    modified: Option<FileTime>,
    size: u64,
    content_hash: ContentHash,
    variants: Vec<(Variant, Result<&'cache VhdlDesignFile, &'cache ParseError>)>,
}

/// The contents of `parse_cache.json`, where `Files` maps each path to its entry.
#[derive(Serialize, Deserialize)]
struct PersistedCache<Files> {
    parser_version: u32,
    files: Files,
}

const PARSE_CACHE_VERSION: u32 = 2;

/// The parse results of files, which are kept between loads of a project.
///
/// The results of VHDL files can be written to disk with [`save`](Self::save).
/// Those of SystemVerilog and Verilog files are kept only in memory.
#[derive(Debug, Clone, Default)]
pub struct SourceCache {
    entries: FxHashMap<Utf8PathBuf, CacheEntry>,
    sv: SvScanCache,
}

impl SourceCache {
    /// Creates an empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads VHDL files in parallel, and returns the results in the order of `files`.
    ///
    /// Each file is given with the settings of its conditional analysis.
    /// A path may occur several times, because a file can belong to several libraries.
    /// It is read only once.
    ///
    /// Afterwards, the cache contains only the results for the given paths and settings.
    /// If a file can't be read, its old entry stays, so that the result can be reused if the file
    /// comes back with the same contents.
    /// This happens, for example, when `risim-out/` is deleted and the built-in files are extracted
    /// again.
    pub fn load(&mut self, files: &[(Utf8PathBuf, Arc<ConditionalSettings>)]) -> Vec<LoadResult> {
        // The files of a library share their settings, so each settings object is hashed only once.
        let mut hashes: Vec<(&Arc<ConditionalSettings>, ContentHash)> = Vec::new();
        let mut settings_of: FxHashMap<&Utf8PathBuf, BTreeMap<ContentHash, &ConditionalSettings>> =
            FxHashMap::default();
        let mut requests = Vec::with_capacity(files.len());
        for (path, settings) in files {
            let known = hashes
                .iter()
                .find(|(other, _)| Arc::ptr_eq(other, settings))
                .map(|&(_, hash)| hash);
            let hash = known.unwrap_or_else(|| {
                let hash = settings.hash();
                hashes.push((settings, hash));
                hash
            });
            settings_of.entry(path).or_default().insert(hash, settings);
            requests.push((path, hash));
        }
        let previous = &self.entries;
        let results: FxHashMap<&Utf8PathBuf, Result<CacheEntry, Arc<io::Error>>> = settings_of
            .into_par_iter()
            .map(|(path, settings)| {
                let result = load_file(path, &settings, previous.get(path));
                (path, result.map_err(Arc::new))
            })
            .collect();

        let loaded = requests
            .into_iter()
            .map(|(path, settings)| match &results[path] {
                Ok(entry) => match entry.variant(settings) {
                    Some(file) => Ok(Arc::clone(file)),
                    None => unreachable!("a file is parsed with all requested settings"),
                },
                Err(error) => Err(Arc::clone(error)),
            })
            .collect();
        self.entries = results
            .into_iter()
            .filter_map(|(path, result)| {
                let entry = result.ok().or_else(|| previous.get(path).cloned())?;
                Some((path.clone(), entry))
            })
            .collect();
        loaded
    }

    /// Reads a cache that [`save`](Self::save) has written.
    ///
    /// The cache is empty if the file is missing or invalid, or if another version of the parser
    /// wrote it.
    pub fn load_persisted(path: &Utf8Path) -> Self {
        let Some(persisted) = store::read_json::<
            PersistedCache<BTreeMap<Utf8PathBuf, PersistedEntry>>,
        >(path, PARSE_CACHE_VERSION) else {
            return Self::new();
        };
        if persisted.parser_version != PARSER_VERSION {
            tracing::info!(%path, "discarding the parse cache of another parser version");
            return Self::new();
        }
        let entries = persisted
            .files
            .into_iter()
            .map(|(file_path, entry)| {
                let content_hash = entry.content_hash;
                let variants = entry
                    .variants
                    .into_iter()
                    .map(|(variant, parsed)| {
                        let file = LoadedFile {
                            content_hash,
                            design_file: parsed.map(Arc::new),
                        };
                        (variant, Arc::new(file))
                    })
                    .collect();
                let entry = CacheEntry {
                    modified: entry.modified.map(FileTime::to_system_time),
                    size: entry.size,
                    content_hash,
                    variants,
                };
                (file_path, entry)
            })
            .collect();
        Self {
            entries,
            sv: SvScanCache::new(),
        }
    }

    /// Writes the cache to `path`.
    ///
    /// # Errors
    ///
    /// Fails if the file can't be written.
    pub fn save(&self, path: &Utf8Path) -> io::Result<()> {
        let files: BTreeMap<_, _> = self
            .entries
            .iter()
            .map(|(file_path, entry)| {
                let persisted = PersistedEntryRef {
                    modified: entry.modified.and_then(FileTime::from_system_time),
                    size: entry.size,
                    content_hash: entry.content_hash,
                    variants: entry
                        .variants
                        .iter()
                        .map(|(&variant, file)| (variant, file.design_file.as_deref()))
                        .collect(),
                };
                (file_path, persisted)
            })
            .collect();
        let persisted = PersistedCache {
            parser_version: PARSER_VERSION,
            files,
        };
        store::write_json(path, PARSE_CACHE_VERSION, &persisted)
    }
}

/// Reads the VHDL file `path`, and parses it with each of `settings`, which have their hashes as
/// keys.
///
/// Results in `cached` are reused if they are for the same contents.
fn load_file(
    path: &Utf8Path,
    settings: &BTreeMap<ContentHash, &ConditionalSettings>,
    cached: Option<&CacheEntry>,
) -> io::Result<CacheEntry> {
    let metadata = fs::metadata(path)?;
    let modified = metadata.modified().ok();
    if let Some(cached) = cached
        && cached.modified.is_some()
        && cached.modified == modified
        && cached.size == metadata.len()
        && settings.keys().all(|&hash| cached.variant(hash).is_some())
    {
        let mut entry = cached.clone();
        entry
            .variants
            .retain(|variant, _| variant.is_none_or(|hash| settings.contains_key(&hash)));
        return Ok(entry);
    }

    let contents = fs::read(path)?;
    let content_hash = ContentHash::of(&contents);
    let cached = cached.filter(|cached| cached.content_hash == content_hash);
    let load = |variant: Variant, analyzed: &[u8]| {
        let known = cached.and_then(|cached| cached.variants.get(&variant).cloned());
        let file = known.unwrap_or_else(|| {
            Arc::new(LoadedFile {
                content_hash,
                design_file: VhdlDesignFile::parse(analyzed).map(Arc::new),
            })
        });
        (variant, file)
    };
    let variants = if vhdl_conditional::may_have_directives(&contents) {
        settings
            .iter()
            .map(|(&hash, settings)| {
                load(Some(hash), &vhdl_conditional::blanked(&contents, settings))
            })
            .collect()
    } else {
        BTreeMap::from([load(None, &contents)])
    };
    Ok(CacheEntry {
        modified,
        size: contents.len() as u64,
        content_hash,
        variants,
    })
}

/// A project that was built from a spec, with the problems that were found on the way.
#[derive(Debug, Clone)]
pub struct LoadedProject {
    /// The project.
    pub project: Project,
    /// Problems with the spec.
    pub config_diagnostics: Vec<Diagnostic>,
    /// Problems with files, such as unsupported types, read and parse errors, and duplicate units.
    pub project_diagnostics: Vec<Diagnostic>,
}

/// Builds the project of `spec`: collects its files, parses or scans them, and adds them to a
/// [`Project`].
///
/// Each file is parsed or scanned with the options of its library.
/// `tool` contains the conditional analysis identifiers that describe the tool; the library's
/// options can define others.
///
/// If the SystemVerilog and Verilog files of a library form one compilation unit, they are scanned
/// in order, and each file starts with the macros that the previous one leaves.
/// Otherwise, they are scanned independently of each other.
pub fn build_project(
    root: &Utf8Path,
    spec: &ProjectSpec,
    builtins_dir: &Utf8Path,
    tool: &ToolIdentifiers,
    cache: &mut SourceCache,
) -> LoadedProject {
    let collected = collect(root, spec, builtins_dir);
    let mut loaded = load_vhdl_files(&collected.libraries, tool, cache);
    let mut scanned = scan_sv_files(&collected.libraries, &mut cache.sv);

    let mut project = Project::new();
    project.set_integer_width(spec.integer_width());
    let mut config_diagnostics = collected.config_diagnostics;
    let mut project_diagnostics = collected.project_diagnostics;
    // The files with a reported problem.
    // A file can be in several libraries, but its problems are reported only once.
    // With conditional analysis, it is possible that only a later library has the problem.
    let mut reported: FxHashSet<&Utf8Path> = FxHashSet::default();
    for (index, library) in collected.libraries.iter().enumerate() {
        let library_id = match project.add_library(
            &library.name,
            library.vhdl_standard,
            library.external_path.clone(),
        ) {
            Ok(id) => id,
            Err(error) => {
                config_diagnostics.push(Diagnostic::error(error.to_string()));
                continue;
            },
        };
        project.set_library_options(library_id, library.options.clone());
        for CollectedFile {
            path,
            kind,
            vhdl_standard,
        } in &library.files
        {
            let read_error = match kind {
                FileKind::Vhdl => match loaded.remove(&(index, path.as_path())) {
                    Some(Ok(file)) => {
                        let design_file = match &file.design_file {
                            Ok(design_file) => Some(Arc::clone(design_file)),
                            Err(error) => {
                                if reported.insert(path) {
                                    project_diagnostics.push(
                                        Diagnostic::warning(format!("failed to parse: {error}"))
                                            .in_file(path),
                                    );
                                }
                                None
                            },
                        };
                        project.add_source_file(
                            library_id,
                            path,
                            *vhdl_standard,
                            file.content_hash,
                            design_file,
                        );
                        None
                    },
                    Some(Err(error)) => Some(error.to_string()),
                    None => None,
                },
                _ => match scanned.remove(&(index, path.as_path())) {
                    Some(Ok(file)) => {
                        project.add_sv_file(
                            library_id,
                            path,
                            *kind,
                            file.content_hash,
                            Some(file.design_file),
                            file.include_hashes,
                        );
                        None
                    },
                    Some(Err(error)) => Some(error.to_string()),
                    None => None,
                },
            };
            if let Some(error) = read_error
                && reported.insert(path)
            {
                project_diagnostics
                    .push(Diagnostic::error(format!("failed to read: {error}")).in_file(path));
            }
        }
    }
    project.finish();
    project_diagnostics.extend(project.diagnostics().iter().cloned());
    LoadedProject {
        project,
        config_diagnostics,
        project_diagnostics,
    }
}

/// Loads the VHDL files of `libraries` with `cache`.
///
/// The keys of the result are the index of the library and the path.
fn load_vhdl_files<'a>(
    libraries: &'a [CollectedLibrary],
    tool: &ToolIdentifiers,
    cache: &mut SourceCache,
) -> FxHashMap<(usize, &'a Utf8Path), LoadResult> {
    let mut keys = Vec::new();
    let mut files = Vec::new();
    for (index, library) in libraries.iter().enumerate() {
        let mut settings: BTreeMap<VhdlStandard, Arc<ConditionalSettings>> = BTreeMap::new();
        for file in &library.files {
            if file.kind != FileKind::Vhdl {
                continue;
            }
            let standard = file.vhdl_standard.unwrap_or(library.vhdl_standard);
            let settings = settings.entry(standard).or_insert_with(|| {
                Arc::new(ConditionalSettings::new(standard, &library.options, tool))
            });
            keys.push((index, file.path.as_path()));
            files.push((file.path.clone(), Arc::clone(settings)));
        }
    }
    keys.into_iter().zip(cache.load(&files)).collect()
}

/// Scans the SystemVerilog and Verilog files of `libraries` with `cache`.
///
/// Precompiled libraries are left out.
/// The keys of the result are the index of the library and the path.
fn scan_sv_files<'a>(
    libraries: &'a [CollectedLibrary],
    cache: &mut SvScanCache,
) -> FxHashMap<(usize, &'a Utf8Path), io::Result<sv_scan::ScannedFile>> {
    let mut chains = Vec::new();
    // For each chain, the index of the library and the paths of the files.
    let mut chain_files: Vec<(usize, Vec<&Utf8Path>)> = Vec::new();
    for (index, library) in libraries.iter().enumerate() {
        if library.external_path.is_some() || !library.has_sv() {
            continue;
        }
        let options = &library.options;
        let template = sv_scan::ScanChain {
            include_dirs: options
                .include_dirs
                .iter()
                .flatten()
                .map(|directory| directory.path.clone())
                .collect(),
            keywords: options.keywords,
            defines: initial_defines(options),
            carry_defines: options.compilation_unit == Some(CompilationUnit::Library),
            files: Vec::new(),
        };
        let files = library.files.iter().filter(|file| file.kind.is_sv());
        if template.carry_defines {
            let paths = files.clone().map(|file| file.path.as_path()).collect();
            chains.push(sv_scan::ScanChain {
                files: files.map(|file| (file.path.clone(), file.kind)).collect(),
                ..template
            });
            chain_files.push((index, paths));
        } else {
            for file in files {
                chains.push(sv_scan::ScanChain {
                    files: vec![(file.path.clone(), file.kind)],
                    ..template.clone()
                });
                chain_files.push((index, vec![file.path.as_path()]));
            }
        }
    }
    let results = cache.scan(&chains);
    chain_files
        .into_iter()
        .zip(results)
        .flat_map(|((index, paths), results)| {
            paths
                .into_iter()
                .zip(results)
                .map(move |(path, result)| ((index, path), result))
        })
        .collect()
}

/// Returns the macros of the option `defines`, with which every compilation unit starts.
fn initial_defines(options: &Options) -> Defines {
    let mut defines = Defines::new();
    for (name, define) in &options.defines {
        if let Define::Defined { formals, text } = define {
            defines.define(name, formals.as_deref(), text);
        }
    }
    defines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::Position;
    use crate::diagnostics::Range;
    use crate::diagnostics::Severity;
    use crate::spec::Encoding;
    use crate::test_support::TempRoot as Workspace;
    use crate::verilog_parser::SvParameter;

    fn glob(workspace: &Workspace, pattern: &str) -> Vec<String> {
        let root = &workspace.root;
        expand_glob(root, pattern, &root.join(OUTPUT_DIR))
            .unwrap()
            .into_iter()
            .map(|path| path.strip_prefix(root).unwrap().to_string())
            .collect()
    }

    #[test]
    fn glob_syntax() {
        let workspace = Workspace::new();
        for path in [
            "src/a.vhd",
            "src/b.vhd",
            "src/.hidden.vhd",
            "src/sub/c.vhd",
            "src/sub/deep/d.vhd",
            "src/x1.vhd",
            "tb/tb_a.vhd",
        ] {
            workspace.write(path, "");
        }
        assert_eq!(
            glob(&workspace, "src/*.vhd"),
            ["src/.hidden.vhd", "src/a.vhd", "src/b.vhd", "src/x1.vhd"]
        );
        assert_eq!(
            glob(&workspace, "src/**/*.vhd"),
            [
                "src/.hidden.vhd",
                "src/a.vhd",
                "src/b.vhd",
                "src/sub/c.vhd",
                "src/sub/deep/d.vhd",
                "src/x1.vhd",
            ]
        );
        assert_eq!(glob(&workspace, "src/?.vhd"), ["src/a.vhd", "src/b.vhd"]);
        assert_eq!(glob(&workspace, "src/[ab].vhd"), ["src/a.vhd", "src/b.vhd"]);
        assert_eq!(glob(&workspace, "src/*/c.vhd"), ["src/sub/c.vhd"]);
        assert_eq!(glob(&workspace, "*/tb_*.vhd"), ["tb/tb_a.vhd"]);
        assert_eq!(glob(&workspace, "src/a.vhd"), ["src/a.vhd"]);
        assert_eq!(glob(&workspace, "./src/../tb/tb_a.vhd"), ["tb/tb_a.vhd"]);
        assert!(glob(&workspace, "src/missing.vhd").is_empty());
        assert!(glob(&workspace, "missing/*.vhd").is_empty());
    }

    #[test]
    fn glob_is_case_sensitive() {
        let workspace = Workspace::new();
        workspace.write("src/A.VHD", "");
        assert!(glob(&workspace, "src/*.vhd").is_empty());
        assert_eq!(glob(&workspace, "src/*.VHD"), ["src/A.VHD"]);
    }

    #[test]
    fn glob_skips_output_and_git_directories() {
        let workspace = Workspace::new();
        workspace.write("a.vhd", "");
        workspace.write("risim-out/builtins/x/b.vhd", "");
        workspace.write(".git/c.vhd", "");
        workspace.write("sub/.git/d.vhd", "");
        // The output directory of a nested workspace is recognized by its lock file.
        workspace.write("nested/risim-out/.lock", "");
        workspace.write("nested/risim-out/builtins/x/e.vhd", "");
        // Without a lock file, a directory with this name is an ordinary directory.
        workspace.write("other/risim-out/f.vhd", "");
        assert_eq!(
            glob(&workspace, "**/*.vhd"),
            ["a.vhd", "other/risim-out/f.vhd"]
        );
        assert!(glob(&workspace, "risim-out/**/*.vhd").is_empty());
    }

    #[test]
    fn absolute_patterns() {
        let workspace = Workspace::new();
        workspace.write("src/a.vhd", "");
        let other_root = Utf8Path::new("/nonexistent-root");
        let pattern = format!("{}/src/*.vhd", workspace.root);
        let paths = expand_glob(other_root, &pattern, &other_root.join(OUTPUT_DIR)).unwrap();
        assert_eq!(paths, [workspace.root.join("src/a.vhd")]);
    }

    #[test]
    fn invalid_glob_is_an_error() {
        let workspace = Workspace::new();
        let excluded = workspace.root.join(OUTPUT_DIR);
        expand_glob(&workspace.root, "src/[a.vhd", &excluded).unwrap_err();
    }

    #[test]
    fn normalize_resolves_dots() {
        assert_eq!(normalize(Utf8Path::new("/a/./b/../c")), "/a/c");
        assert_eq!(normalize(Utf8Path::new("a/../../b")), "../b");
        assert_eq!(normalize(Utf8Path::new("/../a")), "/a");
    }

    #[test]
    fn file_kinds() {
        let kind = |name: &str| FileKind::from_path(Utf8Path::new(name));
        assert_eq!(kind("file.vhd"), Some(FileKind::Vhdl));
        assert_eq!(kind("file.VHDL"), Some(FileKind::Vhdl));
        assert_eq!(kind("file.vho"), Some(FileKind::Vhdl));
        assert_eq!(kind("file.sv"), Some(FileKind::SystemVerilog));
        assert_eq!(kind("file.v"), Some(FileKind::Verilog));
        assert_eq!(kind("file.Vo"), Some(FileKind::Verilog));
        assert_eq!(kind("file.svh"), Some(FileKind::Header));
        assert_eq!(kind("file.VH"), Some(FileKind::Header));
        assert_eq!(
            kind("file.svp"),
            Some(FileKind::Skipped(SkipReason::Encrypted))
        );
        assert_eq!(
            kind("file.vp"),
            Some(FileKind::Skipped(SkipReason::Encrypted))
        );
        assert_eq!(
            kind("file.vams"),
            Some(FileKind::Skipped(SkipReason::VerilogAms))
        );
        assert_eq!(kind("file.foo"), None);
        assert_eq!(kind("file"), None);
        assert_eq!(kind(".sv"), None);

        assert!(FileKind::SystemVerilog.is_sv() && FileKind::Verilog.is_sv());
        assert!(!FileKind::Vhdl.is_sv() && !FileKind::Header.is_sv());
        assert_eq!(
            FileKind::SystemVerilog.default_keywords(),
            Some("1800-2023")
        );
        assert_eq!(FileKind::Verilog.default_keywords(), Some("1364-2005"));
        assert_eq!(FileKind::Header.default_keywords(), None);
        for sv_kind in [FileKind::SystemVerilog, FileKind::Verilog] {
            let version = sv_kind.default_keywords().unwrap();
            assert!(crate::spec::KEYWORD_VERSIONS.contains(&version));
        }
        let keywords = |version: &str| Some(version.parse().unwrap());
        assert_eq!(FileKind::Verilog.keyword_set(None), KeywordSet::Verilog1364);
        assert_eq!(FileKind::SystemVerilog.keyword_set(None), KeywordSet::Sv);
        assert_eq!(
            FileKind::SystemVerilog.keyword_set(keywords("1364-2001")),
            KeywordSet::Verilog1364
        );
        assert_eq!(
            FileKind::Verilog.keyword_set(keywords("1800-2017")),
            KeywordSet::Sv
        );
    }

    #[test]
    fn content_hash_round_trips_through_json() {
        let hash = ContentHash::of(b"entity foo is end;");
        let json = serde_json::to_string(&hash).unwrap();
        assert_eq!(json.len(), 66);
        assert_eq!(serde_json::from_str::<ContentHash>(&json).unwrap(), hash);
    }

    #[test]
    fn collect_reports_patterns_and_file_types() {
        let workspace = Workspace::new();
        let a_vhd = workspace.write("src/a.vhd", "");
        workspace.write("src/readme.txt", "");
        let mut spec = ProjectSpec::new();
        spec.add_library("lib", ["src/*", "src/a.vhd", "nothing/*.vhd"]);
        let collected = collect(&workspace.root, &spec, Utf8Path::new("/builtins"));

        let names: Vec<_> = collected
            .libraries
            .iter()
            .map(|library| library.name.as_str())
            .collect();
        assert_eq!(names, ["vunit_lib", "osvvm", "lib"]);
        assert_eq!(
            collected.libraries[2].files,
            [CollectedFile {
                path: a_vhd,
                kind: FileKind::Vhdl,
                vhdl_standard: None,
            }]
        );
        assert!(
            collected.libraries[0].files[0]
                .path
                .starts_with("/builtins/vhdl/")
        );

        assert_eq!(collected.config_diagnostics.len(), 1);
        assert_eq!(collected.config_diagnostics[0].severity, Severity::Warning);
        assert!(
            collected.config_diagnostics[0]
                .message
                .contains("nothing/*.vhd")
        );
        assert_eq!(collected.project_diagnostics.len(), 1);
    }

    #[test]
    fn collect_sv_files() {
        let workspace = Workspace::new();
        let paths: Vec<Utf8PathBuf> = [
            "src/a.sv",
            "src/b.v",
            "src/c.vo",
            "src/d.vhd",
            "src/e.svh",
            "src/f.vh",
            "src/g.svp",
            "src/h.vp",
            "src/i.vams",
        ]
        .into_iter()
        .map(|path| workspace.write(path, ""))
        .collect();
        let mut spec = ProjectSpec::new();
        spec.add_library("lib", ["src/*"]);
        let collected = collect(&workspace.root, &spec, Utf8Path::new("/builtins"));

        assert_eq!(collected.config_diagnostics, []);
        let lib = &collected.libraries[2];
        let files: Vec<_> = lib
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.kind))
            .collect();
        assert_eq!(
            files,
            [
                (paths[0].as_str(), FileKind::SystemVerilog),
                (paths[1].as_str(), FileKind::Verilog),
                (paths[2].as_str(), FileKind::Verilog),
                (paths[3].as_str(), FileKind::Vhdl),
            ]
        );
        // Include files are left out without a warning; skipped files have a warning with the
        // reason.
        assert_eq!(
            collected.project_diagnostics,
            [
                Diagnostic::warning("encrypted files aren't supported; skipped").in_file(&paths[6]),
                Diagnostic::warning("encrypted files aren't supported; skipped").in_file(&paths[7]),
                Diagnostic::warning("Verilog-AMS files aren't supported; skipped")
                    .in_file(&paths[8]),
            ]
        );
    }

    #[test]
    fn collect_adds_the_verilog_builtins_with_sv_files_only() {
        let workspace = Workspace::new();
        workspace.write("rtl/a.sv", "");
        workspace.write("vhdl/b.vhd", "");
        let mut spec = ProjectSpec::new();
        spec.options.include_dirs = Some(vec![IncludeDir::new("inc")]);
        spec.add_library("rtl", ["rtl/*"])
            .add_library("vhdl", ["vhdl/*"]);
        let builtins = Utf8Path::new("/builtins");
        let collected = collect(&workspace.root, &spec, builtins);

        let vunit_lib = &collected.libraries[0];
        let last = vunit_lib.files.last().unwrap();
        assert_eq!(
            (last.path.as_str(), last.kind),
            ("/builtins/verilog/vunit_pkg.sv", FileKind::SystemVerilog)
        );
        // The built-in libraries have no include directories.
        // Only libraries with SystemVerilog files have VUnit's include directory.
        assert_eq!(vunit_lib.options.include_dirs, None);
        let include_dirs = |index: usize| {
            collected.libraries[index]
                .options
                .include_dirs
                .iter()
                .flatten()
                .map(|directory| directory.path.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            include_dirs(2),
            [builtins.join("verilog/include"), workspace.root.join("inc")]
        );
        assert_eq!(include_dirs(3), [workspace.root.join("inc")]);

        // Without SystemVerilog files, neither the package nor the include directory is added.
        let mut vhdl_spec = ProjectSpec::new();
        vhdl_spec.add_library("vhdl", ["vhdl/*"]);
        let vhdl_only = collect(&workspace.root, &vhdl_spec, builtins);
        assert!(
            vhdl_only
                .libraries
                .iter()
                .flat_map(|library| &library.files)
                .all(|file| file.kind == FileKind::Vhdl)
        );
        assert_eq!(vhdl_only.libraries[2].options.include_dirs, None);

        // A SystemVerilog file that is added to `vunit_lib` counts too.
        let mut vunit_lib_spec = ProjectSpec::new();
        vunit_lib_spec.add_library("vunit_lib", ["rtl/*"]);
        let in_vunit_lib = collect(&workspace.root, &vunit_lib_spec, builtins);
        let files: Vec<&str> = in_vunit_lib.libraries[0]
            .files
            .iter()
            .rev()
            .take(2)
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(
            files,
            [
                workspace.root.join("rtl/a.sv").as_str(),
                "/builtins/verilog/vunit_pkg.sv"
            ]
        );
    }

    #[test]
    fn collect_adds_user_files_to_vunit_lib() {
        let workspace = Workspace::new();
        let tb = workspace.write("test/tb_queue.vhd", "");
        let mut spec = ProjectSpec::new();
        spec.add_library("VUnit_Lib", ["test/*.vhd"]);
        let collected = collect(&workspace.root, &spec, Utf8Path::new("/builtins"));
        assert_eq!(collected.config_diagnostics, []);
        let names: Vec<_> = collected
            .libraries
            .iter()
            .map(|library| library.name.as_str())
            .collect();
        assert_eq!(names, ["vunit_lib", "osvvm"]);
        assert_eq!(
            collected.libraries[0].files.last(),
            Some(&CollectedFile {
                path: tb,
                kind: FileKind::Vhdl,
                vhdl_standard: None,
            })
        );
    }

    #[test]
    fn collect_gives_the_projects_relaxed_to_every_library() {
        let workspace = Workspace::new();
        let mut spec = ProjectSpec::new();
        spec.add_library("lib", Vec::<String>::new())
            .add_external_library("ext", ".");
        spec.options.relaxed = true;
        let collected = collect(&workspace.root, &spec, Utf8Path::new("/builtins"));
        let relaxed: Vec<_> = collected
            .libraries
            .iter()
            .map(|library| (library.name.as_str(), library.options.relaxed))
            .collect();
        assert_eq!(
            relaxed,
            [
                ("vunit_lib", true),
                ("osvvm", true),
                ("lib", true),
                ("ext", false)
            ]
        );
    }

    #[test]
    fn collect_merges_the_options_of_libraries() {
        let workspace = Workspace::new();
        workspace.write("inc/defs.svh", "");
        let mut spec = ProjectSpec::new();
        spec.options = Options {
            relaxed: true,
            include_dirs: Some(vec![IncludeDir::new("project")]),
            defines: BTreeMap::from([
                ("WIDTH".to_owned(), Define::text("8")),
                ("DEBUG".to_owned(), Define::text("")),
            ]),
            encoding: Some(Encoding::Latin1),
            ..Options::default()
        };
        spec.add_library("lib", Vec::<String>::new())
            .add_library("plain", Vec::<String>::new());
        let LibrarySpec::Sources { options, .. } = &mut spec.libraries[0] else {
            unreachable!();
        };
        *options = Options {
            include_dirs: Some(vec![IncludeDir::new("./inc/../inc")]),
            defines: BTreeMap::from([("DEBUG".to_owned(), Define::Removed)]),
            sv_libraries: Some(vec!["plain".to_owned()]),
            ..Options::default()
        };
        let collected = collect(&workspace.root, &spec, Utf8Path::new("/builtins"));

        let options_of = |name: &str| {
            &collected
                .libraries
                .iter()
                .find(|library| library.name == name)
                .unwrap()
                .options
        };
        let relaxed = Options {
            relaxed: true,
            ..Options::default()
        };
        assert_eq!(*options_of("vunit_lib"), relaxed);
        assert_eq!(*options_of("osvvm"), relaxed);
        assert_eq!(
            *options_of("lib"),
            Options {
                relaxed: true,
                include_dirs: Some(vec![IncludeDir::new(workspace.root.join("inc"))]),
                defines: BTreeMap::from([("WIDTH".to_owned(), Define::text("8"))]),
                encoding: Some(Encoding::Latin1),
                sv_libraries: Some(vec!["plain".to_owned()]),
                ..Options::default()
            }
        );
        // The project's include directories are also resolved for libraries without their own.
        assert_eq!(
            options_of("plain").include_dirs,
            Some(vec![IncludeDir::new(workspace.root.join("project"))])
        );
    }

    #[test]
    fn collect_warns_once_about_a_missing_include_dir() {
        let workspace = Workspace::new();
        let location = PatternLocation {
            file: workspace.root.join("risim-config.toml"),
            range: Range {
                start: Position::new(3, 17),
                end: Position::new(3, 25),
            },
        };
        let mut spec = ProjectSpec::new();
        spec.options.include_dirs = Some(vec![IncludeDir {
            path: "missing".into(),
            location: Some(location.clone()),
        }]);
        spec.add_library("a", Vec::<String>::new())
            .add_library("b", Vec::<String>::new());
        let collected = collect(&workspace.root, &spec, Utf8Path::new("/builtins"));

        let missing = workspace.root.join("missing");
        assert_eq!(
            collected.config_diagnostics,
            [
                Diagnostic::warning(format!("include directory {missing} doesn't exist"))
                    .in_file(&location.file)
                    .at(Some(location.range))
            ]
        );
        // The directory stays, since it may be created later.
        for library in &collected.libraries[2..] {
            let directories = library.options.include_dirs.as_deref().unwrap();
            assert_eq!(directories[0].path, missing);
        }
    }

    #[test]
    fn collect_validates_library_names() {
        let workspace = Workspace::new();
        let mut spec = ProjectSpec::new();
        spec.add_library("work", Vec::<String>::new())
            .add_external_library("VUnit_Lib", ".")
            .add_library("Lib", Vec::<String>::new())
            .add_library("LIB", Vec::<String>::new())
            .add_library("OSVVM", Vec::<String>::new());
        let collected = collect(&workspace.root, &spec, Utf8Path::new("/builtins"));
        let names: Vec<_> = collected
            .libraries
            .iter()
            .map(|library| library.name.as_str())
            .collect();
        assert_eq!(names, ["vunit_lib", "Lib", "OSVVM"]);
        let severities: Vec<_> = collected
            .config_diagnostics
            .iter()
            .map(|diagnostic| diagnostic.severity)
            .collect();
        assert_eq!(
            severities,
            [
                Severity::Error,
                Severity::Error,
                Severity::Error,
                Severity::Warning
            ]
        );
    }

    /// Loads the file `path` with the default settings.
    fn load_one(cache: &mut SourceCache, path: &Utf8Path) -> LoadResult {
        let files = [(path.to_owned(), Arc::new(ConditionalSettings::default()))];
        cache.load(&files).remove(0)
    }

    #[test]
    fn cache_reuses_unchanged_files() {
        let workspace = Workspace::new();
        let path = workspace.write("a.vhd", "entity a is end;");
        let mut cache = SourceCache::new();
        let first = load_one(&mut cache, &path);
        let first = Arc::clone(first.as_ref().unwrap());
        let second = load_one(&mut cache, &path);
        assert!(Arc::ptr_eq(&first, second.as_ref().unwrap()));

        workspace.write("a.vhd", "entity b is end;");
        // Force a different modification time, in case those of the file system are coarse.
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        let third = load_one(&mut cache, &path);
        let third = third.as_ref().unwrap();
        assert_ne!(third.content_hash, first.content_hash);
        let design_file = third.design_file.as_ref().unwrap();
        assert_eq!(design_file.entities[0].identifier, "b");
    }

    #[test]
    fn cache_persists_parse_results() {
        let workspace = Workspace::new();
        let good = workspace.write("good.vhd", "entity good is end;");
        let bad = workspace.write("bad.vhd", "entity bad is\n port (x : in bit;\nend;");
        let cache_file = workspace.root.join("parse_cache.json");
        let files = [good, bad].map(|path| (path, Arc::new(ConditionalSettings::default())));
        let mut cache = SourceCache::new();
        let first = cache.load(&files);
        cache.save(&cache_file).unwrap();

        let mut restored = SourceCache::load_persisted(&cache_file);
        assert_eq!(restored.entries.len(), 2);
        let second = restored.load(&files);
        for (original, loaded) in first.iter().zip(&second) {
            let (original, loaded) = (original.as_ref().unwrap(), loaded.as_ref().unwrap());
            assert_eq!(original.content_hash, loaded.content_hash);
            assert_eq!(original.design_file, loaded.design_file);
        }
        second[1]
            .as_ref()
            .unwrap()
            .design_file
            .as_ref()
            .unwrap_err();

        // A cache of another parser version is discarded.
        let text = fs::read_to_string(&cache_file).unwrap().replace(
            &format!("\"parser_version\":{PARSER_VERSION}"),
            "\"parser_version\":0",
        );
        fs::write(&cache_file, text).unwrap();
        assert!(SourceCache::load_persisted(&cache_file).entries.is_empty());
        assert!(
            SourceCache::load_persisted(&workspace.root.join("missing"))
                .entries
                .is_empty()
        );
    }

    #[test]
    fn cache_reports_missing_files() {
        let mut cache = SourceCache::new();
        let path = Utf8PathBuf::from("/nonexistent/a.vhd");
        let loaded = load_one(&mut cache, &path);
        loaded.as_ref().unwrap_err();
    }

    #[test]
    fn cache_keeps_the_parse_result_of_a_file_that_comes_back() {
        let workspace = Workspace::new();
        let path = workspace.write("a.vhd", "entity a is end;");
        let mut cache = SourceCache::new();
        let first = load_one(&mut cache, &path);
        let first = Arc::clone(first.as_ref().unwrap());

        fs::remove_file(&path).unwrap();
        load_one(&mut cache, &path).unwrap_err();
        // Written again with the same contents, but another modification time.
        workspace.write("a.vhd", "entity a is end;");
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        let again = load_one(&mut cache, &path);
        assert!(Arc::ptr_eq(&first, again.as_ref().unwrap()));

        // A path that isn't loaded anymore is dropped.
        cache.load(&[]);
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn build_project_reports_parse_failures_once() {
        let workspace = Workspace::new();
        workspace.write(
            "src/bad.vhd",
            "entity foo is\n port (foo : in bit;\nend entity;\n",
        );
        workspace.write("src/good.vhd", "entity good is end entity;\n");
        let builtins_dir = builtins::extract(&workspace.root.join("risim-out/builtins")).unwrap();
        let mut spec = ProjectSpec::new();
        spec.add_library("a", ["src/*.vhd"])
            .add_library("b", ["src/*.vhd"]);
        let loaded = build_project(
            &workspace.root,
            &spec,
            &builtins_dir,
            &ToolIdentifiers::default(),
            &mut SourceCache::new(),
        );

        assert_eq!(loaded.config_diagnostics, []);
        let messages: Vec<_> = loaded
            .project_diagnostics
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(messages[0].contains("bad.vhd") && messages[0].contains("failed to parse"));

        let project = &loaded.project;
        let library_a = project.find_library("A").unwrap();
        let good = project.library(library_a).primary_unit("good").unwrap();
        assert_eq!(
            project.file(good.file).path,
            workspace.root.join("src/good.vhd")
        );
        // The built-in files are parsed too.
        let vunit_lib = project.find_library("vunit_lib").unwrap();
        assert!(project.library(vunit_lib).primary_unit("run_pkg").is_some());
    }

    /// Checks the standards that patterns set.
    ///
    /// A standard applies to all VHDL files that the pattern matches, even if another pattern of
    /// the library matches them too.
    /// If two patterns set different standards, the later one gets an error, and the first standard
    /// applies.
    #[test]
    fn standards_of_patterns() {
        let workspace = Workspace::new();
        for path in ["src/a.vhd", "src/b.vhd", "src/c.sv", "ip/d.vhd"] {
            workspace.write(path, "");
        }
        let pattern = |pattern: &str, vhdl_standard: Option<VhdlStandard>| FilePattern {
            vhdl_standard,
            ..FilePattern::new(pattern)
        };
        let collected = |patterns: Vec<FilePattern>| {
            let mut spec = ProjectSpec::new();
            spec.libraries.push(LibrarySpec::Sources {
                name: "lib".to_owned(),
                files: patterns,
                vhdl_standard: None,
                options: Options::default(),
            });
            let collected = collect(&workspace.root, &spec, Utf8Path::new("/builtins"));
            let files: Vec<(String, Option<VhdlStandard>)> = collected
                .libraries
                .iter()
                .find(|library| library.name == "lib")
                .unwrap()
                .files
                .iter()
                .map(|file| {
                    (
                        file.path.file_name().unwrap().to_owned(),
                        file.vhdl_standard,
                    )
                })
                .collect();
            let messages: Vec<String> = collected
                .config_diagnostics
                .iter()
                .map(|diagnostic| diagnostic.message.clone())
                .collect();
            (files, messages)
        };
        let old = Some(VhdlStandard::Vhdl2008);
        let new = Some(VhdlStandard::Vhdl2019);
        let named = |files: &[(&str, Option<VhdlStandard>)]| {
            files
                .iter()
                .map(|&(name, standard)| (name.to_owned(), standard))
                .collect::<Vec<_>>()
        };

        let expected_after = named(&[("a.vhd", None), ("b.vhd", new), ("c.sv", None)]);
        let after = collected(vec![pattern("src/*", None), pattern("src/b*", new)]);
        assert_eq!(after, (expected_after, Vec::new()));
        let before = collected(vec![pattern("src/b*", new), pattern("src/*", None)]);
        let expected_before = named(&[("b.vhd", new), ("a.vhd", None), ("c.sv", None)]);
        assert_eq!(before, (expected_before, Vec::new()));
        let same = collected(vec![pattern("src/*", new), pattern("src/b*", new)]);
        let expected = named(&[("a.vhd", new), ("b.vhd", new), ("c.sv", None)]);
        assert_eq!(same, (expected.clone(), Vec::new()));

        let (files, messages) = collected(vec![pattern("src/*", new), pattern("**/*.vhd", old)]);
        assert_eq!(files, [expected, named(&[("d.vhd", old)])].concat());
        let path = workspace.root.join("src/a.vhd");
        assert_eq!(
            messages,
            [format!(
                "the patterns 'src/*' and '**/*.vhd' give {path} different VHDL standards, 2019 \
                 and 2008"
            )]
        );
    }

    /// A file with directives has one parse result for each of its settings, and other files have
    /// only one.
    ///
    /// The cache keeps the results for the settings of the last load, and `parse_cache.json`
    /// contains them too.
    #[test]
    fn cache_keeps_a_result_per_settings() {
        let workspace = Workspace::new();
        let conditional = workspace.write(
            "conditional.vhd",
            "`if BOARD = \"a\" then\nentity a is end;\n`else\nentity b is end;\n`end if\n",
        );
        let plain = workspace.write("plain.vhd", "entity plain is end;");
        let settings = |board: &str| {
            Arc::new(ConditionalSettings {
                defines: BTreeMap::from([("board".to_owned(), board.to_owned())]),
                ..ConditionalSettings::default()
            })
        };
        let (on_a, on_b) = (settings("a"), settings("b"));
        let files = [
            (conditional.clone(), Arc::clone(&on_a)),
            (plain.clone(), Arc::clone(&on_a)),
            (conditional.clone(), Arc::clone(&on_b)),
            (plain, on_b),
        ];
        let entities = |loaded: &[LoadResult]| -> Vec<String> {
            loaded
                .iter()
                .map(|file| {
                    let file = file.as_ref().unwrap().design_file.as_ref().unwrap();
                    assert_eq!(file.entities.len(), 1);
                    file.entities[0].identifier.clone()
                })
                .collect()
        };
        let mut cache = SourceCache::new();
        let first = cache.load(&files);
        assert_eq!(entities(&first), ["a", "plain", "b", "plain"]);
        assert!(Arc::ptr_eq(
            first[1].as_ref().unwrap(),
            first[3].as_ref().unwrap()
        ));
        let cache_file = workspace.root.join("parse_cache.json");
        cache.save(&cache_file).unwrap();
        let mut restored = SourceCache::load_persisted(&cache_file);
        assert_eq!(restored.entries[&conditional].variants.len(), 2);
        assert_eq!(
            entities(&restored.load(&files)),
            ["a", "plain", "b", "plain"]
        );

        let again = cache.load(&files[..1]);
        assert!(Arc::ptr_eq(
            first[0].as_ref().unwrap(),
            again[0].as_ref().unwrap()
        ));
        assert_eq!(cache.entries[&conditional].variants.len(), 1);
        assert_eq!(entities(&cache.load(&files[2..3])), ["b"]);
    }

    /// A file in two libraries has different design units if their `vhdl-defines` differ.
    ///
    /// One of the files has a syntax error in the branch that only the later libraries see, and
    /// this error is reported once.
    #[test]
    fn conditional_analysis_of_a_file_in_two_libraries() {
        let workspace = Workspace::new();
        workspace.write(
            "src/e.vhd",
            "`if BOARD = \"a\" and TOOL_NAME = \"tool\" then\nentity on_a is end entity;\n`else\n\
             entity other is end entity;\n`end if\n",
        );
        let half_bad = workspace.write(
            "src/half_bad.vhd",
            "`if BOARD = \"a\" then\nentity good is end entity;\n`else\n\
             entity bad is\n port (x : in bit;\nend;\n`end if\n",
        );
        let builtins_dir = builtins::extract(&workspace.root.join("risim-out/builtins")).unwrap();
        let mut spec = ProjectSpec::new();
        spec.options.vhdl_defines = BTreeMap::from([("board".to_owned(), Some("a".to_owned()))]);
        for name in ["first", "second", "third"] {
            spec.add_library(name, ["src/*.vhd"]);
        }
        for library in &mut spec.libraries[1..] {
            let LibrarySpec::Sources { options, .. } = library else {
                unreachable!();
            };
            options.vhdl_defines = BTreeMap::from([("board".to_owned(), None)]);
        }
        let tool = ToolIdentifiers {
            name: "tool".to_owned(),
            ..ToolIdentifiers::default()
        };
        let cache = &mut SourceCache::new();
        let loaded = build_project(&workspace.root, &spec, &builtins_dir, &tool, cache);
        assert_eq!(loaded.config_diagnostics, []);
        let project = &loaded.project;
        let has = |library: &str, unit: &str| {
            let library = project.find_library(library).unwrap();
            project.library(library).primary_unit(unit).is_some()
        };
        assert!(has("first", "on_a") && !has("first", "other"));
        assert!(has("second", "other") && !has("second", "on_a"));
        assert!(has("first", "good"));
        let problems: Vec<_> = loaded
            .project_diagnostics
            .iter()
            .map(|diagnostic| diagnostic.file.as_deref())
            .collect();
        assert_eq!(problems, [Some(half_bad.as_path())]);
        let args = |library| project.analyze_args(project.find_library(library).unwrap());
        assert_eq!(args("first"), ["--vhdl-define=board=a"]);
        assert_eq!(args("second"), [""; 0]);
    }

    #[test]
    fn build_project_scans_sv_files_with_their_library_options() {
        let workspace = Workspace::new();
        workspace.write("inc/defs.svh", "`define WIDTH 8\n");
        workspace.write("pkgs/types_pkg.sv", "package types_pkg;\nendpackage\n");
        workspace.write(
            "rtl/a.sv",
            "`include \"defs.svh\"\n`define CARRIED carried\nmodule `NAME;\n  import \
             types_pkg::*;\nendmodule\n",
        );
        workspace.write("rtl/b.sv", "module `CARRIED;\nendmodule\n");
        workspace.write(
            "tb/tb_sv.sv",
            "`include \"vunit_defines.svh\"\nmodule tb_sv;\n  `TEST_SUITE begin\n  \
             end\nendmodule\n",
        );
        let builtins_dir = builtins::extract(&workspace.root.join("risim-out/builtins")).unwrap();
        let mut spec = ProjectSpec::new();
        spec.options.defines = BTreeMap::from([("NAME".to_owned(), Define::text("from_option"))]);
        spec.add_library("pkgs", ["pkgs/*.sv"])
            .add_library("rtl", ["rtl/*.sv"])
            .add_library("tb", ["tb/*.sv"]);
        let LibrarySpec::Sources { options, .. } = &mut spec.libraries[1] else {
            unreachable!();
        };
        *options = Options {
            include_dirs: Some(vec![IncludeDir::new("inc")]),
            compilation_unit: Some(CompilationUnit::Library),
            ..Options::default()
        };
        let mut cache = SourceCache::new();
        let loaded = build_project(
            &workspace.root,
            &spec,
            &builtins_dir,
            &ToolIdentifiers::default(),
            &mut cache,
        );
        assert_eq!(loaded.config_diagnostics, []);
        assert_eq!(loaded.project_diagnostics, []);

        let project = &loaded.project;
        let library = |name: &str| project.library(project.find_library(name).unwrap());
        let rtl = library("rtl");
        // `NAME` is a macro of the options.
        // `CARRIED` comes from the previous file, because the library is one compilation unit.
        assert!(rtl.sv_definition("from_option").is_some());
        assert!(rtl.sv_definition("carried").is_some());
        let rtl_dependencies: Vec<&str> = rtl
            .sv_dependencies()
            .map(|dependency| project.library(dependency).name.as_str())
            .collect();
        assert_eq!(rtl_dependencies, ["pkgs", "vunit_lib"]);
        // `vunit_lib` contains VUnit's SystemVerilog package, and the testbench can use VUnit's
        // macros.
        assert!(library("vunit_lib").sv_package("vunit_pkg").is_some());
        let tb = library("tb").sv_definition("tb_sv").unwrap().1;
        let parameters = &project.file(tb).sv_file.as_ref().unwrap().definitions[0].parameters;
        assert_eq!(
            parameters,
            &[SvParameter {
                name: "runner_cfg".to_owned(),
                string: true
            }]
        );
        let args = project.analyze_args(project.find_library("rtl").unwrap());
        assert_eq!(
            args,
            [
                "--compilation-unit=library".to_owned(),
                format!("--include-dir={}", builtins_dir.join("verilog/include")),
                format!("--include-dir={}", workspace.root.join("inc")),
                "--define=NAME=from_option".to_owned(),
                "--sv-library=pkgs".to_owned(),
                "--sv-library=vunit_lib".to_owned(),
            ]
        );

        // A second build reuses the scans.
        let again = build_project(
            &workspace.root,
            &spec,
            &builtins_dir,
            &ToolIdentifiers::default(),
            &mut cache,
        );
        let path = workspace.root.join("rtl/b.sv");
        let sv_file = |built: &LoadedProject| {
            let model = &built.project;
            let rtl_id = model.find_library("rtl").unwrap();
            let file = model.library(rtl_id).file(&path).unwrap();
            Arc::clone(model.file(file).sv_file.as_ref().unwrap())
        };
        assert!(Arc::ptr_eq(&sv_file(&loaded), &sv_file(&again)));
    }
}
