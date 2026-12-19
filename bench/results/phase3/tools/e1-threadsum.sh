#!/data/data/com.termux/files/usr/bin/bash
# Summarize E1 thread-sample files: per tid states, wchan counts, tick deltas.
set -u
for f in "$@"; do
  echo "===== $f"
  awk '
    /^== sample/ { s++; next }
    /^tid=/ {
      tid=""; state=""; ut=""; st=""; wchan=""
      for (i=1;i<=NF;i++) {
        if ($i ~ /^tid=/)   { split($i,a,"="); tid=a[2] }
        if ($i ~ /^state=/) { split($i,a,"="); state=a[2] }
        if ($i ~ /^utime=/) { split($i,a,"="); ut=a[2] }
        if ($i ~ /^stime=/) { split($i,a,"="); st=a[2] }
        if ($i ~ /^wchan=/) { split($i,a,"="); wchan=a[2] }
      }
      key=tid
      if (!(key in first_ut)) { first_ut[key]=ut; first_st[key]=st; order[++n]=key }
      last_ut[key]=ut; last_st[key]=st
      states[key]=states[key] state ","; wch[key]=wch[key] wchan ","
    }
    END {
      printf "  samples=%d tids=%d\n", s, n
      for (i=1;i<=n;i++) {
        k=order[i]
        printf "  tid=%s ticks=%d states=%s wchan=%s\n", k, (last_ut[k]+last_st[k])-(first_ut[k]+first_st[k]), states[k], wch[k]
      }
    }' "$f"
done
