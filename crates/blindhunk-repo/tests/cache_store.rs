use blindhunk_repo::cache::{
    Cache, CacheKey, Component, Dep, Deps, KeyInputs, Lookup, MissReason, Refusal,
};
use blindhunk_repo::classify::Class;
use blindhunk_repo::identity::root_id;
use blindhunk_repo::snapshot::{Selection, Snapshot, resolve};
use blindhunk_repo::store::{Location, Store, StoreError};
use rusqlite::Connection;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

struct Fixture {
    _home: tempfile::TempDir,
    _tree: tempfile::TempDir,
    db: PathBuf,
    cache: Cache,
    snapshot: Snapshot,
    warnings: Rc<RefCell<Vec<String>>>,
}

fn inputs() -> KeyInputs {
    KeyInputs {
        runner_version: "runner 1".into(),
        analyzer_version: "analyzer 1".into(),
        command_template: "run {suite}".into(),
        env_fingerprint: "e".repeat(64),
        policy: "p".repeat(64),
        requirements: "r".repeat(64),
        seed: 7,
        coverage_mapping: "none".into(),
        variant_binding: vec![],
    }
}

fn component() -> Component {
    Component {
        kind: "cell".into(),
        version: 1,
        deps: Deps::Declared(vec![Dep::Class {
            class: Class::Source,
            glob: "/**".into(),
        }]),
    }
}

fn fixture() -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let tree = tempfile::tempdir().unwrap();
    std::fs::write(tree.path().join("a.rs"), "fn a() {}\n").unwrap();
    let root = tree.path().canonicalize().unwrap();
    let id = root_id(&root);
    let location = Location {
        data: home.path().join("data"),
        cache: home.path().join("cache"),
    };
    let store = Store::open(&location).unwrap();
    let mut cache = Cache::open(&store, &id, "tree", &root).unwrap();
    let warnings = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&warnings);
    cache.set_warning_sink(Box::new(move |w| sink.borrow_mut().push(w.to_owned())));
    let snapshot = resolve(&root, &Selection::Directory, None).unwrap();
    let db = location.cache.join("roots").join(&id).join("cache.sqlite");
    Fixture {
        _home: home,
        _tree: tree,
        db,
        cache,
        snapshot,
        warnings,
    }
}

fn key(f: &Fixture) -> CacheKey {
    blindhunk_repo::cache::key(&component(), &inputs(), &f.snapshot).unwrap()
}

