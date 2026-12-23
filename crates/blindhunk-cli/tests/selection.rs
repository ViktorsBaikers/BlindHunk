#![cfg(unix)]

mod support;

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use support::{
    GitRepo, armed_dirty_repo, ok_json_env, pairs, rows, run_blindhunk_env, stub_git, tree_manifest,
};

/// `BH-TASK-` followed by 16 lowercase hex digits.
fn is_task_id(id: &str) -> bool {
    id.strip_prefix("BH-TASK-")
        .is_some_and(|h| h.len() == 16 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

fn run(args: &[&str], dir: &Path, home: &Path) -> Output {
    run_blindhunk_env(args, dir, &[("BLINDHUNK_HOME", home)])
}

/// A refusal: exit 3, nothing on stdout, one JSON error object on stderr.
fn refused(args: &[&str], dir: &Path, home: &Path) -> Value {
    let mut full = vec!["snapshot", "--json"];
    full.extend_from_slice(args);
    let out = run(&full, dir, home);
    assert_eq!(out.status.code(), Some(3), "{args:?}: {out:?}");
    assert!(out.stdout.is_empty(), "{args:?} printed to stdout: {out:?}");
    let v: Value = serde_json::from_slice(&out.stderr)
        .unwrap_or_else(|e| panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&out.stderr)));
    v["error"].clone()
}

/// A root commit `a`, `b` after it on main, `c` after `a` on `feature`; HEAD is `b` with dirty edits
/// and one untracked file. No renames or copies.
struct Fixture {
    repo: GitRepo,
    home: tempfile::TempDir,
    a: String,
    b: String,
    c: String,
}

fn fixture() -> Fixture {
    let r = GitRepo::new();
    r.write("src/lib.rs", "a\n");
    r.write("srcx/y.txt", "y\n");
    r.write("Src/case.txt", "c\n");
    r.write("top.txt", "top\n");
    r.write("docs/a.md", "a\n");
    let a = r.commit_all("a");
    r.git(&["branch", "feature"]);
    r.write("src/lib.rs", "b\n");
    r.write("docs/b.md", "b\n");
    let b = r.commit_all("b");
    r.git(&["checkout", "-q", "feature"]);
    r.write("src/feature.rs", "f\n");
    r.write("top.txt", "feature\n");
    let c = r.commit_all("c");
    r.git(&["checkout", "-q", "main"]);
    r.write("src/lib.rs", "dirty\n");
    r.write("top.txt", "dirty\n");
    r.write("srcx/y.txt", "y2\n");
    r.write("Src/case.txt", "c2\n");
    r.write("scratch.txt", "u\n");
    Fixture {
        repo: r,
        home: tempfile::tempdir().unwrap(),
        a,
        b,
        c,
    }
}

fn assert_schema_valid(v: &Value) {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/snapshot.v1.schema.json"
    );
    let schema: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let validator = jsonschema::draft202012::options().build(&schema).unwrap();
    assert!(validator.is_valid(v), "{:?}", validator.validate(v));
}

struct Row {
    args: Vec<String>,
    mode: &'static str,
    base: Option<String>,
    head: Option<String>,
    head_relative: bool,
    entries: Vec<(String, String)>,
}

#[test]
fn selection_modes_table() {
    let f = fixture();
    let (a, b, c) = (f.a.as_str(), f.b.as_str(), f.c.as_str());
    let dirty = [
        ("Src/case.txt", "modified"),
        ("src/lib.rs", "modified"),
        ("srcx/y.txt", "modified"),
        ("top.txt", "modified"),
    ];
    let a_files = [
        ("Src/case.txt", "added"),
        ("docs/a.md", "added"),
        ("src/lib.rs", "added"),
        ("srcx/y.txt", "added"),
        ("top.txt", "added"),
    ];
    let row = |args: &[&str],
               mode: &'static str,
               base: Option<&str>,
               head: Option<&str>,
               head_relative: bool,
               entries: &[(&str, &str)]| Row {
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        mode,
        base: base.map(Into::into),
        head: head.map(Into::into),
        head_relative,
        entries: rows(entries),
    };
    let mut untracked: Vec<(&str, &str)> = dirty.to_vec();
    untracked.insert(0, ("scratch.txt", "added"));
    untracked.sort();
    let rows = [
        row(&[], "worktree", Some(b), None, true, &dirty),
        row(
            &["--base", a],
            "worktree",
            Some(a),
            None,
            false,
            &[
                ("Src/case.txt", "modified"),
                ("docs/b.md", "added"),
                ("src/lib.rs", "modified"),
                ("srcx/y.txt", "modified"),
                ("top.txt", "modified"),
            ],
        ),
        row(
            &["--base", a, "--head", b],
            "revisions",
            Some(a),
            Some(b),
            false,
            &[("docs/b.md", "added"), ("src/lib.rs", "modified")],
        ),
        row(
            &["--base", "main", "--head", "feature"],
            "revisions",
            Some(b),
            Some(c),
            false,
            &[
                ("docs/b.md", "deleted"),
                ("src/feature.rs", "added"),
                ("src/lib.rs", "modified"),
                ("top.txt", "modified"),
            ],
        ),
        // The merge base of main (b) and feature (c) is a, not main's tip.
        row(
            &["--base", "main", "--head", "feature", "--merge-base"],
            "merge_base",
            Some(a),
            Some(c),
            false,
            &[("src/feature.rs", "added"), ("top.txt", "modified")],
        ),
        row(
            &["--base", "feature", "--merge-base"],
            "merge_base",
            Some(a),
            None,
            false,
            &[
                ("Src/case.txt", "modified"),
                ("docs/b.md", "added"),
                ("src/lib.rs", "modified"),
                ("srcx/y.txt", "modified"),
                ("top.txt", "modified"),
            ],
        ),
        row(
            &["--commit", "feature"],
            "commit",
            Some(a),
            Some(c),
            false,
            &[("src/feature.rs", "added"), ("top.txt", "modified")],
        ),
        row(&["--commit", a], "commit", None, Some(a), false, &a_files),
        row(
            &["--paths", "src"],
            "worktree",
            Some(b),
            None,
            true,
            &[("src/lib.rs", "modified")],
        ),
        row(
            &["--paths", "Src"],
            "worktree",
            Some(b),
            None,
            true,
            &[("Src/case.txt", "modified")],
        ),
        row(
            &["--paths", "src/lib.rs", "--paths", "top.txt"],
            "worktree",
            Some(b),
            None,
            true,
            &[("src/lib.rs", "modified"), ("top.txt", "modified")],
        ),
        row(
            &["--include-untracked"],
            "worktree",
            Some(b),
            None,
            true,
            &untracked,
        ),
        row(
            &["--capture-task-start"],
            "worktree",
            Some(b),
            None,
            true,
            &untracked,
        ),
    ];
    for r in &rows {
        let args: Vec<&str> = r.args.iter().map(String::as_str).collect();
        let v = ok_json_env(&args, &f.repo.dir, f.home.path());
        let ctx = format!("{args:?}");
        assert_schema_valid(&v);
        assert_eq!(v["selection"]["mode"], r.mode, "{ctx}");
        let commit = |side: &str| v["selection"][side]["commit"].as_str().map(String::from);
        assert_eq!(commit("base"), r.base, "{ctx} base");
        assert_eq!(commit("head"), r.head, "{ctx} head");
        assert_eq!(pairs(&v, "path", "status"), r.entries, "{ctx} entries");
        assert_eq!(
            v["identities"]["staged"].is_null(),
            !r.head_relative,
            "{ctx}"
        );
        assert_eq!(
            v["identities"]["unstaged"].is_null(),
            !r.head_relative,
            "{ctx}"
        );
        assert!(v["identities"]["base"].is_object(), "{ctx}");
        let id = &v["selection"]["task_start_id"];
        if args == ["--capture-task-start"] {
            assert!(is_task_id(id.as_str().unwrap()), "{ctx}: {id}");
        } else {
            assert!(id.is_null(), "{ctx}: {id}");
        }
    }
    let id = ok_json_env(&["--capture-task-start"], &f.repo.dir, f.home.path());
    let id = id["selection"]["task_start_id"].as_str().unwrap();
    for args in [&["--task-start", id][..], &["--staged"][..]] {
        assert_schema_valid(&ok_json_env(args, &f.repo.dir, f.home.path()));
    }
    let plain_dir = tempfile::tempdir().unwrap();
    fs::write(plain_dir.path().join("a"), "a").unwrap();
    assert_schema_valid(&ok_json_env(&[], plain_dir.path(), f.home.path()));
    // Specs are what the user typed; the commits are what they resolved to.
    let v = ok_json_env(
        &["--base", "main", "--head", "feature"],
        &f.repo.dir,
        f.home.path(),
    );
    assert_eq!(v["selection"]["base"]["spec"], "main");
    assert_eq!(v["selection"]["head"]["spec"], "feature");
    let v = ok_json_env(&["--commit", "feature"], &f.repo.dir, f.home.path());
    assert_eq!(v["selection"]["base"]["spec"], "feature^");
    assert_eq!(v["selection"]["head"]["spec"], "feature");
    // The untracked file is not part of the default comparison, and says so.
    let plain = ok_json_env(&[], &f.repo.dir, f.home.path());
    assert_eq!(plain["inclusion"]["untracked"], false);
    assert!(
        !pairs(&plain, "path", "status")
            .iter()
            .any(|(p, _)| p == "scratch.txt")
    );
    let with = ok_json_env(&["--include-untracked"], &f.repo.dir, f.home.path());
    assert_eq!(with["inclusion"]["untracked"], true);
    // Paths are normalized prefixes; `src` must not match `srcx/`.
    let scoped = ok_json_env(
        &["--paths", "src/", "--paths", "./src"],
        &f.repo.dir,
        f.home.path(),
    );
    assert_eq!(scoped["inclusion"]["paths"], serde_json::json!(["src"]));
    // The text output names the resolved commits.
    let text = run(
        &["snapshot", "--base", a, "--head", b],
        &f.repo.dir,
        f.home.path(),
    );
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains(&format!("base {a} {a}")), "{text}");
    assert!(text.contains(&format!("head {b} {b}")), "{text}");
    // Selections write nothing to the store: only a capture creates it.
    assert!(
        f.home.path().join("data").exists(),
        "capture row created the store"
    );
}

