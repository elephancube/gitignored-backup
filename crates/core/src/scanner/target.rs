//! Target folders that hold one or more Git repositories (11.2).
//!
//! The target folder of a backup setting may be any folder. [`scan_target`]
//! finds every Git repository inside it, scans each one with its own rules
//! (`walk::run`, root = that repository: its `.gitignore` files,
//! `info/exclude`, `core.ignorecase`, ...) and combines the results, each
//! path prefixed with the repository's path below the target. Files outside
//! every repository are not backed up.
//!
//! # Discovery
//!
//! - The target itself is a repository when it has a `.git` folder or file
//!   (the 1.0 rule, kept so that existing settings behave exactly as
//!   before). Then nothing else is searched outside it: repositories inside
//!   it are found by its own scan.
//! - Otherwise the target is walked like the scanner walks (never following
//!   links or junctions, verbatim paths on Windows). Entry types come from
//!   the directory listing (`DirEntry::file_type`, no extra `stat` per
//!   file). A sub-folder whose listing has a `.git` that is a *valid*
//!   repository (`git::inspect_dot_git`, Git's `is_nonbare_repository_dir`:
//!   a folder, or a gitfile pointing to one) is a repository and is not
//!   walked further by discovery. An invalid `.git` is reported as a warning
//!   and the folder is walked normally (as Git does). `.git` folders are
//!   never entered. Folders matched by the backup exclusions (presets,
//!   custom patterns; e.g. `node_modules/`), the reserved
//!   `.gitignored-backup` folder directly under the target and well-known
//!   system folders at a volume root are not searched. Links and names that
//!   are not valid Unicode are reported as skips.
//! - Inside a repository, the scan already records nested repositories
//!   (`ScanResult::nested_repos`); each of them is scanned in turn as a
//!   repository of its own (no second walk). The outer scan never enters a
//!   nested repository, so every file belongs to exactly one repository.
//!
//! A folder that cannot be listed during discovery is reported as an
//! `Unreadable` skip, so the planner never deletes anything backed up below
//! it (11.6).
//!
//! [`discover_repos`] is the same walk without scanning: it also enters
//! repositories (skipping the excluded folders, where the scan does not
//! look for nested repositories either) and is what the file watcher uses.
//! [`has_repository`] stops at the first repository and has a time and
//! entry budget, for the settings screen.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::git::{self, DotGit};
use super::patterns::{self, Patterns, PresetCategory, preset_patterns};
use super::walk::{self, join_rel, nfc, plain_path, walk_root};
use super::{
    EntryKind, IgnoreCase, NestedRepo, RESERVED_DIR_NAME, RepoScan, ScanError, ScanOptions,
    ScanResult, ScanSummary, ScanWarning, SkipReason, SkippedEntry,
};

/// Budget of [`has_repository`]: the save-time check never blocks long.
pub const CHECK_BUDGET: Duration = Duration::from_secs(2);
/// ... and never lists more than this many entries.
pub const CHECK_MAX_ENTRIES: u64 = 200_000;

/// System folders at a volume root that are never searched (silently).
const SYSTEM_FOLDERS: [&str; 6] = [
    "System Volume Information",
    "$Recycle.Bin",
    "$RECYCLE.BIN",
    ".Trashes",
    ".Spotlight-V100",
    ".fseventsd",
];

/// Whether `name` is a well-known system folder of a volume root.
pub(crate) fn is_system_folder(name: &str) -> bool {
    SYSTEM_FOLDERS.iter().any(|s| s.eq_ignore_ascii_case(name))
}

/// A repository to scan.
struct Pending {
    /// NFC path below the target (`""` = the target itself).
    path: String,
    /// On-disk path (plain, not verbatim).
    abs: PathBuf,
    git_file: bool,
    /// Ignored by the repository that holds it (nested repositories only).
    ignored: bool,
}

/// One repository found by [`discover_repos`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundRepo {
    /// NFC path below the target (`""` = the target itself).
    pub path: String,
    /// On-disk path (plain, not verbatim).
    pub source_path: PathBuf,
    pub git_file: bool,
}

