//! Directory-source demos take their input identities from `blindhunk-repo` and reuse suite cells
//! from the component cache. Every spawn gets its own temporary `BLINDHUNK_HOME` (DEC-012).

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use blindhunk_core::report::{CacheStatus, CacheStore, Freshness, IdentityKind, Report};
use blindhunk_repo::identity;
use serde_json::Value;
use support::{BIN, GitRepo};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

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

/// A scratch directory with the native fixture copied to `copy/` and an empty `home/`.
struct Scratch {
    _tmp: tempfile::TempDir,
    copy: PathBuf,
    home: PathBuf,
}

fn scratch() -> Scratch {
    let tmp = tempfile::tempdir().unwrap();
    let (copy, home) = (tmp.path().join("copy"), tmp.path().join("home"));
    copy_tree(&repo_root().join("fixtures/retry/native"), &copy);
    Scratch {
        _tmp: tmp,
        copy: copy.canonicalize().unwrap(),
        home,
    }
}

fn demo_in(dir: &Path, home: &Path, extra: &[&str]) -> Output {
    Command::new(BIN)
        .args([
            "demo",
            "--runtime",
            "native",
            "--format",
            "json",
            "--fixture-dir",
        ])
        .arg(dir)
        .args(extra)
        .env("BLINDHUNK_HOME", home)
        .output()
        .unwrap()
}

fn report_of(out: &Output) -> (Report, Value) {
    let raw: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    (serde_json::from_value(raw.clone()).unwrap(), raw)
}

fn run(s: &Scratch, extra: &[&str]) -> Report {
    let out = demo_in(&s.copy, &s.home, extra);
    assert!(out.status.code().is_some_and(|c| c <= 1), "{out:?}");
    report_of(&out).0
}

fn append_blank_line(path: &Path) {
    let mut text = fs::read_to_string(path).unwrap();
    text.push('\n');
    fs::write(path, text).unwrap();
}

/// Component name to (status, reason) of a report's cache section.
fn components(r: &Report) -> BTreeMap<String, (CacheStatus, Option<String>)> {
    r.run
        .cache
        .as_ref()
        .expect("directory run reports run.cache")
        .components
        .iter()
        .map(|c| (c.component.clone(), (c.status, c.reason.clone())))
        .collect()
}

fn executed(r: &Report) -> Vec<String> {
    components(r)
        .into_iter()
        .filter(|(_, (s, _))| *s == CacheStatus::Executed)
        .map(|(c, _)| c)
        .collect()
}

fn history_db(home: &Path, dir: &Path) -> rusqlite::Connection {
    let root = identity::root_id(dir);
    let path = home.join("data/roots").join(root).join("history.sqlite");
    rusqlite::Connection::open(path).unwrap()
}

/// Everything judged, minus run identity and per-cell cache freshness.
fn judgments(mut raw: Value) -> Value {
    raw["run"].as_object_mut().unwrap().remove("run_id");
    raw["run"].as_object_mut().unwrap().remove("started_at");
    raw["run"].as_object_mut().unwrap().remove("cache");
    for o in raw["observations"].as_array_mut().unwrap() {
        o["freshness"] = "fresh".into();
        o["duration_ms"] = 0.into();
    }
    raw
}

#[test]
fn second_run_reuses_all_nine_cells() {
    let s = scratch();
    let first = run(&s, &[]);
    assert_eq!(executed(&first).len(), 9);
    assert!(
        components(&first)
            .values()
            .all(|(_, why)| why.as_deref() == Some("not_found"))
    );
    let second = run(&s, &[]);
    let cache = second.run.cache.as_ref().unwrap();
    assert_eq!(cache.store, CacheStore::Available);
    assert_eq!(cache.components.len(), 9);
    for c in &cache.components {
        assert_eq!(c.status, CacheStatus::Reused, "{c:?}");
        let proof = c.proof.as_ref().expect("a reuse carries its proof");
        assert_eq!(proof.source_run_id, first.run.run_id);
        assert_eq!(
            proof.matched.len(),
            3,
            "manifest, suite and production: {proof:?}"
        );
    }
    let cells: Vec<_> = second
        .observations
        .iter()
        .filter(|o| o.check_id.starts_with("cell:"))
        .collect();
    assert_eq!(cells.len(), 9);
    assert!(cells.iter().all(|o| o.freshness == Freshness::Reused));
    assert!(
        second
            .observations
            .iter()
            .filter(|o| o.check_id.starts_with("probe:"))
            .all(|o| o.freshness == Freshness::Fresh),
        "probes always run"
    );
}

