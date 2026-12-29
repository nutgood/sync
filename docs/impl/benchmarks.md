# Tree-at-scale benchmarks (spec 16, prolly-tree.md PT-11)

These measurements describe the December 17 prototype. For current checkpoint sizes and incremental storage, see [What a Drive checkpoint costs](drive-storage.md). Page boundaries can change between revisions.

`fsync-bench report` generated the tables from JSON-lines results. The findings and commands at the end refer to the same runs. The introduction, this header and the findings were then edited by hand.

That version of the command read the date, compiler and machine details below when it rendered the report. The results did not record them. The date is therefore the time of rendering, after the [two sessions](#how-the-numbers-were-produced).

| Item | Value |
| --- | --- |
| Date | 2026-12-17 07:48 UTC |
| Build | Release, synthetic data. Results describe the measured prototype. Changes to the protocol can shift page boundaries and exact sizes. |
| rustc | rustc 1.100.1 (20ddd0171 2026-11-25) |
| CPU | AMD Ryzen 9 9950X 16-Core Processor |
| Cores (hardware threads) | 32 |
| RAM | 186 GiB |
| Disk | /dev/nvme0n1p2  3.7T btrfs |
| Kernel | Linux 6.18.66 |
| Tree format | 1, `PARAMS_V1` = {min 1024, target 4096, max 16384} (variants: min = target/4, max = 4·target) |
| Generator | seed `0xF0705EED`, STK `0x11×32`, DK `0x22×32`, SEK `0x33×32` (PT-11.2) |

## 1. Tree shape and page sizes (M1)

| Shape | Nodes | Leaf entries | Height | Pages (leaf / branch) | Plaintext B/page mean · p50 · p90 · p99 · max | Ciphertext B/page mean | Total ciphertext | Build time |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| drive | 10M | 19,699,004 | 6 | 851,422 / 32,569 | 3,974 · 3,079 · 7,827 · 14,567 · 16,923 | 4,090 | 3.37 GiB | 4.63 s |
| drive | 100M | 197,001,308 | 6 | 8,521,422 / 326,109 | 3,971 · 3,077 · 7,819 · 14,583 · 16,985 | 4,086 | 33.7 GiB | 42.4 s |
| drive | 1B | 1,970,005,141 | 7 | 85,211,811 / 3,261,116 | 3,971 · 3,079 · 7,815 · 14,591 · 17,084 | 4,087 | 337 GiB | 8.10 min |
| music | 10M | 19,999,999 | 6 | 1,129,422 / 43,250 | 3,933 · 3,015 · 7,707 · 14,367 · 16,842 | 4,047 | 4.42 GiB | 5.78 s |
| music | 100M | 199,999,999 | 6 | 11,322,426 / 433,722 | 3,935 · 3,023 · 7,703 · 14,367 · 16,859 | 4,049 | 44.3 GiB | 1.01 min |
| music | 1B | 1,999,999,999 | 7 | 113,475,241 / 4,350,303 | 3,937 · 3,027 · 7,707 · 14,383 · 16,870 | 4,051 | 445 GiB | 11.9 min |

Per level and map (level 0 split into node-map, listing-map and the one mixed page):

| Shape | Nodes | Level | Map | Pages | Plaintext B mean · p50 · p90 · p99 · max | Entries/page mean |
| --- | --- | --- | --- | --- | --- | --- |
| drive | 10M | 0 | listing | 130,743 | 4,069 · 3,151 · 8,083 · 15,183 · 16,454 | 74.2 |
| drive | 10M | 0 | mixed | 1 | 6,761 · 6,761 · 6,761 · 6,761 · 6,761 | 89.0 |
| drive | 10M | 0 | node | 720,678 | 3,954 · 3,065 · 7,775 · 14,439 · 16,923 | 13.9 |
| drive | 10M | 1 | branch | 31,360 | 4,042 · 3,155 · 7,883 · 14,751 · 16,560 | 27.1 |
| drive | 10M | 2 | branch | 1,168 | 4,070 · 3,187 · 7,675 · 14,463 · 16,536 | 26.8 |
| drive | 10M | 3 | branch | 38 | 4,720 · 3,607 · 9,143 · 11,164 · 11,164 | 30.7 |
| drive | 10M | 4 | branch | 2 | 2,991 · 1,328 · 4,654 · 4,654 · 4,654 | 19.0 |
| drive | 10M | 5 | branch | 1 | 332 · 332 · 332 · 332 · 332 | 2.00 |
| drive | 100M | 0 | listing | 1,311,572 | 4,057 · 3,143 · 8,051 · 15,055 · 16,456 | 74.0 |
| drive | 100M | 0 | mixed | 1 | 6,845 · 6,845 · 6,845 · 6,845 · 6,845 | 90.0 |
| drive | 100M | 0 | node | 7,209,849 | 3,952 · 3,065 · 7,771 · 14,471 · 16,985 | 13.9 |
| drive | 100M | 1 | branch | 313,790 | 4,043 · 3,155 · 8,019 · 14,847 · 16,576 | 27.2 |
| drive | 100M | 2 | branch | 11,866 | 4,008 · 3,183 · 7,671 · 15,199 · 16,571 | 26.4 |
| drive | 100M | 3 | branch | 428 | 4,256 · 3,195 · 8,711 · 16,392 · 16,392 | 27.7 |
| drive | 100M | 4 | branch | 24 | 2,806 · 2,357 · 5,447 · 7,140 · 7,140 | 17.8 |
| drive | 100M | 5 | branch | 1 | 3,797 · 3,797 · 3,797 · 3,797 · 3,797 | 24.0 |
| drive | 1B | 0 | listing | 13,125,178 | 4,054 · 3,141 · 8,043 · 15,055 · 16,459 | 73.9 |
| drive | 1B | 0 | mixed | 1 | 5,244 · 5,244 · 5,244 · 5,244 · 5,244 | 84.0 |
| drive | 1B | 0 | node | 72,086,632 | 3,953 · 3,067 · 7,767 · 14,487 · 17,084 | 13.9 |
| drive | 1B | 1 | branch | 3,138,809 | 4,042 · 3,155 · 8,019 · 14,895 · 16,571 | 27.1 |
| drive | 1B | 2 | branch | 117,688 | 4,042 · 3,185 · 7,963 · 14,775 · 16,579 | 26.7 |
| drive | 1B | 3 | branch | 4,437 | 4,068 · 3,195 · 7,983 · 14,799 · 16,562 | 26.5 |
| drive | 1B | 4 | branch | 170 | 4,093 · 3,093 · 7,503 · 16,399 · 16,469 | 26.1 |
| drive | 1B | 5 | branch | 11 | 2,450 · 1,328 · 5,651 · 6,769 · 6,769 | 15.5 |
| drive | 1B | 6 | branch | 1 | 1,753 · 1,753 · 1,753 · 1,753 · 1,753 | 11.0 |
| music | 10M | 0 | listing | 155,616 | 4,047 · 3,131 · 8,039 · 15,031 · 16,471 | 64.3 |
| music | 10M | 0 | mixed | 1 | 6,802 · 6,802 · 6,802 · 6,802 · 6,802 | 61.0 |
| music | 10M | 0 | node | 973,805 | 3,909 · 3,001 · 7,647 · 14,239 · 16,842 | 10.3 |
| music | 10M | 1 | branch | 41,606 | 4,057 · 3,153 · 8,015 · 14,879 · 16,588 | 27.1 |
| music | 10M | 2 | branch | 1,580 | 4,018 · 3,183 · 7,951 · 13,591 · 16,478 | 26.3 |
| music | 10M | 3 | branch | 60 | 4,094 · 2,905 · 9,287 · 11,752 · 11,752 | 26.3 |
| music | 10M | 4 | branch | 3 | 3,266 · 1,915 · 6,263 · 6,263 · 6,263 | 20.0 |
| music | 10M | 5 | branch | 1 | 502 · 502 · 502 · 502 · 502 | 3.00 |
| music | 100M | 0 | listing | 1,553,953 | 4,054 · 3,145 · 8,035 · 15,031 · 16,477 | 64.4 |
| music | 100M | 0 | mixed | 1 | 16,439 · 16,439 · 16,439 · 16,439 · 16,439 | 216 |
| music | 100M | 0 | node | 9,768,472 | 3,910 · 3,009 · 7,643 · 14,231 · 16,859 | 10.2 |
| music | 100M | 1 | branch | 417,433 | 4,053 · 3,153 · 8,019 · 14,887 · 16,597 | 27.1 |
| music | 100M | 2 | branch | 15,665 | 4,064 · 3,183 · 7,955 · 14,735 · 16,577 | 26.6 |
| music | 100M | 3 | branch | 597 | 4,070 · 3,243 · 7,839 · 16,399 · 16,550 | 26.2 |
| music | 100M | 4 | branch | 26 | 3,660 · 2,943 · 6,179 · 11,024 · 11,024 | 23.0 |
| music | 100M | 5 | branch | 1 | 4,207 · 4,207 · 4,207 · 4,207 · 4,207 | 26.0 |
| music | 1B | 0 | listing | 15,561,985 | 4,050 · 3,137 · 8,031 · 15,047 · 16,475 | 64.3 |
| music | 1B | 0 | mixed | 1 | 3,089 · 3,089 · 3,089 · 3,089 · 3,089 | 37.0 |
| music | 1B | 0 | node | 97,913,255 | 3,914 · 3,015 · 7,651 · 14,239 · 16,870 | 10.2 |
| music | 1B | 1 | branch | 4,186,699 | 4,050 · 3,153 · 8,019 · 14,887 · 16,593 | 27.1 |
| music | 1B | 2 | branch | 157,251 | 4,061 · 3,183 · 7,955 · 14,887 · 16,586 | 26.6 |
| music | 1B | 3 | branch | 6,095 | 4,002 · 3,051 · 7,923 · 14,991 · 16,551 | 25.8 |
| music | 1B | 4 | branch | 249 | 3,904 · 2,793 · 8,975 · 14,447 · 16,461 | 24.5 |
| music | 1B | 5 | branch | 8 | 5,061 · 2,945 · 13,372 · 13,372 · 13,372 | 31.1 |
| music | 1B | 6 | branch | 1 | 1,322 · 1,322 · 1,322 · 1,322 · 1,322 | 8.00 |

### Dataset shapes

| Shape | Nodes | Node-map / listing entries | Folders | Largest folder | Depth mean · max | Manifests (pages with edges) | Edges | PT-11.4 step 5 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| drive | 10M | 10,000,000 / 9,699,004 | 799,994 | 99,601 | 4.22 · 5 | 32,569 | 883,990 | Builder equal, replay of 20,429,387 ops equal |
| drive @8192 | 10M | 10,000,000 / 9,699,004 | 799,994 | 99,601 | 4.22 · 5 | 7,830 | 429,412 | not run |
| drive @16384 | 10M | 10,000,000 / 9,699,004 | 799,994 | 99,601 | 4.22 · 5 | 1,958 | 210,967 | not run |
| drive | 100M | 100,000,000 / 97,001,308 | 8,001,325 | 99,835 | 4.92 · 5 | 326,109 | 8,847,530 | not run |
| drive @8192 | 100M | 100,000,000 / 97,001,308 | 8,001,325 | 99,835 | 4.92 · 5 | 78,970 | 4,298,213 | not run |
| drive @16384 | 100M | 100,000,000 / 97,001,308 | 8,001,325 | 99,835 | 4.92 · 5 | 19,424 | 2,109,162 | not run |
| drive | 1B | 1,000,000,000 / 970,005,141 | 80,002,118 | 99,987 | 5.77 · 6 | 3,261,116 | 88,472,926 | not run |
| drive @8192 | 1B | 1,000,000,000 / 970,005,141 | 80,002,118 | 99,987 | 5.77 · 6 | 790,378 | 42,969,365 | not run |
| music | 10M | 10,000,000 / 9,999,999 | 921,686 | 196,174 | 3.89 · 4 | 51,904 | 1,181,378 | Builder equal, replay of 27,794,371 ops equal |
| music | 100M | 100,000,000 / 99,999,999 | 9,222,532 | 1,967,989 | 3.89 · 4 | 520,192 | 11,843,209 | not run |
| music | 1B | 1,000,000,000 / 999,999,999 | 92,218,578 | 19,665,581 | 3.89 · 4 | 5,215,322 | 118,696,175 | not run |

## 2. Page reads per operation (M2)

| Shape | Nodes | Operation | Cache | Pages/op mean · p50 · p99 · max | Round trips/op mean | KiB/op mean | Latency p50 · p99 | Notes |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| drive | 10M | open path | cold | 35.6 · 34 · 43 · 45 | 35.6 | 211 | 800 µs · 1.15 ms | depth mean 4.22 max 5; not measured (same-name sibling): other node 103, not found 212 |
| drive | 10M | open path | pinned | 33.8 · 32 · 40 · 42 | 33.7 | 213 | 813 µs · 1.06 ms | depth mean 4.22 max 5; not measured (same-name sibling): other node 103, not found 212 |
| drive | 10M | open path | warm | 4.38 · 4 · 10 · 16 | 4.36 | 25.1 | 129 µs · 310 µs | depth mean 4.22 max 5; not measured (same-name sibling): other node 103, not found 212 |
| drive | 10M | list 100 | cold | 6.04 · 6 · 6 · 54 | 6.00 | 29.6 | 120 µs · 195 µs | entries/op mean 1.0 max 100 |
| drive | 10M | list 100 | pinned | 4.04 · 4 · 4 · 52 | 4.00 | 24.5 | 101 µs · 177 µs | entries/op mean 1.0 max 100 |
| drive | 10M | list 100 | warm | 0.168 · 0 · 2 · 48 | 0.136 | 0.761 | 2.00 µs · 74.0 µs | entries/op mean 1.0 max 100 |
| drive | 10M | list largest | cold | 1,406 · 1,406 · 1,406 · 1,406 | 101 | 5,613 | 42.0 ms · 42.0 ms | entries/op mean 96644.0 max 96644 |
| drive | 10M | list largest | pinned | 3,993 · 3,993 · 3,993 · 3,993 | 457 | 17,233 | 94.9 ms · 94.9 ms | entries/op mean 96644.0 max 96644 |
| drive | 10M | list largest | warm | 1,398 · 1,398 · 1,398 · 1,398 | 98.0 | 5,565 | 44.0 ms · 44.0 ms | entries/op mean 96644.0 max 96644 |
| drive | 10M | list 100 + records | cold | 9.32 · 6 · 122 · 366 | 9.28 | 49.2 | 121 µs · 2.56 ms | entries/op mean 1.0 max 100 |
| drive | 10M | list 100 + records | pinned | 7.95 · 4 · 137 · 452 | 7.91 | 48.5 | 101 µs · 3.04 ms | entries/op mean 1.0 max 100 |
| drive | 10M | list 100 + records | warm | 2.67 · 1 · 63 · 234 | 2.63 | 15.2 | 22.0 µs · 1.59 ms | entries/op mean 1.0 max 100 |
| drive | 10M | list 100 (non-empty) | cold | 7.14 · 6 · 27 · 66 | 6.01 | 34.1 | 137 µs · 634 µs | entries/op mean 26.7 max 100 |
| drive | 10M | list 100 (non-empty) | pinned | 5.14 · 4 · 25 · 64 | 4.01 | 29.0 | 120 µs · 629 µs | entries/op mean 26.7 max 100 |
| drive | 10M | list 100 (non-empty) | warm | 1.30 · 0 · 18 · 60 | 0.548 | 5.65 | 15.0 µs · 524 µs | entries/op mean 26.7 max 100 |
| drive | 10M | list 100 + records (non-empty) | cold | 97.2 · 41 · 344 · 387 | 96.1 | 570 | 857 µs · 7.24 ms | entries/op mean 26.7 max 100 |
| drive | 10M | list 100 + records (non-empty) | pinned | 112 · 40 · 425 · 464 | 111 | 683 | 850 µs · 9.08 ms | entries/op mean 26.7 max 100 |
| drive | 10M | list 100 + records (non-empty) | warm | 51.3 · 18 · 205 · 248 | 50.2 | 294 | 494 µs · 5.68 ms | entries/op mean 26.7 max 100 |
| drive | 10M | move | cold | 23.3 · 23 · 27 · 27 | 23.3 | 132 | 469 µs · 678 µs | applied: 10000 |
| drive | 10M | move | pinned | 24.9 · 24 · 28 · 28 | 24.9 | 152 | 516 µs · 652 µs | applied: 10000 |
| drive | 10M | move | warm | 3.96 · 4 · 7 · 10 | 3.96 | 22.8 | 98.0 µs · 195 µs | applied: 10000 |
| drive | 100M | open path | cold | 48.3 · 49 · 51 · 53 | 48.3 | 275 | 1.02 ms · 1.18 ms | depth mean 4.92 max 5; not measured (same-name sibling): other node 93, not found 310 |
| drive | 100M | open path | pinned | 39.4 · 40 · 41 · 42 | 39.4 | 244 | 916 µs · 1.06 ms | depth mean 4.92 max 5; not measured (same-name sibling): other node 93, not found 310 |
| drive | 100M | open path | warm | 9.23 · 10 · 17 · 25 | 9.21 | 54.1 | 278 µs · 537 µs | depth mean 4.92 max 5; not measured (same-name sibling): other node 93, not found 310 |
| drive | 100M | list 100 | cold | 6.05 · 6 · 6 · 39 | 6.00 | 32.2 | 128 µs · 210 µs | entries/op mean 0.9 max 100 |
| drive | 100M | list 100 | pinned | 4.05 · 4 · 4 · 37 | 4.00 | 24.4 | 100 µs · 180 µs | entries/op mean 0.9 max 100 |
| drive | 100M | list 100 | warm | 1.77 · 2 · 3 · 34 | 1.72 | 9.99 | 54.0 µs · 143 µs | entries/op mean 0.9 max 100 |
| drive | 100M | list largest | cold | 1,434 · 1,434 · 1,434 · 1,434 | 103 | 5,641 | 48.5 ms · 48.5 ms | entries/op mean 96840.0 max 96840 |
| drive | 100M | list largest | pinned | 3,845 · 3,845 · 3,845 · 3,845 | 460 | 15,293 | 96.0 ms · 96.0 ms | entries/op mean 96840.0 max 96840 |
| drive | 100M | list largest | warm | 1,428 · 1,428 · 1,428 · 1,428 | 100 | 5,607 | 53.2 ms · 53.2 ms | entries/op mean 96840.0 max 96840 |
| drive | 100M | list 100 + records | cold | 9.75 · 6 · 129 · 434 | 9.70 | 54.2 | 130 µs · 2.65 ms | entries/op mean 0.9 max 100 |
| drive | 100M | list 100 + records | pinned | 7.63 · 4 · 117 · 437 | 7.58 | 46.9 | 101 µs · 2.58 ms | entries/op mean 0.9 max 100 |
| drive | 100M | list 100 + records | warm | 4.68 · 2 · 81 · 321 | 4.63 | 27.2 | 74.0 µs · 2.34 ms | entries/op mean 0.9 max 100 |
| drive | 100M | list 100 (non-empty) | cold | 7.23 · 6 · 29 · 69 | 6.02 | 37.1 | 142 µs · 667 µs | entries/op mean 27.1 max 100 |
| drive | 100M | list 100 (non-empty) | pinned | 5.23 · 4 · 27 · 67 | 4.02 | 29.3 | 114 µs · 642 µs | entries/op mean 27.1 max 100 |
| drive | 100M | list 100 (non-empty) | warm | 3.11 · 2 · 25 · 66 | 1.95 | 15.9 | 75.0 µs · 662 µs | entries/op mean 27.1 max 100 |
| drive | 100M | list 100 + records (non-empty) | cold | 120 · 49 · 425 · 465 | 118 | 707 | 1.00 ms · 8.82 ms | entries/op mean 27.1 max 100 |
| drive | 100M | list 100 + records (non-empty) | pinned | 114 · 40 · 427 · 467 | 112 | 713 | 889 µs · 9.35 ms | entries/op mean 27.1 max 100 |
| drive | 100M | list 100 + records (non-empty) | warm | 75.6 · 27 · 289 · 323 | 74.4 | 439 | 695 µs · 7.36 ms | entries/op mean 27.1 max 100 |
| drive | 100M | move | cold | 29.8 · 30 · 31 · 31 | 29.8 | 172 | 580 µs · 693 µs | applied: 10000 |
| drive | 100M | move | pinned | 27.7 · 28 · 28 · 28 | 27.7 | 178 | 587 µs · 734 µs | applied: 10000 |
| drive | 100M | move | warm | 7.20 · 7 · 12 · 15 | 7.20 | 41.9 | 180 µs · 325 µs | applied: 10000 |
| drive | 1B | open path | cold | 63.7 · 66 · 69 · 70 | 63.7 | 374 | 1.54 ms · 2.04 ms | depth mean 5.76 max 6; not measured (same-name sibling): other node 100, not found 202 |
| drive | 1B | open path | pinned | 57.7 · 60 · 61 · 62 | 57.6 | 356 | 1.37 ms · 1.58 ms | depth mean 5.76 max 6; not measured (same-name sibling): other node 100, not found 202 |
| drive | 1B | open path | warm | 16.9 · 18 · 28 · 36 | 16.9 | 99.5 | 502 µs · 863 µs | depth mean 5.76 max 6; not measured (same-name sibling): other node 100, not found 202 |
| drive | 1B | list 100 | cold | 7.05 · 7 · 8 · 39 | 7.00 | 37.1 | 149 µs · 235 µs | entries/op mean 0.9 max 100 |
| drive | 1B | list 100 | pinned | 5.05 · 5 · 6 · 37 | 5.00 | 31.3 | 128 µs · 215 µs | entries/op mean 0.9 max 100 |
| drive | 1B | list 100 | warm | 2.94 · 3 · 4 · 35 | 2.90 | 17.2 | 88.0 µs · 177 µs | entries/op mean 0.9 max 100 |
| drive | 1B | list largest | cold | 1,439 · 1,439 · 1,439 · 1,439 | 96.0 | 5,650 | 105 ms · 105 ms | entries/op mean 96996.0 max 96996 |
| drive | 1B | list largest | pinned | 3,782 · 3,782 · 3,782 · 3,782 | 553 | 16,577 | 154 ms · 154 ms | entries/op mean 96996.0 max 96996 |
| drive | 1B | list largest | warm | 1,435 · 1,435 · 1,435 · 1,435 | 92.0 | 5,629 | 110 ms · 110 ms | entries/op mean 96996.0 max 96996 |
| drive | 1B | list 100 + records | cold | 11.6 · 7 · 166 · 501 | 11.6 | 64.3 | 152 µs · 5.20 ms | entries/op mean 0.9 max 100 |
| drive | 1B | list 100 + records | pinned | 9.79 · 5 · 161 · 537 | 9.74 | 60.6 | 130 µs · 3.57 ms | entries/op mean 0.9 max 100 |
| drive | 1B | list 100 + records | warm | 6.67 · 3 · 118 · 410 | 6.62 | 39.3 | 99.0 µs · 2.96 ms | entries/op mean 0.9 max 100 |
| drive | 1B | list 100 (non-empty) | cold | 8.24 · 7 · 30 · 62 | 7.02 | 42.0 | 164 µs · 703 µs | entries/op mean 27.0 max 100 |
| drive | 1B | list 100 (non-empty) | pinned | 6.24 · 5 · 28 · 60 | 5.02 | 36.2 | 143 µs · 685 µs | entries/op mean 27.0 max 100 |
| drive | 1B | list 100 (non-empty) | warm | 4.25 · 3 · 26 · 58 | 3.03 | 22.8 | 108 µs · 705 µs | entries/op mean 27.0 max 100 |
| drive | 1B | list 100 + records (non-empty) | cold | 139 · 55 · 496 · 525 | 138 | 818 | 1.66 ms · 16.3 ms | entries/op mean 27.0 max 100 |
| drive | 1B | list 100 + records (non-empty) | pinned | 141 · 50 · 528 · 560 | 140 | 866 | 1.10 ms · 11.6 ms | entries/op mean 27.0 max 100 |
| drive | 1B | list 100 + records (non-empty) | warm | 96.4 · 34 · 365 · 402 | 95.2 | 564 | 894 µs · 9.44 ms | entries/op mean 27.0 max 100 |
| drive | 1B | move | cold | 38.4 · 39 · 42 · 43 | 38.4 | 230 | 924 µs · 1.14 ms | applied: 10000 |
| drive | 1B | move | pinned | 38.8 · 40 · 40 · 40 | 38.8 | 248 | 844 µs · 1.02 ms | applied: 10000 |
| drive | 1B | move | warm | 11.8 · 11 · 18 · 23 | 11.8 | 69.6 | 300 µs · 492 µs | applied: 10000 |
| music | 10M | open path | cold | 33.8 · 35 · 37 · 39 | 33.7 | 189 | 715 µs · 852 µs | depth mean 3.89 max 4; not measured (same-name sibling): other node 0, not found 0 |
| music | 10M | open path | pinned | 31.1 · 32 · 33 · 36 | 31.1 | 185 | 712 µs · 849 µs | depth mean 3.89 max 4; not measured (same-name sibling): other node 0, not found 0 |
| music | 10M | open path | warm | 10.1 · 10 · 14 · 15 | 10.1 | 57.6 | 296 µs · 445 µs | depth mean 3.89 max 4; not measured (same-name sibling): other node 0, not found 0 |
| music | 10M | list 100 | cold | 6.17 · 6 · 7 · 10 | 6.01 | 28.5 | 116 µs · 187 µs | entries/op mean 10.6 max 23 |
| music | 10M | list 100 | pinned | 4.17 · 4 · 5 · 8 | 4.01 | 23.6 | 99.0 µs · 169 µs | entries/op mean 10.6 max 23 |
| music | 10M | list 100 | warm | 1.61 · 2 · 3 · 4 | 1.46 | 8.81 | 51.0 µs · 121 µs | entries/op mean 10.6 max 23 |
| music | 10M | list largest | cold | 2,842 · 2,842 · 2,842 · 2,842 | 207 | 11,432 | 84.6 ms · 84.6 ms | entries/op mean 196174.0 max 196174 |
| music | 10M | list largest | pinned | 8,853 · 8,853 · 8,853 · 8,853 | 925 | 36,232 | 199 ms · 199 ms | entries/op mean 196174.0 max 196174 |
| music | 10M | list largest | warm | 2,837 · 2,837 · 2,837 · 2,837 | 204 | 11,411 | 93.4 ms · 93.4 ms | entries/op mean 196174.0 max 196174 |
| music | 10M | list 100 + records | cold | 47.9 · 51 · 74 · 91 | 47.8 | 278 | 1.04 ms · 1.57 ms | entries/op mean 10.6 max 23 |
| music | 10M | list 100 + records | pinned | 46.6 · 49 · 73 · 96 | 46.5 | 285 | 1.06 ms · 1.65 ms | entries/op mean 10.6 max 23 |
| music | 10M | list 100 + records | warm | 22.7 · 24 · 38 · 47 | 22.6 | 130 | 603 µs · 970 µs | entries/op mean 10.6 max 23 |
| music | 10M | list 100 (non-empty) | cold | 6.17 · 6 · 7 · 9 | 6.01 | 28.4 | 116 µs · 186 µs | entries/op mean 10.6 max 23 |
| music | 10M | list 100 (non-empty) | pinned | 4.17 · 4 · 5 · 7 | 4.01 | 23.6 | 98.0 µs · 167 µs | entries/op mean 10.6 max 23 |
| music | 10M | list 100 (non-empty) | warm | 1.60 · 2 · 3 · 4 | 1.45 | 8.73 | 49.0 µs · 120 µs | entries/op mean 10.6 max 23 |
| music | 10M | list 100 + records (non-empty) | cold | 47.7 · 51 · 74 · 96 | 47.6 | 276 | 1.03 ms · 1.55 ms | entries/op mean 10.6 max 23 |
| music | 10M | list 100 + records (non-empty) | pinned | 46.4 · 49 · 73 · 96 | 46.3 | 284 | 1.06 ms · 1.65 ms | entries/op mean 10.6 max 23 |
| music | 10M | list 100 + records (non-empty) | warm | 22.6 · 24 · 37 · 48 | 22.4 | 130 | 598 µs · 967 µs | entries/op mean 10.6 max 23 |
| music | 10M | move | cold | 17.5 · 18 · 19 · 19 | 17.5 | 102 | 346 µs · 434 µs | applied: 10000 |
| music | 10M | move | pinned | 19.2 · 20 · 20 · 20 | 19.2 | 121 | 403 µs · 530 µs | applied: 10000 |
| music | 10M | move | warm | 5.20 · 5 · 7 · 9 | 5.20 | 29.8 | 124 µs · 201 µs | applied: 10000 |
| music | 100M | open path | cold | 39.0 · 40 · 42 · 43 | 38.9 | 246 | 915 µs · 1.07 ms | depth mean 3.89 max 4; not measured (same-name sibling): other node 0, not found 0 |
| music | 100M | open path | pinned | 31.2 · 32 · 33 · 34 | 31.1 | 213 | 810 µs · 961 µs | depth mean 3.89 max 4; not measured (same-name sibling): other node 0, not found 0 |
| music | 100M | open path | warm | 15.0 · 16 · 18 · 21 | 14.9 | 88.2 | 452 µs · 639 µs | depth mean 3.89 max 4; not measured (same-name sibling): other node 0, not found 0 |
| music | 100M | list 100 | cold | 6.17 · 6 · 7 · 10 | 6.01 | 34.2 | 135 µs · 205 µs | entries/op mean 10.6 max 23 |
| music | 100M | list 100 | pinned | 4.17 · 4 · 5 · 8 | 4.01 | 25.8 | 106 µs · 177 µs | entries/op mean 10.6 max 23 |
| music | 100M | list 100 | warm | 2.46 · 2 · 4 · 6 | 2.30 | 14.0 | 73.0 µs · 146 µs | entries/op mean 10.6 max 23 |
| music | 100M | list largest | cold | 28,785 · 28,785 · 28,785 · 28,785 | 1,988 | 117,361 | 912 ms · 912 ms | entries/op mean 1967989.0 max 1967989 |
| music | 100M | list largest | pinned | 103,439 · 103,439 · 103,439 · 103,439 | 9,141 | 421,672 | 2.21 s · 2.21 s | entries/op mean 1967989.0 max 1967989 |
| music | 100M | list largest | warm | 28,781 · 28,781 · 28,781 · 28,781 | 1,986 | 117,347 | 971 ms · 971 ms | entries/op mean 1967989.0 max 1967989 |
| music | 100M | list 100 + records | cold | 55.5 · 59 · 86 · 110 | 55.4 | 326 | 1.22 ms · 1.82 ms | entries/op mean 10.6 max 23 |
| music | 100M | list 100 + records | pinned | 46.7 · 49 · 73 · 96 | 46.6 | 285 | 1.08 ms · 1.67 ms | entries/op mean 10.6 max 23 |
| music | 100M | list 100 + records | warm | 32.3 · 35 · 53 · 69 | 32.2 | 189 | 867 µs · 1.38 ms | entries/op mean 10.6 max 23 |
| music | 100M | list 100 (non-empty) | cold | 6.18 · 6 · 7 · 9 | 6.01 | 34.2 | 135 µs · 207 µs | entries/op mean 10.6 max 23 |
| music | 100M | list 100 (non-empty) | pinned | 4.18 · 4 · 5 · 7 | 4.01 | 25.8 | 106 µs · 177 µs | entries/op mean 10.6 max 23 |
| music | 100M | list 100 (non-empty) | warm | 2.47 · 2 · 4 · 6 | 2.30 | 13.9 | 72.0 µs · 146 µs | entries/op mean 10.6 max 23 |
| music | 100M | list 100 + records (non-empty) | cold | 55.3 · 59 · 86 · 110 | 55.1 | 325 | 1.22 ms · 1.83 ms | entries/op mean 10.6 max 23 |
| music | 100M | list 100 + records (non-empty) | pinned | 46.5 · 49 · 73 · 96 | 46.4 | 284 | 1.07 ms · 1.67 ms | entries/op mean 10.6 max 23 |
| music | 100M | list 100 + records (non-empty) | warm | 32.2 · 34 · 53 · 67 | 32.1 | 189 | 865 µs · 1.38 ms | entries/op mean 10.6 max 23 |
| music | 100M | move | cold | 19.6 · 21 · 21 · 21 | 19.6 | 127 | 426 µs · 525 µs | applied: 10000 |
| music | 100M | move | pinned | 19.1 · 20 · 20 · 20 | 19.1 | 132 | 433 µs · 565 µs | applied: 10000 |
| music | 100M | move | warm | 7.52 · 8 · 10 · 11 | 7.52 | 44.0 | 185 µs · 282 µs | applied: 10000 |
| music | 1B | open path | cold | 44.1 · 45 · 47 · 49 | 44.0 | 267 | 1.18 ms · 1.41 ms | depth mean 3.88 max 4; not measured (same-name sibling): other node 0, not found 0 |
| music | 1B | open path | pinned | 38.9 · 40 · 41 · 42 | 38.8 | 234 | 905 µs · 1.07 ms | depth mean 3.88 max 4; not measured (same-name sibling): other node 0, not found 0 |
| music | 1B | open path | warm | 19.7 · 20 · 23 · 26 | 19.6 | 116 | 577 µs · 760 µs | depth mean 3.88 max 4; not measured (same-name sibling): other node 0, not found 0 |
| music | 1B | list 100 | cold | 7.17 · 7 · 8 · 10 | 7.01 | 40.2 | 159 µs · 289 µs | entries/op mean 10.7 max 23 |
| music | 1B | list 100 | pinned | 5.17 · 5 · 6 · 8 | 5.01 | 31.7 | 130 µs · 206 µs | entries/op mean 10.7 max 23 |
| music | 1B | list 100 | warm | 3.30 · 3 · 5 · 6 | 3.13 | 19.1 | 97.0 µs · 173 µs | entries/op mean 10.7 max 23 |
| music | 1B | list largest | cold | 295,183 · 295,183 · 295,183 · 295,183 | 20,370 | 1,200,083 | 10.3 s · 10.3 s | entries/op mean 19665581.0 max 19665581 |
| music | 1B | list largest | pinned | 1,325,220 · 1,325,220 · 1,325,220 · 1,325,220 | 111,673 | 5,786,708 | 27.9 s · 27.9 s | entries/op mean 19665581.0 max 19665581 |
| music | 1B | list largest | warm | 295,177 · 295,177 · 295,177 · 295,177 | 20,367 | 1,200,047 | 10.5 s · 10.5 s | entries/op mean 19665581.0 max 19665581 |
| music | 1B | list 100 + records | cold | 62.9 · 67 · 97 · 126 | 62.8 | 383 | 2.22 ms · 3.44 ms | entries/op mean 10.7 max 23 |
| music | 1B | list 100 + records | pinned | 58.5 · 61 · 91 · 121 | 58.3 | 359 | 1.38 ms · 2.13 ms | entries/op mean 10.7 max 23 |
| music | 1B | list 100 + records | warm | 41.4 · 44 · 67 · 88 | 41.3 | 243 | 1.13 ms · 1.78 ms | entries/op mean 10.7 max 23 |
| music | 1B | list 100 (non-empty) | cold | 7.17 · 7 · 8 · 10 | 7.01 | 40.1 | 158 µs · 297 µs | entries/op mean 10.7 max 23 |
| music | 1B | list 100 (non-empty) | pinned | 5.17 · 5 · 6 · 8 | 5.01 | 31.7 | 130 µs · 207 µs | entries/op mean 10.7 max 23 |
| music | 1B | list 100 (non-empty) | warm | 3.29 · 3 · 5 · 7 | 3.12 | 19.1 | 97.0 µs · 175 µs | entries/op mean 10.7 max 23 |
| music | 1B | list 100 + records (non-empty) | cold | 63.2 · 67 · 97 · 128 | 63.0 | 385 | 2.27 ms · 3.49 ms | entries/op mean 10.7 max 23 |
| music | 1B | list 100 + records (non-empty) | pinned | 58.7 · 62 · 91 · 121 | 58.5 | 361 | 1.38 ms · 2.13 ms | entries/op mean 10.7 max 23 |
| music | 1B | list 100 + records (non-empty) | warm | 41.6 · 44 · 67 · 88 | 41.4 | 244 | 1.14 ms · 1.79 ms | entries/op mean 10.7 max 23 |
| music | 1B | move | cold | 22.1 · 23 · 25 · 25 | 22.1 | 141 | 695 µs · 862 µs | applied: 10000 |
| music | 1B | move | pinned | 23.9 · 25 · 25 · 25 | 23.9 | 150 | 507 µs · 661 µs | applied: 10000 |
| music | 1B | move | warm | 9.65 · 10 · 12 · 13 | 9.65 | 56.5 | 243 µs · 353 µs | applied: 10000 |

## 3. Checkpoint cost (M3)

| Shape | Nodes | K ops | Overlay keys | Pages written (L0 / L1 / L≥2) | Bytes written | Bytes/op | Edges to register | Hash-only time | Seal time | Verify pages | Verify time |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| drive | 10M | 1,000 | 1,704 | 1,641 / 1,465 / 758 | 21.5 MiB | 22.0 KiB | 79,120 | 134 ms | 193 ms | 6,087 | 157 ms |
| drive | 10M | 10,000 | 17,087 | 14,774 / 9,736 / 1,202 | 142 MiB | 14.6 KiB | 386,656 | 1.31 s | 2.24 s | 36,640 | 1.06 s |
| drive | 10M | 100,000 | 170,243 | 114,116 / 28,257 / 1,210 | 760 MiB | 7.78 KiB | 846,275 | 6.48 s | 11.3 s | 172,973 | 4.74 s |
| drive | 10M | 1,000,000 | 1,668,753 | 579,916 / 32,280 / 1,236 | 2.74 GiB | 2.88 KiB | 910,478 | 21.6 s | 44.5 s | 645,999 | 20.2 s |
| drive | 100M | 1,000 | 1,709 | 1,716 / 1,620 / 1,807 | 29.2 MiB | 29.9 KiB | 125,184 | 192 ms | 258 ms | 8,570 | 224 ms |
| drive | 100M | 10,000 | 17,118 | 16,592 / 14,755 / 7,601 | 218 MiB | 22.4 KiB | 801,053 | 2.02 s | 3.19 s | 61,294 | 1.69 s |
| drive | 100M | 100,000 | 170,567 | 147,629 / 97,435 / 12,207 | 1.39 GiB | 14.6 KiB | 3,868,254 | 12.5 s | 20.8 s | 366,809 | 10.4 s |
| drive | 100M | 1,000,000 | 1,702,976 | 1,140,721 / 281,811 / 12,339 | 7.41 GiB | 7.77 KiB | 8,454,881 | 1.01 min | 1.95 min | 1,728,114 | 50.6 s |
| drive | 1B | 1,000 | 1,705 | 1,706 / 1,623 / 2,937 | 36.3 MiB | 37.2 KiB | 171,833 | 253 ms | 322 ms | 10,826 | 298 ms |
| drive | 1B | 10,000 | 17,074 | 16,996 / 16,074 / 18,045 | 293 MiB | 30.0 KiB | 1,262,572 | 2.80 s | 4.59 s | 85,231 | 2.57 s |
| drive | 1B | 100,000 | 170,522 | 165,796 / 146,792 / 75,201 | 2.13 GiB | 22.4 KiB | 8,049,130 | 20.0 s | 33.4 s | 609,688 | 19.5 s |
| drive | 1B | 1,000,000 | 1,706,284 | 1,475,225 / 971,948 / 121,114 | 13.9 GiB | 14.5 KiB | 38,653,674 | 2.04 min | 4.28 min | 3,660,422 | 1.97 min |
| music | 10M | 1,000 | 1,343 | 1,369 / 1,292 / 851 | 19.7 MiB | 20.2 KiB | 77,875 | 104 ms | 174 ms | 5,655 | 144 ms |
| music | 10M | 10,000 | 13,529 | 13,586 / 10,640 / 1,615 | 143 MiB | 14.7 KiB | 436,181 | 1.13 s | 1.97 s | 38,090 | 961 ms |
| music | 10M | 100,000 | 134,785 | 123,980 / 35,784 / 1,650 | 855 MiB | 8.75 KiB | 1,094,309 | 6.74 s | 12.4 s | 198,777 | 5.11 s |
| music | 10M | 1,000,000 | 1,310,000 | 687,552 / 42,250 / 1,672 | 3.30 GiB | 3.46 KiB | 1,197,995 | 25.4 s | 55.6 s | 774,721 | 19.2 s |
| music | 100M | 1,000 | 1,343 | 1,359 / 1,326 / 1,737 | 25.3 MiB | 25.9 KiB | 115,771 | 141 ms | 228 ms | 7,484 | 190 ms |
| music | 100M | 10,000 | 13,534 | 13,718 / 13,015 / 8,597 | 200 MiB | 20.5 KiB | 804,221 | 1.60 s | 2.69 s | 56,939 | 1.48 s |
| music | 100M | 100,000 | 135,188 | 135,582 / 105,890 / 15,997 | 1.40 GiB | 14.7 KiB | 4,376,095 | 10.9 s | 20.2 s | 379,279 | 10.2 s |
| music | 100M | 1,000,000 | 1,346,184 | 1,239,381 / 358,578 / 16,298 | 8.35 GiB | 8.75 KiB | 10,957,474 | 1.06 min | 2.19 min | 1,988,494 | 55.1 s |
| music | 1B | 1,000 | 1,343 | 1,366 / 1,330 / 2,688 | 31.1 MiB | 31.8 KiB | 151,655 | 177 ms | 273 ms | 9,402 | 236 ms |
| music | 1B | 10,000 | 13,534 | 13,732 / 13,319 / 17,613 | 256 MiB | 26.2 KiB | 1,164,398 | 2.06 s | 3.41 s | 75,591 | 2.00 s |
| music | 1B | 100,000 | 135,214 | 136,845 / 129,913 / 85,767 | 1.95 GiB | 20.4 KiB | 7,991,773 | 16.2 s | 28.1 s | 568,124 | 15.8 s |
| music | 1B | 1,000,000 | 1,349,819 | 1,354,349 / 1,057,539 / 160,548 | 14.0 GiB | 14.7 KiB | 43,711,998 | 1.96 min | 3.83 min | 3,789,774 | 1.89 min |

## 4. Write rate (M4)

| Path | Ops/batch | Writers | Log prefill | Batches/s | Ops/s | Latency p50 · p99 | Sig verify (server: core share; client: time share) | Batch bytes |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| server in-process | 1 | 1 | 64 | 149 | 149 | 6.64 ms · 13.5 ms | 8.22% | 3.93 KiB |
| server in-process | 1 | 8 | 9,486 | 115 | 115 | 57.6 ms · 123 ms | 6.28% | 3.93 KiB |
| server in-process | 16 | 1 | 16,468 | 119 | 1,907 | 7.18 ms · 16.0 ms | 6.51% | 9.41 KiB |
| server in-process | 16 | 8 | 23,853 | 109 | 1,746 | 69.3 ms · 127 ms | 6.07% | 9.41 KiB |
| server in-process | 256 | 1 | 30,473 | 84.1 | 21,533 | 10.5 ms · 25.8 ms | 4.52% | 97.1 KiB |
| server in-process | 256 | 8 | 35,816 | 101 | 25,899 | 75.3 ms · 125 ms | 5.34% | 97.1 KiB |
| server in-process | 2,793 | 1 | 41,956 | 38.6 | 107,728 | 25.8 ms · 38.3 ms | 1.63% | 1,024 KiB |
| server in-process | 2,793 | 8 | 44,408 | 43.3 | 120,886 | 186 ms · 202 ms | 1.84% | 1,024 KiB |
| server in-process | 1 | 1 | 1,000,064 | 144 | 144 | 6.91 ms · 13.8 ms | 7.97% | 3.94 KiB |
| server in-process | 1 | 8 | 1,009,192 | 156 | 156 | 52.1 ms · 70.1 ms | 8.66% | 3.94 KiB |
| server in-process | 16 | 1 | 1,018,614 | 145 | 2,322 | 7.00 ms · 14.2 ms | 8.18% | 9.41 KiB |
| server in-process | 16 | 8 | 1,027,784 | 144 | 2,311 | 55.6 ms · 73.2 ms | 7.92% | 9.41 KiB |
| server in-process | 256 | 1 | 1,036,522 | 111 | 28,454 | 8.70 ms · 17.5 ms | 5.82% | 97.1 KiB |
| server in-process | 256 | 8 | 1,043,568 | 121 | 31,049 | 66.0 ms · 86.4 ms | 5.91% | 97.1 KiB |
| server in-process | 2,793 | 1 | 1,050,917 | 39.9 | 111,430 | 24.5 ms · 37.4 ms | 1.68% | 1,024 KiB |
| server in-process | 2,793 | 8 | 1,053,449 | 44.2 | 123,517 | 181 ms · 198 ms | 1.87% | 1,024 KiB |
| server HTTP | 16 | 1 | 47,076 | 151 | 2,413 | 6.09 ms · 12.9 ms | – | 9.41 KiB |
| server HTTP | 16 | 8 | 56,621 | 137 | 2,199 | 57.7 ms · 76.5 ms | – | 9.41 KiB |
| server HTTP | 256 | 1 | 64,940 | 112 | 28,760 | 8.33 ms · 17.4 ms | – | 97.1 KiB |
| server HTTP | 256 | 8 | 72,029 | 117 | 29,848 | 66.7 ms · 88.1 ms | – | 97.1 KiB |
| server HTTP | 16 | 1 | 1,056,173 | 145 | 2,327 | 6.22 ms · 13.9 ms | – | 9.41 KiB |
| server HTTP | 16 | 8 | 1,065,335 | 150 | 2,406 | 53.7 ms · 72.9 ms | – | 9.41 KiB |
| server HTTP | 256 | 1 | 1,074,430 | 114 | 29,231 | 8.50 ms · 17.5 ms | – | 97.1 KiB |
| server HTTP | 256 | 8 | 1,081,678 | 123 | 31,478 | 63.3 ms · 86.2 ms | – | 97.1 KiB |
| client verify | 1 | 1 | 64 | 2,321 | 2,321 | – | 97.5% | 3.93 KiB |
| client verify | 1 | 8 | 9,486 | 2,324 | 2,324 | – | 97.8% | 3.93 KiB |
| client verify | 16 | 1 | 16,468 | 2,213 | 35,405 | – | 93.3% | 9.41 KiB |
| client verify | 16 | 8 | 23,853 | 2,226 | 35,612 | – | 93.5% | 9.41 KiB |
| client verify | 256 | 1 | 30,473 | 1,394 | 356,905 | – | 58.7% | 97.1 KiB |
| client verify | 256 | 8 | 35,816 | 1,397 | 357,726 | – | 58.9% | 97.1 KiB |
| client verify | 2,793 | 1 | 41,956 | 282 | 787,544 | – | 11.9% | 1,024 KiB |
| client verify | 2,793 | 8 | 44,408 | 281 | 785,873 | – | 11.9% | 1,024 KiB |
| client verify | 1 | 1 | 1,000,064 | 2,328 | 2,328 | – | 97.9% | 3.94 KiB |
| client verify | 1 | 8 | 1,009,192 | 2,327 | 2,327 | – | 97.9% | 3.94 KiB |
| client verify | 16 | 1 | 1,018,614 | 2,232 | 35,719 | – | 93.7% | 9.41 KiB |
| client verify | 16 | 8 | 1,027,784 | 2,231 | 35,694 | – | 93.8% | 9.41 KiB |
| client verify | 256 | 1 | 1,036,522 | 1,399 | 358,050 | – | 58.8% | 97.1 KiB |
| client verify | 256 | 8 | 1,043,568 | 1,388 | 355,436 | – | 58.4% | 97.1 KiB |
| client verify | 2,793 | 1 | 1,050,917 | 282 | 788,632 | – | 11.9% | 1,024 KiB |
| client verify | 2,793 | 8 | 1,053,449 | 281 | 785,305 | – | 11.9% | 1,024 KiB |
| reducer warm @ drive 10M | 1 | 1 | – | – | 15,924 (12,484 items/s) | – | – | 1.93 pages, 11.1 KiB read/input; no effect 0.123% (AlreadyDeleted 1,565) |
| reducer warm @ drive 100M | 1 | 1 | – | – | 10,752 (8,430 items/s) | – | – | 3.03 pages, 17.7 KiB read/input; no effect 0.116% (AlreadyDeleted 1,481) |
| reducer warm @ drive 1B | 1 | 1 | – | – | 4,705 (3,689 items/s) | – | – | 4.12 pages, 24.2 KiB read/input; no effect 0.119% (AlreadyDeleted 1,522) |
| reducer warm @ music 10M | 1 | 1 | – | – | 17,451 (14,541 items/s) | – | – | 1.96 pages, 11.2 KiB read/input; no effect 0.0105% (AlreadyDeleted 126) |
| reducer warm @ music 100M | 1 | 1 | – | – | 12,206 (10,170 items/s) | – | – | 2.91 pages, 17.1 KiB read/input; no effect 0.001000% (AlreadyDeleted 12) |
| reducer warm @ music 1B | 1 | 1 | – | – | 5,125 (4,270 items/s) | – | – | 3.75 pages, 22.0 KiB read/input; no effect 0.000500% (AlreadyDeleted 6) |

## 5. Page-size variants (M5)

| Shape | Target | Nodes | Height | Open path pages cold mean · p50 · warm mean | Open path KiB cold | Checkpoint bytes/op @ K=1e4 | Edges/op @ K=1e4 | Pages total | Total ciphertext |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| drive | 4,096 | 10M | 6 | 35.6 · 34 · 4.38 | 211 | 14.6 KiB | 38.7 | 883,991 | 3.37 GiB |
| drive | 8,192 | 10M | 5 | 28.2 · 27 · 3.95 | 332 | 22.0 KiB | 35.1 | 429,413 | 3.29 GiB |
| drive | 16,384 | 10M | 4 | 24.1 · 23 · 3.63 | 524 | 34.5 KiB | 20.8 | 210,968 | 3.25 GiB |
| drive | 4,096 | 100M | 6 | 48.3 · 49 · 9.23 | 275 | 22.4 KiB | 80.1 | 8,847,531 | 33.7 GiB |
| drive | 8,192 | 100M | 5 | 39.2 · 40 · 8.19 | 440 | 35.6 KiB | 102 | 4,298,214 | 32.9 GiB |
| drive | 16,384 | 100M | 5 | 32.1 · 33 · 7.48 | 755 | 57.8 KiB | 122 | 2,109,163 | 32.5 GiB |
| drive | 4,096 | 1B | 7 | 63.7 · 66 · 16.9 | 374 | 30.0 KiB | 126 | 88,472,927 | 337 GiB |
| drive | 8,192 | 1B | 6 | 52.1 · 54 · 14.9 | 581 | 48.1 KiB | 177 | 42,969,366 | 329 GiB |

## 6. Adversarial run (M6) and whole tree (M7)

| Dataset | Case | Pages | Max page B | Pages rewritten per insert | Bytes | Time | Notes |
| --- | --- | --- | --- | --- | --- | --- | --- |
| drive 10M | adversarial run, 1000000 children: pages in the run | 3,106 | 16,429 | – | 51.6 MiB | 1.37 min | grinding tries/name 1.017; apply 46.3 s, materialize 36.1 s |
| drive 10M | insert at the start of a normal folder (99601 children) | 10 | 12,818 | 10 | 69.6 KiB | 851 µs | leaf pages rewritten 2 |
| drive 10M | insert at the start of the adversarial run | 3,268 | 17,426 | 3,268 | 52.2 MiB | 1.00 s | leaf pages rewritten 3108 |
| drive 10M | whole tree (prefetch_all, verified) | 883,991 | – | – | 3.37 GiB | 22.6 s | 39178 pages/s, single thread |
| drive 100M | adversarial run, 1000000 children: pages in the run | 3,105 | 16,429 | – | 51.6 MiB | 2.73 min | grinding tries/name 1.017; apply 67.6 s, materialize 96.1 s |
| drive 100M | insert at the start of a normal folder (99835 children) | 11 | 9,234 | 11 | 63.8 KiB | 944 µs | leaf pages rewritten 2 |
| drive 100M | insert at the start of the adversarial run | 3,257 | 17,426 | 3,257 | 52.2 MiB | 1.21 s | leaf pages rewritten 3107 |
| drive 100M | whole tree (prefetch_all, verified) | 8,847,531 | – | – | 33.7 GiB | 3.61 min | 40794 pages/s, single thread |
| drive 1B | whole tree (prefetch_all, verified) | 88,472,927 | – | – | 337 GiB | 38.7 min | 38150 pages/s, single thread |
| music 10M | whole tree (prefetch_all, verified) | 1,172,672 | – | – | 4.42 GiB | 30.5 s | 38470 pages/s, single thread |
| music 100M | whole tree (prefetch_all, verified) | 11,756,148 | – | – | 44.3 GiB | 5.13 min | 38159 pages/s, single thread |
| music 1B | whole tree (prefetch_all, verified) | 117,825,544 | – | – | 445 GiB | 53.0 min | 37043 pages/s, single thread |

## How the numbers were produced

Release build (`[profile.release]`, `debug = 1`), private target dir, datasets and the
server data directory under `bench-data/` (gitignored, deleted after the runs). Every
command appends JSON lines to `bench-data/results/*.jsonl`. `fsync-bench report` renders
the tables from them (the latest record of each point wins). The two rounds in table 4 have
consecutive log lengths, so they come from a single commit run.

The raw results were not kept. Current versions record the build and machine at the start
of each run and refuse results without them. The report marks each row with its environment
if there are several. It also shows the size of every sample and keeps a shorter rerun
beside the full one. It writes a new file, so copy the tables you need into this one.

```sh
export CARGO_TARGET_DIR=$PWD/target/bench
cargo build --release -p fsync-bench
B=target/bench/release/fsync-bench; R="--results bench-data/results"
# M1 (and PT-11.4 step 5 at 10M: parallel build == Builder == reducer replay)
$B $R build --shape drive --nodes 1e7 --dir bench-data/drive-10m --verify
$B $R build --shape music --nodes 1e7 --dir bench-data/music-10m --verify
$B $R build --shape drive --nodes 1e8 --dir bench-data/drive-100m     # same for music
$B $R build --shape drive --nodes 1e9 --dir bench-data/drive-1b       # same for music
# M2, M3, M4 (reducer), M7 on every dataset; M6 on drive 10M and 100M
$B $R reads --dir bench-data/drive-10m          # 10,000 ops per point, 10,000 warm-up
$B $R ops   --dir bench-data/drive-10m --k 1e3,1e4,1e5,1e6
$B $R whole --dir bench-data/drive-10m
$B $R adversarial --dir bench-data/drive-10m --children 1e6
# M5: Drive with targets 8192 and 16384 at 10M and 100M, 8192 at 1B
$B $R build --shape drive --nodes 1e9 --target 8192 --dir bench-data/drive-1b-t8192
$B $R reads --dir bench-data/drive-1b-t8192 --only open --caches cold,warm
$B $R ops   --dir bench-data/drive-1b-t8192 --k 1e4
# M4: W3 (server in-process and HTTP) and W4 (client verification); the 10^6-batch
# prefill runs with the data directory on tmpfs, the measured rounds on the NVMe
$B $R commit --dir bench-data/server --seconds 60 --prefill 1e6 \
   --prefill-dir /dev/shm/fsync-bench-prefill
$B $R report --out bench-data/report.md --notes bench-data/notes.md
```

**Two sessions.** The first session ran everything (2026-12-17, 00:00–04:20 UTC). After
review, a second session (04:40–07:50 UTC) made Music names unique and changed R1 to measure
only opens that reach their node (prolly-tree.md implementation note bench-3). It then
re-ran every M2 row, everything on the Music shape (M1, M2, M3, W1, M7), W3/W4, the 10M
Drive three-way check and the M5 open-path rows, and added Drive 1B @8192. Drive M1 and
M3, Drive W1, M6, Drive M7 and the 10M/100M M5 checkpoint rows are from the first session.
The Drive generator did not change, and the first session's Drive page counts were
reproduced exactly where both sessions ran them.

Scaled down or not run, explicitly:

- **M5 at 1B: 8 KiB only.** 16 KiB was not built at 1B. The PT-3.4 freeze rule compares
  4 and 8 KiB.
- **M6 at 10M and 100M Drive only** (PT-11.6 asks for 10M).
- Everything else ran at full size: 10M, 100M and 1B nodes for both shapes, W3 after a log
  of 10^6 batches. Peak memory (first session) was 61 GB / 75 GB for the 1B Drive / Music
  builds and 64 GB for 1B W2 at K = 10^6. The 1B datasets take 337 GiB (Drive) and
  445 GiB (Music) of ciphertext.

Reading the tables:

- *Pages/op* are verified page fetches through the counting store (PT-4.1); *round trips*
  are `get_pages` calls (one `chunks/read` each over the network). Page counts are
  deterministic and are the primary metric (PT-11.5).
- **Latency is indicative only.** The OS page cache is not dropped between runs (no root),
  so latencies at 10M and 100M are mostly memory-speed decrypt-and-verify, while at 1B
  (341–455 GB of segments) many reads hit the NVMe. In both sessions the machine also
  compiled other workspace crates for concurrent agents. In the first session some
  benchmark runs also overlapped each other: its 1B Drive cold open-path p99 was 6.16 ms,
  against 2.04 ms in the second session's rerun shown here. The second session ran its own
  steps strictly one after another. Expect ±20% between repeated runs of a latency or
  throughput cell (see W3 below).
- *cold* = empty `PageCache` at the start of each operation (pages fetched within the
  operation are cached for it); *pinned* = only the root and the level below survive, even
  within the operation; *warm* = 64 MiB LRU after 10,000 warm-up operations
  (implementation note bench-1 item 3).
- *open path* measures 10,000 opens that resolve to the generated node. A path whose
  name is shared by a lower-`node_id` sibling resolves elsewhere or nowhere (Drive's
  specified 1% duplicate names; ~3% of Drive draws). Those draws are counted in the notes
  column and replaced, not measured (bench-3 item 2). Music names are unique, so no draw
  fails there.
- *list 100* picks folders uniformly. Most Drive folders are empty: BFS numbering stops at N,
  so the folders of the last generated level never get children (97% of the 80M folders at
  1B). The *(non-empty)* rows pick uniformly among folders with children.
- The Drive generator is shallow (depth mean 4.2 / 4.9 / 5.8 at 10M / 100M / 1B, max 5 / 5 / 6;
  implementation note bench-1 item 2): spec 7.1's "depth times log" factors are both
  visible, but depth varies little across sizes.
- W2 checkpoints cover the first K items of the W1 stream since the dataset root (not
  chained) and are verified against the dataset root. *Hash-only time* is what a verifier
  spends on PT-8.5 step 2 (the in-process `verify_incremental` reuses the hash memoized by
  the seal); *verify* is steps 4 and 5.
- *No effect* in the W1 rows counts reducer inputs that changed nothing (all
  `AlreadyDeleted`, ≤ 0.12%), so W1 throughput is the throughput of applied ops.
- W3 batches carry `seen` = the log head when the point started, so the server's seen check
  (S-9.2 step 10) and the client's (spec 6.5 step 6) do a real head lookup. *Log prefill*
  is the log length when the point started. The first round's points add ~80,000 batches
  themselves. The second round starts at 10^6.
- *Sig verify*: for the server, the fraction of one core the space sequencer spends on
  composite signature verification at the measured rate (verify µs × batches/s). For the
  client (W4), the share of the single-threaded verification time.

## Findings

### Page size (M1)

- `PARAMS_V1` gives the intended distribution at every size and in both maps: plaintext mean
  ≈ 3.88 KiB (p50 3.0 KiB, p90 7.6 KiB, p99 14.2 KiB, max 16.7 KiB), ciphertext mean
  ≈ 3.99 KiB (spec 5.2 framing + Padmé ≈ 3%). Leaves hold ~14 Drive records or ~10 Music
  records (records with metadata are larger), and ~74 Drive / ~65 Music listing entries.
  Branch fan-out ≈ 27. Height is 6 at 10M and 100M and 7 at 1B (PT-3.4 predicted 7 at 1B).
- 1B: Drive has 88.5M pages (85.2M leaves, 337 GiB of ciphertext), Music 117.8M pages
  (113.5M leaves, 445 GiB). On 32 threads the parallel bulk build (PT-3.12) takes 4.6 s at
  10M, 42 s at 100M and 8.1 min (Drive) / 11.9 min (Music) at 1B. It is bound by sealing and
  I/O, and well under PT-11.4's "under an hour". Peak memory is 61 / 75 GB (PT-11.4
  estimated ~40 GB). At 10M the parallel build, the streaming `Builder` and a full replay of
  20.4M (Drive) / 27.8M (Music) reducer ops give the same root (PT-11.4 step 5).

