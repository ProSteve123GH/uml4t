# UML4T implementation readiness - Phase 6

Date: 2026-12-19.
Target: UML4T on Termux / Android 16, aarch64, Samsung SM-X230, no root.
Scope: validate the current uncommitted Rust work for regressions, review the
implementation, validate the per-instance `seccomp_spin` configuration path and
the display/runtime failure behavior, and decide implementation readiness.
Companion: `docs/performance-investigation-phase5.md` (performance evidence);
the consolidated report index is `docs/performance-investigation-index.md`.

**VERIFIED** marks facts checked against real command output, measured data or
the repository. **INFERENCE** marks conclusions derived from that evidence.
**UNVALIDATED** marks areas with no evidence. No number is invented.

---

## 1. Executive summary and overall readiness assessment

- **VERIFIED - starting state matches the last reported state.** Branch
  `uml4t` at `c84bb32`, five modified Rust files (+692/-83), untracked `bench/`
  and `docs/`; nothing lost, nothing restored (section 2).
- **VERIFIED - no regression in the diff.** `cargo check --all-targets` is
  clean (0 errors). Before the fix round `cargo test` reported
  `299 passed; 0 failed; 4 ignored` in 89.90 s - the historical baseline held
  exactly; after it, `301 passed; 0 failed; 4 ignored` (84.17 s test time, +2
  new tests with one existing test extended in place) (section 5).
- **VERIFIED - no blocker in the implementation review.** No confirmed
  functional bug was found in the diff; the behavior rewrites were checked by
  inspection against their references (section 3).
- **VERIFIED - per-instance `seccomp_spin` is isolated.** Setting it on one
  instance left another instance's config byte-identical, and it persisted
  across a fresh process (section 6).
- **VERIFIED - display/runtime failure behavior is sound.** A live
  Termux:X11 presenter run exits 0; an unavailable display fails cleanly in
  milliseconds; killing the X server mid-stream ends the presenter with a
  broken pipe instead of a hang (section 7).
- **VERIFIED - the fix round is complete.** All four review fixes were
  applied in `rust/src/runtime.rs` and `rust/src/presenter.rs`, each with a
  test (section 4); two of the tests were verified to fail without their fix.
- **Overall readiness: CONDITIONALLY READY** for the current use
  (section 10). No blocker; the conditions and limits are listed there.

---

## 2. Actual starting repository state

VERIFIED at Phase 6 start:

| Item | Value |
|---|---|
| `pwd` | `/data/data/com.termux/files/home/uml4t` |
| Branch | `uml4t`, tracking `origin/uml4t` |
| HEAD | `c84bb32` |
| Modified (uncommitted) | 5 Rust files: `display.rs` +10/-, `presenter.rs` 339, `runtime.rs` 215, `store.rs` 54, `vhost_gpu.rs` 157; total +692/-83 |
| Untracked | `bench/`, `docs/` |
| Repo guidance files | none (`AGENTS.md`, `CONTRIBUTING.md` absent) |
| Toolchain | `rustc`/`cargo` 1.100.1; `rustfmt` and `cargo-clippy` available |
| Running guests/builds/X server | none at baseline |

This matches the last reported state: nothing was lost and nothing was
restored. Nothing was committed or pushed in this phase.

---

## 3. Implementation review findings

VERIFIED at code level. **Verdict: no blocker, no confirmed functional bug in
the diff.**

Behavior rewrites were checked by inspection:

- presenter 32-bpp fast path: byte-identical output for every format branch;
- `vhost_gpu` `convert_rect`: equivalent to the per-pixel reference;
- runtime `scan_done_marker`: correct under its pid assumption.

### 3.1 Risks

- **R1 - `DONE_SCAN_OVERLAP` invariant was only valid for pids of at most 10
  digits.** `find_done_marker` had no digit cap, so a longer digit run could
  exceed the overlap window. Real pids are at most 7 digits, so no real marker
  was affected, but the documented guarantee was not enforced. Fixed in the
  fix round (section 4).
