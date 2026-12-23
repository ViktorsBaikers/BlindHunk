//! Config v1: the schema, the layers and their precedence, `runners.toml`, the config directory and
//! the repository root.

mod setup_support;

use blindhunk_cli::cli::ErrorCode;
use blindhunk_cli::setup::config::{
    self, ConfigError, Direction, Domain, Effective, KEYS, Layer, LayerSource, LayerValues, Setting,
};
use blindhunk_cli::setup::paths::{self, RootUnsure};
use blindhunk_cli::setup::registry::{Capability, Scope};
use blindhunk_cli::setup::runners;
use blindhunk_repo::identity;
use blindhunk_repo::record::RootKind;
use blindhunk_runner::plan::{ImageRef, RunnerMapping};
use setup_support::{Env, git};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

/// PRD section 4.2, copied so that an edit of the PRD does not change what is tested.
const EXAMPLE: &str = r#"
schema_version = 1

[core]
profile = "standard"
local_first = true
telemetry = false
incremental = true
baseline = "new-and-worsened"

[ai]
provider = "harness"
model = "inherit"
direct_api = false
fallback_to_paid_api = false
fresh_context = "on-demand"

[integration]
native = true
hooks = true
skills = true
mcp = "auto"
followup_owner = "auto"

[quality]
enabled = true
architecture = true
reuse = true
complexity = true
dead_code = true
integrity = true
dependencies = true

[verification]
test_matrix = true
mutations = "targeted"
behavior = "targeted"
requirements = true
performance = "risk-based"
crossversion = "risk-based"
seed = 42

[repair]
enabled = true
max_iterations = 3
max_extra_reviewers = 0
stop_on_no_progress = true
recheck_after_changes = true

[budgets]
fast_ms = 2000
standard_ms = 60000
deep_ms = 600000
max_workers = 4
max_mutants_per_run = 50
max_probe_inputs_per_symbol = 100
feedback_bytes = 4096

[policy]
block_confirmed_regressions = true
block_approved_rule_violations = true
block_confirmed_protection_loss = true
require_complete_mandatory_checks = true
semantic_findings = "advisory"

[report]
terminal = true
retain_days = 30
include_source_by_default = false
"#;

const ONLY_VERSION: &str = "schema_version = 1\n";

fn source(layer: Layer) -> LayerSource {
    LayerSource {
        layer,
        path: None,
        digest: None,
    }
}

fn load(layer: Layer, text: &str) -> Result<LayerValues, ConfigError> {
    config::load_str(source(layer), text)
}

/// A file that sets one key to the TOML `literal`.
fn text(key: &str, literal: &str) -> String {
    let (section, leaf) = key.split_once('.').unwrap();
    format!("schema_version = 1\n[{section}]\n{leaf} = {literal}\n")
}

fn one(layer: Layer, key: &str, literal: &str) -> LayerValues {
    load(layer, &text(key, literal)).unwrap_or_else(|e| panic!("{key} = {literal}: {e}"))
}

fn literal(value: Setting) -> String {
    match value {
        Setting::Bool(b) => b.to_string(),
        Setting::Int(n) => n.to_string(),
        Setting::Str(s) => format!("\"{s}\""),
    }
}

fn value(effective: &Effective, key: &str) -> String {
    literal(effective.get(key).unwrap().value)
}

fn invalid(result: Result<LayerValues, ConfigError>, key: Option<&str>, what: &str) -> String {
    let error = result.expect_err(what);
    assert_eq!(error.code, ErrorCode::ConfigInvalid, "{what}: {error}");
    assert_eq!(error.key.as_deref(), key, "{what}: {error}");
    error.message
}

/// The refusal of `layers` names the key, both layers and both values.
fn refused(layers: &[LayerValues], key: &str, by: Layer, offending: Layer) {
    let error = config::resolve(layers).expect_err(key);
    assert_eq!(error.code, ErrorCode::ConfigRelaxationRefused, "{error}");
    assert_eq!(error.key.as_deref(), Some(key), "{error}");
    for layer in [by, offending] {
        let named = format!("{} layer", layer.as_str());
        assert!(error.message.contains(&named), "{named}: {error}");
    }
}

#[test]
fn section_4_2_example_equals_empty_file_defaults() {
    let example = config::resolve(&[load(Layer::Repo, EXAMPLE).unwrap()]).unwrap();
    let empty = config::resolve(&[load(Layer::Repo, ONLY_VERSION).unwrap()]).unwrap();
    let builtin = config::resolve(&[]).unwrap();
    for key in KEYS {
        let name = key.name;
        assert_eq!(value(&example, name), value(&empty, name), "{name}");
        assert_eq!(value(&empty, name), value(&builtin, name), "{name}");
        assert_eq!(example.get(name).unwrap().origin, Layer::Repo, "{name}");
        assert_eq!(empty.get(name).unwrap().origin, Layer::Builtin, "{name}");
    }
    // The values themselves are those of the example.
    let table: toml::Table = toml::from_str(EXAMPLE).unwrap();
    for (section, keys) in table.iter().filter(|(name, _)| *name != "schema_version") {
        for (leaf, expected) in keys.as_table().unwrap() {
            let name = format!("{section}.{leaf}");
            assert_eq!(value(&builtin, &name), expected.to_string(), "{name}");
        }
    }
}

