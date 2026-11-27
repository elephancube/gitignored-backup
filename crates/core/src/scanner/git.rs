//! Repository discovery and Git configuration lookups.
//!
//! Spawning the local `git` executable is allowed (no network: only
//! `git config` is ever run). When `git` is not available we fall back to
//! reading files ourselves / the `ignore` crate's gitconfig parser (11.2).

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::ScanError;

/// What we need to know about the repository at the scan root.
#[derive(Debug)]
pub(crate) struct RepoInfo {
    /// The directory holding `info/exclude` and `config` (`$GIT_COMMON_DIR`),
    /// if it could be resolved. `None` when `.git` is a file whose `gitdir:`
    /// target does not exist.
    pub common_dir: Option<PathBuf>,
    pub warnings: Vec<String>,
}

impl RepoInfo {
    /// The root must exist, be a directory, and contain a `.git` folder or
    /// file (11.2). We deliberately do not look in parent folders.
    pub fn discover(root: &Path) -> Result<Self, ScanError> {
        let md = match fs::metadata(root) {
            Ok(md) => md,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ScanError::RootNotFound(root.to_path_buf()));
            }
            Err(source) => {
                return Err(ScanError::Io {
                    path: root.to_path_buf(),
                    source,
                });
            }
        };
        if !md.is_dir() {
            return Err(ScanError::RootNotADirectory(root.to_path_buf()));
        }
        let dot_git = root.join(".git");
        let git_md = match fs::symlink_metadata(&dot_git) {
            Ok(md) => md,
            Err(_) => return Err(ScanError::NotARepoRoot(root.to_path_buf())),
        };
        let mut warnings = Vec::new();
        let git_dir = if git_md.is_dir() {
            Some(dot_git)
        } else {
            // `.git` file: "gitdir: <path>" (submodule or linked worktree).
            match read_gitfile(&dot_git, root) {
                Some(dir) if dir.is_dir() => Some(dir),
                _ => {
                    warnings.push(format!(
                        "could not resolve the gitdir in {}; .git/info/exclude is not used",
                        dot_git.display()
                    ));
                    None
                }
            }
        };
        // Linked worktrees keep info/exclude in the common dir.
        let common_dir = git_dir.map(|dir| match fs::read_to_string(dir.join("commondir")) {
            Ok(s) if !s.trim().is_empty() => {
                let p = PathBuf::from(s.trim());
                if p.is_absolute() { p } else { dir.join(p) }
            }
            _ => dir,
        });
        Ok(Self {
            common_dir,
            warnings,
        })
    }

    pub fn info_exclude(&self) -> Option<PathBuf> {
        self.common_dir
            .as_ref()
            .map(|d| d.join("info").join("exclude"))
    }
}

fn read_gitfile(dot_git: &Path, root: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(dot_git).ok()?;
    let line = text.lines().next()?.trim_start_matches('\u{feff}');
    let rest = line.strip_prefix("gitdir:")?.trim();
    if rest.is_empty() {
        return None;
    }
    let p = PathBuf::from(rest);
    Some(if p.is_absolute() { p } else { root.join(p) })
}

/// Result of running `git config`.
enum GitConfig {
    Value(String),
    Unset,
    /// `git` not on PATH, timed out, or failed.
    Unavailable,
}

/// Environment variables that would redirect or override what `git config`
/// sees (inherited from whoever started the app). They are removed so that
/// the answer is about the scanned repository and the user's normal config.
const GIT_ENV_TO_CLEAR: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs `git -c safe.directory=* -C <root> config <args>`.
///
/// `safe.directory=*` on the command line (a "protected" config scope) makes
/// Git read the repository config even when the folder is owned by another
/// user ("dubious ownership"); otherwise Git silently ignores the repository
/// config and `--get` exits 1, which we would misread as "unset". This is
/// safe here because `git config` only reads values and never runs hooks,
/// fsmonitor or other repository-configured programs.
fn git_config(root: &Path, args: &[&str]) -> GitConfig {
    let mut cmd = Command::new("git");
    cmd.arg("-c")
        .arg("safe.directory=*")
        .arg("-C")
        .arg(root)
        .arg("config")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for var in GIT_ENV_TO_CLEAR {
        cmd.env_remove(var);
    }
    for (key, _) in std::env::vars_os() {
        let k = key.to_string_lossy();
        if k.starts_with("GIT_CONFIG_KEY_") || k.starts_with("GIT_CONFIG_VALUE_") {
            cmd.env_remove(&key);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Some((code, stdout, stderr)) = run_with_timeout(cmd, GIT_TIMEOUT) else {
        return GitConfig::Unavailable;
    };
    if String::from_utf8_lossy(&stderr).contains("dubious ownership") {
        return GitConfig::Unavailable;
    }
    match code {
        Some(0) => {
            let s = String::from_utf8_lossy(&stdout);
            let s = s.trim_end_matches(['\r', '\n']);
            if s.is_empty() {
                GitConfig::Unset
            } else {
                GitConfig::Value(s.to_string())
            }
        }
        // `git config --get` exits with 1 when the key is not set.
        Some(1) => GitConfig::Unset,
        _ => GitConfig::Unavailable,
    }
}

/// Spawns `cmd` and waits at most `timeout`; the child is killed after that.
/// Returns the exit code, stdout and stderr.
fn run_with_timeout(
    mut cmd: Command,
    timeout: Duration,
) -> Option<(Option<i32>, Vec<u8>, Vec<u8>)> {
    let mut child = cmd.spawn().ok()?;
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = reader(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err = reader(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    status.map(|s| (s.code(), stdout, stderr))
}

fn home_dir() -> Option<PathBuf> {
    // Git (also Git for Windows) looks at $HOME first.
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
}

/// Git's default when `core.excludesFile` is unset.
fn default_excludes_file() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|x| !x.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".config")))
        .map(|d| d.join("git").join("ignore"))
}

