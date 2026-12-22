//! Throughput of the keyed chunker (chunker.md C-7.4) and of the full object writer
//! (chunking + MAC + STREAM + chunk IDs + manifest).
//!
//! `cargo run --release -p fsync-chunk --example throughput [MiB]`

use std::sync::Arc;
use std::time::Instant;

use fsync_chunk::{Chunker, ObjectWriter, SpaceChunking};
use fsync_crypto::secret::{DedupKey, FileKey};

fn main() {
    let mib: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(256);
    let n = mib << 20;
    let mut data = vec![0u8; n];
    blake3::Hasher::new()
        .update(b"fsync throughput")
        .finalize_xof()
        .fill(&mut data);
    let keys = SpaceChunking::new(&DedupKey::from_bytes([7; 32]));
    println!(
        "aes hardware acceleration: {}",
        if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
            "runtime-detected"
        } else {
            "soft"
        }
    );

    // Boundaries only, fed in 1 MiB pieces.
    let mut best = f64::MAX;
    let mut chunks = 0;
    for _ in 0..3 {
        let t = Instant::now();
        let mut c = Chunker::new(Arc::clone(&keys));
        chunks = 0;
        for mut p in data.chunks(1 << 20) {
            while let Some(k) = c.next_cut(p) {
                chunks += 1;
                p = &p[k..];
            }
        }
        best = best.min(t.elapsed().as_secs_f64());
    }
    println!(
        "chunker: {mib} MiB, {chunks} cuts, {:.1} MB/s ({:.1} MiB/s)",
        n as f64 / best / 1e6,
        n as f64 / best / (1 << 20) as f64
    );

    // Full writer.
    let mut best = f64::MAX;
    let mut out_bytes = 0usize;
    for _ in 0..3 {
        let t = Instant::now();
        let mut w = ObjectWriter::new(Arc::clone(&keys), FileKey::from_bytes([9; 32]));
        out_bytes = 0;
        let mut rest = &data[..];
        while !rest.is_empty() {
            let p = w.write(&rest[..rest.len().min(1 << 20)]).expect("write");
            out_bytes += p.sealed.iter().map(|s| s.container.len()).sum::<usize>();
            rest = &rest[p.consumed..];
        }
        let f = w.finish(None).expect("finish");
        out_bytes += f.sealed.iter().map(|s| s.container.len()).sum::<usize>();
        best = best.min(t.elapsed().as_secs_f64());
    }
    println!(
        "object writer: {mib} MiB -> {out_bytes} B stored, {:.1} MB/s ({:.1} MiB/s)",
        n as f64 / best / 1e6,
        n as f64 / best / (1 << 20) as f64
    );
}
