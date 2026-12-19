# UML4T performance investigation - Phase 4

Date: 2026-12-19.
Target: UML4T on Termux / Android 16, aarch64, Samsung SM-X230, no root.
Scope: verify against the pinned kernel source why same-mm guest threads
serialize, identify exactly what the per-mm turnstile protects, measure where
serialization happens with a no-rebuild experiment, and compare architecture
options.
Companion: `docs/performance-investigation-phase3.md`. Phase 3 established
that per-mm serialization blocks thread parallelism (E1: processes 3.7x faster
than threads at N=4); this phase goes one level deeper, to the kernel source
and the execution-path details. Phase 2 and Phase 1 are reached through it.

**VERIFIED** marks facts checked against the pinned kernel source, measured
data, or binary analysis. **INFERENCE** marks conclusions derived from that
evidence without direct isolation. **UNRESOLVED** marks open questions.

---

## 1. Executive summary

- **VERIFIED (source):** the per-mm serialization point is
  `struct mutex turnstile` in `struct mm_context`, held around `userspace()`
  for the entire guest execution quantum. Its only call sites are
  `arch/um/os-Linux/skas/process.c:763` (acquire) and `:1075` (release), and a
  binary call-site scan agrees.
- **VERIFIED (measured):** two pure-CPU threads of one process get no speedup
  from N=1 to N=4 vCPUs (`cpu_cpu` 1.991 -> 2.016 s, 1.01x), while one CPU
  thread alongside a syscall thread runs in 1.008 s (1.85x faster than in
  `cpu_cpu`). Two syscall threads are 1.55x slower at N=4 (`sys_sys` 1.906 ->
  2.947 s).
- **INFERENCE:** serialization happens during pure user-mode execution in the
  single stub, not only at syscall handoff; kernel-side syscall emulation
  already pipelines; cross-vCPU syscall handoff adds a separate contention
  penalty.
- **UNRESOLVED:** how the residual `sys_sys` penalty splits between turnstile
  mutex wait, futex wake latency, migration/cache/IPI, and optimistic-spin CPU
  theft.
- **VERIFIED (audit):** no lost-wakeup hole in the handoff protocol. Two
  residual issues: a data race on `mm_id->syscall_data_len` in the fault path
  (worst case a mispredicted prefault window, not corruption), and a
  potential, not observed, sleep under spinlocks in `um_tlb_sync`.
- **Gate:** PASS for the limiter claim, for handoff correctness, and for
  D-config; FAIL for attributing the `sys_sys` penalty, and for A/B on
  correctness argument, test coverage, local buildability, and memory/device
  safety.
- **Decision so far:** no kernel-mechanism prototype now; complete the
  no-rebuild attribution experiment and document a design plus prerequisites.

No product or kernel default was changed in Phase 4; nothing was committed or
pushed.

---

## 2. Evidence base

| Item | Value |
|---|---|
| Device | Samsung SM-X230 tablet, Android 16, Termux, aarch64, no root |
| Host CPUs | 8: cpu0-3 Cortex-A55 efficiency, cpu4-7 Cortex-A710 performance |
| Guest kernel | arm64 UML 7.2.0-rc4, SECCOMP userspace mode |
| Guest instance | `umm`, 800M RAM, SSH :2222 |
| Kernel source | pinned commit `169b17ff3f66d507cb137b770ceb1fd9f4547a32`, read-only in `~/phase4-ksrc` |
| Checkout state | branch `uml4t` at `c84bb32`; Phase 2/3 work uncommitted and preserved |

VERIFIED.

The source tree at the pin contains the complete `arch/um/` plus selected core
files (`fs/exec.c`, `kernel/{fork,exit,signal}.c`, `mm/{memory,mmap}.c`,
`include/linux/{mm,mm_types,sched,sched/mm,sched/task,signal}.h`).
`arch/arm64` (including `arch/arm64/um`) is not present in the local tree.
Kernel facts below cite this tree. Phase 3's binary-derived facts
(`linux-bionic`/`stub_exe` disassembly) are cited as such.

