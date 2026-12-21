use crate::classify::Class;
use schemars::generate::SchemaSettings;
use schemars::transform::transform_subschemas;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;

pub const SCHEMA_VERSION: &str = "snapshot.v1";
pub const CLASSIFICATION_VERSION: &str = "v1";
pub const RENAME_DETECTION: &str = "exact_content_v1";
pub const IGNORED_LISTED_NOT_HASHED: &str = "listed_not_hashed";

// A missing nullable field must fail deserialization instead of becoming None.
fn required<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(d)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RootKind {
    Git,
    Directory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonStatus {
    Available,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ComparisonReason {
    #[serde(rename = "not a git repository")]
    NotAGitRepository,
    #[serde(rename = "git unavailable")]
    GitUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SelectionMode {
    Worktree,
    Staged,
    Revisions,
    MergeBase,
    Commit,
    TaskStart,
    Directory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EntryStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Present,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum Mode {
    #[serde(rename = "100644")]
    File,
    #[serde(rename = "100755")]
    Executable,
    #[serde(rename = "120000")]
    Symlink,
    #[serde(rename = "160000")]
    Gitlink,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Self::File, Self::Executable, Self::Symlink, Self::Gitlink];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "100644",
            Self::Executable => "100755",
            Self::Symlink => "120000",
            Self::Gitlink => "160000",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IncompleteReason {
    LfsPointer,
    Submodule,
    NestedRepository,
    Unreadable,
    TooLarge,
    MissingObject,
    NonUtf8Path,
    Unmerged,
}

impl IncompleteReason {
    pub const ALL: [IncompleteReason; 8] = [
        Self::LfsPointer,
        Self::Submodule,
        Self::NestedRepository,
        Self::Unreadable,
        Self::TooLarge,
        Self::MissingObject,
        Self::NonUtf8Path,
        Self::Unmerged,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LfsPointer => "lfs_pointer",
            Self::Submodule => "submodule",
            Self::NestedRepository => "nested_repository",
            Self::Unreadable => "unreadable",
            Self::TooLarge => "too_large",
            Self::MissingObject => "missing_object",
            Self::NonUtf8Path => "non_utf8_path",
            Self::Unmerged => "unmerged",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Base,
    Head,
}

/// Class name → 64-hex identity, all nine classes present.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "BTreeMap<Class, String>")]
pub struct ClassIdentities(pub BTreeMap<Class, String>);

impl TryFrom<BTreeMap<Class, String>> for ClassIdentities {
    type Error = String;

    fn try_from(map: BTreeMap<Class, String>) -> Result<Self, String> {
        match Class::ALL.iter().find(|c| !map.contains_key(c)) {
            Some(missing) => Err(format!("missing class identity: {}", missing.as_str())),
            None => Ok(Self(map)),
        }
    }
}

impl JsonSchema for ClassIdentities {
    fn schema_name() -> Cow<'static, str> {
        "ClassIdentities".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let digest = serde_json::json!({"type": "string", "pattern": "^[0-9a-f]{64}$"});
        let properties: Map<String, Value> = Class::ALL
            .iter()
            .map(|c| (c.as_str().to_string(), digest.clone()))
            .collect();
        Schema::try_from(serde_json::json!({
            "type": "object",
            "properties": properties,
            "additionalProperties": false,
        }))
        .expect("object schema")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Root {
    #[schemars(regex(pattern = r"^BH-ROOT-[0-9a-f]{16}$"))]
    pub root_id: String,
    pub root_alias: String,
    #[schemars(regex(pattern = r"^BH-WT-[0-9a-f]{16}$"))]
    pub worktree_id: String,
    pub kind: RootKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Comparison {
    pub status: ComparisonStatus,
    #[serde(deserialize_with = "required")]
    pub reason: Option<ComparisonReason>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RevisionRef {
    pub spec: String,
    pub commit: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Selection {
    pub mode: SelectionMode,
    #[serde(deserialize_with = "required")]
    pub base: Option<RevisionRef>,
    #[serde(deserialize_with = "required")]
    pub head: Option<RevisionRef>,
    #[serde(deserialize_with = "required")]
    #[schemars(regex(pattern = r"^BH-TASK-[0-9a-f]{16}$"))]
    pub task_start_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Inclusion {
    pub untracked: bool,
    pub paths: Vec<String>,
    #[schemars(extend("const" = IGNORED_LISTED_NOT_HASHED))]
    pub ignored: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Identities {
    #[serde(deserialize_with = "required")]
    pub base: Option<ClassIdentities>,
    #[serde(deserialize_with = "required")]
    pub head: Option<ClassIdentities>,
    #[serde(deserialize_with = "required")]
    pub staged: Option<ClassIdentities>,
    #[serde(deserialize_with = "required")]
    pub unstaged: Option<ClassIdentities>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Entry {
    pub path: String,
    #[serde(deserialize_with = "required")]
    pub old_path: Option<String>,
    pub status: EntryStatus,
    pub class: Class,
    #[serde(deserialize_with = "required")]
    pub old_mode: Option<Mode>,
    #[serde(deserialize_with = "required")]
    pub new_mode: Option<Mode>,
    #[serde(deserialize_with = "required")]
    pub binary: Option<bool>,
    #[serde(deserialize_with = "required")]
    #[schemars(regex(pattern = r"^[0-9a-f]{64}$"))]
    pub old_digest: Option<String>,
    #[serde(deserialize_with = "required")]
    #[schemars(regex(pattern = r"^[0-9a-f]{64}$"))]
    pub new_digest: Option<String>,
    pub generated: bool,
    #[serde(deserialize_with = "required")]
    pub incomplete: Option<IncompleteReason>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Dirty {
    pub staged: Vec<String>,
    pub unstaged: Vec<String>,
    pub untracked: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IncompleteEntry {
    pub side: Side,
    pub path: String,
    pub reason: IncompleteReason,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SnapshotRecord {
    #[schemars(extend("const" = SCHEMA_VERSION))]
    pub schema_version: String,
    pub tool_version: String,
    #[schemars(extend("format" = "date-time"))]
    pub created_at: String,
    pub root: Root,
    pub comparison: Comparison,
    pub selection: Selection,
    pub inclusion: Inclusion,
    #[schemars(extend("const" = CLASSIFICATION_VERSION))]
    pub classification_version: String,
    #[schemars(extend("const" = RENAME_DETECTION))]
    pub rename_detection: String,
    pub identities: Identities,
    pub entries: Vec<Entry>,
    pub dirty: Dirty,
    pub ignored_paths: Vec<String>,
    pub incomplete: Vec<IncompleteEntry>,
}

// Every field is required (nullable fields are `T | null`) except additive optional ones.
const ADDITIVE_OPTIONAL: [&str; 0] = [];

fn require_all_fields(schema: &mut Schema) {
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        let mut required: Vec<&String> = props
            .keys()
            .filter(|k| !ADDITIVE_OPTIONAL.contains(&k.as_str()))
            .collect();
        required.sort();
        let required = required.into_iter().cloned().map(Value::String).collect();
        schema.insert("required".into(), Value::Array(required));
    }
    transform_subschemas(&mut require_all_fields, schema);
}

// Rebuilds objects with keys in sorted order so `serde_json/preserve_order` cannot change the bytes.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(entries.into_iter().map(|(k, v)| (k, sorted(v))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

/// Deterministic pretty JSON of the snapshot.v1 schema, newline terminated.
pub fn schema_json() -> String {
    let schema = SchemaSettings::draft2020_12()
        .with_transform(require_all_fields)
        .into_generator()
        .into_root_schema_for::<SnapshotRecord>();
    let value = serde_json::to_value(&schema).expect("schema serializes");
    let mut text = serde_json::to_string_pretty(&sorted(value)).expect("schema serializes");
    text.push('\n');
    text
}
