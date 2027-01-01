// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The directory `risim-out/` of a workspace: its layout, its JSON state files, and its lock.
//!
//! Every state file is a JSON object with a `"version"`.
//! A file with another version is treated as missing, and so is one that can't be parsed.
//!
//! This module replaces VUnit's `database.py` and `hashing.py`.
//!
//! ```text
//! <workspace>/risim-out/
//! ├── .lock                     locked while the workspace is open, holds the owner's PID
//! ├── owner.json                the owner's record, while the workspace is open
//! ├── state.json                compile state and simulator identity
//! ├── parse_cache.json          per-file parse results
//! ├── builtins/<hash>/…         built-in files of VUnit and OSVVM
//! ├── libraries/<lib>/          library archives (`<lib>.hlib`)
//! ├── compile_output/<lib>/<file-stem>_<hash>.txt
//! ├── test_output/<safe-name>_<hash>/{output.txt, vunit_results, run_summary.json,
//! │                                   wave.vcd|wave.fst}
//! └── results.json              last result per testcase, with the digest of a failed test's
//!                               output and the wave file of a run that wrote one
//! ```
//!
//! `<lib>` is the [file stem](crate::library_name::LibraryName::file_stem) of the library name, for
//! example `my_lib` for `My_Lib`, or `%E4lib` for `ÄLib`.
//! `risim analyze` gives the archive this name.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::Write;
use std::process;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use same_file::Handle;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::diagnostics::Diagnostic;
use crate::digest::TestDigest;
use crate::library_name;
use crate::simulator::SimulatorIdentity;
pub use crate::sources::OUTPUT_DIR;
use crate::spec::IntegerWidth;
use crate::sync::lock_unpoisoned;

/// The paths in `risim-out/`, and whether the state files may be written there.
///
/// If one clone is [detached](Self::detach), all others are too.
/// Two layouts are equal if their paths are equal.
#[derive(Debug, Clone)]
pub struct OutputLayout {
    root: Utf8PathBuf,
    detached: Arc<AtomicBool>,
}

impl PartialEq for OutputLayout {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root
    }
}

impl Eq for OutputLayout {}

impl OutputLayout {
    /// Creates the layout of `<workspace_root>/risim-out`.
    pub fn new(workspace_root: &Utf8Path) -> Self {
        Self {
            root: workspace_root.join(OUTPUT_DIR),
            detached: Arc::default(),
        }
    }

    /// Stops the saving of all state files, because the workspace has lost its `risim-out/`.
    ///
    /// Operations may still end after the directory was deleted or replaced.
    /// Without this, they would write their state into a directory that is just being deleted or
    /// that another process owns, or they would create the directory again.
    ///
    /// Afterwards, [`CompileState::save`], [`ResultStore`], and the parse cache write nothing; see
    /// [`is_writable`](Self::is_writable).
    pub fn detach(&self) {
        self.detached.store(true, Ordering::Release);
    }

    /// Allows the saving of state files again, after `risim-out/` was locked again.
    pub fn attach(&self) {
        self.detached.store(false, Ordering::Release);
    }

    /// Whether the layout is [detached](Self::detach).
    pub fn is_detached(&self) -> bool {
        self.detached.load(Ordering::Acquire)
    }

    /// Returns whether the state files may be written.
    ///
    /// This is the case if the layout isn't detached and `risim-out/` exists.
    /// Only [`OutputLock::acquire`] creates the directory.
    /// If it is missing, someone deleted it while the workspace was open, maybe together with the
    /// whole workspace.
    /// A write that creates it again would hide this from the workspace.
    pub fn is_writable(&self) -> bool {
        !self.is_detached() && self.root.is_dir()
    }

    /// `risim-out/` itself.
    pub fn root(&self) -> &Utf8Path {
        &self.root
    }

    /// The lock file.
    pub fn lock_file(&self) -> Utf8PathBuf {
        self.root.join(".lock")
    }

    /// The file with the owner record of the lock; see [`OutputLock`].
    pub fn owner_file(&self) -> Utf8PathBuf {
        self.root.join("owner.json")
    }

    /// The file with the [`CompileState`].
    pub fn state_file(&self) -> Utf8PathBuf {
        self.root.join("state.json")
    }

    /// The file with the parse results of the VHDL files.
    pub fn parse_cache_file(&self) -> Utf8PathBuf {
        self.root.join("parse_cache.json")
    }

    /// The directory that contains the extracted built-in files.
    pub fn builtins_root(&self) -> Utf8PathBuf {
        self.root.join("builtins")
    }

    /// The directory that contains the directories of all libraries.
    pub fn libraries_dir(&self) -> Utf8PathBuf {
        self.root.join("libraries")
    }

    /// The directory of `library`, which contains its archive.
    ///
    /// Its name is the [file stem](crate::library_name::LibraryName::file_stem) of the library
    /// name, so different spellings of the same name have the same directory.
    pub fn library_dir(&self, library: &str) -> Utf8PathBuf {
        self.libraries_dir().join(library_stem(library))
    }

    /// The archive of `library`, which `risim analyze` writes into the [library's
    /// directory](Self::library_dir).
    pub fn library_archive(&self, library: &str) -> Utf8PathBuf {
        let stem = library_stem(library);
        self.libraries_dir()
            .join(&stem)
            .join(format!("{stem}.hlib"))
    }

    /// The file for the output of the compilation of `source` into `library`.
    pub fn compile_output_file(&self, library: &str, source: &Utf8Path) -> Utf8PathBuf {
        let stem = source.file_stem().unwrap_or("file");
        self.root
            .join("compile_output")
            .join(library_stem(library))
            .join(format!("{stem}_{}.txt", short_hash(source.as_str())))
    }

    /// The file with the last test results.
    pub fn results_file(&self) -> Utf8PathBuf {
        self.root.join("results.json")
    }

    /// The directory that contains the output directories of all tests.
    pub fn test_output_root(&self) -> Utf8PathBuf {
        self.root.join("test_output")
    }

    /// The output directory of `testcase`, whose name is `<safe-name>_<hash>`.
    ///
    /// The safe name is the name of the testcase, with `_` instead of every character that isn't in
    /// `[A-Za-z0-9._]`.
    /// On Windows, it is shortened in the same way as in VUnit.
    /// This leaves 100 characters for the paths of the files in the directory before the limit of
    /// 260 characters is reached.
    pub fn test_output_dir(&self, testcase: &str) -> Utf8PathBuf {
        let root = self.test_output_root();
        let max_safe_len = if cfg!(windows) {
            const MAX_PATH: usize = 260;
            const MARGIN: usize = 100;
            const HASH_LEN: usize = 16;
            // VUnit measures the root without the separator before the directory name.
            Some(MAX_PATH.saturating_sub(MARGIN + root.as_str().len() + HASH_LEN))
        } else {
            None
        };
        root.join(test_output_name(testcase, max_safe_len))
    }
}

/// Returns the name of a test output directory: the safe name of `testcase`, `_`, and the short
/// hash.
///
/// The safe name and the `_` together are cut to `max_safe_len` characters.
fn test_output_name(testcase: &str, max_safe_len: Option<usize>) -> String {
    let mut name: String = testcase
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    name.push('_');
    if let Some(max) = max_safe_len {
        // The safe name is ASCII, so any length is a character boundary.
        name.truncate(max);
    }
    name.push_str(&short_hash(testcase));
    name
}

/// The paths of the output directory of a test and of the files in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestOutputPaths {
    /// The directory, which the testbench gets as `output path`.
    pub dir: Utf8PathBuf,
    /// The simulator output (stdout and stderr).
    pub output_file: Utf8PathBuf,
    /// The file into which VUnit's test runner in the testbench writes its progress.
    pub results_file: Utf8PathBuf,
    /// The run summary, which the simulator writes at its end (the run option `summary-path`).
    pub summary_file: Utf8PathBuf,
}

