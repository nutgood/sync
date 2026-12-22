//! Count encrypted tree pages. File contents and server indexes are excluded.
//! Only the optional incremental benchmark holds on to the sealed tree.

mod changes;

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use fsync_bench::BenchError;
use fsync_bench::build::{BuiltPage, ParBuilder};
use fsync_bench::datagen::{Shape, ShapeKind, role};
use fsync_bench::dataset::{EntrySource, bench_chunking, bench_keys, params_for};
use fsync_prolly::{CompactPages, PageRef, PageSealer, ProllyError, container_len};
use fsync_tree::{LeafSnapshotEdges, keys};
use serde::Serialize;
use zeroize::Zeroizing;

struct Verify<S>(S);

impl<S: PageSealer> PageSealer for Verify<S> {
    fn seal_page(&self, plaintext: &[u8]) -> Result<(PageRef, Vec<u8>), ProllyError> {
        let (reference, ciphertext) = self.0.seal_page(plaintext)?;
        // Equality covers both the body used for the logical hash and all child refs.
        let opened = Zeroizing::new(reference.open(&ciphertext)?);
        if opened.as_slice() != plaintext {
            return Err(ProllyError::Integrity(reference.id, "page round trip"));
        }
        Ok((reference, ciphertext))
    }
}

#[derive(Default, Serialize)]
struct Counts {
    pages: u64,
    entries: u64,
    pages_shrunk: u64,
    v1_sealed_bytes: u64,
    compact_sealed_bytes: u64,
}

impl Counts {
    fn add(&mut self, page: &BuiltPage) {
        // Different child IDs, keys and nonces occupy the same fixed-width refs.
        // Cuts depend only on logical entries, so v1 has exactly this payload length.
        let v1 = container_len(u64::from(page.plaintext_len));
        let compact = page.ciphertext.len() as u64;
        self.pages += 1;
        self.entries += u64::from(page.entries);
        self.pages_shrunk += u64::from(compact < v1);
        self.v1_sealed_bytes += v1;
        self.compact_sealed_bytes += compact;
    }
}

#[derive(Default, Serialize)]
struct Breakdown {
    node: Counts,
    listing: Counts,
    mixed: Counts,
    branch: Counts,
}

impl Breakdown {
    fn bucket(&mut self, page: &BuiltPage) -> &mut Counts {
        if page.level > 0 {
            return &mut self.branch;
        }
        match page.prefixes {
            (keys::NODE_PREFIX, keys::NODE_PREFIX) => &mut self.node,
            (keys::LISTING_PREFIX, keys::LISTING_PREFIX) => &mut self.listing,
            _ => &mut self.mixed,
        }
    }
}

#[derive(Serialize)]
pub(super) struct Report {
    shape: &'static str,
    nodes: u64,
    folders: u64,
    files: u64,
    documents: u64,
    mounts: u64,
    target: u32,
    verified: bool,
    node_entries: u64,
    listing_entries: u64,
    root_hash: String,
    by_map: Breakdown,
    total: Counts,
    saved_bytes_per_node: f64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changes: Vec<changes::Cost>,
    elapsed_secs: f64,
}

