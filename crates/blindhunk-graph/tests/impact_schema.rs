use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use blindhunk_graph::record::{ImpactRecord, schema_json};
use serde_json::{Value, json};

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn schema() -> Value {
    serde_json::from_str(&schema_json()).expect("generated schema is JSON")
}

/// Every schema object in `value` that names properties, at any depth.
fn objects<'a>(value: &'a Value, found: &mut Vec<&'a serde_json::Map<String, Value>>) {
    match value {
        Value::Object(map) => {
            if map.get("properties").is_some_and(Value::is_object) {
                found.push(map);
            }
            map.values().for_each(|v| objects(v, found));
        }
        Value::Array(items) => items.iter().for_each(|v| objects(v, found)),
        _ => {}
    }
}

fn strings(value: &Value) -> BTreeSet<&str> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {value}"))
        .iter()
        .filter_map(Value::as_str)
        .collect()
}

fn properties<'a>(schema: &'a Value, def: &str) -> &'a serde_json::Map<String, Value> {
    schema["$defs"][def]["properties"]
        .as_object()
        .unwrap_or_else(|| panic!("{def} has no properties"))
}

#[test]
fn impact_schema_matches_generated() {
    let generated = schema_json();
    let path = crate_dir().join("../../schemas/impact.v1.schema.json");
    if std::env::var_os("BLINDHUNK_BLESS_SCHEMA").is_some() {
        std::fs::write(&path, &generated).unwrap();
        panic!("schema blessed; rerun without BLINDHUNK_BLESS_SCHEMA");
    }
    let checked_in = std::fs::read_to_string(&path).expect("schemas/impact.v1.schema.json missing");
    assert!(
        checked_in == generated,
        "schema drift: rerun with BLINDHUNK_BLESS_SCHEMA=1 cargo test -p blindhunk-graph --test impact_schema --locked"
    );
}

#[test]
fn impact_schema_has_no_patch_edit_or_apply_property() {
    let schema = schema();
    let mut found = Vec::new();
    objects(&schema, &mut found);
    assert!(found.len() > 20, "{}", found.len());
    for object in found {
        for name in object["properties"].as_object().unwrap().keys() {
            assert!(
                !["patch", "edit", "apply", "fix", "action"].contains(&name.as_str()),
                "{name}"
            );
        }
    }
}

#[test]
fn impact_schema_advice_is_exactly_three_values() {
    let schema = schema();
    assert_eq!(
        schema["$defs"]["Advice"]["enum"],
        json!(["keep_separate", "boundary_blocked", "suggest_reuse"])
    );
    assert_eq!(
        properties(&schema, "ReuseCandidate")["advice"]["$ref"],
        "#/$defs/Advice"
    );
}

#[test]
fn impact_schema_requires_origin_and_confidence_on_edges() {
    let schema = schema();
    let item = &schema["$defs"]["Item"];
    let required = strings(&item["required"]);
    assert!(required.contains("origin") && required.contains("confidence"));
    let props = properties(&schema, "Item");
    // Neither is nullable.
    assert_eq!(props["origin"]["$ref"], "#/$defs/Origin");
    assert_eq!(props["confidence"]["type"], "number");
    assert_eq!(
        schema["properties"]["items"]["items"]["$ref"],
        "#/$defs/Item"
    );
}

#[test]
fn impact_schema_is_closed_and_has_the_contract_fields() {
    let schema = schema();
    let mut found = Vec::new();
    objects(&schema, &mut found);
    for object in found {
        assert_eq!(object["additionalProperties"], false, "{object:?}");
        let names: BTreeSet<&str> = object["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(strings(&object["required"]), names);
    }
    assert!(properties(&schema, "Item").contains_key("observed_by"));
    let sections = properties(&schema, "Sections");
    assert_eq!(
        sections.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "changed_graph",
            "missed",
            "reuse",
            "tests",
            "unmodified_consumers"
        ]
    );
    for section in sections.values() {
        let name = section["$ref"]
            .as_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap();
        assert_eq!(
            properties(&schema, name)["page"]["$ref"],
            "#/$defs/Page",
            "{name}"
        );
    }
    let page = properties(&schema, "Page");
    assert_eq!(
        page.keys().map(String::as_str).collect::<Vec<_>>(),
        ["next_cursor", "total"]
    );
    assert_eq!(
        schema["$defs"]["EmbeddingStatus"]["enum"],
        json!(["disabled", "not_requested", "ran", "unavailable"])
    );
    let embedding = properties(&schema, "Embedding");
    assert!(embedding.contains_key("reason"));
    assert_eq!(embedding["ignored_repo_config"]["type"], "boolean");
    let reasons = strings(&schema["$defs"]["Reason"]["enum"]);
    for reason in ["changed_during_read", "packages_unlisted"] {
        assert!(reasons.contains(reason), "{reason}");
    }
    assert_eq!(
        properties(&schema, "Incomplete")["reason"]["$ref"],
        "#/$defs/Reason"
    );
    assert_eq!(schema["properties"]["schema_version"]["const"], "impact.v1");
}

