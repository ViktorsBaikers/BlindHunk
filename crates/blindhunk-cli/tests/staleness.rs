//! EDGE-003: an input edited while the demo runs makes the observations resting on it stale.
//! Needs the pause hooks: `cargo test -p blindhunk-cli --features test-hooks`.
#![cfg(feature = "test-hooks")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use blindhunk_core::report::{CacheStatus, CheckStatus, Freshness, Report, State};
use blindhunk_repo::identity;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");
const OLD_SUITE: &str = "suites/old/retries.bhxt";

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

struct Paused {
    _tmp: tempfile::TempDir,
    copy: PathBuf,
    home: PathBuf,
    hook: PathBuf,
    child: Child,
}

/// Starts a demo on a fresh copy of the native fixture; `load_pause` also pauses it between the
/// snapshot and the fixture load.
fn start(prepare: impl FnOnce(&Path), load_pause: bool) -> Paused {
    let tmp = tempfile::tempdir().unwrap();
    let (copy, home, hook) = (
        tmp.path().join("copy"),
        tmp.path().join("home"),
        tmp.path().join("hook"),
    );
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/retry/native"),
        &copy,
    );
    fs::create_dir(&hook).unwrap();
    let copy = copy.canonicalize().unwrap();
    prepare(&copy);
    let child = std::process::Command::new(BIN)
        .env("BLINDHUNK_HOME", &home)
        .env("BLINDHUNK_TEST_PAUSE_DIR", &hook)
        .envs(load_pause.then_some(("BLINDHUNK_TEST_PAUSE_LOAD_DIR", &hook)))
        .args([
            "demo",
            "--runtime",
            "native",
            "--format",
            "json",
            "--fixture-dir",
        ])
        .arg(&copy)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    Paused {
        _tmp: tmp,
        copy,
        home,
        hook,
        child,
    }
}