#[test]
fn text_report_counts_reused_and_executed_cells() {
    let s = scratch();
    let text = || {
        let out = Command::new(BIN)
            .args(["demo", "--runtime", "native", "--fixture-dir"])
            .arg(&s.copy)
            .env("BLINDHUNK_HOME", &s.home)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let first = text();
    assert!(
        first.contains("\ncomponent cache: 0 cells reused, 9 executed\n"),
        "{first}"
    );
    assert!(!first.contains("unavailable"), "{first}");
    let second = text();
    assert!(
        second.contains("\ncomponent cache: 9 cells reused, 0 executed\n"),
        "{second}"
    );
    for root in fs::read_dir(s.home.join("cache/roots")).unwrap() {
        let dir = root.unwrap().path();
        for name in ["cache.sqlite-wal", "cache.sqlite-shm"] {
            let _ = fs::remove_file(dir.join(name));
        }
        fs::write(dir.join("cache.sqlite"), b"not a database ".repeat(300)).unwrap();
    }
    let broken = text();
    assert!(
        broken.contains("\ncomponent cache unavailable: store_error: "),
        "{broken}"
    );
    let embedded = Command::new(BIN)
        .arg("demo")
        .env("BLINDHUNK_HOME", &s.home)
        .output()
        .unwrap();
    let embedded = String::from_utf8(embedded.stdout).unwrap();
    assert!(!embedded.contains("component cache"), "{embedded}");
}

/// SQLite's messages quote the database, which is stored text: a terminal gets it escaped.
#[test]
fn a_cache_warning_prints_no_control_character() {
    let hostile = "\u{1b}[31m\nforged";
    for (damage, warning) in [
        (
            format!(
                "DELETE FROM entries; CREATE TRIGGER t BEFORE INSERT ON entries \
                 BEGIN SELECT RAISE(ABORT, '{hostile}'); END"
            ),
            "warning: component cache write failed",
        ),
        (
            format!(
                "PRAGMA writable_schema=ON; \
                 UPDATE sqlite_schema SET name = '{hostile}', sql = 'x' WHERE name = 'entries'"
            ),
            "warning: component cache unavailable",
        ),
    ] {
        let s = scratch();
        run(&s, &[]);
        cache_db(&s).execute_batch(&damage).unwrap();
        let out = Command::new(BIN)
            .args(["demo", "--runtime", "native", "--fixture-dir"])
            .arg(&s.copy)
            .env("BLINDHUNK_HOME", &s.home)
            .output()
            .unwrap();
        for (stream, start) in [
            (&out.stdout, "component cache unavailable: "),
            (&out.stderr, warning),
        ] {
            let said = String::from_utf8_lossy(stream);
            assert!(
                !said.chars().any(|c| c.is_control() && c != '\n'),
                "{said:?}"
            );
            let line = said.lines().find(|l| l.starts_with(start));
            assert!(line.is_some_and(|l| l.contains("forged")), "{said}");
        }
    }
}

/// AC-020: an input with no identity refuses reuse, and the report says why.
#[test]
fn unidentifiable_input_reexecutes_with_identity_unavailable() {
    let s = scratch();
    fs::write(
        s.copy.join("weights.bin"),
        "version https://git-lfs.github.com/spec/v1\noid sha256:0\nsize 1\n",
    )
    .unwrap();
    for _ in 0..2 {
        let report = run(&s, &[]);
        let cache = report.run.cache.unwrap();
        assert_eq!(cache.components.len(), 9);
        for c in &cache.components {
            assert_eq!(
                (c.status, c.reason.as_deref(), c.proof.is_some()),
                (CacheStatus::Executed, Some("identity_unavailable"), false),
                "{c:?}"
            );
        }
    }
}

fn cache_db(s: &Scratch) -> rusqlite::Connection {
    let root = identity::root_id(&s.copy);
    let path = s.home.join("cache/roots").join(root).join("cache.sqlite");
    rusqlite::Connection::open(path).unwrap()
}

/// A payload that passes its checksum but is no observation of the cell runs the cell again.
#[test]
fn corrupt_cached_payload_reexecutes_the_cell() {
    let s = scratch();
    run(&s, &[]);
    let changed = cache_db(&s)
        .execute(
            "UPDATE entries SET payload = ?1, bytes = 2, checksum = ?2 \
             WHERE component = 'demo-cell:old@base'",
            rusqlite::params![b"{}".as_slice(), blake3::hash(b"{}").to_hex().as_str()],
        )
        .unwrap();
    assert_eq!(changed, 1);
    let again = run(&s, &[]);
    assert_eq!(executed(&again), ["demo-cell:old@base"]);
    assert_eq!(
        components(&again)["demo-cell:old@base"].1.as_deref(),
        Some("corrupt_entry")
    );
    assert!(executed(&run(&s, &[])).is_empty(), "the entry is replaced");
}

/// Every regular file under `dir`.
#[cfg(unix)]
fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            files_under(&e.path(), out);
        } else if e.file_type().unwrap().is_file() {
            out.push(e.path());
        }
    }
}

/// No file of this process's store holds `secret`. The tests that run in the process share the
/// store, and its journals and SQLite side files come and go: one that is gone holds nothing.
#[cfg(unix)]
fn assert_home_lacks(secret: &str) {
    let home = PathBuf::from(std::env::var_os("BLINDHUNK_HOME").unwrap());
    let mut files = Vec::new();
    files_under(&home, &mut files);
    let mut read = 0;
    for file in files {
        let bytes = match fs::read(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            bytes => bytes.unwrap(),
        };
        read += 1;
        let held = bytes.windows(secret.len()).any(|w| w == secret.as_bytes());
        assert!(!held, "{} holds {secret}", file.display());
    }
    assert!(read > 0, "nothing was stored in {}", home.display());
}

