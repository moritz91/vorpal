#!/bin/bash
# The workload: every phase with a power cut at each of its sync and rename points. EVERY=n: at every n-th sync
# (every rename stays). CONTROL=1: no sync reaches the disk; CONTROL=2: only those of directories and CURRENT.
# Both controls must show damage.
set -e; . /pc/lib.sh; mkdir -p /run/pc /ref /data; modprobe dm_snapshot; modprobe loop
mountpoint -q /ref || mount -t tmpfs -o size=1500M tmpfs /ref; mount -t tmpfs -o size=2500M tmpfs /run/pc; mkdir -p /ref/home; : > /run/pc/log
# Nothing is written to disk but by a sync: checks take time, and the kernel would write what Vorpal didn't.
sysctl -qw vm.dirty_writeback_centisecs=0 vm.dirty_expire_centisecs=8640000 vm.dirty_background_ratio=60 vm.dirty_ratio=80
unshare -m /pc/ref.sh; wc -l /ref/*.warmed | tail -n 1
S=$(blockdev --getsz /dev/vdb); mkfs.ext4 -q -F /dev/vdb
dmsetup create base --table "0 $S linear /dev/vdb 0"; dmsetup create data --table "0 $S snapshot-origin /dev/mapper/base"; mount -o $OPTS /dev/mapper/data /data
t() { echo "PHASE=$1 OUT=$2 ACKED=$3 NEXT=$4" > /run/pc/now.env; shift 4
  ( [ -z "$CONTROL" ] || export PC_NOSYNC=$CONTROL; export LD_LIBRARY_PATH=/pc/lib LD_PRELOAD=/pc/shim.so PC_HOOK=/pc/hook.sh PC_EVERY=${EVERY:-1}; exec /pc/vorpal "$@" ) > /run/pc/out.txt 2>&1 || { echo "workload failed: $*"; tail -n 3 /run/pc/out.txt; }; }
state 0; find /data/src -type f -exec sync {} +; sync /data/src /data; t first-index /data/out - 0 index /data/src --out /data/out; t first-warm /data/out 0 0 __warm-ann /data/out
state 1; sync /data/src/resolver.rs; t edit-index /data/out 0 1 index /data/src --out /data/out; t edit-warm /data/out 1 1 __warm-ann /data/out
state 2; find /data/src -type f -exec sync {} +; sync /data/src; t files-index /data/out 1 2 index /data/src --out /data/out; t files-warm /data/out 2 2 __warm-ann /data/out
state 3; sync /data/src/identity.rs; t seeded-copy /data/copy - 3 index /data/src --out /data/copy --seed-from /data/out --revision r2 --workspace w
awk '{print $1, ($0 ~ /\| OK/ ? "ok" : ($0 ~ /HARNESS/ ? "harness" : "BAD"))}' /run/pc/log | sort | uniq -c
grep -v "| OK" /run/pc/log | sed 's/[0-9a-f]\{32\}/GEN/g' | awk -F'|' '{print $2}' | sort | uniq -c | sort -rn | head -n 20