impl TestOutputPaths {
    /// Returns the paths for `testcase`.
    pub fn new(layout: &OutputLayout, testcase: &str) -> Self {
        let dir = layout.test_output_dir(testcase);
        let output_file = dir.join("output.txt");
        let results_file = dir.join("vunit_results");
        let summary_file = dir.join("run_summary.json");
        Self {
            dir,
            output_file,
            results_file,
            summary_file,
        }
    }

    /// Creates the directory with an empty results file, after deleting an existing directory.
    ///
    /// VUnit does the same in `_prepare_test_suite_output_path` and `TestRun.run`.
    ///
    /// # Errors
    ///
    /// Fails if the directory can't be deleted or created.
    pub fn prepare(&self) -> io::Result<()> {
        remove_path(&self.dir)?;
        fs::create_dir_all(&self.dir)?;
        File::create(&self.results_file)?;
        Ok(())
    }
}

/// Returns the first 16 hex digits of the blake3 hash of `text`.
pub fn short_hash(text: &str) -> String {
    let hash = blake3::hash(text.as_bytes()).to_hex();
    hash.as_str().get(..16).unwrap_or_default().to_owned()
}

// -------------------------------------------------------------------------------------------------
// JSON files
// -------------------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct VersionOnly {
    version: u32,
}

/// Reads a JSON file that [`write_json`] has written with the same `version`.
///
/// Returns `None` if the file is missing, if it can't be read or parsed, or if it has another
/// version.
/// Except for a missing file, the reason is logged.
pub fn read_json<T: DeserializeOwned>(path: &Utf8Path, version: u32) -> Option<T> {
    let contents = match fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(%path, %error, "failed to read state file");
            return None;
        },
    };
    match serde_json::from_slice::<VersionOnly>(&contents) {
        Ok(found) if found.version == version => {},
        Ok(found) => {
            tracing::info!(%path, found = found.version, expected = version, "ignoring state file with another version");
            return None;
        },
        Err(error) => {
            tracing::warn!(%path, %error, "ignoring unparsable state file");
            return None;
        },
    }
    match serde_json::from_slice(&contents) {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::warn!(%path, %error, "ignoring unparsable state file");
            None
        },
    }
}

#[derive(Serialize)]
struct Versioned<'value, T> {
    version: u32,
    #[serde(flatten)]
    value: &'value T,
}

/// Writes `value` as JSON with a top-level `"version"`; see [`write_atomic`].
///
/// `T` must serialize to a JSON object.
///
/// # Errors
///
/// Fails if the file can't be written.
pub fn write_json<T: Serialize>(path: &Utf8Path, version: u32, value: &T) -> io::Result<()> {
    let json = serde_json::to_vec(&Versioned { version, value }).map_err(io::Error::other)?;
    write_atomic(path, &json)
}

/// Distinguishes the temporary files of concurrent writes in this process.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Writes `contents` to `path` atomically.
///
/// The data is first written to a temporary file in the same directory and synced to disk.
/// The temporary file is then renamed to `path`.
///
/// The function doesn't create a missing parent directory.
/// This way, a write never creates a deleted `risim-out/` again; see [`OutputLayout::is_writable`].
///
/// # Errors
///
/// Fails if the file can't be written, or if the parent directory is missing.
pub fn write_atomic(path: &Utf8Path, contents: &[u8]) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Utf8Path::new("."));
    let file_name = path.file_name().unwrap_or("file");
    let temp = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = write_synced_and_rename(&temp, path, contents);
    if result.is_err() {
        let _ignored = fs::remove_file(&temp);
    }
    result
}

/// Writes `contents` to `temp`, syncs it to disk, and renames it to `path`.
fn write_synced_and_rename(temp: &Utf8Path, path: &Utf8Path, contents: &[u8]) -> io::Result<()> {
    let mut file = File::create(temp)?;
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temp, path)
}

/// Removes a file or a directory tree, if it exists.
///
/// # Errors
///
/// Fails if the path exists but can't be removed.
pub fn remove_path(path: &Utf8Path) -> io::Result<()> {
    let result = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// A modification time in a state file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileTime {
    /// Seconds since the Unix epoch.
    pub secs: u64,
    /// Nanoseconds within the second.
    pub nanos: u32,
}

impl FileTime {
    /// Converts `time`, or returns `None` if it is before the Unix epoch.
    pub fn from_system_time(time: SystemTime) -> Option<Self> {
        let since_epoch = time.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        Some(Self {
            secs: since_epoch.as_secs(),
            nanos: since_epoch.subsec_nanos(),
        })
    }

    /// Converts back to a [`SystemTime`].
    pub fn to_system_time(self) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::new(self.secs, self.nanos)
    }
}

// -------------------------------------------------------------------------------------------------
// Lock
// -------------------------------------------------------------------------------------------------

/// The reason why `risim-out/` can't be locked.
#[derive(Debug, Error)]
pub enum LockError {
    /// Another process holds the lock.
    #[error("{path} is locked by another process")]
    Locked {
        /// The lock file.
        path: Utf8PathBuf,
        /// The owner record of the process that holds the lock, if it wrote one.
        owner: Option<String>,
    },
    /// The lock file can't be created or locked.
    #[error("failed to lock {path}")]
    Io {
        /// The lock file.
        path: Utf8PathBuf,
        /// The cause.
        source: io::Error,
    },
}

/// The exclusive lock on `risim-out/`.
///
/// While the lock is held, the lock file contains the PID of the owner.
/// [`release`](Self::release) empties the file.
/// If the lock is dropped without a release, the PID stays, which tells the next owner that the
/// previous one crashed.
///
/// Owners never delete the lock file.
/// Otherwise, one process could lock the deleted file while another process locks a new one.
/// Someone else may still delete the file, or `risim-out/` with it.
/// [`is_current`](Self::is_current) detects this, and [`abandon`](Self::abandon) then gives up the
/// lock without changing any files.
///
/// # Owner record
///
/// After locking, the owner writes its *owner record* to `owner.json`.
/// This is a text from [`RuntimeOptions::lock_owner`], which this module doesn't interpret.
/// A process that finds the workspace locked gets it in [`LockError::Locked`].
///
/// The record can't be in the lock file, because on Windows, the lock prevents others from reading
/// that file.
/// A release removes the record.
/// After a crash, it stays until the next owner overwrites it.
///
/// [`RuntimeOptions::lock_owner`]: crate::RuntimeOptions::lock_owner
#[derive(Debug)]
pub struct OutputLock {
    path: Utf8PathBuf,
    owner_path: Utf8PathBuf,
    file: File,
}

/// The state in which the previous owner left `risim-out/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviousOwner {
    /// The previous owner released the lock, or there was none.
    Released,
    /// The previous owner didn't release the lock, but it wasn't compiling.
    ///
    /// The compile state matches the libraries, so both are kept.
    Crashed,
    /// The previous owner crashed while it was compiling; see [`CompileState::compiling`].
    ///
    /// The compile state and the libraries have been deleted.
    CrashedWhileCompiling,
    /// There was a compile state, but no lock file.
    ///
    /// The state was written after someone deleted the lock file, so its writer didn't hold the
    /// lock.
    /// The compile state and the libraries have been deleted.
    Unlocked,
}

