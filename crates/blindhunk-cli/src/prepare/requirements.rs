//! Which `requirements-dev.txt` `prepare` installs. Only known shapes pass: BlindHunk does not
//! imitate pip's parser, so what pip might read otherwise than this check does is refused.

/// Why `requirements`, the bytes pip is given, are refused.
pub(super) fn refusal(requirements: &[u8]) -> Option<String> {
    // Only in printable ASCII with LF line ends do pip and this check see the same lines.
    if let Some(at) = requirements
        .split(|b| *b == b'\n')
        .position(|line| !line.iter().all(|b| (b' '..=b'~').contains(b)))
    {
        let line = at + 1;
        return Some(format!(
            "line {line} has a byte that is not printable ASCII or LF"
        ));
    }
    let text = String::from_utf8_lossy(requirements);
    let mut entry = String::new();
    // The empty line ends an entry that the last line left open.
    for line in text.split('\n').chain([""]) {
        if line.trim_start().starts_with('#') {
            // pip decodes the file as a `coding` comment says, and utf-7 hides a line end.
            if line.contains("coding:") || line.contains("coding=") {
                return Some(format!("`{line}` is a `coding` comment"));
            }
        } else {
            let code = line.split_once(" #").map_or(line, |(code, _)| code);
            match line.strip_suffix('\\') {
                // pip would cut the joined lines at the comment.
                Some(_) if code != line => {
                    return Some(format!(
                        "`{}` has a comment on a line that `\\` joins to the next",
                        named(code)
                    ));
                }
                Some(part) => {
                    entry.push_str(part);
                    continue;
                }
                None => entry.push_str(code),
            }
        }
        let done = std::mem::take(&mut entry);
        let done = done.trim();
        if !done.is_empty()
            && let Some(why) = wrong(done)
        {
            return Some(format!("`{}` {why}", named(done)));
        }
    }
    None
}

/// The entry as a refusal quotes it: without its hashes.
fn named(entry: &str) -> &str {
    let requirement = entry.split(" --hash=").next().unwrap_or_default();
    requirement.trim()
}

/// Why a whole entry is not `requirement [ ; marker] --hash=sha256:<64 hex>...`.
fn wrong(entry: &str) -> Option<&'static str> {
    if entry.starts_with('-') {
        return Some("is an option, not a requirement");
    }
    let Some(at) = entry.find(" --hash=") else {
        return Some("pins no --hash=");
    };
    let (head, hashes) = entry.split_at(at);
    let (requirement, marker) = head.split_once(" ; ").unwrap_or((head, ""));
    let requirement = requirement.trim_end();
    let sha256 = |word: &str| {
        word.strip_prefix("--hash=sha256:")
            .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    if !pinned(requirement) && !wheel(requirement) {
        Some(
            "is neither `name==version` nor `name @ http(s)://.../<file>.whl` \
             (only letters, digits and `._+-/:`, no `.tar.whl`; the last dotted part of a version \
             starts with a digit or is `dev<n>` or `post<n>`)",
        )
    } else if !only(marker, " _.'\"<>=!()") {
        Some(
            "has a marker with a character that is not accepted \
             (only letters, digits, space and `_.'\"<>=!()`)",
        )
    } else if !hashes.split(' ').filter(|w| !w.is_empty()).all(sha256) {
        Some("has something other than `--hash=sha256:<64 hex>` after it")
    } else {
        None
    }
}

/// Letters, digits and `also`.
fn only(text: &str, also: &str) -> bool {
    text.chars()
        .all(|c| c.is_ascii_alphanumeric() || also.contains(c))
}

fn word(text: &str, also: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphanumeric()) && only(text, also)
}

/// `name[extras]==version`.
fn pinned(requirement: &str) -> bool {
    requirement.split_once("==").is_some_and(|(name, version)| {
        let name = match name.split_once('[') {
            Some((name, extras)) => match extras.strip_suffix(']') {
                Some(extras) if only(extras, "._-,") => name,
                _ => return false,
            },
            None => name,
        };
        // pip reads `x==1.zip` or `x==1.0.tar.gz` as a file.
        let last = version.rsplit('.').next().unwrap_or_default();
        let tagged = |tag| {
            let n = last.strip_prefix(tag);
            n.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        };
        word(name, "._-")
            && word(version, "._+-")
            && (last.starts_with(|c: char| c.is_ascii_digit()) || tagged("dev") || tagged("post"))
    })
}

