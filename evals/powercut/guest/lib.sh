export VORPAL_HOME=/ref/home
v() { LD_LIBRARY_PATH=/pc/lib /pc/vorpal "$@"; }
OPTS=noauto_da_alloc,data=writeback,commit=600
# The source tree at state $1, made from state $1-1 in /data/src (durably: what is tested is the index).
state() { case $1 in
  0) rm -rf /data/src; cp -r /pc/src /data/src; find /data/src -exec touch -d @1700000000 {} +;;
  1) printf '\n/// The first edit.\npub fn pc_marker_one() -> u32 { 1 }\n' >> /data/src/resolver.rs; touch -d @1700000100 /data/src/resolver.rs;;
  2) rm /data/src/scc.rs; mv /data/src/model.rs /data/src/model_moved.rs; printf '/// Added.\npub fn pc_marker_two() -> u32 { pc_marker_one() }\n' > /data/src/added.rs; touch -d @1700000200 /data/src/added.rs;;
  3) printf '\npub fn pc_marker_three() -> u32 { pc_marker_two() }\n' >> /data/src/identity.rs; touch -d @1700000300 /data/src/identity.rs;;
esac; }
marker() { [ -z "$LOOP" ] || { [ $1 = 0 ] && echo from_confidence || echo pc_marker_n$1; return; }; case $1 in 0) echo from_confidence;; 1) echo pc_marker_one;; 2) echo pc_marker_two;; 3) echo pc_marker_three;; esac; }
gen() { sed 's#^gen/##' "$1/CURRENT" 2>/dev/null; }
# Every file of a generation with its hash; lock files left out.
hashes() { (cd "$1" && find . -type f ! -name '*.lock' -print0 | sort -z | xargs -0 sha256sum); }
