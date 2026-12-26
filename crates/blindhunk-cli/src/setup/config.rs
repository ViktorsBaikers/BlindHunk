//! The `.blindhunk.toml` v1 schema, its layers and their precedence.
//!
//! Layers, lowest first: built-in, `--policy`, repo, user, flags. A policy value is a ceiling or
//! floor: it never loosens a default by itself. The repo may set any value the policy allows; user and flags may only tighten what lies below them; neutral keys are free.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use blindhunk_repo::walk;
use serde::{Serialize, Serializer};
use toml::de::{DeTable, DeValue};
use toml::{Table, Value};

use super::block::shown;
use super::parse::{MAX_DEPTH, on_parser_stack, too_deep};
use super::registry::Capability;
use crate::cli::ErrorCode;
use crate::render::cell;

/// The largest `.blindhunk.toml`, `config.toml`, policy or `runners.toml`.
pub const MAX_BYTES: usize = 64 * 1024;
const TOO_LARGE: &str = "is larger than 64 KiB";
/// The largest ceiling a layer can name.
const MAX_COUNT: i64 = u32::MAX as i64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Layer {
    Builtin,
    Policy,
    Repo,
    User,
    Flags,
}

impl Layer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Policy => "policy",
            Self::Repo => "repo",
            Self::User => "user",
            Self::Flags => "flags",
        }
    }
}

/// Where the values of one layer came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerSource {
    pub layer: Layer,
    pub path: Option<PathBuf>,
    /// BLAKE3 of the bytes that were parsed.
    pub digest: Option<String>,
}

/// One loaded file: only the keys it sets, each in its domain.
#[derive(Clone, Debug)]
pub struct LayerValues {
    pub source: LayerSource,
    settings: BTreeMap<&'static str, Setting>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Setting {
    Bool(bool),
    Int(i64),
    Str(&'static str),
}

impl std::fmt::Display for Setting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bool(b) => b.fmt(f),
            Self::Int(n) => n.fmt(f),
            Self::Str(s) => f.write_str(s),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Domain {
    Bool,
    /// From 0 to the given maximum.
    Integer(i64),
    OneOf(&'static [&'static str]),
}

/// Which way a key gets tighter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// `true`, the later of the listed values or the larger number.
    Higher,
    /// `false`, the earlier of the listed values or the smaller number.
    Lower,
    /// `deep` < `standard` < `local` and `strict`, which do not compare.
    Profile,
    /// Any layer may set it.
    Neutral,
    /// Built-in safety: any other value is `config_forbidden`.
    Safety,
    /// One value only; another is `config_invalid`.
    Fixed,
}

#[derive(Clone, Copy, Debug)]
pub struct Key {
    /// `section.name`.
    pub name: &'static str,
    pub domain: Domain,
    pub direction: Direction,
    pub default: Setting,
}

const fn flag(name: &'static str, direction: Direction, default: bool) -> Key {
    Key {
        name,
        domain: Domain::Bool,
        direction,
        default: Setting::Bool(default),
    }
}

const fn count(name: &'static str, default: i64) -> Key {
    Key {
        name,
        domain: Domain::Integer(MAX_COUNT),
        direction: Direction::Lower,
        default: Setting::Int(default),
    }
}

const fn choice(
    name: &'static str,
    direction: Direction,
    values: &'static [&'static str],
    default: &'static str,
) -> Key {
    Key {
        name,
        domain: Domain::OneOf(values),
        direction,
        default: Setting::Str(default),
    }
}

use Direction::{Fixed, Higher, Lower, Neutral, Profile, Safety};

