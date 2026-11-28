//! [`PathMatcher`] for a whole target folder with several repositories
//! (11.2, 11.11).
//!
//! The file watcher watches the target folder; each event path is routed to
//! the matcher of the deepest repository containing it, so it is judged by
//! that repository's rules exactly like the scan does. A path outside every
//! repository is never backed up.
//!
//! The repository list comes from [`discover_repos`] (a walk without any
//! scan). It may change when a `.git` appears, vanishes or is renamed
//! ([`TargetMatcher::is_repo_marker`]: not inside the backup exclusions or
//! an ignored folder) or when a folder that is, holds or brings a
//! repository moves ([`TargetMatcher::folder_changed`]). Those only
//! *request* a rediscovery. The watcher runs it later with
//! [`TargetMatcher::rediscovery`] + [`Rediscovery::run`] outside its locks
//! (rate-limited) and swaps the result in with [`TargetMatcher::apply`],
//! which says whether the repository set really changed (only then is it a
//! change worth a run).

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

use super::git::{self, DotGit};
use super::patterns::{self, Patterns, PresetCategory, preset_patterns};
use super::target::{Discovered, discover_repos};
use super::{IgnoreCase, PathClass, PathMatcher, RESERVED_DIR_NAME, ScanError, ScanOptions};

/// Entries a moved-in folder is probed for repositories, on the event thread.
const PROBE_MAX_ENTRIES: usize = 2_000;

/// One repository of the target.
struct Repo {
    /// Raw path components below the target (empty: the target itself).
    comps: Vec<String>,
    /// NFC path below the target.
    path: String,
    matcher: PathMatcher,
}

/// A repository list built by [`Rediscovery::run`], ready for
/// [`TargetMatcher::apply`].
pub struct RepoSet {
    generation: u64,
    repos: Vec<Repo>,
    outside_dirs: HashSet<String>,
}

/// Inputs of a rediscovery, taken from a [`TargetMatcher`] under its lock
/// and run without it.
#[derive(Clone)]
pub struct Rediscovery {
    target: PathBuf,
    options: ScanOptions,
    generation: u64,
}

impl Rediscovery {
    /// Finds the repositories and builds their matchers (no lock needed).
    pub fn run(&self) -> Result<RepoSet, ScanError> {
        build(&self.target, &self.options, self.generation)
    }
}

pub struct TargetMatcher {
    /// The target as written, and its canonical forms.
    roots: Vec<PathBuf>,
    options: ScanOptions,
    /// Deepest first.
    repos: Vec<Repo>,
    /// Folders outside every repository at the last discovery (NFC).
    outside_dirs: HashSet<String>,
    exclusions: Vec<Patterns>,
    requested: u64,
    done: u64,
}

/// Components compare case-insensitively where the file system usually is.
fn same(a: &str, b: &str) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

fn is_dot_git(name: &str) -> bool {
    name.eq_ignore_ascii_case(".git")
}

fn nfc_join(comps: &[String]) -> String {
    comps.join("/").nfc().collect()
}

fn build(target: &Path, options: &ScanOptions, generation: u64) -> Result<RepoSet, ScanError> {
    let Discovered {
        repos: found,
        outside_dirs,
    } = discover_repos(target, options)?;
    let mut repos = Vec::new();
    for r in found {
        let comps: Vec<String> = match r.source_path.strip_prefix(target) {
            Ok(rel) => rel
                .components()
                .filter_map(|c| match c {
                    Component::Normal(n) => n.to_str().map(str::to_string),
                    _ => None,
                })
                .collect(),
            Err(_) => r
                .path
                .split('/')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
        };
        match PathMatcher::for_repo(&r.source_path, options, &r.path) {
            Ok(matcher) => repos.push(Repo {
                comps,
                path: r.path,
                matcher,
            }),
            // Gone meanwhile: the next event finds out.
            Err(ScanError::RootNotFound(_) | ScanError::NotARepoRoot(_)) => {}
            Err(e) => return Err(e),
        }
    }
    repos.sort_by_key(|r| std::cmp::Reverse(r.comps.len()));
    Ok(RepoSet {
        generation,
        repos,
        outside_dirs: outside_dirs.into_iter().collect(),
    })
}

