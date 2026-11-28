//! Scans source folders and resolves .gitignore-excluded files.
//!
//! The scanner answers one question: "which files under this target folder
//! does Git consider *ignored*, and which of those should be backed up?"
//! It never copies anything; the planner consumes [`ScanResult`].
//!
//! The target folder may be a repository or any folder holding
//! repositories, at any depth and also inside each other. [`scan`] finds
//! them (`target.rs`) and scans each one with its own rules (`walk.rs`);
//! paths in the result are relative to the target folder. Everything below
//! describes the scan of one repository.
//!
//! See `docs/spec.md` ch.3, ch.7 and 11.2 / 11.8 / 11.16 / 11.18.
//!
//! # Inverted matching
//!
//! A normal `ignore::WalkBuilder` *skips* ignored paths. We need the
//! opposite, so we do our own top-down walk (see `walk.rs`) and evaluate
//! `ignore::gitignore::Gitignore` matchers ourselves, following the same
//! algorithm Git uses in `dir.c`:
//!
//! 1. For each entry of a non-ignored directory, ask the per-directory
//!    `.gitignore` matchers from the deepest directory to the root; the first
//!    one with an opinion (ignore or `!` whitelist) wins, and inside one file
//!    the last matching line wins. If none has an opinion, consult
//!    `$GIT_DIR/info/exclude`, then the global excludes file
//!    (`core.excludesFile`). This is Git's precedence order.
//! 2. When a directory is ignored, Git never descends into it, so nothing
//!    inside can be re-included (a `!` line, or a `.gitignore` inside it, has
//!    no effect). We therefore take the whole subtree without further ignore
//!    matching.
//! 3. A non-ignored directory is descended and its own `.gitignore` (if a
//!    regular file, not a symlink, like Git >= 2.32) is pushed on the stack.
//! 4. `.git` entries are never candidates (compared case-insensitively only
//!    when `core.ignorecase` is on, like Git's `fspathcmp`). A sub-directory
//!    whose `.git` is a real repository (Git's `is_nonbare_repository_dir`:
//!    `objects/`, `refs/` and a valid `HEAD`, directly or via a gitfile) is a
//!    nested repository / submodule and is not entered by this repository's
//!    walk (it is scanned as a repository of its own); an invalid `.git` is
//!    reported as a warning and the folder is walked normally, as Git does.
//! 5. Patterns are translated to globset syntax with Git's wildmatch rules
//!    (literal braces, backslash escapes in brackets, see `patterns.rs`).
//! 6. Names are matched as raw Unicode, as Git does outside macOS; on macOS
//!    they are precomposed to NFC first (`core.precomposeUnicode`). Output
//!    paths are always NFC (11.8); two names with the same NFC form are
//!    reported as `NameCollision`.
//!
//! Backup exclusions (presets, custom patterns, size limit, the reserved
//! `.gitignored-backup/` name, links) are applied only *after* a path is known
//! to be ignored, so they can only remove items from the ignored set. Their
//! patterns are matched against the path relative to the *target* folder.

mod git;
mod matcher;
mod patterns;
mod target;
mod target_matcher;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_target;
mod walk;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use matcher::{PathClass, PathMatcher};
pub use patterns::{DEFAULT_SECRET_PATTERNS, PresetCategory, preset_patterns};
pub use target::{
    CHECK_BUDGET, CHECK_MAX_ENTRIES, Discovered, FoundRepo, discover_repos, enclosing_repository,
};
pub use target_matcher::{Rediscovery, RepoSet, TargetMatcher};

/// Name of the metadata folder the app keeps at the destination root.
/// A folder with this name directly under the source root is never backed up.
pub const RESERVED_DIR_NAME: &str = ".gitignored-backup";

/// Where the global excludes file (`core.excludesFile`) comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "mode", content = "path", rename_all = "snake_case")]
pub enum GlobalExcludes {
    /// Ask `git config --path --get core.excludesFile` when `git` is on PATH;
    /// otherwise read the git config files like the `ignore` crate does.
    /// Falls back to `$XDG_CONFIG_HOME/git/ignore` / `~/.config/git/ignore`.
    #[default]
    Auto,
    /// Use exactly this file (missing file = no patterns, with a warning).
    File(PathBuf),
    /// Do not load global excludes. This is the spec option
    /// "Exclude global-ignore targets from the backup" turned ON: files ignored
    /// only by the global excludes file are then treated as not ignored.
    Disabled,
}