The pinned build config (`arm64/ci/kernel/cfg-smp.txt`): `HZ=100`, `PREEMPT`
not set (voluntary), `MUTEX_SPIN_ON_OWNER=y`, `SMP=y`, `NR_CPUS=16`;
`LOCK_STAT`, `DEBUG_MUTEXES`, `DEBUG_ATOMIC_SLEEP` and `PROVE_LOCKING` off.

---

## 3. Verified execution-path sequence: one guest syscall

VERIFIED (source). The example is a guest syscall such as `getpid` issued by
guest user code.

1. **Guest user code runs in the stub.** The stub is the single-threaded
   per-mm userspace process created by `init_new_context`
   (`arch/um/kernel/skas/mmu.c:43-91`). Guest threads of one process share it
   because `CLONE_VM` shares the mm (`kernel/fork.c:1591-1598`); `exec` gets a
   fresh mm (`fs/exec.c:262,842-917`) and therefore a fresh stub.
2. **The guest `svc` traps in the stub.** It is a host `svc` in the stub,
   trapped by the stub's own IP-based seccomp filter (`stub_exe.c:138-231`)
   and delivered as SIGSYS.
3. **Stub side** (`stub_signal_interrupt`, `arch/um/kernel/skas/stub.c:127-180`,
   seccomp arm `:182-214`). The handler records the signal and mcontext
   offsets in `stub_data`, saves architecture state, hands the futex word to
   the kernel (exchange to `FUTEX_IN_KERN`), wakes the kernel only if the
   waiter bit was set, spins within the `seccomp_spin` budget, parks in
   `FUTEX_WAIT` if needed, and - when the kernel hands back - runs queued stub
   syscalls (mmap/munmap/fd passing), then repeats and returns to the guest
   context.
4. **Kernel side: the guest task's host thread enters `userspace()`**
   (`arch/um/os-Linux/skas/process.c`). At `:763` it acquires the turnstile
   (`enter_turnstile` = `mutex_lock`). This is the only acquire site; `:1075`
   (`exit_turnstile` = `mutex_unlock`) is the only release.
5. **Under the turnstile**, in order: `current_mm_sync`/`um_tlb_sync`;
   `set_stub_state` (writes the previous syscall result into the stub's
   `rt_sigreturn` frame); `wait_stub_done_seccomp` (`:160-279`) - hands the
   futex word to the stub when not running (`:208`), spins (`:219-225`), sets
   the waiter bit with `fetch_or` and enters `FUTEX_WAIT` with the freshly
   observed value (`:233-271`); that wait spans the whole guest execution
   quantum, until the stub traps back. Then `get_stub_state` copies GP
   registers, FPSIMD state and ESR, and siginfo/mcontext are copied.
6. **Release.** At `:1075` the mutex is released. The release does not release
   the stub: the futex word stays owned by the kernel until the next
   `userspace()` hands it back at `:208`.
7. **Outside the turnstile** (`process.c:1079-1119`): signal dispatch -
   SIGSEGV, SIGSYS -> `handle_syscall`, SIGTRAP, SIGALRM, other signals.
8. **Emulation.** `handle_syscall` runs the syscall in the kernel via
   `sys_call_table`.
9. **Return.** The next `userspace()` call re-acquires the turnstile, writes
   the result, and hands the stub back; the stub's `rt_sigreturn` resumes the
   guest.

Preemption note (VERIFIED): the preemption/signal path can only target the
single stub pid, `os_alarm_process(mm->context.id.pid)`
(`arch/um/kernel/time.c:862-881`, `arch/um/kernel/smp.c:61-70`).

---

## 4. Exact serialization points and protected invariants

### 4.1 Per-mm state and the mechanism that protects it

VERIFIED (source).