impl TargetMatcher {
    /// Finds the repositories of `target` ([`discover_repos`], no scan) and
    /// builds their matchers. A target without repositories is fine: a
    /// `.git` that appears later is a [`is_repo_marker`](Self::is_repo_marker)
    /// event.
    pub fn new(target: &Path, options: &ScanOptions) -> Result<Self, ScanError> {
        let mut roots = vec![target.to_path_buf()];
        if let Ok(c) = fs::canonicalize(target) {
            roots.push(c.clone());
            if let Some(plain) = c.to_str().and_then(|s| s.strip_prefix(r"\\?\"))
                && !plain.starts_with("UNC\\")
            {
                roots.push(PathBuf::from(plain));
            }
        }
        let case = options.ignore_case == IgnoreCase::Insensitive;
        let mut exclusions = vec![patterns::build_strict(
            options.custom_patterns.iter().map(String::as_str),
            case,
        )?];
        for category in PresetCategory::ALL {
            if options.presets.is_enabled(category) {
                exclusions.push(patterns::build_strict(
                    preset_patterns(category).iter().copied(),
                    case,
                )?);
            }
        }
        let set = build(target, options, 0)?;
        let mut m = Self {
            roots,
            options: options.clone(),
            repos: Vec::new(),
            outside_dirs: HashSet::new(),
            exclusions,
            requested: 0,
            done: 0,
        };
        m.apply(set);
        Ok(m)
    }

    /// What a rediscovery needs; run it without holding the matcher.
    pub fn rediscovery(&self) -> Rediscovery {
        Rediscovery {
            target: self.roots[0].clone(),
            options: self.options.clone(),
            generation: self.requested,
        }
    }

    /// Swaps in a repository list. Returns whether the set of repositories
    /// changed. Requests made after the list was taken stay pending.
    pub fn apply(&mut self, set: RepoSet) -> bool {
        let old = self.repo_paths();
        self.repos = set.repos;
        self.outside_dirs = set.outside_dirs;
        self.done = self.done.max(set.generation);
        old != self.repo_paths()
    }

    /// Finds the repositories again now (tests, and callers that hold no
    /// lock). Returns whether the set changed.
    pub fn rediscover(&mut self) -> Result<bool, ScanError> {
        let set = self.rediscovery().run()?;
        Ok(self.apply(set))
    }

    /// A rediscovery was asked for by an event.
    pub fn needs_rediscovery(&self) -> bool {
        self.requested > self.done
    }

    /// Marks the repository list as stale (requests coalesce).
    pub fn request_rediscovery(&mut self) {
        self.requested += 1;
    }

    /// Number of repositories found.
    pub fn repo_count(&self) -> usize {
        self.repos.len()
    }

    /// Paths (NFC, below the target) of the repositories found, sorted.
    pub fn repo_paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self.repos.iter().map(|r| r.path.clone()).collect();
        v.sort();
        v
    }

    /// Whether `path` is the watched target folder itself.
    pub fn is_root(&self, path: &Path) -> bool {
        self.roots.iter().any(|r| r == path)
    }

    /// Forgets the cached `.gitignore` files of every repository.
    pub fn invalidate(&mut self) {
        for r in &mut self.repos {
            r.matcher.invalidate();
        }
    }

    /// Re-reads `info/exclude` and the global excludes of every repository.
    pub fn reload(&mut self) {
        for r in &mut self.repos {
            r.matcher.reload();
        }
    }

    /// [`PathMatcher::reload_if_info_exclude_changed`] for every repository.
    pub fn reload_if_info_exclude_changed(&mut self) -> bool {
        let mut any = false;
        for r in &mut self.repos {
            any |= r.matcher.reload_if_info_exclude_changed();
        }
        any
    }

    /// Raw components of `path` below the target.
    fn components(&self, path: &Path) -> Option<Vec<String>> {
        for root in &self.roots {
            if let Ok(rel) = path.strip_prefix(root) {
                let mut out = Vec::new();
                for c in rel.components() {
                    match c {
                        Component::Normal(n) => out.push(n.to_str()?.to_string()),
                        Component::CurDir => {}
                        _ => return None,
                    }
                }
                return Some(out);
            }
        }
        None
    }

    fn abs_of(&self, comps: &[String]) -> PathBuf {
        let mut p = self.roots[0].clone();
        p.extend(comps);
        p
    }

    /// Index of the deepest repository containing `comps`.
    fn owner(&self, comps: &[String]) -> Option<usize> {
        self.repos.iter().position(|r| {
            r.comps.len() <= comps.len() && r.comps.iter().zip(comps).all(|(a, b)| same(a, b))
        })
    }

    fn is_known_repo(&self, comps: &[String]) -> bool {
        self.owner(comps)
            .is_some_and(|o| self.repos[o].comps.len() == comps.len())
    }

    /// The path as the repository's matcher expects it (below its root).
    fn repo_path(&self, i: usize, comps: &[String]) -> PathBuf {
        let mut p = self.repos[i].matcher.root().to_path_buf();
        p.extend(&comps[self.repos[i].comps.len()..]);
        p
    }

    /// The folder `comps` is matched by the backup exclusions (it or a
    /// parent; target-relative like the scan).
    fn excluded(&self, comps: &[String]) -> bool {
        if comps.is_empty() {
            return false;
        }
        let key = nfc_join(comps);
        self.exclusions.iter().any(|p| {
            matches!(
                p.gi.matched_path_or_any_parents(Path::new(&key), true),
                ignore::Match::Ignore(_)
            )
        })
    }

    /// Whether a `.git` in the folder `comps` could be a repository the
    /// scan backs up: not inside the exclusions, an ignored folder of its
    /// repository or the reserved folder.
    fn may_hold_repo(&mut self, comps: &[String]) -> bool {
        if comps
            .first()
            .is_some_and(|f| f.eq_ignore_ascii_case(RESERVED_DIR_NAME))
            || self.excluded(comps)
        {
            return false;
        }
        if comps.is_empty() || self.is_known_repo(comps) {
            return true;
        }
        match self.owner(comps) {
            Some(i) => {
                let p = self.repo_path(i, comps);
                !self.repos[i].matcher.in_ignored_subtree(&p)
            }
            None => true,
        }
    }

    /// Whether the creation, removal or rename of `path` may change the
    /// repository list: it is a `.git` entry in a folder that may hold a
    /// repository, or the `HEAD` written into the `.git` of a folder that
    /// is not a known repository but is now a valid one. The watcher asks
    /// only for such events (a modified `.git` of a known repository, or a
    /// `HEAD` rewritten by Git, is routine).
    pub fn is_repo_marker(&mut self, path: &Path) -> bool {
        let Some(comps) = self.components(path) else {
            return false;
        };
        let Some(i) = comps.iter().position(|c| is_dot_git(c)) else {
            return false;
        };
        let parent = comps[..i].to_vec();
        let leaf = i + 1 == comps.len();
        let head = i + 2 == comps.len() && comps[i + 1].eq_ignore_ascii_case("HEAD");
        if !leaf && !head {
            return false;
        }
        if head
            && (self.is_known_repo(&parent)
                || !matches!(
                    git::inspect_dot_git(&self.abs_of(&parent)),
                    DotGit::Repo { .. }
                ))
        {
            return false;
        }
        self.may_hold_repo(&parent)
    }

    /// Classifies `path` with the rules of the deepest repository holding
    /// it (see [`PathMatcher::classify`]); outside every repository it is
    /// [`PathClass::Irrelevant`].
    pub fn classify(&mut self, path: &Path, is_dir: Option<bool>) -> PathClass {
        let Some(comps) = self.components(path) else {
            return PathClass::Irrelevant;
        };
        if comps.is_empty() {
            return PathClass::Irrelevant;
        }
        match self.owner(&comps) {
            Some(i) => {
                let p = self.repo_path(i, &comps);
                self.repos[i].matcher.classify(&p, is_dir)
            }
            None => PathClass::Irrelevant,
        }
    }

    /// A valid repository that is not in the list, at `comps` or between it
    /// and the repository holding it (a repository moved in by a rename),
    /// or (bounded probe) somewhere below `comps`.
    fn brings_unknown_repo(&self, comps: &[String], owner_len: usize) -> bool {
        for n in (owner_len + 1)..=comps.len() {
            let c = &comps[..n];
            if !self.is_known_repo(c)
                && matches!(git::inspect_dot_git(&self.abs_of(c)), DotGit::Repo { .. })
            {
                return true;
            }
        }
        // A folder that holds repositories further down.
        let top = self.abs_of(comps);
        let mut stack = vec![top.clone()];
        let mut seen = 0usize;
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for ent in rd.flatten() {
                seen += 1;
                if seen > PROBE_MAX_ENTRIES {
                    // Too big to probe here: let the rediscovery decide.
                    return true;
                }
                let Ok(ft) = ent.file_type() else { continue };
                if !ft.is_dir() || ft.is_symlink() {
                    continue;
                }
                if ent.file_name().eq_ignore_ascii_case(".git") {
                    if dir != top && matches!(git::inspect_dot_git(&dir), DotGit::Repo { .. }) {
                        return true;
                    }
                    continue;
                }
                stack.push(ent.path());
            }
        }
        false
    }

