//! The marker grammar of managed blocks.
//!
//! A region is separator + start marker line + body + end marker line + line end. The separator
//! cannot be read back from a file (`a` and `a\n` look alike once a block follows), so `insert`
//! and `replace` return the region bytes, and `replace` and `remove` take them back.

use super::registry::{Format, is_id};
use crate::render::clipped;
use std::collections::HashSet;
use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Marker {
    pub adapter: String,
    pub block: String,
    pub version: u32,
    pub blake3: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    pub marker: Marker,
    /// The start marker line through the end marker line and its line end; no separator.
    pub lines: Range<usize>,
    pub body: Range<usize>,
}

impl Region {
    /// Whether `recorded`, a recorded region, ends in `bytes` where this block ends.
    pub(crate) fn ends(&self, bytes: &[u8], recorded: &[u8]) -> bool {
        bytes[..self.lines.end].ends_with(recorded)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Located {
    Absent,
    Present(Region),
    /// Why the file cannot be trusted to hold exactly one intact region; printable.
    Unverified(String),
}

#[derive(Debug)]
pub struct Edited {
    /// The new file.
    pub bytes: Vec<u8>,
    /// The exact bytes of the region in it, separator included.
    pub region: Vec<u8>,
}

const BOM: &[u8] = b"\xef\xbb\xbf";

/// CRLF when the first line ends so, else LF.
pub fn eol(bytes: &[u8]) -> &'static str {
    match bytes.iter().position(|&b| b == b'\n') {
        Some(at) if bytes[..at].ends_with(b"\r") => "\r\n",
        _ => "\n",
    }
}

/// Text from a file, cut and escaped for a message.
pub(crate) fn shown(text: &str) -> String {
    clipped(text, 80)
}

struct Line<'a> {
    /// Where `text` starts, after a byte order mark.
    start: usize,
    /// After the line end.
    end: usize,
    /// Without the line end.
    text: &'a [u8],
    ended: bool,
    /// Starts inside a TOML multi-line string: neither a marker nor a header.
    quoted: bool,
    /// Open TOML brackets at the start: a `[` there is an array, not a header.
    depth: usize,
}

/// The lines, and whether a multi-line string is left open.
fn lines(bytes: &[u8], format: Format) -> (Vec<Line<'_>>, bool) {
    let (states, open) = match format {
        Format::Toml => toml_states(bytes),
        _ => (Vec::new(), false),
    };
    let mut at = 0;
    let lines = bytes
        .split_inclusive(|&b| b == b'\n')
        .enumerate()
        .map(|(n, raw)| {
            let mut start = at;
            at += raw.len();
            let ended = raw.ends_with(b"\n");
            let mut text = raw.strip_suffix(b"\n").unwrap_or(raw);
            text = text.strip_suffix(b"\r").unwrap_or(text);
            if n == 0 && text.starts_with(BOM) {
                text = &text[BOM.len()..];
                start = BOM.len();
            }
            let (quoted, depth) = states.get(n).copied().unwrap_or_default();
            Line {
                start,
                end: at,
                text,
                ended,
                quoted,
                depth,
            }
        })
        .collect();
    (lines, open)
}

