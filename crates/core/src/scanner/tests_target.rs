//! Tests of target folders holding several repositories (11.2). Temp
//! folders and dummy data only.

use std::fs;
use std::path::Path;

use unicode_normalization::UnicodeNormalization;

use super::tests::{
    Sandbox, base, fake_git_dir, files, git_available, mkdir, put, repo, run, symlink_or_skip,
};
use super::*;

/// A minimal valid repository at `dir` (Git's `is_git_directory`).
fn fake_repo(dir: &Path) {
    fake_git_dir(&dir.join(".git"));
}

fn repo_paths(r: &ScanResult) -> Vec<&str> {
    r.repos.iter().map(|x| x.path.as_str()).collect()
}

#[test]
fn a_target_that_is_a_repository_scans_exactly_as_before() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "*.log\nbuild/\n.env\n");
    put(root, "sub/.gitignore", "local.json\n");
    put(root, "a.log", "1");
    put(root, ".env", "A=1");
    put(root, "build/out/x.o", "o");
    put(root, "sub/local.json", "{}");
    put(root, "src/main.rs", "");
    let combined = run(root, &base());
    let single = walk::run(root, &base(), "").unwrap().result;
    assert_eq!(combined.entries, single.entries);
    assert_eq!(combined.skipped, single.skipped);
    assert_eq!(combined.warnings, single.warnings);
    assert_eq!(combined.summary, single.summary);
    assert_eq!(combined.gitignore_count, single.gitignore_count);
    assert_eq!(
        files(&combined),
        [".env", "a.log", "build/out/x.o", "sub/local.json"]
    );
    assert_eq!(repo_paths(&combined), [""]);
    let r = &combined.repos[0];
    assert_eq!(r.file_count, 4);
    assert!(r.gitignore_found && r.error.is_none() && !r.git_file);
    assert_eq!(combined.target_warning_count(), 0);
}

#[test]
fn a_parent_folder_with_repositories_at_several_depths() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path();
    // A `C:\dev`-like layout: one repository directly below, one deeper,
    // one nested inside an ignored folder of another, one gitfile.
    fake_repo(&t.join("app"));
    put(t, "app/.gitignore", ".env\nlib/vendor/\n");
    put(t, "app/.env", "A=1");
    put(t, "app/src/main.rs", "");
    fake_repo(&t.join("app/lib/vendor/dep"));
    put(t, "app/lib/vendor/dep/.gitignore", "*.cache\n");
    put(t, "app/lib/vendor/dep/x.cache", "c");
    put(t, "app/lib/vendor/plain.bin", "p");
    fake_repo(&t.join("clients/acme/site"));
    put(t, "clients/acme/site/.gitignore", "dist/\n");
    put(t, "clients/acme/site/dist/index.html", "<p>");
    // Submodule-style gitfile pointing into the outer repository.
    fake_git_dir(&t.join("app/.git/modules/mod"));
    put(t, "app/mod/.git", "gitdir: ../.git/modules/mod\n");
    put(t, "app/mod/.gitignore", "secret.txt\n");
    put(t, "app/mod/secret.txt", "s");
    // Files outside every repository are never backed up.
    put(t, "notes.txt", "");
    put(t, "clients/readme.log", "");

    let r = run(t, &base());
    assert_eq!(
        repo_paths(&r),
        ["app", "app/lib/vendor/dep", "app/mod", "clients/acme/site"]
    );
    assert_eq!(
        files(&r),
        [
            "app/.env",
            "app/lib/vendor/dep/x.cache",
            "app/lib/vendor/plain.bin",
            "app/mod/secret.txt",
            "clients/acme/site/dist/index.html",
        ]
    );
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    let by = |p: &str| r.repos.iter().find(|x| x.path == p).unwrap();
    assert!(by("app/mod").git_file);
    assert_eq!(by("app").file_count, 2);
    assert_eq!(by("app/lib/vendor/dep").file_count, 1);
    // Repositories inside another repository are listed as nested.
    let nested: Vec<&str> = r.nested_repos.iter().map(|n| n.path.as_str()).collect();
    assert_eq!(nested, ["app/lib/vendor/dep", "app/mod"]);
    assert!(r.nested_repos[0].ignored);
    for e in &r.entries {
        assert!(e.source_path.is_file(), "{:?}", e.source_path);
    }
    assert_eq!(r.summary.file_count, 5);
    assert_eq!(r.gitignore_count, 4);
}

