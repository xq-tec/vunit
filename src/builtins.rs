// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The built-in libraries: VUnit's own library and OSVVM, which every project gets.
//!
//! `build.rs` embeds the files of both libraries into the crate.
//! [`select`] picks the files that a project needs, and [`extract`] writes all of them to disk, so
//! that they can be compiled.
//!
//! The selection is a port of `builtins.py`.
//! It assumes a simulator that supports context declarations, package generics, and the call paths
//! of VHDL-2019, and that has no vendor-specific coverage API.
//! The selection of the OSVVM files follows an older version of `builtins.py`, because upstream has
//! moved OSVVM into a package of its own; see `UPSTREAM.md`.
//!
//! A project with SystemVerilog or Verilog files also gets VUnit's SystemVerilog package in
//! `vunit_lib`, which contains the test runner for SystemVerilog testbenches.
//! The include directory with its macros (`vunit_defines.svh`) isn't part of the selection;
//! [`sources::collect`](crate::sources::collect) adds it to the libraries.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::process;
use std::time::Duration;

use camino::Utf8Path;
use camino::Utf8PathBuf;

use crate::diagnostics::Diagnostic;
use crate::spec::Feature;
use crate::vhdl_standard::VhdlStandard;

/// An embedded file of a built-in library.
#[derive(Debug)]
pub struct BuiltinFile {
    /// The path relative to VUnit's `vunit/` directory, with `/` separators, for example
    /// `vhdl/check/src/check.vhd`.
    pub rel_path: &'static str,
    /// The file contents.
    pub contents: &'static [u8],
}

impl BuiltinFile {
    /// Returns the file name without directories.
    pub fn file_name(&self) -> &'static str {
        self.rel_path
            .rsplit_once('/')
            .map_or(self.rel_path, |(_, name)| name)
    }

    /// Returns the directory part of `rel_path`.
    pub fn dir(&self) -> &'static str {
        self.rel_path.rsplit_once('/').map_or("", |(dir, _)| dir)
    }
}

include!(concat!(env!("OUT_DIR"), "/builtin_files.rs"));

/// The name of the library with the VUnit VHDL packages.
pub const VUNIT_LIB: &str = "vunit_lib";

/// The name of the OSVVM library.
pub const OSVVM_LIB: &str = "osvvm";

/// Returns all embedded files, sorted by [`BuiltinFile::rel_path`].
pub fn all_files() -> &'static [BuiltinFile] {
    BUILTIN_FILES
}

/// Returns a hash that identifies the embedded files.
pub const fn hash() -> &'static str {
    BUILTINS_HASH
}

/// A built-in library and its files, in the order in which VUnit adds them.
#[derive(Debug)]
pub struct BuiltinLibrary {
    /// The library name.
    pub name: &'static str,
    /// The files to compile into the library.
    pub files: Vec<&'static BuiltinFile>,
}

/// The built-in libraries for a project, and problems with the requested features.
#[derive(Debug)]
pub struct Selection {
    /// `vunit_lib`, and then `osvvm`, unless the project defines its own.
    pub libraries: Vec<BuiltinLibrary>,
    /// Errors for features that the VHDL standard doesn't support.
    pub diagnostics: Vec<Diagnostic>,
}

/// OSVVM files that are never compiled: the BVUL variant of the alert body, and the coverage API of
/// Aldec.
const OSVVM_EXCLUDED: [&str; 2] = ["AlertLogPkg_body_BVUL.vhd", "VendorCovApiPkg_Aldec.vhd"];

/// OSVVM variants for simulators without package generics, which riSim doesn't need.
const OSVVM_WITHOUT_PACKAGE_GENERICS: [&str; 4] = [
    "ScoreboardPkg_int_c.vhd",
    "ScoreboardPkg_slv_c.vhd",
    "MemoryPkg_c.vhd",
    "MemoryPkg_orig_c.vhd",
];