#[test]
fn unknown_keys_fail_config_invalid_with_dotted_path() {
    for (body, key) in [
        ("[quality]\nfoo = true", "quality.foo"),
        ("[suppressions]", "suppressions"),
        ("[[suppressions]]\nrule = \"x\"", "suppressions"),
        ("[runners]\nx = 1", "runners"),
        ("[integration]\nscope = \"user\"", "integration.scope"),
        ("[integration.scope]\nx = 1", "integration.scope"),
        ("hosts = [\"codex\"]", "hosts"),
        ("\"core.telemetry\" = true", "core.telemetry"),
        ("[quality]\n\"enabled.x\" = true", "quality.enabled.x"),
        ("[quality]\n\"\" = true", "quality."),
    ] {
        let file = format!("schema_version = 1\n{body}\n");
        for layer in [Layer::Policy, Layer::Repo, Layer::User] {
            invalid(load(layer, &file), Some(key), body);
        }
    }
    // Wrong types and values outside the domain.
    for (key, bad) in [
        ("core.profile", "\"ci\""),
        ("core.profile", "\"\""),
        ("core.profile", "\"Strict\""),
        ("core.baseline", "\"all\""),
        ("integration.followup_owner", "\"user\""),
        ("integration.mcp", "true"),
        ("quality.enabled", "\"true\""),
        ("quality.enabled", "1"),
        ("quality.enabled", "[true, \"x\", 1]"),
        ("quality.enabled", "{ a = 1 }"),
        ("budgets.max_workers", "-1"),
        ("budgets.max_workers", "4294967296"),
        ("budgets.max_workers", "9223372036854775807"),
        ("budgets.max_workers", "4.0"),
        ("budgets.max_workers", "1979-05-27"),
        ("budgets.max_workers", "\"4\""),
        ("repair.max_iterations", "-0x1"),
        ("budgets.max_workers", "inf"),
        ("budgets.max_workers", "nan"),
        ("budgets.max_workers", "99999999999999999999"),
        ("budgets.max_workers", "1e400"),
        ("verification.seed", "-1"),
        ("report.retain_days", "[30]"),
    ] {
        // `-0x1` is no TOML at all; the rest reach the key.
        let expected = (bad != "-0x1").then_some(key);
        invalid(load(Layer::User, &text(key, bad)), expected, bad);
    }
    invalid(
        load(Layer::User, "schema_version = 1\n[quality.enabled]\n"),
        Some("quality.enabled"),
        "a key as a table",
    );
    invalid(
        load(Layer::User, "schema_version = 1\nquality = true\n"),
        Some("quality"),
        "a table as a key",
    );
    invalid(
        load(Layer::User, "schema_version = 1\n[[quality]]\n"),
        Some("quality"),
        "an array of tables",
    );
    // Zero is a non-negative integer and `repair.max_extra_reviewers` defaults to it.
    one(Layer::User, "budgets.max_workers", "0");
    one(Layer::User, "budgets.max_workers", "4294967295");
    for bad in [
        "",
        "schema_version = 2",
        "schema_version = 0",
        "schema_version = \"1\"",
        "schema_version = 1.0",
        "[core]\nschema_version = 1",
    ] {
        invalid(load(Layer::Repo, bad), Some("schema_version"), bad);
    }
    // No line of the file is repeated: it may hold a secret.
    let secret = "sk-very-secret";
    for bad in [
        format!("schema_version = 1\napi_key = \"{secret}"),
        format!("schema_version = 1\napi_key = \"{secret}\"\n"),
        format!("schema_version = 1\n[core]\nprofile = \"{secret}\"\n"),
        format!("schema_version = 1\na = \"{secret}\"\na = \"{secret}\"\n"),
        format!("schema_version = 1\n[core]\nprofile = {secret}\n"),
    ] {
        let message = load(Layer::User, &bad).unwrap_err().message;
        assert!(!message.contains(secret), "{message}");
    }
    let number = "schema_version = 1\npin = 31415926535897932384626433832795\n";
    let message = load(Layer::User, number).unwrap_err().message;
    assert!(!message.contains("31415"), "{message}");
    let duplicate = "schema_version = 1\n[core]\nlocal_first = true\nlocal_first = true\n";
    let message = invalid(load(Layer::User, duplicate), None, "duplicate key");
    assert!(message.contains("line 4"), "{message}");
    // A long, hostile key is cut and escaped.
    let hostile = format!(
        "schema_version = 1\n\"\\u001b[31m{}\" = 1\n",
        "k".repeat(500)
    );
    let error = load(Layer::Repo, &hostile).unwrap_err();
    assert!(!error.message.contains('\u{1b}'), "{error}");
    assert!(error.key.unwrap().len() < 100);
    // Deep nesting ends in an error, not in a stack overflow.
    for deep in [
        format!("a = {}", "[".repeat(30_000)),
        format!("a = {}", "{a=".repeat(20_000)),
        format!("{}a = 1", "a.".repeat(30_000)),
        format!("[{}a]", "a.".repeat(30_000)),
    ] {
        load(Layer::Repo, &format!("schema_version = 1\n{deep}")).unwrap_err();
    }
}

#[test]
fn configuration_files_are_read_whole_or_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let read = |name: &str| config::load_file(Layer::User, &dir.join(name));
    let refused = |name: &str, code: ErrorCode| {
        for layer in [Layer::Policy, Layer::Repo, Layer::User] {
            let error = config::load_file(layer, &dir.join(name)).expect_err(name);
            assert_eq!(error.code, code, "{name}: {error}");
            assert!(error.message.contains(name), "{name}: {error}");
        }
    };
    assert!(read("gone.toml").unwrap().is_none());
    assert!(read("no-dir/config.toml").unwrap().is_none());
    // A policy named on the command line is never silently absent.
    let error = config::load_file(Layer::Policy, &dir.join("gone.toml")).unwrap_err();
    assert_eq!(error.code, ErrorCode::ConfigInvalid, "{error}");
    assert!(error.message.contains("gone.toml"), "{error}");

    let body = text("repair.max_iterations", "2");
    fs::write(dir.join("good.toml"), &body).unwrap();
    let loaded = read("good.toml").unwrap().unwrap();
    assert_eq!(loaded.source.path, Some(dir.join("good.toml")));
    let digest = blake3::hash(body.as_bytes()).to_hex().to_string();
    assert_eq!(loaded.source.digest, Some(digest.clone()));
    let effective = config::resolve(&[loaded]).unwrap();
    let entry = effective.get("repair.max_iterations").unwrap();
    assert_eq!((entry.origin, &entry.digest), (Layer::User, &Some(digest)));
    assert_eq!(entry.path, Some(dir.join("good.toml")));
    // A relative `--policy` is read from the current directory, not taken for absent.
    let error = config::load_file(Layer::Policy, Path::new("Cargo.toml")).unwrap_err();
    assert_eq!(error.key.as_deref(), Some("schema_version"), "{error}");

    // A byte order mark never empties a file; other encodings are refused.
    fs::write(dir.join("bom.toml"), format!("\u{feff}{body}")).unwrap();
    let bom = config::resolve(&[read("bom.toml").unwrap().unwrap()]).unwrap();
    assert_eq!(value(&bom, "repair.max_iterations"), "2");
    let utf16: Vec<u8> = body.encode_utf16().flat_map(u16::to_le_bytes).collect();
    fs::write(dir.join("utf16.toml"), utf16).unwrap();
    read("utf16.toml").unwrap_err();
    fs::write(dir.join("latin1.toml"), b"schema_version = 1\n# \xe9\n").unwrap();
    refused("latin1.toml", ErrorCode::ConfigInvalid);

    let padded = |len: usize| format!("{body}#{}", "x".repeat(len - body.len() - 1));
    fs::write(dir.join("largest.toml"), padded(65536)).unwrap();
    assert!(read("largest.toml").unwrap().is_some());
    fs::write(dir.join("large.toml"), padded(65537)).unwrap();
    refused("large.toml", ErrorCode::ConfigInvalid);
    fs::File::create(dir.join("huge.toml"))
        .unwrap()
        .set_len(32 * 1024 * 1024)
        .unwrap();
    refused("huge.toml", ErrorCode::ConfigInvalid);

    symlink(dir.join("good.toml"), dir.join("link.toml")).unwrap();
    refused("link.toml", ErrorCode::ConfigInvalid);
    symlink(dir.join("nowhere"), dir.join("dangling.toml")).unwrap();
    refused("dangling.toml", ErrorCode::ConfigInvalid);
    fs::create_dir(dir.join("dir.toml")).unwrap();
    refused("dir.toml", ErrorCode::ConfigInvalid);
    let socket = std::os::unix::net::UnixListener::bind(dir.join("sock.toml")).unwrap();
    refused("sock.toml", ErrorCode::ConfigInvalid);
    drop(socket);
    // A config directory that is a dangling link, or a plain file, is not an absent layer.
    symlink(dir.join("nowhere"), dir.join("dead")).unwrap();
    refused("dead/config.toml", ErrorCode::IoError);
    refused("dead/blindhunk/config.toml", ErrorCode::IoError);
    refused("good.toml/config.toml", ErrorCode::IoError);
    // A linked config directory is followed.
    fs::create_dir(dir.join("real")).unwrap();
    fs::write(dir.join("real/config.toml"), &body).unwrap();
    symlink(dir.join("real"), dir.join("linked")).unwrap();
    assert!(read("linked/config.toml").unwrap().is_some());

    fs::write(dir.join("locked.toml"), &body).unwrap();
    fs::set_permissions(dir.join("locked.toml"), fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(dir.join("locked.toml")).is_ok() {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "NOT-RUN: a 0000 file is readable here");
    } else {
        refused("locked.toml", ErrorCode::IoError);
    }
}