/// Every key of schema v1 with its default, in the order of the documented example.
pub const KEYS: &[Key] = &[
    choice(
        "core.profile",
        Profile,
        &["local", "standard", "deep", "strict"],
        "standard",
    ),
    flag("core.local_first", Higher, true),
    flag("core.telemetry", Safety, false),
    flag("core.incremental", Lower, true),
    choice(
        "core.baseline",
        Fixed,
        &["new-and-worsened"],
        "new-and-worsened",
    ),
    choice("ai.provider", Safety, &["harness"], "harness"),
    choice("ai.model", Safety, &["inherit"], "inherit"),
    flag("ai.direct_api", Safety, false),
    flag("ai.fallback_to_paid_api", Safety, false),
    choice(
        "ai.fresh_context",
        Lower,
        &["off", "on-demand"],
        "on-demand",
    ),
    flag("integration.native", Lower, true),
    flag("integration.hooks", Lower, true),
    flag("integration.skills", Lower, true),
    choice("integration.mcp", Lower, &["off", "auto"], "auto"),
    choice("integration.followup_owner", Neutral, &["auto"], "auto"),
    flag("quality.enabled", Higher, true),
    flag("quality.architecture", Higher, true),
    flag("quality.reuse", Higher, true),
    flag("quality.complexity", Higher, true),
    flag("quality.dead_code", Higher, true),
    flag("quality.integrity", Higher, true),
    flag("quality.dependencies", Higher, true),
    flag("verification.test_matrix", Higher, true),
    choice(
        "verification.mutations",
        Higher,
        &["off", "targeted"],
        "targeted",
    ),
    choice(
        "verification.behavior",
        Higher,
        &["off", "targeted"],
        "targeted",
    ),
    flag("verification.requirements", Higher, true),
    choice(
        "verification.performance",
        Higher,
        &["off", "risk-based"],
        "risk-based",
    ),
    choice(
        "verification.crossversion",
        Higher,
        &["off", "risk-based"],
        "risk-based",
    ),
    Key {
        name: "verification.seed",
        domain: Domain::Integer(i64::MAX),
        direction: Neutral,
        default: Setting::Int(42),
    },
    flag("repair.enabled", Lower, true),
    count("repair.max_iterations", 3),
    count("repair.max_extra_reviewers", 0),
    flag("repair.stop_on_no_progress", Higher, true),
    flag("repair.recheck_after_changes", Higher, true),
    count("budgets.fast_ms", 2000),
    count("budgets.standard_ms", 60_000),
    count("budgets.deep_ms", 600_000),
    count("budgets.max_workers", 4),
    count("budgets.max_mutants_per_run", 50),
    count("budgets.max_probe_inputs_per_symbol", 100),
    count("budgets.feedback_bytes", 4096),
    flag("policy.block_confirmed_regressions", Higher, true),
    flag("policy.block_approved_rule_violations", Higher, true),
    flag("policy.block_confirmed_protection_loss", Higher, true),
    flag("policy.require_complete_mandatory_checks", Higher, true),
    choice(
        "policy.semantic_findings",
        Higher,
        &["advisory", "blocking"],
        "advisory",
    ),
    flag("report.terminal", Neutral, true),
    count("report.retain_days", 30),
    flag("report.include_source_by_default", Lower, false),
];

impl Key {
    /// The value of this key in a file; the message never repeats what the file holds.
    fn read(&self, value: &Value) -> Result<Setting, (ErrorCode, String)> {
        let expected = match self.domain {
            Domain::Bool => "`true` or `false`".to_owned(),
            Domain::Integer(max) => format!("an integer from 0 to {max}"),
            Domain::OneOf(all) => format!("`{}`", all.join("` or `")),
        };
        if value.is_table() {
            let why = format!("expects {expected}, not a table");
            return Err((ErrorCode::ConfigInvalid, why));
        }
        let setting = match (self.domain, value) {
            (Domain::Bool, Value::Boolean(b)) => Some(Setting::Bool(*b)),
            (Domain::Integer(max), Value::Integer(n)) if (0..=max).contains(n) => {
                Some(Setting::Int(*n))
            }
            (Domain::OneOf(all), Value::String(s)) => all
                .iter()
                .find(|one| *one == s)
                .map(|one| Setting::Str(one)),
            _ => None,
        };
        match setting {
            _ if self.direction == Safety && setting != Some(self.default) => Err((
                ErrorCode::ConfigForbidden,
                format!("must be `{}` in this release", self.default),
            )),
            Some(setting) => Ok(setting),
            None => Err((ErrorCode::ConfigInvalid, format!("expects {expected}"))),
        }
    }

