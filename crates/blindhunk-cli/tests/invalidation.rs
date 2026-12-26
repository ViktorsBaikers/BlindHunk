#![cfg(unix)]
//! Component cache keys, reuse proofs and invalidation over real snapshots. Components are fake
//! closures that count executions; the store lives under a temporary home.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use blindhunk_repo::cache::{
    Cache, CacheKey, Component, Dep, DependencyProof, Deps, KeyInputs, Lookup, Refusal,
    UNSCOPED_UNKNOWN, key,
};
use blindhunk_repo::classify::Class;
use blindhunk_repo::identity::root_id;
use blindhunk_repo::snapshot::{Query, Selection, Snapshot, resolve};
use blindhunk_repo::store::{Location, Store};
use std::os::unix::ffi::OsStrExt;
use support::GitRepo;

const WT: &str = "BH-WT-0123456789abcdef";
const LFS_POINTER: &str = "version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n";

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

fn class_component(class: Class) -> Component {
    Component {
        kind: format!("on-{}", class.as_str()),
        version: 1,
        deps: Deps::Declared(vec![Dep::Class {
            class,
            glob: "/**".into(),
        }]),
    }
}

fn path_component(path: &str) -> Component {
    Component {
        kind: format!("path:{path}"),
        version: 1,
        deps: Deps::Declared(vec![Dep::Path(path.into())]),
    }
}

const CLASSES: [Class; 5] = [
    Class::TestFixtures,
    Class::Environment,
    Class::Policy,
    Class::Tests,
    Class::Source,
];

enum Outcome {
    Reused(Box<DependencyProof>),
    Executed,
}

struct Harness {
    _home: tempfile::TempDir,
    cache: Cache,
    runs: u32,
}

impl Harness {
    fn new(root: &std::path::Path) -> Self {
        let home = tempfile::tempdir().unwrap();
        let location = Location {
            data: home.path().join("data"),
            cache: home.path().join("cache"),
        };
        let store = Store::open(&location).unwrap();
        let cache = Cache::open(&store, &root_id(root), "fixture", root).unwrap();
        Self {
            _home: home,
            cache,
            runs: 0,
        }
    }

    /// Reuse on a hit; otherwise "execute" (count it) and store the result.
    fn run(
        &mut self,
        component: &Component,
        inputs: &KeyInputs,
        snapshot: &Snapshot,
    ) -> Result<Outcome, Refusal> {
        let k = key(component, inputs, snapshot)?;
        if let Lookup::Hit { proof, .. } = self.cache.lookup(&k).unwrap() {
            return Ok(Outcome::Reused(proof));
        }
        self.runs += 1;
        let run_id = format!("RUN-{}", self.runs);
        self.cache.put(&k, WT, &run_id, run_id.as_bytes()).unwrap();
        Ok(Outcome::Executed)
    }

    /// Kinds of the components that executed.
    fn executed(
        &mut self,
        components: &[Component],
        snapshot: &Snapshot,
    ) -> (Vec<String>, Vec<DependencyProof>) {
        let (mut executed, mut proofs) = (vec![], vec![]);
        for c in components {
            match self.run(c, &inputs(), snapshot).unwrap() {
                Outcome::Executed => executed.push(c.kind.clone()),
                Outcome::Reused(p) => proofs.push(*p),
            }
        }
        (executed, proofs)
    }
}

fn fixture_repo() -> GitRepo {
    let r = GitRepo::new();
    for (path, bytes) in [
        ("tests/fixtures/data.json", "{\"a\":1}\n"),
        ("Cargo.lock", "# lock\n"),
        ("tsconfig.json", "{}\n"),
        (".blindhunk.toml", "level = 1\n"),
        ("tests/a_test.rs", "#[test] fn a() {}\n"),
        ("src/main.rs", "fn main() {}\n"),
        ("src/other.rs", "fn other() {}\n"),
        ("src/sub/x.rs", "fn x() {}\n"),
        ("data.bin", "\u{1}\u{2}\u{3}"),
    ] {
        r.write(path, bytes);
    }
    r.commit_all("base");
    r
}

fn snap(r: &GitRepo) -> Snapshot {
    resolve(&r.dir, &Selection::Worktree, None).unwrap()
}

fn class_ids(s: &Snapshot) -> Vec<(Class, String)> {
    let head = s.record.identities.head.as_ref().unwrap();
    Class::ALL.iter().map(|c| (*c, head.0[c].clone())).collect()
}

