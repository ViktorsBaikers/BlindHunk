use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt::{self, Write as _};
use std::io::{ErrorKind, Write};

use blindhunk_core::report::{CheckStatus, ErrorClass, Finding, Report};
use serde::Serialize;

use crate::cli::{CliError, ErrorCode};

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

/// Bytes `value` takes written as `json` writes it, or `None` above `limit`. No text is built, and
/// writing stops at the limit: nesting makes a small value hundreds of times larger once indented.
pub fn indented_len(value: &impl Serialize, limit: u64) -> Option<u64> {
    struct Room(u64);
    impl Write for Room {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let left = self.0.checked_sub(bytes.len() as u64);
            self.0 = left.ok_or(ErrorKind::FileTooLarge)?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut room = Room(limit);
    serde_json::to_writer_pretty(&mut room, value).ok()?;
    Some(limit - room.0)
}

pub fn use_color(is_terminal: bool, no_color_flag: bool, no_color_env: Option<&OsStr>) -> bool {
    is_terminal && !no_color_flag && no_color_env.is_none_or(OsStr::is_empty)
}

/// Escapes control characters except `\n`, and bidi format characters, so untrusted data cannot
/// inject terminal sequences or reorder displayed text.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let bidi = matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
        if (c.is_control() && c != '\n') || bidi {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// Escapes control and bidi characters, newlines included, so one record stays one line.
pub fn cell(s: &str) -> String {
    escape(s).replace('\n', "\\u{a}")
}

/// Writes `body` to `out`, treating a closed pipe as delivered.
pub fn write_report(out: &mut dyn Write, body: &str, what: &str, code: u8) -> Result<u8, CliError> {
    match out.write_all(body.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(code),
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(code),
        Err(e) => Err(CliError::new(
            ErrorCode::IoError,
            format!("cannot write {what}: {e}"),
        )),
    }
}

struct Out(String);

impl fmt::Write for Out {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.push_str(&escape(s));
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
        cell(&f.id),
        cell(&f.rule),
        name(&f.certainty),
        name(&f.category)
    );
    let _ = writeln!(out, "    {}", cell(&f.message));
    let path = cell(&f.location.path);
    let _ = writeln!(out, "    span {path}:{}", f.location.line);
    if let Some(w) = &f.witness {
        let args = serde_json::to_string(&w.args).unwrap_or_default();
        let _ = writeln!(
            out,
            "    input {} args {args}: base {}, candidate {}, reverted {}",
            cell(&w.case_id),
            w.base,
            w.candidate,
            w.reverted
        );
    }
    if let Some(r) = &f.rollback {
        for o in &r.reverted_outputs {
            let _ = writeln!(
                out,
                "    rollback {}: {} args {}: {} -> reverted {}",
                cell(&r.unit),
                cell(&o.case_id),
                serde_json::to_string(&o.args).unwrap_or_default(),
                o.candidate,
                o.reverted
            );
        }
        if !r.violated_requirement_ids.is_empty() {
            let _ = writeln!(
                out,
                "    rollback violates {}",
                cell(&r.violated_requirement_ids.join(","))
            );
        }
    }
    if let Some(a) = &f.failing_assertion {
        let _ = writeln!(
            out,
            "    failing assertion {} ({}@{}): {} at {}: {}",
            cell(&a.test_id),
            cell(&a.suite),
            cell(&a.production),
            cell(&a.assertion),
            cell(&a.location),
            cell(&a.message)
        );
    }
    if let Some(d) = &f.test_diff {
        out.0.push_str("    test diff:\n");
        for line in d.lines() {
            let _ = writeln!(out, "      | {line}");
        }
    }
    let argv: Vec<String> = f.reproduce.argv.iter().map(|a| shell_word(a)).collect();
    let _ = writeln!(out, "    reproduce: {}", cell(&argv.join(" ")));
}

/// What a run with an external runtime adds: its tier, what was recovered or left behind, and the
/// caps that ended observations. Native runs have none of it.
fn execution(out: &mut Out, report: &Report) {
    let Some(execution) = &report.run.execution else {
        return;
    };
    let tier = name(&execution.tier);
    let note = execution.containment_note.as_str();
    // The runner's notes start with the tier's name.
    let note = note.strip_prefix(&format!("{tier}: ")).unwrap_or(note);
    let _ = writeln!(out, "execution tier {tier}: {}", cell(note));
    let _ = writeln!(out, "  recovered runs: {}", execution.recovered_runs);
    let mut said = HashSet::new();
    for detail in execution.refusals.iter().flat_map(|r| &r.diagnostics) {
        if said.insert(detail) {
            let short: String = detail.chars().take(600).collect();
            let _ = writeln!(out, "  diagnostics: {}", cell(&short));
        }
    }
    let risks = execution.residual_risks.iter();
    for left in risks.filter(|r| r.starts_with("left behind: ")) {
        let _ = writeln!(out, "  {}", cell(left));
    }
    for o in &report.observations {
        if let Some(cap) = &o.cap {
            let _ = writeln!(
                out,
                "  capped {}: {}: {}",
                cell(&o.check_id),
                name(cap),
                cell(o.remedy.as_deref().unwrap_or_default())
            );
        }
    }
}

/// The reason of an unfinished check whose run left none.
fn reason(class: Option<ErrorClass>) -> &'static str {
    match class {
        Some(ErrorClass::Collection) => {
            "the runner could not load the tests or the code; fix the import or syntax error, then rerun"
        }
        Some(ErrorClass::NoTests) => {
            "no test ran; check that the suite defines tests the runner collects, then rerun"
        }
        Some(ErrorClass::NonAssertionFailure) => {
            "the run failed without a test assertion; fix the crash or error, then rerun"
        }
        Some(_) => "rerun; if it repeats, report it with the output of `--format json`",
        None => {
            "a run this check needs gave no result; fix the check listed with a class, then rerun"
        }
    }
}

