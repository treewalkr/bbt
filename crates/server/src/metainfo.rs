//! Reading a .torrent file: its name, files, piece size and info-hash.
//!
//! Only what the catalog needs. Version 1 and hybrid torrents are read; a torrent
//! with only the version 2 file tree is refused.

use sha1::{Digest, Sha1};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    #[error("not a .torrent file")]
    Malformed,
    #[error(".torrent file has no {0}")]
    Missing(&'static str),
    #[error(".torrent file names a path outside its own folder")]
    UnsafePath,
}

pub type Result<T> = std::result::Result<T, Error>;

/// Lists and dictionaries deeper than this are refused, so a crafted file can't
/// exhaust the stack.
const MAX_DEPTH: u32 = 64;

/// One file of a torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// Path inside the download folder, `/` between parts, the torrent's name first.
    pub path: String,
    pub length: u64,
    /// A padding file: zeros that make the next file start on a piece.
    pub pad: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metainfo {
    /// SHA-1 of the info dictionary, 40 lowercase hex digits.
    pub info_hash: String,
    pub name: String,
    pub piece_length: u64,
    /// The SHA-1 of each piece, 20 bytes apiece, in order.
    pub pieces: Vec<u8>,
    pub files: Vec<File>,
}

impl Metainfo {
    pub fn size(&self) -> u64 {
        self.files.iter().map(|f| f.length).sum()
    }
}

/// A bencoded value, borrowing from the bytes it was read from.
pub(crate) enum Value<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    List(Vec<Value<'a>>),
    Dict(Vec<(&'a [u8], Value<'a>)>),
}

impl<'a> Value<'a> {
    pub(crate) fn get(&self, key: &str) -> Option<&Value<'a>> {
        match self {
            Value::Dict(d) => d.iter().find(|(k, _)| *k == key.as_bytes()).map(|(_, v)| v),
            _ => None,
        }
    }

    pub(crate) fn bytes(&self) -> Option<&'a [u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub(crate) fn uint(&self) -> Option<u64> {
        match self {
            Value::Int(n) => u64::try_from(*n).ok(),
            _ => None,
        }
    }

    pub(crate) fn text(&self) -> Option<String> {
        self.bytes()
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }

    pub(crate) fn list(&self) -> Option<&[Value<'a>]> {
        match self {
            Value::List(items) => Some(items),
            _ => None,
        }
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    /// Where the top-level `info` value starts and ends.
    info: Option<(usize, usize)>,
}

impl<'a> Reader<'a> {
    fn peek(&self) -> Result<u8> {
        self.data.get(self.pos).copied().ok_or(Error::Malformed)
    }

    /// Digits up to `end`, which is consumed.
    fn number(&mut self, end: u8) -> Result<&'a str> {
        let len = self.data[self.pos..]
            .iter()
            .position(|&b| b == end)
            .ok_or(Error::Malformed)?;
        let s = std::str::from_utf8(&self.data[self.pos..self.pos + len])
            .map_err(|_| Error::Malformed)?;
        self.pos += len + 1;
        Ok(s)
    }

    fn string(&mut self) -> Result<&'a [u8]> {
        let len: usize = self.number(b':')?.parse().map_err(|_| Error::Malformed)?;
        let end = self.pos.checked_add(len).ok_or(Error::Malformed)?;
        let s = self.data.get(self.pos..end).ok_or(Error::Malformed)?;
        self.pos = end;
        Ok(s)
    }

    fn value(&mut self, depth: u32) -> Result<Value<'a>> {
        if depth > MAX_DEPTH {
            return Err(Error::Malformed);
        }
        match self.peek()? {
            b'i' => {
                self.pos += 1;
                let n = self.number(b'e')?.parse().map_err(|_| Error::Malformed)?;
                Ok(Value::Int(n))
            }
            b'l' => {
                self.pos += 1;
                let mut items = Vec::new();
                while self.peek()? != b'e' {
                    items.push(self.value(depth + 1)?);
                }
                self.pos += 1;
                Ok(Value::List(items))
            }
            b'd' => {
                self.pos += 1;
                let mut entries = Vec::new();
                while self.peek()? != b'e' {
                    let key = self.string()?;
                    let from = self.pos;
                    let value = self.value(depth + 1)?;
                    if depth == 0 && key == b"info" {
                        self.info = Some((from, self.pos));
                    }
                    entries.push((key, value));
                }
                self.pos += 1;
                Ok(Value::Dict(entries))
            }
            b'0'..=b'9' => Ok(Value::Bytes(self.string()?)),
            _ => Err(Error::Malformed),
        }
    }
}

