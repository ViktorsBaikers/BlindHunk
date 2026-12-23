#![cfg(unix)]

mod support;

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use blindhunk_repo::identity::{self, Content, FileEntry, root_id, worktree_id};
use blindhunk_repo::record::Mode;
use blindhunk_repo::snapshot::{Selection, resolve};
use support::{
    BIN, GitRepo, armed_config_repo, armed_dirty_repo, digest, entry, error_of, ok_json_env,
    run_blindhunk, run_blindhunk_env, snapshot_json, stub_git, tree_manifest, twin,
};

fn partial_repo() -> GitRepo {
    let r = GitRepo::new();
    r.write("src/lib.rs", "v1\n");
    r.write("tests/t.rs", "t\n");
    r.commit_all("base");
    r.write("src/lib.rs", "v2\n");
    r.git(&["add", "src/lib.rs"]);
    r.write("src/lib.rs", "v3\n");
    r
}

#[test]
fn directory_selection_inside_repo_is_directory_root() {
    let r = partial_repo();
    let snap = resolve(&r.dir, &Selection::Directory, None).unwrap();
    let rec = &snap.record;
    assert_eq!(rec.root.kind, blindhunk_repo::record::RootKind::Directory);
    assert_eq!(rec.root.root_id, root_id(&r.dir));
    assert_eq!(
        serde_json::to_value(rec.selection.mode).unwrap(),
        "directory"
    );
    assert!(rec.entries.iter().all(|e| e.path != ".git/HEAD"));
}

#[test]
fn partially_staged_file_differs_between_staged_and_worktree() {
    let r = partial_repo();
    let staged = snapshot_json(&r.dir, &["--staged"]);
    let e = entry(&staged, "src/lib.rs");
    assert_eq!(e["status"], "modified");
    assert_eq!(e["old_digest"], digest(b"v1\n"));
    assert_eq!(e["new_digest"], digest(b"v2\n"));
    let worktree = snapshot_json(&r.dir, &[]);
    let w = entry(&worktree, "src/lib.rs");
    assert_eq!(w["old_digest"], digest(b"v1\n"));
    assert_eq!(w["new_digest"], digest(b"v3\n"));
    assert_ne!(e["new_digest"], w["new_digest"]);
    assert_eq!(staged["entries"].as_array().unwrap().len(), 1);
    assert_eq!(worktree["entries"].as_array().unwrap().len(), 1);
}

#[test]
fn staged_and_unstaged_identities_separate() {
    let r = partial_repo();
    for extra in [&["--staged"][..], &[][..]] {
        let v = snapshot_json(&r.dir, extra);
        let (staged, unstaged) = (&v["identities"]["staged"], &v["identities"]["unstaged"]);
        assert_ne!(staged["source"], unstaged["source"], "{extra:?}");
        for class in ["tests", "docs", "policy", "unknown"] {
            assert_eq!(staged[class], unstaged[class], "{class}");
        }
        assert_ne!(v["identities"]["base"]["source"], staged["source"]);
    }
    let w = snapshot_json(&r.dir, &[]);
    assert_eq!(w["identities"]["head"], w["identities"]["unstaged"]);
    let s = snapshot_json(&r.dir, &["--staged"]);
    assert_eq!(s["identities"]["head"], s["identities"]["staged"]);
}

#[test]
fn snapshot_leaves_dirty_repo_byte_identical() {
    let r = armed_dirty_repo();
    let before = tree_manifest(&r.dir);
    for extra in [&[][..], &["--staged"][..]] {
        let v = snapshot_json(&r.dir, extra);
        assert_eq!(v["comparison"]["status"], "available");
    }
    let json = snapshot_json(&r.dir, &[]);
    assert_eq!(entry(&json, "src/lib.rs")["new_digest"], digest(b"v3\n"));
    assert_eq!(json["dirty"]["staged"], serde_json::json!(["src/lib.rs"]));
    assert_eq!(json["dirty"]["unstaged"], serde_json::json!(["src/lib.rs"]));
    assert_eq!(
        json["dirty"]["untracked"],
        serde_json::json!(["untracked.txt"])
    );
    assert_eq!(tree_manifest(&r.dir), before);
    assert!(r.git(&["stash", "list"]).contains("stash@{0}"));
}

#[test]
fn index_refresh_control_git_status_rewrites_twin() {
    let (_, twin) = twin(armed_dirty_repo);
    let before = tree_manifest(&twin.dir);
    twin.git(&["status", "--porcelain"]);
    let after = tree_manifest(&twin.dir);
    assert_ne!(
        before.get(".git/index"),
        after.get(".git/index"),
        "status must rewrite the index bytes of the armed twin"
    );
    assert_ne!(before[".git/index mtime"], after[".git/index mtime"]);
}

#[test]
fn armed_config_control_twin_creates_markers() {
    let (_mine, twin) = twin(armed_config_repo);
    assert_eq!(twin.marker_names(), Vec::<String>::new());
    // `d.txt` differs only in mtime, so deciding whether it changed runs the clean filter. With
    // fsmonitor off, as the hardened runner has it, no hook can vouch for the file. The filter
    // rewrites every file, so the refresh exits 1 ("needs update").
    let refresh = twin
        .repo
        .command()
        .args(["-c", "core.fsmonitor=false", "update-index", "--refresh"])
        .output()
        .unwrap();
    assert_eq!(refresh.status.code(), Some(1), "{refresh:?}");
    assert!(
        twin.marker_names().contains(&"clean".to_string()),
        "refreshing the stat-dirty file runs the clean filter: {:?}",
        twin.marker_names()
    );
    twin.clear_markers();
    twin.repo.git(&["diff"]);
    twin.repo.git(&["diff", "--no-ext-diff", "--textconv"]);
    twin.repo.git(&["cat-file", "--filters", "HEAD:c.txt"]);
    twin.repo.git(&["status", "--porcelain"]);
    twin.repo.git(&["add", "b.txt"]);
    twin.repo.git(&["commit", "-q", "-m", "x", "--allow-empty"]);
    twin.repo.git(&["checkout", "-q", "-b", "other"]);
    assert_eq!(
        twin.marker_names(),
        [
            "clean",
            "external",
            "fsmonitor",
            "post-checkout",
            "post-index-change",
            "pre-commit",
            "smudge",
            "textconv"
        ]
    );
}

#[test]
fn repo_filters_hooks_and_fsmonitor_never_run() {
    let c = armed_config_repo();
    let r = &c.repo;
    let before = tree_manifest(&r.dir);
    let worktree = snapshot_json(&r.dir, &[]);
    let staged = snapshot_json(&r.dir, &["--staged"]);
    assert_eq!(c.marker_names(), Vec::<String>::new(), "no code ran");
    assert_eq!(tree_manifest(&r.dir), before);
    let blob = |spec: &str| digest(&r.git_out(&["cat-file", "blob", spec]));
    let a = entry(&worktree, "src/lib.rs");
    assert_eq!(a["old_digest"], blob("HEAD:src/lib.rs"));
    assert_eq!(a["new_digest"], digest(b"alpha-edit\n"));
    let b = entry(&staged, "b.txt");
    assert_eq!(b["old_digest"], blob("HEAD:b.txt"));
    assert_eq!(b["new_digest"], blob(":b.txt"));
    assert_eq!(b["new_digest"], digest(b"beta2\n"));
    assert_eq!(staged["entries"].as_array().unwrap().len(), 1);

    // No other selection runs repository code either. The control reads above used plain git.
    c.clear_markers();
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| ok_json_env(args, &r.dir, home.path());
    run(&["--base", "HEAD~1", "--head", "HEAD"]);
    run(&["--commit", "HEAD"]);
    run(&["--include-untracked"]);
    let captured = run(&["--capture-task-start"]);
    let id = captured["selection"]["task_start_id"].as_str().unwrap();
    run(&["--task-start", id]);
    assert_eq!(c.marker_names(), Vec::<String>::new(), "no code ran");
    assert_eq!(tree_manifest(&r.dir), before);
}