#[test]
fn forbidden_values_fail_config_forbidden() {
    for (key, bad) in [
        ("ai.provider", "\"openai\""),
        ("ai.provider", "\"\""),
        ("ai.provider", "1"),
        ("ai.model", "\"gpt\""),
        ("ai.direct_api", "true"),
        ("ai.direct_api", "\"false\""),
        ("ai.fallback_to_paid_api", "true"),
        ("core.telemetry", "true"),
        ("core.telemetry", "[false]"),
    ] {
        for layer in [Layer::Policy, Layer::Repo, Layer::User, Layer::Flags] {
            let error = load(layer, &text(key, bad)).expect_err(key);
            assert_eq!(error.code, ErrorCode::ConfigForbidden, "{key}: {error}");
            assert_eq!(error.key.as_deref(), Some(key), "{error}");
            assert!(!error.message.contains("openai"), "{error}");
        }
    }
    invalid(
        load(Layer::User, "schema_version = 1\n[ai.provider]\n"),
        Some("ai.provider"),
        "a key as a table",
    );
    // The safe values are accepted in every layer.
    for key in ["ai.direct_api", "ai.fallback_to_paid_api", "core.telemetry"] {
        one(Layer::User, key, "false");
    }
}

#[test]
fn every_example_key_has_one_direction() {
    use Direction::{Fixed, Higher, Lower, Neutral, Profile, Safety};
    let table: toml::Table = toml::from_str(EXAMPLE).unwrap();
    let mut example = BTreeSet::new();
    for (section, keys) in table.iter().filter(|(name, _)| *name != "schema_version") {
        for leaf in keys.as_table().unwrap().keys() {
            example.insert(format!("{section}.{leaf}"));
        }
    }
    let names: BTreeSet<String> = KEYS.iter().map(|k| k.name.to_owned()).collect();
    assert_eq!(names.len(), KEYS.len(), "a key is listed twice");
    assert_eq!(names, example);
    for key in KEYS {
        // REQ-007: `true` and "higher" are `Higher`, `false` and "lower" are `Lower`.
        let expected = match key.name {
            "ai.provider"
            | "ai.model"
            | "ai.direct_api"
            | "ai.fallback_to_paid_api"
            | "core.telemetry" => Safety,
            "core.baseline" => Fixed,
            "core.profile" => Profile,
            "verification.seed" | "integration.followup_owner" | "report.terminal" => Neutral,
            "core.local_first"
            | "verification.test_matrix"
            | "verification.requirements"
            | "repair.stop_on_no_progress"
            | "repair.recheck_after_changes"
            | "verification.mutations"
            | "verification.behavior"
            | "verification.performance"
            | "verification.crossversion" => Higher,
            name if name.starts_with("quality.") || name.starts_with("policy.") => Higher,
            _ => Lower,
        };
        assert_eq!(key.direction, expected, "{}", key.name);
    }
}

#[test]
fn tighten_table_one_row_per_direction() {
    // (key, loose, tight)
    let rows = [
        ("quality.enabled", "false", "true"),
        ("core.incremental", "true", "false"),
        ("core.profile", "\"deep\"", "\"standard\""),
        ("core.profile", "\"standard\"", "\"strict\""),
        ("ai.fresh_context", "\"on-demand\"", "\"off\""),
        ("integration.mcp", "\"auto\"", "\"off\""),
        ("verification.mutations", "\"off\"", "\"targeted\""),
        ("verification.performance", "\"off\"", "\"risk-based\""),
        ("policy.semantic_findings", "\"advisory\"", "\"blocking\""),
        ("budgets.max_workers", "64", "2"),
    ];
    for (key, loose, tight) in rows {
        let tightened = [one(Layer::Repo, key, loose), one(Layer::User, key, tight)];
        let effective = config::resolve(&tightened).expect(key);
        let entry = effective.get(key).unwrap();
        assert_eq!(literal(entry.value), tight, "{key}");
        assert_eq!(entry.origin, Layer::User, "{key}");
        assert_eq!(entry.bounded_by, Some(Layer::Repo), "{key}");

        let loosened = [one(Layer::Repo, key, tight), one(Layer::User, key, loose)];
        refused(&loosened, key, Layer::Repo, Layer::User);
        let message = config::resolve(&loosened).unwrap_err().message;
        for literal in [loose, tight] {
            let shown = format!("`{}`", literal.trim_matches('"'));
            assert!(message.contains(&shown), "{key} {shown}: {message}");
        }
    }
    // With nothing below, the built-in default is the origin that the user may not loosen.
    for (key, loose) in [
        ("quality.enabled", "false"),
        ("core.profile", "\"deep\""),
        ("budgets.max_workers", "5"),
        ("policy.block_confirmed_regressions", "false"),
    ] {
        refused(
            &[one(Layer::User, key, loose)],
            key,
            Layer::Builtin,
            Layer::User,
        );
    }
    // Neutral keys: any layer may set either direction.
    for (key, first, second) in [
        ("report.terminal", "false", "true"),
        ("verification.seed", "1", "7"),
    ] {
        for (below, above) in [(first, second), (second, first)] {
            let layers = [one(Layer::Repo, key, below), one(Layer::User, key, above)];
            let effective = config::resolve(&layers).expect(key);
            let entry = effective.get(key).unwrap();
            assert_eq!(literal(entry.value), above, "{key}");
            assert_eq!((entry.origin, entry.bounded_by), (Layer::User, None));
        }
    }
    // Flags only tighten what the user left.
    let key = "repair.max_iterations";
    let layers = [one(Layer::User, key, "1"), one(Layer::Flags, key, "2")];
    refused(&layers, key, Layer::User, Layer::Flags);
}

#[test]
fn policy_bounds_repo_and_defaults_do_not() {
    let key = "repair.max_iterations";
    let policy = |v| one(Layer::Policy, key, v);
    let repo = |v| one(Layer::Repo, key, v);
    refused(&[policy("3"), repo("5")], key, Layer::Policy, Layer::Repo);
    let error = config::resolve(&[policy("3"), repo("5")]).unwrap_err();
    assert!(error.message.contains("`5`") && error.message.contains("`3`"));

    let effective = config::resolve(&[policy("3"), repo("2")]).unwrap();
    let entry = effective.get(key).unwrap();
    assert_eq!(
        (literal(entry.value), entry.origin, entry.bounded_by),
        ("2".into(), Layer::Repo, Some(Layer::Policy))
    );
    // A ceiling above the default is a permission: the repo may use it, but it raises nothing by
    // itself, so the user has nothing to use.
    let effective = config::resolve(&[policy("9"), repo("8")]).unwrap();
    assert_eq!(value(&effective, key), "8");
    let effective = config::resolve(&[policy("9")]).unwrap();
    let entry = effective.get(key).unwrap();
    assert_eq!(
        (literal(entry.value), entry.origin, entry.bounded_by),
        ("3".into(), Layer::Builtin, Some(Layer::Policy))
    );
    let user = one(Layer::User, key, "4");
    refused(&[policy("9"), user], key, Layer::Builtin, Layer::User);
    // A bound below the default takes effect, and the user is held to it.
    let effective = config::resolve(&[policy("1")]).unwrap();
    let entry = effective.get(key).unwrap();
    assert_eq!(
        (literal(entry.value), entry.origin, entry.bounded_by),
        ("1".into(), Layer::Policy, None)
    );
    let user = one(Layer::User, key, "2");
    refused(&[policy("1"), user], key, Layer::Policy, Layer::User);
    // A floor below the default does not switch a check off.
    let floor = one(Layer::Policy, "verification.mutations", "\"off\"");
    let effective = config::resolve(&[floor]).unwrap();
    assert_eq!(value(&effective, "verification.mutations"), "\"targeted\"");
    // A policy that names another key bounds nothing here.
    let other = one(Layer::Policy, "budgets.fast_ms", "1");
    config::resolve(&[other, repo("5")]).unwrap();
    // A second file of the same layer never escapes the policy.
    let layers = [policy("3"), repo("2"), repo("4")];
    refused(&layers, key, Layer::Policy, Layer::Repo);

    let workers = one(Layer::Repo, "budgets.max_workers", "64");
    let effective = config::resolve(&[workers]).unwrap();
    let entry = effective.get("budgets.max_workers").unwrap();
    assert_eq!(
        (literal(entry.value), entry.origin, entry.bounded_by),
        ("64".into(), Layer::Repo, None)
    );
    config::resolve(&[one(Layer::User, "report.terminal", "false")]).unwrap();
    let error = load(Layer::Repo, &text("core.telemetry", "true")).unwrap_err();
    assert_eq!(error.code, ErrorCode::ConfigForbidden, "{error}");
    let effective = config::resolve(&[]).unwrap();
    let entry = effective.get("core.telemetry").unwrap();
    assert_eq!(entry.bounded_by, Some(Layer::Builtin));
}

