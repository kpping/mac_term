#!/bin/bash
# Deterministic terminal workload. Run it INSIDE the terminal you are measuring (same window
# size, font and nothing else open in both terminals). It prints how long each phase took:
# a flood only finishes when the terminal has consumed the output, so wall time = throughput.
#   bash bench/workload.sh
set -u
now() { python3 -c 'import time; print(f"{time.time():.3f}")'; }
phase() { # name, command...
  local name="$1"; shift
  local t0 t1; t0=$(now); "$@"; t1=$(now)
  printf '\n>>> %-22s %6.2f s\n' "$name" "$(echo "$t1 - $t0" | bc)"
}

colored() { awk 'BEGIN{for(i=1;i<=60000;i++) printf "\033[%d;%dm line %d: the quick brown fox \033[0m\033[38;5;%dm jumps over\033[0m\n", (i%2),30+(i%8),i,i%256}'; }
unicode() { awk 'BEGIN{for(i=1;i<=30000;i++) printf "%d ที่นี่ไม่มีอะไรเลย 日本語のテキスト 中文文本 mixed English %d\n", i, i}'; }
scrolling() { yes 'scrolling line of ordinary text 0123456789 abcdefghijklmnopqrstuvwxyz' | head -n 150000; }

echo ">>> idle 8s (idle CPU/wakeups baseline)"; sleep 8
phase "plain flood (seq)"   seq 1 400000
phase "colored (SGR)"       colored
phase "Thai + CJK"          unicode
phase "scrolling (yes)"     scrolling
echo; echo ">>> idle 8s (back to idle: should drop to ~0)"; sleep 8
echo ">>> done"