impl Paused {
    /// Waits until the demo signals `signal`.
    fn wait_for(&self, signal: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !self.hook.join(signal).exists() {
            assert!(
                Instant::now() < deadline,
                "the demo never signalled {signal}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn resume(&self, signal: &str) {
        fs::write(self.hook.join(format!("{signal}.resume")), b"").unwrap();
    }

    fn append_blank_line(&self, rel: &str) -> Vec<u8> {
        let path = self.copy.join(rel);
        let original = fs::read(&path).unwrap();
        let mut edited = original.clone();
        edited.push(b'\n');
        fs::write(path, edited).unwrap();
        original
    }

    /// Finishes the run; returns exit code, stderr and the report.
    fn finish(self) -> (i32, String, Report, Paused2) {
        let Self {
            _tmp,
            copy,
            home,
            child,
            ..
        } = self;
        let out = child.wait_with_output().unwrap();
        let report = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        (
            out.status.code().unwrap(),
            stderr,
            report,
            Paused2 { _tmp, copy, home },
        )
    }
}

/// What survives the run: the store the demo wrote.
struct Paused2 {
    _tmp: tempfile::TempDir,
    copy: PathBuf,
    home: PathBuf,
}

impl Paused2 {
    fn cached(&self) -> Vec<String> {
        let db = self
            .home
            .join("cache/roots")
            .join(identity::root_id(&self.copy))
            .join("cache.sqlite");
        let conn = rusqlite::Connection::open(db).unwrap();
        let mut stmt = conn
            .prepare("SELECT component FROM entries ORDER BY component")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn manifest(&self, run_id: &str) -> Value {
        let db = self
            .home
            .join("data/roots")
            .join(identity::root_id(&self.copy))
            .join("history.sqlite");
        let conn = rusqlite::Connection::open(db).unwrap();
        let text: String = conn
            .query_row(
                "SELECT manifest FROM runs WHERE run_id = ?1",
                [run_id],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&text).unwrap()
    }
}

fn stale_cells(r: &Report) -> Vec<&str> {
    r.observations
        .iter()
        .filter(|o| o.check_id.starts_with("cell:") && o.status == CheckStatus::Stale)
        .map(|o| o.check_id.as_str())
        .collect()
}

/// Every stale cell says so everywhere it is reported, and names `path`.
fn assert_stale_everywhere(r: &Report, after: &Paused2, stale: &[&str], path: &str) {
    let remedy = format!("input changed during run: {path}; rerun");
    for o in r
        .observations
        .iter()
        .filter(|o| o.check_id.starts_with("cell:"))
    {
        let is_stale = stale.contains(&o.check_id.as_str());
        assert_eq!(o.status == CheckStatus::Stale, is_stale, "{}", o.check_id);
        assert_eq!(o.freshness == Freshness::Stale, is_stale, "{}", o.check_id);
        if is_stale {
            assert_eq!(o.remedy.as_deref(), Some(remedy.as_str()), "{}", o.check_id);
        }
    }
    assert_eq!(r.demo_verdict.state, State::Inconclusive);
    assert_eq!(r.process_exit_code, 2);
    // The expectation check of each stale cell carries the same remedy into the verdict.
    for id in stale {
        let check = id.replacen("cell:", "expect:cell:", 1);
        let reason = r
            .demo_verdict
            .reasons
            .iter()
            .find(|x| x.check_id.as_deref() == Some(check.as_str()))
            .unwrap_or_else(|| panic!("no reason for {check}: {:?}", r.demo_verdict.reasons));
        assert_eq!(reason.remedy.as_deref(), Some(remedy.as_str()), "{check}");
        assert_eq!(reason.message, format!("check {check} is stale"));
    }
    // A stale cell is reported executed, with no proof, in the report and in the manifest.
    let cache = r.run.cache.as_ref().unwrap();
    let manifest = after.manifest(&r.run.run_id);
    for c in &cache.components {
        let id = c.component.replacen("demo-cell:", "cell:", 1);
        if stale.contains(&id.as_str()) {
            assert_eq!(
                (c.status, c.reason.as_deref()),
                (CacheStatus::Executed, Some("stale"))
            );
            assert!(c.proof.is_none(), "{c:?}");
            let m = manifest["components"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["component"] == c.component.as_str())
                .unwrap();
            assert_eq!(m["status"], "executed");
            assert!(m["proof"].is_null(), "{m}");
        }
    }
    let cached = after.cached();
    assert!(
        cached
            .iter()
            .all(|c| !stale.contains(&c.replacen("demo-cell:", "cell:", 1).as_str())),
        "a stale cell is never cached: {cached:?}"
    );
    assert_eq!(
        cached.len(),
        9 - stale.len(),
        "the other cells are stored: {cached:?}"
    );
}

#[test]
fn mid_run_suite_edit_marks_stale_inconclusive_exit_two() {
    let run = start(|_| {}, false);
    run.wait_for("paused");
    run.append_blank_line(OLD_SUITE);
    run.resume("paused");
    let (code, stderr, report, after) = run.finish();
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stderr.contains(&format!("input changed during run: {OLD_SUITE}")),
        "{stderr}"
    );
    let stale = ["cell:old@base", "cell:old@candidate", "cell:old@corrected"];
    assert_eq!(stale_cells(&report), stale);
    assert_stale_everywhere(&report, &after, &stale, OLD_SUITE);
}

#[test]
fn mid_run_production_edit_marks_dependent_cells_stale() {
    let path = "production/candidate/retries.bhx";
    let run = start(|_| {}, false);
    run.wait_for("paused");
    run.append_blank_line(path);
    run.resume("paused");
    let (code, stderr, report, after) = run.finish();
    assert_eq!(code, 2, "{stderr}");
    let stale = [
        "cell:old@candidate",
        "cell:candidate@candidate",
        "cell:restored@candidate",
    ];
    assert_eq!(stale_cells(&report), stale);
    assert_stale_everywhere(&report, &after, &stale, path);
    // AC-012: every probe runs a production, so no probe result survives the edit.
    let probes: Vec<_> = report
        .observations
        .iter()
        .filter(|o| o.check_id.starts_with("probe:"))
        .collect();
    assert!(!probes.is_empty());
    for o in probes {
        assert_eq!(
            (o.status, o.freshness),
            (CheckStatus::Stale, Freshness::Stale),
            "{}",
            o.check_id
        );
    }
}

#[test]
fn edit_between_snapshot_and_load_is_stale_even_when_reverted() {
    let path = "suites/restored/retries.bhxt";
    let run = start(|_| {}, true);
    run.wait_for("loading");
    // The fixture is loaded from the edited bytes, and the file is back to the snapshot's bytes
    // before any later check can see it: only comparing what was loaded catches this.
    let original = run.append_blank_line(path);
    run.resume("loading");
    run.wait_for("paused");
    fs::write(run.copy.join(path), original).unwrap();
    run.resume("paused");
    let (code, stderr, report, after) = run.finish();
    assert_eq!(code, 2, "{stderr}");
    let stale = [
        "cell:restored@base",
        "cell:restored@candidate",
        "cell:restored@corrected",
    ];
    assert_eq!(stale_cells(&report), stale);
    assert_stale_everywhere(&report, &after, &stale, path);
}

#[test]
fn mid_run_contract_edit_at_any_path_is_stale() {
    let path = "moved-contract.bhx";
    let run = start(
        |copy| {
            fs::rename(
                copy.join("contracts/retry-preserve-zero.toml"),
                copy.join(path),
            )
            .unwrap();
            let manifest = fs::read_to_string(copy.join("fixture.toml")).unwrap();
            let moved = manifest.replace("contracts/retry-preserve-zero.toml", path);
            assert_ne!(moved, manifest);
            fs::write(copy.join("fixture.toml"), moved).unwrap();
        },
        false,
    );
    run.wait_for("paused");
    run.append_blank_line(path);
    run.resume("paused");
    let (code, stderr, report, after) = run.finish();
    assert_eq!(code, 2, "{stderr}");
    let all: Vec<String> = report
        .matrix
        .cells
        .iter()
        .map(|c| format!("cell:{}", c.cell_id))
        .collect();
    let all: Vec<&str> = all.iter().map(String::as_str).collect();
    assert_eq!(
        stale_cells(&report),
        all,
        "a contract every observation rests on"
    );
    assert_stale_everywhere(&report, &after, &all, path);
}

#[test]
fn edit_of_the_manifest_between_snapshot_and_load_is_stale() {
    let path = "fixture.toml";
    let run = start(|_| {}, true);
    run.wait_for("loading");
    let original = run.append_blank_line(path);
    run.resume("loading");
    run.wait_for("paused");
    fs::write(run.copy.join(path), original).unwrap();
    run.resume("paused");
    let (code, stderr, report, after) = run.finish();
    assert_eq!(code, 2, "{stderr}");
    let all: Vec<String> = report
        .matrix
        .cells
        .iter()
        .map(|c| format!("cell:{}", c.cell_id))
        .collect();
    let all: Vec<&str> = all.iter().map(String::as_str).collect();
    assert_eq!(stale_cells(&report), all, "every cell reads the manifest");
    assert_stale_everywhere(&report, &after, &all, path);
}

/// Controls: an unedited run, and one whose input is rewritten with the same bytes (new mtime),
/// have nothing stale and cache every cell.
fn assert_all_fresh(run: Paused) {
    let (code, stderr, report, after) = run.finish();
    assert!(!stderr.contains("input changed during run"), "{stderr}");
    assert_eq!(stale_cells(&report), Vec::<&str>::new(), "{stderr}");
    assert!(
        report
            .observations
            .iter()
            .all(|o| o.status != CheckStatus::Stale && o.freshness != Freshness::Stale)
    );
    assert_ne!(report.demo_verdict.state, State::Inconclusive, "{stderr}");
    assert_ne!(code, 2, "{stderr}");
    assert_eq!(after.cached().len(), 9, "{:?}", after.cached());
}

#[test]
fn run_without_an_edit_has_nothing_stale() {
    let run = start(|_| {}, true);
    run.wait_for("loading");
    run.resume("loading");
    run.wait_for("paused");
    run.resume("paused");
    assert_all_fresh(run);
}

#[test]
fn rewriting_the_same_bytes_stays_fresh() {
    let run = start(|_| {}, true);
    run.wait_for("loading");
    run.resume("loading");
    run.wait_for("paused");
    let path = run.copy.join(OLD_SUITE);
    let before = fs::metadata(&path).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    fs::write(&path, fs::read(&path).unwrap()).unwrap();
    assert_ne!(fs::metadata(&path).unwrap().modified().unwrap(), before);
    run.resume("paused");
    assert_all_fresh(run);
}