/// Selects the built-in files for a project.
///
/// The core packages of VUnit are always selected, and so is its package `com` from VHDL-2008 on.
/// `features` adds optional packages.
/// A feature that `standard` doesn't support is left out, with an error in the result.
///
/// `include_osvvm` is `false` if the project defines its own `osvvm` library.
/// `has_sv` says whether the project has SystemVerilog or Verilog files.
/// If so, `vunit_lib` ends with VUnit's SystemVerilog package.
pub fn select(
    standard: VhdlStandard,
    features: &BTreeSet<Feature>,
    include_osvvm: bool,
    has_sv: bool,
) -> Selection {
    let mut diagnostics = Vec::new();
    let mut vunit_lib = Vec::new();

    // `add_vhdl_builtins` of `builtins.py`: data types, logging, top-level contexts, and core
    // packages.
    add_files(&mut vunit_lib, standard, files_in("vhdl/data_types/src"));
    for key in ["string", "integer_vector"] {
        let path = format!("vhdl/data_types/src/api/external_{key}_pkg.vhd");
        add_files(&mut vunit_lib, standard, file(&path).into_iter());
    }
    // There are two bodies of the location package, and the standard selects one of them.
    // As in VUnit, it comes before the other logging files.
    // The body for VHDL-2019 takes the location of a log or check from the call path.
    // The other one leaves the location empty.
    let (location_body, logging): (Vec<_>, Vec<_>) = files_in("vhdl/logging/src")
        .partition(|file| file.file_name().starts_with("location_pkg-body"));
    add_files(&mut vunit_lib, standard, location_body.into_iter());
    add_files(&mut vunit_lib, standard, logging.into_iter());
    add_files(&mut vunit_lib, standard, files_in("vhdl"));
    for dir in ["core", "string_ops", "check", "dictionary", "run", "path"] {
        add_files(
            &mut vunit_lib,
            standard,
            files_in(&format!("vhdl/{dir}/src")),
        );
    }

    let requires_2008 = |feature: Feature, errors: &mut Vec<Diagnostic>| {
        let supported = standard >= VhdlStandard::Vhdl2008;
        if !supported {
            errors.push(Diagnostic::error(format!(
                "VUnit feature '{feature}' requires VHDL-2008 or later, but the project uses \
                 VHDL-{standard}"
            )));
        }
        supported
    };

    // VUnit always adds `com`, but it only exists from VHDL-2008 on.
    if standard >= VhdlStandard::Vhdl2008 {
        add_files(&mut vunit_lib, standard, files_in("vhdl/com/src"));
    }
    if features.contains(&Feature::Random) && requires_2008(Feature::Random, &mut diagnostics) {
        // VUnit adds these files without filtering them by standard.
        vunit_lib.extend(files_in("vhdl/random/src"));
    }
    if features.contains(&Feature::VerificationComponents)
        && requires_2008(Feature::VerificationComponents, &mut diagnostics)
    {
        add_files(
            &mut vunit_lib,
            standard,
            files_in("vhdl/verification_components/src"),
        );
    }

    if has_sv {
        // `add_verilog_builtins` of `builtins.py`.
        vunit_lib.extend(sv_files_in("verilog"));
    }

    let mut libraries = vec![BuiltinLibrary {
        name: VUNIT_LIB,
        files: vunit_lib,
    }];
    if include_osvvm {
        let osvvm = files_in("vhdl/osvvm")
            .filter(|file| {
                let name = file.file_name();
                !OSVVM_EXCLUDED.contains(&name)
                    && !name.contains("2019")
                    && !OSVVM_WITHOUT_PACKAGE_GENERICS.contains(&name)
            })
            .collect();
        libraries.push(BuiltinLibrary {
            name: OSVVM_LIB,
            files: osvvm,
        });
    }

    Selection {
        libraries,
        diagnostics,
    }
}

/// Adds the files of `files` that `standard` allows to `library`.
///
/// The tags in a file's name, such as `-2008m`, can exclude the standard.
/// Context declarations are skipped if the standard has none.
/// This is `Builtins._add_files` of `builtins.py`.
fn add_files(
    library: &mut Vec<&'static BuiltinFile>,
    standard: VhdlStandard,
    files: impl Iterator<Item = &'static BuiltinFile>,
) {
    library.extend(files.filter(|file| {
        standard.is_allowed_by_file_name(file.file_name())
            && (standard.supports_context() || !file.rel_path.ends_with("_context.vhd"))
    }));
}