/// A test that checks nothing says so on the real standard error: `eprintln!` is captured, and a
/// captured line of a passing test is never shown.
fn skipped(why: &str) {
    std::io::stderr()
        .write_all(format!("SKIPPED: {why}\n").as_bytes())
        .unwrap();
}

/// A refused snapshot: exit 3 `git_failed`, nothing on stdout. Returns the error.
fn assert_git_refused(dir: &Path, extra: &[&str]) -> serde_json::Value {
    let mut args = vec!["snapshot", "--json"];
    args.extend_from_slice(extra);
    let out = run_blindhunk(&args, dir);
    assert_eq!(out.status.code(), Some(3), "{extra:?}: {out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    let e: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(e["error"]["code"], "git_failed", "{e}");
    e["error"].clone()
}

#[test]
fn a_redirected_work_tree_is_refused() {
    let other = GitRepo::new();
    other.write("o.txt", "other\n");
    other.commit_all("base");
    let r = GitRepo::new();
    r.write("e.txt", "e\n");
    r.write("sub/s.txt", "s\n");
    r.commit_all("base");
    // Elsewhere, the parent of the repository, a subdirectory of it.
    let parent = r.tmp.path().to_str().unwrap().to_owned();
    let subdirectory = r.path("sub").to_str().unwrap().to_owned();
    for target in [other.dir.to_str().unwrap(), &parent, &subdirectory] {
        r.git(&["config", "core.worktree", target]);
        assert_git_refused(&r.dir, &[]);
        assert_git_refused(&r.dir, &["--commit", "HEAD"]);
    }
    assert_git_refused(&r.path("sub"), &[]);

    // Two steps: `sub` is a Git directory of its own that names the outer tree, whose config
    // names a third. Asked from `sub`, the outer tree is found, and its redirect still counts.
    r.git(&["config", "core.worktree", other.dir.to_str().unwrap()]);
    let sub = r.path("sub");
    for args in [
        &["init", "-q", "--bare", "."][..],
        &["config", "core.bare", "false"],
        &["config", "core.worktree", ".."],
    ] {
        let out = r.command().current_dir(&sub).args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    assert_git_refused(&sub, &[]);
    assert_git_refused(&sub, &["--include-untracked"]);

    // A `.git` that Git skips, under an outer repository whose work tree is that directory.
    let r = GitRepo::new();
    r.write("sub/s.txt", "s\n");
    r.commit_all("base");
    r.write("sub/.git/junk", "junk\n");
    r.git(&["config", "core.worktree", r.path("sub").to_str().unwrap()]);
    assert_git_refused(&r.path("sub"), &[]);
}

#[test]
fn an_empty_dot_git_directory_is_skipped_as_git_skips_it() {
    let r = GitRepo::new();
    r.write("sub/s.txt", "s\n");
    r.commit_all("base");
    fs::create_dir(r.path("sub/.git")).unwrap();
    let v = snapshot_json(&r.path("sub"), &[]);
    assert_eq!(v["root"]["kind"], "git", "{v}");
    assert_eq!(v["comparison"]["status"], "available");
}

/// A snapshot of `dir` that must end by itself: a FIFO inside `.git` once blocked it for good.
fn snapshot_within_limit(dir: &Path, extra: &[&str]) -> std::process::Output {
    let mut child = Command::new(BIN)
        .args(["snapshot", "--json"])
        .args(extra)
        .current_dir(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("no answer in 20 s for {}", dir.display());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn a_dot_git_that_is_no_work_tree_is_never_a_plain_directory() {
    use std::os::unix::fs::PermissionsExt;
    type Damage = fn(&GitRepo);
    // The one remedy for everything Git or we cannot use, and the one for a bare repository.
    const CHECK: &str = "`HEAD`, `objects`, `refs` and `config`";
    const BARE: &str = "linked worktree";
    fn mode(path: PathBuf, bits: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
    }
    fn fifo(path: PathBuf) {
        assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
    }
    /// `.git` becomes a file that names the repository, moved to `meta`.
    fn gitfile(r: &GitRepo) {
        fs::rename(r.path(".git"), r.path("meta")).unwrap();
        r.write(".git", "gitdir: meta\n");
    }
    // (damage, needs a user that permissions bind, what the message says, what the remedy says)
    let cases: [(&str, Damage, bool, &str, &str); 19] = [
        (
            "no HEAD",
            |r| fs::remove_file(r.path(".git/HEAD")).unwrap(),
            false,
            "not a gitdir",
            CHECK,
        ),
        (
            "junk HEAD",
            |r| r.write(".git/HEAD", "junk\n"),
            false,
            "not a gitdir",
            CHECK,
        ),
        (
            "HEAD linked to a FIFO",
            |r| {
                fifo(r.tmp.path().join("pipe"));
                fs::remove_file(r.path(".git/HEAD")).unwrap();
                std::os::unix::fs::symlink(r.tmp.path().join("pipe"), r.path(".git/HEAD")).unwrap();
            },
            false,
            "not a gitdir",
            CHECK,
        ),
        (
            "no objects",
            |r| fs::rename(r.path(".git/objects"), r.path(".git/gone")).unwrap(),
            false,
            "not a gitdir",
            CHECK,
        ),
        (
            "no refs",
            |r| fs::rename(r.path(".git/refs"), r.path(".git/gone")).unwrap(),
            false,
            "not a gitdir",
            CHECK,
        ),
        (
            "bad config",
            |r| r.write(".git/config", "[core\n"),
            false,
            "bad config",
            CHECK,
        ),
        (
            "bare",
            |r| {
                r.git(&["config", "core.bare", "true"]);
            },
            false,
            "must be run in a work tree",
            BARE,
        ),
        (
            "bare in config.worktree",
            |r| {
                r.git(&["config", "extensions.worktreeConfig", "true"]);
                r.git(&["config", "--worktree", "core.bare", "true"]);
            },
            false,
            "must be run in a work tree",
            "git config --show-origin --get core.bare",
        ),
        (
            "work tree that is nowhere",
            |r| {
                r.git(&["config", "core.worktree", "/nonexistent/tree"]);
            },
            false,
            "/nonexistent",
            CHECK,
        ),
        (
            "work tree out of reach",
            |r| {
                let sealed = r.tmp.path().join("sealed");
                fs::create_dir_all(sealed.join("tree")).unwrap();
                r.git(&[
                    "config",
                    "core.worktree",
                    sealed.join("tree").to_str().unwrap(),
                ]);
                mode(sealed, 0o000);
            },
            true,
            "Permission denied",
            CHECK,
        ),
        (
            "gone target",
            |r| {
                gitfile(r);
                r.write(".git", "gitdir: nowhere\n");
            },
            false,
            "nowhere",
            CHECK,
        ),
        (
            "target out of reach",
            |r| {
                let sealed = r.tmp.path().join("sealed");
                fs::create_dir(&sealed).unwrap();
                fs::rename(r.path(".git"), sealed.join("gd")).unwrap();
                r.write(
                    ".git",
                    &format!("gitdir: {}\n", sealed.join("gd").display()),
                );
                mode(sealed, 0o000);
            },
            true,
            "sealed/gd",
            CHECK,
        ),
        (
            "dangling link",
            |r| {
                fs::rename(r.path(".git"), r.path("moved")).unwrap();
                std::os::unix::fs::symlink("nowhere", r.path(".git")).unwrap();
            },
            false,
            "not a gitdir",
            CHECK,
        ),
        (
            "unreadable directory",
            |r| mode(r.path(".git"), 0o000),
            true,
            "not a gitdir",
            "is readable",
        ),
        (
            "FIFO",
            |r| {
                fs::rename(r.path(".git"), r.path("meta")).unwrap();
                fifo(r.path(".git"));
            },
            false,
            "not a gitdir",
            CHECK,
        ),
        (
            "junk file",
            |r| {
                gitfile(r);
                r.write(".git", "junk\n");
            },
            false,
            "gitfile",
            "`gitdir: <path>`",
        ),
        (
            "link to a gitfile",
            |r| {
                gitfile(r);
                fs::rename(r.path(".git"), r.path("pointer")).unwrap();
                std::os::unix::fs::symlink("pointer", r.path(".git")).unwrap();
            },
            false,
            "symbolic link",
            CHECK,
        ),
        (
            "unreadable file",
            |r| {
                gitfile(r);
                mode(r.path(".git"), 0o000);
            },
            true,
            "cannot be read",
            "is readable",
        ),
        (
            "unknown extension",
            |r| {
                r.git(&["config", "core.repositoryformatversion", "1"]);
                r.git(&["config", "extensions.fromANewerGit", "true"]);
            },
            false,
            "fromanewergit",
            "newer git",
        ),
    ];
    // Following such advice would destroy history.
    let harmless = |name: &str, e: &serde_json::Value| {
        let text = format!("{} {}", e["message"], e["remedy"]).to_lowercase();
        assert!(
            !text.contains("remove") && !text.contains("delete"),
            "{name}: {text}"
        );
    };
    let refused = |name: &str, dir: &Path, extra: &[&str]| {
        let out = snapshot_within_limit(dir, extra);
        assert_eq!(out.status.code(), Some(3), "{name}: {out:?}");
        let e: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
        harmless(name, &e["error"]);
        e["error"].clone()
    };
    for (name, damage, needs_permissions, said, fix) in cases {
        // SAFETY: `geteuid` has no preconditions.
        if needs_permissions && unsafe { libc::geteuid() } == 0 {
            skipped(&format!("\"{name}\": root passes every permission check"));
            continue;
        }
        let r = GitRepo::new();
        r.write("a.txt", "a\n");
        r.commit_all("base");
        damage(&r);
        let e = refused(name, &r.dir, &[]);
        for locked in [r.path(".git"), r.tmp.path().join("sealed")] {
            if fs::symlink_metadata(&locked).is_ok_and(|m| m.permissions().mode() & 0o700 == 0) {
                mode(locked, 0o755);
            }
        }
        assert_eq!(e["code"], "git_failed", "{name}: {e}");
        let message = e["message"].as_str().unwrap();
        let dot_git = r.path(".git").display().to_string();
        assert!(message.contains(&dot_git), "{name}: {e}");
        assert!(
            message.matches(&format!("`{dot_git}`")).count() <= 1,
            "{name}: {e}"
        );
        assert!(message.contains(said), "{name}: {e}");
        // Only Git may say that something is not there: we do not look.
        assert!(
            !message.contains("is gone") && !message.contains("does not exist"),
            "{name}: {e}"
        );
        assert!(e["remedy"].as_str().unwrap().contains(fix), "{name}: {e}");
        // Plain `git config` fails on a `core.worktree` that names nothing.
        if name == "work tree that is nowhere" {
            let unset =
                "from outside the repository, `git config --file <config> --unset core.worktree`";
            assert!(e["remedy"].as_str().unwrap().contains(unset), "{e}");
        }
    }
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    let e = refused("unknown revision", &r.dir, &["--base", "nowhere"]);
    assert_eq!(e["code"], "invalid_revision", "{e}");
    r.write(".git/refs/heads/main", &format!("{}\n", "1".repeat(40)));
    let e = refused("damaged branch", &r.dir, &[]);
    assert_eq!(e["code"], "invalid_revision", "{e}");
}

/// The layout with a bare `.bare` behind a `.git` file and linked worktrees beside it.
#[test]
fn a_bare_hub_works_in_its_worktrees_and_git_says_why_it_refuses_one() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    let hub = r.tmp.path().canonicalize().unwrap().join("hub");
    let bare = hub.join(".bare");
    r.git(&["clone", "-q", "--bare", ".", bare.to_str().unwrap()]);
    fs::write(hub.join(".git"), "gitdir: ./.bare\n").unwrap();
    let in_bare = |args: &[&str]| {
        let out = r.command().current_dir(&bare).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    in_bare(&["worktree", "add", "-q", "../wt", "main"]);
    let v = snapshot_json(&hub.join("wt"), &[]);
    assert_eq!(v["root"]["kind"], "git", "{v}");

    let e = assert_git_refused(&hub, &[]);
    assert!(
        e["remedy"].as_str().unwrap().contains("linked worktree"),
        "{e}"
    );

    // Git refuses the worktree for a reason of its own; the hub's `core.bare` is not it.
    in_bare(&["config", "core.repositoryformatversion", "1"]);
    in_bare(&["config", "extensions.fromANewerGit", "true"]);
    let e = assert_git_refused(&hub.join("wt"), &[]);
    let (message, remedy) = (e["message"].as_str(), e["remedy"].as_str());
    assert!(message.unwrap().contains("fromanewergit"), "{e}");
    assert!(remedy.unwrap().contains("newer git"), "{e}");
    assert!(!remedy.unwrap().contains("linked worktree"), "{e}");
}

#[test]
fn a_request_inside_a_dot_git_directory_is_refused() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    let inside = || {
        for dir in [".git", ".git/hooks"] {
            let e = assert_git_refused(&r.dir, &[dir]);
            let (message, remedy) = (e["message"].as_str(), e["remedy"].as_str());
            assert!(message.unwrap().contains("inside"), "{e}");
            assert!(remedy.unwrap().contains("of the work tree"), "{e}");
            let text = format!("{e}").to_lowercase();
            assert!(!text.contains("remove") && !text.contains("delete"), "{e}");
        }
    };
    inside();
    // The current directory itself, and a link that leads in from outside.
    assert_git_refused(&r.path(".git/hooks"), &[]);
    let link = r.tmp.path().join("link");
    std::os::unix::fs::symlink(r.path(".git/hooks"), &link).unwrap();
    assert_git_refused(&r.dir, &[link.to_str().unwrap()]);
    // A linked worktree kept inside `.git` has a `.git` of its own.
    r.git(&["worktree", "add", "-q", ".git/wt"]);
    let v = snapshot_json(&r.path(".git/wt"), &[]);
    assert_eq!(v["root"]["kind"], "git", "{v}");
    // Reached through a symbolic link, the directory it leads to is not called `.git`.
    let store = r.tmp.path().join("store");
    fs::rename(r.path(".git"), &store).unwrap();
    std::os::unix::fs::symlink(&store, r.path(".git")).unwrap();
    inside();
}

#[test]
fn a_path_that_leads_out_of_a_dot_git_is_a_normal_request() {
    let r = GitRepo::new();
    r.write("hooks/pre-commit", "x\n");
    r.write("src/sub/a", "a\n");
    r.write("src/deep/b", "b\n");
    r.commit_all("base");
    fs::remove_dir_all(r.path(".git/hooks")).unwrap();
    std::os::unix::fs::symlink("../hooks", r.path(".git/hooks")).unwrap();
    // By name `.git/dd/../sub` is `.git/sub`; the system goes through the link to `src/sub`.
    std::os::unix::fs::symlink("../src/deep", r.path(".git/dd")).unwrap();
    let record = |path: &str| {
        let mut v = snapshot_json(&r.dir, &[path]);
        v["created_at"] = serde_json::Value::Null;
        v
    };
    assert_eq!(record(".git/hooks"), record("hooks"));
    assert_eq!(record(".git/dd/../sub"), record("src/sub"));
}

#[test]
fn a_pointer_file_that_cannot_be_read_is_named() {
    use std::os::unix::fs::PermissionsExt;
    for name in ["FIFO", "link", "mode 000"] {
        // SAFETY: `geteuid` has no preconditions.
        if name == "mode 000" && unsafe { libc::geteuid() } == 0 {
            skipped("root reads a mode-000 `commondir`");
            continue;
        }
        let r = GitRepo::new();
        r.write("a.txt", "a\n");
        r.commit_all("base");
        fs::rename(r.path(".git"), r.path("meta")).unwrap();
        r.write(".git", "gitdir: meta\n");
        let path = r.path("meta/commondir");
        match name {
            "FIFO" => assert!(
                Command::new("mkfifo")
                    .arg(&path)
                    .status()
                    .unwrap()
                    .success()
            ),
            "link" => std::os::unix::fs::symlink("HEAD", &path).unwrap(),
            _ => {
                fs::write(&path, ".\n").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            }
        }
        let out = snapshot_within_limit(&r.dir, &[]);
        assert_eq!(out.status.code(), Some(3), "{name}: {out:?}");
        assert!(out.stdout.is_empty(), "{name}: {out:?}");
        let e = error_of(&out);
        assert_eq!(e["code"], "git_failed", "{name}: {e}");
        let message = e["message"].as_str().unwrap();
        assert!(message.contains("meta/commondir"), "{name}: {e}");
        assert!(!message.contains("protocol"), "{name}: {e}");
        if name == "mode 000" {
            assert!(message.contains("Permission denied"), "{e}");
        }
        let first = "check that what the message names is readable and, if it is a file, a regular one and not a link";
        assert!(e["remedy"].as_str().unwrap().starts_with(first), "{e}");
    }
}

/// Git does not look for a repository above the file system it starts on; neither do we. The mount
/// lives in a user namespace of its own, so this needs no privilege where those are allowed.
#[test]
fn the_search_for_dot_git_stops_at_another_file_system() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    fs::create_dir(r.path("mnt")).unwrap();
    let keep = r.tmp.path().join("keep");
    let copied = Command::new("cp")
        .arg("-a")
        .args([r.path(".git"), keep.clone()])
        .status()
        .unwrap();
    assert!(copied.success());
    let in_mount = |over: &str, command: &str| {
        Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount", "sh", "-c"])
            .arg(format!(
                "mount -t tmpfs none \"$1\" && cd \"$1\" && {command}"
            ))
            .arg("sh")
            .arg(r.path(over))
            .arg(BIN)
            .arg(&keep)
            .output()
    };
    let probe = in_mount("mnt", "true");
    if !probe.as_ref().is_ok_and(|out| out.status.success()) {
        assert!(
            std::env::var_os("BLINDHUNK_REQUIRE_USERNS").is_none(),
            "user namespaces are required but unavailable: {probe:?}"
        );
        skipped("no unprivileged mount namespace: the file system boundary is not tested");
        return;
    }
    let out = in_mount("mnt", "\"$2\" snapshot --json").unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["comparison"]["reason"], "not a git repository", "{v}");

    // A `.git` that is its own file system: the search would stop there, inside it.
    let out = in_mount(
        ".git",
        "cp -a \"$3\"/. \"$1\" && \"$2\" snapshot --json \"$1\"/hooks",
    )
    .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
    assert!(
        e["error"]["message"].as_str().unwrap().contains("inside"),
        "{e}"
    );
}

/// A `.git` file hard-linked as `.GIT` shares its inode on a file system that does tell case apart.
#[test]
fn a_hard_linked_dot_git_does_not_hide_untracked_files() {
    let r = GitRepo::new();
    r.write("Makefile", "all:\n");
    r.commit_all("base");
    fs::rename(r.path(".git"), r.path("meta")).unwrap();
    r.write(".git", "gitdir: meta\n");
    fs::hard_link(r.path(".git"), r.path(".GIT")).unwrap();
    r.git(&["config", "core.ignorecase", "true"]);
    r.write("makefile", "evil:\n");
    let v = snapshot_json(&r.dir, &["--include-untracked"]);
    assert_eq!(entry(&v, "makefile")["status"], "added", "{v}");
}

#[test]
fn each_git_refusal_has_its_own_remedy() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    let remedy = |env: &[(&str, &Path)]| {
        let out = run_blindhunk_env(&["snapshot", "--json"], &r.dir, env);
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        let e: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(e["error"]["code"], "git_failed", "{e}");
        e["error"]["remedy"].as_str().unwrap().to_owned()
    };
    let owner = stub_git(
        "case \"$*\" in --version) echo 'git version 2.47.3';; *--resolve-git-dir*) echo .git;; \
         *) echo \"fatal: detected dubious ownership in repository at '/x'\" >&2; exit 128;; esac",
    );
    let got = remedy(&[("PATH", owner.path())]);
    assert!(got.contains("as the owner of the checkout"), "{got}");
    r.git(&["config", "core.worktree", "/"]);
    let got = remedy(&[]);
    assert!(got.contains("git config --unset core.worktree"), "{got}");
}

