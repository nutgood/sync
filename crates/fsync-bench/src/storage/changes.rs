//! Incremental storage after a prefix of the standard W1 workload. Retain just
//! the base and one scratch checkpoint at a time so points are independent.

use std::path::Path;
use std::rc::Rc;

use fsync_bench::BenchError;
use fsync_bench::build::BuiltPage;
use fsync_bench::datagen::Shape;
use fsync_bench::dataset::bench_keys;
use fsync_bench::store::{DiskStore, DiskWriter};
use fsync_bench::work::w1_items;
use fsync_prolly::{DEFAULT_BUDGET_NATIVE, PageCache, PageSealer, PageSink, Params, Reader, Root};
use fsync_tree::checkpoint::{CheckpointRoot, verify_incremental};
use fsync_tree::{OpPos, Outcome, TreeState};
use serde::Serialize;

#[derive(Debug, PartialEq, Serialize)]
pub(super) struct Cost {
    pub items: u64,
    pub inputs: u64,
    pub no_effect: u64,
    pub overlay_keys: u64,
    pub new_pages: u64,
    pub new_sealed_bytes: u64,
    pub verify_pages: u64,
    pub verify_bytes: u64,
    pub root_hash: String,
}

pub(super) struct Base {
    writer: DiskWriter,
    dir: tempfile::TempDir,
    points: Vec<u64>,
}

impl Base {
    pub fn create(
        shape: &Shape,
        mut points: Vec<u64>,
        scratch: &Path,
    ) -> Result<Option<Self>, BenchError> {
        points.sort_unstable();
        points.dedup();
        let Some(&last) = points.last() else {
            return Ok(None);
        };
        if shape.n < 2 || points[0] == 0 || shape.base_seq().checked_add(last).is_none() {
            return Err(BenchError::Usage(
                "--changes needs at least two nodes and positive counts that fit the log".into(),
            ));
        }
        std::fs::create_dir_all(scratch)?;
        let dir = tempfile::Builder::new()
            .prefix("checkpoint-")
            .tempdir_in(scratch)?;
        eprintln!(
            "storage: temporary compact tree in {}",
            dir.path().display()
        );
        let writer = DiskWriter::create(dir.path())?;
        Ok(Some(Self {
            writer,
            dir,
            points,
        }))
    }

    pub fn append(&mut self, page: &BuiltPage) -> Result<(), BenchError> {
        let id = page
            .id
            .ok_or_else(|| BenchError::Check("unsealed base page".into()))?;
        self.writer.append(&id, &page.ciphertext)
    }

    pub fn measure(
        self,
        shape: &Shape,
        params: Params,
        root: &Root,
        sealer: &dyn PageSealer,
    ) -> Result<Vec<Cost>, BenchError> {
        self.writer.finish()?;
        let store = Rc::new(DiskStore::open(self.dir.path())?);
        let reader = |root: &CheckpointRoot| {
            Reader::new(
                store.clone(),
                bench_keys(),
                params,
                root.to_root(),
                root.root.id,
                PageCache::new(DEFAULT_BUDGET_NATIVE),
            )
        };
        let base = CheckpointRoot::from_root(shape.base_seq(), root)?;
        let mut state = TreeState::from_checkpoint(reader(&base), base.seq);
        let start = OpPos {
            seq: base.seq + 1,
            idx: 0,
        };
        let total = self.points.last().copied().unwrap_or(0);
        let mut points = self.points.into_iter().peekable();
        let mut out = Vec::new();
        let result: Result<_, BenchError> = pollster::block_on(async {
            let mut inputs = 0;
            let mut no_effect = 0;
            for (i, item) in w1_items(shape, start, total).enumerate() {
                for (pos, input) in item {
                    inputs += 1;
                    if let Outcome::NoEffect(_) = state.apply(pos, input).await? {
                        no_effect += 1;
                    }
                }
                let items = i as u64 + 1;
                if points.next_if_eq(&items).is_none() {
                    continue;
                }
                eprintln!("storage: sealing and verifying after {items} workload items");
                // Compute the logical hash before sealing populates the tree's memo.
                let expected = state.state_hash().await?;
                let cp = state.seal_checkpoint_with(sealer).await?;
                let next = CheckpointRoot::from_root(base.seq + items, &cp.root)?;
                if next.state_hash != expected {
                    return Err(BenchError::Check(
                        "incremental root differs from replay".into(),
                    ));
                }
                // DiskStore deduplicates against the base and within this write.
                // Fresh readers ensure verification actually goes through storage.
                store.put_pages(&cp.pages).await?;
                let verified =
                    verify_incremental(&reader(&base), &state, &next, &reader(&next)).await?;
                out.push(Cost {
                    items,
                    inputs,
                    no_effect,
                    overlay_keys: state.overlay().0.len() as u64,
                    new_pages: store.scratch_pages(),
                    new_sealed_bytes: store.scratch_bytes(),
                    verify_pages: verified.pages_fetched,
                    verify_bytes: verified.bytes_fetched,
                    root_hash: hex::encode(verified.state_hash.0),
                });
                store.clear_scratch()?;
            }
            Ok(out)
        });
        // Close all index handles before removing the base, including on
        // Windows. TempDir's implicit drop would ignore cleanup failures.
        drop(state);
        drop(store);
        self.dir.close()?;
        result
    }
}