#[test]
fn selection_without_capture_never_creates_the_store() {
    let f = fixture();
    let home = f.home.path().join("never");
    let v = ok_json_env(&["--base", &f.a, "--include-untracked"], &f.repo.dir, &home);
    assert_eq!(v["selection"]["base"]["commit"], f.a);
    assert_eq!(pairs(&v, "path", "status").len(), 6);
    assert!(!home.exists());
}

fn remedy_of(e: &Value) -> &str {
    e["remedy"].as_str().unwrap()
}

fn assert_refusal(e: &Value, code: &str, remedy: &str) {
    assert_eq!(e["code"], code, "{e}");
    assert_eq!(e["exit_code"], 3, "{e}");
    assert_eq!(e["retryable"], false, "{e}");
    assert!(remedy_of(e).contains(remedy), "{code}: {e}");
}

#[test]
fn refusals_exit_three_with_remedy_and_no_snapshot() {
    let f = fixture();
    let home = f.home.path().join("h");
    let before = tree_manifest(&f.repo.dir);

    let e = refused(&["--staged", "--head", "main"], &f.repo.dir, &home);
    assert_refusal(
        &e,
        "conflicting_arguments",
        "drop one of the conflicting options",
    );
    assert!(e["message"].as_str().unwrap().contains("--staged"), "{e}");
    assert!(e["message"].as_str().unwrap().contains("--head"), "{e}");

    let e = refused(&["--base", "no-such-rev"], &f.repo.dir, &home);
    assert_refusal(
        &e,
        "invalid_revision",
        "check the spelling of the revision, then run `git fetch --no-prune --all --tags` if it is a remote revision",
    );
    assert!(
        e["message"].as_str().unwrap().contains("no-such-rev"),
        "{e}"
    );
    // A head that does not resolve is refused too, never replaced by the worktree.
    let e = refused(
        &["--base", "main", "--head", "no-such-rev"],
        &f.repo.dir,
        &home,
    );
    assert_refusal(&e, "invalid_revision", "git fetch --no-prune --all --tags");
    // A tree is not a commit.
    let e = refused(&["--commit", "main^{tree}"], &f.repo.dir, &home);
    assert_refusal(&e, "invalid_revision", "git fetch --no-prune --all --tags");

    // Unrelated histories have no merge base and no fallback base.
    let u = unrelated();
    let e = refused(
        &["--base", "main", "--head", "other", "--merge-base"],
        &u.dir,
        &home,
    );
    assert_refusal(
        &e,
        "missing_merge_base",
        "blindhunk snapshot --base <A> --head <B>",
    );
    let e = refused(&["--base", "other", "--merge-base"], &u.dir, &home);
    assert_refusal(
        &e,
        "missing_merge_base",
        "blindhunk snapshot --base <A> --head <B>",
    );

    // A depth-1 clone does not hold the older base.
    let clone = f.repo.tmp.path().join("clone");
    let out = f
        .repo
        .command()
        .args(["clone", "-q", "--depth", "1"])
        .arg(format!("file://{}", f.repo.dir.display()))
        .arg(&clone)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let e = refused(&["--base", &f.a], &clone, &home);
    assert_refusal(&e, "shallow_history", "git fetch --no-prune --unshallow");
    let e = refused(&["--commit", &f.a], &clone, &home);
    assert_refusal(&e, "shallow_history", "git fetch --no-prune --unshallow");
    // The grafted tip looks like a root commit, but its parents were cut off: no empty base.
    let e = refused(&["--commit", "HEAD"], &clone, &home);
    assert_refusal(&e, "shallow_history", "git fetch --no-prune --unshallow");
    // Both tips resolve, their common ancestor was cut off: shallow history, not "no merge base".
    let wide = f.repo.tmp.path().join("wide");
    let out = f
        .repo
        .command()
        .args(["clone", "-q", "--depth", "1", "--no-single-branch"])
        .arg(format!("file://{}", f.repo.dir.display()))
        .arg(&wide)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let e = refused(
        &[
            "--base",
            "origin/main",
            "--head",
            "origin/feature",
            "--merge-base",
        ],
        &wide,
        &home,
    );
    assert_refusal(&e, "shallow_history", "git fetch --no-prune --unshallow");
    // The same revision in a full repository is not a shallow-history problem.
    assert!(ok_json_env(&["--base", &f.a], &f.repo.dir, &home)["entries"].is_array());

    // Text mode: the error and its remedy, nothing on stdout.
    let out = run(&["snapshot", "--base", "no-such-rev"], &f.repo.dir, &home);
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.starts_with("error: "), "{err}");
    assert!(err.contains("remedy: check the spelling of"), "{err}");

    assert_eq!(tree_manifest(&f.repo.dir), before);
    assert!(!home.exists(), "a refusal creates no store");
}

fn unrelated() -> GitRepo {
    let r = GitRepo::new();
    r.write("one.txt", "1\n");
    r.commit_all("one");
    r.git(&["checkout", "-q", "--orphan", "other"]);
    r.git(&["rm", "-rfq", "."]);
    r.write("two.txt", "2\n");
    r.commit_all("two");
    r.git(&["checkout", "-q", "main"]);
    r
}

#[test]
fn conflicting_selection_flags_exit_three() {
    let f = fixture();
    let home = f.home.path().join("h");
    // The revisions do not exist: the conflict is reported before any resolution is attempted.
    let conflicts: &[&[&str]] = &[
        &["--staged", "--head", "nope"],
        &["--staged", "--commit", "nope"],
        &["--commit", "nope", "--base", "nope"],
        &["--commit", "nope", "--head", "nope"],
        &["--commit", "nope", "--merge-base"],
        &["--include-untracked", "--head", "nope"],
        &["--include-untracked", "--commit", "nope"],
        &["--include-untracked", "--staged"],
        &["--task-start", "BH-TASK-0000000000000000", "--base", "nope"],
        &["--task-start", "BH-TASK-0000000000000000", "--head", "nope"],
        &["--task-start", "BH-TASK-0000000000000000", "--merge-base"],
        &[
            "--task-start",
            "BH-TASK-0000000000000000",
            "--commit",
            "nope",
        ],
        &["--task-start", "BH-TASK-0000000000000000", "--staged"],
        &["--capture-task-start", "--base", "nope"],
        &["--capture-task-start", "--head", "nope"],
        &["--capture-task-start", "--commit", "nope"],
        &["--capture-task-start", "--staged"],
        &["--capture-task-start", "--merge-base"],
        &[
            "--capture-task-start",
            "--task-start",
            "BH-TASK-0000000000000000",
        ],
    ];
    for args in conflicts {
        let e = refused(args, &f.repo.dir, &home);
        assert_refusal(
            &e,
            "conflicting_arguments",
            "drop one of the conflicting options",
        );
    }
    // A flag that only qualifies another one is not a conflict, but it is incomplete.
    for args in [
        &["--merge-base"][..],
        &["--head", "main"][..],
        &["--merge-base", "--head", "main"][..],
    ] {
        let e = refused(args, &f.repo.dir, &home);
        assert_eq!(e["code"], "invalid_argument", "{args:?}: {e}");
        assert_eq!(e["exit_code"], 3);
    }
    assert!(!home.exists());
}

