use blindhunk_repo::classify::Class;
use blindhunk_repo::identity::file_digest;
use blindhunk_repo::record::{
    CLASSIFICATION_VERSION, IGNORED_LISTED_NOT_HASHED, IncompleteReason, Mode, RENAME_DETECTION,
    SCHEMA_VERSION, SnapshotRecord, schema_json,
};
use serde_json::{Value, json};
use std::path::PathBuf;

fn schema_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../schemas/snapshot.v1.schema.json")
}

fn schema() -> Value {
    serde_json::from_str(&schema_json()).expect("generated schema is JSON")
}

#[test]
fn snapshot_schema_matches_generated() {
    let generated = schema_json();
    let path = schema_path();
    if std::env::var_os("BLINDHUNK_BLESS_SCHEMA").is_some() {
        std::fs::write(&path, &generated).unwrap();
        panic!("schema blessed; rerun without BLINDHUNK_BLESS_SCHEMA");
    }
    let checked_in =
        std::fs::read_to_string(&path).expect("schemas/snapshot.v1.schema.json missing");
    assert!(
        checked_in == generated,
        "schema drift: rerun with BLINDHUNK_BLESS_SCHEMA=1 cargo test -p blindhunk-repo --test snapshot_schema --locked"
    );
}

fn node<'a>(root: &'a Value, entity: &str) -> &'a Value {
    if entity == "SnapshotRecord" {
        root
    } else {
        &root["$defs"][entity]
    }
}

fn required_of<'a>(root: &'a Value, entity: &str) -> Vec<&'a str> {
    node(root, entity)["required"]
        .as_array()
        .unwrap_or_else(|| panic!("{entity} has no required set"))
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect()
}

const CLASSES: [&str; 9] = [
    "policy",
    "requirements",
    "ci",
    "environment",
    "test_fixtures",
    "tests",
    "docs",
    "source",
    "unknown",
];

