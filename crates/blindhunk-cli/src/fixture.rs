use std::cell::Cell;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use blindhunk_core::report::{ContractDigest, Digest, IdentityKind, Inputs, RuntimeKind};
use blindhunk_repo::identity;
use serde::Deserialize;
use serde_json::Value;

use crate::setup::parse::from_toml;

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded.rs"));
}

pub const PRODUCTIONS: [&str; 3] = ["base", "candidate", "corrected"];
pub const SUITES: [&str; 3] = ["old", "candidate", "restored"];
const STANDARD: &str = "standard";
const ROOT: &str = "fixtures/retry";
/// Prefix of `Source.path` for files read from a directory source.
const DIR_PREFIX: &str = "fixture-dir/";
const MAX_FILE_BYTES: u64 = 1 << 20;
/// Cap on every manifest- or file-supplied list that drives evaluation work (and on tree entries).
pub const MAX_ENTRIES: usize = 256;
/// Total bytes a directory source may hold or read: 8 MiB.
const MAX_TOTAL_BYTES: u64 = 8 << 20;

/// Directories (relative to `fixtures/retry`, `""` is the root) the build script watches.
pub fn watched_dirs() -> &'static [&'static str] {
    embedded::WATCHED
}

pub fn embedded() -> &'static [(&'static str, &'static [u8])] {
    embedded::FILES
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixtureErrorKind {
    Invalid,
    /// The requested `--variant` is not declared by the manifest.
    UnknownVariant,
}

#[derive(Debug)]
pub struct FixtureError {
    pub kind: FixtureErrorKind,
    pub message: String,
}

impl FixtureError {
    pub fn new(message: String) -> Self {
        Self {
            kind: FixtureErrorKind::Invalid,
            message,
        }
    }
}

impl fmt::Display for FixtureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FixtureError {}

fn err<T>(msg: impl fmt::Display) -> Result<T, FixtureError> {
    Err(FixtureError::new(msg.to_string()))
}

pub enum FixtureSource {
    Embedded,
    /// A canonical, guarded tree on disk; build it with `FixtureSource::directory`.
    Directory(DirectoryRoot),
}

/// A canonical UTF-8 root plus the bytes still readable from it; only `directory()` builds one.
pub struct DirectoryRoot {
    path: PathBuf,
    text: String,
    remaining: Cell<u64>,
}

fn scan(dir: &Path, entries: &mut usize, bytes: &mut u64) -> Result<(), FixtureError> {
    let listing =
        fs::read_dir(dir).or_else(|e| err(format!("cannot list fixture directory: {e}")))?;
    for entry in listing {
        let path = entry
            .or_else(|e| err(format!("cannot list fixture directory: {e}")))?
            .path();
        let meta = fs::symlink_metadata(&path)
            .or_else(|e| err(format!("cannot inspect fixture entry: {e}")))?;
        *entries += 1;
        if *entries > MAX_ENTRIES {
            return err(format!("fixture tree has more than {MAX_ENTRIES} entries"));
        }
        let kind = meta.file_type();
        let shown = path.file_name().unwrap_or_default().to_string_lossy();
        if kind.is_symlink() {
            return err(format!("fixture entry `{shown}` is a symlink"));
        } else if kind.is_dir() {
            scan(&path, entries, bytes)?;
        } else if !kind.is_file() {
            return err(format!("fixture entry `{shown}` is not a regular file"));
        } else if meta.len() > MAX_FILE_BYTES {
            return err(format!("fixture file `{shown}` is larger than 1 MiB"));
        } else {
            *bytes += meta.len();
            if *bytes > MAX_TOTAL_BYTES {
                return err("fixture tree totals more than 8 MiB");
            }
        }
    }
    Ok(())
}

impl FixtureSource {
    /// Canonicalizes `path` and refuses a non-UTF-8 root and a tree holding symlinks, special
    /// files, files over 1 MiB, more than 256 entries or more than 8 MiB in total. The tree is
    /// only ever read.
    pub fn directory(path: &Path) -> Result<Self, FixtureError> {
        let root = fs::canonicalize(path)
            .or_else(|e| err(format!("fixture directory `{}`: {e}", path.display())))?;
        if !root.is_dir() {
            return err(format!(
                "fixture directory `{}` is not a directory",
                path.display()
            ));
        }
        let Some(text) = root.to_str().map(str::to_owned) else {
            return err("fixture directory path is not UTF-8");
        };
        scan(&root, &mut 0, &mut 0)?;
        Ok(Self::Directory(DirectoryRoot {
            path: root,
            text,
            remaining: Cell::new(MAX_TOTAL_BYTES),
        }))
    }