#[test]
fn profile_order_local_strict_incomparable() {
    let key = "core.profile";
    let allowed = [
        ("deep", "standard"),
        ("deep", "local"),
        ("deep", "strict"),
        ("standard", "local"),
        ("standard", "strict"),
    ];
    let profiles = ["local", "standard", "deep", "strict"];
    for from in profiles {
        for to in profiles {
            let ok = from == to || allowed.contains(&(from, to));
            let set = |layer, v| one(layer, key, &format!("\"{v}\""));
            for (below, above) in [(Layer::Policy, Layer::Repo), (Layer::Repo, Layer::User)] {
                let layers = [set(below, from), set(above, to)];
                if ok {
                    let effective = config::resolve(&layers).unwrap();
                    assert_eq!(value(&effective, key), format!("\"{to}\""));
                } else {
                    refused(&layers, key, below, above);
                }
            }
        }
    }
    one(Layer::Repo, key, "\"strict\"");
}

/// The test's own reading of REQ-007: whether `to` is at least as tight as `from`.
fn tight(key: &str, from: &str, to: &str) -> bool {
    let rank = |v: &str| -> Option<i64> {
        Some(match key {
            "verification.seed" | "integration.followup_owner" | "report.terminal" => return None,
            "core.profile" => ["\"deep\"", "\"standard\""]
                .iter()
                .position(|p| *p == v)
                .map_or(2, |at| at as i64),
            "ai.fresh_context" | "integration.mcp" => i64::from(v == "\"off\""),
            _ if v.starts_with('"') => i64::from(v != "\"off\"" && v != "\"advisory\""),
            _ if v == "true" || v == "false" => {
                let lower = [
                    "core.incremental",
                    "integration.native",
                    "integration.hooks",
                    "integration.skills",
                    "repair.enabled",
                    "report.include_source_by_default",
                ];
                i64::from((v == "true") != lower.contains(&key))
            }
            _ => -v.parse::<i64>().unwrap(),
        })
    };
    from == to || rank(from).is_none_or(|f| rank(to).unwrap() > f)
}

/// Every value of a key that the loader accepts, a few integers for the integer keys.
fn samples(key: &config::Key) -> Vec<String> {
    let quoted = |all: &[&str]| all.iter().map(|v| format!("\"{v}\"")).collect();
    match key.name {
        "core.profile" => quoted(&["local", "standard", "deep", "strict"]),
        "core.baseline" => quoted(&["new-and-worsened"]),
        "ai.provider" => quoted(&["harness"]),
        "ai.model" => quoted(&["inherit"]),
        "ai.direct_api" | "ai.fallback_to_paid_api" | "core.telemetry" => vec!["false".into()],
        "integration.followup_owner" => quoted(&["auto"]),
        _ => match key.default {
            Setting::Bool(_) => vec!["false".into(), "true".into()],
            Setting::Int(default) => ["0".into(), default.to_string(), "700000".into()].into(),
            Setting::Str("on-demand") => quoted(&["off", "on-demand"]),
            Setting::Str("auto") => quoted(&["off", "auto"]),
            Setting::Str("targeted") => quoted(&["off", "targeted"]),
            Setting::Str("risk-based") => quoted(&["off", "risk-based"]),
            Setting::Str("advisory") => quoted(&["advisory", "blocking"]),
            Setting::Str(other) => panic!("no samples for {other}"),
        },
    }
}

/// Every key, every set of layers and every value in each of them, in both slice orders.
#[test]
fn no_later_layer_loosens_a_bound_in_any_order() {
    const LAYERS: [Layer; 4] = [Layer::Policy, Layer::Repo, Layer::User, Layer::Flags];
    let safety = |name: &str| {
        name.starts_with("ai.") && name != "ai.fresh_context"
            || name == "core.telemetry"
            || name == "core.baseline"
    };
    let neutral = |name: &str| {
        [
            "verification.seed",
            "integration.followup_owner",
            "report.terminal",
        ]
        .contains(&name)
    };
    let builtin = config::resolve(&[]).unwrap();
    let mut cases = 0;
    for key in KEYS {
        let name = key.name;
        let values = samples(key);
        let loaded: Vec<Vec<LayerValues>> = LAYERS
            .iter()
            .map(|&layer| values.iter().map(|v| one(layer, name, v)).collect())
            .collect();
        // One digit per layer: 0 leaves it out, `n` gives it the n-th value.
        for mut code in 0..(values.len() + 1).pow(4) {
            let mut layers = Vec::new();
            let mut expected = Ok((value(&builtin, name), Layer::Builtin));
            let mut bound = safety(name).then_some(Layer::Builtin);
            let mut ceiling: Option<String> = None;
            for (at, &layer) in LAYERS.iter().enumerate() {
                let digit = code % (values.len() + 1);
                code /= values.len() + 1;
                if digit == 0 {
                    continue;
                }
                layers.push(loaded[at][digit - 1].clone());
                let to = &values[digit - 1];
                let Ok((from, origin)) = expected.clone() else {
                    continue;
                };
                let free = neutral(name) || safety(name);
                let limit = match layer {
                    _ if free => None,
                    Layer::User | Layer::Flags => Some((from.clone(), origin)),
                    _ => ceiling.clone().map(|c| (c, Layer::Policy)),
                };
                if let Some((low, by)) = &limit
                    && !tight(name, low, to)
                {
                    expected = Err((layer, *by));
                    continue;
                }
                if layer == Layer::Policy && !free {
                    ceiling = Some(to.clone());
                    // Looser than what stands: a permission only.
                    if !tight(name, &from, to) {
                        bound = Some(Layer::Policy);
                        continue;
                    }
                }
                expected = Ok((to.clone(), layer));
                bound = match safety(name) {
                    true => Some(Layer::Builtin),
                    false => limit.map(|(_, by)| by),
                };
            }
            cases += 1;
            let result = config::resolve(&layers);
            layers.reverse();
            assert_eq!(config::resolve(&layers), result, "{name} {layers:?}");
            match (expected, result) {
                (Ok((want, origin)), Ok(effective)) => {
                    let entry = effective.get(name).unwrap();
                    assert_eq!(literal(entry.value), want, "{name} {layers:?}");
                    assert_eq!(entry.origin, origin, "{name} {layers:?}");
                    assert_eq!(entry.bounded_by, bound, "{name} {layers:?}");
                    // Nothing ends looser than the policy's value.
                    if let Some(policy) = &ceiling {
                        assert!(tight(name, policy, &want), "{name} {layers:?}");
                    }
                    for other in KEYS.iter().filter(|k| k.name != name) {
                        assert_eq!(effective.get(other.name), builtin.get(other.name));
                    }
                }
                (Err((layer, by)), Err(error)) => {
                    assert_eq!(error.code, ErrorCode::ConfigRelaxationRefused, "{error}");
                    assert_eq!(error.key.as_deref(), Some(name), "{error}");
                    let said = format!("the {} layer", layer.as_str());
                    let by = format!("the {} layer", by.as_str());
                    let at = error.message.find(&said).expect(&said);
                    assert!(error.message[at + said.len()..].contains(&by), "{error}");
                }
                (expected, result) => panic!("{name} {layers:?}: {expected:?} != {result:?}"),
            }
        }
    }
    assert!(cases > 5_000, "{cases}");
}

