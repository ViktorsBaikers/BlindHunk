use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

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
pub enum CheckStatus {
    Pass,
    Fail,
    Inconclusive,
    NotRun,
    NotApplicable,
    Cancelled,
    Stale,
}

impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Inconclusive => "inconclusive",
            Self::NotRun => "not_run",
            Self::NotApplicable => "not_applicable",
            Self::Cancelled => "cancelled",
            Self::Stale => "stale",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Certainty {
    Confirmed,
    Observed,
    Heuristic,
    Semantic,
}

/// Declared in precedence order, lowest first, so `Ord` is the §4.4 precedence.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum State {
    Pass,
    Warn,
    Inconclusive,
    Fail,
    Error,
    Cancelled,
}

impl State {
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Pass | Self::Warn => 0,
            Self::Fail => 1,
            Self::Inconclusive => 2,
            Self::Error => 3,
            Self::Cancelled => 130,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
    Info,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Regression,
    IntendedChange,
    ProtectionLoss,
    ObservedDivergence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    BehaviorComparison,
    SuiteMatrix,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    NoTests,
    Collection,
    Dependency,
    Timeout,
    Protocol,
    RunnerUnavailable,
    NonAssertionFailure,
    AmbiguousOracle,
    UnsupportedPlatform,
    Cancelled,
    Internal,
    BudgetExhausted,
    BudgetUnobservable,
    MalformedOutput,
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeKind {
    NativeBuiltin,
    PythonPytest,
    TypescriptVitest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum TrustTier {
    Inspect,
    TrustedLocal,
    Isolated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum IdentityKind {
    ProvisionalBlake3,
    SnapshotV1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ObservationKind {
    Suite,
    Probe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExitKind {
    Exited,
    Signaled,
    Timeout,
    Cancelled,
    InProcess,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    Fresh,
    Reused,
    Stale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CoverageStatus {
    Measured,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum CoverageUnit {
    #[serde(rename = "executable body lines")]
    ExecutableBodyLines,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    CheckCancelled,
    EvaluationError,
    InvalidFinding,
    BlockingFinding,
    RequiredCheckFailed,
    RequiredCheckUnknown,
    ScopeRuleMissing,
    ContradictoryStatus,
    AdvisoryFinding,
    OptionalCheckNotPassing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MismatchKind {
    Cell,
    Stage,
    Finding,
}

pub const CONTAINMENT_NOTE: &str = "trusted-local: bundled or explicitly selected demo fixtures only; sanitized environment, argv-only commands and time limits; this is not hostile-code containment (enforced by blindhunk-execution)";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Report {
    #[schemars(extend("const" = 1))]
    pub schema_version: u32,
    pub run: Run,
    pub observations: Vec<Observation>,
    pub matrix: Matrix,
    pub stages: Vec<Stage>,
    pub coverage: Vec<Coverage>,
    pub expectation: Expectation,
    pub demo_verdict: Verdict,
    pub process_exit_code: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<Replay>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Replay {
    pub source_run_id: String,
    pub replayed_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Run {
    pub run_id: String,
    pub tool_version: String,
    pub started_at: String,
    pub runtime: RuntimeKind,
    pub variant: String,
    pub trust_tier: TrustTier,
    pub containment_note: String,
    pub selected_checks: Vec<String>,
    pub seed: u64,
    pub inputs: Inputs,
    /// Component-cache outcome of a directory-source run; absent for embedded fixtures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<RunCache>,
    /// What the execution backend enforced or refused; absent for native runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<Execution>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Cap {
    WallTime,
    Stdout,
    Stderr,
    ScratchBytes,
    ScratchFiles,
    FileSize,
    Memory,
    Processes,
    CpuTime,
    CpuRate,
    ArtifactCount,
    ArtifactBytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CapStatus {
    Enforced,
    Detected,
    NotEnforced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    Local,
    Docker,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    TierForbidsExecution,
    RunnerNotApproved,
    IsolationUnavailable,
    IsolationRequired,
    UnsupportedPlatform,
}

/// `limit` is in milliseconds for the time caps `wall_time` and `cpu_time`, a CPU count for
/// `cpu_rate`, and bytes or a count for every other cap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CapRecord {
    pub cap: Cap,
    pub limit: u64,
    pub status: CapStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CapabilityRow {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CapabilityCheck {
    pub passed: bool,
    pub checks: Vec<CapabilityRow>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Refusal {
    pub code: RefusalCode,
    pub remedy: String,
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Execution {
    pub tier: TrustTier,
    pub backend: Backend,
    #[serde(deserialize_with = "required")]
    pub image: Option<String>,
    pub caps: Vec<CapRecord>,
    #[serde(deserialize_with = "required")]
    pub capability_check: Option<CapabilityCheck>,
    pub containment_note: String,
    pub refusals: Vec<Refusal>,
    pub residual_risks: Vec<String>,
    pub recovered_runs: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CacheStore {
    Available,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CacheStatus {
    Reused,
    Executed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunCache {
    pub store: CacheStore,
    #[serde(deserialize_with = "required")]
    pub reason: Option<String>,
    pub components: Vec<CacheComponent>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CacheComponent {
    pub component: String,
    #[serde(deserialize_with = "required")]
    pub key: Option<String>,
    pub status: CacheStatus,
    #[serde(deserialize_with = "required")]
    pub reason: Option<String>,
    #[serde(deserialize_with = "required")]
    pub proof: Option<CacheProof>,
}

/// What a reuse rests on: the run that produced the result and the dependency files it matched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CacheProof {
    pub source_run_id: String,
    pub matched: Vec<MatchedFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MatchedFile {
    pub side: String,
    pub path: String,
    pub mode: String,
    pub blake3: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Inputs {
    pub identity: IdentityKind,
    pub base_production: Digest,
    pub candidate_production: Digest,
    pub corrected_production: Digest,
    pub old_suite: Digest,
    pub candidate_suite: Digest,
    pub restored_suite: Digest,
    pub contracts: Vec<ContractDigest>,
    pub requirements: Digest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Digest {
    pub path: String,
    pub blake3: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContractDigest {
    pub id: String,
    pub path: String,
    pub blake3: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Observation {
    pub check_id: String,
    pub kind: ObservationKind,
    pub production: String,
    #[serde(deserialize_with = "required")]
    pub suite: Option<String>,
    pub command_template: String,
    pub argv: Vec<String>,
    pub status: CheckStatus,
    #[serde(deserialize_with = "required")]
    pub error_class: Option<ErrorClass>,
    pub tests_collected: u32,
    pub tests_passed: u32,
    pub tests_failed: u32,
    pub failing_test_ids: Vec<String>,
    pub failures: Vec<Failure>,
    pub duration_ms: u64,
    pub exit_state: ExitState,
    pub freshness: Freshness,
    #[serde(deserialize_with = "required")]
    pub runner_version: Option<String>,
    #[serde(deserialize_with = "required")]
    pub remedy: Option<String>,
    /// The budget that ended this observation, when a cap did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap: Option<Cap>,
}

impl Observation {
    /// Status and error class implied by the counts, exit state and recorded error class.
    pub fn derive_status(&self) -> (CheckStatus, Option<ErrorClass>) {
        let inconclusive = |class| (CheckStatus::Inconclusive, Some(class));
        let cancelled = (CheckStatus::Cancelled, Some(ErrorClass::Cancelled));
        match (self.error_class, self.exit_state.kind) {
            (Some(ErrorClass::Cancelled), _) | (None, ExitKind::Cancelled) => cancelled,
            (Some(class), _) => inconclusive(class),
            (None, ExitKind::Timeout) => inconclusive(ErrorClass::Timeout),
            (None, ExitKind::Signaled) => inconclusive(ErrorClass::NonAssertionFailure),
            (None, _) if self.tests_collected == 0 => inconclusive(ErrorClass::NoTests),
            (None, ExitKind::Exited)
                if self.tests_failed == 0 && self.exit_state.code.is_some_and(|c| c != 0) =>
            {
                inconclusive(ErrorClass::NonAssertionFailure)
            }
            (None, _) if self.tests_passed == 0 && self.tests_failed == 0 => {
                inconclusive(ErrorClass::NoTests)
            }
            (None, _) if self.tests_failed > 0 => (CheckStatus::Fail, None),
            (None, _) => (CheckStatus::Pass, None),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Failure {
    pub test_id: String,
    pub assertion: String,
    pub location: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExitState {
    pub kind: ExitKind,
    #[serde(deserialize_with = "required")]
    pub code: Option<i32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Matrix {
    pub cells: Vec<MatrixCell>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MatrixCell {
    pub cell_id: String,
    pub suite: String,
    pub production: String,
    pub observation_id: String,
    pub passed: u32,
    pub total: u32,
    pub failing_test_ids: Vec<String>,
    pub status: CheckStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Stage {
    pub stage: String,
    pub production: String,
    pub suite: String,
    pub cell_ids: Vec<String>,
    pub checks: Vec<CheckResult>,
    pub findings: Vec<Finding>,
    pub verdict: Verdict,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckResult {
    pub check_id: String,
    pub required: bool,
    pub status: CheckStatus,
    #[serde(deserialize_with = "required")]
    pub error_class: Option<ErrorClass>,
    #[serde(deserialize_with = "required")]
    pub scope_rule: Option<String>,
    #[serde(deserialize_with = "required")]
    pub remedy: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Finding {
    pub id: String,
    pub rule: String,
    pub rule_version: u32,
    pub category: Category,
    pub severity: Severity,
    pub certainty: Certainty,
    pub origin: Origin,
    pub location: Location,
    pub requirement_ids: Vec<String>,
    pub evidence_ids: Vec<String>,
    #[serde(deserialize_with = "required")]
    pub witness: Option<Witness>,
    pub message: String,
    pub repair: Repair,
    pub reproduce: Reproduce,
    #[serde(deserialize_with = "required")]
    pub test_diff: Option<String>,
    #[serde(deserialize_with = "required")]
    pub failing_assertion: Option<FailingAssertion>,
    #[serde(deserialize_with = "required")]
    pub rollback: Option<Rollback>,
}

impl Finding {
    /// The fingerprint inputs are rule, path, symbol and case only; line, run and stage never enter.
    pub fn fingerprint(&self, symbol: &str, case_id: &str) -> String {
        finding_id(&self.rule, &self.location.path, symbol, case_id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Location {
    pub path: String,
    pub line: u32,
    #[serde(deserialize_with = "required")]
    pub byte_offset: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Repair {
    pub scope: Vec<String>,
    pub actions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Reproduce {
    pub argv: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FailingAssertion {
    pub test_id: String,
    pub suite: String,
    pub production: String,
    pub assertion: String,
    pub location: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Rollback {
    pub unit: String,
    pub reverted_outputs: Vec<RevertedOutput>,
    pub violated_requirement_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RevertedOutput {
    pub case_id: String,
    pub args: Vec<Value>,
    pub candidate: Value,
    pub reverted: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Witness {
    pub case_id: String,
    pub input_domain: String,
    pub args: Vec<Value>,
    pub base: Value,
    pub candidate: Value,
    pub reverted: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Verdict {
    pub state: State,
    pub exit_code: u8,
    pub scope: String,
    pub mandatory_complete: bool,
    pub blocking: Vec<String>,
    pub unknown_checks: Vec<String>,
    pub reasons: Vec<Reason>,
    pub omissions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Reason {
    pub code: ReasonCode,
    #[serde(deserialize_with = "required")]
    pub check_id: Option<String>,
    #[serde(deserialize_with = "required")]
    pub finding_id: Option<String>,
    pub message: String,
    #[serde(deserialize_with = "required")]
    pub remedy: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Coverage {
    pub production: String,
    pub status: CoverageStatus,
    #[serde(deserialize_with = "required")]
    pub numerator: Option<u32>,
    #[serde(deserialize_with = "required")]
    pub denominator: Option<u32>,
    pub unit: CoverageUnit,
    #[serde(deserialize_with = "required")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Expectation {
    pub source: String,
    pub matched: bool,
    pub mismatches: Vec<Mismatch>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Mismatch {
    pub kind: MismatchKind,
    pub id: String,
    pub expected: String,
    pub observed: String,
}

/// `BH-` + first 16 hex of BLAKE3(rule NUL path NUL symbol NUL case_id); line, run and stage are excluded on purpose.
pub fn finding_id(rule: &str, path: &str, symbol: &str, case_id: &str) -> String {
    debug_assert!(
        !path.starts_with('/') && !path.contains('\\'),
        "finding path must be project-relative: {path}"
    );
    let mut hasher = blake3::Hasher::new();
    for (i, part) in [rule, path, symbol, case_id].into_iter().enumerate() {
        if i > 0 {
            hasher.update(&[0]);
        }
        hasher.update(part.as_bytes());
    }
    format!("BH-{}", &hasher.finalize().to_hex()[..16])
}

// Every field is required (nullable fields are `T | null`) except these additive optional
// (definition, field) pairs; `Report` is the root schema.
const ADDITIVE_OPTIONAL: [(&str, &str); 4] = [
    ("Report", "replay"),
    ("Run", "cache"),
    ("Run", "execution"),
    ("Observation", "cap"),
];

/// Sets `required` on every object schema; `definition` names the `$defs` entry it belongs to.
pub(crate) fn require_all_fields(value: &mut Value, definition: &str) {
    let Value::Object(map) = value else { return };
    if let Some(props) = map.get("properties").and_then(Value::as_object) {
        let mut required: Vec<&String> = props
            .keys()
            .filter(|k| !ADDITIVE_OPTIONAL.contains(&(definition, k.as_str())))
            .collect();
        required.sort();
        let required = required.into_iter().cloned().map(Value::String).collect();
        map.insert("required".into(), Value::Array(required));
    }
    for (key, child) in map.iter_mut() {
        if key == "$defs" {
            for (name, def) in child.as_object_mut().into_iter().flatten() {
                require_all_fields(def, name);
            }
        } else if key != "required" {
            require_all_fields(child, "");
        }
    }
}

// Rebuilds objects with keys in sorted order so `serde_json/preserve_order` cannot change the bytes.
pub(crate) fn sorted(value: Value) -> Value {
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

/// Deterministic pretty JSON of the report v1 schema, newline terminated.
pub fn schema_json() -> String {
    let schema = SchemaSettings::draft2020_12()
        .into_generator()
        .into_root_schema_for::<Report>();
    let mut value = serde_json::to_value(&schema).expect("schema serializes");
    require_all_fields(&mut value, "Report");
    let mut text = serde_json::to_string_pretty(&sorted(value)).expect("schema serializes");
    text.push('\n');
    text
}
