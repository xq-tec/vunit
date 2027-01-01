// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Watching the configuration file and the source directories of a workspace.
//!
//! [`watch_targets`] selects directories instead of files, because many editors save a file by
//! renaming a new one over it.
//! It selects these directories:
//!
//! - The directory of the configuration file, non-recursively.
//! - The *base directory* of every source pattern, which is the longest prefix of the pattern
//!   without glob characters.
//!   It is watched recursively if the pattern reaches into subdirectories.
//! - Every include directory of the project and its libraries, recursively, because the name of an
//!   include file may contain a subdirectory.
//! - The ancestors of these directories up to the workspace root, non-recursively.
//!   A watch ends when its directory is deleted, for example by a branch switch.
//!   If the directory is created again while the project is reloaded, only the watch of its parent
//!   notices that.
//! - `risim-out/` and its parent, non-recursively, so that [`may_remove_output`] notices when the
//!   output directory, its lock file, or its built-in files are deleted.
//!
//! If a base or include directory doesn't exist, its closest existing ancestor is watched
//! non-recursively instead.
//! Once the directory is created, the project is reloaded, which also updates the watched
//! directories.
//!
//! Directories inside a recursively watched one aren't watched separately.
//! `risim-out/` is never watched recursively, and the `.git/` directory next to it isn't watched at
//! all.
//! If a directory that contains `risim-out/` had to be watched recursively, it gets a non-recursive
//! watch, and its other subdirectories get recursive ones.
//!
//! [`classify`] decides whether an event changes the project; events in `risim-out/` never do.
//! [`Debouncer`] then collects the changes.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::time::Duration;

use camino::Utf8Path;
use camino::Utf8PathBuf;
use notify::EventKind;
use notify::RecommendedWatcher;
use notify::RecursiveMode;
use notify::Watcher as _;
use notify::event::ModifyKind;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::sources::FileKind;
use crate::sources::normalize;
use crate::sources::split_pattern;
use crate::spec::LibrarySpec;
use crate::spec::ProjectSpec;

/// How long the watcher waits for further events before reporting a change.
pub const DEBOUNCE: Duration = Duration::from_millis(200);

/// The longest a change is delayed by events that keep arriving.
pub const MAX_DELAY: Duration = Duration::from_secs(2);

/// How long `risim-out/` must be free of removals before an operation opens it again after it was
/// lost.
///
/// A deletion such as `rm -rf risim-out` may remove the lock file long before the directory.
/// If the workspace opened the directory again in between, it would put new files into a directory
/// that is still being deleted.
///
/// Only removals directly in `risim-out/` count; see [`removes_from_output`].
/// A deletion that spends more time than this in one subdirectory can therefore still overlap with
/// the next operation.
pub const OUTPUT_QUIET: Duration = Duration::from_secs(1);

/// What a file system event changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Change {
    /// A source file or directory was created, deleted, or modified.
    Sources,
    /// The configuration file was created, deleted, or modified.
    Config,
}

/// The directories to watch, each with whether to watch it recursively.
pub type WatchTargets = BTreeMap<Utf8PathBuf, bool>;

