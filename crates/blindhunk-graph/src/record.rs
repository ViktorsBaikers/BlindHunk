//! The `impact.v1` record and its schema. Every field is written, `null` when it has no value.

use std::collections::BTreeMap;

use blindhunk_repo::record::{CLASSIFICATION_VERSION, RootKind, SelectionMode};
use schemars::generate::SchemaSettings;
use schemars::transform::transform_subschemas;
use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::{
    CONFIDENCE_V1, EdgeKind, HEURISTIC_V1, Hop, NodeKind, Origin, Reason, Span, codes,
};

pub const SCHEMA_VERSION: &str = "impact.v1";

codes!(QueryKind {
    Callers => "callers",
    Callees => "callees",
    Importers => "importers",
    Consumers => "consumers",
    Context => "context",
    Missed => "missed",
    Reuse => "reuse",
    Tests => "tests",
    Graph => "graph",
});
codes!(Tier {
    Inspect => "inspect",
    TrustedLocal => "trusted-local",
    Isolated => "isolated",
});
codes!(ItemKind { Node => "node", Edge => "edge", });
codes!(RegressionSource { Commit => "commit", Finding => "finding", });
codes!(PlanStatus { Planned => "planned", NoTestReaches => "no_test_reaches", });
codes!(SignalKind {
    Dependency => "dependency",
    Convention => "convention",
    SchemaLink => "schema_link",
    CoChange => "co_change",
});
codes!(ReuseSignalKind {
    NormalizedSyntax => "normalized_syntax",
    SemanticSymbols => "semantic_symbols",
    Signature => "signature",
    Dependencies => "dependencies",
    Embedding => "embedding",
});
codes!(Match { Exact => "exact", Similar => "similar", });
codes!(Advice {
    KeepSeparate => "keep_separate",
    BoundaryBlocked => "boundary_blocked",
    SuggestReuse => "suggest_reuse",
});
codes!(ComparisonStatus {
    Agree => "agree",
    Differ => "differ",
    NotRun => "not_run",
    Inconclusive => "inconclusive",
});
codes!(HistoryStatus {
    Complete => "complete",
    Incomplete => "incomplete",
    NotRequested => "not_requested",
});
codes!(RuntimeStatus {
    NotRequested => "not_requested",
    Ran => "ran",
    Refused => "refused",
    Inconclusive => "inconclusive",
});
codes!(EmbeddingStatus {
    Disabled => "disabled",
    NotRequested => "not_requested",
    Ran => "ran",
    Unavailable => "unavailable",
});
codes!(EmbeddingReason {
    MalformedOutput => "malformed_output",
    IsolationUnavailable => "isolation_unavailable",
    ModelCopyFailed => "model_copy_failed",
});

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ImpactRecord {
    #[schemars(extend("const" = SCHEMA_VERSION))]
    pub schema_version: String,
    pub tool_version: String,
    pub root: Root,
    pub selection: Selected,
    pub graph: Graph,
    pub query: Asked,
    pub target: Option<NodeRef>,
    pub page: Page,
    pub items: Vec<Item>,
    /// The default view, `null` for a named query; beside it the top-level lists are empty and `page.total` is 0.
    /// A section cursor fills its own section; the others have empty `items`, their true `total` and no cursor.
    pub sections: Option<Sections>,
    pub context: Option<Context>,
    pub missed: Vec<Missed>,
    pub reuse: Vec<ReuseCandidate>,
    /// The answer of `--query tests`; `page` belongs to the list of the named query.
    pub tests: Vec<Test>,
    pub widening: Vec<Widening>,
    pub history: History,
    pub runtime: Runtime,
    pub embedding: Embedding,
    pub incomplete: Vec<Incomplete>,
    pub stats: Stats,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Root {
    pub root_id: String,
    pub root_alias: String,
    pub kind: RootKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Selected {
    pub mode: SelectionMode,
    pub base: Option<String>,
    pub head: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Graph {
    pub digest: String,
    pub extractors: Extractors,
    #[schemars(extend("const" = CLASSIFICATION_VERSION))]
    pub classification_version: String,
    #[schemars(extend("const" = CONFIDENCE_V1.version))]
    pub confidence_table: String,
    #[schemars(extend("const" = HEURISTIC_V1.name))]
    pub heuristic: String,
    #[schemars(extend("const" = false))]
    pub calibrated: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Extractors {
    pub ts: String,
    pub py: String,
    pub recognizers: String,
}

/// The `query` object.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Asked {
    pub kind: Option<QueryKind>,
    pub symbol: Option<String>,
    pub paths: Vec<String>,
    pub depth: u32,
    pub limit: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NodeRef {
    pub id: String,
    pub kind: NodeKind,
    pub name: String,
    pub path: String,
    pub span: Option<Span>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Page {
    pub total: u64,
    pub next_cursor: Option<String>,
}

/// One node or edge: `node_kind` or `edge_kind` is set, as `kind` says.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Item {
    pub hop: u32,
    pub id: String,
    pub kind: ItemKind,
    pub node_kind: Option<NodeKind>,
    pub edge_kind: Option<EdgeKind>,
    pub name: String,
    pub path: String,
    pub span: Option<Span>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub origin: Origin,
    pub confidence: f64,
    pub reasons: Vec<Reason>,
    pub evidence: Vec<Hop>,
    pub crosses_package: bool,
    /// This, `entry` and `external_consumers` describe the `to` node of an edge, and a node itself.
    pub public: bool,
    pub entry: Option<String>,
    pub external_consumers: Option<u64>,
    pub stale: bool,
    pub run_id: Option<String>,
    pub tier: Option<Tier>,
    /// The observation IDs of a `runtime_observed` edge, or those that resolved an `unresolved` site.
    pub observed_by: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "{T}Section")]
pub struct Section<T> {
    pub items: Vec<T>,
    pub page: Page,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Sections {
    pub changed_graph: Section<Item>,
    pub unmodified_consumers: Section<Item>,
    pub reuse: Section<ReuseCandidate>,
    pub missed: Section<Missed>,
    pub tests: Section<Test>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Context {
    pub callers: Vec<Item>,
    pub utilities: Vec<ReuseCandidate>,
    /// One entry for each pair of package and owner set of the targets, sorted by package path, then owners.
    pub boundaries: Vec<Boundaries>,
    pub regressions: Vec<Regression>,
    pub test_plan: TestPlan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Boundaries {
    pub package: String,
    pub owners: Vec<String>,
    /// The files of the targets of this entry, sorted.
    pub paths: Vec<String>,
    /// The public targets; a target that is not here is not public.
    pub public: Vec<PublicTarget>,
    pub undeclared_dependency: Vec<Item>,
    pub cross_owner_edges: Vec<Item>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PublicTarget {
    pub id: String,
    pub name: String,
    pub path: String,
    pub entry: Option<String>,
    pub external_consumers: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Regression {
    pub source: RegressionSource,
    pub commit: Option<String>,
    pub subject: String,
    pub paths: Vec<String>,
    pub date: Option<String>,
    pub advisory: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TestPlan {
    pub status: PlanStatus,
    pub tests: Vec<Test>,
    pub widened: Vec<Test>,
    pub nearest_test_dir: Option<String>,
    pub incomplete: Option<Reason>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Test {
    pub id: String,
    pub name: String,
    pub path: String,
    pub span: Option<Span>,
    /// That of the weakest edge by which the test reaches what it covers, as `confidence` is.
    pub origin: Origin,
    pub confidence: f64,
    pub covers: Vec<String>,
    /// `widened:dynamic_dispatch` for a test that only a dynamic site can reach.
    pub reasons: Vec<Reason>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Missed {
    pub id: String,
    pub node_kind: NodeKind,
    pub name: String,
    pub path: String,
    pub span: Option<Span>,
    pub signals: Vec<Signal>,
    pub score: f64,
    pub advisory: bool,
}

/// Why a change probably missed a node.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Signal {
    pub kind: SignalKind,
    pub detail: Vec<String>,
    pub support: Option<u32>,
    pub sample: Option<u32>,
    pub last_seen: Option<String>,
    pub recency_weight: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReuseCandidate {
    /// The symbol this candidate was found for; one found for two symbols is two rows.
    pub target: NodeRef,
    pub target_owners: Vec<String>,
    pub id: String,
    pub node_kind: NodeKind,
    pub name: String,
    pub path: String,
    pub span: Option<Span>,
    pub package: String,
    pub owners: Vec<String>,
    pub public: bool,
    pub signals: Vec<ReuseSignal>,
    pub advice: Advice,
    pub reasons: Vec<Reason>,
    pub comparison: Comparison,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReuseSignal {
    pub kind: ReuseSignalKind,
    #[serde(rename = "match")]
    pub matched: Option<Match>,
    pub score: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Comparison {
    pub status: ComparisonStatus,
    /// `tier_inspect`, `input_domain_unknown`, a runner refusal code or the like.
    pub reason: Option<String>,
    pub first_difference: Option<Vec<Value>>,
    pub inputs: Vec<Vec<Value>>,
    /// The inputs on which a helper raised; they are not compared.
    pub invalid_inputs: Vec<Vec<Value>>,
}

/// A dynamic site that widens the analysis.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Widening {
    pub id: Option<String>,
    pub path: String,
    pub span: Option<Span>,
    pub reason: Reason,
    pub candidates: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct History {
    pub status: HistoryStatus,
    pub reason: Option<Reason>,
    pub remedy: Option<String>,
    pub commits_read: u64,
    pub discounted: Discounted,
}

/// Commits that add nothing to support, by why.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Discounted {
    pub formatting: u64,
    pub vendored: u64,
    pub mass_rename: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Runtime {
    pub status: RuntimeStatus,
    /// Why the run is `inconclusive`, `malformed_output` for one.
    pub reason: Option<String>,
    pub run_id: Option<String>,
    pub tier: Option<Tier>,
    pub refusals: Vec<Refusal>,
    pub observed: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Refusal {
    pub code: String,
    pub remedy: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Embedding {
    pub status: EmbeddingStatus,
    pub reason: Option<EmbeddingReason>,
    pub ignored_repo_config: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Incomplete {
    pub path: Option<String>,
    /// Set, with `name`, when the row is about one node.
    pub id: Option<String>,
    pub name: Option<String>,
    pub reason: Reason,
    pub owner: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Stats {
    /// The only value that differs between two runs on the same input.
    pub timings_ms: Timings,
    pub incomplete_by_reason: BTreeMap<String, u64>,
    pub discounted: Discounted,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Timings {
    pub walk: u64,
    pub parse: u64,
    pub resolve: u64,
    pub history: u64,
}

// As in `blindhunk_repo::record`: every property is required and no other is allowed.
fn closed(schema: &mut Schema) {
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        let mut required: Vec<&String> = props.keys().collect();
        required.sort();
        let required = required.into_iter().cloned().map(Value::String).collect();
        schema.insert("required".into(), Value::Array(required));
        schema.insert("additionalProperties".into(), Value::Bool(false));
    }
    transform_subschemas(&mut closed, schema);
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

/// Deterministic pretty JSON of the `impact.v1` schema, newline terminated.
pub fn schema_json() -> String {
    let schema = SchemaSettings::draft2020_12()
        .with_transform(closed)
        .into_generator()
        .into_root_schema_for::<ImpactRecord>();
    let value = sorted(serde_json::to_value(&schema).expect("schema serializes"));
    let mut text = serde_json::to_string_pretty(&value).expect("schema serializes");
    text.push('\n');
    text
}
