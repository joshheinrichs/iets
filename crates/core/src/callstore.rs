//! The results of `builtins.cached` on disk (docs/explanation/cached-calls.md):
//! one pack (`treestore::pack`) for each run that stored something.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::cachefs::{self, SUM, Shape};
use crate::parallel::shared::SharedMap;
use crate::source::git_index::Index;
use crate::treestore::pack::{Id, PackWriter, Packs, prepare};

pub struct CallStore {
    root: PathBuf,
    packs: Packs,
    /// The pack of this run.
    new: Mutex<Option<PackWriter>>,
    /// The index of each repository that has an input of this run.
    pub(crate) indexes: SharedMap<PathBuf, Arc<OnceLock<Option<Index>>>>,
    timings: bool,
}

impl CallStore {
    /// `calls/` in the cache root. `None` when it is not iets's to write in.
    pub fn locate(override_dir: Option<&str>, timings: bool) -> Option<CallStore> {
        let root = cachefs::root(override_dir)?.join("calls");
        cachefs::prepare(&root, Shape::Packs, timings).then(|| CallStore {
            packs: Packs::open(&root),
            root,
            new: Mutex::default(),
            indexes: SharedMap::default(),
            timings,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn read(&self, id: &Id) -> Option<Vec<u8>> {
        let set = self.packs.snapshot();
        let (pack, loc) = set.find(id)?;
        let mut entry = pack.read(loc).ok()?;
        // the id is no hash of the entry, and a pack trusts its payloads
        let sum = entry.split_off(entry.len().checked_sub(SUM)?);
        (sum == cachefs::checksum("", &[id, &entry])).then_some(entry)
    }

    /// A write that fails costs a later run the call.
    pub(crate) fn write(&self, id: Id, mut entry: Vec<u8>) {
        entry.extend_from_slice(&cachefs::checksum("", &[&id, &entry]));
        let entry = prepare(entry);
        let mut new = self.new.lock().unwrap();
        if new.is_none()
            && let Ok(w) = PackWriter::new(&self.root)
        {
            *new = Some(w);
        }
        if let Some(w) = &mut *new
            && w.add_prepared(id, entry).is_err()
        {
            *new = None;
        }
    }

    /// Ends the pack of this run.
    pub(crate) fn flush(&self) {
        let Some(new) = self.new.lock().unwrap().take() else {
            return;
        };
        if new.finish().is_err() {
            return;
        }
        if let Some(_lock) = cachefs::write_lock(&self.root) {
            let _ = self.packs.merge();
        }
        cachefs::maybe_sweep(&self.root, Shape::Packs, self.timings);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::{Seek, SeekFrom, Write};
    use tempfile::tempdir;

    fn store(dir: &Path) -> CallStore {
        CallStore::locate(dir.to_str(), false).unwrap()
    }

    fn packs(dir: &Path) -> Vec<PathBuf> {
        (fs::read_dir(dir.join("calls")).unwrap())
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "pack"))
            .collect()
    }

    #[test]
    fn a_run_is_one_pack_and_few_packs_stay() {
        let dir = tempdir().unwrap();
        for run in 0..20u8 {
            let s = store(dir.path());
            for i in 0..50u8 {
                s.write([run, i].repeat(16).try_into().unwrap(), vec![run, i, 7]);
            }
            s.flush();
        }
        assert!(packs(dir.path()).len() < 8, "{:?}", packs(dir.path()));
        let s = store(dir.path());
        for run in 0..20u8 {
            let id = [run, 49].repeat(16).try_into().unwrap();
            assert_eq!(s.read(&id), Some(vec![run, 49, 7]));
        }
        assert_eq!(s.read(&[99; 32]), None);
    }

    #[test]
    fn a_damaged_entry_is_a_miss() {
        let dir = tempdir().unwrap();
        let s = store(dir.path());
        s.write([1; 32], b"some bytes".to_vec());
        s.flush();
        let pack = packs(dir.path()).pop().unwrap();
        let mut f = OpenOptions::new().write(true).open(&pack).unwrap();
        f.seek(SeekFrom::Start(12)).unwrap();
        f.write_all(b"X").unwrap();
        assert_eq!(store(dir.path()).read(&[1; 32]), None);
    }
}
