use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use blindhunk_cli::native;
use blindhunk_core::report::{CheckStatus, ErrorClass, MismatchKind, Report, Stage, State};
use serde_json::Value;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");
const FORBIDDEN_TOKENS: [&str; 5] = ["Command", "TcpStream", "UdpSocket", "libc", "runner"];

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn native_root() -> PathBuf {
    manifest_dir().join("../../fixtures/retry/native")
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A scratch directory holding `copy/` (the native fixture tree) next to the temp root.
fn temp_copy() -> (TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let copy = tmp.path().join("copy");
    copy_tree(&native_root(), &copy);
    (tmp, copy)
}

fn edit(path: &Path, from: &str, to: &str) {
    let text = fs::read_to_string(path).unwrap();
    assert!(text.contains(from), "{} lacks `{from}`", path.display());
    fs::write(path, text.replace(from, to)).unwrap();
}

fn demo_dir(dir: &Path, extra: &[&str]) -> Output {
    let home = tempfile::tempdir().unwrap();
    Command::new(BIN)
        .env("BLINDHUNK_HOME", home.path())
        .args([
            "demo",
            "--runtime",
            "native",
            "--format",
            "json",
            "--fixture-dir",
        ])
        .arg(dir)
        .args(extra)
        .output()
        .unwrap()
}

fn report(out: &Output) -> Report {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "not a report: {e}\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn embedded_report() -> Report {
    let out = Command::new(BIN)
        .env("BLINDHUNK_HOME", tempfile::tempdir().unwrap().path())
        .args(["demo", "--runtime", "native", "--format", "json"])
        .output()
        .unwrap();
    report(&out)
}

#[test]
fn mutated_candidate_changes_evidence_and_exits_one() {
    let (_tmp, copy) = temp_copy();
    edit(
        &copy.join("production/candidate/retries.bhx"),
        "let count = value or 3",
        "let count = if value == null then 3 else value",
    );
    let out = demo_dir(&copy, &[]);
    assert_eq!(out.status.code(), Some(1));
    let (base, got) = (embedded_report(), report(&out));
    let differing: Vec<&str> = base
        .matrix
        .cells
        .iter()
        .zip(&got.matrix.cells)
        .filter(|(a, b)| {
            (a.passed, a.total, &a.failing_test_ids) != (b.passed, b.total, &b.failing_test_ids)
        })
        .map(|(a, _)| a.cell_id.as_str())
        .collect();
    assert!(differing.contains(&"old@candidate"), "{differing:?}");
    let findings = |r: &Report| -> Vec<String> {
        r.stages
            .iter()
            .flat_map(|s| &s.findings)
            .map(|f| f.id.clone())
            .collect()
    };
    assert_ne!(findings(&base), findings(&got));
    assert!(!got.expectation.matched);
    for cell in &differing {
        assert!(
            got.expectation
                .mismatches
                .iter()
                .any(|m| m.kind == MismatchKind::Cell && m.id == *cell),
            "{cell} not listed in {:?}",
            got.expectation.mismatches
        );
    }
}

#[test]
fn fixture_dir_refused_for_external_runtimes() {
    let home = tempfile::tempdir().unwrap();
    for runtime in ["python", "typescript"] {
        let out = Command::new(BIN)
            .env("BLINDHUNK_HOME", home.path())
            .args(["demo", "--runtime", runtime, "--fixture-dir"])
            .arg(native_root())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{runtime}: {err}");
        assert!(out.stdout.is_empty());
        assert!(
            err.contains("native-only") && err.contains("controlled"),
            "{err}"
        );
    }
}

#[test]
fn fixture_dir_rejects_unsafe_entries() {
    let big = vec![b'x'; (1 << 20) + 1];
    type Case = (&'static str, &'static [&'static str], Box<dyn Fn(&Path)>);
    let mut cases: Vec<Case> = vec![
        (
            "1 MiB",
            &[],
            Box::new(move |d| fs::write(d.join("big.bin"), &big).unwrap()),
        ),
        (
            "256 entries",
            &[],
            Box::new(|d| {
                fs::create_dir(d.join("many")).unwrap();
                for i in 0..257 {
                    fs::write(d.join(format!("many/{i}")), "x").unwrap();
                }
            }),
        ),
        (
            "stay inside",
            &["--variant", "mixed-block"],
            Box::new(|d| {
                edit(
                    &d.join("fixture.toml"),
                    "variants/mixed-block/production/candidate/retries.bhx",
                    "../outside.bhx",
                )
            }),
        ),
        (
            "stay inside",
            &[],
            Box::new(|d| {
                edit(
                    &d.join("fixture.toml"),
                    "contracts/retry-preserve-zero.toml",
                    "/etc/passwd",
                )
            }),
        ),
        (
            "stay inside",
            &[],
            Box::new(|d| {
                edit(
                    &d.join("fixture.toml"),
                    "contracts/retry-preserve-zero.toml",
                    "contracts/../../outside.toml",
                )
            }),
        ),
        (
            "stay inside",
            &["--variant", "removed-contract"],
            Box::new(|d| {
                edit(
                    &d.join("fixture.toml"),
                    "contracts = []",
                    "contracts = [\"/etc/hostname\"]",
                )
            }),
        ),
    ];
    cases.push((
        "duplicate",
        &[],
        Box::new(|d| {
            let one = "\"contracts/retry-preserve-zero.toml\"";
            edit(&d.join("fixture.toml"), one, &format!("{one}, {one}"));
        }),
    ));
    cases.push((
        "duplicate",
        &[],
        Box::new(|d| {
            let one = "\"contracts/retry-preserve-zero.toml\"";
            fs::copy(
                d.join("contracts/retry-preserve-zero.toml"),
                d.join("contracts/again.toml"),
            )
            .unwrap();
            edit(
                &d.join("fixture.toml"),
                one,
                &format!("{one}, \"contracts/again.toml\""),
            );
        }),
    ));
    cases.push((
        "duplicate",
        &[],
        Box::new(|d| {
            let one = "\"contracts/retry-preserve-zero.toml\"";
            edit(
                &d.join("fixture.toml"),
                one,
                &format!("{one}, \"contracts//retry-preserve-zero.toml/\""),
            );
        }),
    ));
    cases.push((
        "more than 256 probe inputs",
        &[],
        Box::new(|d| {
            let probes: Vec<String> = (0..257).map(|i| format!("\"{i}\"")).collect();
            edit(
                &d.join("fixture.toml"),
                "[\"null\", \"0\", \"1\", \"2\", \"4\", \"5\", \"9\"]",
                &format!("[{}]", probes.join(", ")),
            );
        }),
    ));
    cases.push((
        "more than 256 probe inputs",
        &[],
        Box::new(|d| {
            let probes = vec!["\"0\""; 4_000].join(", ");
            edit(
                &d.join("fixture.toml"),
                "[\"null\", \"0\", \"1\", \"2\", \"4\", \"5\", \"9\"]",
                &format!("[{probes}]"),
            );
        }),
    ));
    cases.push((
        "more than 256 cases",
        &[],
        Box::new(|d| {
            let mut text =
                fs::read_to_string(d.join("contracts/retry-preserve-zero.toml")).unwrap();
            for i in 0..256 {
                text.push_str(&format!(
                    "\n[[cases]]\ncase_id = \"c{i}\"\nargs = [{}]\nexpect = 0\n",
                    i + 10
                ));
            }
            fs::write(d.join("contracts/retry-preserve-zero.toml"), text).unwrap();
        }),
    ));
    cases.push((
        "more than 256 probe inputs",
        &[],
        Box::new(|d| {
            // 7 manifest probes, 250 distinct contract cases: the merged probe list exceeds the cap.
            let mut text =
                fs::read_to_string(d.join("contracts/retry-preserve-zero.toml")).unwrap();
            for i in 0..250 {
                text.push_str(&format!(
                    "\n[[cases]]\ncase_id = \"c{i}\"\nargs = [{}]\nexpect = 0\n",
                    i + 10
                ));
            }
            fs::write(d.join("contracts/retry-preserve-zero.toml"), text).unwrap();
        }),
    ));
    cases.push((
        "more than 256 rollback units",
        &[],
        Box::new(|d| {
            let prog = |v: u32| {
                let lets: String = (0..300).map(|i| format!("let a{i} = {v}\n")).collect();
                format!("fn retries(value)\n{lets}a0\n")
            };
            for (name, v) in [("base", 1), ("candidate", 2), ("corrected", 1)] {
                fs::write(d.join(format!("production/{name}/retries.bhx")), prog(v)).unwrap();
            }
        }),
    ));
    cases.push((
        "more than 256 rollback units",
        &[],
        Box::new(|d| {
            let prog = |v: u32| {
                let lets: String = (0..30_000).map(|i| format!("let a{i} = {v}\n")).collect();
                format!("fn retries(value)\n{lets}a0\n")
            };
            for (name, v) in [("base", 1), ("candidate", 2), ("corrected", 1)] {
                fs::write(d.join(format!("production/{name}/retries.bhx")), prog(v)).unwrap();
            }
        }),
    ));
    cases.push((
        "more than 256 probe inputs",
        &[],
        Box::new(|d| {
            // 230 contract files of 256 distinct cases each: the merge must stop at the cap.
            let paths: Vec<String> = (0..230)
                .map(|f| format!("\"contracts/m{f}.toml\""))
                .collect();
            edit(
                &d.join("fixture.toml"),
                "\"contracts/retry-preserve-zero.toml\"",
                &paths.join(", "),
            );
            for f in 0..230 {
                let mut text = format!("id = \"m{f}\"\ntext = \"t\"\n");
                for j in 0..256 {
                    let n = f * 256 + j + 100;
                    text.push_str(&format!(
                        "\n[[cases]]\ncase_id = \"c{n}\"\nargs = [{n}]\nexpect = 0\n"
                    ));
                }
                fs::write(d.join(format!("contracts/m{f}.toml")), text).unwrap();
            }
        }),
    ));
    cases.push((
        "rollback units",
        &[],
        Box::new(|d| {
            // 200 units x (7 probes + 100 distinct oracle args) is under the unit cap but over the work cap.
            let mut text =
                fs::read_to_string(d.join("contracts/retry-preserve-zero.toml")).unwrap();
            for i in 0..100 {
                text.push_str(&format!(
                    "\n[[cases]]\ncase_id = \"w{i}\"\nargs = [{}]\nexpect = 0\n",
                    i + 10
                ));
            }
            fs::write(d.join("contracts/retry-preserve-zero.toml"), text).unwrap();
            let prog = |v: u32| {
                let lets: String = (0..200).map(|i| format!("let a{i} = {v}\n")).collect();
                format!("fn retries(value)\n{lets}a0\n")
            };
            for (name, v) in [("base", 1), ("candidate", 2), ("corrected", 1)] {
                fs::write(d.join(format!("production/{name}/retries.bhx")), prog(v)).unwrap();
            }
        }),
    ));
    cases.push((
        "more than 256 contracts",
        &[],
        Box::new(|d| {
            let many: Vec<String> = (0..257)
                .map(|i| format!("\"contracts/c{i}.toml\""))
                .collect();
            edit(
                &d.join("fixture.toml"),
                "\"contracts/retry-preserve-zero.toml\"",
                &many.join(", "),
            );
        }),
    ));
    cases.push((
        "total",
        &[],
        Box::new(|d| {
            for i in 0..9 {
                fs::write(d.join(format!("pad{i}.bin")), vec![b'x'; 1 << 20]).unwrap();
            }
        }),
    ));
    #[cfg(unix)]
    {
        cases.push((
            "not a regular file",
            &[],
            Box::new(|d| {
                let path = std::ffi::CString::new(d.join("pipe").to_str().unwrap()).unwrap();
                // SAFETY: `path` is a valid NUL-terminated string that outlives the call.
                assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            }),
        ));
        cases.push((
            "symlink",
            &[],
            Box::new(|d| {
                std::os::unix::fs::symlink("production/base/retries.bhx", d.join("link")).unwrap()
            }),
        ));
        cases.push((
            "symlink",
            &[],
            Box::new(|d| {
                let outside = d.parent().unwrap().join("outside-dir");
                copy_tree(&native_root().join("contracts"), &outside);
                fs::remove_dir_all(d.join("contracts")).unwrap();
                std::os::unix::fs::symlink(&outside, d.join("contracts")).unwrap();
            }),
        ));
    }
    for (needle, extra, mutate) in &cases {
        let (tmp, copy) = temp_copy();
        fs::write(tmp.path().join("outside.bhx"), "fn retries(value)\nvalue\n").unwrap();
        mutate(&copy);
        let started = std::time::Instant::now();
        let out = demo_dir(&copy, extra);
        assert!(started.elapsed().as_secs() < 60, "{needle} took too long");
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{needle}: {err}");
        assert!(out.stdout.is_empty(), "{needle}");
        let e = error_json(&out);
        assert_eq!(e["code"], "invalid_fixture", "{needle}: {err}");
        assert!(
            e["message"].as_str().unwrap().contains(needle),
            "{needle}: {err}"
        );
    }
    let missing = demo_dir(Path::new("/nonexistent/blindhunk-fixture"), &[]);
    assert_eq!(missing.status.code(), Some(3));
    let e = error_json(&missing);
    let message = e["message"].as_str().unwrap();
    assert_eq!(e["code"], "invalid_fixture");
    assert!(
        message.starts_with("fixture directory") && message.contains("No such file"),
        "{message}"
    );
}

#[cfg(unix)]
#[test]
fn text_mode_error_escapes_terminal_sequences() {
    let (_tmp, copy) = temp_copy();
    std::os::unix::fs::symlink(
        "production/base/retries.bhx",
        copy.join("evil\x1b[31m\u{202e}link"),
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(BIN)
        .env("BLINDHUNK_HOME", home.path())
        .args(["demo", "--fixture-dir"])
        .arg(&copy)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.starts_with("error: "), "{err}");
    assert!(err.contains("evil\\u{1b}[31m\\u{202e}link"), "{err}");
    assert!(!err.contains(['\x1b', '\u{202e}']), "{err:?}");
}

/// The `error` object of a JSON-mode invocation error (stderr is exactly that one object).
fn error_json(out: &Output) -> serde_json::Value {
    let v: serde_json::Value = serde_json::from_slice(&out.stderr).expect("stderr is JSON");
    assert_eq!(v.as_object().unwrap().len(), 1, "{v}");
    v["error"].clone()
}

#[test]
fn unknown_variant_is_a_typed_fixture_error() {
    use blindhunk_cli::fixture::{self, FixtureErrorKind, FixtureSource};
    use blindhunk_core::report::RuntimeKind;
    let e = fixture::load(
        RuntimeKind::NativeBuiltin,
        "ghost",
        &FixtureSource::Embedded,
    )
    .unwrap_err();
    assert_eq!(e.kind, FixtureErrorKind::UnknownVariant);
    assert_eq!(
        e.message,
        "unknown variant `ghost`; accepted: standard, mixed-block, removed-contract"
    );
}

/// The parser drops what it has read by recursion: on a small stack that aborts the process.
#[test]
fn a_deeply_nested_fixture_file_is_an_error_not_an_abort() {
    let (_tmp, copy) = temp_copy();
    let contract = fs::read_dir(copy.join("contracts")).unwrap().next();
    let contract = contract.unwrap().unwrap().path();
    for file in [
        copy.join("fixture.toml"),
        copy.join("expected.toml"),
        copy.join("requirements.toml"),
        contract,
    ] {
        let good = fs::read_to_string(&file).unwrap();
        // The parser limits a key and the values to 80 levels each, not both together.
        let key = ["a"; 79].join(".");
        let both = format!(
            "x = {}1{}",
            format!("{{{key} = ").repeat(79),
            "}".repeat(79)
        );
        for body in ["[".repeat(100_000), format!("{good}\n{both}\n")] {
            fs::write(&file, body).unwrap();
            let out = demo_dir(&copy, &[]);
            assert_eq!(out.status.code(), Some(3), "{}: {out:?}", file.display());
            let message = error_json(&out)["message"].as_str().unwrap().to_owned();
            let name = file.file_name().unwrap().to_str().unwrap();
            assert!(message.contains(name), "{message}");
        }
        fs::write(&file, good).unwrap();
    }
}

#[test]
fn fixture_dir_root_must_be_a_utf8_directory() {
    let (tmp, _copy) = temp_copy();
    let file = tmp.path().join("root-file");
    fs::write(&file, "x").unwrap();
    let out = demo_dir(&file, &[]);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not a directory"));
}

#[cfg(target_os = "linux")]
#[test]
fn fixture_dir_root_must_be_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempfile::tempdir().unwrap();
    let odd = tmp.path().join(std::ffi::OsStr::from_bytes(b"bad-\xff"));
    copy_tree(&native_root(), &odd);
    let out = demo_dir(&odd, &[]);
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("fixture directory path is not UTF-8"), "{err}");
}

#[test]
fn directory_variants_come_from_the_manifest() {
    let (_tmp, copy) = temp_copy();
    edit(
        &copy.join("fixture.toml"),
        "[variants.removed-contract]",
        "[variants.other]",
    );
    edit(
        &copy.join("expected.toml"),
        "variant = \"removed-contract\"",
        "variant = \"other\"",
    );
    let out = demo_dir(&copy, &["--variant", "other"]);
    assert_ne!(
        out.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let got = report(&out);
    assert_eq!(got.run.variant, "other");
    assert!(got.expectation.matched, "{:?}", got.expectation.mismatches);
    let expected = copy.join("expected.toml");
    let text = fs::read_to_string(&expected).unwrap();
    fs::write(
        &expected,
        format!("{text}\n[[stages]]\nstage = \"broken\"\nvariant = \"ghost\"\nstate = \"FAIL\"\n"),
    )
    .unwrap();
    let out = demo_dir(&copy, &[]);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown variant `ghost`"));
}

fn strip_comments(src: &str) -> String {
    let (b, mut out, mut i) = (src.as_bytes(), Vec::new(), 0);
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    while i < b.len() {
        let prev_ident = i > 0 && ident(b[i - 1]);
        let start = i;
        match (b[i], b.get(i + 1).copied()) {
            (b'/', Some(b'/')) => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            (b'/', Some(b'*')) => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
                continue;
            }
            (b'r', Some(b'"' | b'#')) if !prev_ident => {
                let hashes = b[i + 1..].iter().take_while(|&&c| c == b'#').count();
                if b.get(i + 1 + hashes) == Some(&b'"') {
                    let close = [&b"\""[..], &vec![b'#'; hashes]].concat();
                    i += hashes + 2;
                    while i < b.len() && !b[i..].starts_with(&close) {
                        i += 1;
                    }
                    i = (i + close.len()).min(b.len());
                } else {
                    i += 1;
                }
            }
            (b'"', _) => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(b.len());
            }
            // A char literal (`'x'`, `'\n'`); anything else after `'` is a lifetime.
            (b'\'', Some(b'\\')) => {
                i += 2;
                while i < b.len() && b[i] != b'\'' {
                    i += 1;
                }
                i = (i + 1).min(b.len());
            }
            (b'\'', Some(_)) if b.get(i + 2) == Some(&b'\'') => i += 3,
            _ => i += 1,
        }
        out.extend_from_slice(&b[start..i]);
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn expand(tree: &str) -> Vec<String> {
    let tree = tree.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some(open) = tree.find('{') else {
        let path = tree.split(" as ").next().unwrap();
        return vec![path.replace(' ', "").trim_start_matches("::").to_owned()];
    };
    let (prefix, inner) = (&tree[..open], &tree[open + 1..tree.rfind('}').unwrap()]);
    let (mut parts, mut depth, mut start) = (Vec::new(), 0, 0);
    for (i, c) in inner.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&inner[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&inner[start..]);
    parts
        .into_iter()
        .filter(|p| !p.trim().is_empty())
        .flat_map(|p| expand(&format!("{}{}", prefix.replace(' ', ""), p.trim())))
        .collect()
}

fn use_paths(code: &str) -> Vec<String> {
    code.split(';')
        .filter_map(|stmt| {
            let at = stmt.match_indices("use ").map(|(i, _)| i).find(|&i| {
                i == 0
                    || !(stmt.as_bytes()[i - 1].is_ascii_alphanumeric()
                        || stmt.as_bytes()[i - 1] == b'_')
            })?;
            Some(expand(&stmt[at + 4..]))
        })
        .flatten()
        .collect()
}

fn idents(code: &str) -> impl Iterator<Item = &str> {
    code.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|t| !t.is_empty())
}

fn violations(src: &str, forbidden_prefixes: &[&str], tokens: &[&str]) -> Vec<String> {
    let code = strip_comments(src);
    let squashed = code.split_whitespace().collect::<Vec<_>>().join("");
    let mut found = Vec::new();
    for prefix in forbidden_prefixes {
        if squashed.contains(prefix) {
            found.push((*prefix).to_owned());
        }
    }
    for path in use_paths(&code) {
        if forbidden_prefixes.iter().any(|p| path.starts_with(p)) {
            found.push(path);
        }
    }
    found.extend(
        idents(&code)
            .filter(|t| tokens.contains(t))
            .map(str::to_owned),
    );
    found
}

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(rust_files(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    out.sort();
    out
}

#[test]
fn scanner_matches_use_tree_forms() {
    let hit = |src: &str| !violations(src, &["std::process", "std::net"], &[]).is_empty();
    assert!(hit("use std::{process, net};"));
    assert!(hit("use std::process as p;"));
    assert!(hit("use ::std::{process};"));
    assert!(hit("let q = '\"'; use std::process;"));
    assert!(hit("let r = r#\"a \" // b\"#; use std::process;"));
    assert!(hit("fn f<'a>(x: &'a str) { use std::net; }"));
    assert!(hit("use std::{io, process::{Command, Stdio}};"));
    assert!(hit("fn f() { std::net::TcpStream::connect(a); }"));
    assert!(!hit(
        "// use std::process;\n/* std::net */ use std::{io, fmt};"
    ));
    assert!(violations("let a = runner_version;", &[], &["runner"]).is_empty());
    assert_eq!(violations("let r = runner;", &[], &["runner"]), ["runner"]);
}

#[test]
fn native_modules_reference_no_process_or_network() {
    for rel in ["src/native.rs", "src/runtime/native.rs"] {
        let src = fs::read_to_string(manifest_dir().join(rel)).unwrap();
        let found = violations(&src, &["std::process", "std::net"], &FORBIDDEN_TOKENS);
        assert!(found.is_empty(), "{rel}: {found:?}");
    }
}

fn normalized(report: &Report) -> Value {
    fn scrub(v: &mut Value) {
        match v {
            Value::Object(m) => {
                m.remove("duration_ms");
                m.values_mut().for_each(scrub);
            }
            Value::Array(a) => a.iter_mut().for_each(scrub),
            _ => {}
        }
    }
    let mut v = serde_json::json!({
        "matrix": report.matrix,
        "observations": report.observations,
        "stages": report.stages,
        "coverage": report.coverage,
    });
    scrub(&mut v);
    v
}

#[test]
fn evidence_derivation_never_reads_expectations() {
    let src = manifest_dir().join("src");
    let mut guarded = vec![src.join("native.rs"), src.join("demo/analyze.rs")];
    guarded.extend(rust_files(&src.join("runtime")));
    for file in guarded {
        let text = fs::read_to_string(&file).unwrap();
        let found = violations(&text, &["crate::expect"], &[]);
        assert!(found.is_empty(), "{}: {found:?}", file.display());
    }
    for file in rust_files(&src) {
        let text = fs::read_to_string(&file).unwrap();
        for literal in ["6/6", "5/6", "6/7", "7/7"] {
            assert!(
                !text.contains(literal),
                "{} holds `{literal}`",
                file.display()
            );
        }
    }
    let (_tmp, copy) = temp_copy();
    let honest = report(&demo_dir(&copy, &[]));
    fs::write(copy.join("expected.toml"), "cells = []\n").unwrap();
    let tampered = report(&demo_dir(&copy, &[]));
    assert!(!tampered.expectation.matched);
    assert_eq!(normalized(&honest), normalized(&tampered));
}

fn tree_hash(root: &Path, skip: &[&str]) -> String {
    fn walk(dir: &Path, rel: &str, skip: &[&str], hasher: &mut blake3::Hasher) {
        let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = e.file_name().into_string().unwrap();
            if skip.contains(&name.as_str()) {
                continue;
            }
            let rel = format!("{rel}/{name}");
            hasher.update(rel.as_bytes());
            if e.file_type().unwrap().is_dir() {
                walk(&e.path(), &rel, skip, hasher);
            } else {
                hasher.update(&fs::read(e.path()).unwrap());
            }
        }
    }
    let mut hasher = blake3::Hasher::new();
    walk(root, "", skip, &mut hasher);
    hasher.finalize().to_hex().to_string()
}

#[test]
fn fixtures_and_cwd_byte_identical_after_run() {
    let skip = [".venv", "node_modules"];
    let bundled = manifest_dir().join("../../fixtures/retry");
    let (_tmp, copy) = temp_copy();
    let cwd = std::env::current_dir().unwrap();
    let before = (
        tree_hash(&bundled, &skip),
        tree_hash(&copy, &skip),
        tree_hash(&cwd, &skip),
    );
    assert_eq!(demo_dir(&copy, &[]).status.code(), Some(0));
    assert_eq!(embedded_report().process_exit_code, 0);
    let after = (
        tree_hash(&bundled, &skip),
        tree_hash(&copy, &skip),
        tree_hash(&cwd, &skip),
    );
    assert_eq!(before, after);
}

#[test]
fn zero_test_suite_is_inconclusive_never_pass() {
    let (_tmp, copy) = temp_copy();
    fs::write(copy.join("suites/old/retries.bhxt"), "# no tests\n").unwrap();
    let out = demo_dir(&copy, &[]);
    assert_eq!(out.status.code(), Some(2));
    let got = report(&out);
    for production in ["base", "candidate", "corrected"] {
        let obs = got
            .observations
            .iter()
            .find(|o| o.check_id == format!("cell:old@{production}"))
            .unwrap();
        assert_eq!(obs.status, CheckStatus::Inconclusive);
        assert_eq!(obs.error_class, Some(ErrorClass::NoTests));
        let cell = got
            .matrix
            .cells
            .iter()
            .find(|c| c.cell_id == format!("old@{production}"))
            .unwrap();
        assert_eq!((cell.total, cell.status), (0, CheckStatus::Inconclusive));
    }
}

const SUITE_ONE: &str = "test t: retries(1) == 1\n";

fn suite_class(production: &str, suite: &str) -> (u32, Option<ErrorClass>) {
    match native::run_suite("retries", production, suite) {
        Ok(o) => (o.passed, o.error.map(|e| e.class())),
        Err(e) => (0, Some(e.class())),
    }
}

#[test]
fn step_budget_exhaustion_is_inconclusive_timeout() {
    let recursive = "fn retries(value)\nretries(value)\n";
    assert_eq!(
        suite_class(recursive, SUITE_ONE),
        (0, Some(ErrorClass::Timeout))
    );
    let (_tmp, copy) = temp_copy();
    for p in ["base", "candidate", "corrected"] {
        fs::write(copy.join(format!("production/{p}/retries.bhx")), recursive).unwrap();
    }
    let out = demo_dir(&copy, &[]);
    assert_eq!(out.status.code(), Some(2));
    let got = report(&out);
    let obs = got
        .observations
        .iter()
        .find(|o| o.check_id == "cell:old@base")
        .unwrap();
    assert_eq!(
        (obs.status, obs.error_class),
        (CheckStatus::Inconclusive, Some(ErrorClass::Timeout))
    );
}

#[test]
fn rollback_unit_count_matches_materialized_units() {
    let src = |name: &str, text: &str| blindhunk_cli::fixture::Source {
        name: name.into(),
        path: "src/x".into(),
        text: text.into(),
    };
    for (a, b) in [
        ("a\nb\nc\n", "a\nb\n"),
        ("a\nb\n", ""),
        ("a\nb\nc\n", "x\nb\ny\n"),
        ("a\n", "a\nb\nc\n"),
        ("a\nb\n", "a\nb\n"),
    ] {
        let (base, changed) = (src("base", a), src("candidate", b));
        assert_eq!(
            blindhunk_cli::demo::diff::unit_count(&base, &changed),
            blindhunk_cli::demo::diff::rollback_units(&base, &changed, "src/x").len(),
            "{a:?} -> {b:?}"
        );
    }
}

#[test]
fn suite_test_count_is_capped() {
    let id = "fn retries(value)\nvalue\n";
    let suite = |n: usize| {
        (0..n)
            .map(|i| format!("test t{i}: retries(1) == 1\n"))
            .collect::<String>()
    };
    assert_eq!(suite_class(id, &suite(256)), (256, None));
    assert_eq!(
        suite_class(id, &suite(257)),
        (0, Some(ErrorClass::Collection))
    );
}

#[test]
fn duplicate_probe_inputs_are_deduplicated() {
    let (_tmp, copy) = temp_copy();
    edit(
        &copy.join("fixture.toml"),
        "[\"null\", \"0\",",
        "[\"null\", \"0\", \"0\", \"null\",",
    );
    let collected = |r: &Report| {
        r.observations
            .iter()
            .find(|o| o.check_id == "probe:base")
            .unwrap()
            .tests_collected
    };
    let got = report(&demo_dir(&copy, &[]));
    assert_eq!(collected(&got), collected(&embedded_report()));
}

#[test]
fn step_budget_is_exactly_ten_thousand() {
    // A comparison chain costs one step for the chain plus one per term.
    let chain = |terms: usize| format!("test t: {}\n", vec!["1"; terms].join(" == "));
    let id = "fn retries(value)\nvalue\n";
    assert_eq!(suite_class(id, &chain(9_999)), (1, None));
    assert_eq!(
        suite_class(id, &chain(10_000)),
        (0, Some(ErrorClass::Timeout))
    );
    assert_eq!(
        suite_class(id, &chain(15_000)),
        (0, Some(ErrorClass::Timeout))
    );
}

#[test]
fn binary_recursion_shares_step_budget() {
    let fib =
        "fn retries(value)\nif value < 2 then value else retries(value - 1) + retries(value - 2)\n";
    assert_eq!(
        suite_class(fib, "test small: retries(10) == 55\n"),
        (1, None)
    );
    assert_eq!(
        suite_class(fib, "test big: retries(30) == 832040\n"),
        (0, Some(ErrorClass::Timeout))
    );
}

#[test]
fn deep_nesting_is_collection() {
    let nested = |n: usize| {
        format!(
            "fn retries(value)\n{}value{}\n",
            "(".repeat(n),
            ")".repeat(n)
        )
    };
    assert_eq!(suite_class(&nested(64), SUITE_ONE), (1, None));
    assert_eq!(
        suite_class(&nested(65), SUITE_ONE),
        (0, Some(ErrorClass::Collection))
    );
}

#[test]
fn type_error_is_non_assertion_failure() {
    let identity = "fn retries(value)\nvalue\n";
    assert_eq!(
        suite_class(identity, "test t: min(null, 5) == 5\n"),
        (0, Some(ErrorClass::NonAssertionFailure))
    );
    let (_tmp, copy) = temp_copy();
    fs::write(
        copy.join("production/candidate/retries.bhx"),
        "fn retries(value)\nmin(null, 5)\n",
    )
    .unwrap();
    let got = report(&demo_dir(&copy, &[]));
    let broken = got.stages.iter().find(|s| s.stage == "broken").unwrap();
    let probe = broken
        .checks
        .iter()
        .find(|c| c.check_id == "probe:candidate")
        .unwrap();
    assert_eq!(probe.status, CheckStatus::Inconclusive);
}

#[test]
fn reproduce_argv_carries_canonical_fixture_dir() {
    let (_tmp, copy) = temp_copy();
    let indirect = copy.join("production/..");
    let canonical = fs::canonicalize(&copy).unwrap().display().to_string();
    let got = report(&demo_dir(&indirect, &[]));
    let findings: Vec<_> = got.stages.iter().flat_map(|s| &s.findings).collect();
    assert!(!findings.is_empty());
    for f in findings {
        let argv = &f.reproduce.argv;
        let at = argv.iter().position(|a| a == "--fixture-dir").unwrap();
        assert_eq!(argv[at + 1], canonical);
    }
    assert!(
        embedded_report()
            .stages
            .iter()
            .flat_map(|s| &s.findings)
            .all(|f| !f.reproduce.argv.iter().any(|a| a == "--fixture-dir"))
    );
}

#[test]
fn reproduce_argv_replays_same_finding_on_directory() {
    let (_tmp, copy) = temp_copy();
    let got = report(&demo_dir(&copy, &[]));
    let findings: Vec<_> = got
        .stages
        .iter()
        .flat_map(|s| s.findings.iter().map(move |f| (s, f)))
        .collect();
    assert!(!findings.is_empty());
    for (stage, f) in findings {
        let argv = &f.reproduce.argv;
        assert_eq!(argv[0], "blindhunk");
        let home = tempfile::tempdir().unwrap();
        let out = Command::new(BIN)
            .env("BLINDHUNK_HOME", home.path())
            .args(&argv[1..])
            .output()
            .unwrap();
        let replayed = report(&out);
        let again = replayed
            .stages
            .iter()
            .find(|s| s.stage == stage.stage)
            .and_then(|s| s.findings.iter().find(|g| g.id == f.id))
            .unwrap_or_else(|| panic!("finding {} not reproduced", f.id));
        assert!(f.failing_assertion.is_some());
        assert_eq!(again.failing_assertion, f.failing_assertion);
    }
}

/// Differs from the corrected code only at 3, which no probe input calls.
const HIDDEN: &str = "fn retries(value)\nlet count = if value == 3 then 0 else (if value == null then 3 else value)\nmin(count, 5)\n";

/// Adds `tests` to the old and restored suites and writes `candidate`.
fn losing(copy: &Path, candidate: &str, tests: &str) {
    fs::write(copy.join("production/candidate/retries.bhx"), candidate).unwrap();
    for suite in ["old", "restored"] {
        let path = copy.join(format!("suites/{suite}/retries.bhxt"));
        let text = fs::read_to_string(&path).unwrap();
        fs::write(path, format!("{}\n{tests}\n", text.trim_end())).unwrap();
    }
}

fn unexplained(stage: &Stage) -> Option<&str> {
    let check = stage
        .checks
        .iter()
        .find(|c| c.check_id == "protection:unexplained")?;
    assert_eq!(
        (check.required, check.status),
        (true, CheckStatus::Inconclusive)
    );
    check.remedy.as_deref()
}

/// The broken and code-only stages lost `lost` without an explanation; neither may pass.
fn assert_unexplained(copy: &Path, lost: &str) -> Vec<String> {
    let report = report(&demo_dir(copy, &[]));
    report.stages[..2]
        .iter()
        .map(|stage| {
            assert_eq!(stage.verdict.state, State::Inconclusive, "{}", stage.stage);
            assert!(
                stage
                    .findings
                    .iter()
                    .all(|f| f.rule != "BH.TESTS.PROTECTION_LOSS"),
                "{}",
                stage.stage
            );
            let remedy = unexplained(stage).expect("protection:unexplained");
            assert!(remedy.contains(lost), "{remedy}");
            remedy.to_owned()
        })
        .collect()
}

#[test]
fn lost_tests_that_no_probe_explains_are_not_a_pass() {
    let (_tmp, copy) = temp_copy();
    losing(&copy, HIDDEN, "test test_three: retries(3) == 3");
    for remedy in assert_unexplained(&copy, "test_three") {
        assert!(remedy.contains("probe_inputs"), "{remedy}");
        assert!(remedy.contains("renamed"), "{remedy}");
    }
    let out = Command::new(BIN)
        .env("BLINDHUNK_HOME", tempfile::tempdir().unwrap().path())
        .args(["demo", "--fixture-dir"])
        .arg(&copy)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let notes = text
        .lines()
        .filter(|l| l.starts_with("  check protection:unexplained: ") && l.contains("test_three"))
        .count();
    assert_eq!(notes, 1, "{text}");
}

/// A test that also fails on the corrected code counts when no probe input differs at all.
#[test]
fn lost_tests_count_without_any_divergence() {
    let (_tmp, copy) = temp_copy();
    let changed = "fn retries(value)\nlet count = if value == 3 then 0 else (if value == null then 3 else value)\ncount\n";
    losing(&copy, changed, "test test_three: retries(3) == 3");
    fs::write(copy.join("production/corrected/retries.bhx"), changed).unwrap();
    for file in ["candidate", "restored"] {
        edit(
            &copy.join(format!("suites/{file}/retries.bhxt")),
            "retries(9) == 5",
            "retries(9) == 9",
        );
    }
    edit(&copy.join("requirements.toml"), "expect = 5", "expect = 9");
    assert_unexplained(&copy, "test_three");
}

/// The corrected code breaks the old test too, and a probe shows the intended change.
#[test]
fn an_intended_change_that_breaks_old_tests_is_explained() {
    let (_tmp, copy) = temp_copy();
    let corrected = fs::read_to_string(copy.join("production/corrected/retries.bhx")).unwrap();
    losing(&copy, &corrected, "");
    edit(
        &copy.join("suites/old/retries.bhxt"),
        "test test_five",
        "test test_uncapped: retries(9) == 9\ntest test_five",
    );
    let report = report(&demo_dir(&copy, &[]));
    for stage in &report.stages {
        assert_eq!(unexplained(stage), None, "{}", stage.stage);
        assert_eq!(stage.verdict.state, State::Pass, "{}", stage.stage);
    }
}

#[test]
fn lost_tests_beside_an_unusable_probe_say_so() {
    let (_tmp, copy) = temp_copy();
    let failing = "fn retries(value)\nlet count = if value == 20 then min(null, 1) else (if value == 3 then 0 else (if value == null then 3 else value))\nmin(count, 5)\n";
    losing(&copy, failing, "test test_three: retries(3) == 3");
    edit(&copy.join("fixture.toml"), "\"9\"]", "\"9\", \"20\"]");
    let report = report(&demo_dir(&copy, &[]));
    let broken = &report.stages[0];
    let remedy = unexplained(broken).expect("protection:unexplained");
    assert!(remedy.contains("no usable output"), "{remedy}");
    assert!(remedy.contains("test_three"), "{remedy}");
    assert_ne!(broken.verdict.state, State::Pass);
}

#[test]
fn unexplained_tests_are_named_up_to_a_hundred() {
    let (_tmp, copy) = temp_copy();
    let tests: Vec<String> = (0..150)
        .map(|i| format!("test lost_{i:03}: retries(3) == 3"))
        .collect();
    losing(&copy, HIDDEN, &tests.join("\n"));
    for remedy in assert_unexplained(&copy, "150 tests") {
        assert!(remedy.contains("lost_099"), "{remedy}");
        assert!(!remedy.contains("lost_100"), "{remedy}");
        assert!(remedy.contains("and 50 more"), "{remedy}");
    }
}

/// No probe input shows an intended change, so the old test the corrected code breaks too is not
/// explained by the difference at 0.
#[test]
fn a_lost_test_beside_an_unintended_difference_counts() {
    let (_tmp, copy) = temp_copy();
    let skip_three = |count: &str| {
        format!("fn retries(value)\nlet count = if value == 3 then 0 else ({count})\ncount\n")
    };
    losing(
        &copy,
        &skip_three("value or 3"),
        "test test_three: retries(3) == 3",
    );
    fs::write(
        copy.join("production/corrected/retries.bhx"),
        skip_three("if value == null then 3 else value"),
    )
    .unwrap();
    let report = report(&demo_dir(&copy, &[]));
    for stage in &report.stages[..2] {
        let remedy = unexplained(stage).expect("protection:unexplained");
        assert!(remedy.contains("test_three"), "{remedy}");
    }
}

#[test]
fn a_check_that_did_not_run_is_listed_with_its_class() {
    let (_tmp, copy) = temp_copy();
    fs::write(copy.join("production/candidate/retries.bhx"), "nonsense").unwrap();
    let out = Command::new(BIN)
        .env("BLINDHUNK_HOME", tempfile::tempdir().unwrap().path())
        .args(["demo", "--fixture-dir"])
        .arg(&copy)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let listed = text.lines().filter(|l| {
        l.starts_with("  check")
            && l.contains("cell:old@candidate")
            && l.contains(": inconclusive collection: ")
    });
    assert_eq!(listed.count(), 1, "{text}");
}

/// Base and candidate agree on 2, so no finding explains why the requirement on it fails.
#[test]
fn a_failed_check_without_a_finding_is_listed() {
    let (_tmp, copy) = temp_copy();
    let path = copy.join("requirements.toml");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str("\n[[cases]]\ncase_id = \"retry-two\"\nargs = [2]\nexpect = 7\n");
    fs::write(&path, text).unwrap();
    let out = Command::new(BIN)
        .env("BLINDHUNK_HOME", tempfile::tempdir().unwrap().path())
        .args(["demo", "--fixture-dir"])
        .arg(&copy)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let listed = |id: &str| {
        text.lines()
            .any(|l| l.starts_with("  check") && l.contains(id) && l.contains(": fail: "))
    };
    assert!(listed("requirement:retry-two"), "{text}");
    // The finding about `retry-zero` already says why that contract fails.
    assert!(!listed("contract:retry-zero"), "{text}");
}

/// Two tests share a name and only one breaks with the intended change, which says nothing about
/// the other.
#[test]
fn a_lost_test_beside_its_namesake_counts() {
    let (_tmp, copy) = temp_copy();
    let tests = "test test_twin: retries(9) == 9\ntest test_twin: retries(3) == 3";
    losing(&copy, HIDDEN, tests);
    assert_unexplained(&copy, "test_twin");
}