    /// The canonical root of a directory source.
    pub fn root_path(&self) -> Option<&Path> {
        match self {
            Self::Embedded => None,
            Self::Directory(root) => Some(&root.path),
        }
    }

    /// Arguments that make a reproduction command select this same source.
    pub fn reproduce_args(&self) -> Vec<String> {
        match self {
            Self::Embedded => Vec::new(),
            Self::Directory(root) => vec!["--fixture-dir".into(), root.text.clone()],
        }
    }

    fn read(&self, dir: &str, rel: &str) -> Result<Source, FixtureError> {
        match self {
            Self::Embedded => {
                let key = format!("{dir}/{rel}");
                let Some((_, bytes)) = embedded().iter().find(|(k, _)| *k == key) else {
                    return err(format!("fixture file {ROOT}/{key} is missing"));
                };
                match std::str::from_utf8(bytes) {
                    Ok(text) => Ok(Source {
                        name: String::new(),
                        path: format!("{ROOT}/{key}"),
                        text: text.to_owned(),
                    }),
                    Err(_) => err(format!("fixture file {ROOT}/{key} is not UTF-8")),
                }
            }
            Self::Directory(root) => read_guarded(root, rel),
        }
    }
}

fn open_no_follow(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options.open(path)
}

#[cfg(unix)]
fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

#[cfg(not(unix))]
fn same_file(_: &fs::Metadata, _: &fs::Metadata) -> bool {
    true
}

/// Reads `rel` below the root, refusing absolute or `..` paths, symlinks, special files, oversize
/// files and any read past the total byte budget.
fn read_guarded(root: &DirectoryRoot, rel: &str) -> Result<Source, FixtureError> {
    let rel_path = Path::new(rel);
    if rel.is_empty()
        || rel_path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return err(format!(
            "fixture path `{rel}` must be relative and stay inside the fixture directory"
        ));
    }
    let mut path = root.path.clone();
    let mut checked = None;
    for part in rel_path.components() {
        path.push(part);
        let m = fs::symlink_metadata(&path)
            .or_else(|e| err(format!("cannot read fixture file `{rel}`: {e}")))?;
        if m.file_type().is_symlink() {
            return err(format!("fixture path `{rel}` passes through a symlink"));
        }
        checked = Some(m);
    }
    let not_regular = || err(format!("fixture path `{rel}` is not a regular file"));
    let Some(checked) = checked.filter(fs::Metadata::is_file) else {
        return not_regular();
    };
    let file =
        open_no_follow(&path).or_else(|e| err(format!("cannot read fixture file `{rel}`: {e}")))?;
    let opened = file
        .metadata()
        .or_else(|e| err(format!("cannot read fixture file `{rel}`: {e}")))?;
    if !opened.is_file() || !same_file(&checked, &opened) {
        return not_regular();
    }
    if opened.len() > MAX_FILE_BYTES {
        return err(format!("fixture file `{rel}` is larger than 1 MiB"));
    }
    let allowed = MAX_FILE_BYTES.min(root.remaining.get());
    let mut bytes = Vec::new();
    file.take(allowed + 1)
        .read_to_end(&mut bytes)
        .or_else(|e| err(format!("cannot read fixture file `{rel}`: {e}")))?;
    if bytes.len() as u64 > allowed {
        return err(format!(
            "fixture file `{rel}` exceeds the 1 MiB file or 8 MiB total read limit"
        ));
    }
    root.remaining
        .set(root.remaining.get() - bytes.len() as u64);
    match String::from_utf8(bytes) {
        Ok(text) => Ok(Source {
            name: String::new(),
            path: format!("{DIR_PREFIX}{rel}"),
            text,
        }),
        Err(_) => err(format!("fixture file `{rel}` is not UTF-8")),
    }
}

#[derive(Clone, Debug)]
pub struct Source {
    pub name: String,
    pub path: String,
    pub text: String,
}

impl Source {
    pub fn digest(&self) -> Digest {
        Digest {
            path: self.path.clone(),
            blake3: identity::file_digest(self.text.as_bytes()),
        }
    }

    /// The path below a directory source's root that was read; `None` for an embedded file.
    pub fn rel(&self) -> Option<&str> {
        self.path.strip_prefix(DIR_PREFIX)
    }