- **R2 - `encode_put_image_bgra` allocated from `width * height` before
  validating the input slice.** Not reachable from `present()`; it was
  hardening of a public function. Fixed in the fix round (section 4).
- **R3 - boot markers split across two 120 ms ticks are missed.** Pre-existing
  and unchanged by the diff.
- **R4 - `read_log_since` detects log replacement by length only.** The doc
  overstates what is detected; rotation happens before streaming, so this is
  not a live failure.
- **R5 - the viewer no longer rate-limits when frames/events are continuous.**
  This is an intended trade-off; CPU under a continuously redrawing guest was
  not measured.

### 3.2 Nits

- **N1** - `boot_scan` was test-only and warned in non-test builds. Fixed in
  the fix round with `#[cfg(test)]` (section 4).
- **N2** - `convert_rect` could use a row helper.
- **N3** - `rect.y + y` conversion is overflow-free.
- **N4** - `kernel_args` is appended last and can override built-in arguments;
  NUL bytes become empty argv entries.

### 3.3 Pre-existing bug

- `exec_busy` was never cleared when an Exec client disconnects, so the
  supervisor answered busy forever. This predated the diff and was fixed in
  the fix round (section 4).

### 3.4 Test gaps noted

Open: presenter payload bytes; store override-by-position; display idle-sleep
(live-only).

Closed in the fix round: markers with more than 10 pid digits and the
exec-marker split across console chunks (one 13-digit case fed in two chunks,
extending `incremental_done_scan_matches_full_scan`).

---

## 4. Code changes made

VERIFIED. All four review fixes were applied in `rust/src/runtime.rs` and
`rust/src/presenter.rs` only, each with a test.

| Fix | Location | Result |
|---|---|---|
| 1. Exec disconnect left `exec_busy` stuck | `runtime.rs` | Fixed: new `close_client(idx)` helper (`runtime.rs:1333`) closes the fd and clears `exec_busy` for Exec clients; both close paths use it. Test `exec_client_disconnect_clears_busy` (`runtime.rs:2732`) verified to FAIL without the fix and pass with it. |
| 2. Unbounded pid digits in the done-marker | `runtime.rs` | Fixed: `find_done_marker` now requires 1..=`DONE_MAX_PID_DIGITS` digits (`runtime.rs:632-641`), restoring the `DONE_SCAN_OVERLAP` invariant. `incremental_done_scan_matches_full_scan` was extended with a 13-digit case fed in two chunks; verified to fail without the fix (full scan returned `Some((0,28))`) and pass with it (final `Some((29,45))`). |
| 3. `boot_scan` dead-code warning | `runtime.rs` | Fixed: `#[cfg(test)]` (`runtime.rs:1691`); the dead-code warning is gone. |
| 4. Allocate-before-validate in `encode_put_image_bgra` | `presenter.rs` | Fixed: the input length is validated with checked arithmetic before allocating (`presenter.rs:471-483`). Test `bgra_fast_path_rejects_short_input_before_allocating` (`presenter.rs:2012`) uses 65535x65535 and a 4-byte slice. Honest note: under Android's overcommit the old code also survives that test here, so the test discriminates on constrained/32-bit targets rather than on this device. |

Line numbers are anchors, not exact positions.

Deliberately not fixed (documented):

- The viewer rate-limit policy question and the length-only rotation detection
  need a policy/design decision; both are pre-existing/unchanged.
- The Attach Ctrl-D inline close is a no-op refactor (an Attach client can
  never hold the exec slot).
- `exec_busy` in the `child_exited` teardown loop is irrelevant because
  `cleanup()` drops all clients next.

---

## 5. Regression test commands and exact outcomes

All commands were run from the repository root unless noted. Environment:
Termux on Android, `$PREFIX`-based toolchain, rustc/cargo 1.100.1.

### 5.1 Formatting

VERIFIED: no `rustfmt.toml` exists (formatting is not configured).

