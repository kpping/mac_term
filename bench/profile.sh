#!/bin/bash
# Sample a terminal's own process(es) while a workload runs elsewhere.
#   bash bench/profile.sh <label> <seconds> <pid> [pid...]
# Reports CPU seconds consumed, peak memory footprint, and (with sudo) energy impact.
#   mterm:  bash bench/profile.sh mterm 60 $(pgrep -f target/release/mterm)
#   iTerm2: bash bench/profile.sh iterm2 60 $(ps -axo pid,comm | awk '/iTerm.app\/Contents\/MacOS\/iTerm2$/{print $1}')
# Add the iTermServer pid as well if you want to include it.
set -u
label=$1; secs=$2; shift 2; pids=("$@")
[ ${#pids[@]} -eq 0 ] && { echo "no pids given"; exit 1; }
cpu_secs() { # total cputime of pids, in seconds
  ps -o cputime= -p "$(IFS=,; echo "${pids[*]}")" | awk '{n=split($1,a,":"); t=0; for(i=1;i<=n;i++) t=t*60+a[i]; s+=t} END{printf "%.2f", s}'
}
foot_mb() { # summed memory footprint of pids, MB
  local t=0 m p
  for p in "${pids[@]}"; do
    m=$(footprint "$p" 2>/dev/null | awk '/Footprint:/{for(i=1;i<=NF;i++) if($i=="Footprint:"){v=$(i+1); u=$(i+2)}; if(u~/KB/)v/=1024; if(u~/GB/)v*=1024; printf "%.1f", v; exit}')
    t=$(echo "${m:-0} + $t" | bc)
  done
  echo "$t"
}

echo "[$label] sampling ${secs}s, pids: ${pids[*]}"
c0=$(cpu_secs); peak=0; peakcpu=0; prev=$c0; end=$((SECONDS + secs)); n=0
pm="/tmp/powermetrics-$label.txt"
have_sudo=0
if sudo -n true 2>/dev/null; then
  have_sudo=1
  sudo rm -f "$pm"   # never report a stale file from an earlier run
  sudo powermetrics --samplers tasks,cpu_power --show-process-energy -i 1000 -n "$secs" > "/tmp/powermetrics-$label.txt" 2>&1 &
fi
while [ $SECONDS -lt $end ]; do
  sleep 1; n=$((n+1))
  c=$(cpu_secs); d=$(echo "$c - $prev" | bc); prev=$c
  [ "$(echo "$d > $peakcpu" | bc)" = 1 ] && peakcpu=$d
  if [ $((n % 3)) -eq 0 ]; then f=$(foot_mb); [ "$(echo "$f > $peak" | bc)" = 1 ] && peak=$f; fi
done
wait 2>/dev/null
c1=$(cpu_secs)
echo "[$label] CPU time used:        $(echo "$c1 - $c0" | bc) s over ${secs}s"
echo "[$label] busiest second:       ${peakcpu} CPU-s/s (100% = 1.0)"
echo "[$label] peak memory footprint: ${peak} MB"
if [ "$have_sudo" = 1 ]; then echo "[$label] energy detail: $pm"; else echo "[$label] no energy data: run 'sudo -v' first (sudo must not need a password)"; fi

true