/// `name @ http(s)://host/.../file.whl`, which pip installs as a wheel: with no `%`, `?`, `#` or
/// `;`, the last part of the path is the file name pip reads.
fn wheel(requirement: &str) -> bool {
    requirement.split_once(" @ ").is_some_and(|(name, url)| {
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"));
        let file = rest
            .filter(|rest| only(rest, "._+-/:"))
            .and_then(|rest| rest.rsplit_once('/'));
        let stem = file.and_then(|(_, file)| file.strip_suffix(".whl"));
        // pip takes `x.tar.whl` for a tar archive and `.whl` for no extension.
        word(name, "._-")
            && stem.is_some_and(|stem| {
                stem.bytes().any(|b| b != b'.') && !stem.to_ascii_lowercase().ends_with(".tar")
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str =
        "--hash=sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NEITHER: &str = "is neither `name==version` nor `name @ http(s)://.../<file>.whl` \
                           (only letters, digits and `._+-/:`, no `.tar.whl`; the last dotted \
                           part of a version starts with a digit or is `dev<n>` or `post<n>`)";
    const AFTER: &str = "has something other than `--hash=sha256:<64 hex>` after it";
    const BYTE: &str = "has a byte that is not printable ASCII or LF";

    fn said(text: &str) -> String {
        refusal(text.as_bytes()).unwrap_or_default()
    }

    #[test]
    fn lockfile_without_hashes_is_refused() {
        let hashed = format!(
            "# header --hash=x\na==1 ; python_version < '3' \\\n    {H} \\\n    {H}\n    # via b\n\nb==2 {H}  # note\n"
        );
        assert_eq!(said(&hashed), "");
        for (text, bad) in [
            ("a==1\n".to_string(), "a==1"),
            (format!("a==1 {H}\nb==2\n"), "b==2"),
            (format!("a==1 # {H}\n"), "a==1"),
            (format!("a==1 \\\n# cut\n    {H}\n"), "a==1"),
        ] {
            assert_eq!(said(&text), format!("`{bad}` pins no --hash="), "{text:?}");
        }
        for option in [
            "-r other.txt",
            "--index-url http://x",
            "-e ./x",
            "--editable=git+https://h/x.git#egg=x",
        ] {
            let why = format!("`{option}` is an option, not a requirement");
            assert_eq!(said(&format!("{option} {H}")), why);
        }
        let real = include_bytes!("../../../../fixtures/retry/python/requirements-dev.txt");
        assert_eq!(refusal(real), None);
    }

    /// `--only-binary` does not hold for a URL, a path or after an option of an entry, so pip
    /// would build from source what is none of the accepted shapes.
    #[test]
    fn direct_references_other_than_wheels_are_refused() {
        for requirement in [
            "x @ http://h/x-1.0.tar.gz",
            "x@https://h/x-1.0.zip",
            "http://h/x-1.0.tar.gz",
            "https://h/x-1.0.tar.gz?f=y.whl",
            "x @ https://h/x-1.0.tar.gz#egg=y.whl",
            "x @ http://h/x-1.0.tar.whl",
            "x @ http://h/x-1.0.TAR.whl",
            "x @ http://h/x-1.0.tar.gz%2F.whl",
            "x @ http://h/x-1.0%2Etar.whl",
            "x @ http://h/x-1.0.t%61r.whl",
            "x @ http://h/x-1.0.%74ar.whl",
            "x @ http://h/%2E.whl",
            "http://h/%2E.whl",
            "x @ http://h/.whl",
            "x @ http://x.whl",
            "http://x.whl",
            "http://h/y.whl ;z.tar.gz",
            "x @ http://h/y.whl ;z.tar.gz",
            "evilpkg@http://h/evilpkg-1.0.tar.gz;python_version!='y.whl#'",
            "http://h/x-1.0-py3-none-any.whl",
            "file:///t/x-1.0.tar.gz",
            "x @ file:///t/x-1.0-py3-none-any.whl",
            "x @ file:./x-1.0.tar.gz",
            "./x",
            "./x-1.0-py3-none-any.whl",
            "x-1.0-py3-none-any.whl",
            ".",
            "/t/x-1.0.tar.gz",
            "/t/x.tar.gz y.whl",
            "x-1.0.tar.gz",
            "x-1.0.tar.gz[extra]",
            "git+https://h/x.git@v1.whl",
            "x @ git+ssh://git@h/x.git",
            "git@h:o/x.whl",
            "x>=1",
            "x[a,b] (>=1, <2)",
            "x==1.*",
            "x==1.0.tar.gz",
            "x==1.zip",
            "x==1.whl",
            "x==1.0.tar.bz2",
            "x[a]==1.0.tar.gz",
            "x==1.0+a.zip",
            "x==1.0.dev",
            "x==1.0.post",
            "x==1.0.devx",
        ] {
            let why = format!("`{requirement}` {NEITHER}");
            assert_eq!(said(&format!("{requirement} {H}")), why, "{requirement:?}");
        }
        for requirement in [
            "x @ https://h/x-1.0-py3-none-any.whl",
            "x @ http://h:8000/a/x-1.0+local-py3-none-any.whl",
            "x[a,b]==1.0+local",
            "x==1.0rc1",
            "x==1.0.dev3",
            "x==1.0.post1",
            "x==1.0+local",
            "x==1.0 ; python_version >= '3' and (sys_platform != \"win32\")",
        ] {
            assert_eq!(said(&format!("{requirement} {H}")), "", "{requirement:?}");
        }
        let marker = format!("x==1 ; python_version < '3' or 'a#\\' {H}");
        let listed = "(only letters, digits, space and `_.'\"<>=!()`)";
        assert!(said(&marker).contains("marker"), "{}", said(&marker));
        assert!(said(&marker).ends_with(listed), "{}", said(&marker));
    }

    #[test]
    fn options_and_hidden_lines_are_refused() {
        let sdist = format!("x @ http://h/x.tar.gz {H}");
        for (text, bad, why) in [
            (format!("a==1 {H} --no-binary=a"), "a==1", AFTER),
            (format!("a==1 {H} --no-binary=x\nx==1 {H}"), "a==1", AFTER),
            (format!("x==1 {H} --no-binary=:all:"), "x==1", AFTER),
            ("a==1 --hash=sha256:aa".into(), "a==1", AFTER),
            (format!("a==1 {H} \\ \n{sdist}"), "a==1", AFTER),
            (format!("a==1 {H} \\\\ \n{sdist}"), "a==1", AFTER),
            (
                format!("a==1 {H} # \\ \n{sdist}"),
                "x @ http://h/x.tar.gz",
                NEITHER,
            ),
            (
                format!("a==1 {H} # \\\n{sdist}"),
                "a==1",
                "has a comment on a line that `\\` joins to the next",
            ),
            // No line end after the `\`: the entry is still checked.
            (
                format!("a==1 {H}\n{sdist} \\"),
                "x @ http://h/x.tar.gz",
                NEITHER,
            ),
        ] {
            assert_eq!(said(&text), format!("`{bad}` {why}"), "{text:?}");
        }
        for coding in [
            "# coding: utf-7",
            "# coding: unicode_escape",
            "# -*- coding=utf-7 -*-",
        ] {
            for tail in ["+AAo-", " #+AAo-", "\\n"] {
                let text = format!("{coding}\na==1 {H}{tail}{sdist}\n");
                assert_eq!(said(&text), format!("`{coding}` is a `coding` comment"));
            }
        }
        for hidden in [
            "\r",
            "\r\n",
            "\x0b",
            "\x0c",
            "\x1c",
            "\x1d",
            "\x1e",
            "\u{85}",
            "\u{2028}",
            "\u{2029}",
            "\t# \\ \n",
        ] {
            let text = format!("a==1 {H}{hidden}{sdist}\n");
            assert_eq!(said(&text), format!("line 1 {BYTE}"), "{hidden:?}");
        }
        for text in [
            format!("\u{feff}a==1 {H}"),
            format!("http://h/y.whl\t-z.tar.gz {H}"),
            format!("x @ http://h/y.whl\t-z.tar.gz {H}"),
        ] {
            assert_eq!(said(&text), format!("line 1 {BYTE}"), "{text:?}");
        }
    }
}
