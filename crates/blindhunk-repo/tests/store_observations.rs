#![cfg(feature = "test-hooks")]

use blindhunk_repo::cache::maintenance::{PrunePolicy, prune};
use blindhunk_repo::cache::{Cache, Component, Deps, KeyInputs, key};
use blindhunk_repo::classify::Class;
use blindhunk_repo::identity::root_id;
use blindhunk_repo::snapshot::{Selection, resolve};
use blindhunk_repo::store::export::export;
use blindhunk_repo::store::migrate::{MIGRATIONS, Migration};
use blindhunk_repo::store::observations::Observation;
use blindhunk_repo::store::purge::{self, PurgeScope};
use blindhunk_repo::store::readonly::{DbState, ReadOnlyStore};
use blindhunk_repo::store::{Location, RunManifest, Store, StoreOptions, TaskEntry, TaskStart};
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const AT: &str = "2026-12-21T00:00:00Z";

fn loc(home: &Path) -> Location {
    Location {
        data: home.join("data"),
        cache: home.join("cache"),
    }
}

fn root() -> (String, PathBuf) {
    let path = PathBuf::from("/work/m");
    (root_id(&path), path)
}

fn history_db(home: &Path) -> PathBuf {
    home.join("data/roots")
        .join(root().0)
        .join("history.sqlite")
}

fn backup(home: &Path) -> PathBuf {
    history_db(home).with_file_name("history.sqlite.bak-v1")
}

fn migrated(migrations: Vec<Migration>) -> StoreOptions {
    StoreOptions {
        migrations: Some(migrations),
        ..StoreOptions::default()
    }
}

fn manifest(run_id: &str, components: Vec<Value>) -> RunManifest {
    RunManifest {
        run_id: run_id.into(),
        worktree_id: "BH-WT-0123456789abcdef".into(),
        session: "s1".into(),
        command: "impact".into(),
        started_at: AT.into(),
        argv: vec!["impact".into()],
        env: vec![("PLAIN".into(), "x".into())],
        components,
    }
}

/// Opens the history through `options`, which creates it, and returns the handle.
fn open(home: &Path, options: StoreOptions) -> blindhunk_repo::store::History {
    let (id, path) = root();
    Store::open_with(&loc(home), options)
        .unwrap()
        .history(&id, "m", &path)
        .unwrap()
}

/// A store as the build before this one left it, with a run and a task start in it.
fn v1(home: &Path) {
    let history = open(home, migrated(MIGRATIONS[..1].to_vec()));
    history
        .record_run(manifest("r1", vec![json!({"a": 1})]))
        .unwrap();
    history.record_run(manifest("r2", vec![])).unwrap();
    history.record_task_start(task_start()).unwrap();
}

fn task_start() -> TaskStart {
    TaskStart {
        worktree_id: "BH-WT-0123456789abcdef".into(),
        captured_at: AT.into(),
        classification_version: "v1".into(),
        entries: vec![TaskEntry {
            path: "a.py".into(),
            mode: "100644".into(),
            digest: Some("d".repeat(64)),
            incomplete: None,
            class: Class::Source,
            lfs: false,
            generated: false,
        }],
    }
}

fn version(db: &Path) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

/// Every column of every row of the run history.
fn rows(db: &Path) -> Vec<Vec<Sql>> {
    let conn = Connection::open(db).unwrap();
    let mut out = Vec::new();
    for table in ["runs", "task_starts"] {
        let mut stmt = conn
            .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
            .unwrap();
        let columns = stmt.column_count();
        let mut found = stmt.query([]).unwrap();
        while let Some(row) = found.next().unwrap() {
            out.push((0..columns).map(|i| row.get(i).unwrap()).collect());
        }
    }
    out
}

fn has_observations_table(db: &Path) -> bool {
    Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name = 'observations'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
        > 0
}