/// Whether gitignore patterns match case-insensitively (Git's `core.ignorecase`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IgnoreCase {
    /// Read `core.ignorecase` (via `git` if available, else the repo's
    /// `config` file). Unset means case-sensitive, as in Git.
    #[default]
    Auto,
    Sensitive,
    Insensitive,
}

/// Per-category toggles of the exclusion presets (ch.7). All ON by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetToggles {
    pub javascript: bool,
    pub python: bool,
    pub rust_java: bool,
    pub other: bool,
}

impl Default for PresetToggles {
    fn default() -> Self {
        Self::all(true)
    }
}

impl PresetToggles {
    pub fn all(on: bool) -> Self {
        Self {
            javascript: on,
            python: on,
            rust_java: on,
            other: on,
        }
    }

    pub fn is_enabled(&self, category: PresetCategory) -> bool {
        match category {
            PresetCategory::JavaScript => self.javascript,
            PresetCategory::Python => self.python,
            PresetCategory::RustJava => self.rust_java,
            PresetCategory::Other => self.other,
        }
    }
}

/// Options of one scan (one backup setting).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ScanOptions {
    pub global_excludes: GlobalExcludes,
    pub ignore_case: IgnoreCase,
    pub presets: PresetToggles,
    /// Extra exclusions in gitignore syntax, relative to the source root.
    pub custom_patterns: Vec<String>,
    /// Files strictly larger than this many bytes are skipped.
    pub max_file_size: Option<u64>,
    /// Extra secret patterns (gitignore syntax) added to
    /// [`DEFAULT_SECRET_PATTERNS`].
    pub extra_secret_patterns: Vec<String>,
}

/// Kind of a backup entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    File,
    /// An ignored directory with no children at all; created empty (11.2).
    EmptyDir,
}

/// One item to back up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanEntry {
    /// Path relative to the root, `/`-separated, each component NFC (11.8).
    pub path: String,
    /// Real path on disk; the copier must read from this. It may differ from
    /// `root.join(path)`: the on-disk name may not be NFC (e.g. NFD on NTFS),
    /// and on Windows it is a verbatim (`\\?\`) path so that long paths and names
    /// with a trailing dot or space work (11.8).
    pub source_path: PathBuf,
    pub kind: EntryKind,
    /// Size in bytes (0 for directories).
    pub size: u64,
    /// Modification time, nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
    /// Looks like a secret (11.16).
    pub is_secret: bool,
}

/// Why an item was not backed up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SkipReason {
    /// Symbolic link, Windows junction or other name-surrogate reparse point:
    /// never followed, never copied. Other reparse points (cloud files,
    /// dedup, ...) are ordinary files/folders and are backed up.
    Link,
    /// Excluded by an exclusion preset.
    Preset {
        category: PresetCategory,
        pattern: String,
    },
    /// Excluded by a custom exclusion pattern.
    CustomPattern { pattern: String },
    /// Larger than the configured size limit.
    TooLarge { size: u64, limit: u64 },
    /// `.gitignored-backup` directly under the source root (ch.3).
    ReservedName,
    /// The item (or directory listing) could not be read.
    Unreadable { message: String },
    /// The file name is not valid Unicode and cannot be stored in the manifest.
    InvalidName,
    /// Another entry has the same NFC path (names differing only in Unicode
    /// normalization). The entry whose on-disk name is NFC is kept, otherwise
    /// the first in `source_path` order.
    NameCollision,
}

/// An item that is ignored by Git (or could not be inspected) but is not
/// backed up. Directories are reported once; their contents are not listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedEntry {
    pub path: String,
    pub is_dir: bool,
    pub reason: SkipReason,
}

/// A nested repository or submodule. It is not entered (11.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NestedRepo {
    pub path: String,
    /// `.git` is a file (submodule or linked worktree) rather than a folder.
    pub git_file: bool,
    /// The directory itself is ignored by the outer repository.
    pub ignored: bool,
}

/// One repository found in the target folder (11.2) and what its scan found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoScan {
    /// Path relative to the target folder, `/`-separated, NFC; `""` is the
    /// target folder itself.
    pub path: String,
    /// On-disk path of the repository folder.
    pub source_path: PathBuf,
    /// `.git` is a file (submodule or linked worktree).
    pub git_file: bool,
    /// A nested repository that the repository holding it ignores.
    #[serde(default)]
    pub ignored: bool,
    pub file_count: u64,
    pub empty_dir_count: u64,
    pub total_size: u64,
    pub secret_count: u64,
    pub skipped_count: u64,
    /// At least one `.gitignore` was read in this repository.
    pub gitignore_found: bool,
    /// Warnings of this repository's scan (included in
    /// [`ScanResult::warnings`]).
    pub warning_count: u64,
    /// The repository could not be scanned at all (its files are missing
    /// from the result; the planner holds its deletions).
    pub error: Option<String>,
}