/// A case-sensitive disk under a repository that was set up on one that ignores case.
#[test]
fn ignorecase_in_the_config_hides_no_file() {
    let r = GitRepo::new();
    r.write("foo.py", "one\n");
    r.commit_all("base");
    r.git(&["config", "core.ignorecase", "true"]);
    r.write("Foo.py", "two\n");
    let v = snapshot_json(&r.dir, &["--include-untracked"]);
    assert_eq!(entry(&v, "Foo.py")["status"], "added", "{v}");
    assert_eq!(v["dirty"]["untracked"], serde_json::json!(["Foo.py"]));

    fs::remove_file(r.path("Foo.py")).unwrap();
    fs::rename(r.path("foo.py"), r.path("Foo.py")).unwrap();
    let v = snapshot_json(&r.dir, &["--include-untracked"]);
    assert_eq!(entry(&v, "Foo.py")["status"], "renamed", "{v}");
    assert_eq!(entry(&v, "Foo.py")["old_path"], "foo.py");
}

#[test]
fn git_failures_carry_no_graft_advice() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    r.write("a.txt", "b\n");
    let middle = r.commit_all("middle");
    r.write("a.txt", "c\n");
    r.commit_all("tip");
    r.git(&["branch", "old", "HEAD~2"]);
    fs::remove_file(r.path(&format!(".git/objects/{}/{}", &middle[..2], &middle[2..]))).unwrap();
    let out = run_blindhunk(
        &["snapshot", "--json", "--base", "old", "--merge-base"],
        &r.dir,
    );
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(e["error"]["code"], "git_failed", "{e}");
    assert!(
        !e["error"]["message"].as_str().unwrap().contains("graft"),
        "{e}"
    );
}

