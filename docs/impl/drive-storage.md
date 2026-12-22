# What a Drive checkpoint costs

A synthetic drive with **one billion nodes** used **282.66 GiB** for its compact encrypted tree. The same tree takes **336.72 GiB** in the original page format. That saves 54.06 GiB, or 16.1%. One million nodes used 300,104,482 bytes, about 286 MiB.

A node is one tree item, including folders and deleted items still represented in the tree. The billion-node Drive run contained 919,989,748 file nodes, 80,002,118 folders including the root, and 8,134 mounts for shared spaces. About 3% of the nodes are deleted. Live children also have a second entry for directory lookup. This run had 970,005,141 such entries.

These are measured page lengths for **one complete checkpoint**. Capacity planning also needs the user’s file contents and manifests, history, additional retained pages, logs, server indexes, filesystem allocation and backups. The benchmark measures stored ciphertext. It does not measure browser memory or the transfer size for opening a folder.

## Results

Each row used the deterministic [workload generator](../../crates/fsync-bench/src/datagen.rs) and a 4 KiB target. The [raw reports](benchmarks/drive-compact.json) include the root hash and exact byte and page counts for each map. The [original report](benchmarks.md) covers page reads, writes and page-size tradeoffs.

| Workload | Nodes | v1 bytes/node | Compact bytes/node | Saved | Pages checked |
| --- | ---: | ---: | ---: | ---: | ---: |
| Drive | 1 million | 361.52 | 300.10 | 17.0% | 88,369 |
| Drive | 1 billion | 361.55 | 303.50 | 16.1% | 88,467,906 |
| Music | 1 million | 472.58 | 359.14 | 24.0% | 116,685 |
| Music | 1 billion | 477.34 | 362.25 | 24.1% | 117,827,025 |

### Where the bytes go at one billion nodes

| Encrypted pages | Drive v1 | Drive compact | Music v1 | Music compact |
| --- | ---: | ---: | ---: | ---: |
| Node records | 273.09 GiB | 243.13 GiB | 367.26 GiB | 284.71 GiB |
| Directory listings | 51.00 GiB | 27.37 GiB | 60.41 GiB | 36.24 GiB |
| Branches | 12.63 GiB | 12.16 GiB | 16.89 GiB | 16.42 GiB |
| **Total** | **336.72 GiB** | **282.66 GiB** | **444.56 GiB** | **337.37 GiB** |

Each total includes one small leaf spanning both maps. Row values are rounded separately.

Most of the remaining cost comes from [node records](../../crates/fsync-tree/src/record.rs). For one ordinary live file version, the version ID, manifest ID and edge hash each take 32 bytes. Its wrapped file key takes another 73. That is already 169 bytes before the node and parent IDs, name, positions, size, timestamps, media type, application metadata, encoding, directory index or page overhead. Concurrent versions add heads. Identifiers, hashes and wrapped keys leave little repetition for compression.

The directory index repeats folder IDs and name patterns within a page. It fell by 46.3% for Drive, while node pages fell by 11.0%. The music workload has longer, more repetitive names and additional metadata, so the same codec saves more. Repeated text and the mix of node types matter when extrapolating to a real account.

## Keeping a second checkpoint

For the billion-node Drive tree, **1,000 mixed operations added 32.81 MiB** across 6,273 new encrypted pages. That is about 0.011% of the 282.66 GiB base. Unchanged pages are shared. At 10,000 operations the second checkpoint needed 256.92 MiB of new pages.

Each row starts from the same original checkpoint for its tree size. The columns show the extra storage while retaining both checkpoints. Do not add rows together. Reclaiming old pages changes the net cost. This measurement excludes the checkpoint manifest, file data, log entries, database indexes and filesystem overhead.

| W1 operations | Inputs | 1 million nodes | 10 million nodes | 1 billion nodes | Inputs with no effect (1M / 10M / 1B) |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 10 | 13 | 0.30 MiB | 0.30 MiB | 0.43 MiB | 0 / 1 / 0 |
| 100 | 131 | 2.03 MiB | 2.64 MiB | 4.09 MiB | 0 / 1 / 0 |
| 1,000 | 1,291 | 12.18 MiB | 18.72 MiB | 32.81 MiB | 0 / 3 / 2 |
| 10,000 | 12,713 | 62.62 MiB | 119.23 MiB | 256.92 MiB | 9 / 16 / 16 |

