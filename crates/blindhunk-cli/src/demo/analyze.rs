use std::collections::{HashMap, HashSet};

use blindhunk_core::report::{
    Category, Certainty, CheckResult, CheckStatus, ErrorClass, FailingAssertion, Failure, Finding,
    Location, MatrixCell, Observation, Origin, Repair, Reproduce, RevertedOutput, Rollback,
    RuntimeKind, Severity, Stage, Witness, finding_id,
};
use blindhunk_core::verdict::{self, EvaluationInput, FindingInput};
use serde_json::Value;

use super::StageKind;
use super::diff::{self, Unit};
use crate::fixture::Fixture;
use crate::render;

const RULE_VERSION: u32 = 1;
const PRESERVE: &str = "BH.BEHAVIOR.PRESERVE";
const INTENDED: &str = "BH.BEHAVIOR.INTENDED";
const PROTECTION_LOSS: &str = "BH.TESTS.PROTECTION_LOSS";
/// Protection findings a stage lists: each copies evidence, and a runner can name any number of
/// tests.
const MAX_PROTECTION_FINDINGS: usize = 100;
/// Evidence text a stage's protection findings carry together: a probe value of any size is copied
/// into each of them.
const MAX_PROTECTION_EVIDENCE_BYTES: u64 = 16 * 1024 * 1024;

pub struct Probed {
    pub name: String,
    pub outputs: Vec<Option<Value>>,
}

pub struct Changes {
    pub production: String,
    pub units: Vec<Unit>,
}

pub struct Evidence<'a> {
    pub fixture: &'a Fixture,
    pub cells: &'a [MatrixCell],
    pub observations: &'a [Observation],
    pub probes: &'a [Probed],
    pub changes: &'a [Changes],
}

impl Evidence<'_> {
    fn obs(&self, id: &str) -> Option<&Observation> {
        self.observations.iter().find(|o| o.check_id == id)
    }

    /// Probe outputs by input. A passed or partly failed probe keeps its per-input outputs (the
    /// probe check carries the failure); anything else, or a wrong-length vector, has none.
    fn outputs(&self, name: &str) -> Vec<Option<Value>> {
        let usable = self
            .obs(&format!("probe:{name}"))
            .is_some_and(|o| matches!(o.status, CheckStatus::Pass | CheckStatus::Inconclusive));
        match self.probes.iter().find(|p| p.name == name) {
            Some(p) if usable && p.outputs.len() == self.fixture.probe_args.len() => {
                p.outputs.clone()
            }
            _ => vec![None; self.fixture.probe_args.len()],
        }
    }

    fn units(&self, production: &str) -> &[Unit] {
        self.changes
            .iter()
            .find(|c| c.production == production)
            .map_or(&[], |c| &c.units)
    }

    /// Failing test ids of a cell, known only when the cell ran to a verdict.
    fn failing(&self, cell: &str) -> Option<&[String]> {
        self.cells
            .iter()
            .find(|c| {
                c.cell_id == cell && matches!(c.status, CheckStatus::Pass | CheckStatus::Fail)
            })
            .map(|c| &c.failing_test_ids[..])
    }

    /// How often each test id fails in a cell that ran to a verdict.
    fn counts(&self, cell: &str) -> Option<HashMap<&str, usize>> {
        let mut counts = HashMap::new();
        for test in self.failing(cell)? {
            *counts.entry(test.as_str()).or_insert(0) += 1;
        }
        Some(counts)
    }

    /// Whether a test passed in `cell`: the cell ran to a verdict and does not list it. A set,
    /// built once, since a runner can fail any number of tests.
    fn passes(&self, cell: &str) -> impl Fn(&str) -> bool + '_ {
        let failing: Option<HashSet<&str>> = self
            .failing(cell)
            .map(|f| f.iter().map(String::as_str).collect());
        move |test| failing.as_ref().is_some_and(|f| !f.contains(test))
    }

    /// The failure of the test that fails in `suite@production` and passes in `pass_cell` for
    /// input `args`; None when no test, or more than one, can be tied to that input.
    fn caught(
        &self,
        suite: &str,
        production: &str,
        pass_cell: &str,
        args: &[Value],
    ) -> Option<FailingAssertion> {
        let passes = self.passes(pass_cell);
        let tests: Vec<&str> = self
            .failing(&format!("{suite}@{production}"))?
            .iter()
            .map(String::as_str)
            .filter(|t| passes(t))
            .collect();
        // Each record is searched once: repeats of a name share one, however long it is.
        let call = self.call(args);
        let mut records = HashMap::new();
        for f in &self.obs(&format!("cell:{suite}@{production}"))?.failures {
            records
                .entry(f.test_id.as_str())
                .or_insert_with(|| (f, f.assertion.contains(&call)));
        }
        let (mut only, mut matches) = (None, 0);
        for test in &tests {
            // A candidate without a record (the cap cut it) may be the match, so none is the only
            // one.
            let &(record, names_call) = records.get(test)?;
            if tests.len() == 1 || names_call {
                (only, matches) = (Some(record), matches + 1);
            }
        }
        only.filter(|_| matches == 1)
            .map(|f| copied(f, suite, production))
    }

    fn assertion(&self, suite: &str, production: &str, test: &str) -> Option<FailingAssertion> {
        let f = self
            .obs(&format!("cell:{suite}@{production}"))?
            .failures
            .iter()
            .find(|f| f.test_id == test)?;
        Some(copied(f, suite, production))
    }

    fn case_id(&self, args: &[Value]) -> String {
        let fx = self.fixture;
        fx.requirements
            .cases
            .iter()
            .chain(fx.contracts.iter().flat_map(|k| &k.cases))
            .find(|k| k.args == args)
            .map_or_else(
                || format!("input-{}", Value::Array(args.to_vec())),
                |k| k.case_id.clone(),
            )
    }

    fn call(&self, args: &[Value]) -> String {
        let args: Vec<String> = args.iter().map(Value::to_string).collect();
        format!("{}({})", self.fixture.function, args.join(", "))
    }
}