#[test]
fn work_trees_held_by_a_dot_git_entry_keep_working() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.write("sub/s.txt", "s\n");
    r.commit_all("base");
    let git = |dir: &Path, args: &[&str]| {
        let out = r.command().current_dir(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    let tmp = r.tmp.path();
    git(&r.dir, &["worktree", "add", "-q", "../linked"]);
    git(
        &r.dir,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            r.dir.to_str().unwrap(),
            "module",
        ],
    );
    git(
        tmp,
        &["init", "-q", "--separate-git-dir", "store.git", "separate"],
    );
    fs::write(tmp.join("separate/s.txt"), "s\n").unwrap();
    git(&tmp.join("separate"), &["add", "-A"]);
    for dir in [
        r.path("sub"),
        r.path("module"),
        tmp.join("linked"),
        tmp.join("separate"),
    ] {
        let v = snapshot_json(&dir, &[]);
        assert_eq!(v["comparison"]["status"], "available", "{dir:?}: {v}");
        assert_eq!(v["root"]["kind"], "git", "{dir:?}: {v}");
    }
}

/// HEAD is `top` on `feature`, two commits after `base`; `main` holds two more commits after `base`.
/// `evil.rs` arrives in the first `feature` commit.
struct Branches {
    repo: GitRepo,
    base: String,
    evil: String,
    main: String,
    top: String,
}

