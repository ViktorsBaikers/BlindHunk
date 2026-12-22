use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");

fn bh(args: &[&str]) -> Output {
    Command::new(BIN)
        .env("BLINDHUNK_HOME", tempfile::tempdir().unwrap().path())
        .args(args)
        .output()
        .expect("spawn blindhunk")
}

fn native_report(extra: &[&str]) -> Value {
    let out = bh(&[&["demo", "--format", "json"], extra].concat());
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

/// Drops the volatile fields and masks machine paths.
fn normalize(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for k in ["run_id", "started_at", "duration_ms", "replay"] {
                m.remove(k);
            }
            m.values_mut().for_each(normalize);
        }
        Value::Array(a) => a.iter_mut().for_each(normalize),
        Value::String(s) if s.starts_with('/') => *s = "<path>".into(),
        _ => {}
    }
}

fn finding_ids(report: &Value) -> Vec<String> {
    report["stages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["findings"].as_array().unwrap())
        .map(|f| f["id"].as_str().unwrap().to_owned())
        .collect()
}

type Mutation = fn(&mut Value);

struct Sentinel {
    _dir: tempfile::TempDir,
    exe: PathBuf,
    marker: PathBuf,
}

impl Sentinel {
    #[cfg(unix)]
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (exe, marker) = (dir.path().join("sentinel"), dir.path().join("ran"));
        fs::write(&exe, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            _dir: dir,
            exe,
            marker,
        }
    }

    #[cfg(not(unix))]
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self {
            exe: dir.path().join("sentinel"),
            marker: dir.path().join("ran"),
            _dir: dir,
        }
    }

    fn replay(&self, file: &Path, extra: &[&str]) -> Output {
        let home = tempfile::tempdir().unwrap();
        let out = Command::new(BIN)
            .env("BLINDHUNK_HOME", home.path())
            .args(["demo", "--replay"])
            .arg(file)
            .args(extra)
            .env("BLINDHUNK_PYTHON", &self.exe)
            .env("BLINDHUNK_NODE", &self.exe)
            .output()
            .unwrap();
        assert!(!self.marker.exists(), "replay executed an interpreter");
        out
    }
}

fn stored(dir: &Path, name: &str, report: &Value) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, serde_json::to_vec(report).unwrap()).unwrap();
    path
}

fn error_code(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(out.stdout.is_empty());
    let v: Value = serde_json::from_slice(&out.stderr).unwrap();
    v["error"]["code"].as_str().unwrap().to_owned()
}