#[test]
fn invalid_paths_rejected() {
    let f = fixture();
    let home = f.home.path().join("h");
    for bad in [
        "/etc",
        "/src",
        "../x",
        "src/../../x",
        "a/../b",
        "",
        ".",
        "./",
        "src/..",
    ] {
        let e = refused(&["--paths", bad], &f.repo.dir, &home);
        assert_eq!(e["code"], "invalid_argument", "{bad:?}: {e}");
        assert!(
            remedy_of(&e).contains("blindhunk snapshot --help"),
            "{bad:?}: {e}"
        );
    }
    // One bad entry among good ones refuses the whole invocation.
    let e = refused(&["--paths", "src", "--paths", "../x"], &f.repo.dir, &home);
    assert_eq!(e["code"], "invalid_argument");
    // Dots inside a name are fine.
    fs::create_dir_all(f.repo.path("v1..2")).unwrap();
    f.repo.write("v1..2/f.txt", "x\n");
    let v = ok_json_env(
        &["--paths", "v1..2", "--include-untracked"],
        &f.repo.dir,
        &home,
    );
    assert_eq!(
        pairs(&v, "path", "status"),
        rows(&[("v1..2/f.txt", "added")])
    );
}

/// Revisions that look like options never reach Git as options: they are unknown revisions.
/// Discriminates `rev_parse_commit`: without `--end-of-options` these fail as `git_failed`
/// (checked by mutation). `merge_base` and `first_parent` only receive SHAs Git already resolved.
#[test]
fn option_looking_revisions_are_refused_as_unknown_revisions() {
    let f = fixture();
    let home = f.home.path().join("h");
    let planted = f.repo.tmp.path().join("planted");
    let output_flag = format!("--output={}", planted.display());
    let hostile = [
        output_flag.as_str(),
        "--help",
        "--all",
        "--upload-pack=touch planted",
        "-h",
        "--",
        "--end-of-options",
    ];
    for rev in hostile {
        let flag = |name: &str| format!("{name}={rev}");
        let cases: Vec<Vec<String>> = vec![
            vec![flag("--base")],
            vec!["--base".into(), "main".into(), flag("--head")],
            vec![flag("--base"), "--merge-base".into()],
            vec![
                "--base".into(),
                "main".into(),
                flag("--head"),
                "--merge-base".into(),
            ],
            vec![flag("--commit")],
        ];
        for case in cases {
            let args: Vec<&str> = case.iter().map(String::as_str).collect();
            let e = refused(&args, &f.repo.dir, &home);
            assert_eq!(e["code"], "invalid_revision", "{args:?}: {e}");
        }
    }
    assert!(!planted.exists());
    // Control: the first-parent and merge-base wrappers only ever see commits Git resolved.
    let v = ok_json_env(
        &["--base", "main", "--head", "feature", "--merge-base"],
        &f.repo.dir,
        &home,
    );
    assert_eq!(v["selection"]["base"]["commit"], f.a);
}

#[test]
fn selection_modes_leave_repo_byte_identical() {
    let fx = fixture();
    let armed = armed_dirty_repo();
    let home = fx.home.path().join("h");
    let modes: &[(&[&str], i32)] = &[
        (&[], 0),
        (&["--staged"], 0),
        (&["--include-untracked"], 0),
        (&["--paths", "src"], 0),
        (&["--base", "HEAD"], 0),
        (&["--base", "HEAD", "--head", "HEAD"], 0),
        (&["--base", "HEAD", "--head", "HEAD", "--merge-base"], 0),
        (&["--commit", "HEAD"], 0),
        (&["--staged", "--base", "HEAD"], 0),
        (&["--capture-task-start"], 0),
        (&["--base", "no-such-rev"], 3),
        (&["--staged", "--head", "HEAD"], 3),
    ];
    for repo in [&fx.repo, &armed] {
        let before = tree_manifest(&repo.dir);
        for &(args, exit) in modes {
            let mut full = vec!["snapshot", "--format", "json"];
            full.extend_from_slice(args);
            let out = run(&full, &repo.dir, &home);
            assert_eq!(out.status.code(), Some(exit), "{args:?}: {out:?}");
            assert_eq!(
                tree_manifest(&repo.dir),
                before,
                "{args:?} changed the repository"
            );
        }
        // The task-start modes too, now that an ID exists.
        let id =
            ok_json_env(&["--capture-task-start"], &repo.dir, &home)["selection"]["task_start_id"]
                .as_str()
                .unwrap()
                .to_owned();
        ok_json_env(&["--task-start", &id], &repo.dir, &home);
        assert_eq!(
            tree_manifest(&repo.dir),
            before,
            "--task-start changed the repository"
        );
    }
}

#[test]
fn plain_directory_scopes_paths_and_refuses_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/a.txt"), "a").unwrap();
    fs::write(dir.path().join("b.txt"), "b").unwrap();
    let v = ok_json_env(&["--paths", "src"], dir.path(), home.path());
    assert_eq!(v["comparison"]["reason"], "not a git repository");
    assert_eq!(v["inclusion"]["paths"], serde_json::json!(["src"]));
    assert_eq!(
        pairs(&v, "path", "status"),
        rows(&[("src/a.txt", "present")])
    );
    // No Git work tree, no revisions: never a silent directory snapshot instead.
    for args in [
        &["--base", "HEAD"][..],
        &["--commit", "HEAD"][..],
        &["--merge-base", "--base", "x"][..],
    ] {
        let e = refused(args, dir.path(), home.path());
        assert_eq!(e["code"], "invalid_argument", "{args:?}: {e}");
    }
}

#[test]
fn revision_and_task_start_flags_need_git_to_be_available() {
    let f = fixture();
    let home = f.home.path().join("h");
    let env = [
        ("PATH", Path::new("/nonexistent")),
        ("BLINDHUNK_HOME", home.as_path()),
    ];
    for (flag, args) in [
        ("--base", &["snapshot", "--json", "--base", "HEAD"][..]),
        (
            "--base",
            &["snapshot", "--json", "--base", "HEAD", "--merge-base"][..],
        ),
        ("--commit", &["snapshot", "--json", "--commit", "HEAD"][..]),
        (
            "--capture-task-start",
            &["snapshot", "--json", "--capture-task-start"][..],
        ),
        (
            "--task-start",
            &[
                "snapshot",
                "--json",
                "--task-start=BH-TASK-0000000000000000",
            ][..],
        ),
    ] {
        let out = run_blindhunk_env(args, &f.repo.dir, &env);
        assert_eq!(out.status.code(), Some(3), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
        let e: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(e["error"]["code"], "git_failed", "{args:?}: {e}");
        let message = e["error"]["message"].as_str().unwrap();
        assert!(message.starts_with(&format!("`{flag}`")), "{args:?}: {e}");
    }
    assert!(!home.exists(), "no store without a work tree");
    // A plain snapshot still reports the directory and exits 2 (INCONCLUSIVE).
    let out = run_blindhunk_env(&["snapshot", "--json"], &f.repo.dir, &env);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["comparison"]["reason"], "git unavailable");
}

#[test]
fn unborn_head_cannot_be_the_merge_base_partner() {
    let r = unrelated();
    r.git(&["checkout", "-q", "--orphan", "fresh"]);
    let home = tempfile::tempdir().unwrap();
    let e = refused(&["--base", "main", "--merge-base"], &r.dir, home.path());
    assert_eq!(e["code"], "invalid_argument", "{e}");
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("HEAD has no commit yet; pass --head"),
        "{e}"
    );
    // With an explicit head the merge base is well defined.
    let v = ok_json_env(
        &["--base", "main", "--head", "main", "--merge-base"],
        &r.dir,
        home.path(),
    );
    assert_eq!(v["selection"]["mode"], "merge_base");
    assert_eq!(
        v["selection"]["base"]["commit"],
        r.git(&["rev-parse", "main"])
    );
}

