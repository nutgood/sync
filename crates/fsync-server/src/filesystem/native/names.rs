//! NAS and desktop programs keep their own files beside user data. Leave
//! them out of the listing without ever deleting them. The record in the
//! private pool names the exceptions, so a restart sees the same tree:
//! names which Sync itself published, and folders deleted in Sync which
//! have to stay on disk because they still hold such files.
use super::*;
use crate::filesystem::config::{DEFAULT_IGNORE, matches_name};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

const FILE: &str = "ignored-names";
const NEXT: &str = "ignored-names.new";

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Record {
    published: BTreeSet<String>,
    /// Path and directory identity.
    kept: BTreeMap<String, String>,
}

pub(super) struct Names {
    dir: File,
    /// Trees attached before these rules existed have receipts for such
    /// names. Hiding one would look like a deletion, so they keep them all.
    record: Option<Mutex<Record>>,
}

/// The rule that leaves a name out.
pub(super) fn rule(name: &str) -> Option<&'static str> {
    DEFAULT_IGNORE.into_iter().find(|p| matches_name(p, name))
}

pub(super) fn metadata(name: &str) -> bool {
    rule(name).is_some()
}

fn inside(path: &str) -> bool {
    path.split('/').any(metadata)
}

impl Names {
    pub fn create(dir: File) -> Checked<Self> {
        let names = Self {
            dir,
            record: Some(Mutex::default()),
        };
        names.save(&Record::default())?;
        Ok(names)
    }

    pub fn load(dir: File) -> Checked<Self> {
        let record = match paths::current(&dir, FILE) {
            Err(Fault::Missing) => None,
            Ok(Some(stamp)) => {
                let file = paths::regular(&dir, FILE, &stamp)?;
                let record: Record = serde_json::from_reader(std::io::BufReader::new(file))
                    .map_err(|_| Failure::Identity)?;
                Some(Mutex::new(record))
            }
            _ => return Err(Failure::Identity),
        };
        Ok(Self { dir, record })
    }

    fn save(&self, record: &Record) -> Checked<()> {
        paths::unlink(&self.dir, NEXT)?;
        let mut f = paths::exclusive(&self.dir, NEXT)?;
        f.write_all(&serde_json::to_vec(record).map_err(|_| Failure::Unavailable)?)?;
        f.sync_all()?;
        drop(f);
        fs::renameat(&self.dir, NEXT, &self.dir, FILE).map_err(|_| Failure::Unavailable)?;
        self.dir.sync_all()?;
        Ok(())
    }

    fn read<T: Default>(&self, get: impl FnOnce(&Record) -> T) -> Checked<T> {
        let Some(record) = &self.record else {
            return Ok(T::default());
        };
        Ok(get(&*record.lock().map_err(|_| Failure::Unavailable)?))
    }

    fn update(&self, change: impl FnOnce(&mut Record)) -> Checked<()> {
        let Some(record) = &self.record else {
            return Ok(());
        };
        let mut current = record.lock().map_err(|_| Failure::Unavailable)?;
        let mut next = current.clone();
        change(&mut next);
        if next != *current {
            self.save(&next)?;
            *current = next;
        }
        Ok(())
    }

    /// Everything below an ignored folder is ignored too. A path which Sync
    /// published is an exception for itself, never for its neighbors.
    pub fn ignored(&self, path: &str) -> Checked<bool> {
        Ok(inside(path) && self.read(|r| !r.published.contains(path))?)
    }

    /// The identity of a folder which was deleted in Sync but not on disk.
    pub fn kept(&self, path: &str) -> Checked<Option<String>> {
        self.read(|r| r.kept.get(path).cloned())
    }

    pub fn publish(&self, path: &str) -> Checked<()> {
        self.update(|r| {
            r.kept.remove(path);
            if inside(path) {
                r.published.insert(path.to_owned());
            }
        })
    }