/// Returns the VHDL files directly in `dir`.
fn files_in(dir: &str) -> impl Iterator<Item = &'static BuiltinFile> + '_ {
    BUILTIN_FILES.iter().filter(move |file| {
        file.dir() == dir
            && Utf8Path::new(file.rel_path)
                .extension()
                .is_some_and(|extension| extension == "vhd")
    })
}

/// Returns the SystemVerilog sources directly in `dir`, without include files.
fn sv_files_in(dir: &str) -> impl Iterator<Item = &'static BuiltinFile> + '_ {
    BUILTIN_FILES.iter().filter(move |file| {
        file.dir() == dir
            && Utf8Path::new(file.rel_path)
                .extension()
                .is_some_and(|extension| extension == "sv")
    })
}

fn file(rel_path: &str) -> Option<&'static BuiltinFile> {
    BUILTIN_FILES.iter().find(|file| file.rel_path == rel_path)
}

/// Returns whether `dir` has every built-in file.
///
/// [`extract`] never leaves an incomplete directory, but an interrupted deletion can.
pub fn is_complete(dir: &Utf8Path) -> bool {
    BUILTIN_FILES
        .iter()
        .all(|file| dir.join(file.rel_path).is_file())
}

/// Returns whether every built-in file in `dir` still has its original contents.
///
/// This reads all files.
pub fn is_unchanged(dir: &Utf8Path) -> bool {
    BUILTIN_FILES.iter().all(|file| {
        fs::read(dir.join(file.rel_path)).is_ok_and(|contents| contents == file.contents)
    })
}

/// The age from which [`extract`] deletes the temporary directories of other processes.
///
/// A younger directory may still be in use, whereas an older one was left behind by a crash.
const STALE_TEMP: Duration = Duration::from_secs(3600);

/// Writes the built-in files to `builtins_root/<hash>/`, and returns that directory.
///
/// If the directory already exists and is [complete](is_complete), it is used as it is.
/// All other entries of `builtins_root` are deleted, because they belong to other versions.
///
/// The files are first written to a temporary directory, which is then renamed.
/// A crash therefore never leaves an incomplete directory behind.
/// Several processes can extract into the same `builtins_root` at the same time.
/// For this reason, the temporary directories of other processes are deleted only when they are an
/// hour old.
///
/// # Errors
///
/// Fails if the files can't be written, or if an incomplete directory can't be deleted.
/// Failures to delete old entries are only logged.
pub fn extract(builtins_root: &Utf8Path) -> io::Result<Utf8PathBuf> {
    let target = builtins_root.join(BUILTINS_HASH);
    if target.is_dir() && !is_complete(&target) {
        tracing::warn!(path = %target, "the builtins are incomplete; extracting them again");
        fs::remove_dir_all(&target)?;
    }
    if !target.is_dir() {
        let temp = builtins_root.join(format!(".tmp-{BUILTINS_HASH}-{}", process::id()));
        if temp.exists() {
            fs::remove_dir_all(&temp)?;
        }
        for file in BUILTIN_FILES {
            let path = temp.join(file.rel_path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&path, file.contents)?;
        }
        if let Err(error) = fs::rename(&temp, &target) {
            // Another process may have extracted the same files in the meantime.
            let _ignored = fs::remove_dir_all(&temp);
            if !target.is_dir() {
                return Err(error);
            }
        }
    }

    for entry in fs::read_dir(builtins_root)? {
        let entry = entry?;
        if entry.file_name() == BUILTINS_HASH || is_fresh_temp(&entry) {
            continue;
        }
        let path = entry.path();
        let result = if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        if let Err(error) = result {
            tracing::warn!(path = %path.display(), %error, "failed to delete old builtins");
        }
    }
    Ok(target)
}

