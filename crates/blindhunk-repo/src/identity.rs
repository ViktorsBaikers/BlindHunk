use crate::classify::{Class, classify};
use crate::record::{ClassIdentities, IncompleteReason, Mode};
use std::collections::BTreeMap;
use std::path::Path;

pub enum Content<'a> {
    Digest(&'a str),
    /// The reason and, when Git named one, the object id: a different object is a different input.
    Incomplete(IncompleteReason, Option<&'a str>),
}

pub struct FileEntry<'a> {
    pub path: &'a str,
    pub mode: Mode,
    pub content: Content<'a>,
}

/// BLAKE3 hex of the raw bytes; never normalized.
pub fn file_digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// One identity per class (all nine present); files are sorted by path bytes per class.
pub fn class_identities(files: &[FileEntry<'_>]) -> ClassIdentities {
    let mut by_class: BTreeMap<Class, Vec<&FileEntry<'_>>> = BTreeMap::new();
    for file in files {
        by_class.entry(classify(file.path)).or_default().push(file);
    }
    let identities = Class::ALL.into_iter().map(|class| {
        let mut hasher = blake3::Hasher::new();
        hasher.update(format!("blindhunk.class.v1\0{}\0", class.as_str()).as_bytes());
        let mut members = by_class.remove(&class).unwrap_or_default();
        members.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
        for file in members {
            let content = match file.content {
                Content::Digest(d) => {
                    debug_assert!(
                        d.len() == 64 && d.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                        "digest must be 64 lowercase hex: {d}"
                    );
                    d.to_string()
                }
                Content::Incomplete(r, None) => format!("incomplete:{}", r.as_str()),
                Content::Incomplete(r, Some(oid)) => format!("incomplete:{}:{oid}", r.as_str()),
            };
            hasher.update(format!("{}\0{}\0{content}\n", file.path, file.mode.as_str()).as_bytes());
        }
        (class, hasher.finalize().to_hex().to_string())
    });
    ClassIdentities(identities.collect())
}

fn path_id(prefix: &str, path: &Path) -> String {
    let hex = blake3::hash(path.as_os_str().as_encoded_bytes()).to_hex();
    format!("{prefix}{}", &hex[..16])
}

/// `BH-ROOT-` + 16 hex of BLAKE3 over the canonical Git common dir (or directory root) path bytes.
pub fn root_id(canonical_root: &Path) -> String {
    path_id("BH-ROOT-", canonical_root)
}

/// `BH-WT-` + 16 hex of BLAKE3 over the canonical worktree top-level path bytes.
pub fn worktree_id(canonical_toplevel: &Path) -> String {
    path_id("BH-WT-", canonical_toplevel)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(bytes: &[u8]) -> String {
        blake3::hash(bytes).to_hex().to_string()
    }

    fn file<'a>(path: &'a str, mode: Mode, d: &'a str) -> FileEntry<'a> {
        FileEntry {
            path,
            mode,
            content: Content::Digest(d),
        }
    }

    #[test]
    fn class_identity_covers_path_mode_digest() {
        let (d1, d2) = (digest(b"one"), digest(b"two"));
        let id = class_identities(&[
            file("src/a.rs", Mode::File, &d1),
            file("src/b.rs", Mode::File, &d2),
            file("tests/t.rs", Mode::File, &d1),
        ]);
        assert_eq!(id.0.len(), 9);
        assert!(id.0.values().all(|v| v.len() == 64));

        let variants = [
            ("path", file("src/c.rs", Mode::File, &d1)),
            ("mode", file("src/a.rs", Mode::Executable, &d1)),
            ("digest", file("src/a.rs", Mode::File, &d2)),
        ];
        for (what, changed) in variants {
            let next = class_identities(&[
                changed,
                file("src/b.rs", Mode::File, &d2),
                file("tests/t.rs", Mode::File, &d1),
            ]);
            assert_ne!(next.0[&Class::Source], id.0[&Class::Source], "{what}");
            for c in Class::ALL.into_iter().filter(|c| *c != Class::Source) {
                assert_eq!(next.0[&c], id.0[&c], "{what} leaked into {c:?}");
            }
        }

        let reordered = class_identities(&[
            file("src/b.rs", Mode::File, &d2),
            file("tests/t.rs", Mode::File, &d1),
            file("src/a.rs", Mode::File, &d1),
        ]);
        assert_eq!(reordered, id);

        let inc = class_identities(&[
            FileEntry {
                path: "src/a.rs",
                mode: Mode::File,
                content: Content::Incomplete(IncompleteReason::TooLarge, None),
            },
            file("src/b.rs", Mode::File, &d2),
            file("tests/t.rs", Mode::File, &d1),
        ]);
        assert_ne!(inc.0[&Class::Source], id.0[&Class::Source]);

        let oid_a = "a".repeat(40);
        let with_oid = |oid: &str| {
            class_identities(&[FileEntry {
                path: "src/a.rs",
                mode: Mode::File,
                content: Content::Incomplete(IncompleteReason::TooLarge, Some(oid)),
            }])
        };
        assert_ne!(
            with_oid(&oid_a).0[&Class::Source],
            with_oid(&"b".repeat(40)).0[&Class::Source]
        );
        let mut want = blake3::Hasher::new();
        want.update(b"blindhunk.class.v1\0source\0");
        want.update(format!("src/a.rs\x00100644\0incomplete:too_large:{oid_a}\n").as_bytes());
        assert_eq!(
            with_oid(&oid_a).0[&Class::Source],
            want.finalize().to_hex().to_string()
        );

        let hex = |h: blake3::Hasher| h.finalize().to_hex().to_string();
        let mut want = blake3::Hasher::new();
        want.update(b"blindhunk.class.v1\0source\0");
        want.update(format!("src/a.rs\x00100644\0{d1}\nsrc/b.rs\x00100644\0{d2}\n").as_bytes());
        assert_eq!(id.0[&Class::Source], hex(want));
        let mut empty = blake3::Hasher::new();
        empty.update(b"blindhunk.class.v1\0docs\0");
        assert_eq!(id.0[&Class::Docs], hex(empty));
        let mut want = blake3::Hasher::new();
        want.update(b"blindhunk.class.v1\0source\0src/a.rs\x00100644\0incomplete:too_large\n");
        want.update(format!("src/b.rs\x00100644\0{d2}\n").as_bytes());
        assert_eq!(inc.0[&Class::Source], hex(want));
    }

    #[test]
    fn root_and_worktree_id_format() {
        let is_hex16 =
            |s: &str| s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        let p = Path::new("/home/u/repo/.git");
        let r = root_id(p);
        let w = worktree_id(Path::new("/home/u/repo"));
        assert!(r.starts_with("BH-ROOT-") && is_hex16(&r[8..]), "{r}");
        assert!(w.starts_with("BH-WT-") && is_hex16(&w[6..]), "{w}");
        assert_eq!(r[8..], blake3::hash(b"/home/u/repo/.git").to_hex()[..16]);
        assert_eq!(w[6..], blake3::hash(b"/home/u/repo").to_hex()[..16]);
        assert_eq!(r, root_id(p));
        assert_ne!(r[8..], worktree_id(Path::new("/home/u/other"))[6..]);
    }
}
