#![cfg(unix)]
//! Path fidelity of snapshot entries: statuses, modes, flags and incompleteness per path kind.

mod support;

use std::collections::BTreeMap;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use blindhunk_repo::git::Git;
use blindhunk_repo::record::{EntryStatus, IncompleteReason};
use blindhunk_repo::snapshot::{changes, side};
use serde_json::Value;
use support::{GitRepo, digest, entry, pairs, run_blindhunk, snapshot_json};

const LFS_POINTER: &str = "version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n";

struct Fixture {
    repo: GitRepo,
    fifo: PathBuf,
    secret: PathBuf,
}

/// HEAD holds the base files; every edit below is staged and on disk.
fn fidelity_repo() -> Fixture {
    let r = GitRepo::new();
    for (path, bytes) in [
        ("Readme.md", "readme\n"),
        ("docs/old-name.txt", "rename me\n"),
        ("src/shared.rs", "pub fn shared() {}\n"),
        ("src/lib.rs", "v1\n"),
        ("scripts/run.sh", "#!/bin/sh\necho hi\n"),
        ("old/gone.txt", "gone\n"),
        ("conf/link.txt", "was a file\n"),
        (".gitignore", "ignored.log\n"),
        (".gitattributes", "gen/*.js linguist-generated\n"),
        ("package.json", "{}\n"),
    ] {
        r.write(path, bytes);
    }
    r.commit_all("base");

    let outside = r.tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let fifo = outside.join("pipe");
    let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(made.success());
    let secret = outside.join("secret.txt");
    std::fs::write(&secret, "outside secret\n").unwrap();

    r.write("src/lib.rs", "v2\n");
    std::fs::set_permissions(
        r.path("scripts/run.sh"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    std::fs::remove_file(r.path("old/gone.txt")).unwrap();
    r.git(&["mv", "docs/old-name.txt", "docs/new-name.txt"]);
    r.git(&["mv", "Readme.md", "README.md"]);
    r.write("src/shared_copy.rs", "pub fn shared() {}\n");
    std::fs::remove_file(r.path("conf/link.txt")).unwrap();
    symlink("../src/lib.rs", r.path("conf/link.txt")).unwrap();
    std::fs::write(r.path("assets-logo.bin"), b"\x00\x01\x02PNG").unwrap();
    r.write("assets/big.dat", LFS_POINTER);
    std::fs::create_dir_all(r.path("links")).unwrap();
    symlink("../src/shared.rs", r.path("links/internal")).unwrap();
    symlink(&fifo, r.path("links/outside")).unwrap();
    symlink(&secret, r.path("links/secret")).unwrap();
    r.write("données/é.txt", "unicode\n");
    r.write("crlf.txt", "a\r\nb\r\n");
    r.write("packages/a/package.json", "{\"name\":\"a\"}\n");
    r.write("gen/bundle.js", "generated();\n");
    r.write("ignored.log", "noise\n");
    r.git(&["add", "-A"]);
    let head = r.git(&["rev-parse", "HEAD"]);
    r.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{head},sub"),
    ]);
    Fixture {
        repo: r,
        fifo,
        secret,
    }
}

fn statuses(v: &Value) -> BTreeMap<String, String> {
    pairs(v, "path", "status").into_iter().collect()
}