fn branches() -> Branches {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    let base = r.commit_all("base");
    r.git(&["checkout", "-q", "-b", "feature"]);
    r.write("evil.rs", "evil\n");
    let evil = r.commit_all("evil");
    r.write("top.txt", "top\n");
    let top = r.commit_all("top");
    r.git(&["checkout", "-q", "main"]);
    r.write("main.txt", "main\n");
    r.commit_all("main 1");
    // Two commits: git reads a tip from its object, so only `main~1` can be forged in the graph.
    r.write("main.txt", "main 2\n");
    let main = r.commit_all("main 2");
    r.git(&["checkout", "-q", "feature"]);
    Branches {
        repo: r,
        base,
        evil,
        main,
        top,
    }
}

#[test]
fn grafts_do_not_rewrite_parents() {
    let b = branches();
    // `top` claims `base` as its parent, and `main` claims to descend from `evil`.
    fs::write(
        b.repo.path(".git/info/grafts"),
        format!("{} {}\n{} {}\n", b.top, b.base, b.main, b.evil),
    )
    .unwrap();
    let v = snapshot_json(&b.repo.dir, &["--commit", &b.top]);
    assert_eq!(v["selection"]["base"]["commit"], b.evil, "{v}");
    let v = snapshot_json(&b.repo.dir, &["--base", "main", "--merge-base"]);
    assert_eq!(v["selection"]["base"]["commit"], b.base, "{v}");
    assert_eq!(entry(&v, "evil.rs")["status"], "added");
}

/// Makes the commit-graph say that `commit`'s first parent is `parent`. Git does not check the
/// file's checksum when it reads it.
fn forge_graph_parent(r: &GitRepo, commit: &str, parent: &str) {
    r.git(&["commit-graph", "write", "--reachable"]);
    let path = r.path(".git/objects/info/commit-graph");
    let mut bytes = fs::read(&path).unwrap();
    let number = |b: &[u8]| b.iter().fold(0, |n, byte| n * 256 + usize::from(*byte));
    let chunk = |id: &[u8]| {
        (0..usize::from(bytes[6]))
            .map(|i| &bytes[8 + 12 * i..20 + 12 * i])
            .find(|row| &row[..4] == id)
            .map(|row| number(&row[4..]))
            .unwrap()
    };
    let (oids, data) = (chunk(b"OIDL"), chunk(b"CDAT"));
    let position = |wanted: &str| {
        bytes[oids..data]
            .chunks(20)
            .position(|oid| oid.iter().map(|b| format!("{b:02x}")).collect::<String>() == wanted)
            .unwrap()
    };
    // Each commit record: tree (20 bytes), first parent, second parent, date.
    let at = data + 36 * position(commit) + 20;
    let parent = u32::try_from(position(parent)).unwrap();
    bytes[at..at + 4].copy_from_slice(&parent.to_be_bytes());
    fs::remove_file(&path).unwrap();
    fs::write(&path, bytes).unwrap();
}

#[test]
fn a_commit_graph_does_not_rewrite_parents() {
    let b = branches();
    forge_graph_parent(&b.repo, &b.top, &b.base);
    assert_eq!(
        b.repo
            .git(&["rev-list", "--parents", "--max-count=1", &b.top]),
        format!("{} {}", b.top, b.base),
        "control: plain git believes the forged graph"
    );
    let v = snapshot_json(&b.repo.dir, &["--commit", &b.top]);
    assert_eq!(v["selection"]["base"]["commit"], b.evil, "{v}");

    let b = branches();
    forge_graph_parent(&b.repo, &b.repo.git(&["rev-parse", "main~1"]), &b.evil);
    assert_eq!(
        b.repo.git(&["merge-base", "main", "feature"]),
        b.evil,
        "control: plain git believes the forged graph"
    );
    let v = snapshot_json(&b.repo.dir, &["--base", "main", "--merge-base"]);
    assert_eq!(v["selection"]["base"]["commit"], b.base, "{v}");
    assert_eq!(entry(&v, "evil.rs")["status"], "added");
}

/// Class identities recomputed from raw bytes: `(path, mode, bytes)` triples.
fn expected_identities(files: &[(String, Mode, Vec<u8>)]) -> serde_json::Value {
    let digests: Vec<String> = files.iter().map(|(_, _, b)| digest(b)).collect();
    let entries: Vec<FileEntry<'_>> = files
        .iter()
        .zip(&digests)
        .map(|((path, mode, _), d)| FileEntry {
            path,
            mode: *mode,
            content: Content::Digest(d),
        })
        .collect();
    let ids = identity::class_identities(&entries);
    serde_json::to_value(ids.0).unwrap()
}

fn files_from(
    r: &GitRepo,
    listing: &[&str],
    spec: impl Fn(&str) -> String,
) -> Vec<(String, Mode, Vec<u8>)> {
    let out = String::from_utf8(r.git_out(listing)).unwrap();
    out.lines()
        .map(|line| {
            let (meta, path) = line.split_once('\t').unwrap();
            let mode = meta.split(' ').next().unwrap();
            let mode = if mode == "100755" {
                Mode::Executable
            } else {
                Mode::File
            };
            (
                path.to_owned(),
                mode,
                r.git_out(&["cat-file", "blob", &spec(path)]),
            )
        })
        .collect()
}

