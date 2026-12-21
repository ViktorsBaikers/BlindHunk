//! Added, modified and deleted paths between two sides. Rename, copy and type-change pairing
//! belongs to the fidelity work; a mode flip is a `modified` entry with differing modes.

use super::side::{Side, SideEntry};
use crate::classify::classify;
use crate::record::{Entry, EntryStatus, IncompleteEntry, IncompleteReason, Side as Which};
use crate::walk::Digested;
use std::collections::BTreeSet;

#[derive(Debug, Default)]
pub struct ChangeSet {
    pub entries: Vec<Entry>,
    pub ignored_paths: Vec<String>,
    pub incomplete: Vec<IncompleteEntry>,
}

/// Why the entry's bytes are not (fully) trusted: unread content, or a path that is not UTF-8.
fn reason(entry: Option<&SideEntry>) -> Option<IncompleteReason> {
    let entry = entry?;
    match &entry.content {
        Err(reason) => Some(*reason),
        Ok(_) if entry.non_utf8 => Some(IncompleteReason::NonUtf8Path),
        Ok(_) => None,
    }
}

/// Same path, same mode and provably the same bytes. Opaque content is the same only when both
/// sides name the same git object; with no oid on either side it is never reported unchanged.
fn unchanged(old: &SideEntry, new: &SideEntry) -> bool {
    old.mode == new.mode
        && match (&old.content, &new.content) {
            (Ok(a), Ok(b)) => a.digest == b.digest,
            _ => old.content == new.content && old.oid.is_some() && old.oid == new.oid,
        }
}

fn digested(entry: Option<&SideEntry>) -> Option<&Digested> {
    entry?.content.as_ref().ok()
}