/// The places for what the later queries print, each named when it is absent.
#[test]
fn impact_schema_carries_what_later_queries_print() {
    let schema = schema();
    let prop = |def: &str, name: &str| schema["$defs"][def]["properties"][name].clone();
    let list_of = |place: &Value, def: &str| {
        place["type"] == "array" && place["items"]["$ref"] == format!("#/$defs/{def}")
    };
    let nullable = |place: &Value| place["type"] == json!(["string", "null"]);
    let exactly = |def: &str, names: &[&str]| {
        schema["$defs"][def]["properties"]
            .as_object()
            .is_some_and(|found| found.keys().eq(names))
    };
    let checks = [
        (
            "reuse[].target and target_owners",
            prop("ReuseCandidate", "target")["$ref"] == "#/$defs/NodeRef"
                && prop("ReuseCandidate", "target_owners")["type"] == "array",
        ),
        (
            "context.boundaries[] with public[]",
            list_of(&prop("Context", "boundaries"), "Boundaries")
                && list_of(&prop("Boundaries", "public"), "PublicTarget")
                && exactly(
                    "Boundaries",
                    &[
                        "cross_owner_edges",
                        "owners",
                        "package",
                        "paths",
                        "public",
                        "undeclared_dependency",
                    ],
                )
                && exactly(
                    "PublicTarget",
                    &["entry", "external_consumers", "id", "name", "path"],
                ),
        ),
        (
            "a test's span, origin and confidence",
            exactly(
                "Test",
                &[
                    "confidence",
                    "covers",
                    "id",
                    "name",
                    "origin",
                    "path",
                    "reasons",
                    "span",
                ],
            ) && prop("Test", "origin")["$ref"] == "#/$defs/Origin"
                && prop("Test", "confidence")["type"] == "number",
        ),
        ("tests[]", list_of(&schema["properties"]["tests"], "Test")),
        (
            "comparison.invalid_inputs",
            prop("Comparison", "invalid_inputs")["items"] == prop("Comparison", "inputs")["items"]
                && prop("Comparison", "invalid_inputs")["type"] == "array",
        ),
        (
            "boundaries[].paths",
            prop("Boundaries", "paths")["items"]["type"] == "string",
        ),
        (
            "history.status not_requested",
            schema["$defs"]["HistoryStatus"]["enum"]
                == json!(["complete", "incomplete", "not_requested"]),
        ),
        (
            "missed[] and reuse[].node_kind",
            ["Missed", "ReuseCandidate"]
                .iter()
                .all(|def| prop(def, "node_kind")["$ref"] == "#/$defs/NodeKind"),
        ),
        (
            "incomplete[].id and name",
            nullable(&prop("Incomplete", "id")) && nullable(&prop("Incomplete", "name")),
        ),
    ];
    let absent: Vec<&str> = checks
        .iter()
        .filter(|(_, held)| !held)
        .map(|(what, _)| *what)
        .collect();
    assert_eq!(absent, Vec::<&str>::new());
}

