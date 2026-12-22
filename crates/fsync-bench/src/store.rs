//! On-disk page store (prolly-tree.md PT-11.5).
//!
//! A dataset directory holds append-only segment files `seg-NNNNN.bin` (at most 4 GiB
//! each, written in emission order by one writer), `index.bin` (sorted fixed 48-byte
//! records `chunk_id (32) || u32_le seg || u64_le offset || u32_le len`) and `meta.json`.
//! Reads use positioned reads (`FileExt::read_at`). Pages put after opening (checkpoints of
//! the workloads) go to a scratch segment that is discarded on the next open.
//!
//! The index is loaded into memory and binary-searched instead of memory-mapped: the
//! workspace forbids `unsafe` code, which `memmap2` requires (implementation note bench-1).

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use fsync_prolly::{ChunkId, PageSink, PageStore, SealedPage, StoreError};

use crate::BenchError;

/// Bytes of one index record.
pub const INDEX_RECORD: usize = 48;
/// Largest segment file.
pub const SEGMENT_BYTES: u64 = 4 << 30;
/// Index file name.
pub const INDEX_FILE: &str = "index.bin";
/// Scratch segment for pages put after opening.
pub const SCRATCH_FILE: &str = "scratch.bin";

/// Segment file name of segment `n`.
pub fn segment_name(n: u32) -> String {
    format!("seg-{n:05}.bin")
}

/// One index record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct IndexRecord {
    /// Chunk ID.
    pub id: [u8; 32],
    /// Segment number.
    pub seg: u32,
    /// Offset in the segment.
    pub offset: u64,
    /// Length.
    pub len: u32,
}

impl IndexRecord {
    /// The 48-byte encoding.
    pub fn encode(&self) -> [u8; INDEX_RECORD] {
        let mut b = [0u8; INDEX_RECORD];
        b[..32].copy_from_slice(&self.id);
        b[32..36].copy_from_slice(&self.seg.to_le_bytes());
        b[36..44].copy_from_slice(&self.offset.to_le_bytes());
        b[44..48].copy_from_slice(&self.len.to_le_bytes());
        b
    }

    /// Decodes a 48-byte record.
    pub fn decode(b: &[u8]) -> Option<IndexRecord> {
        if b.len() != INDEX_RECORD {
            return None;
        }
        let mut id = [0u8; 32];
        id.copy_from_slice(&b[..32]);
        Some(IndexRecord {
            id,
            seg: u32::from_le_bytes(b[32..36].try_into().ok()?),
            offset: u64::from_le_bytes(b[36..44].try_into().ok()?),
            len: u32::from_le_bytes(b[44..48].try_into().ok()?),
        })
    }
}

/// Appends pages to segment files and writes the index (one writer, emission order).
pub struct DiskWriter {
    dir: PathBuf,
    seg: u32,
    file: BufWriter<File>,
    offset: u64,
    index: Vec<IndexRecord>,
    bytes: u64,
    segment_limit: u64,
}

impl DiskWriter {
    /// Creates `dir` (which must not contain a dataset) and the first segment; segments
    /// roll over at [`SEGMENT_BYTES`].
    pub fn create(dir: &Path) -> Result<DiskWriter, BenchError> {
        Self::with_segment_limit(dir, SEGMENT_BYTES)
    }

    /// [`create`](Self::create) with segments rolling over once the next page would take
    /// one past `limit` bytes (a page larger than `limit` gets a segment of its own).
    pub fn with_segment_limit(dir: &Path, limit: u64) -> Result<DiskWriter, BenchError> {
        if limit == 0 {
            return Err(BenchError::Usage("segment limit must be positive".into()));
        }
        fs::create_dir_all(dir)?;
        if dir.join(INDEX_FILE).exists() || dir.join(segment_name(0)).exists() {
            return Err(BenchError::Usage(format!(
                "{} already holds a dataset",
                dir.display()
            )));
        }
        let file = BufWriter::with_capacity(8 << 20, File::create(dir.join(segment_name(0)))?);
        Ok(DiskWriter {
            dir: dir.to_path_buf(),
            seg: 0,
            file,
            offset: 0,
            index: Vec::new(),
            bytes: 0,
            segment_limit: limit,
        })
    }