/// Returns the directories to watch for a project.
///
/// `root` is the workspace root, and `excluded` is the output directory (`risim-out/`).
pub fn watch_targets(
    root: &Utf8Path,
    excluded: &Utf8Path,
    config_file: Option<&Utf8Path>,
    spec: &ProjectSpec,
) -> WatchTargets {
    let mut targets = WatchTargets::new();
    if let Some(parent) = config_file.and_then(Utf8Path::parent) {
        add_existing(&mut targets, parent, false, excluded, root);
    }
    let library_include_dirs = spec.libraries.iter().filter_map(|library| match library {
        LibrarySpec::Sources { options, .. } => options.include_dirs.as_ref(),
        LibrarySpec::External { .. } => None,
    });
    for directory in spec
        .options
        .include_dirs
        .iter()
        .chain(library_include_dirs)
        .flatten()
    {
        let directory = normalize(&root.join(&directory.path));
        add_existing(&mut targets, &directory, true, excluded, root);
    }
    for library in &spec.libraries {
        let LibrarySpec::Sources { files, .. } = library else {
            continue;
        };
        for pattern in files {
            let (base, glob_components) = split_pattern(root, &pattern.pattern);
            if glob_components.is_empty() {
                // A file name without glob characters.
                if let Some(parent) = base.parent() {
                    add_existing(&mut targets, parent, false, excluded, root);
                }
            } else {
                let recursive = glob_components.len() > 1 || glob_components.contains(&"**");
                add_existing(&mut targets, &base, recursive, excluded, root);
            }
        }
    }
    // A second watch inside a recursive one would only duplicate its events.
    // It would also make the inotify backend of notify stop watching new subdirectories below it.
    let recursive: Vec<Utf8PathBuf> = targets
        .iter()
        .filter(|&(_, &recursive)| recursive)
        .map(|(dir, _)| dir.clone())
        .collect();
    targets.retain(|dir, _| {
        !recursive
            .iter()
            .any(|ancestor| ancestor != dir && dir.starts_with(ancestor))
    });
    // `add` never watches a directory recursively if it contains `excluded`, so `excluded` needs a
    // watch of its own.
    // Some platforms report the removal of a watched directory only to a watch of its parent.
    for dir in [Some(excluded), excluded.parent()].into_iter().flatten() {
        if dir.is_dir() {
            targets.entry(dir.to_owned()).or_insert(false);
        }
    }
    targets
}

/// Adds `dir` and its ancestors up to `root`.
///
/// If `dir` doesn't exist, its closest existing ancestor takes its place, with a non-recursive
/// watch.
fn add_existing(
    targets: &mut WatchTargets,
    dir: &Utf8Path,
    recursive: bool,
    excluded: &Utf8Path,
    root: &Utf8Path,
) {
    if dir.is_dir() {
        add(targets, dir, recursive, excluded);
        if let Some(parent) = dir.parent()
            && parent.starts_with(root)
        {
            add_existing(targets, parent, false, excluded, root);
        }
    } else if let Some(ancestor) = dir.ancestors().skip(1).find(|ancestor| ancestor.is_dir()) {
        add_existing(targets, ancestor, false, excluded, root);
    }
}

/// Adds `dir`, but keeps recursive watches out of `excluded` and `.git` directories.
fn add(targets: &mut WatchTargets, dir: &Utf8Path, recursive: bool, excluded: &Utf8Path) {
    if dir.starts_with(excluded) || dir.file_name() == Some(".git") {
        return;
    }
    if !(recursive && excluded.starts_with(dir)) {
        let entry = targets.entry(dir.to_owned()).or_insert(recursive);
        *entry |= recursive;
        return;
    }
    targets.entry(dir.to_owned()).or_insert(false);
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<Utf8PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|file_type| file_type.is_dir()))
        .filter_map(|entry| Utf8PathBuf::from_path_buf(entry.path()).ok())
        .collect();
    children.sort_unstable();
    for child in children {
        add(targets, &child, true, excluded);
    }
}

/// Returns what a file system event changed, or `None` if it doesn't concern the project.
///
/// These events don't concern the project:
///
/// - accesses
/// - changes in `excluded`, or in a `.git` directory below the workspace root, which is the parent
///   of `excluded`
/// - changes of existing files that aren't HDL files, such as the swap files of editors
///
/// A change of the configuration file is a [`Change::Config`], and every other change is a
/// [`Change::Sources`].
/// Include files and skipped files, such as encrypted ones, count as sources.
/// Every deleted path counts, too, because it can't be checked anymore whether it was a file.
pub fn classify(
    event: &notify::Event,
    config_file: Option<&Utf8Path>,
    excluded: &Utf8Path,
) -> Option<Change> {
    if matches!(event.kind, EventKind::Access(_)) {
        return None;
    }
    let mut change = None;
    for path in &event.paths {
        let Some(path) = Utf8Path::from_path(path) else {
            continue;
        };
        if config_file == Some(path) {
            return Some(Change::Config);
        }
        let in_workspace = excluded
            .parent()
            .and_then(|root| path.strip_prefix(root).ok())
            .unwrap_or(path);
        if path.starts_with(excluded)
            || in_workspace
                .components()
                .any(|component| component.as_str() == ".git")
        {
            continue;
        }
        if FileKind::from_path(path).is_some() || !path.is_file() {
            change = Some(Change::Sources);
        }
    }
    change
}

