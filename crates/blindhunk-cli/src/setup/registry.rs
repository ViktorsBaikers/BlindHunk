//! The adapter capability registry.

use blindhunk_repo::classify::Pattern;
use serde::Serialize;
use std::ops::RangeInclusive;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    Supported,
    Unsupported { owner: &'static str },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Toml,
    Markdown,
    Json,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    ManagedBlock,
    SeparateFile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Capability {
    Hooks,
    Skills,
    Mcp,
    Commands,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Project,
    User,
}

impl Scope {
    /// The word `--scope` takes.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
        }
    }

    /// The modes of a file and of a directory that an install of this scope creates.
    pub fn modes(self) -> (u32, u32) {
        match self {
            Self::Project => (0o644, 0o755),
            Self::User => (0o600, 0o700),
        }
    }
}

/// The body of one block; for a separate file, the whole content.
#[derive(Debug)]
pub struct Block {
    pub id: &'static str,
    pub body: &'static str,
}

/// One file of an adapter, relative to the root of each of the adapter's scopes.
#[derive(Debug)]
pub struct Target {
    pub path: &'static str,
    pub format: Format,
    pub strategy: Strategy,
    pub blocks: &'static [Block],
    pub trust_files: &'static [&'static str],
    pub trust_keys: &'static [&'static str],
}

impl Target {
    /// Whether the host asks its user to trust what is written there.
    pub fn needs_trust(&self) -> bool {
        !self.trust_files.is_empty() || !self.trust_keys.is_empty()
    }
}

#[derive(Clone, Debug)]
pub struct AdapterEntry {
    pub id: &'static str,
    pub support: Support,
    pub version: u32,
    pub compatible: RangeInclusive<u32>,
    pub scopes: &'static [Scope],
    /// Home-relative paths, the only ones `probe::read` opens.
    pub probes: &'static [&'static str],
    pub targets: &'static [Target],
    pub hook_events: &'static [&'static str],
    pub capabilities: &'static [Capability],
}

impl AdapterEntry {
    /// The target whose path `path` ends with.
    pub fn target_at(&self, path: &Path) -> Option<&'static Target> {
        self.targets.iter().find(|t| path.ends_with(t.path))
    }
}

const AGENTS_MD: &[Target] = &[agents_target(&[Block {
    id: "main",
    body: "## BlindHunk\n\n\
- `blindhunk doctor` reports what is ready in this repository and how to fix the rest.\n",
}])];

const fn agents_target(blocks: &'static [Block]) -> Target {
    Target {
        path: "AGENTS.md",
        format: Format::Markdown,
        strategy: Strategy::ManagedBlock,
        blocks,
        trust_files: &[],
        trust_keys: &[],
    }
}

fn agents_md(version: u32, targets: &'static [Target]) -> AdapterEntry {
    AdapterEntry {
        id: "agents-md",
        support: Support::Supported,
        version,
        compatible: 1..=version,
        scopes: &[Scope::Project],
        probes: &[],
        targets,
        hook_events: &[],
        capabilities: &[Capability::Skills],
    }
}

/// A host that is named but not built; its owner workspace adds probes and targets.
#[expect(
    clippy::reversed_empty_ranges,
    reason = "an adapter that is not built is compatible with no marker version"
)]
fn unsupported(
    id: &'static str,
    owner: &'static str,
    probes: &'static [&'static str],
) -> AdapterEntry {
    AdapterEntry {
        id,
        support: Support::Unsupported { owner },
        version: 0,
        compatible: 1..=0,
        scopes: &[],
        probes,
        targets: &[],
        hook_events: &[],
        capabilities: &[],
    }
}

pub fn release_entries() -> Vec<AdapterEntry> {
    vec![
        agents_md(1, AGENTS_MD),
        unsupported("claude-code", "blindhunk-hosts-claude-code", &[]),
        unsupported("codex", "blindhunk-hosts-codex", &[".codex/config.toml"]),
        unsupported("pi", "blindhunk-hosts-pi", &[]),
        unsupported("omp", "blindhunk-hosts-omp", &[]),
        unsupported("opencode", "blindhunk-hosts-opencode", &[]),
    ]
}

/// Every adapter of this build.
#[cfg(not(feature = "test-hooks"))]
pub fn entries() -> Vec<AdapterEntry> {
    release_entries()
}

/// The release adapters and the fixtures; the version override yields their v2.
#[cfg(feature = "test-hooks")]
pub fn entries() -> Vec<AdapterEntry> {
    let v2 = std::env::var_os("BLINDHUNK_TEST_ADAPTER_VERSION").is_some_and(|v| v == "2");
    fixtures::entries(v2)
}

