# UML4T benchmark harness

Reproducible, dependency-free benchmark harness for comparing UML4T guest
performance against the host. It has two categories:

- a **shell suite** (`suite.sh`) that needs nothing but bash/coreutils, and
- a **compiled suite** (`compiled/bench.c`) built once as a static aarch64
  musl binary with Zig, so the exact same executable runs on the Termux host
  and in the guest.

```
bench/
  run.sh       # driver: host / guest / compiled-host / compiled-guest / compare
  suite.sh     # shell benchmark suite, shared verbatim by host and guest
  build.sh     # builds compiled/bench.c -> bin/bench (static musl, Zig)
  compiled/    # bench.c: C11/POSIX micro-benchmarks
  bin/         # build output (bin/bench, git-ignored)
  results/     # generated result files (host-<ts>.txt, guest-<inst>-<ts>.txt, ...)
```

## Requirements

Host (Termux): `bash`, GNU coreutils (`date` with `%N`, `dd`, `sha256sum`,
`seq`, `nproc`), `awk`, `tar`, `gzip`, `pgrep`.

Guest (Ubuntu 26.04 rootfs): `bash`, coreutils, `dd`, `sha256sum`, `taskset`,
`tar`, `gzip`, `awk`, `seq`, `date`. No compiler is needed in the guest -- the
shell suite is shell only and the compiled binary is cross-built on the host.

Building the compiled suite needs `zig` on the host only:

```
pkg install -y zig
```

## Usage

```
bench/run.sh host [reps]
bench/run.sh guest <instance> [reps]
bench/run.sh compiled-host [reps]
bench/run.sh compiled-guest <instance> [reps]
bench/run.sh compare <file-a> <file-b>
```

- `host` runs the shell suite locally and writes
  `bench/results/host-<timestamp>.txt`.
- `guest` assembles the **whole shell suite into one command** and runs it
  through a single `uml4t exec <instance> '<cmd>'` call (one exec per case
  would be far too slow), writing
  `bench/results/guest-<instance>-<timestamp>.txt`. The payload is
  base64-encoded onto **one line** (`printf '%s' <b64> | base64 -d | bash`)
  because the default exec runner is a line protocol that would execute only
  the first line of a multi-line script.
- `compiled-host` runs `bin/bench all` locally and writes
  `bench/results/compiled-host-<timestamp>.txt`.
- `compiled-guest` runs the binary already present in the guest at
  `$BENCH_GUEST_BIN` (default `/root/bench`) through the same single-command
  runner and writes
  `bench/results/compiled-guest-<instance>-<timestamp>.txt`.
- `compare` reads **any two CASE-format result files** (shell or compiled)
  and prints a table with medians, ratio, % overhead and spread.

`reps` defaults to 3.

Guest runs export the env prefix to the payload (`REPS`/`WORK` for the shell
suite, `REP`/`THREADS`/`BENCH_WORK` for the compiled binary), so the suite and
any child process it spawns see it.

### Environment overrides

| Variable | Default | Meaning |
|---|---|---|
| `GUEST_RUNNER` | `uml4t exec <instance>` | Command prefix used instead of the default. Split on whitespace (no shell quoting); the suite is appended as **one** argument. |
| `BENCH_MIN_MEM_KB` | `900000` | Minimum `MemAvailable` in kB required before a guest run. |
| `BENCH_HOST_WORK` | `$HOME/benchwork` | Host scratch directory (owned and deleted by the suite). |
| `BENCH_GUEST_WORK` | `/root/benchwork` | Guest scratch directory. |
| `BENCH_GUEST_BIN` | `/root/bench` | Compiled binary location inside the guest (`compiled-guest`). |
| `BENCH_THREADS` | `min(nproc, 8)` | `THREADS` passed to `int_multi`. |
| `MIX` | `cpu_sys` | Worker kinds for `thread_mix`: `cpu_cpu`, `cpu_sys` or `sys_sys`. |
| `BENCH_CASES` | `all` | Case filter for the compiled binary: comma- or space-separated names, or `all` (see the compiled suite section). |
| `BENCH_UML_PATTERN` | `linux-bionic` | `pgrep -f` pattern used to count running UML kernels. |
| `BENCH_TIMESTAMP` | now | Fixed timestamp for result file names. |

Guest runner examples:

```
bench/run.sh guest umm                       # uml4t exec umm '<suite>'
GUEST_RUNNER='ssh root@192.168.1.50' bench/run.sh guest umm
GUEST_RUNNER='uml4t exec umm bash -c' bench/run.sh guest umm   # if exec does not shell-interpret
```

