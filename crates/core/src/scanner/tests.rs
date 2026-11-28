//! Scanner tests. Temp folders and dummy data only; never the developer's
//! real global git config (global excludes are injected or disabled).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use unicode_normalization::UnicodeNormalization;

use super::*;

pub(super) fn repo() -> TempDir {
    let d = tempfile::tempdir().expect("tempdir");
    fs::create_dir(d.path().join(".git")).unwrap();
    d
}

pub(super) fn put(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, content).unwrap();
}

pub(super) fn mkdir(root: &Path, rel: &str) {
    fs::create_dir_all(root.join(rel)).unwrap();
}

/// Hermetic options: no global excludes, case-sensitive, presets off.
pub(super) fn base() -> ScanOptions {
    ScanOptions {
        global_excludes: GlobalExcludes::Disabled,
        ignore_case: IgnoreCase::Sensitive,
        presets: PresetToggles::all(false),
        ..Default::default()
    }
}

pub(super) fn run(root: &Path, opts: &ScanOptions) -> ScanResult {
    scan(root, opts).expect("scan")
}

pub(super) fn files(r: &ScanResult) -> Vec<&str> {
    r.entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| e.path.as_str())
        .collect()
}

fn reason<'a>(r: &'a ScanResult, path: &str) -> Option<&'a SkipReason> {
    r.skipped.iter().find(|s| s.path == path).map(|s| &s.reason)
}

#[test]
fn nested_gitignore() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "*.txt\nsecret\n");
    put(root, "sub/.gitignore", "local.json\n!keep.txt\n");
    put(root, "a.txt", "");
    put(root, "secret", "");
    put(root, "sub/keep.txt", "");
    put(root, "sub/drop.txt", "");
    put(root, "sub/local.json", "");
    put(root, "local.json", "");
    put(root, "sub/deep/keep.txt", "");
    let r = run(root, &base());
    assert_eq!(
        files(&r),
        ["a.txt", "secret", "sub/drop.txt", "sub/local.json"]
    );
    assert_eq!(r.gitignore_count, 2);
    assert!(r.gitignore_found);
}

#[test]
fn negation() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "*.tmp\n!important.tmp\n");
    put(root, "a.tmp", "");
    put(root, "important.tmp", "");
    put(root, "x/important.tmp", "");
    assert_eq!(files(&run(root, &base())), ["a.tmp"]);
}

#[test]
fn negation_inside_ignored_dir_does_not_reinclude() {
    let d = repo();
    let root = d.path();
    // `out/` ignores the directory itself, so neither the `!` line nor a
    // .gitignore inside it can bring files back (they stay ignored => backed up).
    put(root, ".gitignore", "out/\n!out/keep.txt\n");
    put(root, "out/a.txt", "");
    put(root, "out/keep.txt", "");
    put(root, "out/inner/.gitignore", "!*\n");
    put(root, "out/inner/b.txt", "");
    let r = run(root, &base());
    assert_eq!(
        files(&r),
        [
            "out/a.txt",
            "out/inner/.gitignore",
            "out/inner/b.txt",
            "out/keep.txt"
        ]
    );
    // The .gitignore inside the ignored dir is not read.
    assert_eq!(r.gitignore_count, 1);
}

#[test]
fn negation_works_when_only_contents_are_ignored() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "tmp/*\n!tmp/keep.txt\n");
    put(root, "tmp/a.txt", "");
    put(root, "tmp/keep.txt", "");
    assert_eq!(files(&run(root, &base())), ["tmp/a.txt"]);
}

#[test]
fn trailing_slash_matches_directories_only() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "cache/\n");
    put(root, "cache/x.bin", "");
    put(root, "sub/cache", "a file, not a dir");
    put(root, "sub/cache2/cache/y.bin", "");
    let r = run(root, &base());
    assert_eq!(files(&r), ["cache/x.bin", "sub/cache2/cache/y.bin"]);
}

#[test]
fn anchored_vs_unanchored() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "/foo\nbar\n");
    put(root, "sub/.gitignore", "/baz\n");
    for p in [
        "foo",
        "sub/foo",
        "bar",
        "sub/bar",
        "baz",
        "sub/baz",
        "sub/x/baz",
    ] {
        put(root, p, "");
    }
    assert_eq!(
        files(&run(root, &base())),
        ["bar", "foo", "sub/bar", "sub/baz"]
    );
}