/// Result of [`discover_repos`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Discovered {
    /// Sorted by path.
    pub repos: Vec<FoundRepo>,
    /// The folders walked outside every repository (NFC paths below the
    /// target, `""` excluded): the watcher's "known folders".
    pub outside_dirs: Vec<String>,
}

/// `prefix/rel`, or one of them when the other is empty.
fn join_prefix(prefix: &str, rel: &str) -> String {
    match (prefix.is_empty(), rel.is_empty()) {
        (true, _) => rel.to_string(),
        (_, true) => prefix.to_string(),
        _ => format!("{prefix}/{rel}"),
    }
}

/// Whether `target/.git` exists (folder, file or link): the 1.0 rule for
/// the target folder itself.
fn target_is_repo(target: &Path) -> Option<bool> {
    fs::symlink_metadata(target.join(".git"))
        .ok()
        .map(|md| !md.is_dir())
}

/// The repository that encloses `target` when `target` is not a repository
/// itself but lies inside one (11.2): then only the nested repositories
/// below `target` are backed up, not the enclosing repository's ignored
/// files. `None` when `target` is a repository or no parent folder is one.
pub fn enclosing_repository(target: &Path) -> Option<PathBuf> {
    if target_is_repo(target).is_some() {
        return None;
    }
    let abs = std::path::absolute(target).unwrap_or_else(|_| target.to_path_buf());
    abs.ancestors()
        .skip(1)
        .find(|a| matches!(git::inspect_dot_git(a), DotGit::Repo { .. }))
        .map(Path::to_path_buf)
}

#[derive(Clone, Copy)]
struct Limits {
    deadline: Option<Instant>,
    max_entries: Option<u64>,
}

struct Discovery {
    exclusions: Vec<Patterns>,
    found: Vec<Pending>,
    skipped: Vec<SkippedEntry>,
    warnings: Vec<ScanWarning>,
    /// Keep walking inside the repositories found (to find nested ones).
    enter_repos: bool,
    /// Stop at the first repository.
    first_only: bool,
    limits: Limits,
    entries: u64,
    /// False when the budget ran out before the walk ended.
    complete: bool,
    outside_dirs: Vec<String>,
}

impl Discovery {
    fn new(opts: &ScanOptions) -> Result<Self, ScanError> {
        // Outside a repository there is no `core.ignorecase`; Git's default
        // (case-sensitive) unless the setting forces it.
        let case = opts.ignore_case == IgnoreCase::Insensitive;
        let mut exclusions = vec![patterns::build_strict(
            opts.custom_patterns.iter().map(String::as_str),
            case,
        )?];
        for category in PresetCategory::ALL {
            if opts.presets.is_enabled(category) {
                exclusions.push(patterns::build_strict(
                    preset_patterns(category).iter().copied(),
                    case,
                )?);
            }
        }
        Ok(Self {
            exclusions,
            found: Vec::new(),
            skipped: Vec::new(),
            warnings: Vec::new(),
            enter_repos: false,
            first_only: false,
            limits: Limits {
                deadline: None,
                max_entries: None,
            },
            entries: 0,
            complete: true,
            outside_dirs: Vec::new(),
        })
    }

    fn excluded(&self, key: &str) -> bool {
        self.exclusions
            .iter()
            .any(|p| matches!(p.gi.matched(Path::new(key), true), ignore::Match::Ignore(_)))
    }

    fn out_of_budget(&self) -> bool {
        self.limits.max_entries.is_some_and(|m| self.entries > m)
            || self.limits.deadline.is_some_and(|d| Instant::now() > d)
    }

    fn skip(&mut self, path: String, is_dir: bool, reason: SkipReason) {
        self.skipped.push(SkippedEntry {
            path,
            is_dir,
            reason,
        });
    }