fn observation(id: &str) -> Observation {
    Observation {
        observation_id: id.into(),
        run_id: "r1".into(),
        worktree_id: "BH-WT-0123456789abcdef".into(),
        tier: "isolated".into(),
        caller_path: "billing/dispatch@2/app.py".into(),
        caller_symbol: "dispatch.<locals>.run".into(),
        caller_digest: "c".repeat(64),
        callee_path: "billing/handlers.py".into(),
        callee_symbol: "Handlers.handle_refund".into(),
        callee_digest: "e".repeat(64),
        recorded_at: AT.into(),
    }
}

fn observe(home: &Path, o: &Observation) {
    Connection::open(history_db(home))
        .unwrap()
        .execute(
            "INSERT INTO observations VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                o.observation_id,
                o.run_id,
                o.worktree_id,
                o.tier,
                o.caller_path,
                o.caller_symbol,
                o.caller_digest,
                o.callee_path,
                o.callee_symbol,
                o.callee_digest,
                o.recorded_at
            ],
        )
        .unwrap();
}

#[test]
fn pre_m05_store_migrates_with_backup_and_history_rows_byte_equal() {
    let home = tempfile::tempdir().unwrap();
    v1(home.path());
    let db = history_db(home.path());
    assert_eq!(version(&db), 1);
    let before = rows(&db);
    assert_eq!(before.len(), 3);

    // Without a backup nothing is changed: a directory holds the backup's name.
    std::fs::create_dir(backup(home.path())).unwrap();
    let (id, path) = root();
    let store = Store::open(&loc(home.path())).unwrap();
    let err = store.history(&id, "m", &path).err().unwrap();
    assert!(err.to_string().contains("cannot back up"), "{err}");
    assert_eq!((version(&db), has_observations_table(&db)), (1, false));
    assert_eq!(rows(&db), before);
    std::fs::remove_dir(backup(home.path())).unwrap();

    drop(store.history(&id, "m", &path).unwrap());
    assert_eq!(version(&db), 2);
    assert!(has_observations_table(&db));
    assert_eq!(rows(&db), before);
    let bak = backup(home.path());
    assert_eq!((version(&bak), has_observations_table(&bak)), (1, false));
    assert_eq!(rows(&bak), before);
}

#[test]
#[ignore = "re-executed by a_killed_migration_leaves_a_store_that_opens_again"]
fn killed_migration_helper() {
    let Some(home) = std::env::var_os("BH_KILL_HOME") else {
        return;
    };
    // The real step, then a statement that does not end before the kill.
    let real = MIGRATIONS.iter().find(|m| m.version == 2).unwrap();
    let mut statements = real.statements.to_vec();
    statements.push(
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 3000000000) \
         SELECT count(*) FROM c",
    );
    let endless = Migration {
        version: 2,
        statements: statements.leak(),
    };
    drop(open(
        Path::new(&home),
        migrated(vec![MIGRATIONS[0].clone(), endless]),
    ));
}

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_killed_migration_leaves_a_store_that_opens_again() {
    let home = tempfile::tempdir().unwrap();
    v1(home.path());
    let db = history_db(home.path());
    let before = rows(&db);
    let mut child = Killed(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "killed_migration_helper", "--ignored"])
            .env("BH_KILL_HOME", home.path())
            .env("HOME", home.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .spawn()
            .unwrap(),
    );
    // Killed once the backup is there and the child holds the write lock.
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        if backup(home.path()).exists() {
            let probe = Connection::open(&db).unwrap();
            probe.busy_timeout(Duration::ZERO).unwrap();
            if probe.execute_batch("BEGIN IMMEDIATE; ROLLBACK").is_err() {
                break;
            }
        }
        assert!(child.0.try_wait().unwrap().is_none(), "the helper ended");
        assert!(Instant::now() < end, "the migration never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(child);
    assert_eq!((version(&db), has_observations_table(&db)), (1, false));
    assert_eq!(rows(&db), before);
    drop(open(home.path(), StoreOptions::default()));
    assert_eq!((version(&db), has_observations_table(&db)), (2, true));
    assert_eq!(rows(&db), before);
    assert_eq!(rows(&backup(home.path())), before);
}

