#!/usr/bin/env bash
# Linux reproducible fresh-process benchmark runner for tokito-schematic.
#
# Usage:
#   scripts/benchmark.sh [repetitions] > docs/scale-samples.jsonl
#
# Environment variables:
#   BENCH_SHEETS      Space-separated positive sheet counts (default: "1 10 100",
#                     corresponding to 40, 400, and 4,000 symbols).
#   BENCH_PIN_CPU     Optional logical CPU id to pin each run with `taskset -c`.
#   CARGO_TARGET_DIR  Cargo target directory (default: target).
set -euo pipefail
cd "$(dirname "$0")/.."

runs=${1-5}
if (( $# > 1 )) || [[ ! $runs =~ ^[1-9][0-9]*$ ]]; then
    echo "usage: $0 [positive repetition count]" >&2
    exit 2
fi

if [[ ! -r /proc/self/status ]]; then
    echo "error: Peak RSS requires Linux /proc/self/status" >&2
    exit 1
fi

read -r -a sheet_counts <<< "${BENCH_SHEETS:-1 10 100}"
if (( ${#sheet_counts[@]} == 0 )); then
    echo "error: BENCH_SHEETS must contain at least one positive integer" >&2
    exit 2
fi
for sheets in "${sheet_counts[@]}"; do
    if [[ ! $sheets =~ ^[1-9][0-9]*$ ]]; then
        echo "error: invalid sheet count in BENCH_SHEETS: '$sheets'" >&2
        exit 2
    fi
done

run_prefix=()
if [[ -n ${BENCH_PIN_CPU-} ]]; then
    if [[ ! $BENCH_PIN_CPU =~ ^[0-9]+$ ]]; then
        echo "error: BENCH_PIN_CPU must be a non-negative CPU index" >&2
        exit 2
    fi
    if ! command -v taskset >/dev/null 2>&1; then
        echo "error: BENCH_PIN_CPU requested but 'taskset' is not installed" >&2
        exit 1
    fi
    run_prefix=(taskset -c "$BENCH_PIN_CPU")
fi

target=${CARGO_TARGET_DIR:-target}
cargo build --locked --release --example scale --target-dir "$target" >&2
bin="$target/release/examples/scale"

for ((run = 1; run <= runs; run++)); do
    for sheets in "${sheet_counts[@]}"; do
        "${run_prefix[@]}" "$bin" "$sheets" "$run"
    done
done
