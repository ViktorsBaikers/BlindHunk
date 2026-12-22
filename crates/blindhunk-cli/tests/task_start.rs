#![cfg(unix)]

mod support;

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::Value;
use support::{GitRepo, entry, ok_json_env, pairs, rows, run_blindhunk_env, tree_manifest};

fn run(args: &[&str], dir: &Path, home: &Path) -> Output {
    run_blindhunk_env(args, dir, &[("BLINDHUNK_HOME", home)])
}

fn capture(dir: &Path, home: &Path) -> (String, Value) {
    let v = ok_json_env(&["--capture-task-start"], dir, home);
    (
        v["selection"]["task_start_id"].as_str().unwrap().to_owned(),
        v,
    )
}

fn base_repo() -> GitRepo {
    let r = GitRepo::new();
    r.write("a.txt", "a\n");
    r.write("b.txt", "b\n");
    r.write("c.txt", "c\n");
    r.commit_all("base");
    r
}

#[test]
fn task_start_reports_only_changes_since_capture() {
    let r = base_repo();
    let home = tempfile::tempdir().unwrap();
    // Before the capture: a tracked edit and an untracked file.
    r.write("a.txt", "a-before\n");
    r.write("pre-existing.txt", "p\n");
    let (id, captured) = capture(&r.dir, home.path());
    let before = tree_manifest(&r.dir);

    // Nothing changed since: nothing to report.
    let same = ok_json_env(&["--task-start", &id], &r.dir, home.path());
    assert_eq!(pairs(&same, "path", "status"), rows(&[]));
    // Comparing changes nothing in the repository (capture writes to the store only).
    assert_eq!(tree_manifest(&r.dir), before);

    r.write("b.txt", "b-after\n");
    r.write("new.txt", "n\n");
    let v = ok_json_env(&["--task-start", &id], &r.dir, home.path());
    assert_eq!(v["selection"]["mode"], "task_start");
    assert_eq!(v["selection"]["task_start_id"], id);
    assert_eq!(
        pairs(&v, "path", "status"),
        rows(&[("b.txt", "modified"), ("new.txt", "added")])
    );
    // The base is exactly the captured worktree, pre-existing edit and untracked file included.
    assert_eq!(v["identities"]["base"], captured["identities"]["head"]);
    assert_eq!(v["identities"]["base"], captured["identities"]["unstaged"]);
    assert_ne!(v["identities"]["head"], v["identities"]["base"]);
    assert!(v["identities"]["staged"].is_null());
    assert!(v["identities"]["unstaged"].is_null());
    let b = v["entries"][0].clone();
    assert_eq!(b["old_digest"], support::digest(b"b\n"));
    assert_eq!(b["new_digest"], support::digest(b"b-after\n"));

    // Edited back to the captured bytes: unchanged again. Deleting a captured file is a deletion.
    r.write("b.txt", "b\n");
    fs::remove_file(r.path("pre-existing.txt")).unwrap();
    r.write("a.txt", "a-before\n");
    let v = ok_json_env(&["--task-start", &id], &r.dir, home.path());
    assert_eq!(
        pairs(&v, "path", "status"),
        rows(&[("new.txt", "added"), ("pre-existing.txt", "deleted")])
    );
    // Contents that are no longer known are not claimed to be binary.
    assert!(v["entries"][1]["binary"].is_null());

    // `--paths` scopes both sides.
    let v = ok_json_env(
        &["--task-start", &id, "--paths", "new.txt"],
        &r.dir,
        home.path(),
    );
    assert_eq!(pairs(&v, "path", "status"), rows(&[("new.txt", "added")]));
}