pub fn text_with(report: &Report, color: bool) -> String {
    let mut out = Out(String::new());
    let run = &report.run;
    let _ = writeln!(
        out,
        "blindhunk demo: runtime {} variant {}",
        name(&run.runtime),
        cell(&run.variant)
    );
    execution(&mut out, report);
    let _ = writeln!(out, "matrix (suite@production passed/total):");
    for c in &report.matrix.cells {
        let _ = write!(out, "  {} {}/{}", cell(&c.cell_id), c.passed, c.total);
        if !c.failing_test_ids.is_empty() {
            let _ = write!(out, " failing {}", cell(&c.failing_test_ids.join(",")));
        }
        if c.status != CheckStatus::Pass && c.failing_test_ids.is_empty() {
            let _ = write!(out, " [{}]", c.status.as_str());
        }
        out.0.push('\n');
    }
    // Every check that did not finish says why, once however many stages share it.
    let mut said = HashSet::new();
    for s in &report.stages {
        let _ = write!(out, "stage {}: ", cell(&s.stage));
        out.0.push_str(&paint(color, &name(&s.verdict.state)));
        let _ = writeln!(out, " (exit {})", s.verdict.exit_code);
        for f in &s.findings {
            finding(&mut out, f);
        }
        for c in &s.checks {
            if matches!(c.status, CheckStatus::Pass | CheckStatus::Fail) {
                continue;
            }
            let class = c
                .error_class
                .map_or_else(String::new, |k| format!(" {}", name(&k)));
            let why = c.remedy.as_deref().unwrap_or_else(|| reason(c.error_class));
            let line = format!(
                "  check {}: {}{class}: {}",
                cell(&c.check_id),
                c.status.as_str(),
                cell(why)
            );
            if !said.contains(&line) {
                let _ = writeln!(out, "{line}");
                said.insert(line);
            }
        }
    }
    for c in &report.coverage {
        match (c.numerator, c.denominator) {
            (Some(n), Some(d)) => {
                let _ = writeln!(
                    out,
                    "coverage {}: {n}/{d} executable body lines reached",
                    cell(&c.production)
                );
            }
            _ => {
                let _ = writeln!(
                    out,
                    "coverage {}: unavailable ({})",
                    cell(&c.production),
                    cell(c.reason.as_deref().unwrap_or("no reason"))
                );
            }
        }
    }
    for m in &report.expectation.mismatches {
        let _ = writeln!(
            out,
            "mismatch {}: expected {}, observed {}",
            cell(&m.id),
            cell(&m.expected),
            cell(&m.observed)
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
    use super::{escape, shell_word};

    #[test]
    fn escape_covers_controls_and_bidi_but_keeps_newlines() {
        assert_eq!(escape("a\nb"), "a\nb");
        assert_eq!(escape("\x1b[0m\r"), "\\u{1b}[0m\\u{d}");
        let bidi = "\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}";
        let escaped = escape(bidi);
        assert!(escaped.is_ascii(), "{escaped}");
        assert_eq!(escaped.matches("\\u{").count(), 9);
        assert_eq!(escape("ünï ✓"), "ünï ✓");
    }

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
