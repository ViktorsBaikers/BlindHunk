//! The `hooks` domain: the hooks beside the managed blocks.

use std::collections::BTreeMap;
use std::path::Path;

use blindhunk_core::doctor::{DomainName, Fix, Item, Status};
use toml::de::{DeTable, DeValue};

use super::adapters::Journal;
use super::hosts::HostFile;
use super::repo::{rerun, shown_path};
use super::{Does, MAX_ITEMS, Remedies, cut, design, item, short};
use crate::setup::block::{self, Region};
use crate::setup::journal::same_file;
use crate::setup::parse;
use crate::setup::registry::{AdapterEntry, Format, Scope};

/// The line of every hook outside the regions that are `owned`, with its event when that is one of
/// `events`, and `None` when it cannot be read as a name.
fn foreign_hooks(
    bytes: &[u8],
    events: &[&'static str],
    owned: impl Fn(&Region) -> bool,
) -> Result<Vec<(u64, Option<&'static str>)>, String> {
    let mut ours = block::markers(bytes, Format::Toml)?;
    ours.retain(|region| owned(region));
    let text = std::str::from_utf8(bytes).map_err(|_| "the file is not UTF-8")?;
    // Looked up, not counted anew: a file may hold very many hooks and blocks.
    let ends: Vec<usize> = text.match_indices('\n').map(|(at, _)| at).collect();
    let line = |at: usize| 1 + ends.partition_point(|&end| end < at) as u64;
    let read = || {
        if parse::too_deep(text) {
            return Err("the file nests too deep".to_owned());
        }
        let file = DeTable::parse(text).map_err(|e| {
            let at = e.span().map_or(0, |span| span.start);
            format!("the file does not parse as TOML at line {}", line(at))
        })?;
        let not_a_list = || "`hooks` is not a list of hooks".to_owned();
        let hooks = match file.get_ref().get("hooks").map(|hooks| hooks.get_ref()) {
            None => return Ok(Vec::new()),
            Some(DeValue::Array(hooks)) => hooks,
            Some(_) => return Err(not_a_list()),
        };
        let mut found = Vec::new();
        for hook in hooks {
            let at = hook.span().start;
            let DeValue::Table(table) = hook.get_ref() else {
                return Err(not_a_list());
            };
            let before = ours.partition_point(|region| region.lines.start <= at);
            if ours[..before]
                .last()
                .is_some_and(|region| region.lines.contains(&at))
            {
                continue;
            }
            match table.get("event").map(|e| e.get_ref()) {
                Some(DeValue::String(event)) => {
                    if let Some(event) = events.iter().find(|one| **one == event) {
                        found.push((line(at), Some(*event)));
                    }
                }
                _ => found.push((line(at), None)),
            }
        }
        Ok(found)
    };
    parse::on_parser_stack(read).map_err(|e| short(&format!("cannot check the file: {e}")))?
}

pub(super) fn hooks(
    entries: &[AdapterEntry],
    files: &[HostFile],
    journals: &[(Scope, Journal); 2],
    fixes: &mut Vec<Fix>,
    remedies: &mut Remedies,
) -> Vec<Item> {
    let mut items = Vec::new();
    let mut seen: Vec<&Path> = Vec::new();
    for file in files.iter().filter(|file| file.format == Format::Toml) {
        let writers = entries
            .iter()
            .filter(|e| e.scopes.contains(&file.scope))
            .filter(|e| e.targets.iter().any(|t| t.path == file.rel));
        let events: Vec<&'static str> = writers
            .clone()
            .flat_map(|e| e.hook_events.iter().copied())
            .collect();
        // A project that is the home has one file in both scopes.
        if events.is_empty() || seen.contains(&file.path.as_path()) {
            continue;
        }
        seen.push(&file.path);
        let at = shown_path(&file.path);
        let found = match &file.read {
            Ok(None) => continue,
            Ok(Some(bytes)) => {
                // Ours is a body of the registry for this file, or one that the journal of
                // the scope records: a well-formed marker alone says nothing.
                let targets = writers.flat_map(|e| e.targets);
                let bodies: Vec<&str> = targets
                    .filter(|t| t.path == file.rel)
                    .flat_map(|t| t.blocks)
                    .map(|b| b.body)
                    .collect();
                let rows = journals.iter().filter(|(scope, _)| *scope == file.scope);
                let rows: Vec<&[u8]> = rows
                    .flat_map(|(_, journal)| &journal.net.committed)
                    .filter(|row| same_file(&row.path, &file.path))
                    .filter_map(|row| row.new_region.as_deref())
                    .collect();
                foreign_hooks(bytes, &events, |region| {
                    let body = std::str::from_utf8(&bytes[region.body.clone()]);
                    let known = |ours: &&str| body.is_ok_and(|b| b.lines().eq(ours.lines()));
                    let lines = &bytes[region.lines.clone()];
                    bodies.iter().any(known) || rows.iter().any(|new| new.ends_with(lines))
                })
            }
            .map_err(|why| {
                let remedy = rerun(format!("fix {at} as the detail says"));
                (why, remedy, Does::Change)
            }),
            Err(unread) => Err((unread.why.clone(), unread.remedy.clone(), unread.does)),
        };
        let found = match found {
            Ok(found) => found,
            Err((why, remedy, does)) => {
                let id = format!("hooks:{at}");
                remedies.push((DomainName::Hooks, id.clone(), does));
                items.push(Item {
                    id,
                    path: Some(at),
                    ..item(Status::Unverified, false, why, remedy)
                });
                continue;
            }
        };
        let mut lines: BTreeMap<u64, Vec<Option<&str>>> = BTreeMap::new();
        for (line, event) in found {
            lines.entry(line).or_default().push(event);
        }
        for (line, events) in lines {
            // One past the limit, so that `cut` says that there are more.
            if items.len() > MAX_ITEMS {
                break;
            }
            if events.contains(&None) {
                let why = "the event of a hook cannot be read as a name";
                let remedy = rerun(format!(
                    "write `event` of the hook at line {line} of {at} as one name, or remove that hook"
                ));
                items.push(Item {
                    id: format!("hooks:{at}:{line}"),
                    path: Some(at.clone()),
                    line: Some(line),
                    ..item(Status::Unverified, false, why, remedy)
                });
            }
            let events: Vec<&str> = events.into_iter().flatten().collect();
            if events.is_empty() {
                continue;
            }
            let id = format!("hook-conflict:{at}:{line}");
            // Only names of the registry, never the command.
            let events = events.join("`, `");
            let why = format!("a hook on `{events}` that is not BlindHunk's");
            let remedy = format!(
                "decide whether the hook at line {line} of {at} may run beside BlindHunk's on `{events}`; blindhunk never changes it"
            );
            if items.len() < MAX_ITEMS {
                let action = "resolve the conflicting hook".to_owned();
                fixes.push(design(id.clone(), at.clone(), action, remedy.clone()));
            }
            items.push(Item {
                id,
                path: Some(at.clone()),
                line: Some(line),
                ..item(Status::Incompatible, true, why, remedy)
            });
        }
    }
    cut(&mut items, "hooks");
    items
}