/// Whether a registry entry declares `rel` as a probe. A version does not change the probes, so
/// this reads no override.
pub(crate) fn declares_probe(rel: &str) -> bool {
    #[cfg(not(feature = "test-hooks"))]
    let all = release_entries();
    #[cfg(feature = "test-hooks")]
    let all = fixtures::entries(false);
    all.iter().any(|entry| entry.probes.contains(&rel))
}

pub fn known_ids() -> Vec<&'static str> {
    entries().iter().map(|entry| entry.id).collect()
}

pub fn get(id: &str) -> Option<AdapterEntry> {
    entries().into_iter().find(|entry| entry.id == id)
}

/// Credential files (REQ-003), matched against the path and each of its parent directories.
const DENIED: [&str; 10] = [
    ".ssh",
    ".netrc",
    ".aws",
    ".config/gh",
    "*credential*",
    "*token*",
    "*secret*",
    "auth*.json",
    "*.pem",
    "*.key",
];

/// Lowercased first: a case-insensitive file system opens the same file under any spelling.
pub(crate) fn is_denied(path: &str) -> bool {
    let path = path.to_lowercase();
    let parts: Vec<&str> = path.split('/').collect();
    DENIED.iter().any(|glob| {
        let pattern = Pattern::new(glob);
        (1..=parts.len()).any(|end| pattern.matches_parts(&parts[..end]))
    })
}

/// A lowercase name that can stand in a marker line.
pub(crate) fn is_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
}

fn check_path(path: &str) -> Result<(), String> {
    let plain = !path.contains(['\\', '\0'])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."));
    if !plain {
        return Err(format!("`{path}` is not a plain relative path"));
    }
    if is_denied(path) {
        return Err(format!("`{path}` is a credential path"));
    }
    Ok(())
}

pub fn validate(entry: &AdapterEntry) -> Result<(), String> {
    if !is_id(entry.id) {
        return Err(format!("`{}` is not an adapter id", entry.id));
    }
    for path in entry.probes {
        check_path(path)?;
    }
    let mut blocks = Vec::new();
    for target in entry.targets {
        check_path(target.path)?;
        for trust in entry.targets.iter().flat_map(|t| t.trust_files) {
            check_path(trust)?;
            if trust.eq_ignore_ascii_case(target.path) {
                return Err(format!("`{}` is a trust file", target.path));
            }
        }
        // A format without comments is never edited.
        if target.format == Format::Json && target.strategy != Strategy::SeparateFile {
            return Err(format!("`{}` cannot hold a managed block", target.path));
        }
        for block in target.blocks {
            if !is_id(block.id) || blocks.contains(&(target.path, block.id)) {
                return Err(format!("`{}` is not a fresh block id", block.id));
            }
            blocks.push((target.path, block.id));
        }
    }
    let supported = entry.support == Support::Supported;
    if supported != !entry.targets.is_empty() || supported != !entry.scopes.is_empty() {
        return Err(format!(
            "`{}`: targets and scopes go with support",
            entry.id
        ));
    }
    if supported && !entry.compatible.contains(&entry.version) {
        return Err(format!("`{}` does not accept its own version", entry.id));
    }
    Ok(())
}

/// The adapters of the tests (DEC-008, DEC-018): TOML comment markers, user scope, a separate
/// file, and a v2 of all three.
#[cfg(feature = "test-hooks")]
mod fixtures {
    use super::*;

    const TRUST: &[&str] = &[".fixturehost/trust.json"];
    const HOOKS: Block = Block {
        id: "hooks",
        body: "[[hooks]]\nevent = \"pre_tool\"\ncommand = \"blindhunk hook pre_tool\"\n\n\
[[hooks]]\nevent = \"post_tool\"\ncommand = \"blindhunk hook post_tool\"\n",
    };

    const fn settings(blocks: &'static [Block]) -> Target {
        Target {
            path: ".fixturehost/settings.toml",
            format: Format::Toml,
            strategy: Strategy::ManagedBlock,
            blocks,
            trust_files: TRUST,
            trust_keys: &["trusted_projects"],
        }
    }

    const fn separate(blocks: &'static [Block]) -> Target {
        Target {
            path: ".fixturehost/blindhunk.json",
            format: Format::Json,
            strategy: Strategy::SeparateFile,
            blocks,
            trust_files: TRUST,
            trust_keys: &[],
        }
    }