#[test]
fn double_star() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "**/gen/*.out\nlogs/**\na/**/z\n");
    for p in [
        "gen/1.out",
        "src/gen/2.out",
        "src/gen/deep/3.out",
        "logs/x/y.txt",
        "a/z",
        "a/b/c/z",
        "b/a/z",
    ] {
        put(root, p, "");
    }
    assert_eq!(
        files(&run(root, &base())),
        [
            "a/b/c/z",
            "a/z",
            "gen/1.out",
            "logs/x/y.txt",
            "src/gen/2.out"
        ]
    );
}

#[test]
fn info_exclude() {
    let d = repo();
    let root = d.path();
    put(root, ".git/info/exclude", "# comment\nexcluded.txt\n");
    put(root, ".gitignore", "!sub/excluded.txt\n");
    put(root, "excluded.txt", "");
    put(root, "sub/excluded.txt", "");
    put(root, "other.txt", "");
    // .gitignore whitelists beat info/exclude.
    assert_eq!(files(&run(root, &base())), ["excluded.txt"]);
}

#[test]
fn linked_worktree_reads_common_info_exclude() {
    let base_dir = tempfile::tempdir().unwrap();
    let main_git = base_dir.path().join("main/.git");
    let wt_git = main_git.join("worktrees/wt");
    fs::create_dir_all(&wt_git).unwrap();
    fs::write(wt_git.join("commondir"), "../..\n").unwrap();
    put(&main_git, "info/exclude", "from-common.txt\n");
    let root = base_dir.path().join("wt");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();
    put(&root, "from-common.txt", "");
    assert_eq!(files(&run(&root, &base())), ["from-common.txt"]);
}

#[test]
fn global_excludes_on_and_off() {
    let d = repo();
    let root = d.path();
    let cfg = tempfile::tempdir().unwrap();
    let global = cfg.path().join("ignore");
    fs::write(&global, "*.bak\n").unwrap();
    put(root, ".gitignore", "!keep.bak\n");
    put(root, "foo.bak", "");
    put(root, "keep.bak", "");

    let mut opts = base();
    opts.global_excludes = GlobalExcludes::File(global.clone());
    let r = run(root, &opts);
    assert_eq!(files(&r), ["foo.bak"]);
    assert_eq!(r.global_excludes_file.as_deref(), Some(global.as_path()));

    opts.global_excludes = GlobalExcludes::Disabled;
    let r = run(root, &opts);
    assert!(files(&r).is_empty());
    assert_eq!(r.global_excludes_file, None);

    opts.global_excludes = GlobalExcludes::File(cfg.path().join("missing"));
    let r = run(root, &opts);
    assert!(files(&r).is_empty());
    assert_eq!(r.warnings.len(), 1);
}

#[test]
fn presets_per_category() {
    let d = repo();
    let root = d.path();
    put(
        root,
        ".gitignore",
        "node_modules/\n.venv/\ntarget/\n.DS_Store\n*.log\nvendor/\nkeep.txt\n",
    );
    put(root, "node_modules/a/index.js", "");
    put(root, ".venv/lib/x.py", "");
    put(root, "target/debug/app", "");
    put(root, ".DS_Store", "");
    put(root, "debug.log", "");
    put(root, "vendor/node_modules/b.js", "");
    put(root, "vendor/c.js", "");
    put(root, "keep.txt", "");

    let mut opts = base();
    opts.presets = PresetToggles::default();
    let r = run(root, &opts);
    assert_eq!(files(&r), ["keep.txt", "vendor/c.js"]);
    let cat = |p: &str| match reason(&r, p) {
        Some(SkipReason::Preset { category, .. }) => Some(*category),
        _ => None,
    };
    assert_eq!(cat("node_modules"), Some(PresetCategory::JavaScript));
    assert_eq!(cat("vendor/node_modules"), Some(PresetCategory::JavaScript));
    assert_eq!(cat(".venv"), Some(PresetCategory::Python));
    assert_eq!(cat("target"), Some(PresetCategory::RustJava));
    assert_eq!(cat(".DS_Store"), Some(PresetCategory::Other));
    assert_eq!(cat("debug.log"), Some(PresetCategory::Other));
    // Excluded directories are reported once, not file by file.
    assert!(reason(&r, "node_modules/a/index.js").is_none());

    opts.presets.javascript = false;
    let r = run(root, &opts);
    assert_eq!(
        files(&r),
        [
            "keep.txt",
            "node_modules/a/index.js",
            "vendor/c.js",
            "vendor/node_modules/b.js"
        ]
    );
    assert!(reason(&r, ".venv").is_some());

    opts.presets = PresetToggles {
        javascript: true,
        python: false,
        rust_java: false,
        other: false,
    };
    let r = run(root, &opts);
    assert_eq!(
        files(&r),
        [
            ".DS_Store",
            ".venv/lib/x.py",
            "debug.log",
            "keep.txt",
            "target/debug/app",
            "vendor/c.js"
        ]
    );
}