    /// A folder (or a path of unknown kind, `is_dir == None`, after a
    /// removal) at `path` appeared, moved or vanished. Returns whether it
    /// counts as a change for the repository holding it (it may hold
    /// ignored files no event names; a moved-in folder can bring a
    /// `.gitignore`). Separately, a rediscovery is requested when the
    /// repository list may change: the folder is or holds a known
    /// repository, it is (or brings) a valid repository that is not in the
    /// list, or it lies outside every repository (a new folder, or one seen
    /// at the last discovery that vanished). The reserved
    /// `.gitignored-backup` folder and `.git` folders never matter.
    pub fn folder_changed(&mut self, path: &Path, is_dir: Option<bool>) -> bool {
        let Some(comps) = self.components(path) else {
            return false;
        };
        let Some(first) = comps.first() else {
            return false;
        };
        if comps.iter().any(|c| is_dot_git(c)) || first.eq_ignore_ascii_case(RESERVED_DIR_NAME) {
            return false;
        }
        let holds_repo = self.repos.iter().any(|r| {
            r.comps.len() >= comps.len() && comps.iter().zip(&r.comps).all(|(a, b)| same(a, b))
        });
        if holds_repo {
            self.request_rediscovery();
            return false;
        }
        match self.owner(&comps) {
            Some(i) => {
                let owner_len = self.repos[i].comps.len();
                if is_dir == Some(true)
                    && self.may_hold_repo(&comps[..comps.len() - 1])
                    && !self.excluded(&comps)
                    && self.brings_unknown_repo(&comps, owner_len)
                {
                    self.request_rediscovery();
                }
                let p = self.repo_path(i, &comps);
                self.repos[i].matcher.in_scope(&p, is_dir.unwrap_or(true))
            }
            None => {
                // Outside every repository: only the repository list can
                // change. A removal of unknown kind counts only for a
                // folder seen at the last discovery.
                let relevant = match is_dir {
                    Some(true) => !self.excluded(&comps),
                    Some(false) => false,
                    None => self.outside_dirs.contains(&nfc_join(&comps)),
                };
                if relevant {
                    self.request_rediscovery();
                }
                false
            }
        }
    }
}