#[test]
fn a_repository_target_with_nested_repositories_backs_them_up_too() {
    let d = repo();
    let root = d.path();
    put(root, ".gitignore", "*.log\n");
    put(root, "top.log", "");
    fake_repo(&root.join("sub"));
    put(root, "sub/.gitignore", "*.tmp\n");
    put(root, "sub/x.log", "");
    put(root, "sub/y.tmp", "");
    let r = run(root, &base());
    // `sub/x.log` matches only the outer rules, which Git does not apply in
    // the nested repository.
    assert_eq!(files(&r), ["sub/y.tmp", "top.log"]);
    assert_eq!(repo_paths(&r), ["", "sub"]);
}

#[test]
fn invalid_dot_git_folders_are_searched_like_normal_folders() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path();
    mkdir(t, "broken/.git");
    fake_repo(&t.join("broken/inner"));
    put(t, "broken/inner/.gitignore", "*.env\n");
    put(t, "broken/inner/a.env", "");
    put(t, "garbage/.git", "not a gitfile");
    let r = run(t, &base());
    assert_eq!(repo_paths(&r), ["broken/inner"]);
    assert_eq!(files(&r), ["broken/inner/a.env"]);
    assert_eq!(r.warnings.len(), 2, "{:?}", r.warnings);
    // They belong to no repository: the planner holds every deletion.
    assert_eq!(r.target_warning_count(), 2);
}

#[test]
fn excluded_folders_are_not_searched_outside_repositories() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path();
    fake_repo(&t.join("node_modules/pkg"));
    put(t, "node_modules/pkg/.gitignore", "*.log\n");
    put(t, "node_modules/pkg/a.log", "");
    fake_repo(&t.join("custom/skip/r"));
    put(t, "custom/skip/r/.gitignore", "*.log\n");
    put(t, "custom/skip/r/a.log", "");
    fake_repo(&t.join("ok"));
    put(t, "ok/.gitignore", "*.env\n");
    put(t, "ok/a.env", "");
    // `.git` folders are never entered, `.gitignored-backup` neither.
    // (`other/.git` itself is not a valid repository.)
    fake_repo(&t.join("other/.git/modules/x"));
    fake_repo(&t.join(".gitignored-backup/old"));
    let mut opts = base();
    opts.presets = PresetToggles::all(true);
    opts.custom_patterns = vec!["custom/skip/".into()];
    let r = run(t, &opts);
    assert_eq!(repo_paths(&r), ["ok"]);
    // Without the presets the folder is searched.
    let mut opts = base();
    opts.custom_patterns = vec!["custom/skip/".into()];
    assert_eq!(repo_paths(&run(t, &opts)), ["node_modules/pkg", "ok"]);
}

#[test]
fn exclusions_match_paths_relative_to_the_target() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path();
    fake_repo(&t.join("a"));
    put(t, "a/.gitignore", "*.env\ndata/\n");
    put(t, "a/data/x.env", "");
    put(t, "a/y.env", "");
    fake_repo(&t.join("b"));
    put(t, "b/.gitignore", "*.env\ndata/\n");
    put(t, "b/data/x.env", "");
    let mut opts = base();
    // Anchored at the target folder, not at each repository.
    opts.custom_patterns = vec!["/a/data/".into()];
    let r = run(t, &opts);
    assert_eq!(files(&r), ["a/y.env", "b/data/x.env"]);
    assert!(matches!(
        r.skipped
            .iter()
            .find(|s| s.path == "a/data")
            .map(|s| &s.reason),
        Some(SkipReason::CustomPattern { .. })
    ));
}

