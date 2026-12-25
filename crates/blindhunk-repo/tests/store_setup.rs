#![cfg(unix)]
//! The read-only store open, the setup database and the install lock.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use blindhunk_repo::store::readonly::{DbState, ReadOnlyStore};
use blindhunk_repo::store::setup::{FileRow, SETUP_MIGRATIONS, SetupScope, TxnKind, TxnState};
use blindhunk_repo::store::{Location, Store, StoreError};
use rusqlite::Connection;

const ROOT: &str = "BH-ROOT-0123456789abcdef";
const OTHER: &str = "BH-ROOT-fedcba9876543210";

fn latest() -> u32 {
    SETUP_MIGRATIONS.last().unwrap().version
}

struct World {
    tmp: tempfile::TempDir,
    at: Location,
}

impl World {
    fn new() -> Self {
        Self::below("")
    }

    /// The store directories below `<tmp>/<name>`.
    fn below(name: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(name);
        fs::create_dir_all(&home).unwrap();
        let at = Location {
            data: home.join("data"),
            cache: home.join("cache"),
        };
        Self { tmp, at }
    }

    fn store(&self) -> Store {
        Store::open(&self.at).unwrap()
    }

    fn read(&self) -> ReadOnlyStore {
        ReadOnlyStore::open(&self.at).unwrap()
    }

    fn root_db(&self, root: &str) -> PathBuf {
        self.at.data.join("roots").join(root).join("setup.sqlite")
    }
}