#[test]
fn identities_equal_raw_blob_digests() {
    let c = armed_config_repo();
    let r = &c.repo;
    let v = snapshot_json(&r.dir, &[]);
    assert_eq!(c.marker_names(), Vec::<String>::new());
    let head = files_from(r, &["ls-tree", "-r", "HEAD"], |p| format!("HEAD:{p}"));
    let index = files_from(r, &["ls-files", "-s"], |p| format!(":{p}"));
    let worktree: Vec<_> = index
        .iter()
        .map(|(p, m, _)| (p.clone(), *m, fs::read(r.path(p)).unwrap()))
        .collect();
    assert_eq!(v["identities"]["base"], expected_identities(&head));
    assert_eq!(v["identities"]["staged"], expected_identities(&index));
    assert_eq!(v["identities"]["unstaged"], expected_identities(&worktree));
    assert_eq!(v["identities"]["head"], v["identities"]["unstaged"]);
}

fn validate(v: &serde_json::Value) {
    let schema_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/snapshot.v1.schema.json"
    );
    let schema: serde_json::Value =
        serde_json::from_slice(&fs::read(schema_path).unwrap()).unwrap();
    let validator = jsonschema::draft202012::options().build(&schema).unwrap();
    assert!(validator.is_valid(v), "{:?}", validator.validate(v));
}

#[test]
fn snapshot_json_validates_and_ids_stable() {
    let r = armed_dirty_repo();
    let first = snapshot_json(&r.dir, &[]);
    let second = snapshot_json(&r.dir, &[]);
    validate(&first);
    validate(&snapshot_json(&r.dir, &["--staged"]));
    assert_eq!(first["root"], second["root"]);
    assert_eq!(first["root"]["kind"], "git");
    assert_eq!(first["root"]["root_id"], root_id(&r.path(".git")));
    assert_eq!(first["root"]["worktree_id"], worktree_id(&r.dir));
    assert_eq!(first["root"]["root_alias"], "repo");
    assert_eq!(first["comparison"]["status"], "available");
    assert!(first["comparison"]["reason"].is_null());
    let head = r.git(&["rev-parse", "HEAD"]);
    assert_eq!(first["selection"]["mode"], "worktree");
    assert_eq!(
        first["selection"]["base"],
        serde_json::json!({"spec": "HEAD", "commit": head})
    );
    assert!(first["selection"]["head"].is_null());
    assert_eq!(first["identities"], second["identities"]);
}

#[test]
fn linked_worktree_changes_worktree_id_only() {
    let r = partial_repo();
    let linked = r.tmp.path().join("linked");
    r.git(&[
        "worktree",
        "add",
        "-q",
        linked.to_str().unwrap(),
        "-b",
        "other",
    ]);
    let linked = linked.canonicalize().unwrap();
    let main = snapshot_json(&r.dir, &[]);
    let other = snapshot_json(&linked, &[]);
    validate(&other);
    assert_eq!(main["root"]["root_id"], other["root"]["root_id"]);
    assert_ne!(main["root"]["worktree_id"], other["root"]["worktree_id"]);
    assert_eq!(other["root"]["worktree_id"], worktree_id(&linked));
    assert_eq!(other["root"]["root_alias"], "linked");
    assert!(other["entries"].as_array().unwrap().is_empty());
}

#[test]
fn git_missing_is_exit_two_with_directory_identities() {
    let r = partial_repo();
    let empty = tempfile::tempdir().unwrap();
    let out = run_blindhunk_env(
        &["snapshot", "--format", "json"],
        &r.dir,
        &[("PATH", empty.path())],
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    validate(&v);
    assert_eq!(
        v["comparison"],
        serde_json::json!({"status": "unavailable", "reason": "git unavailable"})
    );
    assert_eq!(v["root"]["kind"], "directory");
    assert_eq!(v["identities"]["head"].as_object().unwrap().len(), 9);
}

#[test]
fn thousand_file_repo_snapshot_completes() {
    let r = GitRepo::new();
    for i in 0..1000 {
        r.write(
            &format!("src/d{}/f{i}.rs", i % 10),
            &format!("fn f{i}() {{}}\n"),
        );
    }
    r.commit_all("many");
    r.write("src/d1/f1.rs", "changed\n");
    let start = Instant::now();
    let v = snapshot_json(&r.dir, &[]);
    eprintln!("1000-file snapshot took {:?}", start.elapsed());
    assert_eq!(v["entries"].as_array().unwrap().len(), 1);
    assert_eq!(
        entry(&v, "src/d1/f1.rs")["new_digest"],
        digest(b"changed\n")
    );
}

#[test]
fn snapshot_text_shows_commits_and_changed_paths() {
    let r = partial_repo();
    let head = r.git(&["rev-parse", "HEAD"]);
    let out = run_blindhunk(&["snapshot"], &r.dir);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[1], "comparison available");
    assert_eq!(lines[2], format!("base HEAD {head}"));
    assert_eq!(lines[3], "head worktree");
    assert_eq!(lines[4], "status\tmode\tpath\tincomplete");
    assert_eq!(lines[5], "modified\t100644\tsrc/lib.rs\t-");
    assert!(lines[6].starts_with("identity base "), "{text}");
    let staged = run_blindhunk(&["snapshot", "--staged"], &r.dir);
    let staged = String::from_utf8(staged.stdout).unwrap();
    assert_eq!(staged.lines().nth(3), Some("head index"));
}

#[test]
fn git_failure_is_a_json_cli_error() {
    let plain = tempfile::tempdir().unwrap();
    // A git that succeeds with no output breaks the plumbing contract after discovery starts.
    let stub = stub_git("exit 0");
    let out = run_blindhunk_env(
        &["snapshot", "--format", "json"],
        plain.path(),
        &[("PATH", stub.path())],
    );
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
    let e = &v["error"];
    assert_eq!(e["code"], "git_failed", "{v}");
    assert_eq!(
        (e["exit_code"].as_u64(), e["retryable"].as_bool()),
        (Some(3), Some(false))
    );
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("git protocol error"),
        "{v}"
    );
    let remedy = e["remedy"].as_str().unwrap();
    assert!(
        remedy.contains("blindhunk snapshot --help") && remedy.contains("git --version"),
        "{v}"
    );
    let text = run_blindhunk_env(&["snapshot"], plain.path(), &[("PATH", stub.path())]);
    assert_eq!(text.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&text.stderr).starts_with("error: git protocol error"));
}

#[test]
fn ambient_git_environment_is_ignored() {
    let c = armed_config_repo();
    let script = c.repo.tmp.path().join("fsmonitor.sh");
    let nowhere = std::path::Path::new("/nonexistent/blindhunk");
    let env = [
        ("GIT_DIR", nowhere),
        ("GIT_WORK_TREE", nowhere),
        ("GIT_INDEX_FILE", nowhere),
        ("GIT_EXTERNAL_DIFF", script.as_path()),
        ("GIT_CONFIG_COUNT", std::path::Path::new("1")),
        ("GIT_CONFIG_KEY_0", std::path::Path::new("core.fsmonitor")),
        ("GIT_CONFIG_VALUE_0", script.as_path()),
    ];
    let plain = snapshot_json(&c.repo.dir, &[]);
    let out = run_blindhunk_env(&["snapshot", "--format", "json"], &c.repo.dir, &env);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["entries"], plain["entries"]);
    assert_eq!(v["root"], plain["root"]);
    assert_eq!(c.marker_names(), Vec::<String>::new());
}

