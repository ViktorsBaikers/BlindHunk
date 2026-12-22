use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Output};

use blindhunk_cli::render;
use blindhunk_core::report::Report;

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");

fn demo(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(["demo", "--runtime", "native"])
        .args(args)
        .env_remove("NO_COLOR")
        .output()
        .expect("spawn blindhunk")
}

fn json_report(args: &[&str]) -> Report {
    let out = demo(&[&["--format", "json"], args].concat());
    serde_json::from_slice(&out.stdout).expect("json report")
}

fn text(args: &[&str]) -> String {
    let out = demo(&[&["--format", "text"], args].concat());
    assert_eq!(out.status.code(), Some(0));
    String::from_utf8(out.stdout).expect("utf8")
}

fn blocks(out: &str) -> Vec<&str> {
    let starts: Vec<usize> = out
        .match_indices("\n  finding ")
        .map(|(i, _)| i + 1)
        .collect();
    let end = out.find("\ncoverage ").expect("coverage") + 1;
    starts
        .iter()
        .enumerate()
        .map(|(i, &s)| &out[s..starts.get(i + 1).copied().unwrap_or(end)])
        .collect()
}

fn json(v: &impl serde::Serialize) -> String {
    serde_json::to_string(v).unwrap()
}

#[test]
fn text_broken_shows_every_evidence_item() {
    let report = json_report(&["--stage", "broken"]);
    let out = text(&["--stage", "broken", "--no-color"]);
    let findings = &report.stages[0].findings;
    let blocks = blocks(&out);
    assert_eq!(blocks.len(), findings.len());
    assert!(findings.iter().any(|f| {
        !f.rollback
            .as_ref()
            .unwrap()
            .violated_requirement_ids
            .is_empty()
    }));
    for (f, block) in findings.iter().zip(blocks) {
        let w = f.witness.as_ref().expect("witness");
        let fa = f.failing_assertion.as_ref().expect("failing assertion");
        let rb = f.rollback.as_ref().expect("rollback");
        let mut wanted = vec![
            format!(
                "  finding {} {} {} {}",
                f.id,
                f.rule,
                name(&f.certainty),
                name(&f.category)
            ),
            format!("    {}", f.message),
            format!("    span {}:{}", f.location.path, f.location.line),
            format!(
                "    input {} args {}: base {}, candidate {}, reverted {}",
                w.case_id,
                json(&w.args),
                w.base,
                w.candidate,
                w.reverted
            ),
            format!(
                "    failing assertion {} ({}@{}): {} at {}: {}",
                fa.test_id, fa.suite, fa.production, fa.assertion, fa.location, fa.message
            ),
            format!("    reproduce: {}", f.reproduce.argv.join(" ")),
        ];
        for o in &rb.reverted_outputs {
            wanted.push(format!(
                "    rollback {}: {} args {}: {} -> reverted {}",
                rb.unit,
                o.case_id,
                json(&o.args),
                o.candidate,
                o.reverted
            ));
        }
        if !rb.violated_requirement_ids.is_empty() {
            wanted.push(format!(
                "    rollback violates {}",
                rb.violated_requirement_ids.join(",")
            ));
        }
        for line in f.test_diff.as_ref().expect("test diff").lines() {
            wanted.push(format!("      | {line}"));
        }
        let lines: Vec<&str> = block.lines().collect();
        for item in wanted {
            assert!(
                lines.contains(&item.as_str()),
                "missing {item:?} in\n{block}"
            );
        }
    }
    assert!(out.contains("span src/retries.bhx:2"));
    assert!(out.ends_with("exit 0 = demonstration matched; per-stage verdicts are data\n"));
}

fn name(v: &impl serde::Serialize) -> String {
    serde_json::to_value(v)
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn reproduce_command_yields_same_id_and_assertion() {
    let report = json_report(&["--stage", "broken"]);
    let out = text(&["--stage", "broken", "--no-color"]);
    let bin_dir = Path::new(BIN).parent().unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let lines: Vec<&str> = out
        .lines()
        .filter_map(|l| l.trim().strip_prefix("reproduce: "))
        .collect();
    assert_eq!(lines.len(), report.stages[0].findings.len());
    for (f, line) in report.stages[0].findings.iter().zip(lines) {
        let replay = Command::new("sh")
            .args(["-c", line])
            .env("PATH", &path)
            .output()
            .expect("spawn sh");
        let replayed: Report = serde_json::from_slice(&replay.stdout).expect("json report");
        let g = replayed.stages[0]
            .findings
            .iter()
            .find(|g| g.id == f.id)
            .unwrap_or_else(|| panic!("finding {} not reproduced", f.id));
        assert!(f.failing_assertion.is_some());
        assert_eq!(g.failing_assertion, f.failing_assertion);
    }
}

#[test]
fn control_characters_never_reach_text_output() {
    let mut report = json_report(&["--stage", "broken"]);
    let f = &mut report.stages[0].findings[0];
    f.message = "m\x1b[31m\u{9b}x".into();
    f.location.path = "p\x1b".into();
    f.test_diff = Some("-a\x1b[0m\n+b\x07".into());
    f.failing_assertion.as_mut().unwrap().assertion = "\x1b[2J".into();
    f.reproduce.argv.push("a\x1bb".into());
    let out = render::text_with(&report, false);
    assert!(!out.as_bytes().contains(&0x1b));
    assert!(!out.contains('\u{9b}'));
    assert!(out.contains("m\\u{1b}[31m\\u{9b}x"));
    assert!(out.contains("      | -a\\u{1b}[0m\n      | +b\\u{7}"));
}

#[test]
fn no_color_output_has_no_escape_bytes() {
    let flagged = text(&["--no-color"]);
    assert!(!flagged.as_bytes().contains(&0x1b));
    let report = json_report(&[]);
    assert!(!render::text_with(&report, false).as_bytes().contains(&0x1b));
    assert!(render::text_with(&report, true).as_bytes().contains(&0x1b));
}

#[test]
fn color_decision_honors_flag_and_no_color_env() {
    let os = |s: &'static str| Some(OsStr::new(s));
    let non_utf8 = OsStr::from_bytes(b"\xff");
    let table = [
        (true, false, None, true),
        (true, false, os(""), true),
        (true, false, os("1"), false),
        (true, false, Some(non_utf8), false),
        (true, true, None, false),
        (true, true, os(""), false),
        (false, false, None, false),
        (false, false, os(""), false),
        (false, true, os("1"), false),
    ];
    for (tty, flag, env, want) in table {
        assert_eq!(
            render::use_color(tty, flag, env),
            want,
            "{tty} {flag} {env:?}"
        );
    }
}