## Suite

Each case runs once per repetition, timed with `date +%s%N` around the case
only (payload generation is untimed), and emits:

```
CASE <name> <rep> <value_ns>
```

| Case | What it does |
|---|---|
| `cpu_single` | 100000 iterations of a fixed integer loop in the shell |
| `cpu_multi` | `min(2, nproc)` parallel copies of that loop (`PAR`), wall time |
| `fork_exec` | 300 x `env true` |
| `syscalls` | create/stat/unlink 1000 small files (`: > f; [ -f f ]; rm -f f`) |
| `pipe_io` | `dd` 64 MiB through `cat > /dev/null` |
| `sha256_cpu` | `sha256sum` of a 64 MiB zero file generated once per run |
| `disk_write_sync` | 16 x 1 MiB `dd` with `conv=fsync` into one 16 MiB file |
| `disk_read` | `dd` that 16 MiB file back to `/dev/null` |
| `tar_gzip_cpu` | `tar cf -` a 128 x 64 KiB tree piped to `gzip -1 > /dev/null` |

`cpu_multi` deliberately uses at most 2 parallel copies so the 8-core host and
the 2-vCPU guest target exercise the same amount of parallelism.

## Compiled suite

A single static aarch64 **musl** binary is cross-built on the host with Zig and
then runs unchanged on both sides -- Termux/Android and the Ubuntu/glibc guest:

```
bash bench/build.sh          # -> bench/bin/bench
```

`build.sh` runs:

```
zig cc -target aarch64-linux-musl -O2 -Wall -Wextra -pthread -static \
        -o bench/bin/bench bench/compiled/bench.c
```

The Termux clang/gcc toolchain is deliberately **not** used: it targets Android
bionic and there is no static bionic libc, so a bionic binary would not run in
the guest. Zig's bundled musl libc makes the host and guest run the *same*
statically linked executable, which removes libc differences from the
comparison.

Run it:

```
bench/run.sh compiled-host 3
bench/run.sh compiled-guest umm 3
bench/run.sh compare bench/results/compiled-host-<ts>.txt \
                    bench/results/compiled-guest-umm-<ts>.txt
```

You can also run the binary directly: `bench/bin/bench list`,
`bench/bin/bench all`, `bench/bin/bench memcpy_bw`, with `REP=<n>`,
`THREADS=<n>` and `BENCH_WORK=<dir>` in the environment.

`BENCH_CASES` restricts which cases `all` runs: a comma- or space-separated
list of case names, with unset (or `all`) meaning every case. Unknown names
are rejected with the list of valid cases and a non-zero exit status, and the
suite's own case order is always preserved regardless of the order given:

```
BENCH_CASES=syscall_getpid,pipe_pingpong bench/bin/bench all
BENCH_CASES='int_single memcpy_bw' bench/run.sh compiled-host 1
```

`compiled-guest` forwards only `REP`, `THREADS` and `BENCH_WORK` into the
guest, so for a filtered guest run set `BENCH_CASES` in the guest command
itself (e.g. run `BENCH_CASES=... /root/bench all` in the guest).

Every rep emits one line per case, in the same `CASE` format as the shell
suite, plus metadata comments:

```
CASE <name> <rep> <value_ns>
# <name> bytes <n>          (bandwidth cases: derive MB/s as bytes / ns * 1000)
# int_multi threads <n>
# thread_mix MIX=<mix> cpu_iters <n> sys_iters <n>
# thread_mix thread<i> <cpu|sys> <elapsed_ns>
```

| Case | What it does |
|---|---|
| `int_single` | 100M iterations of a xorshift64 loop, one thread |
| `int_multi` | `THREADS` threads (`min(nproc, 8)` by default) run the same loop; wall time |
| `thread_mix` | 2 threads of one process, each a fixed integer loop (`cpu`) or `getpid` loop (`sys`), selected by `MIX`: `cpu_cpu`, `cpu_sys` (default) or `sys_sys`; wall time + per-thread times |
| `memcpy_bw` | 4 x 64 MiB `memcpy` between two 64 MiB buffers (+ bytes) |
| `malloc_free` | 200k `malloc`/touch/`free` of varying sizes (16 B .. 4 KiB) |
| `fork_exec` | 200 x `fork` + `execv("/bin/true")` + `waitpid` |
| `syscall_getpid` | 1M `getpid()` |
| `syscall_open_close` | 50k `openat`/`close` on a scratch file |
| `pipe_pingpong` | fork, 100k roundtrips of 64 B over two pipes |
| `pipe_stream` | 128 MiB written through a pipe to a reader thread (+ bytes) |
| `file_write_sync` | 32 MiB in 1 MiB chunks + `fsync` |
| `file_read` | read the same 32 MiB back (see the page-cache caveat) |
| `compress_lz` | self-contained hash-chain LZ77 over a generated 32 MiB buffer (+ bytes) |