/// The order of tables and keys in a file, and of the files, never changes the result.
#[test]
fn key_order_changes_nothing() {
    let shuffled = |text: &str| {
        let table: toml::Table = toml::from_str(text).unwrap();
        let mut out = String::from("schema_version = 1\n");
        for (section, keys) in table.iter().rev().filter(|(n, _)| *n != "schema_version") {
            out += &format!("[{section}]\n");
            for (leaf, v) in keys.as_table().unwrap().iter().rev() {
                out += &format!("{leaf} = {v}\n");
            }
        }
        out
    };
    let forward = load(Layer::Repo, EXAMPLE).unwrap();
    let backward = load(Layer::Repo, &shuffled(EXAMPLE)).unwrap();
    assert_eq!(
        config::resolve(&[forward]),
        config::resolve(std::slice::from_ref(&backward))
    );
    // Two loosened keys: the same one is reported whatever the order.
    let loose = "schema_version = 1\n[quality]\nreuse = false\n[budgets]\nmax_workers = 9\n";
    let first = config::resolve(&[load(Layer::User, loose).unwrap()]).unwrap_err();
    let second = config::resolve(&[load(Layer::User, &shuffled(loose)).unwrap()]).unwrap_err();
    assert_eq!(first, second);
    // Two bad keys: likewise.
    let bad = "schema_version = 1\n[quality]\nreuse = 1\n[budgets]\nmax_workers = -1\n";
    assert_eq!(
        load(Layer::User, bad).unwrap_err(),
        load(Layer::User, &shuffled(bad)).unwrap_err()
    );
}

#[test]
fn requested_capabilities_follow_the_effective_integration_keys() {
    use Capability::{Commands, Hooks, Mcp, Skills};
    let all = [Hooks, Skills, Mcp, Commands];
    let requested = |layers: &[LayerValues], adapter: &[Capability]| {
        config::requested_capabilities(&config::resolve(layers).unwrap(), adapter)
    };
    assert_eq!(requested(&[], &all), all);
    assert_eq!(requested(&[], &[Skills]), [Skills]);
    let reversed = [Commands, Mcp, Skills, Hooks];
    assert_eq!(requested(&[], &reversed), reversed);
    assert!(requested(&[], &[]).is_empty());
    for (key, off, gone) in [
        ("integration.hooks", "false", Hooks),
        ("integration.skills", "false", Skills),
        ("integration.mcp", "\"off\"", Mcp),
        ("integration.native", "false", Commands),
    ] {
        let left: Vec<_> = all.into_iter().filter(|c| *c != gone).collect();
        assert_eq!(requested(&[one(Layer::Repo, key, off)], &all), left);
        assert_eq!(requested(&[one(Layer::User, key, off)], &all), left);
    }
    // The repo cannot take back what the user turned off.
    let repo = one(Layer::Repo, "integration.mcp", "\"auto\"");
    let user = one(Layer::User, "integration.mcp", "\"off\"");
    assert_eq!(requested(&[repo, user], &all), [Hooks, Skills, Commands]);
}

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn runners_in(text: &str) -> Result<Vec<RunnerMapping>, ConfigError> {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("runners.toml"), text).unwrap();
    runners::load(dir.path())
}

#[test]
fn runners_toml_yields_expected_mappings() {
    let text = format!(
        "schema_version = 1\n\
         [[runner]]\nid = \"py-3\"\nprogram = \"/usr/bin/python3\"\nremedy = \"install python\"\n\
         [[runner]]\nid = \"node\"\nprogram = \"/usr/local/bin/node\"\n\
         image = \"docker.io/library/node:26-slim@sha256:{DIGEST}\"\n\
         deps = \"/var/deps/node\"\nremedy = \"blindhunk demo prepare --runtime typescript\"\n"
    );
    let expected = vec![
        RunnerMapping {
            id: "py-3".into(),
            program: "/usr/bin/python3".into(),
            image: None,
            deps: None,
            remedy: "install python".into(),
        },
        RunnerMapping {
            id: "node".into(),
            program: "/usr/local/bin/node".into(),
            image: Some(ImageRef(format!(
                "docker.io/library/node:26-slim@sha256:{DIGEST}"
            ))),
            deps: Some(PathBuf::from("/var/deps/node")),
            remedy: "blindhunk demo prepare --runtime typescript".into(),
        },
    ];
    assert_eq!(runners_in(&text).unwrap(), expected);
    assert_eq!(runners_in(ONLY_VERSION).unwrap(), []);
    assert_eq!(runners_in("schema_version = 1\nrunner = []").unwrap(), []);
    let empty = tempfile::tempdir().unwrap();
    assert_eq!(runners::load(empty.path()).unwrap(), []);
    assert_eq!(runners::load(&empty.path().join("gone")).unwrap(), []);
    // Only the given directory is read.
    fs::create_dir(empty.path().join(".blindhunk")).unwrap();
    fs::write(empty.path().join(".blindhunk/runners.toml"), &text).unwrap();
    assert_eq!(runners::load(empty.path()).unwrap(), []);
}

#[test]
fn runners_toml_rejects_relative_tag_only_duplicate_unknown() {
    let good = [
        ("id", "\"py\""),
        ("program", "\"/bin/py\""),
        ("remedy", "\"r\""),
    ];
    // The good entry with `key` set to `v`, or dropped.
    let entry = |key: &str, v: Option<&str>| {
        let mut out = String::from("[[runner]]\n");
        for (name, value) in good.iter().filter(|(name, _)| *name != key) {
            out += &format!("{name} = {value}\n");
        }
        if let Some(v) = v {
            out += &format!("{key} = {v}\n");
        }
        out
    };
    let refused = |body: &str, key: &str| {
        let error = runners_in(&format!("schema_version = 1\n{body}")).expect_err(body);
        assert_eq!(error.code, ErrorCode::ConfigInvalid, "{body}: {error}");
        assert_eq!(error.key.as_deref(), Some(key), "{body}: {error}");
        assert!(error.message.contains("runners.toml"), "{error}");
    };
    let upper = DIGEST.to_uppercase();
    for (key, bad) in [
        ("program", "\"bin/py\"".to_owned()),
        ("program", "\"\"".into()),
        ("program", "\"/bin/p\\u0000y\"".into()),
        ("program", "1".into()),
        ("image", "\"python:3.13\"".into()),
        ("image", "\"python\"".into()),
        ("image", format!("\"python@sha256:{}\"", &DIGEST[1..])),
        ("image", format!("\"python@sha256:{upper}\"")),
        ("image", format!("\"-v@sha256:{DIGEST}\"")),
        ("image", "\"\"".into()),
        ("deps", "\"deps\"".into()),
        ("deps", "\"\"".into()),
        ("deps", "[\"/d\"]".into()),
        ("remedy", "\"\"".into()),
        ("remedy", "\" \"".into()),
        ("remedy", "1979-05-27".into()),
        ("id", "\"\"".into()),
        ("id", "\"Py\"".into()),
        ("id", "\"a b\"".into()),
        ("id", format!("\"{}\"", "a".repeat(65))),
        ("id", "\"a_b\"".into()),
        ("id", "\"a.b\"".into()),
        ("id", "\"a/b\"".into()),
        ("deps", "\"/d\\u0000\"".into()),
        ("id", "{ a = 1 }".into()),
        ("env", "\"X\"".into()),
    ] {
        refused(&entry(key, Some(&bad)), &format!("runner.{key}"));
    }
    for key in ["id", "program", "remedy"] {
        refused(&entry(key, None), &format!("runner.{key}"));
    }
    let twice = entry("", None).repeat(2);
    refused(&twice, "runner.id");
    let id = |id: &str| entry("id", Some(&format!("\"{id}\"")));
    refused(&[id("a"), id("b"), id("a")].concat(), "runner.id");
    for (body, number) in [(twice, "entry 2:"), (id("a") + &id("B"), "entry 2:")] {
        let error = runners_in(&format!("schema_version = 1\n{body}")).unwrap_err();
        assert!(error.message.contains(number), "{error}");
    }
    let longest = id(&"z9-0".repeat(16));
    assert_eq!(
        runners_in(&format!("schema_version = 1\n{longest}")).unwrap()[0]
            .id
            .len(),
        64
    );
    refused("[runner]\nid = \"py\"", "runner");
    refused("runner = [1]", "runner");
    refused("runner = \"x\"", "runner");
    refused("[[runners]]", "runners");
    refused("[core]\nprofile = \"strict\"", "core");
    for text in ["", "schema_version = 2", "[[runner]]"] {
        let error = runners_in(text).unwrap_err();
        assert_eq!(error.key.as_deref(), Some("schema_version"), "{error}");
    }
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("other"), ONLY_VERSION).unwrap();
    symlink(dir.path().join("other"), dir.path().join("runners.toml")).unwrap();
    let error = runners::load(dir.path()).unwrap_err();
    assert_eq!(error.code, ErrorCode::ConfigInvalid, "{error}");
}

