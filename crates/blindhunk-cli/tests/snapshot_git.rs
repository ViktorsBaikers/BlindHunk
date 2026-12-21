#![cfg(unix)]

mod support;

use std::fs;
use std::time::Instant;

use blindhunk_repo::identity::{self, Content, FileEntry, root_id, worktree_id};
use blindhunk_repo::record::Mode;
use blindhunk_repo::snapshot::{Selection, resolve};
use support::{
    GitRepo, armed_config_repo, armed_dirty_repo, digest, entry, run_blindhunk, run_blindhunk_env,
    snapshot_json, stub_git, tree_manifest, twin,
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