impl OutputLock {
    /// Locks `risim-out/`, and creates the directory if it is missing.
    ///
    /// `owner` is the owner record.
    ///
    /// The compile state and the libraries are deleted in two cases, so that everything is compiled
    /// again:
    ///
    /// - The previous owner crashed while it was compiling. After any other crash, the compile
    ///   state still matches the libraries, because it is saved at the end of each compile.
    /// - There is a compile state without a lock file. Owners never delete the lock file, so the
    ///   state comes from an owner that had lost its lock when someone deleted the file.
    ///
    /// The test results and the parse cache are always kept.
    /// The entries of the parse cache are checked against the files when they are used.
    ///
    /// # Errors
    ///
    /// Fails if another process holds the lock, or if a file operation fails.
    pub fn acquire(layout: &OutputLayout, owner: &str) -> Result<(Self, PreviousOwner), LockError> {
        let path = layout.lock_file();
        let io_error = |source| LockError::Io {
            path: path.clone(),
            source,
        };
        fs::create_dir_all(layout.root()).map_err(io_error)?;
        let unlocked = match fs::symlink_metadata(&path) {
            Ok(_) => false,
            Err(error) if error.kind() == io::ErrorKind::NotFound => layout.state_file().exists(),
            Err(error) => return Err(io_error(error)),
        };
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(io_error)?;
        match file.try_lock() {
            Ok(()) => {},
            Err(TryLockError::WouldBlock) => {
                let holder = read_owner(&layout.owner_file());
                return Err(LockError::Locked {
                    path,
                    owner: holder,
                });
            },
            Err(TryLockError::Error(error)) => return Err(io_error(error)),
        }

        let mut previous_owner = Vec::new();
        #[expect(
            clippy::verbose_file_reads,
            reason = "on Windows, the lock blocks reading through another handle"
        )]
        let _length = file.read_to_end(&mut previous_owner).map_err(io_error)?;
        let pid = String::from_utf8_lossy(&previous_owner);
        let pid = pid.trim();
        let previous = if unlocked {
            tracing::warn!(
                %path,
                "a compile state without a lock file; discarding the compile state"
            );
            for stale in [layout.state_file(), layout.libraries_dir()] {
                remove_path(&stale).map_err(io_error)?;
            }
            PreviousOwner::Unlocked
        } else if previous_owner.is_empty() {
            PreviousOwner::Released
        } else if CompileState::load(layout).compiling {
            tracing::warn!(
                %path,
                pid,
                "the previous owner crashed while compiling; discarding the compile state"
            );
            for stale in [layout.state_file(), layout.libraries_dir()] {
                remove_path(&stale).map_err(io_error)?;
            }
            PreviousOwner::CrashedWhileCompiling
        } else {
            tracing::info!(%path, pid, "the previous owner didn't release the lock");
            PreviousOwner::Crashed
        };

        // The record is written before the PID.
        // If this fails, the lock file is still as it was before.
        let owner_path = layout.owner_file();
        write_atomic(&owner_path, owner.as_bytes()).map_err(|source| LockError::Io {
            path: owner_path.clone(),
            source,
        })?;
        // The PID marks the lock as taken.
        // It is synced to disk, because the next owner detects a crash by it.
        file.set_len(0)
            .and_then(|()| file.rewind())
            .and_then(|()| writeln!(file, "{}", process::id()))
            .and_then(|()| file.sync_data())
            .map_err(io_error)?;
        Ok((
            Self {
                path,
                owner_path,
                file,
            },
            previous,
        ))
    }

    /// Releases the lock: removes the owner record, empties the lock file, and unlocks it.
    pub fn release(self) {
        let Self {
            path,
            owner_path,
            file,
        } = self;
        // The record is removed before unlocking, because afterwards it may already be that of the
        // next owner.
        if let Err(error) = remove_path(&owner_path) {
            tracing::warn!(path = %owner_path, %error, "failed to remove the owner record");
        }
        if let Err(error) = file.set_len(0).and_then(|()| file.sync_data()) {
            tracing::warn!(%path, %error, "failed to clear the lock file");
        }
        if let Err(error) = file.unlock() {
            tracing::warn!(%path, %error, "failed to unlock");
        }
    }

    /// Returns whether the lock file at its path is still the file that is locked.
    ///
    /// This isn't the case if someone has deleted, renamed, or replaced the lock file or
    /// `risim-out/`.
    /// The lock then keeps nobody out, and the files that it protected may be gone.
    ///
    /// If the check itself fails, for example because too many files are open, the lock counts as
    /// current, and the next check tries again.
    pub fn is_current(&self) -> bool {
        // A duplicated handle shares the lock, and closing it doesn't release the lock.
        let locked = match self.file.try_clone().and_then(Handle::from_file) {
            Ok(locked) => locked,
            Err(error) => {
                tracing::debug!(path = %self.path, %error, "failed to check the lock");
                return true;
            },
        };
        match Handle::from_path(&self.path) {
            Ok(at_path) => at_path == locked,
            // On Windows, a deleted file can't be opened as long as someone has an open handle to
            // it.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::NotADirectory
                        | io::ErrorKind::PermissionDenied
                ) =>
            {
                false
            },
            Err(error) => {
                tracing::debug!(path = %self.path, %error, "failed to check the lock");
                true
            },
        }
    }

    /// Unlocks a lock that isn't [current](Self::is_current) anymore, without changing any files.
    ///
    /// The files at the paths of the lock file and the owner record may belong to another owner.
    pub fn abandon(self) {
        if let Err(error) = self.file.unlock() {
            tracing::debug!(path = %self.path, %error, "failed to unlock the abandoned lock");
        }
    }
}

/// Reads the owner record at `path` while another process holds the lock.
///
/// Returns `None` if the record is missing, empty, or unreadable.
/// For example, the owner may not have written it yet.
fn read_owner(path: &Utf8Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .filter(|owner| !owner.trim().is_empty())
}

// -------------------------------------------------------------------------------------------------
// Compile state
// -------------------------------------------------------------------------------------------------

/// The hash that decides whether a file must be compiled again; see [`crate::compile`].
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CompileKey(#[serde(with = "hex32")] pub [u8; 32]);

impl fmt::Debug for CompileKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CompileKey({})",
            blake3::Hash::from_bytes(self.0).to_hex()
        )
    }
}

/// Serialization of a 32-byte hash as a hex string, for `#[serde(with = "hex32")]`.
pub(crate) mod hex32 {
    use serde::Deserialize as _;
    use serde::Deserializer;
    use serde::Serializer;

    pub(crate) fn serialize<S: Serializer>(
        bytes: &[u8; 32],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&blake3::Hash::from_bytes(*bytes).to_hex())
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<[u8; 32], D::Error> {
        let hex = String::deserialize(deserializer)?;
        let hash = blake3::Hash::from_hex(&hex).map_err(serde::de::Error::custom)?;
        Ok(*hash.as_bytes())
    }
}

/// Returns the [file stem](crate::library_name::LibraryName::file_stem) of the library name
/// `library`.
///
/// The libraries of a project have valid names.
/// Any other text is only converted to ASCII lowercase.
fn library_stem(library: &str) -> String {
    library_name::parse(library)
        .map_or_else(|_| library.to_ascii_lowercase(), |name| name.file_stem())
}

/// The key that identifies a source file in a library: `<library>:<path>`.
///
/// The library is given by the [key](crate::library_name::LibraryName::key) of its name, so
/// different spellings of the same name result in the same file key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FileKey(String);

impl FileKey {
    /// Creates the key of `path` in `library`.
    pub fn new(library: &str, path: &Utf8Path) -> Self {
        let library = library_name::parse(library).map_or_else(
            |_| library.to_ascii_lowercase(),
            |name| name.key().to_owned(),
        );
        Self(format!("{library}:{path}"))
    }

    /// The key as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FileKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The state of a file that was compiled successfully.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileState {
    /// The compile key with which the file was compiled.
    pub compile_key: CompileKey,
    /// The warnings and notes of that compile.
    pub diagnostics: Vec<Diagnostic>,
}

/// The compile state of a workspace, which is stored in `state.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompileState {
    /// The simulator with which the libraries were compiled, or `None` if nothing was compiled yet.
    pub simulator: Option<SimulatorIdentity>,
    /// The width of the type `INTEGER` with which the libraries were compiled.
    #[serde(default)]
    pub integer_width: IntegerWidth,
    /// The files that were compiled successfully.
    pub files: BTreeMap<FileKey, FileState>,
    /// Whether compile processes may be changing the libraries.
    ///
    /// This is only set in the saved state while a compile runs.
    /// If the owner crashes during that time, the next owner knows that the libraries may not match
    /// `files`.
    #[serde(default)]
    pub compiling: bool,
}