/// A copy of the bundled pytest fixture, without its `.venv`, in which each named suite also has a
/// failing `test_url` that shows the URL.
fn pytest_copy_with_urls(urls: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let copy = tmp.path().join("copy");
    let from = repo_root().join("fixtures/retry/python");
    fs::create_dir(&copy).unwrap();
    for entry in fs::read_dir(&from).unwrap() {
        let entry = entry.unwrap();
        let (name, path) = (entry.file_name(), entry.path());
        if name == ".venv" {
            continue;
        } else if path.is_dir() {
            copy_tree(&path, &copy.join(name));
        } else {
            fs::copy(path, copy.join(name)).unwrap();
        }
    }
    for (suite, url) in urls {
        let file = copy.join(format!("suites/{suite}/test_retries.py"));
        let mut text = fs::read_to_string(&file).unwrap();
        text.push_str(&format!(
            "\n\ndef test_url():\n    assert str(retries(0)) == \"{url}\"\n"
        ));
        fs::write(&file, text).unwrap();
    }
    (tmp, copy)
}

/// The forms in which userinfo can reach a failure message without `redact_url` rewriting it.
#[test]
fn unrewritten_userinfo_forms_are_never_cached() {
    support::temp_home();
    use blindhunk_cli::demo::{self, Options, StageKind};
    use blindhunk_cli::fixture::FixtureSource;
    use blindhunk_core::report::RuntimeKind;
    // No scheme, JSON-escaped slashes, and cut off before the `@`: one per suite.
    let forms = [
        (
            "old",
            "//u:synthetic-pw-noscheme@h",
            "synthetic-pw-noscheme",
        ),
        (
            "candidate",
            "https:\\\\/\\\\/u:synthetic-pw-escaped@h",
            "synthetic-pw-escaped",
        ),
        (
            "restored",
            "https://deploy:synthetic-pw-cut...",
            "synthetic-pw-cut",
        ),
    ];
    let urls: Vec<(&str, &str)> = forms.iter().map(|&(suite, url, _)| (suite, url)).collect();
    let (_tmp, copy) = pytest_copy_with_urls(&urls);
    let opts = Options {
        runtime: RuntimeKind::PythonPytest,
        stages: StageKind::ALL.to_vec(),
        variant: "standard".into(),
    };
    let run = || demo::run_in(&opts, &FixtureSource::directory(&copy).unwrap()).unwrap();
    run();
    let second = run();
    for (suite, _, password) in forms {
        for production in ["base", "candidate", "corrected"] {
            let cell = format!("demo-cell:{suite}@{production}");
            let reason = components(&second)[cell.as_str()].1.clone();
            assert_eq!(reason.as_deref(), Some("url_userinfo"), "{cell}");
        }
        assert_home_lacks(password);
    }
}

/// INV-005: a cached observation holds no URL userinfo. Only pytest can put a string into an
/// assertion, and only the library runs pytest on a directory (`--fixture-dir` is native-only).
#[cfg(unix)]
#[test]
fn cached_observation_stores_no_url_userinfo() {
    support::temp_home();
    use blindhunk_cli::demo::{self, Options, StageKind};
    use blindhunk_cli::fixture::FixtureSource;
    use blindhunk_core::report::RuntimeKind;
    const PASSWORD: &str = "synthetic-pw-7f3a";
    let url = format!("https://u:{PASSWORD}@h");
    let (_tmp, copy) = pytest_copy_with_urls(&[("old", &url)]);
    let opts = Options {
        runtime: RuntimeKind::PythonPytest,
        stages: StageKind::ALL.to_vec(),
        variant: "standard".into(),
    };
    let run = || demo::run_in(&opts, &FixtureSource::directory(&copy).unwrap()).unwrap();
    let assertions = |r: &Report| -> String {
        r.observations
            .iter()
            .flat_map(|o| &o.failures)
            .filter(|f| f.test_id == "test_url")
            .map(|f| format!("{} {}\n", f.assertion, f.message))
            .collect()
    };
    let first = run();
    assert!(assertions(&first).contains(PASSWORD), "{first:?}");
    let assert_no_password = || assert_home_lacks(PASSWORD);
    assert_no_password();
    // Only the old suite's cells hold the URL: they are not stored and run again, so a reused
    // result is always what was executed.
    let second = run();
    let held = [
        "demo-cell:old@base",
        "demo-cell:old@candidate",
        "demo-cell:old@corrected",
    ];
    assert_eq!(executed(&second), held);
    for cell in held {
        let reason = components(&second)[cell].1.clone();
        assert_eq!(reason.as_deref(), Some("url_userinfo"), "{cell}");
    }
    assert!(assertions(&second).contains(PASSWORD), "{second:?}");
    assert_no_password();
    let ids = |r: &Report| -> Vec<String> {
        let findings = r.stages.iter().flat_map(|s| &s.findings);
        findings.map(|f| f.id.clone()).collect()
    };
    assert_eq!(ids(&first), ids(&second));
    assert_eq!(first.matrix, second.matrix);
    assert_eq!(first.demo_verdict, second.demo_verdict);
}