### Page reads per operation (M2) and spec 7.1's cost claim

Spec 7.1: "opening a path, listing a folder or checking a move's ancestors costs page reads
proportional to depth times log of the tree size". **Holds**, with these constants (Drive,
cold, 10M → 100M → 1B):

- *Open path* (resolve + record): 35.6 → 48.3 → 63.7 pages, ≈ `(2·depth + 1) · (height − 2)`.
  `TreeState::resolve` reads every intermediate component's record (to stop at mounts,
  PT-7.9) besides its listing seek, so a path costs two lookups per component. Warm:
  4.4 → 9.2 → 16.9 pages. Round trips equal pages (one page per descent step). Music
  (depth 4): 33.8 → 39.0 → 44.1 cold, 10.1 → 15.0 → 19.7 warm, with a tight spread
  (1B p99 47 pages).
- *Move* (cycle walk + records + listing update): 23.3 → 29.8 → 38.4 pages cold,
  4.0 → 7.2 → 11.8 warm.
- *List 100* (one listing seek): height + 1 pages cold for small folders (6 → 6 → 7), but up
  to ~30 pages (p99) in large folders. The range cursor prefetches up to 32 sibling leaves
  (PT-3.10 `FETCH_BATCH`) regardless of the caller's limit, ~14× the two leaves 100 entries
  need. Listing a whole 100,000-child folder costs ~1,430 pages (≈ 74 entries per leaf).
  The Music shape's flat `Music` folder is PT-11.3's stress case (19.7M artists at 1B): it
  costs 295k pages and 10 s cold. With only the pinned levels cached, paging through a
  folder with `after` costs 2.6–4.5× more, because each page of results re-fetches its leaf
  window.
