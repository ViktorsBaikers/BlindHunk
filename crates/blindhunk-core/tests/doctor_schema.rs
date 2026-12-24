use blindhunk_core::doctor::schema_json;
use serde_json::Value;
use std::path::PathBuf;

#[test]
fn doctor_schema_matches_generated() {
    let generated = schema_json();
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../schemas/doctor.v1.schema.json");
    if std::env::var_os("BLINDHUNK_BLESS_SCHEMA").is_some() {
        std::fs::write(&path, &generated).unwrap();
        panic!("schema blessed; rerun without BLINDHUNK_BLESS_SCHEMA");
    }
    let checked_in = std::fs::read_to_string(&path).expect("schemas/doctor.v1.schema.json missing");
    assert!(
        checked_in == generated,
        "schema drift: rerun with BLINDHUNK_BLESS_SCHEMA=1 cargo test -p blindhunk-core --test doctor_schema --locked"
    );
}

/// Every property name of the schema, and every object that leaves one of its own optional.
fn walk(value: &Value, names: &mut Vec<String>, optional: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::Object(properties)) = map.get("properties") {
                let required = map.get("required").and_then(Value::as_array);
                for name in properties.keys() {
                    if !required.is_some_and(|r| r.iter().any(|v| v == name)) {
                        optional.push(name.clone());
                    }
                    names.push(name.clone());
                }
            }
            map.values().for_each(|v| walk(v, names, optional));
        }
        Value::Array(items) => items.iter().for_each(|v| walk(v, names, optional)),
        _ => {}
    }
}

#[test]
fn doctor_schema_has_no_estimate_properties() {
    let schema: Value = serde_json::from_str(&schema_json()).unwrap();
    assert_eq!(schema["properties"]["schema_version"]["const"], "doctor.v1");
    let (mut names, mut optional) = (Vec::new(), Vec::new());
    walk(&schema, &mut names, &mut optional);
    assert!(names.iter().any(|n| n == "numerator"), "{names:?}");
    for banned in ["effectiveness", "coverage", "score", "quality"] {
        assert!(
            !names.iter().any(|n| n == banned),
            "`{banned}` in {names:?}"
        );
    }
    assert_eq!(optional, Vec::<String>::new(), "optional properties");
}