#[test]
fn suite_edit_reexecutes_exactly_three_cells() {
    let s = scratch();
    run(&s, &[]);
    append_blank_line(&s.copy.join("suites/candidate/retries.bhxt"));
    let after = run(&s, &[]);
    assert_eq!(
        executed(&after),
        [
            "demo-cell:candidate@base",
            "demo-cell:candidate@candidate",
            "demo-cell:candidate@corrected"
        ]
    );
    assert_eq!(
        components(&after)
            .values()
            .filter(|(s, _)| *s == CacheStatus::Reused)
            .count(),
        6
    );
    let third = run(&s, &[]);
    assert!(executed(&third).is_empty(), "the edit is cached in turn");
}

#[test]
fn unknown_class_edit_reexecutes_all_and_policy_edit_none() {
    let s = scratch();
    run(&s, &[]);
    fs::write(s.copy.join(".blindhunk.toml"), "[policy]\n").unwrap();
    assert!(
        executed(&run(&s, &[])).is_empty(),
        "no cell declares the policy class"
    );
    fs::write(s.copy.join(".blindhunk.toml"), "[policy]\nx = 1\n").unwrap();
    assert!(executed(&run(&s, &[])).is_empty());
    append_blank_line(&s.copy.join("requirements.toml"));
    assert_eq!(
        executed(&run(&s, &[])).len(),
        9,
        "unknown-class files key every cell"
    );
}

#[test]
fn reused_report_has_identical_judgments_and_new_run_id() {
    let s = scratch();
    let (first, first_raw) = report_of(&demo_in(&s.copy, &s.home, &[]));
    let (second, second_raw) = report_of(&demo_in(&s.copy, &s.home, &[]));
    assert_ne!(first.run.run_id, second.run.run_id);
    assert_eq!(first.stages, second.stages);
    assert_eq!(first.matrix, second.matrix);
    assert_eq!(first.coverage, second.coverage);
    assert_eq!(first.expectation, second.expectation);
    assert_eq!(first.demo_verdict, second.demo_verdict);
    assert_eq!(first.process_exit_code, second.process_exit_code);
    let findings =
        |r: &Report| -> Vec<_> { r.stages.iter().flat_map(|s| s.findings.clone()).collect() };
    assert_eq!(findings(&first), findings(&second));
    assert!(!findings(&first).is_empty());
    assert_eq!(judgments(first_raw), judgments(second_raw));
}