fn entry_count(db: &Path) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row("SELECT count(*) FROM entries", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn put_then_lookup_hits_with_proof_and_touches_used_at() {
    let mut f = fixture();
    let k = key(&f);
    assert!(matches!(
        f.cache.lookup(&k).unwrap(),
        Lookup::Miss {
            reason: MissReason::NotFound
        }
    ));
    f.cache
        .put(&k, "BH-WT-0123456789abcdef", "RUN-1", b"payload")
        .unwrap();
    let Lookup::Hit { payload, proof } = f.cache.lookup(&k).unwrap() else {
        panic!("expected a hit");
    };
    assert_eq!(payload, b"payload");
    assert_eq!(proof.component, "cell");
    assert_eq!(proof.key, k.as_str());
    assert_eq!(proof.source_run_id, "RUN-1");
    assert_eq!(proof.matched.len(), 1);
    assert_eq!(proof.key_material.runner_version, "runner 1");
    let db = Connection::open(&f.db).unwrap();
    let (created, used): (i64, i64) = db
        .query_row("SELECT created_at, used_at FROM entries", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert!(created > 1_600_000_000 && used >= created);
    assert!(f.warnings.borrow().is_empty());
}

#[test]
fn corrupt_entry_reads_as_miss_with_warning() {
    let mut f = fixture();
    let k = key(&f);
    f.cache
        .put(&k, "BH-WT-0123456789abcdef", "RUN-1", b"payload")
        .unwrap();
    let db = Connection::open(&f.db).unwrap();
    db.execute("UPDATE entries SET payload = x'00ff'", [])
        .unwrap();
    let got = f.cache.lookup(&k).unwrap();
    assert!(matches!(
        got,
        Lookup::Miss {
            reason: MissReason::CorruptEntry
        }
    ));
    assert_eq!(MissReason::CorruptEntry.as_str(), "corrupt_entry");
    {
        let warnings = f.warnings.borrow();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(k.as_str()), "{warnings:?}");
    }
    // The read never repairs: the row is still there for `cache repair`.
    assert_eq!(entry_count(&f.db), 1);

    // A wrong column type reads as corrupt too, not as an error.
    db.execute("UPDATE entries SET payload = 'text'", [])
        .unwrap();
    assert!(matches!(
        f.cache.lookup(&k).unwrap(),
        Lookup::Miss {
            reason: MissReason::CorruptEntry
        }
    ));
}

#[test]
fn put_is_one_transaction() {
    let mut f = fixture();
    let k = key(&f);
    // A failure after the insert rolls it back and leaves no open transaction.
    let db = Connection::open(&f.db).unwrap();
    db.execute_batch(
        "CREATE TRIGGER boom AFTER INSERT ON entries BEGIN SELECT RAISE(ABORT, 'boom'); END",
    )
    .unwrap();
    assert!(
        f.cache
            .put(&k, "BH-WT-0123456789abcdef", "RUN-1", b"x")
            .is_err()
    );
    assert_eq!(entry_count(&f.db), 0);
    db.execute_batch("DROP TRIGGER boom").unwrap();

    // Another writer holding the lock makes put fail busy without writing anything.
    let other = Connection::open(&f.db).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    f.cache.set_busy_timeout(std::time::Duration::ZERO).unwrap();
    let err = f
        .cache
        .put(&k, "BH-WT-0123456789abcdef", "RUN-1", b"x")
        .unwrap_err();
    assert!(matches!(err, StoreError::Busy(_)), "{err}");
    other.execute_batch("ROLLBACK").unwrap();
    assert_eq!(entry_count(&f.db), 0);

    f.cache
        .put(&k, "BH-WT-0123456789abcdef", "RUN-1", b"x")
        .unwrap();
    assert_eq!(entry_count(&f.db), 1);
}

#[test]
fn put_commits_beside_a_held_read_transaction() {
    let mut f = fixture();
    let k = key(&f);
    let reader = Connection::open(&f.db).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let count = || -> i64 {
        reader
            .query_row("SELECT count(*) FROM entries", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(count(), 0);
    // WAL: a reader never blocks the writer, and keeps its snapshot until it ends.
    f.cache
        .put(&k, "BH-WT-0123456789abcdef", "RUN-1", b"x")
        .unwrap();
    assert_eq!(count(), 0, "the held read transaction keeps its snapshot");
    reader.execute_batch("COMMIT").unwrap();
    assert_eq!(count(), 1);
    assert_eq!(entry_count(&f.db), 1);
}

#[test]
fn second_put_replaces_payload_and_run_id() {
    let mut f = fixture();
    let k = key(&f);
    f.cache
        .put(&k, "BH-WT-0123456789abcdef", "RUN-1", b"one")
        .unwrap();
    f.cache
        .put(&k, "BH-WT-0123456789abcdef", "RUN-2", b"two!")
        .unwrap();
    assert_eq!(entry_count(&f.db), 1);
    let Lookup::Hit { payload, proof } = f.cache.lookup(&k).unwrap() else {
        panic!("expected a hit");
    };
    assert_eq!(
        (payload.as_slice(), proof.source_run_id.as_str()),
        (&b"two!"[..], "RUN-2")
    );
}

#[test]
fn length_mismatch_and_null_run_id_read_as_corrupt_miss() {
    for damage in [
        "UPDATE entries SET bytes = bytes + 1",
        "UPDATE entries SET source_run_id = NULL",
    ] {
        let mut f = fixture();
        let k = key(&f);
        f.cache
            .put(&k, "BH-WT-0123456789abcdef", "RUN-1", b"payload")
            .unwrap();
        Connection::open(&f.db)
            .unwrap()
            .execute(damage, [])
            .unwrap();
        assert!(
            matches!(
                f.cache.lookup(&k).unwrap(),
                Lookup::Miss {
                    reason: MissReason::CorruptEntry
                }
            ),
            "{damage}"
        );
        assert_eq!(f.warnings.borrow().len(), 1, "{damage}");
    }
}

#[test]
fn busy_used_at_bump_warns_and_still_hits() {
    let mut f = fixture();
    let k = key(&f);
    f.cache
        .put(&k, "BH-WT-0123456789abcdef", "RUN-1", b"payload")
        .unwrap();
    let other = Connection::open(&f.db).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    f.cache.set_busy_timeout(std::time::Duration::ZERO).unwrap();
    assert!(matches!(f.cache.lookup(&k).unwrap(), Lookup::Hit { .. }));
    other.execute_batch("ROLLBACK").unwrap();
    let warnings = f.warnings.borrow();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("used_at"), "{warnings:?}");
}

#[test]
fn non_normalised_dependency_paths_are_rejected() {
    let f = fixture();
    for bad in [
        "./src/a.rs",
        "/src/a.rs",
        "src//a.rs",
        "../a.rs",
        "src/../a.rs",
        "src/",
        "",
    ] {
        let c = Component {
            kind: "cell".into(),
            version: 1,
            deps: Deps::Declared(vec![Dep::Path(bad.into())]),
        };
        let got = blindhunk_repo::cache::key(&c, &inputs(), &f.snapshot).unwrap_err();
        assert_eq!(got, Refusal::InvalidDependency(bad.into()), "{bad:?}");
        assert_eq!(got.reason(), "invalid_dependency");
    }
}
