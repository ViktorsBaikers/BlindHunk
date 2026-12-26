use blindhunk_repo::cache::{
    Cache, CacheKey, Component, Dep, Deps, KeyInputs, Lookup, Refusal, key, keys,
};
use blindhunk_repo::classify::Class;
use blindhunk_repo::identity::root_id;
use blindhunk_repo::snapshot::{Selection, Snapshot, resolve};
use blindhunk_repo::store::{Location, Store, StoreError};
use rusqlite::Connection;
use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

const WORKTREE: &str = "BH-WT-0123456789abcdef";

struct Fixture {
    _home: tempfile::TempDir,
    _tree: tempfile::TempDir,
    db: PathBuf,
    cache: Cache,
    snapshot: Snapshot,
    warnings: Rc<RefCell<Vec<String>>>,
}

fn git(dir: &Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(name);
        }
    }
    let out = cmd
        .current_dir(dir)
        .env("HOME", dir.join(".git/test-home"))
        .env("XDG_CONFIG_HOME", dir.join(".git/test-home/.config"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A staged snapshot, both sides from Git: matched and `unknown`-class files, LFS pointers of both kinds,
/// a changed, an untracked and an ignored file.
fn fixture() -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let tree = tempfile::tempdir().unwrap();
    let dir = tree.path();
    let write = |path: &str, text: &str| {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let lfs = "version https://git-lfs.github.com/spec/v1\noid sha256:00\nsize 1\n";
    git(dir, &["init", "-q", "-b", "main"]);
    write("src/a.rs", "fn a() {}\n");
    write("src/b.rs", "fn b() {}\n");
    write("src/big.rs", lfs);
    write("blob.weird", lfs);
    write("notes.weird", "n\n");
    write(".gitignore", "out/\n");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "one"]);
    write("src/a.rs", "fn a() { b() }\n");
    git(dir, &["add", "src/a.rs"]);
    write("out/gen.rs", "ignored\n");
    write("loose/c.rs", "untracked\n");
    let root = dir.canonicalize().unwrap();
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
    let snapshot = resolve(&root, &Selection::Staged, None).unwrap();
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

fn inputs(seed: u64) -> KeyInputs {
    KeyInputs {
        runner_version: "runner 1".into(),
        analyzer_version: "analyzer 1".into(),
        command_template: "run".into(),
        env_fingerprint: String::new(),
        policy: String::new(),
        requirements: String::new(),
        seed,
        coverage_mapping: String::new(),
        variant_binding: vec![("b".into(), "2".into()), ("a".into(), "1".into())],
    }
}

fn component(kind: &str, deps: Deps) -> Component {
    Component {
        kind: kind.into(),
        version: 1,
        deps,
    }
}

fn paths(paths: &[&str]) -> Deps {
    Deps::Declared(paths.iter().map(|p| Dep::Path((*p).into())).collect())
}

fn class(class: Class, glob: &str) -> Dep {
    Dep::Class {
        class,
        glob: glob.into(),
    }
}

#[test]
fn batch_keys_equal_per_component_keys() {
    let f = fixture();
    let batch: Vec<(Component, KeyInputs)> = [
        component("one", paths(&["src/a.rs"])),
        component(
            "two",
            paths(&["src/b.rs", "src/a.rs", "src/b.rs", "gone.rs"]),
        ),
        component(
            "glob",
            Deps::Declared(vec![
                class(Class::Source, "/src/a*"),
                Dep::Path("src/a.rs".into()),
            ]),
        ),
        component("unknown", paths(&["notes.weird"])),
        component("undeclared", Deps::Undeclared),
        component("invalid", paths(&["./src/a.rs"])),
        component("lfs", paths(&["src/big.rs"])),
        component("lfs-unknown", paths(&["blob.weird"])),
        component("ignored", paths(&["out/gen.rs"])),
        component(
            "untracked",
            Deps::Declared(vec![class(Class::Source, "/loose/**")]),
        ),
        component("none", Deps::Declared(vec![])),
    ]
    .into_iter()
    .zip(1..)
    .map(|(c, seed)| (c, inputs(seed)))
    .collect();
    let single: Vec<_> = batch.iter().map(|(c, i)| key(c, i, &f.snapshot)).collect();
    let batched = keys(&batch, &f.snapshot);
    assert_eq!(batched, single);
    // One copy of the `unknown` tuples for the whole batch.
    let unknown = |i: usize| batched[i].as_ref().unwrap().material.unknown.as_ptr();
    assert_eq!(unknown(0), unknown(10));
    let refused: Vec<Option<&str>> = single
        .iter()
        .map(|r| r.as_ref().err().map(|e| e.reason()))
        .collect();
    let identity = Some("identity_unavailable");
    assert_eq!(
        refused,
        [
            None,
            None,
            None,
            None,
            Some("undeclared"),
            Some("invalid_dependency"),
            identity,
            identity,
            identity,
            identity,
            None
        ]
    );
    // Both sides of what each component names, and the `unknown` class for every one.
    let matched = |i: usize| -> Vec<&str> {
        let key = single[i].as_ref().unwrap();
        key.material
            .matched
            .iter()
            .map(|t| t.path.as_str())
            .collect()
    };
    assert_eq!(matched(0), ["src/a.rs", "src/a.rs"]);
    assert_eq!(matched(1), ["src/a.rs", "src/b.rs", "src/a.rs", "src/b.rs"]);
    assert_eq!(matched(2), ["src/a.rs", "src/a.rs"]);
    let last = single[10].as_ref().unwrap();
    assert!(last.material.matched.is_empty());
    assert!(
        last.material
            .unknown
            .iter()
            .any(|t| t.digest.starts_with("incomplete:lfs_pointer:")),
        "{:?}",
        last.material.unknown
    );
    assert!(keys(&[], &f.snapshot).is_empty());
}

#[test]
fn refusals_share_one_list_of_blocked_paths() {
    // A tree hashed in place: an `unknown`-class LFS pointer has no object ID to stand for it.
    let tree = tempfile::tempdir().unwrap();
    std::fs::create_dir(tree.path().join("src")).unwrap();
    let lfs = "version https://git-lfs.github.com/spec/v1\noid sha256:00\nsize 1\n";
    for (path, text) in [
        ("b.weird", lfs),
        ("a.weird", lfs),
        ("src/big.rs", lfs),
        ("src/other.rs", lfs),
        ("src/a.rs", "fn a() {}\n"),
    ] {
        std::fs::write(tree.path().join(path), text).unwrap();
    }
    let snapshot = resolve(tree.path(), &Selection::Directory, None).unwrap();
    let batch: Vec<(Component, KeyInputs)> = [
        &["src/a.rs"][..],
        &["a.weird"],
        &["src/big.rs"],
        &["src/other.rs", "src/big.rs"],
        &["src/big.rs", "src/a.rs", "src/other.rs"],
        &["src/big.rs", "src/a.rs"],
    ]
    .map(|p| (component("c", paths(p)), inputs(0)))
    .into();
    let refused = keys(&batch, &snapshot);
    let single: Vec<_> = batch.iter().map(|(c, i)| key(c, i, &snapshot)).collect();
    assert_eq!(refused, single);
    let list = |i: usize| match &refused[i] {
        Err(Refusal::IdentityUnavailable { paths }) => paths,
        other => panic!("{other:?}"),
    };
    // A component that adds no path, a blocked one among its own, has the scan's list.
    assert_eq!(list(0).as_ptr(), list(1).as_ptr());
    assert_eq!(list(0)[..], ["a.weird", "b.weird"]);
    assert_eq!(list(2)[..], ["a.weird", "b.weird", "src/big.rs"]);
    assert_eq!(
        list(3)[..],
        ["a.weird", "b.weird", "src/big.rs", "src/other.rs"]
    );
    // Components with the same paths of their own share one merged list.
    assert_eq!(list(3).as_ptr(), list(4).as_ptr());
    assert_eq!(list(2).as_ptr(), list(5).as_ptr());
}

#[test]
fn blocked_paths_are_sorted_and_each_stands_once() {
    // Names that are not text block every key, and a staged selection sees them on both sides.
    let tree = tempfile::tempdir().unwrap();
    let dir = tree.path();
    git(dir, &["init", "-q", "-b", "main"]);
    for name in [&b"b\xff.rs"[..], b"a\xff.rs", b"kept.rs"] {
        std::fs::write(dir.join(OsStr::from_bytes(name)), "x\n").unwrap();
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "one"]);
    let snapshot = resolve(&dir.canonicalize().unwrap(), &Selection::Staged, None).unwrap();
    let refused = key(&component("c", paths(&["kept.rs"])), &inputs(0), &snapshot);
    let Err(Refusal::IdentityUnavailable { paths }) = refused else {
        panic!("{refused:?}");
    };
    assert_eq!(paths[..], ["a\\xff.rs", "b\\xff.rs"]);
}