/// The entries of `risim-out/` whose loss [`may_remove_output`] reports.
const OUTPUT_ENTRIES: [&str; 2] = [".lock", "builtins"];

/// Whether `event` may have deleted, renamed, or replaced `output` (`risim-out/`), its lock file,
/// or its built-in files.
///
/// This is only a hint, and the caller has to check what is still there.
/// Lost events and events of an unspecified kind count, too.
pub fn may_remove_output(event: &notify::Event, output: &Utf8Path) -> bool {
    if event.need_rescan() {
        return true;
    }
    if !matches!(
        event.kind,
        EventKind::Remove(_)
            | EventKind::Modify(ModifyKind::Name(_) | ModifyKind::Any)
            | EventKind::Any
            | EventKind::Other
    ) {
        return false;
    }
    event.paths.iter().any(|path| {
        let Some(path) = Utf8Path::from_path(path) else {
            return false;
        };
        path == output
            || (path.parent() == Some(output)
                && path
                    .file_name()
                    .is_some_and(|name| OUTPUT_ENTRIES.contains(&name)))
    })
}

/// Whether `event` removes `output` (`risim-out/`) or one of its entries.
///
/// Such an event shows that a deletion is still running.
/// Creations and renames don't count, because the workspace itself causes them when it saves a
/// file.
pub fn removes_from_output(event: &notify::Event, output: &Utf8Path) -> bool {
    matches!(event.kind, EventKind::Remove(_))
        && event.paths.iter().any(|path| {
            Utf8Path::from_path(path)
                .is_some_and(|path| path == output || path.parent() == Some(output))
        })
}

/// Collects changes until no event has arrived for [`DEBOUNCE`], but for at most [`MAX_DELAY`].
#[derive(Debug, Clone, Default)]
pub struct Debouncer {
    first: Option<Instant>,
    last: Option<Instant>,
    change: Option<Change>,
}

impl Debouncer {
    /// Records a change at `now`.
    pub fn add(&mut self, change: Change, now: Instant) {
        self.first.get_or_insert(now);
        self.last = Some(now);
        self.change = self.change.max(Some(change));
    }

    /// When the collected changes are due, or `None` if there are none.
    pub fn deadline(&self) -> Option<Instant> {
        let first = self.first?;
        let last = self.last?;
        Some((last + DEBOUNCE).min(first + MAX_DELAY))
    }

    /// Returns the collected changes and starts over.
    ///
    /// The result is [`Change::Config`] if the configuration file changed, and otherwise
    /// [`Change::Sources`] if anything changed.
    pub const fn take(&mut self) -> Option<Change> {
        self.first = None;
        self.last = None;
        self.change.take()
    }
}

/// A file system watcher for a set of directories.
pub struct DirectoryWatcher {
    watcher: RecommendedWatcher,
    watched: WatchTargets,
}

impl fmt::Debug for DirectoryWatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectoryWatcher")
            .field("watched", &self.watched)
            .finish_non_exhaustive()
    }
}

impl DirectoryWatcher {
    /// Creates a watcher that sends its events to `events`.
    ///
    /// # Errors
    ///
    /// Fails if the platform watcher can't be created.
    pub fn new(
        events: mpsc::UnboundedSender<notify::Result<notify::Event>>,
    ) -> notify::Result<Self> {
        let watcher = notify::recommended_watcher(move |event| {
            // The receiver is gone once the workspace is closed.
            let _closed = events.send(event);
        })?;
        Ok(Self {
            watcher,
            watched: WatchTargets::new(),
        })
    }

