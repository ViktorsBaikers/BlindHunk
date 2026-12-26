//! Graph model v1: kinds, reason codes, spans, the versioned constants and the stable IDs.

use std::collections::HashMap;

use blindhunk_repo::record::CLASSIFICATION_VERSION;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A closed set of codes; `as_str` is the serialized spelling.
macro_rules! codes {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $code:literal,)+ }) => {
        $(#[$meta])*
        #[derive(
            Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
            JsonSchema,
        )]
        pub enum $name {
            $(#[serde(rename = $code)] $variant,)+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $code,)+
                }
            }
        }
    };
}
pub(crate) use codes;

codes!(NodeKind {
    Repository => "repository",
    Package => "package",
    File => "file",
    Symbol => "symbol",
    Type => "type",
    Import => "import",
    Route => "route",
    Job => "job",
    DataAccess => "data_access",
    Contract => "contract",
    ConfigKey => "config_key",
    Test => "test",
    Doc => "doc",
});

codes!(EdgeKind {
    Contains => "contains",
    Imports => "imports",
    Calls => "calls",
    References => "references",
    Inherits => "inherits",
    Implements => "implements",
    Aliases => "aliases",
    ReExports => "re_exports",
    ExportsPublic => "exports_public",
    DependsOn => "depends_on",
    RoutesTo => "routes_to",
    Enqueues => "enqueues",
    Handles => "handles",
    ReadsData => "reads_data",
    WritesData => "writes_data",
    ImplementsContract => "implements_contract",
    ReadsConfig => "reads_config",
    Tests => "tests",
    Documents => "documents",
});

codes!(Origin {
    Proven => "proven",
    Inferred => "inferred",
    RuntimeObserved => "runtime_observed",
    Unresolved => "unresolved",
});

codes!(
    /// Why an edge is not `proven`, why something is incomplete or why advice was given.
    Reason {
        GlobImport => "glob_import",
        Conditional => "conditional",
        MacroGenerated => "macro_generated",
        NameMatch => "name_match",
        ConventionMatch => "convention_match",
        DynamicDispatch => "dynamic_dispatch",
        Reflection => "reflection",
        OutsideRoot => "outside_root",
        MissingModule => "missing_module",
        LanguageUnsupported => "language_unsupported",
        TooLarge => "too_large",
        ParseError => "parse_error",
        OpaqueContent => "opaque_content",
        ChangedDuringRead => "changed_during_read",
        PackagesUnlisted => "packages_unlisted",
        GraphLimit => "graph_limit",
        CallerCap => "caller_cap",
        ShallowHistory => "shallow_history",
        NoHistory => "no_history",
        UndeclaredDependency => "undeclared_dependency",
        WidenedDynamicDispatch => "widened:dynamic_dispatch",
        DifferentDomainOwner => "different_domain_owner",
        DependencyCycle => "dependency_cycle",
    }
);

codes!(
    /// One step of a resolver chain.
    HopKind {
        TsconfigPaths => "tsconfig_paths",
        PackageExports => "package_exports",
        ImportAlias => "import_alias",
        ReExports => "re_exports",
        NamedImport => "named_import",
        GlobImport => "glob_import",
        Conditional => "conditional",
        RelativeImport => "relative_import",
        InitReexport => "init_reexport",
    }
);

/// A source range; lines and UTF-8 columns are 1-based.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
pub struct Span {
    pub path: String,
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
}

/// One entry of an edge's `evidence`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Hop {
    pub hop: HopKind,
    pub path: String,
    pub span: Option<Span>,
    /// Names only, never a literal value.
    pub detail: Option<String>,
}

/// Confidence by origin (ASM-004), uncalibrated.
#[derive(Debug)]
pub struct ConfidenceTable {
    pub version: &'static str,
    pub proven: f64,
    pub runtime_observed: f64,
    pub inferred_name: f64,
    pub inferred_convention: f64,
    pub candidate_named: f64,
    pub candidate_arity: f64,
    pub unresolved: f64,
}

pub const CONFIDENCE_V1: ConfidenceTable = ConfidenceTable {
    version: "v1",
    proven: 1.0,
    runtime_observed: 1.0,
    inferred_name: 0.6,
    inferred_convention: 0.4,
    candidate_named: 0.3,
    candidate_arity: 0.1,
    unresolved: 0.0,
};