fn three(f: &Fixture) -> Vec<(CacheKey, Vec<u8>)> {
    ["src/a.rs", "src/b.rs", "notes.weird"]
        .iter()
        .map(|p| {
            let key = key(&component(p, paths(&[p])), &inputs(0), &f.snapshot).unwrap();
            (key, p.as_bytes().to_vec())
        })
        .collect()
}

fn count(db: &Path) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row("SELECT count(*) FROM entries", [], |r| r.get(0))
        .unwrap()
}

/// Commit frames in the write-ahead log: one for each transaction that wrote.
fn commits(db: &Path) -> usize {
    let wal = std::fs::read(db.with_file_name("cache.sqlite-wal")).unwrap();
    let page = u32::from_be_bytes(wal[8..12].try_into().unwrap()) as usize;
    wal[32..]
        .chunks_exact(24 + page)
        .filter(|frame| frame[4..8] != [0; 4])
        .count()
}

#[test]
fn put_many_commits_once_or_not_at_all() {
    let mut f = fixture();
    let entries = three(&f);
    // A failure at the last entry takes the first two with it.
    let db = Connection::open(&f.db).unwrap();
    db.execute_batch(
        "CREATE TRIGGER boom AFTER INSERT ON entries WHEN NEW.component = 'notes.weird' \
         BEGIN SELECT RAISE(ABORT, 'boom'); END",
    )
    .unwrap();
    assert!(f.cache.put_many(&entries, WORKTREE, "RUN-1").is_err());
    assert_eq!(count(&f.db), 0);
    db.execute_batch("DROP TRIGGER boom").unwrap();

    let other = Connection::open(&f.db).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    f.cache.set_busy_timeout(std::time::Duration::ZERO).unwrap();
    let err = f.cache.put_many(&entries, WORKTREE, "RUN-1").unwrap_err();
    assert!(matches!(err, StoreError::Busy(_)), "{err}");
    // Nothing to write takes no lock.
    f.cache.put_many(&[], WORKTREE, "RUN-1").unwrap();
    other.execute_batch("ROLLBACK").unwrap();
    assert_eq!(count(&f.db), 0);

    let before = commits(&f.db);
    f.cache.put_many(&entries, WORKTREE, "RUN-1").unwrap();
    assert_eq!(commits(&f.db), before + 1);
    assert_eq!(count(&f.db), 3);
    for (key, payload) in &entries {
        let Lookup::Hit {
            payload: got,
            proof,
        } = f.cache.lookup(key).unwrap()
        else {
            panic!("expected a hit");
        };
        assert_eq!((&got, proof.source_run_id.as_str()), (payload, "RUN-1"));
    }
}

