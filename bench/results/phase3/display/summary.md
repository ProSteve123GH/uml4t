# UML4T display validation - Phase 3 (Termux:X11 presenter)

Analysis of the interrupted measurement run. The full matrix (24 runs) had already
been captured in `matrix.tsv`; nothing was re-measured. No UML guest was booted.

## Environment

| item | value |
|---|---|
| Device | Samsung Galaxy Tab SM-X230, Android 16, aarch64, 8 cores, ~5.8 GB RAM, Termux, no root |
| Binary | `rust/target/release/uml4t`, sha256 `b97281fae6e4e18ea0b4e58f238ef00c6fffa49f60be6a349861dfb579f39fe5` |
| Build | release profile: opt-level 2, thin LTO, strip (current tree) |
| X server | Termux:X11 `termux-x11 com.termux.x11 :0`, pid 4757, socket `/data/data/com.termux/files/usr/tmp/.X11-unix/X0` |
| Harness | `run_matrix.sh` -> `matrix.tsv` (24 rows), per-run logs in `logs/` |
| MemAvailable | ~1.4 GB during analysis |

All 24 runs connected to the live X server and exited 0 (`matrix.tsv` column `exit`).
The server was reachable for every run; no results are synthesized.

Stream mode = `--fps 60 --frames 300` (target: 300 frames at 60 fps = **5.0 s minimum**).
Pattern mode = `--pattern` (draws one static frame, flushes, exits).

## Results (median of 3 reps, min-max wall in parentheses)

### Stream (300 frames @ 60 fps target)

| size | wall s | user s | sys s | CPU s | wait s (wall-CPU) | eff. fps 300/wall (min-max) | CPU ms/frame |
|---|---|---|---|---|---|---|---|
| 640x480   | 6.028 (5.380-6.422) | 1.074 | 0.651 | 1.725 | 4.303 | **49.8** (46.7-55.8) | 5.75 |
| 1280x720  | 6.141 (5.890-7.152) | 2.407 | 1.472 | 3.879 | 2.262 | **48.9** (41.9-50.9) | 12.93 |
| 1280x1024 | 8.006 (7.889-9.399) | 3.386 | 2.195 | 5.574 | 2.447 | **37.5** (31.9-38.0) | 18.58 |
| 641x481   | 7.730 (7.495-8.117) | 1.092 | 0.649 | 1.730 | 6.010 | **38.8** (37.0-40.0) | 5.77 |

In-loop per-second stats printed by the presenter (all 12 stream logs, 300 frames each):

| size | window fps range | worst p99 frame |
|---|---|---|
| 640x480 | 55.4-60.6 | 64.21 ms |
| 1280x720 | 39.6-59.8 | 71.82 ms |
| 1280x1024 | 39.5-44.4 | 79.27 ms |
| 641x481 | 54.1-63.0 | 70.84 ms |

### Pattern (single static frame)

| size | wall s (median, min-max) | user s | sys s |
|---|---|---|---|
| 640x480   | 0.110 (0.016-0.138) | 0.004 | 0.014 |
| 1280x720  | 0.144 (0.112-0.151) | 0.007 | 0.018 |
| 1280x1024 | 0.161 (0.128-0.504) | 0.012 | 0.013 |
| 641x481   | 0.149 (0.126-0.151) | 0.006 | 0.008 |

Pattern wall time is dominated by waiting for the first Expose event (CPU is only
14-25 ms including connection setup), so it measures startup latency, not throughput.
It is noisy (0.016-0.504 s).

## Interpretation

**Which sizes sustain 60 fps.** None locks 60 fps for all 300 frames, but they fall
into clear tiers:

- **640x480** - closest. In-loop windows stay at 55.4-60.6 fps; effective 46.7-55.8.
  Mostly 57-60 with occasional hitches (p99 up to 64 ms).
- **1280x720** - mixed. Many windows at 56-60, but frequent dips to ~40 fps
  (p99 up to 71.8 ms); effective 41.9-50.9.
- **641x481** - the in-loop windows look fine (54.1-63.0) yet effective fps is only
  37-40: the loss happens outside the frame loop (see below), not while drawing.
- **1280x1024** - never reaches 60. Every window is 39.5-44.4 fps, effective 31.9-38.0,
  wall 7.9-9.4 s vs the 5 s target. CPU/frame is 18.58 ms, already over the
  16.67 ms frame budget, so this size **cannot** hit 60 fps on this device
  regardless of the X server.