    pub fn forget(&self, path: &str) -> Checked<()> {
        self.update(|r| {
            r.kept.remove(path);
            r.published.remove(path);
        })
    }

    /// A folder and everything inside it now has another name.
    pub fn relocate(&self, old: &str, new: &str) -> Checked<()> {
        let moved = |path: &str| Some(format!("{new}{}", tree::below(path, old)?));
        self.update(|r| {
            r.kept = std::mem::take(&mut r.kept)
                .into_iter()
                .map(|(path, id)| (moved(&path).unwrap_or(path), id))
                .collect();
            r.published = std::mem::take(&mut r.published)
                .into_iter()
                .map(|path| moved(&path).unwrap_or(path))
                .collect();
        })
    }

    /// Show a kept folder again. Returns whether there was one.
    pub fn reveal(&self, parent: &str, identity: &str) -> Checked<bool> {
        let mut found = false;
        self.update(|r| {
            r.kept.retain(|path, id| {
                let same = id == identity && tree::parts(path).is_ok_and(|(p, _)| p == parent);
                found |= same;
                !same
            });
        })?;
        Ok(found)
    }

    pub fn keep(&self, path: &str, identity: &str) -> Checked<()> {
        self.update(|r| {
            if !r.published.remove(path) {
                r.kept.insert(path.to_owned(), identity.to_owned());
            }
        })
    }

