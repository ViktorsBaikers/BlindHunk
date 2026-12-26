#![cfg(unix)]
//! `blindhunk data export|purge` over the private store. Every spawn gets its own temporary
//! `BLINDHUNK_HOME` (DEC-012); tests inspect the store with `rusqlite` and raw file scans.

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use blindhunk_repo::store::setup::{SetupScope, TxnKind};
use blindhunk_repo::store::{Location, RunManifest, Store};
use rusqlite::Connection;
use serde_json::Value;
use support::{BIN, GitRepo, copy_tree, error_of};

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
    assert_eq!(
        keys,
        [
            "observations",
            "root_alias",
            "root_id",
            "runs",
            "task_starts"
        ]
    );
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

const SETUP_ROOT: &str = "BH-ROOT-0123456789abcdef";

/// Every byte of the store: all files but the `-shm` wal-indexes and the empty `-wal` files that a
/// preview's read-only open leaves.
fn store_bytes(home: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut all = files(home);
    all.retain(|k, v| !k.ends_with("-shm") && !(k.ends_with("-wal") && v.is_empty()));
    all
}

/// `args` exits 3 `store_error` with every needle in its message, and every store byte stays.
fn assert_refused(w: &World, args: &[&str], needles: &[&str]) -> String {
    let before = store_bytes(&w.home);
    let out = w.run(args);
    assert_eq!(out.status.code(), Some(3), "{args:?}: {out:?}");
    let e = error_of(&out);
    assert_eq!(e["code"], "store_error", "{args:?}: {e}");
    let message = e["message"].as_str().unwrap().to_owned();
    for needle in needles {
        assert!(message.contains(needle), "{args:?}: {needle}: {message}");
    }
    assert_eq!(store_bytes(&w.home), before, "{args:?} changed the store");
    message
}

