# Scale Benchmarks

Reproducible fresh-process benchmarks for the unified `tokito-schematic` library,
exercising placement (`tokito_schematic::layout`), document models and adapters
(`tokito_schematic::models`), and canonical orthogonal routing, validation, and
multi-sheet hierarchical connectivity (`tokito_schematic::core`).

## Running the benchmark

Run from the repository root on Linux. To reproduce these results, select the Rust 1.96.0
toolchain:

```sh
scripts/benchmark.sh 5 > docs/scale-samples.jsonl
```

By default `scripts/benchmark.sh` builds the release `scale` example once
(`cargo build --locked --release --example scale`) and runs **5** repetitions
across **1, 10, and 100 sheets** (**40, 400, and 4,000 symbols** — 1×, 10×, and
100× scale). Cargo build output is sent to stderr so stdout is pure JSONL.

Optional environment overrides:

- `BENCH_SHEETS="1 10 100"` — override the space-separated sheet counts.
- `BENCH_PIN_CPU=0` — pin every fresh process to one logical CPU with `taskset -c`.
- `CARGO_TARGET_DIR=target` — override the Cargo target directory.

Example pinned run:

```sh
BENCH_PIN_CPU=0 scripts/benchmark.sh 5 > docs/scale-samples.jsonl
```

## Generating the SVG chart and summary table

The chart generator uses only Bash, `jq`, and `awk` (no Python dependency):

```sh
mkdir -p docs/images
scripts/benchmark-chart.sh docs/scale-samples.jsonl > docs/images/benchmarks.svg
```

To print Markdown table rows of medians directly from the JSONL samples:

```sh
jq -sr '
  def med: sort | length as $n | if ($n % 2) == 1 then .[($n - 1) / 2] else (.[($n / 2) - 1] + .[$n / 2]) / 2 end;
  group_by(.symbols) | sort_by(.[0].symbols)[]
  | "| \(.[0].sheets) | \(.[0].symbols) | \(.[0].routed_nets) | \((map(.layout_wall_ns)|med)/1e6 * 100 | round / 100) | \((map(.route_wall_ns)|med)/1e6 * 100 | round / 100) | \((map(.connectivity_wall_ns)|med)/1e6 * 100 | round / 100) | \((map(.total_wall_ns)|med)/1e6 * 100 | round / 100) | \((map(.total_cpu_ns)|med)/1e6 * 100 | round / 100) | \((map(.peak_rss_kib)|med)/1024 * 10 | round / 10) |"
' docs/scale-samples.jsonl
```

## Workload

Each fresh process builds a deterministic multi-sheet mixed-signal schematic
using a fixed UUID sequence (no OS RNG):

- **40 symbols per sheet** arranged as 2 dual-branch 3-stage differential blocks
  (8 six-pin active ICs, 8 inter-stage series resistors, 16 signal-satellite
  bias/filter passives, and 8 local-rail decoupling capacitors; **112 pins** and
  **40 routed 2-pin nets** per sheet, plus 32 unified `GND` power-port pins).
- Every symbol starts stacked at the origin `(0, 0)` so placement performs real
  work from an unplaced netlist.
- When `sheets > 1`, adjacent sheets are chained via P4 `SheetSymbol` and
  `HierarchicalPort` bindings on `STAGE_BUS`, exercising cross-sheet net
  unification.

### Measured phases

1. **`layout`** (`layout_wall_ns`, `layout_cpu_ns`): runs
   `layout::layout_cleanup::arrange_generated_symbols` (Weave net-role
   classification, satellite extraction, star-expanded Sugiyama layering,
   crossing reduction, coordinate assignment, satellite attachment, rigid group
   relaxation) followed by `constrain_generated_symbols` against the A4 page
   and title-block keepout on every sheet.
