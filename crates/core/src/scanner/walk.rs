//! The directory walk with inverted (Git-exact) ignore matching.
//!
//! Why our own walk instead of `ignore::WalkBuilder`: the builder exists to
//! *skip* ignored paths, while we must *collect* them, keep descending
//! non-ignored directories to find nested `.gitignore` files, and stop
//! matching once a directory is ignored. A plain depth-first walk with an
//! explicit stack of per-directory matchers expresses Git's algorithm
//! directly (see the module docs in `mod.rs`).
//!
//! The walk is sequential. 11.18 suggests the parallel walker, but a
//! sequential `read_dir` + `symlink_metadata` walk is well within the budget
//! (measured: ~1.9s for 100k files / 10k ignored, release build, Windows 11
//! SSD, warm cache; target is 10s), and it keeps ordering deterministic and
//! the ignore precedence trivially correct. It can be parallelised per
//! top-level directory later if needed.

use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use ignore::Match;
use ignore::gitignore::Gitignore;
use unicode_normalization::{UnicodeNormalization, is_nfc};

use super::git::{self, RepoInfo};
use super::patterns::{self, DEFAULT_SECRET_PATTERNS, Patterns, PresetCategory, preset_patterns};
use super::{
    EntryKind, GlobalExcludes, IgnoreCase, NestedRepo, RESERVED_DIR_NAME, ScanEntry, ScanError,
    ScanOptions, ScanResult, ScanSummary, ScanWarning, SkipReason, SkippedEntry,
};

/// The scan of one repository plus the on-disk paths of the nested
/// repositories it found (same order as `result.nested_repos`).
pub(crate) struct RepoWalk {
    pub result: ScanResult,
    pub nested_abs: Vec<PathBuf>,
}

/// Scans the repository at `root`. `prefix` is the repository's path below
/// the target folder (NFC, `""` for the target itself): the backup
/// exclusions (presets, custom patterns) are matched against the
/// target-relative path, and the reserved `.gitignored-backup` name applies
/// only directly under the target folder. Output paths are relative to
/// `root`.
pub(crate) fn run(root: &Path, opts: &ScanOptions, prefix: &str) -> Result<RepoWalk, ScanError> {
    let repo = RepoInfo::discover(root)?;
    let mut warnings: Vec<ScanWarning> = repo
        .warnings
        .iter()
        .map(|m| ScanWarning {
            path: None,
            message: m.clone(),
        })
        .collect();

    let ignore_case = match opts.ignore_case {
        IgnoreCase::Auto => git::auto_ignore_case(root, &repo),
        IgnoreCase::Sensitive => false,
        IgnoreCase::Insensitive => true,
    };
    let precompose = git::auto_precompose_unicode(root, &repo);

    // Backup-side matchers. Invalid user patterns are hard errors so that the
    // settings screen can report them.
    let custom =
        patterns::build_strict(opts.custom_patterns.iter().map(String::as_str), ignore_case)?;
    let mut presets = Vec::new();
    for category in PresetCategory::ALL {
        if opts.presets.is_enabled(category) {
            let gi =
                patterns::build_strict(preset_patterns(category).iter().copied(), ignore_case)?;
            presets.push((category, gi));
        }
    }
    // Secret detection errs on the side of warning: always case-insensitive.
    let secrets = patterns::build_strict(
        DEFAULT_SECRET_PATTERNS
            .iter()
            .copied()
            .chain(opts.extra_secret_patterns.iter().map(String::as_str)),
        true,
    )?;

    // Git-side matchers below the per-directory .gitignore files.
    let load = |path: &Path, warnings: &mut Vec<ScanWarning>| {
        let (gi, errs) = patterns::build_from_file(path, ignore_case);
        warnings.extend(errs.into_iter().map(|message| ScanWarning {
            path: Some(path.display().to_string()),
            message,
        }));
        gi
    };
    let info_exclude = repo
        .info_exclude()
        .filter(|p| p.is_file())
        .and_then(|p| load(&p, &mut warnings));

    let global_path = match &opts.global_excludes {
        GlobalExcludes::Auto => git::auto_excludes_file(root),
        GlobalExcludes::File(p) => {
            if !p.is_file() {
                warnings.push(ScanWarning {
                    path: Some(p.display().to_string()),
                    message: "global excludes file not found".into(),
                });
            }
            Some(p.clone())
        }
        GlobalExcludes::Disabled => None,
    }
    .filter(|p| p.is_file());
    let global = global_path.as_deref().and_then(|p| load(p, &mut warnings));

    let mut w = Walker {
        opts,
        prefix: if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}/")
        },
        case_insensitive: ignore_case,
        precompose,
        info_exclude,
        global,
        presets,
        custom,
        secrets,
        stack: Vec::new(),
        entries: Vec::new(),
        skipped: Vec::new(),
        nested: Vec::new(),
        warnings,
        gitignore_count: 0,
    };
    let top = walk_root(root);
    match fs::symlink_metadata(&top) {
        Ok(md) => w.walk_tracked(&Child {
            abs: top,
            key: String::new(),
            path: String::new(),
            md,
        }),
        Err(source) => {
            return Err(ScanError::Io {
                path: root.to_path_buf(),
                source,
            });
        }
    }

    let Walker {
        mut entries,
        mut skipped,
        mut nested,
        mut warnings,
        gitignore_count,
        ..
    } = w;
    resolve_collisions(&mut entries, &mut skipped, &mut warnings);
    skipped.sort_by(|a, b| a.path.cmp(&b.path));
    nested.sort_by(|a, b| a.0.path.cmp(&b.0.path));
    let (nested, nested_abs): (Vec<NestedRepo>, Vec<PathBuf>) = nested.into_iter().unzip();

    let summary = ScanSummary {
        file_count: entries.iter().filter(|e| e.kind == EntryKind::File).count() as u64,
        empty_dir_count: entries
            .iter()
            .filter(|e| e.kind == EntryKind::EmptyDir)
            .count() as u64,
        total_size: entries.iter().map(|e| e.size).sum(),
        secret_count: entries.iter().filter(|e| e.is_secret).count() as u64,
        skipped_count: skipped.len() as u64,
        nested_repo_count: nested.len() as u64,
    };

    let result = ScanResult {
        root: root.to_path_buf(),
        entries,
        skipped,
        nested_repos: nested,
        warnings,
        gitignore_count,
        gitignore_found: gitignore_count > 0,
        global_excludes_file: global_path,
        ignore_case,
        summary,
        repos: Vec::new(),
    };
    Ok(RepoWalk { result, nested_abs })
}