    /// Hide kept folders until they hold something else again. Children
    /// sort after their parent, so visit them first.
    pub fn settle(&self, observed: &mut Listing) -> Checked<()> {
        let listing = &mut observed.files;
        self.update(|r| {
            let kept = std::mem::take(&mut r.kept);
            for (path, identity) in kept.into_iter().rev() {
                // A partial listing cannot prove the folder disappeared or
                // was replaced. Keep its record for the next complete scan.
                if observed.problems.covers(&path)
                    || observed.unsettled.contains("")
                    || tree::ancestors(&path).any(|p| observed.unsettled.contains(p))
                {
                    r.kept.insert(path, identity);
                    continue;
                }
                let below = format!("{path}/");
                let empty = listing
                    .range(below.clone()..)
                    .next()
                    .is_none_or(|(p, _)| !p.starts_with(&below));
                if empty && listing.get(&path).is_some_and(|e| e.identity == identity) {
                    listing.remove(&path);
                    r.kept.insert(path, identity);
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{data, fixture, reopen};
    use super::*;
    use std::fs as disk;

    #[test]
    fn nas_metadata_is_never_listed_or_deleted() {
        let (tmp, pool, f) = fixture();
        let root = tmp
            .path()
            .join("spaces")
            .join(hex::encode([9; 16]))
            .join("files");
        for dir in ["#recycle", "@eaDir", ".snapshot", "Plans/@eaDir"] {
            disk::create_dir_all(root.join(dir)).unwrap();
            disk::write(root.join(dir).join("thumb.jpg"), "nas").unwrap();
        }
        // Special files inside them must not stop the scan either.
        std::os::unix::fs::symlink("/", root.join("#recycle/link")).unwrap();
        let junk = [
            ".DS_Store",
            ".nfs0001",
            "~$report.docx",
            ".~lock.report.odt#",
        ];
        for name in junk {
            disk::write(root.join(name), "app").unwrap();
        }
        disk::write(root.join("Plans/a.txt"), "user").unwrap();
        let list = |f: &Files| f.scan().unwrap().into_keys().collect::<Vec<_>>();
        assert_eq!(list(&f), ["Plans", "Plans/a.txt"]);

        // Deleting the folder in Sync removes only what Sync knows about.
        let seen = f.scan().unwrap();
        let digest = *blake3::hash(b"user").as_bytes();
        f.change("Plans/a.txt", Some((&seen["Plans/a.txt"], digest)), None)
            .unwrap();
        f.change("Plans", Some((&seen["Plans"], [0; 32])), None)
            .unwrap();
        assert!(list(&f).is_empty());
        assert!(root.join("Plans/@eaDir/thumb.jpg").exists());
        let f = reopen(pool.clone(), f);
        assert!(list(&f).is_empty());

        // The same name can be used again from either side.
        assert_eq!(f.mkdir("Plans"), Err(Failure::Changed));
        assert_eq!(list(&f), ["Plans"]);
        let seen = f.scan().unwrap();
        f.change("Plans", Some((&seen["Plans"], [0; 32])), None)
            .unwrap();
        disk::write(root.join("Plans/new.txt"), "again").unwrap();
        assert_eq!(list(&f), ["Plans", "Plans/new.txt"]);
        disk::remove_file(root.join("Plans/new.txt")).unwrap();
        assert_eq!(list(&f), ["Plans"]);

        // Finish the deletion once the other program has cleaned up.
        f.change("Plans", Some((&f.scan().unwrap()["Plans"], [0; 32])), None)
            .unwrap();
        disk::remove_dir_all(root.join("Plans/@eaDir")).unwrap();
        let f = reopen(pool, f);
        assert!(list(&f).is_empty());
        assert!(!root.join("Plans").exists());
        for name in junk {
            assert_eq!(disk::read(root.join(name)).unwrap(), b"app");
        }
        assert!(root.join("#recycle/thumb.jpg").exists());
    }

    #[test]
    fn a_name_published_by_sync_stays_visible_without_exposing_its_neighbors() {
        let (tmp, pool, f) = fixture();
        let root = tmp
            .path()
            .join("spaces")
            .join(hex::encode([9; 16]))
            .join("files");
        let note = data("from Drive");
        f.change("~$draft", None, Some(&note)).unwrap();
        disk::create_dir(root.join("#recycle")).unwrap();
        disk::write(root.join("#recycle/old.txt"), "nas").unwrap();
        disk::write(root.join(".DS_Store"), "nas").unwrap();
        // An existing occupant is listed next time, and never replaced.
        assert_eq!(f.mkdir("#recycle"), Err(Failure::Changed));
        assert_eq!(
            f.change(".DS_Store", None, Some(&note)),
            Err(Failure::Changed)
        );
        f.change("#recycle/mine.txt", None, Some(&note)).unwrap();
        let f = reopen(pool, f);
        let seen = f.scan().unwrap();
        assert_eq!(
            seen.keys().collect::<Vec<_>>(),
            ["#recycle", "#recycle/mine.txt", ".DS_Store", "~$draft"]
        );
        assert_eq!(disk::read(root.join(".DS_Store")).unwrap(), b"nas");
        for path in ["#recycle/mine.txt", "~$draft"] {
            f.change(path, Some((&seen[path], note.digest)), None)
                .unwrap();
        }
        f.change("#recycle", Some((&seen["#recycle"], [0; 32])), None)
            .unwrap();
        assert_eq!(
            f.scan().unwrap().into_keys().collect::<Vec<_>>(),
            [".DS_Store"]
        );
        assert!(root.join("#recycle/old.txt").exists());
        // A mount or link with such a name cannot be adopted.
        std::os::unix::fs::symlink("/", root.join(".snapshot")).unwrap();
        assert_eq!(f.mkdir(".snapshot"), Err(Failure::Unsupported));
        f.scan().unwrap();
    }

    #[test]
    fn earlier_attachments_keep_the_names_they_already_track() {
        let (tmp, pool, f) = fixture();
        let home = tmp.path().join("spaces").join(hex::encode([9; 16]));
        disk::write(home.join("files/.DS_Store"), "imported before").unwrap();
        assert!(f.scan().unwrap().is_empty());
        disk::remove_file(home.join(FILE)).unwrap();
        let f = reopen(pool, f);
        assert_eq!(f.scan().unwrap().len(), 1);
        assert!(!home.join(FILE).exists());
    }
}