- *List 100 + records* (PT-12 #13, listing value `()`): 100 children cost ~100 extra random
  node-map reads: 97 → 120 → 139 pages cold for non-empty Drive folders, 51 → 76 → 96 warm.
  This is the most expensive common operation. A listing value with kind and size would
  remove it, at the price PT-12 #13 notes.
- Pinned-only caching saves exactly 2 pages per descent, and costs more than cold for
  scans. A client should keep an LRU (16–64 MiB, PT-4.2): warm open-path cost is 2–8×
  lower than cold.

### Checkpoint cost (M3)

Random `node_id`s spread every op over the node map, so the pages a checkpoint rewrites
grow almost linearly with K until most leaves are touched. Drive, 1B nodes:

| K ops | Pages written | Bytes | Bytes/op | Edges to register | Seal | Verify |
| --- | --- | --- | --- | --- | --- | --- |
| 10^3 | 6.3k | 36.3 MiB | 37.2 KiB | 172k | 0.32 s | 0.30 s |
| 10^4 | 51k | 293 MiB | 30.0 KiB | 1.26M | 4.6 s | 2.6 s |
| 10^5 | 388k | 2.13 GiB | 22.4 KiB | 8.0M | 33 s | 20 s |
| 10^6 | 2.57M | 13.9 GiB | 14.5 KiB | 38.7M | 4.3 min | 2.0 min |

PT-12 #22's estimate (10^4 ops at 1B: ~75k pages, ~310 MB, ~1.5M edges) is confirmed in
order of magnitude (51k pages, 293 MiB, 1.26M edges). At 10M the same K = 10^4 costs
142 MiB (14.6 KiB/op): bytes per op grow with log N. The server-side cost that dominates
is edge registration (every new branch page re-registers all its children, PT-4.3): 39–172
edges per op at 1B (fewer per op at larger K). So a checkpoint every 10^4 ops of a 1B space
asks the server to write 1.26M edge rows. Verification is cheaper than sealing: it fetches
≈ 1.4× the pages written, in about half the time. Mitigations, as PT-12 #22 lists: a longer
checkpoint cadence for big spaces (bytes/op halve from K = 10^4 to 10^6), and sharing
subtrees as their own spaces (spec 7.1 "Throughput"). Music behaves the same (1B, K = 10^4:
44.7k pages, 256 MiB, 26.2 KiB/op).

### Write rate one space sustains (M4)

- **Server commit path (W3)**: ~110–160 batches/s for batches of 1–16 ops, ~85–125
  batches/s at 256 ops (21–31k ops/s), ~40 batches/s at the 1 MiB limit (2,793 ops of 256 B
  `ct`: ~110–125k ops/s). p50 commit latency is 6–7 ms for one writer. Each batch is one
  SQLite transaction with `synchronous = FULL` (an fsync on btrfs), and the space sequencer
  serializes them, so 8 concurrent writers add no throughput (latency ×8). Signature
  verification takes 2–9% of one core at these rates: the fsync, not the CPU, is the limit.
  HTTP adds nothing measurable. **A log of 10^6 batches costs nothing measurable**: each
  second-round point is between −4% and +36% of the same point on a fresh log, and the
  fresh-log round was the slower one at 10 of 12 points. The spread is run-to-run fsync
  noise on the shared NVMe, not a trend with log length.
- **Client verification (W4)**: ~2,300 batches/s single-threaded for small batches, entirely
  composite-signature bound (~430 µs each); 1,400 batches/s (357k ops/s) at 256 ops,
  280 batches/s (790k ops/s) at 1 MiB. It is the same at a 10^6-batch log.
- **Reducer (W1, one thread, 64 MiB warm cache)**: 15.9k / 10.8k / 4.7k inputs/s for Drive
  at 10M / 100M / 1B (Music: 17.5k / 12.2k / 5.1k), bound by random page reads
  (1.9 → 3.0 → 4.1 page fetches per input as the cache covers less of the tree).
- **Sustained rate = min(W3, W4, W1)**: with small batches the server's per-batch fsync
  limits a space to ~150 batches/s (150–2,400 ops/s). With batches of a few hundred ops, the
  limit is the reducer of a client following the space: ~11–17k ops/s up to 100M nodes,
  ~5k ops/s at 1B. A single space is therefore fine for interactive use at any size, but
  bulk imports must batch (≥ 256 ops per batch). PT-12 #15 (one `rewrap` per live node
  after a history break) would take ~5 days of log at 1B with 16-op batches, and ~2.5 h at
  the 1 MiB limit (server side). Clients then fold them at ~4.7k ops/s, which takes ~2.5 days.