#[test]
fn run_manifest_records_dependency_proofs() {
    let s = scratch();
    let first = run(&s, &[]);
    let second = run(&s, &[]);
    let db = history_db(&s.home, &s.copy);
    let manifest = |run_id: &str| -> Value {
        let text: String = db
            .query_row(
                "SELECT manifest FROM runs WHERE run_id = ?1",
                [run_id],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&text).unwrap()
    };
    let m = manifest(&second.run.run_id);
    let parts = m["components"].as_array().unwrap();
    assert_eq!(parts.len(), 9);
    for c in parts {
        assert_eq!(c["status"], "reused", "{c}");
        assert_eq!(c["proof"]["source_run_id"], first.run.run_id.as_str());
        assert_eq!(c["proof"]["key"], c["key"]);
        assert_eq!(c["proof"]["matched"].as_array().unwrap().len(), 3);
    }
    let m1 = manifest(&first.run.run_id);
    assert!(
        m1["components"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["status"] == "executed" && c["proof"].is_null())
    );
    let runs: i64 = db
        .query_row("SELECT COUNT(*) FROM runs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(runs, 2);
}

#[test]
fn demo_inputs_use_snapshot_identity() {
    let s = scratch();
    let r = run(&s, &[]);
    let i = &r.run.inputs;
    assert_eq!(i.identity, IdentityKind::SnapshotV1);
    let want = |rel: &str| identity::file_digest(&fs::read(s.copy.join(rel)).unwrap());
    let rows = [
        (&i.base_production, "production/base/retries.bhx"),
        (&i.candidate_production, "production/candidate/retries.bhx"),
        (&i.corrected_production, "production/corrected/retries.bhx"),
        (&i.old_suite, "suites/old/retries.bhxt"),
        (&i.candidate_suite, "suites/candidate/retries.bhxt"),
        (&i.restored_suite, "suites/restored/retries.bhxt"),
        (&i.requirements, "requirements.toml"),
    ];
    for (digest, rel) in rows {
        assert_eq!(digest.blake3, want(rel), "{rel}");
        assert_eq!(digest.path, format!("fixture-dir/{rel}"));
    }
    assert_eq!(
        i.contracts[0].blake3,
        want("contracts/retry-preserve-zero.toml")
    );
}

/// A cache database that cannot be opened only costs the cache; the run still completes and
/// records its history (DEC-024, narrowed by DEC-026).
#[test]
fn demo_runs_when_store_unavailable() {
    let s = scratch();
    let healthy_home = tempfile::tempdir().unwrap();
    let healthy = report_of(&demo_in(&s.copy, healthy_home.path(), &[]));
    run(&s, &[]);
    let roots = s.home.join("cache/roots");
    for root in fs::read_dir(&roots).unwrap() {
        let dir = root.unwrap().path();
        for name in ["cache.sqlite-wal", "cache.sqlite-shm"] {
            let _ = fs::remove_file(dir.join(name));
        }
        fs::write(dir.join("cache.sqlite"), b"not a database ".repeat(300)).unwrap();
    }
    let out = demo_in(&s.copy, &s.home, &[]);
    let (broken, raw) = report_of(&out);
    let cache = broken.run.cache.as_ref().unwrap();
    assert_eq!(cache.store, CacheStore::Unavailable);
    assert!(
        cache
            .reason
            .as_deref()
            .is_some_and(|r| r.starts_with("store_error")),
        "{cache:?}"
    );
    assert_eq!(executed(&broken).len(), 9);
    assert!(String::from_utf8_lossy(&out.stderr).contains("component cache unavailable"));
    assert_eq!(broken.demo_verdict, healthy.0.demo_verdict);
    assert_eq!(broken.matrix, healthy.0.matrix);
    assert_eq!(
        out.status.code(),
        Some(i32::from(healthy.0.process_exit_code))
    );
    assert_eq!(judgments(raw), judgments(healthy.1));
}

/// A cache database another process holds locked degrades the cache like an unreadable one: every
/// cell executes, the reason says `store_busy`, and the history row is still written.
#[test]
fn demo_runs_when_cache_db_is_busy() {
    let s = scratch();
    let healthy = report_of(&demo_in(&s.copy, &s.home, &[])).0;
    let dir = fs::read_dir(s.home.join("cache/roots"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let lock = rusqlite::Connection::open(dir.join("cache.sqlite")).unwrap();
    lock.execute_batch(
        "PRAGMA locking_mode=EXCLUSIVE; BEGIN IMMEDIATE; CREATE TABLE busy_probe(x);",
    )
    .unwrap();
    let out = demo_in(&s.copy, &s.home, &[]);
    let (busy, _) = report_of(&out);
    let cache = busy.run.cache.as_ref().unwrap();
    assert_eq!(cache.store, CacheStore::Unavailable);
    assert!(
        cache
            .reason
            .as_deref()
            .is_some_and(|r| r.starts_with("store_busy")),
        "{cache:?}"
    );
    assert_eq!(executed(&busy).len(), 9);
    assert_eq!(busy.demo_verdict, healthy.demo_verdict);
    let runs: i64 = history_db(&s.home, &s.copy)
        .query_row(
            "SELECT count(*) FROM runs WHERE run_id = ?1",
            [&busy.run.run_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(runs, 1, "history is recorded: {out:?}");
    drop(lock);
}

/// A store that cannot open cannot take the run-history row either, so the run fails with
/// `store_error` and prints no report.
#[test]
fn demo_fails_when_store_is_unusable() {
    let s = scratch();
    fs::write(&s.home, "a regular file").unwrap();
    let out = demo_in(&s.copy, &s.home, &[]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(out.stdout.is_empty(), "no report without a usable store");
    let error: Value = serde_json::from_slice(&out.stderr).unwrap();
    let error = &error["error"];
    assert_eq!(error["code"], "store_error");
    assert_eq!(error["retryable"], false);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(s.home.to_str().unwrap()), "{message}");
    assert!(!error["remedy"].as_str().unwrap().is_empty());
    assert_eq!(fs::read(&s.home).unwrap(), b"a regular file");
}

#[test]
fn embedded_demo_writes_no_store() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let out = Command::new(BIN)
        .args(["demo", "--runtime", "native", "--format", "json"])
        .env("BLINDHUNK_HOME", &home)
        .output()
        .unwrap();
    let (r, raw) = report_of(&out);
    assert!(!home.exists(), "an embedded demo never opens the store");
    assert!(r.run.cache.is_none());
    assert!(raw["run"].get("cache").is_none());
    assert_eq!(r.run.inputs.identity, IdentityKind::ProvisionalBlake3);
    assert!(
        r.observations
            .iter()
            .all(|o| o.freshness == Freshness::Fresh)
    );
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).unwrap() {
        let path = e.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|x| x == "rs") {
            out.push(path);
        }
    }
}

/// The attribute line above the item (doc comments skipped) that contains line `at`.
fn gated_by_hooks_feature(lines: &[&str], at: usize) -> bool {
    let is_item = |l: &str| {
        let l = l.trim_start();
        [
            "fn ",
            "pub fn ",
            "pub(crate) fn ",
            "const ",
            "static ",
            "pub const ",
        ]
        .iter()
        .any(|p| l.starts_with(p))
    };
    let Some(item) = (0..=at).rev().find(|&i| is_item(lines[i])) else {
        return false;
    };
    (0..item)
        .rev()
        .map(|i| lines[i].trim())
        .take_while(|l| l.starts_with("#[") || l.starts_with("///"))
        .any(|l| l == "#[cfg(feature = \"test-hooks\")]")
}

#[test]
fn test_hooks_compiled_only_under_feature() {
    let mut files = Vec::new();
    for krate in ["blindhunk-cli", "blindhunk-repo"] {
        rust_files(
            &repo_root().join("crates").join(krate).join("src"),
            &mut files,
        );
        let manifest =
            fs::read_to_string(repo_root().join("crates").join(krate).join("Cargo.toml")).unwrap();
        let features = manifest.split("[features]").nth(1).expect("features table");
        let features = features.split("\n[").next().unwrap();
        assert!(features.contains("test-hooks"), "{krate}");
        assert!(
            !features.contains("default"),
            "{krate}: test-hooks must not be a default feature"
        );
    }
    let mut hooks = 0;
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if line.contains("BLINDHUNK_TEST_") {
                hooks += 1;
                assert!(
                    gated_by_hooks_feature(&lines, i),
                    "{}:{} names a test hook outside a cfg(feature = \"test-hooks\") item",
                    file.display(),
                    i + 1
                );
            }
        }
    }
    assert!(hooks > 0, "the pause hook exists");
}