The [W1 workload](../../crates/fsync-bench/src/work.rs) mixes creates, versions, renames, moves, deletes, restores and metadata edits. File creation supplies two inputs at one log position, one for the node and one for the first version. `no_effect` counts inputs the reducer classified as having no effect. Even a successful input can leave the bytes unchanged. At one million nodes the first operation stars an already starred item, so the root is identical. After the second operation, the new pages total 52,898 bytes.

The [incremental benchmark](../../crates/fsync-bench/src/storage/changes.rs) compares the checkpoint hash with the replayed state, deduplicates pages against the base and verifies each result with fresh readers. Verification may read old pages as well. For example, the billion-node run with 1,000 operations read 60,972,290 bytes to verify 34,399,282 bytes of new pages. The [raw reports](benchmarks/drive-incremental.json) include all 24 measurements, including one and two operations and the million-node music workload. Where the two reports cover the same workload and size, their base root hashes, page counts and byte totals match for each map.

## Measurement and compatibility

The [storage command](../../crates/fsync-bench/src/storage.rs) builds the entire logical tree once. It counts the exact padded v1 container length from each uncompressed page. Cuts and canonical hashes depend on the logical entries, and binary references to child pages have fixed widths. A separate test cross-checks this accounting against actually sealing small trees in v1. The compact total counts the ciphertext produced during the run. With `--verify`, the benchmark authenticates and opens **every** page and compares the recovered bytes with its original input. By default it discards each batch after counting it. The optional `--changes` mode retains a temporary encrypted tree and index. Neither mode creates the simulated user files on disk.

The [Drive codec](../../crates/fsync-prolly/src/compact.rs) keeps the logical v1 records and cuts. It uses a versioned, length-bounded DEFLATE envelope inside authenticated encryption only when the padded ciphertext shrinks. It accepts mixed v1 and compact pages. The ordinary Sync client defaults to v1. Drive opts into the extension in `org.fsync.drive`. Compression can reveal additional information about how repetitive a page is through its padded length. Use the same compatible client release on every device. Close older tabs before upgrading, and avoid rolling back to a reader that lacks compact support.

## Reproduce

For the small runs, use stable Rust and a native build toolchain. Run these commands from the repository root.

```sh
./drive.sh storage --shape drive --nodes 1e6 --verify
./drive.sh storage --shape music --nodes 1e6 --verify
```

To compare the recorded checkpoints with the current code, replay both million-node workloads. This opt-in test also verifies every change count, page total and resulting root hash. Allow around 400 MiB of temporary disk space.

```sh
cargo test --release --locked -p fsync-bench --bin fsync-bench storage::tests -- --include-ignored
```

On an AMD Ryzen 9 9950X with 24 Rayon threads, the billion-node Drive run took about 15 minutes and peaked at 41.4 GiB of resident memory. The music run took about 24 minutes and peaked at 50.1 GiB. Run them sequentially with enough room for the OS and other processes. The machine was doing other work, so use these times as a sizing guide only.

```sh
RAYON_NUM_THREADS=24 ./drive.sh storage --shape drive --nodes 1e9 --verify
RAYON_NUM_THREADS=24 ./drive.sh storage --shape music --nodes 1e9 --verify
```

For the incremental measurement, add the operation counts and choose a directory on a filesystem with room for the base tree and index. The following example takes roughly 300 MiB of scratch storage.

```sh
./drive.sh storage --shape drive --nodes 1e6 --verify \
    --changes 1,2,10,100,1e3,1e4 --results target/storage/results
```

The billion-node incremental run used the same arguments with `--nodes 1e9` and `RAYON_NUM_THREADS=22`. It took 17 minutes 58 seconds and peaked at 45.2 GiB of resident memory. Allow over 310 GB of free disk space for that case. The command prints a unique temporary path under `--results` and cleans it up on normal exit. If the process is killed, check that exact path after it stops and remove any leftover temporary tree.

The [checkpoint proof](../../crates/fsync-e2e/tests/e2e/checkpoints.rs) exercises a different property. `./drive.sh proof` advances a test clock, drops old log entries through normal maintenance, restores an approved device from a signed checkpoint and verifies a 1 MiB file byte for byte. The second case returns a device whose old base was released while a newer verified tail still exists. The test checks its persisted replacement base and the files after another reopen.

Run `./drive.sh proof-web` for the [browser version](../../drive/tests/checkpoint.proof.ts). It uses the Svelte app to create the checkpoint, checks that maintenance has emptied the log on a disposable host, then verifies a cold browser can recover and keep writing. See [the test design](drive.md#verification-beyond-the-browser).