#[test]
fn required_sets_cover_req015() {
    let root = schema();
    assert_eq!(
        root["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(
        root["properties"]["schema_version"]["const"],
        SCHEMA_VERSION
    );
    assert_eq!(SCHEMA_VERSION, "snapshot.v1");
    assert_eq!(
        root["properties"]["classification_version"]["const"],
        CLASSIFICATION_VERSION
    );
    assert_eq!(CLASSIFICATION_VERSION, "v1");
    assert_eq!(
        root["properties"]["rename_detection"]["const"],
        RENAME_DETECTION
    );
    assert_eq!(RENAME_DETECTION, "exact_content_v1");
    assert_eq!(root["properties"]["created_at"]["format"], "date-time");
    let table: &[(&str, &[&str])] = &[
        (
            "SnapshotRecord",
            &[
                "schema_version",
                "tool_version",
                "created_at",
                "root",
                "comparison",
                "selection",
                "inclusion",
                "classification_version",
                "rename_detection",
                "identities",
                "entries",
                "dirty",
                "ignored_paths",
                "incomplete",
            ],
        ),
        ("Root", &["root_id", "root_alias", "worktree_id", "kind"]),
        ("Comparison", &["status", "reason"]),
        ("Selection", &["mode", "base", "head", "task_start_id"]),
        ("RevisionRef", &["spec", "commit"]),
        ("Inclusion", &["untracked", "paths", "ignored"]),
        ("Identities", &["base", "head", "staged", "unstaged"]),
        ("ClassIdentities", &CLASSES),
        (
            "Entry",
            &[
                "path",
                "old_path",
                "status",
                "class",
                "old_mode",
                "new_mode",
                "binary",
                "old_digest",
                "new_digest",
                "generated",
                "incomplete",
            ],
        ),
        ("Dirty", &["staged", "unstaged", "untracked"]),
        ("IncompleteEntry", &["side", "path", "reason"]),
    ];
    for (entity, fields) in table {
        let mut required = required_of(&root, entity);
        let mut want = fields.to_vec();
        required.sort_unstable();
        want.sort_unstable();
        assert_eq!(required, want, "{entity}.required");
    }
}

fn enum_of(root: &Value, entity: &str) -> Vec<String> {
    let node = &root["$defs"][entity];
    let values = node["enum"].as_array().unwrap_or_else(|| {
        // schemars may emit `oneOf` of `const`s for documented variants
        panic!("{entity} is not an enum: {node}")
    });
    values
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn enums_match_contract() {
    let root = schema();
    let table: &[(&str, &[&str])] = &[
        ("RootKind", &["git", "directory"]),
        ("ComparisonStatus", &["available", "unavailable"]),
        (
            "ComparisonReason",
            &["not a git repository", "git unavailable"],
        ),
        (
            "SelectionMode",
            &[
                "worktree",
                "staged",
                "revisions",
                "merge_base",
                "commit",
                "task_start",
                "directory",
            ],
        ),
        (
            "EntryStatus",
            &[
                "added",
                "modified",
                "deleted",
                "renamed",
                "copied",
                "type_changed",
                "present",
            ],
        ),
        ("Mode", &["100644", "100755", "120000", "160000"]),
        ("Class", &CLASSES),
        ("Side", &["base", "head"]),
        (
            "IncompleteReason",
            &[
                "lfs_pointer",
                "submodule",
                "nested_repository",
                "unreadable",
                "too_large",
                "missing_object",
                "non_utf8_path",
                "unmerged",
            ],
        ),
    ];
    for (entity, values) in table {
        assert_eq!(enum_of(&root, entity), *values, "{entity}");
    }
    assert_eq!(
        node(&root, "Inclusion")["properties"]["ignored"]["const"],
        IGNORED_LISTED_NOT_HASHED
    );
    assert_eq!(IGNORED_LISTED_NOT_HASHED, "listed_not_hashed");
}

fn class_map(seed: char) -> Value {
    CLASSES
        .iter()
        .map(|c| (c.to_string(), json!(seed.to_string().repeat(64))))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn sample() -> Value {
    json!({
        "schema_version": "snapshot.v1",
        "tool_version": "0.1.0",
        "created_at": "2026-12-21T00:00:00Z",
        "root": {
            "root_id": "BH-ROOT-0123456789abcdef",
            "root_alias": "repo",
            "worktree_id": "BH-WT-0123456789abcdef",
            "kind": "git"
        },
        "comparison": {"status": "available", "reason": null},
        "selection": {
            "mode": "worktree",
            "base": {"spec": "HEAD", "commit": "a".repeat(40)},
            "head": null,
            "task_start_id": null
        },
        "inclusion": {"untracked": false, "paths": [], "ignored": "listed_not_hashed"},
        "classification_version": "v1",
        "rename_detection": "exact_content_v1",
        "identities": {
            "base": class_map('a'),
            "head": class_map('b'),
            "staged": class_map('c'),
            "unstaged": class_map('d')
        },
        "entries": [{
            "path": "src/main.rs",
            "old_path": null,
            "status": "modified",
            "class": "source",
            "old_mode": "100644",
            "new_mode": "100755",
            "binary": false,
            "old_digest": "e".repeat(64),
            "new_digest": "f".repeat(64),
            "generated": false,
            "incomplete": null
        }],
        "dirty": {"staged": [], "unstaged": ["src/main.rs"], "untracked": []},
        "ignored_paths": [],
        "incomplete": [{"side": "head", "path": "big.bin", "reason": "too_large"}]
    })
}

#[test]
fn sample_record_validates_and_round_trips() {
    let validator = jsonschema::validator_for(&schema()).expect("schema compiles");
    let record = sample();
    assert!(
        validator.is_valid(&record),
        "{:?}",
        validator.validate(&record)
    );
    let typed: SnapshotRecord = serde_json::from_value(record.clone()).unwrap();
    assert_eq!(serde_json::to_value(&typed).unwrap(), record);

    let drop = |path: &[&str]| {
        let mut v = record.clone();
        let mut node = &mut v;
        for key in &path[..path.len() - 1] {
            node = &mut node[*key];
        }
        node.as_object_mut().unwrap().remove(path[path.len() - 1]);
        v
    };
    for path in [
        &["root", "root_id"][..],
        &["selection", "task_start_id"],
        &["entries"],
        &["identities", "staged"],
    ] {
        let broken = drop(path);
        assert!(!validator.is_valid(&broken), "{path:?} removable");
        assert!(
            serde_json::from_value::<SnapshotRecord>(broken).is_err(),
            "{path:?}"
        );
    }
    let mut bad = record.clone();
    bad["identities"]["base"]["docs"] = json!("xyz");
    assert!(!validator.is_valid(&bad));
    let mut bad = record;
    bad["root"]["root_id"] = json!("BH-ROOT-XYZ");
    assert!(!validator.is_valid(&bad));
}

#[test]
fn wire_names_equal_as_str() {
    for v in Class::ALL {
        assert_eq!(serde_json::to_value(v).unwrap(), v.as_str());
    }
    for v in Mode::ALL {
        assert_eq!(serde_json::to_value(v).unwrap(), v.as_str());
    }
    for v in IncompleteReason::ALL {
        assert_eq!(serde_json::to_value(v).unwrap(), v.as_str());
    }
}

#[test]
fn file_digest_is_raw_bytes_blake3() {
    let crlf = b"a\r\nb\r\n";
    assert_eq!(file_digest(crlf), blake3::hash(crlf).to_hex().to_string());
    assert_ne!(file_digest(crlf), file_digest(b"a\nb\n"));
    assert_eq!(file_digest(b""), blake3::hash(b"").to_hex().to_string());
}

#[test]
fn nullable_and_negative_samples() {
    let validator = jsonschema::validator_for(&schema()).expect("schema compiles");
    let ok = |v: &Value| {
        assert!(validator.is_valid(v), "{:?}", validator.validate(v));
        let typed: SnapshotRecord = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(&serde_json::to_value(&typed).unwrap(), v);
    };
    let bad = |v: &Value, what: &str| {
        assert!(!validator.is_valid(v), "{what} accepted");
    };

    let mut v = sample();
    v["identities"]["base"] = Value::Null;
    v["identities"]["staged"] = Value::Null;
    v["identities"]["unstaged"] = Value::Null;
    v["entries"][0]["old_path"] = json!("src/old.rs");
    v["entries"][0]["status"] = json!("renamed");
    v["entries"][0]["incomplete"] = json!("lfs_pointer");
    v["entries"][0]["binary"] = Value::Null;
    v["entries"][0]["new_digest"] = Value::Null;
    v["selection"]["task_start_id"] = json!("BH-TASK-0123456789abcdef");
    v["comparison"] = json!({"status": "unavailable", "reason": "git unavailable"});
    ok(&v);

    let mut b = v.clone();
    b["selection"]["task_start_id"] = json!("BH-TASK-XYZ");
    bad(&b, "task_start_id");
    let mut b = v.clone();
    b["selection"]["task_start_id"] = json!("BH-TASK-0123456789ABCDEF");
    bad(&b, "uppercase task_start_id");
    let mut b = v.clone();
    b["root"]["worktree_id"] = json!("BH-WT-0123456789abcdeg");
    bad(&b, "worktree_id");
    let mut b = v.clone();
    b["root"]["worktree_id"] = json!("BH-WT-0123");
    bad(&b, "short worktree_id");
    let mut b = v.clone();
    b["entries"][0]["old_digest"] = json!("abc");
    bad(&b, "short digest");
    let mut b = v.clone();
    b["identities"]["head"]["tenth"] = json!("a".repeat(64));
    bad(&b, "tenth class key");
    let mut b = v.clone();
    b["identities"]["head"]
        .as_object_mut()
        .unwrap()
        .remove("ci");
    bad(&b, "missing class key");
    assert!(serde_json::from_value::<SnapshotRecord>(b).is_err());
}
