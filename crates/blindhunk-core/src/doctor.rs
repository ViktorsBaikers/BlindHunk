//! The `doctor.v1` report of `blindhunk doctor`: what a repository and its machine have ready.
//! It states only what was looked at; it estimates nothing.

use crate::report::{require_all_fields, sorted};
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::Serialize;

pub const SCHEMA_VERSION: &str = "doctor.v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Available,
    Missing,
    Untrusted,
    Unverified,
    Incompatible,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Missing => "missing",
            Self::Untrusted => "untrusted",
            Self::Unverified => "unverified",
            Self::Incompatible => "incompatible",
        }
    }
}

/// One thing doctor looked for. Every item that is not `available` has a `remedy`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Item {
    pub id: String,
    pub status: Status,
    /// `false`: doctor cannot tell without running something or reading what it may not.
    pub determined: bool,
    pub detail: Option<String>,
    pub path: Option<String>,
    pub line: Option<u64>,
    pub version: Option<String>,
    /// Of what was read at `path`.
    pub digest: Option<String>,
    pub reason: Option<String>,
    pub remedy: Option<String>,
}

impl Item {
    /// A determined item with no further fields.
    pub fn new(id: impl Into<String>, status: Status) -> Self {
        Self {
            id: id.into(),
            status,
            determined: true,
            detail: None,
            path: None,
            line: None,
            version: None,
            digest: None,
            reason: None,
            remedy: None,
        }
    }
}

/// The domains, in the order the report lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DomainName {
    Vcs,
    Packages,
    Languages,
    Manifests,
    Runners,
    Baselines,
    Permissions,
    Policy,
    Adapters,
    Hooks,
}

impl DomainName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vcs => "vcs",
            Self::Packages => "packages",
            Self::Languages => "languages",
            Self::Manifests => "manifests",
            Self::Runners => "runners",
            Self::Baselines => "baselines",
            Self::Permissions => "permissions",
            Self::Policy => "policy",
            Self::Adapters => "adapters",
            Self::Hooks => "hooks",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Domain {
    pub name: DomainName,
    /// Items that are `available`.
    pub numerator: u64,
    /// All items.
    pub denominator: u64,
    /// Items that are not `determined`.
    pub unknown: u64,
    pub items: Vec<Item>,
}

impl Domain {
    /// The domain with the counts of its items.
    pub fn new(name: DomainName, items: Vec<Item>) -> Self {
        let count = |keep: fn(&Item) -> bool| items.iter().filter(|item| keep(item)).count() as u64;
        Self {
            name,
            numerator: count(|item| item.status == Status::Available),
            denominator: items.len() as u64,
            unknown: count(|item| !item.determined),
            items,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// No project code runs.
    Inspect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RootKind {
    Git,
    Directory,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Root {
    pub path: String,
    pub root_id: String,
    pub kind: RootKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FixKind {
    Mechanical,
    Install,
    Design,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Fix {
    pub id: String,
    pub kind: FixKind,
    pub paths: Vec<String>,
    pub action: String,
    pub route: Option<String>,
    pub handoff: Option<String>,
    pub remedy: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApplyResult {
    Applied,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Applied {
    pub id: String,
    pub result: ApplyResult,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct DoctorReport {
    #[schemars(extend("const" = "doctor.v1"))]
    pub schema_version: String,
    pub tier: Tier,
    pub root: Root,
    pub domains: Vec<Domain>,
    /// `null` when the report lists none.
    pub fixes: Option<Vec<Fix>>,
    /// `null` unless fixes were applied.
    pub applied: Option<Vec<Applied>>,
}

/// Deterministic pretty JSON of the `doctor.v1` schema, newline terminated.
pub fn schema_json() -> String {
    let schema = SchemaSettings::draft2020_12()
        .into_generator()
        .into_root_schema_for::<DoctorReport>();
    let mut value = serde_json::to_value(&schema).expect("schema serializes");
    require_all_fields(&mut value, "DoctorReport");
    let mut text = serde_json::to_string_pretty(&sorted(value)).expect("schema serializes");
    text.push('\n');
    text
}