/// One `.gitignore` on the current path from the root.
struct Level {
    /// Byte length of `"<dir rel path>/"` (0 for the root); stripping it from
    /// a descendant's rel path yields the path relative to this `.gitignore`.
    prefix_len: usize,
    gi: Gitignore,
}

pub(super) enum Kind {
    /// Symlink, junction, or any other name-surrogate reparse point.
    Link,
    Dir,
    File,
    /// FIFO, socket, device...
    Other,
}

/// Classifies an entry from its `symlink_metadata`.
///
/// On Windows, std reads the reparse tag (`FileAttributeTagInfo` /
/// `dwReserved0`) and `FileType::is_symlink()` is true exactly when the entry
/// is a reparse point whose tag has the name-surrogate bit (0x20000000) set:
/// `IO_REPARSE_TAG_SYMLINK`, `IO_REPARSE_TAG_MOUNT_POINT` (junctions),
/// `IO_REPARSE_TAG_LX_SYMLINK`, `IO_REPARSE_TAG_AF_UNIX`, ... Those are links
/// and are never followed or copied. Every other reparse point (cloud files of
/// OneDrive / Dropbox / Google Drive, dedup, WCI, ...) is not a name
/// surrogate, so `is_dir()` / `is_file()` report its real type and it is
/// treated as a normal file or folder; reading it may hydrate a cloud
/// placeholder, which is acceptable. So no extra FFI is needed.
pub(super) fn kind_of(md: &Metadata) -> Kind {
    let ft = md.file_type();
    if ft.is_symlink() {
        return Kind::Link;
    }
    if ft.is_dir() {
        Kind::Dir
    } else if ft.is_file() {
        Kind::File
    } else {
        Kind::Other
    }
}

/// The path we walk from. On Windows this is a verbatim (`\\?\`) path, so
/// that names are passed to the file system unchanged: without it Win32
/// strips trailing dots and spaces (`"sp "` would open `"sp"`) and paths are
/// limited to 260 characters (11.8).
pub(super) fn walk_root(root: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let abs = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
        let Some(Component::Prefix(prefix)) = abs.components().next() else {
            return abs;
        };
        match prefix.kind() {
            Prefix::Disk(_) => {
                let mut s = std::ffi::OsString::from(r"\\?\");
                s.push(abs.as_os_str());
                PathBuf::from(s)
            }
            Prefix::UNC(..) => match abs.to_str().and_then(|s| s.strip_prefix(r"\\")) {
                Some(rest) => PathBuf::from(format!(r"\\?\UNC\{rest}")),
                None => abs,
            },
            _ => abs,
        }
    }
    #[cfg(not(windows))]
    {
        root.to_path_buf()
    }
}