/// Resolves `core.excludesFile` for [`super::GlobalExcludes::Auto`]. Like
/// Git, the repository config is consulted too (it can set the key).
pub(crate) fn auto_excludes_file(root: &Path) -> Option<PathBuf> {
    match git_config(root, &["--path", "--get", "core.excludesFile"]) {
        GitConfig::Value(v) => {
            let p = PathBuf::from(v);
            // A relative value is relative to git's cwd, i.e. the root.
            Some(if p.is_absolute() { p } else { root.join(p) })
        }
        GitConfig::Unset => default_excludes_file(),
        GitConfig::Unavailable => ignore::gitignore::gitconfig_excludes_path(),
    }
}

fn repo_config_bool(root: &Path, repo: &RepoInfo, key: &str) -> Option<bool> {
    match git_config(root, &["--bool", "--get", &format!("core.{key}")]) {
        GitConfig::Value(v) => Some(v == "true"),
        GitConfig::Unset => None,
        GitConfig::Unavailable => repo
            .common_dir
            .as_ref()
            .and_then(|d| fs::read_to_string(d.join("config")).ok())
            .and_then(|text| parse_core_bool(&text, key)),
    }
}

/// Resolves `core.ignorecase` for [`super::IgnoreCase::Auto`]. Unset means
/// false, as in Git.
pub(crate) fn auto_ignore_case(root: &Path, repo: &RepoInfo) -> bool {
    repo_config_bool(root, repo, "ignorecase").unwrap_or(false)
}

/// Whether Git precomposes file names to NFC before matching. Git only does
/// this on macOS (`core.precomposeUnicode`, written as true by `git init`
/// there; we also treat "unset" as true on macOS). Elsewhere Git matches the
/// raw bytes of the name.
pub(crate) fn auto_precompose_unicode(root: &Path, repo: &RepoInfo) -> bool {
    cfg!(target_os = "macos") && repo_config_bool(root, repo, "precomposeunicode").unwrap_or(true)
}

/// Minimal reader for `[core] <key> = <bool>` in a git config file. Only
/// used when `git` itself is unavailable; `git init` writes these keys in the
/// simple form we can parse.
fn parse_core_bool(text: &str, key: &str) -> Option<bool> {
    let mut in_core = false;
    let mut result = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            let name = line.trim_start_matches('[').split([']', ' ', '"']).next();
            in_core = name.is_some_and(|n| n.eq_ignore_ascii_case("core"));
            continue;
        }
        if !in_core {
            continue;
        }
        let (k, v) = match line.split_once('=') {
            Some((k, v)) => (k.trim(), v.trim()),
            None => (line, "true"),
        };
        if k.eq_ignore_ascii_case(key) {
            let v = v.split(['#', ';']).next().unwrap_or("").trim();
            result = match v.to_ascii_lowercase().as_str() {
                "true" | "yes" | "on" | "1" => Some(true),
                "false" | "no" | "off" | "0" | "" => Some(false),
                _ => result,
            };
        }
    }
    result
}

/// `.git` is never a candidate. Git compares with `fspathcmp`, i.e.
/// case-insensitively only when `core.ignorecase` is true.
pub(crate) fn is_dot_git(name: &OsStr, ignore_case: bool) -> bool {
    if ignore_case {
        name.eq_ignore_ascii_case(".git")
    } else {
        name == ".git"
    }
}

/// What a `.git` entry inside a sub-folder means.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DotGit {
    /// No `.git` entry.
    Absent,
    /// A real repository (Git's `is_nonbare_repository_dir`): Git does not
    /// descend into the folder.
    Repo { git_file: bool },
    /// A `.git` that is not a repository; Git descends normally.
    Invalid { reason: String },
}

/// Replicates Git's check for a nested repository: `.git` is either a
/// directory that passes `is_git_directory`, or a gitfile (`gitdir: <path>`)
/// whose target does.
pub(crate) fn inspect_dot_git(dir: &Path) -> DotGit {
    let dot_git = dir.join(".git");
    let Ok(md) = fs::metadata(&dot_git) else {
        return match fs::symlink_metadata(&dot_git) {
            Ok(_) => DotGit::Invalid {
                reason: ".git is a dangling link".into(),
            },
            Err(_) => DotGit::Absent,
        };
    };
    if md.is_dir() {
        return match is_git_directory(&dot_git) {
            Ok(()) => DotGit::Repo { git_file: false },
            Err(reason) => DotGit::Invalid { reason },
        };
    }
    let Some(target) = read_gitfile(&dot_git, dir) else {
        return DotGit::Invalid {
            reason: ".git file has no valid \"gitdir:\" line".into(),
        };
    };
    match is_git_directory(&target) {
        Ok(()) => DotGit::Repo { git_file: true },
        Err(reason) => DotGit::Invalid {
            reason: format!("gitdir {}: {reason}", target.display()),
        },
    }
}