#[test]
fn cached_report_validates_against_report_schema() {
    let schema: Value = serde_json::from_str(
        &fs::read_to_string(repo_root().join("schemas/report.v1.schema.json")).unwrap(),
    )
    .unwrap();
    let validator = jsonschema::draft202012::options().build(&schema).unwrap();
    let s = scratch();
    let (_, first) = report_of(&demo_in(&s.copy, &s.home, &[]));
    let (_, second) = report_of(&demo_in(&s.copy, &s.home, &[]));
    for (label, raw) in [("executed", &first), ("reused", &second)] {
        assert!(
            validator.is_valid(raw),
            "{label}: {:?}",
            validator.validate(raw)
        );
    }
    let mut m01 = second.clone();
    m01["run"].as_object_mut().unwrap().remove("cache");
    m01["run"]["inputs"]["identity"] = "provisional-blake3".into();
    for o in m01["observations"].as_array_mut().unwrap() {
        o["freshness"] = "fresh".into();
    }
    assert!(validator.is_valid(&m01), "{:?}", validator.validate(&m01));
    let mut bad = second;
    bad["run"]["cache"]["components"][0]["status"] = "cached".into();
    assert!(!validator.is_valid(&bad));
}

#[test]
fn variant_switch_reexecutes_overlaid_cells() {
    let s = scratch();
    run(&s, &["--variant", "standard"]);
    let mixed = run(&s, &["--variant", "mixed-block"]);
    assert_eq!(
        executed(&mixed),
        [
            "demo-cell:candidate@candidate",
            "demo-cell:old@candidate",
            "demo-cell:restored@candidate"
        ]
    );
    assert_eq!(components(&mixed).len(), 9);
    for c in &mixed.run.cache.as_ref().unwrap().components {
        let proof = c.proof.as_ref();
        assert_eq!(proof.is_some(), c.status == CacheStatus::Reused);
    }
    let fresh = tempfile::tempdir().unwrap();
    let uncached = report_of(&demo_in(
        &s.copy,
        fresh.path(),
        &["--variant", "mixed-block"],
    ))
    .0;
    assert_eq!(mixed.matrix, uncached.matrix);
    assert_eq!(mixed.stages, uncached.stages);
    assert_eq!(mixed.demo_verdict, uncached.demo_verdict);
}

#[test]
fn fixture_dir_inside_git_repo_uses_directory_root() {
    let repo = GitRepo::new();
    let dir = repo.path("fx");
    copy_tree(&repo_root().join("fixtures/retry/native"), &dir);
    repo.commit_all("fixture");
    let dir = dir.canonicalize().unwrap();
    let home = repo.tmp.path().join("home");
    let first = report_of(&demo_in(&dir, &home, &[])).0;
    assert_eq!(executed(&first).len(), 9);
    let roots: Vec<String> = fs::read_dir(home.join("data/roots"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(
        roots,
        [identity::root_id(&dir)],
        "root ID is the directory hash of D"
    );
    assert!(executed(&report_of(&demo_in(&dir, &home, &[])).0).is_empty());
    append_blank_line(&dir.join("suites/restored/retries.bhxt"));
    let after = report_of(&demo_in(&dir, &home, &[])).0;
    assert_eq!(
        executed(&after).len(),
        3,
        "an uncommitted edit counts: {:?}",
        executed(&after)
    );
    assert!(
        executed(&after)
            .iter()
            .all(|c| c.starts_with("demo-cell:restored@"))
    );
}

#[test]
fn fixture_dir_tests_never_touch_real_store() {
    let s = scratch();
    let sentinel = tempfile::tempdir().unwrap();
    let out = Command::new(BIN)
        .args([
            "demo",
            "--runtime",
            "native",
            "--format",
            "json",
            "--fixture-dir",
        ])
        .arg(&s.copy)
        .env("HOME", sentinel.path())
        .env("XDG_DATA_HOME", sentinel.path().join("data"))
        .env("XDG_CACHE_HOME", sentinel.path().join("cache"))
        .env("BLINDHUNK_HOME", &s.home)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        fs::read_dir(sentinel.path()).unwrap().count(),
        0,
        "the real store location stays empty"
    );
    assert!(
        s.home.join("cache/roots").is_dir(),
        "the store went to BLINDHUNK_HOME"
    );
}

#[test]
fn fixture_dir_spawns_set_blindhunk_home() {
    let mut files = Vec::new();
    rust_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests"),
        &mut files,
    );
    let (mut files_seen, mut spawns_seen) = (0, 0);
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        let names_flag =
            |l: &str| l.contains("\"--fixture-dir\"") && !l.trim_start().starts_with("//");
        if !text.lines().any(names_flag) {
            continue;
        }
        files_seen += 1;
        // Every spawn statement of such a file, not just one per file, carries its own home.
        for (at, _) in text.match_indices(concat!("Command::", "new(BIN)")) {
            spawns_seen += 1;
            let statement = text[at..].split(';').next().unwrap();
            assert!(
                statement.contains(".env(\"BLINDHUNK_HOME\""),
                "{}: a spawn without BLINDHUNK_HOME: {}",
                file.display(),
                statement.lines().next().unwrap()
            );
        }
    }
    assert!(
        files_seen >= 4 && spawns_seen >= 8,
        "scanned {files_seen} files, {spawns_seen} spawns"
    );
}