| Per-mm state | Location | Mechanism | What it serializes |
|---|---|---|---|
| `struct mm_id`: stub pid, shared page, socket, fd map, batching counter (`syscall_data_len`) | `mm_id.h:13-22` | turnstile mutex (handoff also uses the futex word) | kernel-thread access to the stub process: handoff, syscall batching, fd passing, register/siginfo copies (except the fault-path read, section 7.2) |
| `struct stub_data`: futex word, syscall batch, signal/mcontext offsets, arch state, sigstack, spin state | `stub-data.h:116-176`, one per mm, 4 pages = 16 KiB at 4 KiB pages (`as-layout.h:26-57`) | turnstile + futex ownership protocol | kernel-side reads/writes of the shared page; the stub runs only while it owns the futex word |
| `struct mm_context.turnstile` | `arch/um/include/asm/mmu.h:14-37` (field at `:16`), at `mm_id+0x30` | `struct mutex` | at most one CPU thread operates on the same stub process at a time, including stub syscalls (mmap/munmap) - the documented purpose, `process.c:758-762` |
| TLB sync range (`sync_tlb_range_from/to`) and page tables | `pgtable.h:217-231`, `tlb.c:160-204` | `mm->page_table_lock` and `mm->context.sync_tlb_lock` (spinlocks) | the PTE walk and map/unmap queueing against concurrent page-table changes |
| The guest execution slot | futex word in `stub_data` | strict ping-pong ownership + waiter bit | the stub runs guest code only while it owns the word; the kernel thread waits in `wait_stub_done_seccomp` |
| The stub process itself | pid | signals (`SIGRTMIN` IPIs, `SIGALRM` tick) | preemption/CPU signaling has exactly one target process per mm |

Initialization: `mutex_init` at `mmu.c:49` and `INIT_MM_CONTEXT` (`mmu.h`).
The turnstile sits at `mm_id+0x30`; the binary call-site scan agrees with the
source call sites (VERIFIED, source + binary).

### 4.2 Invariants

- At most one CPU thread is inside `userspace()` for a given mm at a time
  (turnstile).
- The futex word has exactly one owner; ownership strictly ping-pongs, so at
  most one side waits (`stub-data.h:30-55`).
- The stub observes `signal`, `syscall_data` and the offsets only after the
  handoff's release ordering, and the kernel observes the stub's writes only
  after its acquire. On arm64 both sides use acquire-release primitives
  (`ldaxr/stlxr` exchange, `ldar` poll; VERIFIED by binary disassembly).

---

## 5. Separating turnstile contention from other bottlenecks

### 5.1 Experiment

VERIFIED. `thread_mix`: two worker threads of one process start together on a
barrier; each runs a fixed amount of work - a pure integer loop (`cpu`) or a
`getpid` loop (`sys`) - with iteration counts fixed per worker kind
(`cpu_iters=800000000`, `sys_iters=300000`), so per-thread times are
comparable across mixes. Mixes: `cpu_cpu`, `cpu_sys`, `sys_sys`. 3 reps per mix
per N, medians; N=4 first, then N=1 (`cpus=1`, restored to 4 after). Bench
sha256 `def8b54a...7b035` verified host == guest.

### 5.2 Medians (seconds), N=4 vs N=1

| Mix | N=4 wall | N=4 thread0 | N=4 thread1 | N=1 wall | N=1 thread0 | N=1 thread1 | Wall N=4/N=1 |
|---|---:|---|---|---:|---|---|---:|
| `cpu_cpu` | 2.016 | cpu 1.869 | cpu 1.996 | 1.991 | cpu 1.987 | cpu 1.981 | 1.01x |
| `cpu_sys` | 2.142 | cpu 1.008 | sys 2.141 | 2.069 | cpu 2.077 | sys 1.981 | 1.04x |
| `sys_sys` | 2.947 | sys 2.856 | sys 2.925 | 1.906 | sys 1.916 | sys 1.922 | 1.55x slower |

Host UML-process-tree CPU (corrected pass, all threads plus reaped-child
`cutime`/`cstime`, 100 Hz ticks): N=1 `cpu_cpu` 223, `cpu_sys` 275, `sys_sys`
376; N=4 `cpu_cpu` 231, `cpu_sys` 406, `sys_sys` 603.

Thread-state samples (5 x 1 s): at N=4 `cpu_cpu` the vCPU threads alternate R
and `futex_wait_queue`/`do_sys_poll` while two accumulate utime, and the guest
threads still take ~2 s each; at N=4 `sys_sys` two vCPU threads are R across
samples (utime 274 -> 519 and 682 -> 1170) yet the wall is worse; at N=1 the
main UML thread is mostly S in `futex_wait` and the work runs in the stub,
which is not visible as a UML task. One N=4 `cpu_sys` rep hit 3.016 s, above
the 1-3 s calibration target; the 3-rep median is quoted.

