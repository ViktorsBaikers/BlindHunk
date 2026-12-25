//! The adapter registry, the managed-block grammar, the would-be parse and the home probe.

mod setup_support;

use blindhunk_cli::cli::ErrorCode;
use blindhunk_cli::setup::block::{self, Edited, Located};
use blindhunk_cli::setup::parse::{check_would_be, json_without_duplicates};
use blindhunk_cli::setup::probe::{self, ProbeError};
use blindhunk_cli::setup::registry::{
    self, AdapterEntry, Block, Format, Scope, Strategy, Support, Target,
};
use setup_support::{Env, copy_fixture, repo_root, run};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::Path;

const KEYS: &str = "blindhunk_version = 1\nblindhunk_mcp = true\n";
const HOOKS: &str = "[[hooks]]\nevent = \"pre_tool\"\ncommand = \"blindhunk hook pre_tool\"\n";
const TEXT: &str = "## BlindHunk\n\nRun `blindhunk doctor`.\n";
const RELEASE: [&str; 6] = ["agents-md", "claude-code", "codex", "pi", "omp", "opencode"];

fn fixture(path: &str) -> Vec<u8> {
    fs::read(repo_root().join("fixtures").join(path)).unwrap()
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

fn ids(format: Format) -> (&'static str, &'static str) {
    match format {
        Format::Markdown => ("agents-md", "main"),
        _ => ("fixture-toml", "core"),
    }
}

fn add(bytes: &[u8], format: Format, block: &str, body: &str) -> Edited {
    block::insert(bytes, format, ids(format).0, block, 1, body)
        .unwrap_or_else(|why| panic!("{why}: {:?}", text(bytes)))
}

/// `locate` finds exactly the region that `insert` returned.
fn assert_found(edited: &Edited, format: Format, block: &str) {
    let Located::Present(found) = block::locate(&edited.bytes, format, ids(format).0, block) else {
        panic!("not present: {:?}", text(&edited.bytes));
    };
    assert!(edited.bytes[..found.lines.end].ends_with(&edited.region));
    let separator = edited.region.len() - found.lines.len();
    assert!(
        edited.region[..separator]
            .iter()
            .all(|b| b"\r\n".contains(b))
    );
}

fn take(bytes: &[u8], format: Format, region: &[u8]) -> Vec<u8> {
    block::remove(bytes, format, region).unwrap_or_else(|why| panic!("{why}: {:?}", text(bytes)))
}

fn refused(bytes: &[u8], format: Format) -> String {
    let error = check_would_be(bytes, format).expect_err(&String::from_utf8_lossy(bytes));
    assert_eq!(error.code, ErrorCode::ConfigInvalid);
    error.message
}

#[test]
fn release_registry_ids_and_owners() {
    let entries = registry::release_entries();
    assert_eq!(entries.iter().map(|e| e.id).collect::<Vec<_>>(), RELEASE);
    let agents = &entries[0];
    assert_eq!(agents.support, Support::Supported);
    assert_eq!((agents.version, agents.compatible.clone()), (1, 1..=1));
    assert_eq!(agents.scopes, [Scope::Project]);
    assert_eq!(agents.capabilities, [registry::Capability::Skills]);
    assert!(agents.probes.is_empty());
    let [target] = agents.targets else {
        panic!("{:?}", agents.targets);
    };
    assert_eq!(
        (target.path, target.format, target.strategy),
        ("AGENTS.md", Format::Markdown, Strategy::ManagedBlock)
    );
    let [block] = target.blocks else {
        panic!("{:?}", target.blocks);
    };
    assert_eq!(block.id, "main");
    for command in ["## BlindHunk", "`blindhunk doctor`"] {
        assert!(block.body.contains(command), "{command}: {}", block.body);
    }
    let env = Env::new();
    let blocks = entries
        .iter()
        .flat_map(|e| e.targets)
        .flat_map(|t| t.blocks);
    for quoted in blocks.flat_map(|b| b.body.split('`').skip(1).step_by(2)) {
        let Some(command) = quoted.strip_prefix("blindhunk ") else {
            continue;
        };
        let args: Vec<&str> = command.split_whitespace().chain(["--help"]).collect();
        let out = run(&env, env.root.path(), &args);
        assert_eq!(out.status.code(), Some(0), "`{quoted}`: {out:?}");
    }
    for entry in &entries[1..] {
        let owner = format!("blindhunk-hosts-{}", entry.id);
        assert!(
            matches!(entry.support, Support::Unsupported { owner: o } if o == owner),
            "{}: {:?}",
            entry.id,
            entry.support
        );
        assert!(entry.targets.is_empty() && entry.scopes.is_empty());
        let probes: &[&str] = if entry.id == "codex" {
            &[".codex/config.toml"]
        } else {
            &[]
        };
        assert_eq!(entry.probes, probes, "{}", entry.id);
    }
}

#[test]
fn release_build_known_ids_exclude_fixtures() {
    let known = registry::known_ids();
    println!("known_ids() = {known:?}");
    assert_eq!(known.get(..6), Some(&RELEASE[..]));
    assert!(registry::get("agents-md").is_some() && registry::get("agents").is_none());
    if cfg!(feature = "test-hooks") {
        std::io::stderr()
            .write_all(b"NOT-RUN: release known_ids() is checked only without test-hooks\n")
            .unwrap();
        return;
    }
    assert_eq!(known, RELEASE);
    assert!(registry::get("fixture-toml").is_none() && registry::get("fixture-json").is_none());
}

fn target(
    path: &'static str,
    trust_files: &'static [&'static str],
    blocks: &[&'static str],
) -> Target {
    Target {
        path,
        format: Format::Toml,
        strategy: Strategy::ManagedBlock,
        blocks: Box::leak(blocks.iter().map(|&id| Block { id, body: "" }).collect()),
        trust_files,
        trust_keys: &[],
    }
}

fn targets<const N: usize>(targets: [Target; N]) -> &'static [Target] {
    Box::leak(Box::new(targets))
}

/// The override is set for a child of this test binary only, never in the test process.
#[cfg(feature = "test-hooks")]
#[test]
fn fixtures_and_version_override_are_public() {
    const VARIABLE: &str = "BLINDHUNK_TEST_ADAPTER_VERSION";
    let value = std::env::var_os(VARIABLE);
    let version = if value.as_ref().is_some_and(|v| v == "2") {
        2
    } else {
        1
    };
    assert_eq!(registry::known_ids()[6..], ["fixture-toml", "fixture-json"]);
    assert_eq!(registry::entries().len(), 8);
    for id in ["agents-md", "fixture-toml", "fixture-json"] {
        let entry = registry::get(id).unwrap_or_else(|| panic!("{id}"));
        assert_eq!(entry.version, version, "{id}");
        let listed = registry::entries();
        let listed = listed.iter().find(|e| e.id == id).unwrap();
        assert_eq!(listed.version, version, "{id}");
    }
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join(".fixturehost")).unwrap();
    fs::write(home.path().join(".fixturehost/trust.json"), "{}").unwrap();
    let got = probe::read(home.path(), ".fixturehost/trust.json");
    assert_eq!(got.map_err(|e| e.to_string()), Ok(b"{}".to_vec()));
    if value.is_some() {
        return;
    }
    for value in ["2", "3"] {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fixtures_and_version_override_are_public"])
            .env(VARIABLE, value)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && said.contains("1 passed"),
            "{value}: {said}"
        );
    }
}

