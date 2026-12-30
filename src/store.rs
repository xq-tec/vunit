// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The `risim-out/` directory: its layout, the JSON state files, and the lock.
//!
//! Replaces `database.py` and `hashing.py`. All state is JSON with a top-level `"version"`;
//! a file with another version, or one that can't be parsed, is treated as missing.
//!
//! ```text
//! <workspace>/risim-out/
//! ├── .lock                     locked while the workspace is open, holds the owner's PID
//! ├── owner.json                the owner's record, while the workspace is open
//! ├── state.json                compile state and simulator identity
//! ├── parse_cache.json          per-file parse results
//! ├── builtins/<hash>/…         extracted VUnit/OSVVM sources
//! ├── libraries/<lib>/          library archives (`<lib>.hlib`)
//! ├── compile_output/<lib>/<file-stem>_<hash>.txt
//! ├── test_output/<safe-name>_<hash>/{output.txt, vunit_results, run_summary.json,
//! │                                   wave.vcd|wave.fst}
//! └── results.json              last result per testcase, with the digest of a failed test's
//!                               output and the wave file of a run that wrote one
//! ```
//!
//! `<lib>` is the [file stem](crate::library_name::LibraryName::file_stem) of the library name,
//! the name that `risim analyze` gives the archive: the lowercase name of a basic identifier, or
//! the extended identifier as written, with every character other than an ASCII lowercase letter,
//! a digit, or `_` written as `%XX`, such as `%E4lib` for `ÄLib`, and `%5C%4Dy%20%4Cib%5C` for
//! `\My Lib\`.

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

/// The paths inside `risim-out/`, and whether the state files may be written there.
///
/// Clones share whether the layout is [detached](Self::detach).
/// Layouts are equal if their paths are.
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
    /// The layout of `<workspace_root>/risim-out`.
    pub fn new(workspace_root: &Utf8Path) -> Self {
        Self {
            root: workspace_root.join(OUTPUT_DIR),
            detached: Arc::default(),
        }
    }

    /// Stops the saving of the state files, for a `risim-out/` that the workspace lost.
    ///
    /// Operations that end after the directory was deleted or replaced would write their state
    /// into a directory that is being deleted, that they recreate, or that another process
    /// owns.
    /// [`CompileState::save`], the saves of [`ResultStore`] and of the parse cache then do
    /// nothing (see [`is_writable`](Self::is_writable)).
    pub fn detach(&self) {
        self.detached.store(true, Ordering::Release);
    }

    /// Lets the state be saved again, once `risim-out/` is locked again.
    pub fn attach(&self) {
        self.detached.store(false, Ordering::Release);
    }

    /// Whether the layout is [detached](Self::detach).
    pub fn is_detached(&self) -> bool {
        self.detached.load(Ordering::Acquire)
    }

    /// Whether the state files may be written: the layout isn't detached, and `risim-out/`
    /// exists.
    ///
    /// Only [`OutputLock::acquire`] creates `risim-out/`.
    /// A missing one was deleted while the workspace was open, maybe with the whole workspace,
    /// and writing would create it again before the workspace noticed.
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

    /// The owner record of the lock (see [`OutputLock`]).
    pub fn owner_file(&self) -> Utf8PathBuf {
        self.root.join("owner.json")
    }

    /// The compile state.
    pub fn state_file(&self) -> Utf8PathBuf {
        self.root.join("state.json")
    }

    /// The persistent parse cache.
    pub fn parse_cache_file(&self) -> Utf8PathBuf {
        self.root.join("parse_cache.json")
    }

    /// The parent directory of the extracted builtins.
    pub fn builtins_root(&self) -> Utf8PathBuf {
        self.root.join("builtins")
    }

    /// The parent directory of all library work directories.
    pub fn libraries_dir(&self) -> Utf8PathBuf {
        self.root.join("libraries")
    }

    /// The work directory of `library`, named by the
    /// [file stem](crate::library_name::LibraryName::file_stem) of the library name, which is
    /// equal for equal names.
    pub fn library_dir(&self, library: &str) -> Utf8PathBuf {
        self.libraries_dir().join(library_stem(library))
    }

    /// The archive of `library` in its [directory](Self::library_dir), which `risim analyze`
    /// writes: `<stem>.hlib`, with the [file stem](crate::library_name::LibraryName::file_stem)
    /// of the library name.
    pub fn library_archive(&self, library: &str) -> Utf8PathBuf {
        let stem = library_stem(library);
        self.libraries_dir()
            .join(&stem)
            .join(format!("{stem}.hlib"))
    }

    /// The file receiving the output of compiling `source` into `library`.
    pub fn compile_output_file(&self, library: &str, source: &Utf8Path) -> Utf8PathBuf {
        let stem = source.file_stem().unwrap_or("file");
        self.root
            .join("compile_output")
            .join(library_stem(library))
            .join(format!("{stem}_{}.txt", short_hash(source.as_str())))
    }

    /// The last test results.
    pub fn results_file(&self) -> Utf8PathBuf {
        self.root.join("results.json")
    }

    /// The parent directory of all test output directories.
    pub fn test_output_root(&self) -> Utf8PathBuf {
        self.root.join("test_output")
    }

    /// The output directory of `testcase`: `<safe-name>_<hash>`.
    ///
    /// The safe name replaces every character except `[A-Za-z0-9._]` with `_`. On Windows, it is
    /// shortened like VUnit does, so that paths stay below 260 characters with a margin of 100
    /// characters for the files inside.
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