    /// Appends one page.
    pub fn append(&mut self, id: &ChunkId, data: &[u8]) -> Result<(), BenchError> {
        let len = u32::try_from(data.len())
            .map_err(|_| BenchError::Usage("page larger than 4 GiB".into()))?;
        if self.offset > 0 && self.offset + data.len() as u64 > self.segment_limit {
            self.file.flush()?;
            self.seg += 1;
            self.offset = 0;
            self.file = BufWriter::with_capacity(
                8 << 20,
                File::create(self.dir.join(segment_name(self.seg)))?,
            );
        }
        self.file.write_all(data)?;
        self.index.push(IndexRecord {
            id: id.0,
            seg: self.seg,
            offset: self.offset,
            len,
        });
        self.offset += data.len() as u64;
        self.bytes += data.len() as u64;
        Ok(())
    }

    /// Pages appended so far (duplicates included).
    pub fn pages(&self) -> u64 {
        self.index.len() as u64
    }

    /// Bytes appended so far.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Flushes the segment and writes the sorted, deduplicated index. Returns the number
    /// of distinct pages.
    pub fn finish(mut self) -> Result<u64, BenchError> {
        self.file.flush()?;
        self.file.get_ref().sync_all()?;
        let mut index = std::mem::take(&mut self.index);
        index.sort_by(|a, b| {
            a.id.cmp(&b.id)
                .then(a.seg.cmp(&b.seg))
                .then(a.offset.cmp(&b.offset))
        });
        index.dedup_by(|b, a| a.id == b.id);
        let tmp = self.dir.join("index.bin.tmp");
        {
            let mut w = BufWriter::with_capacity(8 << 20, File::create(&tmp)?);
            for r in &index {
                w.write_all(&r.encode())?;
            }
            w.flush()?;
            w.get_ref().sync_all()?;
        }
        fs::rename(&tmp, self.dir.join(INDEX_FILE))?;
        Ok(index.len() as u64)
    }
}

struct Scratch {
    file: File,
    offset: u64,
    map: HashMap<ChunkId, (u64, u32)>,
}

/// Read side of a dataset directory: implements [`PageStore`] (ignores `via`) and
/// [`PageSink`] (scratch segment). Single-threaded (`RefCell`), as a client's store.
pub struct DiskStore {
    index: Vec<u8>,
    segs: Vec<File>,
    seg_lens: Vec<u64>,
    scratch: RefCell<Scratch>,
}

impl core::fmt::Debug for DiskStore {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DiskStore")
            .field("pages", &self.len())
            .field("segments", &self.segs.len())
            .finish()
    }
}