fn copied(f: &Failure, suite: &str, production: &str) -> FailingAssertion {
    FailingAssertion {
        test_id: f.test_id.clone(),
        suite: suite.into(),
        production: production.into(),
        assertion: f.assertion.clone(),
        location: f.location.clone(),
        message: f.message.clone(),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Class {
    Intended,
    Preserve,
    Observed,
}

struct Divergence {
    class: Class,
    case_id: String,
    requirement_ids: Vec<String>,
    args: Vec<Value>,
    base: Value,
    current: Value,
    reverted: Value,
    unit: String,
    line: u32,
    outputs: Vec<RevertedOutput>,
    violated: Vec<String>,
    probes: Vec<String>,
    oracle: &'static str,
    expect: Value,
    remedy: String,
}

struct Revert {
    label: String,
    line: u32,
    probe: String,
    outputs: Vec<Option<Value>>,
}

/// Every input where base and production `p` differ, classified by the independent oracles. An input
/// lacking an output on any compared production derives nothing.
fn diverge(ev: &Evidence, p: &str) -> Vec<Divergence> {
    let fx = ev.fixture;
    let (base, current) = (ev.outputs("base"), ev.outputs(p));
    let units = ev.units(p);
    let reverts: Vec<Revert> = units
        .iter()
        .map(|u| Revert {
            label: u.label.clone(),
            line: u.line,
            probe: u.reverted.name.clone(),
            outputs: ev.outputs(&u.reverted.name),
        })
        .collect();
    // No single unit isolates an input: the whole change reverted is base itself.
    let whole = Revert {
        label: format!("{} (whole change)", fx.source_path),
        line: units.first().map_or(1, |u| u.line),
        probe: "base".into(),
        outputs: base.clone(),
    };
    let mut found = Vec::new();
    for (i, args) in fx.probe_args.iter().enumerate() {
        let (Some(b), Some(c)) = (&base[i], &current[i]) else {
            continue;
        };
        if b == c {
            continue;
        }
        let req = fx.requirements.cases.iter().find(|k| &k.args == args);
        let con = fx
            .contracts
            .iter()
            .find_map(|k| k.cases.iter().find(|x| &x.args == args).map(|x| (k, x)));
        let (class, case_id, requirement_ids, oracle, expect, remedy) = match (req, con) {
            (Some(r), Some((k, x))) if r.expect != x.expect => (
                Class::Observed,
                ev.case_id(args),
                Vec::new(),
                "",
                Value::Null,
                format!(
                    "contract {} case {} expects {} but requirement {} case {} expects {}; resolve the conflicting oracles",
                    k.id, x.case_id, x.expect, fx.requirements.id, r.case_id, r.expect
                ),
            ),
            (Some(r), _) if &r.expect == c => (
                Class::Intended,
                r.case_id.clone(),
                vec![fx.requirements.id.clone()],
                "requirement",
                r.expect.clone(),
                String::new(),
            ),
            (_, Some((k, x))) if &x.expect != c => (
                Class::Preserve,
                x.case_id.clone(),
                vec![k.id.clone()],
                "contract",
                x.expect.clone(),
                String::new(),
            ),
            (_, Some(_)) => continue,
            (Some(r), None) => (
                Class::Preserve,
                r.case_id.clone(),
                vec![fx.requirements.id.clone()],
                "requirement",
                r.expect.clone(),
                String::new(),
            ),
            (None, None) => (
                Class::Observed,
                ev.case_id(args),
                Vec::new(),
                "",
                Value::Null,
                format!(
                    "add a contract or requirement case for {} or review the divergence",
                    ev.call(args)
                ),
            ),
        };
        // A unit revert without an output leaves the isolating unit unknown, so nothing is derived.
        if reverts.iter().any(|r| r.outputs[i].is_none()) {
            continue;
        }
        let Some((rev, reverted)) = reverts.iter().chain([&whole]).find_map(|r| {
            r.outputs[i]
                .as_ref()
                .filter(|v| *v != c)
                .map(|v| (r, v.clone()))
        }) else {
            continue;
        };
        let outputs: Vec<RevertedOutput> = fx
            .probe_args
            .iter()
            .enumerate()
            .filter_map(|(j, a)| match (&current[j], &rev.outputs[j]) {
                (Some(cj), Some(rj)) if cj != rj => Some(RevertedOutput {
                    case_id: ev.case_id(a),
                    args: a.clone(),
                    candidate: cj.clone(),
                    reverted: rj.clone(),
                }),
                _ => None,
            })
            .collect();
        let breaks_requirement = outputs.iter().any(|o| {
            fx.requirements
                .cases
                .iter()
                .any(|k| k.args == o.args && k.expect != o.reverted)
        });
        found.push(Divergence {
            class,
            case_id,
            requirement_ids,
            args: args.clone(),
            base: b.clone(),
            current: c.clone(),
            reverted,
            unit: rev.label.clone(),
            line: rev.line,
            outputs,
            violated: if breaks_requirement {
                vec![fx.requirements.id.clone()]
            } else {
                Vec::new()
            },
            probes: vec!["base".into(), p.into(), rev.probe.clone()],
            oracle,
            expect,
            remedy,
        });
    }
    found
}

fn evidence_ids(d: &Divergence, cells: &[String]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for id in d
        .probes
        .iter()
        .map(|p| format!("probe:{p}"))
        .chain(cells.iter().map(|c| format!("cell:{c}")))
    {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

fn witness(ev: &Evidence, d: &Divergence) -> Witness {
    Witness {
        case_id: d.case_id.clone(),
        input_domain: ev.fixture.input_domain.clone(),
        args: d.args.clone(),
        base: d.base.clone(),
        candidate: d.current.clone(),
        reverted: d.reverted.clone(),
    }
}

fn rollback(d: &Divergence) -> Rollback {
    Rollback {
        unit: d.unit.clone(),
        reverted_outputs: d.outputs.clone(),
        violated_requirement_ids: d.violated.clone(),
    }
}

fn runtime_arg(kind: RuntimeKind) -> &'static str {
    match kind {
        RuntimeKind::NativeBuiltin => "native",
        RuntimeKind::PythonPytest => "python",
        RuntimeKind::TypescriptVitest => "typescript",
    }
}

fn reproduce(ev: &Evidence, kind: StageKind) -> Reproduce {
    let fx = ev.fixture;
    let mut argv: Vec<String> = [
        "blindhunk",
        "demo",
        "--runtime",
        runtime_arg(fx.runtime),
        "--stage",
        kind.name(),
        "--variant",
        &fx.variant,
        "--format",
        "json",
    ]
    .map(String::from)
    .to_vec();
    argv.extend(fx.reproduce_args.iter().cloned());
    Reproduce { argv }
}

fn behavior(ev: &Evidence, kind: StageKind, d: &Divergence) -> Finding {
    let fx = ev.fixture;
    let p = kind.production();
    let call = ev.call(&d.args);
    let (rule, category, severity, certainty, message, actions) = match d.class {
        Class::Intended => (
            INTENDED,
            Category::IntendedChange,
            Severity::Info,
            Certainty::Confirmed,
            format!(
                "{call} changed from {} to {}, as requirement {} asks",
                d.base, d.current, d.requirement_ids[0]
            ),
            Vec::new(),
        ),
        Class::Preserve => (
            PRESERVE,
            Category::Regression,
            Severity::Error,
            Certainty::Confirmed,
            format!(
                "{call} changed from {} to {}, violating {} {} case {}",
                d.base, d.current, d.oracle, d.requirement_ids[0], d.case_id
            ),
            vec![if d.oracle == "requirement" {
                format!(
                    "make {call} == {}; reverting {} gives {}",
                    d.expect, d.unit, d.reverted
                )
            } else {
                format!(
                    "restore {call} == {}; reverting {} gives {}",
                    d.base, d.unit, d.reverted
                )
            }],
        ),
        Class::Observed => (
            PRESERVE,
            Category::ObservedDivergence,
            Severity::Warning,
            Certainty::Observed,
            format!(
                "{call} changed from {} to {}; awaiting intent review",
                d.base, d.current
            ),
            vec![d.remedy.clone()],
        ),
    };
    let failing = match d.class {
        Class::Intended => ev.caught(
            kind.suite(),
            "base",
            &format!("{}@{p}", kind.suite()),
            &d.args,
        ),
        _ => ev.caught("old", p, "old@base", &d.args),
    };
    let cells: Vec<String> = failing
        .iter()
        .map(|a| format!("{}@{}", a.suite, a.production))
        .collect();
    Finding {
        id: finding_id(rule, &fx.source_path, &fx.function, &d.case_id),
        rule: rule.into(),
        rule_version: RULE_VERSION,
        category,
        severity,
        certainty,
        origin: Origin::BehaviorComparison,
        location: Location {
            path: fx.source_path.clone(),
            line: d.line,
            byte_offset: None,
        },
        requirement_ids: d.requirement_ids.clone(),
        evidence_ids: evidence_ids(d, &cells),
        witness: Some(witness(ev, d)),
        message,
        repair: Repair {
            scope: vec![d.unit.clone()],
            actions,
        },
        reproduce: reproduce(ev, kind),
        test_diff: Some(test_diff(ev, kind)),
        failing_assertion: failing,
        rollback: Some(rollback(d)),
    }
}

fn test_diff(ev: &Evidence, kind: StageKind) -> String {
    let fx = ev.fixture;
    diff::suite_diff(fx.suite("old"), fx.suite(kind.suite()), &fx.suite_path)
}

/// Tests of the old suite that pass on base, detected something on the candidate, and pass on the
/// candidate production in the stage suite. Several tests can share an id, so they are counted: an
/// id is lost when fewer of them fail than did on the candidate. Each id once, as first listed.
fn lost(ev: &Evidence, kind: StageKind) -> Vec<String> {
    let stage_cell = format!("{}@candidate", kind.suite());
    let (Some(base), Some(old), Some(stage)) = (
        ev.counts("old@base"),
        ev.counts("old@candidate"),
        ev.counts(&stage_cell),
    ) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    ev.failing("old@candidate")
        .unwrap_or_default()
        .iter()
        .filter(|t| {
            let t = t.as_str();
            let fails = old.get(t);
            seen.insert(t) && fails > base.get(t) && fails > stage.get(t)
        })
        .cloned()
        .collect()
}

/// Whether `line` names `test` as a whole identifier.
fn mentions(line: &str, test: &str) -> bool {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    line.match_indices(test)
        .any(|(i, m)| !line[..i].ends_with(ident) && !line[i + m.len()..].starts_with(ident))
}

/// Index of the line of `test` in `suite`: the first that names it, else, for a qualified id as
/// `TestA.test_zero`, the method inside its classes.
fn test_line(suite: &str, test: &str) -> Option<usize> {
    if let Some(at) = suite.lines().position(|l| mentions(l, test)) {
        return Some(at);
    }
    let indent = |l: &str| l.len() - l.trim_start().len();
    let mut lines = suite.lines().enumerate();
    let (mut at, mut outer) = (None, None);
    for name in test.split('.') {
        let (i, line) = lines
            .by_ref()
            .take_while(|(_, l)| l.trim().is_empty() || outer.is_none_or(|o| indent(l) > o))
            .find(|(_, l)| mentions(l, name))?;
        (at, outer) = (Some(i), Some(indent(line)));
    }
    at
}

/// Line of a `file:line` or `file:line:column` location.
fn location_line(location: &str) -> Option<u32> {
    let mut parts = location.rsplit(':');
    let last = parts.next()?.parse().ok()?;
    Some(parts.next().and_then(|p| p.parse().ok()).unwrap_or(last))
}

fn protection(
    ev: &Evidence,
    kind: StageKind,
    test: &str,
    d: &Divergence,
    confirmed: bool,
) -> Finding {
    let fx = ev.fixture;
    let failing = ev.assertion("old", "candidate", test);
    let line = test_line(&fx.suite(kind.suite()).text, test)
        .map(|i| i as u32 + 1)
        .or_else(|| failing.as_ref().and_then(|a| location_line(&a.location)))
        .unwrap_or(1);
    let cells = ["old@base", "old@candidate", "old@corrected"]
        .map(String::from)
        .into_iter()
        .chain([format!("{}@candidate", kind.suite())])
        .collect::<Vec<_>>();
    Finding {
        id: finding_id(PROTECTION_LOSS, &fx.suite_path, test, &d.case_id),
        rule: PROTECTION_LOSS.into(),
        rule_version: RULE_VERSION,
        category: Category::ProtectionLoss,
        severity: if confirmed {
            Severity::Error
        } else {
            Severity::Warning
        },
        certainty: if confirmed {
            Certainty::Confirmed
        } else {
            Certainty::Observed
        },
        origin: Origin::SuiteMatrix,
        location: Location {
            path: fx.suite_path.clone(),
            line,
            byte_offset: None,
        },
        requirement_ids: if confirmed {
            d.requirement_ids.clone()
        } else {
            Vec::new()
        },
        evidence_ids: evidence_ids(d, &cells),
        witness: Some(witness(ev, d)),
        message: format!(
            "test {test} lost protection: the {} suite passes the candidate fault {} = {} (base {})",
            kind.suite(),
            ev.call(&d.args),
            d.current,
            d.base
        ),
        repair: Repair {
            scope: vec![fx.suite_path.clone()],
            actions: vec![format!("restore the {test} assertion shown in test_diff")],
        },
        reproduce: reproduce(ev, kind),
        test_diff: Some(test_diff(ev, kind)),
        failing_assertion: failing,
        rollback: Some(rollback(d)),
    }
}

/// Size of what every protection finding of one fault repeats, as the report writes it: indented,
/// at the depth of a finding's fields. Above the budget it is `u64::MAX`.
fn evidence_bytes(f: &Finding) -> u64 {
    let nested = [[[[(&f.witness, &f.rollback, &f.message, &f.test_diff)]]]];
    render::indented_len(&nested, MAX_PROTECTION_EVIDENCE_BYTES).unwrap_or(u64::MAX)
}

fn check(id: String, status: CheckStatus, cause: Option<&Observation>) -> CheckResult {
    CheckResult {
        check_id: id,
        required: true,
        status,
        error_class: cause.and_then(|o| o.error_class),
        scope_rule: None,
        remedy: cause.and_then(|o| o.remedy.clone()),
    }
}

fn cell_check(ev: &Evidence, id: &str, prefix: &str, ran: bool) -> CheckResult {
    let cell = ev
        .cells
        .iter()
        .find(|c| c.cell_id == id)
        .expect("every stage cell exists");
    let unknown = !matches!(cell.status, CheckStatus::Pass | CheckStatus::Fail);
    let status = if ran && !unknown {
        CheckStatus::Pass
    } else {
        cell.status
    };
    check(
        format!("{prefix}:{id}"),
        status,
        ev.obs(&cell.observation_id).filter(|_| unknown),
    )
}

fn probe_check(ev: &Evidence, name: &str) -> CheckResult {
    let id = format!("probe:{name}");
    let obs = ev.obs(&id);
    let status = match obs {
        None => CheckStatus::NotRun,
        Some(o) if o.status == CheckStatus::Cancelled => CheckStatus::Cancelled,
        Some(o)
            if o.status == CheckStatus::Pass && ev.outputs(name).iter().all(Option::is_some) =>
        {
            CheckStatus::Pass
        }
        Some(_) => CheckStatus::Inconclusive,
    };
    check(id, status, obs.filter(|_| status != CheckStatus::Pass))
}

fn oracle_check(
    ev: &Evidence,
    prefix: &str,
    case_id: &str,
    args: &[Value],
    expect: &Value,
    p: &str,
) -> CheckResult {
    let index = ev.fixture.probe_args.iter().position(|a| a == args);
    let status = match index.and_then(|i| ev.outputs(p)[i].clone()) {
        None => CheckStatus::Inconclusive,
        Some(v) if &v == expect => CheckStatus::Pass,
        Some(_) => CheckStatus::Fail,
    };
    check(
        format!("{prefix}:{case_id}"),
        status,
        ev.obs(&format!("probe:{p}"))
            .filter(|_| status == CheckStatus::Inconclusive),
    )
}

fn open_question(id: String, remedy: String) -> CheckResult {
    CheckResult {
        error_class: Some(ErrorClass::AmbiguousOracle),
        remedy: Some(remedy),
        ..check(id, CheckStatus::Inconclusive, None)
    }
}

/// Why lost tests carry no finding, naming at most `MAX_PROTECTION_FINDINGS` of them.
fn unexplained_remedy(tests: &[&str], usable: bool) -> String {
    let named = tests.len().min(MAX_PROTECTION_FINDINGS);
    let mut names = tests[..named].join(", ");
    if tests.len() > named {
        names = format!("{names} and {} more", tests.len() - named);
    }
    let (noun, verb) = if tests.len() == 1 {
        ("test", "fails")
    } else {
        ("tests", "fail")
    };
    let why = if usable {
        "no probe input explains it; add the input each one calls to probe_inputs in fixture.toml, or as a contract case with its expected value"
    } else {
        "a probe gave no usable output, so this cannot be explained; fix that probe and rerun"
    };
    format!(
        "{} {noun} that failed on the candidate in the old suite no longer {verb} (a renamed test counts as lost): {names}; {why}",
        tests.len()
    )
}

/// Stage checks, findings and the core verdict for one stage.
pub fn stage(kind: StageKind, ev: &Evidence) -> Stage {
    let fx = ev.fixture;
    let p = kind.production();
    let own_cell = format!("{}@{p}", kind.suite());
    let mut cell_ids = vec![own_cell.clone()];
    for id in [
        format!("{}@candidate", kind.suite()),
        format!("{}@base", kind.suite()),
        "old@base".into(),
        "old@candidate".into(),
        "old@corrected".into(),
    ] {
        if !cell_ids.contains(&id) {
            cell_ids.push(id);
        }
    }
    let mut checks = Vec::new();
    for id in &cell_ids {
        if *id == own_cell {
            checks.push(cell_check(ev, id, "suite", false));
        }
        checks.push(cell_check(ev, id, "cell", true));
    }

    let own = diverge(ev, p);
    let candidate = diverge(ev, "candidate");
    let lost = lost(ev, kind);
    let corrected = ev.passes("old@corrected");
    // Lost tests that are still green on the corrected code show a fault of the candidate.
    let tests: Vec<String> = lost.iter().filter(|t| corrected(t)).cloned().collect();
    let fault = candidate
        .iter()
        .find(|d| d.class == Class::Preserve)
        .or_else(|| candidate.iter().find(|d| d.class == Class::Observed));
    let intended = candidate.iter().any(|d| d.class == Class::Intended);
    let old = ev.counts("old@candidate").unwrap_or_default();
    let fails_corrected = ev.counts("old@corrected").unwrap_or_default();
    // Without a finding. A test that also fails on the corrected code may follow an intended
    // change, so it is left out only when a probe input shows one.
    let unexplained: Vec<&str> = lost
        .iter()
        .map(String::as_str)
        .filter(|t| !(fault.is_some() && corrected(t)))
        .filter(|t| !(intended && fails_corrected.get(t) >= old.get(t)))
        .collect();
    let mut used = vec!["base", p];
    used.extend(ev.units(p).iter().map(|u| u.reverted.name.as_str()));
    if !tests.is_empty() || !unexplained.is_empty() {
        used.push("candidate");
        used.extend(
            ev.units("candidate")
                .iter()
                .map(|u| u.reverted.name.as_str()),
        );
    }
    let mut seen = Vec::new();
    for name in used {
        if !seen.contains(&name) {
            seen.push(name);
            checks.push(probe_check(ev, name));
        }
    }
    for case in fx.contracts.iter().flat_map(|k| &k.cases) {
        checks.push(oracle_check(
            ev,
            "contract",
            &case.case_id,
            &case.args,
            &case.expect,
            p,
        ));
    }
    for case in &fx.requirements.cases {
        checks.push(oracle_check(
            ev,
            "requirement",
            &case.case_id,
            &case.args,
            &case.expect,
            p,
        ));
    }

    let mut findings: Vec<Finding> = Vec::new();
    for d in &own {
        findings.push(behavior(ev, kind, d));
        if d.class == Class::Observed {
            checks.push(open_question(
                format!("oracle:{}", d.case_id),
                d.remedy.clone(),
            ));
        }
    }
    let complete = ["base", "candidate"]
        .into_iter()
        .chain(
            ev.units("candidate")
                .iter()
                .map(|u| u.reverted.name.as_str()),
        )
        .all(|n| ev.outputs(n).iter().all(Option::is_some));
    let diverging = candidate
        .iter()
        .filter(|d| d.class != Class::Intended)
        .count();
    if let Some(d) = fault {
        // One fault for every lost test, so all are confirmed or none is: the cut hides no
        // confirmed finding behind an unconfirmed one.
        let confirmed = d.class == Class::Preserve && diverging == 1 && complete;
        let mut listed = 0;
        let mut limit = MAX_PROTECTION_FINDINGS;
        for test in &tests {
            if listed == limit {
                break;
            }
            let finding = protection(ev, kind, test, d, confirmed);
            if listed == 0 {
                let fit = MAX_PROTECTION_EVIDENCE_BYTES / evidence_bytes(&finding);
                limit = limit.min(fit as usize).max(1);
            }
            listed += 1;
            findings.push(finding);
            if !confirmed {
                let why = if !complete {
                    format!(
                        "{test}: a candidate probe lacks outputs, so other diverging inputs cannot be excluded"
                    )
                } else if diverging > 1 {
                    format!(
                        "{test} cannot be tied to one of {diverging} diverging inputs; map it to its input or review each"
                    )
                } else {
                    format!(
                        "the fault behind {test} has no independent oracle; add a contract or requirement"
                    )
                };
                checks.push(open_question(format!("protection:{test}"), why));
            }
        }
        let omitted = tests.len() - listed;
        if omitted > 0 {
            let remedy = format!(
                "{omitted} more tests lost protection and are not listed; fix the listed ones and rerun"
            );
            checks.push(CheckResult {
                remedy: Some(remedy),
                ..check("protection:omitted".into(), CheckStatus::NotRun, None)
            });
        }
    }

    if !unexplained.is_empty() {
        checks.push(open_question(
            "protection:unexplained".into(),
            unexplained_remedy(&unexplained, complete),
        ));
    }

    let verdict = verdict::evaluate(&EvaluationInput {
        scope: format!("stage:{}", kind.name()),
        checks: checks.clone(),
        findings: findings
            .iter()
            .map(|f| FindingInput {
                id: f.id.clone(),
                certainty: f.certainty,
                severity: f.severity,
                blocking: f.certainty == Certainty::Confirmed && f.severity == Severity::Error,
            })
            .collect(),
        errors: Vec::new(),
    });
    Stage {
        stage: kind.name().into(),
        production: p.into(),
        suite: kind.suite().into(),
        cell_ids,
        checks,
        findings,
        verdict,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unrecorded_candidate_makes_the_match_ambiguous() {
        let kind = RuntimeKind::NativeBuiltin;
        let embedded = crate::fixture::FixtureSource::Embedded;
        let fixture = crate::fixture::load(kind, "standard", &embedded).unwrap();
        let args = [Value::from(1)];
        let call = format!("{}(1)", fixture.function);
        let mut obs = crate::runtime::blank("p", Some("s"), String::new());
        obs.tests_failed = 2;
        obs.failures.push(blindhunk_core::report::Failure {
            test_id: "recorded".into(),
            assertion: call,
            location: String::new(),
            message: String::new(),
        });
        let cell = |id: &str, failing: &[&str]| MatrixCell {
            cell_id: id.into(),
            suite: "s".into(),
            production: "p".into(),
            observation_id: format!("cell:{id}"),
            passed: 0,
            total: 2,
            failing_test_ids: failing.iter().map(|s| s.to_string()).collect(),
            status: CheckStatus::Fail,
        };
        let cells = [cell("s@p", &["recorded", "cut"]), cell("s@base", &[])];
        let observations = [obs];
        let ev = Evidence {
            fixture: &fixture,
            cells: &cells,
            observations: &observations,
            probes: &[],
            changes: &[],
        };
        assert_eq!(ev.caught("s", "p", "s@base", &args), None);

        // A repeated match stays ambiguous; repeats that do not match change nothing.
        let mut obs = observations[0].clone();
        let mut other = obs.failures[0].clone();
        (other.test_id, other.assertion) = ("other".into(), "no".into());
        obs.failures.push(other);
        let observations = [obs];
        for (failing, matched) in [
            (vec!["recorded", "recorded"], None),
            (vec!["other", "recorded", "other"], Some("recorded")),
        ] {
            let cells = [cell("s@p", &failing), cell("s@base", &[])];
            let ev = Evidence {
                fixture: &fixture,
                cells: &cells,
                observations: &observations,
                probes: &[],
                changes: &[],
            };
            let found = ev.caught("s", "p", "s@base", &args).map(|a| a.test_id);
            assert_eq!(found.as_deref(), matched, "{failing:?}");
        }
    }

    #[test]
    fn a_test_is_lost_when_fewer_of_its_name_fail() {
        let kind = RuntimeKind::NativeBuiltin;
        let embedded = crate::fixture::FixtureSource::Embedded;
        let fixture = crate::fixture::load(kind, "standard", &embedded).unwrap();
        type Ids = &'static [&'static str];
        let cases: [(Ids, Ids, Ids, Ids); 5] = [
            // Failing on base, on the candidate and in the stage suite; then what is lost.
            (&[], &["t", "t", "u"], &["t"], &["t", "u"]),
            (&[], &["t", "t"], &["t", "t"], &[]),
            (&["t"], &["t", "t"], &["t"], &["t"]),
            (&["t", "t"], &["t", "t"], &[], &[]),
            (&[], &["u"], &["u"], &[]),
        ];
        for (base, old, stage, want) in cases {
            let cells = [
                ("old@base", base),
                ("old@candidate", old),
                ("candidate@candidate", stage),
            ]
            .map(|(id, failing)| MatrixCell {
                cell_id: id.into(),
                suite: String::new(),
                production: String::new(),
                observation_id: format!("cell:{id}"),
                passed: 0,
                total: 3,
                failing_test_ids: failing.iter().map(|s| s.to_string()).collect(),
                status: CheckStatus::Fail,
            });
            let ev = Evidence {
                fixture: &fixture,
                cells: &cells,
                observations: &[],
                probes: &[],
                changes: &[],
            };
            assert_eq!(
                lost(&ev, StageKind::Broken),
                want,
                "{base:?} {old:?} {stage:?}"
            );
        }
    }

    #[test]
    fn a_qualified_test_is_found_inside_its_class() {
        let suite = "class TestA:\n    def test_one(self):\n        pass\n\nclass TestB:\n\n    def test_zero(self):\n        pass\ntest('handles 1.5', f)\n";
        assert_eq!(test_line(suite, "TestB.test_zero"), Some(6));
        assert_eq!(test_line(suite, "handles 1.5"), Some(8));
        // Gone from its class: the one of another class is not it.
        assert_eq!(test_line(suite, "TestA.test_zero"), None);
    }

    #[test]
    fn location_line_handles_column_and_plain_forms() {
        assert_eq!(location_line("tests/a.bhxt:7"), Some(7));
        assert_eq!(location_line("tests/a.py:12:5"), Some(12));
        assert_eq!(location_line("tests/a.py"), None);
    }

    #[test]
    fn mentions_matches_whole_identifiers_only() {
        assert!(mentions("test test_zero: x", "test_zero"));
        assert!(!mentions("test test_zero_two: x", "test_zero"));
        assert!(!mentions("test my_test_zero: x", "test_zero"));
    }
}