    const TOML_V1: &[Target] = &[settings(&[
        Block {
            id: "core",
            body: "blindhunk_version = 1\nblindhunk_mcp = true\n",
        },
        HOOKS,
    ])];
    const TOML_V2: &[Target] = &[settings(&[
        Block {
            id: "core",
            body: "blindhunk_version = 2\nblindhunk_mcp = true\n",
        },
        HOOKS,
    ])];
    const JSON_V1: &[Target] = &[separate(&[Block {
        id: "main",
        body: "{\n  \"blindhunk_version\": 1,\n  \"mcp\": true\n}\n",
    }])];
    const JSON_V2: &[Target] = &[separate(&[Block {
        id: "main",
        body: "{\n  \"blindhunk_version\": 2,\n  \"mcp\": true\n}\n",
    }])];
    const AGENTS_V2: &[Target] = &[agents_target(&[Block {
        id: "main",
        body: "## BlindHunk\n\n\
- `blindhunk doctor` reports what is ready in this repository and how to fix the rest.\n\
- `blindhunk config explain` shows the settings in effect.\n",
    }])];

    pub(super) fn entries(v2: bool) -> Vec<AdapterEntry> {
        let version = if v2 { 2 } else { 1 };
        let pick = |first, second| if v2 { second } else { first };
        let fixture = |id, probes, targets, hook_events, capabilities| AdapterEntry {
            id,
            support: Support::Supported,
            version,
            compatible: 1..=version,
            scopes: &[Scope::Project, Scope::User],
            probes,
            targets,
            hook_events,
            capabilities,
        };
        let mut all = release_entries();
        all[0] = agents_md(version, pick(AGENTS_MD, AGENTS_V2));
        all.push(fixture(
            "fixture-toml",
            &[".fixturehost/settings.toml", ".fixturehost/trust.json"],
            pick(TOML_V1, TOML_V2),
            &["pre_tool", "post_tool"],
            &[Capability::Hooks, Capability::Mcp],
        ));
        all.push(fixture(
            "fixture-json",
            &[".fixturehost/blindhunk.json", ".fixturehost/trust.json"],
            pick(JSON_V1, JSON_V2),
            &[],
            &[Capability::Mcp, Capability::Skills],
        ));
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::block::insert;
    use crate::setup::parse::{check_would_be, json_without_duplicates};

    #[test]
    fn every_registry_body_passes_the_would_be_check() {
        #[cfg(not(feature = "test-hooks"))]
        let all = release_entries();
        #[cfg(feature = "test-hooks")]
        let all = [fixtures::entries(false), fixtures::entries(true)].concat();
        let mut checked = 0;
        for entry in &all {
            for target in entry.targets {
                // All blocks of a target stand in one file.
                let mut file = Vec::new();
                for block in target.blocks {
                    checked += 1;
                    if target.strategy == Strategy::SeparateFile {
                        assert_eq!(target.format, Format::Json);
                        json_without_duplicates(block.body.as_bytes()).expect(block.body);
                        continue;
                    }
                    let (id, format) = (entry.id, target.format);
                    let edited = insert(&file, format, id, block.id, entry.version, block.body);
                    file = edited.expect(block.body).bytes;
                    check_would_be(&file, format).expect(block.body);
                }
            }
        }
        assert!(checked > 0);
    }

    #[cfg(feature = "test-hooks")]
    #[test]
    fn fixture_entries_validate_under_test_hooks() {
        for (v2, version) in [(false, 1), (true, 2)] {
            let entries = fixtures::entries(v2);
            let ids: Vec<_> = entries.iter().map(|e| e.id).collect();
            assert_eq!(ids[6..], ["fixture-toml", "fixture-json"]);
            for entry in &entries {
                assert_eq!(validate(entry), Ok(()), "{}", entry.id);
            }
            for id in ["agents-md", "fixture-toml", "fixture-json"] {
                let entry = entries.iter().find(|e| e.id == id).unwrap();
                assert_eq!(entry.version, version, "{id}");
                assert_eq!(entry.compatible, 1..=version, "{id}");
            }
        }
        let bodies = |v2| -> Vec<&str> {
            let entries = fixtures::entries(v2);
            entries
                .iter()
                .flat_map(|e| e.targets)
                .flat_map(|t| t.blocks)
                .map(|b| b.body)
                .collect()
        };
        let (v1, v2) = (bodies(false), bodies(true));
        assert_eq!(v1.len(), 4);
        // The hook commands do not change between versions; the other three bodies do.
        assert_eq!(v1.iter().zip(&v2).filter(|(a, b)| a != b).count(), 3);
    }
}