### 5.3 Interpretation

- **INFERENCE (strong): serialization happens during pure user-mode execution
  in the single stub.** `cpu_cpu` shows no 2x from N=1 to N=4: two CPU threads
  still take ~2 s each, while a lone CPU thread in `cpu_sys` takes 1.008 s.
  Two threads share one execution slot.
- **INFERENCE: kernel-side syscall emulation already pipelines.** In
  `cpu_sys` at N=4 the CPU thread improves to 1.008 s (1.85x better than its
  `cpu_cpu` 1.869 s) because the syscall thread releases the stub while its
  syscall is emulated. The syscall thread itself gains nothing (2.141 vs
  1.981 s, 1.08x slower) and sets the wall.
- **INFERENCE: cross-vCPU syscall handoff adds a separate contention penalty.**
  `sys_sys` is 1.55x slower at N=4 with 1.6x the host CPU (603 vs 376 ticks),
  even though both vCPU threads are observed running.
- **UNRESOLVED:** how that penalty splits between turnstile mutex wait, futex
  wake latency, migration/cache/IPI costs, and CPU stolen by the optimistic
  mutex spin (`MUTEX_SPIN_ON_OWNER=y`). No counters or tracers are available in
  this configuration.

### 5.4 sys_sys attribution sweep (`seccomp_spin` x N)

VERIFIED. 5 legs at 4 vCPUs in alternate order V=10, 50, 0, 100, 10r (repeat
of 10). Each leg: boot with `seccomp_spin=V` (verified in the UML argv), 3
reps of `MIX=sys_sys`, one sampled rep, one `cpu_sys` rep, host process-tree
ticks, stop. All legs valid: `ncpus=4`, 4 CPUs online, bench sha
`def8b54a...`, `MemAvailable` >= 1.2 GB before every boot (lowest during runs
1.32 GB), no OOM or panic.

`sys_sys` wall medians (3 reps, s):

| Leg | V0 | V10 | V10r | V50 | V100 |
|---|---:|---:|---:|---:|---:|
| wall | 13.840 (13.556-13.901) | 1.762 | 1.785 | 1.695 | 1.693 |

Per-thread times track the wall (e.g. V0 13.728/13.807). V0/V10 = 7.85x.
Repeat noise V10 vs V10r: wall +1.2%, threads +7.6%/+3.8%. Values 10-100 are
flat within ~5%.

`cpu_sys` context (cpu/sys/wall, s):

| Leg | V0 | V10 | V10r | V50 | V100 |
|---|---:|---:|---:|---:|---:|
| cpu | 1.255 | 1.351 | 1.442 | 1.609 | 1.567 |
| sys | 12.340 | 2.457 | 4.069 | 2.837 | 2.790 |
| wall | 12.341 | 2.458 | 4.070 | 2.838 | 2.792 |

The CPU thread is unaffected; the syscall thread sets the wall and explodes
at V=0.

Thread samples: at V0 two vCPU threads are R the whole window (~7.4 s CPU in
5 s); at V10r/50/100 two vCPU threads are hot. Host process-tree ticks per
leg: V0 11079; V10 2563 (first leg, older overcounting method, corrected post
hoc); V10r 2705; V50 2775; V100 2790 (~111 s vs ~26-28 s CPU).

**VERDICT:** `seccomp_spin` strongly changes `sys_sys` between 0 and 10 us
(futex sleep/wake latency is a large part of the cost) and is flat above 10.
Confidence **HIGH** for the V0 cliff (repeatable; host CPU and `cpu_sys`
agree; Phase 3 shows the same cliff), **MEDIUM** for flatness above 10 (one
repeat), **LOW** for attributing the residual default-spin N=4-vs-N=1 1.55x
regression (no N=1 leg in this round; session-to-session drift was visible:
2.95 s vs 1.76 s at the same effective setting). Remaining candidates for the
residual: turnstile mutex contention, migration/cache/IPI, the shared stub
execution slot.