    /// Whether `to` is at least as tight as `from`.
    fn allows(&self, from: Setting, to: Setting) -> bool {
        let rank = |setting| match (setting, self.domain) {
            (Setting::Bool(b), _) => i64::from(b),
            (Setting::Int(n), _) => n,
            (Setting::Str(s), _) if self.direction == Profile => match s {
                "deep" => 0,
                "standard" => 1,
                _ => 2,
            },
            (Setting::Str(s), Domain::OneOf(all)) => {
                all.iter().take_while(|one| **one != s).count() as i64
            }
            (Setting::Str(_), _) => 0,
        };
        from == to
            || match self.direction {
                Higher | Profile => rank(to) > rank(from),
                Lower => rank(to) < rank(from),
                Neutral => true,
                Safety | Fixed => false,
            }
    }

    /// The effective value of this key over `layers`, lowest first. A policy value is a bound: it
    /// takes effect only where it is at least as tight as the default, and the repo may use what
    /// it permits.
    fn resolve(&self, layers: &[&LayerValues]) -> Result<Entry, ConfigError> {
        let pinned = matches!(self.direction, Safety | Fixed);
        let mut entry = Entry {
            value: self.default,
            origin: Layer::Builtin,
            path: None,
            digest: None,
            bounded_by: pinned.then_some(Layer::Builtin),
            held_by: None,
        };
        let mut policy: Option<(Setting, Option<&Path>)> = None;
        for layer in layers {
            let Some(&value) = layer.settings.get(self.name) else {
                continue;
            };
            let source = &layer.source;
            let path = source.path.as_deref();
            // What `value` may not loosen, and the layer and file that set it.
            let limit = match source.layer {
                // Validated to the one safe value, and free for every layer.
                _ if pinned || self.direction == Neutral => None,
                Layer::User | Layer::Flags => {
                    Some((entry.value, entry.origin, entry.path.as_deref()))
                }
                Layer::Builtin | Layer::Policy | Layer::Repo => {
                    policy.map(|(bound, path)| (bound, Layer::Policy, path))
                }
            };
            if let Some((bound, by, bound_path)) = limit
                && !self.allows(bound, value)
            {
                return Err(self.relaxed((value, source.layer, path), (bound, by, bound_path)));
            }
            if source.layer == Layer::Policy {
                policy = Some((value, path));
                if !self.allows(entry.value, value) {
                    entry.bounded_by = Some(Layer::Policy);
                    continue;
                }
            }
            entry = Entry {
                value,
                origin: source.layer,
                path: source.path.clone(),
                digest: source.digest.clone(),
                bounded_by: if pinned {
                    Some(Layer::Builtin)
                } else {
                    limit.map(|(_, by, _)| by)
                },
                held_by: None,
            };
        }
        let held = policy.filter(|&(set, _)| set == entry.value);
        entry.held_by = held.and_then(|(_, file)| file.map(Path::to_owned));
        Ok(entry)
    }

    /// The refusal of a value: both layers, both values and their files.
    fn relaxed(
        &self,
        (value, layer, path): (Setting, Layer, Option<&Path>),
        (bound, by, bound_path): (Setting, Layer, Option<&Path>),
    ) -> ConfigError {
        let at = |path: Option<&Path>| match path {
            Some(path) => format!(" ({})", cell(&path.display().to_string())),
            None => String::new(),
        };
        ConfigError {
            layer: Some(layer),
            code: ErrorCode::ConfigRelaxationRefused,
            key: Some(self.name.to_owned()),
            message: format!(
                "`{}`: the {} layer{} sets `{value}`, which loosens `{bound}` of the {} layer{}",
                self.name,
                layer.as_str(),
                at(path),
                by.as_str(),
                at(bound_path),
            ),
        }
    }
}