#[test]
fn preset_applies_to_ignored_file_under_non_ignored_preset_dir() {
    let d = repo();
    let root = d.path();
    put(root, "dist/.gitignore", "*.map\n");
    put(root, "dist/a.map", "");
    let mut opts = base();
    opts.presets.javascript = true;
    let r = run(root, &opts);
    assert!(files(&r).is_empty());
    assert!(matches!(
        reason(&r, "dist/a.map"),
        Some(SkipReason::Preset {
            category: PresetCategory::JavaScript,
            ..
        })
    ));
}

#[test]
fn custom_patterns() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "*.sqlite\ndata/\nnotes.md\n");
    put(root, "db.sqlite", "");
    put(root, "data/x.csv", "");
    put(root, "notes.md", "");
    let mut opts = base();
    opts.custom_patterns = vec!["*.sqlite".into(), "/data/".into()];
    let r = run(root, &opts);
    assert_eq!(files(&r), ["notes.md"]);
    assert_eq!(
        reason(&r, "data"),
        Some(&SkipReason::CustomPattern {
            pattern: "/data/".into()
        })
    );
    assert!(matches!(
        reason(&r, "db.sqlite"),
        Some(SkipReason::CustomPattern { .. })
    ));

    // Braces are literals in Git, so `a{b` is a valid pattern.
    assert!(validate_patterns(&["a{b".to_string(), "*.{a,b}".to_string()]).is_ok());
    assert!(validate_patterns(&["[z-a]".to_string()]).is_err());
    opts.custom_patterns = vec!["[z-a]".into()];
    assert!(matches!(
        scan(root, &opts),
        Err(ScanError::InvalidPattern { .. })
    ));
}

#[test]
fn size_limit() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "*.bin\n");
    put(root, "big.bin", &"x".repeat(2000));
    put(root, "edge.bin", &"x".repeat(100));
    put(root, "small.bin", "x");
    let mut opts = base();
    opts.max_file_size = Some(100);
    let r = run(root, &opts);
    assert_eq!(files(&r), ["edge.bin", "small.bin"]);
    assert_eq!(
        reason(&r, "big.bin"),
        Some(&SkipReason::TooLarge {
            size: 2000,
            limit: 100
        })
    );
    assert_eq!(r.summary.total_size, 101);
    assert_eq!(r.summary.file_count, 2);
    assert_eq!(r.summary.skipped_count, 1);
}

#[cfg(unix)]
pub(super) fn make_symlink(target: &Path, link: &Path, _is_dir: bool) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
pub(super) fn make_symlink(target: &Path, link: &Path, is_dir: bool) -> std::io::Result<()> {
    if is_dir {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

#[test]
fn symlinks_are_skipped() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "*.log\nlinked/\nlinkdir\n");
    put(root, "real.txt", "data");
    put(root, "realdir/inner.log", "");
    if !symlink_or_skip(
        &root.join("real.txt"),
        &root.join("link.log"),
        false,
        "symlinks_are_skipped",
    ) {
        return;
    }
    make_symlink(&root.join("realdir"), &root.join("linkdir"), true).unwrap();
    // A link inside an ignored directory is not copied either.
    put(root, "linked/file.txt", "");
    make_symlink(&root.join("real.txt"), &root.join("linked/l.txt"), false).unwrap();

    let r = run(root, &base());
    assert_eq!(files(&r), ["linked/file.txt", "realdir/inner.log"]);
    assert_eq!(reason(&r, "link.log"), Some(&SkipReason::Link));
    assert_eq!(reason(&r, "linkdir"), Some(&SkipReason::Link));
    assert_eq!(reason(&r, "linked/l.txt"), Some(&SkipReason::Link));
}

/// Creates a symlink. Only on Windows may this be skipped (creating symlinks
/// needs Developer Mode or admin rights there); on Unix (incl. macOS CI) a
/// failure is a test failure, so the symlink tests really run.
pub(super) fn symlink_or_skip(target: &Path, link: &Path, is_dir: bool, test: &str) -> bool {
    match make_symlink(target, link, is_dir) {
        Ok(()) => true,
        Err(e) if cfg!(windows) => {
            eprintln!("SKIP {test}: cannot create symlink on Windows ({e})");
            false
        }
        Err(e) => panic!("cannot create symlink: {e}"),
    }
}