---

## 6. Architecture option comparison

### 6.1 Options

The benefit/risk/complexity/readiness assessments are INFERENCE from sections
3-5 and the source facts in section 4.

| Option | Benefit | Risk | Complexity | Required changes | Test strategy | Readiness |
|---|---|---|---|---|---|---|
| **A. Per-task stub** | Removes the cap: each guest task gets its own stub execution context | Very high correctness risk (task identity, clone/fork/exec/exit, signals, fd socket, per-stub TLB sync) | Very high | Kernel: per-task stub creation/destruction, signal routing, TLB sync ownership, fd passing | Lockdep build, TLB/exec/signal stress, long soak, per-task memory budget | Low |
| **B. K stubs per mm** | Same benefit, capped at K; bounded memory | High correctness risk, same list as A plus stub selection | High | As A plus a stub pool/selection policy and per-stub TLB ownership | As A plus K=1 equivalence runs | Low-medium |
| **C. Finer-grained locking** | Low payoff: syscall emulation is already outside the turnstile | Low-medium (only the handoff rewrite remains) | Medium | Replace the baton mutex with a direct handoff (that is D); no other candidate identified | Same matrix as D | Medium |
| **D. Handoff optimization, keep serialization** | Low-medium: lower wake latency and spin waste without changing the model | Low | Low | Boot argument only for the knob; `seccomp_spin` is already runtime-tunable | `thread_mix` and the Phase 3 suite across `seccomp_spin` x N | High |

Phase 3 proved `seccomp_spin=50` for `pipe_pingpong` (7.5x faster than 10, no
regression beyond noise, zero idle cost).

### 6.2 Invariants a multi-stub design must preserve

INFERENCE (design requirements distilled from the source facts in sections
3-4).

- **Task identity:** each guest task keeps a consistent host identity, and the
  stub running it is well-defined at every moment.
- **Register state:** exactly one authority holds a guest task's
  GP/FPSIMD/mcontext at a time; copies happen under the appropriate lock.
- **clone/fork/exec/exit:** `CLONE_VM` threads share the mm (and thus its stub
  set); `exec` gets a fresh mm; exit and `destroy_context` must not leak,
  double-kill, or free a live stub page.
- **Signals:** the stub is the trap/signal target (SIGSYS/SEGV/ALRM/TRAP/ILL/
  FPE); per-stub delivery, guest signal queues, and fault attribution to the
  right task must stay correct.
- **Shared mm:** page tables, TLB sync range and prefault state remain per-mm,
  not per-stub.
- **Per-stub TLB:** map/unmap must be ordered with the PTE changes they
  reflect; with multiple stubs the ownership of the sync range must be
  defined.
- **fd sharing:** `syscall_fd_map` and the socket are per `mm_id`; fd passing
  must reach the right stub.
- **Preemption:** today `os_alarm_process` targets one pid; with K stubs,
  which one is signalled and when (IPIs, ticks) must be defined.
- **Lifetime:** stub death must wake every waiter for that mm (the
  unconditional wake path, `mmu.c:223-242`); `destroy_context` must handle K
  stubs.

---

## 7. Correctness and safety analysis

### 7.1 Handoff audit

VERIFIED (source analysis, with arm64 memory ordering checked by
disassembly).

- **No lost-wakeup hole found.** Ownership is strict ping-pong. The release at
  `process.c:1075` releases the mutex, not the stub: the futex word stays
  owned by the kernel until the next `userspace()` hands it back at `:208`.
  The first thread no longer touches `stub_data` after the release.
- The waiter bit is set with `fetch_or` and the freshly observed value is
  passed to `FUTEX_WAIT`; the waker's exchange wakes only if the old value
  carried the waiter bit; `EAGAIN` closes the set-bit-vs-flip race.
- The stub handler cannot nest: all signals are blocked inside the handler in
  seccomp mode (`stub_exe.c:99-132`).
- The death path deliberately uses a plain store plus an unconditional wake
  (`mmu.c:223-242`): a spurious wake is noise, a missed one would hang a task
  forever.

### 7.2 Residual issues

