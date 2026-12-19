#!/bin/bash
# Sum CPU ticks of the UML process tree:
#  - utime+stime over every thread in /proc/<pid>/task/*/stat
#  - cutime+cstime (reaped children) once, from the thread-group leader /proc/<pid>/stat
# clock ticks are USER_HZ (100 Hz on this device).
pid=$1
sum=0
nthreads=0
for f in /proc/$pid/task/*/stat; do
  [ -r "$f" ] || continue
  line=$(cat "$f" 2>/dev/null) || continue
  rest=${line##*) }
  set -- $rest
  sum=$((sum + ${12:-0} + ${13:-0}))
  nthreads=$((nthreads + 1))
done
child=0
if [ -r /proc/$pid/stat ]; then
  line=$(cat /proc/$pid/stat)
  rest=${line##*) }
  set -- $rest
  child=$(( ${14:-0} + ${15:-0} ))
fi
echo "thread_ticks=$sum child_ticks=$child total=$((sum + child)) threads=$nthreads"
