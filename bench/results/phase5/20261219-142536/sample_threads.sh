#!/bin/bash
# Sample /proc/<pid>/task/*/stat for the UML kernel process: comm, state,
# utime/stime, wchan (if readable). Default 5 samples, 1 s apart.
pid=$1
out=$2
n=${3:-5}
{
  for i in $(seq 1 "$n"); do
    echo "== sample $i $(date +%H:%M:%S.%N)"
    for t in /proc/$pid/task/*; do
      [ -r "$t/stat" ] || continue
      tid=${t##*/}
      line=$(cat "$t/stat" 2>/dev/null) || continue
      comm=${line#*(}; comm=${comm%%)*}
      rest=${line##*) }
      set -- $rest
      wchan=$(cat "$t/wchan" 2>/dev/null) || wchan=UNAVAILABLE
      echo "tid=$tid comm=$comm state=$1 utime=${12} stime=${13} wchan=$wchan"
    done
    [ "$i" -lt "$n" ] && sleep 1
  done
} > "$out"