    /// Forgets all watched directories, so that the next [`update`](Self::update) watches them
    /// again.
    ///
    /// This is necessary when events were lost because the event queue overflowed.
    /// The removal of a watched directory may have been among them.
    pub fn forget_all(&mut self) {
        for dir in std::mem::take(&mut self.watched).into_keys() {
            if let Err(error) = self.watcher.unwatch(dir.as_std_path()) {
                tracing::debug!(%dir, %error, "failed to unwatch");
            }
        }
    }

    /// Forgets the directories that `event` removes or renames, and those below them.
    ///
    /// The next [`update`](Self::update) watches them again if they exist.
    /// A watch ends when its directory is deleted, and follows the directory when it is renamed.
    /// Without this call, a directory that is deleted and created again before the next update
    /// would stay unwatched.
    pub fn forget_removed(&mut self, event: &notify::Event) {
        if !matches!(
            event.kind,
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        ) {
            return;
        }
        for path in &event.paths {
            if let Some(path) = Utf8Path::from_path(path) {
                self.forget(path);
            }
        }
    }

    /// Forgets the watches of `path` and of the directories below it.
    ///
    /// The next [`update`](Self::update) watches them again if they exist.
    pub fn forget(&mut self, path: &Utf8Path) {
        let removed: Vec<Utf8PathBuf> = self
            .watched
            .keys()
            .filter(|dir| dir.starts_with(path))
            .cloned()
            .collect();
        for dir in removed {
            self.watched.remove(&dir);
            if let Err(error) = self.watcher.unwatch(dir.as_std_path()) {
                tracing::debug!(%dir, %error, "failed to unwatch");
            }
        }
    }

    /// Watches exactly `targets`.
    ///
    /// If [`WatchUpdate::added`] is set, the caller has to scan the directories again.
    /// A file that was created in a newly watched directory before its watch started is never
    /// reported.
    pub fn update(&mut self, targets: &WatchTargets) -> WatchUpdate {
        let removed: Vec<Utf8PathBuf> = self
            .watched
            .iter()
            .filter(|&(dir, recursive)| targets.get(dir) != Some(recursive))
            .map(|(dir, _)| dir.clone())
            .collect();
        for dir in removed {
            self.watched.remove(&dir);
            if let Err(error) = self.watcher.unwatch(dir.as_std_path()) {
                // The directory may have been deleted, which ends its watch anyway.
                tracing::debug!(%dir, %error, "failed to unwatch");
            }
        }
        let mut update = WatchUpdate::default();
        for (dir, &recursive) in targets {
            if self.watched.contains_key(dir) {
                continue;
            }
            let mode = if recursive {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            match self.watcher.watch(dir.as_std_path(), mode) {
                Ok(()) => {
                    self.watched.insert(dir.clone(), recursive);
                    update.added = true;
                },
                Err(error) => update.errors.push((dir.clone(), error)),
            }
        }
        update
    }
}

/// The outcome of [`DirectoryWatcher::update`].
#[derive(Debug, Default)]
pub struct WatchUpdate {
    /// Whether a directory is newly watched, or its watch switched between recursive and
    /// non-recursive.
    pub added: bool,
    /// The directories that can't be watched.
    pub errors: Vec<(Utf8PathBuf, notify::Error)>,
}

#[cfg(test)]
mod tests {
    use notify::event::AccessKind;
    use notify::event::CreateKind;
    use notify::event::DataChange;
    use notify::event::RemoveKind;
    use notify::event::RenameMode;

    use super::*;
    use crate::spec::IncludeDir;
    use crate::test_support::TempRoot as Temp;

    fn mkdir(temp: &Temp, rel_path: &str) {
        fs::create_dir_all(temp.root.join(rel_path)).unwrap();
    }

