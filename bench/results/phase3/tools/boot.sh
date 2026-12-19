#!/data/data/com.termux/files/usr/bin/bash
# Boot one leg: stop, set cpus, mem gate, start, verify nproc + smp line,
# deploy the benchmark binary and verify its sha256.
# usage: boot.sh <LEG> <NCPUS>
set -u
LEG=${1:?usage: boot.sh <LEG> <NCPUS>}
N=${2:?usage: boot.sh <LEG> <NCPUS>}
ROOT=/data/data/com.termux/files/home/uml4t
OUT=$ROOT/bench/results/phase3
cd "$ROOT" || exit 1
export PATH="$ROOT/rust/target/debug:$PATH"
export SSH_ASKPASS="$PREFIX/tmp/askpass.sh" SSH_ASKPASS_REQUIRE=force DISPLAY=:0
SSH='ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o PreferredAuthentications=password -o PubkeyAuthentication=no -p 2222 root@127.0.0.1'

uml4t stop umm >/dev/null 2>&1
uml4t config set umm resources.cpus "$N" >/dev/null || { echo "config set failed" >&2; exit 1; }
mem=$(awk '$1=="MemAvailable:"{print $2}' /proc/meminfo)
if [ "$mem" -lt 1200000 ]; then
  echo "REFUSING boot $LEG: MemAvailable $mem kB < 1200000 kB" >&2
  exit 1
fi
echo "mem_available_before_boot_kb=$mem"
uml4t start umm > "$OUT/$LEG-boot.log" 2>&1 || { echo "start failed" >&2; tail -5 "$OUT/$LEG-boot.log" >&2; exit 1; }

smp=$(grep -a "smp: Brought up" "$HOME/.uml4t/instances/umm/console.log" | tail -1)
nproc=$($SSH 'nproc' </dev/null 2>/dev/null)
echo "$SSH 'cat > /root/bench && chmod +x /root/bench'" 
$SSH 'cat > /root/bench && chmod +x /root/bench' < bench/bin/bench || { echo "deploy failed" >&2; exit 1; }
guest_sha=$($SSH 'sha256sum /root/bench' </dev/null | awk '{print $1}')
host_sha=$(sha256sum bench/bin/bench | awk '{print $1}')
{
  echo "leg=$LEG ncpus=$N"
  echo "smp_line=$smp"
  echo "guest_nproc=$nproc"
  echo "host_bin_sha256=$host_sha"
  echo "guest_bin_sha256=$guest_sha"
  echo "mem_available_after_boot_kb=$(awk '$1=="MemAvailable:"{print $2}' /proc/meminfo)"
} | tee "$OUT/$LEG-boot.txt"
[ "$guest_sha" = "$host_sha" ] || { echo "SHA MISMATCH" >&2; exit 1; }
