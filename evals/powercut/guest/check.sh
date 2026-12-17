#!/bin/bash
# check.sh OUT ACKED NEXT: /data is a disk as a power cut left it. ACKED: the last state whose index
# command had returned (- for none); NEXT: the state being indexed. Prints OK or BAD and why.
. /pc/lib.sh; out=$1; acked=$2; next=$3; bad() { echo "BAD $*"; exit 1; }
if [ ! -e $out/CURRENT ]; then [ $acked = - ] || bad "acknowledged index of state $acked is gone"; at=none
else g=$(gen $out); at=
  [ $out != /data/copy ] || seeded=2
  for n in $acked $seeded $next; do [ $n != - ] && [ "$g" = "$(cat /ref/$n.gen)" ] && at=$n; done
  [ -n "$at" ] || bad "CURRENT names '$g', neither state $acked nor $next"
  [ -d $out/gen/$g ] || bad "CURRENT names $g, which is not there"
  hashes $out/gen/$g > /run/pc/now; while read -r h f; do grep -qF "$h  $f" /run/pc/now || { echo "$f" ; }; done < /ref/$at.built > /run/pc/wrong
  [ -s /run/pc/wrong ] && bad "generation of state $at damaged: $(wc -l < /run/pc/wrong) files, first $(head -n 1 /run/pc/wrong)"
  # Asked as it is, before anything repairs it: the right definition, whatever the search files are.
  m=$(marker $at); r=$(timeout 60 bash -c '. /pc/lib.sh; v search "$0" --index "$1"' $m $out 2>&1) || bad "search fails on state $at: $(echo "$r" | tail -n 1 | cut -c1-150)"
  grep -q "$m" <<< "$r" || bad "search on state $at misses $m: $(echo "$r" | head -n 1 | cut -c1-150)"
fi
# The next run goes on from it and ends at exactly an undisturbed index.
r=$(v index /data/src --out $out 2>&1) || bad "next index fails (was at $at): $(echo "$r" | tail -n 1 | cut -c1-150)"
[ "$(gen $out)" = "$(cat /ref/$next.gen)" ] || bad "next index ends at another generation (was at $at)"
# A search on stale search files repairs them in the background: let that one finish, then repair
# what is left (a second repair gives way while one is running).
L=$out/gen/$(gen $out)/ann.build.lock; sleep .1; [ ! -e $L ] || flock -w 60 $L true
r=$(v __warm-ann $out 2>&1) || bad "warm fails: $(echo "$r" | tail -n 1 | cut -c1-150)"
# ann.calib is a speed measured on the machine, checksummed, and may differ between two builds.
hashes $out/gen/$(gen $out) > /run/pc/now; d=$(diff <(grep -v ann.calib /ref/$next.warmed) <(grep -v ann.calib /run/pc/now) | grep '^[<>]' | awk '{print $1$3}' | sort -u | head -n 4 | tr '\n' ' ')
[ -z "$d" ] || bad "after the next run (was at $at) files differ: $d"
echo "OK at=$at"