#[test]
fn links_are_not_followed_when_searching() {
    let d = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fake_repo(&outside.path().join("r"));
    put(outside.path(), "r/.gitignore", "*.env\n");
    put(outside.path(), "r/a.env", "");
    let t = d.path();
    mkdir(t, "plain");
    if !symlink_or_skip(
        &outside.path().join("r"),
        &t.join("plain/link"),
        true,
        "links_are_not_followed_when_searching",
    ) {
        return;
    }
    let r = run(t, &base());
    assert!(r.repos.is_empty(), "{:?}", r.repos);
}

#[cfg(windows)]
#[test]
fn junctions_are_not_followed_when_searching() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path();
    fake_repo(&t.join("real"));
    put(t, "real/.gitignore", "*.env\n");
    put(t, "real/a.env", "");
    let status = std::process::Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(t.join("junc"))
        .arg(t.join("real"))
        .output();
    match status {
        Ok(o) if o.status.success() => {}
        other => {
            eprintln!("SKIP junctions_are_not_followed_when_searching: {other:?}");
            return;
        }
    }
    let r = run(t, &base());
    assert_eq!(repo_paths(&r), ["real"]);
    assert_eq!(files(&r), ["real/a.env"]);
}

#[test]
fn combined_paths_are_nfc() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path();
    let nfd: String = "caf\u{e9}".nfd().collect();
    fake_repo(&t.join(&nfd));
    put(t, &format!("{nfd}/.gitignore"), "*.env\n");
    put(t, &format!("{nfd}/r\u{e9}sum\u{e9}.env"), "");
    let r = run(t, &base());
    assert_eq!(repo_paths(&r), ["caf\u{e9}"]);
    assert_eq!(files(&r), ["caf\u{e9}/r\u{e9}sum\u{e9}.env"]);
    assert!(r.entries[0].source_path.is_file());
}

/// Real Git: a repository, its linked worktree (a gitfile with an absolute
/// gitdir) and a repository two levels down, all found and scanned.
#[test]
fn real_git_repositories_and_worktrees() {
    if !git_available() {
        eprintln!("SKIP real_git_repositories_and_worktrees: git is not available");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let sandbox = Sandbox {
        home: tmp.path().join("home"),
    };
    fs::create_dir_all(sandbox.home.join("xdg/git")).unwrap();
    fs::write(sandbox.home.join("gitconfig"), "").unwrap();
    let t = tmp.path().join("dev");
    let main = t.join("main");
    fs::create_dir_all(&main).unwrap();
    let id = [
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "-c",
        "init.defaultBranch=main",
        "-c",
        "core.autocrlf=false",
    ];
    let git = |dir: &Path, args: &[&str]| {
        let all: Vec<&str> = id.iter().copied().chain(args.iter().copied()).collect();
        sandbox.run(dir, &all);
    };
    git(&main, &["init", "-q"]);
    put(&main, ".gitignore", "*.env\n");
    put(&main, "README.md", "x");
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "init"]);
    put(&main, "a.env", "A=1");
    git(&main, &["worktree", "add", "-q", "../wt"]);
    put(&t, "wt/b.env", "B=1");
    fs::create_dir_all(t.join("group/inner")).unwrap();
    git(&t.join("group/inner"), &["init", "-q"]);
    put(&t, "group/inner/.gitignore", "local/\n");
    put(&t, "group/inner/local/c.txt", "c");

    let r = run(&t, &base());
    assert_eq!(repo_paths(&r), ["group/inner", "main", "wt"]);
    assert!(r.repos.iter().find(|x| x.path == "wt").unwrap().git_file);
    assert_eq!(
        files(&r),
        ["group/inner/local/c.txt", "main/a.env", "wt/b.env"]
    );
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
}