2. **`route`** (`route_wall_ns`, `route_cpu_ns`): after importing the placed
   `models::SchematicDocument` via `models::core_from_v2`, builds a
   `core::SpatialIndex` obstacle BVH from symbol bodies on each sheet, runs
   obstacle-avoiding orthogonal A* (`core::route` + `core::normalize`) for all
   `40 * sheets` pin-to-pin connections, and commits every `WirePath` atomically
   through `core::execute(&mut doc, Command::Batch(..))`.
3. **`connectivity`** (`connectivity_wall_ns`, `connectivity_cpu_ns`): runs
   `check_resource_limits(ResourceLimits::PRODUCTION)`, full canonical
   `CoreDocument::validate`, multi-sheet `ConnectivitySnapshot::build`, and
   `models::v2_from_core` export.

## Methodology & metrics

- **Fresh process per `(run, sheets)`**: every repetition launches a new OS
  process per scale size so allocator caches and peak RSS (`VmHWM`) never leak
  between runs.
- **Wall time (`*_wall_ns`)**: monotonic `std::time::Instant` elapsed time for
  each phase and their sum (`total_wall_ns`).
- **CPU time (`*_cpu_ns`)**: Linux thread on-CPU runtime in nanoseconds from
  `/proc/self/schedstat` field 1 (`se.sum_exec_runtime`, flushed via
  `std::thread::yield_now()` outside the wall timer), with fallback to
  `/proc/self/stat` (`utime + stime`). The active source is emitted in
  `cpu_source`.
- **Peak RSS (`peak_rss_kib`)**: Linux `/proc/self/status` `VmHWM` captured
  immediately after the `connectivity` phase and before post-run verification
  allocations. It covers fixture creation, layout, routing, and connectivity
  for the whole process (not a per-phase allocation delta).

### Output verification

A JSONL sample is emitted only after all post-conditions pass:

- Every sheet moved during layout, every symbol sits on the 40-unit grid with
  finite coordinates, and `generated_layout_is_clear` returns `true` against
  other symbols, sheet margins, and the title-block keepout.
- Every routed polyline starts and ends on the exact anchor pins and consists
  only of non-zero orthogonal edges.
- `core::execute`, `CoreDocument::validate`, `core_from_v2`, and `v2_from_core`
  produce zero errors.
- `ConnectivitySnapshot` produces zero diagnostics, resolves all `112 * sheets`
  pins into exactly `40 * sheets + 1 + (sheets > 1)` nets, unifies all
  `32 * sheets` `GND` pins into one global `GND` net, and binds all `sheets - 1`
  hierarchical `STAGE_BUS` sheet-pin/port pairs.

## Recorded results

On 2026-12-30 we measured [revision 03e0bafa](https://github.com/TokitoAI/tokito-schematic/commit/03e0bafa967cfa43fdd86da0bd87d9e49719939e)
with Rust 1.96.0 on Linux 7.0.0-1021-gcp (four Intel Xeon 2.20 GHz vCPUs,
16 GiB RAM). The host was shared with other builds. Runs had no CPU affinity.
Each row shows the median of five [fresh processes](scale-samples.jsonl).
Phase medians can sum to a different value than the median total. Total time
excludes fixture construction, initial document import and final assertions.

| Sheets | Symbols | Routed nets | Placement (ms) | Route (ms) | Connectivity (ms) | Total wall (ms) | Total CPU (ms) | Peak RSS (MiB) |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 40 | 40 | 7.36 | 2.64 | 1.8 | 11.71 | 11.5 | 5.3 |
| 10 | 400 | 400 | 89.06 | 28.64 | 20.52 | 139.36 | 126.93 | 15.1 |
| 100 | 4000 | 4000 | 967.97 | 353.4 | 312.93 | 1655.4 | 1361.38 | 110.9 |

![Elapsed time, CPU time and peak resident memory at three sheet counts](images/benchmarks.svg)

The largest case placed 4,000 symbols across 100 sheets and validated 99
hierarchical bindings. Because the number of symbols per sheet stays fixed,
these results do not predict the cost of placing 4,000 symbols on one sheet.