fn components() -> Vec<Component> {
    CLASSES.iter().map(|c| class_component(*c)).collect()
}

fn chmod(r: &GitRepo, rel: &str, mode: u32) {
    fs::set_permissions(r.path(rel), fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn single_class_change_table() {
    let r = fixture_repo();
    let mut h = Harness::new(&r.dir);
    let base = snap(&r);
    let (executed, _) = h.executed(&components(), &base);
    assert_eq!(executed.len(), 5, "cold cache executes every component");
    let base_ids = class_ids(&base);

    type Edit = fn(&GitRepo);
    let table: [(&str, Edit, Class); 6] = [
        (
            "tests/fixtures/data.json",
            |r| r.write("tests/fixtures/data.json", "{\"a\":2}\n"),
            Class::TestFixtures,
        ),
        (
            "Cargo.lock",
            |r| r.write("Cargo.lock", "# lock 2\n"),
            Class::Environment,
        ),
        (
            "tsconfig.json",
            |r| r.write("tsconfig.json", "{\"x\":1}\n"),
            Class::Environment,
        ),
        (
            ".blindhunk.toml",
            |r| r.write(".blindhunk.toml", "level = 2\n"),
            Class::Policy,
        ),
        (
            "tests/a_test.rs",
            |r| r.write("tests/a_test.rs", "#[test] fn b() {}\n"),
            Class::Tests,
        ),
        (
            "src/main.rs (executable bit)",
            |r| chmod(r, "src/main.rs", 0o755),
            Class::Source,
        ),
    ];
    let mut report = String::new();
    for (name, edit, class) in table {
        edit(&r);
        let changed = snap(&r);
        let differing: Vec<Class> = class_ids(&changed)
            .into_iter()
            .zip(&base_ids)
            .filter(|(now, was)| now.1 != was.1)
            .map(|(now, _)| now.0)
            .collect();
        assert_eq!(
            differing,
            [class],
            "{name}: exactly one class identity changes"
        );

        let (executed, proofs) = h.executed(&components(), &changed);
        assert_eq!(
            executed,
            [format!("on-{}", class.as_str())],
            "{name}: only the declaring component misses"
        );
        assert_eq!(proofs.len(), 4, "{name}: every other component is reused");
        report += &format!("{name:32} changed={} miss=1 hit=4\n", class.as_str());
        r.git(&["checkout", "--", "."]);
    }
    eprintln!("{report}");
}

#[test]
fn unaffected_components_reused_with_dependency_proof() {
    let r = fixture_repo();
    let mut h = Harness::new(&r.dir);
    r.write("tests/a_test.rs", "#[test] fn b() {}\n");
    let changed = snap(&r);
    let (executed, proofs) = h.executed(&components(), &changed);
    assert_eq!(executed.len(), 5);
    assert!(proofs.is_empty());

    // A second run over the same state reuses everything; the proof says what it rests on.
    let (executed, proofs) = h.executed(&components(), &changed);
    assert!(executed.is_empty(), "{executed:?}");
    assert_eq!(proofs.len(), 5);
    let tests = proofs.iter().find(|p| p.component == "on-tests").unwrap();
    let k = key(&class_component(Class::Tests), &inputs(), &changed).unwrap();
    assert_eq!(tests.key, k.as_str());
    assert!(tests.source_run_id.starts_with("RUN-"));
    let sides: Vec<(String, &str, &str)> = tests
        .matched
        .iter()
        .map(|t| (format!("{:?}", t.side), t.path.as_str(), t.mode.as_str()))
        .collect();
    assert_eq!(
        sides,
        [
            ("Base".into(), "tests/a_test.rs", "100644"),
            ("Head".into(), "tests/a_test.rs", "100644"),
        ]
    );
    assert_eq!(tests.key_material.runner_version, "runner 1");
    let json = serde_json::to_value(tests).unwrap();
    println!("{json}");
    for field in [
        "component",
        "key",
        "key_material",
        "matched",
        "source_run_id",
    ] {
        assert!(json.get(field).is_some(), "proof lacks {field}");
    }
    let source = proofs.iter().find(|p| p.component == "on-source").unwrap();
    assert_eq!(
        source.matched.len(),
        6,
        "every source file on both sides: {:?}",
        source.matched
    );
    assert_eq!(
        source.key_material.platform,
        format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
    );
}

#[test]
fn unknown_class_change_reexecutes_all() {
    let r = fixture_repo();
    let mut h = Harness::new(&r.dir);
    let (executed, _) = h.executed(&components(), &snap(&r));
    assert_eq!(executed.len(), 5);
    let (executed, proofs) = h.executed(&components(), &snap(&r));
    assert!(
        executed.is_empty() && proofs.len() == 5,
        "unchanged repo reuses"
    );

    r.write("data.bin", "\u{9}\u{9}");
    let (executed, proofs) = h.executed(&components(), &snap(&r));
    assert_eq!(executed.len(), 5, "an unknown file widens every key");
    assert!(proofs.is_empty());
}

#[test]
fn undeclared_component_never_reused() {
    let r = fixture_repo();
    let mut h = Harness::new(&r.dir);
    let undeclared = Component {
        kind: "mystery".into(),
        version: 1,
        deps: Deps::Undeclared,
    };
    let s = snap(&r);
    for _ in 0..2 {
        let refusal = h.run(&undeclared, &inputs(), &s).err().expect("refused");
        assert_eq!(refusal, Refusal::Undeclared);
        assert_eq!(refusal.reason(), "undeclared");
    }
    assert_eq!(h.runs, 0, "nothing was ever stored for it");
}

#[test]
fn opaque_dependency_refuses_reuse_identity_unavailable() {
    let refused = |h: &mut Harness, c: &Component, s: &Snapshot, path: &str| {
        // Twice: an identical earlier key must not turn the second ask into a hit.
        for _ in 0..2 {
            let refusal = h.run(c, &inputs(), s).err().expect("refused");
            assert_eq!(refusal.reason(), "identity_unavailable");
            let Refusal::IdentityUnavailable { paths } = &refusal else {
                panic!("{refusal:?}");
            };
            assert!(paths.iter().any(|p| p == path), "{paths:?} lacks {path}");
            assert!(refusal.to_string().contains(path), "{refusal}");
        }
    };

    // LFS pointer and a blob above 16 MiB, in a Git comparison.

    let r = fixture_repo();
    let mut h = Harness::new(&r.dir);
    r.write("src/model.rs", LFS_POINTER);
    r.write("src/big.rs", &"a".repeat(16 * 1024 * 1024 + 1));
    r.git(&["add", "src/model.rs", "src/big.rs"]);
    let s = snap(&r);
    for path in ["src/model.rs", "src/big.rs"] {
        refused(&mut h, &path_component(path), &s, path);
    }
    refused(&mut h, &class_component(Class::Source), &s, "src/big.rs");
    // A component that never reads those paths is not touched by them.
    let other = path_component("src/other.rs");
    assert!(matches!(
        h.run(&other, &inputs(), &s).unwrap(),
        Outcome::Executed
    ));
    assert!(matches!(
        h.run(&other, &inputs(), &s).unwrap(),
        Outcome::Reused(_)
    ));

    // An opaque file of unknown class (a gitlink has no extension) enters every key with its
    // object id: unrelated components are reused, and a bump re-executes them.
    let r = fixture_repo();
    let mut h = Harness::new(&r.dir);
    r.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        "160000,4b825dc642cb6eb9a060e54bf8d69288fbee4904,vendor/sub",
    ]);
    let staged = Query {
        staged: true,
        ..Query::default()
    };
    let s = resolve(&r.dir, &Selection::Query(staged), None).unwrap();
    let other = path_component("src/other.rs");
    for want_reused in [false, true] {
        let got = h.run(&other, &inputs(), &s).unwrap();
        assert_eq!(matches!(got, Outcome::Reused(_)), want_reused);
    }
    r.git(&[
        "update-index",
        "--cacheinfo",
        "160000,1111111111111111111111111111111111111111,vendor/sub",
    ]);
    let bumped = resolve(
        &r.dir,
        &Selection::Query(Query {
            staged: true,
            ..Query::default()
        }),
        None,
    )
    .unwrap();
    assert!(matches!(
        h.run(&other, &inputs(), &bumped).unwrap(),
        Outcome::Executed
    ));
    r.git(&["update-index", "--force-remove", "vendor/sub"]);
    // An opaque unknown file without an object id (read from disk) refuses every component.
    r.write("blob.dat", LFS_POINTER);
    r.git(&["add", "blob.dat"]);
    let s = snap(&r);
    refused(&mut h, &class_component(Class::Tests), &s, "blob.dat");

    // Unreadable files in a plain directory: FIFO (never opened) and mode 000.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::write(root.join("ok.rs"), "fn ok() {}\n").unwrap();
    let fifo = root.join("pipe.rs");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let mut h = Harness::new(&root);
    let s = resolve(&root, &Selection::Directory, None).unwrap();
    refused(&mut h, &path_component("pipe.rs"), &s, "pipe.rs");
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        fs::write(root.join("secret.rs"), "fn s() {}\n").unwrap();
        chmod_path(&root.join("secret.rs"), 0o000);
        let s = resolve(&root, &Selection::Directory, None).unwrap();
        refused(&mut h, &path_component("secret.rs"), &s, "secret.rs");
        chmod_path(&root.join("secret.rs"), 0o600);
    } else {
        std::io::Write::write_all(
            &mut std::io::stderr(),
            b"SKIPPED: root reads a mode-000 file\n",
        )
        .unwrap();
    }
}