#[test]
fn config_dir_resolution_order() {
    let dir = |vars: &[(&str, &str)]| {
        paths::config_dir_from(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, v)| OsString::from(v))
        })
    };
    let ok = |vars: &[(&str, &str)]| dir(vars).unwrap().display().to_string();
    let all = [
        ("BLINDHUNK_HOME", "/bh"),
        ("XDG_CONFIG_HOME", "/xdg"),
        ("HOME", "/h"),
    ];
    assert_eq!(ok(&all), "/bh/config");
    let (xdg, home) = if cfg!(target_os = "macos") {
        let support = "/h/Library/Application Support/blindhunk/config";
        (support, support)
    } else {
        ("/xdg/blindhunk", "/h/.config/blindhunk")
    };
    assert_eq!(ok(&all[1..]), xdg);
    if !cfg!(target_os = "macos") {
        assert_eq!(ok(&[("XDG_CONFIG_HOME", "/xdg")]), "/xdg/blindhunk");
    }
    assert_eq!(ok(&all[2..]), home);
    assert_eq!(ok(&[("XDG_CONFIG_HOME", "rel"), ("HOME", "/h")]), home);
    assert_eq!(ok(&[("XDG_CONFIG_HOME", ""), ("HOME", "/h")]), home);
    // A relative `BLINDHUNK_HOME` is an error, as for the store, not a fall back.
    for bad in ["rel", ""] {
        dir(&[("BLINDHUNK_HOME", bad), ("HOME", "/h")]).unwrap_err();
    }
    dir(&[("HOME", "rel")]).unwrap_err();
    dir(&[]).unwrap_err();
}

/// Runs itself again with an empty `PATH`, so that `repo_root` finds no git.
#[test]
fn a_linked_git_entry_leaves_the_root_open_without_git() {
    const CWD: &str = "BLINDHUNK_TEST_LINKED_CWD";
    if let Some(cwd) = std::env::var_os(CWD) {
        let cwd = PathBuf::from(cwd);
        let dot_git = cwd.parent().unwrap().to_owned();
        let root = paths::repo_root(&cwd).unwrap();
        let expected = Some(RootUnsure::GitUnavailable { dot_git });
        assert_eq!(root.root_unsure, expected);
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let at = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(at.join("slgit/refs")).unwrap();
    fs::create_dir(at.join("sl")).unwrap();
    symlink("../slgit", at.join("sl/.git")).unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_linked_git_entry_leaves_the_root_open_without_git",
        ])
        .env(CWD, at.join("sl/.git/refs"))
        .env("PATH", "")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && said.contains("1 passed"),
        "{said}"
    );
}

#[test]
fn repo_root_is_certain_or_says_why() {
    let env = Env::new();
    let at = env.root.path().canonicalize().unwrap();
    let plain = at.join("plain");
    fs::create_dir(&plain).unwrap();
    let root = paths::repo_root(&plain).unwrap();
    assert_eq!(
        (root.path.clone(), root.kind),
        (plain.clone(), RootKind::Directory)
    );
    assert_eq!(root.root_unsure, None);
    assert_eq!(paths::root_id(&root).unwrap(), identity::root_id(&plain));
    symlink(&plain, at.join("to-plain")).unwrap();
    let linked = paths::repo_root(&at.join("to-plain")).unwrap();
    assert_eq!((linked.path, linked.root_unsure), (plain.clone(), None));

    let repo = at.join("repo");
    fs::create_dir_all(repo.join("sub")).unwrap();
    git(&env, &repo, &["init", "-q", "-b", "main"]);
    git(&env, &repo, &["commit", "-q", "--allow-empty", "-m", "x"]);
    symlink(repo.join("sub"), at.join("linked")).unwrap();
    for cwd in [repo.clone(), repo.join("sub"), at.join("linked")] {
        let root = paths::repo_root(&cwd).unwrap();
        assert_eq!((&root.path, root.kind), (&repo, RootKind::Git), "{cwd:?}");
        assert_eq!(root.root_unsure, None);
        let id = paths::root_id(&root).unwrap();
        assert_eq!(id, identity::root_id(&repo.join(".git")));
    }
    // A linked worktree shares the root ID of its repository, as in `snapshot`.
    git(&env, &repo, &["worktree", "add", "-q", "../tree"]);
    let tree = paths::repo_root(&at.join("tree")).unwrap();
    assert_eq!(tree.path, at.join("tree"));
    assert_eq!(
        paths::root_id(&tree).unwrap(),
        identity::root_id(&repo.join(".git"))
    );

    let unsure = |cwd: &Path, dot_git: &Path, says: &str| {
        let root = paths::repo_root(cwd).unwrap();
        assert_eq!(root.path, cwd);
        assert_eq!(root.kind, RootKind::Directory);
        assert!(
            matches!(&root.root_unsure, Some(RootUnsure::NotAWorkTree { dot_git: at, why })
                if at == dot_git && why.contains(says)),
            "{cwd:?} {root:?}"
        );
    };
    let dot_git = repo.join(".git");
    unsure(&dot_git, &dot_git, "inside");
    unsure(&repo.join(".git/refs"), &dot_git, "inside");
    git(&env, &repo, &["config", "core.bare", "true"]);
    unsure(&repo.join("sub"), &dot_git, "work tree");
    let broken = at.join("broken");
    fs::create_dir(&broken).unwrap();
    fs::write(broken.join(".git"), "not a gitdir").unwrap();
    unsure(&broken, &broken.join(".git"), "not accept");
    // A `.git` that is a link to a directory elsewhere: only the path as given shows it.
    let moved = at.join("moved");
    fs::create_dir(&moved).unwrap();
    git(&env, &moved, &["init", "-q"]);
    fs::rename(moved.join(".git"), at.join("store")).unwrap();
    symlink(at.join("store"), moved.join(".git")).unwrap();
    let root = paths::repo_root(&moved.join(".git")).unwrap();
    assert!(
        matches!(&root.root_unsure, Some(RootUnsure::NotAWorkTree { dot_git, why })
            if *dot_git == moved.join(".git") && why.contains("inside")),
        "{root:?}"
    );
    // A redirected root is an error, never a certain directory.
    let foreign = at.join("foreign");
    fs::create_dir(&foreign).unwrap();
    git(&env, &foreign, &["init", "-q"]);
    git(&env, &foreign, &["config", "core.worktree", "../../plain"]);
    paths::repo_root(&foreign).unwrap_err();
    paths::repo_root(&at.join("gone")).unwrap_err();

    let root = paths::repo_root(&plain).unwrap();
    let home = Path::new("/h");
    for (scope, home, expected) in [
        (Scope::Project, None, Some(plain.as_path())),
        (Scope::Project, Some(home), Some(plain.as_path())),
        (Scope::User, Some(home), Some(home)),
        (Scope::User, Some(Path::new("rel")), None),
        (Scope::User, None, None),
    ] {
        assert_eq!(paths::scope_root(scope, &root, home).as_deref(), expected);
    }
}