#[test]
fn symlinked_gitignore_is_not_read() {
    let d = repo();
    let root = d.path();
    put(root, "rules.txt", "*.log\n");
    put(root, "a.log", "");
    if !symlink_or_skip(
        &root.join("rules.txt"),
        &root.join(".gitignore"),
        false,
        "symlinked_gitignore_is_not_read",
    ) {
        return;
    }
    let r = run(root, &base());
    assert!(files(&r).is_empty());
    assert_eq!(r.gitignore_count, 0);
    assert!(!r.gitignore_found);
    assert_eq!(r.warnings.len(), 1);
}

#[cfg(windows)]
#[test]
fn junction_is_skipped() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "junc\n");
    put(root, "target_dir/a.txt", "");
    let status = Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(root.join("junc"))
        .arg(root.join("target_dir"))
        .output();
    match status {
        Ok(o) if o.status.success() => {}
        other => {
            eprintln!("SKIP junction_is_skipped: mklink /J failed ({other:?})");
            return;
        }
    }
    // A junction is a reparse point (IO_REPARSE_TAG_MOUNT_POINT, a name
    // surrogate) and std reports it as a symlink; that is what `kind_of`
    // relies on to tell links from cloud/dedup reparse points.
    use std::os::windows::fs::MetadataExt;
    let md = fs::symlink_metadata(root.join("junc")).unwrap();
    assert_ne!(md.file_attributes() & 0x400, 0, "expected a reparse point");
    assert!(md.file_type().is_symlink());
    assert!(!md.file_type().is_dir());
    let r = run(root, &base());
    assert!(files(&r).is_empty());
    assert_eq!(reason(&r, "junc"), Some(&SkipReason::Link));
}

#[test]
fn japanese_and_space_paths() {
    let d = repo();
    let root = d.path();
    put(
        root,
        ".gitignore",
        "日本語 フォルダ/\nmy file.txt\n秘密*.json\n",
    );
    put(root, "日本語 フォルダ/設定 ファイル.json", "{}");
    put(root, "sub dir/my file.txt", "");
    put(root, "秘密の鍵.json", "");
    put(root, "公開.json", "");
    assert_eq!(
        files(&run(root, &base())),
        [
            "sub dir/my file.txt",
            "日本語 フォルダ/設定 ファイル.json",
            "秘密の鍵.json"
        ]
    );
}

#[test]
fn paths_are_nfc() {
    let d = repo();
    let root = d.path();
    // "パ" spelled as ハ + combining handakuten, and "é" as e + combining acute.
    let nfd = "dir\u{30cf}\u{309a}/cafe\u{0301}.log";
    put(root, ".gitignore", "*.log\n");
    put(root, nfd, "x");
    let r = run(root, &base());
    assert_eq!(files(&r), ["dir\u{30d1}/caf\u{e9}.log"]);
    let e = &r.entries[0];
    assert!(
        e.source_path.is_file(),
        "source_path must point to the real file"
    );
}

#[test]
fn empty_dirs() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "empty_ignored/\nparent/\n");
    mkdir(root, "empty_ignored");
    mkdir(root, "empty_tracked");
    mkdir(root, "parent/child_empty");
    let r = run(root, &base());
    let dirs: Vec<&str> = r
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::EmptyDir)
        .map(|e| e.path.as_str())
        .collect();
    assert_eq!(dirs, ["empty_ignored", "parent/child_empty"]);
    assert_eq!(r.summary.empty_dir_count, 2);
}

#[test]
fn nested_repos_are_not_descended() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "*.log\nvendor/\n");
    fake_git_dir(&root.join("sub/.git"));
    put(root, "sub/x.log", "");
    // Submodule: gitfile pointing into the superproject's .git/modules.
    fake_git_dir(&root.join(".git/modules/module"));
    put(root, "module/.git", "gitdir: ../.git/modules/module\n");
    put(root, "module/y.log", "");
    put(root, "vendor/a.txt", "");
    fake_git_dir(&root.join("vendor/lib/.git"));
    put(root, "vendor/lib/z.txt", "");
    put(root, "top.log", "");
    let r = run(root, &base());
    assert_eq!(files(&r), ["top.log", "vendor/a.txt"]);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(
        r.nested_repos,
        [
            NestedRepo {
                path: "module".into(),
                git_file: true,
                ignored: false
            },
            NestedRepo {
                path: "sub".into(),
                git_file: false,
                ignored: false
            },
            NestedRepo {
                path: "vendor/lib".into(),
                git_file: false,
                ignored: true
            },
        ]
    );
    assert_eq!(r.summary.nested_repo_count, 3);
}

/// Minimal valid git directory (what Git's `is_git_directory` checks).
pub(super) fn fake_git_dir(dir: &Path) {
    fs::create_dir_all(dir.join("objects")).unwrap();
    fs::create_dir_all(dir.join("refs")).unwrap();
    fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
}

