//! Concurrent writers and a killed writer never corrupt the store (INV-007).
//! Needs the kill-point hook: `cargo test -p blindhunk-cli --features test-hooks`.
#![cfg(feature = "test-hooks")]

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::Value;
use support::{BIN, GitRepo};

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn fixture_copy(tmp: &Path) -> PathBuf {
    let copy = tmp.join("shared");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/retry/native"),
        &copy,
    );
    copy.canonicalize().unwrap()
}

/// Starts a `--fixture-dir` demo; `kill_point` arms the cache-write hook.
fn spawn_demo(copy: &Path, home: &Path, kill_point: Option<&Path>) -> Child {
    Command::new(BIN)
        .env("BLINDHUNK_HOME", home)
        .envs(kill_point.map(|dir| ("BLINDHUNK_TEST_KILL_POINT_DIR", dir)))
        .args([
            "demo",
            "--runtime",
            "native",
            "--format",
            "json",
            "--fixture-dir",
        ])
        .arg(copy)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn integrity(db: &Path) {
    let conn = Connection::open(db).unwrap();
    let ok: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ok, "ok", "{}", db.display());
}

/// Every `*.sqlite` under `home` passes SQLite's integrity check.
fn all_integrity(home: &Path, at_least: usize) {
    let mut seen = 0;
    for side in ["data", "cache"] {
        for root in fs::read_dir(home.join(side).join("roots")).unwrap() {
            for file in fs::read_dir(root.unwrap().path()).unwrap() {
                let path = file.unwrap().path();
                if path.extension().is_some_and(|e| e == "sqlite") {
                    integrity(&path);
                    seen += 1;
                }
            }
        }
    }
    assert!(seen >= at_least, "found {seen} databases");
}

fn worktree_of(dir: &Path, home: &Path) -> String {
    let out = Command::new(BIN)
        .args(["snapshot", "--json"])
        .current_dir(dir)
        .env("BLINDHUNK_HOME", home)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    v["root"]["worktree_id"].as_str().unwrap().to_owned()
}

#[test]
fn linked_worktrees_concurrent_runs_not_corrupted() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn f() {}\n");
    repo.commit_all("base");
    let second = repo.tmp.path().join("linked");
    repo.git(&[
        "worktree",
        "add",
        "-q",
        second.to_str().unwrap(),
        "-b",
        "linked",
    ]);
    let second = second.canonicalize().unwrap();
    let shared = fixture_copy(tmp.path());
    let (wt_a, wt_b) = (worktree_of(&repo.dir, &home), worktree_of(&second, &home));
    assert_ne!(wt_a, wt_b);

    let start = Instant::now();
    std::thread::scope(|s| {
        let mut jobs = Vec::new();
        let home = &home;
        for dir in [&repo.dir, &second] {
            jobs.push(s.spawn(move || {
                (0..4)
                    .map(|_| {
                        Command::new(BIN)
                            .args(["snapshot", "--capture-task-start", "--json"])
                            .current_dir(dir)
                            .env("BLINDHUNK_HOME", home)
                            .output()
                            .unwrap()
                    })
                    .collect::<Vec<_>>()
            }));
        }
        let demos: Vec<_> = (0..2).map(|_| spawn_demo(&shared, home, None)).collect();
        for job in jobs {
            for out in job.join().unwrap() {
                assert_eq!(out.status.code(), Some(0), "{out:?}");
            }
        }
        for child in demos {
            let out = child.wait_with_output().unwrap();
            assert_eq!(out.status.code(), Some(0), "{out:?}");
        }
    });
    assert!(start.elapsed() < Duration::from_secs(120));

    all_integrity(&home, 3);
    let mut per_worktree = BTreeMap::new();
    let mut runs = Vec::new();
    for root in fs::read_dir(home.join("data/roots")).unwrap() {
        let db = Connection::open(root.unwrap().path().join("history.sqlite")).unwrap();
        let mut stmt = db
            .prepare("SELECT worktree_id, count(*) FROM task_starts GROUP BY 1")
            .unwrap();
        for row in stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .unwrap()
        {
            let (wt, n) = row.unwrap();
            per_worktree.insert(wt, n);
        }
        let mut stmt = db.prepare("SELECT run_id, worktree_id FROM runs").unwrap();
        for row in stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
        {
            runs.push(row.unwrap());
        }
    }
    assert_eq!(per_worktree, BTreeMap::from([(wt_a, 4), (wt_b, 4)]));
    let dir_worktree = worktree_of(&shared, &home);
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_ne!(runs[0].0, runs[1].0);
    for (_, wt) in &runs {
        assert_eq!(wt, &dir_worktree);
    }
}

#[test]
fn sigkill_mid_write_leaves_no_partial_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, hook) = (tmp.path().join("home"), tmp.path().join("hook"));
    fs::create_dir(&hook).unwrap();
    let shared = fixture_copy(tmp.path());
    let mut child = spawn_demo(&shared, &home, Some(&hook));
    let deadline = Instant::now() + Duration::from_secs(60);
    while !hook.join("in-write").exists() {
        assert!(
            Instant::now() < deadline,
            "the demo never reached the cache write"
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "the demo ended before the cache write"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    child.wait().unwrap();

    let cache_root = fs::read_dir(home.join("cache/roots"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let db = Connection::open(cache_root.join("cache.sqlite")).unwrap();
    let entries: i64 = db
        .query_row("SELECT count(*) FROM entries", [], |r| r.get(0))
        .unwrap();
    assert_eq!(entries, 0, "the killed write left no entry");
    drop(db);
    all_integrity(&home, 1);

    let repair = Command::new(BIN)
        .args(["cache", "repair", "--json"])
        .env("BLINDHUNK_HOME", &home)
        .output()
        .unwrap();
    assert_eq!(repair.status.code(), Some(0), "{repair:?}");
    let report: Value = serde_json::from_slice(&repair.stdout).unwrap();
    assert_eq!(report["corrupt"], 0, "{report}");
    assert_eq!(report["databases_recreated"], 0, "{report}");

    // The rerun re-executes and stores the cells the killed run never wrote.
    let rerun = spawn_demo(&shared, &home, None).wait_with_output().unwrap();
    assert_eq!(rerun.status.code(), Some(0), "{rerun:?}");
    let db = Connection::open(cache_root.join("cache.sqlite")).unwrap();
    let entries: i64 = db
        .query_row("SELECT count(*) FROM entries", [], |r| r.get(0))
        .unwrap();
    assert!(entries > 0);
}