/// The name of a test output directory: the safe name, `_`, and the short hash of `testcase`.
/// The safe name and its `_` are cut to `max_safe_len` characters.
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

/// The files of a test output directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestOutputPaths {
    /// The directory, passed to the testbench as `output path`.
    pub dir: Utf8PathBuf,
    /// The simulator output (stdout and stderr).
    pub output_file: Utf8PathBuf,
    /// The file the VUnit runner writes its progress to.
    pub results_file: Utf8PathBuf,
    /// The run summary that the simulator writes at its end (the run option `summary-path`).
    pub summary_file: Utf8PathBuf,
}

impl TestOutputPaths {
    /// The paths for `testcase`.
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

    /// Recreates the directory empty, with an empty results file, as VUnit's
    /// `_prepare_test_suite_output_path` and `TestRun.run` do.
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

/// The first 16 hex digits of the blake3 hash of `text`.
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

/// Reads a JSON file written by [`write_json`] with the same `version`.
///
/// Returns `None`, and logs why, if the file is missing, unreadable, unparsable, or has
/// another version.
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

/// Writes `value` as JSON with a top-level `"version"`, atomically: the data goes to a
/// temporary file, which is synced and then renamed over `path`.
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
/// The parent directory must exist: a write never creates `risim-out/` again after it was
/// deleted (see [`OutputLayout::is_writable`]).
///
/// # Errors
///
/// Fails if the file can't be written, also if the parent directory is missing.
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

/// Writes `contents` to `temp`, flushes it to disk and renames it to `path`.
fn write_synced_and_rename(temp: &Utf8Path, path: &Utf8Path, contents: &[u8]) -> io::Result<()> {
    let mut file = File::create(temp)?;
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temp, path)
}

/// Removes a file or directory tree; a missing path isn't an error.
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

/// A modification time, as stored in state files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileTime {
    /// Seconds since the Unix epoch.
    pub secs: u64,
    /// Nanoseconds within the second.
    pub nanos: u32,
}

impl FileTime {
    /// Converts `time`; times before the Unix epoch can't be represented.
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

/// `risim-out/` can't be locked.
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
/// The lock file holds the PID of its owner while it is locked, and is empty after
/// [`release`](Self::release). Dropping the lock without releasing it leaves the PID behind, so
/// the next owner knows that the previous one crashed. The file is never deleted: deleting it
/// would let a process lock the deleted file while another locks a new one.
/// Someone else may still delete it, or `risim-out/` with it; [`is_current`](Self::is_current)
/// tells, and [`abandon`](Self::abandon) unlocks such a lock without touching the files.
///
/// The owner also writes its record, an opaque text from [`RuntimeOptions::lock_owner`], to
/// `owner.json` after locking, and removes it on release; a process that finds the lock held
/// gets the record in [`LockError::Locked`].
/// It is a separate file because on Windows, the lock blocks reading the lock file through
/// another handle.
/// A crash leaves the record behind, and the next owner overwrites it.
///
/// [`RuntimeOptions::lock_owner`]: crate::RuntimeOptions::lock_owner
#[derive(Debug)]
pub struct OutputLock {
    path: Utf8PathBuf,
    owner_path: Utf8PathBuf,
    file: File,
}

/// Whether the previous owner of `risim-out/` released it properly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviousOwner {
    /// The lock file was missing or empty.
    Released,
    /// The lock file still held a PID: the previous owner crashed, but not while compiling.
    /// The compile state matches the libraries and is kept.
    Crashed,
    /// The previous owner crashed while compiling (see [`CompileState::compiling`]): the
    /// compile state and the libraries have been deleted.
    CrashedWhileCompiling,
    /// The lock file was missing, but the compile state wasn't: it was written without the
    /// lock, after the lock file was deleted, and has been deleted with the libraries.
    Unlocked,
}

