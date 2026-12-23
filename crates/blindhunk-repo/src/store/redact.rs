pub const REDACTED: &str = "[REDACTED]";
const SECRET_FLAGS: [&str; 4] = ["--password", "--token", "--secret", "--api-key"];

const AUTHORIZATION: &str = "authorization:";

fn is_secret_flag(flag: &str) -> bool {
    // `-p` only as written: `-P` is another flag in most tools.
    flag == "-p" || SECRET_FLAGS.contains(&flag.to_ascii_lowercase().as_str())
}

fn is_authorization(s: &str) -> bool {
    s.get(..AUTHORIZATION.len())
        .is_some_and(|h| h.eq_ignore_ascii_case(AUTHORIZATION))
}

/// An `Authorization:` header at the start of `arg` or after the `=` of `--header=`, with its value
/// redacted; the flag is true when the value is the next argument.
fn redact_header(arg: &str) -> Option<(String, bool)> {
    let start = if is_authorization(arg) {
        0
    } else {
        arg.split_once('=')
            .filter(|(_, v)| is_authorization(v))
            .map(|(flag, _)| flag.len() + 1)?
    };
    let end = start + AUTHORIZATION.len();
    let next = arg[end..].trim().is_empty();
    // Inside a URL authority the name may be part of a login that ends in the value or in the next
    // argument, so nothing of the argument is shown.
    if let Some(i) = arg[..start].rfind("://") {
        let authority = arg[i + 3..]
            .split(|c: char| c == '/' || c.is_whitespace())
            .next()
            .unwrap_or_default();
        let login_reaches = authority.rfind('@').map_or(next, |at| i + 3 + at >= end);
        if i + 3 + authority.len() >= start && login_reaches {
            return Some((REDACTED.to_owned(), next));
        }
    }
    if next {
        return Some((redact_url(arg), true));
    }
    Some((format!("{} {REDACTED}", redact_url(&arg[..end])), false))
}

/// DEC-006: values of `--password|--token|--secret|--api-key|-p` (separate and `=` forms),
/// `Authorization:` header values and URL userinfo.
pub fn redact_argv(argv: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(argv.len());
    let mut value_next = false;
    for arg in argv {
        if value_next {
            // A flag-looking value is still the secret's value; a secret flag here takes the next one too.
            value_next = is_secret_flag(arg);
            out.push(REDACTED.to_string());
        } else if is_secret_flag(arg) {
            value_next = true;
            out.push(arg.clone());
        } else if let Some((header, next)) =
            // A login may hold the first `=`, which redacting it takes away.
            redact_header(arg).or_else(|| redact_header(&redact_url(arg)))
        {
            value_next = next;
            out.push(header);
        } else {
            match arg.split_once('=') {
                Some((flag, _)) if is_secret_flag(flag) => out.push(format!("{flag}={REDACTED}")),
                _ => out.push(redact_url(arg)),
            }
        }
    }
    out
}