#[test]
fn recorded_observations_read_back_and_a_batch_is_all_or_nothing() {
    let home = tempfile::tempdir().unwrap();
    let history = open(home.path(), StoreOptions::default());
    assert_eq!(history.observations().unwrap(), []);
    let two = [observation("o2"), observation("o1")];
    history.record_observations(&two).unwrap();
    assert_eq!(history.observations().unwrap(), two);
    let again = [observation("o3"), observation("o1")];
    assert!(history.record_observations(&again).is_err());
    assert_eq!(history.observations().unwrap(), two);
}

#[test]
fn observations_are_immutable() {
    let home = tempfile::tempdir().unwrap();
    drop(open(home.path(), StoreOptions::default()));
    observe(home.path(), &observation("o1"));
    let conn = Connection::open(history_db(home.path())).unwrap();
    let row = || -> (String, i64) {
        conn.query_row("SELECT tier, count(*) FROM observations", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap()
    };
    let replaced = "INTO observations SELECT observation_id, run_id, worktree_id, 'trusted-local', \
                    caller_path, caller_symbol, caller_digest, callee_path, callee_symbol, \
                    callee_digest, recorded_at FROM observations";
    for sql in [
        "UPDATE observations SET tier = 'trusted-local'".to_owned(),
        "UPDATE OR REPLACE observations SET tier = 'trusted-local'".to_owned(),
        "DELETE FROM observations".to_owned(),
        "DELETE FROM observations WHERE observation_id = 'o1'".to_owned(),
        // A replace deletes the old row without firing a delete trigger.
        format!("REPLACE {replaced}"),
        format!("INSERT OR REPLACE {replaced}"),
        // A new ID on a stored rowid would replace that row too.
        "INSERT OR REPLACE INTO observations (rowid, observation_id, run_id, worktree_id, tier, \
         caller_path, caller_symbol, caller_digest, callee_path, callee_symbol, callee_digest, \
         recorded_at) SELECT rowid, 'o9', run_id, worktree_id, tier, caller_path, caller_symbol, \
         caller_digest, callee_path, callee_symbol, callee_digest, recorded_at FROM observations"
            .to_owned(),
    ] {
        let err = conn.execute(&sql, []).unwrap_err();
        assert!(err.to_string().contains("immutable"), "{sql}: {err}");
        assert_eq!(row(), ("isolated".into(), 1), "{sql}");
    }
    observe(home.path(), &observation("o2"));
    assert_eq!(row().1, 2);
}

fn roots(home: &Path) -> Vec<blindhunk_repo::store::export::ExportRoot> {
    export(&loc(home), None, AT).unwrap().roots
}

#[test]
fn export_includes_observations_and_purge_removes_them() {
    let home = tempfile::tempdir().unwrap();
    drop(open(home.path(), StoreOptions::default()));
    assert_eq!(roots(home.path())[0].observations, Vec::<Value>::new());
    observe(home.path(), &observation("o2"));
    observe(home.path(), &observation("o1"));
    let found = roots(home.path());
    let observed = &found[0].observations;
    // Oldest first.
    assert_eq!(observed[0]["observation_id"], "o2");
    assert_eq!(observed[1]["observation_id"], "o1");
    let mut names: Vec<&str> = observed[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "callee_digest",
            "callee_path",
            "callee_symbol",
            "caller_digest",
            "caller_path",
            "caller_symbol",
            "observation_id",
            "recorded_at",
            "run_id",
            "tier",
            "worktree_id"
        ]
    );

    let (id, _) = root();
    let plan = purge::plan(&loc(home.path()), PurgeScope::Root(&id)).unwrap();
    assert!(history_db(home.path()).exists());
    purge::apply(&plan).unwrap();
    assert!(!history_db(home.path()).exists());
    assert!(roots(home.path()).is_empty());
}

#[test]
fn export_of_a_v1_store_has_no_observations_and_does_not_migrate() {
    let home = tempfile::tempdir().unwrap();
    v1(home.path());
    let db = history_db(home.path());
    let before = blake3::hash(&std::fs::read(&db).unwrap());
    let found = roots(home.path());
    assert_eq!(found[0].observations, Vec::<Value>::new());
    assert_eq!(found[0].runs.len(), 2);
    assert_eq!(version(&db), 1);
    assert_eq!(blake3::hash(&std::fs::read(&db).unwrap()), before);
    assert!(!backup(home.path()).exists());
}

