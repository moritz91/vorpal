#!/bin/bash
# What an undisturbed, from-nothing build gives for each state: /ref/N.gen, N.built, N.warmed.
. /pc/lib.sh; mount -t tmpfs tmpfs /data
for n in 0 1 2 3; do state $n; rm -rf /data/out; v index /data/src --out /data/out >/dev/null 2>&1 || exit 1
  g=$(gen /data/out); echo $g > /ref/$n.gen; hashes /data/out/gen/$g > /ref/$n.built; v __warm-ann /data/out || exit 1; hashes /data/out/gen/$g > /ref/$n.warmed; done