1. **VERIFIED data race (benign worst case):** `mm_id->syscall_data_len` is
   read outside the turnstile in the fault path (`trap.c:322` ->
   `mem.c:196-205`) while another vCPU mutates it under the turnstile. Worst
   case is a mispredicted prefault window, not corruption.
2. **INFERENCE, not observed:** `um_tlb_sync` holds `page_table_lock` and
   `sync_tlb_lock` across the PTE walk while a map/unmap batch flush can call
   `do_syscall_stub` -> `wait_stub_done_seccomp`, which can `FUTEX_WAIT`
   (`mem.c:108`; `tlb.c:167-168`). That would be sleeping under spinlocks;
   `DEBUG_ATOMIC_SLEEP` is off, so it would not be reported if it happened.

### 7.3 Memory and device guardrails

VERIFIED: `stub_data` is 4 pages = 16 KiB at 4 KiB pages on aarch64, sized
because an arm64 signal frame (mcontext 4384 bytes plus siginfo) exceeds one
4 KiB page (`as-layout.h:26-57`). Each stub is one extra process with its own
address space and 16 KiB shared page. That is small for one stub per mm, but
options A/B multiply it by tasks or K - a device-safety criterion, not a
theoretical one.

---

## 8. Implementation gate

| Criterion | Verdict | Basis |
|---|---|---|
| The per-mm single stub execution context is the thread-scaling limiter | **PASS** | Section 5: `cpu_cpu` 1.01x, lone CPU thread 1.008 s; Phase 3 E1: processes 3.7x faster than threads |
| Existing handoff protocol correctness | **PASS** | Section 7.1: no lost-wakeup hole |
| D-config (boot argument) | **PASS** | `seccomp_spin` is a runtime knob; Phase 3 proved 50 us for `pipe_pingpong` |
| Attributing the residual `sys_sys` penalty to a specific component | **FAIL** | No counters/tracers; the sweep is flat above 10 us (section 5.4) |
| A/B correctness argument | **FAIL** | No argument covering the invariants in 6.2 |
| A/B test coverage | **FAIL** | No TLB/exec/signal stress, no lockdep build |
| A/B local kernel buildability | **FAIL** | Not a buildable tree locally; CI builds the kernel |
| A/B memory/device safety | **FAIL** | One extra process + address space + 16 KiB page per stub on a phone |

**DECISION: DEFER** kernel-mechanism changes (options A per-task stub, B
multiple stubs per mm, C finer-grained locking). No prototype is implemented
in Phase 4.

Reasons (gate): the responsible mechanism is identified for the thread-scaling
cap (single per-mm stub execution context under `mm->context.turnstile`, HIGH
confidence), but the residual cross-vCPU syscall penalty is not attributed to
a specific component; a multi-stub design has no correctness argument yet for
per-stub TLB synchronization, signal targeting and stub lifetime; there is no
local buildable kernel tree (CI builds kernels); and extra stubs raise
memory/LMK risk on a phone. Phase 4's justified no-rebuild actions are
complete: the D-config path (per-instance `seccomp_spin`, already proven at
50 us for pipe workloads) and the `thread_mix`/process-vs-thread evidence.

Preserved: SECCOMP + SKAS/MMU execution model, all defaults, all uncommitted
Phase 2/3 work; no commits or pushes.

---

## 9. Remaining unknowns and next steps

**UNRESOLVED:**

- Which mechanism dominates the residual default-spin `sys_sys` regression
  (turnstile mutex wait vs futex wake latency vs migration/cache/IPI vs
  optimistic-spin CPU theft).
- Whether `SPLIT_PTE_PTLOCKS` is enabled in the shipped kernel.
- Whether the inferred sleep-under-`page_table_lock`/`sync_tlb_lock` path is
  reachable at runtime.
- 4-thread `thread_mix` behavior.
- Scaling beyond 8 vCPUs.
- Human visual/input display validation.

**NEXT STEPS (ordered):**

1. Reproduce N=1 vs N=4 `sys_sys` with the same binary and battery/thermal
   context to remove the session drift, then run a spin x N grid.