#[test]
fn export_keys_observation_digests_and_drops_mount_paths() {
    let home = tempfile::tempdir().unwrap();
    let history = open(home.path(), StoreOptions::default());
    let mount = json!({
        "kind": "model-mount",
        "source": "/home/someone/models/secret-model.bin",
        "blob": "/var/tmp/scratch-77/model/blob",
        "digest": "f".repeat(64),
    });
    // The same names elsewhere are no host paths of a mount.
    let other = json!({"kind": "graph-proof", "source": "kept", "blob": "kept"});
    history
        .record_run(manifest("r1", vec![mount, other]))
        .unwrap();
    drop(history);
    let mut o = observation("o1");
    o.caller_symbol = "call[\"https://user:pw-8812@host/x\"]".into();
    observe(home.path(), &o);

    let found = roots(home.path());
    let key = std::fs::read(home.path().join("data/key")).unwrap();
    let keyed = |plain: &str| {
        let mut h = blake3::Hasher::new_keyed(key.as_slice().try_into().unwrap());
        h.update(b"task-start\0").update(plain.as_bytes());
        h.finalize().to_hex().to_string()
    };
    let observed = &found[0].observations[0];
    assert_eq!(observed["caller_digest"], keyed(&"c".repeat(64)));
    assert_eq!(observed["callee_digest"], keyed(&"e".repeat(64)));
    assert_eq!(
        observed["caller_symbol"],
        "call[\"https://[REDACTED]@host/x\"]"
    );
    // An ordinary path or symbol leaves as it is.
    assert_eq!(observed["caller_path"], "billing/dispatch@2/app.py");
    assert_eq!(observed["callee_symbol"], "Handlers.handle_refund");
    let components = &found[0].runs[0]["manifest"]["components"];
    assert_eq!(
        components[0],
        json!({"kind": "model-mount", "digest": keyed(&"f".repeat(64))})
    );
    assert_eq!(
        components[1],
        json!({"kind": "graph-proof", "source": "kept", "blob": "kept"})
    );
    let all = serde_json::to_string(&found).unwrap();
    let (c, e) = ("c".repeat(64), "e".repeat(64));
    for gone in [
        "secret-model",
        "scratch-77",
        "pw-8812",
        c.as_str(),
        e.as_str(),
    ] {
        assert!(!all.contains(gone), "{gone}");
    }
}

#[test]
fn cache_prune_leaves_observations() {
    let home = tempfile::tempdir().unwrap();
    drop(open(home.path(), StoreOptions::default()));
    observe(home.path(), &observation("o1"));
    let tree = tempfile::tempdir().unwrap();
    std::fs::write(tree.path().join("a.py"), "x\n").unwrap();
    let snapshot = resolve(tree.path(), &Selection::Directory, None).unwrap();
    let (id, path) = root();
    let store = Store::open(&loc(home.path())).unwrap();
    let component = Component {
        kind: "graph".into(),
        version: 1,
        deps: Deps::Declared(vec![]),
    };
    let inputs = KeyInputs {
        runner_version: String::new(),
        analyzer_version: String::new(),
        command_template: String::new(),
        env_fingerprint: String::new(),
        policy: String::new(),
        requirements: String::new(),
        seed: 0,
        coverage_mapping: String::new(),
        variant_binding: vec![],
    };
    let entry = key(&component, &inputs, &snapshot).unwrap();
    let mut cache = Cache::open(&store, &id, "m", &path).unwrap();
    cache
        .put(&entry, "BH-WT-0123456789abcdef", "r1", b"x")
        .unwrap();
    drop(cache);
    let db = history_db(home.path());
    let before = blake3::hash(&std::fs::read(&db).unwrap());

    let policy = PrunePolicy {
        retain_days: 0,
        max_bytes: Some(0),
        yes: true,
    };
    std::thread::sleep(Duration::from_millis(1100));
    let pruned = prune(&loc(home.path()), None, &policy).unwrap();
    assert_eq!(pruned.deleted, 1);
    assert_eq!(blake3::hash(&std::fs::read(&db).unwrap()), before);
    assert_eq!(roots(home.path())[0].observations.len(), 1);
}

