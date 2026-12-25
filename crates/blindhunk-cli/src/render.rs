use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt::{self, Write as _};
use std::io::{ErrorKind, Write};

use blindhunk_core::report::{
    CacheStatus, CacheStore, CheckResult, CheckStatus, ErrorClass, Finding, Report, Stage,
};
use blindhunk_runner::outcome::HIDEPID_RISK;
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
        let bidi = matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
            || matches!(c, '\u{200E}' | '\u{200F}' | '\u{61C}');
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

/// `text` cut to `max` characters and escaped to one line.
pub(crate) fn clipped(text: &str, max: usize) -> String {
    let mut out = cell(&text.chars().take(max).collect::<String>());
    if text.chars().nth(max).is_some() {
        out.push_str("...");
    }
    out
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

pub(crate) fn shell_word(arg: &str) -> String {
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
    for risk in risks.filter(|r| r.starts_with("left behind: ") || *r == HIDEPID_RISK) {
        let _ = writeln!(out, "  {}", cell(risk));
    }
    // A `check` line already says what ended an observation; these are the ones without one.
    let listed: HashSet<&str> = report
        .stages
        .iter()
        .flat_map(|s| &s.checks)
        .filter(|c| unfinished(c))
        .map(|c| c.check_id.as_str())
        .collect();
    for o in &report.observations {
        if let Some(cap) = &o.cap
            && !listed.contains(o.check_id.as_str())
        {
            let _ = writeln!(
                out,
                "  capped {}: {}: {}",
                cell(&o.check_id),
                name(cap),
                cell(&bounded(o.remedy.as_deref().unwrap_or_default()))
            );
        }
    }
}

/// Most check ids one line names.
const NAMED_CHECKS: usize = 5;
/// Most characters of a remedy one line prints.
const REMEDY_CHARS: usize = 2000;

/// A long remedy cut in the middle: its end is where the next command stands.
fn bounded(text: &str) -> Cow<'_, str> {
    let chars = text.chars().count();
    if chars <= REMEDY_CHARS {
        return text.into();
    }
    let head: String = text.chars().take(REMEDY_CHARS - 400).collect();
    let tail: String = text.chars().skip(chars - 400).collect();
    format!("{head} [...] {tail}").into()
}

fn unfinished(check: &CheckResult) -> bool {
    !matches!(check.status, CheckStatus::Pass | CheckStatus::Fail)
}

/// Whether the stage's findings say why `id` failed: a blocking one about its oracle case, or
/// any blocking one for the stage's own suite.
fn explained(stage: &Stage, id: &str) -> bool {
    match id.split_once(':') {
        Some(("suite", _)) => !stage.verdict.blocking.is_empty(),
        Some(("contract" | "requirement", case)) => stage.findings.iter().any(|f| {
            stage.verdict.blocking.contains(&f.id)
                && f.witness.as_ref().is_some_and(|w| w.case_id == case)
        }),
        _ => false,
    }
}

