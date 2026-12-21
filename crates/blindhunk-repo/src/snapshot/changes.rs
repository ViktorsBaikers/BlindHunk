//! Changes between two sides: added, modified, deleted and type-changed paths, then renames and
//! copies paired by exact content (`exact_content_v1`; no similarity, nothing normalized). A mode
//! flip within one kind (file/executable) is `modified` with differing modes.

use super::side::{Side, SideEntry};
use crate::classify::classify;
use crate::identity::file_digest;
use crate::record::{Entry, EntryStatus, IncompleteEntry, IncompleteReason, Mode, Side as Which};
use crate::walk::Digested;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

#[derive(Debug, Default)]
pub struct ChangeSet {
    pub entries: Vec<Entry>,
    pub ignored_paths: Vec<String>,
    pub incomplete: Vec<IncompleteEntry>,
}

/// Why the entry's bytes are not (fully) trusted: unread content, an LFS pointer (the pointer's
/// digest is kept, the object is not), or a path that is not UTF-8.
fn reason(side: &Side, entry: Option<&SideEntry>) -> Option<IncompleteReason> {
    let entry = entry?;
    match &entry.content {
        Err(reason) => Some(*reason),
        Ok(_) if side.is_lfs_pointer(&entry.path) => Some(IncompleteReason::LfsPointer),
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

/// Regular file, symlink or gitlink: a change between kinds is `type_changed`.
fn kind(mode: Mode) -> u8 {
    match mode {
        Mode::File | Mode::Executable => 0,
        Mode::Symlink => 1,
        Mode::Gitlink => 2,
    }
}

/// What a rename or copy pairs on: the kind and the digest of known, non-empty bytes at a UTF-8
/// path. Empty files are never paired (every empty file is every other one), and opaque content
/// has no digest to pair on.
fn pairing_key<'a>(entry: &'a SideEntry, empty: &str) -> Option<(u8, &'a str)> {
    let digest = &entry.content.as_ref().ok()?.digest;
    (!entry.non_utf8 && digest != empty).then_some((kind(entry.mode), digest.as_str()))
}

struct Change<'a> {
    path: &'a str,
    old: Option<&'a SideEntry>,
    new: Option<&'a SideEntry>,
    status: EntryStatus,
    /// The base entry a renamed or copied path came from.
    source: Option<&'a SideEntry>,
}