```
cd rust && cargo fmt --check
```

- Result: **FAIL** - 402 diff hunks across 21 files. This is pre-existing and
  widespread. Nothing was reformatted.
- All five touched files were already unformatted at HEAD; hunks now vs at
  HEAD: `display.rs` 21 (21), `presenter.rs` 21 (16), `runtime.rs` 10 (9),
  `store.rs` 17 (16), `vhost_gpu.rs` 29 (27).

### 5.2 Compile check

```
cd rust && cargo check --all-targets
```

- Result: **OK**, 0 errors, 22 unique warnings (never-used style). All are in
  files/lines untouched by the diff or pre-existing: `vk.rs` 8, `util.rs` 6,
  `runtime.rs` 3, `gpu.rs` 2, `cli.rs` 2, `store.rs` 1. None are in
  `display.rs`, `presenter.rs` or `vhost_gpu.rs`.

### 5.3 Test suite

```
cd rust && cargo test
```

- Result: `test result: ok. 299 passed; 0 failed; 4 ignored` in 89.90 s - the
  historical baseline holds exactly.

Targeted results:

| Module | Result |
|---|---|
| runtime | 27 passed |
| store | 20 passed, 1 ignored |
| presenter | 19 passed, 1 ignored |
| vhost_gpu | 19 passed |
| display | 38 passed |

The 4 ignored tests are ignored for environment reasons: a 16 GiB sparse
image, populating from the base rootfs, a bare timing test, and a network
manifest.

Clippy was skipped: it would recompile all dependencies under the clippy
driver, which is not justified on this device.

### 5.4 After the fix round

VERIFIED:

- `cargo test --bin uml4t runtime` -> 28 passed, 0 failed, 0 ignored, 1.09 s
  (the filter also matches a few gpu tests).
- `cargo test --bin uml4t presenter` -> 20 passed, 0 failed, 1 ignored, 1.67 s.
- Full `cargo test` -> 301 passed, 0 failed, 4 ignored; 84.17 s test time
  (5m28s wall including compile). The baseline was 299 passed + 4 ignored:
  +2 new tests, with one existing test extended in place.
- Warnings: the normal build has 18, all pre-existing dead-code items and none
  from these changes; the test build adds only pre-existing
  `unused_mut`/unused-variable and `vk.rs` warnings.

---

## 6. Per-instance `seccomp_spin` validation

VERIFIED, using an isolated temporary store: the real `umm` instance was
untouched and instance B's config sha256 was unchanged.

- `seccomp_spin` is **not** a manager config key. It rides inside the
  per-instance `backend.kernel_args` string. The 10 us default is a UML
  kernel default, not a manager default.
- Setting instance A's `kernel_args` to `"seccomp_spin=50"` persisted across a
  fresh process, while instance B's config stayed byte-identical.
  **Per-instance isolation: PROVEN.**
- `kernel_args` is a free-form string with **no validation**:
  `"seccomp_spin=abc"` is accepted. By contrast, `backend.io_cache` is
  range-validated: 4 was rejected with "must be between 8 and 4096 MB", 256
  was accepted.
- `config validate` passes.
- `kernel_argv` applies each instance's own config (`store.rs:1100`,
  `1189-1193`; `main.rs` loads the named instance), with unit tests at
  `store.rs:1495`, `1507`, `1524`. Line numbers are anchors, not exact
  positions.

---

## 7. Display/runtime validation and explicitly unvalidated areas

### 7.1 VERIFIED checks

- **Live Termux:X11:** `__presenter :0 --size 640x480 --pattern` exited 0 in
  0.030 s.
- **Unavailable server `:99`:** exited 1 in 0.025 s with
  `Error: no X11 socket for display :99 ...` - clean failure, no hang.
- **Disconnect:** a streaming presenter was killed when the X server was
  SIGTERMed. It exited within 15 s with exit 1 and
  `X11 write failed: Broken pipe (os error 32)` - no hang, no spin.