/// Replaces `user[:password]` before the last `@` of every `scheme://` authority.
pub fn redact_url(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let mut end = tail
            .find(|c: char| c == '/' || c.is_whitespace())
            .unwrap_or(tail.len());
        // A last `:` before `//` begins the next `://`.
        if tail[..end].ends_with(':') && tail[end..].starts_with("//") {
            end -= 1;
        }
        let (authority, after) = tail.split_at(end);
        match authority.rfind('@') {
            Some(at) => {
                out.push_str(REDACTED);
                out.push_str(&authority[at..]);
            }
            None => out.push_str(authority),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Applies `redact_url` to every string leaf and object key.
pub fn redact_json(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::String(s) => *s = redact_url(s),
        serde_json::Value::Array(a) => a.iter_mut().for_each(redact_json),
        serde_json::Value::Object(o) => {
            for (k, mut v) in std::mem::take(o) {
                redact_json(&mut v);
                o.insert(redact_url(&k), v);
            }
        }
        _ => {}
    }
}

/// Whether any string or key may carry URL userinfo, also in the forms `redact_url` does not
/// rewrite: without a scheme, with escaped slashes, or cut off before the `@`.
pub fn may_hold_userinfo(v: &serde_json::Value) -> bool {
    fn text(s: &str) -> bool {
        // Escaping only adds backslashes, except in `\u2026`, one of the cut marks. Each is made
        // `...`, unittest's `[42 chars]` included.
        let raw = s
            .replace("\\u2026", "...")
            .replace('\\', "")
            .replace('\u{2026}', "...");
        let (mut s, mut rest) = (String::with_capacity(raw.len()), raw.as_str());
        while let Some(at) = rest.find(" chars]") {
            let (head, tail) = rest.split_at(at + " chars]".len());
            let before = rest[..at].trim_end_matches(|c: char| c.is_ascii_digit());
            match before.strip_suffix('[') {
                Some(kept) if before.len() < at => {
                    s.push_str(kept);
                    s.push_str("...");
                }
                _ => s.push_str(head),
            }
            rest = tail;
        }
        s.push_str(rest);
        // A cut before an `@` may have taken the `//` with it.
        s.split_whitespace().any(|word| {
            word.find("...")
                .zip(word.rfind('@'))
                .is_some_and(|(cut, at)| cut < at)
        }) || s.split("//").skip(1).any(|tail| {
            let authority = tail
                .split(|c: char| c == '/' || c.is_whitespace())
                .next()
                .unwrap_or_default();
            // Cut off, the `@` may be among what is missing.
            authority.rfind('@').is_some_and(|at| at > 0) || authority.contains("...")
        })
    }
    match v {
        serde_json::Value::String(s) => text(s),
        serde_json::Value::Array(a) => a.iter().any(may_hold_userinfo),
        serde_json::Value::Object(o) => o.iter().any(|(k, v)| text(k) || may_hold_userinfo(v)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn may_hold_userinfo_table() {
        use serde_json::json;
        for held in [
            json!("//user@h"),
            json!("https:\\/\\/u:p@h"),
            json!(r#""https://ghp_TOK\u2026""#),
            json!("see https://ghp_TOKEN... there"),
            json!("https://ghp_TOKEN\u{2026}"),
            json!("https://u:pa..."),
            json!("ht...ser:pw@h"),
            json!("x[12 chars]tail:pw@h"),
            json!("'https://x:ghp_SYNTH01[42 chars].git' != 'x'"),
            json!([{"//u:p@h": 1}]),
        ] {
            assert!(may_hold_userinfo(&held), "{held}");
        }
        for clean in [
            json!("//host:8080/x"),
            json!("https://h/p?q=a@b"),
            json!("// see @x"),
            json!("a//b ... c"),
            json!("wait... mail a@b"),
            json!("a@b... then"),
            json!("list[x chars] a@b"),
        ] {
            assert!(!may_hold_userinfo(&clean), "{clean}");
        }
    }

    #[test]
    fn may_hold_userinfo_is_linear_in_the_text() {
        let start = std::time::Instant::now();
        for part in ["1 chars]", "[1 chars]"] {
            assert!(!may_hold_userinfo(&part.repeat(200_000).into()));
        }
        assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
    }

    fn argv(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// The rule of docs/snapshot-record.md: a login is what stands between a `://` and the last `@`
    /// before the next `/` or whitespace.
    fn by_rule(s: &str) -> String {
        let (mut out, mut seen) = (String::new(), 0);
        for piece in s.split_inclusive(|c: char| c == '/' || c.is_whitespace()) {
            match piece.rfind('@') {
                Some(at) if s[..seen].ends_with("://") => {
                    out.push_str(REDACTED);
                    out.push_str(&piece[at..]);
                }
                _ => out.push_str(piece),
            }
            seen += piece.len();
        }
        out
    }

    #[test]
    fn redact_url_keeps_the_rule_on_every_short_combination() {
        // With the empty part, every sequence of up to six of the others.
        const PARTS: [&str; 11] = [
            "", "https://", "u:pw@", "h", "/", " ", ",", ":", "//", "?x=", "@",
        ];
        for n in 0..PARTS.len().pow(6) {
            let text: String = (0..6)
                .map(|i| PARTS[n / PARTS.len().pow(i) % PARTS.len()])
                .collect();
            let want = by_rule(&text);
            assert_eq!(redact_url(&text), want, "{text:?}");
            assert_eq!(redact_url(&want), want, "again: {text:?}");
        }
    }

    #[test]
    fn dec006_rules_table() {
        let cases: [(&[&str], &[&str]); 28] = [
            (
                &["--token", "--password", "x"],
                &["--token", "[REDACTED]", "[REDACTED]"],
            ),
            (
                &["--url=https://u:p@ss@h/x"],
                &["--url=https://[REDACTED]@h/x"],
            ),
            (&["https://u:p@ss@h"], &["https://[REDACTED]@h"]),
            (&["https://u:p@h tail"], &["https://[REDACTED]@h tail"]),
            (&["--token", "s3"], &["--token", "[REDACTED]"]),
            (&["--api-key=s4"], &["--api-key=[REDACTED]"]),
            (
                &["--password", "p", "x"],
                &["--password", "[REDACTED]", "x"],
            ),
            (
                &["--SECRET=s", "--Token", "t"],
                &["--SECRET=[REDACTED]", "--Token", "[REDACTED]"],
            ),
            (&["--tokens", "keep"], &["--tokens", "keep"]),
            (&["--verbose", "a=b"], &["--verbose", "a=b"]),
            (
                &["--url=https://u:p@h/x"],
                &["--url=https://[REDACTED]@h/x"],
            ),
            (&["https://u:p@h"], &["https://[REDACTED]@h"]),
            (&["--token"], &["--token"]),
            (&["-p", "hunter2", "x"], &["-p", "[REDACTED]", "x"]),
            (&["-P", "8080"], &["-P", "8080"]),
            (&["-p"], &["-p"]),
            (
                &["-H", "Authorization: Bearer abc"],
                &["-H", "Authorization: [REDACTED]"],
            ),
            (
                &["--header=authorization:Basic Zm9v"],
                &["--header=authorization: [REDACTED]"],
            ),
            (
                &["-H", "Authorization:", "Bearer abc", "keep"],
                &["-H", "Authorization:", "[REDACTED]", "keep"],
            ),
            (
                &["-H", "Content-Type: a", "-H", "X-Authorization: kept"],
                &["-H", "Content-Type: a", "-H", "X-Authorization: kept"],
            ),
            (&["Authorization"], &["Authorization"]),
            (
                &["--note=Authorization: x"],
                &["--note=Authorization: [REDACTED]"],
            ),
            (
                &["https://u:p@h/?x=Authorization:y"],
                &["https://[REDACTED]@h/?x=Authorization: [REDACTED]"],
            ),
            (
                &["https://u:p@h/?x=Authorization:", "y"],
                &["https://[REDACTED]@h/?x=Authorization:", "[REDACTED]"],
            ),
            (&["https://u:pw=Authorization:zz@h/r1"], &["[REDACTED]"]),
            (&["https://h?x=Authorization:tok@z/rest"], &["[REDACTED]"]),
            (
                &["https://u:pw=Authorization:", "zz@h/r1"],
                &["[REDACTED]", "[REDACTED]"],
            ),
            (
                &["https://a=b@h/?x=Authorization:y"],
                &["https://[REDACTED]@h/?x=Authorization: [REDACTED]"],
            ),
        ];
        for (input, want) in cases {
            assert_eq!(redact_argv(&argv(input)), argv(want), "{input:?}");
            assert_eq!(redact_argv(&argv(want)), argv(want), "again: {input:?}");
        }
        let urls = [
            ("https://h/p?q=a@b", "https://h/p?q=a@b"),
            ("https://u@h", "https://[REDACTED]@h"),
            (
                "a https://x:y@h1/p b ssh://z@h2",
                "a https://[REDACTED]@h1/p b ssh://[REDACTED]@h2",
            ),
            ("no url here", "no url here"),
            ("https://h see a@b", "https://h see a@b"),
            (
                "https://a.example,https://userB:pwB@h2",
                "https://a.example,https://[REDACTED]@h2",
            ),
            (
                "https://q.example?u=https://userQ:pwQ@h3",
                "https://q.example?u=https://[REDACTED]@h3",
            ),
            (
                "https://https://userE:pwE@h6",
                "https://https://[REDACTED]@h6",
            ),
            (
                "https://u:p@h1,https://v:q@h2",
                "https://[REDACTED]@h1,https://[REDACTED]@h2",
            ),
        ];
        for (input, want) in urls {
            assert_eq!(redact_url(input), want, "{input}");
        }
    }

    #[test]
    fn redact_json_covers_keys_and_leaves() {
        let mut v = serde_json::json!({
            "https://k:key-pw@h": ["https://u:p@h", 3, {"https://n:nested-pw@h2/x": true}],
        });
        redact_json(&mut v);
        assert_eq!(
            v,
            serde_json::json!({
                "https://[REDACTED]@h": ["https://[REDACTED]@h", 3, {"https://[REDACTED]@h2/x": true}],
            })
        );
    }
}