#[test]
fn lookup_many_equals_lookup_and_commits_once() {
    let mut f = fixture();
    let mut entries = three(&f);
    let absent = key(
        &component("absent", paths(&["src/a.rs"])),
        &inputs(9),
        &f.snapshot,
    )
    .unwrap();
    let mistyped = key(
        &component("mistyped", paths(&["src/a.rs"])),
        &inputs(9),
        &f.snapshot,
    );
    entries.push((mistyped.unwrap(), b"m".to_vec()));
    f.cache.put_many(&entries, WORKTREE, "RUN-1").unwrap();
    let db = Connection::open(&f.db).unwrap();
    db.execute_batch(
        "UPDATE entries SET payload = x'00' WHERE component = 'src/b.rs';
         UPDATE entries SET bytes = 'x' WHERE component = 'mistyped';
         UPDATE entries SET used_at = 0;",
    )
    .unwrap();
    let asked: Vec<CacheKey> = [0, 1, 2, 3, 0]
        .map(|i: usize| entries[i].0.clone())
        .into_iter()
        .chain([absent])
        .collect();
    let used = || -> Vec<(String, bool)> {
        db.prepare("SELECT component, used_at > 0 FROM entries ORDER BY component")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };

    let before = commits(&f.db);
    let many: Vec<String> = f
        .cache
        .lookup_many(&asked)
        .unwrap()
        .iter()
        .map(|l| format!("{l:?}"))
        .collect();
    assert_eq!(commits(&f.db), before + 1);
    let touched = used();
    assert_eq!(
        touched,
        [
            ("mistyped".into(), false),
            ("notes.weird".into(), true),
            ("src/a.rs".into(), true),
            ("src/b.rs".into(), false)
        ]
    );
    let warned = f.warnings.borrow().clone();
    assert_eq!(warned.len(), 2, "{warned:?}");

    f.warnings.borrow_mut().clear();
    let single: Vec<String> = asked
        .iter()
        .map(|k| format!("{:?}", f.cache.lookup(k).unwrap()))
        .collect();
    assert_eq!(many, single);
    assert_eq!(*f.warnings.borrow(), warned);
    let hits = many.iter().filter(|l| l.starts_with("Hit")).count();
    assert_eq!(hits, 3, "{many:?}");

    // A busy store does not turn a hit into a miss, and is named once for the batch.
    f.warnings.borrow_mut().clear();
    let other = Connection::open(&f.db).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    f.cache.set_busy_timeout(std::time::Duration::ZERO).unwrap();
    let busy = f.cache.lookup_many(&asked).unwrap();
    assert_eq!(
        busy.iter()
            .filter(|l| matches!(l, Lookup::Hit { .. }))
            .count(),
        3
    );
    let warnings = f.warnings.borrow();
    assert_eq!(
        warnings.iter().filter(|w| w.contains("used_at")).count(),
        1,
        "{warnings:?}"
    );
    drop(warnings);
    // Nothing found writes nothing: the held lock would be named.
    f.warnings.borrow_mut().clear();
    assert!(f.cache.lookup_many(&[]).unwrap().is_empty());
    let absent = &asked[asked.len() - 1..];
    assert!(matches!(
        f.cache.lookup_many(absent).unwrap()[..],
        [Lookup::Miss { .. }]
    ));
    assert_eq!(*f.warnings.borrow(), Vec::<String>::new());
}
