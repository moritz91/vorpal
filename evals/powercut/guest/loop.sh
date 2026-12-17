#!/bin/bash
# loop.sh setup | work FROM | verify ACKED : endless edit, index, warm on /data until the machine is killed.
. /pc/lib.sh; mkdir -p /ref /run/pc /data; mountpoint -q /ref || mount -t tmpfs -o size=2G tmpfs /ref; mkdir -p /ref/home
edit() { f=$(ls /pc/src | sed -n "$(( $1 % $(ls /pc/src | wc -l) + 1 ))p"); printf '\npub fn pc_marker_n%d() -> u32 { %d }\n' $1 $1 >> /data/src/$f; touch -d @$((1700000000 + $1)) /data/src/$f; }
fresh() { rm -rf /data/src; cp -r /pc/src /data/src; find /data/src -exec touch -d @1700000000 {} +; for j in $(seq 1 $1); do edit $j; done; }
case $1 in
setup) mkfs.ext4 -q -F /dev/vdb; mount -o $OPTS /dev/vdb /data; fresh 0; v index /data/src --out /data/out >/dev/null 2>&1; sync;;
work) k=$2; sysctl -qw vm.dirty_writeback_centisecs=0 vm.dirty_expire_centisecs=8640000; while :; do k=$((k+1)); edit $k; sync /data/src/*; sync -f /data/src >/dev/null 2>&1 || sync
    v index /data/src --out /data/out > /run/pc/o 2>&1 || { echo "ACK:FAILED" > /dev/ttyS0; exit 1; }; echo "ACK:$k" > /dev/ttyS0; v __warm-ann /data/out >/dev/null 2>&1; done;;
verify) mountpoint -q /data || mount -o $OPTS /dev/vdb /data || { echo "BAD mount"; exit 1; }
  a=$2; n=$(grep -rhoE 'pc_marker_n[0-9]+' /data/src | grep -oE '[0-9]+' | sort -n | tail -n 1); n=${n:-0}
  [ $n = $a ] || [ $n = $((a+1)) ] || { echo "BAD harness: sources at $n, acknowledged $a"; exit 1; }
  for s in $a $n; do [ -e /ref/$s.warmed ] || unshare -m bash -c ". /pc/lib.sh; $(declare -f edit fresh); mount -t tmpfs tmpfs /data; fresh $s; v index /data/src --out /data/out >/dev/null 2>&1; g=\$(gen /data/out); echo \$g > /ref/$s.gen; hashes /data/out/gen/\$g > /ref/$s.built; v __warm-ann /data/out; hashes /data/out/gen/\$g > /ref/$s.warmed"; done
  LOOP=1 /pc/check.sh /data/out $a $n; echo "STATE $n"; sync;;
esac