impl OutputLock {
    /// Locks `risim-out/` for `owner`, the owner record, creating the directory if needed.
    ///
    /// If the previous owner crashed while compiling, the compile state and the compiled
    /// libraries are deleted, so everything is recompiled. Otherwise the compile state was
    /// saved after the last compile and matches the libraries. The parse cache and the test
    /// results are always kept: the cache entries are validated against the files.
    ///
    /// Owners never delete the lock file.
    /// A compile state without a lock file was written by an owner that had lost the lock to a
    /// deletion, and is deleted with the libraries too.
    ///
    /// # Errors
    ///
    /// Fails if another process holds the lock, or on I/O errors.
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

        // Before the PID, so that the lock file stays as it was if the record can't be written.
        let owner_path = layout.owner_file();
        write_atomic(&owner_path, owner.as_bytes()).map_err(|source| LockError::Io {
            path: owner_path.clone(),
            source,
        })?;
        // The PID marks the lock as taken; it must reach the disk to detect a crash.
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

    /// Removes the owner record, marks the lock file as released and unlocks it.
    pub fn release(self) {
        let Self {
            path,
            owner_path,
            file,
        } = self;
        // Before unlocking, so that the record of the next owner stays.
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

    /// Whether the lock file at its path is still the locked file.
    ///
    /// It isn't once the lock file, or `risim-out/` with it, was deleted, renamed or replaced:
    /// then the lock keeps nobody out, and the files it guarded may be gone.
    ///
    /// An error other than a missing or inaccessible file, such as too many open files, counts
    /// as current: the next check tries again.
    pub fn is_current(&self) -> bool {
        // A duplicate handle shares the lock; closing it doesn't release the lock.
        let locked = match self.file.try_clone().and_then(Handle::from_file) {
            Ok(locked) => locked,
            Err(error) => {
                tracing::debug!(path = %self.path, %error, "failed to check the lock");
                return true;
            },
        };
        match Handle::from_path(&self.path) {
            Ok(at_path) => at_path == locked,
            // Windows denies opening a file that is deleted while a handle is open.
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

    /// Unlocks a lock that is no longer [current](Self::is_current), leaving the files alone.
    ///
    /// The lock file and the owner record at the paths, if any, may be another owner's.
    pub fn abandon(self) {
        if let Err(error) = self.file.unlock() {
            tracing::debug!(path = %self.path, %error, "failed to unlock the abandoned lock");
        }
    }
}

/// Reads the owner record `path` of a held lock.
///
/// Returns `None` if it is missing, empty or unreadable: the owner hasn't written it yet, or
/// doesn't write one.
fn read_owner(path: &Utf8Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .filter(|owner| !owner.trim().is_empty())
}

// -------------------------------------------------------------------------------------------------
// Compile state
// -------------------------------------------------------------------------------------------------

/// The hash deciding whether a file must be recompiled (see the `compile` module).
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

/// Serializes a 32-byte hash as a hex string, with `#[serde(with = "hex32")]`.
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
/// The libraries of a project have valid names; another text keeps its ASCII lowercase form.
fn library_stem(library: &str) -> String {
    library_name::parse(library)
        .map_or_else(|_| library.to_ascii_lowercase(), |name| name.file_stem())
}

/// Identifies a source file in a library: `<library>:<path>`, with the
/// [key](crate::library_name::LibraryName::key) of the library name, which is equal for equal
/// names.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FileKey(String);

impl FileKey {
    /// The key of `path` in `library`.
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

/// The state of a successfully compiled file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileState {
    /// The compile key the file was compiled with.
    pub compile_key: CompileKey,
    /// The warnings and notes of that compile.
    pub diagnostics: Vec<Diagnostic>,
}

/// The compile state of a workspace (`state.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompileState {
    /// The simulator the libraries were compiled with.
    pub simulator: Option<SimulatorIdentity>,
    /// The width of the type `INTEGER` that the libraries were compiled with.
    #[serde(default)]
    pub integer_width: IntegerWidth,
    /// The successfully compiled files.
    pub files: BTreeMap<FileKey, FileState>,
    /// Set in the saved state while compile processes may change the libraries, so that the
    /// next owner can tell whether a crash left the libraries inconsistent with `files`.
    #[serde(default)]
    pub compiling: bool,
}

/// The version of `state.json`; a change discards every compiled library.
///
/// Optional fields, such as those that diagnostics gained, load from older files through their
/// serde defaults and need no bump.
const STATE_VERSION: u32 = 1;

impl CompileState {
    /// Reads `state.json`; a missing or invalid file gives an empty state.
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

    /// Prepares the state for compiling with `simulator` and an `INTEGER` of `integer_width`.
    ///
    /// If the libraries were compiled with another simulator or width, or the identity is
    /// unknown, the state and all compiled libraries are discarded: libraries of different widths
    /// can't be combined, and the simulator reads the width from them.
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
    /// The test failed, didn't start, or the simulation couldn't be run.
    Failed,
    /// The test was cancelled.
    Cancelled,
}

/// The number of tests with each [`TestOutcome`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TestCounts {
    /// The number of passed tests.
    pub passed: usize,
    /// The number of failed tests.
    pub failed: usize,
    /// The number of cancelled tests.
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

    /// Converts `time`; times before the Unix epoch become the epoch.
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
    /// When the simulator was started.
    pub started_at: Timestamp,
    /// When the test ended.
    pub finished_at: Timestamp,
    /// The simulator output file (`output.txt`).
    pub output_path: Utf8PathBuf,
    /// How long the simulator of the last completed run took, in milliseconds.
    ///
    /// A run is completed if the simulator ran to a passed or failed outcome. A run that was
    /// cancelled or couldn't start keeps the duration of the previous completed run, so the
    /// value can predict the duration of the next run. `None` if no run has completed yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The seed of the run, 16 hex digits, which the first line of its `output.txt` names; `None`
    /// if the simulator didn't start.
    ///
    /// Unlike [`duration_ms`](Self::duration_ms), a result without a seed doesn't keep the
    /// previous one, so the seed always belongs to the result's `output.txt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<String>,
    /// The digest of the run's `output.txt`, for a failed test; `None` otherwise, or if the file
    /// couldn't be read.
    ///
    /// Like [`seed`](Self::seed), it always belongs to the result's `output.txt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<TestDigest>,
    /// The wave file that the run wrote into its output directory (the run option `wave`), for
    /// a passed or failed test whose file exists; `None` otherwise.
    ///
    /// Like [`seed`](Self::seed), it always belongs to the result's run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wave_path: Option<Utf8PathBuf>,
    /// The counts of the assertions of a passed or failed run, from its run summary; `None`
    /// otherwise, for a design without assertions, or without a summary.
    ///
    /// Like [`seed`](Self::seed), it always belongs to the result's run.
    #[serde(default, alias = "psl", skip_serializing_if = "Option::is_none")]
    pub assertions: Option<AssertionResults>,
    /// The counts of the SystemVerilog constructs that a passed or failed run skipped, from its
    /// run summary; `None` otherwise, for a run that skipped none, or without a summary.
    ///
    /// Like [`seed`](Self::seed), it always belongs to the result's run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<SkippedResults>,
}

/// The counts of the PSL directives and the concurrent SystemVerilog assertions of a run, from its
/// run summary (risim-runner's README § 5).
///
/// The aliases read the results that builds stored when they counted PSL directives only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionResults {
    /// The number of instances of directives and concurrent assertions.
    #[serde(alias = "directives")]
    pub assertions: u64,
    /// The failed attempts of `assert`.
    pub failures: u64,
    /// The failed attempts of `assume`.
    pub assumption_failures: u64,
    /// The failures of the `restrict` directives of PSL.
    pub restriction_failures: u64,
    /// Every cover, also those with no hits.
    #[serde(default)]
    pub covers: Vec<CoverResult>,
    /// The paths of the `assert` and `assume` that never passed or failed nonvacuously.
    #[serde(default)]
    pub unexercised: Vec<String>,
}