Scratch files go to `$BENCH_WORK` (or `$TMPDIR`, then `/tmp`) in a private
`benchc.XXXXXX` directory that is removed after each case.

`thread_mix` exists to locate where multi-threaded guest work serializes:
`cpu_cpu` shows whether plain user-mode work scales across two threads,
`cpu_sys` whether a CPU thread is stalled while the other thread syscalls, and
`sys_sys` whether two syscall loops serialize with each other. Each worker
always does the same fixed number of iterations (`cpu_iters` / `sys_iters` in
the metadata), so the per-thread `# thread_mix thread<i> ...` lines are
comparable across mixes. Example:

```
MIX=cpu_sys bench/bin/bench thread_mix
BENCH_CASES=thread_mix MIX=sys_sys bench/run.sh compiled-host 1
```

### Getting the binary into the guest

`compiled-guest` assumes the binary is already in the guest at
`$BENCH_GUEST_BIN` (default `/root/bench`). Find the SSH port with
`uml4t info <instance>` (it prints e.g. `ssh 127.0.0.1:2222 -> guest :22
(root/root)`), then copy with one of:

```
# preferred: no scp/sftp-server needed in the guest
ssh -p <port> root@127.0.0.1 'cat > /root/bench && chmod +x /root/bench' \
    < bench/bin/bench

# alternative, if the guest has an sftp server
scp -P <port> bench/bin/bench root@127.0.0.1:/root/bench
```

The guest password is `root` (`UML4T_SSH_PASSWORD=root` for the `uml4t ssh`
wrapper). Verify inside the guest: `/root/bench list && /root/bench int_single`.
The `compiled-guest` result header records `host_binary_sha256` (the host
copy); compare it with `sha256sum /root/bench` in the guest to confirm the
copy is intact.

### Shell vs compiled: what each measures

They are different instruments, not alternatives to each other:

- the **shell suite** measures end-to-end command cost -- shell interpreter,
  process spawn, coreutils -- and is the closest thing to "how fast does
  everyday guest usage feel";
- the **compiled suite** isolates CPU, memory bandwidth, allocator, syscall,
  pipe, file I/O and a compression loop in one native binary, with no shell in
  the timed path.

Do not compare a shell-suite number against a compiled-suite number; compare
host vs guest within the same category.

## Methodology

- The exact same `suite.sh` runs on both sides; its sha256 is recorded in every
  result header so two files can be checked for comparability.
- All samples are kept (one `CASE` line per rep). `compare` computes the
  median per case, then:
  - `ratio = guest_median / host_median` (1.0 = same, > 1 = guest slower)
  - `overhead = (ratio - 1) * 100` %
  - `spread = (max - min) / median * 100` % (a noise indicator per side)
- Result values are wall-clock nanoseconds and include shell/exec overhead.
- Scratch data lives in `$WORK` and is removed by an `EXIT` trap.

## Caveats

- **No cache dropping.** On Android/Termux there is no root and no writable
  `/proc/sys/vm/drop_caches`, so `disk_read` mostly reads warm page cache. It
  is a rough read-path indicator, not a cold-cache disk benchmark.
  `disk_write_sync` does issue `fsync` per 1 MiB write, but the Android storage
  stack (F2FS/ext4, encryption, dirty throttling) adds variance.
- **Bash-loop CPU is shell-bound.** `cpu_single`/`cpu_multi` measure the shell
  interpreter plus syscalls, not raw CPU throughput. That is intentional: the
  same script runs on both sides, so the comparison is apples-to-apples.
- **Android thermal variance and big.LITTLE scheduling.** Background apps,
  throttling and CPU migration can swing numbers by tens of percent. Take
  `termux-wake-lock`, keep the screen state stable, and use more reps
  (`bench/run.sh host 5`) if spreads are large. `cpu_single` has been observed
  with ~14% spread across 3 reps on the reference device.
- **Guest SECCOMP syscall interception.** UML intercepts guest syscalls per
  vCPU; syscall-heavy cases (`syscalls`, `fork_exec`, `pipe_io`) pay that cost.
  That is a real property of the guest, not measurement noise -- but it means
  the ratio mixes CPU speed with seccomp overhead.