#[test]
fn every_domain_ends_where_it_says() {
    for key in KEYS {
        let refusal = |literal: &str| {
            let error = load(Layer::User, &text(key.name, literal)).expect_err(key.name);
            assert_eq!(error.key.as_deref(), Some(key.name), "{literal}: {error}");
            error.code
        };
        match key.domain {
            Domain::OneOf(_) => {
                let code = match key.name {
                    "ai.provider" | "ai.model" => ErrorCode::ConfigForbidden,
                    _ => ErrorCode::ConfigInvalid,
                };
                for bad in ["\"full\"", "\"all\"", "\"always\""] {
                    assert_eq!(refusal(bad), code, "{} = {bad}", key.name);
                }
            }
            Domain::Integer(_) if key.name == "verification.seed" => {
                one(Layer::User, key.name, "9223372036854775807");
            }
            Domain::Integer(_) => {
                one(Layer::User, key.name, "4294967295");
                assert_eq!(refusal("4294967296"), ErrorCode::ConfigInvalid);
            }
            Domain::Bool => {}
        }
    }
}

/// A layer read from the file `path`, with a digest of its own.
fn from_file(layer: Layer, path: &str, literal: &str) -> LayerValues {
    let source = LayerSource {
        layer,
        path: Some(path.into()),
        digest: Some(format!("digest of {path}")),
    };
    config::load_str(source, &text("repair.max_iterations", literal)).unwrap()
}

#[test]
fn every_value_keeps_the_file_it_came_from() {
    let policy = |v| from_file(Layer::Policy, "/p", v);
    let repo = |v| from_file(Layer::Repo, "/r", v);
    let user = |v| from_file(Layer::User, "/u", v);
    for (layers, path) in [
        // A permission alone sets nothing, so no file is named for the default.
        (vec![policy("9")], None),
        (vec![policy("1")], Some("/p")),
        (vec![policy("9"), repo("5")], Some("/r")),
        (vec![policy("9"), repo("5"), user("2")], Some("/u")),
    ] {
        let effective = config::resolve(&layers).unwrap();
        let entry = effective.get("repair.max_iterations").unwrap();
        assert_eq!(entry.path, path.map(PathBuf::from), "{layers:?}");
        let digest = path.map(|path| format!("digest of {path}"));
        assert_eq!(entry.digest, digest, "{layers:?}");
    }
    for (layers, message) in [
        (
            [policy("3"), repo("5")],
            "`repair.max_iterations`: the repo layer (/r) sets `5`, which loosens `3` of the \
             policy layer (/p)",
        ),
        (
            [repo("2"), user("4")],
            "`repair.max_iterations`: the user layer (/u) sets `4`, which loosens `2` of the \
             repo layer (/r)",
        ),
    ] {
        assert_eq!(config::resolve(&layers).unwrap_err().message, message);
    }
}

#[test]
fn no_refusal_repeats_a_value() {
    const SECRET: &str = "sk-SENTINEL";
    let silent = |error: ConfigError| {
        let shown = format!("{error} {:?}", error.key);
        assert!(!shown.contains(SECRET), "{shown}");
    };
    for body in [
        "[core]\napi_key = \"S\"",
        "[nope]\nk = \"S\"",
        "core = \"S\"",
        "[core.profile]\nx = \"S\"",
        "[core]\nprofile = \"S\"",
        "[repair]\nmax_iterations = \"S\"",
        "[core]\nprofile = S",
        "[core]\nx = \"S\"\nx = \"S\"",
    ] {
        let file = format!("schema_version = 1\n{}\n", body.replace('S', SECRET));
        silent(load(Layer::Repo, &file).expect_err(body));
    }
    silent(load(Layer::Repo, &format!("schema_version = \"{SECRET}\"")).unwrap_err());
    for body in [
        "[[runner]]\nid = \"S\"",
        "[[runner]]\nid = \"a\"\nprogram = \"S\"",
        "[[runner]]\nid = \"a\"\nprogram = \"/p\"\nimage = \"S\"",
        "[[runner]]\nid = \"a\"\nunknown = \"S\"",
        "[[runner]]\nid = \"a\"\nprogram = [\"S\"]",
        "[[runner]]\nid = \"a\"\nprogram = \"/p\"\ndeps = \"S\"",
        "x = \"S\"",
        "runner = \"S\"",
        "runner = [\"S\"]",
    ] {
        let file = format!("schema_version = 1\n{}\n", body.replace('S', SECRET));
        silent(runners_in(&file).expect_err(body));
    }
}

#[test]
fn names_and_paths_are_escaped_in_every_refusal() {
    let clean = |error: ConfigError| {
        let shown = format!("{error}{}", error.key.as_deref().unwrap_or_default());
        assert!(!shown.contains('\u{1b}'), "{shown:?}");
        assert!(shown.contains("\\u{1b}"), "{shown:?}");
    };
    let bad = "schema_version = 1\n[core]\n\"\\u001b\" = 1\n";
    clean(load(Layer::Repo, bad).unwrap_err());
    let big = "schema_version = 1\n[core]\n\"\\u001b\" = 99999999999999999999\n";
    clean(load(Layer::Repo, big).unwrap_err());
    let runner = "schema_version = 1\n[[runner]]\n\"\\u001b\" = 1\n";
    clean(runners_in(runner).unwrap_err());
    clean(runners_in("schema_version = 1\n\"\\u001b\" = 1\n").unwrap_err());

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("\u{1b}");
    fs::create_dir(&dir).unwrap();
    for name in ["config.toml", "runners.toml"] {
        fs::write(dir.join(name), "x = 1").unwrap();
    }
    clean(config::load_file(Layer::User, &dir.join("config.toml")).unwrap_err());
    clean(config::load_file(Layer::Policy, &dir.join("gone")).unwrap_err());
    // A directory is refused by the reader itself.
    clean(config::load_file(Layer::User, &dir).unwrap_err());
    clean(runners::load(&dir).unwrap_err());
    let repo = from_file(Layer::Repo, "/r\u{1b}", "2");
    let user = from_file(Layer::User, "/u\u{1b}", "4");
    let error = config::resolve(&[repo, user]).unwrap_err();
    assert_eq!(error.message.matches("\\u{1b}").count(), 2, "{error}");
    clean(error);
}

/// Runs `work` on a 2 MiB stack, the one of a spawned thread.
fn on_small_stack(work: impl FnOnce() + Send + 'static) {
    let thread = std::thread::Builder::new().stack_size(2 << 20);
    thread.spawn(work).unwrap().join().unwrap();
}

