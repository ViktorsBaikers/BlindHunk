#![cfg(unix)]
//! AC-007: no snapshot, cache or data command writes to the checkout. A dirty repository armed
//! against careless readers (untracked file, staged change, stash, touched mtime, stale index)
//! must be byte-identical, `.git/**` and the index mtime included, after every command.

mod support;

use std::path::Path;

use serde_json::Value;
use support::{armed_dirty_repo, run_blindhunk_env, tree_manifest};

#[test]
fn all_commands_leave_dirty_repo_byte_identical() {
    let r = armed_dirty_repo();
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path().join("home");
    let before = tree_manifest(&r.dir);
    let out_dir = scratch.path();

    let run = |args: &[&str]| {
        let out = run_blindhunk_env(args, &r.dir, &[("BLINDHUNK_HOME", &home)]);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
        assert_eq!(
            tree_manifest(&r.dir),
            before,
            "{args:?} changed the worktree or .git"
        );
        out
    };

    for args in [
        &["snapshot", "--json"][..],
        &["snapshot", "--staged", "--json"],
        &["snapshot", "--base", "HEAD", "--json"],
        &["snapshot", "--base", "HEAD", "--merge-base", "--json"],
        &["snapshot", "--commit", "HEAD", "--json"],
        &["snapshot", "--include-untracked", "--json"],
        &["snapshot", "--paths", "src", "--json"],
    ] {
        run(args);
    }
    let captured = run(&["snapshot", "--capture-task-start", "--json"]);
    let v: Value = serde_json::from_slice(&captured.stdout).unwrap();
    let id = v["selection"]["task_start_id"].as_str().unwrap().to_owned();
    run(&["snapshot", "--task-start", &id, "--json"]);

    for args in [
        &["cache", "stats", "--json"][..],
        &["cache", "prune", "--json"],
        &["cache", "prune", "--max-bytes", "0", "--yes", "--json"],
        &["cache", "repair", "--json"],
    ] {
        run(args);
    }

    let archive = out_dir.join("archive.json");
    let archive = archive.to_str().unwrap();
    run(&["data", "export", "--output", archive, "--json"]);
    assert!(Path::new(archive).is_file());
    run(&["data", "purge", "--all", "--json"]);
    assert!(home.join("data").is_dir(), "a preview must keep the store");
    let root = std::fs::read_dir(home.join("data/roots"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name()
        .into_string()
        .unwrap();
    run(&["data", "purge", "--root", &root, "--yes", "--json"]);
    run(&["data", "purge", "--all", "--yes", "--json"]);
    assert!(!home.join("data").exists());
}

#[test]
fn tree_manifest_detects_new_empty_dirs_and_mtime_touches() {
    let r = armed_dirty_repo();
    let before = tree_manifest(&r.dir);
    // A touch that leaves bytes alone.
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(r.path("touched.txt"))
        .unwrap();
    file.set_modified(std::time::SystemTime::now()).unwrap();
    drop(file);
    let touched = tree_manifest(&r.dir);
    assert_ne!(touched, before, "an mtime touch went unseen");
    assert_eq!(
        touched.keys().collect::<Vec<_>>(),
        before.keys().collect::<Vec<_>>()
    );
    // An empty directory, in the worktree and under .git.
    for dir in ["empty", ".git/empty"] {
        let before = tree_manifest(&r.dir);
        std::fs::create_dir(r.path(dir)).unwrap();
        let after = tree_manifest(&r.dir);
        assert!(after.contains_key(&format!("{dir}/")), "{dir}: {after:?}");
        assert_ne!(after, before, "new empty {dir} went unseen");
    }
}

#[test]
fn tree_manifest_detects_directory_mtime_changes() {
    let r = armed_dirty_repo();
    let before = tree_manifest(&r.dir);
    // Creating and removing a file leaves the same entries and bytes, but the directory mtime moved.
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(r.path("src/tmp.txt"), b"x").unwrap();
    std::fs::remove_file(r.path("src/tmp.txt")).unwrap();
    let after = tree_manifest(&r.dir);
    assert_eq!(
        after.keys().collect::<Vec<_>>(),
        before.keys().collect::<Vec<_>>()
    );
    assert_ne!(
        after["src/"], before["src/"],
        "a directory mtime change went unseen"
    );
}