fn side(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Every entry below `dir`: mode with type bits, and the bytes or link text. Symlinks are not followed.
fn snapshot(dir: &Path) -> BTreeMap<String, (u32, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, (u32, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let body = if meta.is_file() {
                fs::read(&path).unwrap()
            } else if meta.is_symlink() {
                fs::read_link(&path)
                    .unwrap()
                    .into_os_string()
                    .into_encoded_bytes()
            } else {
                Vec::new()
            };
            let rel = path.strip_prefix(root).unwrap().display().to_string();
            out.insert(rel, (meta.mode(), body));
            if meta.is_dir() {
                walk(root, &path, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// `snapshot` with the `-shm` bytes blanked: a reader may move its read marks.
fn without_shm_bytes(dir: &Path) -> BTreeMap<String, (u32, Vec<u8>)> {
    let mut all = snapshot(dir);
    for (name, (_, body)) in &mut all {
        if name.ends_with("-shm") {
            body.clear();
        }
    }
    all
}

fn listing(all: &BTreeMap<String, (u32, Vec<u8>)>) -> String {
    all.iter()
        .map(|(name, (mode, body))| format!("{mode:o} {:>6} {name}\n", body.len()))
        .collect()
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn rows() -> Vec<FileRow> {
    vec![
        FileRow {
            adapter: "agents-md".into(),
            adapter_version: 1,
            block: "main".into(),
            path: "AGENTS.md".into(),
            mode: 0o100_640,
            pre_digest: Some("a".repeat(64)),
            post_digest: Some("b".repeat(64)),
            prev_region: Some(b"\r\n\0\xff old".to_vec()),
            new_region: Some(b"\n<!-- new -->\r\n".to_vec()),
            created: false,
            temp: Some(".AGENTS.md.bh-tmp-0011223344556677".into()),
        },
        FileRow {
            adapter: "fixture-json".into(),
            adapter_version: 2,
            block: String::new(),
            path: ".fixturehost/blindhunk.json".into(),
            mode: 0o644,
            pre_digest: None,
            post_digest: None,
            prev_region: None,
            new_region: Some(Vec::new()),
            created: true,
            temp: None,
        },
    ]
}

/// The state of the database, read through a view and through `db` itself.
fn state(w: &World, root: &str) -> DbState {
    let read = w.read();
    let db = read.db(&w.root_db(root), latest(), |_| Ok(()));
    let view = read.setup(SetupScope::Project(root)).expect("a view");
    assert_eq!(
        format!("{:?}", std::mem::discriminant(&view.state())),
        format!("{:?}", std::mem::discriminant(&db))
    );
    db
}

/// A view that cannot read fails every query with a `store_error` holding `needles`. The advice to
/// retry is given only where a retry can help.
fn assert_refused(w: &World, root: &str, needles: &[&str]) {
    let retry = needles.contains(&"wal_without_shm");
    let view = w.read().setup(SetupScope::Project(root)).expect("a view");
    let errors = [
        view.approval("x").map(drop).unwrap_err(),
        view.pending().map(drop).unwrap_err(),
        view.transactions().map(drop).unwrap_err(),
        view.files("x").map(drop).unwrap_err(),
    ];
    for error in errors {
        assert_eq!(error.code(), "store_error", "{error}");
        let text = error.to_string();
        for needle in needles.iter().chain(&["setup.sqlite"]) {
            assert!(text.contains(needle), "{needle}: {text}");
        }
        assert_eq!(
            text.contains("close other blindhunk processes"),
            retry,
            "{text}"
        );
    }
}

#[test]
fn read_only_open_of_absent_store_creates_nothing() {
    let w = World::new();
    let read = w.read();
    assert!(!read.exists());
    assert_eq!(read.files().unwrap(), []);
    assert!(read.unmarked().is_empty());
    assert!(read.setup(SetupScope::Project(ROOT)).is_none());
    assert!(read.setup(SetupScope::User).is_none());
    assert!(matches!(
        read.db(&w.at.data.join("user/setup.sqlite"), 1, |_| Ok(())),
        DbState::Absent
    ));
    assert_eq!(snapshot(w.tmp.path()).len(), 0);

    // A store without setup files has no view, and reading it adds none.
    let store = w.store();
    // What a root ID that climbs out of the store would reach.
    fs::create_dir(w.tmp.path().join("x")).unwrap();
    fs::write(w.tmp.path().join("x/setup.sqlite"), "theirs").unwrap();
    let before = snapshot(w.tmp.path());
    let read = w.read();
    assert!(read.exists());
    assert!(read.setup(SetupScope::Project(ROOT)).is_none());
    assert!(read.setup(SetupScope::User).is_none());
    assert!(read.setup(SetupScope::Project("../../x")).is_none());
    assert!(store.setup(SetupScope::Project("../../x")).is_err());
    assert_eq!(snapshot(w.tmp.path()), before);
}

#[test]
fn a_store_below_a_symlinked_directory_opens() {
    let mut w = World::below("real");
    let link = w.tmp.path().join("link");
    symlink(w.tmp.path().join("real"), &link).unwrap();
    w.at = Location {
        data: link.join("data"),
        cache: link.join("cache"),
    };
    let db = w.store().setup(SetupScope::Project(ROOT)).unwrap();
    db.approve("p", "d").unwrap();
    drop(db);
    assert!(matches!(state(&w, ROOT), DbState::Open(())));
    let view = w.read().setup(SetupScope::Project(ROOT)).unwrap();
    assert_eq!(view.approval("p").unwrap().unwrap().digest, "d");
}

#[test]
fn an_empty_setup_database_reads_empty() {
    let w = World::new();
    w.store().setup(SetupScope::Project(ROOT)).unwrap();
    fs::write(w.root_db(ROOT), "").unwrap();
    let view = w.read().setup(SetupScope::Project(ROOT)).unwrap();
    assert_eq!(view.approval("p").unwrap(), None);
    assert_eq!(view.pending().unwrap(), []);
    assert_eq!(view.transactions().unwrap(), []);
    assert_eq!(view.files("x").unwrap(), []);
}

#[test]
fn read_only_open_leaves_bytes_and_wal_shm_presence() {
    // Characters that a `file:` URI would read as its own.
    let w = World::below("h ?#%41&mode=rw é");
    let store = w.store();
    let db = store.setup(SetupScope::Project(ROOT)).unwrap();
    db.approve(".blindhunk.toml", "d1").unwrap();
    let txn = db.begin(TxnKind::Install, None, &rows()).unwrap();
    drop(db);
    let file = w.root_db(ROOT);
    let read_all = |want: &str| {
        let view = w.read().setup(SetupScope::Project(ROOT)).unwrap();
        assert!(matches!(view.state(), DbState::Open(_)));
        assert_eq!(
            view.approval(".blindhunk.toml").unwrap().unwrap().digest,
            want
        );
        assert_eq!(view.pending().unwrap().len(), 1);
        assert_eq!(view.transactions().unwrap().len(), 1);
        assert_eq!(view.files(&txn).unwrap(), rows());
        assert!(w.read().files().unwrap().iter().any(|f| f.path == file));
    };

    // Neither sidecar. Loose modes stay loose: nothing is tightened.
    assert!(!side(&file, "-wal").exists() && !side(&file, "-shm").exists());
    chmod(&file, 0o644);
    chmod(file.parent().unwrap(), 0o755);
    let before = snapshot(w.tmp.path());
    read_all("d1");
    assert_eq!(snapshot(w.tmp.path()), before);
    eprintln!("before:\n{}", listing(&before));
    eprintln!("after:\n{}", listing(&snapshot(w.tmp.path())));
    chmod(&file, 0o600);
    chmod(file.parent().unwrap(), 0o700);

    // Both sidecars, with a committed write that is still only in the `-wal`.
    let writer = store.setup(SetupScope::Project(ROOT)).unwrap();
    writer.approve(".blindhunk.toml", "d2").unwrap();
    assert!(side(&file, "-wal").exists() && side(&file, "-shm").exists());
    let before = without_shm_bytes(w.tmp.path());
    read_all("d2");
    assert_eq!(without_shm_bytes(w.tmp.path()), before);

    // Both sidecars left by a process that is gone.
    let copy = w.root_db(OTHER);
    fs::create_dir(copy.parent().unwrap()).unwrap();
    for suffix in ["", "-wal", "-shm"] {
        fs::copy(side(&file, suffix), side(&copy, suffix)).unwrap();
    }
    let before = without_shm_bytes(w.tmp.path());
    let view = w.read().setup(SetupScope::Project(OTHER)).unwrap();
    assert_eq!(
        view.approval(".blindhunk.toml").unwrap().unwrap().digest,
        "d2"
    );
    drop(view);
    assert_eq!(without_shm_bytes(w.tmp.path()), before);
}

#[test]
fn wal_without_shm_is_unverified() {
    let w = World::new();
    let store = w.store();
    let writer = store.setup(SetupScope::Project(ROOT)).unwrap();
    writer.approve("p", "d").unwrap();
    let copy = w.root_db(OTHER);
    fs::create_dir(copy.parent().unwrap()).unwrap();
    for suffix in ["", "-wal"] {
        fs::copy(side(&w.root_db(ROOT), suffix), side(&copy, suffix)).unwrap();
    }
    let before = snapshot(copy.parent().unwrap());
    assert!(matches!(
        state(&w, OTHER),
        DbState::Unverified {
            reason: "wal_without_shm"
        }
    ));
    assert_refused(&w, OTHER, &["wal_without_shm"]);
    assert_eq!(snapshot(copy.parent().unwrap()), before);

    // `-shm` alone opens the main file as it is, and no `-wal` appears.
    drop(writer);
    fs::remove_file(side(&copy, "-wal")).unwrap();
    fs::copy(w.root_db(ROOT), &copy).unwrap();
    fs::write(side(&copy, "-shm"), vec![0; 32768]).unwrap();
    let before = snapshot(copy.parent().unwrap());
    let view = w.read().setup(SetupScope::Project(OTHER)).unwrap();
    assert_eq!(view.approval("p").unwrap().unwrap().digest, "d");
    drop(view);
    assert_eq!(snapshot(copy.parent().unwrap()), before);
}

#[test]
fn corrupt_or_foreign_db_is_unverified() {
    let w = World::new();
    w.store().setup(SetupScope::Project(ROOT)).unwrap();
    let file = w.root_db(ROOT);
    let good = fs::read(&file).unwrap();
    let unreadable = |what: &str, cause: &str| {
        let before = snapshot(w.tmp.path());
        assert!(
            matches!(
                state(&w, ROOT),
                DbState::Unverified {
                    reason: "unreadable"
                }
            ),
            "{what}: {:?}",
            state(&w, ROOT)
        );
        let damaged = "the file is damaged or access to it is not permitted";
        assert_refused(&w, ROOT, &["unreadable", damaged, cause]);
        assert_eq!(snapshot(w.tmp.path()), before, "{what}");
    };

    fs::write(&file, [b'x'; 4096]).unwrap();
    unreadable("not SQLite", "file is not a database");
    let mut broken = good.clone();
    broken[100..4096].fill(0xa5);
    fs::write(&file, &broken).unwrap();
    unreadable("a damaged schema page", "malformed");
    // SQLite would delete the `-wal` of an empty database, even on a read-only open.
    fs::write(&file, "").unwrap();
    fs::write(side(&file, "-wal"), [1; 100]).unwrap();
    fs::write(side(&file, "-shm"), vec![0; 32768]).unwrap();
    unreadable("an empty database with sidecars", "disk I/O error");
    let view = w.read().setup(SetupScope::Project(ROOT)).expect("a view");
    let text = view.pending().unwrap_err().to_string();
    assert!(text.contains("-wal` aside and keep it"), "{text}");
    assert!(!text.contains("install repair"), "{text}");
    fs::remove_file(side(&file, "-wal")).unwrap();
    fs::remove_file(side(&file, "-shm")).unwrap();

    fs::remove_file(&file).unwrap();
    let elsewhere = w.tmp.path().join("elsewhere.sqlite");
    fs::write(&elsewhere, &good).unwrap();
    symlink(&elsewhere, &file).unwrap();
    unreadable("a symlink", "not a regular file");
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    unreadable("a directory", "not a regular file");
}

#[test]
fn newer_schema_reads_incompatible() {
    let w = World::new();
    let store = w.store();
    store.setup(SetupScope::Project(ROOT)).unwrap();
    let file = w.root_db(ROOT);
    let latest = latest();
    for newer in [latest + 1, 99] {
        Connection::open(&file)
            .unwrap()
            .pragma_update(None, "user_version", newer)
            .unwrap();
        let before = snapshot(w.tmp.path());
        assert!(matches!(
            state(&w, ROOT),
            DbState::Newer { found, latest: l } if found == newer && l == latest
        ));
        let schema = format!("schema v{newer}");
        assert_refused(&w, ROOT, &[&schema, "upgrade blindhunk"]);
        assert_eq!(snapshot(w.tmp.path()), before);
        let refused = store.setup(SetupScope::Project(ROOT)).map(drop);
        assert!(refused.unwrap_err().to_string().contains(&schema));
    }
}

#[test]
fn a_symlinked_roots_directory_gives_no_view() {
    let w = World::new();
    w.store().setup(SetupScope::Project(ROOT)).unwrap();
    assert!(w.read().setup(SetupScope::Project(ROOT)).is_some());
    let (roots, moved) = (w.at.data.join("roots"), w.tmp.path().join("moved"));
    fs::rename(&roots, &moved).unwrap();
    symlink(&moved, &roots).unwrap();
    assert!(w.read().setup(SetupScope::Project(ROOT)).is_none());
}

#[test]
fn journal_intent_is_durable_and_pending_listed() {
    let w = World::new();
    let store = w.store();
    let db = store.setup(SetupScope::Project(ROOT)).unwrap();
    assert_eq!(db.pending().unwrap(), []);
    let first = db.begin(TxnKind::Install, None, &rows()).unwrap();
    assert!(first.starts_with("BH-TXN-"), "{first}");

    let fresh = w.store().setup(SetupScope::Project(ROOT)).unwrap();
    let view = w.read().setup(SetupScope::Project(ROOT)).unwrap();
    for pending in [fresh.pending().unwrap(), view.pending().unwrap()] {
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, first);
        assert_eq!(pending[0].kind, TxnKind::Install);
        assert_eq!(pending[0].state, TxnState::Pending);
        assert_eq!(pending[0].rollback_of, None);
        assert!(pending[0].created_at > 1_700_000_000);
    }
    assert_eq!(fresh.files(&first).unwrap(), rows());
    assert_eq!(view.files(&first).unwrap(), rows());

    fresh.commit(&first).unwrap();
    assert_eq!(view.pending().unwrap(), []);
    // A finished transaction keeps its state.
    assert_eq!(db.abort(&first).unwrap_err().code(), "store_error");
    assert_eq!(db.commit(&first).unwrap_err().code(), "store_error");
    assert_eq!(db.commit("BH-TXN-none").unwrap_err().code(), "store_error");

    let kinds = [
        TxnKind::Update,
        TxnKind::Rollback,
        TxnKind::Repair,
        TxnKind::Uninstall,
    ];
    let mut ids = vec![first.clone()];
    for kind in kinds {
        let of = (kind == TxnKind::Rollback).then_some(first.as_str());
        let id = db.begin(kind, of, &[]).unwrap();
        db.abort(&id).unwrap();
        ids.push(id);
    }
    let all = view.transactions().unwrap();
    assert_eq!(all.iter().map(|t| t.id.clone()).collect::<Vec<_>>(), ids);
    assert_eq!(
        all.iter().map(|t| t.kind).collect::<Vec<_>>(),
        [&[TxnKind::Install][..], &kinds].concat()
    );
    assert_eq!(all[0].state, TxnState::Committed);
    assert!(all[1..].iter().all(|t| t.state == TxnState::Aborted));
    assert_eq!(all[2].rollback_of.as_deref(), Some(first.as_str()));
    assert_eq!(view.files(&ids[1]).unwrap(), []);
    let user = w.store().setup(SetupScope::User).unwrap();
    assert_eq!(user.transactions().unwrap(), []);

    // A purge that unlinked the database must not let a write vanish with it.
    fs::remove_file(w.root_db(ROOT)).unwrap();
    for error in [
        db.begin(TxnKind::Install, None, &rows()).map(drop),
        db.approve("p", "d"),
    ] {
        assert!(matches!(error, Err(StoreError::Busy(_))), "{error:?}");
    }
}

#[test]
fn second_install_lock_is_store_busy() {
    let w = World::new();
    let store = w.store();
    let guard = store.lock(SetupScope::Project(ROOT)).unwrap();
    for other in [&store, &w.store()] {
        let busy = other.lock(SetupScope::Project(ROOT)).map(drop).unwrap_err();
        assert!(matches!(busy, StoreError::Busy(_)), "{busy}");
        assert_eq!(busy.code(), "store_busy");
        assert!(busy.to_string().contains("install.lock"), "{busy}");
    }
    let _user = store.lock(SetupScope::User).unwrap();
    let _root = store.lock(SetupScope::Project(OTHER)).unwrap();
    drop(guard);
    store.lock(SetupScope::Project(ROOT)).unwrap();

    // A symlinked lock file or scope directory is refused and its target is not touched.
    let dir = w.root_db(ROOT).parent().unwrap().to_owned();
    let outside = w.tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    chmod(&outside, 0o755);
    fs::remove_file(dir.join("install.lock")).unwrap();
    symlink(outside.join("lock"), dir.join("install.lock")).unwrap();
    assert!(store.lock(SetupScope::Project(ROOT)).is_err());
    assert!(!outside.join("lock").exists());
    fs::remove_dir_all(&dir).unwrap();
    symlink(&outside, &dir).unwrap();
    assert!(store.lock(SetupScope::Project(ROOT)).is_err());
    assert!(store.setup(SetupScope::Project(ROOT)).is_err());
    assert_eq!(snapshot(&outside).len(), 0);
    assert_eq!(mode(&outside), 0o755);
    let roots = w.at.data.join("roots");
    fs::remove_dir_all(&roots).unwrap();
    symlink(&outside, &roots).unwrap();
    assert!(store.setup(SetupScope::Project(ROOT)).is_err());
    assert_eq!(snapshot(&outside).len(), 0);
}

#[test]
fn approvals_are_per_root_and_byte_exact() {
    let w = World::new();
    let store = w.store();
    let a = store.setup(SetupScope::Project(ROOT)).unwrap();
    let b = store.setup(SetupScope::Project(OTHER)).unwrap();
    let user = store.setup(SetupScope::User).unwrap();
    assert_eq!(a.approval(".blindhunk.toml").unwrap(), None);
    a.approve(".blindhunk.toml", "AbC").unwrap();
    let approval = a.approval(".blindhunk.toml").unwrap().unwrap();
    assert_eq!(
        (approval.path.as_str(), approval.digest.as_str()),
        (".blindhunk.toml", "AbC")
    );
    assert!(approval.approved_at > 1_700_000_000);
    for other in [&b, &user] {
        assert_eq!(other.approval(".blindhunk.toml").unwrap(), None);
    }
    for path in [
        ".Blindhunk.toml",
        ".blindhunk.toml/",
        "./.blindhunk.toml",
        "",
    ] {
        assert_eq!(a.approval(path).unwrap(), None, "{path:?}");
    }
    a.approve("é\n'; DROP TABLE approvals; --", "d2").unwrap();
    a.approve(".blindhunk.toml", "d3").unwrap();
    let view = w.read().setup(SetupScope::Project(ROOT)).unwrap();
    assert_eq!(
        view.approval(".blindhunk.toml").unwrap().unwrap().digest,
        "d3"
    );
    assert_eq!(
        view.approval("é\n'; DROP TABLE approvals; --")
            .unwrap()
            .unwrap()
            .digest,
        "d2"
    );
}

#[test]
fn setup_files_are_owner_only() {
    let w = World::new();
    let store = w.store();
    for (scope, dir) in [
        (
            SetupScope::Project(ROOT),
            w.at.data.join("roots").join(ROOT),
        ),
        (SetupScope::User, w.at.data.join("user")),
    ] {
        // Loose leftovers are tightened.
        fs::create_dir(&dir).unwrap();
        chmod(&dir, 0o755);
        fs::write(dir.join("install.lock"), "").unwrap();
        chmod(&dir.join("install.lock"), 0o644);
        let _lock = store.lock(scope).unwrap();
        let db = store.setup(scope).unwrap();
        db.approve("p", "d").unwrap();
        assert_eq!(mode(&dir), 0o700);
        for name in [
            "setup.sqlite",
            "setup.sqlite-wal",
            "setup.sqlite-shm",
            "install.lock",
        ] {
            assert_eq!(mode(&dir.join(name)), 0o600, "{name}");
        }
    }
}

#[test]
fn store_files_never_cover_deps_journal_links_or_unmarked_dirs() {
    let w = World::new();
    let store = w.store();
    let (data, cache) = (&w.at.data, &w.at.cache);
    store.history(ROOT, "app", w.tmp.path()).unwrap();
    store.cache_db(ROOT, "app", w.tmp.path()).unwrap();
    store.setup(SetupScope::Project(ROOT)).unwrap();
    store.setup(SetupScope::User).unwrap();
    drop(store.lock(SetupScope::Project(ROOT)).unwrap());
    drop(store.lock(SetupScope::User).unwrap());

    // None of these may be listed or changed.
    let outside = w.tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("setup.sqlite"), "theirs").unwrap();
    fs::create_dir_all(cache.join("deps/x")).unwrap();
    fs::write(cache.join("deps/x/lib"), "l").unwrap();
    chmod(&cache.join("deps"), 0o755);
    fs::create_dir(data.join("journal")).unwrap();
    fs::write(data.join("journal/entry"), "e").unwrap();
    fs::write(data.join("stray"), "s").unwrap();
    fs::write(data.join("user/stray"), "s").unwrap();
    fs::write(data.join("roots").join(ROOT).join("stray"), "s").unwrap();
    fs::create_dir(data.join("roots").join(ROOT).join("setup.sqlite.d")).unwrap();
    fs::write(data.join("user/install.lock.my-notes"), "s").unwrap();
    fs::write(data.join("roots").join(ROOT).join("install.lock.old"), "s").unwrap();
    symlink(
        outside.join("setup.sqlite"),
        data.join("roots").join(ROOT).join("history.sqlite-link"),
    )
    .unwrap();
    symlink(&outside, data.join("roots").join(OTHER)).unwrap();
    chmod(&data.join("key"), 0o644);

    let before = snapshot(w.tmp.path());
    let read = w.read();
    let listed: Vec<(String, u32, bool)> = read
        .files()
        .unwrap()
        .into_iter()
        .map(|f| {
            let rel = f.path.strip_prefix(w.tmp.path()).unwrap();
            (rel.display().to_string(), f.mode, f.dir)
        })
        .collect();
    let root = format!("data/roots/{ROOT}");
    let dir = |p: &str| (p.to_owned(), 0o700, true);
    let file = |p: String| (p, 0o600, false);
    let mut want = vec![
        dir("cache"),
        file("cache/.blindhunk-store".into()),
        dir("cache/roots"),
        dir(&format!("cache/roots/{ROOT}")),
        file(format!("cache/roots/{ROOT}/cache.sqlite")),
        dir("data"),
        file("data/.blindhunk-store".into()),
        ("data/key".into(), 0o644, false),
        dir("data/roots"),
        dir(&root),
        file(format!("{root}/history.sqlite")),
        file(format!("{root}/install.lock")),
        file(format!("{root}/setup.sqlite")),
        dir("data/user"),
        file("data/user/install.lock".into()),
        file("data/user/setup.sqlite".into()),
    ];
    let mut got = listed;
    got.sort();
    want.sort();
    assert_eq!(got, want);
    assert!(read.unmarked().is_empty());
    // A symlinked root directory has no view either, though its target holds a `setup.sqlite`.
    assert!(read.setup(SetupScope::Project(OTHER)).is_none());
    assert_eq!(snapshot(w.tmp.path()), before);

    // A symlinked or markerless store directory is named and never entered.
    let real = w.tmp.path().join("real-data");
    fs::rename(data, &real).unwrap();
    symlink(&real, data).unwrap();
    fs::remove_file(cache.join(".blindhunk-store")).unwrap();
    let read = w.read();
    assert!(!read.exists());
    assert_eq!(read.files().unwrap(), []);
    let unmarked: Vec<(String, &str)> = read
        .unmarked()
        .into_iter()
        .map(|u| (u.path, u.reason))
        .collect();
    assert_eq!(
        unmarked,
        [
            (data.display().to_string(), "is a symlink"),
            (
                cache.display().to_string(),
                "has no .blindhunk-store marker"
            ),
        ]
    );
    assert!(read.setup(SetupScope::Project(ROOT)).is_none());
    assert!(read.setup(SetupScope::User).is_none());

    // What holds only the journal, a config directory and empty directories is no store yet.
    let w = World::new();
    fs::create_dir_all(w.at.data.join("journal")).unwrap();
    fs::create_dir_all(w.at.data.join("config")).unwrap();
    fs::write(w.at.data.join("config/config.toml"), "x").unwrap();
    fs::create_dir_all(w.at.data.join("user")).unwrap();
    fs::create_dir_all(w.at.data.join("roots").join(ROOT)).unwrap();
    fs::create_dir_all(w.at.cache.join("roots")).unwrap();
    assert!(!w.read().exists());
    assert!(w.read().unmarked().is_empty());
    assert_eq!(w.read().files().unwrap(), []);
    // A `user` directory with a file, or a symlinked `config`, is not a leftover.
    fs::write(w.at.data.join("user/x"), "x").unwrap();
    assert_eq!(w.read().unmarked().len(), 1);
    fs::remove_file(w.at.data.join("user/x")).unwrap();
    fs::remove_dir_all(w.at.data.join("config")).unwrap();
    symlink(&w.at.cache, w.at.data.join("config")).unwrap();
    assert_eq!(w.read().unmarked().len(), 1);
}