/// One line per reason for the checks that did not finish, and for the failed ones that no finding
/// explains, however many stages share them: the lines, each with the first stage that has one.
fn check_lines(report: &Report) -> Vec<(usize, String)> {
    let mut reasons: Vec<(String, usize, Vec<&str>)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut seen = HashSet::new();
    for (stage, s) in report.stages.iter().enumerate() {
        for c in &s.checks {
            let why = match c.status {
                CheckStatus::Pass => continue,
                CheckStatus::Fail if explained(s, &c.check_id) => continue,
                CheckStatus::Fail => {
                    "it failed and no finding says why; see the matrix and mismatch lines"
                }
                _ => reason(c.error_class),
            };
            let class = c
                .error_class
                .map_or_else(String::new, |k| format!(" {}", name(&k)));
            let why = cell(&bounded(c.remedy.as_deref().unwrap_or(why)));
            let said = format!("{}{class}: {why}", c.status.as_str());
            let id = c.check_id.as_str();
            let group = *at.entry(said).or_insert_with_key(|said| {
                reasons.push((said.clone(), stage, Vec::new()));
                reasons.len() - 1
            });
            if seen.insert((group, id)) {
                reasons[group].2.push(id);
            }
        }
    }
    let line = |(said, stage, ids): (String, usize, Vec<&str>)| {
        let named: Vec<String> = ids.iter().take(NAMED_CHECKS).map(|id| cell(id)).collect();
        let named = named.join(", ");
        let total = ids.len();
        let line = match total {
            1 => format!("  check {named}: {said}"),
            _ if total <= NAMED_CHECKS => format!("  checks {named}: {said}"),
            _ => {
                let more = total - NAMED_CHECKS;
                format!("  checks {named} and {more} more ({total} in all): {said}")
            }
        };
        (stage, line)
    };
    reasons.into_iter().map(line).collect()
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

/// What a run with a fixture directory took from the component cache. Other runs have none.
fn component_cache(out: &mut Out, report: &Report) {
    let Some(cache) = &report.run.cache else {
        return;
    };
    let total = cache.components.len();
    let reused = cache
        .components
        .iter()
        .filter(|c| c.status == CacheStatus::Reused)
        .count();
    let _ = writeln!(
        out,
        "component cache: {reused} cells reused, {} executed",
        total - reused
    );
    if cache.store == CacheStore::Unavailable {
        let why = cache.reason.as_deref().unwrap_or("no reason");
        let _ = writeln!(out, "component cache unavailable: {}", cell(&bounded(why)));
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
    component_cache(&mut out, report);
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
    let lines = check_lines(report);
    for (stage, s) in report.stages.iter().enumerate() {
        let _ = write!(out, "stage {}: ", cell(&s.stage));
        out.0.push_str(&paint(color, &name(&s.verdict.state)));
        let _ = writeln!(out, " (exit {})", s.verdict.exit_code);
        for f in &s.findings {
            finding(&mut out, f);
        }
        for (_, line) in lines.iter().filter(|(first, _)| *first == stage) {
            let _ = writeln!(out, "{line}");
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
    use blindhunk_core::report::{Backend, Cap, CheckStatus, ErrorClass, Execution, TrustTier};

    use super::{HIDEPID_RISK, check_lines, escape, shell_word, text_with};
    use crate::demo;
    use crate::fixture::FixtureSource;

    /// A capped run says its remedy once, and a long one keeps its end, where the command is.
    #[test]
    fn a_capped_remedy_is_bounded_and_said_once() {
        let opts = demo::Options {
            runtime: blindhunk_core::report::RuntimeKind::NativeBuiltin,
            stages: demo::StageKind::ALL.to_vec(),
            variant: "standard".into(),
        };
        let mut report = demo::run_in(&opts, &FixtureSource::Embedded).unwrap();
        report.run.execution = Some(Execution {
            tier: TrustTier::TrustedLocal,
            backend: Backend::Local,
            image: None,
            caps: Vec::new(),
            capability_check: None,
            containment_note: String::new(),
            refusals: Vec::new(),
            residual_risks: vec![HIDEPID_RISK.into(), "a static risk".into()],
            recovered_runs: 0,
        });
        let long = format!("over the cap; {} then run blindhunk demo", "y".repeat(9000));
        let observation = &mut report.observations[0];
        observation.cap = Some(Cap::Memory);
        observation.remedy = Some(long.clone());
        let id = observation.check_id.clone();
        let check = report
            .stages
            .iter_mut()
            .flat_map(|s| &mut s.checks)
            .find(|c| c.check_id == id)
            .expect("the observation has a check");
        check.status = CheckStatus::Inconclusive;
        check.error_class = Some(ErrorClass::BudgetExhausted);
        check.remedy = Some(long);
        let text = text_with(&report, false);
        assert_eq!(text.matches(HIDEPID_RISK).count(), 1, "{text}");
        assert!(!text.contains("a static risk"), "{text}");
        assert_eq!(text.matches("over the cap; ").count(), 1, "{text}");
        assert!(text.contains(" then run blindhunk demo\n"), "{text}");
        assert!(text.lines().all(|l| l.len() < 2200), "{text}");
    }

    #[test]
    fn check_lines_keep_first_order_and_leave_out_a_suite_a_finding_explains() {
        let opts = demo::Options {
            runtime: blindhunk_core::report::RuntimeKind::NativeBuiltin,
            stages: demo::StageKind::ALL.to_vec(),
            variant: "standard".into(),
        };
        let mut report = demo::run_in(&opts, &FixtureSource::Embedded).unwrap();
        let base = report.stages[0].checks[0].clone();
        let check = |id: &str, status, class| {
            let mut check = base.clone();
            (check.check_id, check.status, check.error_class) = (id.into(), status, class);
            check.remedy = None;
            check
        };
        let collection = |id| check(id, CheckStatus::Inconclusive, Some(ErrorClass::Collection));
        let none = check("b", CheckStatus::Inconclusive, Some(ErrorClass::NoTests));
        let suite = check("suite:x@y", CheckStatus::Fail, None);
        // The first stage has blocking findings, the last none.
        report.stages[0].checks = vec![collection("a"), none, suite.clone(), collection("c")];
        report.stages[1].checks = Vec::new();
        report.stages[2].checks = vec![collection("a"), suite];
        let lines = check_lines(&report);
        let starts = [
            (0, "  checks a, c: inconclusive collection: "),
            (0, "  check b: inconclusive no_tests: "),
            (
                2,
                "  check suite:x@y: fail: it failed and no finding says why; see the matrix",
            ),
        ];
        assert_eq!(lines.len(), starts.len(), "{lines:?}");
        for ((stage, line), (want, start)) in lines.iter().zip(starts) {
            assert!(*stage == want && line.starts_with(start), "{lines:?}");
        }
    }

    #[test]
    fn escape_covers_controls_and_bidi_but_keeps_newlines() {
        assert_eq!(escape("a\nb"), "a\nb");
        assert_eq!(escape("\x1b[0m\r"), "\\u{1b}[0m\\u{d}");
        let bidi = "\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}\
                    \u{200e}\u{200f}\u{61c}";
        let escaped = escape(bidi);
        assert!(escaped.is_ascii(), "{escaped}");
        assert_eq!(escaped.matches("\\u{").count(), 12);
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
