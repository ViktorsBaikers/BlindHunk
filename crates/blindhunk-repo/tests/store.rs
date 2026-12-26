use blindhunk_repo::classify::Class;
use blindhunk_repo::identity::root_id;
use blindhunk_repo::store::fingerprint::env_fingerprint;
use blindhunk_repo::store::readonly::ReadOnlyStore;
use blindhunk_repo::store::{
    Location, RunManifest, Store, StoreError, StoreOptions, TaskEntry, TaskStart,
};
use rusqlite::Connection;
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const SECRETS: [&str; 4] = [
    "tok-s3-9f1c2a7b",
    "key-s4-5d8e0b43",
    "pw-s5-1a6c7e90",
    "plain-s6-c3b2a1d0",
];

fn loc(home: &Path) -> Location {
    Location {
        data: home.join("data"),
        cache: home.join("cache"),
    }
}

fn root(name: &str) -> (String, PathBuf) {
    let path = PathBuf::from("/work").join(name);
    (root_id(&path), path)
}

fn manifest(run_id: &str) -> RunManifest {
    RunManifest {
        run_id: run_id.into(),
        worktree_id: "BH-WT-0123456789abcdef".into(),
        session: "s1".into(),
        command: "demo".into(),
        started_at: "2026-12-21T00:00:00Z".into(),
        argv: vec![
            "demo".into(),
            "--token".into(),
            SECRETS[0].into(),
            format!("--api-key={}", SECRETS[1]),
            "--url".into(),
            format!("https://user:{}@h/p", SECRETS[2]),
        ],
        env: vec![
            ("API_TOKEN".into(), SECRETS[2].into()),
            ("PLAIN".into(), SECRETS[3].into()),
        ],
        components: vec![],
    }
}

fn history_db(home: &Path, id: &str) -> PathBuf {
    home.join("data/roots").join(id).join("history.sqlite")
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            files_under(&p, out);
        }
        out.push(p);
    }
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
    let map: HashMap<String, OsString> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), OsString::from(v)))
        .collect();
    move |k| map.get(k).cloned()
}

#[cfg(target_os = "linux")]
#[test]
fn store_location_honors_blindhunk_home_and_xdg() {
    let l = Location::from_vars(vars(&[
        ("BLINDHUNK_HOME", "/h"),
        ("XDG_DATA_HOME", "/x/d"),
        ("HOME", "/home/u"),
    ]))
    .unwrap();
    assert_eq!(
        (l.data, l.cache),
        (PathBuf::from("/h/data"), PathBuf::from("/h/cache"))
    );
    let l = Location::from_vars(vars(&[
        ("XDG_DATA_HOME", "/x/d"),
        ("XDG_CACHE_HOME", "/x/c"),
        ("HOME", "/home/u"),
    ]))
    .unwrap();
    assert_eq!(
        (l.data, l.cache),
        (
            PathBuf::from("/x/d/blindhunk"),
            PathBuf::from("/x/c/blindhunk")
        )
    );
    let l = Location::from_vars(vars(&[("HOME", "/home/u")])).unwrap();
    assert_eq!(
        (l.data, l.cache),
        (
            PathBuf::from("/home/u/.local/share/blindhunk"),
            PathBuf::from("/home/u/.cache/blindhunk")
        )
    );
    let l = Location::from_vars(vars(&[
        ("XDG_DATA_HOME", "rel/d"),
        ("XDG_CACHE_HOME", ""),
        ("HOME", "/home/u"),
    ]))
    .unwrap();
    assert_eq!(l.data, PathBuf::from("/home/u/.local/share/blindhunk"));
    assert_eq!(l.cache, PathBuf::from("/home/u/.cache/blindhunk"));
    assert!(Location::from_vars(vars(&[])).is_err());
}

#[test]
fn relative_blindhunk_home_is_store_error() {
    let err =
        Location::from_vars(vars(&[("BLINDHUNK_HOME", "rel/home"), ("HOME", "/h")])).unwrap_err();
    assert_eq!(err.code(), "store_error");
    assert!(err.to_string().contains("rel/home"), "{err}");
}