fn chmod_path(p: &std::path::Path, mode: u32) {
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}

fn key_of(c: &Component, i: &KeyInputs, s: &Snapshot) -> CacheKey {
    key(c, i, s).unwrap()
}

#[test]
fn key_covers_every_req008_field() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for (p, b) in [
        ("src/main.rs", "fn main() {}\n"),
        ("src/other.rs", "fn other() {}\n"),
        ("data.bin", "\u{1}"),
    ] {
        fs::create_dir_all(root.join(p).parent().unwrap()).unwrap();
        fs::write(root.join(p), b).unwrap();
    }
    let dir_snap = || resolve(&root, &Selection::Directory, None).unwrap();
    let base_snap = dir_snap();
    let c = path_component("src/main.rs");
    let base = key_of(&c, &inputs(), &base_snap);
    assert_eq!(
        base,
        key_of(&c, &inputs(), &dir_snap()),
        "keys are deterministic"
    );

    let mut variants: Vec<(&str, CacheKey)> = vec![];
    let mut with = |name: &'static str, edit: &dyn Fn(&mut KeyInputs)| {
        let mut i = inputs();
        edit(&mut i);
        variants.push((name, key_of(&c, &i, &base_snap)));
    };
    with("runner", &|i| i.runner_version = "runner 2".into());
    with("analyzer", &|i| i.analyzer_version = "analyzer 2".into());
    with("command template", &|i| {
        i.command_template = "run -v {suite}".into()
    });
    with("env fingerprint", &|i| i.env_fingerprint = "f".repeat(64));
    with("policy", &|i| i.policy = "q".repeat(64));
    with("requirements", &|i| i.requirements = "s".repeat(64));
    with("seed", &|i| i.seed = 8);
    with("coverage mapping", &|i| i.coverage_mapping = "map 2".into());
    with("variant binding", &|i| {
        i.variant_binding = vec![("candidate".into(), "variants/x/retries.bhx".into())]
    });
    with("variant binding path", &|i| {
        i.variant_binding = vec![("candidate".into(), "variants/y/retries.bhx".into())]
    });
    with("variant binding role", &|i| {
        i.variant_binding = vec![("baseline".into(), "variants/x/retries.bhx".into())]
    });
    let kind = Component {
        kind: "other".into(),
        ..c.clone()
    };
    variants.push(("kind", key_of(&kind, &inputs(), &base_snap)));
    let version = Component {
        version: 2,
        ..c.clone()
    };
    variants.push(("version", key_of(&version, &inputs(), &base_snap)));
    let mut reclassified = dir_snap();
    reclassified.record.classification_version = "v2".into();
    variants.push((
        "classification version",
        key_of(&c, &inputs(), &reclassified),
    ));

    // Matched tuples: content and mode of a declared path; unknown digests: any unknown file.
    fs::write(root.join("src/main.rs"), "fn main() { 1 }\n").unwrap();
    variants.push(("matched digest", key_of(&c, &inputs(), &dir_snap())));
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    chmod_path(&root.join("src/main.rs"), 0o755);
    variants.push(("matched mode", key_of(&c, &inputs(), &dir_snap())));
    chmod_path(&root.join("src/main.rs"), 0o644);
    fs::write(root.join("data.bin"), "\u{2}").unwrap();
    variants.push(("unknown digest", key_of(&c, &inputs(), &dir_snap())));
    fs::write(root.join("data.bin"), "\u{1}").unwrap();
    fs::remove_file(root.join("src/main.rs")).unwrap();
    variants.push(("matched path removed", key_of(&c, &inputs(), &dir_snap())));
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();

    for (name, k) in &variants {
        assert_ne!(*k, base, "{name} must change the key");
    }
    for (i, (a, ka)) in variants.iter().enumerate() {
        for (b, kb) in &variants[i + 1..] {
            assert_ne!(ka, kb, "{a} and {b} collide");
        }
    }
    assert_eq!(
        base,
        key_of(&c, &inputs(), &dir_snap()),
        "restored inputs, same key"
    );

    // An undeclared file never touches an exact-path key.
    fs::write(root.join("src/other.rs"), "fn other() { 2 }\n").unwrap();
    assert_eq!(base, key_of(&c, &inputs(), &dir_snap()));
}