/// For each line start whether it is inside a multi-line string and how many brackets are open,
/// and whether such a string is left open. Invalid TOML is the parser's to report.
fn toml_states(bytes: &[u8]) -> (Vec<(bool, usize)>, bool) {
    let mut states = vec![(false, 0)];
    let (mut at, mut depth, mut comment) = (0, 0usize, false);
    // The open quote and whether it is a multi-line one.
    let mut quote: Option<(u8, bool)> = None;
    while let Some(&byte) = bytes.get(at) {
        at += 1;
        if byte == b'\n' {
            comment = false;
            quote = quote.filter(|&(_, multi)| multi);
            states.push((quote.is_some(), depth));
        } else if comment {
        } else if let Some((mark, multi)) = quote {
            if byte == b'\\' && mark == b'"' {
                // A line-ending backslash leaves the newline to be counted.
                at += usize::from(bytes.get(at) != Some(&b'\n'));
            } else if byte == mark && !multi {
                quote = None;
            } else if byte == mark && bytes[at..].starts_with(&[mark, mark]) {
                // Up to two quotes before the closing three belong to the string.
                at += bytes[at..].iter().take_while(|&&b| b == mark).count();
                quote = None;
            }
        } else {
            match byte {
                b'#' => comment = true,
                b'"' | b'\'' => {
                    let multi = bytes[at..].starts_with(&[byte, byte]);
                    at += if multi { 2 } else { 0 };
                    quote = Some((byte, multi));
                }
                b'[' | b'{' => depth += 1,
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    (states, matches!(quote, Some((_, true))))
}

fn wrap(format: Format) -> (&'static str, &'static str) {
    match format {
        Format::Markdown => ("<!-- ", " -->"),
        _ => ("# ", ""),
    }
}

/// Whether the line looks like a marker, well formed or not: a start or an end one, and its id.
fn candidate(format: Format, text: &[u8]) -> Option<(bool, String)> {
    let opener: &[u8] = match format {
        Format::Toml => b"#",
        Format::Markdown => b"<!--",
        Format::Json => return None,
    };
    let rest = text
        .trim_ascii_start()
        .strip_prefix(opener)?
        .trim_ascii_start();
    let (start, rest) = match rest.strip_prefix(b">>>") {
        Some(rest) => (true, rest),
        None => (false, rest.strip_prefix(b"<<<")?),
    };
    let id = rest.trim_ascii_start().strip_prefix(b"blindhunk:")?;
    let length = id
        .iter()
        .take_while(|&&b| b.is_ascii_alphanumeric() || b"-_:".contains(&b))
        .count();
    Some((start, String::from_utf8_lossy(&id[..length]).into_owned()))
}

/// The marker of an exactly formed start line.
fn start_marker(format: Format, text: &[u8]) -> Option<Marker> {
    let (open, close) = wrap(format);
    let inner = std::str::from_utf8(text)
        .ok()?
        .strip_prefix(open)?
        .strip_prefix(">>> blindhunk:")?
        .strip_suffix(close)?
        .strip_suffix(" >>>")?;
    let (id, rest) = inner.split_once(" v")?;
    let (version, digest) = rest.split_once(" blake3=")?;
    let (adapter, block) = id.split_once(':')?;
    let number: u32 = version.parse().ok()?;
    let hex = digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (is_id(adapter) && is_id(block) && number.to_string() == version && hex).then(|| Marker {
        adapter: adapter.to_owned(),
        block: block.to_owned(),
        version: number,
        blake3: digest.to_owned(),
    })
}

fn end_line(format: Format, adapter: &str, block: &str) -> String {
    let (open, close) = wrap(format);
    format!("{open}<<< blindhunk:{adapter}:{block} <<<{close}")
}

/// Why blocks are not edited in these bytes: another encoding, or line ends that only some
/// readers see, would hide an existing block.
fn not_text(bytes: &[u8]) -> Option<&'static str> {
    let bare = |(at, &b): (usize, &u8)| b == b'\r' && bytes.get(at + 1) != Some(&b'\n');
    if std::str::from_utf8(bytes).is_err() {
        Some("the file is not UTF-8")
    } else if bytes.contains(&0) {
        Some("the file holds a NUL byte")
    } else if bytes.iter().enumerate().any(bare) {
        Some("the file holds a carriage return without a line feed")
    } else {
        None
    }
}

/// Whether `id` occurs whole in the raw bytes. Without its NUL bytes, UTF-16 of either order
/// reads as ASCII.
fn holds_id(bytes: &[u8], id: &str) -> bool {
    let plain: Vec<u8> = bytes.iter().copied().filter(|&b| b != 0).collect();
    let goes_on = |b: &u8| b.is_ascii_alphanumeric() || b"-_".contains(b);
    plain
        .windows(id.len())
        .enumerate()
        .any(|(at, found)| found == id.as_bytes() && !plain.get(at + id.len()).is_some_and(goes_on))
}

/// Every region of the file, digests not checked. Any marker-like line that is not part of exactly
/// one well-formed region with its own id fails the whole file, and so does a file that is not
/// plain text.
pub fn markers(bytes: &[u8], format: Format) -> Result<Vec<Region>, String> {
    if format == Format::Json {
        return Err("JSON files hold no managed blocks".into());
    }
    if let Some(why) = not_text(bytes) {
        return Err(why.into());
    }
    let (lines, unclosed) = lines(bytes, format);
    if unclosed {
        return Err("a multi-line string is not closed".into());
    }
    let mut regions: Vec<Region> = Vec::new();
    let mut seen = HashSet::new();
    let mut open: Option<(Marker, usize, usize)> = None;
    for (number, line) in lines.iter().enumerate().filter(|(_, line)| !line.quoted) {
        let Some((is_start, id)) = candidate(format, line.text) else {
            continue;
        };
        let bad = |what: &str| format!("{what} at line {} (`{}`)", number + 1, shown(&id));
        if is_start {
            if open.is_some() {
                return Err(bad("a marker inside another block"));
            }
            let marker =
                start_marker(format, line.text).ok_or_else(|| bad("a malformed start marker"))?;
            open = Some((marker, line.start, line.end));
        } else {
            let (marker, start, body) = open
                .take()
                .ok_or_else(|| bad("an end marker without a start"))?;
            if line.text != end_line(format, &marker.adapter, &marker.block).as_bytes() {
                return Err(bad("an end marker that does not close its block"));
            }
            if !line.ended {
                return Err(bad("an end marker without a line end"));
            }
            if !seen.insert((marker.adapter.clone(), marker.block.clone())) {
                return Err(bad("a second block with the same id"));
            }
            regions.push(Region {
                marker,
                lines: start..line.end,
                body: body..line.start,
            });
        }
    }
    match open {
        Some((marker, ..)) => Err(format!(
            "block `{}:{}` has no end marker",
            shown(&marker.adapter),
            shown(&marker.block)
        )),
        None => Ok(regions),
    }
}

/// `Present` only for one intact region in a file whose every marker is well formed. `Absent` when
/// no line looks like a marker of this block; in bytes that are not plain text, when its id does
/// not occur at all.
pub fn locate(bytes: &[u8], format: Format, adapter: &str, block: &str) -> Located {
    let id = format!("{adapter}:{block}");
    match markers(bytes, format) {
        Ok(regions) => {
            let found = regions
                .into_iter()
                .find(|r| r.marker.adapter == adapter && r.marker.block == block);
            match found {
                None => Located::Absent,
                Some(r)
                    if blake3::hash(&bytes[r.body.clone()]).to_hex().as_str()
                        != r.marker.blake3 =>
                {
                    Located::Unverified(format!(
                        "the body of block `{}` does not match its marker",
                        shown(&id)
                    ))
                }
                Some(r) => Located::Present(r),
            }
        }
        Err(why) => {
            let named = if format == Format::Json {
                true
            } else if not_text(bytes).is_some() {
                holds_id(bytes, &id)
            } else {
                let (lines, unclosed) = lines(bytes, format);
                lines.iter().any(|line| {
                    // In an unclosed string the quoting cannot be trusted.
                    (unclosed || !line.quoted)
                        && candidate(format, line.text).is_some_and(|(_, found)| found == id)
                })
            };
            if named {
                Located::Unverified(why)
            } else {
                Located::Absent
            }
        }
    }
}

/// The marker lines around `body`, which takes the line end `eol`; no separator.
pub fn render(
    format: Format,
    adapter: &str,
    block: &str,
    version: u32,
    body: &str,
    eol: &str,
) -> Vec<u8> {
    let body: String = body.lines().flat_map(|line| [line, eol]).collect();
    let digest = blake3::hash(body.as_bytes()).to_hex();
    let (open, close) = wrap(format);
    let end = end_line(format, adapter, block);
    format!(
        "{open}>>> blindhunk:{adapter}:{block} v{version} blake3={digest} >>>{close}{eol}{body}{end}{eol}"
    )
    .into_bytes()
}

/// A block of tables goes at the end of the file, a block of keys before the first table.
fn holds_tables(body: &str) -> bool {
    body.lines()
        .map(str::trim_start)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .is_some_and(|line| line.starts_with('['))
}

fn line_end_length(bytes: &[u8]) -> usize {
    if bytes.ends_with(b"\r\n") {
        2
    } else {
        usize::from(bytes.ends_with(b"\n"))
    }
}

/// Where top-level keys go: the first table header; when a managed block holds that header, before
/// the block and its blank line.
fn key_position(bytes: &[u8], regions: &[Region]) -> usize {
    let (lines, _) = lines(bytes, Format::Toml);
    let header = lines.iter().find(|line| {
        !line.quoted && line.depth == 0 && line.text.trim_ascii_start().starts_with(b"[")
    });
    let Some(header) = header else {
        return bytes.len();
    };
    let Some(holder) = regions.iter().find(|r| r.lines.contains(&header.start)) else {
        return header.start;
    };
    let head = &bytes[..holder.lines.start];
    let rest = &head[..head.len() - line_end_length(head)];
    if rest.is_empty() || rest.ends_with(b"\n") {
        rest.len()
    } else {
        head.len()
    }
}

/// Adds a block that the file does not hold yet.
pub fn insert(
    bytes: &[u8],
    format: Format,
    adapter: &str,
    block: &str,
    version: u32,
    body: &str,
) -> Result<Edited, String> {
    if !is_id(adapter) || !is_id(block) {
        return Err("not a block id".into());
    }
    let regions = markers(bytes, format)?;
    if regions
        .iter()
        .any(|r| r.marker.adapter == adapter && r.marker.block == block)
    {
        return Err(format!("block `{adapter}:{block}` is already in the file"));
    }
    let eol = eol(bytes);
    let lines = render(format, adapter, block, version, body, eol);
    let at = if format == Format::Toml && !holds_tables(body) {
        key_position(bytes, &regions)
    } else {
        bytes.len()
    };
    let head = &bytes[..at];
    let mut region = Vec::new();
    if !head.is_empty() {
        if !head.ends_with(b"\n") {
            region.extend_from_slice(eol.as_bytes());
        }
        region.extend_from_slice(eol.as_bytes());
    }
    let start = at + region.len();
    region.extend_from_slice(&lines);
    let out = [head, &region, &bytes[at..]].concat();
    verified(out, region, format, adapter, block, start)
}

/// The edit, if the block is found again exactly where it was written.
fn verified(
    bytes: Vec<u8>,
    region: Vec<u8>,
    format: Format,
    adapter: &str,
    block: &str,
    start: usize,
) -> Result<Edited, String> {
    let end = start + region.len() - separator_length(&region);
    match locate(&bytes, format, adapter, block) {
        Located::Present(found) if found.lines == (start..end) => Ok(Edited { bytes, region }),
        Located::Unverified(why) => Err(why),
        _ => Err(format!(
            "block `{adapter}:{block}` would not be found again"
        )),
    }
}

fn separator_length(region: &[u8]) -> usize {
    region.iter().take_while(|&&b| b"\r\n".contains(&b)).count()
}

/// Where the recorded region stands in `bytes`, unchanged, and the block that it records.
fn recorded(bytes: &[u8], format: Format, region: &[u8]) -> Result<(Range<usize>, Region), String> {
    let own = match markers(region, format)?.as_slice() {
        [one] if one.lines == (separator_length(region)..region.len()) => one.clone(),
        _ => return Err("the recorded region is not one block".into()),
    };
    let marker = &own.marker;
    let id = format!("{}:{}", marker.adapter, marker.block);
    match locate(bytes, format, &marker.adapter, &marker.block) {
        Located::Present(found) if found.ends(bytes, region) => {
            Ok((found.lines.end - region.len()..found.lines.end, own))
        }
        Located::Present(_) => Err(format!("block `{id}` differs from the recorded one")),
        Located::Absent => Err(format!("block `{id}` is not in the file")),
        Located::Unverified(why) => Err(why),
    }
}

/// Swaps the block lines of the recorded region for `new`, which is `render` output (with the
/// file's `eol`) or an earlier region of the same block. The separator in the file stays.
pub fn replace(
    bytes: &[u8],
    format: Format,
    expected: &[u8],
    new: &[u8],
) -> Result<Edited, String> {
    let (at, Region { marker, .. }) = recorded(bytes, format, expected)?;
    let lines = &new[separator_length(new)..];
    let whole = matches!(
        locate(lines, format, &marker.adapter, &marker.block),
        Located::Present(found) if found.lines == (0..lines.len())
    );
    if !whole {
        return Err("the replacement is not this block".into());
    }
    let separator = &expected[..separator_length(expected)];
    let region = [separator, lines].concat();
    let out = [&bytes[..at.start], &region, &bytes[at.end..]].concat();
    let start = at.start + separator.len();
    verified(out, region, format, &marker.adapter, &marker.block, start)
}

/// Takes out exactly the recorded region, except that one line end of its separator stays when the
/// bytes do not show that the whole separator is still the block's (DEC-042):
/// a separator of one line end, when the text before no longer ends with a line feed;
/// a separator of two, when `insert` of the block into the result would not give `bytes` back.
/// Without an edit, blocks removed newest first come out exactly; in another order each removal
/// may leave one line end more.
pub fn remove(bytes: &[u8], format: Format, expected: &[u8]) -> Result<Vec<u8>, String> {
    let (at, own) = recorded(bytes, format, expected)?;
    let (head, tail) = (&bytes[..at.start], &bytes[at.end..]);
    let separator = &expected[..separator_length(expected)];
    let one = if separator.starts_with(b"\r\n") {
        2
    } else {
        separator.len().min(1)
    };
    let cut = [head, tail].concat();
    let whole = if separator.len() == one {
        head.ends_with(b"\n")
    } else {
        let Marker {
            adapter,
            block,
            version,
            ..
        } = &own.marker;
        std::str::from_utf8(&expected[own.body]).is_ok_and(|body| {
            insert(&cut, format, adapter, block, *version, body)
                .is_ok_and(|again| again.bytes == bytes)
        })
    };
    let out = if whole {
        cut
    } else {
        [head, &separator[..one], tail].concat()
    };
    markers(&out, format)?;
    Ok(out)
}
