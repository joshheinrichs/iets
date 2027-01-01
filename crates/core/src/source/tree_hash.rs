//! The NAR hash of a local tree. The call store has it under the id that git
//! gives the tree, so a tree is read once, whichever checkout it is in.
//! Outside a repository, it has it under what `lstat` says of the tree.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::git_index::{Id, Index};
use crate::callstore::CallStore;
use crate::store::hash::{Hash, HashAlgo, Hasher};
use crate::store::nar::{FileType, PathFilter, nar_hash_filtered};
use crate::syntax::symbol::FxHashMap;
use crate::sys::OsStrExt;
use crate::sys::fs::is_executable;
use crate::trace::TreeFp;

/// With more than this to read for its id, a tree goes by `lstat`: it has a
/// build directory in it, or `.git`.
const READ_LIMIT: u64 = 16 << 20;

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
    let mut filter = |p: &Path, t| match asked.get(p) {
        Some(keep) => *keep,
        None => {
            let keep = filter(p, t);
            asked.insert(p.to_path_buf(), keep);
            keep
        }
    };
    let id = git_id(store, root, &mut filter).or_else(|| lstat_id(root, &mut filter));
    if let Some(found) = id.and_then(|id| decode(&store.read(&id)?)) {
        return Ok(found);
    }
    // names the error, when the walk for the id met one
    let (hash, size) = nar_hash_filtered(root, HashAlgo::Sha256, &mut filter)?;
    if let Some(id) = id {
        store.write(id, [hash.bytes(), &size.to_le_bytes()].concat());
    }
    Ok((hash, size))
}

/// The id of the tree as it is on disk. Its size goes with it: git can write
/// a blob to disk with other line ends, and the index has the id of the blob.
fn git_id(store: &CallStore, root: &Path, filter: &mut PathFilter<'_>) -> Option<[u8; 32]> {
    let t = FileType::of(root.symlink_metadata().ok()?.file_type());
    let repo = root.ancestors().find(|d| d.join(".git").exists())?;
    let index = (store.indexes).get_or_insert(repo.to_path_buf(), Default::default());
    let mut tree = GitTree {
        index: index.get_or_init(|| Index::load(repo)).as_ref()?,
        filter,
        size: 0,
        left: READ_LIMIT,
    };
    let (mode, id) = tree.node(root, t)?;
    let text = [mode.as_bytes(), &id, &tree.size.to_le_bytes()].concat();
    Some(blake3::derive_key("iets NAR hash by git id 1", &text))
}

struct GitTree<'a, 'b> {
    index: &'a Index,
    filter: &'a mut PathFilter<'b>,
    /// The bytes in all files.
    size: u64,
    /// The bytes it may still read.
    left: u64,
}

impl GitTree<'_, '_> {
    /// The mode and the id that git gives what is at `path`.
    fn node(&mut self, path: &Path, t: FileType) -> Option<(&'static str, Id)> {
        match t {
            FileType::Regular => {
                let st = fs::symlink_metadata(path).ok()?;
                self.size += st.len();
                let id = match self.index.blob(path, &st) {
                    Some(id) => id,
                    None => {
                        self.left = self.left.checked_sub(st.len())?;
                        object("blob", &fs::read(path).ok()?)
                    }
                };
                let mode = if is_executable(&st) {
                    "100755"
                } else {
                    "100644"
                };
                Some((mode, id))
            }
            FileType::Symlink => {
                let target = fs::read_link(path).ok()?;
                Some(("120000", object("blob", target.as_os_str().as_bytes())))
            }
            FileType::Directory => {
                let mut entries = Vec::new();
                for (name, t) in list(path).ok()? {
                    let p = path.join(&name);
                    if (self.filter)(&p, t) {
                        let (mode, id) = self.node(&p, t)?;
                        // git sorts a directory as if its name ended in a slash
                        let end: &[u8] = if t == FileType::Directory { b"/" } else { b"" };
                        entries.push(([name.as_bytes(), end].concat(), name, mode, id));
                    }
                }
                entries.sort_unstable();
                let mut tree = Vec::new();
                for (_, name, mode, id) in &entries {
                    for part in [mode.as_bytes(), b" ", name.as_bytes(), b"\0", id] {
                        tree.extend_from_slice(part);
                    }
                }
                Some(("40000", object("tree", &tree)))
            }
            FileType::Unknown => None,
        }
    }
}