/// Read any bencoded file, such as a torrent client's own records.
pub(crate) fn decode(data: &[u8]) -> Result<Value<'_>> {
    Reader {
        data,
        pos: 0,
        info: None,
    }
    .value(0)
}

/// Read a .torrent file.
pub fn parse(data: &[u8]) -> Result<Metainfo> {
    let mut reader = Reader {
        data,
        pos: 0,
        info: None,
    };
    let top = reader.value(0)?;
    let info = top.get("info").ok_or(Error::Missing("info"))?;
    let (from, to) = reader.info.ok_or(Error::Missing("info"))?;
    let text = |v: &Value, key: &str| {
        v.get(&format!("{key}.utf-8"))
            .and_then(Value::text)
            .or_else(|| v.get(key).and_then(Value::text))
    };
    let name = text(info, "name").ok_or(Error::Missing("name"))?;
    let name = part(&name)?;
    let piece_length = info
        .get("piece length")
        .and_then(Value::uint)
        .filter(|n| *n > 0)
        .ok_or(Error::Missing("piece length"))?;
    let pieces = info
        .get("pieces")
        .and_then(Value::bytes)
        .filter(|p| p.len() % 20 == 0)
        .ok_or(Error::Missing("pieces"))?
        .to_vec();
    let files = match info.get("files") {
        Some(Value::List(list)) => list
            .iter()
            .map(|f| {
                let length = f
                    .get("length")
                    .and_then(Value::uint)
                    .ok_or(Error::Missing("file length"))?;
                let parts = match f.get("path.utf-8").or_else(|| f.get("path")) {
                    Some(Value::List(parts)) if !parts.is_empty() => parts
                        .iter()
                        .map(|p| part(&p.text().ok_or(Error::Malformed)?))
                        .collect::<Result<Vec<_>>>()?,
                    _ => return Err(Error::Missing("file path")),
                };
                let attr = f.get("attr").and_then(Value::bytes).unwrap_or_default();
                let pad = attr.contains(&b'p')
                    || parts[0] == ".pad"
                    || parts
                        .last()
                        .is_some_and(|p| p.starts_with("_____padding_file_"));
                Ok(File {
                    path: format!("{name}/{}", parts.join("/")),
                    length,
                    pad,
                })
            })
            .collect::<Result<Vec<_>>>()?,
        Some(_) => return Err(Error::Malformed),
        None => vec![File {
            path: name.clone(),
            length: info
                .get("length")
                .and_then(Value::uint)
                .ok_or(Error::Missing("files"))?,
            pad: false,
        }],
    };
    Ok(Metainfo {
        info_hash: Sha1::digest(&data[from..to])
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        name,
        piece_length,
        pieces,
        files,
    })
}

/// One part of a path: never empty, `.` or `..`, and never holding a separator.
fn part(s: &str) -> Result<String> {
    if s.is_empty() || s == "." || s == ".." || s.contains(['/', '\\', '\0']) {
        return Err(Error::UnsafePath);
    }
    Ok(s.to_string())
}

/// Bencoded test torrents, built by hand.
#[cfg(test)]
pub(crate) mod testing {
    /// A torrent named `name`. `files` are (path parts, length); an empty list makes a
    /// single-file torrent of `single_len` bytes. Every piece hash is zeros.
    pub fn torrent(name: &str, files: &[(&[&str], u64)], single_len: u64) -> Vec<u8> {
        torrent_of(name, files, single_len, 0)
    }

