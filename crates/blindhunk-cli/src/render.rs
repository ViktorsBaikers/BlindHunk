use std::fmt::Write as _;

use blindhunk_core::report::{CheckStatus, Report};
use serde::Serialize;

fn name(v: &impl Serialize) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

pub fn json(report: &Report) -> String {
    let mut text = serde_json::to_string_pretty(report).expect("report serializes");
    text.push('\n');
    text
}

pub fn text(report: &Report) -> String {
    let mut out = String::new();
    let run = &report.run;
    let _ = writeln!(
        out,
        "blindhunk demo: runtime {} variant {}",
        name(&run.runtime),
        run.variant
    );
    let _ = writeln!(out, "matrix (suite@production passed/total):");
    for c in &report.matrix.cells {
        let _ = write!(out, "  {} {}/{}", c.cell_id, c.passed, c.total);
        if !c.failing_test_ids.is_empty() {
            let _ = write!(out, " failing {}", c.failing_test_ids.join(","));
        }
        if c.status != CheckStatus::Pass && c.failing_test_ids.is_empty() {
            let _ = write!(out, " [{}]", c.status.as_str());
        }
        out.push('\n');
    }
    for s in &report.stages {
        let _ = writeln!(
            out,
            "stage {}: {} (exit {})",
            s.stage,
            name(&s.verdict.state),
            s.verdict.exit_code
        );
    }
    for c in &report.coverage {
        match (c.numerator, c.denominator) {
            (Some(n), Some(d)) => {
                let _ = writeln!(
                    out,
                    "coverage {}: {n}/{d} executable body lines reached",
                    c.production
                );
            }
            _ => {
                let _ = writeln!(
                    out,
                    "coverage {}: unavailable ({})",
                    c.production,
                    c.reason.as_deref().unwrap_or("no reason")
                );
            }
        }
    }
    for m in &report.expectation.mismatches {
        let _ = writeln!(
            out,
            "mismatch {}: expected {}, observed {}",
            m.id, m.expected, m.observed
        );
    }
    let _ = writeln!(
        out,
        "expectation: {}",
        if report.expectation.matched {
            "matched"
        } else {
            "mismatched"
        }
    );
    let v = &report.demo_verdict;
    let _ = writeln!(
        out,
        "demo verdict: {} (exit {})",
        name(&v.state),
        v.exit_code
    );
    out.push_str("exit 0 = demonstration matched; per-stage verdicts are data\n");
    out
}