#[test]
fn registry_validation_rejects_credential_probes() {
    let good = registry::release_entries().swap_remove(0);
    for entry in registry::entries() {
        assert_eq!(registry::validate(&entry), Ok(()), "{}", entry.id);
    }
    for bad in [
        ".netrc",
        ".ssh/id_ed25519",
        ".aws/config",
        ".config/gh/hosts.yml",
        "credentials.json",
        "auth.json",
        "x.pem",
        "x.key",
        "api_token",
        "secret.txt",
        ".ssh",
        ".SSH/config",
        "host/.Netrc",
        "credentials/settings.toml",
        "../outside",
        "a/../b",
        "/etc/passwd",
        "a//b",
        "./a",
        "",
    ] {
        let mut probe = good.clone();
        probe.probes = Box::leak(Box::new([bad]));
        assert!(registry::validate(&probe).is_err(), "probe {bad:?}");
        let mut target = good.clone();
        target.targets = Box::leak(Box::new([Target {
            path: bad,
            format: Format::Toml,
            strategy: Strategy::ManagedBlock,
            blocks: &[],
            trust_files: &[],
            trust_keys: &[],
        }]));
        assert!(registry::validate(&target).is_err(), "target {bad:?}");
    }
    for (format, strategy, trust_files) in [
        (Format::Json, Strategy::ManagedBlock, &[][..]),
        (
            Format::Toml,
            Strategy::ManagedBlock,
            &["host/settings.toml"][..],
        ),
    ] {
        let mut entry = good.clone();
        entry.targets = Box::leak(Box::new([Target {
            path: "host/settings.toml",
            format,
            strategy,
            blocks: &[],
            trust_files,
            trust_keys: &[],
        }]));
        assert!(
            registry::validate(&entry).is_err(),
            "{format:?} {trust_files:?}"
        );
    }
    // One entry that uses every rule and is accepted, then one change per rule.
    let mut control = good.clone();
    control.targets = targets([
        target("host/settings.toml", &["host/trust.json"], &["a", "b"]),
        target("host/other.toml", &["host/trust.json"], &["a"]),
    ]);
    assert_eq!(registry::validate(&control), Ok(()));
    let with = |change: &dyn Fn(&mut AdapterEntry)| {
        let mut entry = control.clone();
        change(&mut entry);
        entry
    };
    let settings = |trust: &'static [&'static str], blocks: &'static [&'static str]| {
        targets([target("host/settings.toml", trust, blocks)])
    };
    for (rule, entry) in [
        (
            "credential trust file",
            with(&|e| e.targets = settings(&[".netrc"], &["a"])),
        ),
        (
            "trust file of another target",
            with(&|e| {
                e.targets = targets([
                    target("host/settings.toml", &[], &["a"]),
                    target("host/other.toml", &["host/settings.toml"], &["a"]),
                ]);
            }),
        ),
        (
            "trust file in another case",
            with(&|e| e.targets = settings(&["HOST/Settings.toml"], &["a"])),
        ),
        ("adapter id", with(&|e| e.id = "Bad Id")),
        ("block id", with(&|e| e.targets = settings(&[], &["a:b"]))),
        (
            "duplicate block id",
            with(&|e| e.targets = settings(&[], &["a", "a"])),
        ),
        ("supported without targets", with(&|e| e.targets = &[])),
        ("supported without scopes", with(&|e| e.scopes = &[])),
        (
            "unsupported with targets and scopes",
            with(&|e| e.support = Support::Unsupported { owner: "x" }),
        ),
        ("version outside compatible", with(&|e| e.version = 2)),
        ("backslash in a path", with(&|e| e.probes = &["a\\b"])),
        ("NUL in a path", with(&|e| e.probes = &["a\0b"])),
    ] {
        assert!(registry::validate(&entry).is_err(), "{rule}");
    }
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join(".netrc"), "x").unwrap();
    let got = probe::read(home.path(), ".netrc");
    assert!(matches!(got, Err(ProbeError::Undeclared)), "{got:?}");
}

#[test]
fn markdown_block_round_trip_without_trailing_newline() {
    let original = fixture("repos/doctor-mixed/AGENTS.md");
    assert!(!original.ends_with(b"\n"));
    let added = add(&original, Format::Markdown, "main", TEXT);
    let lines = block::render(Format::Markdown, "agents-md", "main", 1, TEXT, "\n");
    assert!(lines.starts_with(b"<!-- >>> blindhunk:agents-md:main v1 blake3="));
    assert!(lines.ends_with(b"<!-- <<< blindhunk:agents-md:main <<< -->\n"));
    assert_eq!(added.region, [&b"\n\n"[..], &lines].concat());
    assert_eq!(added.bytes, [&original[..], &added.region].concat());
    assert_found(&added, Format::Markdown, "main");
    assert_eq!(
        check_would_be(&added.bytes, Format::Markdown).map_err(|e| e.message),
        Ok(())
    );
    assert_eq!(
        take(&added.bytes, Format::Markdown, &added.region),
        original
    );

    let v2 = block::render(Format::Markdown, "agents-md", "main", 2, "new\n", "\n");
    let updated = block::replace(&added.bytes, Format::Markdown, &added.region, &v2).unwrap();
    assert_eq!(updated.region, [&b"\n\n"[..], &v2].concat());
    assert_eq!(updated.bytes, [&original[..], &updated.region].concat());
    let back = block::replace(
        &updated.bytes,
        Format::Markdown,
        &updated.region,
        &added.region,
    );
    assert_eq!(back.unwrap().bytes, added.bytes);
    assert!(block::replace(&updated.bytes, Format::Markdown, &added.region, &v2).is_err());
    assert!(block::remove(&updated.bytes, Format::Markdown, &added.region).is_err());

    // A line appended after the block survives, on its own line.
    let appended = [&added.bytes[..], b"later\n"].concat();
    let kept = take(&appended, Format::Markdown, &added.region);
    assert_eq!(kept, [&original[..], b"\nlater\n"].concat());
    // A second insert of the same block is refused.
    assert!(block::insert(&added.bytes, Format::Markdown, "agents-md", "main", 1, TEXT).is_err());
}

#[test]
fn toml_block_before_first_header_crlf_round_trip() {
    let original = fixture("homes/customized/.fixturehost/settings.toml");
    assert!(original.ends_with(b"30") && original.windows(2).any(|w| w == b"\r\n"));
    let added = add(&original, Format::Toml, "core", KEYS);
    assert_found(&added, Format::Toml, "core");
    let at = text(&original).find("[editor]").unwrap();
    assert_eq!(
        added.bytes,
        [&original[..at], &added.region, &original[at..]].concat()
    );
    let lines = block::render(Format::Toml, "fixture-toml", "core", 1, KEYS, "\r\n");
    assert_eq!(added.region, [&b"\r\n"[..], &lines].concat());
    assert_eq!(
        text(&added.bytes).matches('\n').count(),
        text(&added.bytes).matches("\r\n").count()
    );
    assert_eq!(
        check_would_be(&added.bytes, Format::Toml).map_err(|e| e.message),
        Ok(())
    );
    let table: toml::Table = toml::from_str(text(&added.bytes)).unwrap();
    assert_eq!(table["blindhunk_mcp"].as_bool(), Some(true));
    assert_eq!(take(&added.bytes, Format::Toml, &added.region), original);
}

#[test]
fn toml_table_block_appended_at_eof() {
    let original = fixture("homes/customized/.fixturehost/settings.toml");
    let hooks = add(&original, Format::Toml, "hooks", HOOKS);
    assert_found(&hooks, Format::Toml, "hooks");
    assert!(
        hooks
            .region
            .starts_with(b"\r\n\r\n# >>> blindhunk:fixture-toml:hooks v1")
    );
    assert_eq!(hooks.bytes, [&original[..], &hooks.region].concat());
    assert_eq!(
        check_would_be(&hooks.bytes, Format::Toml).map_err(|e| e.message),
        Ok(())
    );
    assert_eq!(take(&hooks.bytes, Format::Toml, &hooks.region), original);

    // Both blocks, in both insert and removal orders.
    let core = add(&original, Format::Toml, "core", KEYS);
    let both = add(&core.bytes, Format::Toml, "hooks", HOOKS);
    let late = add(&hooks.bytes, Format::Toml, "core", KEYS);
    for (bytes, core, hooks) in [
        (&both.bytes, &core.region, &both.region),
        (&late.bytes, &late.region, &hooks.region),
    ] {
        for (first, second) in [(core, hooks), (hooks, core)] {
            let one = take(bytes, Format::Toml, first);
            assert_eq!(take(&one, Format::Toml, second), original);
        }
    }

    // A header inside a managed block is not where the keys go: they go before the block.
    for original in [&b""[..], b"a = 1", b"a = 1\n", b"a = 1\n\n"] {
        let hooks = add(original, Format::Toml, "hooks", HOOKS);
        let core = add(&hooks.bytes, Format::Toml, "core", KEYS);
        assert_found(&core, Format::Toml, "core");
        assert_eq!(
            check_would_be(&core.bytes, Format::Toml).map_err(|e| e.message),
            Ok(())
        );
        let table: toml::Table = toml::from_str(text(&core.bytes)).unwrap();
        assert_eq!(table["blindhunk_version"].as_integer(), Some(1));
        let without_core = take(&core.bytes, Format::Toml, &core.region);
        assert_eq!(take(&without_core, Format::Toml, &hooks.region), original);
        // The other order leaves the block that stayed intact.
        let without_hooks = take(&core.bytes, Format::Toml, &hooks.region);
        assert!(matches!(
            block::locate(&without_hooks, Format::Toml, "fixture-toml", "core"),
            Located::Present(_)
        ));
        let left = take(&without_hooks, Format::Toml, &core.region);
        // One known difference: a file without a final line end keeps the one the removed
        // block's separator gave it.
        let expected = if original == b"a = 1" {
            &b"a = 1\n"[..]
        } else {
            original
        };
        assert_eq!(left, expected);
    }
}

