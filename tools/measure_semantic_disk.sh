#!/usr/bin/env bash
set -euo pipefail

# Recorded at 05bfb83 on 2026-12-29: release build, Apple silicon, 32 cores,
# external USB SSD, APFS with 4 KiB blocks, 4096 dimensions.
#
# Sizes, measured as free space on a disk image
#
#   Rescue a file written by 0.17.7   300 of 300 rows reused, 0 embedded
#   Old checkpoint file               52,825 bytes a row
#   Binary checkpoint                 21,095 bytes a row
#
#                                        plan           peak
#   Publish 30,000 old rows       647,724,447    597,094,400
#   Publish 100,000 binary rows 2,120,105,702  1,958,768,640
#   Text index alone:
#     16 MiB of ordinary words    116,458,632      4,935,680
#     16 MiB of short unique ids  150,135,088    267,796,480  plan too low
#     24 MiB of short unique ids  216,806,448    328,740,864  plan too low
#
# Times, directly on the disk. Other builds kept the machine at a load average
# of 30 to 150, so the publication times are orders of magnitude.
#
#   Embed and checkpoint 1,500 passages, versions in turn, load about 30
#     0.17.7              594, 576, 597 passages/s
#     05bfb83             190, 193, 214 passages/s, about 3 ms more a passage
#   Write and flush one row file         3.0, 3.4 and 4.7 ms
#
#   Publish 30,000 old rows              24.9 s and 48.0 s
#   Publish 10,000 binary rows           9.2 s and 9.9 s
#     load the rows                      2.6 s and 2.4 s
#   Publish 100,000 binary rows          187.2 s and 267.8 s
#     load the rows                      62.0 s and 95.6 s
#     publish and delete them            124.5 s and 171.4 s
#
#   One small file per row   created/s (8 threads, no flush)   read, us/file
#     10,000                17,736 and  7,520                    53 and 38
#     20,000                12,561 and 11,300                    79 and 52
#     40,000                 7,554 and 12,671                    64 and 41
#     80,000                 3,499 and  7,851                   122 and 99
#   One longer run, `files DIR 100000 250000 500000 1000000`, 13 minutes:
#     100,000                7,119                              234
#     250,000                4,416                              259
#     500,000                2,409                              701
#     1,000,000              2,572                              291
#     All 1,000,000 listed and deleted at 4,680/s

usage() {
  cat >&2 <<'USAGE'
usage: tools/measure_semantic_disk.sh [--scratch DIR] [--release AICX] [--rows N]

Measure disk use and speed of `aicx index --semantic` with invented sessions
and a local embedder. macOS only: sizes are measured on disk images, times
directly in DIR. Allow about twenty minutes.
At most 6 GB is written below DIR, and it is removed again.

  --release AICX  also run an installed 0.17.7 for comparison
  --rows N        checkpoint rows of 4096 dimensions to publish (100000)
USAGE
  exit 2
}

scratch=${TMPDIR:-/tmp}
release=""
rows=100000
while [[ $# -gt 0 ]]; do
  [[ $# -ge 2 ]] || usage
  case "$1" in
    --scratch) scratch=$2 ;;
    --release) release=$2 ;;
    --rows) rows=$2 ;;
    *) usage ;;
  esac
  shift 2
done
[[ $rows =~ ^[1-9][0-9]*000$ && -d $scratch ]] || usage

cd "$(dirname "$0")/.."
cargo build --locked --release --bin aicx --example semantic_disk_measure
target=${CARGO_TARGET_DIR:-target}/release
[[ $target == /* ]] || target=$PWD/$target
scratch=$(cd "$scratch" && pwd -P)
export AICX_ALLOW_TMP=1
# Nothing here may reach a real session store, so HOME is the scratch directory.
measure() {
  HOME=$scratch AICX_HOME=$scratch TMPDIR=$scratch "$target/examples/semantic_disk_measure" "$@"
}

# Timings share one disk, so the measurements run one after another.
if [[ -n $release ]]; then
  measure release "$release" "$target/aicx"
  measure embed "$release" 1500
fi
measure embed "$target/aicx" 1500
measure text "$target/aicx" words 16
measure text "$target/aicx" ids 16
legacy_rows=$((rows * 3 / 10 / 1000 * 1000))
((legacy_rows > 0)) || legacy_rows=1000
for place in image disk; do
  measure legacy "$place" "$target/aicx" "$legacy_rows"
  measure binary "$place" "$target/aicx" "$rows"
  measure segments "$place" "$target/aicx" "$rows"
done
measure files "$scratch" 10000 20000 40000 80000