/// Entries sorted by path; `incomplete` lists the opaque side of every changed path.
pub fn detect(base: &Side, head: &Side) -> ChangeSet {
    let paths: BTreeSet<&str> = base
        .iter()
        .chain(head.iter())
        .map(|e| e.path.as_str())
        .collect();
    let empty = file_digest(b"");
    let mut changes = Vec::new();
    // Unchanged base files, first by path order, a copy can come from.
    let mut copy_sources: BTreeMap<(u8, &str), &SideEntry> = BTreeMap::new();
    for path in paths {
        let (old, new) = (base.get(path), head.get(path));
        let status = match (old, new) {
            (None, Some(_)) => EntryStatus::Added,
            (Some(_), None) => EntryStatus::Deleted,
            (Some(o), Some(n)) if kind(o.mode) != kind(n.mode) => EntryStatus::TypeChanged,
            (Some(o), Some(n)) if !unchanged(o, n) => EntryStatus::Modified,
            (Some(o), Some(_)) => {
                if let Some(key) = pairing_key(o, &empty) {
                    copy_sources.entry(key).or_insert(o);
                }
                continue;
            }
            (None, None) => continue,
        };
        changes.push(Change {
            path,
            old,
            new,
            status,
            source: None,
        });
    }

    // Deleted paths by content, in path order; an added path takes the first one left.
    let mut deleted: BTreeMap<(u8, &str), VecDeque<usize>> = BTreeMap::new();
    for (i, c) in changes.iter().enumerate() {
        if let (EntryStatus::Deleted, Some(old)) = (c.status, c.old)
            && let Some(key) = pairing_key(old, &empty)
        {
            deleted.entry(key).or_default().push_back(i);
        }
    }
    let mut paired_away = HashSet::new();
    for i in 0..changes.len() {
        let Some(new) = changes[i]
            .new
            .filter(|_| changes[i].status == EntryStatus::Added)
        else {
            continue;
        };
        let Some(key) = pairing_key(new, &empty) else {
            continue;
        };
        if let Some(from) = deleted.get_mut(&key).and_then(VecDeque::pop_front) {
            paired_away.insert(from);
            changes[i].status = EntryStatus::Renamed;
            changes[i].source = changes[from].old;
        } else if let Some(from) = copy_sources.get(&key) {
            changes[i].status = EntryStatus::Copied;
            changes[i].source = Some(from);
        }
    }

    let mut set = ChangeSet::default();
    for (i, c) in changes.into_iter().enumerate() {
        if paired_away.contains(&i) {
            continue;
        }
        let from = c.source.or(c.old);
        let generated = match c.new {
            Some(_) => head.is_generated(c.path),
            None => base.is_generated(c.path),
        };
        set.entries.push(Entry {
            path: c.path.to_owned(),
            old_path: c.source.map(|s| s.path.clone()),
            status: c.status,
            class: classify(c.path),
            old_mode: from.map(|e| e.mode),
            new_mode: c.new.map(|e| e.mode),
            binary: digested(c.new).or(digested(from)).map(|d| d.binary),
            old_digest: digested(from).map(|d| d.digest.clone()),
            new_digest: digested(c.new).map(|d| d.digest.clone()),
            generated,
            incomplete: reason(head, c.new).or(reason(base, from)),
        });
        // A copy's source is unchanged, so only the new path's opacity is news.
        let old_side = (c.status != EntryStatus::Copied).then_some(from).flatten();
        for (side, which, e) in [(base, Which::Base, old_side), (head, Which::Head, c.new)] {
            if let Some(entry) = e
                && let Some(reason) = reason(side, Some(entry))
            {
                set.incomplete.push(IncompleteEntry {
                    side: which,
                    path: entry.path.clone(),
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

    fn status_of(set: &ChangeSet, path: &str) -> EntryStatus {
        set.entries.iter().find(|e| e.path == path).unwrap().status
    }

    #[test]
    fn kind_changes_and_unpairable_content() {
        let base = Side::from_entries(vec![
            file("swap", Mode::File, "x"),
            file("link-gone", Mode::Symlink, "same"),
            opaque(
                "sub-old",
                Mode::Gitlink,
                IncompleteReason::Submodule,
                Some("a"),
            ),
            file("e-old", Mode::File, ""),
        ]);
        let head = Side::from_entries(vec![
            file("swap", Mode::Symlink, "x"),
            file("file-new", Mode::File, "same"),
            opaque(
                "sub-new",
                Mode::Gitlink,
                IncompleteReason::Submodule,
                Some("a"),
            ),
            file("e-new", Mode::File, ""),
        ]);
        let set = detect(&base, &head);
        assert_eq!(status_of(&set, "swap"), EntryStatus::TypeChanged);
        assert_eq!(
            status_of(&set, "file-new"),
            EntryStatus::Added,
            "a symlink is not a file"
        );
        assert_eq!(status_of(&set, "link-gone"), EntryStatus::Deleted);
        assert_eq!(
            status_of(&set, "sub-new"),
            EntryStatus::Added,
            "a gitlink has no digest"
        );
        assert_eq!(status_of(&set, "sub-old"), EntryStatus::Deleted);
        assert_eq!(status_of(&set, "e-new"), EntryStatus::Added);
        assert_eq!(status_of(&set, "e-old"), EntryStatus::Deleted);
        assert_eq!(set.entries.len(), 7);
    }

    #[test]
    fn lfs_pointer_digest_is_kept_and_flagged_per_side() {
        let marked = |e: SideEntry| Side::from_entries(vec![e]).with_marks(["p".to_owned()], []);
        let same = detect(
            &marked(file("p", Mode::File, "ptr")),
            &marked(file("p", Mode::File, "ptr")),
        );
        assert!(
            same.entries.is_empty(),
            "an unchanged pointer is not a change"
        );
        let edited = detect(
            &marked(file("p", Mode::File, "ptr1")),
            &marked(file("p", Mode::File, "ptr2")),
        );
        assert_eq!(edited.entries[0].status, EntryStatus::Modified);
        assert_eq!(
            edited.entries[0].incomplete,
            Some(IncompleteReason::LfsPointer)
        );
        assert!(edited.entries[0].old_digest.is_some() && edited.entries[0].new_digest.is_some());
        assert_eq!(edited.incomplete.len(), 2);
        let plain = detect(
            &Side::from_entries(vec![file("p", Mode::File, "ptr1")]),
            &marked(file("p", Mode::File, "ptr2")),
        );
        assert_eq!(plain.incomplete.len(), 1, "only the marked side is opaque");
    }

    #[test]
    fn renames_pair_in_path_order_and_copies_need_unchanged_sources() {
        let base = Side::from_entries(vec![
            file("a", Mode::File, "twin"),
            file("b", Mode::File, "twin"),
            file("src", Mode::File, "orig"),
            file("old", Mode::File, "moved"),
        ]);
        let head = Side::from_entries(vec![
            file("m1", Mode::File, "twin"),
            file("m2", Mode::File, "twin"),
            file("m3", Mode::File, "twin"),
            file("src", Mode::File, "orig"),
            file("dup", Mode::File, "orig"),
            file("new", Mode::Executable, "moved"),
        ]);
        let set = detect(&base, &head);
        let from = |p: &str| {
            let e = set.entries.iter().find(|e| e.path == p).unwrap();
            (e.status, e.old_path.clone())
        };
        assert_eq!(from("m1"), (EntryStatus::Renamed, Some("a".into())));
        assert_eq!(from("m2"), (EntryStatus::Renamed, Some("b".into())));
        assert_eq!(from("m3"), (EntryStatus::Added, None));
        assert_eq!(from("dup"), (EntryStatus::Copied, Some("src".into())));
        assert_eq!(from("new"), (EntryStatus::Renamed, Some("old".into())));
        let new = set.entries.iter().find(|e| e.path == "new").unwrap();
        assert_eq!(
            (new.old_mode, new.new_mode),
            (Some(Mode::File), Some(Mode::Executable))
        );
    }
}