#[test]
fn invalid_dot_git_is_descended_like_git() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "vendor/\n*.log\n");
    mkdir(root, "sub/.git");
    put(root, "sub/x.log", "");
    mkdir(root, "vendor/lib/.git");
    put(root, "vendor/lib/z.txt", "");
    put(root, "vendor/m/.git", "garbage");
    put(root, "vendor/m/y.txt", "");
    put(
        root,
        "vendor/gone/.git",
        "gitdir: ../../.git/modules/gone\n",
    );
    put(root, "vendor/gone/w.txt", "");
    let r = run(root, &base());
    assert_eq!(
        files(&r),
        [
            "sub/x.log",
            "vendor/gone/w.txt",
            "vendor/lib/z.txt",
            "vendor/m/y.txt"
        ]
    );
    assert!(r.nested_repos.is_empty());
    assert_eq!(r.warnings.len(), 4, "{:?}", r.warnings);
}

#[test]
fn dot_git_name_follows_ignore_case() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "*.cfg\n");
    put(root, "sub/.GIT", "x");
    put(root, "sub/a.cfg", "");
    // Case-insensitive (Windows/macOS default): `.GIT` is Git's own entry.
    let mut opts = base();
    opts.ignore_case = IgnoreCase::Insensitive;
    let r = run(root, &opts);
    assert_eq!(files(&r), ["sub/a.cfg"]);
    // Case-sensitive: `.GIT` is an ordinary name (not ignored here, so it is
    // simply not a backup candidate) and nothing is silently swallowed.
    put(root, ".gitignore", "*.cfg\n.GIT\n");
    let r = run(root, &base());
    assert_eq!(files(&r), ["sub/.GIT", "sub/a.cfg"]);
}

#[test]
fn braces_are_literal() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "*.{a,b}\nx{y\n{{cookiecutter.slug}}/\n");
    for p in [
        "k.a",
        "k.b",
        "k.{a,b}",
        "x{y",
        "{{cookiecutter.slug}}/.env",
        "{{cookiecutter.slug}}/data.db",
    ] {
        put(root, p, "");
    }
    let r = run(root, &base());
    assert_eq!(
        files(&r),
        [
            "k.{a,b}",
            "x{y",
            "{{cookiecutter.slug}}/.env",
            "{{cookiecutter.slug}}/data.db"
        ]
    );
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
}

#[test]
fn bracket_escapes() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "[]]x\n[!]]y\n[\\]]z\na[/]b\n");
    for p in ["]x", "]y", "ay", "]z", "a/b"] {
        put(root, p, "");
    }
    // `[!]]y` matches "ay" (not "]y"); `a[/]b` never matches "a/b".
    assert_eq!(files(&run(root, &base())), ["]x", "]z", "ay"]);
}

#[test]
fn bom_and_crlf_in_gitignore() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "\u{feff}first.txt\r\nsecond.txt\r\n");
    put(root, "first.txt", "");
    put(root, "second.txt", "");
    put(root, "third.txt", "");
    assert_eq!(files(&run(root, &base())), ["first.txt", "second.txt"]);
}

#[cfg(not(target_os = "macos"))]
#[test]
fn matching_uses_raw_unicode_names() {
    // Outside macOS, Git matches raw bytes: an NFD pattern matches only the
    // NFD name, an NFC pattern only the NFC name. Output paths are NFC.
    let d = repo();
    let root = d.path();
    let nfd_txt = "cafe\u{301}.txt";
    let nfd_log = "cafe\u{301}.log";
    put(root, ".gitignore", &format!("{nfd_txt}\ncaf\u{e9}.log\n"));
    put(root, nfd_txt, "");
    put(root, nfd_log, "");
    let r = run(root, &base());
    assert_eq!(files(&r), ["caf\u{e9}.txt"]);
}

#[test]
fn normalization_collisions_are_reported() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "*.txt\n");
    put(root, "caf\u{e9}.txt", "nfc");
    put(root, "cafe\u{301}.txt", "nfd");
    if fs::read_dir(root).unwrap().count() != 4 {
        eprintln!("SKIP normalization_collisions_are_reported: file system unifies NFC/NFD");
        return;
    }
    let r = run(root, &base());
    assert_eq!(files(&r), ["caf\u{e9}.txt"]);
    assert_eq!(
        reason(&r, "caf\u{e9}.txt"),
        Some(&SkipReason::NameCollision)
    );
    assert_eq!(r.warnings.len(), 1);
    // The NFC-named file is the one kept.
    assert_eq!(fs::read(&r.entries[0].source_path).unwrap(), b"nfc");
}

