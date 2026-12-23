#![cfg(unix)]
//! `blindhunk data export|purge` over the private store. Every spawn gets its own temporary
//! `BLINDHUNK_HOME` (DEC-012); tests inspect the store with `rusqlite` and raw file scans.

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use blindhunk_repo::store::{Location, RunManifest, Store};
use rusqlite::Connection;
use serde_json::Value;
use support::{BIN, GitRepo, error_of};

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

/// A temporary `BLINDHUNK_HOME` plus native fixture copies; each copy is its own root.
struct World {
    tmp: tempfile::TempDir,
    home: PathBuf,
}

impl World {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        Self { tmp, home }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .env("BLINDHUNK_HOME", &self.home)
            .output()
            .unwrap()
    }

    /// Runs a command expected to exit 0 and parses its JSON stdout.
    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
    }

    /// Copies the native fixture to `<tmp>/<rel>` and runs one demo there (a root whose alias is the
    /// last path component, with run history and cache entries); returns the canonical copy.
    fn demo(&self, rel: &str) -> PathBuf {
        let copy = self.tmp.path().join(rel);
        copy_tree(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/retry/native"),
            &copy,
        );
        let copy = copy.canonicalize().unwrap();
        let out = Command::new(BIN)
            .args([
                "demo",
                "--runtime",
                "native",
                "--format",
                "json",
                "--fixture-dir",
            ])
            .arg(&copy)
            .env("BLINDHUNK_HOME", &self.home)
            .output()
            .unwrap();
        assert!(out.status.code().is_some_and(|c| c <= 1), "{out:?}");
        copy
    }

    fn root_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = fs::read_dir(self.home.join("data/roots"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        ids.sort();
        ids
    }

    fn root_of(&self, path: &Path) -> String {
        self.root_ids()
            .into_iter()
            .find(|id| meta(&self.history_db(id), "root_path") == path.to_str().unwrap())
            .unwrap_or_else(|| panic!("no root for {}", path.display()))
    }

    fn history_db(&self, root: &str) -> PathBuf {
        self.home
            .join("data/roots")
            .join(root)
            .join("history.sqlite")
    }

    fn out(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn store(&self) -> Store {
        Store::open(&Location {
            data: self.home.join("data"),
            cache: self.home.join("cache"),
        })
        .unwrap()
    }
}

fn meta(db: &Path, key: &str) -> String {
    Connection::open(db)
        .unwrap()
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .unwrap()
}

/// Every regular file under `dir`, relative path to bytes (symlinks are not followed).
fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let ty = e.file_type().unwrap();
            if ty.is_dir() {
                walk(root, &e.path(), out);
            } else if ty.is_file() {
                let rel = e.path().strip_prefix(root).unwrap().display().to_string();
                out.insert(rel, fs::read(e.path()).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    if dir.exists() {
        walk(dir, dir, &mut out);
    }
    out
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn export_refuses_existing_path() {
    let w = World::new();
    w.demo("app");
    let target = w.out("archive.json");
    fs::write(&target, b"precious").unwrap();
    let mtime = fs::metadata(&target).unwrap().modified().unwrap();
    let out = w.run(&[
        "data",
        "export",
        "--output",
        target.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e = error_of(&out);
    assert_eq!(e["code"], "output_exists");
    assert!(
        e["remedy"].as_str().unwrap().contains("blindhunk data"),
        "{e}"
    );
    assert_eq!(fs::read(&target).unwrap(), b"precious");
    assert_eq!(fs::metadata(&target).unwrap().modified().unwrap(), mtime);

    // A symlinked output is refused too, dangling or not, and never written through.
    let outside = w.out("outside.json");
    let dangling = w.out("dangling.json");
    symlink(&outside, &dangling).unwrap();
    let out = w.run(&[
        "data",
        "export",
        "--output",
        dangling.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(error_of(&out)["code"], "output_exists", "{out:?}");
    assert!(!outside.exists(), "export wrote through the symlink");

    // A symlinked parent directory is fine: the archive lands in the directory it points to.
    let real = w.out("real-dir");
    fs::create_dir(&real).unwrap();
    let link = w.out("link-dir");
    symlink(&real, &link).unwrap();
    let out = w.run(&[
        "data",
        "export",
        "--output",
        link.join("a.json").to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(real.join("a.json").is_file());
    // The temp file used to publish it is gone.
    assert_eq!(fs::read_dir(&real).unwrap().count(), 1);

    // A fresh path works and is created owner-only.
    let fresh = w.out("fresh.json");
    let out = w.run(&["data", "export", "--output", fresh.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn export_archive_and_store_hold_no_secrets() {
    let w = World::new();
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn f() {}\n");
    repo.commit_all("base");
    repo.write(".env", "TOKEN=DOTENV_SECRET_BYTES\n");
    let out = w.run_in(&repo.dir, &["snapshot", "--capture-task-start", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let root = w.root_ids().remove(0);
    let db = w.history_db(&root);
    let (alias, path) = (meta(&db, "root_alias"), meta(&db, "root_path"));

    let history = w.store().history(&root, &alias, Path::new(&path)).unwrap();
    history
        .record_run(RunManifest {
            run_id: "BH-RUN-secret".into(),
            worktree_id: "BH-WT-secret".into(),
            session: "BH-SESSION-secret".into(),
            command: "demo".into(),
            started_at: "2026-01-01T00:00:00Z".into(),
            argv: ["blindhunk", "demo", "--token", "argv-secret"]
                .map(String::from)
                .to_vec(),
            env: vec![
                ("PLAIN_VAR".into(), "hunter2-env".into()),
                ("API_TOKEN".into(), "tok-env".into()),
            ],
            components: vec![serde_json::json!({"url": "https://user:urlpw-8812@host/x"})],
        })
        .unwrap();
    drop(history);

    let archive_path = w.out("archive.json");
    let out = w.run(&["data", "export", "--output", archive_path.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let raw = fs::read(&archive_path).unwrap();
    let archive: Value = serde_json::from_slice(&raw).unwrap();

    // Validates as export.v1 and holds every run and task start.
    assert_eq!(archive["schema_version"], "export.v1");
    assert!(archive["exported_at"].as_str().unwrap().ends_with('Z'));
    let roots = archive["roots"].as_array().unwrap();
    assert_eq!(roots.len(), 1, "{archive}");
    let r = &roots[0];
    let mut keys: Vec<&str> = r.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["root_alias", "root_id", "runs", "task_starts"]);
    assert_eq!(r["root_id"], root.as_str());
    assert_eq!(r["root_alias"], alias.as_str());
    assert_eq!(r["runs"].as_array().unwrap().len(), 1);
    assert_eq!(r["runs"][0]["run_id"], "BH-RUN-secret");
    let task_starts = r["task_starts"].as_array().unwrap();
    assert_eq!(task_starts.len(), 1);
    let paths: Vec<&str> = task_starts[0]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert!(
        paths.contains(&".env"),
        "{paths:?}: the scan must cover a captured .env"
    );
    // Digests leave the store keyed: the plain BLAKE3 of an untracked `.env` could be confirmed by a
    // guess, so the archive carries BLAKE3-keyed(store key, "task-start\0" || stored digest) instead.
    let dotenv = task_starts[0]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == ".env")
        .unwrap();
    let plain = blake3::hash(b"TOKEN=DOTENV_SECRET_BYTES\n")
        .to_hex()
        .to_string();
    let store_key: [u8; 32] = fs::read(w.home.join("data/key"))
        .unwrap()
        .try_into()
        .unwrap();
    let mut keyed = blake3::Hasher::new_keyed(&store_key);
    keyed.update(b"task-start\0").update(plain.as_bytes());
    assert_ne!(dotenv["digest"], plain.as_str(), "{dotenv}");
    assert_eq!(
        dotenv["digest"],
        keyed.finalize().to_hex().as_str(),
        "{dotenv}"
    );
    // The redacted forms survive as evidence the run is there.
    let manifest = &r["runs"][0]["manifest"];
    assert_eq!(manifest["argv"][3], "[REDACTED]", "{manifest}");
    let envs: Vec<&str> = manifest["env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(envs, ["API_TOKEN", "PLAIN_VAR"]);

    let key = fs::read(w.home.join("data/key")).unwrap();
    assert_eq!(key.len(), 32);
    let secrets: [&[u8]; 6] = [
        b"hunter2-env",
        b"tok-env",
        b"argv-secret",
        b"urlpw-8812",
        b"DOTENV_SECRET_BYTES",
        b"TOKEN=DOTENV",
    ];
    let mut scanned = files(&w.home);
    scanned.insert("<archive>".into(), raw.clone());
    assert!(
        scanned.keys().any(|k| k.ends_with("history.sqlite")),
        "{:?}",
        scanned.keys()
    );
    for (name, bytes) in &scanned {
        for s in secrets {
            assert!(
                !contains(bytes, s),
                "{name} holds {}",
                String::from_utf8_lossy(s)
            );
        }
        if name != "data/key" {
            assert!(!contains(bytes, &key), "{name} holds the raw key");
            assert!(
                !contains(bytes, hex(&key).as_bytes()),
                "{name} holds the hex key"
            );
        }
    }
    // Control: the scan does see the key where it belongs.
    assert!(contains(&scanned["data/key"], &key));
}

#[test]
fn export_excludes_store_key_and_cache() {
    let w = World::new();
    let app = w.demo("app");
    let root = w.root_of(&app);
    // A recognisable payload in the cache DB, next to the real entries the demo wrote.
    let db = Connection::open(w.home.join("cache/roots").join(&root).join("cache.sqlite")).unwrap();
    let real: i64 = db
        .query_row("SELECT count(*) FROM entries", [], |r| r.get(0))
        .unwrap();
    assert!(real > 0, "the demo cached nothing");
    db.execute(
        "INSERT INTO entries (key, component, worktree_id, created_at, used_at, bytes, payload, \
         checksum, source_run_id) VALUES ('k-marker', 'demo-cell:x', 'BH-WT-x', 1, 1, 22, \
         'CACHE_PAYLOAD_MARKER_9f3', 'c', 'run-x')",
        [],
    )
    .unwrap();
    drop(db);

    let target = w.out("archive.json");
    w.json(&[
        "data",
        "export",
        "--output",
        target.to_str().unwrap(),
        "--json",
    ]);
    let raw = fs::read(&target).unwrap();
    let archive: Value = serde_json::from_slice(&raw).unwrap();
    let key = fs::read(w.home.join("data/key")).unwrap();
    assert!(!contains(&raw, &key) && !contains(&raw, hex(&key).as_bytes()));
    assert!(!contains(&raw, b"CACHE_PAYLOAD_MARKER_9f3"));
    assert!(!contains(&raw, b"k-marker"));
    // The root's canonical path is store metadata; only recorded argv may mention a path.
    assert!(
        !contains(&raw, b"root_path"),
        "root paths stay out of the archive"
    );
    let r0 = &archive["roots"][0];
    assert!(r0.get("root_path").is_none() && r0["runs"][0]["manifest"].get("root_path").is_none());
    assert_eq!(archive["roots"][0]["root_id"], root.as_str());
    assert!(!archive["roots"][0]["runs"].as_array().unwrap().is_empty());
    let mut keys: Vec<&str> = archive
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["exported_at", "roots", "schema_version"]);
}

#[test]
fn export_root_filter_limits_archive() {
    let w = World::new();
    let one = w.demo("one/solo");
    let two = w.demo("two/solo");
    let other = w.demo("other");
    let (id_one, id_two, id_other) = (w.root_of(&one), w.root_of(&two), w.root_of(&other));
    let archive = |args: &[&str], name: &str| -> Value {
        let target = w.out(name);
        let mut full = vec!["data", "export", "--output", target.to_str().unwrap()];
        full.extend_from_slice(args);
        let out = w.run(&full);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
        serde_json::from_slice(&fs::read(&target).unwrap()).unwrap()
    };
    let ids = |v: &Value| -> Vec<String> {
        v["roots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["root_id"].as_str().unwrap().to_owned())
            .collect()
    };
    let mut all = vec![id_one.clone(), id_two.clone(), id_other.clone()];
    all.sort();
    assert_eq!(ids(&archive(&[], "all.json")), all);
    assert_eq!(
        ids(&archive(&["--root", &id_two], "by-id.json")),
        std::slice::from_ref(&id_two)
    );
    assert_eq!(
        ids(&archive(
            &["--root", "other", "--format", "json"],
            "by-alias.json"
        )),
        std::slice::from_ref(&id_other)
    );

    // An alias shared by two roots is refused before anything is written.
    let target = w.out("ambiguous.json");
    let out = w.run(&[
        "data",
        "export",
        "--output",
        target.to_str().unwrap(),
        "--root",
        "solo",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e = error_of(&out);
    assert_eq!(e["code"], "ambiguous_root");
    assert!(e["details"]["root_ids"].as_array().unwrap().len() == 2);
    assert!(!target.exists());
    let out = w.run(&[
        "data",
        "export",
        "--output",
        target.to_str().unwrap(),
        "--root",
        "nope",
        "--json",
    ]);
    assert_eq!(error_of(&out)["code"], "invalid_argument", "{out:?}");
    assert!(!target.exists());
}

/// Store files except SQLite side files, which a read-only open may add (empty or recreated).
fn tree(home: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut all = files(home);
    all.retain(|k, _| !k.ends_with("-shm") && !k.ends_with("-wal"));
    all
}

#[test]
fn purge_scopes_and_confirmation() {
    let w = World::new();
    let a1 = w.demo("a/app");
    let a2 = w.demo("b/app");
    let solo = w.demo("solo");
    let (id_a1, id_a2, id_solo) = (w.root_of(&a1), w.root_of(&a2), w.root_of(&solo));
    let before = tree(&w.home);

    // Preview: lists the root and deletes nothing.
    let p = w.json(&["data", "purge", "--root", &id_solo, "--json"]);
    assert_eq!(p["applied"], false);
    assert_eq!(p["message"], "nothing deleted");
    assert_eq!(p["roots"].as_array().unwrap().len(), 1);
    let r = &p["roots"][0];
    assert_eq!(r["root_id"], id_solo.as_str());
    assert_eq!(r["root_alias"], "solo");
    assert_eq!(r["root_path"], solo.to_str().unwrap());
    assert!(r["runs"].as_u64().unwrap() >= 1, "{r}");
    assert_eq!(r["task_starts"], 0);
    assert!(r["cache_entries"].as_u64().unwrap() >= 1, "{r}");
    assert!(r["bytes"].as_u64().unwrap() > 0);
    assert!(p["export_hint"].as_str().unwrap().contains("data export"));
    assert_eq!(tree(&w.home), before, "a preview deleted something");
    let text = w.run(&["data", "purge", "--root", "solo"]);
    assert_eq!(text.status.code(), Some(0), "{text:?}");
    let text = String::from_utf8(text.stdout).unwrap();
    for needle in [
        id_solo.as_str(),
        "solo",
        solo.to_str().unwrap(),
        "nothing deleted",
        "data export",
    ] {
        assert!(text.contains(needle), "{needle}: {text}");
    }
    assert_eq!(tree(&w.home), before);

    // A shared alias removes nothing and names both roots.
    let out = w.run(&["data", "purge", "--root", "app", "--yes", "--json"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e = error_of(&out);
    assert_eq!(e["code"], "ambiguous_root");
    let mut want = vec![id_a1.clone(), id_a2.clone()];
    want.sort();
    let mut got: Vec<String> = e["details"]["root_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    got.sort();
    assert_eq!(got, want);
    let paths = e["details"]["paths"].to_string();
    assert!(paths.contains(a1.to_str().unwrap()) && paths.contains(a2.to_str().unwrap()));
    assert!(e["remedy"].as_str().unwrap().contains("--root"), "{e}");
    assert_eq!(tree(&w.home), before);

    // Neither scope, both scopes, and an unknown root are refused without deleting.
    let out = w.run(&["data", "purge", "--yes", "--json"]);
    assert_eq!(error_of(&out)["code"], "invalid_argument", "{out:?}");
    let out = w.run(&[
        "data", "purge", "--all", "--root", "solo", "--yes", "--json",
    ]);
    assert_eq!(error_of(&out)["code"], "conflicting_arguments", "{out:?}");
    let out = w.run(&["data", "purge", "--root", "nope", "--yes", "--json"]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(error_of(&out)["code"], "invalid_argument");
    assert_eq!(tree(&w.home), before);

    // `--root ID --yes` removes only that root's data and cache directories.
    let done = w.json(&["data", "purge", "--root", &id_solo, "--yes", "--json"]);
    assert_eq!(done["applied"], true);
    assert_eq!(done["message"], "deleted");
    let after = tree(&w.home);
    let gone: Vec<&String> = before.keys().filter(|k| !after.contains_key(*k)).collect();
    assert!(!gone.is_empty());
    assert!(gone.iter().all(|k| k.contains(&id_solo)), "{gone:?}");
    assert!(
        before
            .keys()
            .filter(|k| k.contains(&id_solo))
            .all(|k| !after.contains_key(k)),
        "{after:?}"
    );
    assert!(!w.home.join("data/roots").join(&id_solo).exists());
    assert!(!w.home.join("cache/roots").join(&id_solo).exists());
    assert!(w.home.join("data/key").is_file());
    assert!(w.home.join("data/.blindhunk-store").is_file());
    assert_eq!(w.root_ids().len(), 2);
    for (k, v) in &after {
        assert_eq!(&before[k], v, "{k} changed");
    }

    // `--all` previews with the root count, then `--all --yes` removes the store.
    let p = w.json(&["data", "purge", "--all", "--json"]);
    assert_eq!(p["applied"], false);
    assert_eq!(p["root_count"], 2);
    assert_eq!(tree(&w.home), after);
    let text = String::from_utf8(w.run(&["data", "purge", "--all"]).stdout).unwrap();
    assert!(
        text.contains("2 roots") && text.contains("nothing deleted"),
        "{text}"
    );
    let done = w.json(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(done["applied"], true);
    assert!(!w.home.join("data").exists(), "data dir survived --all");
    assert!(!w.home.join("cache").exists(), "cache dir survived --all");
    // Purging an absent store is a no-op, not an error.
    let again = w.json(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(again["root_count"], 0);

    // An incomplete purge names the command to rerun, with the scope it was asked for.
    let id = w.root_of(&w.demo("again"));
    fs::write(w.home.join("data/roots").join(&id).join("stray"), b"keep").unwrap();
    let out = w.run(&["data", "purge", "--root", &id, "--yes", "--json"]);
    let e = error_of(&out);
    let rerun = format!("rerun `blindhunk data purge --root {id} --yes`");
    assert!(e["message"].as_str().unwrap().contains(&rerun), "{e}");
}

/// Runs `args`, expects exit 3 `store_error` whose message holds every needle, and that the tree is unchanged.
fn assert_store_error(
    w: &World,
    args: &[&str],
    needles: &[&str],
    before: &BTreeMap<String, Vec<u8>>,
) {
    let out = w.run(args);
    assert_eq!(out.status.code(), Some(3), "{args:?}: {out:?}");
    let e = error_of(&out);
    assert_eq!(e["code"], "store_error", "{args:?}: {e}");
    let msg = e["message"].as_str().unwrap();
    for n in needles {
        assert!(msg.contains(n), "{args:?}: message lacks {n}: {msg}");
    }
    assert_eq!(&files(&w.home), before, "{args:?} changed the store");
}

#[test]
fn purge_never_deletes_unmarked_directories() {
    let w = World::new();
    let id = "BH-ROOT-0123456789abcdef";
    let data = w.home.join("data");
    let data_s = data.to_str().unwrap();

    // data/ without the marker is somebody else's directory: preview lists it, --yes and export refuse.
    let dir = data.join("roots").join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("history.sqlite"), b"not ours").unwrap();
    fs::write(data.join("key"), b"not a key").unwrap();
    fs::write(data.join("precious.txt"), b"keep").unwrap();
    let before = files(&w.home);
    let p = w.json(&["data", "purge", "--all", "--json"]);
    assert_eq!(p["applied"], false);
    assert_eq!(p["unmarked"][0]["path"], data_s);
    assert!(
        p["unmarked"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("no .blindhunk-store marker")
    );
    assert_eq!(files(&w.home), before);
    for args in [
        &["data", "purge", "--all", "--yes", "--json"][..],
        &["data", "purge", "--root", id, "--yes", "--json"][..],
        &[
            "data",
            "export",
            "--output",
            w.out("a.json").to_str().unwrap(),
            "--json",
        ][..],
    ] {
        assert_store_error(&w, args, &[data_s, "no .blindhunk-store marker"], &before);
    }
    assert!(!w.out("a.json").exists());

    // A marker with other content is not ours either.
    fs::write(data.join(".blindhunk-store"), b"something else\n").unwrap();
    let before = files(&w.home);
    assert_store_error(
        &w,
        &["data", "purge", "--all", "--yes", "--json"],
        &["other content"],
        &before,
    );

    // A marker that is a symlink to valid content, or a directory, is refused.
    fs::remove_file(data.join(".blindhunk-store")).unwrap();
    fs::write(w.out("valid-marker"), b"blindhunk-store v1\n").unwrap();
    symlink(w.out("valid-marker"), data.join(".blindhunk-store")).unwrap();
    let before = files(&w.home);
    assert_store_error(
        &w,
        &["data", "purge", "--all", "--yes", "--json"],
        &["not a regular file"],
        &before,
    );
    fs::remove_file(data.join(".blindhunk-store")).unwrap();
    fs::create_dir(data.join(".blindhunk-store")).unwrap();
    fs::write(data.join(".blindhunk-store/x"), b"blindhunk-store v1\n").unwrap();
    let before = files(&w.home);
    assert_store_error(
        &w,
        &["data", "purge", "--all", "--yes", "--json"],
        &["not a regular file"],
        &before,
    );

    // A marked store: unknown files stay, symlinks are removed as links and never followed.
    let w = World::new();
    let app = w.demo("app");
    let root = w.root_of(&app);
    let outside = w.out("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("history.sqlite"), b"outside db").unwrap();
    fs::write(outside.join("victim.txt"), b"outside").unwrap();
    let evil = "BH-ROOT-fedcba9876543210";
    symlink(&outside, w.home.join("data/roots").join(evil)).unwrap();
    let root_dir = w.home.join("data/roots").join(&root);
    fs::write(root_dir.join("notes.txt"), b"unknown file").unwrap();
    fs::write(outside.join("target.bin"), b"link target").unwrap();
    symlink(
        outside.join("target.bin"),
        root_dir.join("history.sqlite.bak-v1"),
    )
    .unwrap();
    symlink(&outside, w.home.join("cache/roots").join(evil)).unwrap();
    // `roots/foo` is not a root ID, so it is not a root and is never touched.
    fs::create_dir_all(w.home.join("data/roots/foo")).unwrap();
    fs::write(w.home.join("data/roots/foo/history.sqlite"), b"foo db").unwrap();
    // A directory that merely starts like a database file is not a known file.
    fs::create_dir(root_dir.join("history.sqlite-x")).unwrap();
    fs::write(root_dir.join("history.sqlite-x/inner"), b"inner").unwrap();

    // Unknown files keep the root directory: the known files are gone, but the root is still there,
    // so the purge fails (exit 3) and says which root and what was kept.
    let out = w.run(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e = error_of(&out);
    assert_eq!(e["code"], "store_error", "{e}");
    assert_eq!(
        e["details"]["remaining_roots"],
        serde_json::json!([root]),
        "{e}"
    );
    let kept = e["details"]["kept"].to_string();
    assert!(kept.contains(root_dir.to_str().unwrap()), "kept: {kept}");
    assert!(kept.contains("data/roots"), "kept: {kept}");
    let message = e["message"].as_str().unwrap();
    assert!(
        message.contains("rerun `blindhunk data purge --all --yes`"),
        "{message}"
    );
    assert_eq!(
        fs::read(outside.join("history.sqlite")).unwrap(),
        b"outside db"
    );
    assert_eq!(fs::read(outside.join("victim.txt")).unwrap(), b"outside");
    assert_eq!(
        fs::read(outside.join("target.bin")).unwrap(),
        b"link target"
    );
    assert_eq!(
        fs::read(root_dir.join("notes.txt")).unwrap(),
        b"unknown file"
    );
    assert_eq!(
        fs::read(root_dir.join("history.sqlite-x/inner")).unwrap(),
        b"inner"
    );
    assert_eq!(
        fs::read(w.home.join("data/roots/foo/history.sqlite")).unwrap(),
        b"foo db"
    );
    assert!(!root_dir.join("history.sqlite").exists());
    assert!(fs::symlink_metadata(root_dir.join("history.sqlite.bak-v1")).is_err());
    assert!(w.home.join("data/roots").join(evil).is_symlink());

    // A kept directory alone (here `roots/` holding a symlink) is reported, not a failure.
    let w = World::new();
    w.demo("app");
    symlink(&outside, w.home.join("data/roots").join(evil)).unwrap();
    let p = w.json(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(p["result"]["remaining_roots"], serde_json::json!([]));
    assert!(
        p["result"]["kept"].to_string().contains("data/roots"),
        "{p}"
    );
    let text_world = World::new();
    text_world.demo("app");
    symlink(&outside, text_world.home.join("data/roots").join(evil)).unwrap();
    let text =
        String::from_utf8(text_world.run(&["data", "purge", "--all", "--yes"]).stdout).unwrap();
    assert!(text.contains("kept: "), "{text}");
}

#[test]
fn symlinked_store_directory_is_refused_not_ignored() {
    // `Store::open` follows a symlinked data directory, so history lands behind the link.
    let w = World::new();
    let real = w.out("real-data");
    fs::create_dir_all(&real).unwrap();
    fs::create_dir_all(&w.home).unwrap();
    symlink(&real, w.home.join("data")).unwrap();
    let repo = GitRepo::new();
    repo.write("a.txt", "a\n");
    repo.commit_all("base");
    let out = w.run_in(&repo.dir, &["snapshot", "--capture-task-start", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(
        real.join("key").is_file(),
        "the store was written through the link"
    );

    let before = files(&w.home);
    let behind = files(&real);
    let link = w.home.join("data");
    let link_s = link.to_str().unwrap();
    for args in [
        &[
            "data",
            "export",
            "--output",
            w.out("x.json").to_str().unwrap(),
            "--json",
        ][..],
        &["data", "purge", "--all", "--yes", "--json"][..],
    ] {
        assert_store_error(&w, args, &[link_s, "is a symlink"], &before);
        assert_eq!(files(&real), behind, "{args:?} reached through the link");
    }
    assert!(!w.out("x.json").exists());
    let marker = w.home.join("cache/.blindhunk-store");
    assert!(
        marker.is_file(),
        "purge must not delete the cache marker either"
    );
    // The preview still works and says why.
    let p = w.json(&["data", "purge", "--all", "--json"]);
    assert_eq!(p["unmarked"][0]["path"], link_s);
}

#[test]
fn purge_takes_a_write_lock_before_deleting() {
    let w = World::new();
    let app = w.demo("app");
    let root = w.root_of(&app);
    let before = files(&w.home);
    let holder = Connection::open(w.history_db(&root)).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let out = w.run(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let e = error_of(&out);
    assert_eq!(e["code"], "store_busy");
    assert_eq!(e["retryable"], true);
    assert!(
        e["remedy"].as_str().unwrap().contains("blindhunk data"),
        "{e}"
    );
    holder.execute_batch("ROLLBACK").unwrap();
    drop(holder);
    // Nothing was unlinked while locked; the data files are as they were.
    let after = tree(&w.home);
    for (k, v) in before
        .iter()
        .filter(|(k, _)| !k.ends_with("-wal") && !k.ends_with("-shm"))
    {
        assert_eq!(after.get(k), Some(v), "{k}");
    }
    let done = w.json(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
    assert!(!w.home.join("data").exists());
}

#[test]
fn purge_preview_counts_task_starts() {
    let w = World::new();
    let repo = GitRepo::new();
    repo.write("a.txt", "a\n");
    repo.commit_all("base");
    for _ in 0..2 {
        let out = w.run_in(&repo.dir, &["snapshot", "--capture-task-start", "--json"]);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
    }
    let id = w.root_ids().remove(0);
    let p = w.json(&["data", "purge", "--root", &id, "--json"]);
    assert_eq!(p["roots"][0]["task_starts"], 2, "{p}");
    assert_eq!(p["roots"][0]["runs"], 0);
}

#[test]
fn readme_documents_local_store_and_help_codes() {
    let readme =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../README.md")).unwrap();
    let section = readme
        .split("\n## Local store")
        .nth(1)
        .expect("README has a Local store section");
    let section = section.split("\n## ").next().unwrap();
    for needle in [
        "BLINDHUNK_HOME",
        "absolute",
        "XDG_DATA_HOME",
        "Application Support",
        "data export",
        "data purge",
        "--yes",
        "--root",
        "--all",
        "export.v1",
        "output_exists",
        "symlink",
        "never overwrites",
        ".blindhunk-store",
    ] {
        assert!(section.contains(needle), "§Local store lacks {needle}");
    }

    let home = tempfile::tempdir().unwrap();
    let out = Command::new(BIN)
        .args(["data", "--help"])
        .env("BLINDHUNK_HOME", home.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let help = String::from_utf8(out.stdout).unwrap();
    for needle in [
        "Exit codes",
        "2  inconclusive: store_busy",
        "3  invalid invocation or refusal",
        "invalid_argument (exit 3)",
        "unknown_argument (exit 3)",
        "conflicting_arguments (exit 3)",
        "output_exists (exit 3)",
        "io_error (exit 3)",
        "ambiguous_root (exit 3)",
        "store_error (exit 3)",
        "store_busy (exit 2)",
        "export",
        "purge",
    ] {
        assert!(
            help.contains(needle),
            "`data --help` lacks {needle}:\n{help}"
        );
    }
    for (sub, flags) in [
        (
            "export",
            &["--output", "--root", "--format", "--json", "--no-color"][..],
        ),
        (
            "purge",
            &[
                "--root",
                "--all",
                "--yes",
                "--format",
                "--json",
                "--no-color",
            ][..],
        ),
    ] {
        let out = Command::new(BIN)
            .args(["data", sub, "--help"])
            .env("BLINDHUNK_HOME", home.path())
            .output()
            .unwrap();
        let help = String::from_utf8(out.stdout).unwrap();
        for f in flags {
            assert!(help.contains(f), "`data {sub} --help` lacks {f}");
        }
    }
}

impl World {
    fn run_in(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .current_dir(cwd)
            .env("BLINDHUNK_HOME", &self.home)
            .output()
            .unwrap()
    }
}

#[test]
fn data_commands_report_unknown_flags_with_their_command() {
    let w = World::new();
    let out = w.run(&["data", "purge", "--bogus", "--json"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e = error_of(&out);
    assert_eq!(e["code"], "unknown_argument");
    let out = w.run(&["data", "export", "--json"]);
    let e = error_of(&out);
    assert_eq!(e["code"], "invalid_argument", "{out:?}");
    assert!(
        e["remedy"].as_str().unwrap().contains("blindhunk data"),
        "{e}"
    );
    // No store, no files: a fresh home is not created by purge or export.
    let target = w.out("empty.json");
    w.json(&[
        "data",
        "export",
        "--output",
        target.to_str().unwrap(),
        "--json",
    ]);
    let archive: Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
    assert_eq!(archive["roots"], serde_json::json!([]));
    assert!(!w.home.exists(), "export created the store");
}

#[test]
fn export_redacts_rows_written_without_redaction() {
    let w = World::new();
    let app = w.demo("app");
    let root = w.root_of(&app);
    let manifest = serde_json::json!({
        "argv": ["blindhunk", "--token", "legacy-argv-secret", "--password=legacy-eq-secret"],
        "components": [{"remote": "https://u:legacy-url-secret@host/r"}],
        "env": [["API_TOKEN", "legacy-env-raw"], {"name": "N", "hash": "short", "value": "legacy-env-extra"}],
    });
    let db = Connection::open(w.history_db(&root)).unwrap();
    db.execute(
        "INSERT INTO runs (run_id, worktree_id, session, command, started_at, manifest) \
         VALUES ('BH-RUN-legacy', 'BH-WT-x', 's', 'git://u:legacy-cmd-secret@h/x', 't', ?1)",
        [manifest.to_string()],
    )
    .unwrap();
    let entries = serde_json::json!([{"path": "https://u:legacy-ts-secret@h/x", "mode": "100644",
        "digest": null, "incomplete": null, "class": "source"}]);
    db.execute(
        "INSERT INTO task_starts (task_start_id, worktree_id, captured_at, classification_version, entries) \
         VALUES ('BH-TASK-legacy', 'BH-WT-x', 't', 'v', ?1)",
        [entries.to_string()],
    )
    .unwrap();
    drop(db);
    let target = w.out("archive.json");
    w.json(&[
        "data",
        "export",
        "--output",
        target.to_str().unwrap(),
        "--json",
    ]);
    let raw = fs::read(&target).unwrap();
    for s in [
        "legacy-env-raw",
        "legacy-env-extra",
        "legacy-ts-secret",
        "legacy-argv-secret",
        "legacy-eq-secret",
        "legacy-url-secret",
        "legacy-cmd-secret",
    ] {
        assert!(!contains(&raw, s.as_bytes()), "archive holds {s}");
    }
    assert!(
        contains(&raw, b"BH-RUN-legacy") && contains(&raw, b"BH-TASK-legacy"),
        "the run and task start themselves are exported"
    );
}

#[test]
fn export_ignores_an_unreadable_cache_directory() {
    let w = World::new();
    w.demo("app");
    let target = w.out("a.json");
    // No marker in cache/.
    fs::remove_file(w.home.join("cache/.blindhunk-store")).unwrap();
    w.json(&[
        "data",
        "export",
        "--output",
        target.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&target).unwrap()).unwrap()["roots"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // A symlinked cache/ as well.
    let w = World::new();
    w.demo("app");
    let moved = w.out("moved-cache");
    fs::rename(w.home.join("cache"), &moved).unwrap();
    symlink(&moved, w.home.join("cache")).unwrap();
    let target = w.out("b.json");
    w.json(&[
        "data",
        "export",
        "--output",
        target.to_str().unwrap(),
        "--json",
    ]);
    assert!(target.is_file());
}

#[test]
fn purge_keeps_the_cache_a_store_while_prepared_deps_remain() {
    let w = World::new();
    w.demo("app");
    let prepared = w.home.join("cache/deps/python/0123456789abcdef");
    fs::create_dir_all(&prepared).unwrap();
    fs::write(prepared.join("wheel"), b"keep").unwrap();
    let purge = &["data", "purge", "--all", "--yes"][..];
    for args in [
        purge,
        &["cache", "repair"],
        &["cache", "prune", "--yes"],
        purge,
    ] {
        let out = w.run(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
    }
    assert!(prepared.join("wheel").is_file());
    fs::remove_dir_all(w.home.join("cache/deps")).unwrap();
    let out = w.run(purge);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(!w.home.join("data").exists() && !w.home.join("cache").exists());
}

#[test]
fn interrupted_purge_leftovers_are_completed_by_a_rerun() {
    let w = World::new();
    w.demo("app");
    // An interruption after every file went but before the directories: only empty dirs remain.
    for dir in ["data", "cache"] {
        for (rel, _) in files(&w.home.join(dir)) {
            fs::remove_file(w.home.join(dir).join(rel)).unwrap();
        }
    }
    assert!(w.home.join("data/roots").is_dir());
    let p = w.json(&["data", "purge", "--all", "--json"]);
    assert_eq!(p["unmarked"], serde_json::json!([]), "{p}");
    let done = w.json(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
    assert!(!w.home.join("data").exists() && !w.home.join("cache").exists());

    // A leftover that holds any file is not ours to delete: the error names it.
    let w = World::new();
    w.demo("app");
    for dir in ["data", "cache"] {
        for (rel, _) in files(&w.home.join(dir)) {
            fs::remove_file(w.home.join(dir).join(rel)).unwrap();
        }
    }
    fs::write(w.home.join("data/precious.txt"), b"keep").unwrap();
    let before = files(&w.home);
    assert_store_error(
        &w,
        &["data", "purge", "--all", "--yes", "--json"],
        &[
            w.home.join("data").to_str().unwrap(),
            "no .blindhunk-store marker",
        ],
        &before,
    );
    // So does a stray file inside a root directory.
    fs::remove_file(w.home.join("data/precious.txt")).unwrap();
    let root_dir = fs::read_dir(w.home.join("data/roots"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(root_dir.join("stray.txt"), b"keep").unwrap();
    let before = files(&w.home);
    assert_store_error(
        &w,
        &["data", "purge", "--all", "--yes", "--json"],
        &["no .blindhunk-store marker"],
        &before,
    );
}

#[test]
fn purge_lock_failures_other_than_busy_or_corruption_are_store_errors() {
    let w = World::new();
    let app = w.demo("app");
    let root = w.root_of(&app);
    let db = w.history_db(&root);
    // SQLite refuses a symlinked journal (NOFOLLOW): that is an open failure, neither busy nor
    // corruption, so the purge stops before deleting anything.
    let outside = w.out("journal-target");
    fs::write(&outside, b"target").unwrap();
    let journal = db.with_file_name("history.sqlite-journal");
    symlink(&outside, &journal).unwrap();
    let before = tree(&w.home);
    let out = w.run(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e = error_of(&out);
    assert_eq!(e["code"], "store_error", "{e}");
    assert!(
        e["message"].as_str().unwrap().contains("history.sqlite"),
        "{e}"
    );
    assert_eq!(tree(&w.home), before, "something was deleted");
    assert_eq!(fs::read(&outside).unwrap(), b"target");
    fs::remove_file(&journal).unwrap();

    // A file that is not a database is purged anyway.
    fs::write(&db, b"this is not a sqlite database at all, just bytes").unwrap();
    let done = w.json(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
    assert!(!w.home.join("data").exists());
}

/// The crash journal of a run lives in `<data>`, often before any store does.
#[test]
fn a_pending_journal_does_not_block_export_or_purge() {
    let w = World::new();
    let data = w.home.join("data");
    let entry = data.join("journal/run.jsonl");
    let pending = || {
        fs::create_dir_all(data.join("journal")).unwrap();
        fs::write(&entry, b"pending\n").unwrap();
    };
    let export = |name: &str| {
        let out = w.out(name);
        w.json(&[
            "data",
            "export",
            "--output",
            out.to_str().unwrap(),
            "--json",
        ]);
    };
    let purge = || {
        let p = w.json(&["data", "purge", "--all", "--yes", "--json"]);
        assert_eq!(p["applied"], true, "{p}");
        assert_eq!(fs::read(&entry).unwrap(), b"pending\n", "{p}");
    };
    // A crash on a fresh home: the journal is all there is.
    pending();
    export("fresh.json");
    purge();
    // A purge of a used store with an entry pending, and the commands after it.
    w.demo("app");
    pending();
    purge();
    assert!(!data.join(".blindhunk-store").exists());
    assert!(!data.join("key").exists());
    export("after.json");
    purge();
}

#[test]
fn a_journal_that_is_not_a_directory_is_still_refused() {
    let w = World::new();
    let data = w.home.join("data");
    fs::create_dir_all(&data).unwrap();
    let elsewhere = w.out("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let journal = data.join("journal");
    let export = w.out("a.json");
    for link in [true, false] {
        if link {
            symlink(&elsewhere, &journal).unwrap();
        } else {
            fs::write(&journal, b"not a directory").unwrap();
        }
        let before = files(&w.home);
        for args in [
            &["data", "purge", "--all", "--yes", "--json"][..],
            &[
                "data",
                "export",
                "--output",
                export.to_str().unwrap(),
                "--json",
            ][..],
        ] {
            assert_store_error(&w, args, &["no .blindhunk-store marker"], &before);
        }
        fs::remove_file(&journal).unwrap();
    }
}

#[test]
fn export_rekeys_run_proof_digests_and_the_keys_derived_from_them() {
    let w = World::new();
    let app = w.demo("app");
    let dotenv = b"PIN=4271\n";
    fs::write(app.join(".env"), dotenv).unwrap();
    // A miss that stores entries with `.env` in every key, then a hit that records their proofs.
    for _ in 0..2 {
        let out = w.run(&[
            "demo",
            "--runtime",
            "native",
            "--format",
            "json",
            "--fixture-dir",
            app.to_str().unwrap(),
        ]);
        assert!(out.status.code().is_some_and(|c| c <= 1), "{out:?}");
    }
    let db = w.history_db(&w.root_of(&app));
    let manifest: String = Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT manifest FROM runs ORDER BY rowid DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let stored: Value = serde_json::from_str(&manifest).unwrap();
    let plain = blake3::hash(dotenv).to_hex().to_string();
    let components = stored["components"].as_array().unwrap();
    // Control: history itself holds the plain digest and the unkeyed keys.
    assert!(manifest.contains(&plain), "{manifest}");
    let mut unkeyed = vec![plain.clone()];
    for c in components {
        assert!(c["proof"].is_object(), "no cache hit: {c}");
        let proof = &c["proof"];
        unkeyed.push(c["key"].as_str().unwrap().to_owned());
        unkeyed.push(proof["key"].as_str().unwrap().to_owned());
        for class in ["policy", "requirements"] {
            let identity = proof["key_material"][class].as_str().unwrap();
            if !identity.is_empty() {
                unkeyed.push(identity.to_owned());
            }
        }
        for tuples in [
            &proof["matched"],
            &proof["key_material"]["matched"],
            &proof["key_material"]["unknown"],
        ] {
            let tuples = tuples.as_array().unwrap();
            assert!(!tuples.is_empty(), "{c}");
            unkeyed.extend(
                tuples
                    .iter()
                    .map(|t| t["digest"].as_str().unwrap().to_owned()),
            );
        }
    }

    let target = w.out("archive.json");
    w.json(&[
        "data",
        "export",
        "--output",
        target.to_str().unwrap(),
        "--json",
    ]);
    let raw = fs::read(&target).unwrap();
    for value in &unkeyed {
        assert!(!contains(&raw, value.as_bytes()), "archive holds {value}");
    }

    // Equal digests stay equal, in the DEC-029 keyed form.
    let store_key: [u8; 32] = fs::read(w.home.join("data/key"))
        .unwrap()
        .try_into()
        .unwrap();
    let mut keyed = blake3::Hasher::new_keyed(&store_key);
    keyed.update(b"task-start\0").update(plain.as_bytes());
    let keyed = keyed.finalize().to_hex().to_string();
    let archive: Value = serde_json::from_slice(&raw).unwrap();
    let runs = archive["roots"][0]["runs"].as_array().unwrap();
    let exported = runs.last().unwrap()["manifest"]["components"]
        .as_array()
        .unwrap();
    assert_eq!(exported.len(), components.len());
    for c in exported {
        let unknown = c["proof"]["key_material"]["unknown"].as_array().unwrap();
        let env = unknown.iter().find(|t| t["path"] == ".env").unwrap();
        assert_eq!(env["digest"], keyed.as_str(), "{c}");
        assert_eq!(c["key"], c["proof"]["key"]);
    }
}

/// The demo's cells declare no policy or requirements input, so those two identities are recorded
/// here by hand.
#[test]
fn export_rekeys_policy_and_requirements_identities() {
    let w = World::new();
    let app = w.demo("app");
    let root = w.root_of(&app);
    let db = w.history_db(&root);
    let identities = [
        blake3::hash(b"policy").to_hex().to_string(),
        blake3::hash(b"requirements").to_hex().to_string(),
    ];
    let [policy, requirements] = &identities;
    w.store()
        .history(&root, &meta(&db, "root_alias"), &app)
        .unwrap()
        .record_run(RunManifest {
            run_id: "BH-RUN-identities".into(),
            worktree_id: "BH-WT-x".into(),
            session: "BH-SESSION-x".into(),
            command: "demo".into(),
            started_at: "2026-01-01T00:00:00Z".into(),
            argv: Vec::new(),
            env: Vec::new(),
            components: vec![serde_json::json!({"proof": {"key_material":
                {"policy": policy, "requirements": requirements}}})],
        })
        .unwrap();
    let target = w.out("archive.json");
    w.json(&[
        "data",
        "export",
        "--output",
        target.to_str().unwrap(),
        "--json",
    ]);
    let raw = fs::read(&target).unwrap();
    for identity in &identities {
        assert!(!contains(&raw, identity.as_bytes()), "{identity}");
    }
    // Both fields are still there, under another value.
    let archive: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    let run = archive["roots"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r["runs"].as_array().unwrap())
        .find(|run| run["run_id"] == "BH-RUN-identities")
        .unwrap();
    for class in ["policy", "requirements"] {
        let kept = run["manifest"]["components"][0]["proof"]["key_material"][class]
            .as_str()
            .unwrap();
        assert!(
            !kept.is_empty() && !identities.iter().any(|i| i == kept),
            "{run}"
        );
    }
}