/// Entries sorted by path; `incomplete` lists the opaque side of every changed path.
pub fn detect(base: &Side, head: &Side) -> ChangeSet {
    let paths: BTreeSet<&str> = base
        .iter()
        .chain(head.iter())
        .map(|e| e.path.as_str())
        .collect();
    let mut set = ChangeSet::default();
    for path in paths {
        let (old, new) = (base.get(path), head.get(path));
        let status = match (old, new) {
            (None, Some(_)) => EntryStatus::Added,
            (Some(_), None) => EntryStatus::Deleted,
            (Some(o), Some(n)) if !unchanged(o, n) => EntryStatus::Modified,
            _ => continue,
        };
        set.entries.push(Entry {
            path: path.to_owned(),
            old_path: None,
            status,
            class: classify(path),
            old_mode: old.map(|e| e.mode),
            new_mode: new.map(|e| e.mode),
            binary: digested(new).or(digested(old)).map(|d| d.binary),
            old_digest: digested(old).map(|d| d.digest.clone()),
            new_digest: digested(new).map(|d| d.digest.clone()),
            generated: false,
            incomplete: reason(new).or(reason(old)),
        });
        for (side, e) in [(Which::Base, old), (Which::Head, new)] {
            if let Some(reason) = reason(e) {
                set.incomplete.push(IncompleteEntry {
                    side,
                    path: path.to_owned(),
                    reason,
                });
            }
        }
    }
    set
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Mode;

    fn file(path: &str, mode: Mode, bytes: &str) -> SideEntry {
        let digest = crate::identity::file_digest(bytes.as_bytes());
        SideEntry {
            path: path.into(),
            mode,
            content: Ok(Digested {
                digest,
                binary: false,
            }),
            oid: None,
            non_utf8: false,
        }
    }

    /// An entry whose bytes are unknown; `oid` is the object it names, if any.
    fn opaque(path: &str, mode: Mode, reason: IncompleteReason, oid: Option<&str>) -> SideEntry {
        SideEntry {
            path: path.into(),
            mode,
            content: Err(reason),
            oid: oid.map(Into::into),
            non_utf8: false,
        }
    }

    fn one(entry: SideEntry) -> Side {
        Side::from_entries(vec![entry])
    }

    #[test]
    fn added_modified_deleted_and_mode_flips() {
        let base = Side::from_entries(vec![
            file("keep", Mode::File, "k"),
            file("edit", Mode::File, "1"),
            file("gone", Mode::File, "g"),
            file("flip", Mode::File, "f"),
        ]);
        let head = Side::from_entries(vec![
            file("keep", Mode::File, "k"),
            file("edit", Mode::File, "2"),
            file("new", Mode::File, "n"),
            file("flip", Mode::Executable, "f"),
        ]);
        let set = detect(&base, &head);
        let got: Vec<_> = set
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e.status))
            .collect();
        assert_eq!(
            got,
            [
                ("edit", EntryStatus::Modified),
                ("flip", EntryStatus::Modified),
                ("gone", EntryStatus::Deleted),
                ("new", EntryStatus::Added),
            ]
        );
        let flip = &set.entries[1];
        assert_eq!(
            (flip.old_mode, flip.new_mode),
            (Some(Mode::File), Some(Mode::Executable))
        );
        assert_eq!(flip.old_digest, flip.new_digest);
        assert!(set.incomplete.is_empty());
    }

    #[test]
    fn opaque_sides_are_reported_per_side() {
        let base = Side::from_entries(vec![file("c", Mode::File, "x")]);
        let head = one(opaque("c", Mode::File, IncompleteReason::Unmerged, None));
        let set = detect(&base, &head);
        assert_eq!(set.entries[0].incomplete, Some(IncompleteReason::Unmerged));
        assert_eq!(set.entries[0].new_digest, None);
        assert_eq!(set.incomplete.len(), 1);
        assert_eq!(set.incomplete[0].side, Which::Head);
    }

    #[test]
    fn gitlink_bump_is_modified() {
        let link = |oid| {
            one(opaque(
                "sub",
                Mode::Gitlink,
                IncompleteReason::Submodule,
                Some(oid),
            ))
        };
        let bumped = detect(&link("aaa"), &link("bbb"));
        assert_eq!(bumped.entries.len(), 1);
        assert_eq!(bumped.entries[0].status, EntryStatus::Modified);
        assert_eq!(
            bumped.entries[0].incomplete,
            Some(IncompleteReason::Submodule)
        );
        assert!(detect(&link("aaa"), &link("aaa")).entries.is_empty());
    }

    #[test]
    fn too_large_edit_is_modified() {
        let big = |oid: Option<&str>| {
            one(opaque(
                "big.bin",
                Mode::File,
                IncompleteReason::TooLarge,
                oid,
            ))
        };
        let edited = detect(&big(Some("aaa")), &big(Some("bbb")));
        assert_eq!(edited.entries[0].status, EntryStatus::Modified);
        assert!(
            detect(&big(Some("aaa")), &big(Some("aaa")))
                .entries
                .is_empty()
        );
        // The worktree side of a too_large file has no oid: never reported unchanged.
        let from_disk = detect(&big(Some("aaa")), &big(None));
        assert_eq!(from_disk.entries[0].status, EntryStatus::Modified);
        assert_eq!(
            from_disk.entries[0].incomplete,
            Some(IncompleteReason::TooLarge)
        );
        let neither = detect(&big(None), &big(None));
        assert_eq!(neither.entries[0].status, EntryStatus::Modified);
    }

    #[test]
    fn non_utf8_edit_is_modified_and_keeps_digests() {
        let raw = |bytes: &str| {
            let mut e = file("b\\xffd", Mode::File, bytes);
            e.non_utf8 = true;
            one(e)
        };
        let edited = detect(&raw("one"), &raw("two"));
        let e = &edited.entries[0];
        assert_eq!(e.status, EntryStatus::Modified);
        assert_eq!(
            e.old_digest.as_deref(),
            Some(crate::identity::file_digest(b"one").as_str())
        );
        assert_eq!(
            e.new_digest.as_deref(),
            Some(crate::identity::file_digest(b"two").as_str())
        );
        assert_eq!(e.incomplete, Some(IncompleteReason::NonUtf8Path));
        assert_eq!(edited.incomplete.len(), 2);
        assert!(detect(&raw("one"), &raw("one")).entries.is_empty());
    }
}