#[test]
fn newer_history_schema_is_schema_newer_and_bytes_unchanged() {
    let hash = |db: &Path| blake3::hash(&std::fs::read(db).unwrap());
    // In WAL mode as a newer build leaves it, in another journal mode, which the switch to WAL
    // would rewrite, with the stamp still in the log, which a checkpoint would move over, and with
    // the log emptied but still there.
    let cases = ["wal", "delete", "log", "emptied"];
    for (case, linked) in cases.into_iter().flat_map(|c| [(c, false), (c, true)]) {
        let home = tempfile::tempdir().unwrap();
        drop(open(home.path(), StoreOptions::default()));
        let mut db = history_db(home.path());
        if linked {
            // SQLite keeps the log of a linked database beside the target.
            let target = home.path().join("elsewhere/history.sqlite");
            std::fs::create_dir(home.path().join("elsewhere")).unwrap();
            std::fs::rename(&db, &target).unwrap();
            std::os::unix::fs::symlink(&target, &db).unwrap();
            db = target;
        }
        let writer = Connection::open(&db).unwrap();
        match case {
            "delete" => writer
                .execute_batch("PRAGMA journal_mode=DELETE; PRAGMA user_version=99")
                .unwrap(),
            "wal" => writer.execute_batch("PRAGMA user_version=99").unwrap(),
            _ => {
                // Copied while the writer is open: the database and its log, as a killed writer
                // leaves them.
                writer
                    .execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA user_version=99")
                    .unwrap();
                if case == "emptied" {
                    writer
                        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                        .unwrap();
                }
                let held = home.path().join("held");
                std::fs::create_dir(&held).unwrap();
                let log = db.with_file_name("history.sqlite-wal");
                std::fs::copy(&db, held.join("db")).unwrap();
                std::fs::copy(&log, held.join("wal")).unwrap();
                drop(writer);
                std::fs::copy(held.join("db"), &db).unwrap();
                std::fs::copy(held.join("wal"), &log).unwrap();
                let _ = std::fs::remove_file(db.with_file_name("history.sqlite-shm"));
                let before = hash(&db);
                // The log that was there stays as it is, and so do both once both are there.
                let held = hash(&log);
                for _ in 0..2 {
                    refused(home.path());
                    assert_eq!((hash(&db), hash(&log)), (before, held), "{case} {linked}");
                    assert_eq!(sidecars(&db), [true, true], "{case} {linked}");
                }
                assert_eq!(version(&db), 99);
                continue;
            }
        }
        drop(writer);
        let before = hash(&db);
        refused(home.path());
        assert_eq!(hash(&db), before, "{case} {linked}");
        assert_eq!(sidecars(&db), [false, false], "{case} {linked}");
        assert_eq!(version(&db), 99);
        assert!(!backup(home.path()).exists());
    }
    // Another store error names no reason.
    let home = tempfile::tempdir().unwrap();
    drop(open(home.path(), StoreOptions::default()));
    std::fs::write(history_db(home.path()), [b'x'; 4096]).unwrap();
    let (id, path) = root();
    let err = Store::open(&loc(home.path()))
        .unwrap()
        .history(&id, "m", &path)
        .err()
        .unwrap();
    assert_eq!((err.code(), err.reason()), ("store_error", None), "{err}");
}

/// Whether `-wal` and `-shm` stand beside `db`.
fn sidecars(db: &Path) -> [bool; 2] {
    ["-wal", "-shm"].map(|end| {
        let mut name = db.as_os_str().to_owned();
        name.push(end);
        Path::new(&name).exists()
    })
}

fn refused(home: &Path) {
    let (id, path) = root();
    let err = Store::open(&loc(home))
        .unwrap()
        .history(&id, "m", &path)
        .err()
        .unwrap();
    assert_eq!(err.code(), "store_error");
    assert_eq!(err.reason(), Some("schema_newer"), "{err}");
}