#[test]
fn fidelity_fixture_statuses_modes_and_flags() {
    let f = fidelity_repo();
    let v = snapshot_json(&f.repo.dir, &[]);
    let expected: BTreeMap<String, String> = [
        ("README.md", "renamed"),
        ("assets-logo.bin", "added"),
        ("assets/big.dat", "added"),
        ("conf/link.txt", "type_changed"),
        ("crlf.txt", "added"),
        ("docs/new-name.txt", "renamed"),
        ("données/é.txt", "added"),
        ("gen/bundle.js", "added"),
        ("links/internal", "added"),
        ("links/outside", "added"),
        ("links/secret", "added"),
        ("old/gone.txt", "deleted"),
        ("packages/a/package.json", "added"),
        ("scripts/run.sh", "modified"),
        ("src/lib.rs", "modified"),
        ("src/shared_copy.rs", "copied"),
        ("sub", "added"),
    ]
    .map(|(p, s)| (p.to_owned(), s.to_owned()))
    .into();
    assert_eq!(statuses(&v), expected);

    let flip = entry(&v, "scripts/run.sh");
    assert_eq!(
        (&flip["old_mode"], &flip["new_mode"]),
        (&Value::from("100644"), &Value::from("100755"))
    );
    assert_eq!(flip["old_digest"], flip["new_digest"]);

    let logo = entry(&v, "assets-logo.bin");
    assert_eq!(logo["binary"], true);
    assert_eq!(logo["new_digest"], digest(b"\x00\x01\x02PNG"));
    assert_eq!(entry(&v, "crlf.txt")["binary"], false);

    let swapped = entry(&v, "conf/link.txt");
    assert_eq!(swapped["old_mode"], "100644");
    assert_eq!(swapped["new_mode"], "120000");
    assert_eq!(swapped["new_digest"], digest(b"../src/lib.rs"));

    let internal = entry(&v, "links/internal");
    assert_eq!(internal["new_mode"], "120000");
    assert_eq!(internal["new_digest"], digest(b"../src/shared.rs"));
    assert_eq!(entry(&v, "sub")["new_mode"], "160000");
    assert_eq!(entry(&v, "old/gone.txt")["new_mode"], Value::Null);
    assert_eq!(entry(&v, "old/gone.txt")["old_digest"], digest(b"gone\n"));
    assert_eq!(entry(&v, "packages/a/package.json")["class"], "environment");
    assert_eq!(entry(&v, "src/lib.rs")["class"], "source");

    // `generated` is set only where `linguist-generated` says so.
    for e in v["entries"].as_array().unwrap() {
        assert_eq!(
            e["generated"],
            e["path"] == "gen/bundle.js",
            "generated flag of {}",
            e["path"]
        );
    }
    assert_eq!(v["ignored_paths"], serde_json::json!(["ignored.log"]));
    assert!(statuses(&v).keys().all(|p| p != "ignored.log"));
}

#[test]
fn rename_and_copy_detected_by_exact_content() {
    let f = fidelity_repo();
    let v = snapshot_json(&f.repo.dir, &[]);
    let renamed = entry(&v, "docs/new-name.txt");
    assert_eq!(renamed["status"], "renamed");
    assert_eq!(renamed["old_path"], "docs/old-name.txt");
    assert_eq!(renamed["old_digest"], digest(b"rename me\n"));
    assert_eq!(renamed["new_digest"], digest(b"rename me\n"));
    assert!(
        v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["path"] != "docs/old-name.txt"),
        "a renamed-away path has no entry of its own"
    );
    let copied = entry(&v, "src/shared_copy.rs");
    assert_eq!(copied["status"], "copied");
    assert_eq!(copied["old_path"], "src/shared.rs");
    assert_eq!(copied["old_digest"], copied["new_digest"]);
    // The copy source is unchanged and keeps no entry.
    assert!(statuses(&v).keys().all(|p| p != "src/shared.rs"));
    assert_eq!(v["rename_detection"], "exact_content_v1");
    assert_eq!(entry(&v, "src/lib.rs")["old_path"], Value::Null);

    // Similar but not identical content is deleted + added, never a rename.
    let r = GitRepo::new();
    r.write("a.txt", "line one\nline two\nline three\n");
    r.write("same1.txt", "twin\n");
    r.write("same2.txt", "twin\n");
    r.commit_all("base");
    r.git(&["rm", "-q", "a.txt"]);
    r.write("b.txt", "line one\nline two\nline three\nline four\n");
    r.git(&["mv", "same1.txt", "moved1.txt"]);
    r.git(&["mv", "same2.txt", "moved2.txt"]);
    r.git(&["add", "-A"]);
    let v = snapshot_json(&r.dir, &[]);
    let got = statuses(&v);
    assert_eq!(got["a.txt"], "deleted");
    assert_eq!(got["b.txt"], "added");
    // Equal contents pair by path order: moved1 <- same1, moved2 <- same2.
    assert_eq!(entry(&v, "moved1.txt")["old_path"], "same1.txt");
    assert_eq!(entry(&v, "moved2.txt")["old_path"], "same2.txt");
    assert_eq!(got["moved1.txt"], "renamed");
}