    fn targets(temp: &Temp, patterns: &[&str]) -> Vec<(String, bool)> {
        let root = &temp.root;
        let mut spec = ProjectSpec::new();
        spec.add_library("lib", patterns.iter().copied());
        let config = root.join("risim-config.toml");
        watch_targets(root, &root.join("risim-out"), Some(&config), &spec)
            .into_iter()
            .map(|(dir, recursive)| {
                let relative = dir.strip_prefix(root).unwrap().to_string();
                (relative, recursive)
            })
            .collect()
    }

    fn owned(targets: &[(&str, bool)]) -> Vec<(String, bool)> {
        targets
            .iter()
            .map(|&(dir, recursive)| (dir.to_owned(), recursive))
            .collect()
    }

    #[test]
    fn targets_follow_the_pattern_bases() {
        let temp = Temp::new();
        mkdir(&temp, "src/sub");
        mkdir(&temp, "tb");
        assert_eq!(
            targets(
                &temp,
                &["src/*.vhd", "src/sub/**/*.vhd", "tb/*/x.vhd", "tb/top.vhd"]
            ),
            owned(&[("", false), ("src", false), ("src/sub", true), ("tb", true)])
        );
        // A recursive watch wins over a non-recursive one of the same directory.
        assert_eq!(
            targets(&temp, &["src/*.vhd", "src/**/*.vhd"]),
            owned(&[("", false), ("src", true)])
        );
    }

    #[test]
    fn include_directories_are_watched_recursively() {
        let temp = Temp::new();
        mkdir(&temp, "src");
        mkdir(&temp, "inc/sub");
        mkdir(&temp, "lib_inc");
        let mut spec = ProjectSpec::new();
        spec.options.include_dirs = Some(vec![IncludeDir::new("inc"), IncludeDir::new("gone/x")]);
        spec.add_library("lib", ["src/*.vhd"]);
        let LibrarySpec::Sources { options, .. } = &mut spec.libraries[0] else {
            unreachable!();
        };
        options.include_dirs = Some(vec![IncludeDir::new("./lib_inc")]);
        let watched: Vec<_> = watch_targets(&temp.root, &temp.root.join("risim-out"), None, &spec)
            .into_iter()
            .map(|(dir, recursive)| (dir.strip_prefix(&temp.root).unwrap().to_string(), recursive))
            .collect();
        assert_eq!(
            watched,
            owned(&[
                ("", false),
                ("inc", true),
                ("lib_inc", true),
                ("src", false)
            ])
        );
    }

    #[test]
    fn missing_bases_watch_their_closest_ancestor() {
        let temp = Temp::new();
        mkdir(&temp, "a");
        assert_eq!(
            targets(&temp, &["a/b/c/**/*.vhd", "x/top.vhd"]),
            owned(&[("", false), ("a", false)])
        );
    }

    #[test]
    fn ancestors_up_to_the_root_are_watched() {
        let temp = Temp::new();
        mkdir(&temp, "tb");
        let mut spec = ProjectSpec::new();
        spec.add_library("lib", ["tb/*.vhd"]);
        let watched: Vec<_> = watch_targets(&temp.root, &temp.root.join("risim-out"), None, &spec)
            .into_iter()
            .map(|(dir, recursive)| (dir.strip_prefix(&temp.root).unwrap().to_string(), recursive))
            .collect();
        // The workspace root stays watched when `tb` is deleted and recreated.
        assert_eq!(watched, owned(&[("", false), ("tb", false)]));
    }

    #[test]
    fn directories_inside_a_recursive_watch_are_left_out() {
        let temp = Temp::new();
        mkdir(&temp, "src/a/b");
        assert_eq!(
            targets(&temp, &["src/**/*.vhd", "src/a/b/*.vhd"]),
            owned(&[("", false), ("src", true)])
        );
    }