#[cfg(windows)]
fn verbatim(p: &Path) -> PathBuf {
    let mut s = std::ffi::OsString::from(r"\\?\");
    s.push(p.as_os_str());
    PathBuf::from(s)
}

#[cfg(windows)]
#[test]
fn windows_trailing_dot_and_space_names() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "sp*\ndot*\n");
    let v = verbatim(root);
    fs::write(v.join("sp"), "12345").unwrap();
    fs::write(v.join("sp "), "a different content!!!!").unwrap();
    fs::write(v.join("dot."), "xyz").unwrap();
    fs::create_dir(v.join("dd.")).unwrap();
    fs::write(v.join("dd.").join("in.txt"), "").unwrap();
    let r = run(root, &base());
    assert_eq!(files(&r), ["dot.", "sp", "sp "]);
    assert!(r.skipped.is_empty(), "{:?}", r.skipped);
    for e in &r.entries {
        let data = fs::read(&e.source_path).unwrap();
        assert_eq!(data.len() as u64, e.size, "{}", e.path);
    }
    let sp = r.entries.iter().find(|e| e.path == "sp ").unwrap();
    assert_eq!(sp.size, 23);
    assert_eq!(
        fs::read(&sp.source_path).unwrap(),
        b"a different content!!!!"
    );
}

#[test]
fn long_paths() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "deep/\n");
    let mut rel = String::from("deep");
    while rel.len() < 300 {
        rel.push_str("/directory-name-of-some-length");
    }
    #[cfg(windows)]
    let base_dir = verbatim(root);
    #[cfg(not(windows))]
    let base_dir = root.to_path_buf();
    let dir = base_dir.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("file.txt"), "long").unwrap();
    let r = run(root, &base());
    let expected = format!("{rel}/file.txt");
    assert_eq!(files(&r), [expected.as_str()]);
    assert_eq!(fs::read(&r.entries[0].source_path).unwrap(), b"long");
}

#[test]
fn root_need_not_be_a_repo_root() {
    let d = tempfile::tempdir().unwrap();
    // A folder without repositories scans to nothing (no error): the run
    // refuses it later (11.2).
    let r = run(d.path(), &base());
    assert!(r.repos.is_empty());
    assert!(r.entries.is_empty());
    assert!(validate_root(d.path()).is_err());
    // Parent folders are never searched: a sub folder of a repository holds
    // no repository.
    fs::create_dir(d.path().join(".git")).unwrap();
    mkdir(d.path(), "sub");
    assert!(run(&d.path().join("sub"), &base()).repos.is_empty());
    assert!(matches!(
        scan(&d.path().join("missing"), &base()),
        Err(ScanError::RootNotFound(_))
    ));
    put(d.path(), "file", "");
    assert!(matches!(
        scan(&d.path().join("file"), &base()),
        Err(ScanError::RootNotADirectory(_))
    ));
    assert!(validate_root(d.path()).is_ok());
    let r = run(d.path(), &base());
    assert_eq!(r.repos.len(), 1);
    assert_eq!(r.repos[0].path, "");
}

#[test]
fn reserved_dir_collision() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", ".gitignored-backup/\n");
    put(root, ".gitignored-backup/manifest.json", "");
    put(root, "sub/.gitignored-backup/x", "");
    let r = run(root, &base());
    assert_eq!(files(&r), ["sub/.gitignored-backup/x"]);
    assert_eq!(
        reason(&r, ".gitignored-backup"),
        Some(&SkipReason::ReservedName)
    );
}

#[test]
fn secret_flags() {
    let d = repo();
    let root = d.path();
    put(
        root,
        ".gitignore",
        ".env*\n*.pem\nconfig/\nnotes.txt\n*.secret\nid_rsa\n",
    );
    for p in [
        ".env",
        ".env.local",
        ".env.example",
        ".env.sample",
        "server.pem",
        "config/credentials.json",
        "config/service-account-prod.json",
        "config/app.json",
        "notes.txt",
        "x.secret",
        "id_rsa",
    ] {
        put(root, p, "dummy");
    }
    let mut opts = base();
    opts.extra_secret_patterns = vec!["*.secret".into()];
    let r = run(root, &opts);
    let secret: BTreeSet<&str> = r
        .entries
        .iter()
        .filter(|e| e.is_secret)
        .map(|e| e.path.as_str())
        .collect();
    let expected: BTreeSet<&str> = [
        ".env",
        ".env.local",
        "server.pem",
        "config/credentials.json",
        "config/service-account-prod.json",
        "x.secret",
        "id_rsa",
    ]
    .into();
    assert_eq!(secret, expected);
    assert_eq!(r.entries.len(), 11);
    assert_eq!(r.summary.secret_count, 7);
}