#[test]
fn replay_marks_replay_and_runs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let sentinel = Sentinel::new();
    let mut report = native_report(&[]);
    report["run"]["runtime"] = "python-pytest".into();
    report["process_exit_code"] = 1.into();
    let file = stored(dir.path(), "r.json", &report);

    let out = sentinel.replay(&file, &["--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let replayed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(replayed["replay"]["source_run_id"], report["run"]["run_id"]);
    assert!(
        replayed["replay"]["replayed_at"]
            .as_str()
            .is_some_and(|t| t.ends_with('Z'))
    );
    let (mut a, mut b) = (replayed.clone(), report.clone());
    normalize(&mut a);
    normalize(&mut b);
    assert_eq!(a, b, "replay changes nothing but the replay field");

    let out = sentinel.replay(&file, &[]);
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    let id = report["run"]["run_id"].as_str().unwrap();
    assert!(text.starts_with("REPLAY"), "{text}");
    assert!(text.lines().next().unwrap().contains(id));
    assert!(text.contains("demo verdict:"));

    let out_path = dir.path().join("out.txt");
    let out = sentinel.replay(&file, &["--output", out_path.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    assert!(fs::read_to_string(&out_path).unwrap().starts_with("REPLAY"));
}

#[test]
fn replay_rejects_schema_invalid_report() {
    let dir = tempfile::tempdir().unwrap();
    let sentinel = Sentinel::new();
    let base = native_report(&[]);
    let mutations: [(&str, Mutation); 4] = [
        ("run.variant", |r| {
            r["run"].as_object_mut().unwrap().remove("variant");
        }),
        ("observation remedy", |r| {
            r["observations"][0]
                .as_object_mut()
                .unwrap()
                .remove("remedy");
        }),
        ("matrix type", |r| r["matrix"] = "none".into()),
        ("exit code range", |r| r["process_exit_code"] = 999.into()),
    ];
    for (name, mutate) in mutations {
        let mut report = base.clone();
        mutate(&mut report);
        let file = stored(dir.path(), "bad.json", &report);
        let out = sentinel.replay(&file, &["--json"]);
        assert_eq!(error_code(&out), "invalid_replay", "{name}");
    }
}

#[test]
fn replay_rejects_malformed_and_wrong_version() {
    let dir = tempfile::tempdir().unwrap();
    let sentinel = Sentinel::new();
    let base = native_report(&[]);
    let raw = |name: &str, bytes: &[u8]| {
        let p = dir.path().join(name);
        fs::write(&p, bytes).unwrap();
        p
    };
    let text = serde_json::to_string(&base).unwrap();
    let files = [
        raw("truncated.json", &text.as_bytes()[..text.len() / 2]),
        raw("empty.json", b""),
        raw("array.json", b"[]"),
        raw("binary.json", &[0xff, 0xfe, 0x00]),
        raw("huge.json", &vec![b' '; 16 * 1024 * 1024 + 1]),
        dir.path().join("missing.json"),
    ];
    for file in &files {
        let out = sentinel.replay(file, &["--json"]);
        assert_eq!(error_code(&out), "invalid_replay", "{}", file.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let fifo = dir.path().join("fifo.json");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c` is a valid NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let home = tempfile::tempdir().unwrap();
        let mut child = Command::new(BIN)
            .env("BLINDHUNK_HOME", home.path())
            .args(["demo", "--json", "--replay"])
            .arg(&fifo)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while child.try_wait().unwrap().is_none() {
            if std::time::Instant::now() > end {
                child.kill().unwrap();
                panic!("replay of a FIFO blocked");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            error_code(&child.wait_with_output().unwrap()),
            "invalid_replay"
        );
    }
    for version in [Value::from(2), Value::from(0), "1".into(), Value::Null] {
        let mut report = base.clone();
        report["schema_version"] = version.clone();
        let file = stored(dir.path(), "version.json", &report);
        let out = sentinel.replay(&file, &["--json"]);
        assert_eq!(error_code(&out), "invalid_replay", "{version}");
    }
    let file = stored(dir.path(), "ok.json", &base);
    for extra in [
        &["--runtime", "native"][..],
        &["--stage", "broken"],
        &["--variant", "standard"],
        &["--fixture-dir", "."],
    ] {
        let out = sentinel.replay(&file, &[&["--json"], extra].concat());
        assert_eq!(error_code(&out), "conflicting_arguments", "{extra:?}");
    }
    let out = sentinel.replay(
        &file,
        &["--format", "json", "--no-color", "--offline", "--no-input"],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

#[test]
fn native_ten_runs_identical_normalized() {
    let runs: Vec<Value> = (0..10).map(|_| native_report(&[])).collect();
    let run_ids: BTreeSet<&str> = runs
        .iter()
        .map(|r| r["run"]["run_id"].as_str().unwrap())
        .collect();
    assert_eq!(run_ids.len(), 10, "raw reports differ in run_id");
    let ids = finding_ids(&runs[0]);
    assert!(!ids.is_empty());
    let normalized: Vec<Value> = runs
        .iter()
        .map(|r| {
            assert_eq!(finding_ids(r), ids);
            let mut r = r.clone();
            normalize(&mut r);
            r
        })
        .collect();
    assert!(normalized.windows(2).all(|w| w[0] == w[1]));
}

#[test]
fn offline_and_no_input_are_noops() {
    let mut plain = native_report(&[]);
    let mut flagged = native_report(&["--offline", "--no-input"]);
    normalize(&mut plain);
    normalize(&mut flagged);
    assert_eq!(plain, flagged);
}

#[test]
fn renderers_only_project_core_verdicts() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for file in ["render.rs", "replay.rs"] {
        let text = fs::read_to_string(src.join(file)).expect(file);
        for banned in [
            "verdict::evaluate",
            "EvaluationInput",
            "Verdict {",
            "Verdict::",
        ] {
            assert!(!text.contains(banned), "{file} must not use `{banned}`");
        }
    }
}

#[test]
fn replay_never_enters_the_demo_engine() {
    use blindhunk_cli::cli::{Cli, Command};
    use blindhunk_cli::{demo, execute};
    use clap::Parser;
    let dir = tempfile::tempdir().unwrap();
    let file = stored(dir.path(), "r.json", &native_report(&[]));
    let run = |extra: &[&str]| {
        let argv = [&["blindhunk", "demo"][..], extra].concat();
        let Command::Demo(args) = Cli::try_parse_from(argv).unwrap().command else {
            unreachable!()
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = execute(&args, &mut out, &mut err).unwrap();
        (code, String::from_utf8(out).unwrap())
    };
    let before = demo::executions();
    let (code, text) = run(&["--replay", file.to_str().unwrap()]);
    assert_eq!(code, 0);
    assert!(text.starts_with("REPLAY"), "{text}");
    assert_eq!(demo::executions(), before, "replay re-ran the demo");
    run(&[]);
    assert_eq!(
        demo::executions(),
        before + 1,
        "control: a real run is counted"
    );
}