**Is the X round-trip/flush still a measurable bottleneck?** The `wait` column is
wall minus client CPU; it contains the deliberate 60 fps pacing sleep, any blocking
in the X socket writes (the presenter retries with 1 ms sleeps when the server does
not drain), and the final flush.

- **1280x1024**: despite being CPU-bound, there is still 2.4 s (median; up to 3.8 s)
  of non-CPU time. When a frame is already over budget the pacing sleep is skipped,
  so most of that gap must be waiting on the X server (write backpressure / final
  flush) plus setup. This is a real, measurable X-path cost.
- **641x481**: 6.0 s non-CPU gap with only 1.73 s CPU. The stats windows account for
  ~5.3 s; 2.2-2.8 s is spent outside the frame loop, versus 0.4-1.3 s at 640x480 with
  identical CPU cost. Same pixel volume, same client CPU, ~2.4 s more wall:
  the most plausible explanation is a server-side slow path for the odd 641 width
  (unaligned pixmap rows) or socket backpressure. The data cannot distinguish these,
  but the penalty is size-dependent and not client CPU.
- **640x480 / 1280x720**: most of the gap is the intended pacing sleep. The excess
  over the 5 s target is +0.4..+1.4 s and +0.9..+2.2 s respectively (startup, hitches,
  flush).

**CPU cost per frame** (stream, amortized): 5.75 ms (640x480), 12.93 ms (1280x720),
18.58 ms (1280x1024), 5.77 ms (641x481), against a 16.67 ms budget. Only 1280x1024
exceeds it. 641x481 costs the same CPU as 640x480.

## Visual correctness - not assertable by the agent

I cannot see the screen. Timing data and exit codes say nothing about channel order,
tearing, stale regions or input responsiveness. Every run exiting 0 only proves the
X server accepted the requests without protocol errors.

### Manual check (exact commands)

```bash
# start a fresh server (the one used for the measurements was stopped after analysis)
termux-x11 :0 &
# open the Termux:X11 app on the device so :0 has a viewer
export DISPLAY=:0
cd /data/data/com.termux/files/home/uml4t

# animated stream: 600 frames = 10 s at 60 fps
rust/target/release/uml4t __presenter :0 --size 1280x720 --fps 60 --frames 600
rust/target/release/uml4t __presenter :0 --size 640x480 --fps 60 --frames 600
rust/target/release/uml4t __presenter :0 --size 1280x1024 --fps 60 --frames 600
rust/target/release/uml4t __presenter :0 --size 641x481 --fps 60 --frames 600

# static pattern: draws once and exits (the window closes immediately - watch while it runs)
rust/target/release/uml4t __presenter :0 --size 1280x720 --pattern
```

### What to look for

- **Channel order**: the eight bars must read, left to right: white, yellow, cyan,
  green, magenta, red, blue, black. Red where blue should be (or vice versa) means
  an RGBA/BGRA swap.
- **Animated stream**: a black square bounces diagonally over the bars, with a white
  horizontal line at 3/4 height. Check for a horizontal seam across the square
  (tearing), leftover square ghosts (stale regions / missing damage), and smooth
  motion. Brief stutters are expected (p99 hitches of 60-80 ms were measured);
  multi-second freezes are not.
- **Static pattern**: white 2 px border, color bars on the top half, smooth
  black-to-white grayscale ramp left-to-right on the bottom half.
- **Geometry**: the window should appear at exactly the requested size, including
  the odd 641x481.
- **Input**: the standalone presenter only drains input events - key/button/motion
  produce no visible feedback, so true input responsiveness needs the full uml4t
  display path with a VM and cannot be checked here. You can check that the animation
  keeps running while you tap/type on the window, and that Ctrl-C stops it cleanly.

## Cleanup

- Stopped the inherited Termux:X11 server: `kill 4757`; `ps -p 4757` is now empty and
  no `termux-x11` process remains.
- The stale socket `/data/data/com.termux/files/usr/tmp/.X11-unix/X0` is left behind
  (removing it was rejected by the sandbox permissions). It is harmless; the next
  `termux-x11 :0` recreates it.
- No other X server existed or was touched - :0 was the only display.

## Log anomalies

None. All 24 rows exit 0; each of the 12 stream logs contains exactly 300 frames;
no X11 error lines or program stderr in any `.time` file; no truncated logs.
Pattern runs print nothing by design.