/// `got` is `original` with at most `most` line ends added and everything else equal.
fn assert_plus_line_ends(got: &[u8], original: &[u8], most: usize) {
    let (mut at, mut matched, mut added) = (0, 0, 0);
    while at < got.len() {
        if got.get(at) == original.get(matched) {
            (at, matched) = (at + 1, matched + 1);
        } else {
            let end = [&b"\r\n"[..], b"\n"]
                .into_iter()
                .find(|e| got[at..].starts_with(e));
            at += end
                .unwrap_or_else(|| panic!("{got:?} for {original:?}"))
                .len();
            added += 1;
        }
    }
    assert!(
        matched == original.len() && added <= most,
        "{got:?} for {original:?}"
    );
}

/// A user who deletes the blank line leaves a separator that is the line end of their own line or
/// of another block: removing the region must not take it.
#[test]
fn removal_never_joins_lines_after_an_edit() {
    let added = add(b"a = 1\n[t]\n", Format::Toml, "core", KEYS);
    let edited = text(&added.bytes).replacen("a = 1\n\n", "a = 1\n", 1);
    assert_eq!(
        take(edited.as_bytes(), Format::Toml, &added.region),
        b"a = 1\n[t]\n"
    );
    let core = add(b"a = 1\n", Format::Toml, "core", KEYS);
    let both = add(&core.bytes, Format::Toml, "hooks", HOOKS);
    let edited = text(&both.bytes).replace("<<<\n\n#", "<<<\n#");
    assert_eq!(
        take(edited.as_bytes(), Format::Toml, &both.region),
        core.bytes
    );
    let added = add(b"a\r\nb", Format::Markdown, "main", TEXT);
    let appended = [&added.bytes[..], b"later"].concat();
    assert_eq!(
        take(&appended, Format::Markdown, &added.region),
        b"a\r\nb\r\nlater"
    );
    // Text added above a block at the top of a file stays as it is.
    let top = add(b"[t]\n", Format::Toml, "core", KEYS);
    let edited = [&b"# mine\n"[..], &top.bytes].concat();
    assert_eq!(take(&edited, Format::Toml, &top.region), b"# mine\n[t]\n");
}

#[test]
fn removal_keeps_the_line_end_of_the_user() {
    let removed = |edited: &str, added: &Edited, format| {
        let got = take(edited.as_bytes(), format, &added.region);
        if format == Format::Toml {
            assert_eq!(
                check_would_be(&got, format).map_err(|e| e.message),
                Ok(()),
                "{edited:?}"
            );
        }
        String::from_utf8(got).unwrap()
    };
    for (format, block, body, original, mixed, later) in [
        (
            Format::Markdown,
            "main",
            TEXT,
            "para\n",
            "a\nb\r\n",
            "later\n",
        ),
        (
            Format::Toml,
            "core",
            KEYS,
            "y = 2\n",
            "x = 1\ny = 2\r\n",
            "later = 1\n",
        ),
    ] {
        // The blank line above is deleted, with a blank line, a line and nothing below.
        let added = add(original.as_bytes(), format, block, body);
        let gone = text(&added.bytes).replacen("\n\n", "\n", 1);
        for tail in [format!("\n{later}"), later.to_owned(), String::new()] {
            let got = removed(&format!("{gone}{tail}"), &added, format);
            assert_eq!(got, format!("{original}{tail}"));
        }
        // The blank line is turned into CRLF.
        let turned = text(&added.bytes).replacen("\n\n", "\n\r\n", 1);
        assert_eq!(removed(&turned, &added, format), format!("{original}\r\n"));
        // The line above ends CRLF in a file of LF blocks: its `\n` is not the separator.
        let added = add(mixed.as_bytes(), format, block, body);
        let gone = text(&added.bytes).replacen("\r\n\n", "\r\n", 1);
        assert_eq!(removed(&gone, &added, format), mixed);
    }
    // Two line ends of separator, the first of them turned into CRLF.
    let added = add(b"a", Format::Markdown, "main", TEXT);
    let turned = text(&added.bytes).replacen("a\n", "a\r\n", 1);
    assert_eq!(removed(&turned, &added, Format::Markdown), "a\r\n");
    let got = removed(&format!("{turned}\nlater\n"), &added, Format::Markdown);
    assert_eq!(got, "a\r\n\nlater\n");
    // CRLF above the block and an empty line after the turned separator.
    let added = add(b"x\r\na", Format::Markdown, "main", TEXT);
    let doubled = text(&added.bytes).replacen("a\r\n", "a\r\n\r\n", 1);
    let got = removed(&doubled, &added, Format::Markdown);
    assert_eq!(got, "x\r\na\r\n\r\n");
    // The user writes a line above the block and text below it.
    for (original, first, tail, expected) in [
        ("a", "", "\nz\n", "a\nb\n\nz\n"),
        ("a\n", "", "\nz\n", "a\nb\n\nz\n"),
        ("a", "x\r\n", "", "x\r\na\nb\n"),
    ] {
        let added = add(original.as_bytes(), Format::Markdown, "main", TEXT);
        let above = text(&added.bytes).replacen("a\n", "a\nb\n", 1);
        let got = removed(&format!("{first}{above}{tail}"), &added, Format::Markdown);
        assert_eq!(got, expected, "{original:?} {first:?}");
    }
    // The text above ends with a line feed, or nothing is left above: one line end stays.
    for (original, find, put, expected) in [
        ("a", "a\n", "a\n\n", "a\n\n"),
        ("a", "a\n", "a\n\n\n", "a\n\n\n"),
        ("a", "a", "", "\n"),
        ("a\n", "a\n", "", "\n"),
        ("\u{feff}a\n", "a\n", "", "\u{feff}\n"),
    ] {
        let added = add(original.as_bytes(), Format::Markdown, "main", TEXT);
        let edited = text(&added.bytes).replacen(find, put, 1);
        let got = removed(&edited, &added, Format::Markdown);
        assert_eq!(got, expected, "{edited:?}");
    }
}