#[test]
fn unwritable_tmpdir_does_not_break_snapshots() {
    let r = partial_repo();
    let nowhere = std::path::Path::new("/nonexistent/blindhunk-tmp");
    let out = run_blindhunk_env(
        &["snapshot", "--format", "json"],
        &r.dir,
        &[("TMPDIR", nowhere)],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["comparison"]["status"], "available");
    assert_eq!(entry(&v, "src/lib.rs")["new_digest"], digest(b"v3\n"));
    let plain = tempfile::tempdir().unwrap();
    let out = run_blindhunk_env(
        &["snapshot", "--format", "json"],
        plain.path(),
        &[("TMPDIR", nowhere)],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

#[test]
fn moved_submodule_head_is_modified_in_the_worktree() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    let sub = r.path("sub");
    fs::create_dir(&sub).unwrap();
    let in_sub = |args: &[&str]| {
        let out = r.command().current_dir(&sub).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    in_sub(&["init", "-q", "-b", "main"]);
    in_sub(&["commit", "-q", "--allow-empty", "-m", "one"]);
    let pinned = in_sub(&["rev-parse", "HEAD"]);
    r.git(&["add", "a.txt"]);
    r.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{pinned},sub"),
    ]);
    r.git(&["commit", "-q", "-m", "pin"]);
    in_sub(&["commit", "-q", "--allow-empty", "-m", "two"]);
    let moved = snapshot_json(&r.dir, &[]);
    let e = entry(&moved, "sub");
    assert_eq!(
        (e["status"].as_str(), e["incomplete"].as_str()),
        (Some("modified"), Some("submodule"))
    );
    assert_eq!(e["new_mode"], "160000");
    assert_eq!(moved["dirty"]["unstaged"], serde_json::json!(["sub"]));
    let staged = snapshot_json(&r.dir, &["--staged"]);
    assert!(
        staged["entries"].as_array().unwrap().is_empty(),
        "the index still pins the old commit"
    );
}

#[test]
fn dirty_staged_and_unstaged_sets_differ() {
    let r = GitRepo::new();
    r.write("a.txt", "a1\n");
    r.write("b.txt", "b1\n");
    r.commit_all("base");
    r.write("a.txt", "a2\n");
    r.git(&["add", "a.txt"]);
    r.write("b.txt", "b2\n");
    for extra in [&[][..], &["--staged"][..]] {
        let v = snapshot_json(&r.dir, extra);
        assert_eq!(
            v["dirty"]["staged"],
            serde_json::json!(["a.txt"]),
            "{extra:?}"
        );
        assert_eq!(
            v["dirty"]["unstaged"],
            serde_json::json!(["b.txt"]),
            "{extra:?}"
        );
        assert_eq!(v["dirty"]["untracked"], serde_json::json!([]));
    }
}