2. If attribution is still unclear, request a DIAGNOSTIC CI kernel build with
   four per-mm counters (time blocked on the turnstile, handoff round-trip
   time, stub-owned time, kernel emulation time; spin hits vs parks). This is
   a temporary diagnostic, not a product change.
3. In parallel, keep `seccomp_spin=50` as a per-instance option (proven for
   pipe-heavy guests) and finish the V50 repeat + power/battery check before
   proposing any default change.
4. If thread-parallel performance becomes a goal, produce a written per-stub
   TLB-sync, signal-targeting and lifetime design before any prototype; A/B
   remain rejected until then.
5. Complete the human visual/input check of the display at
   640x480/1280x720/1280x1024.

---

## 10. Reproduction appendix

### 10.1 Kernel source

Pinned tree: `https://github.com/Raymer8639/linux-um-arm64.git`, commit
`169b17ff3f66d507cb137b770ceb1fd9f4547a32` ("harness: mount cgroup2 and strip
kernel assets (#22)"), read-only in `~/phase4-ksrc`.

Verify a local tree:

```
git -C ~/phase4-ksrc remote -v
git -C ~/phase4-ksrc rev-parse HEAD
cat ~/phase4-ksrc/.git/info/sparse-checkout
```

To reproduce the same tree state (recipe reconstructed from the on-disk tree;
the original invocation was not recorded):

```
git clone --filter=blob:none --no-checkout https://github.com/Raymer8639/linux-um-arm64.git ~/phase4-ksrc
git -C ~/phase4-ksrc sparse-checkout set --no-cone '/*' '!/*/' '/arch/' '!/arch/*/' '/arch/um/'
git -C ~/phase4-ksrc checkout 169b17ff3f66d507cb137b770ceb1fd9f4547a32
git -C ~/phase4-ksrc checkout 169b17ff -- fs/exec.c kernel/fork.c kernel/exit.c kernel/signal.c \
    mm/memory.c mm/mmap.c include/linux/mm.h include/linux/mm_types.h \
    include/linux/sched.h include/linux/sched/mm.h include/linux/sched/task.h include/linux/signal.h
```

The sparse patterns are exactly those stored in `.git/info/sparse-checkout`;
the individually fetched core files are the `git ls-files -v` entries marked
`H` outside `arch/um/`. The checked-out tree is 199 `arch/um` files plus those
core files.

### 10.2 Experiment

Bench binary sha256 (host == guest):
`def8b54a2b212b662b871222c42f52359744c909ab5ab5323c9ae4042ee7b035`.

Deploy and verify:

```
ssh -p 2222 root@127.0.0.1 'cat > /root/bench && chmod +x /root/bench' < bench/bin/bench
sha256sum bench/bin/bench; ssh -p 2222 root@127.0.0.1 'sha256sum /root/bench'
```

Per N leg (N=4 first, then N=1 via config `cpus=1`, restored to 4 after):

```
uml4t start umm                                  # MemAvailable >= 1200000 kB check first
ssh -p 2222 root@127.0.0.1 'nproc'
for r in 1 2 3; do MIX=<mix> BENCH_CASES=thread_mix REP=1 \
  BENCH_WORK=/root/benchwork /root/bench all; done
```

with `<mix>` in `cpu_cpu`, `cpu_sys`, `sys_sys`. During one run per mix,
`/proc/<uml-pid>/task/*/stat` was sampled 5x1 s (comm, state, utime/stime,
wchan).

### 10.3 Result paths

All under `bench/results/phase4/`:

```
phase4-summary.md
N4-<mix>-20261219-124648.txt        N1-<mix>-20261219-124822.txt
N4-<mix>-...-samples.txt            N1-<mix>-...-samples.txt
N4-<mix>-20261219-125158-hostcpu.txt (+ -hostcpu-bench.txt)
N1-<mix>-20261219-125049-hostcpu.txt (+ -hostcpu-bench.txt)
```

Memory: `MemAvailable` before the boots 1439732/1491076/1368980 kB (all >=
1200000); lowest observed around the runs 1258708 kB; no OOM, no guest death;
every run exited 0.

---

Status: documentation only. No commits, no pushes.
