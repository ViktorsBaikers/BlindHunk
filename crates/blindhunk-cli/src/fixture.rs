use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use blindhunk_core::report::{ContractDigest, Digest, IdentityKind, Inputs, RuntimeKind};
use serde::Deserialize;
use serde_json::Value;

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded.rs"));
}

pub const PRODUCTIONS: [&str; 3] = ["base", "candidate", "corrected"];
pub const SUITES: [&str; 3] = ["old", "candidate", "restored"];
const STANDARD: &str = "standard";
const ROOT: &str = "fixtures/retry";

pub fn embedded() -> &'static [(&'static str, &'static [u8])] {
    embedded::FILES
}

#[derive(Debug)]
pub struct FixtureError(pub String);

impl fmt::Display for FixtureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FixtureError {}

fn err<T>(msg: impl fmt::Display) -> Result<T, FixtureError> {
    Err(FixtureError(msg.to_string()))
}

pub enum FixtureSource {
    Embedded,
}

impl FixtureSource {
    /// Arguments that make a reproduction command select this same source.
    pub fn reproduce_args(&self) -> Vec<String> {
        match self {
            Self::Embedded => Vec::new(),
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
        }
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
            blake3: blake3::hash(self.text.as_bytes()).to_hex().to_string(),
        }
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

    pub fn inputs(&self) -> Inputs {
        Inputs {
            identity: IdentityKind::ProvisionalBlake3,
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

fn parse<T: serde::de::DeserializeOwned>(file: &Source) -> Result<T, FixtureError> {
    toml::from_str(&file.text).or_else(|e| err(format!("{}: {e}", file.path)))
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
        _ => return err(format!("unknown variant `{variant}`")),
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
    let mut contracts = Vec::new();
    for rel in contract_paths {
        let file = source.read(dir, rel)?;
        let parsed: ContractFile = parse(&file)?;
        contracts.push(Contract {
            id: parsed.id,
            text: parsed.text,
            cases: parsed.cases,
            file,
        });
    }
    let req_file = source.read(dir, "requirements.toml")?;
    let req: RequirementsFile = parse(&req_file)?;
    let requirements = Requirements {
        id: req.id,
        quote: req.quote,
        cases: req.cases,
        file: req_file,
    };

    let mut probe_args = Vec::new();
    for text in &manifest.probe_inputs {
        match serde_json::from_str(text) {
            Ok(v) => probe_args.push(vec![v]),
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
        }
    }

    Ok(Fixture {
        runtime,
        variant: variant.to_owned(),
        function: manifest.function,
        source_path: manifest.source_path,
        suite_path: manifest.suite_path,
        input_domain: manifest.input_domain,
        probe_args,
        productions,
        suites,
        contracts,
        requirements,
    })
}