#[test]
fn committed_change_with_clean_worktree_misses_only_that_class() {
    let r = fixture_repo();
    let mut h = Harness::new(&r.dir);
    h.executed(&components(), &snap(&r));
    r.write("src/main.rs", "fn main() { 2 }\n");
    r.commit_all("edit source");
    let (executed, proofs) = h.executed(&components(), &snap(&r));
    assert_eq!(
        executed,
        ["on-source"],
        "HEAD moved, worktree clean: no stale reuse"
    );
    assert_eq!(proofs.len(), 4);
}

fn snap_with(r: &GitRepo, q: Query) -> Snapshot {
    resolve(&r.dir, &Selection::Query(q), None).unwrap()
}

fn refusal_paths(h: &mut Harness, c: &Component, s: &Snapshot) -> Vec<String> {
    match h.run(c, &inputs(), s).err().expect("refused") {
        Refusal::IdentityUnavailable { paths } => paths.to_vec(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn tree_and_index_opaque_changes_are_never_reused() {
    // A gitlink bump staged over a committed one, and a > 16 MiB blob edited in place.
    let r = fixture_repo();
    r.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        "160000,4b825dc642cb6eb9a060e54bf8d69288fbee4904,vendor/sub",
    ]);
    r.write("src/big.rs", &"a".repeat(16 * 1024 * 1024 + 1));
    r.git(&["add", "src/big.rs"]);
    r.git(&["commit", "-q", "-m", "opaque files"]);
    let mut h = Harness::new(&r.dir);
    let staged = || {
        snap_with(
            &r,
            Query {
                staged: true,
                ..Query::default()
            },
        )
    };
    let sub = path_component("vendor/sub");
    let big = path_component("src/big.rs");
    let before = (staged(), staged());
    for (c, path, s) in [
        (&sub, "vendor/sub", &before.0),
        (&big, "src/big.rs", &before.1),
    ] {
        let paths = refusal_paths(&mut h, c, s);
        assert!(paths.iter().any(|p| p == path), "{paths:?} lacks {path}");
    }
    r.git(&[
        "update-index",
        "--cacheinfo",
        "160000,1111111111111111111111111111111111111111,vendor/sub",
    ]);
    r.write("src/big.rs", &"b".repeat(16 * 1024 * 1024 + 1));
    r.git(&["add", "src/big.rs"]);
    let after = (staged(), staged());
    for (c, path, s) in [
        (&sub, "vendor/sub", &after.0),
        (&big, "src/big.rs", &after.1),
    ] {
        let paths = refusal_paths(&mut h, c, s);
        assert!(paths.iter().any(|p| p == path), "{paths:?} lacks {path}");
    }
    let unknown =
        |s: &Snapshot| s.record.identities.head.as_ref().unwrap().0[&Class::Unknown].clone();
    let source =
        |s: &Snapshot| s.record.identities.head.as_ref().unwrap().0[&Class::Source].clone();
    assert_ne!(
        unknown(&before.0),
        unknown(&after.0),
        "a gitlink bump changes the identity"
    );
    assert_ne!(
        source(&before.1),
        source(&after.1),
        "a big blob edit changes the identity"
    );
    assert_eq!(h.runs, 0);
}

#[test]
fn unchanged_matched_lfs_pointer_is_refused_in_git_mode() {
    let r = fixture_repo();
    r.write("src/model.rs", LFS_POINTER);
    r.commit_all("lfs pointer");
    let mut h = Harness::new(&r.dir);
    let s = snap(&r);
    assert!(s.record.entries.is_empty(), "nothing changed");
    assert_eq!(
        refusal_paths(&mut h, &path_component("src/model.rs"), &s),
        ["src/model.rs"]
    );
    assert_eq!(
        refusal_paths(&mut h, &class_component(Class::Source), &s),
        ["src/model.rs"]
    );
    let other = path_component("src/other.rs");
    assert!(matches!(
        h.run(&other, &inputs(), &s).unwrap(),
        Outcome::Executed
    ));
    assert!(matches!(
        h.run(&other, &inputs(), &s).unwrap(),
        Outcome::Reused(_)
    ));
}

#[test]
fn narrower_glob_ignores_changes_outside_it() {
    let r = fixture_repo();
    let mut h = Harness::new(&r.dir);
    let sub = Component {
        kind: "sub".into(),
        version: 1,
        deps: Deps::Declared(vec![Dep::Class {
            class: Class::Source,
            glob: "/src/sub/**".into(),
        }]),
    };
    assert!(matches!(
        h.run(&sub, &inputs(), &snap(&r)).unwrap(),
        Outcome::Executed
    ));
    r.write("src/main.rs", "fn main() { 3 }\n");
    r.commit_all("outside the glob");
    assert!(matches!(
        h.run(&sub, &inputs(), &snap(&r)).unwrap(),
        Outcome::Reused(_)
    ));
    r.write("src/sub/x.rs", "fn x() { 1 }\n");
    assert!(matches!(
        h.run(&sub, &inputs(), &snap(&r)).unwrap(),
        Outcome::Executed
    ));
}

#[test]
fn rename_counts_the_old_path_under_a_declared_dependency() {
    let r = fixture_repo();
    let mut h = Harness::new(&r.dir);
    let old = path_component("src/main.rs");
    let new = path_component("src/renamed.rs");
    let other = path_component("src/other.rs");
    for c in [&old, &new, &other] {
        h.run(c, &inputs(), &snap(&r)).unwrap();
    }
    r.git(&["mv", "src/main.rs", "src/renamed.rs"]);
    let s = snap(&r);
    assert!(
        s.record
            .entries
            .iter()
            .any(|e| e.old_path.as_deref() == Some("src/main.rs"))
    );
    assert!(
        matches!(h.run(&old, &inputs(), &s).unwrap(), Outcome::Executed),
        "old path vanished"
    );
    assert!(
        matches!(h.run(&new, &inputs(), &s).unwrap(), Outcome::Executed),
        "new path appeared"
    );
    assert!(matches!(
        h.run(&other, &inputs(), &s).unwrap(),
        Outcome::Reused(_)
    ));
}

#[test]
fn non_utf8_name_refuses_naming_the_escaped_path() {
    let r = fixture_repo();
    let name = std::ffi::OsStr::from_bytes(b"src/bad\xff.rs");
    fs::write(r.dir.join(name), "fn bad() {}\n").unwrap();
    r.git(&["add", "-A"]);
    let mut h = Harness::new(&r.dir);
    let s = snap(&r);
    let paths = refusal_paths(&mut h, &class_component(Class::Tests), &s);
    assert_eq!(paths, ["src/bad\\xff.rs"]);
}

#[test]
fn path_scope_must_cover_every_declared_dependency() {
    let r = fixture_repo();
    let mut h = Harness::new(&r.dir);
    let scoped = |paths: &[&str]| {
        snap_with(
            &r,
            Query {
                paths: paths.iter().map(|p| p.to_string()).collect(),
                ..Query::default()
            },
        )
    };
    let tests_glob = Component {
        kind: "tests-dir".into(),
        version: 1,
        deps: Deps::Declared(vec![Dep::Class {
            class: Class::Tests,
            glob: "/tests/**".into(),
        }]),
    };
    // Files outside the scope are invisible: the `unknown`-class digests REQ-008 keys cannot all
    // be known, so a scoped snapshot refuses even when every declared glob is covered.
    let names = |h: &mut Harness, c: &Component, s: &Snapshot| {
        let mut paths = refusal_paths(h, c, s);
        paths.sort();
        paths
    };
    let s = scoped(&["src"]);
    assert_eq!(
        names(&mut h, &tests_glob, &s),
        ["/tests/**", UNSCOPED_UNKNOWN]
    );
    assert_eq!(
        names(&mut h, &class_component(Class::Source), &s),
        ["/**", UNSCOPED_UNKNOWN]
    );
    assert_eq!(
        names(&mut h, &path_component("tests/a_test.rs"), &s),
        [UNSCOPED_UNKNOWN, "tests/a_test.rs"]
    );
    // Covered: the glob's literal prefix lies inside a selected path; only the unknown files remain.
    let s = scoped(&["tests"]);
    assert_eq!(names(&mut h, &tests_glob, &s), [UNSCOPED_UNKNOWN]);
    // Unscoped snapshots see every file and are reused as before.
    assert!(matches!(
        h.run(&tests_glob, &inputs(), &snap(&r)).unwrap(),
        Outcome::Executed
    ));
    assert!(matches!(
        h.run(&tests_glob, &inputs(), &snap(&r)).unwrap(),
        Outcome::Reused(_)
    ));
}

#[test]
fn untracked_files_count_only_when_included() {
    let r = fixture_repo();
    let mut h = Harness::new(&r.dir);
    let source = class_component(Class::Source);
    let other = path_component("src/other.rs");
    let with = |on: bool| {
        snap_with(
            &r,
            Query {
                include_untracked: on,
                ..Query::default()
            },
        )
    };
    for on in [false, true] {
        assert!(matches!(
            h.run(&source, &inputs(), &with(on)).unwrap(),
            Outcome::Executed
        ));
    }
    r.write("src/new.rs", "fn new() {}\n");
    // Not included and matching a dependency: the file is unseen, so reuse is refused.
    let s = with(false);
    assert_eq!(refusal_paths(&mut h, &source, &s), ["/**"]);
    assert_eq!(
        refusal_paths(&mut h, &path_component("src/new.rs"), &s),
        ["src/new.rs"]
    );
    // A dependency it does not match is unaffected.
    assert!(matches!(
        h.run(&other, &inputs(), &s).unwrap(),
        Outcome::Executed
    ));
    assert!(matches!(
        h.run(&other, &inputs(), &with(false)).unwrap(),
        Outcome::Reused(_)
    ));
    // Included, it is part of the key.
    assert!(matches!(
        h.run(&source, &inputs(), &with(true)).unwrap(),
        Outcome::Executed
    ));
    r.write("src/new.rs", "fn new() { 1 }\n");
    assert!(matches!(
        h.run(&source, &inputs(), &with(true)).unwrap(),
        Outcome::Executed
    ));
}

#[test]
fn ignored_dependencies_refuse_reuse() {
    let r = fixture_repo();
    r.write(".gitignore", ".env\nbuild/\n");
    r.commit_all("ignore rules");
    r.write(".env", "TOKEN=1\n");
    r.write("build/gen.rs", "fn gen() {}\n");
    let mut h = Harness::new(&r.dir);
    let s = snap(&r);
    assert!(s.record.ignored_paths.iter().any(|p| p == ".env"));
    assert!(s.record.ignored_paths.iter().any(|p| p == "build/"));
    assert_eq!(refusal_paths(&mut h, &path_component(".env"), &s), [".env"]);
    // Under an ignored directory listed as `build/`.
    assert_eq!(
        refusal_paths(&mut h, &path_component("build/gen.rs"), &s),
        ["build/gen.rs"]
    );
    let build = Component {
        kind: "build".into(),
        version: 1,
        deps: Deps::Declared(vec![Dep::Class {
            class: Class::Source,
            glob: "/build/**".into(),
        }]),
    };
    assert_eq!(refusal_paths(&mut h, &build, &s), ["/build/**"]);
    // Editing the ignored file never yields a reusable key.
    r.write(".env", "TOKEN=2\n");
    assert_eq!(
        refusal_paths(&mut h, &path_component(".env"), &snap(&r)),
        [".env"]
    );
    // Components that read tracked files only are untouched by ignored ones.
    let other = path_component("src/other.rs");
    assert!(matches!(
        h.run(&other, &inputs(), &s).unwrap(),
        Outcome::Executed
    ));
    assert!(matches!(
        h.run(&other, &inputs(), &snap(&r)).unwrap(),
        Outcome::Reused(_)
    ));
}

#[test]
fn selection_mode_is_key_material() {
    let r = fixture_repo();
    let c = class_component(Class::Source);
    let worktree = key_of(&c, &inputs(), &snap(&r));
    let staged = key_of(
        &c,
        &inputs(),
        &snap_with(
            &r,
            Query {
                staged: true,
                ..Query::default()
            },
        ),
    );
    assert_ne!(worktree, staged, "same files, different selection");
}

#[test]
fn untracked_nested_repo_dependencies_refuse_reuse() {
    let r = fixture_repo();
    r.write("nest/x.rs", "fn x() {}\n");
    let nest = r.dir.join("nest");
    assert!(
        r.command()
            .args(["init", "-q"])
            .current_dir(&nest)
            .status()
            .unwrap()
            .success()
    );
    let mut h = Harness::new(&r.dir);
    let s = snap(&r);
    assert!(s.record.dirty.untracked.iter().any(|p| p == "nest/"));
    let nested_glob = Component {
        kind: "nest-glob".into(),
        version: 1,
        deps: Deps::Declared(vec![Dep::Class {
            class: Class::Source,
            glob: "/nest/**".into(),
        }]),
    };
    for _ in 0..2 {
        assert_eq!(
            refusal_paths(&mut h, &path_component("nest/x.rs"), &s),
            ["nest/x.rs"]
        );
        assert_eq!(
            refusal_paths(&mut h, &class_component(Class::Source), &s),
            ["/**"]
        );
        assert_eq!(refusal_paths(&mut h, &nested_glob, &s), ["/nest/**"]);
        r.write("nest/x.rs", "fn x() { 1 }\n");
    }
    let other = path_component("src/other.rs");
    assert!(matches!(
        h.run(&other, &inputs(), &s).unwrap(),
        Outcome::Executed
    ));
    assert!(matches!(
        h.run(&other, &inputs(), &snap(&r)).unwrap(),
        Outcome::Reused(_)
    ));
}

fn glob_component(class: Class, glob: &str) -> Component {
    Component {
        kind: format!("glob:{glob}"),
        version: 1,
        deps: Deps::Declared(vec![Dep::Class {
            class,
            glob: glob.into(),
        }]),
    }
}

#[test]
fn dependencies_below_a_gitlink_refuse_reuse() {
    let r = fixture_repo();
    let oid = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    for sub in ["vendor/sub", "tests/sub"] {
        r.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{oid},{sub}"),
        ]);
    }
    r.git(&["commit", "-q", "-m", "submodules"]);
    let mut h = Harness::new(&r.dir);
    // Tree sides keep the gitlink oid, so only the dependency decides the outcome.
    let s = snap_with(
        &r,
        Query {
            commit: Some("HEAD".into()),
            ..Query::default()
        },
    );
    for (c, name) in [
        (
            path_component("vendor/sub/src/lib.rs"),
            "vendor/sub/src/lib.rs",
        ),
        (glob_component(Class::Source, "/vendor/**"), "/vendor/**"),
        (
            glob_component(Class::Source, "/vendor/sub/**"),
            "/vendor/sub/**",
        ),
        (glob_component(Class::Tests, "/tests/**"), "/tests/**"),
        (glob_component(Class::Tests, "/**"), "/**"),
        (class_component(Class::Source), "/**"),
    ] {
        assert_eq!(refusal_paths(&mut h, &c, &s), [name], "{name}");
    }
    // Not reaching the gitlink: still keyed and reusable.
    for c in [
        path_component("src/other.rs"),
        glob_component(Class::Source, "/src/**"),
    ] {
        let k = key(&c, &inputs(), &s);
        assert!(k.is_ok(), "{}: {:?}", c.kind, k.err());
    }
}

#[test]
fn dependencies_below_an_included_nested_repo_refuse_reuse() {
    let r = fixture_repo();
    r.write("nest/x.rs", "fn x() {}\n");
    assert!(
        r.command()
            .args(["init", "-q"])
            .current_dir(r.path("nest"))
            .status()
            .unwrap()
            .success()
    );
    let mut h = Harness::new(&r.dir);
    let s = snap_with(
        &r,
        Query {
            include_untracked: true,
            ..Query::default()
        },
    );
    for (c, name) in [
        (path_component("nest/x.rs"), "nest/x.rs"),
        (glob_component(Class::Source, "/nest/**"), "/nest/**"),
        (class_component(Class::Source), "/**"),
    ] {
        assert_eq!(refusal_paths(&mut h, &c, &s), [name], "{name}");
    }
}