#[test]
fn a_store_below_a_path_that_is_not_utf8_migrates_with_its_backup() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join(OsStr::from_bytes(b"caf\xe9"));
    std::fs::create_dir(&home).unwrap();
    v1(&home);
    let db = history_db(&home);
    let before = rows(&db);
    // The read-only openers of the export and the doctor take the same path.
    assert_eq!(roots(&home)[0].runs.len(), 2);
    let probe = || {
        let store = ReadOnlyStore::open(&loc(&home)).unwrap();
        let state = store.db(&db, 2, |conn| {
            conn.query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))
        });
        assert!(matches!(state, DbState::Open(2)));
    };
    probe();
    drop(open(&home, StoreOptions::default()));
    assert_eq!((version(&db), has_observations_table(&db)), (2, true));
    assert_eq!(rows(&db), before);
    assert_eq!((version(&backup(&home)), rows(&backup(&home))), (1, before));
    probe();
    assert_eq!(roots(&home)[0].runs.len(), 2);
}

#[test]
fn purge_removes_the_temporary_copy_of_a_killed_backup() {
    let home = tempfile::tempdir().unwrap();
    v1(home.path());
    // The names that a kill during the backup leaves, and one that is not of this program.
    let tmp = format!("history.sqlite.bak-v1.tmp-{}", "0a".repeat(8));
    let left = [tmp.clone(), format!("{tmp}-journal")]
        .map(|name| history_db(home.path()).with_file_name(name));
    let theirs = history_db(home.path()).with_file_name("history.sqlite.bak-v1.tmp-0a");
    for file in left.iter().chain([&theirs]) {
        std::fs::write(file, "partial").unwrap();
    }
    let (id, _) = root();
    purge::apply(&purge::plan(&loc(home.path()), PurgeScope::Root(&id)).unwrap()).unwrap();
    for file in &left {
        assert!(!file.exists(), "{}", file.display());
    }
    assert!(!history_db(home.path()).exists());
    assert!(theirs.exists());
}

#[test]
fn a_store_that_a_newer_build_stamps_after_the_open_takes_no_write() {
    let home = tempfile::tempdir().unwrap();
    v1(home.path());
    let history = open(home.path(), StoreOptions::default());
    history.record_observations(&[observation("o1")]).unwrap();
    let db = history_db(home.path());
    Connection::open(&db)
        .unwrap()
        .execute_batch("PRAGMA user_version = 3")
        .unwrap();
    let files = || {
        [db.clone(), db.with_file_name("history.sqlite-wal")]
            .map(|file| blake3::hash(&std::fs::read(file).unwrap()))
    };
    let (before, held) = (rows(&db), files());
    for written in [
        history.record_run(manifest("r3", vec![])),
        history.record_task_start(task_start()).map(drop),
        history.record_observations(&[observation("o2")]),
    ] {
        let err = written.unwrap_err();
        assert_eq!(
            (err.code(), err.reason()),
            ("store_error", Some("schema_newer")),
            "{err}"
        );
    }
    assert_eq!(rows(&db), before);
    assert_eq!(history.observations().unwrap().len(), 1);
    drop(history);
    assert_eq!(files(), held);
}

#[test]
fn a_newer_stamp_before_the_writes_of_an_open_is_refused_too() {
    // A list that goes one step further stands for a newer build between the open and its writes.
    let mut further = MIGRATIONS.to_vec();
    further.push(Migration {
        version: 3,
        statements: &[],
    });
    let home = tempfile::tempdir().unwrap();
    let (id, path) = root();
    let err = Store::open_with(&loc(home.path()), migrated(further))
        .unwrap()
        .history(&id, "m", &path)
        .err()
        .unwrap();
    assert_eq!(err.reason(), Some("schema_newer"), "{err}");
    let meta: i64 = Connection::open(history_db(home.path()))
        .unwrap()
        .query_row("SELECT count(*) FROM meta", [], |r| r.get(0))
        .unwrap();
    assert_eq!(meta, 0);
}