    #[test]
    fn recursive_watches_skip_the_output_and_git_directories() {
        let temp = Temp::new();
        mkdir(&temp, "risim-out/libraries/lib");
        mkdir(&temp, ".git/objects");
        mkdir(&temp, "src/deep");
        mkdir(&temp, "tb");
        // `risim-out/` itself is watched non-recursively, so that its removal is noticed.
        assert_eq!(
            targets(&temp, &["**/*.vhd"]),
            owned(&[
                ("", false),
                ("risim-out", false),
                ("src", true),
                ("tb", true)
            ])
        );
        assert_eq!(
            targets(&temp, &["risim-out/**/*.vhd"]),
            owned(&[("", false), ("risim-out", false)])
        );
    }

    fn event(kind: EventKind, paths: &[&Utf8Path]) -> notify::Event {
        let mut event = notify::Event::new(kind);
        for path in paths {
            event = event.add_path(path.as_std_path().to_owned());
        }
        event
    }

    #[test]
    fn classifies_events() {
        let temp = Temp::new();
        let config = temp.write("risim-config.toml", "");
        let source = temp.write("src/a.vhd", "");
        let header = temp.write("inc/defs.SVH", "");
        let swap = temp.write("src/.a.vhd.swp", "");
        let output = temp.write("risim-out/state.json", "");
        let git = temp.write(".git/index", "");
        let deleted = temp.root.join("src/gone");
        let excluded = temp.root.join("risim-out");
        let modify = EventKind::Modify(ModifyKind::Any);
        let classify =
            |kind, paths: &[&Utf8Path]| classify(&event(kind, paths), Some(&config), &excluded);

        assert_eq!(classify(modify, &[&source]), Some(Change::Sources));
        assert_eq!(classify(modify, &[&header]), Some(Change::Sources));
        assert_eq!(classify(modify, &[&source, &config]), Some(Change::Config));
        assert_eq!(
            classify(EventKind::Create(CreateKind::Folder), &[&deleted]),
            Some(Change::Sources)
        );
        assert_eq!(classify(modify, &[&swap]), None);
        assert_eq!(classify(modify, &[&output]), None);
        assert_eq!(classify(modify, &[&git]), None);
        assert_eq!(
            classify(EventKind::Access(AccessKind::Any), &[&source]),
            None
        );

        // Only `.git` directories inside the workspace are ignored.
        let nested_root = temp.root.join(".git/worktree");
        let nested_source = temp.write(".git/worktree/src/a.vhd", "");
        assert_eq!(
            super::classify(
                &event(modify, &[&nested_source]),
                None,
                &nested_root.join("risim-out")
            ),
            Some(Change::Sources)
        );
    }

    #[test]
    fn spots_events_that_may_remove_the_output() {
        let temp = Temp::new();
        let output = temp.root.join("risim-out");
        let lock = output.join(".lock");
        let builtins = output.join("builtins");
        let state = output.join("state.json");
        let source = temp.root.join("src/a.vhd");
        let removes = |kind, paths: &[&Utf8Path]| may_remove_output(&event(kind, paths), &output);
        let remove = EventKind::Remove(RemoveKind::Any);
        let rename = EventKind::Modify(ModifyKind::Name(RenameMode::Both));

        assert!(removes(remove, &[&output]));
        assert!(removes(remove, &[&lock]));
        assert!(removes(remove, &[&builtins]));
        assert!(removes(rename, &[&output, &temp.root.join("old")]));
        assert!(removes(rename, &[&temp.root.join("new"), &output]));
        assert!(removes(EventKind::Any, &[&lock]));
        assert!(!removes(EventKind::Other, &[]));
        assert!(may_remove_output(
            &notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan),
            &output
        ));

        assert!(!removes(remove, &[&state]));
        assert!(!removes(remove, &[&builtins.join("0123")]));
        assert!(!removes(remove, &[&source]));
        assert!(!removes(EventKind::Create(CreateKind::File), &[&lock]));
        assert!(!removes(
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            &[&lock]
        ));