#[test]
fn store_permissions_owner_only() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::open(&loc(home.path())).unwrap();
    let (id, path) = root("a");
    let hist = store.history(&id, "a", &path).unwrap();
    hist.record_run(manifest("r1")).unwrap();
    let cache = store.cache_db(&id, "a", &path).unwrap();
    cache
        .execute("INSERT INTO meta(key, value) VALUES ('k', 'v')", [])
        .unwrap();
    let mut all = Vec::new();
    files_under(home.path(), &mut all);
    let names: Vec<String> = all
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    for n in [
        ".blindhunk-store",
        "key",
        "history.sqlite",
        "history.sqlite-wal",
        "history.sqlite-shm",
        "cache.sqlite",
        "cache.sqlite-wal",
        "cache.sqlite-shm",
    ] {
        assert!(names.iter().any(|x| x == n), "missing {n}: {names:?}");
    }
    assert!(!names.iter().any(|n| n.contains(".bak")), "{names:?}");
    for p in &all {
        let want = if p.is_dir() { 0o700 } else { 0o600 };
        assert_eq!(mode(p), want, "{}", p.display());
    }
    assert_eq!(
        std::fs::read(home.path().join("data/key")).unwrap().len(),
        32
    );
}

#[test]
fn a_link_or_another_type_at_a_store_file_is_refused_before_anything_changes() {
    let chmod = |p: &Path, m| std::fs::set_permissions(p, PermissionsExt::from_mode(m)).unwrap();
    let marker: &[u8] = b"blindhunk-store v1\n";
    for (name, content) in [
        ("data/key", &[7; 32][..]),
        ("data/.blindhunk-store", marker),
        ("cache/.blindhunk-store", marker),
    ] {
        let home = tempfile::tempdir().unwrap();
        drop(Store::open(&loc(home.path())).unwrap());
        let at = home.path().join(name);
        let outside = home.path().join("outside");
        std::fs::write(&outside, content).unwrap();
        chmod(&outside, 0o644);
        // An open that changes anything tightens this again.
        chmod(&home.path().join("data"), 0o755);
        let refused = |what: &str, way: &str| {
            let e = Store::open(&loc(home.path())).err().expect(name);
            assert_eq!(e.code(), "store_error");
            let want = format!("{} is {what}; {way}", at.display());
            assert_eq!(e.to_string(), want);
            assert_eq!(mode(&home.path().join("data")), 0o755, "{name}");
        };
        std::fs::remove_file(&at).unwrap();
        std::os::unix::fs::symlink(&outside, &at).unwrap();
        // A new key would make the cached results useless, so the old one is brought back.
        let way = if name == "data/key" {
            "replace the link with the file that it leads to"
        } else {
            "move it aside"
        };
        refused("a symlink", way);
        assert_eq!(std::fs::read(&outside).unwrap(), content);
        assert_eq!(mode(&outside), 0o644, "{name}");
        std::fs::remove_file(&outside).unwrap();
        refused("a symlink", "move it aside");
        assert!(!outside.exists(), "{name}");
        std::fs::remove_file(&at).unwrap();
        std::fs::create_dir(&at).unwrap();
        refused("not a regular file", "move it aside");
    }
}

#[test]
fn entries_goes_on_past_what_it_cannot_examine() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::open(&loc(home.path())).unwrap();
    let (id, path) = root("a");
    drop(store.history(&id, "a", &path).unwrap());
    drop(store.cache_db(&id, "a", &path).unwrap());
    let closed = home.path().join("data/roots").join(&id);
    let chmod = |m| std::fs::set_permissions(&closed, PermissionsExt::from_mode(m)).unwrap();
    let read = ReadOnlyStore::open(&loc(home.path())).unwrap();
    chmod(0o000);
    let all = read.entries();
    let failed = read.files();
    chmod(0o700);
    let unread: Vec<&Path> = all.unread.iter().map(|(p, _)| p.as_path()).collect();
    assert_eq!(unread, [closed.as_path()]);
    // What stands after it is listed all the same.
    for beside in ["data/key", "cache/.blindhunk-store"] {
        let at = home.path().join(beside);
        assert!(all.files.iter().any(|file| file.path == at), "{beside}");
    }
    let cache = home
        .path()
        .join("cache/roots")
        .join(&id)
        .join("cache.sqlite");
    assert!(all.files.iter().any(|file| file.path == cache));
    assert_eq!(failed.unwrap_err().to_string(), all.unread[0].1.to_string());
}