/// The inverse of [`walk_root`]: a plain path for verbatim (`\\?\`) disk
/// and UNC paths. Git and relative `gitdir:` lines need a normal path (`..`
/// is not resolved in a verbatim path). Other paths are returned unchanged.
pub(crate) fn plain_path(p: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(s) = p.to_str() {
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\")
            && rest.as_bytes().get(1) == Some(&b':')
        {
            return PathBuf::from(rest);
        }
    }
    p.to_path_buf()
}

struct Child {
    /// Real path on disk (verbatim on Windows).
    abs: PathBuf,
    /// Path used for pattern matching: the raw name, as Git matches it
    /// (precomposed to NFC only where Git does so, see `precompose`).
    key: String,
    /// Output path: NFC (11.8).
    path: String,
    md: Metadata,
}

struct Walker<'a> {
    opts: &'a ScanOptions,
    /// `"<repo path below the target>/"`, or empty for the target itself.
    prefix: String,
    case_insensitive: bool,
    precompose: bool,
    info_exclude: Option<Gitignore>,
    global: Option<Gitignore>,
    presets: Vec<(PresetCategory, Patterns)>,
    custom: Patterns,
    secrets: Patterns,
    stack: Vec<Level>,
    entries: Vec<ScanEntry>,
    skipped: Vec<SkippedEntry>,
    nested: Vec<(NestedRepo, PathBuf)>,
    warnings: Vec<ScanWarning>,
    gitignore_count: u64,
}

pub(super) fn join_rel(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

pub(super) fn nfc(s: &str) -> String {
    if is_nfc(s) {
        s.to_string()
    } else {
        s.nfc().collect()
    }
}

fn mtime_ns(md: &Metadata) -> std::io::Result<i64> {
    let t = md.modified()?;
    Ok(match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => i64::try_from(e.duration().as_nanos()).map_or(i64::MIN, |n| -n),
    })
}

/// Keeps the first entry of each output path and reports the others: two
/// names that differ only in Unicode normalization map to the same NFC path.
fn resolve_collisions(
    entries: &mut Vec<ScanEntry>,
    skipped: &mut Vec<SkippedEntry>,
    warnings: &mut Vec<ScanWarning>,
) {
    // Among equal paths, prefer the entry whose on-disk name is already NFC,
    // then the smaller source path (deterministic).
    let not_nfc = |e: &ScanEntry| !is_nfc(&e.source_path.to_string_lossy());
    entries.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| not_nfc(a).cmp(&not_nfc(b)))
            .then_with(|| a.source_path.cmp(&b.source_path))
    });
    let mut kept: Vec<ScanEntry> = Vec::with_capacity(entries.len());
    for e in entries.drain(..) {
        match kept.last() {
            Some(prev) if prev.path == e.path => {
                warnings.push(ScanWarning {
                    path: Some(e.path.clone()),
                    message: format!(
                        "{} and {} have the same name after Unicode normalization; only the first is backed up",
                        prev.source_path.display(),
                        e.source_path.display()
                    ),
                });
                skipped.push(SkippedEntry {
                    path: e.path,
                    is_dir: e.kind == EntryKind::EmptyDir,
                    reason: SkipReason::NameCollision,
                });
            }
            _ => kept.push(e),
        }
    }
    *entries = kept;
}