/// The thresholds and weights (ASM-006, ASM-011), uncalibrated; "at least" bounds are inclusive.
#[derive(Debug)]
pub struct Heuristic {
    pub name: &'static str,
    pub bulk_format_min_files: usize,
    pub whitespace_only_percent: usize,
    pub mass_rename_min: usize,
    pub mass_rename_percent: usize,
    pub history_default: u32,
    pub history_max: u32,
    pub recency_half_life_days: f64,
    pub weight_dependency: f64,
    pub weight_schema_link: f64,
    pub weight_convention: f64,
    pub weight_co_change: f64,
    pub convention_min_pairs: usize,
    pub shingle_tokens: usize,
    pub jaccard_min: f64,
    pub caller_cap: usize,
}

pub const HEURISTIC_V1: Heuristic = Heuristic {
    name: "heuristic_v1",
    bulk_format_min_files: 20,
    whitespace_only_percent: 80,
    mass_rename_min: 10,
    mass_rename_percent: 50,
    history_default: 200,
    history_max: 5000,
    recency_half_life_days: 180.0,
    weight_dependency: 0.4,
    weight_schema_link: 0.3,
    weight_convention: 0.2,
    weight_co_change: 0.1,
    convention_min_pairs: 2,
    shingle_tokens: 5,
    jaccard_min: 0.8,
    caller_cap: 200,
};

pub const DEPTH_DEFAULT: u32 = 3;
pub const DEPTH_MAX: u32 = 10;
pub const LIMIT_DEFAULT: u32 = 50;
pub const LIMIT_MAX: u32 = 500;

/// The parser pins of the manifest, part of every cache key.
pub const PARSER_PINS: &str = "oxc_allocator=0.163.0;oxc_ast=0.163.0;oxc_ast_visit=0.163.0;oxc_parser=0.163.0;oxc_resolver=11.25.0;oxc_span=0.163.0;tree-sitter=0.27.3;tree-sitter-python=0.25.0";

impl NodeKind {
    fn id_prefix(self) -> &'static str {
        match self {
            Self::Repository => "BH-REPO-",
            Self::Package => "BH-PKG-",
            Self::File => "BH-FILE-",
            // A class or interface is looked up like any symbol (`--symbol BH-SYM-…`).
            Self::Symbol | Self::Type => "BH-SYM-",
            Self::Import => "BH-IMP-",
            Self::Route => "BH-ROUTE-",
            Self::Job => "BH-JOB-",
            Self::DataAccess => "BH-TABLE-",
            Self::Contract => "BH-OP-",
            Self::ConfigKey => "BH-CFG-",
            Self::Test => "BH-TEST-",
            Self::Doc => "BH-DOC-",
        }
    }
}

/// BLAKE3 over the NUL-joined parts; paths and identifiers hold no NUL, so parts cannot shift.
fn id(prefix: &str, parts: &[&str]) -> String {
    let hex = blake3::hash(parts.join("\0").as_bytes()).to_hex();
    format!("{prefix}{}", &hex[..16])
}

/// The ID of a node of any kind; no line or column goes into it. `package` is the ID of the owning
/// package (its member directory, `.` for the root), `name` the qualified name (for a job, the
/// hash of the queue name) and `overload` the source order among equal names.
pub fn symbol_id(package: &str, path: &str, name: &str, kind: NodeKind, overload: u32) -> String {
    id(
        kind.id_prefix(),
        &[
            "blindhunk.sym.v1",
            package,
            path,
            name,
            kind.as_str(),
            &overload.to_string(),
        ],
    )
}

/// `ordinal` counts source order among the edges of equal (kind, from, to, origin) only.
pub fn edge_id(kind: EdgeKind, from: &str, to: &str, origin: Origin, ordinal: u32) -> String {
    id(
        "BH-EDGE-",
        &[
            kind.as_str(),
            from,
            to,
            origin.as_str(),
            &ordinal.to_string(),
        ],
    )
}

/// Gives the edges their IDs; ask in source order.
#[derive(Debug, Default)]
pub struct EdgeIds(HashMap<(EdgeKind, String, String, Origin), u32>);

impl EdgeIds {
    pub fn next_id(&mut self, kind: EdgeKind, from: &str, to: &str, origin: Origin) -> String {
        let next = self
            .0
            .entry((kind, from.to_owned(), to.to_owned(), origin))
            .or_default();
        let ordinal = *next;
        *next += 1;
        edge_id(kind, from, to, origin, ordinal)
    }
}

