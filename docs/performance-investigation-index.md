# UML4T performance investigation - index

Date: 2026-12-19.
Target: UML4T on Termux / Android 16, aarch64, Samsung SM-X230, no root.

This page is a short index of the investigation reports. It repeats only the
conclusions that stayed stable across phases; numbers, methods and confidence
levels live in each report.

---

## Reports

| Phase | Report | Focus |
|---|---|---|
| 1 | [performance-investigation.md](performance-investigation.md) | Architecture, execution model, baseline benchmark, code audit |
| 2 | [performance-investigation-phase2.md](performance-investigation-phase2.md) | vCPU scaling, native-code overhead, storage/UBD behavior |
| 3 | [performance-investigation-phase3.md](performance-investigation-phase3.md) | SECCOMP/SMP execution path, 1-vs-2 vCPU control design, `seccomp_spin` sweep, display runs |
| 4 | [performance-investigation-phase4.md](performance-investigation-phase4.md) | Per-mm stub serialization against the pinned kernel source, architecture options |
| 5 | [performance-investigation-phase5.md](performance-investigation-phase5.md) | `sys_sys` N=1 vs N=4 A/B/A/B, `seccomp_spin` x vCPU grid, V50 repeat, display validation |
| 6 | [implementation-readiness-phase6.md](implementation-readiness-phase6.md) | Regression validation, implementation review, per-instance config and display/runtime checks, readiness |

---

## Stable conclusions

- **SECCOMP + SKAS/MMU remains the selected design.** No kernel redesign is
  justified by the evidence.
- **The cross-vCPU syscall penalty is unexplained.** It is not reproducibly a
  wall-time regression and has not been attributed to a specific mechanism
  (turnstile wait, futex latency, migration/cache/IPI or spin CPU theft).
- **`seccomp_spin=50` is an opt-in for pipe/IPC-heavy guests, not a universal
  win.** The gain is large and repeatable for `pipe_pingpong`; the evidence for
  syscall-thread mixes is weak.
- **The global default stays 10 us** (the UML kernel default).
- **No battery/thermal/power claim is supported.** That telemetry is
  unavailable on this device.
- **Thread-parallel scaling is limited by per-mm stub serialization**
  (source-verified in Phase 4: one stub process per mm, serialized around
  `userspace()` by `mm->context.turnstile`).
- **Guest-driven display and extended display stress remain unvalidated.**
  Presenter-level display was validated by the user in Phase 5.
