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
//!   links or junctions, verbatim paths on Windows). A sub-folder whose
//!   `.git` is a *valid* repository (`git::inspect_dot_git`, Git's
//!   `is_nonbare_repository_dir`: a folder, or a gitfile pointing to one) is
//!   a repository and is not walked further by discovery. An invalid `.git`
//!   is reported as a warning and the folder is walked normally (as Git
//!   does). `.git` folders are never entered. Folders matched by the backup
//!   exclusions (presets, custom patterns; e.g. `node_modules/`) and the
//!   reserved `.gitignored-backup` folder directly under the target are not
//!   searched, which keeps discovery fast.
//! - Inside a repository, the scan already records nested repositories
//!   (`ScanResult::nested_repos`); each of them is scanned in turn as a
//!   repository of its own (no second walk). The outer scan never enters a
//!   nested repository, so every file belongs to exactly one repository.
//!
//! A folder that cannot be listed during discovery is reported as an
//! `Unreadable` skip, so the planner never deletes anything backed up below
//! it (11.6).

use std::fs;
use std::path::{Path, PathBuf};

use super::git::{self, DotGit};
use super::patterns::{self, Patterns, PresetCategory, preset_patterns};
use super::walk::{self, Kind, join_rel, kind_of, nfc, plain_path, walk_root};
use super::{
    EntryKind, IgnoreCase, NestedRepo, RESERVED_DIR_NAME, RepoScan, ScanError, ScanOptions,
    ScanResult, ScanSummary, ScanWarning, SkipReason, SkippedEntry,
};

/// A repository to scan.
struct Pending {
    /// NFC path below the target (`""` = the target itself).
    path: String,
    /// On-disk path (plain, not verbatim).
    abs: PathBuf,
    git_file: bool,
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

struct Discovery {
    exclusions: Vec<Patterns>,
    found: Vec<Pending>,
    skipped: Vec<SkippedEntry>,
    warnings: Vec<ScanWarning>,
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
        })
    }

    fn excluded(&self, key: &str) -> bool {
        self.exclusions
            .iter()
            .any(|p| matches!(p.gi.matched(Path::new(key), true), ignore::Match::Ignore(_)))
    }

    /// Walks the target (not a repository itself) and collects the
    /// repositories outside any other repository; with `first_only`, stops
    /// at the first one.
    fn walk(&mut self, top: PathBuf, first_only: bool) {
        // (on-disk path, NFC path below the target)
        let mut stack: Vec<(PathBuf, String)> = vec![(top, String::new())];
        while let Some((dir, rel)) = stack.pop() {
            if first_only && !self.found.is_empty() {
                return;
            }
            let rd = match fs::read_dir(&dir) {
                Ok(rd) => rd,
                Err(e) => {
                    self.skipped.push(SkippedEntry {
                        path: rel,
                        is_dir: true,
                        reason: SkipReason::Unreadable {
                            message: e.to_string(),
                        },
                    });
                    continue;
                }
            };
            let mut children: Vec<(String, PathBuf)> = Vec::new();
            for ent in rd {
                let ent = match ent {
                    Ok(ent) => ent,
                    Err(e) => {
                        self.skipped.push(SkippedEntry {
                            path: rel.clone(),
                            is_dir: true,
                            reason: SkipReason::Unreadable {
                                message: e.to_string(),
                            },
                        });
                        break;
                    }
                };
                let name = ent.file_name();
                // Never enter a `.git` (any case: it is never a project folder).
                if name.eq_ignore_ascii_case(".git") {
                    continue;
                }
                let Some(name) = name.to_str() else {
                    continue;
                };
                let abs = ent.path();
                match fs::symlink_metadata(&abs) {
                    // Links and junctions are never followed.
                    Ok(md) if matches!(kind_of(&md), Kind::Dir) => {
                        children.push((join_rel(&rel, &nfc(name)), abs));
                    }
                    Ok(_) => {}
                    Err(e) => self.skipped.push(SkippedEntry {
                        path: join_rel(&rel, &nfc(name)),
                        is_dir: true,
                        reason: SkipReason::Unreadable {
                            message: e.to_string(),
                        },
                    }),
                }
            }
            children.sort();
            // Reverse so that the stack pops them in name order.
            for (path, abs) in children.into_iter().rev() {
                if rel.is_empty() && path.eq_ignore_ascii_case(RESERVED_DIR_NAME) {
                    continue;
                }
                if self.excluded(&path) {
                    continue;
                }
                let plain = plain_path(&abs);
                match git::inspect_dot_git(&plain) {
                    DotGit::Repo { git_file } => self.found.push(Pending {
                        path,
                        abs: plain,
                        git_file,
                    }),
                    DotGit::Invalid { reason } => {
                        self.warnings.push(ScanWarning {
                            path: Some(join_rel(&path, ".git")),
                            message: format!(
                                "not a Git repository ({reason}); searched as a normal folder"
                            ),
                        });
                        stack.push((abs, path));
                    }
                    DotGit::Absent => stack.push((abs, path)),
                }
            }
        }
    }
}

/// Whether `target` holds at least one repository, by discovery only (no
/// repository is scanned; quick enough for the settings screen).
pub(crate) fn has_repository(target: &Path, opts: &ScanOptions) -> Result<bool, ScanError> {
    check_target_folder(target)?;
    if target_is_repo(target).is_some() {
        return Ok(true);
    }
    let mut d = Discovery::new(opts)?;
    d.walk(walk_root(target), true);
    Ok(!d.found.is_empty())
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
