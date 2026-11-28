//! A cheap "would the scanner back this path up?" check for single paths.
//!
//! The scan walks the whole tree; the file watcher (11.11) only has a path
//! at a time and must answer "is this an ignored file that is not excluded
//! from the backup?" for every OS event. [`PathMatcher`] applies exactly the
//! scanner's rules to one path: the per-directory `.gitignore` files from the
//! root down to the path (deepest wins), then `.git/info/exclude`, then the
//! global excludes file; a path below an ignored directory is ignored (Git
//! never descends); then the backup exclusions (presets, custom patterns).
//! The scanner itself is not touched. Not applied: the size limit (needs a
//! stat and only removes files; an extra run is harmless) and the secret
//! detection (informational).
//!
//! Parsed `.gitignore` files are cached per directory; call
//! [`PathMatcher::invalidate`] when a `.gitignore` changed and
//! [`PathMatcher::reload`] when `.git/info/exclude` (or the options) changed.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use ignore::Match;
use ignore::gitignore::Gitignore;
use unicode_normalization::{UnicodeNormalization, is_nfc};

use super::git::{self, RepoInfo};
use super::patterns::{self, Patterns, PresetCategory, preset_patterns};
use super::{GlobalExcludes, IgnoreCase, RESERVED_DIR_NAME, ScanError, ScanOptions};

/// One parsed `.gitignore` and the length of `"<dir rel key>/"` (0 at the root).
struct Level {
    prefix_len: usize,
    gi: Gitignore,
}

/// What a path under the root is for the watcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathClass {
    /// An ignored path that would be backed up (or could be: a directory).
    Relevant,
    /// A `.gitignore` file (of a folder that is neither ignored nor inside a
    /// nested repository): the verdicts changed, a run is useful; call
    /// [`PathMatcher::invalidate`].
    IgnoreRules,
    /// `.git/info/exclude`: like `IgnoreRules`; call [`PathMatcher::reload`].
    InfoExclude,
    /// Anything else: tracked files, `.git/`, excluded paths, outside root.
    Irrelevant,
}

pub struct PathMatcher {
    roots: Vec<PathBuf>,
    /// `"<repo path below the target>/"`, or empty when the repository is
    /// the target folder (see [`PathMatcher::for_repo`]).
    prefix: String,
    options: ScanOptions,
    ignore_case: bool,
    precompose: bool,
    repo: RepoInfo,
    info_exclude: Option<Gitignore>,
    global: Option<Gitignore>,
    /// Resolved once in `new` (it may spawn `git config`; never on the
    /// watcher thread per event).
    global_path: Option<PathBuf>,
    info_mtime: Option<SystemTime>,
    nested_cache: HashMap<String, bool>,
    presets: Vec<Patterns>,
    custom: Patterns,
    dir_cache: HashMap<String, Option<Level>>,
}

fn nfc(s: &str) -> String {
    if is_nfc(s) {
        s.to_string()
    } else {
        s.nfc().collect()
    }
}