#[test]
fn a_head_naming_a_missing_or_unreadable_commit_is_not_unborn() {
    // What is damaged: the commit object `HEAD` leads to (`None`), or a file on the way there.
    let branch = Some(".git/refs/heads/main");
    let damage = [
        ("missing object", None, None),
        ("empty object", None, Some("")),
        ("garbage object", None, Some("garbage")),
        ("empty ref", branch, Some("")),
        ("junk ref", branch, Some("junk\n")),
        ("junk HEAD", Some(".git/HEAD"), Some("junk\n")),
        ("empty HEAD", Some(".git/HEAD"), Some("")),
    ];
    for (name, damaged, bytes) in damage {
        let r = GitRepo::new();
        r.write("a.txt", "a\n");
        let head = r.commit_all("base");
        let object = format!(".git/objects/{}/{}", &head[..2], &head[2..]);
        let file = r.path(damaged.unwrap_or(&object));
        fs::remove_file(&file).unwrap();
        if let Some(bytes) = bytes {
            fs::write(&file, bytes).unwrap();
        }
        let home = tempfile::tempdir().unwrap();
        for args in [&[][..], &["--staged"][..]] {
            let e = refused(args, &r.dir, home.path());
            // DEC-032.2: a damaged `HEAD` file makes the `.git` unusable, not the revision.
            if damaged == Some(".git/HEAD") {
                assert_eq!(e["code"], "git_failed", "{name} {args:?}: {e}");
                assert!(remedy_of(&e).contains("git fsck"), "{e}");
            } else {
                assert_eq!(e["code"], "invalid_revision", "{name} {args:?}: {e}");
                assert_eq!(e["details"]["revision"], "HEAD", "{name}: {e}");
                assert!(remedy_of(&e).contains("git fsck"), "{name}: {e}");
            }
        }
    }

    // A linked worktree keeps its `HEAD` behind the `.git` file.
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    r.git(&["worktree", "add", "-q", "../linked"]);
    fs::write(r.path(".git/worktrees/linked/HEAD"), "junk\n").unwrap();
    let home = tempfile::tempdir().unwrap();
    let e = refused(&[], &r.tmp.path().join("linked"), home.path());
    assert_eq!(e["code"], "git_failed", "{e}");
}

#[test]
fn a_detached_head_is_compared_like_any_other() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    let head = r.commit_all("base");
    r.git(&["checkout", "-q", "--detach"]);
    r.write("a.txt", "b\n");
    r.git(&["add", "a.txt"]);
    let home = tempfile::tempdir().unwrap();
    for args in [&[][..], &["--staged"][..]] {
        let v = ok_json_env(args, &r.dir, home.path());
        assert_eq!(v["selection"]["base"]["commit"], head.as_str(), "{v}");
        assert_eq!(pairs(&v, "path", "status"), rows(&[("a.txt", "modified")]));
    }
}

#[test]
fn a_branch_below_an_existing_branch_is_unborn() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    // The loose ref `main` leaves no room for `main/x`: the lookup fails instead of finding nothing.
    r.git(&["switch", "-q", "--orphan", "main/x"]);
    let home = tempfile::tempdir().unwrap();
    let v = ok_json_env(&[], &r.dir, home.path());
    assert!(v["selection"]["base"].is_null(), "{v}");
    r.git(&["branch", "a/b", "main"]);
    r.git(&["symbolic-ref", "HEAD", "refs/heads/a/b/c"]);
    let v = ok_json_env(&[], &r.dir, home.path());
    assert!(v["selection"]["base"].is_null(), "{v}");
}

/// `git` on `PATH`, except that a command whose arguments match `pattern` runs `then` instead.
fn git_except(pattern: &str, then: &str) -> tempfile::TempDir {
    let real = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let real = String::from_utf8(real.stdout).unwrap();
    stub_git(&format!(
        "case \"$*\" in {pattern}) {then};; esac\nexec {} \"$@\"",
        real.trim()
    ))
}

#[test]
fn a_git_that_cannot_answer_about_head_is_not_a_damaged_head() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    // A protocol error on the one `HEAD` lookup, everything else answered by Git.
    let stub = git_except("*'--end-of-options HEAD'", "printf '\\377'; exit 0");
    let home = tempfile::tempdir().unwrap();
    let out = run_blindhunk_env(
        &["snapshot", "--json"],
        &r.dir,
        &[("BLINDHUNK_HOME", home.path()), ("PATH", stub.path())],
    );
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(e["error"]["code"], "git_failed", "{e}");
}

/// `R0 - R - X - B` on `main`; `X - P1 - P2 - P3` and `R - S` merged into `feat`, which is checked
/// out. The merge base is `X`; a clone of depth 3 holds `R` but not the way from `feat` to `X`.
fn two_paths() -> (GitRepo, String) {
    let r = GitRepo::new();
    let n = |name: &str| {
        r.write(name, "x\n");
        r.commit_all(name)
    };
    // History below `r`, so the deeper clone is still shallow.
    n("q0");
    n("q1");
    n("r0");
    n("r");
    r.git(&["branch", "old"]);
    let x = n("x");
    r.git(&["branch", "long"]);
    n("b");
    r.git(&["checkout", "-q", "long"]);
    for name in ["p1", "p2", "p3"] {
        n(name);
    }
    r.git(&["checkout", "-q", "old"]);
    n("s");
    r.git(&["checkout", "-q", "-b", "feat", "long"]);
    r.git(&["merge", "-q", "--no-ff", "-m", "h", "old"]);
    (r, x)
}