    /// Walks the target (`target_repo`: the target itself is a repository,
    /// only meaningful with `enter_repos`).
    fn walk(&mut self, top: PathBuf, target_repo: bool) {
        let volume_root = top.parent().is_none();
        // (on-disk path, NFC path below the target, inside a repository)
        let mut stack: Vec<(PathBuf, String, bool)> = vec![(top, String::new(), target_repo)];
        while let Some((dir, rel, inside)) = stack.pop() {
            if self.first_only && !self.found.is_empty() {
                return;
            }
            if self.out_of_budget() {
                self.complete = false;
                return;
            }
            let rd = match fs::read_dir(&dir) {
                Ok(rd) => rd,
                Err(e) => {
                    if !inside {
                        self.skip(
                            rel,
                            true,
                            SkipReason::Unreadable {
                                message: e.to_string(),
                            },
                        );
                    }
                    continue;
                }
            };
            let mut has_git = false;
            let mut children: Vec<(String, PathBuf)> = Vec::new();
            for ent in rd {
                self.entries += 1;
                let ent = match ent {
                    Ok(ent) => ent,
                    Err(e) => {
                        if !inside {
                            self.skip(
                                rel.clone(),
                                true,
                                SkipReason::Unreadable {
                                    message: e.to_string(),
                                },
                            );
                        }
                        break;
                    }
                };
                let name = ent.file_name();
                // Never enter a `.git` (any case: it is never a project folder).
                if name.eq_ignore_ascii_case(".git") {
                    has_git = true;
                    continue;
                }
                // The listing's type: no `stat` per entry. On Windows it
                // comes from the find data, reparse tag included, so links
                // and junctions are `is_symlink` (see `walk::kind_of`).
                let ft = match ent.file_type() {
                    Ok(ft) => ft,
                    Err(e) => {
                        if !inside {
                            let shown = join_rel(&rel, &nfc(&name.to_string_lossy()));
                            self.skip(
                                shown,
                                false,
                                SkipReason::Unreadable {
                                    message: e.to_string(),
                                },
                            );
                        }
                        continue;
                    }
                };
                if !ft.is_dir() && !ft.is_symlink() {
                    continue;
                }
                let Some(name) = name.to_str() else {
                    if !inside {
                        let shown = join_rel(&rel, &name.to_string_lossy());
                        self.skip(shown, ft.is_dir(), SkipReason::InvalidName);
                    }
                    continue;
                };
                let path = join_rel(&rel, &nfc(name));
                if ft.is_symlink() {
                    // Links and junctions are never followed.
                    if !inside {
                        self.skip(path, false, SkipReason::Link);
                    }
                    continue;
                }
                if rel.is_empty()
                    && (name.eq_ignore_ascii_case(RESERVED_DIR_NAME)
                        || (volume_root && is_system_folder(name)))
                {
                    continue;
                }
                children.push((path, ent.path()));
            }
            let mut inside_now = inside;
            if !rel.is_empty() && has_git {
                let plain = plain_path(&dir);
                match git::inspect_dot_git(&plain) {
                    DotGit::Repo { git_file } => {
                        self.found.push(Pending {
                            path: rel.clone(),
                            abs: plain,
                            git_file,
                            ignored: false,
                        });
                        if !self.enter_repos {
                            continue;
                        }
                        inside_now = true;
                    }
                    DotGit::Invalid { reason } if !inside => {
                        self.warnings.push(ScanWarning {
                            path: Some(join_rel(&rel, ".git")),
                            message: format!(
                                "not a Git repository ({reason}); searched as a normal folder"
                            ),
                        });
                    }
                    _ => {}
                }
            }
            if !inside_now && !rel.is_empty() {
                self.outside_dirs.push(rel.clone());
            }
            children.sort();
            // Reverse so that the stack pops them in name order.
            for (path, abs) in children.into_iter().rev() {
                if self.excluded(&path) {
                    continue;
                }
                stack.push((abs, path, inside_now));
            }
        }
    }
}