pub(super) fn measure(
    kind: ShapeKind,
    nodes: u64,
    target: u32,
    verify: bool,
    changes: Vec<u64>,
    scratch: &Path,
) -> Result<Report, BenchError> {
    let start = Instant::now();
    let params = params_for(target)?;
    eprintln!("storage: generating {} {nodes} nodes", kind.as_str());
    let shape = Shape::generate(kind, nodes)?;
    let mut base = changes::Base::create(&shape, changes, scratch)?;
    let mut documents = 0;
    let mut mounts = 0;
    for &role in &shape.roles {
        match role {
            role::DOC => documents += 1,
            role::MOUNT => mounts += 1,
            _ => {}
        }
    }
    eprintln!(
        "storage: sorting indexes ({:.1}s)",
        start.elapsed().as_secs_f64()
    );
    let mut src = EntrySource::new(&shape);
    let keys = bench_keys();
    let compact = CompactPages(bench_chunking());
    let sealer: Arc<dyn PageSealer + Send + Sync> = if verify {
        Arc::new(Verify(compact))
    } else {
        Arc::new(compact)
    };
    let mut builder =
        ParBuilder::with_sealer(&keys, params, Some(sealer.clone()), &LeafSnapshotEdges)?;
    let mut by_map = Breakdown::default();
    let mut total = Counts::default();
    let retain_shape = base.is_some();
    let mut out = |pages: Vec<BuiltPage>| {
        for page in pages {
            by_map.bucket(&page).add(&page);
            total.add(&page);
            if let Some(base) = &mut base {
                base.append(&page)?;
            }
        }
        Ok(())
    };
    let mut last = Instant::now();
    eprintln!(
        "storage: sealing leaves ({:.1}s)",
        start.elapsed().as_secs_f64()
    );
    while let Some(chunk) = src.next_chunk() {
        builder.push_chunk(chunk, &mut out)?;
        if last.elapsed().as_secs() >= 30 {
            eprintln!(
                "storage: {} node entries, {} listing entries ({:.1}s)",
                src.node_entries,
                src.listing_entries,
                start.elapsed().as_secs_f64()
            );
            last = Instant::now();
        }
    }
    let (node_entries, listing_entries) = (src.node_entries, src.listing_entries);
    let folders = shape.folders.len() as u64;
    drop(src);
    // Release the generator before the final branch levels in streaming mode.
    let shape = retain_shape.then_some(shape);
    eprintln!(
        "storage: finishing tree ({:.1}s)",
        start.elapsed().as_secs_f64()
    );
    let root = builder.finish(&mut out)?;
    let changes = match base.zip(shape) {
        Some((base, shape)) => base.measure(&shape, params, &root, sealer.as_ref())?,
        None => Vec::new(),
    };
    Ok(Report {
        shape: kind.as_str(),
        nodes,
        folders,
        files: nodes - folders - documents - mounts,
        documents,
        mounts,
        target,
        verified: verify,
        node_entries,
        listing_entries,
        root_hash: hex::encode(root.hash.0),
        by_map,
        changes,
        saved_bytes_per_node: (total.v1_sealed_bytes as f64 - total.compact_sealed_bytes as f64)
            / nodes as f64,
        total,
        elapsed_secs: start.elapsed().as_secs_f64(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const COMPACT: &str = include_str!("../../../docs/impl/benchmarks/drive-compact.json");
    const INCREMENTAL: &str = include_str!("../../../docs/impl/benchmarks/drive-incremental.json");

    fn recorded(report: &Value, shape: ShapeKind, nodes: u64) -> &Value {
        report["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|run| run["shape"] == shape.as_str() && run["nodes"] == nodes)
            .expect("missing stored benchmark")
    }

    fn same_base(expected: &Value, actual: &Value) {
        assert_eq!(expected["verified"], true);
        for field in [
            "shape",
            "nodes",
            "target",
            "verified",
            "folders",
            "files",
            "documents",
            "mounts",
            "node_entries",
            "listing_entries",
            "root_hash",
            "by_map",
            "total",
        ] {
            assert_eq!(expected[field], actual[field], "{field}");
        }
    }

    #[test]
    fn published_measurements_share_the_same_base() -> Result<(), BenchError> {
        let compact = serde_json::from_str(COMPACT)?;
        let incremental = serde_json::from_str(INCREMENTAL)?;
        for (shape, nodes) in [
            (ShapeKind::Drive, 1_000_000),
            (ShapeKind::Drive, 1_000_000_000),
            (ShapeKind::Music, 1_000_000),
        ] {
            same_base(
                recorded(&compact, shape, nodes),
                recorded(&incremental, shape, nodes),
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "rebuilds two million-node trees and writes temporary encrypted pages"]
    fn replay_million_node_reports() -> Result<(), BenchError> {
        let incremental = serde_json::from_str(INCREMENTAL)?;
        let tmp = tempfile::tempdir()?;
        for shape in [ShapeKind::Drive, ShapeKind::Music] {
            let nodes = 1_000_000;
            let expected = recorded(&incremental, shape, nodes);
            let points = vec![1, 2, 10, 100, 1_000, 10_000];
            let actual =
                serde_json::to_value(measure(shape, nodes, 4096, true, points, tmp.path())?)?;
            same_base(expected, &actual);
            assert_eq!(expected["changes"], actual["changes"]);
        }
        Ok(())
    }

    #[test]
    fn checkpoints_are_independent_of_other_measurement_points() -> Result<(), BenchError> {
        let tmp = tempfile::tempdir()?;
        let keep = tmp.path().join("existing");
        std::fs::write(&keep, b"untouched")?;
        for kind in [ShapeKind::Drive, ShapeKind::Music] {
            let run = |points| measure(kind, 8192, 4096, true, points, tmp.path());
            let a = run(vec![100, 10, 10])?;
            let b = run(vec![100])?;
            let streaming = run(vec![])?;
            assert_eq!(a.root_hash, streaming.root_hash);
            assert_eq!(
                a.total.compact_sealed_bytes,
                streaming.total.compact_sealed_bytes
            );
            assert!(streaming.changes.is_empty());
            assert!(serde_json::to_value(&streaming)?.get("changes").is_none());
            assert_eq!(a.changes.len(), 2);
            assert_eq!(a.changes[0].items, 10);
            assert_eq!(a.changes[1..], b.changes);
            let first = &a.changes[0];
            assert_ne!(a.root_hash, first.root_hash);
            assert!(first.new_pages > 0 && first.new_pages < a.total.pages);
            assert!(
                first.new_sealed_bytes > 0 && first.new_sealed_bytes < a.total.compact_sealed_bytes
            );
            assert!(first.verify_pages > 0 && first.verify_bytes > 0);
        }
        assert_eq!(std::fs::read_dir(tmp.path())?.count(), 1);
        assert_eq!(std::fs::read(keep)?, b"untouched");
        Ok(())
    }

    #[test]
    fn invalid_change_workloads_fail_before_writing() -> Result<(), BenchError> {
        let tmp = tempfile::tempdir()?;
        for (n, k) in [(1, 1), (10, 0), (10, u64::MAX)] {
            assert!(matches!(
                measure(ShapeKind::Drive, n, 4096, false, vec![k], tmp.path()),
                Err(BenchError::Usage(_))
            ));
        }
        assert_eq!(std::fs::read_dir(tmp.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn compact_matches_real_v1_build() -> Result<(), BenchError> {
        for (kind, nodes) in [
            (ShapeKind::Drive, 1),
            (ShapeKind::Drive, 4096),
            (ShapeKind::Music, 4096),
        ] {
            let report = measure(kind, nodes, 4096, true, vec![], Path::new(""))?;
            let shape = Shape::generate(kind, nodes)?;
            let mut src = EntrySource::new(&shape);
            let keys = bench_keys();
            let mut builder = ParBuilder::new(
                &keys,
                params_for(4096)?,
                Some(bench_chunking()),
                &LeafSnapshotEdges,
            )?;
            let mut bytes = 0;
            let mut pages = 0;
            let mut out = |batch: Vec<BuiltPage>| {
                for p in batch {
                    assert_eq!(
                        container_len(p.plaintext_len.into()),
                        p.ciphertext.len() as u64
                    );
                    bytes += p.ciphertext.len() as u64;
                    pages += 1;
                }
                Ok(())
            };
            while let Some(chunk) = src.next_chunk() {
                builder.push_chunk(chunk, &mut out)?;
            }
            let root = builder.finish(&mut out)?;
            assert_eq!(report.root_hash, hex::encode(root.hash.0));
            assert_eq!(report.total.v1_sealed_bytes, bytes);
            assert_eq!(report.total.pages, pages);
            assert_eq!(report.node_entries, nodes);
            assert_eq!(report.node_entries + report.listing_entries, root.count);
            let maps = report.by_map;
            assert_eq!(
                maps.node.entries + maps.listing.entries + maps.mixed.entries,
                root.count
            );
            assert_eq!(maps.branch.entries, pages - 1);
            if nodes > 1 {
                assert!(report.total.pages_shrunk > 0);
                assert!(report.total.compact_sealed_bytes < bytes);
            }
        }
        Ok(())
    }
}