/// The effective value of one key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub value: Setting,
    /// The highest layer that set the value, with that layer's file and digest.
    pub origin: Layer,
    #[serde(serialize_with = "lossy")]
    pub path: Option<PathBuf>,
    pub digest: Option<String>,
    /// The layer whose value `origin` was not allowed to loosen: `policy` also over a default
    /// that it permits to raise, `builtin` for a safety or single-valued key.
    pub bounded_by: Option<Layer>,
    /// The policy file that sets this very value, so that no other layer can undo it.
    #[serde(skip)]
    pub held_by: Option<PathBuf>,
}

/// A path that is not UTF-8 must not make a report fail.
fn lossy<S: Serializer>(path: &Option<PathBuf>, serializer: S) -> Result<S::Ok, S::Error> {
    path.as_deref()
        .map(|path| cell(&path.to_string_lossy()))
        .serialize(serializer)
}

/// Every key of [`KEYS`] with its effective value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Effective(BTreeMap<&'static str, Entry>);

impl Effective {
    pub fn get(&self, key: &str) -> Option<&Entry> {
        self.0.get(key)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub code: ErrorCode,
    /// The dotted key, bounded and escaped.
    pub key: Option<String>,
    pub message: String,
    /// The layer at fault: the one that loosens, or whose file is wrong. `None` for
    /// `runners.toml`, which is no layer.
    pub layer: Option<Layer>,
}

impl ConfigError {
    fn of(self, layer: Layer) -> Self {
        Self {
            layer: Some(layer),
            ..self
        }
    }
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConfigError {}

pub(crate) fn invalid(file: &str, key: Option<&str>, what: &str) -> ConfigError {
    failure(ErrorCode::ConfigInvalid, file, key, what)
}

fn failure(code: ErrorCode, file: &str, key: Option<&str>, what: &str) -> ConfigError {
    let message = match key {
        Some(key) => format!("{file}: `{key}`: {what}"),
        None => format!("{file}: {what}"),
    };
    ConfigError {
        code,
        key: key.map(str::to_owned),
        message,
        layer: None,
    }
}

/// The dotted key of the value that holds byte `at`, wherever it stands: a number too large to
/// hold fails in the parser, before any key is known. For [`on_parser_stack`] only.
fn key_at(text: &str, at: usize) -> Option<String> {
    const SEGMENTS: usize = 8;
    let root = DeTable::parse(text).ok()?;
    let top = root.get_ref().iter();
    let mut open: Vec<_> = top.map(|(k, v)| (vec![k.get_ref()], v)).collect();
    while let Some((path, value)) = open.pop() {
        match value.get_ref() {
            DeValue::Table(table) => open.extend(table.iter().map(|(k, v)| {
                let mut path = path.clone();
                path.push(k.get_ref());
                (path, v)
            })),
            // The elements of an array have no key of their own.
            DeValue::Array(array) => open.extend(array.into_iter().map(|v| (path.clone(), v))),
            _ if value.span().contains(&at) => {
                let first = path.iter().take(SEGMENTS);
                let mut key = first.map(|k| shown(k)).collect::<Vec<_>>().join(".");
                if path.len() > SEGMENTS {
                    key.push_str("...");
                }
                return Some(key);
            }
            _ => {}
        }
    }
    None
}

/// Why the parser refused `text`: only its reason and the line, since its rendering quotes the
/// file, which may hold a secret.
fn parser_error(file: &str, text: &str, error: &toml::de::Error) -> ConfigError {
    let start = error.span().map_or(0, |span| span.start);
    let line = 1 + text.bytes().take(start).filter(|b| *b == b'\n').count();
    let mut why = error.message();
    // Those two quote the value.
    if why.starts_with("invalid type") || why.starts_with("invalid value") {
        why = "a number is out of range";
    }
    let why = format!("line {line}: {}", shown(why));
    invalid(file, key_at(text, start).as_deref(), &why)
}

/// The table of a v1 file without its `schema_version`.
pub(crate) fn parse_v1(file: &str, bytes: &[u8]) -> Result<Table, ConfigError> {
    if bytes.len() > MAX_BYTES {
        return Err(invalid(file, None, TOO_LARGE));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| invalid(file, None, "is not UTF-8"))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let parsed = on_parser_stack(|| {
        if too_deep(text) {
            let why = format!("nests more than {MAX_DEPTH} levels of keys, tables and arrays");
            return Err(invalid(file, None, &why));
        }
        toml::from_str::<Table>(text).map_err(|e| parser_error(file, text, &e))
    });
    let mut table = parsed.map_err(|e| {
        let why = format!("cannot be parsed: {e}");
        failure(ErrorCode::IoError, file, None, &why)
    })??;
    match table.remove("schema_version") {
        Some(Value::Integer(1)) => Ok(table),
        _ => Err(invalid(
            file,
            Some("schema_version"),
            "`schema_version = 1` is required",
        )),
    }
}

/// The bytes and digest of a configuration file, `None` when there is none. A link, a special
/// file, a file that cannot be read and a dangling link on the way are errors.
pub(crate) fn read(path: &Path) -> Result<Option<(Vec<u8>, String)>, ConfigError> {
    let file = cell(&path.display().to_string());
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return Err(invalid(&file, None, "does not name a UTF-8 file"));
    };
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dangles = || dir.ancestors().any(|at| at.is_symlink() && !at.exists());
    match walk::read_bytes(dir, name) {
        Ok(read) => Ok(Some(read)),
        Err(e) if e.kind() == ErrorKind::NotFound && !dangles() => Ok(None),
        // The reader names its own limit, which is not the one that counts here.
        Err(e) if e.kind() == ErrorKind::FileTooLarge => Err(invalid(&file, None, TOO_LARGE)),
        Err(e) => {
            let code = match e.kind() {
                ErrorKind::InvalidInput => ErrorCode::ConfigInvalid,
                _ => ErrorCode::IoError,
            };
            let why = format!("cannot be read: {}", cell(&e.to_string()));
            Err(failure(code, &file, None, &why))
        }
    }
}

/// Parses the `bytes` that `source.digest` describes.
pub fn load_bytes(source: LayerSource, bytes: &[u8]) -> Result<LayerValues, ConfigError> {
    let file = match &source.path {
        Some(path) => cell(&path.display().to_string()),
        None => format!("the {} layer", source.layer.as_str()),
    };
    let settings = settings(&file, bytes).map_err(|e| e.of(source.layer))?;
    Ok(LayerValues { source, settings })
}

/// The keys that the file sets.
fn settings(file: &str, bytes: &[u8]) -> Result<BTreeMap<&'static str, Setting>, ConfigError> {
    let mut settings = BTreeMap::new();
    for (section, entries) in &parse_v1(file, bytes)? {
        let of_section = |key: &Key| key.name.split_once('.').map(|(s, _)| s) == Some(section);
        if !KEYS.iter().any(of_section) {
            return Err(invalid(file, Some(&shown(section)), "unknown key"));
        }
        let Value::Table(entries) = entries else {
            return Err(invalid(file, Some(section), "expects a table"));
        };
        for (leaf, value) in entries {
            let Some(key) = KEYS
                .iter()
                .find(|key| key.name.split_once('.') == Some((section.as_str(), leaf.as_str())))
            else {
                let dotted = format!("{section}.{}", shown(leaf));
                let why = match dotted.as_str() {
                    "integration.scope" => "is no key: the scope is chosen with the `--scope` flag",
                    _ => "unknown key",
                };
                return Err(invalid(file, Some(&dotted), why));
            };
            let setting = key
                .read(value)
                .map_err(|(code, why)| failure(code, file, Some(key.name), &why))?;
            settings.insert(key.name, setting);
        }
    }
    Ok(settings)
}