/// Returns whether `entry` is a temporary directory of [`extract`] that isn't [stale](STALE_TEMP).
fn is_fresh_temp(entry: &fs::DirEntry) -> bool {
    entry.file_name().to_string_lossy().starts_with(".tmp-")
        && entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| {
                !modified
                    .elapsed()
                    .is_ok_and(|elapsed| elapsed >= STALE_TEMP)
            })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempRoot;

    fn rel_paths(library: &BuiltinLibrary) -> Vec<&'static str> {
        library.files.iter().map(|file| file.rel_path).collect()
    }

    fn select_default(standard: VhdlStandard) -> Selection {
        select(standard, &BTreeSet::new(), true, false)
    }

    #[test]
    fn table_is_sorted_and_has_osvvm() {
        let files = all_files();
        assert!(
            files
                .windows(2)
                .all(|pair| pair[0].rel_path < pair[1].rel_path)
        );
        assert!(
            files
                .iter()
                .any(|file| file.rel_path == "vhdl/osvvm/OsvvmContext.vhd")
        );
        assert!(
            files
                .iter()
                .any(|file| file.rel_path == "verilog/vunit_pkg.sv")
        );
        assert!(!files.iter().any(|file| file.rel_path.contains("/test/")));
        assert_eq!(hash().len(), 16);
    }

    #[test]
    fn default_selection_for_2008() {
        let selection = select_default(VhdlStandard::Vhdl2008);
        assert!(selection.diagnostics.is_empty());
        let [vunit_lib, osvvm] = selection.libraries.as_slice() else {
            panic!("expected vunit_lib and osvvm");
        };
        assert_eq!(vunit_lib.name, VUNIT_LIB);
        let vunit_files = rel_paths(vunit_lib);
        for expected in [
            "vhdl/vunit_context.vhd",
            "vhdl/run/src/run.vhd",
            "vhdl/check/src/check.vhd",
            "vhdl/com/src/com.vhd",
            "vhdl/logging/src/location_pkg-body-2008m.vhd",
            "vhdl/data_types/src/api/external_string_pkg.vhd",
        ] {
            assert!(vunit_files.contains(&expected), "missing {expected}");
        }
        assert!(
            !vunit_files
                .iter()
                .any(|path| path.contains("location_pkg-body-2019p"))
        );
        assert!(
            !vunit_files
                .iter()
                .any(|path| path.starts_with("vhdl/random/"))
        );
        assert!(
            !vunit_files
                .iter()
                .any(|path| path.starts_with("vhdl/verification_components/"))
        );
        // Each file is selected once.
        let unique: BTreeSet<_> = vunit_files.iter().collect();
        assert_eq!(unique.len(), vunit_files.len());

        let osvvm_files = rel_paths(osvvm);
        assert!(osvvm_files.contains(&"vhdl/osvvm/ScoreboardGenericPkg.vhd"));
        assert!(osvvm_files.contains(&"vhdl/osvvm/VendorCovApiPkg.vhd"));
        for excluded in [
            "vhdl/osvvm/AlertLogPkg_body_BVUL.vhd",
            "vhdl/osvvm/VendorCovApiPkg_Aldec.vhd",
            "vhdl/osvvm/ScoreboardPkg_int_c.vhd",
            "vhdl/osvvm/MemoryPkg_orig_c.vhd",
        ] {
            assert!(!osvvm_files.contains(&excluded), "{excluded} is selected");
        }
        assert!(!osvvm_files.iter().any(|path| path.contains("2019")));
    }

    #[test]
    fn features_add_files() {
        let features = BTreeSet::from(Feature::ALL);
        let selection = select(VhdlStandard::Vhdl2019, &features, false, false);
        assert!(selection.diagnostics.is_empty());
        assert_eq!(selection.libraries.len(), 1);
        let vunit_files = rel_paths(&selection.libraries[0]);
        assert!(
            vunit_files
                .iter()
                .any(|path| path.starts_with("vhdl/random/src/"))
        );
        assert!(
            vunit_files
                .iter()
                .any(|path| path.starts_with("vhdl/verification_components/src/"))
        );
    }

    #[test]
    fn vhdl_93_has_no_contexts_or_com() {
        let selection = select_default(VhdlStandard::Vhdl1993);
        assert!(selection.diagnostics.is_empty());
        let vunit_files = rel_paths(&selection.libraries[0]);
        assert!(
            !vunit_files
                .iter()
                .any(|path| path.ends_with("_context.vhd"))
        );
        assert!(!vunit_files.iter().any(|path| path.starts_with("vhdl/com/")));
        assert!(vunit_files.contains(&"vhdl/logging/src/location_pkg-body-2008m.vhd"));
    }

    /// Checks that each standard selects the right body of the location package, as the first
    /// logging file.
    #[test]
    fn location_body_by_standard() {
        for (standard, expected) in [
            (VhdlStandard::Vhdl1993, "location_pkg-body-2008m.vhd"),
            (VhdlStandard::Vhdl2002, "location_pkg-body-2008m.vhd"),
            (VhdlStandard::Vhdl2008, "location_pkg-body-2008m.vhd"),
            (VhdlStandard::Vhdl2019, "location_pkg-body-2019p.vhd"),
        ] {
            let selection = select_default(standard);
            let files = rel_paths(&selection.libraries[0]);
            let logging: Vec<_> = files
                .iter()
                .filter_map(|path| path.strip_prefix("vhdl/logging/src/"))
                .collect();
            assert_eq!(logging[0], expected, "{standard}");
            assert!(
                !logging[1..]
                    .iter()
                    .any(|name| name.starts_with("location_pkg-body")),
                "{standard}"
            );
        }
    }

    #[test]
    fn features_need_vhdl_2008() {
        let features = BTreeSet::from(Feature::ALL);
        let selection = select(VhdlStandard::Vhdl2002, &features, true, false);
        assert_eq!(selection.diagnostics.len(), 2);
        let vunit_files = rel_paths(&selection.libraries[0]);
        assert!(
            !vunit_files
                .iter()
                .any(|path| path.starts_with("vhdl/random/"))
        );
    }

    #[test]
    fn sv_package_only_with_sv_sources() {
        let sv_files = |has_sv| {
            let selection = select(VhdlStandard::Vhdl2008, &BTreeSet::new(), true, has_sv);
            selection
                .libraries
                .iter()
                .flat_map(|library| {
                    library
                        .files
                        .iter()
                        .filter(|file| file.dir().starts_with("verilog"))
                        .map(|file| (library.name, file.rel_path))
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(sv_files(false), []);
        assert_eq!(sv_files(true), [(VUNIT_LIB, "verilog/vunit_pkg.sv")]);
        // It comes after the VHDL files.
        let selection = select(VhdlStandard::Vhdl2008, &BTreeSet::new(), true, true);
        assert_eq!(
            selection.libraries[0]
                .files
                .last()
                .map(|file| file.rel_path),
            Some("verilog/vunit_pkg.sv")
        );
    }

    #[test]
    fn extract_writes_files_once_and_removes_old_ones() {
        let temp = TempRoot::new();
        let root = temp.root.join("builtins");
        fs::create_dir_all(root.join("old")).unwrap();

        let target = extract(&root).unwrap();
        assert_eq!(target, root.join(hash()));
        assert!(is_unchanged(&target));
        assert!(!root.join("old").exists());
        let check = target.join("vhdl/check/src/check.vhd");
        assert!(check.is_file());

        // An existing directory is reused as it is.
        fs::write(&check, "changed").unwrap();
        assert_eq!(extract(&root).unwrap(), target);
        assert_eq!(fs::read_to_string(&check).unwrap(), "changed");
        assert!(!is_unchanged(&target));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

        // An incomplete directory, which an interrupted deletion leaves behind, is extracted again.
        fs::remove_dir_all(target.join("vhdl/check")).unwrap();
        assert!(!is_complete(&target));
        assert_eq!(extract(&root).unwrap(), target);
        assert!(is_complete(&target));
        assert_ne!(fs::read_to_string(&check).unwrap(), "changed");
    }

    #[test]
    fn extract_leaves_the_temporary_directory_of_another_process() {
        let temp = TempRoot::new();
        let root = temp.root.join("builtins");
        let other = root.join(format!(".tmp-{}-0", hash()));
        fs::create_dir_all(&other).unwrap();
        let stale = root.join(".tmp-stale-0");
        fs::create_dir_all(&stale).unwrap();
        fs::File::open(&stale)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - 2 * STALE_TEMP)
            .unwrap();

        extract(&root).unwrap();
        assert!(other.is_dir());
        assert!(!stale.exists());
    }
}
