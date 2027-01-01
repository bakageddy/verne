# M0 spike results

Machine: Ryzen 7 8840HS (8 cores / 16 threads), 27 GB RAM, NVMe, Ubuntu on Wayland (niri).
Sample dump: 2.69 GB, 46,235,720 objects, 25,425 classes, 2,467 heap segments.
MAT 1.17 opens the same dump in 70.2 s.

Every number below was measured while other builds were running on the machine (load average
12 to 19), so quiet-machine numbers should be better. Numbers marked "worker" were reported by
the engineer who built the spike and not re-run by the architect.

## (c) Parser, scan and pass 1

Code: `crates/verne-hprof`, `crates/verne-index/src/{scan,pass1}.rs`, `verne debug scan`.

| Stage | Time, 16 threads | Notes |
|---|---|---|
| Scan (top-level records, strings, class table, segment list) | 0.11 s | Reads 44 MB of the 2.69 GB; segment bodies are skipped. |
| Pass 1 (walk every sub-record in every segment) | 0.44 s | About 6 GB/s of segment data. |

- Object count: 37,180,422 instances + 6,510,448 object arrays + 2,519,425 primitive arrays +
  25,425 classes = 46,235,720. MAT logs 46,235,721; the difference of one is believed to be MAT's
  synthetic system class loader object (not yet confirmed on this dump).
- Addresses: 8-byte aligned, span 1,763 MiB, 1,533 of about 1,764 one-mebibyte chunks in use.
  Leaving class objects aside, addresses ascend strictly across the whole file, so the address
  index needs no sort and no permutation on HotSpot dumps.
- One thread (worker, under load): 3 to 4 s for pass 1, about half of it in the kernel copying
  from the page cache.

Verdict: parsing is not the bottleneck. The graph stages are.

## (a) GPUI + gpui-kit: 46M-row table and tree-table

Code: `spikes/gpui-table/` (own workspace). Versions: gpui-kit 1.2.0, gpui 0.3.0, wgpu 31.0.1.

Verdict: **viable, with our own row-index scrolling widget**. The stock `DataTable`,
`uniform_list` and `Tree` are not usable at this size.

| Question | Result |
|---|---|
| Stock table at 46M rows (worker) | Scroll offset is an `f32`: near the end it moves in steps of 64 to 128 px, wheel input of 20 px moves nothing, rows cannot be addressed one by one. |
| Row-index widget, correctness | 26 of 26 checks pass; 0 layout errors in 395 checked frames; the sweep reaches row 46,235,720. |
| Frame CPU time (render start to paint end) | p50 2.1 ms, p99 4.7 ms, at load average 17 to 19. |
| Frame interval | p50 16.65 ms, p99 17.75 ms (60 Hz held). |
| Time to first frame | 250 ms. |
| Memory | 131 MB idle, 133 MB after the run. |
| Tree-table, expand a node with 1,000,000 children (worker) | 2 to 3 microseconds with the lazy model; the stock tree needs 77 ms per expand. |
| Slow data source, 50 ms per page (worker) | Placeholders shown, frame interval unchanged, stale pages dropped. |
| Release binary (worker, on 1.99.1 with patches) | 52.8 MB, 38.0 MB stripped. |

Issues that need a decision or a note:

1. **Toolchain (resolved).** gpui 0.3.0 needs Rust 1.100 (undeclared upstream) and does not
   build on 1.99.1. The repo now pins 1.100.0; the spike was rebuilt on it without patches
   (clean release build 150 s) and its benchmark passes.
2. **GPU environment on this machine.** The shell exports `VK_ICD_FILENAMES` pointing at Nix Mesa
   drivers that the system Vulkan loader rejects. GPUI then hangs with no window and no error.
   Workaround: `VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/radeon_icd.json`. The app should detect a
   missing GPU adapter and say so.
3. **Tree API.** The dominator tree view wants `child_count(node)` and `child(node, i)`. With
   dominator-preorder ids the i-th child costs a walk over its earlier siblings, so the engine
   should cache the child list of each expanded node (or persist child lists for large nodes).

Run it:

```
cd spikes/gpui-table
export VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/radeon_icd.json
./target/release/gpui-table-spike --demo     # tabs: histogram, dominator tree, stock table
./target/release/gpui-table-spike --bench    # about 8 s, JSON on stdout
```

## (b) DataFusion

Code: `spikes/datafusion/` (own workspace). Versions: datafusion 56.1.0, arrow 60.3.0,
tokio 1.55.1. Synthetic data at real scale: 46,235,721 objects, 145 million edges, 27,000 classes,
memory-mapped column files, ids in dominator-tree preorder.

Verdict: **a good fit for speed and memory; the cost is binary size and build time.**

Query times re-run by the architect (median of 3, 16 partitions, warm cache, load average 4.5):

| Query | Time | Peak anonymous memory |
|---|---|---|
| `GROUP BY class_id` over all objects, top 20 | 101 ms | 42 MB |
| `count(*) WHERE class_id = <common class>` | 11.5 ms | 9 MB |
| `SELECT * WHERE id BETWEEN a AND a + 1000` | 0.17 ms | 6 MB |
| Class histogram of `dominated(<object retaining 11.1M objects>)` | 72 ms | 81 MB |
| Worst case: `refs JOIN objects` filtered by a common class (145M probe rows) | 351 ms | 242 MB |
| Trivial query, in process | 0.24 ms | 6 MB |

Reported by the worker, not re-run:

| Question | Result |
|---|---|
| One-shot CLI call, process start to result | 8.9 ms for a trivial query, 118 ms for the full histogram. |
| `ORDER BY` over all 46M rows under a 256 MB pool | Completes in 2.1 s with 8 partitions (1.2 GB spilled, peak anonymous 255 MB). Fails with 16 partitions at the default sort reservation. The pool is not a hard cap. |
| Zero-copy Arrow buffers over the mapping | Fastest. Use one buffer per batch; slicing one whole-column buffer breaks DataFusion's memory accounting. |
| Join pushdown | Accepting the hash join's dynamic filter in the scan turned a 28 to 70 ms lookup join into 1.7 ms. |
| Await from a non-tokio executor | Works (`pollster`, `futures::executor`). |
| Cancellation by dropping the future | Works, but CPU-bound stages run on for about a second. A cooperative scan stream should shorten this (not measured). |
| Release binary, minimal features (`sql` only) | 171 MB, 123 MB stripped. Clean build 296 s under load. Size-optimised profiles not tried. |
| `wasm32-wasip1` | Builds (with a C flag workaround for zstd) and runs under Node: 29 MB `.wasm`. |
| `wasm32-unknown-unknown` | Builds (29 MB, 6.3 MB gzipped) but does not run without wasm-bindgen JS glue for time and randomness. Browser execution not verified. |

Notes for `verne-sql`:

1. Use about 8 scan partitions (the physical core count) and 8,192-row batches.
2. One leaf `ExecutionPlan` holding an id range, an optional class, a projection and a limit;
   report exact pushdown for `id` ranges and `class_id` equality; resolve `refs.src_id` filters
   to a CSR slice.
3. Store per-class counts in the index so the planner has statistics.
4. The 123 MB stripped binary is the price of full SQL. It affects download size, not query
   speed or memory. A size-optimised profile should be measured before packaging.
