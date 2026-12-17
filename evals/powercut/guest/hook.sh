#!/bin/bash
# One power cut: what is on the disk now, frozen without flushing, checked in a mount of its own.
n=$1; what=$2; path=$3; . /run/pc/now.env
rm -f /run/pc/cow; truncate -s 1500M /run/pc/cow; L=$(losetup -f --show /run/pc/cow); S=$(blockdev --getsz /dev/mapper/base)
dmsetup suspend --noflush --nolockfs data && dmsetup create snap --table "0 $S snapshot /dev/mapper/base $L N 8" && dmsetup resume data || { echo "HARNESS freeze failed" >> /run/pc/log; exit 1; }
r=$(unshare -m bash -c ". /pc/lib.sh; mount -o \$OPTS /dev/mapper/snap /data 2>&1 || { echo 'HARNESS mount failed'; exit 9; }; /pc/check.sh $OUT $ACKED $NEXT" 2>&1 | tail -n 1)
for i in 1 2 3 4 5 6 7 8 9 10; do dmsetup remove snap 2>/dev/null && break; sleep .2; done; losetup -d $L; rm -f /run/pc/cow
echo "$PHASE $n $what ${path#/data/} | $r" >> /run/pc/log
