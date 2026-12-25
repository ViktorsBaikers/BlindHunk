//! The check that an edited file still parses in its format.

use super::block::{Region, markers, shown};
use super::registry::Format;
use crate::cli::{CliError, ErrorCode};
use serde::de::{
    DeserializeOwned, DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::ops::Range;
use std::{fmt, io, panic, thread};
use toml::de::{DeTable, DeValue};

/// The most levels of keys, tables and arrays that a TOML file may nest.
pub(crate) const MAX_DEPTH: usize = 80;
/// The parser limits a dotted key and the nesting of values to 80 each, not both together, and
/// drops what it has read by recursion: some 6,500 levels, under 1 KiB each in a debug build.
const PARSER_STACK: usize = 16 << 20;

/// Runs `work`, which parses TOML of any shape, on a stack that holds the parser's recursion.
pub(crate) fn on_parser_stack<T: Send>(work: impl FnOnce() -> T + Send) -> io::Result<T> {
    thread::scope(|scope| {
        let thread = thread::Builder::new().stack_size(PARSER_STACK);
        let worker = thread.spawn_scoped(scope, work)?;
        Ok(worker
            .join()
            .unwrap_or_else(|why| panic::resume_unwind(why)))
    })
}

/// Whether `text` holds more than [`MAX_DEPTH`] levels, which must then not be converted to
/// values: that recurses a few KiB deep per level. `false` for a file that does not parse, which
/// is never converted. For [`on_parser_stack`] only.
pub(crate) fn too_deep(text: &str) -> bool {
    let Ok(table) = DeTable::parse(text) else {
        return false;
    };
    let top = table.get_ref().values();
    let mut open: Vec<(usize, &DeValue<'_>)> = top.map(|v| (1, v.get_ref())).collect();
    while let Some((depth, value)) = open.pop() {
        if depth > MAX_DEPTH {
            return true;
        }
        match value {
            DeValue::Table(table) => {
                open.extend(table.values().map(|v| (depth + 1, v.get_ref())));
            }
            DeValue::Array(array) => {
                open.extend(array.into_iter().map(|v| (depth + 1, v.get_ref())));
            }
            DeValue::String(_)
            | DeValue::Integer(_)
            | DeValue::Float(_)
            | DeValue::Boolean(_)
            | DeValue::Datetime(_) => {}
        }
    }
    false
}

/// `toml::from_str` for a file of any shape: on the parser's stack, and one that nests past
/// [`MAX_DEPTH`] is never converted.
pub(crate) fn from_toml<T: DeserializeOwned + Send>(text: &str) -> Result<T, String> {
    on_parser_stack(|| {
        if too_deep(text) {
            return Err(format!(
                "nests more than {MAX_DEPTH} levels of keys, tables and arrays"
            ));
        }
        toml::from_str(text).map_err(|e| e.to_string())
    })
    .map_err(|e| format!("cannot be parsed: {e}"))?
}

fn invalid(message: impl Into<String>) -> CliError {
    CliError::new(ErrorCode::ConfigInvalid, message)
}

/// Refuses, as `config_invalid`, a file that does not parse or repeats a key, a table or a block
/// id. Nothing may be written before this passes.
pub fn check_would_be(bytes: &[u8], format: Format) -> Result<(), CliError> {
    match format {
        Format::Json => json_without_duplicates(bytes).map(drop),
        Format::Markdown => markers(bytes, format).map(drop).map_err(invalid),
        Format::Toml => {
            let regions = markers(bytes, format).map_err(invalid)?;
            on_parser_stack(|| check_toml(bytes, &regions)).map_err(|e| {
                CliError::new(ErrorCode::IoError, format!("cannot check the file: {e}"))
            })?
        }
    }
}

fn check_toml(bytes: &[u8], regions: &[Region]) -> Result<(), CliError> {
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("the file is not valid UTF-8"))?;
    let body = |region: &Region| &text[region.body.clone()];
    if too_deep(text) {
        return Err(invalid(format!(
            "the file nests more than {MAX_DEPTH} levels of keys, tables and arrays"
        )));
    }
    match toml::from_str::<toml::Table>(text) {
        // It parses, but a table header above a block moves the block's keys into that table.
        Ok(_) => {
            let unreadable = |_| invalid("the body of a BlindHunk block does not parse on its own");
            let whole = DeTable::parse(text).map_err(|e| parser_error(text, &e))?;
            regions.iter().try_for_each(|region| {
                let own = DeTable::parse(body(region)).map_err(unreadable)?;
                match misplaced(whole.get_ref(), own.get_ref(), body(region), &region.body) {
                    None => Ok(()),
                    Some(key) => Err(invalid(format!(
                        "`{}` is not where its BlindHunk block puts it: the block stands inside a table",
                        shown(&key)
                    ))),
                }
            })
        }
        Err(error) => {
            let outside = outside(text, regions);
            let key = DeTable::parse(&outside).ok().and_then(|have| {
                regions.iter().find_map(|region| {
                    let add = DeTable::parse(body(region)).ok()?;
                    let texts = (outside.as_str(), body(region));
                    shared_key(texts, have.get_ref(), add.get_ref())
                })
            });
            Err(match key {
                Some(key) => invalid(format!(
                    "`{}` is already defined outside the BlindHunk block",
                    shown(&key)
                )),
                None => parser_error(text, &error),
            })
        }
    }
}

/// The text without the marker lines and bodies.
fn outside(text: &str, regions: &[Region]) -> String {
    let mut out = String::new();
    let mut copied = 0;
    for region in regions {
        out.push_str(&text[copied..region.lines.start]);
        copied = region.lines.end;
    }
    out.push_str(&text[copied..]);
    out
}

/// The first key of a block's `body`, parsed from `text`, whose value at the same path of the
/// `whole` file is not the one written in `block`. A table that is not inline is descended into; a
/// list of tables written `[[` only has to be there.
fn misplaced(
    whole: &DeTable<'_>,
    body: &DeTable<'_>,
    text: &str,
    block: &Range<usize>,
) -> Option<String> {
    body.iter().find_map(|(key, value)| {
        let name = key.get_ref();
        let Some(at) = whole.get(name.as_ref()) else {
            return Some(name.to_string());
        };
        let written = &text[value.span()];
        match (at.get_ref(), value.get_ref()) {
            (DeValue::Table(at), DeValue::Table(table)) if !written.starts_with('{') => {
                misplaced(at, table, text, block).map(|inner| format!("{name}.{inner}"))
            }
            (DeValue::Array(_), DeValue::Array(items))
                if written.starts_with("[[") && items.iter().all(|v| v.get_ref().is_table()) =>
            {
                None
            }
            _ => (at.span().start != block.start + value.span().start).then(|| name.to_string()),
        }
    })
}

/// The dotted path of the first key that a block cannot add to the text outside it. `texts` are
/// what `have` and `add` were parsed from: a table with its own header spans `[`, a list of tables
/// `[[`, an inline table `{`, and a table that is only a parent spans its key.
fn shared_key(texts: (&str, &str), have: &DeTable<'_>, add: &DeTable<'_>) -> Option<String> {
    add.iter().find_map(|(key, new)| {
        let name = key.get_ref();
        let old = have.get(name.as_ref())?;
        let (written, adding) = (&texts.0[old.span()], &texts.1[new.span()]);
        match (old.get_ref(), new.get_ref()) {
            (DeValue::Table(old), DeValue::Table(new))
                if !written.starts_with('{') && !adding.starts_with('{') =>
            {
                match shared_key(texts, old, new) {
                    Some(inner) => Some(format!("{name}.{inner}")),
                    // The same table with two headers.
                    None => (written.starts_with('[') && adding.starts_with('['))
                        .then(|| name.to_string()),
                }
            }
            (DeValue::Array(old), DeValue::Array(new))
                if written.starts_with("[[")
                    && adding.starts_with("[[")
                    && old.iter().chain(new.iter()).all(|v| v.get_ref().is_table()) =>
            {
                None
            }
            _ => Some(name.to_string()),
        }
    })
}

/// The parser's message and line. Only a repeated key is quoted from the file; a message about a
/// value of a type TOML cannot hold quotes the value, so it is replaced.
fn parser_error(text: &str, error: &toml::de::Error) -> CliError {
    let span = error.span().unwrap_or_default();
    let line = 1 + text.as_bytes()[..span.start.min(text.len())]
        .iter()
        .filter(|&&b| b == b'\n')
        .count();
    let message = error.message();
    let key = match text.get(span) {
        Some(key) if message.contains("duplicate") => format!(" `{}`", shown(key)),
        _ => String::new(),
    };
    let message = if message.starts_with("invalid type") || message.starts_with("invalid value: ") {
        "a value is out of range"
    } else {
        message
    };
    invalid(format!("{}{key} at line {line}", shown(message)))
}

/// Parses JSON and refuses a key that any object holds twice; `serde_json` alone keeps the last.
pub fn json_without_duplicates(bytes: &[u8]) -> Result<Value, CliError> {
    let failed = |e: serde_json::Error| invalid(e.to_string());
    let mut json = serde_json::Deserializer::from_slice(bytes);
    Unique { path: "" }.deserialize(&mut json).map_err(failed)?;
    json.end().map_err(failed)?;
    serde_json::from_slice(bytes).map_err(failed)
}

struct Unique<'a> {
    path: &'a str,
}

impl<'de> DeserializeSeed<'de> for Unique<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Unique<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let path = format!("{}[]", self.path);
        while seq.next_element_seed(Unique { path: &path })?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut seen = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            // Cut here too: the path is copied for every value below a key.
            let dot = if self.path.is_empty() { "" } else { "." };
            let path: String = [self.path, dot, &key]
                .iter()
                .flat_map(|part| part.chars())
                .take(200)
                .collect();
            if !seen.insert(key) {
                return Err(A::Error::custom(format!(
                    "duplicate key `{}`",
                    shown(&path)
                )));
            }
            map.next_value_seed(Unique { path: &path })?;
        }
        Ok(())
    }
}