fn object(kind: &str, bytes: &[u8]) -> Id {
    let mut h = Hasher::new(HashAlgo::Sha1);
    h.update(format!("{kind} {}\0", bytes.len()).as_bytes());
    h.update(bytes);
    *h.finish().bytes().first_chunk().expect("20 bytes")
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
    for (name, t) in list(dir)? {
        let p = dir.join(name);
        if filter(&p, t) && t == FileType::Directory {
            walk(&p, filter)?;
        }
    }
    Ok(())
}

/// The entries of `dir`, in the order of a NAR.
fn list(dir: &Path) -> io::Result<Vec<(OsString, FileType)>> {
    let mut entries = (dir.read_dir()?)
        .map(|e| e.and_then(|e| Ok((e.file_name(), FileType::of(e.file_type()?)))))
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

fn decode(entry: &[u8]) -> Option<(Hash, u64)> {
    let (hash, size) = entry.split_last_chunk()?;
    let hash = Hash::from_bytes(HashAlgo::Sha256, hash).ok()?;
    Some((hash, u64::from_le_bytes(*size)))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::git::tests::run;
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

    /// The id of `root`, when `left` bytes are enough to read.
    fn id(root: &Path, left: u64) -> Option<String> {
        let mut tree = GitTree {
            index: &Index::load(root)?,
            filter: &mut |p, _| !p.ends_with(".git"),
            size: 0,
            left,
        };
        let (_, id) = tree.node(root, FileType::Directory)?;
        Some(id.iter().map(|b| format!("{b:02x}")).collect())
    }

    #[test]
    fn a_tree_has_the_id_that_git_gives_it() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let long = "n".repeat(200);
        for name in ["a/x", "a.b", "a-", "a0", "b/c/d", &format!("b/{long}"), "é"] {
            let file = root.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, name).unwrap();
            // git trusts no file that is as new as the index
            let f = fs::File::options().write(true).open(&file).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(60))
                .unwrap();
        }
        fs::set_permissions(root.join("a0"), Permissions::from_mode(0o755)).unwrap();
        symlink("a/x", root.join("link")).unwrap();
        run(root, &["init", "-q"]);
        for version in ["2", "4"] {
            run(root, &["add", "-A"]);
            run(root, &["update-index", "--index-version", version]);
            let want = run(root, &["write-tree"]);
            assert_eq!(id(root, 0), Some(want), "version {version}");
        }
        fs::write(root.join("a/x"), "new").unwrap();
        fs::write(root.join("untracked"), "u").unwrap();
        let changed = id(root, 4);
        assert_eq!(id(root, 3), None);
        run(root, &["add", "-A"]);
        assert_eq!(changed, Some(run(root, &["write-tree"])));
        // a version 3 entry, whose blob is empty
        fs::write(root.join("later"), "later").unwrap();
        run(root, &["update-index", "--index-version", "2"]);
        run(root, &["add", "-N", "later"]);
        let later = id(root, 100);
        run(root, &["add", "-A"]);
        assert_eq!(later, Some(run(root, &["write-tree"])));
    }

    #[test]
    fn an_index_that_says_too_little_is_not_used() {
        let filter = ["config", "filter.strip.clean", "cat"];
        let lfs = ["config", "filter.lfs.clean", "cat"];
        let split = ["update-index", "--split-index"];
        let cases: [(&[&str], &[&str], bool); 4] = [
            (&["init", "-q"], &lfs, true),
            (&["init", "-q"], &filter, false),
            (&["init", "-q"], &split, false),
            (&["init", "-q", "--object-format=sha256"], &lfs, false),
        ];
        for (init, then, used) in cases {
            let dir = tempdir().unwrap();
            fs::write(dir.path().join("x"), "x").unwrap();
            run(dir.path(), init);
            run(dir.path(), &["add", "-A"]);
            run(dir.path(), then);
            assert_eq!(id(dir.path(), 100).is_some(), used, "{init:?} {then:?}");
        }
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