#[test]
fn store_keyed_by_root_id_separates_cache_and_history() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::open(&loc(home.path())).unwrap();
    let (a, pa) = root("a");
    let (b, pb) = root("b");
    drop(store.history(&a, "alias-a", &pa).unwrap());
    drop(store.history(&b, "alias-b", &pb).unwrap());
    drop(store.cache_db(&a, "alias-a", &pa).unwrap());
    let h = history_db(home.path(), &a);
    let c = home
        .path()
        .join("cache/roots")
        .join(&a)
        .join("cache.sqlite");
    assert!(h.exists() && c.exists());
    assert!(history_db(home.path(), &b).exists());
    assert!(!home.path().join("cache/roots").join(&b).exists());
    assert!(
        !home
            .path()
            .join("data/roots")
            .join(&a)
            .join("cache.sqlite")
            .exists()
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("data/.blindhunk-store")).unwrap(),
        "blindhunk-store v1\n"
    );
    for db in [&h, &c] {
        let conn = Connection::open(db).unwrap();
        let meta = |k: &str| -> String {
            conn.query_row("SELECT value FROM meta WHERE key = ?1", [k], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(meta("root_id"), a);
        assert_eq!(meta("root_alias"), "alias-a");
        assert_eq!(meta("root_path"), "/work/a");
    }
    let conn = Connection::open(&c).unwrap();
    for t in ["entries", "quarantine"] {
        conn.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    }
    let err = store.history("../evil", "x", &pa).err().unwrap();
    assert_eq!(err.code(), "store_error");
}

fn version(db: &Path) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

fn populate(home: &Path) -> (String, PathBuf) {
    let store = Store::open(&loc(home)).unwrap();
    let (id, path) = root("m");
    let h = store.history(&id, "m", &path).unwrap();
    h.record_run(manifest("r1")).unwrap();
    h.record_run(manifest("r2")).unwrap();
    (id, path)
}

#[cfg(feature = "test-hooks")]
mod hooks {
    use super::*;

    fn db_state(db: &Path) -> (String, String) {
        let conn = Connection::open(db).unwrap();
        let mut schema = blake3::Hasher::new();
        let mut stmt = conn
            .prepare("SELECT type, name, sql FROM sqlite_master ORDER BY name")
            .unwrap();
        let rows = stmt
            .query_map([], |r| {
                Ok(format!(
                    "{:?}|{:?}|{:?}",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?
                ))
            })
            .unwrap();
        for r in rows {
            schema.update(r.unwrap().as_bytes());
        }
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mut dump = String::new();
        for t in tables {
            let mut stmt = conn
                .prepare(&format!("SELECT * FROM \"{t}\" ORDER BY rowid"))
                .unwrap();
            let n = stmt.column_count();
            let mut rows = stmt.query([]).unwrap();
            while let Some(r) = rows.next().unwrap() {
                dump.push_str(&t);
                for i in 0..n {
                    dump.push_str(&format!(
                        "|{:?}",
                        r.get::<_, rusqlite::types::Value>(i).unwrap()
                    ));
                }
                dump.push('\n');
            }
        }
        (schema.finalize().to_hex().to_string(), dump)
    }
    use blindhunk_repo::store::migrate::{MIGRATIONS, Migration};

    const V2_OK: Migration = Migration {
        version: 2,
        statements: &[
            "CREATE TABLE extra (a INTEGER)",
            "INSERT INTO extra VALUES (7)",
        ],
    };
    const V2_FAIL: Migration = Migration {
        version: 2,
        statements: &[
            "INSERT INTO runs(run_id, worktree_id, session, command, started_at, manifest) \
             VALUES ('x', 'w', 's', 'c', 't', '{}')",
            "CREATE TABLE extra (a INTEGER)",
            "INSERT INTO no_such_table VALUES (1)",
        ],
    };

    fn opts(migrations: Vec<Migration>) -> StoreOptions {
        StoreOptions {
            migrations: Some(migrations),
            ..StoreOptions::default()
        }
    }

    /// The store opened by the version before the injected step.
    fn open_v1(home: &Path) -> Store {
        Store::open_with(&loc(home), opts(MIGRATIONS[..1].to_vec())).unwrap()
    }

    /// The shared `populate`, at v1.
    fn populate(home: &Path) -> (String, PathBuf) {
        let store = open_v1(home);
        let (id, path) = root("m");
        let h = store.history(&id, "m", &path).unwrap();
        h.record_run(manifest("r1")).unwrap();
        h.record_run(manifest("r2")).unwrap();
        (id, path)
    }

    #[test]
    fn migration_writes_backup_and_runs_in_one_transaction() {
        let home = tempfile::tempdir().unwrap();
        let (id, path) = populate(home.path());
        let db = history_db(home.path(), &id);
        assert_eq!(version(&db), 1);
        let before = db_state(&db);
        let store =
            Store::open_with(&loc(home.path()), opts(vec![MIGRATIONS[0].clone(), V2_OK])).unwrap();
        drop(store.history(&id, "m", &path).unwrap());
        assert_eq!(version(&db), 2);
        let bak = db.with_file_name("history.sqlite.bak-v1");
        assert_eq!(version(&bak), 1);
        assert_eq!(mode(&bak), 0o600);
        assert_eq!(db_state(&bak), before);
        let conn = Connection::open(&db).unwrap();
        let n: i64 = conn
            .query_row("SELECT a FROM extra", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 7);
        let stray: Vec<String> = std::fs::read_dir(db.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("history.sqlite.bak-v1.tmp-"))
            .collect();
        assert!(stray.is_empty(), "{stray:?}");
    }

    #[test]
    fn migration_failure_leaves_original_intact_and_usable() {
        let home = tempfile::tempdir().unwrap();
        let (id, path) = populate(home.path());
        let db = history_db(home.path(), &id);
        let before = db_state(&db);
        let store = Store::open_with(
            &loc(home.path()),
            opts(vec![MIGRATIONS[0].clone(), V2_FAIL]),
        )
        .unwrap();
        let err = store.history(&id, "m", &path).err().unwrap();
        assert_eq!(err.code(), "store_error");
        assert!(err.to_string().contains("history.sqlite.bak-v1"), "{err}");
        assert_eq!(version(&db), 1);
        assert_eq!(db_state(&db), before);
        assert_eq!(integrity(&db), "ok");
        assert!(db.with_file_name("history.sqlite.bak-v1").exists());
        let store = Store::open(&loc(home.path())).unwrap();
        store
            .history(&id, "m", &path)
            .unwrap()
            .record_run(manifest("r3"))
            .unwrap();
    }

    #[test]
    #[ignore = "re-executed by concurrent_migrating_opens_keep_a_v1_backup"]
    fn migrate_helper() {
        let (Some(home), Some(go)) = (
            std::env::var_os("BH_MIG_HOME"),
            std::env::var_os("BH_MIG_GO"),
        ) else {
            return;
        };
        let ready = Path::new(&home).join(format!("ready-{}", std::process::id()));
        std::fs::write(ready, b"1").unwrap();
        while !Path::new(&go).exists() {}
        let (id, path) = root("m");
        let store = Store::open_with(
            &loc(Path::new(&home)),
            opts(vec![MIGRATIONS[0].clone(), V2_OK]),
        )
        .unwrap();
        drop(store.history(&id, "m", &path).unwrap());
    }

    struct Children(Vec<Child>);

    impl Drop for Children {
        fn drop(&mut self) {
            for c in &mut self.0 {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    #[test]
    fn concurrent_migrating_opens_keep_a_v1_backup() {
        for round in 0..6 {
            let home = tempfile::tempdir().unwrap();
            let (id, path) = root("m");
            let store = open_v1(home.path());
            let hist = store.history(&id, "m", &path).unwrap();
            for i in 0..4 {
                let mut m = manifest(&format!("big{i}"));
                m.argv.push("x".repeat(1 << 20));
                hist.record_run(m).unwrap();
            }
            drop(hist);
            let go = home.path().join("go");
            let mut kids = Children(
                (0..3)
                    .map(|_| {
                        Command::new(std::env::current_exe().unwrap())
                            .args(["--exact", "hooks::migrate_helper", "--ignored"])
                            .env("BH_MIG_HOME", home.path())
                            .env("BH_MIG_GO", &go)
                            .spawn()
                            .unwrap()
                    })
                    .collect(),
            );
            let end = Instant::now() + Duration::from_secs(20);
            for c in &kids.0 {
                let ready = home.path().join(format!("ready-{}", c.id()));
                while !ready.exists() {
                    assert!(
                        Instant::now() < end,
                        "round {round}: a helper never got ready"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            // Released together, so the opens likely overlap; that the migrations did is not proven.
            std::fs::write(&go, b"1").unwrap();
            for c in &mut kids.0 {
                assert!(c.wait().unwrap().success(), "round {round}");
            }
            let db = history_db(home.path(), &id);
            let bak = db.with_file_name("history.sqlite.bak-v1");
            assert_eq!(version(&db), 2, "round {round}");
            assert_eq!(version(&bak), 1, "round {round}");
            assert_eq!(mode(&bak), 0o600);
            assert_eq!(integrity(&db), "ok");
            assert_eq!(run_count(&db), 4);
        }
    }
}

#[test]
fn newer_store_version_refused() {
    let home = tempfile::tempdir().unwrap();
    let (id, path) = populate(home.path());
    let db = history_db(home.path(), &id);
    Connection::open(&db)
        .unwrap()
        .pragma_update(None, "user_version", 99)
        .unwrap();
    let store = Store::open(&loc(home.path())).unwrap();
    let err = store.history(&id, "m", &path).err().unwrap();
    assert_eq!(err.code(), "store_error");
    assert!(err.to_string().contains("newer"), "{err}");
    assert_eq!(version(&db), 99);
}

#[test]
#[ignore = "re-executed by the two-process tests"]
fn lock_holder_helper() {
    let (Some(db), Some(ready), Some(release)) = (
        std::env::var_os("BH_LOCK_DB"),
        std::env::var_os("BH_LOCK_READY"),
        std::env::var_os("BH_LOCK_RELEASE"),
    ) else {
        return;
    };
    let conn = Connection::open(db).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn.execute_batch(
        "BEGIN IMMEDIATE; INSERT INTO runs(run_id, worktree_id, session, command, started_at, \
         manifest) VALUES ('helper', 'w', 's', 'c', 't', '{}')",
    )
    .unwrap();
    std::fs::write(ready, b"1").unwrap();
    let start = Instant::now();
    while !Path::new(&release).exists() {
        assert!(start.elapsed() < Duration::from_secs(60), "never released");
        std::thread::sleep(Duration::from_millis(5));
    }
    conn.execute_batch("COMMIT").unwrap();
}

/// Lock-holder child; killed on drop so a failing parent never leaks it.
struct Holder {
    child: Child,
    release: PathBuf,
}

impl Holder {
    fn spawn(db: &Path, dir: &Path) -> Self {
        let (ready, release) = (dir.join("ready"), dir.join("release"));
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lock_holder_helper", "--ignored"])
            .env("BH_LOCK_DB", db)
            .env("BH_LOCK_READY", &ready)
            .env("BH_LOCK_RELEASE", &release)
            .spawn()
            .unwrap();
        let holder = Self { child, release };
        let start = Instant::now();
        while !ready.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "holder never locked"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        holder
    }

    fn release_and_wait(&mut self) {
        std::fs::write(&self.release, b"1").unwrap();
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn integrity(db: &Path) -> String {
    Connection::open(db)
        .unwrap()
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap()
}

fn run_count(db: &Path) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row("SELECT count(*) FROM runs", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn concurrent_process_open_waits_and_never_corrupts() {
    let home = tempfile::tempdir().unwrap();
    let (id, path) = populate(home.path());
    let db = history_db(home.path(), &id);
    let mut holder = Holder::spawn(&db, home.path());
    let store = Store::open(&loc(home.path())).unwrap();
    let hist = store.history(&id, "m", &path).unwrap();
    let release = holder.release.clone();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        std::fs::write(release, b"1").unwrap();
    });
    hist.record_run(manifest("r3")).unwrap();
    releaser.join().unwrap();
    holder.release_and_wait();
    assert_eq!(integrity(&db), "ok");
    assert_eq!(run_count(&db), 4);
}

#[test]
#[allow(
    clippy::needless_update,
    reason = "the update keeps this building when `StoreOptions` gains a field"
)]
fn busy_past_timeout_is_store_busy() {
    let home = tempfile::tempdir().unwrap();
    let (id, path) = populate(home.path());
    let db = history_db(home.path(), &id);
    let mut holder = Holder::spawn(&db, home.path());
    let store = Store::open_with(
        &loc(home.path()),
        StoreOptions {
            busy_timeout: Duration::from_millis(150),
            ..StoreOptions::default()
        },
    )
    .unwrap();
    let hist = store.history(&id, "m", &path).unwrap();
    let err = hist.record_run(manifest("r3")).unwrap_err();
    assert!(matches!(err, StoreError::Busy(_)), "{err:?}");
    assert_eq!(err.code(), "store_busy");
    holder.release_and_wait();
    assert_eq!(integrity(&db), "ok");
    assert_eq!(run_count(&db), 3);
}

/// Files under `dir` whose bytes contain `needle`.
fn files_containing(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut all = Vec::new();
    files_under(dir, &mut all);
    all.into_iter()
        .filter(|p| p.is_file())
        .filter(|p| {
            std::fs::read(p)
                .unwrap()
                .windows(needle.len())
                .any(|w| w == needle.as_bytes())
        })
        .collect()
}

#[test]
fn components_and_command_are_redacted_before_write() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::open(&loc(home.path())).unwrap();
    let (id, path) = root("c");
    let hist = store.history(&id, "c", &path).unwrap();
    let mut m = manifest("r1");
    m.command = "demo https://cmd:cmd-pw-4417@h".into();
    m.components = vec![serde_json::json!({
        "url": "https://u:comp-pw-9021@h",
        "nested": [{"a": "x https://u2:comp-pw-5530@h2/p", "n": 3}],
    })];
    hist.record_run(m).unwrap();
    let stored: (String, String) = Connection::open(history_db(home.path(), &id))
        .unwrap()
        .query_row(
            "SELECT command, manifest FROM runs WHERE run_id = 'r1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored.0, "demo https://[REDACTED]@h");
    let v: Value = serde_json::from_str(&stored.1).unwrap();
    assert_eq!(
        v["components"],
        serde_json::json!([{
            "url": "https://[REDACTED]@h",
            "nested": [{"a": "x https://[REDACTED]@h2/p", "n": 3}],
        }])
    );
    // Controls: the scan reaches stored bytes (DB/WAL) and detects a planted secret.
    assert!(!files_containing(home.path(), "BH-WT-0123456789abcdef").is_empty());
    std::fs::write(home.path().join("planted"), b"xx comp-pw-9021 xx").unwrap();
    assert_eq!(files_containing(home.path(), "comp-pw-9021").len(), 1);
    std::fs::remove_file(home.path().join("planted")).unwrap();
    for secret in ["cmd-pw-4417", "comp-pw-9021", "comp-pw-5530"] {
        assert!(files_containing(home.path(), secret).is_empty(), "{secret}");
    }
}

#[test]
fn key_is_stable_across_opens() {
    let home = tempfile::tempdir().unwrap();
    let first = Store::open(&loc(home.path())).unwrap();
    let bytes = std::fs::read(home.path().join("data/key")).unwrap();
    let second = Store::open(&loc(home.path())).unwrap();
    assert_eq!(first.key(), second.key());
    assert_eq!(&first.key()[..], &bytes[..]);
    assert_ne!(bytes, vec![0u8; 32]);
    assert_eq!(std::fs::read(home.path().join("data/key")).unwrap(), bytes);
}

#[test]
fn looser_existing_files_are_tightened() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let l = loc(home.path());
    let (id, path) = root("p");
    let dir = home.path().join("data/roots").join(&id);
    std::fs::create_dir_all(&dir).unwrap();
    let loose = [
        (home.path().join("data/key"), vec![7u8; 32]),
        (
            home.path().join("data/.blindhunk-store"),
            b"blindhunk-store v1\n".to_vec(),
        ),
        (dir.join("history.sqlite"), Vec::new()),
    ];
    for (p, content) in &loose {
        std::fs::write(p, content).unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let store = Store::open(&l).unwrap();
    drop(store.history(&id, "p", &path).unwrap());
    for (p, _) in &loose {
        assert_eq!(mode(p), 0o600, "{}", p.display());
    }
    assert_eq!(store.key(), &[7u8; 32]);
}

#[test]
fn root_id_validation_applies_to_history_and_cache() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::open(&loc(home.path())).unwrap();
    for bad in [
        "../evil",
        "BH-ROOT-0123456789abcde",
        "BH-ROOT-0123456789abcdef0",
        "BH-ROOT-0123456789ABCDEF",
        "BH-WT-0123456789abcdef",
    ] {
        let h = store.history(bad, "x", Path::new("/w")).err().unwrap();
        let c = store.cache_db(bad, "x", Path::new("/w")).err().unwrap();
        assert_eq!(
            (h.code(), c.code()),
            ("store_error", "store_error"),
            "{bad}"
        );
    }
}

#[test]
fn history_redacts_argv_and_hashes_env_before_write() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::open(&loc(home.path())).unwrap();
    let (id, path) = root("r");
    let hist = store.history(&id, "r", &path).unwrap();
    let m = manifest("r1");
    let env = m.env.clone();
    hist.record_run(m).unwrap();
    let stored: String = Connection::open(history_db(home.path(), &id))
        .unwrap()
        .query_row("SELECT manifest FROM runs WHERE run_id = 'r1'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let v: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(
        v["argv"],
        serde_json::json!([
            "demo",
            "--token",
            "[REDACTED]",
            "--api-key=[REDACTED]",
            "--url",
            "https://[REDACTED]@h/p"
        ])
    );
    let key: [u8; 32] = std::fs::read(home.path().join("data/key"))
        .unwrap()
        .try_into()
        .unwrap();
    let want = env_fingerprint(&key, &env);
    assert_eq!(v["env"], serde_json::to_value(&want.entries).unwrap());
    let names: Vec<&str> = v["env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["API_TOKEN", "PLAIN"]);
    for e in v["env"].as_array().unwrap() {
        assert_eq!(e["hash"].as_str().unwrap().len(), 64);
        assert!(e.get("value").is_none());
    }
    let scan = |dir: &Path| {
        for secret in SECRETS {
            assert!(files_containing(dir, secret).is_empty(), "{secret}");
        }
    };
    scan(home.path());
    drop(hist);
    scan(home.path());
}

#[test]
fn task_start_record_stores_digests_only() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::open(&loc(home.path())).unwrap();
    let (id, path) = root("t");
    let hist = store.history(&id, "t", &path).unwrap();
    let ts = TaskStart {
        worktree_id: "BH-WT-0123456789abcdef".into(),
        captured_at: "2026-12-21T00:00:00Z".into(),
        classification_version: "v1".into(),
        entries: vec![
            TaskEntry {
                path: ".env".into(),
                mode: "100644".into(),
                digest: Some("a".repeat(64)),
                incomplete: None,
                class: Class::Environment,
                lfs: false,
                generated: false,
            },
            TaskEntry {
                path: "big.bin".into(),
                mode: "100644".into(),
                digest: None,
                incomplete: Some("too_large".into()),
                class: Class::Unknown,
                lfs: false,
                generated: false,
            },
        ],
    };
    let first = hist.record_task_start(ts.clone()).unwrap();
    let second = hist.record_task_start(ts.clone()).unwrap();
    assert_ne!(first, second);
    let ok = |s: &str| {
        s.len() == 24
            && s.starts_with("BH-TASK-")
            && s[8..]
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    assert!(ok(&first) && ok(&second), "{first} {second}");
    assert_eq!(hist.load_task_start(&first).unwrap(), Some(ts.clone()));
    assert_eq!(
        hist.load_task_start("BH-TASK-0000000000000000").unwrap(),
        None
    );
    assert_eq!(
        hist.recent_task_start_ids(&ts.worktree_id, 10).unwrap(),
        [second.clone(), first.clone()]
    );
    let entries: String = Connection::open(history_db(home.path(), &id))
        .unwrap()
        .query_row(
            "SELECT entries FROM task_starts WHERE task_start_id = ?1",
            [&first],
            |r| r.get(0),
        )
        .unwrap();
    let v: Value = serde_json::from_str(&entries).unwrap();
    for e in v.as_array().unwrap() {
        let mut keys: Vec<&String> = e.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["class", "digest", "incomplete", "mode", "path"]);
    }
}