        let removes_from =
            |kind, paths: &[&Utf8Path]| removes_from_output(&event(kind, paths), &output);
        assert!(removes_from(remove, &[&output]));
        assert!(removes_from(remove, &[&state]));
        assert!(!removes_from(remove, &[&builtins.join("0123")]));
        assert!(!removes_from(remove, &[&source]));
        // The workspace itself causes such events when it saves files.
        assert!(!removes_from(EventKind::Create(CreateKind::File), &[&lock]));
        assert!(!removes_from(
            rename,
            &[&output.join(".state.json.tmp-1-2"), &state]
        ));
        assert!(!removes_from(
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            &[&state]
        ));
    }

    #[test]
    fn debouncer_waits_for_quiet_but_not_forever() {
        let start = Instant::now();
        let mut debouncer = Debouncer::default();
        assert_eq!(debouncer.deadline(), None);
        debouncer.add(Change::Sources, start);
        assert_eq!(debouncer.deadline(), Some(start + DEBOUNCE));
        let later = start + Duration::from_millis(150);
        debouncer.add(Change::Config, later);
        debouncer.add(Change::Sources, later);
        assert_eq!(debouncer.deadline(), Some(later + DEBOUNCE));
        debouncer.add(Change::Sources, start + MAX_DELAY);
        assert_eq!(debouncer.deadline(), Some(start + MAX_DELAY));
        assert_eq!(debouncer.take(), Some(Change::Config));
        assert_eq!(debouncer.deadline(), None);
        assert_eq!(debouncer.take(), None);
    }

    /// Returns whether an event of a kind that `kind` accepts reports `path` within a second.
    ///
    /// It passes all events to `forget_removed`, as the workspace does.
    async fn reported(
        watcher: &mut DirectoryWatcher,
        events: &mut mpsc::UnboundedReceiver<notify::Result<notify::Event>>,
        kind: fn(&EventKind) -> bool,
        path: &Utf8Path,
    ) -> bool {
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let event = events
                    .recv()
                    .await
                    .expect("the watcher stays open")
                    .expect("a watch event");
                watcher.forget_removed(&event);
                if kind(&event.kind) && event.paths.iter().any(|reported| reported == path) {
                    return;
                }
            }
        })
        .await
        .is_ok()
    }

    #[test]
    fn directory_recreated_during_a_reload_is_watched_again() {
        let temp = Temp::new();
        mkdir(&temp, "tb");
        let tb = temp.root.join("tb");
        let mut spec = ProjectSpec::new();
        spec.add_library("lib", ["tb/*.vhd"]);
        let current_targets =
            || watch_targets(&temp.root, &temp.root.join("risim-out"), None, &spec);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (sender, mut events) = mpsc::unbounded_channel();
            let mut watcher = DirectoryWatcher::new(sender).unwrap();
            let initial = watcher.update(&current_targets());
            assert!(initial.errors.is_empty() && initial.added);
            let unchanged = watcher.update(&current_targets());
            assert!(
                unchanged.errors.is_empty() && !unchanged.added,
                "nothing new to watch"
            );

            let removed = |kind: &EventKind| matches!(kind, EventKind::Remove(_));
            let created = |kind: &EventKind| matches!(kind, EventKind::Create(_));
            fs::remove_dir_all(&tb).unwrap();
            assert!(
                reported(&mut watcher, &mut events, removed, &tb).await,
                "the deletion"
            );
            // A reload computes its targets while `tb` is missing.
            // `tb` is created again before the reload updates the watches.
            let reload_targets = current_targets();
            mkdir(&temp, "tb");
            assert!(watcher.update(&reload_targets).errors.is_empty());
            assert!(
                reported(&mut watcher, &mut events, created, &tb).await,
                "the recreation triggers the next reload"
            );

            let rewatched = watcher.update(&current_targets());
            assert!(
                rewatched.errors.is_empty() && rewatched.added,
                "the recreated directory is watched again and must be scanned"
            );
            let file = temp.write("tb/new.vhd", "");
            assert!(
                reported(&mut watcher, &mut events, created, &file).await,
                "a file in the recreated directory"
            );
        });
    }
}