/// The version of `state.json`.
///
/// A new version discards all compiled libraries.
/// It isn't necessary for a new optional field, because serde uses the default value if the field
/// is missing in an old file.
const STATE_VERSION: u32 = 1;

impl CompileState {
    /// Reads `state.json`, or returns an empty state if the file is missing or invalid.
    pub fn load(layout: &OutputLayout) -> Self {
        read_json(&layout.state_file(), STATE_VERSION).unwrap_or_default()
    }

    /// Writes `state.json`, if `layout` [is writable](OutputLayout::is_writable).
    ///
    /// # Errors
    ///
    /// Fails if the file can't be written.
    pub fn save(&self, layout: &OutputLayout) -> io::Result<()> {
        if !layout.is_writable() {
            return Ok(());
        }
        write_json(&layout.state_file(), STATE_VERSION, self)
    }

    /// Prepares the state for a compile with `simulator` and the width `integer_width` of
    /// `INTEGER`.
    ///
    /// If the libraries were compiled with another simulator or another width, or if the state
    /// doesn't name the simulator, the state and all compiled libraries are discarded.
    /// Libraries with different widths can't be combined, and the simulator takes the width from
    /// them.
    ///
    /// # Errors
    ///
    /// Fails if the library directories can't be deleted.
    pub fn use_simulator(
        &mut self,
        simulator: &SimulatorIdentity,
        integer_width: IntegerWidth,
        layout: &OutputLayout,
    ) -> io::Result<()> {
        let same_simulator = self.simulator.as_ref() == Some(simulator);
        if same_simulator && self.integer_width == integer_width {
            return Ok(());
        }
        if same_simulator {
            tracing::info!(
                bits = integer_width.bits(),
                "width of INTEGER changed; recompiling everything"
            );
        } else if self.simulator.is_some() {
            tracing::info!(path = %simulator.path, "simulator changed; recompiling everything");
        }
        self.files.clear();
        remove_path(&layout.libraries_dir())?;
        self.simulator = Some(simulator.clone());
        self.integer_width = integer_width;
        Ok(())
    }
}

// -------------------------------------------------------------------------------------------------
// Test results
// -------------------------------------------------------------------------------------------------

/// How a test ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestOutcome {
    /// The test passed.
    Passed,
    /// The test failed, or the simulation couldn't be run.
    Failed,
    /// The test was canceled.
    Cancelled,
}

/// The number of tests with each [`TestOutcome`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TestCounts {
    /// The number of passed tests.
    pub passed: usize,
    /// The number of failed tests.
    pub failed: usize,
    /// The number of canceled tests.
    pub cancelled: usize,
}

impl TestCounts {
    /// Counts one more test with `outcome`.
    pub const fn record(&mut self, outcome: TestOutcome) {
        match outcome {
            TestOutcome::Passed => self.passed += 1,
            TestOutcome::Failed => self.failed += 1,
            TestOutcome::Cancelled => self.cancelled += 1,
        }
    }
}

impl FromIterator<TestOutcome> for TestCounts {
    fn from_iter<I: IntoIterator<Item = TestOutcome>>(outcomes: I) -> Self {
        let mut counts = Self::default();
        for outcome in outcomes {
            counts.record(outcome);
        }
        counts
    }
}

/// A point in time, in milliseconds since the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(pub u64);

impl Timestamp {
    /// The current time.
    pub fn now() -> Self {
        Self::from_system_time(SystemTime::now())
    }

    /// Converts `time`; a time before the Unix epoch becomes the epoch.
    pub fn from_system_time(time: SystemTime) -> Self {
        let millis = time
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since_epoch| since_epoch.as_millis());
        Self(u64::try_from(millis).unwrap_or(u64::MAX))
    }
}

/// The last result of a testcase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestResult {
    /// How the test ended.
    pub outcome: TestOutcome,
    /// The time at which the test started.
    pub started_at: Timestamp,
    /// The time at which the test ended.
    pub finished_at: Timestamp,
    /// The file with the output of the simulator (`output.txt`).
    pub output_path: Utf8PathBuf,
    /// The duration of the last completed run, in milliseconds.
    ///
    /// A run is completed if the simulator ran and the test passed or failed.
    /// If this run was canceled or couldn't start, the field has the duration of the previous
    /// completed run, so that it can be used to predict the duration of the next run.
    /// It is `None` if no run has been completed yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The seed of the run, which is also in the first line of its `output.txt`.
    ///
    /// It has 16 hex digits if it was generated, but the simulation option `seed` or a request can
    /// set any text.
    /// It is `None` if the simulator didn't start.
    /// Unlike [`duration_ms`](Self::duration_ms), the field never has the value of an earlier run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<String>,
    /// The digest of the output, if the test failed.
    ///
    /// It is `None` for other outcomes, or if neither the run summary nor `output.txt` could be
    /// read.
    /// It is also `None` if `results.json` has a digest that this version can't read, for example
    /// one from a newer version.
    /// Like [`seed`](Self::seed), it always belongs to this run.
    #[serde(
        default,
        deserialize_with = "readable_digest",
        skip_serializing_if = "Option::is_none"
    )]
    pub digest: Option<TestDigest>,
    /// The wave file that the run wrote into its output directory (the run option `wave`).
    ///
    /// It is `None` if the test was canceled, if the simulation couldn't be run, or if there is no
    /// such file.
    /// Like [`seed`](Self::seed), it always belongs to this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wave_path: Option<Utf8PathBuf>,
    /// The counts of the assertions, from the run summary of a passed or failed run.
    ///
    /// It is `None` if the test was canceled, if the design has no assertions, or if there is no
    /// summary.
    /// Like [`seed`](Self::seed), it always belongs to this run.
    #[serde(default, alias = "psl", skip_serializing_if = "Option::is_none")]
    pub assertions: Option<AssertionResults>,
    /// The counts of the skipped SystemVerilog constructs, from the run summary of a passed or
    /// failed run.
    ///
    /// It is `None` if the test was canceled, if nothing was skipped, or if there is no summary.
    /// Like [`seed`](Self::seed), it always belongs to this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<SkippedResults>,
}

/// Reads the digest of a [`TestResult`], or returns `None` if this version doesn't know its format.
///
/// An error would discard the results of all testcases.
fn readable_digest<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<TestDigest>, D::Error> {
    let digest = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(digest.and_then(|digest| {
        serde_json::from_value(digest)
            .inspect_err(|error| tracing::debug!(%error, "ignoring the digest of a stored result"))
            .ok()
    }))
}

/// The counts of the PSL directives and the concurrent SystemVerilog assertions of a run.
///
/// They come from the run summary; see § 5 of the README of risim-runner.
/// The numbers of failures include the strong properties that fail because they are still
/// unfinished at the end of the simulation.
///
/// Older results contain only the counts of PSL directives, under other names.
/// The `serde` aliases make it possible to read them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionResults {
    /// The number of instances of PSL directives and concurrent assertions, including covers.
    #[serde(alias = "directives")]
    pub assertions: u64,
    /// The number of failed attempts of `assert`.
    pub failures: u64,
    /// The number of failed attempts of `assume`.
    pub assumption_failures: u64,
    /// The number of failures of PSL's `restrict` directives.
    pub restriction_failures: u64,
    /// All covers, including those without hits.
    #[serde(default)]
    pub covers: Vec<CoverResult>,
    /// The paths of the `assert` and `assume` of which no attempt failed or passed nonvacuously.
    #[serde(default)]
    pub unexercised: Vec<String>,
}

/// The number of hits of a cover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverResult {
    /// The path of the cover, such as `:tb:dut:c_burst` for PSL or `top.u.c1` for SystemVerilog.
    pub path: String,
    /// The number of hits, whose meaning depends on the kind of the cover.
    ///
    /// - PSL `cover`: the number of ticks at which a match of the sequence ended
    /// - `cover property`: the number of nonvacuous successes
    /// - `cover sequence`: the number of matches
    pub hits: u64,
}