/// A file as its bytes, each with its owner: the block that wrote it, or `None` for the user.
type Tagged = Vec<(u8, Option<&'static str>)>;

fn tagged<'a>(
    bytes: &'a [u8],
    owner: Option<&'static str>,
) -> impl Iterator<Item = (u8, Option<&'static str>)> + 'a {
    bytes.iter().map(move |&b| (b, owner))
}

fn plain(file: &[(u8, Option<&'static str>)]) -> Vec<u8> {
    file.iter().map(|&(b, _)| b).collect()
}

/// xorshift: the same edits on every run.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// The length of the line end at `at`, or nothing.
fn line_end_at(bytes: &[u8], at: usize) -> usize {
    match bytes.get(at..) {
        Some([b'\r', b'\n', ..]) => 2,
        Some([b'\n', ..]) => 1,
        _ => 0,
    }
}

fn line_starts(bytes: &[u8]) -> Vec<usize> {
    let after = bytes.iter().enumerate().filter(|&(_, &b)| b == b'\n');
    std::iter::once(0)
        .chain(after.map(|(at, _)| at + 1))
        .collect()
}

/// The marker and body lines of each block: an edit in them only makes `remove` refuse.
fn block_lines(bytes: &[u8], recorded: &[(&'static str, Vec<u8>)]) -> Vec<std::ops::Range<usize>> {
    recorded
        .iter()
        .filter_map(|(_, region)| {
            let separator = region.iter().take_while(|b| b"\r\n".contains(b)).count();
            let lines = &region[separator..];
            let at = bytes.windows(lines.len()).position(|w| w == lines)?;
            Some(at..at + lines.len())
        })
        .collect()
}

/// Deletes one line end. In a run of equal line ends the file is the same whichever goes, so the
/// deleted one is a blank line, the user's if any.
fn delete_line_end(file: &mut Tagged, random: &mut Random, held: &[std::ops::Range<usize>]) {
    let bytes = plain(file);
    let ends: Vec<usize> = (0..bytes.len())
        .filter(|&at| bytes[at] == b'\n')
        .map(|at| at - usize::from(at > 0 && bytes[at - 1] == b'\r'))
        .filter(|at| !held.iter().any(|lines| lines.contains(at)))
        .collect();
    if ends.is_empty() {
        return;
    }
    let chosen = ends[random.below(ends.len())];
    let length = line_end_at(&bytes, chosen);
    let unit = &bytes[chosen..chosen + length];
    let mut first = chosen;
    while first >= length && &bytes[first - length..first] == unit {
        first -= length;
    }
    let mut run = vec![first];
    while bytes[run[run.len() - 1] + length..].starts_with(unit) {
        run.push(run[run.len() - 1] + length);
    }
    // The first one ends the line above the run, if there is a line above.
    let ends_a_line = !matches!(&bytes[..first], [] | [0xef, 0xbb, 0xbf]);
    let blank = |any: bool| {
        run.iter()
            .skip(usize::from(ends_a_line))
            .rev()
            .find(|&&at| any || file[at + length - 1].1.is_none())
    };
    let gone = *blank(false).or_else(|| blank(true)).unwrap_or(&chosen);
    file.drain(gone..gone + length);
}

fn edit(file: &mut Tagged, random: &mut Random, recorded: &[(&'static str, Vec<u8>)]) {
    let bytes = plain(file);
    let held = block_lines(&bytes, recorded);
    let outside = |at: usize| !held.iter().any(|lines| lines.start < at && at < lines.end);
    let starts: Vec<usize> = line_starts(&bytes)
        .into_iter()
        .filter(|&at| outside(at))
        .collect();
    let at = starts[random.below(starts.len())];
    let end: &[u8] = if random.below(4) == 0 { b"\r\n" } else { b"\n" };
    match random.below(6) {
        0 => {
            file.splice(at..at, tagged(&[b"u", end].concat(), None));
        }
        1 => {
            file.splice(at..at, tagged(end, None));
        }
        2 | 3 => delete_line_end(file, random, &held),
        // A line end is turned into the other kind, and so becomes the user's.
        4 => {
            let ends: Vec<usize> = (0..bytes.len())
                .filter(|&at| bytes[at] == b'\n' && !held.iter().any(|l| l.contains(&at)))
                .collect();
            if let Some(&at) = ends.get(random.below(ends.len().max(1))) {
                file[at].1 = None;
                if at > 0 && bytes[at - 1] == b'\r' {
                    file.remove(at - 1);
                } else {
                    file.insert(at, (b'\r', None));
                }
            }
        }
        _ => file.extend(tagged(b"z", None)),
    }
}

fn line_feeds(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&b| b == b'\n').count()
}

/// The line ends of a run: each with its length and its owner, the user if any byte is theirs.
fn units(run: &[(u8, Option<&'static str>)]) -> Vec<(usize, Option<&'static str>)> {
    run.split_inclusive(|&(b, _)| b == b'\n')
        .map(|unit| {
            let users = unit.iter().any(|(_, owner)| owner.is_none());
            (unit.len(), if users { None } else { unit[0].1 })
        })
        .collect()
}

/// Judges the removal of `block` by the run of line ends around the removed region. The text on
/// both sides stays as it is and apart. The run lacks no line end of the user or of another block,
/// except where DEC-042 (1) says that the bytes do not show the owner: the file is what `insert`
/// writes (`as_written`), or blank lines like the separator's stand above the marker. At most one
/// line end of the separator stays.
fn assert_run_kept(
    file: &[(u8, Option<&'static str>)],
    got: &[u8],
    lines: std::ops::Range<usize>,
    separator: &[u8],
    block: &str,
    as_written: bool,
    case: &str,
) {
    let bytes = plain(file);
    let line_end = |b: &&u8| b"\r\n".contains(b);
    let from = lines.start
        - bytes[..lines.start]
            .iter()
            .rev()
            .take_while(line_end)
            .count();
    let until = lines.end + bytes[lines.end..].iter().take_while(line_end).count();
    let (prefix, suffix) = (&bytes[..from], &bytes[until..]);
    assert!(
        got.len() >= prefix.len() + suffix.len()
            && got.starts_with(prefix)
            && got.ends_with(suffix),
        "text changed: {case}"
    );
    let run = &got[prefix.len()..got.len() - suffix.len()];
    let whole = run
        .split_inclusive(|&b| b == b'\n')
        .all(|unit| unit == b"\n" || unit == b"\r\n");
    assert!(whole, "half a line end: {case}");
    let content_above = !matches!(prefix, [] | [0xef, 0xbb, 0xbf]);
    assert!(
        !content_above || suffix.is_empty() || !run.is_empty(),
        "joined lines: {case}"
    );
    let above = units(&file[from..lines.start]);
    let below = units(&file[lines.end..until]);
    let lacking = (above.len() + below.len()).saturating_sub(line_feeds(run));
    let wrote = line_feeds(separator);
    let own = above
        .iter()
        .chain(&below)
        .filter(|(_, owner)| *owner == Some(block))
        .count();
    let length = if separator.ends_with(b"\r\n") { 2 } else { 1 };
    // The first line end above ends the text above: it is no blank line.
    let blank = above
        .iter()
        .skip(usize::from(content_above))
        .rev()
        .take_while(|(unit, _)| *unit == length)
        .count();
    let allowed = if as_written {
        wrote
    } else {
        own.max(wrote.min(blank))
    };
    assert!(lacking <= allowed, "lost {lacking} of {allowed}: {case}");
    assert!(lacking + 1 >= wrote, "kept too much: {case}");
}

/// Random inserts, replaces, removes and user edits. `remove` refuses no intact region, keeps
/// every line end that is not the removed block's (`assert_run_kept`), and is exact newest first
/// without an edit.
#[test]
fn random_edits_never_lose_a_user_byte() {
    let mut removals = 0;
    for seed in 1..=4000u64 {
        removals += random_session(seed);
    }
    assert!(removals > 1000, "{removals}");
}

/// The number of removals that succeeded and were checked.
fn random_session(seed: u64) -> usize {
    let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let format = [Format::Markdown, Format::Toml][random.below(2)];
    let originals = [
        "",
        "a",
        "a\nb",
        "a\n",
        "a\n\n",
        "a\r\n",
        "a\nb\r\n",
        "\n",
        "\u{feff}",
        "a\n[t]\nk = 1\n",
    ];
    let original = originals[random.below(originals.len())];
    let blocks = [("core", KEYS), ("hooks", HOOKS), ("extra", "x = 1\n")];
    let mut file: Tagged = tagged(original.as_bytes(), None).collect();
    // The recorded region of each block, and the files that newest-first removals give back.
    let mut recorded: Vec<(&'static str, Vec<u8>)> = Vec::new();
    let mut before: Vec<(&str, Vec<u8>)> = Vec::new();
    let mut removals = 0;
    for _ in 0..12 {
        let bytes = plain(&file);
        let one = random.below(blocks.len());
        let (block, body) = blocks[one];
        let held = recorded.iter().position(|(id, _)| *id == block);
        match (random.below(6), held) {
            (0 | 1, None) => {
                let Ok(added) = block::insert(&bytes, format, "fixture-toml", block, 1, body)
                else {
                    continue;
                };
                let Located::Present(found) =
                    block::locate(&added.bytes, format, "fixture-toml", block)
                else {
                    panic!("seed {seed}");
                };
                let at = found.lines.end - added.region.len();
                file.splice(at..at, tagged(&added.region, Some(block)));
                assert_eq!(plain(&file), added.bytes, "seed {seed}");
                before.push((block, bytes));
                recorded.push((block, added.region));
            }
            (0, Some(held)) => {
                let new = block::render(format, "fixture-toml", block, 2, body, block::eol(&bytes));
                let old = recorded[held].1.clone();
                let Ok(updated) = block::replace(&bytes, format, &old, &new) else {
                    continue;
                };
                let Located::Present(found) =
                    block::locate(&updated.bytes, format, "fixture-toml", block)
                else {
                    panic!("seed {seed}");
                };
                let at = found.lines.end - updated.region.len();
                let separator = updated.region.len() - found.lines.len();
                let until = at + old.len();
                file.splice(
                    at + separator..until,
                    tagged(&updated.region[separator..], Some(block)),
                );
                assert_eq!(plain(&file), updated.bytes, "seed {seed}");
                recorded[held].1 = updated.region;
                // Later snapshots hold the old version.
                if before.last().is_none_or(|(id, _)| *id != block) {
                    before.clear();
                }
            }
            (1 | 2, Some(held)) => {
                let region = recorded[held].1.clone();
                let intact = match block::locate(&bytes, format, "fixture-toml", block) {
                    Located::Present(found) if bytes[..found.lines.end].ends_with(&region) => {
                        Some(found)
                    }
                    _ => None,
                };
                let Ok(got) = block::remove(&bytes, format, &region) else {
                    assert!(
                        intact.is_none(),
                        "seed {seed} {format:?}: refused {:?}",
                        text(&bytes)
                    );
                    continue;
                };
                let Some(found) = intact else {
                    panic!("seed {seed}: removed a region that is not there");
                };
                let case = format!(
                    "seed {seed} {format:?}: {:?} -> {:?}",
                    text(&bytes),
                    text(&got)
                );
                let at = found.lines.end - region.len();
                let cut = [&bytes[..at], &bytes[found.lines.end..]].concat();
                let version = found.marker.version;
                let as_written = block::insert(&cut, format, "fixture-toml", block, version, body)
                    .is_ok_and(|again| again.bytes == bytes);
                let separator = &region[..region.len() - found.lines.len()];
                assert_run_kept(
                    &file,
                    &got,
                    found.lines.clone(),
                    separator,
                    block,
                    as_written,
                    &case,
                );
                recorded.remove(held);
                if before.last().is_some_and(|(id, _)| *id == block) {
                    let (_, expected) = before.pop().unwrap();
                    assert_eq!(text(&got), text(&expected), "{case}");
                } else {
                    before.clear();
                }
                // The kept line end, if any, is the start of the separator.
                let kept = got.len() - (bytes.len() - region.len());
                file.drain(at + kept..at + region.len());
                assert_eq!(plain(&file), got, "{case}");
                removals += 1;
            }
            _ => {
                edit(&mut file, &mut random, &recorded);
                before.clear();
            }
        }
    }
    removals
}

#[test]
fn lf_file_without_tables_round_trip() {
    let original = b"# mine\nmodel = \"small\"\n";
    let added = add(original, Format::Toml, "core", KEYS);
    assert_found(&added, Format::Toml, "core");
    assert_eq!(added.bytes, [&original[..], &added.region].concat());
    assert!(
        added
            .region
            .starts_with(b"\n# >>> blindhunk:fixture-toml:core v1 blake3=")
    );
    assert!(!added.bytes.contains(&b'\r'));
    assert_eq!(
        check_would_be(&added.bytes, Format::Toml).map_err(|e| e.message),
        Ok(())
    );
    assert_eq!(take(&added.bytes, Format::Toml, &added.region), original);
    // A new file is LF and holds the block alone.
    let new = add(b"", Format::Toml, "core", KEYS);
    assert_eq!(new.bytes, new.region);
    assert!(new.region.starts_with(b"# >>> "));
    assert_eq!(take(&new.bytes, Format::Toml, &new.region), b"");
}

#[test]
fn malformed_markers_are_unverified() {
    for format in [Format::Markdown, Format::Toml] {
        let (adapter, id) = ids(format);
        let body = if format == Format::Toml { KEYS } else { TEXT };
        let block = text(&block::render(format, adapter, id, 1, body, "\n")).to_owned();
        let (start, rest) = block.split_once('\n').unwrap();
        let end = rest.lines().last().unwrap();
        let other = text(&block::render(format, "codex", "core", 1, "x = 1\n", "\n")).to_owned();
        let other_start = other.lines().next().unwrap();
        for bad in [
            format!("{start}\n"),
            format!("{end}\n"),
            rest.to_owned(),
            format!("{start}\nbody\n"),
            format!("{block}{block}"),
            format!("{block}\n{start}\n"),
            format!("{start}\n{block}{end}\n"),
            format!("{start}\n{other}{end}\n"),
            format!("{other_start}\n{block}"),
            format!("{block}{other_start}\n"),
            format!("{start} \n{rest}"),
            format!("  {block}"),
            format!("  {start}\n"),
            block.replacen(" v1 ", " v01 ", 1),
            block.replacen(" v1 ", " v4294967296 ", 1),
            block.replacen("blake3=", "blake3=Z", 1),
            block.replacen(">>> blindhunk:", ">>>blindhunk:", 1),
            block.replace(end, &end.replace(id, "other")),
            block.trim_end().to_owned(),
        ] {
            let got = block::locate(bad.as_bytes(), format, adapter, id);
            assert!(matches!(got, Located::Unverified(_)), "{bad:?}: {got:?}");
            assert!(
                block::insert(bad.as_bytes(), format, adapter, id, 1, body).is_err(),
                "{bad:?}"
            );
            assert!(
                block::remove(bad.as_bytes(), format, block.as_bytes()).is_err(),
                "{bad:?}"
            );
        }
        // No marker line at all is `Absent`, and an id is matched whole.
        let longer = block::render(format, adapter, &format!("{id}2"), 1, body, "\n");
        let longer_start = text(&longer).lines().next().unwrap().to_owned();
        for clean in [
            String::new(),
            "plain\n".into(),
            text(&longer).into(),
            longer_start,
        ] {
            let got = block::locate(clean.as_bytes(), format, adapter, id);
            assert_eq!(got, Located::Absent, "{clean:?}");
        }
        // A broken block still stops every write to the file.
        let broken = format!("{other_start}\n");
        assert!(block::insert(broken.as_bytes(), format, adapter, id, 1, body).is_err());
        // A body that carries markers is never written.
        assert!(block::insert(b"", format, adapter, id, 1, &other).is_err());
        assert!(block::insert(b"", format, adapter, id, 1, &block).is_err());
    }
    let unclosed = [
        &b"a = \"\"\"\n"[..],
        &block::render(Format::Toml, "fixture-toml", "core", 1, KEYS, "\n"),
    ]
    .concat();
    let got = block::locate(&unclosed, Format::Toml, "fixture-toml", "core");
    assert!(matches!(got, Located::Unverified(_)), "{got:?}");
    let got = block::locate(b"{}", Format::Json, "fixture-json", "main");
    assert!(matches!(got, Located::Unverified(_)), "{got:?}");
    assert!(block::insert(b"{}", Format::Json, "fixture-json", "main", 1, "x").is_err());
    // A long, hostile id does not reach the message whole or unescaped.
    let hostile = format!("# >>> blindhunk:{}\u{1b}[2J\n", "a".repeat(10_000));
    let why = block::markers(hostile.as_bytes(), Format::Toml).unwrap_err();
    assert!(why.len() < 300 && !why.contains('\u{1b}'), "{}", why.len());
}

#[test]
fn a_file_that_is_not_plain_text_is_never_edited() {
    let added = add(b"# T\n", Format::Markdown, "main", TEXT);
    let utf16 = |text: &str, bytes: fn(u16) -> [u8; 2]| -> Vec<u8> {
        text.encode_utf16().flat_map(bytes).collect()
    };
    let installed = text(&added.bytes);
    let marked = format!("\u{feff}{installed}");
    let refused_for = |bytes: &[u8], why: &str| {
        let got = block::markers(bytes, Format::Markdown).expect_err(why);
        assert!(got.contains(why), "{why}: {got}");
        assert!(block::insert(bytes, Format::Markdown, "agents-md", "main", 1, TEXT).is_err());
        assert!(block::remove(bytes, Format::Markdown, &added.region).is_err());
        assert!(refused(bytes, Format::Markdown).contains(why), "{why}");
        block::locate(bytes, Format::Markdown, "agents-md", "main")
    };
    for (bytes, why) in [
        (
            installed.replace('\n', "\r").into_bytes(),
            "carriage return",
        ),
        (utf16(&marked, u16::to_le_bytes), "UTF-8"),
        (utf16(&marked, u16::to_be_bytes), "UTF-8"),
        (utf16(installed, u16::to_le_bytes), "NUL"),
        (utf16(installed, u16::to_be_bytes), "NUL"),
    ] {
        let got = refused_for(&bytes, why);
        assert!(matches!(got, Located::Unverified(_)), "{why}: {got:?}");
    }
    // Without the whole id in it such a file is `Absent`, and still never edited.
    let longer = installed
        .replace("agents-md:main", "agents-md:main2")
        .replace('\n', "\r");
    for (bytes, why) in [
        (longer.into_bytes(), "carriage return"),
        (b"a\rb\n".to_vec(), "carriage return"),
        (b"a\r\nb\rc\n".to_vec(), "carriage return"),
        (
            installed
                .replace("agents-md:main", "agents-md:main-x")
                .replace('\n', "\r")
                .into_bytes(),
            "carriage return",
        ),
        (
            installed
                .replace("agents-md:main", "agents-md:main_x")
                .replace('\n', "\r")
                .into_bytes(),
            "carriage return",
        ),
        (b"text\r".to_vec(), "carriage return"),
        (b"a\0\n\0".to_vec(), "NUL"),
        (b"caf\xe9\n".to_vec(), "UTF-8"),
        (utf16("\u{feff}# notes\n", u16::to_le_bytes), "UTF-8"),
    ] {
        assert_eq!(refused_for(&bytes, why), Located::Absent, "{bytes:?}");
    }
    let cr = [b"a = 1\r", &add(b"", Format::Toml, "core", KEYS).bytes[..]].concat();
    let got = block::locate(&cr, Format::Toml, "fixture-toml", "core");
    assert!(matches!(got, Located::Unverified(_)), "{got:?}");
}

#[test]
fn body_digest_mismatch_is_unverified() {
    let added = add(b"# t\n", Format::Markdown, "main", TEXT);
    let edited = text(&added.bytes).replace("doctor", "doctors");
    let got = block::locate(edited.as_bytes(), Format::Markdown, "agents-md", "main");
    let Located::Unverified(why) = got else {
        panic!("{got:?}");
    };
    assert!(why.contains("agents-md:main"), "{why}");
    assert!(block::remove(edited.as_bytes(), Format::Markdown, &added.region).is_err());
    let v2 = block::render(Format::Markdown, "agents-md", "main", 2, TEXT, "\n");
    assert!(block::replace(edited.as_bytes(), Format::Markdown, &added.region, &v2).is_err());
    // A converted line end is a changed body.
    let crlf = text(&added.bytes).replace('\n', "\r\n");
    let got = block::locate(crlf.as_bytes(), Format::Markdown, "agents-md", "main");
    assert!(matches!(got, Located::Unverified(_)), "{got:?}");
    // A newer version with a true digest is found; its version is the caller's to judge.
    let newer = block::render(Format::Toml, "codex", "core", 99, "a = 1\n", "\n");
    let got = block::locate(&newer, Format::Toml, "codex", "core");
    assert!(
        matches!(&got, Located::Present(r) if r.marker.version == 99),
        "{got:?}"
    );
    let codex = fixture("homes/customized/.codex/config.toml");
    let found = block::markers(&codex, Format::Toml).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(
        (
            found[0].marker.adapter.as_str(),
            found[0].marker.block.as_str()
        ),
        ("codex", "core")
    );
    let got = block::locate(&codex, Format::Toml, "codex", "core");
    assert!(matches!(got, Located::Unverified(_)), "{got:?}");
}

#[test]
fn would_be_parse_refuses_duplicates_per_format() {
    let added = add(b"blindhunk_mcp = false\n", Format::Toml, "core", KEYS);
    let why = refused(&added.bytes, Format::Toml);
    assert!(why.contains("`blindhunk_mcp`"), "{why}");
    // The key is named also when it stands inside a table below the block.
    let added = add(b"[hooks]\nx = 1\n", Format::Toml, "hooks", HOOKS);
    let why = refused(&added.bytes, Format::Toml);
    assert!(why.contains("`hooks`"), "{why}");
    for (bytes, name) in [
        (&b"[a]\nx = 1\n[a]\ny = 2\n"[..], "a"),
        (b"[t]\nkey = 1\nkey = 2\n", "key"),
    ] {
        let why = refused(bytes, Format::Toml);
        assert!(why.contains(&format!("`{name}`")), "{why}");
    }
    let why = refused(b"token = hunter2\n", Format::Toml);
    assert!(!why.contains("hunter2"), "{why}");
    refused(b"a = \"\xff\"\n", Format::Toml);
    let hooks = add(
        b"[[hooks]]\nevent = \"mine\"\n",
        Format::Toml,
        "hooks",
        HOOKS,
    );
    assert_eq!(
        check_would_be(&hooks.bytes, Format::Toml).map_err(|e| e.message),
        Ok(())
    );

    for (json, name) in [
        (r#"{"a": 1, "a": 2}"#, "a"),
        (r#"{"x": [0, {"y": {"k": 1, "k": 1}}]}"#, "x[].y.k"),
        (r#"[{"a": 1, "\u0061": 2}]"#, "[].a"),
    ] {
        let why = refused(json.as_bytes(), Format::Json);
        assert!(why.contains(&format!("`{name}`")), "{json}: {why}");
        assert!(json_without_duplicates(json.as_bytes()).is_err());
    }
    for bad in ["{} {}", "{", ""] {
        refused(bad.as_bytes(), Format::Json);
    }
    refused("[".repeat(100_000).as_bytes(), Format::Json);
    let value = json_without_duplicates(br#"{"a": [{"k": 1}, {"k": 2}], "b": {"a": null}}"#);
    assert_eq!(value.unwrap()["a"][1]["k"], 2);
    let long = format!(r#"{{"{0}\n": 1, "{0}\n": 2}}"#, "k".repeat(5_000));
    let why = refused(long.as_bytes(), Format::Json);
    assert!(why.len() < 400 && !why.contains('\n'), "{}", why.len());

    let block = block::render(Format::Markdown, "agents-md", "main", 1, TEXT, "\n");
    let why = refused(&[&block[..], b"\n", &block].concat(), Format::Markdown);
    assert!(why.contains("agents-md:main"), "{why}");
}

fn assert_parses(bytes: &[u8]) {
    let got = check_would_be(bytes, Format::Toml).map_err(|e| e.message);
    assert_eq!(got, Ok(()), "{:?}", text(bytes));
}

#[test]
fn would_be_check_reads_where_the_keys_ended_up() {
    // The user puts a table header above an installed key block; the next update is refused.
    let added = add(b"a = 1\n", Format::Toml, "core", KEYS);
    let v2 = block::render(Format::Toml, "fixture-toml", "core", 2, KEYS, "\n");
    for (header, name) in [
        ("[t]\nk = 1\n", "`blindhunk_mcp`"),
        ("[[t]]\n", "`blindhunk_mcp`"),
        // The user's own key of the same name at the top does not stand in for the block's.
        ("blindhunk_mcp = false\n[t]\n", "`blindhunk_mcp`"),
        // Nor do the user's equal values.
        (
            "blindhunk_version = 1\nblindhunk_mcp = true\n[t]\n",
            "`blindhunk_",
        ),
    ] {
        let edited = text(&added.bytes).replacen("# >>>", &format!("{header}# >>>"), 1);
        let updated = block::replace(edited.as_bytes(), Format::Toml, &added.region, &v2).unwrap();
        let why = refused(&updated.bytes, Format::Toml);
        assert!(
            why.contains(name) && why.contains("inside a table"),
            "{header}: {why}"
        );
    }
}

#[test]
fn would_be_check_accepts_what_the_user_may_add() {
    // A sub-table that the user adds to the block's last list entry is no collision.
    let hooks = add(b"a = 1\n", Format::Toml, "hooks", HOOKS);
    assert_parses(&[&hooks.bytes[..], b"[hooks.extra]\nz = 1\n"].concat());
    // A table below a table of the user is none either.
    assert_parses(&add(b"[a]\nx = 1\n", Format::Toml, "server", "[a.b]\ny = 1\n").bytes);
}

#[test]
fn would_be_check_names_the_shared_key() {
    for (original, body, name) in [
        ("mcp = {a = 1}\n", "[mcp.blindhunk]\nk = 1\n", "mcp"),
        ("[a]\nb = 1\n", "[a]\nb = 2\n", "a.b"),
        ("[blindhunk_mcp.x]\n", KEYS, "blindhunk_mcp"),
        ("[x]\na = 1\n", "[x]\nb = 1\n", "x"),
        ("[a.x]\na = 1\n", "[a.x]\nb = 1\n", "a.x"),
        ("hooks = [{ event = \"mine\" }]\n", HOOKS, "hooks"),
        // Lists of tables that both sides may extend are not the shared key.
        (
            "[[hooks]]\n[zz]\nk = 1\n",
            "[[hooks]]\ne = 1\n\n[zz]\nk = 2\n",
            "zz.k",
        ),
    ] {
        let added = add(original.as_bytes(), Format::Toml, "core", body);
        let why = refused(&added.bytes, Format::Toml);
        assert!(
            why.contains(&format!("`{name}` is already defined")),
            "{original:?}: {why}"
        );
    }
}

#[test]
fn would_be_check_places_lists_and_inline_tables() {
    let render = |block, body| block::render(Format::Toml, "fixture-toml", block, 1, body, "\n");
    // The user's text, the block's body, what stands between it and a second block, its body.
    for (head, body, middle, second, name) in [
        (
            "[[hooks]]\ne = 7\n",
            "hooks = [{ e = 1 }]\n",
            "",
            "",
            "hooks",
        ),
        ("k = [1]\n[t]\n", "k = []\n", "", "", "k"),
        ("k = {a=1}\n[t]\n", "k = {}\n", "", "", "k"),
        ("[[l]]\n[t]\n", "l = [{ A = 1 }]\n", "", "", "l"),
        ("a.x = 1\n[t]\n", "a.b = 1\n", "", "", "a.b"),
        ("x = [2]\n[t]\n", "x = [1]\n", "", "", "x"),
        ("", "p = 1\n", "[t]\n", "q = 1\n", "q"),
        // The key of the body is defined again after the block, at a later position.
        ("[t]\n", "p = 1\n", "[p]\nk = 1\n", "", "p"),
        // The user's table repeats the start of the body's dotted key.
        ("[b]\n", "b.b = []\n", "", "", "b.b"),
        ("[b]\n", "b.b = { a = 1 }\n", "", "", "b.b"),
        ("[b]\n", "b.b = 1\n", "", "", "b.b"),
        ("[a.b]\n", "a.b.a = 1\n", "", "", "a.b.a"),
        // Written `[[`, but not a list of tables.
        ("k = [1]\n[t]\n", "k = [[1]]\n", "", "", "k"),
        ("k = [1]\n[t]\n", "k = [[1], { a = 1 }]\n", "", "", "k"),
    ] {
        let mut file = [head.as_bytes(), &render("core", body)].concat();
        file.extend_from_slice(middle.as_bytes());
        if !second.is_empty() {
            file.extend(render("hooks", second));
        }
        let why = refused(&file, Format::Toml);
        assert!(
            why.contains(&format!("`{name}` is not where")),
            "{head:?} {body:?}: {why}"
        );
    }
    // Well placed, the same bodies are accepted.
    for body in [
        "b.b = []\n",
        "b.b = { a = 1 }\n",
        "b.b = 1\n",
        "a.b.a = 1\n",
        "k = [[1]]\n",
        "k = [[1], { a = 1 }]\n",
    ] {
        for (head, eol) in [("", "\n"), ("\u{feff}# é\r\n", "\r\n")] {
            let block = block::render(Format::Toml, "fixture-toml", "core", 1, body, eol);
            assert_parses(&[head.as_bytes(), &block, b"[t]\n"].concat());
        }
    }
    // The body parses only with what the user wrote after the block.
    let file = [&render("core", "x = [")[..], b"]\n"].concat();
    let why = refused(&file, Format::Toml);
    assert!(why.contains("does not parse on its own"), "{why}");
}

#[test]
fn would_be_check_names_every_shape_of_shared_key() {
    for (original, body, second, name) in [
        (
            "[a.x]\n[zz]\nk = 1\n",
            "[a]\nk = 1\n\n[zz]\nk = 2\n",
            "",
            "zz.k",
        ),
        (
            "[a]\nz = 1\n[zz]\nk = 1\n",
            "[a.b]\ny = 1\n\n[zz]\nk = 2\n",
            "",
            "zz.k",
        ),
        ("[[hooks]]\n", "hooks = [1]\n", "", "hooks"),
        ("[[hooks]]\n", "hooks = [[1]]\n", "", "hooks"),
        ("hooks = [[1]]\n", "[[hooks]]\ne = 1\n", "", "hooks"),
        ("hooks = [{ event = \"m\" }]\n", "k = 1\n", HOOKS, "hooks"),
        ("[m.b.env]\n", "[m.b]\nenv = { A = 1 }\n", "", "m.b.env"),
        ("[[m.b.l]]\n", "[m.b]\nl = [{ A = 1 }]\n", "", "m.b.l"),
    ] {
        let mut file = add(original.as_bytes(), Format::Toml, "core", body).bytes;
        if !second.is_empty() {
            file = add(&file, Format::Toml, "hooks", second).bytes;
        }
        let why = refused(&file, Format::Toml);
        assert!(
            why.contains(&format!("`{name}` is already defined")),
            "{original:?} {body:?}: {why}"
        );
    }
}

#[test]
fn would_be_error_holds_no_value() {
    // The parser's own message can carry a value; a value never reaches the error.
    let why = refused(b"token = 99999999999999999999999\n", Format::Toml);
    assert!(!why.contains("9999") && why.contains("line 1"), "{why}");
    // A message that quotes no value stays the parser's own.
    for (file, says) in [(&br#"a = "\uD800""#[..], "unicode"), (b"a = \n", "quoted")] {
        let why = refused(file, Format::Toml);
        assert!(why.contains(says), "{why}");
    }
}

#[test]
fn would_be_check_refuses_repeated_ids_and_escapes_keys() {
    let block = block::render(Format::Toml, "fixture-toml", "hooks", 1, HOOKS, "\n");
    let why = refused(&[&block[..], b"\n", &block].concat(), Format::Toml);
    assert!(why.contains("a second block with the same id"), "{why}");
    let why = refused(br#"{"\u001b[2J": 1, "\u001b[2J": 2}"#, Format::Json);
    assert!(!why.contains('\u{1b}') && why.contains("[2J"), "{why:?}");
}

#[test]
fn unicode_path_and_eol_detection() {
    for (bytes, eol) in [
        (&b""[..], "\n"),
        (b"a", "\n"),
        (b"\n", "\n"),
        (b"\r\n", "\r\n"),
        (b"a\r\nb\n", "\r\n"),
        (b"a\nb\r\n", "\n"),
        (b"a\rb\n", "\n"),
    ] {
        assert_eq!(block::eol(bytes), eol, "{bytes:?}");
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("домой ü 家");
    copy_fixture("homes/customized", &home);
    let original = probe::read(&home, ".codex/config.toml").unwrap();
    let path = home.join(".codex/config.toml");
    let added = block::insert(&original, Format::Toml, "fixture-toml", "core", 1, KEYS).unwrap();
    fs::write(&path, &added.bytes).unwrap();
    let read = probe::read(&home, ".codex/config.toml").unwrap();
    assert_eq!(read, added.bytes);
    fs::write(&path, take(&read, Format::Toml, &added.region)).unwrap();
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn probe_refuses_links_special_files_and_oversized_files() {
    const REL: &str = ".codex/config.toml";
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("config.toml"), "secret = 1\n").unwrap();
    let case = |name: &str, make: &dyn Fn(&Path)| {
        let home = dir.path().join(name);
        fs::create_dir(&home).unwrap();
        make(&home);
        probe::read(&home, REL)
    };
    let got = case("absent", &|_| {});
    assert!(matches!(got, Err(ProbeError::Missing)), "{got:?}");
    let got = case("parent-link", &|h| {
        symlink(&outside, h.join(".codex")).unwrap()
    });
    assert!(matches!(got, Err(ProbeError::Symlink)), "{got:?}");
    let got = case(
        "file-link",
        &in_codex(|p| symlink(outside.join("config.toml"), p).unwrap()),
    );
    assert!(matches!(got, Err(ProbeError::Symlink)), "{got:?}");
    let got = case(
        "dangling",
        &in_codex(|p| symlink("/nonexistent", p).unwrap()),
    );
    assert!(matches!(got, Err(ProbeError::Symlink)), "{got:?}");
    let got = case("directory", &in_codex(|p| fs::create_dir(p).unwrap()));
    assert!(matches!(got, Err(ProbeError::NotRegular)), "{got:?}");
    let got = case("parent-file", &|h| fs::write(h.join(".codex"), "").unwrap());
    assert!(matches!(got, Err(ProbeError::NotRegular)), "{got:?}");
    let got = case(
        "fifo",
        &in_codex(|p| {
            let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
            // SAFETY: `c` is a NUL-terminated path that lives across the call.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        }),
    );
    assert!(matches!(got, Err(ProbeError::NotRegular)), "{got:?}");
    let got = case(
        "big",
        &in_codex(|p| fs::write(p, vec![b'x'; (1 << 20) + 1]).unwrap()),
    );
    assert!(matches!(got, Err(ProbeError::TooLarge)), "{got:?}");
    let got = case(
        "limit",
        &in_codex(|p| fs::write(p, vec![b'x'; 1 << 20]).unwrap()),
    );
    assert_eq!(got.unwrap().len(), 1 << 20);
    // The home itself may be a link; only what is below it may not.
    symlink(dir.path().join("limit"), dir.path().join("home-link")).unwrap();
    assert!(probe::read(&dir.path().join("home-link"), REL).is_ok());
}

/// Puts `make` at the probe path, below a real `.codex` directory.
fn in_codex(make: impl Fn(&Path)) -> impl Fn(&Path) {
    move |home: &Path| {
        fs::create_dir(home.join(".codex")).unwrap();
        make(&home.join(".codex/config.toml"));
    }
}

/// `lines` joined with the chosen line ends: LF, CRLF, or alternating from either.
fn joined(lines: &str, ends: usize) -> String {
    let mut out = String::new();
    for (n, line) in lines.split_inclusive('\n').enumerate() {
        let crlf = ends == 1 || (ends > 1 && n % 2 == ends - 2);
        match line.strip_suffix('\n') {
            Some(line) => out = out + line + if crlf { "\r\n" } else { "\n" },
            None => out.push_str(line),
        }
    }
    out
}

fn variants(documents: &[&str]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for document in documents {
        for ends in 0..4 {
            for (bom, last) in [("", ""), ("", "\n"), ("\u{feff}", ""), ("\u{feff}", "\n")] {
                let document = joined(&format!("{document}{last}"), ends);
                out.push(format!("{bom}{document}").into_bytes());
            }
        }
    }
    out
}

fn table(bytes: &[u8]) -> toml::Table {
    toml::from_str(text(bytes)).unwrap_or_else(|e| panic!("{e}: {:?}", text(bytes)))
}

fn merged(mut base: toml::Table, add: toml::Table) -> toml::Table {
    for (key, value) in add {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Array(old)), toml::Value::Array(new)) => old.extend(new),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
    base
}

/// Truncated files never panic `locate`, and are never `Present` without the whole region.
fn assert_truncations(added: &Edited, format: Format, block: &str) {
    let Located::Present(whole) = block::locate(&added.bytes, format, ids(format).0, block) else {
        panic!("not present");
    };
    for cut in 0..whole.lines.end {
        let got = block::locate(&added.bytes[..cut], format, ids(format).0, block);
        assert!(!matches!(got, Located::Present(_)), "cut at {cut}: {got:?}");
    }
}

#[test]
fn generated_originals_round_trip() {
    let toml_documents = [
        "",
        "\n\n",
        "a = 1",
        "# only a comment",
        "[t]\nk = 2",
        "a = 1\n[t]\nk = 2",
        "a = 1\n\n  [t]\nk = 2\n",
        "s = \"\"\"\n[x]\n# >>> blindhunk:fixture-toml:core v1 blake3=0 >>>\n\\\"\"\"\n\"\"\"\n[t]\nk = 1",
        "s = '''\n[x]\n# <<< blindhunk:fixture-toml:core <<<\n'''",
        "note = \"# >>> blindhunk:fixture-toml:core v1 >>>\" # \"\"\" [x]\n[t]",
        "m = [\n  [1, 2],\n  # ]\n  [\"]\"],\n]\ni = { s = '[' }\n[t]\nk = 1",
        "q = \"\"\"a\"\"\"\"\nr = \"\"\"\"\"\"\n[t]",
        "## >>> blindhunk:fixture-toml:core\n[[hooks]]\nevent = \"mine\"",
        "s = \"\"\"\\\n  [x] \"\"\"\nk = \"\\\"[\"\n[t]",
    ];
    let codex = format!(
        "```\n<!-- >>> blindhunk:codex:core v1 blake3={} >>> -->\nx\n<!-- <<< blindhunk:codex:core <<< -->\n```",
        "0".repeat(64)
    );
    let markdown_documents = [
        "",
        "\n\n",
        "# Title",
        "# Title\n\ntext\n",
        "```toml\n# >>> blindhunk:agents-md:main v1 blake3=0 >>>\n```",
        "use `<!-- >>> blindhunk:agents-md:main` here\n> <!-- >>> blindhunk:agents-md:main v1 -->",
        "```\nunterminated fence",
        codex.as_str(),
    ];
    // A carriage return without a line feed: never edited.
    for original in variants(&["a\rlone\r"]) {
        assert!(block::insert(&original, Format::Markdown, "agents-md", "main", 1, TEXT).is_err());
        let got = block::locate(&original, Format::Markdown, "agents-md", "main");
        assert_eq!(got, Located::Absent);
    }
    let mut count = 0;
    for original in variants(&markdown_documents) {
        let added = add(&original, Format::Markdown, "main", TEXT);
        assert_found(&added, Format::Markdown, "main");
        assert!(added.bytes.starts_with(&original));
        assert_eq!(
            check_would_be(&added.bytes, Format::Markdown).map_err(|e| e.message),
            Ok(())
        );
        assert_eq!(
            take(&added.bytes, Format::Markdown, &added.region),
            original
        );
        count += 1;
    }
    for original in variants(&toml_documents) {
        let old = table(&original);
        for (block, body) in [("core", KEYS), ("hooks", HOOKS)] {
            let added = add(&original, Format::Toml, block, body);
            assert_found(&added, Format::Toml, block);
            let ok = check_would_be(&added.bytes, Format::Toml).map_err(|e| e.message);
            assert_eq!(ok, Ok(()), "{:?}", text(&added.bytes));
            let expected = merged(old.clone(), table(body.as_bytes()));
            assert_eq!(table(&added.bytes), expected, "{:?}", text(&added.bytes));
            assert_eq!(take(&added.bytes, Format::Toml, &added.region), original);
        }
        let core = add(&original, Format::Toml, "core", KEYS);
        let both = add(&core.bytes, Format::Toml, "hooks", HOOKS);
        let expected = merged(merged(old, table(KEYS.as_bytes())), table(HOOKS.as_bytes()));
        assert_eq!(table(&both.bytes), expected);
        let hooks = add(&original, Format::Toml, "hooks", HOOKS);
        let late = add(&hooks.bytes, Format::Toml, "core", KEYS);
        // Newest first is exact in both insert orders. In the other order each removal leaves at
        // most one line end more.
        for (bytes, newest, oldest, alone) in
            [(&both, &both, &core, &hooks), (&late, &late, &hooks, &core)]
        {
            let one = take(&bytes.bytes, Format::Toml, &newest.region);
            let none = take(&one, Format::Toml, &oldest.region);
            assert_eq!(text(&none), text(&original), "{:?}", text(&bytes.bytes));
            let one = take(&bytes.bytes, Format::Toml, &oldest.region);
            assert_plus_line_ends(&one, &alone.bytes, 1);
            assert_plus_line_ends(&take(&one, Format::Toml, &newest.region), &original, 1);
        }
        count += 1;
    }
    assert_eq!(count, 16 * (8 + 14));
    let markdown = add(b"a", Format::Markdown, "main", TEXT);
    assert_truncations(&markdown, Format::Markdown, "main");
    let toml = add(b"a = 1\n[t]\n", Format::Toml, "core", KEYS);
    assert_truncations(&toml, Format::Toml, "core");
}

/// Runs `work` on a 2 MiB stack, the one of a spawned thread.
fn on_small_stack(work: impl FnOnce() + Send + 'static) {
    let thread = std::thread::Builder::new().stack_size(2 << 20);
    thread.spawn(work).unwrap().join().unwrap();
}

/// A host file may nest 80 levels; deeper ones are refused before anything recurses into them.
#[test]
fn would_be_check_refuses_deep_nesting_on_a_small_stack() {
    on_small_stack(|| {
        let key = |n: usize| vec!["a"; n].join(".");
        let block = |body: &str| block::render(Format::Toml, "fixture-toml", "core", 1, body, "\n");
        let fits = format!("{} = [{{ b = 1 }}]\n", key(78));
        assert_parses(fits.as_bytes());
        let over = format!("{} = [{{ b.c = 1 }}]\n", key(78));
        assert!(refused(over.as_bytes(), Format::Toml).contains("80 levels"));
        // 80 inline tables, each under 80 dotted keys: the most the parser takes.
        let open = format!("{{{}=", key(80)).repeat(80);
        let deep = format!("{open}1{}", "}".repeat(80));
        for file in [
            format!("x = {deep}\n").into_bytes(),
            format!("x = {deep}\nx = {deep}\n").into_bytes(),
            format!("x = {deep}\ny = \n").into_bytes(),
            // The shared key is sought in a deep file and in a deep block body.
            [
                format!("k = 1\nx = {deep}\n").into_bytes(),
                block("k = 2\n"),
            ]
            .concat(),
            [
                b"k = 1\n".to_vec(),
                block(&format!("k = 2\ny = {deep}\ny = {deep}\n")),
            ]
            .concat(),
        ] {
            refused(&file, Format::Toml);
        }
        refused("[".repeat(100_000).as_bytes(), Format::Json);
    });
}
