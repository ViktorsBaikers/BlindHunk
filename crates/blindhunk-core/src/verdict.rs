use std::collections::{HashMap, HashSet};

use crate::report::{
    Certainty, CheckResult, CheckStatus, Reason, ReasonCode, Severity, State, Verdict,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindingInput {
    pub id: String,
    pub certainty: Certainty,
    pub severity: Severity,
    pub blocking: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvaluationInput {
    pub scope: String,
    pub checks: Vec<CheckResult>,
    pub findings: Vec<FindingInput>,
    pub errors: Vec<String>,
}

fn scoped(check: &CheckResult) -> bool {
    check
        .scope_rule
        .as_deref()
        .is_some_and(|rule| !rule.trim().is_empty())
}

/// Appends `id` unless `seen` has it; `list` keeps the first occurrences in order.
fn push_unique<'a>(list: &mut Vec<String>, seen: &mut HashSet<&'a str>, id: &'a str) {
    if seen.insert(id) {
        list.push(id.to_owned());
    }
}

/// PRD §4.4: the state is the highest hit under CANCELLED > ERROR > FAIL > INCONCLUSIVE > WARN > PASS; every reason is kept.
pub fn evaluate(input: &EvaluationInput) -> Verdict {
    let mut reasons: Vec<(State, Reason)> = Vec::new();
    let mut blocking = Vec::new();
    let mut unknown_checks = Vec::new();
    let mut omissions = Vec::new();
    let mut mandatory_complete = true;
    let mut contradictory = HashSet::new();
    let (mut unknown_seen, mut omitted_seen) = (HashSet::new(), HashSet::new());
    // Per id: its first status, whether another differs from it, and whether any check is required.
    let mut groups = HashMap::new();
    for check in &input.checks {
        let group = groups
            .entry(check.check_id.as_str())
            .or_insert((check.status, false, false));
        group.1 |= group.0 != check.status;
        group.2 |= check.required;
    }

    let mut reason = |state: State,
                      code: ReasonCode,
                      check: Option<&CheckResult>,
                      finding: Option<&str>,
                      message: String| {
        reasons.push((
            state,
            Reason {
                code,
                check_id: check.map(|c| c.check_id.clone()),
                finding_id: finding.map(str::to_owned),
                message,
                remedy: check.and_then(|c| c.remedy.clone()),
            },
        ));
    };

    for check in &input.checks {
        let id = check.check_id.as_str();
        let (_, conflicts, required) = groups[id];
        if conflicts && contradictory.insert(id) {
            let state = if required {
                State::Inconclusive
            } else {
                State::Warn
            };
            reason(
                state,
                ReasonCode::ContradictoryStatus,
                Some(check),
                None,
                format!("check {id} has conflicting statuses"),
            );
            if required {
                push_unique(&mut unknown_checks, &mut unknown_seen, id);
                mandatory_complete = false;
            }
        }
        let status = check.status;
        let unscoped_na = status == CheckStatus::NotApplicable && !scoped(check);
        if matches!(status, CheckStatus::NotRun | CheckStatus::Stale) || unscoped_na {
            push_unique(&mut omissions, &mut omitted_seen, id);
        }
        if status == CheckStatus::Cancelled {
            reason(
                State::Cancelled,
                ReasonCode::CheckCancelled,
                Some(check),
                None,
                format!("check {id} was cancelled"),
            );
            if check.required {
                push_unique(&mut unknown_checks, &mut unknown_seen, id);
                mandatory_complete = false;
            }
            continue;
        }
        let (unknown_state, code) = if check.required {
            (State::Inconclusive, ReasonCode::RequiredCheckUnknown)
        } else {
            (State::Warn, ReasonCode::OptionalCheckNotPassing)
        };
        match status {
            CheckStatus::Pass => {}
            CheckStatus::NotApplicable if !unscoped_na => {}
            CheckStatus::Fail if check.required => {
                reason(
                    State::Fail,
                    ReasonCode::RequiredCheckFailed,
                    Some(check),
                    None,
                    format!("required check {id} failed"),
                );
            }
            CheckStatus::Fail => {
                reason(
                    State::Warn,
                    code,
                    Some(check),
                    None,
                    format!("optional check {id} failed"),
                );
            }
            CheckStatus::NotApplicable => {
                let code = if check.required {
                    ReasonCode::ScopeRuleMissing
                } else {
                    code
                };
                reason(
                    unknown_state,
                    code,
                    Some(check),
                    None,
                    format!("check {id} is not_applicable without a scope rule"),
                );
                if check.required {
                    push_unique(&mut unknown_checks, &mut unknown_seen, id);
                    mandatory_complete = false;
                }
            }
            _ => {
                reason(
                    unknown_state,
                    code,
                    Some(check),
                    None,
                    format!("check {id} is {}", status.as_str()),
                );
                if check.required {
                    push_unique(&mut unknown_checks, &mut unknown_seen, id);
                    mandatory_complete = false;
                }
            }
        }
    }

    for message in &input.errors {
        reason(
            State::Error,
            ReasonCode::EvaluationError,
            None,
            None,
            message.clone(),
        );
    }

    for finding in &input.findings {
        let id = finding.id.as_str();
        if finding.blocking && finding.severity == Severity::Info {
            reason(
                State::Error,
                ReasonCode::InvalidFinding,
                None,
                Some(id),
                format!("finding {id} is blocking with info severity"),
            );
        } else if finding.blocking && finding.certainty == Certainty::Confirmed {
            blocking.push(finding.id.clone());
            reason(
                State::Fail,
                ReasonCode::BlockingFinding,
                None,
                Some(id),
                format!("confirmed blocking finding {id}"),
            );
        } else if finding.severity != Severity::Info {
            reason(
                State::Warn,
                ReasonCode::AdvisoryFinding,
                None,
                Some(id),
                format!("advisory finding {id}"),
            );
        }
    }

    let state = reasons.iter().map(|(s, _)| *s).max().unwrap_or(State::Pass);
    reasons.sort_by_key(|(s, _)| std::cmp::Reverse(*s));
    Verdict {
        state,
        exit_code: state.exit_code(),
        scope: input.scope.clone(),
        mandatory_complete,
        blocking,
        unknown_checks,
        reasons: reasons.into_iter().map(|(_, r)| r).collect(),
        omissions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use CheckStatus::*;

    const STATUSES: [CheckStatus; 7] = [
        Pass,
        Fail,
        Inconclusive,
        NotRun,
        NotApplicable,
        Cancelled,
        Stale,
    ];

    fn chk(id: &str, required: bool, status: CheckStatus, scope: Option<&str>) -> CheckResult {
        CheckResult {
            check_id: id.into(),
            required,
            status,
            error_class: None,
            scope_rule: scope.map(Into::into),
            remedy: Some(format!("fix {id}")),
        }
    }

    fn input(checks: Vec<CheckResult>) -> EvaluationInput {
        EvaluationInput {
            scope: "stage:broken".into(),
            checks,
            findings: vec![],
            errors: vec![],
        }
    }

    fn finding(id: &str, certainty: Certainty, severity: Severity, blocking: bool) -> FindingInput {
        FindingInput {
            id: id.into(),
            certainty,
            severity,
            blocking,
        }
    }

    fn state_input(state: State) -> EvaluationInput {
        let mut i = input(vec![]);
        match state {
            State::Pass => {}
            State::Warn => {
                i.findings
                    .push(finding("w", Certainty::Observed, Severity::Warning, false))
            }
            State::Inconclusive => i.checks.push(chk("i", true, NotRun, None)),
            State::Fail => {
                i.findings
                    .push(finding("f", Certainty::Confirmed, Severity::Error, true))
            }
            State::Error => i.errors.push("bad input".into()),
            State::Cancelled => i.checks.push(chk("c", false, Cancelled, None)),
        }
        i
    }

    #[test]
    fn status_table_required_and_optional() {
        for status in STATUSES {
            let (req, opt) = match status {
                Pass => (State::Pass, State::Pass),
                Fail => (State::Fail, State::Warn),
                Inconclusive | NotRun | Stale => (State::Inconclusive, State::Warn),
                NotApplicable => (State::Inconclusive, State::Warn),
                Cancelled => (State::Cancelled, State::Cancelled),
            };
            let r = evaluate(&input(vec![chk("a", true, status, None)]));
            assert_eq!(
                (r.state, r.exit_code),
                (req, req.exit_code()),
                "required {status:?}"
            );
            let o = evaluate(&input(vec![chk("a", false, status, None)]));
            assert_eq!(
                (o.state, o.exit_code),
                (opt, opt.exit_code()),
                "optional {status:?}"
            );
        }
        for required in [true, false] {
            let v = evaluate(&input(vec![chk(
                "a",
                required,
                NotApplicable,
                Some("scope:docs"),
            )]));
            assert_eq!((v.state, v.mandatory_complete), (State::Pass, true));
            let v = evaluate(&input(vec![chk("a", required, NotApplicable, Some("  "))]));
            assert_ne!(v.state, State::Pass, "blank scope rule is not a scope rule");
        }
    }

    #[test]
    fn cancelled_required_check_is_incomplete_and_listed() {
        let v = evaluate(&input(vec![chk("c", true, Cancelled, None)]));
        assert_eq!((v.state, v.exit_code), (State::Cancelled, 130));
        assert!(!v.mandatory_complete);
        assert_eq!(v.unknown_checks, ["c"]);
        assert_eq!(v.reasons.len(), 1);
        assert_eq!(v.reasons[0].code, ReasonCode::CheckCancelled);
        assert_eq!(v.reasons[0].remedy.as_deref(), Some("fix c"));
        let v = evaluate(&input(vec![chk("c", false, Cancelled, None)]));
        assert_eq!((v.state, v.mandatory_complete), (State::Cancelled, true));
        assert!(v.unknown_checks.is_empty());
        assert_eq!(v.reasons.len(), 1);
    }

    #[test]
    fn blocking_info_finding_is_an_error() {
        let mut i = input(vec![]);
        i.findings
            .push(finding("b", Certainty::Confirmed, Severity::Info, true));
        let v = evaluate(&i);
        assert_eq!((v.state, v.exit_code), (State::Error, 3));
        assert!(v.blocking.is_empty());
        assert_eq!(v.reasons[0].code, ReasonCode::InvalidFinding);
        assert_eq!(v.reasons[0].finding_id.as_deref(), Some("b"));
    }

    #[test]
    fn required_unknowns_block_pass_and_are_listed() {
        for status in [NotRun, Stale, Inconclusive] {
            let v = evaluate(&input(vec![
                chk("a", true, Pass, None),
                chk("b", true, status, None),
            ]));
            assert_eq!(
                (v.state, v.exit_code, v.mandatory_complete),
                (State::Inconclusive, 2, false)
            );
            assert_eq!(v.unknown_checks, ["b"]);
        }
        let v = evaluate(&input(vec![chk("n", true, NotApplicable, None)]));
        assert_eq!(
            (v.state, v.unknown_checks),
            (State::Inconclusive, vec!["n".to_string()])
        );
        assert_eq!(v.reasons[0].code, ReasonCode::ScopeRuleMissing);
        let v = evaluate(&input(vec![chk("o", false, NotRun, None)]));
        assert_eq!(
            (v.state, v.exit_code, v.mandatory_complete),
            (State::Warn, 0, true)
        );
        assert!(v.unknown_checks.is_empty());
        assert_eq!(v.omissions, ["o"]);
    }

    #[test]
    fn contradictory_statuses_never_pass() {
        for other in [Fail, Inconclusive, NotRun, Stale, NotApplicable, Cancelled] {
            let v = evaluate(&input(vec![
                chk("x", true, Pass, None),
                chk("x", true, other, Some("scope")),
            ]));
            assert_ne!(v.state, State::Pass, "pass vs {other:?}");
            assert!(!v.mandatory_complete || other == Fail);
        }
        let v = evaluate(&input(vec![
            chk("x", true, Pass, None),
            chk("x", true, NotApplicable, Some("scope")),
        ]));
        assert_eq!(v.state, State::Inconclusive);
        assert!(
            v.reasons
                .iter()
                .any(|r| r.code == ReasonCode::ContradictoryStatus)
        );
        assert_eq!(v.unknown_checks, ["x"]);
        let v = evaluate(&input(vec![
            chk("x", false, Pass, None),
            chk("x", false, Fail, None),
        ]));
        assert_eq!(v.state, State::Warn);
        let v = evaluate(&input(vec![
            chk("x", true, Pass, None),
            chk("x", true, Pass, None),
        ]));
        assert_eq!(v.state, State::Pass);
    }

    #[test]
    fn precedence_all_pairs() {
        let order = [
            State::Cancelled,
            State::Error,
            State::Fail,
            State::Inconclusive,
            State::Warn,
            State::Pass,
        ];
        let mut pairs = 0;
        for (i, &high) in order.iter().enumerate() {
            for &low in &order[i + 1..] {
                let (a, b) = (state_input(high), state_input(low));
                let both = EvaluationInput {
                    scope: "s".into(),
                    checks: [a.checks.clone(), b.checks.clone()].concat(),
                    findings: [a.findings.clone(), b.findings.clone()].concat(),
                    errors: [a.errors.clone(), b.errors.clone()].concat(),
                };
                let v = evaluate(&both);
                assert_eq!(v.state, high, "{high:?} over {low:?}");
                assert_eq!(v.exit_code, high.exit_code());
                assert_eq!(
                    v.reasons.len(),
                    evaluate(&a).reasons.len() + evaluate(&b).reasons.len(),
                    "{high:?}/{low:?} keeps secondary reasons"
                );
                pairs += 1;
            }
        }
        assert_eq!(pairs, 15);
        for &s in &order {
            assert_eq!(evaluate(&state_input(s)).state, s);
        }
    }

    #[test]
    fn precedence_keeps_independent_failure_beside_incomplete_tests() {
        let mut i = state_input(State::Fail);
        i.checks.push(chk("suite:x", true, Inconclusive, None));
        let v = evaluate(&i);
        assert_eq!((v.state, v.exit_code), (State::Fail, 1));
        assert_eq!(v.blocking, ["f"]);
        assert_eq!(v.unknown_checks, ["suite:x"]);
        let codes: Vec<_> = v.reasons.iter().map(|r| r.code).collect();
        assert_eq!(
            codes,
            [
                ReasonCode::BlockingFinding,
                ReasonCode::RequiredCheckUnknown
            ]
        );
    }

    #[test]
    fn precedence_exit_codes() {
        let codes: Vec<u8> = [
            State::Pass,
            State::Warn,
            State::Fail,
            State::Inconclusive,
            State::Error,
            State::Cancelled,
        ]
        .map(State::exit_code)
        .to_vec();
        assert_eq!(codes, [0, 0, 1, 2, 3, 130]);
    }

    #[test]
    fn findings_block_only_when_confirmed_and_blocking() {
        use Certainty::*;
        for certainty in [Observed, Heuristic, Semantic] {
            let mut i = input(vec![]);
            i.findings
                .push(finding("o", certainty, Severity::Error, true));
            let v = evaluate(&i);
            assert_eq!((v.state, v.exit_code), (State::Warn, 0), "{certainty:?}");
            assert!(v.blocking.is_empty());
        }
        let mut i = input(vec![]);
        i.findings
            .push(finding("n", Confirmed, Severity::Warning, false));
        assert_eq!(evaluate(&i).state, State::Warn);
        let mut i = input(vec![]);
        i.findings
            .push(finding("i", Confirmed, Severity::Info, false));
        let v = evaluate(&i);
        assert_eq!((v.state, v.reasons.len()), (State::Pass, 0));
    }

    #[test]
    fn reasons_copy_check_remedy() {
        let v = evaluate(&input(vec![
            chk("c1", true, NotRun, None),
            chk("c2", true, Fail, None),
            chk("c3", false, Stale, None),
        ]));
        assert_eq!(v.reasons.len(), 3);
        for r in &v.reasons {
            let id = r.check_id.as_deref().unwrap();
            assert_eq!(r.remedy.as_deref(), Some(format!("fix {id}").as_str()));
        }
        assert_eq!(v.omissions, ["c1", "c3"]);
        assert_eq!(v.scope, "stage:broken");
    }

    #[test]
    fn many_checks_evaluate_in_linear_time() {
        let checks = (0..100_000)
            .map(|i| chk(&format!("protection:{i}"), true, Stale, None))
            .collect();
        let started = std::time::Instant::now();
        let v = evaluate(&input(checks));
        let elapsed = started.elapsed();
        assert!(elapsed.as_secs() < 30, "{elapsed:?}");
        assert_eq!(
            (v.unknown_checks.len(), v.omissions.len()),
            (100_000, 100_000)
        );
    }

    #[test]
    fn repeated_ids_keep_reasons_and_lists_in_order() {
        use ReasonCode::*;
        let v = evaluate(&input(vec![
            chk("b", false, Stale, None),
            chk("a", false, Pass, None),
            chk("b", true, Fail, None),
            chk("c", true, NotRun, None),
            chk("a", false, Cancelled, None),
            chk("c", true, NotRun, None),
        ]));
        let got: Vec<_> = v
            .reasons
            .iter()
            .map(|r| (r.code, r.check_id.as_deref().unwrap()))
            .collect();
        assert_eq!(
            got,
            [
                (CheckCancelled, "a"),
                (RequiredCheckFailed, "b"),
                (ContradictoryStatus, "b"),
                (RequiredCheckUnknown, "c"),
                (RequiredCheckUnknown, "c"),
                (OptionalCheckNotPassing, "b"),
                (ContradictoryStatus, "a"),
            ]
        );
        assert_eq!(v.unknown_checks, ["b", "c"]);
        assert_eq!(v.omissions, ["b", "c"]);
        assert_eq!(v.state, State::Cancelled);
    }

    #[test]
    fn all_pass_is_pass_and_complete() {
        let v = evaluate(&input(vec![
            chk("a", true, Pass, None),
            chk("b", false, Pass, None),
        ]));
        assert_eq!(
            (v.state, v.exit_code, v.mandatory_complete),
            (State::Pass, 0, true)
        );
        assert!(v.reasons.is_empty() && v.blocking.is_empty());
    }
}