/// Git's `is_git_directory`: `objects/` and `refs/` exist (in the common dir
/// for linked worktrees) and `HEAD` is a valid ref or object id.
fn is_git_directory(gd: &Path) -> Result<(), String> {
    if !gd.is_dir() {
        return Err("not a directory".into());
    }
    let common = match fs::read_to_string(gd.join("commondir")) {
        Ok(s) if !s.trim().is_empty() => {
            let p = PathBuf::from(s.trim());
            if p.is_absolute() { p } else { gd.join(p) }
        }
        _ => gd.to_path_buf(),
    };
    if !common.join("objects").is_dir() {
        return Err("no objects directory".into());
    }
    if !common.join("refs").is_dir() {
        return Err("no refs directory".into());
    }
    validate_headref(&gd.join("HEAD"))
}

/// Git's `validate_headref`.
fn validate_headref(head: &Path) -> Result<(), String> {
    let md = fs::symlink_metadata(head).map_err(|_| "no HEAD".to_string())?;
    if md.file_type().is_symlink() {
        return match fs::read_link(head) {
            Ok(t) if t.to_string_lossy().starts_with("refs/") => Ok(()),
            _ => Err("HEAD symlink does not point into refs/".into()),
        };
    }
    let data = fs::read(head).map_err(|e| format!("cannot read HEAD: {e}"))?;
    if let Some(rest) = data.strip_prefix(b"ref:") {
        let rest = rest.trim_ascii_start();
        if rest.starts_with(b"refs/") {
            return Ok(());
        }
        return Err("HEAD is not a ref to refs/".into());
    }
    let hex = data.iter().take_while(|b| b.is_ascii_hexdigit()).count();
    if hex == 40 || hex == 64 {
        Ok(())
    } else {
        Err("HEAD is neither a ref nor an object id".into())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{DotGit, inspect_dot_git, parse_core_bool};

    #[test]
    fn parses_core_ignorecase() {
        let cfg = "[core]\n\trepositoryformatversion = 0\n\tignorecase = true\n[remote \"o\"]\n\tignorecase = false\n";
        assert_eq!(parse_core_bool(cfg, "ignorecase"), Some(true));
        assert_eq!(parse_core_bool("[core]\n", "ignorecase"), None);
        assert_eq!(
            parse_core_bool("[Core]\nIgnoreCase = off\n", "ignorecase"),
            Some(false)
        );
    }

    #[test]
    fn nested_repo_validity() {
        let d = tempfile::tempdir().unwrap();
        let mk = |rel: &str, content: Option<&str>| {
            let p = d.path().join(rel);
            match content {
                Some(c) => {
                    fs::create_dir_all(p.parent().unwrap()).unwrap();
                    fs::write(p, c).unwrap();
                }
                None => fs::create_dir_all(p).unwrap(),
            }
        };
        mk("absent", None);
        assert_eq!(inspect_dot_git(&d.path().join("absent")), DotGit::Absent);

        mk("empty/.git", None);
        assert!(matches!(
            inspect_dot_git(&d.path().join("empty")),
            DotGit::Invalid { .. }
        ));

        mk("real/.git/objects", None);
        mk("real/.git/refs", None);
        mk("real/.git/HEAD", Some("ref: refs/heads/main\n"));
        assert_eq!(
            inspect_dot_git(&d.path().join("real")),
            DotGit::Repo { git_file: false }
        );

        mk("detached/.git/objects", None);
        mk("detached/.git/refs", None);
        mk("detached/.git/HEAD", Some(&format!("{}\n", "a".repeat(40))));
        assert_eq!(
            inspect_dot_git(&d.path().join("detached")),
            DotGit::Repo { git_file: false }
        );

        mk("badhead/.git/objects", None);
        mk("badhead/.git/refs", None);
        mk("badhead/.git/HEAD", Some("garbage\n"));
        assert!(matches!(
            inspect_dot_git(&d.path().join("badhead")),
            DotGit::Invalid { .. }
        ));

        mk("garbage/.git", Some("garbage"));
        assert!(matches!(
            inspect_dot_git(&d.path().join("garbage")),
            DotGit::Invalid { .. }
        ));
        mk("missing/.git", Some("gitdir: ../nowhere\n"));
        assert!(matches!(
            inspect_dot_git(&d.path().join("missing")),
            DotGit::Invalid { .. }
        ));
        mk("sub/.git", Some("gitdir: ../real/.git\n"));
        assert_eq!(
            inspect_dot_git(&d.path().join("sub")),
            DotGit::Repo { git_file: true }
        );
    }
}