#[test]
fn empty_files_are_never_paired() {
    let r = GitRepo::new();
    r.write("a/__init__.py", "");
    r.write("keep.txt", "k\n");
    r.commit_all("base");
    r.git(&["rm", "-q", "a/__init__.py"]);
    r.write("b/__init__.py", "");
    r.write("c/__init__.py", "");
    r.git(&["add", "-A"]);
    let got = statuses(&snapshot_json(&r.dir, &[]));
    assert_eq!(got["a/__init__.py"], "deleted");
    assert_eq!(got["b/__init__.py"], "added");
    assert_eq!(got["c/__init__.py"], "added");
}

#[test]
fn crlf_bytes_digested_unnormalized() {
    let f = fidelity_repo();
    let v = snapshot_json(&f.repo.dir, &[]);
    assert_eq!(entry(&v, "crlf.txt")["new_digest"], digest(b"a\r\nb\r\n"));
    assert_ne!(entry(&v, "crlf.txt")["new_digest"], digest(b"a\nb\n"));
    // The index side reads the blob and agrees byte for byte.
    let staged = snapshot_json(&f.repo.dir, &["--staged"]);
    assert_eq!(
        entry(&staged, "crlf.txt")["new_digest"],
        digest(b"a\r\nb\r\n")
    );
}

#[test]
fn external_symlink_target_never_opened() {
    let f = fidelity_repo();
    let start = Instant::now();
    let v = snapshot_json(&f.repo.dir, &[]);
    assert!(
        start.elapsed() < Duration::from_secs(60),
        "a blocking open of the FIFO would hang: {:?}",
        start.elapsed()
    );
    let link = |name: &str| {
        let e = entry(&v, name);
        assert_eq!(e["status"], "added");
        assert_eq!(e["new_mode"], "120000");
        assert_eq!(e["incomplete"], Value::Null);
        e["new_digest"].clone()
    };
    assert_eq!(
        link("links/outside"),
        digest(f.fifo.to_str().unwrap().as_bytes())
    );
    let secret = link("links/secret");
    assert_eq!(secret, digest(f.secret.to_str().unwrap().as_bytes()));
    assert_ne!(secret, digest(b"outside secret\n"));
    // The staged side hashes the same link text out of the blob.
    let staged = snapshot_json(&f.repo.dir, &["--staged"]);
    assert_eq!(
        entry(&staged, "links/outside")["new_digest"],
        digest(f.fifo.to_str().unwrap().as_bytes())
    );
}

