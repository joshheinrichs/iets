//! What the index of a git repository says of its working tree: the blob id
//! of each file, and the `lstat` of the file when git hashed it.

use std::fs::{self, Metadata};
use std::ops::Range;
use std::path::{Path, PathBuf};

use super::scm::git::git_dir;
use crate::git;
use crate::sys::OsStrExt;
use crate::sys::fs::{ctime_ns, file_id, mtime_ns};

/// A SHA-1 id. Another repository has no `Index`.
pub(super) type Id = [u8; 20];

const STAGE: u16 = 0x3000;
/// The entry has more flags, none of which a plain file has.
const EXTENDED: u16 = 0x4000;
/// Where the id and the flags of an entry are.
const ID: usize = 40;
const FLAGS: usize = 60;

pub(crate) struct Index {
    root: PathBuf,
    written: i64,
    raw: Vec<u8>,
    paths: Vec<u8>,
    /// Sorted by path.
    entries: Vec<Entry>,
}

struct Entry {
    at: usize,
    path: Range<usize>,
}

impl Index {
    /// The index of the repository at `root`, when a file with the blob id
    /// and the size that it gives can have one content only.
    pub(super) fn load(root: &Path) -> Option<Index> {
        let list = ["config", "--list", "--name-only", "-z"];
        let (0, keys) = git::output(git::plumbing(root).args(list)).ok()? else {
            return None;
        };
        // a filter can drop a part of the file from the blob; LFS hashes it
        let unsure = |k: &[u8]| {
            k == b"extensions.objectformat"
                || k.starts_with(b"filter.") && !k.starts_with(b"filter.lfs.")
        };
        if keys.split(|b| *b == 0).any(unsure) {
            return None;
        }
        let file = git_dir(root)?.join("index");
        let written = mtime_ns(&fs::metadata(&file).ok()?);
        let raw = fs::read(&file).ok()?;
        let (paths, entries) = parse(&raw)?;
        Some(Index {
            root: root.to_path_buf(),
            written,
            raw,
            paths,
            entries,
        })
    }

    /// The blob id of the file at `path`, unless it may have changed since.
    pub(super) fn blob(&self, path: &Path, st: &Metadata) -> Option<Id> {
        let name = path.strip_prefix(&self.root).ok()?.as_os_str().as_bytes();
        let found = (self.entries).binary_search_by(|e| self.paths[e.path.clone()].cmp(name));
        let raw = &self.raw[self.entries[found.ok()?].at..];
        let n = |at| be32(raw, at);
        let time = |at| Some(i64::from(n(at)?) * 1_000_000_000 + i64::from(n(at + 4)?));
        let (ctime, mtime, ino, mode, size) = (time(0)?, time(8)?, n(20)?, n(24)?, n(36)?);
        let same = be16(raw, FLAGS)? & (STAGE | EXTENDED) == 0
            && mode >> 12 == 0o10
            && mtime < self.written
            && (ctime, mtime) == (ctime_ns(path, st), mtime_ns(st))
            && (ino, size) == (file_id(path, st).1 as u32, st.len() as u32);
        // git gives a file that it could not trust the size 0
        if !same || size == 0 {
            return None;
        }
        raw[ID..].first_chunk().copied()
    }
}

fn be16(raw: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*raw.get(at..)?.first_chunk()?))
}

fn be32(raw: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(*raw.get(at..)?.first_chunk()?))
}

/// The paths of an index file, and its entries (git's
/// Documentation/gitformat-index.adoc).
fn parse(raw: &[u8]) -> Option<(Vec<u8>, Vec<Entry>)> {
    let (version, count) = (be32(raw, 4)?, be32(raw, 8)?);
    if !raw.starts_with(b"DIRC") || !(2..=4).contains(&version) {
        return None;
    }
    let raw = &raw[..raw.len().checked_sub(size_of::<Id>())?];
    let (mut paths, mut entries) = (Vec::new(), Vec::new());
    let (mut at, mut last) = (12, 0..0);
    for _ in 0..count {
        let more = be16(raw, at + FLAGS)? & EXTENDED != 0;
        let fixed = if more { 64 } else { 62 };
        let mut name = at + fixed;
        let start = paths.len();
        if version == 4 {
            let cut;
            (cut, name) = offset(raw, name)?;
            let keep = last.len().checked_sub(cut)?;
            paths.extend_from_within(last.start..last.start + keep);
        }
        let len = raw.get(name..)?.iter().position(|b| *b == 0)?;
        paths.extend_from_slice(&raw[name..name + len]);
        last = start..paths.len();
        entries.push(Entry {
            at,
            path: last.clone(),
        });
        at = match version {
            4 => name + len + 1,
            _ => at + ((fixed + len + 8) & !7),
        };
    }
    // one with a small letter changes what the entries mean
    while at < raw.len() {
        if !raw[at].is_ascii_uppercase() {
            return None;
        }
        at += 8 + be32(raw, at + 4)? as usize;
    }
    Some((paths, entries))
}

/// The number at `at`, as git's varint.c writes one, and where it ends.
fn offset(raw: &[u8], mut at: usize) -> Option<(usize, usize)> {
    let mut byte = *raw.get(at)?;
    let mut n = usize::from(byte & 127);
    while byte & 128 != 0 {
        at += 1;
        byte = *raw.get(at)?;
        n = (n.checked_add(1)?.checked_mul(128)?) | usize::from(byte & 127);
    }
    Some((n, at + 1))
}