    fn named(mut self, name: &str) -> Self {
        self.name = name.to_owned();
        self
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Case {
    pub case_id: String,
    pub args: Vec<Value>,
    pub expect: Value,
}

#[derive(Clone, Debug)]
pub struct Contract {
    pub id: String,
    pub text: String,
    pub cases: Vec<Case>,
    pub file: Source,
}

#[derive(Clone, Debug)]
pub struct Requirements {
    pub id: String,
    pub quote: String,
    pub cases: Vec<Case>,
    pub file: Source,
}

#[derive(Clone, Debug)]
pub struct Fixture {
    pub runtime: RuntimeKind,
    pub variant: String,
    /// `standard` plus every variant the manifest declares.
    pub variants: Vec<String>,
    /// Arguments that make a reproduction command select the source this fixture came from.
    pub reproduce_args: Vec<String>,
    pub function: String,
    pub source_path: String,
    pub suite_path: String,
    pub input_domain: String,
    /// Probe inputs followed by oracle case arguments not already listed.
    pub probe_args: Vec<Vec<Value>>,
    pub productions: Vec<Source>,
    pub suites: Vec<Source>,
    pub contracts: Vec<Contract>,
    pub requirements: Requirements,
    /// The manifest this fixture was read from.
    pub manifest: Source,
}

impl Fixture {
    pub fn production(&self, name: &str) -> &Source {
        self.productions
            .iter()
            .find(|s| s.name == name)
            .expect("known production")
    }

    pub fn suite(&self, name: &str) -> &Source {
        self.suites
            .iter()
            .find(|s| s.name == name)
            .expect("known suite")
    }

    pub fn inputs(&self, identity: IdentityKind) -> Inputs {
        Inputs {
            identity,
            base_production: self.production("base").digest(),
            candidate_production: self.production("candidate").digest(),
            corrected_production: self.production("corrected").digest(),
            old_suite: self.suite("old").digest(),
            candidate_suite: self.suite("candidate").digest(),
            restored_suite: self.suite("restored").digest(),
            contracts: self
                .contracts
                .iter()
                .map(|c| {
                    let d = c.file.digest();
                    ContractDigest {
                        id: c.id.clone(),
                        path: d.path,
                        blake3: d.blake3,
                    }
                })
                .collect(),
            requirements: self.requirements.file.digest(),
        }
    }
}

#[derive(Deserialize)]
struct Manifest {
    function: String,
    source_path: String,
    suite_path: String,
    input_domain: String,
    probe_inputs: Vec<String>,
    contracts: Vec<String>,
    #[serde(default)]
    variants: BTreeMap<String, VariantSpec>,
}

#[derive(Deserialize)]
struct VariantSpec {
    candidate: Option<String>,
    contracts: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct ContractFile {
    id: String,
    text: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct RequirementsFile {
    id: String,
    quote: String,
    cases: Vec<Case>,
}

fn parse<T: serde::de::DeserializeOwned + Send>(file: &Source) -> Result<T, FixtureError> {
    from_toml(&file.text).or_else(|e| err(format!("{}: {e}", file.path)))
}

fn dir_name(runtime: RuntimeKind) -> &'static str {
    match runtime {
        RuntimeKind::NativeBuiltin => "native",
        RuntimeKind::PythonPytest => "python",
        RuntimeKind::TypescriptVitest => "typescript",
    }
}

fn file_name(path: &str) -> Result<&str, FixtureError> {
    match Path::new(path).file_name().and_then(|n| n.to_str()) {
        Some(name) => Ok(name),
        None => err(format!("fixture path `{path}` has no file name")),
    }
}

/// `standard` first, then the manifest's variants in key order.
fn variant_names(variants: &BTreeMap<String, VariantSpec>) -> Vec<String> {
    std::iter::once(STANDARD)
        .chain(
            variants
                .keys()
                .map(String::as_str)
                .filter(|v| *v != STANDARD),
        )
        .map(str::to_owned)
        .collect()
}

/// The expectation file, kept out of `Fixture` so only `expect::compare` ever sees it.
pub fn load_expected(runtime: RuntimeKind, source: &FixtureSource) -> Result<Source, FixtureError> {
    Ok(source
        .read(dir_name(runtime), "expected.toml")?
        .named("expected"))
}

pub fn load(
    runtime: RuntimeKind,
    variant: &str,
    source: &FixtureSource,
) -> Result<Fixture, FixtureError> {
    let dir = dir_name(runtime);
    let manifest_file = source.read(dir, "fixture.toml")?;
    let manifest: Manifest = parse(&manifest_file)?;
    let spec = match (variant, manifest.variants.get(variant)) {
        (STANDARD, _) => None,
        (_, Some(spec)) => Some(spec),
        _ => {
            return Err(FixtureError {
                kind: FixtureErrorKind::UnknownVariant,
                message: format!(
                    "unknown variant `{variant}`; accepted: {}",
                    variant_names(&manifest.variants).join(", ")
                ),
            });
        }
    };

    let (prod_file, suite_file) = (
        file_name(&manifest.source_path)?,
        file_name(&manifest.suite_path)?,
    );
    let mut productions = Vec::new();
    for name in PRODUCTIONS {
        let overlay = spec
            .and_then(|s| s.candidate.as_deref())
            .filter(|_| name == "candidate");
        let rel = overlay.map_or_else(|| format!("production/{name}/{prod_file}"), str::to_owned);
        productions.push(source.read(dir, &rel)?.named(name));
    }
    let mut suites = Vec::new();
    for name in SUITES {
        suites.push(
            source
                .read(dir, &format!("suites/{name}/{suite_file}"))?
                .named(name),
        );
    }

    let contract_paths = spec
        .and_then(|s| s.contracts.as_ref())
        .unwrap_or(&manifest.contracts);
    if contract_paths.len() > MAX_ENTRIES {
        return err(format!(
            "{}: more than {MAX_ENTRIES} contracts",
            manifest_file.path
        ));
    }
    let mut contracts: Vec<Contract> = Vec::new();
    let mut seen = Vec::new();
    for rel in contract_paths {
        let normal: PathBuf = Path::new(rel).components().collect();
        if seen.contains(&normal) {
            return err(format!(
                "{}: duplicate contract path `{rel}`",
                manifest_file.path
            ));
        }
        seen.push(normal);
        let file = source.read(dir, rel)?;
        let parsed: ContractFile = parse(&file)?;
        if contracts.iter().any(|c| c.id == parsed.id) {
            return err(format!(
                "{}: duplicate contract id `{}`",
                file.path, parsed.id
            ));
        }
        contracts.push(Contract {
            id: parsed.id,
            text: parsed.text,
            cases: parsed.cases,
            file,
        });
    }
    let req_file = source.read(dir, "requirements.toml")?;
    let req: RequirementsFile = parse(&req_file)?;
    let case_lists = contracts
        .iter()
        .map(|c| (&c.file.path, c.cases.len()))
        .chain([(&req_file.path, req.cases.len())]);
    for (path, count) in case_lists {
        if count > MAX_ENTRIES {
            return err(format!("{path}: more than {MAX_ENTRIES} cases"));
        }
    }
    let requirements = Requirements {
        id: req.id,
        quote: req.quote,
        cases: req.cases,
        file: req_file,
    };

    if manifest.probe_inputs.len() > MAX_ENTRIES {
        return err(format!(
            "{}: more than {MAX_ENTRIES} probe inputs",
            manifest_file.path
        ));
    }
    let mut probe_args: Vec<Vec<Value>> = Vec::new();
    for text in &manifest.probe_inputs {
        match serde_json::from_str(text) {
            Ok(v) => {
                let args = vec![v];
                if !probe_args.contains(&args) {
                    probe_args.push(args);
                }
            }
            Err(e) => return err(format!("{}: probe input `{text}`: {e}", manifest_file.path)),
        }
    }
    let oracle = contracts
        .iter()
        .flat_map(|c| &c.cases)
        .chain(&requirements.cases);
    for case in oracle {
        if !probe_args.contains(&case.args) {
            probe_args.push(case.args.clone());
            if probe_args.len() > MAX_ENTRIES {
                return err(format!(
                    "{}: more than {MAX_ENTRIES} probe inputs once oracle case arguments are added",
                    manifest_file.path
                ));
            }
        }
    }
    let variants = variant_names(&manifest.variants);
    Ok(Fixture {
        runtime,
        variant: variant.to_owned(),
        variants,
        reproduce_args: source.reproduce_args(),
        function: manifest.function,
        source_path: manifest.source_path,
        suite_path: manifest.suite_path,
        input_domain: manifest.input_domain,
        probe_args,
        productions,
        suites,
        contracts,
        requirements,
        manifest: manifest_file,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_budget_is_enforced_across_reads() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("a.txt"), "12345").unwrap();
        let Ok(FixtureSource::Directory(root)) = FixtureSource::directory(tmp.path()) else {
            panic!("directory source");
        };
        root.remaining.set(8);
        assert_eq!(read_guarded(&root, "a.txt").unwrap().text, "12345");
        assert_eq!(root.remaining.get(), 3);
        let e = read_guarded(&root, "a.txt").unwrap_err();
        assert!(e.message.contains("8 MiB total read limit"), "{e}");
    }
}