#[test]
fn lfs_and_submodule_carry_incomplete_reasons() {
    let f = fidelity_repo();
    for extra in [&[][..], &["--staged"][..]] {
        let v = snapshot_json(&f.repo.dir, extra);
        let lfs = entry(&v, "assets/big.dat");
        assert_eq!(lfs["incomplete"], "lfs_pointer", "{extra:?}");
        assert_eq!(lfs["new_digest"], digest(LFS_POINTER.as_bytes()));
        assert_eq!(lfs["binary"], false);
        let sub = entry(&v, "sub");
        assert_eq!(sub["incomplete"], "submodule", "{extra:?}");
        assert_eq!(sub["new_digest"], Value::Null);
        assert_eq!(sub["binary"], Value::Null);
        let listed: BTreeMap<&str, (&str, &str)> = v["incomplete"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["path"].as_str().unwrap(),
                    (i["side"].as_str().unwrap(), i["reason"].as_str().unwrap()),
                )
            })
            .collect();
        assert_eq!(listed["assets/big.dat"], ("head", "lfs_pointer"));
        assert_eq!(listed["sub"], ("head", "submodule"));
        assert_eq!(listed.len(), 2, "{listed:?}");
    }
    // `--paths` scopes the sides without dropping the pointer mark.
    let v = snapshot_json(&f.repo.dir, &["--paths", "assets"]);
    assert_eq!(entry(&v, "assets/big.dat")["incomplete"], "lfs_pointer");
    assert_eq!(v["incomplete"][0]["reason"], "lfs_pointer", "{v}");

    // An unchanged pointer is not reported; an edited one is modified and still incomplete.
    let r = GitRepo::new();
    r.write("same.dat", LFS_POINTER);
    r.write("edit.dat", LFS_POINTER);
    r.commit_all("base");
    let edited = LFS_POINTER.replace("12345", "99999");
    r.write("edit.dat", &edited);
    let v = snapshot_json(&r.dir, &[]);
    assert_eq!(v["entries"].as_array().unwrap().len(), 1);
    let e = entry(&v, "edit.dat");
    assert_eq!(e["status"], "modified");
    assert_eq!(e["incomplete"], "lfs_pointer");
    assert_eq!(e["old_digest"], digest(LFS_POINTER.as_bytes()));
    assert_eq!(e["new_digest"], digest(edited.as_bytes()));
    let listed = v["incomplete"].as_array().unwrap();
    assert_eq!(listed.len(), 2, "{listed:?}");

    // A gitlink that is unchanged in the index still reads modified in the worktree: its own
    // HEAD is never read, so nothing vouches for it.
    let g = GitRepo::new();
    g.write("a.txt", "a\n");
    let head = g.commit_all("base");
    g.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{head},sub"),
    ]);
    g.git(&["commit", "-q", "-m", "link"]);
    let v = snapshot_json(&g.dir, &[]);
    assert_eq!(entry(&v, "sub")["status"], "modified");
    assert_eq!(entry(&v, "sub")["incomplete"], "submodule");
    assert!(
        snapshot_json(&g.dir, &["--staged"])["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn nested_repo_and_workspace_package() {
    let f = fidelity_repo();
    // Created after the staging above: a nested repository stays untracked.
    let nested = f.repo.path("vendor/inner");
    std::fs::create_dir_all(&nested).unwrap();
    let init = f
        .repo
        .command()
        .args(["init", "-q"])
        .current_dir(&nested)
        .status()
        .unwrap();
    assert!(init.success());
    std::fs::write(nested.join("secret.rs"), "inner\n").unwrap();

    let git = Git::new(&f.repo.dir).unwrap();
    let base = side::read_tree(&git, "HEAD").unwrap();
    let worktree = side::read_worktree(&git, true).unwrap();
    let set = changes::detect(&base, &worktree);
    let inner = set
        .entries
        .iter()
        .find(|e| e.path == "vendor/inner")
        .expect("a nested repository is one entry");
    assert_eq!(inner.status, EntryStatus::Added);
    assert_eq!(inner.incomplete, Some(IncompleteReason::NestedRepository));
    assert_eq!(inner.new_digest, None);
    assert!(
        set.entries
            .iter()
            .all(|e| !e.path.starts_with("vendor/inner/")),
        "the nested repository is never descended"
    );
    assert!(
        set.incomplete
            .iter()
            .any(|i| i.path == "vendor/inner" && i.reason == IncompleteReason::NestedRepository)
    );

    // The snapshot command leaves untracked paths out of entries and lists them as dirty.
    let v = snapshot_json(&f.repo.dir, &[]);
    assert!(statuses(&v).keys().all(|p| !p.starts_with("vendor/")));
    assert!(
        v["dirty"]["untracked"]
            .as_array()
            .unwrap()
            .contains(&Value::from("vendor/inner/"))
    );
    let with = snapshot_json(&f.repo.dir, &["--include-untracked"]);
    let inner = entry(&with, "vendor/inner");
    assert_eq!(inner["status"], "added");
    assert_eq!(inner["incomplete"], "nested_repository");
    assert_eq!(inner["new_digest"], Value::Null);

    let pkg = entry(&v, "packages/a/package.json");
    assert_eq!(pkg["class"], "environment");
    assert_eq!(pkg["status"], "added");
    assert_eq!(pkg["incomplete"], Value::Null);
}

#[test]
fn ignored_and_generated_classified() {
    let f = fidelity_repo();
    let v = snapshot_json(&f.repo.dir, &[]);
    assert_eq!(v["ignored_paths"], serde_json::json!(["ignored.log"]));
    assert_eq!(entry(&v, "gen/bundle.js")["generated"], true);
    assert_eq!(entry(&v, "src/lib.rs")["generated"], false);
    // Ignored files are listed, never read: no entry, no identity input.
    assert!(statuses(&v).keys().all(|p| p != "ignored.log"));
    let staged = snapshot_json(&f.repo.dir, &["--staged"]);
    assert_eq!(entry(&staged, "gen/bundle.js")["generated"], true);
    let scoped = snapshot_json(&f.repo.dir, &["--paths", "gen"]);
    assert_eq!(entry(&scoped, "gen/bundle.js")["generated"], true);

    // A deleted generated file and a revision-side attribute come from the tree that holds them.
    let r = GitRepo::new();
    r.write(
        ".gitattributes",
        "dist/* linguist-generated\nkeep.js -linguist-generated\n",
    );
    r.write("dist/out.js", "out\n");
    r.write("dist/min.js", "min\n");
    r.write("keep.js", "k\n");
    r.commit_all("base");
    r.git(&["rm", "-q", "dist/out.js"]);
    // The attribute rule disappears from the worktree: the deleted base file stays generated.
    r.write(".gitattributes", "");
    r.write("dist/min.js", "min2\n");
    r.git(&["add", "-A"]);
    let v = snapshot_json(&r.dir, &[]);
    assert_eq!(entry(&v, "dist/out.js")["status"], "deleted");
    assert_eq!(entry(&v, "dist/out.js")["generated"], true);
    assert_eq!(entry(&v, "dist/min.js")["status"], "modified");
    assert_eq!(
        entry(&v, "dist/min.js")["generated"],
        false,
        "the head side's attributes decide a path that still exists"
    );
}

#[test]
fn case_only_rename_and_unicode_preserved() {
    let f = fidelity_repo();
    let v = snapshot_json(&f.repo.dir, &[]);
    let upper = entry(&v, "README.md");
    assert_eq!(upper["status"], "renamed");
    assert_eq!(upper["old_path"], "Readme.md");
    assert_eq!(upper["old_digest"], digest(b"readme\n"));
    assert!(statuses(&v).keys().all(|p| p != "Readme.md"));
    let unicode = entry(&v, "données/é.txt");
    assert_eq!(
        unicode["path"].as_str().unwrap().as_bytes(),
        "donn\u{e9}es/\u{e9}.txt".as_bytes()
    );

    // Composed and decomposed spellings are distinct paths and both survive byte for byte.
    let r = GitRepo::new();
    r.write("keep", "k\n");
    r.commit_all("base");
    let nfc = "caf\u{e9}.txt";
    let nfd = "cafe\u{301}.txt";
    r.write(nfc, "composed\n");
    r.write(nfd, "decomposed\n");
    r.git(&["add", "-A"]);
    let v = snapshot_json(&r.dir, &[]);
    assert_eq!(entry(&v, nfc)["new_digest"], digest(b"composed\n"));
    assert_eq!(entry(&v, nfd)["new_digest"], digest(b"decomposed\n"));
    let staged = snapshot_json(&r.dir, &["--staged"]);
    assert_eq!(entry(&staged, nfc)["new_digest"], digest(b"composed\n"));
    assert_eq!(entry(&staged, nfd)["new_digest"], digest(b"decomposed\n"));
}

#[test]
fn oversized_blob_is_incomplete_too_large() {
    let limit = 16 * 1024 * 1024;
    let r = GitRepo::new();
    std::fs::write(r.path("exact.bin"), vec![b'a'; limit]).unwrap();
    std::fs::write(r.path("big.bin"), vec![b'b'; limit + 1]).unwrap();
    r.write("small.txt", "s\n");
    r.commit_all("base");
    std::fs::write(r.path("big.bin"), vec![b'c'; limit + 1]).unwrap();
    std::fs::write(r.path("exact.bin"), vec![b'd'; limit]).unwrap();
    std::fs::write(r.path("new.bin"), vec![b'e'; limit + 1]).unwrap();
    r.git(&["add", "-A"]);
    for extra in [&[][..], &["--staged"][..]] {
        let v = snapshot_json(&r.dir, extra);
        let new = entry(&v, "new.bin");
        assert_eq!(new["status"], "added", "{extra:?}");
        assert_eq!(new["incomplete"], "too_large");
        assert_eq!(new["new_digest"], Value::Null);
        let big = entry(&v, "big.bin");
        assert_eq!(big["status"], "modified");
        assert_eq!(big["incomplete"], "too_large");
        assert_eq!(
            (&big["old_digest"], &big["new_digest"]),
            (&Value::Null, &Value::Null)
        );
        let exact = entry(&v, "exact.bin");
        assert_eq!(exact["status"], "modified");
        assert_eq!(exact["incomplete"], Value::Null, "exactly 16 MiB is read");
        assert_eq!(exact["new_digest"], digest(&vec![b'd'; limit]));
        let listed = v["incomplete"].as_array().unwrap();
        assert_eq!(listed.len(), 3, "{listed:?}");
    }
    let out = run_blindhunk(&["snapshot", "--format", "json"], &r.dir);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn staged_generated_reads_the_index_attributes() {
    let r = GitRepo::new();
    r.write("b.txt", "one\n");
    r.write("c.txt", "c\n");
    r.commit_all("base");
    // Unstaged attributes mark b.txt generated; the index has no such rule.
    r.write(".gitattributes", "b.txt linguist-generated\n");
    r.write("b.txt", "two\n");
    r.git(&["add", "b.txt"]);
    let staged = snapshot_json(&r.dir, &["--staged"]);
    assert_eq!(entry(&staged, "b.txt")["generated"], false);
    assert_eq!(
        entry(&snapshot_json(&r.dir, &[]), "b.txt")["generated"],
        true
    );

    // The reverse: staged attributes count even when the file is gone from disk.
    r.git(&["add", ".gitattributes"]);
    std::fs::remove_file(r.path(".gitattributes")).unwrap();
    let staged = snapshot_json(&r.dir, &["--staged"]);
    assert_eq!(entry(&staged, "b.txt")["generated"], true);
}

#[test]
fn copy_sources_are_unchanged_base_files_only() {
    let r = GitRepo::new();
    r.write("edited.txt", "orig edited\n");
    r.write("gone.txt", "orig gone\n");
    r.write("keep.txt", "keep\n");
    r.commit_all("base");
    r.write("edited.txt", "new edited\n");
    r.git(&["rm", "-q", "gone.txt"]);
    r.write("dup-edited.txt", "orig edited\n");
    r.write("dup-gone-a.txt", "orig gone\n");
    r.write("dup-gone-b.txt", "orig gone\n");
    r.write("dup-keep.txt", "keep\n");
    r.git(&["add", "-A"]);
    let got = statuses(&snapshot_json(&r.dir, &[]));
    assert_eq!(
        got["dup-edited.txt"], "added",
        "an edited file is not a copy source"
    );
    assert_eq!(got["dup-gone-a.txt"], "renamed");
    assert_eq!(
        got["dup-gone-b.txt"], "added",
        "a deleted file is not a copy source"
    );
    assert_eq!(got["dup-keep.txt"], "copied");
}

fn dirty(v: &Value, list: &str) -> Vec<String> {
    v["dirty"][list]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap().to_owned())
        .collect()
}

/// A rename is dirty on both sides of the move; a copy only at its destination.
#[test]
fn dirty_lists_both_paths_of_a_rename() {
    let r = GitRepo::new();
    r.write("a.txt", "content a\n");
    r.write("c.txt", "content c\n");
    r.write("keep.txt", "content keep\n");
    r.commit_all("base");
    r.git(&["mv", "a.txt", "b.txt"]);
    r.write("keep-copy.txt", "content keep\n");
    r.git(&["add", "keep-copy.txt"]);
    std::fs::rename(r.path("c.txt"), r.path("d.txt")).unwrap();

    let v = snapshot_json(&r.dir, &[]);
    assert_eq!(entry(&v, "b.txt")["status"], "renamed");
    assert_eq!(dirty(&v, "staged"), ["a.txt", "b.txt", "keep-copy.txt"]);
    // Untracked files are not part of the worktree side: c.txt is just gone.
    assert_eq!(dirty(&v, "unstaged"), ["c.txt"]);

    let v = snapshot_json(&r.dir, &["--include-untracked"]);
    assert_eq!(dirty(&v, "staged"), ["a.txt", "b.txt", "keep-copy.txt"]);
    assert_eq!(dirty(&v, "unstaged"), ["c.txt", "d.txt"]);
}

#[test]
fn directory_snapshot_marks_lfs_pointers_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("big.dat"), LFS_POINTER).unwrap();
    std::fs::write(dir.path().join("plain.txt"), "plain\n").unwrap();
    let v = snapshot_json(dir.path(), &[]);
    assert_eq!(v["root"]["kind"], "directory");
    let lfs = entry(&v, "big.dat");
    assert_eq!(lfs["incomplete"], "lfs_pointer");
    assert_eq!(lfs["new_digest"], digest(LFS_POINTER.as_bytes()));
    assert_eq!(entry(&v, "plain.txt")["incomplete"], Value::Null);
    let listed: Vec<_> = v["incomplete"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["side"].as_str().unwrap(),
                i["path"].as_str().unwrap(),
                i["reason"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(listed, [("head", "big.dat", "lfs_pointer")]);
}

#[test]
fn tracked_path_below_a_symlinked_parent_is_never_read() {
    let r = GitRepo::new();
    r.write("dir/a.txt", "inside\n");
    r.write("dir/skipped.txt", "indexed\n");
    r.commit_all("base");
    r.git(&["update-index", "--skip-worktree", "dir/skipped.txt"]);
    let outside = r.tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    for name in ["a.txt", "skipped.txt"] {
        std::fs::write(outside.join(name), "outside secret\n").unwrap();
    }
    std::fs::remove_dir_all(r.path("dir")).unwrap();
    symlink(&outside, r.path("dir")).unwrap();
    for extra in [&[][..], &["--include-untracked"][..]] {
        let v = snapshot_json(&r.dir, extra);
        assert!(!v.to_string().contains(&digest(b"outside secret\n")), "{v}");
        // Neither is at its path any more: skip-worktree does not vouch for the index entry.
        assert_eq!(entry(&v, "dir/a.txt")["status"], "deleted");
        assert_eq!(entry(&v, "dir/skipped.txt")["status"], "deleted");
    }
}