fn clone_of(r: &GitRepo, to: &Path, extra: &[&str]) {
    let out = r
        .command()
        .args(["clone", "-q"])
        .args(extra)
        .arg(format!("file://{}", r.dir.display()))
        .arg(to)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn a_shallow_clone_answers_a_merge_base_only_when_it_is_certain() {
    let (r, x) = two_paths();
    let home = tempfile::tempdir().unwrap();
    let args = ["--base", "origin/main", "--merge-base"];
    let clone = |name: &str, extra: &[&str]| {
        let to = r.tmp.path().join(name);
        clone_of(&r, &to, extra);
        to
    };
    let cut = clone("cut", &["--depth", "3", "--no-single-branch"]);
    let e = refused(&args, &cut, home.path());
    assert_eq!(e["code"], "shallow_history", "{e}");
    // Control: plain git answers here, and wrongly.
    let plain = |dir: &Path, a: &str, b: &str| {
        let out = r
            .command()
            .current_dir(dir)
            .args(["merge-base", a, b])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let wrong = plain(&cut, "origin/main", "HEAD");
    assert!(!wrong.is_empty() && wrong != x, "{wrong:?}");
    // Git reads an ID in either case.
    let shallow = cut.join(".git/shallow");
    let listed = fs::read_to_string(&shallow).unwrap();
    fs::write(&shallow, listed.to_uppercase()).unwrap();
    let e = refused(&args, &cut, home.path());
    assert_eq!(e["code"], "shallow_history", "{e}");
    fs::write(&shallow, listed).unwrap();
    // Git reads the list in pieces of 1023 bytes, each one an entry, newline or not.
    let shallow = cut.join(".git/shallow");
    let list = fs::read_to_string(&shallow).unwrap();
    let line: String = ["1".repeat(40).as_str()]
        .into_iter()
        .chain(list.lines())
        .map(|id| format!("{id:<1023}"))
        .collect();
    fs::write(&shallow, line.trim_end().to_owned() + "\n").unwrap();
    let e = refused(&args, &cut, home.path());
    assert_eq!(e["code"], "shallow_history", "{e}");
    for (name, extra) in [
        ("deep", &["--depth", "5", "--no-single-branch"][..]),
        ("full", &[][..]),
    ] {
        let v = ok_json_env(&args, &clone(name, extra), home.path());
        assert_eq!(v["selection"]["base"]["commit"], x, "{name}: {v}");
    }

    // The deeper clone answered although it is shallow.
    // A list too long to read leaves no answer certain. Git reads only the leading ID of a line.
    let deep = r.tmp.path().join("deep");
    let shallow = deep.join(".git/shallow");
    let mut list = fs::read(&shallow).unwrap();
    let boundary = list[..41].to_vec();
    list.extend(
        boundary
            .iter()
            .cycle()
            .take(41 * (16 * 1024 * 1024 / 41 + 1)),
    );
    fs::write(&shallow, list).unwrap();
    let e = refused(&args, &deep, home.path());
    assert_eq!(e["code"], "shallow_history", "{e}");
}

#[test]
fn branches_fetched_at_different_depths_get_no_false_merge_base() {
    let r = GitRepo::new();
    let n = |name: &str| {
        r.write(name, "x\n");
        r.commit_all(name)
    };
    n("r");
    n("b");
    r.git(&["checkout", "-q", "-b", "p"]);
    n("p");
    r.git(&["checkout", "-q", "main"]);
    n("y");
    let tree = r.git(&["rev-parse", "p^{tree}"]);
    let x = r.git(&["commit-tree", "-p", "p", "-p", "main~2", "-m", "x", &tree]);
    r.git(&["branch", "x", &x]);
    let clone = r.tmp.path().join("clone");
    clone_of(&r, &clone, &["--depth", "3", "-b", "main"]);
    let fetch = r
        .command()
        .current_dir(&clone)
        .args(["fetch", "-q", "--depth", "2", "origin", "x:x"])
        .output()
        .unwrap();
    assert!(fetch.status.success(), "{fetch:?}");
    let home = tempfile::tempdir().unwrap();
    let e = refused(&["--base", "x", "--merge-base"], &clone, home.path());
    assert_eq!(e["code"], "shallow_history", "{e}");
    let answer = r
        .command()
        .current_dir(&clone)
        .args(["merge-base", "x", "HEAD"])
        .output()
        .unwrap();
    let answer = String::from_utf8(answer.stdout).unwrap();
    let truth = r.git(&["merge-base", "x", "main"]);
    assert!(!answer.is_empty() && answer.trim() != truth, "{answer:?}");
}

/// `shallow` is the repository's own file: it cannot turn a commit into a root.
#[test]
fn a_shallow_list_does_not_hide_a_parent_the_repository_holds() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    let parent = r.commit_all("base");
    r.write("b.txt", "b\n");
    let head = r.commit_all("next");
    let home = tempfile::tempdir().unwrap();
    for line in [
        format!("{head} junk\n"),
        format!("{head}\r\n"),
        format!("{}\n", head.to_uppercase()),
    ] {
        fs::write(r.path(".git/shallow"), &line).unwrap();
        let v = ok_json_env(&["--commit", "HEAD"], &r.dir, home.path());
        assert_eq!(v["selection"]["base"]["commit"], parent, "{line:?}: {v}");
        assert_eq!(pairs(&v, "path", "status"), rows(&[("b.txt", "added")]));
    }
}

/// A CI checkout of a pull request: the merge of the base tip into the feature, at depth 2. The
/// feature side is cut off above the merge base, which is certain all the same: it is a tip.
#[test]
fn a_merge_base_that_is_one_of_the_compared_commits_is_certain() {
    let r = GitRepo::new();
    let n = |name: &str| {
        r.write(name, "x\n");
        r.commit_all(name)
    };
    n("r0");
    n("r1");
    r.git(&["branch", "feat"]);
    n("m1");
    let tip = n("m2");
    r.git(&["checkout", "-q", "feat"]);
    for name in ["f1", "f2", "f3"] {
        n(name);
    }
    r.git(&["checkout", "-q", "-b", "pr", "main"]);
    r.git(&["merge", "-q", "--no-ff", "-m", "pr", "feat"]);
    let cut_off = r.git(&["rev-parse", "feat~1"]);
    let ci = r.tmp.path().join("ci");
    clone_of(&r, &ci, &["--depth", "2", "--no-single-branch"]);
    // Without a boundary above the merge base there would be nothing to prove.
    let shallow = fs::read_to_string(ci.join(".git/shallow")).unwrap();
    assert!(shallow.contains(&cut_off), "{shallow}");
    let home = tempfile::tempdir().unwrap();
    for args in [
        &["--base", "origin/main", "--merge-base"][..],
        &["--base", "HEAD", "--head", "origin/main", "--merge-base"][..],
    ] {
        let v = ok_json_env(args, &ci, home.path());
        assert_eq!(v["selection"]["base"]["commit"], tip, "{args:?}: {v}");
    }
}

#[test]
fn a_revision_that_searches_history_is_refused_in_a_shallow_clone() {
    let r = GitRepo::new();
    let mut ids = Vec::new();
    for name in ["zero", "fix one", "two", "three"] {
        r.write("a.txt", name);
        ids.push(r.commit_all(name));
    }
    let home = tempfile::tempdir().unwrap();
    let v = ok_json_env(&["--base", "HEAD^{/fix}"], &r.dir, home.path());
    assert_eq!(v["selection"]["base"]["commit"], ids[1], "{v}");
    // The clone holds a match, but a newer one could be in the history it lacks.
    let clone = r.tmp.path().join("clone");
    clone_of(&r, &clone, &["--depth", "3"]);
    for args in [
        &["--base", "HEAD^{/fix}"][..],
        &["--commit", "HEAD^{/two}"][..],
    ] {
        let e = refused(args, &clone, home.path());
        assert_eq!(e["code"], "shallow_history", "{args:?}: {e}");
    }
    // `:/text` resolves nowhere, so more history would not help.
    for dir in [&r.dir, &clone] {
        let e = refused(&["--base", "HEAD", "--head", ":/two"], dir, home.path());
        assert_eq!(e["code"], "invalid_revision", "{e}");
        assert!(remedy_of(&e).contains("^{/text}"), "{e}");
    }
}

#[test]
fn a_revision_that_excludes_is_invalid() {
    let f = fixture();
    for args in [
        &["--commit", "^HEAD"][..],
        &["--base", "^HEAD~1"][..],
        &["--base", "HEAD", "--head", "^HEAD"][..],
    ] {
        let e = refused(args, &f.repo.dir, f.home.path());
        assert_eq!(e["code"], "invalid_revision", "{args:?}: {e}");
    }
    // More history would not make an exclusion a commit.
    let clone = f.repo.tmp.path().join("clone");
    clone_of(&f.repo, &clone, &["--depth", "1"]);
    for spec in ["^HEAD", "^HEAD^{/a}", "HEAD:docs"] {
        let e = refused(&["--base", spec], &clone, f.home.path());
        assert_eq!(e["code"], "invalid_revision", "{spec}: {e}");
    }
}

#[test]
fn a_revision_past_the_reflog_is_invalid() {
    let f = fixture();
    for args in [
        &["--base", "HEAD@{99}"][..],
        &["--base", "HEAD", "--head", "HEAD@{99}"][..],
        &["--commit", "HEAD@{99}"][..],
    ] {
        let e = refused(args, &f.repo.dir, f.home.path());
        assert_eq!(e["code"], "invalid_revision", "{args:?}: {e}");
    }
    // With a parent suffix git says why it stops: that is a failed git, in a shallow clone too.
    let clone = f.repo.tmp.path().join("clone");
    clone_of(&f.repo, &clone, &["--depth", "1"]);
    for dir in [&f.repo.dir, &clone] {
        for spec in ["HEAD@{99}^", "HEAD@{99}~1"] {
            let e = refused(&["--base", spec], dir, f.home.path());
            assert_eq!(e["code"], "git_failed", "{spec}: {e}");
            let message = e["message"].as_str().unwrap();
            assert!(message.contains("log for 'HEAD' only has"), "{e}");
        }
    }
}

#[test]
fn an_annotated_tag_stands_for_the_commit_it_tags() {
    let f = fixture();
    f.repo.git(&["tag", "-a", "-m", "t", "v1", &f.b]);
    for (args, side) in [(["--base", "v1"], "base"), (["--commit", "v1"], "head")] {
        let v = ok_json_env(&args, &f.repo.dir, f.home.path());
        assert_eq!(v["selection"][side]["commit"], f.b, "{v}");
    }
}

/// Git answers such a text all the same, and only warns that another commit may be meant.
#[test]
fn a_revision_git_warns_about_is_refused() {
    let f = fixture();
    f.repo.git(&["tag", "main", &f.a]);
    f.repo.git(&["tag", "-a", "-m", "t", "v1", &f.a]);
    let tag = f.repo.git(&["rev-parse", "v1"]);
    for id in [&f.a, &tag] {
        f.repo
            .git(&["update-ref", &format!("refs/heads/{id}"), &f.b]);
    }
    // Hex, and short of a full ID, if only by one digit.
    for name in ["cafe", &"c".repeat(39)] {
        f.repo.git(&["tag", name, &f.a]);
        f.repo.git(&["branch", name, &f.b]);
        let e = refused(&["--base", name], &f.repo.dir, f.home.path());
        assert_refusal(&e, "invalid_revision", "`refs/tags/<name>`");
    }
    for warns in ["true", "false"] {
        f.repo.git(&["config", "core.warnAmbiguousRefs", warns]);
        for args in [
            &["--base", "main"][..],
            &["--base", "HEAD", "--head", "main"][..],
            &["--commit", "main"][..],
        ] {
            let e = refused(args, &f.repo.dir, f.home.path());
            assert_refusal(&e, "invalid_revision", "`refs/tags/<name>`");
            assert_eq!(e["details"]["revision"], "main", "{e}");
            let message = e["message"].as_str().unwrap();
            assert!(
                message.contains("warning: refname 'main' is ambiguous"),
                "{e}"
            );
        }
    }
    // A full object ID wins over a ref of that name.
    for (spec, commit) in [
        ("refs/heads/main", &f.b),
        ("refs/tags/main", &f.a),
        (&f.a, &f.a),
        (&tag, &f.a),
    ] {
        let v = ok_json_env(&["--base", spec], &f.repo.dir, f.home.path());
        assert_eq!(v["selection"]["base"]["commit"], *commit, "{spec}: {v}");
    }
}

/// Git matches `^{/…}` by characters or by bytes, as the caller's locale says.
#[test]
fn a_history_search_reads_characters_as_the_callers_shell_does() {
    let r = GitRepo::new();
    r.write("a.txt", "1");
    let plain = r.commit_all("fix hello");
    r.write("a.txt", "2");
    let accented = r.commit_all("fix h\u{e9}llo");
    let home = tempfile::tempdir().unwrap();
    // This git answers only when it is told where the caller keeps the locale archive.
    let archive = "/the/callers/locale-archive";
    let stub = git_except(
        "*rev-parse*",
        &format!("[ \"$LOCALE_ARCHIVE\" = {archive} ] || {{ echo no archive >&2; exit 128; }}"),
    );
    let out = run_blindhunk_env(
        &["snapshot", "--json", "--base", "HEAD"],
        &r.dir,
        &[
            ("BLINDHUNK_HOME", home.path()),
            ("PATH", stub.path()),
            ("LOCALE_ARCHIVE", Path::new(archive)),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let probe = r
        .command()
        .env("LC_ALL", "C.UTF-8")
        .args(["rev-parse", "HEAD^{/fix h.llo}"])
        .output()
        .unwrap();
    if String::from_utf8_lossy(&probe.stdout).trim() != accented {
        std::io::stderr()
            .write_all(b"SKIPPED: git has no C.UTF-8 locale here\n")
            .unwrap();
        return;
    }
    let args = ["snapshot", "--json", "--base", "HEAD^{/fix h.llo}"];
    for (locale, expected) in [
        (&[("LC_ALL", "C.UTF-8")][..], &accented),
        (&[("LC_ALL", "C.UTF-8"), ("LC_CTYPE", "C")], &accented),
        (
            &[("LC_ALL", ""), ("LC_CTYPE", "C.UTF-8"), ("LANG", "C")],
            &accented,
        ),
        (
            &[("LC_ALL", ""), ("LC_CTYPE", ""), ("LANG", "C.UTF-8")],
            &accented,
        ),
        (&[("LC_ALL", "C"), ("LANG", "C.UTF-8")], &plain),
    ] {
        let mut env = vec![("BLINDHUNK_HOME", home.path())];
        env.extend(locale.iter().map(|&(k, v)| (k, Path::new(v))));
        let out = run_blindhunk_env(&args, &r.dir, &env);
        assert_eq!(out.status.code(), Some(0), "{locale:?}: {out:?}");
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            v["selection"]["base"]["commit"], *expected,
            "{locale:?}: {v}"
        );
    }
    // Where locales are found is the caller's too: whatever the shell then answers.
    let nowhere = r.tmp.path().join("no-locales");
    fs::create_dir(&nowhere).unwrap();
    let locale = [
        ("LC_ALL", Path::new("")),
        ("LC_CTYPE", Path::new("")),
        ("LANG", Path::new("en_US.UTF-8")),
        ("LOCPATH", &nowhere),
    ];
    let ask = |env: &[(&str, &Path)]| {
        let out = r
            .command()
            .envs(env.iter().copied())
            .args(["rev-parse", "HEAD^{/fix h.llo}"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    // Unless the locale is there without `LOCPATH`, hiding it changes nothing.
    if ask(&locale[..3]) != accented {
        std::io::stderr()
            .write_all(b"SKIPPED: git has no en_US.UTF-8 locale here\n")
            .unwrap();
        return;
    }
    let shell = ask(&locale);
    if shell == accented {
        std::io::stderr()
            .write_all(b"SKIPPED: git finds its locale despite this LOCPATH\n")
            .unwrap();
        return;
    }
    let mut env = vec![("BLINDHUNK_HOME", home.path())];
    env.extend(locale);
    let out = run_blindhunk_env(&args, &r.dir, &env);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["selection"]["base"]["commit"], shell, "{v}");
}

/// The silent exit 128 that means "no such revision" is the first step's alone, and the question
/// about warnings fails like any other git run.
#[test]
fn a_failed_peel_is_not_an_unknown_revision() {
    let f = fixture();
    for (pattern, then, spec, said) in [
        (
            format!("*'{}^{{commit}}'", f.a),
            "exit 128",
            f.a.as_str(),
            "failed with 128",
        ),
        (
            "*warnAmbiguousRefs=true*".to_owned(),
            "kill -9 $$",
            "HEAD",
            "signal",
        ),
        (
            "*warnAmbiguousRefs=true*".to_owned(),
            "echo fatal: cut short >&2; exit 128",
            "HEAD",
            "fatal: cut short",
        ),
    ] {
        let stub = git_except(&pattern, then);
        let out = run_blindhunk_env(
            &["snapshot", "--json", "--base", spec],
            &f.repo.dir,
            &[("BLINDHUNK_HOME", f.home.path()), ("PATH", stub.path())],
        );
        assert_eq!(out.status.code(), Some(3), "{pattern}: {out:?}");
        let e: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(e["error"]["code"], "git_failed", "{pattern}: {e}");
        let message = e["error"]["message"].as_str().unwrap();
        assert!(message.contains(said), "{pattern}: {e}");
    }
}

#[test]
fn a_reflog_date_is_read_in_the_callers_time_zone() {
    let r = GitRepo::new();
    let commit_at = |time: &str, text: &str| {
        r.write("a.txt", text);
        r.git(&["add", "-A"]);
        let out = r
            .command()
            .env("GIT_COMMITTER_DATE", time)
            .args(["commit", "-q", "-m", text])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        r.git(&["rev-parse", "HEAD"])
    };
    let first = commit_at("2023-11-14T12:00:00Z", "one");
    let second = commit_at("2023-11-15T00:00:00Z", "two");
    let home = tempfile::tempdir().unwrap();
    let args = ["snapshot", "--json", "--base", "main@{2023-11-15 07:00:00}"];
    let zones = r.tmp.path().join("zones");
    fs::create_dir(&zones).unwrap();
    // 07:00 is after the second commit in UTC, and before it twelve hours to the east.
    let mut cases = vec![("UTC0", &second), ("XXX-12", &first)];
    // The same twelve hours from a zone file that is only under `TZDIR`.
    match fs::copy("/usr/share/zoneinfo/Etc/GMT-12", zones.join("Here")) {
        Ok(_) => cases.push(("Here", &first)),
        Err(e) => std::io::stderr()
            .write_all(format!("SKIPPED: TZDIR, no zone file: {e}\n").as_bytes())
            .unwrap(),
    }
    for (zone, expected) in cases {
        let env = [
            ("BLINDHUNK_HOME", home.path()),
            ("TZ", Path::new(zone)),
            ("TZDIR", &zones),
        ];
        let out = run_blindhunk_env(&args, &r.dir, &env);
        assert_eq!(out.status.code(), Some(0), "{zone}: {out:?}");
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["selection"]["base"]["commit"], *expected, "{zone}: {v}");
    }
    // Before the reflog starts git answers with its oldest entry, and says so.
    let e = refused(
        &["--base", "main@{2023-11-01 00:00:00}"],
        &r.dir,
        home.path(),
    );
    assert_refusal(&e, "invalid_revision", "commit ID");
    let message = e["message"].as_str().unwrap();
    assert!(message.contains("only goes back to"), "{e}");
}

/// `<rev>:<path>` names something inside a revision, whatever the trees hold: never a revision.
#[test]
fn a_revision_that_names_a_path_is_invalid() {
    let r = GitRepo::new();
    r.write("dir/a", "a\n");
    r.write("dir^{commit}/b", "b\n");
    r.write("d/f", "f\n");
    let first = r.commit_all("fix: x");
    r.write("dir/a", "changed\n");
    let second = r.commit_all("second");
    let links = [
        ("sub", &first),
        ("sub^{commit}", &second),
        ("d/sub", &second),
    ];
    for (name, id) in links {
        let entry = format!("160000,{id},{name}");
        r.git(&["update-index", "--add", "--cacheinfo", &entry]);
    }
    r.git(&["commit", "-q", "-m", "links"]);
    let home = tempfile::tempdir().unwrap();
    let selections = |spec: &'static str| {
        [
            vec!["--base", spec],
            vec!["--base", "HEAD", "--head", spec],
            vec!["--commit", spec],
            vec!["--staged", "--base", spec],
            vec!["--base", spec, "--merge-base"],
        ]
    };
    for spec in [
        "HEAD:dir",
        ":dir",
        "HEAD:sub",
        ":sub",
        "HEAD^{tree}:sub",
        "HEAD@{0}:./sub",
        "foo{bar:x",
    ] {
        for args in selections(spec) {
            let e = refused(&args, &r.dir, home.path());
            assert_eq!(e["code"], "invalid_revision", "{args:?}: {e}");
            let remedy = remedy_of(&e);
            for part in [
                "the revision alone",
                "relative to the repository root",
                "`--staged`",
                "write `.`",
            ] {
                assert!(remedy.contains(part), "{part}: {e}");
            }
        }
    }
    // Git reads `./` from the directory it runs in, not from the one asked about.
    let e = refused(&["--base", "HEAD:./sub"], &r.path("d"), home.path());
    assert_eq!(e["code"], "invalid_revision", "{e}");
    // A colon inside braces is part of the revision.
    let v = ok_json_env(&["--base", "HEAD^{/fix: x}"], &r.dir, home.path());
    assert_eq!(v["selection"]["base"]["commit"], first, "{v}");
}

#[test]
fn an_abbreviated_id_that_a_blob_shares_names_the_commit() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    let write = |kind: &str, text: &str| {
        r.write(".git/made", text);
        r.git(&["hash-object", "-t", kind, "-w", ".git/made"])
    };
    let tree = write("tree", "");
    let who = "author t <t@t> 1700000000 +0000\ncommitter t <t@t> 1700000000 +0000\n";
    let commit = write("commit", &format!("tree {tree}\n{who}\nshared\n"));
    // Found by search: this blob's ID begins like the commit's.
    let blob = write("blob", "110879\n");
    assert_eq!(commit[..4], blob[..4]);
    let home = tempfile::tempdir().unwrap();
    let v = ok_json_env(&["--base", &commit[..4]], &r.dir, home.path());
    assert_eq!(v["selection"]["base"]["commit"], commit, "{v}");
}

/// Git shows the first entry of a repeated name, a record would hold the last.
#[test]
fn a_tree_that_holds_a_path_twice_is_refused() {
    let r = GitRepo::new();
    r.write("a", "one\n");
    r.write("d/x", "one\n");
    r.commit_all("base");
    let id = |rev: &str| r.git(&["rev-parse", rev]);
    let mktree = |listing: String| {
        let mut child = r
            .command()
            .arg("mktree")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(listing.as_bytes()).unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let (a, d) = (id("HEAD:a"), id("HEAD:d"));
    r.write("other", "two\n");
    let other = r.git(&["hash-object", "-w", "other"]);
    let d2 = mktree(format!("100644 blob {other}\tx\n"));
    let trees = [
        (
            "`a`",
            format!("100644 blob {other}\ta\n100644 blob {a}\ta\n040000 tree {d}\td\n"),
        ),
        (
            "`d/x`",
            format!("100644 blob {a}\ta\n040000 tree {d2}\td\n040000 tree {d}\td\n"),
        ),
    ];
    let home = tempfile::tempdir().unwrap();
    for (path, listing) in trees {
        let tree = mktree(listing);
        let commit = r.git(&["commit-tree", &tree, "-p", "HEAD", "-m", "twice"]);
        for args in [
            &["--commit", &commit][..],
            &["--base", "HEAD", "--head", &commit][..],
            &["--base", &commit][..],
        ] {
            let e = refused(args, &r.dir, home.path());
            assert_eq!(e["code"], "git_failed", "{args:?}: {e}");
            let message = e["message"].as_str().unwrap();
            assert!(
                message.contains(&commit) && message.contains(path),
                "{args:?}: {e}"
            );
            assert!(remedy_of(&e).contains("git fsck"), "{e}");
        }
        // HEAD's tree is read whatever is compared: a HEAD that holds the path refuses everything.
        let clean = id("main");
        r.git(&["update-ref", "--no-deref", "HEAD", &commit]);
        for args in [
            &[][..],
            &["--staged"][..],
            &["--base", &clean, "--head", &clean][..],
        ] {
            let e = refused(args, &r.dir, home.path());
            assert_eq!(e["code"], "git_failed", "{args:?}: {e}");
            let remedy = remedy_of(&e);
            assert!(
                remedy.contains("`git branch <keep> HEAD`")
                    && remedy.contains("`git branch <new> <commit>`")
                    && remedy.contains("`git symbolic-ref HEAD refs/heads/<new>`")
                    && remedy.contains("HEAD is then on `<new>`"),
                "{e}"
            );
        }
        // The remedy, followed.
        r.git(&["branch", "-f", "keep", "HEAD"]);
        r.git(&["branch", "-f", "safe", &clean]);
        r.git(&["symbolic-ref", "HEAD", "refs/heads/safe"]);
        ok_json_env(&[], &r.dir, home.path());
        r.git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    }
}

#[test]
fn an_index_that_holds_a_path_twice_is_refused() {
    let r = GitRepo::new();
    r.write("*", "one\n");
    r.commit_all("base");
    r.write("b", "two\n");
    r.write("c", "three\n");
    r.git(&["add", "b", "c"]);
    // Renaming the second entry in place leaves two of `*`; git does not check the checksum.
    let index = r.path(".git/index");
    let mut bytes = fs::read(&index).unwrap();
    let at = bytes.windows(4).position(|w| w == [0, 1, b'b', 0]).unwrap();
    bytes[at + 2] = b'*';
    let end = bytes.len() - 20;
    bytes[end..].fill(0);
    fs::write(&index, &bytes).unwrap();
    let home = tempfile::tempdir().unwrap();
    for args in [&[][..], &["--staged"][..]] {
        let e = refused(args, &r.dir, home.path());
        assert_eq!(e["code"], "git_failed", "{args:?}: {e}");
        let message = e["message"].as_str().unwrap();
        assert!(message.contains("the index holds `*` twice"), "{e}");
        let remedy = remedy_of(&e);
        assert!(
            remedy.contains("git rev-parse --git-path index")
                && remedy.contains(
                    "`git -c core.fsmonitor=false --literal-pathspecs reset -- '<path>'`"
                )
                && remedy
                    .contains("`git -c core.fsmonitor=false --literal-pathspecs add -- '<path>'`")
                && remedy.contains(r"`'` of the path as `'\''`"),
            "{e}"
        );
    }
    // The remedy, followed: the other staged file stays, though the path reads as a pattern.
    fs::copy(&index, r.tmp.path().join("index.saved")).unwrap();
    let literal = ["-c", "core.fsmonitor=false", "--literal-pathspecs"];
    r.git(&[&literal[..], &["reset", "-q", "--", "*"]].concat());
    assert_eq!(r.git(&["diff", "--cached", "--name-only"]), "c");
    ok_json_env(&["--staged"], &r.dir, home.path());
    // Stages that file alone: `b` is on disk and untracked.
    r.write("*", "changed\n");
    r.git(&[&literal[..], &["add", "--", "*"]].concat());
    assert_eq!(r.git(&["diff", "--cached", "--name-only"]), "*\nc");
}

#[test]
fn the_requested_path_is_resolved_once() {
    let [a, b] = ["a.txt", "b.txt"].map(|name| {
        let r = GitRepo::new();
        r.write(name, "a\n");
        r.commit_all("base");
        r.write(name, "dirty\n");
        r
    });
    let link = a.tmp.path().join("link");
    std::os::unix::fs::symlink(&a.dir, &link).unwrap();
    // The link is repointed after blindhunk resolved it, before git is asked about it.
    let swap = format!("/bin/ln -sfn {} {}", b.dir.display(), link.display());
    let stub = git_except("--version", &swap);
    let home = tempfile::tempdir().unwrap();
    let out = run_blindhunk_env(
        &["snapshot", "--json", link.to_str().unwrap()],
        a.tmp.path(),
        &[("BLINDHUNK_HOME", home.path()), ("PATH", stub.path())],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(fs::read_link(&link).unwrap(), b.dir);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let first = ok_json_env(&[], &a.dir, home.path());
    assert_eq!(v["root"], first["root"], "{v}");
    assert_eq!(v["entries"], first["entries"], "{v}");
    assert_eq!(v["entries"][0]["path"], "a.txt", "{v}");
}

/// Git would peel a tag and list a tree: neither is the parent a commit is compared with.
#[test]
fn a_parent_that_is_no_commit_is_never_compared() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    r.write("evil.sh", "evil\n");
    let second = r.commit_all("next");
    let tree = r.git(&["rev-parse", "HEAD^{tree}"]);
    r.git(&["tag", "-a", "-m", "t", "of-commit", &second]);
    r.git(&["tag", "-a", "-m", "t", "of-tree", &tree]);
    let child_of = |parent: &str| {
        let who = "author t <t@t> 1700000000 +0000\ncommitter t <t@t> 1700000000 +0000\n";
        r.write(
            ".git/made",
            &format!("tree {tree}\nparent {parent}\n{who}\nm\n"),
        );
        r.git(&[
            "hash-object",
            "-t",
            "commit",
            "-w",
            "--literally",
            ".git/made",
        ])
    };
    let home = tempfile::tempdir().unwrap();
    let refuse = |dir: &Path, commit: &str, parent: &str| {
        let e = refused(&["--commit", commit], dir, home.path());
        assert_eq!(e["code"], "git_failed", "{parent}: {e}");
        let message = e["message"].as_str().unwrap();
        assert!(
            message.contains(commit) && message.contains(parent),
            "{parent}: {e}"
        );
        let remedy = remedy_of(&e);
        assert!(
            remedy.contains("restore") && remedy.contains("--base <A> --head <B>"),
            "{e}"
        );
    };
    let tag = r.git(&["rev-parse", "of-commit"]);
    for parent in [
        tag.clone(),
        r.git(&["rev-parse", "of-tree"]),
        // Another commit's tree: git itself refuses a commit whose own tree is also its parent.
        r.git(&["rev-parse", "HEAD~1^{tree}"]),
        "1".repeat(40),
    ] {
        refuse(&r.dir, &child_of(&parent), &parent);
    }
    // A plain clone delivers it, told by the source that the commit is a shallow boundary.
    let commit = child_of(&tag);
    r.git(&["update-ref", "refs/heads/main", &commit]);
    r.write(".git/shallow", &format!("{commit}\n"));
    let clone = r.tmp.path().join("clone");
    clone_of(&r, &clone, &[]);
    assert!(clone.join(".git/shallow").is_file());
    refuse(&clone, &commit, &tag);
}

#[cfg(feature = "test-hooks")]
#[test]
fn the_unborn_test_asks_git_once_however_deep_the_branch_is() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    // A junk ref where a parent would be: the lookup of every name below it fails.
    r.write(".git/refs/heads/a", "junk\n");
    r.write(
        ".git/HEAD",
        &format!("ref: refs/heads/a{}\n", "/b".repeat(40)),
    );
    let home = tempfile::tempdir().unwrap();
    let log = home.path().join("spawns");
    let out = run_blindhunk_env(
        &["snapshot", "--json"],
        &r.dir,
        &[
            ("BLINDHUNK_HOME", home.path()),
            ("BLINDHUNK_TEST_SPAWN_LOG", &log),
        ],
    );
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(e["error"]["code"], "invalid_revision", "{e}");
    let log = fs::read_to_string(log).unwrap();
    let runs = |word: &str| log.lines().filter(|l| l.contains(word)).count();
    assert_eq!((runs("show-ref"), runs("for-each-ref")), (1, 1), "{log}");
}

#[cfg(feature = "test-hooks")]
#[test]
fn a_git_that_timed_out_is_not_asked_a_second_time() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    let stub = git_except("*--show-toplevel*", "exec /bin/sleep 60");
    let home = tempfile::tempdir().unwrap();
    let log = home.path().join("spawns");
    let out = run_blindhunk_env(
        &["snapshot", "--json", "--capture-task-start"],
        &r.dir,
        &[
            ("BLINDHUNK_HOME", home.path()),
            ("PATH", stub.path()),
            ("BLINDHUNK_TEST_SPAWN_LOG", &log),
            ("BLINDHUNK_TEST_GIT_TIMEOUT_MS", Path::new("3000")),
        ],
    );
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(e["error"]["code"], "git_failed", "{e}");
    assert!(
        e["error"]["message"]
            .as_str()
            .unwrap()
            .contains("timed out"),
        "{e}"
    );
    let log = fs::read_to_string(log).unwrap();
    let asked = log
        .lines()
        .filter(|l| l.contains("--show-toplevel"))
        .count();
    assert_eq!(asked, 1, "{log}");
}