#[test]
fn runner_build_change_reexecutes_all_cells() {
    let s = scratch();
    run(&s, &[]);
    let dir = s.copy.parent().unwrap();
    let same = dir.join("blindhunk-same");
    fs::copy(BIN, &same).unwrap();
    let rebuilt = dir.join("blindhunk-rebuilt");
    fs::copy(BIN, &rebuilt).unwrap();
    let mut bytes = fs::read(&rebuilt).unwrap();
    bytes.push(0);
    fs::write(&rebuilt, bytes).unwrap();
    let with = |bin: &Path| {
        let out = Command::new(bin)
            .args([
                "demo",
                "--runtime",
                "native",
                "--format",
                "json",
                "--fixture-dir",
            ])
            .arg(&s.copy)
            .env("BLINDHUNK_HOME", &s.home)
            .output()
            .unwrap();
        report_of(&out).0
    };
    assert!(executed(&with(&same)).is_empty(), "identical bytes reuse");
    let after = with(&rebuilt);
    assert_eq!(
        executed(&after).len(),
        9,
        "another evaluator build re-executes every cell"
    );
    assert!(
        components(&after)
            .values()
            .all(|(_, why)| why.as_deref() == Some("not_found"))
    );
}

/// Writes an executable script under a temporary name, syncs and closes it, then renames it into
/// place, so no spawn ever sees a half-written file.
#[cfg(unix)]
fn script(path: &Path, body: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp-script");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o755)
        .open(&tmp)
        .unwrap();
    file.write_all(format!("#!/bin/sh\n{body}\n").as_bytes())
        .unwrap();
    file.sync_all().unwrap();
    drop(file);
    fs::rename(&tmp, path).unwrap();
}