fn join_key(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

impl PathMatcher {
    /// `root` must be a Git repository root (like a scan). Paths given to
    /// [`classify`](Self::classify) may use `root` as written or its
    /// canonical form (macOS reports `/private/var/...` for `/var/...`).
    pub fn new(root: &Path, options: &ScanOptions) -> Result<Self, ScanError> {
        Self::for_repo(root, options, "")
    }

    /// The matcher of a repository at `prefix` below the target folder
    /// (NFC, `/`-separated; `""` = the target itself), like the scan: the
    /// backup exclusions match the target-relative path and the reserved
    /// `.gitignored-backup` folder exists only directly under the target.
    pub fn for_repo(root: &Path, options: &ScanOptions, prefix: &str) -> Result<Self, ScanError> {
        let repo = RepoInfo::discover(root)?;
        let ignore_case = match options.ignore_case {
            IgnoreCase::Auto => git::auto_ignore_case(root, &repo),
            IgnoreCase::Sensitive => false,
            IgnoreCase::Insensitive => true,
        };
        let precompose = git::auto_precompose_unicode(root, &repo);
        let mut roots = vec![root.to_path_buf()];
        if let Ok(c) = fs::canonicalize(root) {
            roots.push(c.clone());
            // Windows: canonicalize gives a verbatim path; keep the plain one.
            if let Some(plain) = c.to_str().and_then(|s| s.strip_prefix(r"\\?\"))
                && !plain.starts_with("UNC\\")
            {
                roots.push(PathBuf::from(plain));
            }
        }
        let custom = patterns::build_strict(
            options.custom_patterns.iter().map(String::as_str),
            ignore_case,
        )?;
        let mut presets = Vec::new();
        for category in PresetCategory::ALL {
            if options.presets.is_enabled(category) {
                presets.push(patterns::build_strict(
                    preset_patterns(category).iter().copied(),
                    ignore_case,
                )?);
            }
        }
        let mut m = Self {
            roots,
            prefix: if prefix.is_empty() {
                String::new()
            } else {
                format!("{prefix}/")
            },
            options: options.clone(),
            ignore_case,
            precompose,
            repo,
            info_exclude: None,
            global: None,
            global_path: None,
            info_mtime: None,
            nested_cache: HashMap::new(),
            presets,
            custom,
            dir_cache: HashMap::new(),
        };
        m.global_path = match &m.options.global_excludes {
            GlobalExcludes::Auto => git::auto_excludes_file(&m.roots[0]),
            GlobalExcludes::File(p) => Some(p.clone()),
            GlobalExcludes::Disabled => None,
        }
        .filter(|p| p.is_file());
        m.reload();
        Ok(m)
    }

    /// Re-reads `.git/info/exclude` and the global excludes file (at the
    /// path resolved in `new`) and forgets every cached `.gitignore` and
    /// repository check.
    pub fn reload(&mut self) {
        self.invalidate();
        let case = self.ignore_case;
        let load = |p: &Path| patterns::build_from_file(p, case).0;
        let info = self.repo.info_exclude();
        self.info_mtime = info
            .as_deref()
            .and_then(|p| fs::metadata(p).and_then(|m| m.modified()).ok());
        self.info_exclude = info.filter(|p| p.is_file()).and_then(|p| load(&p));
        self.global = self.global_path.as_deref().and_then(load);
    }

    /// Reloads when `.git/info/exclude` changed on disk since it was read (a
    /// cheap stat); returns whether it did. For linked worktrees the file
    /// lives in the common directory, outside the watched folder, so no
    /// event reports it: poll this.
    pub fn reload_if_info_exclude_changed(&mut self) -> bool {
        let now = self
            .repo
            .info_exclude()
            .and_then(|p| fs::metadata(p).and_then(|m| m.modified()).ok());
        if now == self.info_mtime {
            return false;
        }
        self.reload();
        true
    }

    /// The repository folder as given to the constructor.
    pub fn root(&self) -> &Path {
        &self.roots[0]
    }

    /// Whether `path` is the watched root itself.
    pub fn is_root(&self, path: &Path) -> bool {
        self.roots.iter().any(|r| r == path)
    }

    /// Forgets the cached `.gitignore` files and repository checks (a
    /// `.gitignore` changed, or a folder was moved in).
    pub fn invalidate(&mut self) {
        self.dir_cache.clear();
        self.nested_cache.clear();
    }

    /// Path relative to the root as key components, or `None` when `path` is
    /// outside the root or has a non-UTF-8 name.
    fn components(&self, path: &Path) -> Option<Vec<String>> {
        for root in &self.roots {
            if let Ok(rel) = path.strip_prefix(root) {
                let mut out = Vec::new();
                for c in rel.components() {
                    match c {
                        Component::Normal(n) => {
                            let s = n.to_str()?;
                            out.push(if self.precompose {
                                nfc(s)
                            } else {
                                s.to_string()
                            });
                        }
                        Component::CurDir => {}
                        _ => return None,
                    }
                }
                return Some(out);
            }
        }
        None
    }

    fn is_reserved(&self, first: &str) -> bool {
        self.prefix.is_empty() && first.eq_ignore_ascii_case(RESERVED_DIR_NAME)
    }

    fn is_dot_git(&self, name: &str) -> bool {
        git::is_dot_git(std::ffi::OsStr::new(name), self.ignore_case)
    }

    fn load_level(&mut self, dir_key: &str) {
        if self.dir_cache.contains_key(dir_key) {
            return;
        }
        let mut abs = self.roots[0].clone();
        abs.extend(dir_key.split('/').filter(|s| !s.is_empty()));
        let gitignore = abs.join(".gitignore");
        let level = match fs::symlink_metadata(&gitignore) {
            Ok(md) if md.is_file() => patterns::build_from_file(&gitignore, self.ignore_case)
                .0
                .map(|gi| Level {
                    prefix_len: if dir_key.is_empty() {
                        0
                    } else {
                        dir_key.len() + 1
                    },
                    gi,
                }),
            _ => None,
        };
        self.dir_cache.insert(dir_key.to_string(), level);
    }

    /// Git's verdict for `key` given the levels of its ancestors.
    fn ignored(&self, levels: &[&Level], key: &str, is_dir: bool) -> bool {
        for level in levels.iter().rev() {
            match level
                .gi
                .matched(Path::new(&key[level.prefix_len..]), is_dir)
            {
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
                Match::None => {}
            }
        }
        for gi in [&self.info_exclude, &self.global].into_iter().flatten() {
            match gi.matched(Path::new(key), is_dir) {
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
                Match::None => {}
            }
        }
        false
    }

    fn excluded(&self, key: &str, is_dir: bool) -> bool {
        let full = format!("{}{key}", self.prefix);
        let path = Path::new(&full);
        self.presets
            .iter()
            .chain(std::iter::once(&self.custom))
            .any(|p| {
                matches!(
                    p.gi.matched_path_or_any_parents(path, is_dir),
                    Match::Ignore(_)
                )
            })
    }

    /// Whether the folder `dir_key` is a nested repository (the scanner does
    /// not enter those; cached).
    fn is_nested_repo(&mut self, dir_key: &str) -> bool {
        if let Some(&v) = self.nested_cache.get(dir_key) {
            return v;
        }
        let mut abs = self.roots[0].clone();
        abs.extend(dir_key.split('/').filter(|s| !s.is_empty()));
        let v = matches!(git::inspect_dot_git(&abs), git::DotGit::Repo { .. });
        self.nested_cache.insert(dir_key.to_string(), v);
        v
    }

    /// Where `comps` (a path below the root) lies, like the scan walk.
    fn locate(&mut self, comps: &[String], leaf_is_dir: bool) -> Scope {
        self.locate_with(comps, leaf_is_dir, leaf_is_dir)
    }

    /// [`locate`](Self::locate); `leaf_nested`: whether the leaf itself
    /// counts when it is a nested repository.
    fn locate_with(&mut self, comps: &[String], leaf_is_dir: bool, leaf_nested: bool) -> Scope {
        let n = comps.len();
        let mut keys: Vec<String> = Vec::with_capacity(n);
        for c in comps {
            let k = join_key(keys.last().map_or("", String::as_str), c);
            keys.push(k);
        }
        // A nested repository is never entered, whatever the ignore rules say.
        for (i, k) in keys.iter().enumerate() {
            if (i + 1 < n || leaf_nested) && self.is_nested_repo(k) {
                return Scope::Nested;
            }
        }
        // Directory keys whose `.gitignore` applies to component i.
        let mut dir_keys: Vec<String> = vec![String::new()];
        dir_keys.extend(keys.iter().take(n.saturating_sub(1)).cloned());
        for dk in &dir_keys {
            self.load_level(dk);
        }
        let mut levels: Vec<&Level> = Vec::new();
        for i in 0..n {
            if let Some(Some(l)) = self.dir_cache.get(&dir_keys[i]) {
                levels.push(l);
            }
            let is_dir = i + 1 < n || leaf_is_dir;
            if self.ignored(&levels, &keys[i], is_dir) {
                // `i` is the top of the ignored subtree.
                return Scope::Ignored(keys[n - 1].clone());
            }
        }
        Scope::Tracked
    }

    /// Whether a folder (or file) at `path` could matter to a scan at all:
    /// under the root, not inside `.git/`, not the reserved folder and not
    /// inside a nested repository. For folders that appear, move or vanish:
    /// they may hold ignored files that no event names.
    pub fn in_scope(&mut self, path: &Path, is_dir: bool) -> bool {
        let Some(comps) = self.components(path) else {
            return false;
        };
        let Some(first) = comps.first() else {
            return false;
        };
        if comps.iter().any(|c| self.is_dot_git(c)) || self.is_reserved(first) {
            return false;
        }
        self.locate(&comps, is_dir) != Scope::Nested
    }

    /// Whether the folder `path` is (or lies in) an ignored subtree of this
    /// repository, or lies inside a nested repository (the folder itself
    /// may be one). The watcher ignores a `.git` that appears there (build
    /// output, vendored clones).
    pub fn in_ignored_subtree(&mut self, path: &Path) -> bool {
        let Some(comps) = self.components(path) else {
            return false;
        };
        if comps.is_empty() {
            return false;
        }
        matches!(
            self.locate_with(&comps, true, false),
            Scope::Ignored(_) | Scope::Nested
        )
    }

    /// Classifies `path`. `is_dir` is the kind of the leaf; when it is
    /// `None` (a deleted path) both kinds are tried.
    pub fn classify(&mut self, path: &Path, is_dir: Option<bool>) -> PathClass {
        let Some(comps) = self.components(path) else {
            return PathClass::Irrelevant;
        };
        let Some(first) = comps.first() else {
            return PathClass::Irrelevant;
        };
        if self.is_dot_git(first) {
            let info_exclude = comps.len() == 3
                && comps[1].eq_ignore_ascii_case("info")
                && comps[2].eq_ignore_ascii_case("exclude");
            return if info_exclude {
                PathClass::InfoExclude
            } else {
                PathClass::Irrelevant
            };
        }
        if self.is_reserved(first) {
            return PathClass::Irrelevant;
        }
        if comps.iter().any(|c| self.is_dot_git(c)) {
            // Inside a nested repository's `.git`.
            return PathClass::Irrelevant;
        }
        if comps.last().is_some_and(|n| n == ".gitignore") {
            // Only a `.gitignore` the scan reads: its folder is neither
            // ignored nor inside a nested repository.
            let parent = &comps[..comps.len() - 1];
            let read = parent.is_empty() || self.locate(parent, true) == Scope::Tracked;
            return if read {
                PathClass::IgnoreRules
            } else {
                PathClass::Irrelevant
            };
        }
        let kinds: &[bool] = match is_dir {
            Some(true) => &[true],
            Some(false) => &[false],
            None => &[false, true],
        };
        for &d in kinds {
            if let Scope::Ignored(full) = self.locate(&comps, d)
                && !self.excluded(&full, d)
            {
                return PathClass::Relevant;
            }
        }
        PathClass::Irrelevant
    }
}

/// Result of [`PathMatcher::locate`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Scope {
    /// In or below a nested repository: never scanned.
    Nested,
    /// Ignored (the key of the whole path, for the exclusion check).
    Ignored(String),
    /// Not ignored: tracked by Git, or at least not a candidate.
    Tracked,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::PresetToggles;

    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join(".git")).unwrap();
        d
    }

    fn opts() -> ScanOptions {
        ScanOptions {
            global_excludes: GlobalExcludes::Disabled,
            presets: PresetToggles::all(false),
            ..ScanOptions::default()
        }
    }

    #[test]
    fn classifies_like_the_scanner() {
        let d = repo();
        let r = d.path();
        fs::write(r.join(".gitignore"), "*.log\ntarget/\n!keep.log\n").unwrap();
        fs::create_dir_all(r.join("sub")).unwrap();
        fs::write(r.join("sub/.gitignore"), "*.tmp\n").unwrap();
        let mut o = opts();
        o.custom_patterns = vec!["skipme/".into()];
        let mut m = PathMatcher::new(r, &o).unwrap();
        let c = |m: &mut PathMatcher, p: &str| m.classify(&r.join(p), Some(false));
        assert_eq!(c(&mut m, "a.log"), PathClass::Relevant);
        assert_eq!(c(&mut m, "keep.log"), PathClass::Irrelevant);
        assert_eq!(c(&mut m, "src/main.rs"), PathClass::Irrelevant);
        assert_eq!(c(&mut m, "target/debug/x.o"), PathClass::Relevant);
        assert_eq!(c(&mut m, "sub/x.tmp"), PathClass::Relevant);
        assert_eq!(c(&mut m, "x.tmp"), PathClass::Irrelevant);
        assert_eq!(c(&mut m, "skipme/a.log"), PathClass::Irrelevant);
        assert_eq!(c(&mut m, ".git/HEAD"), PathClass::Irrelevant);
        assert_eq!(c(&mut m, ".git/objects/ab/cd.log"), PathClass::Irrelevant);
        assert_eq!(c(&mut m, ".gitignore"), PathClass::IgnoreRules);
        assert_eq!(c(&mut m, "sub/.gitignore"), PathClass::IgnoreRules);
        assert_eq!(c(&mut m, ".git/info/exclude"), PathClass::InfoExclude);
        assert_eq!(c(&mut m, ".gitignored-backup/x.log"), PathClass::Irrelevant);
        // A deleted ignored directory: kind unknown, the dir-only pattern matches.
        assert_eq!(m.classify(&r.join("target"), None), PathClass::Relevant);
        assert_eq!(
            m.classify(Path::new("/definitely/not/under/root/a.log"), None),
            PathClass::Irrelevant
        );
    }

    #[test]
    fn exclusions_and_reload() {
        let d = repo();
        let r = d.path();
        fs::write(r.join(".gitignore"), "*.log\n").unwrap();
        let mut o = opts();
        o.custom_patterns = vec!["noisy/".into()];
        let mut m = PathMatcher::new(r, &o).unwrap();
        let f = |m: &mut PathMatcher, p: &str| m.classify(&r.join(p), Some(false));
        assert_eq!(f(&mut m, "noisy/a.log"), PathClass::Irrelevant);
        assert_eq!(f(&mut m, "a.dat"), PathClass::Irrelevant);
        fs::write(r.join(".gitignore"), "*.log\n*.dat\n").unwrap();
        // Stale until invalidated.
        assert_eq!(f(&mut m, "a.dat"), PathClass::Irrelevant);
        m.invalidate();
        assert_eq!(f(&mut m, "a.dat"), PathClass::Relevant);
        fs::create_dir_all(r.join(".git/info")).unwrap();
        fs::write(r.join(".git/info/exclude"), "secret.txt\n").unwrap();
        m.reload();
        assert_eq!(f(&mut m, "secret.txt"), PathClass::Relevant);
    }

    #[test]
    fn not_a_repo_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        assert!(PathMatcher::new(d.path(), &opts()).is_err());
    }

    fn nested_repo(at: &Path) {
        fs::create_dir_all(at.join(".git/objects")).unwrap();
        fs::create_dir_all(at.join(".git/refs")).unwrap();
        fs::write(at.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    }

    #[test]
    fn nested_repositories_are_never_relevant_like_the_scanner() {
        let d = repo();
        let r = d.path();
        fs::write(r.join(".gitignore"), "*.log\nvendor/\n").unwrap();
        nested_repo(&r.join("libs/sub"));
        fs::write(r.join("libs/sub/build.log"), "x").unwrap();
        // A nested repo inside an ignored subtree.
        nested_repo(&r.join("vendor/dep"));
        fs::write(r.join("vendor/dep/x.bin"), "x").unwrap();
        fs::write(r.join("vendor/plain.bin"), "x").unwrap();
        let mut m = PathMatcher::new(r, &opts()).unwrap();
        let f = |m: &mut PathMatcher, p: &str| m.classify(&r.join(p), Some(false));
        assert_eq!(f(&mut m, "libs/sub/build.log"), PathClass::Irrelevant);
        assert_eq!(f(&mut m, "libs/sub/a/b.log"), PathClass::Irrelevant);
        assert_eq!(f(&mut m, "vendor/dep/x.bin"), PathClass::Irrelevant);
        assert_eq!(f(&mut m, "vendor/plain.bin"), PathClass::Relevant);
        assert_eq!(f(&mut m, "top.log"), PathClass::Relevant);
        assert!(!m.in_scope(&r.join("libs/sub/newdir"), true));
        assert!(m.in_scope(&r.join("libs/other"), true));
        // The scanner agrees.
        let scan = crate::scanner::scan(r, &opts()).unwrap();
        let paths: Vec<&str> = scan.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"vendor/plain.bin"));
        assert!(
            !paths
                .iter()
                .any(|p| p.contains("libs/sub") || p.contains("dep"))
        );
        // The cache follows changes after `invalidate`.
        fs::remove_dir_all(r.join("libs/sub/.git")).unwrap();
        m.invalidate();
        assert_eq!(f(&mut m, "libs/sub/build.log"), PathClass::Relevant);
    }

    #[test]
    fn gitignore_files_count_only_where_the_scan_reads_them() {
        let d = repo();
        let r = d.path();
        fs::write(r.join(".gitignore"), "target/\n").unwrap();
        nested_repo(&r.join("libs/sub"));
        let mut m = PathMatcher::new(r, &opts()).unwrap();
        let g = |m: &mut PathMatcher, p: &str| m.classify(&r.join(p), Some(false));
        assert_eq!(g(&mut m, ".gitignore"), PathClass::IgnoreRules);
        assert_eq!(g(&mut m, "src/.gitignore"), PathClass::IgnoreRules);
        // Inside an ignored folder, a nested repository, the reserved folder.
        assert_eq!(g(&mut m, "target/.gitignore"), PathClass::Irrelevant);
        assert_eq!(g(&mut m, "target/a/.gitignore"), PathClass::Irrelevant);
        assert_eq!(g(&mut m, "libs/sub/.gitignore"), PathClass::Irrelevant);
        assert_eq!(
            g(&mut m, ".gitignored-backup/.gitignore"),
            PathClass::Irrelevant
        );
        assert_eq!(
            g(&mut m, ".GitIgnored-Backup/x/.gitignore"),
            PathClass::Irrelevant
        );
    }

    #[test]
    fn the_global_excludes_path_is_resolved_once() {
        let d = repo();
        let g = tempfile::tempdir().unwrap();
        let file = g.path().join("global_ignore");
        fs::write(&file, "*.cache\n").unwrap();
        let mut o = opts();
        o.global_excludes = GlobalExcludes::File(file.clone());
        let mut m = PathMatcher::new(d.path(), &o).unwrap();
        let p = d.path().join("x.cache");
        assert_eq!(m.classify(&p, Some(false)), PathClass::Relevant);
        // `reload` re-reads the file at the same path, no lookup again.
        fs::write(&file, "*.other\n").unwrap();
        m.reload();
        assert_eq!(m.classify(&p, Some(false)), PathClass::Irrelevant);
    }
}