pub fn load_str(source: LayerSource, text: &str) -> Result<LayerValues, ConfigError> {
    load_bytes(source, text.as_bytes())
}

/// The layer of the file at `path`, read once. `None` when there is no file, except for a policy,
/// which was asked for by name.
pub fn load_file(layer: Layer, path: &Path) -> Result<Option<LayerValues>, ConfigError> {
    let Some((bytes, digest)) = read(path).map_err(|e| e.of(layer))? else {
        if layer == Layer::Policy {
            let file = cell(&path.display().to_string());
            return Err(invalid(&file, None, "the policy file does not exist").of(layer));
        }
        return Ok(None);
    };
    let source = LayerSource {
        layer,
        path: Some(path.to_owned()),
        digest: Some(digest),
    };
    load_bytes(source, &bytes).map(Some)
}

/// The effective configuration of `layers` over the built-in defaults, in the order of [`Layer`]
/// whatever the order of the slice.
pub fn resolve(layers: &[LayerValues]) -> Result<Effective, ConfigError> {
    let mut layers: Vec<&LayerValues> = layers.iter().collect();
    layers.sort_by_key(|layer| layer.source.layer);
    let entries = KEYS
        .iter()
        .map(|key| Ok((key.name, key.resolve(&layers)?)))
        .collect::<Result<_, ConfigError>>()?;
    Ok(Effective(entries))
}

