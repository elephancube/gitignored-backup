//! [`PathMatcher`] for a whole target folder with several repositories
//! (11.2, 11.11).
//!
//! The file watcher watches the target folder; each event path is routed to
//! the matcher of the deepest repository containing it, so it is judged by
//! that repository's rules exactly like the scan does. A path outside every
//! repository is never backed up. A `.git` that appears, vanishes or is
//! renamed anywhere under the target (`git init`, `git clone`, a removed
//! repository; [`TargetMatcher::is_repo_marker`]), and a folder that
//! appears, moves or vanishes outside the repositories or holds one
//! ([`TargetMatcher::in_scope`]), means the repository list may have
//! changed: a [`TargetMatcher::rediscover`] is due, which the watcher does on
//! its next poll (not on the OS callback thread, since it scans the target
//! folder).

use std::fs;
use std::path::{Component, Path, PathBuf};

use super::{PathClass, PathMatcher, RESERVED_DIR_NAME, ScanError, ScanOptions};

/// One repository of the target.
struct Repo {
    /// Raw path components below the target (empty: the target itself).
    comps: Vec<String>,
    matcher: PathMatcher,
}

pub struct TargetMatcher {
    /// The target as written, and its canonical forms.
    roots: Vec<PathBuf>,
    options: ScanOptions,
    /// Deepest first.
    repos: Vec<Repo>,
    rediscover: bool,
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

impl TargetMatcher {
    /// Finds the repositories of `target` (a full [`super::scan`]) and builds
    /// their matchers. A target without repositories is fine: a `.git` that
    /// appears later is a [`is_repo_marker`](Self::is_repo_marker) event.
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
        let mut m = Self {
            roots,
            options: options.clone(),
            repos: Vec::new(),
            rediscover: false,
        };
        m.rediscover()?;
        Ok(m)
    }

    /// Finds the repositories again and rebuilds every matcher.
    pub fn rediscover(&mut self) -> Result<(), ScanError> {
        let target = self.roots[0].clone();
        let scan = super::scan(&target, &self.options)?;
        let mut repos = Vec::new();
        for r in &scan.repos {
            if r.error.is_some() {
                continue;
            }
            let comps: Vec<String> = match r.source_path.strip_prefix(&target) {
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
            match PathMatcher::for_repo(&r.source_path, &self.options, &r.path) {
                Ok(matcher) => repos.push(Repo { comps, matcher }),
                // Gone meanwhile: the next event or poll finds out.
                Err(ScanError::RootNotFound(_) | ScanError::NotARepoRoot(_)) => {}
                Err(e) => return Err(e),
            }
        }
        repos.sort_by_key(|r| std::cmp::Reverse(r.comps.len()));
        self.repos = repos;
        self.rediscover = false;
        Ok(())
    }

    /// A rediscovery was asked for by an event.
    pub fn needs_rediscovery(&self) -> bool {
        self.rediscover
    }

    /// Marks the repository list as stale.
    pub fn request_rediscovery(&mut self) {
        self.rediscover = true;
    }

    /// Number of repositories found.
    pub fn repo_count(&self) -> usize {
        self.repos.len()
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

    /// Index of the deepest repository containing `comps`.
    fn owner(&self, comps: &[String]) -> Option<usize> {
        self.repos.iter().position(|r| {
            r.comps.len() <= comps.len() && r.comps.iter().zip(comps).all(|(a, b)| same(a, b))
        })
    }

    /// The path as the repository's matcher expects it (below its root).
    fn repo_path(&self, i: usize, comps: &[String]) -> PathBuf {
        let mut p = self.repos[i].matcher_root();
        p.extend(&comps[self.repos[i].comps.len()..]);
        p
    }

    /// Whether `path` is a `.git` entry (or the `HEAD` that `git init`
    /// writes into a new one) whose creation, removal or rename may change
    /// the repository list. The watcher asks only for such events (a
    /// modified `.git` folder of a known repository is routine).
    pub fn is_repo_marker(&self, path: &Path) -> bool {
        let Some(comps) = self.components(path) else {
            return false;
        };
        let Some(i) = comps.iter().position(|c| is_dot_git(c)) else {
            return false;
        };
        if i + 1 == comps.len() {
            return true;
        }
        let head = i + 2 == comps.len() && comps[i + 1].eq_ignore_ascii_case("HEAD");
        let known = self
            .owner(&comps[..i])
            .is_some_and(|o| self.repos[o].comps.len() == i);
        head && !known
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

    /// Whether a folder that appeared, moved or vanished at `path` matters
    /// (see [`PathMatcher::in_scope`]). Outside every repository, or when
    /// it is (or holds) a repository, it may change the repository list: a
    /// rediscovery is requested and the answer is true. The reserved
    /// `.gitignored-backup` folder and `.git` folders never matter.
    pub fn in_scope(&mut self, path: &Path, is_dir: bool) -> bool {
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
        match self.owner(&comps) {
            Some(i) if !holds_repo => {
                let p = self.repo_path(i, &comps);
                self.repos[i].matcher.in_scope(&p, is_dir)
            }
            _ => {
                if is_dir {
                    self.rediscover = true;
                }
                is_dir
            }
        }
    }
}

impl Repo {
    fn matcher_root(&self) -> PathBuf {
        self.matcher.root().to_path_buf()
    }
}