/// The directory of the first executable `git` on the real `PATH`.
fn real_git_dir() -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .find(|d| {
            d.is_absolute()
                && fs::metadata(d.join("git"))
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .expect("git on PATH")
}

/// Executable `git` shims at `dir/<rel>` that touch `marker`, then run the real git.
fn plant(dir: &std::path::Path, rels: &[&str], marker: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let shim = format!(
        "#!/bin/sh\ntouch {}\nexec {}/git \"$@\"\n",
        marker.display(),
        real_git_dir().display()
    );
    for rel in rels {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &shim).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn init(host: &GitRepo, dir: &std::path::Path) {
    fs::create_dir_all(dir).unwrap();
    let out = host
        .command()
        .args(["init", "-q", "-b", "main"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// Runs `blindhunk snapshot --format json <extra>` from `cwd` with `PATH` = `entries` followed by
/// the real git directory; the snapshot must succeed and the planted git must not run.
fn run_with_path(
    label: &str,
    cwd: &std::path::Path,
    extra: &[&str],
    entries: &[&std::path::Path],
    marker: &std::path::Path,
) -> serde_json::Value {
    let real = real_git_dir();
    let path = std::env::join_paths(entries.iter().copied().chain([real.as_path()])).unwrap();
    let mut args = vec!["snapshot", "--format", "json"];
    args.extend_from_slice(extra);
    let out = run_blindhunk_env(&args, cwd, &[("PATH", std::path::Path::new(&path))]);
    assert_eq!(out.status.code(), Some(0), "{label}: {out:?}");
    assert!(!marker.exists(), "{label}: the planted git ran");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["comparison"]["status"], "available", "{label}");
    v
}

/// A `git` shipped inside the repository must never run, however `PATH` names it: not through a
/// relative entry, an absolute entry inside the repository (or a symlink to one), a symlinked
/// `git`, nor from a subdirectory, nested repository, linked worktree or a process that merely
/// runs from inside the hostile tree.
#[test]
fn planted_git_in_the_repository_never_runs() {
    use std::os::unix::fs::symlink;
    use std::path::Path;
    let r = armed_dirty_repo();
    let marker = r.tmp.path().join("planted-ran");
    plant(
        &r.dir,
        &["git", "bin/git", "node_modules/.bin/git", "src/git"],
        &marker,
    );
    let bin = r.path("bin");
    let src = r.path("src");
    let cases: [(&str, &Path, &Path); 5] = [
        (".", &r.dir, Path::new(".")),
        ("node_modules/.bin", &r.dir, Path::new("node_modules/.bin")),
        ("<repo>/bin", &r.dir, &bin),
        ("<repo>/bin from src/", &src, &bin),
        ("<repo>/src from src/", &src, &src),
    ];
    for (label, cwd, entry) in cases {
        let v = run_with_path(label, cwd, &[], &[entry], &marker);
        assert_eq!(entry_status(&v, "src/lib.rs"), "modified", "{label}");
    }

    // An outside directory whose `git` is a symlink into the repository.
    let outside = tempfile::tempdir().unwrap();
    symlink(r.path("bin/git"), outside.path().join("git")).unwrap();
    run_with_path("symlinked git", &r.dir, &[], &[outside.path()], &marker);
    // A directory that is itself a symlink into the repository.
    let linked = outside.path().join("dirlink");
    symlink(&bin, &linked).unwrap();
    run_with_path("symlinked dir", &r.dir, &[], &[&linked], &marker);

    // A symlink inside the repository must not choose which git runs, even when its target is
    // outside: the repository controls where `tools` leads.
    let elsewhere = tempfile::tempdir().unwrap();
    plant(elsewhere.path(), &["git"], &marker);
    symlink(elsewhere.path(), r.path("tools")).unwrap();
    run_with_path(
        "in-repo symlink to an outside git",
        &r.dir,
        &[],
        &[&r.path("tools")],
        &marker,
    );
    let dotted = r.path("src/../tools");
    run_with_path("in-repo symlink via ..", &r.dir, &[], &[&dotted], &marker);

    // Only a git inside the repository on PATH: none is found, the plain snapshot is inconclusive.
    let out = run_blindhunk_env(
        &["snapshot", "--format", "json"],
        &r.dir,
        &[("PATH", bin.as_path())],
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(!marker.exists(), "the planted git ran as the only git");
    let out = run_blindhunk_env(
        &["snapshot", "--json", "--base", "HEAD"],
        &r.dir,
        &[("PATH", bin.as_path())],
    );
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(!marker.exists());

    // Nested repository and bogus `.git`: every ancestor holding `.git` is untrusted, not the nearest.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let nested_marker = root.join("nested-ran");
    let outer = root.join("super");
    init(&r, &outer);
    plant(&outer, &["bin/git"], &nested_marker);
    init(&r, &outer.join("sub"));
    run_with_path(
        "nested repo",
        &outer.join("sub"),
        &[],
        &[&outer.join("bin")],
        &nested_marker,
    );
    let bogus = root.join("bogus");
    fs::create_dir_all(bogus.join(".git")).unwrap();
    plant(&bogus, &["bin/git"], &nested_marker);
    init(&r, &bogus.join("sub"));
    run_with_path(
        "bogus .git",
        &bogus.join("sub"),
        &[],
        &[&bogus.join("bin")],
        &nested_marker,
    );

    // A linked worktree: the main work tree it was added from is untrusted too.
    let main = root.join("main");
    init(&r, &main);
    fs::write(main.join("f.txt"), "f\n").unwrap();
    for args in [
        &["add", "-A"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "m",
        ][..],
    ] {
        let out = r.command().args(args).current_dir(&main).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    let wt = root.join("wt");
    let out = r
        .command()
        .args(["worktree", "add", "-q", "-b", "wt-branch"])
        .arg(&wt)
        .current_dir(&main)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    plant(&main, &["bin/git"], &nested_marker);
    run_with_path(
        "linked worktree",
        &wt,
        &[],
        &[&main.join("bin")],
        &nested_marker,
    );

    // The process runs from inside the hostile repository but targets a clean directory.
    let clean = GitRepo::new();
    let clean_dir = clean.dir.to_str().unwrap().to_owned();
    let real = real_git_dir();
    let path = std::env::join_paths([bin.as_path(), real.as_path()]).unwrap();
    let out = run_blindhunk_env(
        &["snapshot", "--format", "json", &clean_dir],
        &r.dir,
        &[("PATH", Path::new(&path))],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(
        !marker.exists(),
        "cwd inside the hostile repository: the planted git ran"
    );
}

fn entry_status(v: &serde_json::Value, path: &str) -> String {
    entry(v, path)["status"].as_str().unwrap().to_owned()
}

/// A `.git` file naming `/` (directly, or through a crafted `commondir`) must not make git
/// unavailable by distrusting every PATH entry: Git runs and refuses the `.git` (DEC-032.2).
#[test]
fn hostile_gitdir_files_do_not_distrust_the_system() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let real = real_git_dir();
    let marker = root.join("planted-ran");

    let direct = root.join("direct");
    fs::create_dir(&direct).unwrap();
    fs::write(direct.join(".git"), "gitdir: /\n").unwrap();

    let crafted = root.join("crafted");
    fs::create_dir_all(crafted.join("gd")).unwrap();
    fs::write(crafted.join("gd/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(crafted.join("gd/commondir"), "/\n").unwrap();
    fs::write(
        crafted.join(".git"),
        format!("gitdir: {}\n", crafted.join("gd").display()),
    )
    .unwrap();

    for dir in [&direct, &crafted] {
        let out = run_blindhunk_env(
            &["snapshot", "--format", "json"],
            dir,
            &[("PATH", real.as_path())],
        );
        assert_eq!(out.status.code(), Some(3), "{dir:?}: {out:?}");
        let e: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(e["error"]["code"], "git_failed", "{dir:?}: {e}");
        // Git ran and judged the `.git`: it was not left out of the trusted `PATH`.
        let message = e["error"]["message"].as_str().unwrap();
        assert!(message.contains("git does not accept"), "{dir:?}: {e}");
        assert!(!marker.exists());
    }
}

/// A git older than 2.44 ignores `GIT_NO_LAZY_FETCH`: simulated by a wrapper that strips it. The
/// partial-clone remote of the hostile repository must still not run its `core.sshCommand`.
#[test]
fn lazy_fetch_never_runs_the_repository_ssh_command() {
    let r = GitRepo::new();
    r.write("src/lib.rs", "v1\n");
    r.commit_all("base");
    let marker = r.tmp.path().join("ssh-ran");
    let missing = "1234567890123456789012345678901234567890";
    r.git(&["config", "core.repositoryformatversion", "1"]);
    r.git(&["config", "extensions.partialClone", "origin"]);
    r.git(&["config", "remote.origin.url", "ssh://x/y"]);
    r.git(&[
        "config",
        "core.sshCommand",
        &format!("touch {} #", marker.display()),
    ]);
    r.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("100644,{missing},src/missing.rs"),
    ]);
    // Control: the repository is armed, a plain git lazily fetches and runs the command.
    let armed = r
        .command()
        .args(["cat-file", "-s", missing])
        .output()
        .unwrap();
    assert!(marker.exists(), "control did not fire: {armed:?}");
    fs::remove_file(&marker).unwrap();

    let real = real_git_dir();
    let wrapper = stub_git(&format!(
        "unset GIT_NO_LAZY_FETCH\nexec {}/git \"$@\"",
        real.display()
    ));
    let path = std::env::join_paths([wrapper.path(), real.as_path()]).unwrap();
    let out = run_blindhunk_env(
        &["snapshot", "--staged", "--format", "json"],
        &r.dir,
        &[("PATH", std::path::Path::new(&path))],
    );
    assert!(!marker.exists(), "the repository's sshCommand ran: {out:?}");
    // The unreachable object is reported incomplete, not fetched.
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["entries"][0]["path"], "src/missing.rs");
    assert_eq!(report["entries"][0]["incomplete"], "missing_object");
}

/// `.git` or `commondir` that is a FIFO or oversized is refused promptly, never read unbounded.
#[test]
fn hostile_gitdir_files_are_refused_not_read() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let real = real_git_dir();

    let fifo = root.join("fifo");
    fs::create_dir_all(fifo.join("gd")).unwrap();
    fs::write(fifo.join("gd/HEAD"), "ref: refs/heads/main\n").unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(fifo.join("gd/commondir"))
        .status()
        .unwrap();
    assert!(made.success());
    fs::write(
        fifo.join(".git"),
        format!("gitdir: {}\n", fifo.join("gd").display()),
    )
    .unwrap();

    let huge = root.join("huge");
    fs::create_dir(&huge).unwrap();
    fs::write(
        huge.join(".git"),
        format!("gitdir: /{}\n", "x".repeat(8192)),
    )
    .unwrap();

    for dir in [&fifo, &huge] {
        let out = run_blindhunk_env(
            &["snapshot", "--format", "json"],
            dir,
            &[("PATH", real.as_path())],
        );
        assert_eq!(out.status.code(), Some(3), "{dir:?}: {out:?}");
        let e = support::error_of(&out);
        assert_eq!(e["code"], "git_failed", "{dir:?}: {e}");
        assert!(
            e["message"].as_str().unwrap().contains("at most 4 KiB"),
            "{e}"
        );
    }
}

/// A `.git` file that is a symlink is not followed to a gitdir pointer.
#[test]
fn symlinked_dot_git_file_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let real = real_git_dir();
    fs::create_dir_all(root.join("gd")).unwrap();
    fs::write(root.join("gd/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        root.join("pointer"),
        format!("gitdir: {}\n", root.join("gd").display()),
    )
    .unwrap();
    let work = root.join("work");
    fs::create_dir(&work).unwrap();
    std::os::unix::fs::symlink(root.join("pointer"), work.join(".git")).unwrap();
    let out = run_blindhunk_env(
        &["snapshot", "--format", "json"],
        &work,
        &[("PATH", real.as_path())],
    );
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(support::error_of(&out)["code"], "git_failed", "{out:?}");
}