#[test]
fn purge_removes_setup_database_and_lock() {
    let w = World::new();
    let id = SETUP_ROOT;
    let store = w.store();
    store
        .setup(SetupScope::Project(id))
        .unwrap()
        .approve(".blindhunk.toml", "d")
        .unwrap();
    drop(store.lock(SetupScope::Project(id)).unwrap());
    let dir = w.home.join("data/roots").join(id);

    // A root that holds only the setup files.
    let archive = w.out("only-setup.json");
    w.json(&[
        "data",
        "export",
        "--output",
        archive.to_str().unwrap(),
        "--json",
    ]);
    let archive: Value = serde_json::from_slice(&fs::read(archive).unwrap()).unwrap();
    assert_eq!(archive["roots"][0]["root_id"], id);
    assert_eq!(archive["roots"][0]["runs"], serde_json::json!([]));
    let stats = w.json(&["cache", "stats", "--json"]);
    assert_eq!(stats["roots"], serde_json::json!([]), "{stats}");

    let before = files(&w.home);
    let p = w.json(&["data", "purge", "--root", id, "--json"]);
    assert_eq!(p["pending"], serde_json::json!([]), "{p}");
    let size = fs::metadata(dir.join("setup.sqlite")).unwrap().len();
    assert_eq!(p["roots"][0]["bytes"], size, "{p}");
    assert_eq!(files(&w.home), before, "a preview changed the store");

    // While an installer holds a lock nothing is deleted.
    for (scope, args) in [
        (
            SetupScope::Project(id),
            ["data", "purge", "--root", id, "--yes", "--json"].as_slice(),
        ),
        (
            SetupScope::User,
            &["data", "purge", "--all", "--yes", "--json"],
        ),
    ] {
        let held = store.lock(scope).unwrap();
        let before = files(&w.home);
        let out = w.run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert_eq!(error_of(&out)["code"], "store_busy");
        assert_eq!(files(&w.home), before, "{args:?} deleted while locked");
        drop(held);
    }

    let done = w.json(&["data", "purge", "--root", id, "--yes", "--json"]);
    assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
    assert!(!dir.exists());

    // `--all` also removes the user scope, and leaves a config directory inside the data dir alone.
    let app = w.demo("app");
    let root = w.root_of(&app);
    store.lock(SetupScope::Project(&root)).unwrap();
    store.setup(SetupScope::Project(&root)).unwrap();
    store
        .setup(SetupScope::User)
        .unwrap()
        .approve("p", "d")
        .unwrap();
    assert!(w.home.join("data/user/setup.sqlite").is_file());
    assert!(w.home.join("data/user/install.lock").is_file());
    let config = w.home.join("data/config");
    fs::create_dir(&config).unwrap();
    fs::write(config.join("config.toml"), "keep").unwrap();
    let done = w.json(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
    assert!(!w.home.join("data/user").exists(), "{done}");
    assert!(!w.home.join("data/roots").exists(), "{done}");
    assert_eq!(fs::read(config.join("config.toml")).unwrap(), b"keep");
    let after = w.out("after.json");
    w.json(&[
        "data",
        "export",
        "--output",
        after.to_str().unwrap(),
        "--json",
    ]);
    let again = w.json(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(again["root_count"], 0);
    assert_eq!(fs::read(config.join("config.toml")).unwrap(), b"keep");
}

#[test]
fn a_log_beside_an_emptied_setup_database_is_told_with_its_way_out() {
    let w = World::new();
    let id = w.root_of(&w.demo("app"));
    let db = w.store().setup(SetupScope::Project(&id)).unwrap();
    db.begin(TxnKind::Install, None, &[]).unwrap();
    let database = w.home.join("data/roots").join(&id).join("setup.sqlite");
    let wal = PathBuf::from(format!("{}-wal", database.display()));
    let held = fs::read(&wal).unwrap();
    drop(db);
    fs::write(&database, "").unwrap();
    fs::write(&wal, held).unwrap();

    let out = w.run(&["data", "purge", "--all"]);
    let text = String::from_utf8(out.stdout).unwrap();
    let way = format!("move `{}` aside and keep it", wal.display());
    assert!(
        text.contains("log beside an emptied setup database:"),
        "{text}"
    );
    assert!(text.contains(&way), "{text}");
    assert!(!text.contains("install repair"), "{text}");
    assert!(!text.contains("rerun with --yes"), "{text}");
    let p = w.json(&["data", "purge", "--all", "--json"]);
    assert_eq!(
        p["pending"][0]["reason"], "log_beside_emptied_database",
        "{p}"
    );
    let needles = ["move the `-wal` beside it aside and keep it"];
    let message = assert_refused(&w, &["data", "purge", "--all", "--yes", "--json"], &needles);
    assert!(!message.contains("install repair"), "{message}");
}

#[test]
fn purge_refuses_while_an_install_is_pending() {
    let w = World::new();
    let pending = w.root_of(&w.demo("app"));
    let clean = w.root_of(&w.demo("other"));
    let store = w.store();
    let db = store.setup(SetupScope::Project(&pending)).unwrap();
    drop(store.lock(SetupScope::Project(&pending)).unwrap());
    let txn = db.begin(TxnKind::Install, None, &[]).unwrap();
    drop(db);
    let database = w
        .home
        .join("data/roots")
        .join(&pending)
        .join("setup.sqlite");
    let database_s = database.to_str().unwrap();
    let scope = format!("pending in the project scope of {pending}");
    let needles = [
        scope.as_str(),
        database_s,
        "`blindhunk install repair --yes`",
        "nothing was deleted",
    ];
    let one = [
        "data",
        "purge",
        "--root",
        pending.as_str(),
        "--yes",
        "--json",
    ];
    let all = ["data", "purge", "--all", "--yes", "--json"];
    let before = store_bytes(&w.home);
    assert_refused(&w, &one, &needles);
    assert_refused(&w, &all, &needles);

    // The preview lists it and exits 0.
    let p = w.json(&["data", "purge", "--all", "--json"]);
    assert_eq!(
        p["pending"],
        serde_json::json!([{"scope": "project", "root_id": pending, "database": database_s}]),
    );
    let text = w.run(&["data", "purge", "--root", &pending]);
    assert_eq!(text.status.code(), Some(0), "{text:?}");
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("pending install"), "{text}");
    assert!(text.contains(database_s), "{text}");
    assert!(
        text.contains("run `blindhunk install repair --yes` in that repository first"),
        "{text}"
    );
    assert!(!text.contains("--scope user"), "{text}");
    assert!(!text.contains("rerun with --yes"), "{text}");
    assert_eq!(store_bytes(&w.home), before);
    let p = w.json(&["data", "purge", "--root", &clean, "--json"]);
    assert_eq!(p["pending"], serde_json::json!([]), "{p}");
    let text = w.run(&["data", "purge", "--root", &clean]).stdout;
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains("rerun with --yes"), "{text}");

    // An intent that is still only in the `-wal` of a killed installer is found, and kept there.
    let db = store.setup(SetupScope::User).unwrap();
    db.begin(TxnKind::Update, None, &[]).unwrap();
    let user = w.home.join("data/user/setup.sqlite");
    let wal = w.home.join("data/user/setup.sqlite-wal");
    let (main_bytes, wal_bytes) = (fs::read(&user).unwrap(), fs::read(&wal).unwrap());
    drop(db);
    fs::write(&user, &main_bytes).unwrap();
    fs::write(&wal, &wal_bytes).unwrap();
    let _ = fs::remove_file(w.home.join("data/user/setup.sqlite-shm"));
    store
        .setup(SetupScope::Project(&pending))
        .unwrap()
        .abort(&txn)
        .unwrap();
    let needles = [
        "pending in the user scope",
        user.to_str().unwrap(),
        "--scope user",
    ];
    let message = assert_refused(&w, &all, &needles);
    assert!(!message.contains(&pending), "{message}");
    assert!(!fs::read(&wal).unwrap().is_empty());

    // After `abort` the same purge goes through; the clean project scope is not blocked by the user's.
    let done = w.json(&one);
    assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
    let db = store.setup(SetupScope::User).unwrap();
    let p = w.json(&["data", "purge", "--all", "--json"]);
    assert_eq!(
        p["pending"],
        serde_json::json!([{"scope": "user", "database": user.to_str().unwrap()}]),
    );
    let text = String::from_utf8(w.run(&["data", "purge", "--all"]).stdout).unwrap();
    assert!(
        text.contains("run `blindhunk install repair --scope user --yes` first"),
        "{text}"
    );
    assert!(!text.contains("in that repository"), "{text}");
    assert!(!text.contains("rerun with --yes"), "{text}");
    // With both scopes pending the preview names both repairs.
    let project = store.setup(SetupScope::Project(&clean)).unwrap();
    let also = project.begin(TxnKind::Install, None, &[]).unwrap();
    let text = String::from_utf8(w.run(&["data", "purge", "--all"]).stdout).unwrap();
    assert!(
        text.contains("run `blindhunk install repair --yes` in that repository and `blindhunk install repair --scope user --yes` first"),
        "{text}"
    );
    assert!(text.ends_with("\nnothing deleted\n"), "{text}");
    project.abort(&also).unwrap();
    drop(project);
    let open = db.pending().unwrap().remove(0);
    db.abort(&open.id).unwrap();
    drop(db);
    let done = w.json(&all);
    assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
    assert!(!w.home.join("data").exists());

    // A setup database too damaged to read is purged as before; the preview says why it is unread.
    w.store();
    let dir = w.home.join("data/roots").join(SETUP_ROOT);
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("setup.sqlite"), [b'x'; 4096]).unwrap();
    let p = w.json(&["data", "purge", "--all", "--json"]);
    assert_eq!(p["pending"][0]["reason"], "unreadable", "{p}");
    let text = String::from_utf8(w.run(&["data", "purge", "--all"]).stdout).unwrap();
    assert!(
        text.contains("setup database not read (unreadable): project scope"),
        "{text}"
    );
    assert!(!text.contains("pending install"), "{text}");
    assert!(!text.contains("install repair"), "{text}");
    assert!(text.contains("rerun with --yes"), "{text}");
    let done = w.json(&all);
    assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
    assert!(!w.home.join("data").exists());

    // A good header over a damaged schema page is too damaged to read as well.
    let store = w.store();
    drop(store.setup(SetupScope::Project(SETUP_ROOT)).unwrap());
    let mut bytes = fs::read(dir.join("setup.sqlite")).unwrap();
    bytes[100..4096].fill(0xa5);
    fs::write(dir.join("setup.sqlite"), bytes).unwrap();
    let p = w.json(&["data", "purge", "--all", "--json"]);
    assert_eq!(p["pending"][0]["reason"], "unreadable", "{p}");
    let done = w.json(&all);
    assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
    assert!(!w.home.join("data").exists());

    // An installer killed before it migrated the new database leaves it empty: nothing is pending.
    w.store();
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("setup.sqlite"), "").unwrap();
    let p = w.json(&["data", "purge", "--all", "--json"]);
    assert_eq!(p["pending"], serde_json::json!([]), "{p}");
    let done = w.json(&all);
    assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
    assert!(!w.home.join("data").exists());

    // The preview names why it cannot tell.
    let store = w.store();
    let writer = store.setup(SetupScope::Project(SETUP_ROOT)).unwrap();
    writer.approve("p", "d").unwrap();
    let copy = w.home.join("data/roots").join(&pending);
    fs::create_dir(&copy).unwrap();
    for name in ["setup.sqlite", "setup.sqlite-wal"] {
        fs::copy(dir.join(name), copy.join(name)).unwrap();
    }
    drop(writer);
    Connection::open(dir.join("setup.sqlite"))
        .unwrap()
        .pragma_update(None, "user_version", 2)
        .unwrap();
    let p = w.json(&["data", "purge", "--all", "--json"]);
    let reasons: BTreeMap<&str, &str> = p["pending"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["root_id"].as_str().unwrap(),
                s["reason"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        reasons,
        BTreeMap::from([
            (SETUP_ROOT, "newer_schema"),
            (pending.as_str(), "wal_without_shm")
        ]),
        "{p}"
    );
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// A setup database that cannot be examined is not an absent one: nothing is deleted.
#[test]
fn purge_refuses_what_it_cannot_examine() {
    let w = World::new();
    w.demo("app");
    w.demo("other");
    // The clean root sorts first, so a purge that skipped the closed one would delete it first.
    let [clean, pending]: [String; 2] = w.root_ids().try_into().unwrap();
    let store = w.store();
    for root in [&clean, &pending] {
        drop(store.setup(SetupScope::Project(root)).unwrap());
        drop(store.lock(SetupScope::Project(root)).unwrap());
    }
    let db = store.setup(SetupScope::Project(&pending)).unwrap();
    let txn = db.begin(TxnKind::Install, None, &[]).unwrap();
    drop(db);
    let dir = w.home.join("data/roots").join(&pending);
    let database = dir.join("setup.sqlite");
    let before = store_bytes(&w.home);
    chmod(&dir, 0o600);
    if fs::symlink_metadata(&database).is_ok() {
        chmod(&dir, 0o700);
        std::io::Write::write_all(
            &mut std::io::stderr(),
            b"NOT-RUN: a directory without the search bit is still searched (root?)\n",
        )
        .unwrap();
        return;
    }
    let preview = w.run(&["data", "purge", "--all", "--json"]);
    let text = w.run(&["data", "purge", "--all"]);
    let outs = [
        ["data", "purge", "--all", "--yes", "--json"].as_slice(),
        &["data", "purge", "--root", &pending, "--yes", "--json"],
    ]
    .map(|args| w.run(args));
    chmod(&dir, 0o700);
    assert_eq!(store_bytes(&w.home), before, "something was deleted");
    for out in &outs {
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        let e = error_of(out);
        assert_eq!(e["code"], "store_error", "{e}");
        let message = e["message"].as_str().unwrap();
        assert!(message.contains(&pending), "{message}");
        assert!(message.contains("Permission denied"), "{message}");
    }
    assert_eq!(preview.status.code(), Some(0), "{preview:?}");
    let p: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(
        p["pending"],
        serde_json::json!([{"scope": "project", "root_id": pending,
            "database": database.to_str().unwrap(), "reason": "unreadable"}]),
    );
    assert_eq!(text.status.code(), Some(0), "{text:?}");
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(!text.contains("rerun with --yes"), "{text}");
    // The same with nothing pending, so that only what cannot be examined stops the purge: the root
    // that sorts second is closed, and the first one must survive.
    store
        .setup(SetupScope::Project(&pending))
        .unwrap()
        .abort(&txn)
        .unwrap();
    let before = store_bytes(&w.home);
    chmod(&dir, 0o600);
    let out = w.run(&["data", "purge", "--all", "--yes", "--json"]);
    chmod(&dir, 0o700);
    assert_eq!(store_bytes(&w.home), before, "something was deleted");
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e = error_of(&out);
    let message = e["message"].as_str().unwrap();
    assert!(message.contains("Permission denied"), "{message}");
    assert!(before.keys().any(|k| k.contains(&clean)));
}

#[test]
fn purge_all_reports_a_user_directory_that_stays() {
    let w = World::new();
    w.demo("app");
    let store = w.store();
    drop(store.setup(SetupScope::User).unwrap());
    drop(store.lock(SetupScope::User).unwrap());
    let user = w.home.join("data/user");
    let size = w.json(&["data", "purge", "--all", "--json"])["bytes"]
        .as_u64()
        .unwrap();
    fs::write(user.join("setup.sqlite.bak-v1"), [0; 1000]).unwrap();
    let p = w.json(&["data", "purge", "--all", "--json"]);
    assert_eq!(p["bytes"], size + 1000, "{p}");

    // Names that only start like the lock file are not the store's.
    let strays = [".DS_Store", "install.lock.my-notes"];
    for name in strays {
        fs::write(user.join(name), "mine").unwrap();
    }
    let out = w.run(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e = error_of(&out);
    assert_eq!(e["code"], "store_error", "{e}");
    let user_s = user.to_str().unwrap();
    let message = e["message"].as_str().unwrap();
    assert!(
        message.starts_with(&format!(
            "purge incomplete: the user scope directory `{user_s}` still present ("
        )),
        "{message}"
    );
    assert!(
        message.contains("rerun `blindhunk data purge --all --yes`"),
        "{message}"
    );
    assert_eq!(e["details"]["remaining_roots"], serde_json::json!([]));
    assert_eq!(e["details"]["remaining_user"], user_s, "{e}");
    assert!(e["details"]["kept"].to_string().contains(user_s), "{e}");
    for name in strays {
        assert_eq!(fs::read(user.join(name)).unwrap(), b"mine", "{name}");
    }
    assert!(!user.join("setup.sqlite").exists() && !user.join("install.lock").exists());

    // With the unknown files gone, what is left is an interrupted purge: a rerun finishes it.
    for name in strays {
        fs::remove_file(user.join(name)).unwrap();
    }
    let done = w.json(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(done["result"].get("remaining_user"), None, "{done}");
    assert!(!w.home.join("data").exists(), "{done}");

    // A root and `user/` that both stay are both named.
    let root = w.root_of(&w.demo("again"));
    drop(w.store().setup(SetupScope::User).unwrap());
    fs::write(user.join(strays[0]), "mine").unwrap();
    fs::write(
        w.home.join("data/roots").join(&root).join(strays[0]),
        "mine",
    )
    .unwrap();
    let out = w.run(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e = error_of(&out);
    let message = e["message"].as_str().unwrap();
    assert!(
        message.starts_with(&format!(
            "purge incomplete: root(s) {root} and the user scope directory `{user_s}` still present ("
        )),
        "{message}"
    );
}

/// Exit 3 `store_error` that names `root` and asks for a root ID.
fn assert_blind_alias(out: &Output, root: &str) {
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let e = error_of(out);
    assert_eq!(e["code"], "store_error", "{e}");
    let message = e["message"].as_str().unwrap();
    assert!(message.contains(root), "{message}");
    assert!(message.contains("pass a root ID"), "{message}");
}

/// While the alias of one root cannot be read, it may be any alias: nothing is selected by one. The
/// refusal names the file that could not be read, and why.
#[test]
fn an_alias_is_not_selected_while_another_cannot_be_read() {
    for (how, why) in [
        ("by mode", "unable to open database file"),
        ("by directory mode", "Permission denied"),
        ("by symlink", "not a regular file"),
        ("by damage", "file is not a database"),
        ("history alone", "file is not a database"),
    ] {
        let w = World::new();
        let broken = w.root_of(&w.demo("a/app"));
        let other = w.root_of(&w.demo("b/app"));
        let both = w.run(&["data", "purge", "--root", "app", "--json"]);
        assert_eq!(error_of(&both)["code"], "ambiguous_root", "{both:?}");
        // A root with only setup files has no alias, which is not an unread one.
        drop(w.store().setup(SetupScope::Project(SETUP_ROOT)).unwrap());
        // Nor is a database that was never migrated.
        fs::write(w.history_db(SETUP_ROOT), "").unwrap();
        let cache = w
            .home
            .join("cache/roots")
            .join(&broken)
            .join("cache.sqlite");
        let mut dbs = vec![w.history_db(&broken)];
        if how != "history alone" {
            dbs.push(cache.clone());
        }
        let closed: Vec<PathBuf> = match how {
            "by mode" => dbs.clone(),
            "by directory mode" => dbs
                .iter()
                .map(|db| db.parent().unwrap().to_owned())
                .collect(),
            _ => Vec::new(),
        };
        for db in &dbs {
            match how {
                "by damage" | "history alone" => fs::write(db, [b'x'; 4096]).unwrap(),
                "by symlink" => {
                    let aside = w.out(db.file_name().unwrap().to_str().unwrap());
                    fs::rename(db, &aside).unwrap();
                    symlink(&aside, db).unwrap();
                }
                _ => {}
            }
        }
        let before = store_bytes(&w.home);
        let open = if how == "by mode" { 0o600 } else { 0o700 };
        for path in &closed {
            chmod(path, if how == "by mode" { 0 } else { 0o600 });
        }
        if !closed.is_empty() && fs::File::open(&dbs[0]).is_ok() {
            std::io::Write::write_all(
                &mut std::io::stderr(),
                b"NOT-RUN: a closed file or directory still opens (root?)\n",
            )
            .unwrap();
            for path in &closed {
                chmod(path, open);
            }
            continue;
        }
        let archive = w.out("alias.json");
        let mut commands: Vec<Vec<&str>> = vec![
            vec!["data", "purge", "--root", "app", "--yes", "--json"],
            vec!["data", "purge", "--root", "app", "--json"],
            // An alias that no readable root has may be the unread one's.
            vec!["data", "purge", "--root", "nope", "--yes", "--json"],
            vec!["data", "export", "--root", "app", "--json", "--output"],
        ];
        commands[3].push(archive.to_str().unwrap());
        // The cache commands read no history.
        if how != "history alone" {
            commands.push(vec!["cache", "stats", "--root", "app", "--json"]);
            commands.push(vec!["cache", "prune", "--root", "app", "--yes", "--json"]);
            commands.push(vec!["cache", "repair", "--root", "app", "--json"]);
        }
        let outs: Vec<Output> = commands.iter().map(|args| w.run(args)).collect();
        // A root ID that names nothing is no alias: it is answered as before.
        let unknown = w.run(&[
            "data",
            "purge",
            "--root",
            "BH-ROOT-0000000000000000",
            "--json",
        ]);
        for path in &closed {
            chmod(path, open);
        }
        assert_eq!(store_bytes(&w.home), before, "{how}: something changed");
        for (args, out) in commands.iter().zip(&outs) {
            assert_blind_alias(out, &broken);
            let message = error_of(out)["message"].as_str().unwrap().to_owned();
            assert!(message.contains(why), "{how} {args:?}: {message}");
            let named: &[PathBuf] = match (args[0], args[1]) {
                ("cache", _) => std::slice::from_ref(&cache),
                (_, "export") => &dbs[..1],
                _ => &dbs,
            };
            for db in named {
                assert!(
                    message.contains(db.to_str().unwrap()),
                    "{how} {args:?}: {message}"
                );
            }
            // Only a purge asks for the alias of every root.
            assert_eq!(
                message.contains(SETUP_ROOT),
                args[1] == "purge",
                "{how} {args:?}: {message}"
            );
        }
        assert!(!archive.exists(), "{how}");
        assert_eq!(
            error_of(&unknown)["code"],
            "invalid_argument",
            "{unknown:?}"
        );
        // A root ID works as before, for the readable root and for the unread one.
        let done = w.json(&["data", "purge", "--root", &other, "--yes", "--json"]);
        assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
        let done = w.json(&["data", "purge", "--root", &broken, "--yes", "--json"]);
        assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
    }
}

fn cache_db(w: &World, root: &str) -> PathBuf {
    w.home.join("cache/roots").join(root).join("cache.sqlite")
}

fn set_alias(db: &Path, alias: &str) {
    Connection::open(db)
        .unwrap()
        .execute(
            "UPDATE meta SET value = ?1 WHERE key = 'root_alias'",
            [alias],
        )
        .unwrap();
}

/// `data purge --root <alias>`, previewed and with `--yes`, is refused and every store byte stays.
fn assert_no_purge_by(w: &World, alias: &str, needles: &[&str]) {
    let preview = ["data", "purge", "--root", alias, "--json"];
    let yes = ["data", "purge", "--root", alias, "--yes", "--json"];
    for args in [&preview[..], &yes] {
        assert_refused(w, args, needles);
        let remedy = error_of(&w.run(args))["remedy"].to_string();
        assert!(
            remedy.contains("pass a full root ID as `--root`"),
            "{remedy}"
        );
    }
}

/// A purge cannot be undone: an alias selects a root only when every other stored root is known to
/// have another one.
#[test]
fn purge_by_alias_needs_every_other_alias_to_be_known() {
    // The history of the other root records another alias, its cache this one.
    let w = World::new();
    let first = w.root_of(&w.demo("a/app"));
    let second = w.root_of(&w.demo("b/app"));
    set_alias(&w.history_db(&second), "old");
    let before = store_bytes(&w.home);
    for yes in [&["--yes"][..], &[]] {
        let out = w.run(&[&["data", "purge", "--root", "app", "--json"][..], yes].concat());
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        let e = error_of(&out);
        assert_eq!(e["code"], "ambiguous_root", "{e}");
        let mut both = [first.clone(), second.clone()];
        both.sort();
        assert_eq!(e["details"]["root_ids"], serde_json::json!(both), "{e}");
    }
    assert_eq!(store_bytes(&w.home), before);
    // It is selected and shown by the history's alias, and an export reads no cache.
    let p = w.json(&["data", "purge", "--root", &second, "--json"]);
    assert_eq!(p["roots"][0]["root_alias"], "old", "{p}");
    let archive = w.out("a.json");
    let export = w.json(&[
        "data",
        "export",
        "--root",
        "app",
        "--json",
        "--output",
        archive.to_str().unwrap(),
    ]);
    assert_eq!(export["roots"], 1, "{export}");

    // The other root has only setup files.
    let w = World::new();
    w.demo("a/app");
    drop(w.store().setup(SetupScope::Project(SETUP_ROOT)).unwrap());
    assert_no_purge_by(
        &w,
        "app",
        &[SETUP_ROOT, "no recorded alias", "pass a root ID"],
    );

    // The history of the other root is empty, and it has no cache.
    let w = World::new();
    w.demo("a/app");
    let second = w.root_of(&w.demo("b/app"));
    fs::write(w.history_db(&second), "").unwrap();
    fs::remove_file(cache_db(&w, &second)).unwrap();
    assert_no_purge_by(&w, "app", &[&second, "no recorded alias"]);

    // The other root's directories, or one of them, are symlinks, or its entry is a file.
    for bases in [&["data", "cache"][..], &["data"], &["cache"]] {
        let w = World::new();
        w.demo("a/app");
        let second = w.root_of(&w.demo("b/app"));
        set_alias(&w.history_db(&second), "other");
        set_alias(&cache_db(&w, &second), "other");
        for base in bases {
            let dir = w.home.join(base).join("roots").join(&second);
            let aside = w.out(&format!("aside-{base}"));
            fs::rename(&dir, &aside).unwrap();
            symlink(&aside, &dir).unwrap();
        }
        let dir = w.home.join(bases[0]).join("roots").join(&second);
        assert_no_purge_by(
            &w,
            "app",
            &[dir.to_str().unwrap(), "is not a real directory"],
        );
    }
    let w = World::new();
    w.demo("a/app");
    let entry = w.home.join("data/roots").join(SETUP_ROOT);
    fs::write(&entry, "a file").unwrap();
    assert_no_purge_by(
        &w,
        "app",
        &[entry.to_str().unwrap(), "is not a real directory"],
    );

    // `roots/` itself hides every root below it.
    let w = World::new();
    w.demo("a/app");
    let roots = w.home.join("data/roots");
    fs::rename(&roots, w.out("aside")).unwrap();
    symlink(w.out("aside"), &roots).unwrap();
    assert_no_purge_by(
        &w,
        "app",
        &[roots.to_str().unwrap(), "is not a real directory"],
    );

    // A purge of the other root stopped after its first unlink: its cache still records the alias,
    // and without one nothing does.
    let w = World::new();
    w.demo("a/app");
    let second = w.root_of(&w.demo("b/app"));
    drop(w.store().setup(SetupScope::Project(&second)).unwrap());
    fs::remove_file(w.history_db(&second)).unwrap();
    let before = store_bytes(&w.home);
    let out = w.run(&["data", "purge", "--root", "app", "--yes", "--json"]);
    assert_eq!(error_of(&out)["code"], "ambiguous_root", "{out:?}");
    assert_eq!(store_bytes(&w.home), before);
    fs::remove_file(cache_db(&w, &second)).unwrap();
    assert_no_purge_by(&w, "app", &[&second, "no recorded alias"]);

    // The rerun of a stopped purge by its alias: a root ID finishes it.
    let w = World::new();
    let root = w.root_of(&w.demo("solo"));
    drop(w.store().setup(SetupScope::Project(&root)).unwrap());
    fs::remove_file(w.history_db(&root)).unwrap();
    fs::remove_file(cache_db(&w, &root)).unwrap();
    assert_no_purge_by(&w, "solo", &[&root, "no recorded alias", "pass a root ID"]);
    let done = w.json(&["data", "purge", "--root", &root, "--yes", "--json"]);
    assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
    assert!(!w.home.join("data/roots").join(&root).exists());
}

/// An unread cache behind a history that gives the alias: an export reads no cache, and the root
/// itself still goes by its alias. Another root's unread cache may record any alias.
#[test]
fn a_cache_alone_unread_behind_a_known_alias() {
    let w = World::new();
    let first = w.root_of(&w.demo("app"));
    let second = w.root_of(&w.demo("solo"));
    fs::write(cache_db(&w, &second), [b'x'; 4096]).unwrap();
    let archive = w.out("a.json");
    for alias in ["app", "solo"] {
        let _ = fs::remove_file(&archive);
        let export = w.json(&[
            "data",
            "export",
            "--root",
            alias,
            "--json",
            "--output",
            archive.to_str().unwrap(),
        ]);
        assert_eq!(export["roots"], 1, "{export}");
    }
    let cache = cache_db(&w, &second);
    assert_no_purge_by(&w, "app", &[&second, cache.to_str().unwrap()]);
    let done = w.json(&["data", "purge", "--root", "solo", "--yes", "--json"]);
    assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
    assert!(!w.home.join("data/roots").join(&second).exists());
    assert!(w.history_db(&first).is_file());
}

/// A directory named like a root ID gives its root such an alias.
#[test]
fn an_alias_like_a_root_id_is_not_selected_while_another_cannot_be_read() {
    const ALIAS: &str = "BH-ROOT-1111111111111111";
    let w = World::new();
    w.demo(ALIAS);
    let second = w.root_of(&w.demo("app"));
    fs::write(w.history_db(&second), [b'x'; 4096]).unwrap();
    fs::write(cache_db(&w, &second), [b'x'; 4096]).unwrap();
    assert_no_purge_by(&w, ALIAS, &[&second, "pass a root ID"]);
    let archive = w.out("a.json");
    assert_refused(
        &w,
        &[
            "data",
            "export",
            "--root",
            ALIAS,
            "--json",
            "--output",
            archive.to_str().unwrap(),
        ],
        &[&second, "pass a root ID"],
    );
}

/// An archive never leaves a root's runs out without saying so: only an absent history is none.
#[test]
fn export_refuses_a_history_it_cannot_read() {
    let w = World::new();
    let first = w.root_of(&w.demo("app"));
    let second = w.root_of(&w.demo("solo"));
    drop(w.store().setup(SetupScope::Project(SETUP_ROOT)).unwrap());
    let archive = w.out("a.json");
    let output = archive.to_str().unwrap();
    let export = ["data", "export", "--json", "--output", output];
    w.json(&export);
    let all: Value = serde_json::from_slice(&fs::read(&archive).unwrap()).unwrap();
    let setup = all["roots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["root_id"] == SETUP_ROOT)
        .unwrap();
    assert_eq!(setup["runs"], serde_json::json!([]), "{all}");
    fs::remove_file(&archive).unwrap();
    // Nothing named like the archive, a temporary file included.
    let none_left = |what: &str| {
        let left: Vec<String> = fs::read_dir(archive.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("a.json"))
            .collect();
        assert_eq!(left, Vec::<String>::new(), "{what}");
    };

    let history = w.history_db(&first);
    let dir = history.parent().unwrap();
    let before = store_bytes(&w.home);
    chmod(dir, 0o600);
    if fs::File::open(&history).is_ok() {
        std::io::Write::write_all(
            &mut std::io::stderr(),
            b"NOT-RUN: a directory of mode 600 is still searched (root?)\n",
        )
        .unwrap();
        chmod(dir, 0o700);
    } else {
        let outs = [
            w.run(&export),
            w.run(&[&export[..], &["--root", &first]].concat()),
        ];
        chmod(dir, 0o700);
        for out in &outs {
            assert_eq!(out.status.code(), Some(3), "{out:?}");
            let e = error_of(out);
            assert_eq!(e["code"], "store_error", "{e}");
            let message = e["message"].as_str().unwrap();
            assert!(message.contains(history.to_str().unwrap()), "{message}");
        }
        assert_eq!(store_bytes(&w.home), before);
        none_left("by mode");
    }

    let aside = w.out("aside.sqlite");
    fs::rename(&history, &aside).unwrap();
    symlink(&aside, &history).unwrap();
    let needles = [history.to_str().unwrap(), "not a regular file"];
    assert_refused(&w, &export, &needles);
    assert_refused(&w, &[&export[..], &["--root", &first]].concat(), &needles);
    none_left("by symlink");
    let one = w.json(&[&export[..], &["--root", &second]].concat());
    assert_eq!(one["roots"], 1, "{one}");
}

/// A `roots` entry that is not a real directory is never entered: an archive of every root, or of one
/// by its alias, would leave what it holds out. Only the ID of a real root names one without it.
#[test]
fn export_refuses_a_roots_entry_that_is_not_a_real_directory() {
    for how in ["a symlinked root", "a file", "symlinked roots"] {
        let w = World::new();
        let first = w.root_of(&w.demo("app"));
        let second = w.root_of(&w.demo("solo"));
        let roots = w.home.join("data/roots");
        let entry = match how {
            "a file" => roots.join(SETUP_ROOT),
            "a symlinked root" => roots.join(&second),
            _ => roots.clone(),
        };
        if how == "a file" {
            fs::write(&entry, "a file").unwrap();
        } else {
            fs::rename(&entry, w.out("aside")).unwrap();
            symlink(w.out("aside"), &entry).unwrap();
        }
        let archive = w.out("a.json");
        let output = archive.to_str().unwrap();
        let export = ["data", "export", "--json", "--output", output];
        let needles = [entry.to_str().unwrap(), "is not a real directory"];
        let mut selectors = vec![None, Some("app"), Some("nope")];
        match how {
            "a symlinked root" => selectors.push(Some(&second)),
            "symlinked roots" => selectors.push(Some(&first)),
            _ => {}
        }
        for selector in selectors {
            let root = selector.map(|s| ["--root", s]);
            let args = [&export[..], root.as_ref().map_or(&[][..], |r| &r[..])].concat();
            assert_refused(&w, &args, &needles);
            assert!(!archive.exists(), "{how} {selector:?}");
        }
        if how != "symlinked roots" {
            let one = w.json(&[&export[..], &["--root", &first]].concat());
            assert_eq!(
                (&one["roots"], &one["runs"]),
                (&1.into(), &1.into()),
                "{one}"
            );
        }
    }
}

/// What lies behind a link is never entered: a purge of that one root would leave it there and report
/// the root gone.
#[test]
fn a_root_purge_refuses_while_its_own_directory_is_not_a_real_one() {
    for (how, halves) in [
        ("the data half", &["data"][..]),
        ("the cache half", &["cache"][..]),
        ("both halves", &["data", "cache"][..]),
        ("a file", &["data"][..]),
        ("linked roots", &["data"][..]),
        ("roots as a file", &["data"][..]),
    ] {
        let w = World::new();
        let root = w.root_of(&w.demo("app"));
        let other = w.root_of(&w.demo("solo"));
        let aside = w.out("aside");
        fs::create_dir(&aside).unwrap();
        let mut named = Vec::new();
        // A `roots` that is no directory would hold any root.
        let holds_all = how.contains("roots");
        for half in halves {
            let mut entry = w.home.join(half).join("roots");
            if !holds_all {
                entry.push(&root);
            }
            let behind = aside.join(half);
            fs::rename(&entry, &behind).unwrap();
            if how.ends_with("a file") {
                fs::write(&entry, "a file").unwrap();
            } else {
                symlink(&behind, &entry).unwrap();
            }
            named.push(entry);
        }
        let kept = files(&aside);
        let needles = [named[0].to_str().unwrap(), "is not a real directory"];
        let purge = ["data", "purge", "--json", "--root"];
        let mut refused = vec![root.as_str()];
        if holds_all {
            refused.push(&other);
        }
        for id in refused {
            for yes in [&[][..], &["--yes"]] {
                assert_refused(&w, &[&purge[..], &[id], yes].concat(), &needles);
            }
        }
        if !holds_all {
            let out = w.json(&[&purge[..], &[&other, "--yes"]].concat());
            assert_eq!(out["applied"], true, "{how}: {out}");
        }
        assert_eq!(files(&aside), kept, "{how}");
        for entry in named {
            assert!(fs::symlink_metadata(&entry).is_ok(), "{how}: {entry:?}");
        }
    }
}

/// A store directory that is not ours is never looked into: the preview lists it as such and says
/// nothing of the link it holds.
#[test]
fn a_root_purge_names_an_unmarked_store_directory_not_what_it_links() {
    let w = World::new();
    let root = w.root_of(&w.demo("app"));
    let data = w.home.join("data");
    let entry = data.join("roots").join(&root);
    let behind = w.out("behind");
    fs::rename(&entry, &behind).unwrap();
    symlink(&behind, &entry).unwrap();
    fs::remove_file(data.join(".blindhunk-store")).unwrap();
    let plan = w.json(&["data", "purge", "--root", &root, "--json"]);
    assert_eq!(
        plan["unmarked"][0]["path"],
        data.to_str().unwrap(),
        "{plan}"
    );
    let needles = [data.to_str().unwrap(), "has no .blindhunk-store marker"];
    assert_refused(
        &w,
        &["data", "purge", "--root", &root, "--yes", "--json"],
        &needles,
    );
}

/// The store lies below a symlinked directory: it reads and purges like any other.
#[test]
fn purge_follows_a_symlinked_parent_of_the_store() {
    let mut w = World::new();
    let real = w.out("real");
    fs::create_dir(&real).unwrap();
    symlink(&real, w.out("link")).unwrap();
    w.home = w.out("link").join("home");
    let root = w.root_of(&w.demo("app"));
    drop(w.store().setup(SetupScope::Project(&root)).unwrap());
    let p = w.json(&["data", "purge", "--root", "app", "--json"]);
    assert_eq!(p["roots"][0]["runs"], 1, "{p}");
    assert_eq!(p["roots"][0]["root_alias"], "app", "{p}");
    assert!(p["roots"][0]["cache_entries"].as_u64().unwrap() > 0, "{p}");
    assert_eq!(p["pending"], serde_json::json!([]), "{p}");
    let archive = w.out("linked.json");
    w.json(&[
        "data",
        "export",
        "--output",
        archive.to_str().unwrap(),
        "--json",
    ]);
    let archive: Value = serde_json::from_slice(&fs::read(archive).unwrap()).unwrap();
    assert_eq!(archive["roots"][0]["runs"].as_array().unwrap().len(), 1);
    let done = w.json(&["data", "purge", "--root", "app", "--yes", "--json"]);
    assert_eq!(done["result"]["remaining_roots"], serde_json::json!([]));
    assert!(!real.join("home/data/roots").join(&root).exists());
}

/// A database that may not be read, or not written, stops `--yes`: SQLite would open a read-only one
/// without a write lock. So does a lock file, and the preview offers no deletion of either; those of
/// the user scope stop only `--all`.
#[test]
fn the_preview_offers_no_deletion_while_a_database_or_lock_file_is_not_permitted() {
    for (name, damaged, mode) in [
        ("setup.sqlite", false, 0),
        ("setup.sqlite", true, 0),
        ("setup.sqlite", false, 0o400),
        ("setup.sqlite", true, 0o400),
        ("history.sqlite", false, 0o400),
        ("history.sqlite", true, 0o400),
        ("history.sqlite", false, 0),
        ("cache.sqlite", false, 0o400),
        ("cache.sqlite", true, 0o400),
        ("cache.sqlite", false, 0),
        ("install.lock", false, 0o400),
        ("history.sqlite", false, 0o200),
        ("user/setup.sqlite", false, 0),
        ("user/install.lock", false, 0o400),
    ] {
        let case = format!("{name} damaged={damaged} mode={mode:o}");
        let w = World::new();
        let root = w.root_of(&w.demo("app"));
        let other = w.root_of(&w.demo("other"));
        drop(w.store().setup(SetupScope::Project(&root)).unwrap());
        drop(w.store().lock(SetupScope::Project(&root)).unwrap());
        drop(w.store().setup(SetupScope::User).unwrap());
        drop(w.store().lock(SetupScope::User).unwrap());
        let user = name.starts_with("user/");
        let database = match name {
            _ if user => w.home.join("data").join(name),
            "cache.sqlite" => w.home.join("cache/roots").join(&root).join(name),
            _ => w.home.join("data/roots").join(&root).join(name),
        };
        if damaged {
            fs::write(&database, [b'x'; 4096]).unwrap();
        }
        let before = store_bytes(&w.home);
        chmod(&database, mode);
        if fs::File::options()
            .read(true)
            .write(true)
            .open(&database)
            .is_ok()
        {
            std::io::Write::write_all(
                &mut std::io::stderr(),
                b"NOT-RUN: a file without read and write permission still opens (root?)\n",
            )
            .unwrap();
            return;
        }
        let preview = w.run(&["data", "purge", "--all"]);
        let one = w.run(&["data", "purge", "--root", &root]);
        // A root that is not selected keeps its offer.
        let elsewhere = w.run(&["data", "purge", "--root", &other]);
        let out = w.run(&["data", "purge", "--all", "--yes", "--json"]);
        if database.exists() {
            chmod(&database, 0o600);
        }
        assert_eq!(out.status.code(), Some(3), "{case}: {out:?}");
        let e = error_of(&out);
        assert_eq!(e["code"], "store_error", "{case}: {e}");
        let message = e["message"].as_str().unwrap();
        assert!(
            message.contains(database.to_str().unwrap()),
            "{case}: {message}"
        );
        assert_eq!(
            store_bytes(&w.home),
            before,
            "{case}: something was deleted"
        );
        assert_eq!(preview.status.code(), Some(0), "{case}: {preview:?}");
        let text = String::from_utf8(preview.stdout).unwrap();
        if name.ends_with("setup.sqlite") && (damaged || mode == 0) {
            assert!(
                text.contains("setup database not read (unreadable)"),
                "{case}: {text}"
            );
        }
        let one = String::from_utf8(one.stdout).unwrap();
        assert!(!text.contains("rerun with --yes"), "{case}: {text}");
        assert!(text.ends_with("\nnothing deleted\n"), "{case}: {text}");
        assert_eq!(one.contains("rerun with --yes"), user, "{case}: {one}");
        assert_eq!(one.ends_with("\nnothing deleted\n"), !user, "{case}: {one}");
        let elsewhere = String::from_utf8(elsewhere.stdout).unwrap();
        assert!(
            elsewhere.contains("rerun with --yes"),
            "{case}: {elsewhere}"
        );
    }
}

/// A root with a pending install in its log: the database and what the log holds.
fn pending_log(w: &World) -> (PathBuf, PathBuf, Vec<u8>) {
    let id = w.root_of(&w.demo("app"));
    let db = w.store().setup(SetupScope::Project(&id)).unwrap();
    db.begin(TxnKind::Install, None, &[]).unwrap();
    let database = w.home.join("data/roots").join(&id).join("setup.sqlite");
    let wal = PathBuf::from(format!("{}-wal", database.display()));
    let held = fs::read(&wal).unwrap();
    (database, wal, held)
}

#[test]
fn a_linked_setup_database_keeps_the_log_beside_it() {
    let w = World::new();
    let (database, wal, held) = pending_log(&w);
    let aside = w.tmp.path().join("aside.sqlite");
    fs::rename(&database, &aside).unwrap();
    symlink(&aside, &database).unwrap();
    fs::write(&wal, &held).unwrap();

    let text = String::from_utf8(w.run(&["data", "purge", "--all"]).stdout).unwrap();
    assert!(text.contains("not a regular file"), "{text}");
    assert!(!text.contains("rerun with --yes"), "{text}");
    let p = w.json(&["data", "purge", "--all", "--json"]);
    assert_eq!(p["pending"][0]["reason"], "not_a_regular_file", "{p}");
    let needles = ["not a regular file", "blindhunk doctor"];
    assert_refused(&w, &["data", "purge", "--all", "--yes", "--json"], &needles);
    assert_eq!(fs::read(&wal).unwrap(), held);
}

#[test]
fn a_log_without_a_setup_database_is_named_before_it_is_deleted() {
    let w = World::new();
    let (database, wal, held) = pending_log(&w);
    fs::remove_file(&database).unwrap();
    fs::write(&wal, held).unwrap();

    let text = String::from_utf8(w.run(&["data", "purge", "--all"]).stdout).unwrap();
    let named = format!("`--yes` deletes `{}`", wal.display());
    assert!(text.contains(&named), "{text}");
    assert!(text.contains("`blindhunk install uninstall`"), "{text}");
    let p = w.json(&["data", "purge", "--all", "--json"]);
    assert_eq!(p["pending"][0]["reason"], "log_without_database", "{p}");
    let help = String::from_utf8(w.run(&["data", "purge", "--help"]).stdout).unwrap();
    assert!(help.contains("install uninstall"), "{help}");
    w.json(&["data", "purge", "--all", "--yes", "--json"]);
    assert!(!wal.exists());
}

#[test]
fn a_purge_that_cannot_remove_a_file_midway_says_which_and_keeps_it() {
    let w = World::new();
    let id = w.root_of(&w.demo("app"));
    let data = w.home.join("data");
    let history = w.history_db(&id);
    // The roots are removed first: the key, in this directory, then cannot be.
    fs::set_permissions(&data, fs::Permissions::from_mode(0o500)).unwrap();
    let out = w.run(&["data", "purge", "--all", "--yes", "--json"]);
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let error = error_of(&out);
    assert_eq!(error["code"], "store_error", "{error}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(data.to_str().unwrap()), "{message}");
    assert!(
        message.contains(data.join("key").to_str().unwrap()),
        "{message}"
    );
    assert!(!history.exists(), "{message}");
    assert!(data.join("key").is_file(), "{message}");
}

#[test]
fn a_log_moved_aside_in_its_directory_survives_the_purge() {
    let w = World::new();
    let (database, wal, held) = pending_log(&w);
    fs::write(&database, "").unwrap();
    let kept = PathBuf::from(format!("{}.kept", wal.display()));
    fs::write(&kept, &held).unwrap();
    let _ = fs::remove_file(&wal);

    let out = w.run(&["data", "purge", "--all", "--yes", "--json"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let message = error_of(&out)["message"].to_string();
    assert!(message.contains("purge incomplete"), "{message}");
    assert_eq!(fs::read(&kept).unwrap(), held);
    assert!(!database.exists());
}

#[test]
fn the_preview_offers_no_yes_that_an_unfit_log_would_refuse() {
    for how in [
        "linked",
        "dangling",
        "a directory",
        "no access",
        "read only",
    ] {
        let w = World::new();
        let id = w.root_of(&w.demo("app"));
        let history = w.history_db(&id);
        let wal = PathBuf::from(format!("{}-wal", history.display()));
        let _ = fs::remove_file(&wal);
        match how {
            "linked" => {
                fs::write(w.out("other"), "theirs").unwrap();
                symlink(w.out("other"), &wal).unwrap();
            }
            "dangling" => symlink(w.out("nowhere"), &wal).unwrap(),
            "a directory" => fs::create_dir(&wal).unwrap(),
            _ => {
                fs::write(&wal, "log").unwrap();
                let mode = if how == "read only" { 0o400 } else { 0o000 };
                fs::set_permissions(&wal, fs::Permissions::from_mode(mode)).unwrap();
            }
        }

        let text = String::from_utf8(w.run(&["data", "purge", "--all"]).stdout).unwrap();
        let out = w.run(&["data", "purge", "--all", "--yes", "--json"]);
        assert_eq!(out.status.code(), Some(3), "{how}: {out:?}");
        assert!(history.exists(), "{how}");
        assert!(!text.contains("rerun with --yes"), "{how}: {text}");
    }
}

#[test]
fn doctor_takes_a_history_one_version_behind_for_a_sound_store() {
    let w = World::new();
    let copy = w.demo("app");
    let db = Connection::open(w.history_db(&w.root_of(&copy))).unwrap();
    // As the build before the observations left it, until the next run migrates it.
    db.execute_batch("DROP TABLE observations; PRAGMA user_version = 1")
        .unwrap();
    let out = Command::new(BIN)
        .args(["doctor", "--json"])
        .current_dir(&copy)
        .env("HOME", w.tmp.path())
        .env("BLINDHUNK_HOME", &w.home)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let store: Vec<&Value> = report["domains"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|d| d["items"].as_array().unwrap())
        .filter(|i| i["id"] == "store")
        .collect();
    assert_eq!(store.len(), 1, "{report}");
    assert_eq!(store[0]["status"], "available", "{}", store[0]);
    let version: u32 = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 1);
}