#[test]
fn no_gitignore_flag() {
    let d = repo();
    let root = d.path();
    put(root, ".git/info/exclude", "*.log\n");
    put(root, "a.log", "");
    let r = run(root, &base());
    assert_eq!(files(&r), ["a.log"]);
    assert!(!r.gitignore_found);
    assert_eq!(r.gitignore_count, 0);

    put(root, "deep/er/.gitignore", "x\n");
    let r = run(root, &base());
    assert!(r.gitignore_found);
}

#[test]
fn ignore_case_option() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "*.LOG\n");
    put(root, "a.log", "");
    assert!(files(&run(root, &base())).is_empty());
    let mut opts = base();
    opts.ignore_case = IgnoreCase::Insensitive;
    let r = run(root, &opts);
    assert_eq!(files(&r), ["a.log"]);
    assert!(r.ignore_case);
}

#[test]
fn entry_metadata() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "a.bin\n");
    put(root, "a.bin", "12345");
    let r = run(root, &base());
    let e = &r.entries[0];
    assert_eq!(e.size, 5);
    let expected = fs::metadata(root.join("a.bin"))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;
    assert_eq!(e.mtime_ns, expected);
    assert!(e.source_path.ends_with("a.bin") && e.source_path.is_file());
}

// ---------------------------------------------------------------------------
// Cross-check against real Git.

pub(super) struct Sandbox {
    pub(super) home: PathBuf,
}

impl Sandbox {
    /// `git` with the user's global/system config and env overrides hidden.
    pub(super) fn git(&self, repo: &Path) -> Command {
        let mut c = Command::new("git");
        c.current_dir(repo)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("xdg"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.home.join("gitconfig"));
        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_CONFIG",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_SYSTEM",
        ] {
            c.env_remove(var);
        }
        c
    }

    pub(super) fn run(&self, repo: &Path, args: &[&str]) -> Vec<u8> {
        let out = self.git(repo).args(args).output().expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }
}