/// The counts of the SystemVerilog constructs that riSim skipped in a run without simulating them.
///
/// They come from the run summary; see § 5 of the README of risim-runner.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedResults {
    /// The count of each kind of which the design has a construct.
    pub constructs: Vec<SkippedCount>,
    /// The counts as a text for the user, such as `2 checkers, 1 covergroup; they checked nothing`.
    pub text: String,
}

/// The number of skipped constructs of one kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedCount {
    /// The name of the kind, such as `checker`.
    ///
    /// It isn't an enum, because later simulators may have other kinds.
    pub kind: String,
    /// The number of constructs in the source, independent of the number of their instances.
    pub count: u64,
}

/// The last results of all testcases, which are stored in `results.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestResults {
    /// The results by testcase name.
    pub results: BTreeMap<String, TestResult>,
}

const RESULTS_VERSION: u32 = 1;

impl TestResults {
    /// Reads `results.json`, or returns no results if the file is missing or invalid.
    pub fn load(layout: &OutputLayout) -> Self {
        read_json(&layout.results_file(), RESULTS_VERSION).unwrap_or_default()
    }

    /// Writes `results.json`, if `layout` [is writable](OutputLayout::is_writable).
    ///
    /// # Errors
    ///
    /// Fails if the file can't be written.
    pub fn save(&self, layout: &OutputLayout) -> io::Result<()> {
        if !layout.is_writable() {
            return Ok(());
        }
        write_json(&layout.results_file(), RESULTS_VERSION, self)
    }
}

/// The test results of a workspace, which concurrent simulations share.
///
/// Every change is written to `results.json` immediately.
#[derive(Debug)]
pub struct ResultStore {
    layout: OutputLayout,
    results: Mutex<TestResults>,
}