/// A non-fatal problem (unreadable `.gitignore`, invalid pattern line, ...).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanWarning {
    pub path: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ScanSummary {
    pub file_count: u64,
    pub empty_dir_count: u64,
    /// Total size of `entries` in bytes.
    pub total_size: u64,
    pub secret_count: u64,
    pub skipped_count: u64,
    pub nested_repo_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanResult {
    /// The target folder.
    pub root: PathBuf,
    /// Items to back up, sorted by `path` (relative to the target folder).
    pub entries: Vec<ScanEntry>,
    /// Sorted by `path`.
    pub skipped: Vec<SkippedEntry>,
    /// Repositories found inside another repository (they are scanned too
    /// and also listed in `repos`).
    pub nested_repos: Vec<NestedRepo>,
    pub warnings: Vec<ScanWarning>,
    /// Number of `.gitignore` files that were read (those inside ignored
    /// directories are not read, as in Git).
    pub gitignore_count: u64,
    /// At least one `.gitignore` was found. The planner must not delete
    /// anything when this is false (11.6).
    pub gitignore_found: bool,
    /// The global excludes file that was actually loaded, if any.
    pub global_excludes_file: Option<PathBuf>,
    /// Whether patterns were matched case-insensitively (in the first
    /// repository).
    pub ignore_case: bool,
    pub summary: ScanSummary,
    /// Every repository found, sorted by path. Empty: the target folder
    /// holds no repository (a run fails, nothing is deleted; 11.6).
    #[serde(default)]
    pub repos: Vec<RepoScan>,
}

impl ScanResult {
    /// Warnings that belong to no repository (found while searching the
    /// target folder for repositories, e.g. an invalid `.git`).
    pub fn target_warning_count(&self) -> usize {
        let in_repos: u64 = self.repos.iter().map(|r| r.warning_count).sum();
        self.warnings
            .len()
            .saturating_sub(usize::try_from(in_repos).unwrap_or(usize::MAX))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    #[error("folder not found: {0}")]
    RootNotFound(PathBuf),
    #[error("not a folder: {0}")]
    RootNotADirectory(PathBuf),
    #[error("not the root of a Git repository (no .git folder or file): {0}")]
    NotARepoRoot(PathBuf),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid pattern {pattern:?}: {message}")]
    InvalidPattern { pattern: String, message: String },
}

/// Checks that `root` is the root of a Git repository (it has a `.git`
/// folder or file), as [`PathMatcher::new`] needs.
pub fn validate_root(root: &Path) -> Result<(), ScanError> {
    git::RepoInfo::discover(root).map(|_| ())
}

/// Whether the target folder holds at least one Git repository (itself or
/// any folder below it), found the way [`scan`] finds them but without
/// scanning any repository. Errors: the folder is missing, not a folder, or
/// an exclusion pattern is invalid.
///
/// The walk is limited to [`CHECK_BUDGET`] and [`CHECK_MAX_ENTRIES`];
/// `Ok(None)` means the budget ran out first (not checked yet).
pub fn has_repository(root: &Path, options: &ScanOptions) -> Result<Option<bool>, ScanError> {
    target::has_repository(root, options)
}

/// Checks that every line parses as a gitignore pattern.
pub fn validate_patterns(patterns: &[String]) -> Result<(), ScanError> {
    patterns::build_strict(patterns.iter().map(String::as_str), false).map(|_| ())
}

/// Scans the target folder `root`: finds every repository in it and returns
/// the ignored files to back up, paths relative to `root`. A target that
/// holds no repository is not an error (`repos` is empty).
pub fn scan(root: &Path, options: &ScanOptions) -> Result<ScanResult, ScanError> {
    target::scan_target(root, options)
}

/// The secret patterns of 11.16 (plus extra ones), matched like the scan
/// does: case-insensitively, against a `/`-separated relative path.
pub struct SecretMatcher(patterns::Patterns);

impl SecretMatcher {
    pub fn new(extra_patterns: &[String]) -> Result<Self, ScanError> {
        patterns::build_strict(
            DEFAULT_SECRET_PATTERNS
                .iter()
                .copied()
                .chain(extra_patterns.iter().map(String::as_str)),
            true,
        )
        .map(Self)
    }

    pub fn is_secret(&self, path: &str) -> bool {
        matches!(
            self.0.gi.matched(Path::new(path), false),
            ignore::Match::Ignore(_)
        )
    }
}