/// The base of `--commit` is what `git rev-parse C^` gives in a full clone, for every shape of a
/// commit object.
#[test]
fn the_first_parent_is_the_one_git_reads() {
    let home = tempfile::tempdir().unwrap();
    for format in ["sha1", "sha256"] {
        let r = GitRepo::new();
        fs::remove_dir_all(r.path(".git")).unwrap();
        r.git(&[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={format}"),
        ]);
        r.write("a.txt", "a\n");
        let other = r.commit_all("base");
        r.write("a.txt", "b\n");
        r.commit_all("next");
        let tree = r.git(&["rev-parse", "HEAD^{tree}"]);
        let who = "author t <t@t> 1700000000 +0000\ncommitter t <t@t> 1700000000 +0000\n";
        let commit = |text: String| {
            r.write(".git/made", &text);
            r.git(&[
                "hash-object",
                "-t",
                "commit",
                "-w",
                "--literally",
                ".git/made",
            ])
        };
        // 40 digits are a whole ID in one format and an abbreviation in the other.
        let cut = &other[..40];
        let cases = [
            ("root", other.clone()),
            ("child", r.git(&["rev-parse", "HEAD"])),
            (
                "message",
                commit(format!("tree {tree}\n{who}\nparent {other}\n")),
            ),
            (
                "header",
                commit(format!("tree {tree}\n{who}parent {other}\n\nm\n")),
            ),
            (
                "upper case",
                commit(format!(
                    "tree {tree}\nparent {}\n{who}\nm\n",
                    other.to_uppercase()
                )),
            ),
            ("no newline", commit(format!("tree {tree}\nparent {other}"))),
            ("40 digits", commit(format!("tree {tree}\nparent {cut}\n"))),
            ("short name", commit(format!("tree {tree}\nparent main\n"))),
            (
                "name",
                commit(format!("tree {tree}\nparent main\n{who}\nm\n")),
            ),
            (
                "abbreviation",
                commit(format!("tree {tree}\nparent {}\n{who}\nm\n", &other[..12])),
            ),
        ];
        let git = |rev: String| {
            let out = r
                .command()
                .args(["rev-parse", "--verify", "--quiet", &rev])
                .output()
                .unwrap();
            let id = String::from_utf8(out.stdout).unwrap().trim().to_owned();
            out.status.success().then_some(id)
        };
        for (name, c) in cases {
            // A commit Git will not read is no revision.
            if git(format!("{c}^{{commit}}")).is_none() {
                assert!(!["upper case", "no newline", "short name"].contains(&name));
                let e = refused(&["--commit", &c], &r.dir, home.path());
                assert_eq!(e["code"], "invalid_revision", "{format} {name}: {e}");
                continue;
            }
            let v = ok_json_env(&["--commit", &c], &r.dir, home.path());
            let base = v["selection"]["base"]["commit"].as_str();
            let expected = git(format!("{c}^"));
            assert_eq!(base, expected.as_deref(), "{format} {name}: {v}");
        }
        // Behind the cut of a shallow clone the parent is named and not held.
        let clone = r.tmp.path().join("clone");
        clone_of(&r, &clone, &["--depth", "1"]);
        let e = refused(&["--commit", "HEAD"], &clone, home.path());
        assert_eq!(e["code"], "shallow_history", "{format}: {e}");
    }
}

