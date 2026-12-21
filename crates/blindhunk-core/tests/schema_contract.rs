use blindhunk_core::report::State;
use blindhunk_core::report::{
    CONTAINMENT_NOTE, CheckResult, CheckStatus, ErrorClass, ExitKind, Finding, Observation,
    finding_id, schema_json,
};
use blindhunk_core::verdict::{EvaluationInput, evaluate};
use serde_json::{Value, json};
use std::path::PathBuf;

fn schema_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../schemas/report.v1.schema.json")
}

fn schema() -> Value {
    serde_json::from_str(&schema_json()).unwrap()
}

#[test]
fn schema_matches_generated() {
    let generated = schema_json();
    let path = schema_path();
    if std::env::var_os("BLINDHUNK_BLESS_SCHEMA").is_some() {
        std::fs::write(&path, &generated).unwrap();
        panic!("schema blessed; rerun without BLINDHUNK_BLESS_SCHEMA");
    }
    let checked_in = std::fs::read_to_string(&path).expect("schemas/report.v1.schema.json missing");
    assert!(
        checked_in == generated,
        "schema drift: rerun with BLINDHUNK_BLESS_SCHEMA=1 cargo test -p blindhunk-core --test schema_contract --locked"
    );
}

fn required_of<'a>(root: &'a Value, entity: &str) -> Vec<&'a str> {
    let node = if entity == "Report" {
        root
    } else {
        &root["$defs"][entity]
    };
    node["required"]
        .as_array()
        .unwrap_or_else(|| panic!("{entity} has no required set"))
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect()
}