- **Host vs guest CPU count.** The host has 8 cores, the guest target 2 vCPUs.
  `cpu_multi` limits itself to 2 parallel copies to compensate, but scheduling
  is still different.
- **Host I/O is unusually slow on Android.** In the reference run `fork_exec`
  took ~7.7 s and `syscalls` ~15.7 s per rep on host `/data`. Guest numbers on
  an ext4 image may look very different (better or worse) -- do not
  over-interpret a single case.
- **Result files from different moments.** Thermal state changes between runs;
  compare a host and guest file taken close together, ideally alternating.
- **Memory footprint.** Shell payloads are ~64 MiB + 8 MiB + 16 MiB in `$WORK`;
  the compiled suite peaks at ~128 MiB (`memcpy_bw` two 64 MiB buffers) plus
  32 MiB (`compress_lz`). Fine for the 512 MiB guest target but worth knowing.
- **Compiled I/O cases are page-cache friendly.** `file_read` reads back the
  file `file_write_sync` just wrote, so it measures warm page cache on both
  sides, not cold storage. `file_write_sync` includes one `fsync`, but Android
  storage and the guest's ext4 image behave very differently -- treat both as
  path indicators, not disk throughput numbers.
- **`fork_exec` is expensive on Android.** Host-side `fork` in Termux has been
  measured at ~3.4 s for 200 fork/exec/wait cycles; the guest may be several
  times slower. Do not be surprised by multi-second values.
- **`pipe_pingpong` is scheduler-bound.** 100k roundtrips means 200k context
  switches; the ratio reflects UML's scheduler/seccomp cost more than raw CPU.
- **`int_multi` needs THREADS <= guest vCPUs for a fair ratio.** It defaults to
  `min(nproc, 8)` on each side, so a 4-vCPU guest uses 4 and the 8-core host
  uses 8. Set `BENCH_THREADS` to the same value on both sides when comparing
  parallel scaling.

## What the tester must watch in guest mode

1. Start the `umm` instance yourself first -- the harness never boots or
   starts a UML instance.
2. `MemAvailable` must be >= 900000 kB (`BENCH_MIN_MEM_KB`), and at most one
   process may match `linux-bionic`; otherwise the harness refuses to run.
3. Sanity-check the runner first: `uml4t exec umm 'echo hi; nproc'`. If exec
   is not shell-interpreting the command, use
   `GUEST_RUNNER='uml4t exec umm bash -c'`.
4. If ssh is absent in the guest, use the documented ssh fallback
   (`UML4T_SSH_PASSWORD=root uml4t ssh ...`) via `GUEST_RUNNER`.
5. Watch the exec timeout: the full 3-rep suite took ~1m26s on the host and the
   guest will likely be slower. If the runner has a default timeout, raise it.
6. Check the guest result file contains `9 x reps` `CASE` lines for the shell
   suite (`13 x reps` for the compiled suite) -- a truncated file means the
   guest script died early (e.g. OOM or timeout).
7. For `compiled-guest`: copy `bench/bin/bench` into the guest first
   (`ssh -p <port> root@127.0.0.1 'cat > /root/bench && chmod +x /root/bench'
   < bench/bin/bench`), then check inside the guest that `/root/bench list`
   and `/root/bench int_single` run. The binary is static aarch64 musl, so it
   must execute fine under the guest's glibc userspace; if it does not, that
   is a finding, not a harness bug. Check guest `nproc` and set
   `BENCH_THREADS` if you want the host and guest to use the same thread count.
8. Do not run other guests concurrently: it breaks the memory assumption and
   the single-kernel check.

## Exact reproduction commands

```
cd /data/data/com.termux/files/home/uml4t
termux-wake-lock

# shell suite: host run
bench/run.sh host 3

# shell suite: guest run (after starting umm yourself)
bench/run.sh guest umm 3

# compare the two files
bench/run.sh compare bench/results/host-<timestamp>.txt \
                    bench/results/guest-umm-<timestamp>.txt

# compiled suite: build + host run
bash bench/build.sh
bench/run.sh compiled-host 3

# compiled suite: copy the binary into the guest (port from `uml4t info umm`)
ssh -p 2222 root@127.0.0.1 'cat > /root/bench && chmod +x /root/bench' \
    < bench/bin/bench
bench/run.sh compiled-guest umm 3

# compare compiled results
bench/run.sh compare bench/results/compiled-host-<timestamp>.txt \
                    bench/results/compiled-guest-umm-<timestamp>.txt
```