impl ResultStore {
    /// Loads the results of `layout`.
    pub fn load(layout: &OutputLayout) -> Self {
        Self {
            layout: layout.clone(),
            results: Mutex::new(TestResults::load(layout)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, TestResults> {
        // The results are consistent even if another thread panicked while it held the lock,
        // because every change is a single insert or retain.
        lock_unpoisoned(&self.results)
    }

    /// Returns a copy of the current results.
    pub fn snapshot(&self) -> BTreeMap<String, TestResult> {
        self.lock().results.clone()
    }

    /// Returns the seed of the last result of `testcase`, if it has one.
    pub fn seed_of(&self, testcase: &str) -> Option<String> {
        self.lock()
            .results
            .get(testcase)
            .and_then(|result| result.seed.clone())
    }

    /// Records the result of `testcase`, and saves all results.
    ///
    /// If the result has no [`TestResult::duration_ms`], it gets the duration of the previous
    /// result.
    ///
    /// # Errors
    ///
    /// Fails if `results.json` can't be written.
    /// The result is then still recorded in memory.
    pub fn record(&self, testcase: &str, mut result: TestResult) -> io::Result<()> {
        let mut results = self.lock();
        if result.duration_ms.is_none() {
            result.duration_ms = results
                .results
                .get(testcase)
                .and_then(|previous| previous.duration_ms);
        }
        results.results.insert(testcase.to_owned(), result);
        // The results are saved while the lock is held, so that concurrent writes stay in order.
        results.save(&self.layout)
    }

    /// Removes the results of testcases that don't exist anymore.
    ///
    /// The results are saved only if this changed them.
    ///
    /// # Errors
    ///
    /// Fails if `results.json` can't be written.
    pub fn retain_testcases<'name>(
        &self,
        testcases: impl IntoIterator<Item = &'name str>,
    ) -> io::Result<()> {
        let names: BTreeSet<&str> = testcases.into_iter().collect();
        let mut results = self.lock();
        let before = results.results.len();
        results
            .results
            .retain(|name, _| names.contains(name.as_str()));
        if results.results.len() == before {
            return Ok(());
        }
        results.save(&self.layout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest::DigestEnd;
    use crate::test_support::TempRoot;
    use crate::test_support::simulator_identity;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Data {
        items: Vec<u32>,
    }

    #[test]
    fn json_round_trip_checks_version() {
        let temp = TempRoot::new();
        let path = temp.root.join("sub/data.json");
        let data = Data { items: vec![1, 2] };
        // The parent directory must exist.
        assert_eq!(
            write_json(&path, 3, &data).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        fs::create_dir_all(temp.root.join("sub")).unwrap();
        write_json(&path, 3, &data).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, r#"{"version":3,"items":[1,2]}"#);
        assert_eq!(read_json::<Data>(&path, 3), Some(data));
        assert_eq!(read_json::<Data>(&path, 4), None);

        fs::write(&path, "{ not json").unwrap();
        assert_eq!(read_json::<Data>(&path, 3), None);
        fs::write(&path, r#"{"version":3,"items":"x"}"#).unwrap();
        assert_eq!(read_json::<Data>(&path, 3), None);
        assert_eq!(read_json::<Data>(&temp.root.join("missing.json"), 3), None);
    }

    #[test]
    fn atomic_write_leaves_no_temporary_files() {
        let temp = TempRoot::new();
        let path = temp.root.join("a.json");
        write_atomic(&path, b"1").unwrap();
        write_atomic(&path, b"2").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"2");
        assert_eq!(fs::read_dir(&temp.root).unwrap().count(), 1);
    }

    #[test]
    fn layout_paths() {
        let layout = OutputLayout::new(Utf8Path::new("/ws"));
        assert_eq!(
            layout.library_dir("My_Lib"),
            "/ws/risim-out/libraries/my_lib"
        );
        let output = layout.compile_output_file("Lib", Utf8Path::new("/ws/src/a.vhd"));
        assert!(output.starts_with("/ws/risim-out/compile_output/lib/"));
        assert_eq!(output.extension(), Some("txt"));
        let stem = output.file_stem().unwrap();
        assert!(stem.starts_with("a_"));
        assert_eq!(stem.len(), "a_".len() + 16);
        assert_ne!(
            output,
            layout.compile_output_file("Lib", Utf8Path::new("/ws/tb/a.vhd"))
        );
        // The file stem is the one of `risim analyze`.
        assert_eq!(
            layout.library_archive("\u{c4}Lib"),
            "/ws/risim-out/libraries/%E4lib/%E4lib.hlib"
        );
        assert_eq!(
            layout.library_archive(r"\My Lib\"),
            "/ws/risim-out/libraries/%5C%4Dy%20%4Cib%5C/%5C%4Dy%20%4Cib%5C.hlib"
        );
        assert_eq!(
            FileKey::new(r"\My Lib\", Utf8Path::new("/a.vhd")).as_str(),
            r"\My Lib\:/a.vhd"
        );
        assert_eq!(
            FileKey::new("\u{c4}Lib", Utf8Path::new("/a.vhd")).as_str(),
            "\u{e4}lib:/a.vhd"
        );
    }

    #[test]
    fn test_output_names_are_safe_and_unique() {
        let name = test_output_name("lib.tb.Test 1: a/b", None);
        assert_eq!(
            name,
            format!("lib.tb.Test_1__a_b_{}", short_hash("lib.tb.Test 1: a/b"))
        );
        // Different names with the same safe name get different directories.
        assert_ne!(name, test_output_name("lib.tb.Test_1__a_b", None));
        // Non-ASCII characters become one `_` each.
        assert!(test_output_name("lib.tb.ä", None).starts_with("lib.tb.__"));

        let shortened = test_output_name("lib.tb.long test name", Some(4));
        assert_eq!(
            shortened,
            format!("lib.{}", short_hash("lib.tb.long test name"))
        );
        assert_eq!(test_output_name("x", Some(0)), short_hash("x"));

        let layout = OutputLayout::new(Utf8Path::new("/ws"));
        let dir = layout.test_output_dir("lib.tb.t");
        assert_eq!(dir.parent(), Some(layout.test_output_root().as_path()));
        let paths = TestOutputPaths::new(&layout, "lib.tb.t");
        assert_eq!(paths.output_file, dir.join("output.txt"));
        assert_eq!(paths.results_file, dir.join("vunit_results"));
        assert_eq!(paths.summary_file, dir.join("run_summary.json"));
    }

    #[test]
    fn prepare_recreates_the_output_directory() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        let paths = TestOutputPaths::new(&layout, "lib.tb.t");
        fs::create_dir_all(&paths.dir).unwrap();
        fs::write(paths.dir.join("stale.txt"), "old").unwrap();
        fs::write(&paths.results_file, "test_suite_done\n").unwrap();
        paths.prepare().unwrap();
        assert!(!paths.dir.join("stale.txt").exists());
        assert_eq!(fs::read(&paths.results_file).unwrap(), b"");
    }

    fn result(outcome: TestOutcome) -> TestResult {
        TestResult {
            outcome,
            started_at: Timestamp(1_000),
            finished_at: Timestamp(2_500),
            output_path: "/ws/risim-out/test_output/x/output.txt".into(),
            duration_ms: (outcome != TestOutcome::Cancelled).then_some(1_400),
            seed: None,
            digest: None,
            wave_path: None,
            assertions: None,
            skipped: None,
        }
    }

    #[test]
    fn result_store_saves_every_change() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        fs::create_dir_all(layout.root()).unwrap();
        let store = ResultStore::load(&layout);
        assert!(store.snapshot().is_empty());
        store
            .record("lib.tb.a", result(TestOutcome::Passed))
            .unwrap();
        store
            .record("lib.tb.b", result(TestOutcome::Failed))
            .unwrap();
        store
            .record("lib.tb.a", result(TestOutcome::Cancelled))
            .unwrap();

        let text = fs::read_to_string(layout.results_file()).unwrap();
        assert!(
            text.starts_with(
                r#"{"version":1,"results":{"lib.tb.a":{"outcome":"cancelled","started_at":1000,"#
            ),
            "{text}"
        );
        let reloaded = ResultStore::load(&layout);
        assert_eq!(reloaded.snapshot(), store.snapshot());
        assert_eq!(reloaded.snapshot()["lib.tb.b"], result(TestOutcome::Failed));

        reloaded
            .retain_testcases(["lib.tb.b", "lib.tb.new"])
            .unwrap();
        assert_eq!(reloaded.snapshot().keys().collect::<Vec<_>>(), ["lib.tb.b"]);
        assert_eq!(TestResults::load(&layout).results.len(), 1);
    }

    #[test]
    fn result_store_keeps_the_duration_of_the_last_completed_run() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        fs::create_dir_all(layout.root()).unwrap();
        let store = ResultStore::load(&layout);
        store
            .record("lib.tb.a", result(TestOutcome::Cancelled))
            .unwrap();
        assert_eq!(store.snapshot()["lib.tb.a"].duration_ms, None);

        store
            .record("lib.tb.a", result(TestOutcome::Failed))
            .unwrap();
        store
            .record("lib.tb.a", result(TestOutcome::Cancelled))
            .unwrap();
        let recorded = &store.snapshot()["lib.tb.a"];
        assert_eq!(recorded.outcome, TestOutcome::Cancelled);
        assert_eq!(recorded.duration_ms, Some(1_400));
        assert_eq!(
            ResultStore::load(&layout).snapshot()["lib.tb.a"].duration_ms,
            Some(1_400)
        );
    }

    #[test]
    fn results_without_durations_load() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        fs::create_dir_all(layout.root()).unwrap();
        fs::write(
            layout.results_file(),
            r#"{"version":1,"results":{"lib.tb.a":{"outcome":"passed","started_at":1000,"finished_at":2500,"output_path":"/o.txt"}}}"#,
        )
        .unwrap();
        let results = ResultStore::load(&layout).snapshot();
        assert_eq!(results["lib.tb.a"].outcome, TestOutcome::Passed);
        assert_eq!(results["lib.tb.a"].duration_ms, None);
        assert_eq!(results["lib.tb.a"].seed, None);
        assert_eq!(results["lib.tb.a"].digest, None);
        assert_eq!(results["lib.tb.a"].wave_path, None);
        assert_eq!(results["lib.tb.a"].assertions, None);
        assert_eq!(results["lib.tb.a"].skipped, None);
    }

    /// `results.json` contains the assertion counts of a passed result, including covers without
    /// hits.
    ///
    /// A later result without counts doesn't inherit them.
    #[test]
    fn results_keep_their_assertion_counts() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        fs::create_dir_all(layout.root()).unwrap();
        let store = ResultStore::load(&layout);
        let assertions = AssertionResults {
            assertions: 3,
            failures: 0,
            assumption_failures: 0,
            restriction_failures: 0,
            covers: vec![
                CoverResult {
                    path: ":tb:c_burst".to_owned(),
                    hits: 4,
                },
                CoverResult {
                    path: ":tb:c_wrap".to_owned(),
                    hits: 0,
                },
            ],
            unexercised: vec!["tb.dut.a1".to_owned()],
        };
        let covered = TestResult {
            assertions: Some(assertions.clone()),
            ..result(TestOutcome::Passed)
        };
        store.record("lib.tb.a", covered).unwrap();
        let text = fs::read_to_string(layout.results_file()).unwrap();
        assert!(
            text.contains(
                r#""covers":[{"path":":tb:c_burst","hits":4},{"path":":tb:c_wrap","hits":0}]"#
            ),
            "{text}"
        );
        assert_eq!(
            ResultStore::load(&layout).snapshot()["lib.tb.a"].assertions,
            Some(assertions)
        );
        store
            .record("lib.tb.a", result(TestOutcome::Failed))
            .unwrap();
        assert_eq!(store.snapshot()["lib.tb.a"].assertions, None);
        let saved = fs::read_to_string(layout.results_file()).unwrap();
        assert!(!saved.contains("assertions"), "{saved}");
    }

    /// The PSL counts in an old `results.json`, under the key `psl`, are read, and are saved as
    /// `assertions`.
    #[test]
    fn results_with_psl_counts_still_load() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        fs::create_dir_all(layout.root()).unwrap();
        let old = r#"{"version":1,"results":{"lib.tb.a":{
            "outcome":"passed","started_at":1,"finished_at":2,"output_path":"/out.txt",
            "psl":{"directives":3,"failures":1,"assumption_failures":0,"restriction_failures":0,
                   "covers":[{"path":":tb:c_burst","hits":4}]}}}}"#;
        fs::write(layout.results_file(), old).unwrap();
        let store = ResultStore::load(&layout);
        assert_eq!(
            store.snapshot()["lib.tb.a"].assertions,
            Some(AssertionResults {
                assertions: 3,
                failures: 1,
                assumption_failures: 0,
                restriction_failures: 0,
                covers: vec![CoverResult {
                    path: ":tb:c_burst".to_owned(),
                    hits: 4,
                }],
                unexercised: Vec::new(),
            })
        );
        store
            .record("lib.tb.b", result(TestOutcome::Passed))
            .unwrap();
        let saved = fs::read_to_string(layout.results_file()).unwrap();
        assert!(!saved.contains("psl"), "{saved}");
        assert!(
            saved.contains(r#""assertions":{"assertions":3,"#),
            "{saved}"
        );
    }

    /// `results.json` contains the counts of skipped constructs, and a later result without them
    /// doesn't inherit them.
    #[test]
    fn results_keep_their_skipped_constructs() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        fs::create_dir_all(layout.root()).unwrap();
        let store = ResultStore::load(&layout);
        let skipped = SkippedResults {
            constructs: vec![SkippedCount {
                kind: "covergroup".to_owned(),
                count: 1,
            }],
            text: "1 covergroup; it checked nothing".to_owned(),
        };
        let skipping = TestResult {
            skipped: Some(skipped.clone()),
            ..result(TestOutcome::Passed)
        };
        store.record("lib.tb.a", skipping).unwrap();
        assert_eq!(
            ResultStore::load(&layout).snapshot()["lib.tb.a"].skipped,
            Some(skipped)
        );
        store
            .record("lib.tb.a", result(TestOutcome::Passed))
            .unwrap();
        assert_eq!(store.snapshot()["lib.tb.a"].skipped, None);
        let saved = fs::read_to_string(layout.results_file()).unwrap();
        assert!(!saved.contains("skipped"), "{saved}");
    }

    /// `results.json` contains the wave file, and a later result without one doesn't inherit it.
    #[test]
    fn results_keep_their_wave_file() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        fs::create_dir_all(layout.root()).unwrap();
        let store = ResultStore::load(&layout);
        let waved = TestResult {
            wave_path: Some("/ws/risim-out/test_output/x/wave.vcd".into()),
            ..result(TestOutcome::Failed)
        };
        store.record("lib.tb.a", waved).unwrap();
        let text = fs::read_to_string(layout.results_file()).unwrap();
        assert!(
            text.contains(r#""wave_path":"/ws/risim-out/test_output/x/wave.vcd""#),
            "{text}"
        );
        assert_eq!(
            ResultStore::load(&layout).snapshot()["lib.tb.a"].wave_path,
            Some("/ws/risim-out/test_output/x/wave.vcd".into())
        );
        store
            .record("lib.tb.a", result(TestOutcome::Passed))
            .unwrap();
        assert_eq!(store.snapshot()["lib.tb.a"].wave_path, None);
        let saved = fs::read_to_string(layout.results_file()).unwrap();
        assert!(!saved.contains("wave_path"), "{saved}");
    }

    #[test]
    fn results_keep_their_seed() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        fs::create_dir_all(layout.root()).unwrap();
        let store = ResultStore::load(&layout);
        let seeded = TestResult {
            seed: Some("0123456789abcdef".to_owned()),
            ..result(TestOutcome::Failed)
        };
        store.record("lib.tb.a", seeded).unwrap();
        let text = fs::read_to_string(layout.results_file()).unwrap();
        assert!(text.contains(r#""seed":"0123456789abcdef""#), "{text}");
        assert_eq!(
            ResultStore::load(&layout).snapshot()["lib.tb.a"]
                .seed
                .as_deref(),
            Some("0123456789abcdef")
        );
        assert_eq!(
            store.seed_of("lib.tb.a").as_deref(),
            Some("0123456789abcdef")
        );
        assert_eq!(store.seed_of("lib.tb.b"), None);

        // A later result without a seed, for example because the simulator couldn't be started,
        // doesn't inherit it.
        store
            .record("lib.tb.a", result(TestOutcome::Failed))
            .unwrap();
        assert_eq!(store.snapshot()["lib.tb.a"].seed, None);
        assert_eq!(store.seed_of("lib.tb.a"), None);
        assert_eq!(ResultStore::load(&layout).snapshot()["lib.tb.a"].seed, None);
    }

    #[test]
    fn results_keep_their_digest() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        fs::create_dir_all(layout.root()).unwrap();
        let store = ResultStore::load(&layout);
        let digest = TestDigest {
            counts: crate::digest::ReportCounts {
                error: 2,
                ..Default::default()
            },
            end_time_fs: Some(1_000),
            output_lines: 7,
            ..TestDigest::default()
        };
        let failed = TestResult {
            digest: Some(digest.clone()),
            ..result(TestOutcome::Failed)
        };
        store.record("lib.tb.a", failed).unwrap();
        let text = fs::read_to_string(layout.results_file()).unwrap();
        assert!(text.contains(r#""output_lines":7"#), "{text}");
        assert_eq!(
            ResultStore::load(&layout).snapshot()["lib.tb.a"].digest,
            Some(digest)
        );

        // A later result without a digest doesn't inherit it.
        store
            .record("lib.tb.a", result(TestOutcome::Passed))
            .unwrap();
        assert_eq!(store.snapshot()["lib.tb.a"].digest, None);
    }

    /// A digest that this version can't read is left out, and everything else is kept.
    #[test]
    fn an_unreadable_digest_keeps_the_results() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        fs::create_dir_all(layout.root()).unwrap();
        let store = ResultStore::load(&layout);
        let ended = |end| TestResult {
            seed: Some("0123456789abcdef".to_owned()),
            digest: Some(TestDigest {
                end: Some(end),
                ..TestDigest::default()
            }),
            ..result(TestOutcome::Failed)
        };
        store
            .record("lib.tb.a", ended(DigestEnd::ClientStop))
            .unwrap();
        store.record("lib.tb.b", ended(DigestEnd::Error)).unwrap();
        let expected = store.snapshot();

        let text = fs::read_to_string(layout.results_file()).unwrap();
        let known = r#"{"kind":"client_stop"}"#;
        assert_eq!(text.matches(known).count(), 1, "{text}");
        for unreadable in [r#"{"kind":"meteorite","size":3}"#, "[]", "7"] {
            fs::write(layout.results_file(), text.replace(known, unreadable)).unwrap();
            let loaded = ResultStore::load(&layout).snapshot();
            assert_eq!(loaded["lib.tb.b"], expected["lib.tb.b"], "{unreadable}");
            let without_digest = TestResult {
                digest: None,
                ..expected["lib.tb.a"].clone()
            };
            assert_eq!(loaded["lib.tb.a"], without_digest, "{unreadable}");
        }
    }

    /// The owner record that the tests use.
    const OWNER: &str = r#"{"pid": 1}"#;

    #[test]
    fn lock_records_its_owner() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        let (lock, _) = OutputLock::acquire(&layout, OWNER).unwrap();
        assert_eq!(fs::read_to_string(layout.owner_file()).unwrap(), OWNER);
        let Err(LockError::Locked { path, owner }) = OutputLock::acquire(&layout, "other") else {
            panic!("the lock isn't exclusive");
        };
        assert_eq!(path, layout.lock_file());
        assert_eq!(owner.as_deref(), Some(OWNER));
        lock.release();
        assert!(!layout.owner_file().exists());

        // After a crash, the record stays until the next owner overwrites it.
        let (crashed, _) = OutputLock::acquire(&layout, OWNER).unwrap();
        drop(crashed);
        assert_eq!(fs::read_to_string(layout.owner_file()).unwrap(), OWNER);
        let (next, previous) = OutputLock::acquire(&layout, "next").unwrap();
        assert_eq!(previous, PreviousOwner::Crashed);
        assert_eq!(fs::read_to_string(layout.owner_file()).unwrap(), "next");

        // The owner may not have written a record.
        fs::remove_file(layout.owner_file()).unwrap();
        let Err(LockError::Locked { owner: unknown, .. }) = OutputLock::acquire(&layout, OWNER)
        else {
            panic!("the lock isn't exclusive");
        };
        assert_eq!(unknown, None);
        next.release();
    }

    #[test]
    fn lock_tells_whether_its_file_is_still_there() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        let (lock, _) = OutputLock::acquire(&layout, OWNER).unwrap();
        assert!(lock.is_current());

        // The lock file was deleted together with `risim-out/`, so the lock keeps nobody out.
        fs::remove_dir_all(layout.root()).unwrap();
        assert!(!lock.is_current());
        let (other, _) = OutputLock::acquire(&layout, "other").unwrap();
        assert!(!lock.is_current());
        assert!(other.is_current());
        // An abandoned lock doesn't change the files of the new owner.
        lock.abandon();
        assert_eq!(fs::read_to_string(layout.owner_file()).unwrap(), "other");
        assert!(matches!(
            OutputLock::acquire(&layout, OWNER),
            Err(LockError::Locked { .. })
        ));
        other.release();

        // The lock file was replaced by another file.
        let (replaced, _) = OutputLock::acquire(&layout, OWNER).unwrap();
        let replacement = layout.root().join("replacement");
        fs::write(&replacement, "").unwrap();
        fs::rename(&replacement, layout.lock_file()).unwrap();
        assert!(!replaced.is_current());
        replaced.abandon();
    }

    #[test]
    fn lock_discards_a_compile_state_written_without_it() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        fs::create_dir_all(layout.root()).unwrap();
        CompileState::default().save(&layout).unwrap();
        let archive = temp.write("risim-out/libraries/lib/lib.hlib", "");
        let results = temp.write("risim-out/results.json", "{}");

        let (unlocked, previous) = OutputLock::acquire(&layout, OWNER).unwrap();
        assert_eq!(previous, PreviousOwner::Unlocked);
        assert!(!layout.state_file().exists());
        assert!(!archive.exists());
        assert!(results.exists());
        unlocked.release();
        // The lock file still exists after a release, so the state that the owner saved is kept.
        CompileState::default().save(&layout).unwrap();
        let (released, after_release) = OutputLock::acquire(&layout, OWNER).unwrap();
        assert_eq!(after_release, PreviousOwner::Released);
        assert!(layout.state_file().exists());
        released.release();
    }

    #[test]
    fn state_files_are_written_only_into_a_held_directory() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        let results = ResultStore::load(&layout);
        let result = TestResult {
            outcome: TestOutcome::Passed,
            started_at: Timestamp(1),
            finished_at: Timestamp(2),
            output_path: "output.txt".into(),
            duration_ms: Some(1),
            seed: None,
            digest: None,
            wave_path: None,
            assertions: None,
            skipped: None,
        };

        // `risim-out/` is missing, and saving doesn't create it.
        assert!(!layout.is_writable());
        CompileState::default().save(&layout).unwrap();
        results.record("lib.tb.test", result.clone()).unwrap();
        assert!(!layout.root().exists());
        assert_eq!(results.snapshot().len(), 1);

        // If the layout is detached, nothing is written even though the directory exists.
        fs::create_dir_all(layout.root()).unwrap();
        let clone = layout.clone();
        clone.detach();
        assert!(layout.is_detached() && !layout.is_writable());
        CompileState::default().save(&layout).unwrap();
        results.record("lib.tb.other", result).unwrap();
        assert_eq!(fs::read_dir(layout.root()).unwrap().count(), 0);

        layout.attach();
        assert!(clone.is_writable());
        CompileState::default().save(&layout).unwrap();
        assert!(layout.state_file().is_file());
    }

    #[test]
    fn lock_excludes_and_detects_crashes() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        let (lock, previous) = OutputLock::acquire(&layout, OWNER).unwrap();
        assert_eq!(previous, PreviousOwner::Released);
        assert!(matches!(
            OutputLock::acquire(&layout, OWNER),
            Err(LockError::Locked { .. })
        ));
        lock.release();
        assert_eq!(fs::read(layout.lock_file()).unwrap(), b"");
        let (released_lock, after_release) = OutputLock::acquire(&layout, OWNER).unwrap();
        assert_eq!(after_release, PreviousOwner::Released);
        released_lock.release();

        // A dropped lock leaves its PID in the file, like after a crash.
        // No compile was running, so the state is kept.
        let (crashed_lock, _) = OutputLock::acquire(&layout, OWNER).unwrap();
        CompileState::default().save(&layout).unwrap();
        fs::create_dir_all(layout.library_dir("lib")).unwrap();
        write_atomic(&layout.results_file(), b"{}").unwrap();
        write_atomic(&layout.parse_cache_file(), b"{}").unwrap();
        drop(crashed_lock);

        let (recovered_lock, recovered) = OutputLock::acquire(&layout, OWNER).unwrap();
        assert_eq!(recovered, PreviousOwner::Crashed);
        assert!(layout.state_file().exists());
        assert!(layout.libraries_dir().exists());
        recovered_lock.release();

        // A crash during a compile discards the compile state and the libraries.
        let (compiling_lock, _) = OutputLock::acquire(&layout, OWNER).unwrap();
        let compiling = CompileState {
            compiling: true,
            ..CompileState::default()
        };
        compiling.save(&layout).unwrap();
        drop(compiling_lock);

        let (wiped_lock, wiped) = OutputLock::acquire(&layout, OWNER).unwrap();
        assert_eq!(wiped, PreviousOwner::CrashedWhileCompiling);
        assert!(!layout.state_file().exists());
        assert!(!layout.libraries_dir().exists());
        assert!(layout.results_file().exists());
        assert!(layout.parse_cache_file().exists());
        wiped_lock.release();
    }

    #[test]
    fn compile_state_round_trip() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        fs::create_dir_all(layout.root()).unwrap();
        let mut state = CompileState {
            simulator: Some(simulator_identity("1")),
            ..CompileState::default()
        };
        state.files.insert(
            FileKey::new("Lib", Utf8Path::new("/a.vhd")),
            FileState {
                compile_key: CompileKey([7; 32]),
                diagnostics: vec![Diagnostic::warning("w")],
            },
        );
        state.save(&layout).unwrap();
        assert_eq!(CompileState::load(&layout), state);
        let text = fs::read_to_string(layout.state_file()).unwrap();
        assert!(text.contains(r#""lib:/a.vhd""#), "{text}");
    }

    #[test]
    fn diagnostics_without_codes_load_and_codes_round_trip() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        fs::create_dir_all(layout.root()).unwrap();
        // An old `state.json`, whose diagnostics have no codes, notes, or information about relaxed
        // analysis.
        let key = "07".repeat(32);
        fs::write(
            layout.state_file(),
            format!(
                r#"{{"version":{STATE_VERSION},"simulator":null,"files":{{"lib:/a.vhd":{{"compile_key":"{key}","diagnostics":[{{"severity":"warning","message":"w","file":"/a.vhd"}}]}}}}}}"#
            ),
        )
        .unwrap();
        let loaded = CompileState::load(&layout);
        let file = &loaded.files[&FileKey::new("lib", Utf8Path::new("/a.vhd"))];
        assert_eq!(
            file.diagnostics,
            [Diagnostic::warning("w").in_file("/a.vhd")]
        );

        let range = Some(crate::diagnostics::Range {
            start: crate::diagnostics::Position::new(1, 2),
            end: crate::diagnostics::Position::new(1, 3),
        });
        let mut state = loaded;
        state
            .files
            .get_mut(&FileKey::new("lib", Utf8Path::new("/a.vhd")))
            .unwrap()
            .diagnostics = vec![
            Diagnostic::warning("w")
                .in_file("/a.vhd")
                .at(range)
                .with_code("c")
                .with_relaxable(true)
                .with_related(vec![crate::DiagnosticNote {
                    message: "here".to_owned(),
                    file: "/b.vhd".into(),
                    range,
                }]),
        ];
        state.save(&layout).unwrap();
        assert_eq!(CompileState::load(&layout), state);
    }

    #[test]
    fn a_change_of_the_simulator_or_the_width_of_integer_discards_the_state() {
        let temp = TempRoot::new();
        let layout = OutputLayout::new(&temp.root);
        let mut state = CompileState::default();
        state
            .use_simulator(&simulator_identity("1"), IntegerWidth::Bits32, &layout)
            .unwrap();
        let key = FileKey::new("lib", Utf8Path::new("/a.vhd"));
        let file_state = || FileState {
            compile_key: CompileKey([0; 32]),
            diagnostics: Vec::new(),
        };
        state.files.insert(key.clone(), file_state());
        fs::create_dir_all(layout.library_dir("lib")).unwrap();

        state
            .use_simulator(&simulator_identity("1"), IntegerWidth::Bits32, &layout)
            .unwrap();
        assert_eq!(state.files.len(), 1);
        assert!(layout.library_dir("lib").exists());

        for (simulator, width) in [
            ("2", IntegerWidth::Bits32),
            ("2", IntegerWidth::Bits64),
            ("2", IntegerWidth::Bits32),
        ] {
            state
                .use_simulator(&simulator_identity(simulator), width, &layout)
                .unwrap();
            assert!(state.files.is_empty());
            assert!(!layout.libraries_dir().exists());
            assert_eq!(state.simulator, Some(simulator_identity(simulator)));
            assert_eq!(state.integer_width, width);
            state.files.insert(key.clone(), file_state());
            fs::create_dir_all(layout.library_dir("lib")).unwrap();
        }
    }
}