/// Runs a spawn that must succeed again while it fails: another test thread forking while a script
/// is being written leaves the file briefly "text file busy" (os error 26), which passes in a moment.
#[cfg(unix)]
fn until_spawned<T>(mut spawn: impl FnMut() -> Option<T>) -> Option<T> {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::time::Instant::now() < end {
        if let Some(done) = spawn() {
            return Some(done);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    spawn()
}

#[cfg(unix)]
#[test]
fn runner_identity_tracks_interpreter_node_and_versions() {
    support::temp_home();
    use blindhunk_cli::runtime::{Runtime, python::Python, typescript::Typescript};
    use std::time::Duration;
    let tmp = tempfile::tempdir().unwrap();
    let t = Duration::from_secs(60);
    // A fake interpreter whose "installed distributions" are the `*.dist-info` names in `site`.
    let site = tmp.path().join("site");
    fs::create_dir(&site).unwrap();
    let py = |name: &str, version: &str, comment: &str| {
        let path = tmp.path().join(name);
        script(
            &path,
            &format!(
                "echo {version}; for d in {}/*.dist-info; do [ -e \"$d\" ] && basename \"$d\" .dist-info; done; true # {comment}",
                site.display()
            ),
        );
        until_spawned(|| Python::with_runner(path.clone(), t).identity())
            .expect("fake interpreter is usable")
    };
    let base = py("python-a", "8.1", "");
    assert_eq!(base, py("python-a", "8.1", ""));
    assert_ne!(
        base.env,
        py("python-b", "8.1", "").env,
        "another interpreter path"
    );
    assert_ne!(
        base.version,
        py("python-a", "8.2", "").version,
        "another pytest"
    );
    assert_ne!(
        base.env,
        py("python-a", "8.1", "rebuilt").env,
        "another interpreter binary"
    );
    assert!(base.version.contains("8.1"));
    fs::create_dir(site.join("plugin-1.0.dist-info")).unwrap();
    let installed = py("python-a", "8.1", "");
    assert_eq!(installed.version, base.version);
    assert_ne!(installed.env, base.env, "an installed distribution");
    fs::rename(
        site.join("plugin-1.0.dist-info"),
        site.join("plugin-1.1.dist-info"),
    )
    .unwrap();
    let changed = py("python-a", "8.1", "");
    assert_ne!(changed.env, installed.env, "a changed distribution version");

    let vitest = tmp.path().join("vitest");
    fs::create_dir(&vitest).unwrap();
    fs::write(vitest.join("vitest.mjs"), "").unwrap();
    let package = |v: &str| {
        fs::write(
            vitest.join("package.json"),
            format!("{{\"version\":\"{v}\"}}"),
        )
        .unwrap()
    };
    let lock = tmp.path().join(".package-lock.json");
    let ts = |name: &str, node: &str, comment: &str| {
        let path = tmp.path().join(name);
        script(&path, &format!("echo {node} # {comment}"));
        Typescript::with_runner(path, &vitest, t).identity()
    };
    let spawned = |name: &str, node: &str, comment: &str| {
        until_spawned(|| ts(name, node, comment)).expect("fake node is usable")
    };
    package("3.0.0");
    assert!(
        ts("node-a", "v22.18.0", "").is_none(),
        "no lock state: never cached"
    );
    fs::write(&lock, "{\"packages\":{}}").unwrap();
    let ts = spawned;
    let base = ts("node-a", "v22.18.0", "");
    assert_eq!(base, ts("node-a", "v22.18.0", ""));
    assert_ne!(
        base.env,
        ts("node-b", "v22.18.0", "").env,
        "another node path"
    );
    assert_ne!(
        base.version,
        ts("node-a", "v24.1.0", "").version,
        "another node version"
    );
    let rebuilt = ts("node-a", "v22.18.0", "rebuilt");
    assert_eq!(rebuilt.version, base.version);
    assert_ne!(
        rebuilt.env, base.env,
        "same node path and version, other binary bytes"
    );
    fs::write(&lock, "{\"packages\":{\"x\":{}}}").unwrap();
    let relocked = ts("node-a", "v22.18.0", "");
    assert_eq!(relocked.version, base.version);
    assert_ne!(relocked.env, base.env, "an edited lock file");
    package("3.1.0");
    assert_ne!(
        base.version,
        ts("node-a", "v22.18.0", "").version,
        "another vitest version"
    );
    let unusable = Python::with_runner(tmp.path().join("missing"), t);
    assert!(
        unusable.identity().is_none(),
        "an unavailable runner is never cached"
    );
}

#[cfg(unix)]
#[test]
fn python_identity_tracks_the_interpreter_version() {
    support::temp_home();
    use blindhunk_cli::runtime::{Runtime, python::Python};
    let tmp = tempfile::tempdir().unwrap();
    let (fake, version) = (tmp.path().join("python"), tmp.path().join("version"));
    let real = repo_root().join("fixtures/retry/python/.venv/bin/python");
    // The real interpreter runs the real probe; only the version it reports changes, so the
    // script's own bytes and the installed packages stay the same.
    script(
        &fake,
        &format!(
            "exec '{}' -I -B -c 'import sys; sys.version = open(sys.argv[1]).read(); exec(sys.argv[2])' '{}' \"$4\"",
            real.display(),
            version.display()
        ),
    );
    let identity = |v: &str| {
        fs::write(&version, v).unwrap();
        let timeout = std::time::Duration::from_secs(60);
        until_spawned(|| Python::with_runner(fake.clone(), timeout).identity())
            .expect("the interpreter is usable")
    };
    let base = identity("3.12.1");
    assert_eq!(base, identity("3.12.1"));
    let patched = identity("3.12.2");
    assert_eq!(patched.version, base.version);
    assert_ne!(patched.env, base.env, "another interpreter version");
}

#[cfg(unix)]
#[test]
fn python_runner_disables_plugin_autoload() {
    support::temp_home();
    use blindhunk_cli::fixture::{self, FixtureSource};
    use blindhunk_cli::runtime::{Runtime, python::Python};
    use blindhunk_core::report::RuntimeKind;
    let tmp = tempfile::tempdir().unwrap();
    let seen = tmp.path().join("seen");
    let fake = tmp.path().join("python");
    script(
        &fake,
        &format!(
            "for a in \"$@\"; do [ \"$a\" = -c ] && {{ echo 9.2.0; exit 0; }}; done\necho \"autoload=$PYTEST_DISABLE_PLUGIN_AUTOLOAD\" > {}\nexit 1",
            seen.display()
        ),
    );
    let fx = fixture::load(
        RuntimeKind::PythonPytest,
        "standard",
        &FixtureSource::Embedded,
    )
    .unwrap();
    let rt = Python::with_runner(fake, std::time::Duration::from_secs(60));
    rt.run_suite(&fx, fx.production("base"), fx.suite("old"));
    assert_eq!(fs::read_to_string(seen).unwrap(), "autoload=1\n");
}

/// A non-UTF-8 `--output` name once panicked the demo (exit 101, no report) while it recorded argv.
#[test]
fn non_utf8_output_name_still_reports_and_records_history() {
    use std::os::unix::ffi::OsStrExt;
    let s = scratch();
    let output = s
        .home
        .parent()
        .unwrap()
        .join(std::ffi::OsStr::from_bytes(b"report-\xff\xfe.json"));
    let out = Command::new(BIN)
        .args([
            "demo",
            "--runtime",
            "native",
            "--format",
            "json",
            "--fixture-dir",
        ])
        .arg(&s.copy)
        .arg("--output")
        .arg(&output)
        .env("BLINDHUNK_HOME", &s.home)
        .output()
        .unwrap();
    assert!(out.status.code().is_some_and(|c| c <= 1), "{out:?}");
    let report: Report = serde_json::from_slice(&fs::read(&output).unwrap()).unwrap();
    let runs: i64 = history_db(&s.home, &s.copy)
        .query_row(
            "SELECT COUNT(*) FROM runs WHERE run_id = ?1",
            [&report.run.run_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(runs, 1);
}