/// Whether `target` holds at least one repository, by discovery only (no
/// repository is scanned), within [`CHECK_BUDGET`] / [`CHECK_MAX_ENTRIES`].
/// `None`: the budget ran out before an answer (not checked yet).
pub(crate) fn has_repository(target: &Path, opts: &ScanOptions) -> Result<Option<bool>, ScanError> {
    has_repository_within(target, opts, CHECK_BUDGET, CHECK_MAX_ENTRIES)
}

pub(crate) fn has_repository_within(
    target: &Path,
    opts: &ScanOptions,
    budget: Duration,
    max_entries: u64,
) -> Result<Option<bool>, ScanError> {
    check_target_folder(target)?;
    if target_is_repo(target).is_some() {
        return Ok(Some(true));
    }
    let mut d = Discovery::new(opts)?;
    d.first_only = true;
    d.limits = Limits {
        deadline: Some(Instant::now() + budget),
        max_entries: Some(max_entries),
    };
    d.walk(walk_root(target), false);
    Ok(if !d.found.is_empty() {
        Some(true)
    } else if d.complete {
        Some(false)
    } else {
        None
    })
}

/// Every repository of `target`, also nested ones, without scanning any
/// (see the module docs). The target itself counts with the 1.0 rule.
pub fn discover_repos(target: &Path, opts: &ScanOptions) -> Result<Discovered, ScanError> {
    check_target_folder(target)?;
    let mut d = Discovery::new(opts)?;
    d.enter_repos = true;
    let root_repo = target_is_repo(target);
    if let Some(git_file) = root_repo {
        d.found.push(Pending {
            path: String::new(),
            abs: target.to_path_buf(),
            git_file,
            ignored: false,
        });
    }
    d.walk(walk_root(target), root_repo.is_some());
    let mut repos: Vec<FoundRepo> = d
        .found
        .into_iter()
        .map(|p| FoundRepo {
            path: p.path,
            source_path: p.abs,
            git_file: p.git_file,
        })
        .collect();
    repos.sort_by(|a, b| a.path.cmp(&b.path));
    let mut outside_dirs = d.outside_dirs;
    outside_dirs.sort();
    Ok(Discovered {
        repos,
        outside_dirs,
    })
}

fn check_target_folder(target: &Path) -> Result<(), ScanError> {
    let md = match fs::metadata(target) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ScanError::RootNotFound(target.to_path_buf()));
        }
        Err(source) => {
            return Err(ScanError::Io {
                path: target.to_path_buf(),
                source,
            });
        }
    };
    if !md.is_dir() {
        return Err(ScanError::RootNotADirectory(target.to_path_buf()));
    }
    Ok(())
}

