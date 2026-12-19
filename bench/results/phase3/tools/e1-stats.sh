#!/data/data/com.termux/files/usr/bin/bash
# Compute medians/min/max for E1 wall times (ns) and tree ticks.
set -u
stat() { # label divisor values...
  local label=$1 div=$2; shift 2
  printf '%s\t' "$label"
  printf '%s\n' "$@" | awk -v div="$div" '
    {v[NR]=$1}
    END {
      n=NR; asort(v)
      med=(n%2)? v[(n+1)/2] : (v[n/2]+v[n/2+1])/2
      printf "n=%d median=%.4f min=%.4f max=%.4f", n, med/div, v[1]/div, v[n]/div
    }'
  echo
}
echo "== wall seconds"
stat "N4 e1b A" 1e9 2064897280 2133668352 1798013440 1478775808 1443828224
stat "N4 e1b B" 1e9 7338155264 7027955968 5958212864 5934056448 6438551296
stat "N4 e1  A" 1e9 1732940288 1945654528 1935216896 1926591744 1938284032
stat "N4 e1  B" 1e9 6778762240 7475500288 7282851072 7382298112 7405647104
stat "N4 all A" 1e9 2064897280 2133668352 1798013440 1478775808 1443828224 1732940288 1945654528 1935216896 1926591744 1938284032
stat "N4 all B" 1e9 7338155264 7027955968 5958212864 5934056448 6438551296 6778762240 7475500288 7282851072 7382298112 7405647104
stat "N1 A" 1e9 7679500800 7987751168 8085762304 8152935168 7979613696
stat "N1 B" 1e9 5264771840 5275418624 5202001920 5203334400 5507311616
echo "== host tree ticks (100 Hz, so /100 = seconds)"
stat "N4 e1b A" 1 690 814 684 551 536
stat "N4 e1b B" 1 1970 1877 1715 1461 1785
stat "N1 A" 1 767 794 810 820 796
stat "N1 B" 1 535 537 530 529 555
echo "== host main-only ticks (100 Hz)"
stat "N4 e1b A" 1 25 27 39 38 26
stat "N4 e1b B" 1 1285 1217 1144 945 1182
stat "N1 A" 1 31 31 35 45 43
stat "N1 B" 1 36 37 33 31 36