/// The hits of a cover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverResult {
    /// Its instance path, such as `:tb:dut:c_burst` or `top.u.c1`.
    pub path: String,
    /// The number of ticks at which a match of the sequence of a PSL cover ended, of nonvacuous
    /// successes of a `cover property`, or of matches of a `cover sequence`.
    pub hits: u64,
}

/// The counts of the SystemVerilog constructs that riSim skipped in a run without simulating them,
/// from its run summary (risim-runner's README § 5).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedResults {
    /// The kinds that the design has, with their counts.
    pub constructs: Vec<SkippedCount>,
    /// The counts as text, such as `2 checkers, 1 covergroup; they checked nothing`.
    pub text: String,
}

/// The count of a kind of skipped construct.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedCount {
    /// The kind, such as `checker`; later simulators may know others.
    pub kind: String,
    /// The number of its constructs in the source, however many instances have them.
    pub count: u64,
}

/// The last result of every testcase (`results.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestResults {
    /// The results by testcase name.
    pub results: BTreeMap<String, TestResult>,
}

const RESULTS_VERSION: u32 = 1;

impl TestResults {
    /// Reads `results.json`; a missing or invalid file gives no results.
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

/// The test results of a workspace, shared by concurrent simulations.
///
/// Every change is written to `results.json` right away.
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
        // The results stay consistent even if a holder panicked: every change is one insert or
        // retain.
        lock_unpoisoned(&self.results)
    }

    /// A copy of the current results.
    pub fn snapshot(&self) -> BTreeMap<String, TestResult> {
        self.lock().results.clone()
    }

    /// The seed of the last result of `testcase`, if it has one.
    pub fn seed_of(&self, testcase: &str) -> Option<String> {
        self.lock()
            .results
            .get(testcase)
            .and_then(|result| result.seed.clone())
    }

    /// Records the result of `testcase` and saves the results.
    ///
    /// A result without [`TestResult::duration_ms`] keeps the duration of the previous result;
    /// one without [`TestResult::seed`] doesn't keep its seed.
    ///
    /// # Errors
    ///
    /// Fails if `results.json` can't be written; the result is recorded in memory anyway.
    pub fn record(&self, testcase: &str, mut result: TestResult) -> io::Result<()> {
        let mut results = self.lock();
        if result.duration_ms.is_none() {
            result.duration_ms = results
                .results
                .get(testcase)
                .and_then(|previous| previous.duration_ms);
        }
        results.results.insert(testcase.to_owned(), result);
        // Saving under the lock keeps concurrent writes in order.
        results.save(&self.layout)
    }

    /// Drops the results of testcases that don't exist anymore, and saves the results if
    /// that changed them.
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
        // The directory must exist.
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
        // the file stem of `risim analyze`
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

    /// A passed result keeps its assertion counts in `results.json`, with the covers that no match
    /// hit; a later one without them doesn't inherit them.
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

    /// A result that was stored with the counts of PSL directives as `psl` still has them, and one
    /// that is stored again has them as `assertions`.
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

    /// A result keeps the counts of its skipped constructs in `results.json`; a later one without
    /// them doesn't inherit them.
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

    /// A result keeps its wave file in `results.json`; a later one without a file doesn't
    /// inherit it.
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

        // A later run without a seed, such as a spawn failure, doesn't inherit it.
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

    /// The owner record of the tests' locks.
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

        // A crash leaves the record, which the next owner overwrites.
        let (crashed, _) = OutputLock::acquire(&layout, OWNER).unwrap();
        drop(crashed);
        assert_eq!(fs::read_to_string(layout.owner_file()).unwrap(), OWNER);
        let (next, previous) = OutputLock::acquire(&layout, "next").unwrap();
        assert_eq!(previous, PreviousOwner::Crashed);
        assert_eq!(fs::read_to_string(layout.owner_file()).unwrap(), "next");

        // An owner without a record, like an older one.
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

        // Deleted with `risim-out/`: the lock keeps nobody out.
        fs::remove_dir_all(layout.root()).unwrap();
        assert!(!lock.is_current());
        let (other, _) = OutputLock::acquire(&layout, "other").unwrap();
        assert!(!lock.is_current());
        assert!(other.is_current());
        // Abandoning leaves the files of the new owner alone.
        lock.abandon();
        assert_eq!(fs::read_to_string(layout.owner_file()).unwrap(), "other");
        assert!(matches!(
            OutputLock::acquire(&layout, OWNER),
            Err(LockError::Locked { .. })
        ));
        other.release();

        // Replaced by another file.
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
        // A released lock file stays, so the state that the owner saved is kept.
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

        // `risim-out/` is missing: nothing creates it.
        assert!(!layout.is_writable());
        CompileState::default().save(&layout).unwrap();
        results.record("lib.tb.test", result.clone()).unwrap();
        assert!(!layout.root().exists());
        assert_eq!(results.snapshot().len(), 1);

        // Detached: nothing is written into the existing directory either.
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

        // A dropped lock leaves its PID behind, like a crash. Without a compile running, the
        // state is kept.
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

        // A crash while compiling discards the compile state and the libraries.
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
        // A `state.json` of a version that didn't know codes, relaxability, and notes.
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
