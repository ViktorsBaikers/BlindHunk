use std::ffi::OsStr;
use std::fmt::{self, Write as _};
use std::io::IsTerminal;

use blindhunk_core::report::{CheckStatus, Finding, Report};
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

pub fn use_color(is_terminal: bool, no_color_flag: bool, no_color_env: Option<&OsStr>) -> bool {
    is_terminal && !no_color_flag && no_color_env.is_none_or(OsStr::is_empty)
}

/// Escapes control characters except `\n` so report data cannot inject terminal sequences.
struct Out(String);

impl fmt::Write for Out {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            if c.is_control() && c != '\n' {
                self.0.extend(c.escape_unicode());
            } else {
                self.0.push(c);
            }
        }
        Ok(())
    }
}

fn shell_word(arg: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-./:=@%+,".contains(c);
    if !arg.is_empty() && !arg.starts_with(['=', '%']) && arg.chars().all(plain) {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

fn paint(color: bool, state: &str) -> String {
    let code = match state {
        "PASS" => "32",
        "FAIL" => "31",
        _ => "33",
    };
    if color {
        format!("\x1b[{code}m{state}\x1b[0m")
    } else {
        state.to_owned()
    }
}

fn finding(out: &mut Out, f: &Finding) {
    let _ = writeln!(
        out,
        "  finding {} {} {} {}",
        f.id,
        f.rule,
        name(&f.certainty),
        name(&f.category)
    );
    let _ = writeln!(out, "    {}", f.message);
    let _ = writeln!(out, "    span {}:{}", f.location.path, f.location.line);
    if let Some(w) = &f.witness {
        let args = serde_json::to_string(&w.args).unwrap_or_default();
        let _ = writeln!(
            out,
            "    input {} args {args}: base {}, candidate {}, reverted {}",
            w.case_id, w.base, w.candidate, w.reverted
        );
    }
    if let Some(r) = &f.rollback {
        for o in &r.reverted_outputs {
            let _ = writeln!(
                out,
                "    rollback {}: {} args {}: {} -> reverted {}",
                r.unit,
                o.case_id,
                serde_json::to_string(&o.args).unwrap_or_default(),
                o.candidate,
                o.reverted
            );
        }
        if !r.violated_requirement_ids.is_empty() {
            let _ = writeln!(
                out,
                "    rollback violates {}",
                r.violated_requirement_ids.join(",")
            );
        }
    }
    if let Some(a) = &f.failing_assertion {
        let _ = writeln!(
            out,
            "    failing assertion {} ({}@{}): {} at {}: {}",
            a.test_id, a.suite, a.production, a.assertion, a.location, a.message
        );
    }
    if let Some(d) = &f.test_diff {
        out.0.push_str("    test diff:\n");
        for line in d.lines() {
            let _ = writeln!(out, "      {line}");
        }
    }
    let argv: Vec<String> = f.reproduce.argv.iter().map(|a| shell_word(a)).collect();
    let _ = writeln!(out, "    reproduce: {}", argv.join(" "));
}

pub fn text(report: &Report) -> String {
    // shortcut: --no-color is read from process args because emit() does not pass it; thread it through lib.rs when that file is in scope.
    let flag = std::env::args_os().any(|a| a == "--no-color");
    let env = std::env::var_os("NO_COLOR");
    text_with(
        report,
        use_color(std::io::stdout().is_terminal(), flag, env.as_deref()),
    )
}

pub fn text_with(report: &Report, color: bool) -> String {
    let mut out = Out(String::new());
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
        out.0.push('\n');
    }
    for s in &report.stages {
        let _ = write!(out, "stage {}: ", s.stage);
        out.0.push_str(&paint(color, &name(&s.verdict.state)));
        let _ = writeln!(out, " (exit {})", s.verdict.exit_code);
        for f in &s.findings {
            finding(&mut out, f);
        }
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
    out.0.push_str("demo verdict: ");
    out.0.push_str(&paint(color, &name(&v.state)));
    let _ = writeln!(out, " (exit {})", v.exit_code);
    out.0
        .push_str("exit 0 = demonstration matched; per-stage verdicts are data\n");
    out.0
}

#[cfg(test)]
mod tests {
    use super::shell_word;

    #[test]
    fn shell_word_round_trips_through_sh() {
        let words = [
            "",
            "a'b",
            "a\nb",
            "a b",
            "$x",
            "=foo",
            "%1",
            "plain-1.2/x",
            "'",
        ];
        let line: String = words
            .iter()
            .map(|w| shell_word(w))
            .collect::<Vec<_>>()
            .join(" ");
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("printf '%s\\0' {line}"))
            .output()
            .expect("spawn sh");
        let got: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
        let want: Vec<&[u8]> = words.iter().map(|w| w.as_bytes()).collect();
        assert_eq!(&got[..words.len()], &want[..]);
        assert_eq!(got.len(), words.len() + 1);
    }

    #[test]
    fn unsafe_leading_chars_are_quoted() {
        assert_eq!(shell_word("=foo"), "'=foo'");
        assert_eq!(shell_word("%1"), "'%1'");
        assert_eq!(shell_word("a=b"), "a=b");
    }
}