/// The key of a capability, the value that switches it off and the one that switches it on.
fn switch(capability: Capability) -> (&'static str, Setting, &'static str) {
    match capability {
        Capability::Hooks => ("integration.hooks", Setting::Bool(false), "true"),
        Capability::Skills => ("integration.skills", Setting::Bool(false), "true"),
        Capability::Mcp => ("integration.mcp", Setting::Str("off"), "auto"),
        Capability::Commands => ("integration.native", Setting::Bool(false), "true"),
    }
}

/// The capabilities of an adapter that the configuration leaves on, in the adapter's order.
pub fn requested_capabilities(effective: &Effective, adapter: &[Capability]) -> Vec<Capability> {
    let on = |capability: &Capability| {
        let (key, off, _) = switch(*capability);
        effective.get(key).is_some_and(|entry| entry.value != off)
    };
    adapter.iter().copied().filter(on).collect()
}

/// For an adapter whose capabilities are all switched off: what did so, as a note says it, and
/// what to do to turn one on. `None` while one is on, and for an adapter that has none.
pub(super) fn switched_off(
    effective: &Effective,
    adapter: &[Capability],
) -> Option<(String, String)> {
    if adapter.is_empty() || !requested_capabilities(effective, adapter).is_empty() {
        return None;
    }
    let (mut causes, mut cures) = (Vec::new(), Vec::new());
    let (mut held, mut policy) = (Vec::new(), String::new());
    for &capability in adapter {
        let (key, off, on) = switch(capability);
        let entry = effective.get(key)?;
        // Every default is on, so a file switched it off.
        let file = entry.path.as_deref().unwrap_or(Path::new(""));
        let file = cell(&file.display().to_string());
        let layer = entry.origin.as_str();
        causes.push(format!("`{key}` is `{off}` in the {layer} layer ({file})"));
        match &entry.held_by {
            Some(path) => {
                held.push(format!("`{key}`"));
                policy = cell(&path.display().to_string());
            }
            None => cures.push(format!("`{key}` to `{on}` in {file}")),
        }
    }
    // A policy is not the reader's to edit: its owner decides.
    let cure = match cures.is_empty() {
        true => format!(
            "have the owner of the policy {policy} allow {}",
            held.join(" or ")
        ),
        false => format!("set {}", cures.join(" or ")),
    };
    Some((causes.join(" and "), cure))
}
