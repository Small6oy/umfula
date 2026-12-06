#!/bin/bash
# bench.sh: the same clients against umfula (container umfula-bench, :8597) and go2rtc
# (container umfula-bench-go2rtc, :8596) at the same time. Start both containers first.
# The client and report are tests/bench/bench.rs: cargo build --release --example bench (or set BENCH).
cd "$(dirname "$0")"
BENCH=${BENCH:-../../target/release/examples/bench}
[ -x "$BENCH" ] || { echo "no $BENCH: run cargo build --release --example bench"; exit 1; }
cg() { echo /sys/fs/cgroup/system.slice/docker-$(docker inspect -f "{{.Id}}" $1).scope; }
U=$(cg umfula-bench); G=$(cg umfula-bench-go2rtc)
cpu() { awk "/^usage_usec/{print \$2}" $1/cpu.stat; }
mem() { awk "{printf \"%.1f\", \$1/1048576}" $1/memory.current; }
anon() { awk "/^anon /{printf \"%.1f\", \$2/1048576}" $1/memory.stat; }
scenario() { # name stream clients secs
  local name=$1 stream=$2 n=$3 secs=$4
  local u0=$(cpu $U) g0=$(cpu $G) t0=$(date +%s.%N)
  for i in $(seq 1 $n); do
    "$BENCH" client rtsp://127.0.0.1:8597/$stream $secs > out/u-$name-$i.json 2>&1 &
    "$BENCH" client rtsp://127.0.0.1:8596/$stream $secs > out/g-$name-$i.json 2>&1 &
  done
  [ $n = 0 ] && sleep $secs
  sleep $((secs - 3)); local um=$(mem $U) gm=$(mem $G) ua=$(anon $U) ga=$(anon $G)
  wait
  local u1=$(cpu $U) g1=$(cpu $G) t1=$(date +%s.%N)
  "$BENCH" report "$name" "$n" $u0 $u1 $g0 $g1 $t0 $t1 $um $gm $ua $ga
}
mkdir -p out; rm -f out/*
sleep 20
scenario idle - 0 20
scenario main-1 entrance-cam 1 40; sleep 20
scenario main-8 entrance-cam 8 40; sleep 20
scenario main-32 entrance-cam 32 40; sleep 20
scenario sub-8 entrance-cam_sub 8 40; sleep 20
scenario idle-after - 0 20
echo "peak mem: umfula $(awk "{printf \"%.1f\", \$1/1048576}" $U/memory.peak) MiB, go2rtc $(awk "{printf \"%.1f\", \$1/1048576}" $G/memory.peak) MiB"