fn record() -> Value {
    let page = json!({"total": 1, "next_cursor": null});
    let item = json!({
        "hop": 1, "id": "BH-EDGE-0000000000000000", "kind": "edge", "node_kind": null,
        "edge_kind": "calls", "name": "f", "path": "a.ts",
        "span": {"path": "a.ts", "start_line": 1, "start_col": 1, "end_line": 1, "end_col": 2},
        "from": "BH-SYM-0000000000000000", "to": "BH-SYM-0000000000000001",
        "origin": "proven", "confidence": 1.0, "reasons": ["widened:dynamic_dispatch"],
        "evidence": [{"hop": "tsconfig_paths", "path": "a.ts", "span": null, "detail": null}],
        "crosses_package": false, "public": false, "entry": null, "external_consumers": null,
        "stale": false, "run_id": null, "tier": "trusted-local", "observed_by": []
    });
    let node = json!({"id": "BH-SYM-0000000000000001", "kind": "symbol", "name": "g",
                      "path": "b.py", "span": null});
    let candidate = json!({
        "target": node, "target_owners": ["@other"],
        "id": "BH-SYM-0000000000000000", "node_kind": "symbol", "name": "f", "path": "a.py", "span": null,
        "package": ".", "owners": ["@team"], "public": true,
        "signals": [{"kind": "normalized_syntax", "match": "exact", "score": 1.0}],
        "advice": "keep_separate", "reasons": ["different_domain_owner"],
        "comparison": {"status": "differ", "reason": null, "first_difference": [18],
                       "inputs": [[17], [18], [19]], "invalid_inputs": [[0]]}
    });
    let test = json!({"id": "BH-TEST-0000000000000000", "name": "test_f", "path": "t.py",
                      "span": null, "origin": "inferred", "confidence": 0.6,
                      "covers": [], "reasons": []});
    let missed = json!({
        "id": "BH-SYM-0000000000000000", "node_kind": "file", "name": "f", "path": "a.py", "span": null,
        "signals": [{"kind": "co_change", "detail": ["b.py"], "support": 2, "sample": 2,
                     "last_seen": "2026-01-05", "recency_weight": 0.5}],
        "score": 0.05, "advisory": true
    });
    let discounted = json!({"formatting": 1, "vendored": 1, "mass_rename": 1});
    json!({
        "schema_version": "impact.v1", "tool_version": "0.1.0",
        "root": {"root_id": "BH-ROOT-0000000000000000", "root_alias": "a", "kind": "git"},
        "selection": {"mode": "worktree", "base": null, "head": null},
        "graph": {"digest": "0", "extractors": {"ts": "1", "py": "1", "recognizers": "1"},
                  "classification_version": "v1", "confidence_table": "v1",
                  "heuristic": "heuristic_v1", "calibrated": false},
        "query": {"kind": "callers", "symbol": "f", "paths": [], "depth": 3, "limit": 50},
        "target": {"id": "BH-SYM-0000000000000000", "kind": "symbol", "name": "f",
                   "path": "a.ts", "span": null},
        "page": page, "items": [item.clone()],
        "sections": {
            "changed_graph": {"items": [item.clone()], "page": page},
            "unmodified_consumers": {"items": [], "page": page},
            "reuse": {"items": [candidate.clone()], "page": page},
            "missed": {"items": [missed.clone()], "page": page},
            "tests": {"items": [test.clone()], "page": page}
        },
        "context": {
            "callers": [item.clone()], "utilities": [candidate.clone()],
            "boundaries": [{"package": ".", "owners": [], "paths": ["a.ts"],
                            "public": [{"id": "BH-SYM-0000000000000000", "name": "f",
                                        "path": "a.ts", "entry": null, "external_consumers": 1}],
                            "undeclared_dependency": [], "cross_owner_edges": [item]}],
            "regressions": [{"source": "commit", "commit": "c", "subject": "fix: x",
                             "paths": ["a.py"], "date": "2026-01-05", "advisory": true}],
            "test_plan": {"status": "no_test_reaches", "tests": [], "widened": [test.clone()],
                          "nearest_test_dir": "tests", "incomplete": "caller_cap"}
        },
        "missed": [missed], "reuse": [candidate], "tests": [test],
        "widening": [{"id": null, "path": "a.py", "span": null, "reason": "reflection",
                      "candidates": []}],
        "history": {"status": "incomplete", "reason": "shallow_history",
                    "remedy": "git fetch --unshallow", "commits_read": 1,
                    "discounted": discounted},
        "runtime": {"status": "refused", "reason": null, "run_id": null, "tier": "isolated",
                    "refusals": [{"code": "c", "remedy": "r"}], "observed": 0},
        "embedding": {"status": "unavailable", "reason": "model_copy_failed",
                      "ignored_repo_config": true},
        "incomplete": [{"path": "a.py", "id": null, "name": null,
                        "reason": "packages_unlisted", "owner": null}],
        "stats": {"timings_ms": {"walk": 1, "parse": 2, "resolve": 3, "history": 4},
                  "incomplete_by_reason": {"parse_error": 1}, "discounted": discounted}
    })
}

/// What the types write is what the schema accepts, and nothing may be left out or added.
#[test]
fn a_record_matches_its_schema() {
    let value = record();
    let typed: ImpactRecord = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(&typed).unwrap(), value);
    let validator = jsonschema::validator_for(&schema()).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(&value)
        .map(|e| e.to_string())
        .collect();
    assert_eq!(errors, Vec::<String>::new());
    let mut extra = value.clone();
    extra["items"][0]["patch"] = json!("x");
    assert!(!validator.is_valid(&extra));
    let mut missing = value;
    missing["items"][0]
        .as_object_mut()
        .unwrap()
        .remove("confidence");
    assert!(!validator.is_valid(&missing));
}

#[test]
fn graph_crate_has_no_spawn_or_network_client() {
    fn scan(dir: &Path, files: &mut usize) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                scan(&path, files);
                continue;
            }
            *files += 1;
            let text = std::fs::read_to_string(&path).unwrap();
            // The short forms catch `use std::{net, process}`.
            for needle in [
                "Command::new",
                "std::process",
                "std::net",
                "process::",
                "net::",
                "process as ",
                "net as ",
            ] {
                assert!(!text.contains(needle), "{}: {needle}", path.display());
            }
        }
    }
    let mut files = 0;
    scan(&crate_dir().join("src"), &mut files);
    assert!(files >= 18, "{files}");
}