pub(super) fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn matches_git_ls_files() {
    if !git_available() {
        eprintln!("SKIP matches_git_ls_files: git is not available");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let sandbox = Sandbox {
        home: tmp.path().join("home"),
    };
    fs::create_dir_all(sandbox.home.join("xdg/git")).unwrap();
    fs::write(sandbox.home.join("gitconfig"), "").unwrap();
    let global = sandbox.home.join("global-ignore");
    fs::write(&global, "*.bak\n").unwrap();

    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    sandbox.run(&root, &["-c", "init.defaultBranch=main", "init", "-q"]);

    put(
        &root,
        ".gitignore",
        "*.log\n/anchored.txt\nbuild/\n!build/keep.txt\ntmp/*\n!tmp/keep.txt\n\
         **/gen/*.out\nlogs/**\ncache/\n.env*\n!keep.bak\n日本語 フォルダ/\nempty/\n\
         *.{a,b}\n{{cookiecutter.slug}}/\n[\\]]z\nsp*\ndot*\nignored_parent/\n\
         cafe\u{301}.txt\ncaf\u{e9}.dat\n",
    );
    put(&root, "sub/.gitignore", "local.json\n!keep.log\n");
    put(&root, "sub/deeper/.gitignore", "data*\n");
    put(&root, ".git/info/exclude", "by-info.txt\n");
    for p in [
        "README.md",
        "src/main.rs",
        "anchored.txt",
        "sub/anchored.txt",
        "build/a.txt",
        "build/keep.txt",
        "build/tracked.txt",
        "build/inner/x",
        "tmp/a",
        "tmp/keep.txt",
        "src/gen/x.out",
        "gen/y.out",
        "a/b/gen/z.out",
        "logs/a/b.txt",
        "app.log",
        "Upper.LOG",
        "sub/keep.log",
        "sub/other.log",
        "sub/local.json",
        "sub/other.json",
        "sub/deeper/data1",
        "sub/deeper/nodata",
        "by-info.txt",
        "sub/by-info.txt",
        "foo.bak",
        "keep.bak",
        "日本語 フォルダ/秘密.txt",
        "with space/file name.log",
        "cache/x",
        "sub/cache",
        ".env",
        ".env.example",
        // Braces and brackets are wildmatch, not globset, syntax.
        "k.a",
        "k.{a,b}",
        "{{cookiecutter.slug}}/data.db",
        "]z",
        "z",
        // Invalid nested .git: Git descends.
        "bad/x.log",
        "badfile/y.log",
        // Valid nested repositories: Git does not descend.
        "nestedok/x.log",
        "ignored_parent/a.txt",
        "ignored_parent/inner/b.txt",
        // Raw (non-precomposed) matching outside macOS.
        "cafe\u{301}.txt",
        "cafe\u{301}.dat",
    ] {
        put(&root, p, "dummy");
    }
    mkdir(&root, "bad/.git");
    put(&root, "badfile/.git", "garbage");
    sandbox.run(&root.join("nestedok"), &["init", "-q"]);
    sandbox.run(&root.join("ignored_parent/inner"), &["init", "-q"]);
    #[cfg(windows)]
    {
        // Names Win32 would normalize; Git for Windows handles them.
        let v = verbatim(&root);
        fs::write(v.join("sp"), "12345").unwrap();
        fs::write(v.join("sp "), "other content").unwrap();
        fs::write(v.join("dot."), "").unwrap();
        fs::create_dir(v.join("dd.")).unwrap();
        fs::write(v.join("dd.").join("in.txt"), "").unwrap();
    }
    put(&root, "build/inner/.gitignore", "!x\n");
    mkdir(&root, "empty");
    sandbox.run(
        &root,
        &[
            "-c",
            "core.autocrlf=false",
            "add",
            "README.md",
            "src/main.rs",
        ],
    );
    sandbox.run(
        &root,
        &[
            "-c",
            "core.autocrlf=false",
            "add",
            "-f",
            "build/tracked.txt",
        ],
    );

    let excludes = format!("core.excludesFile={}", global.display());
    let mut expected = BTreeSet::new();
    for which in ["--others", "--cached"] {
        let out = sandbox.run(
            &root,
            &[
                "-c",
                &excludes,
                "ls-files",
                "-z",
                which,
                "--ignored",
                "--exclude-standard",
            ],
        );
        for p in out.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            let p = String::from_utf8(p.to_vec()).unwrap();
            // Nested repositories are listed as "dir/"; we report them in
            // `nested_repos` instead. Our paths are NFC (11.8).
            if !p.ends_with('/') {
                expected.insert(p.nfc().collect::<String>());
            }
        }
    }
    assert!(expected.contains("build/tracked.txt"));
    assert!(expected.contains("foo.bak"));

    // Exits with 1 when unset (e.g. on Linux), which means case-sensitive.
    let ignorecase = sandbox
        .git(&root)
        .args(["config", "--bool", "core.ignorecase"])
        .output()
        .expect("git")
        .stdout;
    let mut opts = base();
    opts.global_excludes = GlobalExcludes::File(global.clone());
    let local_ignorecase = sandbox
        .git(&root)
        .args(["config", "--local", "--get", "core.ignorecase"])
        .output()
        .expect("git");
    opts.ignore_case = if local_ignorecase.status.success() {
        // Set in the repository config (git init does this on Windows and
        // macOS), which overrides any global value: exercise `Auto`.
        IgnoreCase::Auto
    } else if String::from_utf8_lossy(&ignorecase).trim() == "true" {
        IgnoreCase::Insensitive
    } else {
        IgnoreCase::Sensitive
    };
    let r = run(&root, &opts);
    assert!(r.skipped.is_empty(), "unexpected skips: {:?}", r.skipped);
    let ours: BTreeSet<String> = files(&r).into_iter().map(String::from).collect();
    // Sanity: the fixture really exercises the tricky cases.
    assert!(expected.contains("build/keep.txt"));
    assert!(!expected.contains("tmp/keep.txt"));
    assert!(!expected.contains("sub/keep.log"));
    assert!(expected.contains("k.{a,b}") && !expected.contains("k.a"));
    assert!(expected.contains("{{cookiecutter.slug}}/data.db"));
    assert!(expected.contains("]z") && !expected.contains("z"));
    assert!(expected.contains("bad/x.log") && expected.contains("badfile/y.log"));
    assert!(expected.contains("ignored_parent/a.txt"));
    assert!(!expected.contains("ignored_parent/inner/b.txt"));
    if cfg!(not(target_os = "macos")) {
        assert!(expected.contains("caf\u{e9}.txt"));
    }
    assert_eq!(ours, expected);
    let nested: Vec<&str> = r.nested_repos.iter().map(|n| n.path.as_str()).collect();
    assert_eq!(nested, ["ignored_parent/inner", "nestedok"]);
    // Git does not list directories; we additionally create the ignored
    // empty directory.
    assert!(
        r.entries
            .iter()
            .any(|e| e.kind == EntryKind::EmptyDir && e.path == "empty")
    );
}