/// The digest of a graph: its node and edge IDs in any order, the extractor versions in a fixed
/// order and the classification version.
pub fn graph_digest<'a>(ids: impl IntoIterator<Item = &'a str>, versions: &[&str]) -> String {
    let mut ids: Vec<&str> = ids.into_iter().collect();
    ids.sort_unstable();
    let mut hash = blake3::Hasher::new();
    // Each part ends in NUL and each list in one more, so no two inputs hash the same bytes.
    for list in [&ids[..], versions, &[CLASSIFICATION_VERSION]] {
        for part in list {
            hash.update(part.as_bytes()).update(b"\0");
        }
        hash.update(b"\0");
    }
    hash.finalize().to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(id: &str, prefix: &str) -> bool {
        id.strip_prefix(prefix).is_some_and(|h| {
            h.len() == 16 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    }

    #[test]
    fn symbol_id_is_line_free_and_stable() {
        let id = symbol_id(
            "shared",
            "shared/src/date.ts",
            "formatDate",
            NodeKind::Symbol,
            0,
        );
        assert!(hex(&id, "BH-SYM-"), "{id}");
        // The exact input, so that a later version cannot change IDs unnoticed; no line is in it.
        let input = "blindhunk.sym.v1\0shared\0shared/src/date.ts\0formatDate\0symbol\x000";
        let want = blake3::hash(input.as_bytes()).to_hex();
        assert_eq!(id, format!("BH-SYM-{}", &want[..16]));
        let others = [
            symbol_id(
                "web",
                "shared/src/date.ts",
                "formatDate",
                NodeKind::Symbol,
                0,
            ),
            symbol_id(
                "shared",
                "shared/src/all.ts",
                "formatDate",
                NodeKind::Symbol,
                0,
            ),
            symbol_id(
                "shared",
                "shared/src/date.ts",
                "format",
                NodeKind::Symbol,
                0,
            ),
            symbol_id(
                "shared",
                "shared/src/date.ts",
                "formatDate",
                NodeKind::Type,
                0,
            ),
            symbol_id(
                "shared",
                "shared/src/date.ts",
                "formatDate",
                NodeKind::Symbol,
                1,
            ),
        ];
        for other in &others {
            assert_ne!(&id, other);
        }
        for (kind, prefix) in [
            (NodeKind::Repository, "BH-REPO-"),
            (NodeKind::Package, "BH-PKG-"),
            (NodeKind::File, "BH-FILE-"),
            (NodeKind::Type, "BH-SYM-"),
            (NodeKind::Import, "BH-IMP-"),
            (NodeKind::Route, "BH-ROUTE-"),
            (NodeKind::Job, "BH-JOB-"),
            (NodeKind::DataAccess, "BH-TABLE-"),
            (NodeKind::Contract, "BH-OP-"),
            (NodeKind::ConfigKey, "BH-CFG-"),
            (NodeKind::Test, "BH-TEST-"),
            (NodeKind::Doc, "BH-DOC-"),
        ] {
            let id = symbol_id(".", "p", "n", kind, 0);
            assert!(hex(&id, prefix), "{id}");
        }
    }

    #[test]
    fn edge_ordinal_is_scoped_to_kind_from_to_origin() {
        use EdgeKind::{Calls, References};
        use Origin::{Inferred, Proven};
        let ids = |edges: &[(EdgeKind, &str, &str, Origin)]| {
            let mut ids = EdgeIds::default();
            edges
                .iter()
                .map(|&(kind, from, to, origin)| ids.next_id(kind, from, to, origin))
                .collect::<Vec<_>>()
        };
        let one = ids(&[(Calls, "a", "b", Proven), (Calls, "a", "b", Proven)]);
        assert!(hex(&one[0], "BH-EDGE-"), "{one:?}");
        assert_ne!(one[0], one[1]);
        assert_eq!(one[1], edge_id(Calls, "a", "b", Proven, 1));
        let input = "calls\0a\0b\0proven\x000";
        let want = blake3::hash(input.as_bytes()).to_hex();
        assert_eq!(one[0], format!("BH-EDGE-{}", &want[..16]));
        // An unrelated edge in between moves no ordinal.
        let mixed = ids(&[
            (Calls, "a", "b", Proven),
            (References, "a", "b", Proven),
            (Calls, "c", "b", Proven),
            (Calls, "a", "c", Proven),
            (Calls, "a", "b", Inferred),
            (Calls, "a", "b", Proven),
        ]);
        assert_eq!([&mixed[0], &mixed[5]], [&one[0], &one[1]]);
        assert_eq!(
            mixed.iter().collect::<std::collections::HashSet<_>>().len(),
            6
        );
        assert_eq!(mixed[4], edge_id(Calls, "a", "b", Inferred, 0));
    }

    #[test]
    fn graph_digest_binds_ids_and_versions() {
        let versions = ["ts1", "py1", "rec1"];
        let digest = graph_digest(["BH-SYM-1", "BH-EDGE-2"], &versions);
        assert_eq!(digest.len(), 64, "{digest}");
        assert_eq!(digest, graph_digest(["BH-EDGE-2", "BH-SYM-1"], &versions));
        for other in [
            graph_digest(["BH-SYM-1"], &versions),
            graph_digest(["BH-SYM-1", "BH-EDGE-3"], &versions),
            graph_digest(["BH-SYM-1BH-EDGE-2"], &versions),
            graph_digest(["BH-SYM-1", "BH-EDGE-2"], &["ts2", "py1", "rec1"]),
            graph_digest(["BH-SYM-1", "BH-EDGE-2"], &["py1", "ts1", "rec1"]),
            graph_digest(["BH-SYM-1", "BH-EDGE-2", "ts1"], &["py1", "rec1"]),
        ] {
            assert_ne!(digest, other);
        }
    }

    #[test]
    fn graph_digest_of_hand_written_bytes() {
        let want = blake3::hash(b"BH-EDGE-2\0BH-SYM-1\0\0ts1\0\0v1\0\0").to_hex();
        assert_eq!(
            graph_digest(["BH-SYM-1", "BH-EDGE-2"], &["ts1"]),
            want.to_string()
        );
    }

    #[test]
    fn heuristic_v1_values() {
        let h = &HEURISTIC_V1;
        assert_eq!(h.name, "heuristic_v1");
        assert_eq!(
            [
                h.bulk_format_min_files,
                h.whitespace_only_percent,
                h.mass_rename_min,
                h.mass_rename_percent,
                h.history_default as usize,
                h.history_max as usize,
                h.convention_min_pairs,
                h.shingle_tokens,
                h.caller_cap,
            ],
            [20, 80, 10, 50, 200, 5000, 2, 5, 200]
        );
        assert_eq!(
            [
                h.recency_half_life_days,
                h.weight_dependency,
                h.weight_schema_link,
                h.weight_convention,
                h.weight_co_change,
                h.jaccard_min,
            ],
            [180.0, 0.4, 0.3, 0.2, 0.1, 0.8]
        );
    }

    #[test]
    fn confidence_table_v1() {
        let t = &CONFIDENCE_V1;
        assert_eq!(t.version, "v1");
        assert_eq!(
            [
                t.proven,
                t.runtime_observed,
                t.inferred_name,
                t.inferred_convention,
                t.candidate_named,
                t.candidate_arity,
                t.unresolved
            ],
            [1.0, 1.0, 0.6, 0.4, 0.3, 0.1, 0.0]
        );
        // The pins are what the manifest pins, so a bumped parser changes the cache keys.
        let manifest = include_str!("../Cargo.toml");
        let pinned: Vec<String> = manifest
            .lines()
            .filter_map(|line| {
                let (name, rest) = line.split_once(' ')?;
                let (version, _) = rest.split_once("\"=")?.1.split_once('"')?;
                Some(format!("{name}={version}"))
            })
            .collect();
        let mut pins: Vec<&str> = PARSER_PINS.split(';').collect();
        pins.sort_unstable();
        let mut pinned: Vec<&str> = pinned.iter().map(String::as_str).collect();
        pinned.sort_unstable();
        assert_eq!(pins, pinned);
        // A code is spelled as it is serialized.
        for reason in Reason::ALL {
            assert_eq!(serde_json::json!(reason), reason.as_str());
        }
        assert_eq!((NodeKind::ALL.len(), EdgeKind::ALL.len()), (13, 19));
    }
}