    /// [`torrent`] with every byte of the piece hashes set to `content`, so two
    /// torrents can stand for the same data or for different data.
    pub fn torrent_of(
        name: &str,
        files: &[(&[&str], u64)],
        single_len: u64,
        content: u8,
    ) -> Vec<u8> {
        const PIECE: u64 = 262_144;
        let s = |t: &str| format!("{}:{t}", t.len());
        let mut info = String::from("d");
        if files.is_empty() {
            info += &format!("6:lengthi{single_len}e");
        } else {
            info += "5:filesl";
            for (path, len) in files {
                let parts: String = path.iter().map(|p| s(p)).collect();
                info += &format!("d6:lengthi{len}e4:pathl{parts}ee");
            }
            info += "e";
        }
        let total = files.iter().map(|(_, len)| len).sum::<u64>()
            + if files.is_empty() { single_len } else { 0 };
        let hashes = vec![content; total.div_ceil(PIECE) as usize * 20];
        info += &format!(
            "4:name{}12:piece lengthi{PIECE}e6:pieces{}:",
            s(name),
            hashes.len()
        );
        let mut out =
            format!("d8:announce{}4:info", s("http://tracker.test/announce")).into_bytes();
        out.extend_from_slice(info.as_bytes());
        out.extend_from_slice(&hashes);
        out.extend_from_slice(b"ee");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::testing::torrent;
    use super::*;

    #[test]
    fn reads_a_single_file_torrent() {
        let m = parse(&torrent("movie.mkv", &[], 5000)).unwrap();
        assert_eq!(m.name, "movie.mkv");
        assert_eq!(m.piece_length, 262_144);
        assert_eq!(m.pieces.len(), 20);
        assert_eq!(
            m.files,
            [File {
                path: "movie.mkv".into(),
                length: 5000,
                pad: false
            }]
        );
        assert_eq!(m.info_hash.len(), 40);
    }

    #[test]
    fn reads_files_and_spots_padding() {
        let m = parse(&torrent(
            "Show",
            &[
                (&["S01", "e1.mkv"], 700),
                (&[".pad", "324"], 324),
                (&["_____padding_file_0_if you see this file"], 10),
                (&["e2.mkv"], 900),
            ],
            0,
        ))
        .unwrap();
        let got: Vec<(&str, u64, bool)> = m
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.length, f.pad))
            .collect();
        assert_eq!(
            got,
            [
                ("Show/S01/e1.mkv", 700, false),
                ("Show/.pad/324", 324, true),
                ("Show/_____padding_file_0_if you see this file", 10, true),
                ("Show/e2.mkv", 900, false),
            ]
        );
        assert_eq!(m.size(), 1934);
    }

    #[test]
    fn info_hash_covers_only_the_info_dictionary() {
        // The well-known check value: SHA-1 of the bytes between `4:info` and the last `e`.
        let data = torrent("a", &[], 1);
        let from = data.windows(6).position(|w| w == b"4:info").unwrap() + 6;
        let want: String = Sha1::digest(&data[from..data.len() - 1])
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(parse(&data).unwrap().info_hash, want);
        // Another tracker address, same content: same hash.
        let other = String::from_utf8_lossy(&data).replace("tracker.test", "another.test");
        assert_eq!(parse(other.as_bytes()).unwrap().info_hash, want);
    }

    #[test]
    fn refuses_what_is_not_a_torrent() {
        assert_eq!(parse(b"<html>").unwrap_err(), Error::Malformed);
        assert_eq!(parse(b"").unwrap_err(), Error::Malformed);
        assert_eq!(parse(b"de").unwrap_err(), Error::Missing("info"));
        assert_eq!(
            parse(b"d4:infod4:name1:aee").unwrap_err(),
            Error::Missing("piece length")
        );
        let deep = "l".repeat(100_000);
        assert_eq!(parse(deep.as_bytes()).unwrap_err(), Error::Malformed);
        assert_eq!(
            parse(b"d4:info99999999999999999999:x").unwrap_err(),
            Error::Malformed
        );
    }

    #[test]
    fn refuses_paths_that_leave_the_folder() {
        for bad in ["..", "a/b", ""] {
            let data = torrent("Show", &[(&[bad, "x"], 1)], 0);
            assert_eq!(parse(&data).unwrap_err(), Error::UnsafePath, "{bad:?}");
        }
        assert_eq!(
            parse(&torrent("..", &[], 1)).unwrap_err(),
            Error::UnsafePath
        );
    }
}