- Cleanup was done: no presenter or X server was left running.
- Cosmetic nit: in Termux, the `:99` message lists the same candidate path
  twice.

### 7.2 UNVALIDATED areas

- Guest-driven display (needs a guest kernel built with the display symbols).
- Extended display stress: long-run refresh/tearing behavior.
- Every input mapping.
- Presenter CPU under a continuously redrawing guest (R5).
- The display idle-sleep path (live-only; no automated test).
- Battery/thermal/power impact of any of this - telemetry is unavailable on
  this device (see Phase 5).

### 7.3 Subcommand test matrix

VERIFIED: UML4T 2.1.0 debug build, 99 numbered entries: **98 PASS, 1 FAIL,
0 SKIP**, plus one supplementary SKIP - the x11/display guest leg, because no
X display was used during the matrix (its help/usage path is covered by
`uml4t help`).

Groups (all PASS):

- **version variants:** `-v`, `-V`, `--version`, `version`, `version --json` -
  all 2.1.0 with kernel+arch JSON.
- **help:** top-level, `help network`, `help network forward`.
- **bare group invocations:** network, network forward, config, profile,
  storage, instance, system, backend - exit 2 with full subcommand listings
  (backend says no subcommands in this build).
- **completion:** bash (`bash -n` clean), zsh, fish.
- **doctor:** all checks ok.
- **error paths:** unknown command (exit 2), `info` nonexistent (exit 1),
  missing-arg usage (exit 1).
- **global flags:** `--json ls`, `--no-color --ascii version`, `--quiet
  version`, `--dry-run config set` - with verification that `umm` was
  unchanged and its config sha256 identical.

Disposable instance `p6test` (384M, 1 vCPU, 1G disk, SSH 22999):

- create/ls/`ls --json`/info/stats/`stats --json`;
- config show/get/set/validate/migrate/reset (reset restores defaults
  including `ssh_port` 22015 - values re-applied afterwards); invalid key
  rejected;
- profile list/show/save/apply/delete (6 builtins);
- network inspect/dns/forward add/list/rm (18080->80 round-trip) plus
  bad-spec and missing-forward errors;
- storage usage/`usage <name>`/grow 1G->2G (fsck ok);
- export (44.6 MiB, ~7 min gzip on device) and backup (~9 min);
- start (boot, login prompt), `logs -n 5`, stats running, ssh (`uname`
  aarch64, `nproc` 1, Ubuntu 26.04.1), console (Ctrl-D detached cleanly),
  restart, stop (clean);
- `repair --fsck` repaired 2 issues after the non-clean cycle (free blocks
  count, filesystem not clean) - plausible, not a defect;
- reset --force; rename; import; restore; rm of all three; final `ls` shows
  only `umm`, `umm` config byte-identical, scratch dirs and backup archive
  removed, no stray processes, wake lock released.

**The one failure (fixed and verified):** `uml4t exec p6test 'echo hi'` while
the guest sat at the login prompt printed `[uml4t: exec timed out]` after
~70 s and did NOT run the command, but the CLI exited 0, masking the failure.
The underlying timeout at a login prompt remains a documented design
limitation (exec needs a logged-in console shell); only the misleading zero
exit status was a code defect. It is fixed: `rust/src/runtime.rs` now writes
`EXEC_TIMEOUT_MSG` (`:23`, `:1463`), `exec_in` scans the stream with
`ExecTimeoutScan` (`:2166-2199`, bounded tail, no full buffering) and returns
exit 1 when the timeout marker was seen (the success and output-limit paths
still return 0; the client-side 70 s deadline path already returned 1).
Three new tests cover it: `exec_timeout_scan_detects_marker_across_chunks`,
`exec_timeout_scan_ignores_other_messages`, and
`exec_exit_status_reports_timeout` (end-to-end against a fake supervisor Unix
socket, no guest boot). Full suite after the fix: 309 passed, 0 failed,
4 ignored (99.06 s). Final release build: `cargo build --release` exit 0 in
2m37s; binary 5,754,064 bytes, sha256
`f300bf43c47e6b6dd20dd91a23ff977e87b6bdca0b033ff532209b39532a4e3d`;
`uml4t version` prints 2.1.0.

