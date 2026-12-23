//! The user-level `runners.toml` v1 loader. Nothing here reads a repository.

use std::path::{Path, PathBuf};

use blindhunk_runner::oci::images::is_pinned;
use blindhunk_runner::plan::{ImageRef, RunnerMapping};
use toml::{Table, Value};

use super::block::shown;
use super::config::{self, ConfigError};
use crate::render::cell;

const FIELDS: [&str; 5] = ["id", "program", "image", "deps", "remedy"];
const MAX_ID: usize = 64;

/// The mappings of `<config_dir>/runners.toml`, none when there is no such file.
pub fn load(config_dir: &Path) -> Result<Vec<RunnerMapping>, ConfigError> {
    let path = config_dir.join("runners.toml");
    let Some((bytes, _)) = config::read(&path)? else {
        return Ok(Vec::new());
    };
    let file = cell(&path.display().to_string());
    let mut table = config::parse_v1(&file, &bytes)?;
    let entries = table.remove("runner");
    if let Some(name) = table.keys().next() {
        return Err(config::invalid(&file, Some(&shown(name)), "unknown key"));
    }
    let not_tables = || config::invalid(&file, Some("runner"), "expects `[[runner]]` tables");
    let entries = match entries {
        None => Vec::new(),
        Some(Value::Array(entries)) => entries,
        Some(_) => return Err(not_tables()),
    };
    let mut mappings: Vec<RunnerMapping> = Vec::new();
    for (at, entry) in entries.iter().enumerate() {
        let entry = entry.as_table().ok_or_else(not_tables)?;
        let mapping = mapping(entry).map_err(|(field, why)| {
            let why = format!("entry {}: {why}", at + 1);
            config::invalid(&file, Some(&format!("runner.{field}")), &why)
        })?;
        if mappings.iter().any(|other| other.id == mapping.id) {
            let why = format!("entry {}: `{}` is already taken", at + 1, mapping.id);
            return Err(config::invalid(&file, Some("runner.id"), &why));
        }
        mappings.push(mapping);
    }
    Ok(mappings)
}

/// One `[[runner]]`, or the field that is wrong and why.
fn mapping(entry: &Table) -> Result<RunnerMapping, (String, &'static str)> {
    if let Some(name) = entry.keys().find(|name| !FIELDS.contains(&name.as_str())) {
        return Err((shown(name), "unknown key"));
    }
    let text = |field: &str| match entry.get(field) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err((field.to_owned(), "expects a string")),
    };
    let needed = |field: &str| text(field)?.ok_or((field.to_owned(), "is required"));
    let wrong = |field: &str, why| Err((field.to_owned(), why));
    let absolute = |path: &str| Path::new(path).is_absolute() && !path.contains('\0');

    let id = needed("id")?;
    let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    if id.is_empty() || id.len() > MAX_ID || !id.bytes().all(allowed) {
        return wrong("id", "expects 1 to 64 of `a-z`, `0-9` and `-`");
    }
    let program = needed("program")?;
    if !absolute(program) {
        return wrong("program", "expects an absolute path");
    }
    let image = text("image")?;
    if image.is_some_and(|image| !is_pinned(image)) {
        return wrong("image", "expects `name@sha256:<64 lowercase hex>`");
    }
    let deps = text("deps")?;
    if deps.is_some_and(|deps| !absolute(deps)) {
        return wrong("deps", "expects an absolute path");
    }
    let remedy = needed("remedy")?;
    if remedy.trim().is_empty() {
        return wrong("remedy", "expects a command");
    }
    Ok(RunnerMapping {
        id: id.to_owned(),
        program: program.to_owned(),
        image: image.map(|image| ImageRef(image.to_owned())),
        deps: deps.map(PathBuf::from),
        remedy: remedy.to_owned(),
    })
}