impl Walker<'_> {
    fn skip(&mut self, path: &str, is_dir: bool, reason: SkipReason) {
        self.skipped.push(SkippedEntry {
            path: path.to_string(),
            is_dir,
            reason,
        });
    }

    fn unreadable(&mut self, path: &str, is_dir: bool, e: &std::io::Error) {
        self.skip(
            path,
            is_dir,
            SkipReason::Unreadable {
                message: e.to_string(),
            },
        );
    }

    /// Lists a directory. Returns the children (without `.git` and invalid
    /// names) and whether the directory had no entries at all.
    fn list_dir(&mut self, dir: &Child) -> Option<(Vec<Child>, bool)> {
        let rd = match fs::read_dir(&dir.abs) {
            Ok(rd) => rd,
            Err(e) => {
                self.unreadable(&dir.path, true, &e);
                return None;
            }
        };
        let mut raw = 0usize;
        let mut children = Vec::new();
        for ent in rd {
            raw += 1;
            let ent = match ent {
                Ok(ent) => ent,
                Err(e) => {
                    // The iterator may keep failing (e.g. on Windows); stop
                    // reading this directory after the first error.
                    self.unreadable(&dir.path, true, &e);
                    break;
                }
            };
            let name = ent.file_name();
            if git::is_dot_git(&name, self.case_insensitive) {
                continue;
            }
            let child_abs = ent.path();
            let Some(name) = name.to_str() else {
                let lossy = join_rel(&dir.path, &name.to_string_lossy());
                self.skip(&lossy, false, SkipReason::InvalidName);
                continue;
            };
            let out_name = nfc(name);
            let key_name = if self.precompose { &out_name } else { name };
            let key = join_rel(&dir.key, key_name);
            let path = join_rel(&dir.path, &out_name);
            // `abs` is verbatim on Windows, so this does not go through Win32
            // name normalization and returns the entry's own metadata
            // (including the reparse tag), with an exact size.
            match fs::symlink_metadata(&child_abs) {
                Ok(md) => children.push(Child {
                    abs: child_abs,
                    key,
                    path,
                    md,
                }),
                Err(e) => self.unreadable(&path, false, &e),
            }
        }
        children.sort_by(|a, b| a.key.cmp(&b.key));
        Some((children, raw == 0))
    }

    /// Git's verdict for `key` (a path whose parent directories are all
    /// known not to be ignored).
    fn is_ignored(&self, key: &str, is_dir: bool) -> bool {
        // Deeper .gitignore files take precedence over shallower ones.
        for level in self.stack.iter().rev() {
            match level
                .gi
                .matched(Path::new(&key[level.prefix_len..]), is_dir)
            {
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
                Match::None => {}
            }
        }
        // Then $GIT_DIR/info/exclude, then core.excludesFile.
        for gi in [&self.info_exclude, &self.global].into_iter().flatten() {
            match gi.matched(Path::new(key), is_dir) {
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
                Match::None => {}
            }
        }
        false
    }

    /// Backup exclusions for an ignored path. `check_parents` is needed at the
    /// top of an ignored subtree, whose ancestors (not ignored) were never
    /// checked against the exclusion patterns; below that, ancestors were
    /// already checked on the way down.
    fn excluded(&self, key: &str, is_dir: bool, check_parents: bool) -> Option<SkipReason> {
        // Exclusions are relative to the target folder (the repository may
        // be below it).
        let full;
        let key = if self.prefix.is_empty() {
            key
        } else {
            full = format!("{}{key}", self.prefix);
            &full
        };
        let path = Path::new(key);
        let check = |p: &Patterns| -> Option<String> {
            let m = if check_parents {
                p.gi.matched_path_or_any_parents(path, is_dir)
            } else {
                p.gi.matched(path, is_dir)
            };
            match m {
                Match::Ignore(g) => Some(p.original(g)),
                _ => None,
            }
        };
        for (category, p) in &self.presets {
            if let Some(pattern) = check(p) {
                return Some(SkipReason::Preset {
                    category: *category,
                    pattern,
                });
            }
        }
        check(&self.custom).map(|pattern| SkipReason::CustomPattern { pattern })
    }

    /// Nested repository check for a sub-folder. Returns true if the folder
    /// must not be entered.
    fn handle_dot_git(&mut self, c: &Child, ignored: impl FnOnce(&Self) -> bool) -> bool {
        match git::inspect_dot_git(&c.abs) {
            git::DotGit::Absent => false,
            git::DotGit::Repo { git_file } => {
                let ignored = ignored(self);
                self.nested.push((
                    NestedRepo {
                        path: c.path.clone(),
                        git_file,
                        ignored,
                    },
                    c.abs.clone(),
                ));
                true
            }
            git::DotGit::Invalid { reason } => {
                // Git descends into such a folder like any other.
                self.warnings.push(ScanWarning {
                    path: Some(join_rel(&c.path, ".git")),
                    message: format!("not a Git repository ({reason}); scanned as a normal folder"),
                });
                false
            }
        }
    }

    /// Walks a directory that is not ignored.
    fn walk_tracked(&mut self, dir: &Child) {
        let gitignore = dir.abs.join(".gitignore");
        let mut pushed = false;
        match fs::symlink_metadata(&gitignore) {
            Ok(md) if md.is_file() => {
                self.gitignore_count += 1;
                let (gi, errs) = patterns::build_from_file(&gitignore, self.case_insensitive);
                let shown = join_rel(&dir.path, ".gitignore");
                self.warnings
                    .extend(errs.into_iter().map(|message| ScanWarning {
                        path: Some(shown.clone()),
                        message,
                    }));
                if let Some(gi) = gi {
                    let prefix_len = if dir.key.is_empty() {
                        0
                    } else {
                        dir.key.len() + 1
                    };
                    self.stack.push(Level { prefix_len, gi });
                    pushed = true;
                }
            }
            Ok(md) if md.file_type().is_symlink() => {
                // Git (>= 2.32) refuses to follow a symlinked .gitignore.
                self.warnings.push(ScanWarning {
                    path: Some(join_rel(&dir.path, ".gitignore")),
                    message: "symbolic link .gitignore is not read (same as Git)".into(),
                });
            }
            _ => {}
        }

        if let Some((children, _)) = self.list_dir(dir) {
            for c in children {
                if dir.key.is_empty()
                    && self.prefix.is_empty()
                    && c.path.eq_ignore_ascii_case(RESERVED_DIR_NAME)
                {
                    let is_dir = c.md.is_dir();
                    self.skip(&c.path, is_dir, SkipReason::ReservedName);
                    continue;
                }
                match kind_of(&c.md) {
                    // Git treats a symlink as a non-directory.
                    Kind::Link => {
                        if self.is_ignored(&c.key, false) {
                            self.skip(&c.path, false, SkipReason::Link);
                        }
                    }
                    Kind::Other => {
                        if self.is_ignored(&c.key, false) {
                            self.skip(&c.path, false, not_regular());
                        }
                    }
                    Kind::Dir => {
                        // Nested repositories are not looked for inside the
                        // backup exclusions (11.2): an excluded repository
                        // is skipped whole (Git would not apply the outer
                        // rules inside it either).
                        if let Some(reason) = self.excluded(&c.key, true, true)
                            && matches!(git::inspect_dot_git(&c.abs), git::DotGit::Repo { .. })
                        {
                            self.skip(&c.path, true, reason);
                            continue;
                        }
                        if self.handle_dot_git(&c, |w| w.is_ignored(&c.key, true)) {
                            continue;
                        }
                        if self.is_ignored(&c.key, true) {
                            self.take_ignored(c, true);
                        } else {
                            self.walk_tracked(&c);
                        }
                    }
                    Kind::File => {
                        if self.is_ignored(&c.key, false) {
                            self.take_ignored(c, true);
                        }
                    }
                }
            }
        }

        if pushed {
            self.stack.pop();
        }
    }

    /// Takes an ignored file or directory (and its whole subtree).
    fn take_ignored(&mut self, c: Child, check_parents: bool) {
        let is_dir = c.md.is_dir();
        if let Some(reason) = self.excluded(&c.key, is_dir, check_parents) {
            self.skip(&c.path, is_dir, reason);
            return;
        }
        let mtime = match mtime_ns(&c.md) {
            Ok(t) => t,
            Err(e) => {
                self.unreadable(&c.path, is_dir, &e);
                return;
            }
        };
        if !is_dir {
            let size = c.md.len();
            if let Some(limit) = self.opts.max_file_size
                && size > limit
            {
                self.skip(&c.path, false, SkipReason::TooLarge { size, limit });
                return;
            }
            // Secret patterns, like the exclusions, match the path relative
            // to the target folder.
            let full = format!("{}{}", self.prefix, c.key);
            let is_secret = matches!(
                self.secrets.gi.matched(Path::new(&full), false),
                Match::Ignore(_)
            );
            self.entries.push(ScanEntry {
                path: c.path,
                source_path: c.abs,
                kind: EntryKind::File,
                size,
                mtime_ns: mtime,
                is_secret,
            });
            return;
        }

        let Some((children, empty)) = self.list_dir(&c) else {
            return;
        };
        if empty {
            self.entries.push(ScanEntry {
                path: c.path,
                source_path: c.abs,
                kind: EntryKind::EmptyDir,
                size: 0,
                mtime_ns: mtime,
                is_secret: false,
            });
            return;
        }
        // Inside an ignored directory everything is ignored: no matching.
        for child in children {
            match kind_of(&child.md) {
                Kind::Link => self.skip(&child.path, false, SkipReason::Link),
                Kind::Other => self.skip(&child.path, false, not_regular()),
                Kind::Dir => {
                    // An excluded folder is skipped by `take_ignored`
                    // before any nested repository check (11.2).
                    if self.excluded(&child.key, true, false).is_some()
                        || !self.handle_dot_git(&child, |_| true)
                    {
                        self.take_ignored(child, false);
                    }
                }
                Kind::File => self.take_ignored(child, false),
            }
        }
    }
}

fn not_regular() -> SkipReason {
    SkipReason::Unreadable {
        message: "not a regular file".into(),
    }
}