Memory: MemAvailable 1.38 GB before boot, 1.40 GB during, 1.29 GB after stop;
no OOM/LMK; one guest at a time.

Raw logs: `bench/results/phase6/subcommands/matrix.log` (every command, exit
code and output) and `help.txt`.

---

## 8. Remaining known risks and limitations

- The four fix-round findings (R1, R2, N1 and the `exec_busy` bug) are fixed
  and verified (section 4).
- R3 (boot markers split across ticks) and R4 (`read_log_since` length-only
  replacement detection) remain open; neither is a confirmed live failure.
- R5: the CPU cost under a continuously redrawing guest has not been measured.
- No power/thermal/battery measurement is possible on this device; no power
  claim is supported.
- Formatting has no baseline: `cargo fmt --check` fails across the tree
  (pre-existing), so formatting cannot gate a change.
- Clippy was not run in this environment.
- The display checks are one X server session; they do not cover guest-driven
  display or long-run stress.
- `kernel_args` is unvalidated free text (section 6), so a malformed value is
  accepted silently.

---

## 9. Recommended next steps

Ordered:

1. If/when kernel-side thread scaling becomes a goal: write the multi-stub
   design prerequisite (per-stub TLB sync, signal targeting, lifetime) and a
   diagnostic-counter CI build proposal (needs approval).
2. Re-run `seccomp_spin` at V50 with more reps if a default-change proposal is
   ever desired (approval required).
3. Human/guest-driven display validation once a display-enabled guest kernel
   is available.
4. Optional cleanup of the repo-wide rustfmt deviations (separate change,
   would touch many files).

---

## 10. Final disposition

**CONDITIONALLY READY** for the current use.

Evidence: no blocker in the review; 309 passed / 0 failed / 4 ignored tests;
per-instance `seccomp_spin` isolation proven; display/runtime failure paths
(unavailable server, mid-stream disconnect) exit cleanly without hangs; the
exec exit-status defect is fixed and verified (section 7.3); release v2.1.0 is
published (section 10.1); no default was changed; all pre-existing work was
preserved; no commits or pushes were made by this readiness work.

Conditions and limits (explicit):

- The cross-vCPU syscall penalty remains unexplained.
- Thread-parallel scaling is limited by the source-verified per-mm stub
  serialization; a kernel redesign (options A/B/C) stays deferred.
- `seccomp_spin=50` is opt-in for pipe/IPC only (the evidence for
  syscall-thread mixes is mixed) and the global default stays 10 us.
- Guest-driven display, extended display stress/tearing and full input
  mapping remain unvalidated (presenter-level display was validated by the
  user in Phase 5).
- No battery/thermal/power claim is supported.
- Formatting is repo-wide non-conforming, but that was pre-existing and is
  not enforced (no rustfmt config).

### 10.1 Release

Release v2.1.0 was published:
https://github.com/ProSteve123GH/uml4t/releases/tag/v2.1.0 , published
2026-12-19T11:59:24Z and marked Latest, with assets `uml4t` + `SHA256SUMS`,
built by `.github/workflows/release.yml` (run 50484407281, success; the branch
`build.yml` run 50484062447 also succeeded). The annotated tag `v2.1.0` (tag
object `a1f927d3781adff8e770d2ee35706aadb1afb7cb`) dereferences to commit
`d5e124111233a8038a6446c5c0c81623c6b8edc6` ("Release 2.1.0: group help, exec
exit status, display fast path, kernel_args, benchmark harness and
investigation docs"). The release asset is CI-built for aarch64-linux-android
with NDK r27c; its hash is not claimed to match any local build.

---

Status: documentation only. No commits, no pushes.
