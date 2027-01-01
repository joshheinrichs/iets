//! The NAR hash of a local tree. The call store has it under what `lstat`
//! says of the tree, so one that has not changed is not read again.

use std::io;
use std::path::{Path, PathBuf};

use crate::callstore::CallStore;
use crate::store::hash::{Hash, HashAlgo};
use crate::store::nar::{FileType, PathFilter, nar_hash_filtered};
use crate::syntax::symbol::FxHashMap;
use crate::trace::TreeFp;

/// The NAR hash and size of what is at `root`, `filter` asked once about each
/// entry below it.
pub(crate) fn nar_hash(
    store: Option<&CallStore>,
    root: &Path,
    filter: &mut PathFilter<'_>,
) -> io::Result<(Hash, u64)> {
    let Some(store) = store else {
        return nar_hash_filtered(root, HashAlgo::Sha256, filter);
    };
    let mut asked: FxHashMap<PathBuf, bool> = FxHashMap::default();
    let id = lstat_id(root, &mut |p, t| {
        let keep = filter(p, t);
        asked.insert(p.to_path_buf(), keep);
        keep
    });
    if let Some(found) = id.and_then(|id| decode(&store.read(&id)?)) {
        return Ok(found);
    }
    // names the error, when the first walk met one
    let (hash, size) = nar_hash_filtered(root, HashAlgo::Sha256, &mut |p, t| {
        asked.get(p).copied().unwrap_or_else(|| filter(p, t))
    })?;
    if let Some(id) = id {
        store.write(id, [hash.bytes(), &size.to_le_bytes()].concat());
    }
    Ok((hash, size))
}

/// `None` for a tree that can't be listed, or that changed so recently that
/// another change could leave the same times.
fn lstat_id(root: &Path, filter: &mut PathFilter<'_>) -> Option<[u8; 32]> {
    let mut fp = TreeFp::new(root)?;
    if root.symlink_metadata().ok()?.is_dir() {
        walk(root, &mut |p, t| {
            let keep = filter(p, t);
            fp.entry(p, t, keep);
            keep
        })
        .ok()?;
    }
    let stat = fp.finish_trusted()?;
    Some(blake3::derive_key("iets NAR hash by lstat 1", &stat))
}

/// Offers what is below `dir` to `filter`, in the order of a NAR.
fn walk(dir: &Path, filter: &mut PathFilter<'_>) -> io::Result<()> {
    let mut entries = (dir.read_dir()?)
        .map(|e| e.and_then(|e| Ok((e.file_name(), FileType::of(e.file_type()?)))))
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for (name, t) in entries {
        let p = dir.join(name);
        if filter(&p, t) && t == FileType::Directory {
            walk(&p, filter)?;
        }
    }
    Ok(())
}

fn decode(entry: &[u8]) -> Option<(Hash, u64)> {
    let (hash, size) = entry.split_last_chunk()?;
    let hash = Hash::from_bytes(HashAlgo::Sha256, hash).ok()?;
    Some((hash, u64::from_le_bytes(*size)))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::{self, FileTimes, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::thread;
    use std::time::{Duration, SystemTime};
    use tempfile::tempdir;

    /// The hash as a run finds it, checked against a plain dump, and whether
    /// a run before had it.
    fn hash(cache: &Path, root: &Path) -> (Hash, bool) {
        let store = CallStore::locate(cache.to_str(), false).unwrap();
        let keep = &mut |p: &Path, _| !p.ends_with("out");
        let known = lstat_id(root, keep).is_some_and(|id| store.read(&id).is_some());
        let found = nar_hash(Some(&store), root, keep).unwrap();
        store.flush();
        assert_eq!(
            found,
            nar_hash_filtered(root, HashAlgo::Sha256, keep).unwrap()
        );
        (found.0, known)
    }

    /// Longer than the times of a file are in doubt.
    fn settle() {
        thread::sleep(Duration::from_millis(2100));
    }

    #[test]
    fn a_tree_is_read_again_only_after_a_change() {
        type Edit = fn(&Path);
        let edits: [(&str, bool, Edit); 5] = [
            ("the same size and mtime", true, |root| {
                let file = root.join("d/file");
                let mtime = fs::metadata(&file).unwrap().modified().unwrap();
                fs::write(&file, "two").unwrap();
                let f = fs::File::options().write(true).open(&file).unwrap();
                f.set_times(FileTimes::new().set_modified(mtime)).unwrap();
            }),
            ("the mode", true, |root| {
                fs::set_permissions(root.join("d/file"), Permissions::from_mode(0o755)).unwrap();
            }),
            ("a name", true, |root| {
                fs::rename(root.join("d/file"), root.join("d/renamed")).unwrap();
            }),
            ("the target of a link", true, |root| {
                fs::remove_file(root.join("link")).unwrap();
                symlink("e", root.join("link")).unwrap();
            }),
            ("a file that is left out", false, |root| {
                fs::write(root.join("out"), "other").unwrap();
            }),
        ];
        let cache = tempdir().unwrap();
        let trees = edits.map(|edit| {
            let dir = tempdir().unwrap();
            fs::create_dir(dir.path().join("d")).unwrap();
            fs::write(dir.path().join("d/file"), "one").unwrap();
            fs::write(dir.path().join("out"), "left out").unwrap();
            symlink("d", dir.path().join("link")).unwrap();
            (dir, edit)
        });
        settle();
        let before = trees.each_ref().map(|(dir, _)| {
            let first = hash(cache.path(), dir.path());
            assert_eq!(hash(cache.path(), dir.path()), (first.0, true));
            first.0
        });
        for (dir, (_, _, edit)) in &trees {
            edit(dir.path());
        }
        settle();
        for ((dir, (what, changes, _)), before) in trees.iter().zip(before) {
            let (now, known) = hash(cache.path(), dir.path());
            assert_eq!((now != before, !known), (*changes, *changes), "{what}");
        }
    }

    #[test]
    fn a_tree_that_just_changed_is_not_kept() {
        let (dir, cache) = (tempdir().unwrap(), tempdir().unwrap());
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::write(root.join("x"), "one").unwrap();
        let soon = SystemTime::now() + Duration::from_secs(60);
        let f = fs::File::options()
            .write(true)
            .open(root.join("x"))
            .unwrap();
        f.set_times(FileTimes::new().set_modified(soon)).unwrap();
        for _ in 0..2 {
            assert!(!hash(cache.path(), &root).1);
        }
    }
}