impl DiskStore {
    /// Opens a dataset: loads and checks the index (length a multiple of 48, strictly
    /// increasing IDs, every record inside an existing segment) and truncates the scratch
    /// segment.
    pub fn open(dir: &Path) -> Result<DiskStore, BenchError> {
        let index = fs::read(dir.join(INDEX_FILE))?;
        if index.len() % INDEX_RECORD != 0 {
            return Err(BenchError::Corrupt("index length is not a multiple of 48"));
        }
        let mut segs = Vec::new();
        let mut seg_lens = Vec::new();
        loop {
            let p = dir.join(segment_name(segs.len() as u32));
            if !p.exists() {
                break;
            }
            let f = File::open(&p)?;
            seg_lens.push(f.metadata()?.len());
            segs.push(f);
        }
        let mut prev: Option<[u8; 32]> = None;
        for rec in index.as_chunks::<INDEX_RECORD>().0 {
            let r = IndexRecord::decode(rec).ok_or(BenchError::Corrupt("index record"))?;
            if prev.is_some_and(|p| p >= r.id) {
                return Err(BenchError::Corrupt("index not strictly sorted"));
            }
            prev = Some(r.id);
            let len = *seg_lens
                .get(r.seg as usize)
                .ok_or(BenchError::Corrupt("index names a missing segment"))?;
            if r.offset
                .checked_add(u64::from(r.len))
                .is_none_or(|e| e > len)
            {
                return Err(BenchError::Corrupt("index record past segment end"));
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(dir.join(SCRATCH_FILE))?;
        Ok(DiskStore {
            index,
            segs,
            seg_lens,
            scratch: RefCell::new(Scratch {
                file,
                offset: 0,
                map: HashMap::new(),
            }),
        })
    }

    /// Number of indexed pages (scratch excluded).
    pub fn len(&self) -> u64 {
        (self.index.len() / INDEX_RECORD) as u64
    }

    /// Whether the index is empty.
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Total bytes of the segment files.
    pub fn segment_bytes(&self) -> u64 {
        self.seg_lens.iter().sum()
    }

    /// The index record of `id`.
    pub fn lookup(&self, id: &ChunkId) -> Option<IndexRecord> {
        let n = self.index.len() / INDEX_RECORD;
        let (mut lo, mut hi) = (0usize, n);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let at = &self.index[mid * INDEX_RECORD..(mid + 1) * INDEX_RECORD];
            match at[..32].cmp(&id.0[..]) {
                core::cmp::Ordering::Less => lo = mid + 1,
                core::cmp::Ordering::Greater => hi = mid,
                core::cmp::Ordering::Equal => return IndexRecord::decode(at),
            }
        }
        None
    }

    /// The stored bytes of `id` (index first, then scratch).
    pub fn read(&self, id: &ChunkId) -> Result<Option<Vec<u8>>, std::io::Error> {
        if let Some(r) = self.lookup(id) {
            let mut buf = vec![0u8; r.len as usize];
            self.segs[r.seg as usize].read_exact_at(&mut buf, r.offset)?;
            return Ok(Some(buf));
        }
        let s = self.scratch.borrow();
        match s.map.get(id) {
            Some(&(off, len)) => {
                let mut buf = vec![0u8; len as usize];
                s.file.read_exact_at(&mut buf, off)?;
                Ok(Some(buf))
            }
            None => Ok(None),
        }
    }

    /// Pages put into the scratch segment since opening.
    pub fn scratch_pages(&self) -> u64 {
        self.scratch.borrow().map.len() as u64
    }

    /// Bytes appended for distinct pages absent from the indexed base.
    pub fn scratch_bytes(&self) -> u64 {
        self.scratch.borrow().offset
    }

    /// Drops every scratch page.
    pub fn clear_scratch(&self) -> Result<(), std::io::Error> {
        let mut s = self.scratch.borrow_mut();
        s.file.set_len(0)?;
        s.offset = 0;
        s.map.clear();
        Ok(())
    }

    /// Every indexed chunk ID (for whole-dataset checks).
    pub fn ids(&self) -> impl Iterator<Item = ChunkId> + '_ {
        self.index.as_chunks::<INDEX_RECORD>().0.iter().map(|r| {
            let mut id = [0u8; 32];
            id.copy_from_slice(&r[..32]);
            ChunkId(id)
        })
    }
}