/// A dotted key of `n` segments.
fn dotted(n: usize) -> String {
    vec!["a"; n].join(".")
}

/// The deepest values the parser takes: 80 inline tables, each under 80 dotted keys.
fn deepest() -> String {
    let open = format!("{{{}=", dotted(80)).repeat(80);
    format!("{open}1{}", "}".repeat(80))
}

/// Files of the deepest values, each near 64 KiB: alone, then after a repeated key, a syntax error
/// and a redefined table, where the parser drops what it has read.
fn deep_files() -> [String; 5] {
    let (key, deep) = (dotted(80), deepest());
    let filled = format!("[{key}]\nk = {deep}\nl = {deep}\nm = {deep}\nn = {deep}\n");
    [
        filled.clone(),
        format!("x = {deep}\nx = {deep}\n"),
        format!("x = {deep}\ny = \n"),
        format!("x = {deep}\n[x]\n"),
        format!("{filled}k = 1\n"),
    ]
    .map(|body| {
        let file = format!("schema_version = 1\n{body}");
        assert!(file.len() <= config::MAX_BYTES, "{}", file.len());
        file
    })
}

#[test]
fn deeply_nested_files_are_refused_on_a_small_stack() {
    on_small_stack(|| {
        for (at, file) in deep_files().iter().enumerate() {
            let error = load(Layer::Repo, file).expect_err("deep");
            assert_eq!(error.code, ErrorCode::ConfigInvalid, "{at}: {error}");
        }
    });
}

#[test]
fn deeply_nested_runners_are_refused_on_a_small_stack() {
    on_small_stack(|| {
        for (at, file) in deep_files().iter().enumerate() {
            let error = runners_in(file).expect_err("deep");
            assert_eq!(error.code, ErrorCode::ConfigInvalid, "{at}: {error}");
        }
    });
}

#[test]
fn nesting_counts_keys_tables_and_arrays_up_to_80() {
    let brackets = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
    // Each pair is 80 and 81 levels.
    for (fits, over) in [
        (
            format!("{} = 1", dotted(80)),
            format!("[{}]\n{} = 1", dotted(1), dotted(80)),
        ),
        (
            format!("[{}]\n{} = 1", dotted(40), dotted(40)),
            format!("[{}]\n{} = 1", dotted(41), dotted(40)),
        ),
        (
            format!("{} = [1]", dotted(79)),
            format!("{} = [1]", dotted(80)),
        ),
        (
            format!("{} = {}", dotted(40), brackets(41)),
            format!("{} = {}", dotted(40), brackets(42)),
        ),
        (
            format!("{} = {{{} = 1}}", dotted(40), dotted(40)),
            format!("{} = {{{} = 1}}", dotted(40), dotted(41)),
        ),
        (
            format!("[[{}]]\n{} = 1", dotted(40), dotted(39)),
            format!("[[{}]]\n{} = 1", dotted(40), dotted(40)),
        ),
    ] {
        for (body, deep) in [(&fits, false), (&over, true)] {
            let file = format!("schema_version = 1\n{body}\n");
            let error = load(Layer::User, &file).expect_err("no v1 key is that deep");
            assert_eq!(error.message.contains("80 levels"), deep, "{body}: {error}");
        }
    }
}

#[test]
fn an_oversized_number_names_its_key_wherever_it_stands() {
    let big = "99999999999999999999";
    for (body, key) in [
        ("pin = N", "pin"),
        ("budgets = N", "budgets"),
        ("budgets = [1, N]", "budgets"),
        ("[budgets]\nmax_workers = N", "budgets.max_workers"),
        ("[[budgets]]\nmax_workers = N", "budgets.max_workers"),
        ("[budgets.max_workers]\nx = N", "budgets.max_workers.x"),
        ("budgets.max_workers.x.y = N", "budgets.max_workers.x.y"),
        // Eight segments, the most that are shown.
        (
            "budgets.max_workers.a.b.c.d.e.f = N",
            "budgets.max_workers.a.b.c.d.e.f",
        ),
        ("core = { profile = [{ x = N }] }", "core.profile.x"),
        ("schema_version = N", "schema_version"),
        ("[\"\\u001b\"]\nx = N", "\\u{1b}.x"),
    ] {
        let body = body.replace('N', big);
        let file = match body.starts_with("schema_version") {
            true => body.clone(),
            false => format!("schema_version = 1\n{body}\n"),
        };
        invalid(load(Layer::Repo, &file), Some(key), &body);
    }
    let error = runners_in(&format!("schema_version = 1\n[[runner]]\nid = {big}\n")).unwrap_err();
    assert_eq!(error.key.as_deref(), Some("runner.id"), "{error}");
    let long = format!(
        "schema_version = 1\n{}.{} = {big}\n",
        "k".repeat(500),
        dotted(70)
    );
    // The first eight segments, each cut at 80 characters.
    let key = format!("{}...{}...", "k".repeat(80), ".a".repeat(7));
    invalid(load(Layer::Repo, &long), Some(&key), "71 segments");
}

#[test]
fn a_fault_names_its_layer_and_says_what_to_do() {
    let tmp = tempfile::tempdir().unwrap();
    for layer in [Layer::Policy, Layer::Repo, Layer::User, Layer::Flags] {
        for file in ["", "schema_version = 1\nx = 1", &text("ai.model", "1")] {
            assert_eq!(load(layer, file).unwrap_err().layer, Some(layer), "{file}");
        }
        fs::create_dir_all(tmp.path().join("dir")).unwrap();
        let error = config::load_file(layer, &tmp.path().join("dir")).unwrap_err();
        assert_eq!(error.layer, Some(layer), "{error}");
        for body in ["[integration]\nscope = \"user\"", "[integration.scope]"] {
            let file = format!("schema_version = 1\n{body}\n");
            let message = invalid(load(layer, &file), Some("integration.scope"), body);
            assert!(message.contains("`--scope`"), "{message}");
        }
    }
    let other = "schema_version = 1\n[integration]\nnope = 1\n";
    let message = invalid(load(Layer::User, other), Some("integration.nope"), other);
    assert!(message.ends_with("unknown key"), "{message}");
    let gone = config::load_file(Layer::Policy, &tmp.path().join("gone")).unwrap_err();
    assert_eq!(gone.layer, Some(Layer::Policy));
    let key = "repair.max_iterations";
    let error = config::resolve(&[one(Layer::Repo, key, "1"), one(Layer::User, key, "2")]);
    assert_eq!(error.unwrap_err().layer, Some(Layer::User));
    // runners.toml is no layer.
    assert_eq!(runners_in("").unwrap_err().layer, None);
    // A file the reader itself refuses is told the limit that counts.
    let huge = tmp.path().join("huge.toml");
    fs::File::create(&huge).unwrap().set_len(32 << 20).unwrap();
    let error = config::load_file(Layer::User, &huge).unwrap_err();
    assert!(error.message.contains("larger than 64 KiB"), "{error}");
}

#[test]
fn an_entry_serializes_a_path_that_is_not_utf8() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(OsStr::from_bytes(b"r\xff"));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("config.toml"), text("repair.max_iterations", "1")).unwrap();
    let loaded = config::load_file(Layer::User, &dir.join("config.toml")).unwrap();
    let effective = config::resolve(&[loaded.unwrap()]).unwrap();
    let entry = effective.get("repair.max_iterations").unwrap();
    let json = serde_json::to_value(entry).unwrap();
    let path = json["path"].as_str().unwrap();
    assert!(path.ends_with("r\u{fffd}/config.toml"), "{path}");
    let none = serde_json::to_value(effective.get("core.profile").unwrap()).unwrap();
    assert!(
        none["path"].is_null() && none["value"] == "standard",
        "{none}"
    );
}