#[test]
fn required_sets_cover_req012() {
    let root = schema();
    assert_eq!(
        root["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(root["properties"]["schema_version"]["const"], 1);
    let table: &[(&str, &[&str])] = &[
        (
            "Report",
            &[
                "schema_version",
                "run",
                "observations",
                "matrix",
                "stages",
                "coverage",
                "expectation",
                "demo_verdict",
                "process_exit_code",
            ],
        ),
        (
            "Run",
            &[
                "run_id",
                "tool_version",
                "started_at",
                "runtime",
                "variant",
                "trust_tier",
                "containment_note",
                "selected_checks",
                "seed",
                "inputs",
            ],
        ),
        (
            "Inputs",
            &[
                "identity",
                "base_production",
                "candidate_production",
                "corrected_production",
                "old_suite",
                "candidate_suite",
                "restored_suite",
                "contracts",
                "requirements",
            ],
        ),
        (
            "Observation",
            &[
                "check_id",
                "kind",
                "production",
                "suite",
                "command_template",
                "argv",
                "status",
                "error_class",
                "tests_collected",
                "tests_passed",
                "tests_failed",
                "failing_test_ids",
                "failures",
                "duration_ms",
                "exit_state",
                "freshness",
                "runner_version",
                "remedy",
            ],
        ),
        (
            "MatrixCell",
            &[
                "cell_id",
                "suite",
                "production",
                "observation_id",
                "passed",
                "total",
                "failing_test_ids",
                "status",
            ],
        ),
        (
            "Stage",
            &[
                "stage",
                "production",
                "suite",
                "cell_ids",
                "checks",
                "findings",
                "verdict",
            ],
        ),
        (
            "CheckResult",
            &[
                "check_id",
                "required",
                "status",
                "error_class",
                "scope_rule",
                "remedy",
            ],
        ),
        (
            "Finding",
            &[
                "id",
                "rule",
                "rule_version",
                "category",
                "severity",
                "certainty",
                "origin",
                "location",
                "requirement_ids",
                "evidence_ids",
                "witness",
                "message",
                "repair",
                "reproduce",
                "test_diff",
                "failing_assertion",
                "rollback",
            ],
        ),
        ("Location", &["path", "line", "byte_offset"]),
        (
            "Witness",
            &[
                "case_id",
                "input_domain",
                "args",
                "base",
                "candidate",
                "reverted",
            ],
        ),
        (
            "Verdict",
            &[
                "state",
                "exit_code",
                "scope",
                "mandatory_complete",
                "blocking",
                "unknown_checks",
                "reasons",
                "omissions",
            ],
        ),
        (
            "Reason",
            &["code", "check_id", "finding_id", "message", "remedy"],
        ),
        (
            "Coverage",
            &[
                "production",
                "status",
                "numerator",
                "denominator",
                "unit",
                "reason",
            ],
        ),
        ("Expectation", &["source", "matched", "mismatches"]),
    ];
    for (entity, fields) in table {
        let required = required_of(&root, entity);
        for field in *fields {
            assert!(required.contains(field), "{entity}.required lacks {field}");
        }
    }
    assert!(!required_of(&root, "Report").contains(&"replay"));
    assert!(root["properties"]["replay"].is_object());
}

fn obs(
    collected: u32,
    failed: u32,
    error_class: Option<&str>,
    kind: &str,
    code: Option<i32>,
) -> Observation {
    serde_json::from_value(json!({
        "check_id": "cell:old@base",
        "kind": "suite",
        "production": "base",
        "suite": "old",
        "command_template": "t",
        "argv": [],
        "status": "pass",
        "error_class": error_class,
        "tests_collected": collected,
        "tests_passed": collected.saturating_sub(failed),
        "tests_failed": failed,
        "failing_test_ids": [],
        "failures": [],
        "duration_ms": 1,
        "exit_state": {"kind": kind, "code": code},
        "freshness": "fresh",
        "runner_version": null,
        "remedy": "run it"
    }))
    .unwrap()
}

fn observation(collected: u32, failed: u32, error_class: Option<&str>) -> Observation {
    obs(collected, failed, error_class, "in_process", None)
}

#[test]
fn zero_collected_is_inconclusive_no_tests() {
    use CheckStatus::{Cancelled, Fail, Inconclusive, Pass};
    use ErrorClass::{NoTests, NonAssertionFailure, Timeout};
    assert_eq!(
        observation(0, 0, None).derive_status(),
        (Inconclusive, Some(NoTests))
    );
    assert_eq!(observation(3, 0, None).derive_status(), (Pass, None));
    assert_eq!(observation(3, 1, None).derive_status(), (Fail, None));
    assert_eq!(
        observation(3, 0, Some("timeout")).derive_status(),
        (Inconclusive, Some(Timeout))
    );
    assert_eq!(
        observation(3, 0, Some("cancelled")).derive_status(),
        (Cancelled, Some(ErrorClass::Cancelled))
    );
    let exit = |collected, passed, failed, kind: &str, code| {
        let mut o = obs(collected, failed, None, kind, code);
        o.tests_passed = passed;
        o.derive_status()
    };
    assert_eq!(
        exit(3, 3, 0, "timeout", None),
        (Inconclusive, Some(Timeout))
    );
    assert_eq!(
        exit(3, 3, 0, "signaled", Some(9)),
        (Inconclusive, Some(NonAssertionFailure))
    );
    assert_eq!(
        exit(3, 3, 0, "exited", Some(1)),
        (Inconclusive, Some(NonAssertionFailure))
    );
    assert_eq!(exit(3, 3, 0, "exited", Some(0)), (Pass, None));
    assert_eq!(exit(3, 2, 1, "exited", Some(1)), (Fail, None));
    assert_eq!(exit(3, u32::MAX, 1, "exited", Some(1)), (Fail, None));
    assert_eq!(
        exit(0, 0, 0, "exited", Some(5)),
        (Inconclusive, Some(NoTests))
    );
    assert_eq!(
        exit(3, 0, 0, "exited", Some(0)),
        (Inconclusive, Some(NoTests))
    );
    assert_eq!(
        exit(3, 0, 0, "cancelled", None),
        (Cancelled, Some(ErrorClass::Cancelled))
    );
    assert_eq!(
        obs(3, 0, None, "exited", Some(0)).exit_state.kind,
        ExitKind::Exited
    );
}

#[test]
fn zero_tests_never_pass_through_the_verdict() {
    let o = observation(0, 0, None);
    let (status, error_class) = o.derive_status();
    let check = CheckResult {
        check_id: o.check_id.clone(),
        required: true,
        status,
        error_class,
        scope_rule: None,
        remedy: o.remedy.clone(),
    };
    let v = evaluate(&EvaluationInput {
        scope: "stage:broken".into(),
        checks: vec![check],
        findings: vec![],
        errors: vec![],
    });
    assert_eq!((v.state, v.exit_code), (State::Inconclusive, 2));
    assert_eq!(v.unknown_checks, ["cell:old@base"]);
    assert_eq!(v.reasons[0].remedy.as_deref(), Some("run it"));
}

#[test]
fn trust_tier_is_single_valued_and_note_denies_containment() {
    let root = schema();
    assert_eq!(root["$defs"]["TrustTier"]["enum"], json!(["trusted-local"]));
    assert_eq!(
        root["$defs"]["Run"]["properties"]["trust_tier"]["$ref"],
        "#/$defs/TrustTier"
    );
    assert!(CONTAINMENT_NOTE.starts_with("trusted-local:"));
    assert!(CONTAINMENT_NOTE.contains("not hostile-code containment"));
}

fn finding(line: u32, evidence: &str) -> Finding {
    serde_json::from_value(json!({
        "id": "BH-x", "rule": "BH.BEHAVIOR.PRESERVE", "rule_version": 1,
        "category": "regression", "severity": "error", "certainty": "confirmed",
        "origin": "behavior_comparison",
        "location": {"path": "src/retries.py", "line": line, "byte_offset": null},
        "requirement_ids": [], "evidence_ids": [evidence], "witness": null,
        "message": "m", "repair": {"scope": [], "actions": []},
        "reproduce": {"argv": []}, "test_diff": null,
        "failing_assertion": null, "rollback": null
    }))
    .unwrap()
}

#[test]
fn finding_id_ignores_line_run_and_path() {
    let (a, b) = (finding(2, "run-1"), finding(40, "run-2"));
    assert_ne!(a.location.line, b.location.line);
    let id = a.fingerprint("retries", "retry-zero");
    assert_eq!(id, b.fingerprint("retries", "retry-zero"));
    assert_eq!(
        id,
        finding_id(
            "BH.BEHAVIOR.PRESERVE",
            "src/retries.py",
            "retries",
            "retry-zero"
        )
    );
    assert!(id.starts_with("BH-") && id.len() == 19);
    assert!(
        id[3..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    let direct = blake3::hash(b"BH.BEHAVIOR.PRESERVE\0src/retries.py\0retries\0retry-zero");
    assert_eq!(id, format!("BH-{}", &direct.to_hex()[..16]));
    for other in [
        finding_id(
            "BH.TESTS.PROTECTION_LOSS",
            "src/retries.py",
            "retries",
            "retry-zero",
        ),
        finding_id(
            "BH.BEHAVIOR.PRESERVE",
            "src/retries.ts",
            "retries",
            "retry-zero",
        ),
        finding_id(
            "BH.BEHAVIOR.PRESERVE",
            "src/retries.py",
            "other",
            "retry-zero",
        ),
        finding_id(
            "BH.BEHAVIOR.PRESERVE",
            "src/retries.py",
            "retries",
            "retry-one",
        ),
        finding_id(
            "BH.BEHAVIOR.PRESERVE",
            "src/retries.pyretries",
            "",
            "retry-zero",
        ),
    ] {
        assert_ne!(id, other);
    }
}

#[test]
#[should_panic(expected = "project-relative")]
fn finding_id_rejects_machine_paths() {
    finding_id("r", "/tmp/bh-work-1/src/retries.py", "s", "c");
}

#[test]
fn missing_nullable_field_is_rejected() {
    let mut v = json!({
        "check_id": "c", "required": true, "status": "pass",
        "error_class": null, "scope_rule": null, "remedy": null
    });
    assert!(serde_json::from_value::<CheckResult>(v.clone()).is_ok());
    v.as_object_mut().unwrap().remove("remedy");
    assert!(serde_json::from_value::<CheckResult>(v).is_err());
}

#[test]
fn additive_fields_stay_optional() {
    let root = schema();
    let report = required_of(&root, "Report");
    assert!(!report.contains(&"replay"));
    let run = required_of(&root, "Run");
    assert!(!run.contains(&"cache"), "{run:?}");
    assert!(root["$defs"]["Run"]["properties"]["cache"].is_object());
    for entity in ["RunCache", "CacheComponent", "CacheProof", "MatchedFile"] {
        let fields = root["$defs"][entity]["properties"].as_object().unwrap();
        let required = required_of(&root, entity);
        assert!(
            fields.keys().all(|k| required.contains(&k.as_str())),
            "{entity} has an optional field"
        );
    }
    assert_eq!(
        root["$defs"]["IdentityKind"]["enum"],
        json!(["provisional-blake3", "snapshot-v1"])
    );
    assert_eq!(
        root["$defs"]["Freshness"]["enum"],
        json!(["fresh", "reused", "stale"])
    );
    assert_eq!(
        root["$defs"]["CacheStatus"]["enum"],
        json!(["reused", "executed"])
    );
    assert_eq!(
        root["$defs"]["CacheStore"]["enum"],
        json!(["available", "unavailable"])
    );
}

#[test]
fn m01_report_shape_still_validates() {
    use blindhunk_core::report::{CacheStatus, Freshness, IdentityKind, Run, RunCache};
    let digest = |p: &str| json!({"path": p, "blake3": "0".repeat(64)});
    let m01 = json!({
        "run_id": "run-1", "tool_version": "0.1.0", "started_at": "2026-01-01T00:00:00Z",
        "runtime": "native-builtin", "variant": "standard", "trust_tier": "trusted-local",
        "containment_note": CONTAINMENT_NOTE, "selected_checks": [], "seed": 0,
        "inputs": {
            "identity": "provisional-blake3",
            "base_production": digest("a"), "candidate_production": digest("b"),
            "corrected_production": digest("c"), "old_suite": digest("d"),
            "candidate_suite": digest("e"), "restored_suite": digest("f"),
            "contracts": [], "requirements": digest("g"),
        },
    });
    let run: Run = serde_json::from_value(m01.clone()).unwrap();
    assert_eq!(run.inputs.identity, IdentityKind::ProvisionalBlake3);
    assert!(run.cache.is_none());
    assert_eq!(
        serde_json::to_value(&run).unwrap(),
        m01,
        "no cache key emitted"
    );
    let cached = json!({"store": "available", "reason": null, "components": [{
        "component": "demo-cell:old@base", "key": "k", "status": "reused", "reason": null,
        "proof": {"source_run_id": "run-0", "matched": [
            {"side": "head", "path": "p", "mode": "100644", "blake3": "0".repeat(64)}
        ]},
    }]});
    let cache: RunCache = serde_json::from_value(cached).unwrap();
    assert_eq!(cache.components[0].status, CacheStatus::Reused);
    assert_eq!(
        Freshness::Reused,
        serde_json::from_value(json!("reused")).unwrap()
    );
    let mut nullable = json!({"store": "available", "components": []});
    assert!(
        serde_json::from_value::<RunCache>(nullable.take()).is_err(),
        "reason is required"
    );
}