/// Scans every repository in `target` (see the module docs).
pub(crate) fn scan_target(target: &Path, opts: &ScanOptions) -> Result<ScanResult, ScanError> {
    check_target_folder(target)?;
    let mut d = Discovery::new(opts)?;
    match target_is_repo(target) {
        Some(git_file) => d.found.push(Pending {
            path: String::new(),
            abs: target.to_path_buf(),
            git_file,
            ignored: false,
        }),
        None => d.walk(walk_root(target), false),
    }
    let Discovery {
        found: mut queue,
        mut skipped,
        mut warnings,
        ..
    } = d;
    // Scan in path order (the queue is a stack).
    queue.reverse();

    let mut entries = Vec::new();
    let mut nested_out: Vec<NestedRepo> = Vec::new();
    let mut repos: Vec<RepoScan> = Vec::new();
    let mut gitignore_count = 0u64;
    let mut global_excludes_file = None;
    let mut ignore_case = None;
    while let Some(p) = queue.pop() {
        let walked = match walk::run(&p.abs, opts, &p.path) {
            Ok(w) => w,
            // The target itself: an error as in 1.0.
            Err(e) if p.path.is_empty() => return Err(e),
            Err(e) => {
                warnings.push(ScanWarning {
                    path: Some(p.path.clone()),
                    message: format!("the repository could not be scanned: {e}"),
                });
                repos.push(RepoScan {
                    path: p.path,
                    source_path: p.abs,
                    git_file: p.git_file,
                    ignored: p.ignored,
                    file_count: 0,
                    empty_dir_count: 0,
                    total_size: 0,
                    secret_count: 0,
                    skipped_count: 0,
                    gitignore_found: false,
                    warning_count: 1,
                    error: Some(e.to_string()),
                });
                continue;
            }
        };
        let r = walked.result;
        // Nested repositories: scanned next, in path order.
        let mut inner: Vec<Pending> = Vec::new();
        for (n, abs) in r.nested_repos.into_iter().zip(walked.nested_abs) {
            let path = join_prefix(&p.path, &n.path);
            nested_out.push(NestedRepo {
                path: path.clone(),
                git_file: n.git_file,
                ignored: n.ignored,
            });
            inner.push(Pending {
                path,
                abs: plain_path(&abs),
                git_file: n.git_file,
                ignored: n.ignored,
            });
        }
        queue.extend(inner.into_iter().rev());

        gitignore_count += r.gitignore_count;
        if global_excludes_file.is_none() {
            global_excludes_file = r.global_excludes_file;
        }
        ignore_case.get_or_insert(r.ignore_case);
        repos.push(RepoScan {
            path: p.path.clone(),
            source_path: p.abs,
            git_file: p.git_file,
            ignored: p.ignored,
            file_count: r.summary.file_count,
            empty_dir_count: r.summary.empty_dir_count,
            total_size: r.summary.total_size,
            secret_count: r.summary.secret_count,
            skipped_count: r.summary.skipped_count,
            gitignore_found: r.gitignore_found,
            warning_count: r.warnings.len() as u64,
            error: None,
        });
        entries.extend(r.entries.into_iter().map(|mut e| {
            e.path = join_prefix(&p.path, &e.path);
            e
        }));
        skipped.extend(r.skipped.into_iter().map(|mut s| {
            s.path = join_prefix(&p.path, &s.path);
            s
        }));
        warnings.extend(r.warnings.into_iter().map(|mut w| {
            // Relative paths (a `.gitignore`, a nested `.git`) get the
            // prefix; absolute ones (`info/exclude`, global file) stay.
            w.path = w.path.map(|path| {
                if Path::new(&path).is_absolute() {
                    path
                } else {
                    join_prefix(&p.path, &path)
                }
            });
            w
        }));
    }

    // Two repositories whose folder names differ only in Unicode
    // normalization map to the same paths: keep the first.
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let mut kept: Vec<super::ScanEntry> = Vec::with_capacity(entries.len());
    for e in entries {
        if kept.last().is_some_and(|prev| prev.path == e.path) {
            skipped.push(SkippedEntry {
                path: e.path,
                is_dir: e.kind == EntryKind::EmptyDir,
                reason: SkipReason::NameCollision,
            });
            continue;
        }
        kept.push(e);
    }
    let entries = kept;
    skipped.sort_by(|a, b| a.path.cmp(&b.path));
    nested_out.sort_by(|a, b| a.path.cmp(&b.path));
    repos.sort_by(|a, b| a.path.cmp(&b.path));

    let summary = ScanSummary {
        file_count: entries.iter().filter(|e| e.kind == EntryKind::File).count() as u64,
        empty_dir_count: entries
            .iter()
            .filter(|e| e.kind == EntryKind::EmptyDir)
            .count() as u64,
        total_size: entries.iter().map(|e| e.size).sum(),
        secret_count: entries.iter().filter(|e| e.is_secret).count() as u64,
        skipped_count: skipped.len() as u64,
        nested_repo_count: nested_out.len() as u64,
    };
    Ok(ScanResult {
        root: target.to_path_buf(),
        entries,
        skipped,
        nested_repos: nested_out,
        warnings,
        gitignore_count,
        gitignore_found: gitignore_count > 0,
        global_excludes_file,
        ignore_case: ignore_case.unwrap_or(false),
        summary,
        repos,
    })
}
