#!/data/data/com.termux/files/usr/bin/bash
# Sample the UML kernel thread group: comm, state, wchan, utime/stime per task.
# usage: sample.sh <pid> <n> <interval>   (writes to stdout)
set -u
pid=$1 n=${2:-5} iv=${3:-1}
for i in $(seq 1 "$n"); do
  echo "== sample $i $(date +%s.%N)"
  echo "-- aggregate /proc/$pid/stat: $(cat /proc/$pid/stat 2>/dev/null | awk '{print "state="$3" utime="$14" stime="$15" threads="$20}')"
  echo "-- mem_available_kb: $(awk '$1=="MemAvailable:"{print $2}' /proc/meminfo)"
  for t in /proc/$pid/task/*; do
    [ -d "$t" ] || continue
    tid=${t##*/}
    comm=$(cat "$t/comm" 2>/dev/null || echo '?')
    st=$(awk '{print "state="$3" utime="$14" stime="$15}' "$t/stat" 2>/dev/null || echo 'stat-unreadable')
    wch=$(cat "$t/wchan" 2>/dev/null || echo 'unreadable')
    echo "tid=$tid comm=$comm $st wchan=$wch"
  done
  [ "$i" -lt "$n" ] && sleep "$iv"
done