/// Entries whose bytes were not readable at capture time are never reported unchanged.
#[test]
fn task_start_opaque_entries_are_never_unchanged() {
    let r = base_repo();
    let home = tempfile::tempdir().unwrap();
    let nested = r.path("vendor/lib");
    fs::create_dir_all(&nested).unwrap();
    let out = r
        .command()
        .args(["init", "-q"])
        .current_dir(&nested)
        .output()
        .unwrap();
    assert!(out.status.success());
    r.write("big.bin", "x");
    let f = fs::OpenOptions::new()
        .write(true)
        .open(r.path("big.bin"))
        .unwrap();
    f.set_len(16 * 1024 * 1024 + 1).unwrap();
    drop(f);
    let (id, captured) = capture(&r.dir, home.path());
    let reasons: BTreeSet<_> = captured["incomplete"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["reason"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        reasons.contains("nested_repository") && reasons.contains("too_large"),
        "{captured}"
    );

    let v = ok_json_env(&["--task-start", &id], &r.dir, home.path());
    let got = pairs(&v, "path", "status");
    assert_eq!(
        got,
        rows(&[("big.bin", "modified"), ("vendor/lib", "modified")]),
        "{v}"
    );
    for e in v["entries"].as_array().unwrap() {
        assert!(e["incomplete"].is_string(), "{e}");
    }
    let sides: BTreeSet<_> = v["incomplete"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["side"].as_str().unwrap().to_owned(),
                i["path"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert!(sides.contains(&("base".into(), "big.bin".into())), "{v}");
    assert!(sides.contains(&("head".into(), "big.bin".into())), "{v}");
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        out.push(p.clone());
        if p.is_dir() {
            walk(&p, out);
        }
    }
}

fn mode(p: &Path) -> u32 {
    fs::symlink_metadata(p).unwrap().mode() & 0o777
}

#[test]
fn capture_creates_private_store_under_blindhunk_home() {
    let r = base_repo();
    r.write("untracked.txt", "u\n");
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("bh-home");
    let (id, v) = capture(&r.dir, &home);
    assert!(id.starts_with("BH-TASK-") && id.len() == 24, "{id}");

    let root_id = v["root"]["root_id"].as_str().unwrap();
    let history = home.join("data/roots").join(root_id).join("history.sqlite");
    assert!(history.is_file(), "{history:?}");
    let mut all = vec![home.clone()];
    walk(&home, &mut all);
    for p in &all {
        let want = if p.is_dir() { 0o700 } else { 0o600 };
        assert_eq!(mode(p), want, "{p:?}");
    }
    // Nothing lands in the repository or outside BLINDHUNK_HOME.
    assert!(!r.path(".blindhunk").exists());

    let conn = rusqlite::Connection::open(&history).unwrap();
    let (wt, count): (String, i64) = conn
        .query_row(
            "SELECT worktree_id, (SELECT count(*) FROM task_starts) FROM task_starts WHERE task_start_id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(wt, v["root"]["worktree_id"].as_str().unwrap());
    assert_eq!(count, 1);

    // A second capture adds a row, and a failed one adds none.
    let (id2, _) = capture(&r.dir, &home);
    assert_ne!(id, id2);
    let out = run(
        &["snapshot", "--capture-task-start", "--base", "HEAD"],
        &r.dir,
        &home,
    );
    assert_eq!(out.status.code(), Some(3));
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM task_starts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 2);
}

#[test]
fn task_start_record_holds_no_file_content() {
    let r = base_repo();
    let secret = "TOPSECRET-file-body-5f3a91c2";
    r.write("secret.txt", &format!("{secret}\n"));
    r.write("tracked-secret.txt", &format!("{secret}-tracked\n"));
    r.commit_all("secret");
    r.write("tracked-secret.txt", &format!("{secret}-edited\n"));
    r.write("untracked-secret.txt", &format!("{secret}-untracked\n"));
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    let (id, v) = capture(&r.dir, &home);

    let root_id = v["root"]["root_id"].as_str().unwrap();
    let history = home.join("data/roots").join(root_id).join("history.sqlite");
    let conn = rusqlite::Connection::open(&history).unwrap();
    let entries: String = conn
        .query_row(
            "SELECT entries FROM task_starts WHERE task_start_id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    let parsed: Vec<Value> = serde_json::from_str(&entries).unwrap();
    let by_path = |p: &str| {
        parsed
            .iter()
            .find(|e| e["path"] == p)
            .unwrap_or_else(|| panic!("{p}: {entries}"))
    };
    assert_eq!(
        by_path("untracked-secret.txt")["digest"],
        support::digest(format!("{secret}-untracked\n").as_bytes())
    );
    assert_eq!(by_path("a.txt")["mode"], "100644");
    for e in &parsed {
        let keys: BTreeSet<_> = e.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            BTreeSet::from(["path", "mode", "digest", "incomplete", "class"]),
            "{e}"
        );
    }
    // No file body anywhere in the store, WAL included.
    let mut all = Vec::new();
    walk(&home, &mut all);
    for p in all.iter().filter(|p| p.is_file()) {
        let bytes = fs::read(p).unwrap();
        assert!(
            !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
            "{p:?} holds file content"
        );
    }
}

#[test]
fn unknown_task_start_exit_three() {
    let r = base_repo();
    let home = tempfile::tempdir().unwrap();
    let ask = |dir: &Path, id: &str| {
        let flag = format!("--task-start={id}");
        let out = run(&["snapshot", "--json", &flag], dir, home.path());
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stderr).unwrap()["error"].clone()
    };
    // No store yet: still the same refusal, with an empty list.
    let e = ask(&r.dir, "BH-TASK-0000000000000000");
    assert_eq!(e["code"], "unknown_task_start", "{e}");
    assert_eq!(e["exit_code"], 3);
    assert_eq!(e["retryable"], false);
    assert!(
        e["remedy"]
            .as_str()
            .unwrap()
            .contains("details.task_start_ids")
    );
    assert_eq!(e["details"]["task_start_ids"], serde_json::json!([]));

    let ids: Vec<String> = (0..12).map(|_| capture(&r.dir, home.path()).0).collect();
    let e = ask(&r.dir, "BH-TASK-0000000000000000");
    assert_eq!(e["code"], "unknown_task_start");
    let listed: Vec<String> = e["details"]["task_start_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    let newest_first: Vec<String> = ids.iter().rev().take(10).cloned().collect();
    assert_eq!(listed, newest_first);

    // Garbage and SQL-looking IDs are just unknown.
    for bad in ["", "x' OR '1'='1", "--help", "BH-TASK-"] {
        let e = ask(&r.dir, bad);
        assert_eq!(e["code"], "unknown_task_start", "{bad:?}: {e}");
    }

    // An ID captured in another worktree of the same repository is unknown here.
    let other = r.tmp.path().join("linked");
    r.git(&[
        "worktree",
        "add",
        "-q",
        other.to_str().unwrap(),
        "-b",
        "linked",
    ]);
    let other = other.canonicalize().unwrap();
    let (foreign, _) = capture(&other, home.path());
    let e = ask(&r.dir, &foreign);
    assert_eq!(e["code"], "unknown_task_start");
    assert!(
        !e["details"]["task_start_ids"]
            .to_string()
            .contains(&foreign)
    );
    assert!(ok_json_env(&["--task-start", &foreign], &other, home.path())["entries"].is_array());

    // Outside a Git work tree there is nothing to compare with.
    let plain = tempfile::tempdir().unwrap();
    fs::write(plain.path().join("f"), "x").unwrap();
    let out = run(
        &["snapshot", "--json", "--capture-task-start"],
        plain.path(),
        home.path(),
    );
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(out.stdout.is_empty());
    let e: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(e["error"]["code"], "invalid_argument");
}

fn history_path(home: &Path, v: &Value) -> PathBuf {
    let root_id = v["root"]["root_id"].as_str().unwrap();
    home.join("data/roots").join(root_id).join("history.sqlite")
}

/// Rewrites the captured row, as a damaged or hostile store could.
fn tamper(history: &Path, id: &str, edit: impl FnOnce(&mut Value, &mut String)) {
    let conn = rusqlite::Connection::open(history).unwrap();
    let (entries, version): (String, String) = conn
        .query_row(
            "SELECT entries, classification_version FROM task_starts WHERE task_start_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let (mut entries, mut version) = (serde_json::from_str::<Value>(&entries).unwrap(), version);
    edit(&mut entries, &mut version);
    conn.execute(
        "UPDATE task_starts SET entries = ?1, classification_version = ?2 WHERE task_start_id = ?3",
        rusqlite::params![entries.to_string(), version, id],
    )
    .unwrap();
}

fn refused_task_start(id: &str, dir: &Path, home: &Path) -> Value {
    let flag = format!("--task-start={id}");
    let out = run(&["snapshot", "--json", &flag], dir, home);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    serde_json::from_slice::<Value>(&out.stderr).unwrap()["error"].clone()
}

type Edit = fn(&mut Value, &mut String);

/// The stored record is untrusted input: damage is refused, and anything that cannot vouch for a
/// file's bytes compares as modified, never as unchanged.
#[test]
fn tampered_task_start_records_are_refused_or_modified() {
    let r = base_repo();
    let home = tempfile::tempdir().unwrap();
    let fresh = |r: &GitRepo| {
        let (id, v) = capture(&r.dir, home.path());
        (id, history_path(home.path(), &v))
    };
    let refusals: [(&str, Edit); 5] = [
        ("classification", |_, v| *v = "v0".into()),
        ("mode", |e, _| e[0]["mode"] = "100666".into()),
        ("reason", |e, _| {
            e[0]["digest"] = Value::Null;
            e[0]["incomplete"] = "bogus".into();
        }),
        ("duplicate", |e, _| {
            let first = e[0].clone();
            e.as_array_mut().unwrap().push(first);
        }),
        ("malformed", |e, _| {
            *e = serde_json::json!({"not": "a list"})
        }),
    ];
    for (what, edit) in refusals {
        let (id, history) = fresh(&r);
        tamper(&history, &id, edit);
        let e = refused_task_start(&id, &r.dir, home.path());
        assert_eq!(e["code"], "store_error", "{what}: {e}");
        assert!(e["message"].as_str().unwrap().contains(&id), "{what}: {e}");
    }

    // Neither or both of digest and reason: nothing vouches for the bytes.
    let (id, history) = fresh(&r);
    tamper(&history, &id, |e, _| {
        let list = e.as_array_mut().unwrap();
        let pos = |p: &str| list.iter().position(|x| x["path"] == p).unwrap();
        let (a, b) = (pos("a.txt"), pos("b.txt"));
        list[a]["incomplete"] = "unreadable".into();
        list[b]["digest"] = Value::Null;
    });
    let v = ok_json_env(&["--task-start", &id], &r.dir, home.path());
    assert_eq!(
        pairs(&v, "path", "status"),
        rows(&[("a.txt", "modified"), ("b.txt", "modified")])
    );
}

#[test]
fn task_start_base_keeps_lfs_and_generated_marks() {
    let pointer = "version https://git-lfs.github.com/spec/v1\noid sha256:aa\nsize 1\n";
    let r = GitRepo::new();
    r.write(".gitattributes", "gen.js linguist-generated\n");
    r.write("big.dat", pointer);
    r.write("gen.js", "g\n");
    r.commit_all("base");
    let home = tempfile::tempdir().unwrap();
    let (id, _) = capture(&r.dir, home.path());
    fs::remove_file(r.path("big.dat")).unwrap();
    fs::remove_file(r.path("gen.js")).unwrap();
    for extra in [&[][..], &["--paths", "big.dat", "--paths", "gen.js"][..]] {
        let mut args = vec!["--task-start", &id];
        args.extend_from_slice(extra);
        let v = ok_json_env(&args, &r.dir, home.path());
        assert_eq!(entry(&v, "big.dat")["incomplete"], "lfs_pointer", "{v}");
        assert_eq!(entry(&v, "big.dat")["generated"], false);
        assert_eq!(entry(&v, "gen.js")["generated"], true, "{v}");
        assert_eq!(v["incomplete"][0]["side"], "base", "{v}");
    }

    // A record written before the marks existed still loads.
    let roots = home.path().join("data/roots");
    let root = fs::read_dir(roots).unwrap().next().unwrap().unwrap().path();
    let db = rusqlite::Connection::open(root.join("history.sqlite")).unwrap();
    let entries: String = db
        .query_row("SELECT entries FROM task_starts", [], |r| r.get(0))
        .unwrap();
    let mut entries: Value = serde_json::from_str(&entries).unwrap();
    let mut removed = 0;
    for e in entries.as_array_mut().unwrap() {
        let e = e.as_object_mut().unwrap();
        removed += usize::from(e.remove("lfs").is_some());
        removed += usize::from(e.remove("generated").is_some());
    }
    assert_eq!(removed, 2, "the capture stored both marks");
    db.execute("UPDATE task_starts SET entries = ?1", [entries.to_string()])
        .unwrap();
    let v = ok_json_env(&["--task-start", &id], &r.dir, home.path());
    assert_eq!(
        pairs(&v, "path", "status"),
        rows(&[("big.dat", "deleted"), ("gen.js", "deleted")])
    );
}