#[test]
fn a_head_lookup_cut_off_by_a_signal_is_not_a_damaged_head() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    let home = tempfile::tempdir().unwrap();
    for lookup in [
        "*'--end-of-options HEAD'",
        "*'^{commit}'",
        "*symbolic-ref*",
        "*--resolve-git-dir*",
        "*--show-toplevel*",
    ] {
        // The second lookup runs only after the first found no commit.
        let first = if lookup == "*symbolic-ref*" {
            "*'--end-of-options HEAD') exit 1;; "
        } else {
            ""
        };
        let stub = git_except(&format!("{first}{lookup}"), "kill -9 $$");
        let out = run_blindhunk_env(
            &["snapshot", "--json"],
            &r.dir,
            &[("BLINDHUNK_HOME", home.path()), ("PATH", stub.path())],
        );
        assert_eq!(out.status.code(), Some(3), "{lookup}: {out:?}");
        let e: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(e["error"]["code"], "git_failed", "{lookup}: {e}");
        let message = e["error"]["message"].as_str().unwrap();
        assert!(!message.contains("does not accept"), "{lookup}: {e}");
        let remedy = remedy_of(&e["error"]);
        assert!(remedy.starts_with("fix the `git` failure"), "{lookup}: {e}");
    }
}

#[test]
fn a_damaged_head_keeps_what_git_said() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.commit_all("base");
    fs::write(r.path(".git/shallow"), "junk\n").unwrap();
    let home = tempfile::tempdir().unwrap();
    let e = refused(&[], &r.dir, home.path());
    assert_eq!(e["code"], "invalid_revision", "{e}");
    let message = e["message"].as_str().unwrap();
    assert!(message.contains("bad shallow line"), "{e}");
}

/// The loose ref `a` hides the packed `a/b` from the lookup, not from the listing.
#[test]
fn a_listed_branch_below_an_existing_branch_is_not_unborn() {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    let head = r.commit_all("base");
    r.write(
        ".git/packed-refs",
        &format!("# pack-refs with: peeled fully-peeled sorted \n{head} refs/heads/a/b\n"),
    );
    r.git(&["symbolic-ref", "HEAD", "refs/heads/a/b"]);
    r.write(".git/refs/heads/a", &format!("{head}\n"));
    let home = tempfile::tempdir().unwrap();
    let e = refused(&[], &r.dir, home.path());
    assert_eq!(e["code"], "invalid_revision", "{e}");
}