impl PageStore for DiskStore {
    async fn get_pages(&self, _via: &ChunkId, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, StoreError> {
        ids.iter()
            .map(|id| match self.read(id) {
                Ok(Some(b)) => Ok(b),
                Ok(None) => Err(StoreError::NotFound(*id)),
                Err(e) => Err(StoreError::Transport(e.to_string())),
            })
            .collect()
    }
}

impl PageSink for DiskStore {
    async fn put_pages(&self, pages: &[SealedPage]) -> Result<(), StoreError> {
        let mut s = self.scratch.borrow_mut();
        for p in pages {
            if s.map.contains_key(&p.r#ref.id) || self.lookup(&p.r#ref.id).is_some() {
                continue;
            }
            let len = u32::try_from(p.ciphertext.len())
                .map_err(|_| StoreError::Transport("page too large".into()))?;
            let off = s.offset;
            s.file
                .write_all_at(&p.ciphertext, off)
                .map_err(|e| StoreError::Transport(e.to_string()))?;
            s.offset += u64::from(len);
            s.map.insert(p.r#ref.id, (off, len));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(b: u8) -> ChunkId {
        ChunkId([b; 32])
    }

    /// PT-11.5: append, index, reopen, read back; duplicates are indexed once.
    #[test]
    fn write_index_read_pt_11_5() {
        let d = tempfile::tempdir().unwrap();
        let mut w = DiskWriter::create(d.path()).unwrap();
        w.append(&id(3), b"three").unwrap();
        w.append(&id(1), b"one").unwrap();
        w.append(&id(2), b"two!").unwrap();
        w.append(&id(1), b"one").unwrap();
        assert_eq!(w.finish().unwrap(), 3);
        let s = DiskStore::open(d.path()).unwrap();
        assert_eq!(s.len(), 3);
        assert_eq!(s.read(&id(1)).unwrap().unwrap(), b"one");
        assert_eq!(s.read(&id(2)).unwrap().unwrap(), b"two!");
        assert_eq!(s.read(&id(3)).unwrap().unwrap(), b"three");
        assert!(s.read(&id(4)).unwrap().is_none());
        let got = pollster::block_on(s.get_pages(&id(0), &[id(2), id(3)])).unwrap();
        assert_eq!(got, vec![b"two!".to_vec(), b"three".to_vec()]);
        assert!(matches!(
            pollster::block_on(s.get_pages(&id(0), &[id(9)])),
            Err(StoreError::NotFound(_))
        ));
        let rec = IndexRecord {
            id: [7; 32],
            seg: 2,
            offset: 1 << 40,
            len: 99,
        };
        assert_eq!(IndexRecord::decode(&rec.encode()), Some(rec));
        assert!(IndexRecord::decode(&[0; 47]).is_none());
    }

    /// PT-11.5: pages put after opening go to the scratch segment, are readable, are not
    /// duplicated, and are dropped on `clear_scratch` and on reopen.
    #[test]
    fn scratch_sink_pt_11_5() {
        use fsync_chunk::SpaceChunking;
        use fsync_crypto::secret::DedupKey;
        use fsync_prolly::PageSealer;
        let d = tempfile::tempdir().unwrap();
        let mut w = DiskWriter::create(d.path()).unwrap();
        w.append(&id(1), b"base").unwrap();
        w.finish().unwrap();
        let s = DiskStore::open(d.path()).unwrap();
        let sc = SpaceChunking::new(&DedupKey::from_bytes([3; 32]));
        let (r, ct) = sc.seal_page(b"page plaintext").unwrap();
        let sp = SealedPage {
            r#ref: r.clone(),
            level: 0,
            ciphertext: ct.clone(),
            edges: Vec::new(),
            edges_hash: [0; 32],
        };
        pollster::block_on(s.put_pages(&[sp.clone(), sp.clone()])).unwrap();
        assert_eq!(s.scratch_pages(), 1);
        assert_eq!(s.scratch_bytes(), ct.len() as u64);
        let got = pollster::block_on(s.get_pages(&id(0), &[r.id, id(1)])).unwrap();
        assert_eq!(got, vec![ct.clone(), b"base".to_vec()]);
        assert_eq!(r.open(&got[0]).unwrap(), b"page plaintext");
        s.clear_scratch().unwrap();
        assert_eq!(s.scratch_bytes(), 0);
        assert!(s.read(&r.id).unwrap().is_none());
        pollster::block_on(s.put_pages(&[sp])).unwrap();
        drop(s);
        let s = DiskStore::open(d.path()).unwrap();
        assert!(s.read(&r.id).unwrap().is_none());
        assert_eq!(s.len(), 1);
    }

    /// The writer refuses to overwrite an existing dataset.
    #[test]
    fn refuses_existing_dataset() {
        let d = tempfile::tempdir().unwrap();
        DiskWriter::create(d.path()).unwrap().finish().unwrap();
        assert!(DiskWriter::create(d.path()).is_err());
    }

    /// Adversarial: truncated, unsorted or out-of-range indexes are refused on open.
    #[test]
    fn rejects_corrupt_index() {
        let d = tempfile::tempdir().unwrap();
        let mut w = DiskWriter::create(d.path()).unwrap();
        w.append(&id(1), b"aaaa").unwrap();
        w.append(&id(2), b"bbbb").unwrap();
        w.finish().unwrap();
        let ip = d.path().join(INDEX_FILE);
        let good = fs::read(&ip).unwrap();

        fs::write(&ip, &good[..good.len() - 1]).unwrap();
        assert!(matches!(
            DiskStore::open(d.path()),
            Err(BenchError::Corrupt(_))
        ));

        let mut swapped = good[48..].to_vec();
        swapped.extend_from_slice(&good[..48]);
        fs::write(&ip, &swapped).unwrap();
        assert!(matches!(
            DiskStore::open(d.path()),
            Err(BenchError::Corrupt(_))
        ));

        let mut past = good.clone();
        past[44..48].copy_from_slice(&1000u32.to_le_bytes());
        fs::write(&ip, &past).unwrap();
        assert!(matches!(
            DiskStore::open(d.path()),
            Err(BenchError::Corrupt(_))
        ));

        let mut seg = good.clone();
        seg[32..36].copy_from_slice(&5u32.to_le_bytes());
        fs::write(&ip, &seg).unwrap();
        assert!(matches!(
            DiskStore::open(d.path()),
            Err(BenchError::Corrupt(_))
        ));

        fs::write(&ip, &good).unwrap();
        DiskStore::open(d.path()).unwrap();
    }

    /// Segments roll over at the size limit; the index addresses pages in every segment
    /// and a reopened store reads each page back from the right segment and offset.
    #[test]
    fn segments_roll_over_at_the_limit() {
        assert_eq!(segment_name(0), "seg-00000.bin");
        assert_eq!(segment_name(12), "seg-00012.bin");
        let d = tempfile::tempdir().unwrap();
        assert!(DiskWriter::with_segment_limit(d.path(), 0).is_err());
        let mut w = DiskWriter::with_segment_limit(d.path(), 100).unwrap();
        let page = |k: u8| vec![k; 30 + usize::from(k) % 7];
        let big = vec![0xEE; 250];
        for k in 1..=20u8 {
            w.append(&id(k), &page(k)).unwrap();
        }
        // Larger than the limit: a segment of its own.
        w.append(&id(200), &big).unwrap();
        w.append(&id(21), &page(21)).unwrap();
        assert_eq!(w.finish().unwrap(), 22);
        let segs = (0..)
            .take_while(|&n| d.path().join(segment_name(n)).exists())
            .count();
        assert!(segs > 5, "{segs} segments");
        for n in 0..segs as u32 {
            let len = fs::metadata(d.path().join(segment_name(n))).unwrap().len();
            assert!(len <= 100 || len == 250, "segment {n}: {len} B");
        }
        let s = DiskStore::open(d.path()).unwrap();
        assert_eq!(s.len(), 22);
        assert_eq!(s.segment_bytes(), w_bytes(&page, &big));
        let mut seen_segs = std::collections::BTreeSet::new();
        for k in 1..=21u8 {
            let r = s.lookup(&id(k)).unwrap();
            seen_segs.insert(r.seg);
            assert_eq!(s.read(&id(k)).unwrap().unwrap(), page(k), "page {k}");
        }
        assert_eq!(s.read(&id(200)).unwrap().unwrap(), big);
        assert_eq!(seen_segs.len() + 1, segs);
    }

    fn w_bytes(page: &dyn Fn(u8) -> Vec<u8>, big: &[u8]) -> u64 {
        (1..=21u8).map(|k| page(k).len() as u64).sum::<u64>() + big.len() as u64
    }
}
