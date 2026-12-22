//! A bounded ustar reader for the archive `tar` writes inside the container. Only regular files
//! and directories are accepted; everything else is named and refused, and the reader stays in
//! sync past it so one bad entry never hides the others.

use std::io::{self, Read};

const BLOCK: usize = 512;

/// The refusal of a regular file over the entry cap.
pub const OVER_BYTES: &str = "artifact bytes cap exceeded";
/// With `OVER_BYTES`, the refusal reasons that are cap breaches.
pub const OVER_COUNT: &str = "artifact count cap exceeded";

#[derive(Debug, PartialEq, Eq)]
pub enum Item {
    File { name: String, data: Vec<u8> },
    Dir { name: String },
    Rejected { name: String, reason: String },
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// Fills `block`; false on a clean end of input before the first byte.
fn read_block(reader: &mut impl Read, block: &mut [u8; BLOCK]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < BLOCK {
        match reader.read(&mut block[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    match filled {
        0 => Ok(false),
        BLOCK => Ok(true),
        _ => Err(io::ErrorKind::UnexpectedEof.into()),
    }
}

fn skip(reader: &mut impl Read, bytes: u64) -> io::Result<()> {
    if io::copy(&mut reader.by_ref().take(bytes), &mut io::sink())? == bytes {
        Ok(())
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

fn octal(field: &[u8]) -> io::Result<u64> {
    if field[0] & 0x80 != 0 {
        return Err(invalid("base-256 numbers are not supported"));
    }
    let text = std::str::from_utf8(field).map_err(|_| invalid("number is not text"))?;
    let digits = text.trim_matches(|c| c == '\0' || c == ' ');
    u64::from_str_radix(digits, 8).map_err(|_| invalid("number is not octal"))
}

/// A size field: octal, or GNU base-256 (high bit set), which `tar` writes from 8 GiB on. Bit 6
/// is the sign.
fn size_field(field: &[u8]) -> io::Result<u64> {
    match field[0] {
        0..0x80 => octal(field),
        first if first & 0x40 != 0 => Err(invalid("negative size")),
        first => field[1..]
            .iter()
            .try_fold(u64::from(first & 0x3f), |n, b| {
                n.checked_mul(256)?.checked_add(u64::from(*b))
            })
            .ok_or_else(|| invalid("size overflows")),
    }
}

fn cstr(field: &[u8]) -> &[u8] {
    &field[..field.iter().position(|b| *b == 0).unwrap_or(field.len())]
}

/// `prefix/name` for a POSIX ustar header (the GNU format reuses the prefix bytes for other data).
fn full_name(block: &[u8; BLOCK]) -> Result<String, String> {
    let name = cstr(&block[..100]);
    let prefix = cstr(&block[345..500]);
    let posix = &block[257..263] == b"ustar\0";
    let joined = if posix && !prefix.is_empty() {
        [prefix, b"/", name].concat()
    } else {
        name.to_vec()
    };
    String::from_utf8(joined).map_err(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// `None` for an entry that names the archive root itself.
fn normalized(raw: &str) -> Option<&str> {
    let mut name = raw;
    while let Some(rest) = name.strip_prefix("./") {
        name = rest;
    }
    let name = name.trim_end_matches('/');
    (!name.is_empty() && name != ".").then_some(name)
}

fn leaves_work(name: &str) -> bool {
    name.starts_with('/') || name.split('/').any(|part| part == "..")
}

/// Longest GNU longname or pax header that is read; a longer one refuses the entry it names.
const NAME_HEADER_CAP: u64 = 4096;

/// What a GNU longname (`L`) or pax (`x`) header says about the entry after it.
#[derive(Default)]
struct Meta {
    name: Option<Result<String, String>>,
    size: Option<u64>,
}

/// The `path` and `size` records of a pax header (`<len> <key>=<value>\n`, `len` counts itself).
fn pax_records(mut data: &[u8]) -> Result<Meta, String> {
    let bad = || "malformed pax header".to_string();
    let mut meta = Meta::default();
    while !data.is_empty() {
        let space = data.iter().position(|b| *b == b' ').ok_or_else(bad)?;
        let len: usize = std::str::from_utf8(&data[..space])
            .ok()
            .and_then(|n| n.parse().ok())
            .ok_or_else(bad)?;
        if len <= space + 1 || len > data.len() || data[len - 1] != b'\n' {
            return Err(bad());
        }
        let record = &data[space + 1..len - 1];
        data = &data[len..];
        match record.iter().position(|b| *b == b'=') {
            Some(eq) if &record[..eq] == b"path" => {
                meta.name = Some(
                    String::from_utf8(record[eq + 1..].to_vec())
                        .map_err(|_| "name is not UTF-8".to_string()),
                );
            }
            Some(eq) if &record[..eq] == b"size" => {
                let size = std::str::from_utf8(&record[eq + 1..])
                    .ok()
                    .and_then(|n| n.parse::<u64>().ok())
                    .filter(|n| *n <= MAX_SIZE);
                meta.size = Some(size.ok_or_else(bad)?);
            }
            Some(_) => {}
            None => return Err(bad()),
        }
    }
    Ok(meta)
}

/// The largest size a 12-digit octal ustar field holds (8^12 - 1); a pax `size` above it is
/// malformed.
const MAX_SIZE: u64 = (1 << 36) - 1;

/// `size` rounded up to whole blocks.
fn padded(size: u64) -> io::Result<u64> {
    size.div_ceil(BLOCK as u64)
        .checked_mul(BLOCK as u64)
        .ok_or_else(|| invalid("entry size overflows"))
}

/// Reads every entry. Data of at most `max_entry` bytes is kept; a larger regular file is
/// skipped and refused, and an archive that ends inside its data ends there. A GNU longname or pax `path` names the entry after it (4096 bytes at
/// most; a larger or malformed one refuses that entry). A malformed or truncated header is an
/// error.
pub fn read_entries(mut reader: impl Read, max_entry: u64) -> io::Result<Vec<Item>> {
    let mut items = Vec::new();
    let mut block = [0u8; BLOCK];
    let mut meta: Option<Result<Meta, String>> = None;
    while read_block(&mut reader, &mut block)? {
        if block.iter().all(|b| *b == 0) {
            break;
        }
        let stored = octal(&block[148..156])?;
        let computed: u64 = block
            .iter()
            .enumerate()
            .map(|(i, b)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    u64::from(*b)
                }
            })
            .sum();
        if stored != computed {
            return Err(invalid("header checksum mismatch"));
        }
        let header_size = size_field(&block[124..136])?;
        let kind = block[156];
        if matches!(kind, b'L' | b'x' | b'g' | b'K') {
            let padded = padded(header_size)?;
            if matches!(kind, b'g' | b'K') {
                skip(&mut reader, padded)?;
            } else if header_size > NAME_HEADER_CAP {
                skip(&mut reader, padded)?;
                meta = Some(Err("name header exceeds 4096 bytes".into()));
            } else {
                let mut data = Vec::new();
                reader.by_ref().take(header_size).read_to_end(&mut data)?;
                if data.len() as u64 != header_size {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                skip(&mut reader, padded - header_size)?;
                meta = Some(if kind == b'x' {
                    pax_records(&data)
                } else {
                    let name = String::from_utf8(cstr(&data).to_vec());
                    Ok(Meta {
                        name: Some(name.map_err(|_| "name is not UTF-8".to_string())),
                        size: None,
                    })
                });
            }
            continue;
        }
        let (named, size, mut bad) = match meta.take() {
            Some(Ok(m)) => (m.name, m.size.unwrap_or(header_size), None),
            Some(Err(reason)) => (None, header_size, Some(reason)),
            None => (None, header_size, None),
        };
        let padded = padded(size)?;
        let raw = match named {
            Some(Ok(name)) => Ok(name),
            Some(Err(reason)) => {
                bad = Some(reason);
                full_name(&block)
            }
            None => full_name(&block),
        };
        let reject = |name: &str, reason: &str| Item::Rejected {
            name: name.into(),
            reason: reason.into(),
        };
        if let Some(reason) = bad {
            skip(&mut reader, padded)?;
            let (Ok(name) | Err(name)) = &raw;
            items.push(reject(normalized(name).unwrap_or(name), &reason));
            continue;
        }
        let item = match raw {
            Err(lossy) => {
                skip(&mut reader, padded)?;
                reject(&lossy, "name is not UTF-8")
            }
            Ok(raw) => {
                let Some(name) = normalized(&raw) else {
                    skip(&mut reader, padded)?;
                    continue;
                };
                let refusal = match kind {
                    _ if leaves_work(&raw) => Some("path leaves the work directory"),
                    b'2' => Some("symlink"),
                    b'1' => Some("hardlink"),
                    b'3' | b'4' | b'6' => Some("device or special file"),
                    b'0' | 0 if size > max_entry => Some(OVER_BYTES),
                    b'0' | 0 | b'5' => None,
                    _ => Some("unsupported entry type"),
                };
                match (refusal, kind) {
                    (Some(reason), _) => {
                        if let Err(e) = skip(&mut reader, padded) {
                            // The caller stops an archive at its cap, inside such an entry.
                            if reason != OVER_BYTES || e.kind() != io::ErrorKind::UnexpectedEof {
                                return Err(e);
                            }
                            items.push(reject(name, reason));
                            return Ok(items);
                        }
                        reject(name, reason)
                    }
                    (None, b'5') => {
                        skip(&mut reader, padded)?;
                        Item::Dir { name: name.into() }
                    }
                    (None, _) => {
                        let mut data = Vec::new();
                        reader.by_ref().take(size).read_to_end(&mut data)?;
                        if data.len() as u64 != size {
                            return Err(io::ErrorKind::UnexpectedEof.into());
                        }
                        skip(&mut reader, padded - size)?;
                        Item::File {
                            name: name.into(),
                            data,
                        }
                    }
                }
            }
        };
        items.push(item);
    }
    if meta.is_some() {
        return Err(invalid("archive ends after a name header"));
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(name: &str, kind: u8, size: usize, link: &str) -> Vec<u8> {
        let mut block = vec![0u8; 512];
        block[..name.len()].copy_from_slice(name.as_bytes());
        block[100..107].copy_from_slice(b"0000644");
        block[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
        block[156] = kind;
        block[157..157 + link.len()].copy_from_slice(link.as_bytes());
        block[257..263].copy_from_slice(b"ustar\0");
        block[148..156].copy_from_slice(b"        ");
        let sum: u32 = block.iter().map(|b| u32::from(*b)).sum();
        block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        block
    }

    fn entry(name: &str, kind: u8, data: &[u8], link: &str) -> Vec<u8> {
        let mut bytes = header(name, kind, data.len(), link);
        bytes.extend_from_slice(data);
        bytes.resize(bytes.len().div_ceil(512) * 512, 0);
        bytes
    }

    fn rejected(name: &str, reason: &str) -> Item {
        Item::Rejected {
            name: name.into(),
            reason: reason.into(),
        }
    }

    /// Only regular files and directories come back as entries; a symlink, hardlink, device,
    /// `..`, absolute or oversize entry is named and refused, and the reader stays in sync.
    #[test]
    fn rejects_symlink_and_oversize_entries() {
        let mut archive = Vec::new();
        archive.extend(entry("d/", b'5', b"", ""));
        archive.extend(entry("d/ok", b'0', b"abc", ""));
        archive.extend(entry("sym", b'2', b"", "/etc/passwd"));
        archive.extend(entry("hard", b'1', b"", "d/ok"));
        archive.extend(entry("dev", b'3', b"", ""));
        archive.extend(entry("fifo", b'6', b"", ""));
        archive.extend(entry("../up", b'0', b"x", ""));
        archive.extend(entry("a/../up", b'0', b"x", ""));
        archive.extend(entry("/abs", b'0', b"x", ""));
        archive.extend(entry("big", b'0', b"0123456789", ""));
        archive.extend(entry("contig", b'7', b"", ""));
        archive.extend(entry("./after", b'\0', b"zz", ""));
        archive.extend(vec![0u8; 1024]);
        let items = read_entries(&archive[..], 8).unwrap();
        assert_eq!(
            items,
            [
                Item::Dir { name: "d".into() },
                Item::File {
                    name: "d/ok".into(),
                    data: b"abc".to_vec()
                },
                rejected("sym", "symlink"),
                rejected("hard", "hardlink"),
                rejected("dev", "device or special file"),
                rejected("fifo", "device or special file"),
                rejected("../up", "path leaves the work directory"),
                rejected("a/../up", "path leaves the work directory"),
                rejected("/abs", "path leaves the work directory"),
                rejected("big", "artifact bytes cap exceeded"),
                rejected("contig", "unsupported entry type"),
                Item::File {
                    name: "after".into(),
                    data: b"zz".to_vec()
                },
            ]
        );
    }

    #[test]
    fn corrupt_archives_are_errors_not_panics() {
        let mut bad_sum = entry("f", b'0', b"abc", "");
        bad_sum[148] = b'9';
        assert!(read_entries(&bad_sum[..], 8).is_err(), "checksum");
        let cut = entry("f", b'0', b"abcdef", "");
        assert!(read_entries(&cut[..512 + 3], 8).is_err(), "truncated data");
        assert!(read_entries(&cut[..100], 8).is_err(), "truncated header");
        let mut size = header("f", b'0', 0, "");
        size[124] = 0x80;
        size[148..156].copy_from_slice(b"        ");
        let sum: u32 = size.iter().map(|b| u32::from(*b)).sum();
        size[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        assert!(read_entries(&size[..], 8).is_err(), "base-256 size");
        assert_eq!(read_entries(&b""[..], 8).unwrap(), []);
        // A pax size no ustar field can hold is a malformed header, not an overflow.
        let mut huge = pax(&[("size", "18446744073709551615")]);
        huge.extend(entry("f", b'0', b"abc", ""));
        assert_eq!(
            read_entries(&huge[..], 8).unwrap(),
            [rejected("f", "malformed pax header")]
        );
        let mut max = pax(&[("size", "68719476735")]);
        max.extend(entry("f", b'0', b"abc", ""));
        // Over the cap, the reader stops where the data was cut.
        assert_eq!(
            read_entries(&max[..], 8).unwrap(),
            [rejected("f", "artifact bytes cap exceeded")]
        );
    }

    /// `f` with these twelve bytes as its size field, followed by `data`.
    fn sized(field: [u8; 12], data: &[u8]) -> Vec<u8> {
        let mut block = header("f", b'0', 0, "");
        block[124..136].copy_from_slice(&field);
        block[148..156].copy_from_slice(b"        ");
        let sum: u32 = block.iter().map(|b| u32::from(*b)).sum();
        block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        block.extend_from_slice(data);
        block.resize(block.len().div_ceil(512) * 512, 0);
        block
    }

    fn base256(value: u64) -> [u8; 12] {
        let mut field = [0; 12];
        field[0] = 0x80;
        field[4..].copy_from_slice(&value.to_be_bytes());
        field
    }

    /// GNU `tar` writes sizes of 8 GiB and more in base-256.
    #[test]
    fn base_256_sizes_are_read_with_overflow_checks() {
        let small = sized(base256(3), b"abc");
        assert_eq!(
            read_entries(&small[..], 8).unwrap(),
            [Item::File {
                name: "f".into(),
                data: b"abc".to_vec()
            }]
        );
        // 8 GiB, the first size octal cannot hold, and the largest one: both over the cap.
        for size in [1 << 33, u64::MAX / 1024] {
            let cut = sized(base256(size), b"abc");
            assert_eq!(
                read_entries(&cut[..], 8).unwrap(),
                [rejected("f", "artifact bytes cap exceeded")],
                "{size}"
            );
        }
        let negative = [0xff; 12];
        let mut wide = [0xff; 12];
        wide[0] = 0x80;
        for field in [negative, wide, base256(u64::MAX)] {
            assert!(
                read_entries(&sized(field, b"abc")[..], 8).is_err(),
                "{field:?}"
            );
        }
        // Data cut short of a size within the cap is still a broken archive.
        let short = sized(base256(8), b"");
        assert!(read_entries(&short[..], 8).is_err());
    }

    fn long_header(kind: u8, data: &[u8]) -> Vec<u8> {
        entry("././@LongLink", kind, data, "")
    }

    fn pax(records: &[(&str, &str)]) -> Vec<u8> {
        let mut data = Vec::new();
        for (key, value) in records {
            let body = format!(" {key}={value}\n");
            let mut len = body.len() + 1;
            while len != body.len() + len.to_string().len() {
                len = body.len() + len.to_string().len();
            }
            data.extend(format!("{len}{body}").into_bytes());
        }
        entry("PaxHeader/x", b'x', &data, "")
    }

    /// A GNU longname and a pax `path=` record each name the entry that follows.
    #[test]
    fn long_names_come_from_gnu_longname_and_pax_records() {
        let long = format!("{}/{}", "a".repeat(80), "b".repeat(80));
        let mut gnu_data = long.clone().into_bytes();
        gnu_data.push(0);
        let mut archive = long_header(b'L', &gnu_data);
        archive.extend(entry(&long[..100], b'0', b"gnu", ""));
        archive.extend(pax(&[("mtime", "1.5"), ("path", &long), ("comment", "x")]));
        archive.extend(entry("truncated", b'0', b"pax", ""));
        archive.extend(entry("plain", b'0', b"p", ""));
        archive.extend(pax(&[("path", "../escape")]));
        archive.extend(entry("t2", b'0', b"x", ""));
        archive.extend(long_header(b'K', b"/some/link\0"));
        archive.extend(entry("sym", b'2', b"", "/some/link"));
        archive.extend(entry("global", b'g', b"19 comment=hello\n", ""));
        archive.extend(entry("after", b'0', b"z", ""));
        let items = read_entries(&archive[..], 64).unwrap();
        assert_eq!(
            items,
            [
                Item::File {
                    name: long.clone(),
                    data: b"gnu".to_vec()
                },
                Item::File {
                    name: long.clone(),
                    data: b"pax".to_vec()
                },
                Item::File {
                    name: "plain".into(),
                    data: b"p".to_vec()
                },
                rejected("../escape", "path leaves the work directory"),
                rejected("sym", "symlink"),
                Item::File {
                    name: "after".into(),
                    data: b"z".to_vec()
                },
            ]
        );
    }

    /// A name header past 4096 bytes, or an unusable one, is a recorded refusal of the entry it
    /// names, never a silent drop; a header with no entry after it is an error.
    #[test]
    fn unusable_name_headers_refuse_the_next_entry() {
        let mut archive = long_header(b'L', &vec![b'n'; 5000]);
        archive.extend(entry("short", b'0', b"x", ""));
        archive.extend(pax(&[("path", &"p".repeat(4100))]));
        archive.extend(entry("short2", b'0', b"x", ""));
        archive.extend(entry("ok", b'0', b"y", ""));
        let items = read_entries(&archive[..], 64).unwrap();
        assert_eq!(
            items,
            [
                rejected("short", "name header exceeds 4096 bytes"),
                rejected("short2", "name header exceeds 4096 bytes"),
                Item::File {
                    name: "ok".into(),
                    data: b"y".to_vec()
                },
            ]
        );
        let dangling = long_header(b'L', b"name\0");
        assert!(read_entries(&dangling[..], 64).is_err());
    }
}
