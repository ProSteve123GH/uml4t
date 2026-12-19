#!/data/data/com.termux/files/usr/bin/bash
# Summarize phase3 legs: per-case median/min/max for A1, B, A2 + targeted cases.
set -u
cd /data/data/com.termux/files/home/uml4t/bench/results/phase3

summ() { # <label> <file> [wanted-case]
  awk -v L="$1" -v W="${3:-}" '
    $1=="CASE" { k=$2; if (W!="" && k!=W) next; v[k,++n[k]]=($4+0)/1e6 }
    END {
      for (k in n) {
        m=n[k]
        for (i=2;i<=m;i++){t=v[k,i];j=i-1;while(j>=1&&v[k,j]>t){v[k,j+1]=v[k,j];j--}v[k,j+1]=t}
        med=(m%2)?v[k,int((m+1)/2)]:(v[k,m/2]+v[k,m/2+1])/2
        printf "%s %-18s n=%d median=%10.3f min=%10.3f max=%10.3f\n", L, k, m, med, v[k,1], v[k,m]
      }
    }' "$2" | sort -k2,2
}

echo "## full compiled suite (3 reps)"
summ A1 compiled-guest-umm-A1-c3.txt
summ B  compiled-guest-umm-B-c3.txt
summ A2 compiled-guest-umm-A2-c3.txt
echo
echo "## targeted (5 reps): int_single, memcpy_bw"
summ A1 A1-targeted.txt
summ B  B-targeted.txt
summ A2 A2-targeted.txt