### Page-size variants (M5) and the PT-3.4 freeze rule

| Drive | 4 KiB | 8 KiB | 16 KiB |
| --- | --- | --- | --- |
| Height 10M / 100M / 1B | 6 / 6 / 7 | 5 / 5 / 6 | 4 / 5 / – |
| Open path cold p50 pages 10M / 100M / 1B | 34 / 49 / 66 | 27 / 40 / 54 | 23 / 33 / – |
| Open path cold KiB 10M / 100M / 1B | 211 / 275 / 374 | 332 / 440 / 581 | 524 / 755 / – |
| Checkpoint bytes/op at K = 10^4, 10M / 100M / 1B | 14.6 / 22.4 / 30.0 KiB | 22.0 / 35.6 / 48.1 KiB | 34.5 / 57.8 / – KiB |

PT-3.4 rule, measured at 1B: 8 KiB reads 18.2% fewer pages (p50, cold open path: 66 → 54;
the rule asks ≥ 25%) and writes 60% more checkpoint bytes per op (30.0 → 48.1 KiB; the rule
allows ≤ 40%). Both conditions fail, as they also do at 10M (21% / +51%) and 100M (18% /
+59%). Each cold open also downloads 55% more bytes at 8 KiB. **Keep 4 KiB** (recorded as
prolly-tree.md implementation note bench-2).

### Adversarial run (M6)

(In table 6, *Max page B* is plaintext for the run row and ciphertext for the insert rows.)

A writer holding STK grinds names (1.02 tries per name) so that a folder's 10^6 listing
entries never cut naturally. The run becomes 3,106 pages of exactly MAX (16 KiB) each.
One insert at the start of that folder then rewrites 3,268 pages (52.2 MiB) in one
checkpoint, against 10–11 pages for the same insert in a 100,000-child honest folder. The
PT-3.14 residual risk is real and bounded as designed (run length / MAX, paid by the
attacker's own 10^6 nodes). Clients that flag forced-cut runs longer than 64 pages
(PT-3.14) would catch it.

### Whole tree (M7)

`prefetch_all` with full PT-3.9 verification runs at ~37–41k pages/s on one thread
(≈ 150 MiB/s). Drive takes 23 s at 10M, 3.6 min at 100M and 39 min at 1B (88.5M pages,
337 GiB). Music takes 31 s, 5.1 min and 53 min at 1B (117.8M pages, 445 GiB). A whole-tree
client (music player) of a 100M-node library downloads 34–44 GiB. The walk is
embarrassingly parallel by subtree, so a native client would be I/O bound.
