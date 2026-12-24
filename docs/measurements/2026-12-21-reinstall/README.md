# 2026-12-21: after the desktop was reset (games reinstalled), scan counter before queries

Desktop (Ryzen 5 1600X, kernel 7.2.15, NVIDIA 580.178.04 on the hub) lost its games and Wine prefixes and was reinstalled; the hub was restarted. ICD 0.3.82 + counter (0.3.83).

## Counter: is the command batch ever empty when a pure query is sent?

Idea: skip the scan of application writes before a synchronous query when no command is pending (nothing the query could depend on). Previous unconditional skip (`GPU_ICD_QUERY_NOSCAN`) hung Cyberpunk 3/3 because the pending batch (with `vkQueueSubmit2`) travels in the same round trip and needs the application's memory writes first.

Measured (Cyberpunk 2077 benchmark, `GPU_ICD_STATS=1`):

| run | scans before a query with a non-empty batch | with an empty batch | mean scan cost |
|---|---|---|---|
| 1 (cold shader cache) | 59 414 | **0** | 1.58 ms |
| 2 (warm) | 63 816 | **0** | 1.31 ms |

Result: the batch is never empty at that point, so a "skip when empty" variant has nothing to skip. **Rejected after measurement.** The scan itself remains the biggest single cost under the instance lock (about 83-94 s summed over threads per ~65 s benchmark), so the next direction is making the scan cheaper (narrower ranges, cheaper dirty tracking), not skipping it.

## Cyberpunk 2077 benchmark (Low preset, 1920x1080 fullscreen)

| run | FPS avg | min | max | frames |
|---|---|---|---|---|
| 1, cold NVIDIA/vkd3d shader cache | 31.2 | 21.2 | 47.6 | 2028 |
| 2, warm cache | **39.3** | 25.8 | 57.2 | 2556 |

The 39.3 FPS is well above 31.5-33.2 of 2026-11-22; the setup changed (fresh Wine prefix, kernel 7.2.15), so the cause is not attributed to any code change. Needs a repeat before it is quoted as an improvement.
- Test `thunk_passes_more_than_six_integer_arguments_in_order` failed in release after the toolchain update (rustc 1.100.1): LLVM saw the constant test function called through a mismatched signature and dropped stack arguments. `call_thunk` is now `#[inline(never)]` with `black_box` on the pointer (production pointers come from dlsym and were never affected).

## Repeat baseline and hot/cold A/B (Cyberpunk, Low, 1080p, warm cache) - 2026-12-21/22

`vm.unprivileged_userfaultfd=1` set on the desktop (`/etc/sysctl.d/99-gpu-hub.conf`; it was lost with the reset).

| run | FPS avg | min | max | scan time under lock (ms) |
|---|---|---|---|---|
| baseline b1 / b2 / b3 | 36.9 / 39.0 / 38.8 | 23.4-25.3 | 56.4-59.6 | 77k / 71k / 80k |
| `GPU_ICD_HOTCOLD=1` (hc1) | 40.5 | 26.1 | 62.1 | 54k |
| baseline (base1) | 40.2 | 26.6 | 61.1 | 54k |
| `GPU_ICD_HOTCOLD=1` (hc2) | 40.2 | 26.1 | 61.1 | 56k |
| baseline (base2) | 40.3 | 26.0 | 61.2 | 56k |

Result: the new baseline is stable at about 38-40 FPS (it rose over the first runs as shader caches warmed). Interleaved A/B shows hot/cold at 40.5 / 40.2 vs baseline 40.2 / 40.3: **no effect**, and the scan time is equal in both variants (54-56 s), so the scan does not limit FPS here either. This repeats the 2026-11-20 finding on the new setup. Making the scan cheaper is therefore not the next lever; the remaining cost is game code, ICD encoding and kernel work in the game threads.

## Night of 2026-12-22: where the Cyberpunk frame time goes (target was +50 %; not reached)

All runs: Cyberpunk 2077 benchmark, Low, 1920x1080 fullscreen, warm caches, ICD 0.3.83-0.3.84.

### Debug overhead (as requested: "remember the influence of debug on the benchmark")
Interleaved A/B with and without `GPU_ICD_STATS`, `GPU_ICD_PTRACE`, `GPU_ICD_LOG`: debug 39.7 / 40.5, clean 40.4 / 40.3 FPS: **no measurable client-side effect**. `GPU_RENDERD_STATS` on the hub seems to cost 3-5 % (38.3 with it vs 39.6-40.2 without; clean baseline after switching it off: 39.8 / 39.6), so server statistics are kept off for FPS numbers.

### Native reference at the same preset (GTX 1080 Ti, same desktop): 88.5 FPS (min 67.0, max 114.6)
Per-thread CPU (thread sampler): native `GameThread` 101 % (saturated, ~11 ms/frame, it is the bottleneck), `redDispatcher*` 577 % in total. Through our ICD at 40 FPS: `GameThread` 77 % (not saturated: it waits), 11 `redDispatcher*` at 55-61 % each, `gpu-icd-frame0/1` 19 % each, `gpu-icd-video` 24 %. Game worker threads spin (a single JIT loop at 0x143ac8ee3..f05 dominates their samples), so their CPU time is not a measure of useful work.

### Profile (perf, 25 s, 169k samples)
76 % game code (Wine JIT), 12.4 % kernel, 4.6 % `libgpu_icd`, 3.1 % libc. The ICD itself is a small part of the CPU.

### Hypotheses measured and rejected
| hypothesis | experiment | result |
|---|---|---|
| scan of app writes limits FPS | `GPU_ICD_HOTCOLD=1`; `GPU_ICD_PRESCAN=1` (scan time under the lock 74 s -> 39 s) | FPS unchanged (40.5/40.2 vs 40.2/40.3; 38.2/37.4 vs 38.4/38.3) |
| scan is skippable when the command batch is empty | counter | batch was empty 0 times in ~64 000 scans before queries |
| server (hub) is the bottleneck | server statistics | control thread busy ~40 %, command handling 37 s + memory writes 16 s + frame encode 19 s per ~210 s, submit completes in 0.41 ms |
| game threads and ICD threads fight for cores | `taskset` on the game: 12 / 10 / 8 / 6 CPUs | 39.4 / 37.8 / 36.9 / 33.5-34.3 FPS: fewer CPUs is monotonically worse, no contention gain |
| CPU clock is low | frequency sampling | 3.6 GHz all cores (boost limit 4.1), at most a few percent |
| latency of server replies limits FPS | server-side artificial delay per query (`GPU_RENDERD_DIAG_QUERY_DELAY_US`, diagnostic): 0 / 150 / 300 / 600 us -> 40.2 / 31.5 / 25.2 / 16.6 FPS | the frame time grows by 46 x delay: this only shows that the control stream is sequential (the sleep blocks the whole stream), **it does not locate the critical path**; inconclusive by design |

### Round trips by command (one benchmark run, 8465 frames in the log)
`vkWaitSemaphores` 262 356 (84 %), `vkGetDescriptorEXT` 43 658 (image descriptors; buffer and texel descriptors are synthesized locally), everything else < 1 000 each. The `redDispatcher*` threads block on `vkGetDescriptorEXT` about 3 500 times each for about 7 s per thread (about 1.9 ms per query).

### Open
The frame is not limited by the scan, the server, the clock or core contention. A descriptor-token scheme (client writes a token into the descriptor memory, the server substitutes the real descriptor when the memory is written) would remove the 43 k blocking queries; expected gain is bounded by the ~7 % blocked time of the dispatcher threads, so it is not a path to +50 %.

### Day 2 (2026-12-22, later): wait chain decomposition, still no lever
Run with `GPU_ICD_STATS=periodic` (39.8 FPS, clean 39.6-39.8 earlier), whole run 9 864 frames:
- Real TCP ping-pong desktop<->hub (32-byte messages, NODELAY): **p50 54 us** (ICMP shows 340 us, misleading). Both NICs igc 2.5 GbE, direct link: the network RTT is not the cause of the multi-ms waits.
- Blocking `vkWaitSemaphores`: 82 373 of 288 731 (the rest return early); each costs 4.7 ms in total on the calling vkd3d thread: 0.9 ms `exec_begin` under the instance lock (scan before the pending batch, 1.2 ms per scan, 61.8 k scans, never with an empty batch), 3.2 ms waiting for the reply (0.77 ms of it waiting for its turn behind other replies), 0.5 ms lock wait at finish. They run on `vkd3d_fence`/`vkd3d_queue`/`vkd3d-swapchain` threads, not on GameThread (64 blocking waits there).
- 80 591 waits cannot return early because `hot` windows (HOTCOLD) are attached; with HOTCOLD off they return early (measured neutral earlier).
- `vkGetDescriptorEXT`: 43 518 server queries, descriptor cache hits 1 (every view is unique); 2.7 ms avg per query, of which ~1.2 ms is the scan before the query. `GPU_ICD_DESC_PREFETCH` and `GPU_ICD_DESC_CHAN` already exist and were measured neutral/negative (2026-11-19, 2026-11-22), so the token scheme would most likely be neutral as well.
- Server side per command: 0.2-1.3 us (CmdDraw*, binds), `vkQueueSubmit2` 10.7 us, so replay speed is not the limit.
- Frame delivery: submit->display latency 13 ms avg, game throttling 0 ms: the video path does not gate the game.
- GameThread profile (perf, 169 k samples earlier): mostly kernel `getrusage`/`sched_yield`/`PeekMessage` spin: it is waiting for other threads, so it is not the saturated thread it is natively.
Conclusion: the critical path is a chain of dependent game-thread hand-offs whose individual latencies we have inflated; none of the candidate levers (scan, server, network, descriptors, clock, cores) moves FPS on its own. Everything is documented; next candidate is a tracing build that timestamps each hand-off (fence signal -> game wake-up) to find which dependency chain sets the 25 ms.

### Day 2, experiments after the decomposition (Cyberpunk, Low, clean unless noted)
| experiment | result |
|---|---|
| 720p instead of 1080p (`UserSettings.json` Resolution) | 39.6 FPS vs 39.8: **resolution independent**, so GPU, video encode/decode and wire transfer of frames are not the limit; CPU/latency bound |
| `GPU_ICD_DESC_PREFETCH=1` (G1) with stats | 39.7 FPS; 80 170 speculative queries sent and cached, **cache hits still 1**: 27 199 of the game's queries hit a view whose prefetch had not arrived (`G1 debug`: no cache key contains the view at query time). The game queries a view microseconds after creating it, so a speculative query cannot beat the real one |
| `GPU_ICD_DESC_PREFETCH=1 GPU_ICD_DRAINER=1` (new: `gpu-icd-drain` thread reads deferred replies as they arrive instead of waiting for the next blocked thread) | 39.0 FPS (no gain; still 27 798 same-shape misses): the race is on the request side (view creation is still in the unsent batch), not on the reply side. Kept as an opt-in flag, off by default |
Server accounting from the November log (cumulative, 1.89 M batches): `cmds` 228 us per batch, `memwrite` 103 us per write; with ~19.6 batches and ~19 memory writes per frame that is about 6.5 ms of serial control-thread work per 25 ms frame.

### Day 2 (late): timeline window on the current build (`GPU_ICD_TIMELINE=100`, 38.7 FPS with diagnostics)
864 ICD calls in a 350 ms window (about 14 frames), by thread (time inside ICD calls / instance-lock wait): `vkd3d_fence` 551 / 160 ms (158 % of the window: two fence threads), `redDispatcher*` 482 / **298 ms**, `vkd3d_queue` 362 / 155 ms, `vkd3d-swapchain` 86 / 14 ms, `GameThread` 16 / 16 ms (13 calls).
- The global instance lock is waited on for **643 ms in a 350 ms window**: on average 1.8 threads are queued on it.
- Calls that do no network work are dominated by lock wait: `vkResetCommandPool` 143 ms of which 120 ms lock, `vkEndCommandBuffer` 91 / 75, `vkQueueSubmit2` 92 / 76, `vkGetDeviceImageMemoryRequirements` 60 / 52.
- `redDispatcher11` sits inside ICD calls for 79 % of the window (the other dispatchers 4-12 %): resource creation and queries, serial; probably a streaming or setup job.
- `GameThread` is in ICD calls only 5 % of the time and only waits for the lock.
Reading: the lock is a real serialization point (the same picture as on 2026-11-19), but earlier attempts to shorten its hold time (prescan 74 -> 39 s, 3 repeats) did not move FPS, so either the lock-holding calls are not on the critical path or the remaining hold time is still enough. Not proven either way. The next real experiment would be to take the cheap calls (`vkResetCommandPool`, `vkEndCommandBuffer`, `vkQueueSubmit2`) off the global lock (per-command-pool and per-queue locking), which is a larger refactor.

### Day 2 (night): is the instance lock on the critical path? (Cyberpunk, Low, 0.3.94 + diagnostics)
**Sensitivity test** (`GPU_ICD_DIAG_LOCKHOLD_US`, spins that long under the instance lock at every locked entry): 0 us -> 39.1 FPS, **50 us -> 27.7 FPS** (frame +10.4 ms, about 200 locked entries per frame on the path). (A first sweep was spoilt because a background copy of the script ran concurrently with my foreground runs; it was discarded and redone one run at a time.) So lock hold time matters a lot.
**But removing the cheap entries does not help** (`GPU_ICD_LOCKLESS`: `vkEndCommandBuffer` and `vkResetCommandPool` record into a separate per-instance queue that the next `lock_state` merges into the batch; ordering kept, flush at the batch threshold):
| mode | FPS |
|---|---|
| baseline (0 / 0 / 0 us hold) | 39.1, 38.6 |
| `LOCKLESS=2` (End only) | 39.4 |
| `LOCKLESS=3` (Reset only) | 38.3 |
| `LOCKLESS=1` (both) | 33.0, 33.3, 33.0 (try_lock flush), **34.4** (blocking flush at the threshold) |
With both, the lock wait of the dispatchers is gone (total wait 410 s -> 175 s in the log) but each blocking wait holds the lock longer (exec_begin 924 -> 1186 us, because the bigger merged batch is flushed inside it) and FPS drops 12-15 %. Reading: the entries that matter are the long holders (blocking waits: scan + flush under the lock, ~80 % of all hold time), not the cheap ones; the cheap entries merely queue behind them. The option stays in the code, off by default. The real lever is the hold time of `vkWaitSemaphores` (about 0.9-1.2 ms per blocking wait, 82 k per run): scan and send must leave the lock without breaking the order guarantee (writes before the batch that contains the submit).

Other finding: the hub `gpu-renderd` was killed by SIGSEGV on 2026-12-21 21:06 UTC (journal); cause not yet analysed.

### Day 3 (2026-12-23): where the lock sensitivity comes from (Cyberpunk, Low, 0.3.96)
- `GPU_ICD_DIAG_LOCKHOLD_US=50`: all entries 27.7 FPS; only `vkWaitSemaphores` 36.8; only the other ~108 entries/frame 32.1 (baseline 39.1). The loss is additive in the number of entries x injected time (~108 x 50 us = 5.4 ms = 7 FPS), not tied to the blocking waits.
- Reading: a real cheap entry holds the lock only a few us, so removing it (LOCKLESS) saves nearly nothing, while the synthetic 50 us is 10x more than a real hold. The sensitivity test therefore does NOT show that the lock is the limiter at real hold times. Honest conclusion: the global lock is not the lever; hunting for more lock-free calls is not worth it.
- Scan cost: `PAGEMAP_SCAN` walks on average 291 MiB of used extents per call (406 us/call, 6 regions found). With `GPU_ICD_HOTCOLD=1`: 15 MiB/call, 27 us/call, scan time 74 s -> 56+12 s; FPS 39.3 (unchanged). The scan is not the limiter either.
- Brainstorm (DeepSeek v4-pro, two rounds; gpt-oss on .11 only invented non-existent env vars): nothing new beyond ideas already tested (descriptor tokens, scan out of the lock, separate query stream). Untested leftovers: delay only the reply path of blocking waits (dependency-chain hypothesis), descriptor tokens, 32-bit ICD.
- **Dependency-chain test** (`GPU_ICD_DIAG_WAITDELAY_US`, `GPU_ICD_DIAG_DELAY_CMD`: spin after the reply arrives, outside the lock): delaying every blocking `vkWaitSemaphores` by 200 us -> 39.5 FPS, by 1000 us -> 39.1 (baseline 39.1; 82 k waits x 1 ms = nothing). So the blocking waits (fence/queue threads waiting for the GPU) are NOT on the critical path.
- Same test on remote `vkGetDescriptorEXT` replies (~4.4 per frame): 300 us -> 38.9, 1000 us -> 39.1, **5000 us -> 29.9**. The game tolerates about 1 ms of extra latency per descriptor query (other dispatcher threads absorb it) and loses ~10 ms/frame at 5 ms. The real query latency (~2.7 ms) sits past the knee, so removing the remote descriptor round trips (token scheme) is the one remaining lever with a measurable sensitivity; expected gain a few FPS at most.
- **Upper-bound attempt** (`GPU_ICD_DIAG_FAKE_DESC=1`, remote descriptor queries answered with zeros, picture wrong): 27.8 FPS, i.e. WORSE than 39.1. Inconclusive as an upper bound (broken descriptors change what the GPU does), so it neither supports nor rejects the token scheme. The token scheme stays untested.
- 32-bit ICD (idea W1): rust target `i686-unknown-linux-gnu` is not installed, and the codec assumes 64-bit pointers/struct layouts when decoding application structs, so a 32-bit build is a multi-day port, not a quick job. Not started.
- **`GPU_ICD_DESC_CHAN=1` re-measured on 0.3.98** (interleaved, no diagnostics): on 40.46 / 40.00 FPS, off 39.71 / 39.65. A consistent but small +1.0 FPS (+2 %); the earlier "neutral/negative" verdict (November) no longer holds. Token scheme judged not worth its cost: the channel path already skips the memory scan, and the token path would need server-side patching across seven write variants plus the "last sent" mirror.
- Further `DESC_CHAN` runs: 41.3 (log on), 39.6 (as default). Four on-runs average 40.4 vs two off-runs 39.7: the +1 FPS is within run-to-run noise (+-1), so it is NOT confirmed. DESC_CHAN stays OFF by default (a default flip was tried and reverted in the same session).
- **BUG: `GPU_ICD_DESC_CHAN=1` hangs Shadow of the Tomb Raider (DX12) on the second benchmark scene** (2026-12-23). Network 0 %, hub idle (renderd 3.5 % CPU), the game process asleep; gdb on the client shows 6 threads blocked in `Pending::receive -> link::Shared::recv_at` inside `vkGetDescriptorEXT` (op 479): replies on the read channel never arrive (probable cause: the `QueryAfter` dependency `after` is computed from `obj_gen`/`cmds_gen` for an object still sitting in the unsent batch, or the channel retry path is lost). Cyberpunk does not trigger it. Consequence: DESC_CHAN must stay OFF; its +1 FPS (noise) is not worth a fix now. Open if someone wants to use the channel.

### Day 3 evening (2026-12-23): hub driver upgrade broke every game; root cause found and fixed (0.3.103)
- `unattended-upgrade` on the hub installed NVIDIA 580.196.07 (+ kernel 7.0.0-48) at ~07:00. After a renderd restart and a hub reboot Cyberpunk and SOTTR crashed at start; renderd log (`~/gpu-hub/gpu-renderd.log`, not the journal) showed `unknown handle ... VkPipeline / VkCommandBuffer / VkImageView` decode errors. `vkcube` through the ICD still worked, so the server and basic pipelines were fine. One Xid 32 appeared once in dmesg (not the cause).
- **Root cause**: vkd3d-proton asks for `FAIL_ON_PIPELINE_COMPILE_REQUIRED` through `VkPipelineCreateFlags2CreateInfo` (VK_KHR_maintenance5, in the pNext chain) instead of the legacy `flags` field. `is_pipeline_probe` only read the legacy field, so such creations were sent optimistically (async, fake success + client-chosen handle); the driver answered VK_PIPELINE_COMPILE_REQUIRED and left a null handle, which the server does not register, hence every later bind of that pipeline hit an unknown handle and the stream decode aborted (cascade to command buffers/image views). With a warm driver pipeline cache (same UUID) creation never needed to compile, which hid the bug until the driver changed.
- **Fix**: `pipeline_infos_have_flag` also walks pNext for sType 1000470005 and checks the flags2 bit 0x100. Result: Cyberpunk runs again, 37.4 FPS (previous 39.7 on the old driver; slower or noise, not yet separated).
- The earlier "DESC_CHAN hangs SOTTR" diagnosis is unreliable (likely the same unknown-handle cascade); DESC_CHAN stays off anyway.
- **Server-side persistent pipeline cache** (`GPU_RENDERD_PIPELINE_CACHE=1`, 0.3.106): the NVIDIA driver on the hub writes no on-disk shader cache (`~/.cache/nvidia` and `~/.nv` empty after hours of games), and the ICD never returns `vkGetPipelineCacheData` to the game, while vkd3d-proton passes `VK_NULL_HANDLE` as pipeline cache (no `vkCreatePipelineCache` ever reached the server) - so every launch compiled all pipelines from scratch. renderd now creates its own `VkPipelineCache` per device, injects it into `vkCreateGraphicsPipelines/ComputePipelines` calls that pass null, loads/saves it as `~/.cache/gpu-renderd/pipeline-cache.bin` (every 60 s after pipeline creation and on device destroy). First Cyberpunk run wrote 42 MB; the next run loaded it. Cyberpunk FPS unchanged (40.0; the benchmark is not compile-bound); the expected benefit is fewer first-launch stalls (SOTTR 40-50 s dip), not yet measured. Enabled on the hub through a systemd drop-in (`~/.config/systemd/user/gpu-renderd.service.d/pcache.conf`).

### Day 3 night: ideas from agy (Gemini, via Herdr) and first checks
agy's ranking (10 points): (1) side effects of UFFD write-protect on the dispatcher threads (minor faults, TLB-shootdown IPIs, mmap_lock), (2) CPU cost of hot `vkCmd*` calls, (3) expensive entries still under the instance lock, (4) hidden synchronous RTTs other than waits/descriptors (counter per opcode), (5) heavier vkd3d/DXVK code paths forced by our extension profile, (6) six Zen 1 cores overcommitted, (7) CPU mitigation cost on Zen 1 (SRSO / Retbleed), (8) PAGEMAP_SCAN at every submit, (9) L3 thrash from copy/compress plus TCP_NODELAY/QUICKACK, (10) glibc malloc / MADV_DONTNEED vs mmap_lock.
Checks done now:
- Minor page faults of the game process during a Cyberpunk benchmark (sampled every 5 s from /proc): ~20 k/s while loading, **~55-75 k/s in the benchmark = ~1 500-1 900 faults per frame**; user CPU ~5.6 cores, kernel ~1.2 cores (about 18 % of the process CPU is system time). Whether the faults come from the write-protect tracking or from ordinary allocation is not separated yet.
- Ceiling test without write tracking (`GPU_ICD_NO_MEMTRACK=1`): the benchmark did not finish within 560 s (the fallback is far slower), so no ceiling was obtained. Config key removed again.
- Client mitigations (Ryzen 5 1600X, Zen 1): `retbleed: untrained return thunk; SMT vulnerable`, `spec_rstack_overflow: Safe RET`, `spectre_v2: Retpolines + IBPB conditional`. The kernel pays extra on every return and syscall; the ICD path adds many syscalls (futex, sched_yield, ioctl, socket I/O) that the native run does not have. **Test pending** (needs the user: boot with `mitigations=off`, one benchmark, then revert) because the cost of 1 500+ faults and thousands of syscalls per frame could be a hidden 10-20 %.
- **Mitigations test** (client booted once with `mitigations=off`: retbleed and spec_rstack_overflow `Vulnerable`; Cyberpunk Low, version 0.3.108, no diagnostics): **40.5 and 40.6 FPS** versus 37.2-40.0 (mean ~39) with mitigations on. A small but consistent +3 %, not the hidden 10-20 %: kernel/syscall overhead from the Zen 1 mitigations is not the main limiter. Setting reverted afterwards (`/etc/default/limine` restored from backup, `limine-update`; needs one more reboot with the LUKS passphrase).
- **glibc malloc tuning** (agy #10: `MALLOC_TRIM_THRESHOLD_=512M MALLOC_TOP_PAD_=256M MALLOC_MMAP_THRESHOLD_=256M`, mitigations back on): 39.4 FPS versus 39.7 baseline directly after: neutral. Mitigations confirmed restored after the second reboot (retbleed `untrained return thunk`).
- **agy #4 (hidden synchronous RTTs) refuted by the existing per-opcode counter** (`obiegi po sieci wg polecenia`, 9 864 frames): WaitSemaphores 258 k (delay-insensitive, fence threads), GetDescriptorEXT 44 k (4.5/frame), CreateGraphicsPipelines 3.9 k, CreateComputePipelines 0.6 k, GetDeviceImageMemoryRequirements 0.9 k, GetSemaphoreCounterValue 0.6 k, everything else < 0.5 k. No other opcode exceeds 0.1 round trips per frame.
- **agy #1 (page faults from write-protect tracking) not supported**: minor faults during the benchmark are 210-420 k per 5 s with the default tracking and 260-410 k per 5 s with `GPU_ICD_HOTCOLD=1` (which changes how many pages are trapped; FPS 39.5). Same level either way, so the ~1 500 faults/frame are mostly the game's own allocation/streaming, not our write-protect re-arming.

### Day 3 night: agy's second analysis (code reading) and triage
agy's 6 points: (1) AOT codegen for the top 50-80 `vkCmd*` in gpu-vkgen + zero-alloc `fast_record` + drop CRC32C on TCP frames; (2) move `vkWaitForFences` + 8 MB `mem_read` of PresentFrame out of the server control loop, 3 swapchain images; (3) persistent zstd contexts (`CCtx::create()` per frame in link.rs:679/707, `DCtx::create()` in replay.rs:923/964), predecompress for Pfx writes, separate bulk channel, raw writes at low traffic; (4) async hotpush so blocking waits can return early + descriptor tokens for descriptor-only memory; (5) cut `gpu-icd-video` CPU (RGBA->BGRA loop, fence per frame); (6) long term: DXVK/vkd3d on the server, fix graphics_pipeline_library.
Checked so far:
- (2b) virtual swapchain images: `GPU_ICD_SWAPCHAIN_IMAGES` already exists (default 2). Cyberpunk with 3: **38.6 FPS** (no gain); with 4 the run produced no result (not investigated, renderd healthy). Config key removed.
- (3) per-frame zstd context creation is real (grep), but in the current Cyberpunk log the `gpu-icd-frame*` and `gpu-icd-video` threads are absent from the top CPU list (GameThread 164 s, redDispatcher* 111-120 s each), so it cannot be the Cyberpunk limiter; it matters only where those threads were hot (the November SOTTR profile).
- (4) is the same descriptor-token idea already judged as a few FPS at best, and "hotpush prevents early return" matches what we know (80 591 of 82 373 waits block), but delaying/blocking waits was measured to be off the critical path (1 ms per wait: no change).
- (1) the codec interpreter cost is plausible for the DXVK games; not measurable on Cyberpunk where GameThread spends ~16 ms in 350 ms inside the ICD. To be tried on ROTTR/SOTTR DX11 (needs the user to start the benchmark).
- **agy #3 hygiene + CRC (0.3.114)**: persistent per-thread zstd contexts (client `CCtx`, server `DCtx`, same compressed output; the per-frame `create()` allocated ~1-2 MB each time) and opt-in `GPU_ICD_NO_FRAME_CRC=1` (client frames without CRC32C; the receiver only checks when the flag is set). Cyberpunk: 39.1 FPS with the new code, 39.0 with no CRC (baseline 39-40): neutral, as expected since Cyberpunk mostly runs in LZ4 mode and the frame/video threads are idle. Not yet measured on ROTTR/SOTTR DX11 (needs the user to start the benchmark).
- ROTTR (DX11/DXVK) with the 0.3.114 code: default 22:52 = **46.2** (Spine 59.6, Prophet's Tomb 38.0, Geothermal 27.6); `GPU_ICD_NO_FRAME_CRC=1` 22:57 = **47.4** (60.2 / 39.2 / 32.2, equal to the four earlier runs 47.4-47.9). The first run may be a one-off (Geothermal -15 %) or the CRC cost; a second default run decides.
- Second default ROTTR run (23:00): **47.1** (59.2 / 39.8 / 32.6). So 46.2 was a one-off; default 46.2 / 47.1 vs no-CRC 47.4 vs the earlier 47.4-47.9: the persistent zstd contexts and the CRC opt-out are neutral on ROTTR too (CRC at most +0.3 FPS, within noise). DXVK-side codec/encode cost is not reduced by this hygiene; agy's point (1) (codegen of the hot `vkCmd*` encoders) remains the only untested item for DXVK games.
- **ROTTR encode cost + perf profile (23:1x)**: fast-path `vkCmd*` encoding = 73.8 M commands, 57 s total, 0.77 us/command (upper bound). `perf record` of ROTTR for 40 s (-F 999, all threads): share of samples per thread: ROTTR.exe 24.7 %, cdcMulticore St 14.0 %, **dxvk-cs 13.3 %**, **gpu-icd-frame0 12.1 % + frame1 12.1 %**, cdcMulticore Lo 8.6 %, dxvk-queue 4.7 %. Codec symbols inside dxvk-cs (enc_struct 0.59, find_struct 0.29, read_uint 0.21, put_bytes 0.20 % of all samples) are only ~10 % of that thread, so codegen of `vkCmd*` encoders (agy #1) is **not** worth it: ~1.3 % of total CPU. The big item is zstd memory compression on the frame threads (ZSTD_compressBlock_fast_extDict 11 %, encodeSequences 2 %, crc32c 1.8 %, fillHashTable 1 %): ~24 % of all game-process CPU on a 6-core client whose cores are busy. Next test: `GPU_ICD_RAW_BELOW=64` (raw writes while the send queue is below 64 MB).
- ROTTR `GPU_ICD_RAW_BELOW=64` (23:28): **47.8** (60.1 / 40.9 / 32.3) vs default 46.2-47.1 and earlier 47.4-47.9: within noise (+0.5 at best). Even if compression CPU drops, FPS does not move, so the 24 % CPU of the frame threads is not the ROTTR limiter either (not confirmed that raw mode really took over: no stats were on). Key removed again.
- **ROTTR dxvk-cs breakdown** (same perf data, share of all samples; thread total 13.3 %): libgpu_icd 4.9 %, d3d11.dll 3.3 %, libc 2.7 % (mostly memcpy/malloc), kernel 1.8 % (pagemap scan, clear_pages), winevulkan 0.1 %. So the ICD costs the recording thread roughly 40-50 % of its time, but it is diffuse: page_hash 0.9 % (already a 4-lane hash), enc_struct 0.6, forward_inner 0.4, find_struct 0.3, read_uint 0.2, put_bytes 0.2, pagemap_scan 0.2, each below ~7 % of the thread. No single hot spot is left to remove; the remaining lever would be doing the ICD work off the recording thread (the lockless/pending queue idea, measured neutral on Cyberpunk, never measured on ROTTR).
- ROTTR `GPU_ICD_LOCKLESS=3` (23:49): **47.4** (60.2 / 39.0 / 32.3) = identical to default (47.1-47.9). No gain on DXVK either, so moving ICD work off the recording thread via the pending queue does not help. Micro-tuning of the ICD is exhausted for Cyberpunk (39-40) and ROTTR (47); remaining levers are architectural (descriptor tokens, DXVK/vkd3d on the server). Key removed.

### Day 4: agy's review of the ROTTR conclusions
- agy was right that my `GPU_ICD_RAW_BELOW=64` ROTTR test was a no-op: `link_has_headroom()` is only called in `mem_frame` (link.rs:627/636), not in the default prefix paths `mem_frame_pfx`/`runs_pfx_frame`. The 47.8 FPS says nothing about raw writes. Redo with `GPU_ICD_NO_PFX=1 GPU_ICD_RAW_BELOW=64` (+stats to confirm).
- agy's re-reading of dxvk-cs: ICD+libc+kernel = ~71 % of the thread (9.4 of 13.3 % samples), not ~10 %; I earlier compared only the codec symbols. Fair; the ICD costs the recording thread most of its time, but it is spread out.
- `VKD3D_DISABLE_EXTENSIONS=VK_EXT_descriptor_buffer` on Cyberpunk (never tried before): the benchmark did not finish within 560 s (game ran, no result; inconclusive, not a rejection). Key removed.
- ROTTR `GPU_ICD_NO_PFX=1 GPU_ICD_RAW_BELOW=64` (+stats, 00:07): **35.8 FPS** (49.2 / 16.2 / 12.6) vs 47 default: **-24 %**, clearly worse. Dropping the mirror prefix and compression sends far more bytes (link-bound in the heavy scenes), so compression on the frame threads is paying for itself. Compression is not the limiter; keys removed.
- **Server timing in Cyberpunk (agy #2, `GPU_RENDERD_STATS=1`, 00:3x, 36.5 FPS with stats on)**: cumulative after 9 877 frames: cmds 183 905x 37.7 s, memwrite 165 033x 15.2 s, query 348 950x 4.5 s, memreaddelta 85 099x 2.0 s, **present_read 9 877x 4.0 s = 0.40 ms/frame** (1.6 % of a 25 ms frame), present_encode 22.1 s (separate thread), present_send 0.05 s. The serve loop is busy only ~63 s of ~250 s (~25 %). So the PresentFrame fence wait + 8 MB read cannot be the limiter and moving it to another thread would give <= 1.6 %: agy #2 refuted by measurement. Stats drop-in removed from the hub afterwards.
- **Swapchain image count bug fixed (0.3.117)**: `swapchain.rs` always created 3 images (`const IMAGES = 3`) while `wsi.rs` advertised `GPU_ICD_SWAPCHAIN_IMAGES` (default 2) as min=max, so 4+ gave the app fewer images than it asked for (no result earlier). Now `image_count() = max(3, advertised)`. This also means the earlier "3 images" run (38.6) was identical to the default (the ICD already built 3). Cyberpunk with 4: **38.9**, with 6: **38.7** = no gain (baseline 39-40).
- Cyberpunk `VKD3D_CONFIG=no_upload_hvv`: **38.7** (no change).
- Cyberpunk `VKD3D_DISABLE_EXTENSIONS=VK_EXT_descriptor_buffer`, second attempt with a 590 s limit: the game runs (10 151 frames shown, 13 ms mean latency, normal exit) but **no benchmark summary is written** (twice), so this setting is still unmeasured; cause unknown (the benchmark seems not to start or finish with the extension off). Not rejected, just unmeasurable by cp-bench so far.
- **Cyberpunk without `VK_EXT_descriptor_buffer`: explained, not usable.** The game log shows vkd3d-proton falling back to classic descriptor sets and then dying with `d3d12_descriptor_heap_create_descriptor_set: Failed to allocate descriptor set, vr -4` (VK_ERROR_OUT_OF_DEVICE_MEMORY) followed by the game's error report. So the remote ICD/server cannot allocate the huge descriptor pools/sets of that path (that is why cp-bench never got a summary). Making the non-buffer path work would be a separate task (vkCreateDescriptorPool/AllocateDescriptorSets sizes on the server) and the path is usually slower for vkd3d anyway; parked. Key removed.
- **dxvk-cs path step 1 (0.3.118)**: per-thread reusable encode buffer in `fast_record` (no `Encoder::new()` per command), `DispObj` pending buffer keeps its capacity after `End`/`Reset` (was `mem::take`, regrown from zero), commands drained straight into the batch (`drain_into`, no intermediate Vec), and the next batch pre-sized to the previous one. Measured with stats on: encode **0.77 -> 0.61 us/command (-21 %)**. ROTTR FPS with stats: **47.0** (59.3 / 39.2 / 32.6) = unchanged (47.1-47.9 before); Cyberpunk 38.9. So shaving ~8 % off the recording thread does not move the frame rate: dxvk-cs CPU is not what bounds ROTTR either, or the saving is too small to show. The same pattern as every earlier CPU-side experiment (locks, scan, compression, CRC, codec).
- **agy's diagnosis of the "stuck at 47/39 FPS" pattern** (3 hypotheses: (1) Little's law on the game's own frames-in-flight depth K, with submit->semaphore 41-72 ms in one FIFO; (2) head-of-line blocking of synchronous queries behind MemWrite jobs; (3) game main thread (`ROTTR.exe` 24.7 % of samples, more than dxvk-cs) saturated / IPC loss from cache pressure of the ICD threads). Test for (1): delay every blocking `vkWaitSemaphores` reply (`GPU_ICD_DIAG_WAITDELAY_US`), Cyberpunk: 1 ms 39.1 (earlier), **5 ms 33.8, 15 ms 34.2**. The FPS does not fall in proportion to the delay (15 ms is 3x 5 ms, same result): a plateau about 5 FPS below baseline, which fits a game-side frame-queue depth that hides most of the wait but not all of it (some part of the waits is on the critical path above ~1-5 ms). It does not prove (1) alone. Open: (2) needs `wait_split()`/`TURN_WAIT_NS` for non-wait queries, (3) needs `perf stat` IPC per frame, native vs remote. Key removed.
- **Head-of-line blocking of queries (agy hypothesis 2; design from agy in the session notes)**: baseline stats showed queries waiting 1 940 us in the send queue + 1 750 us to the reply. New opt-in `GPU_ICD_WRITE_CHUNK_KB=256` (memory writes in 256 KiB compression jobs instead of 4 MiB): queue+socket **592 us**, write->reply **1 135 us** (both ~2-3x lower), Cyberpunk **39.6 FPS** = unchanged. Also unchanged: `GPU_ICD_FRAMERS=4` 38.7, `=1` 37.9, `GPU_ICD_MEM_LZ4=1` 39.6. Added counters `SEND_JOB_WAIT_NS`/`SEND_WRITE_NS` (send thread). Conclusion: halving query latency does not move FPS, consistent with the 5/15 ms delay plateau; the limiter is not the latency of these round trips. Remaining hypothesis (3): the game's own main thread / frame queue. agy's further idea (mark_urgent: raw writes for jobs a blocked query waits behind) not implemented since the premise (queue latency) no longer matters for FPS.
- **perf stat, ROTTR through the ICD (20 s, whole process, 46.9 FPS)**: 450.3 G cycles, 366.8 G instructions (**IPC 0.81**), 3.12 G cache-misses, 1.54 M context switches (77 k/s), 3.72 M page faults (186 k/s, ~3 900 per frame), task-clock 133.1 s in 20 s = **6.65 cores busy** on a 6-core/12-thread 1600X, i.e. the machine is essentially CPU-saturated by game + ICD together (~480 M cycles and ~390 M instructions per frame). Native baseline (GTX 1080 Ti, no ICD) to be measured next with the same script (`perfstat.sh`).

### Day 4 (cont.): is the frame latency-bound? native vs ICD, GPU load, and the token upper bound
- **perf stat, ROTTR, same 20 s script**: ICD (46.9 FPS): 450 G cycles, 367 G instr (IPC 0.81), task-clock 133 s (6.65 cores), 1.54 M ctx switches, **3.72 M page faults (~3 900/frame)**. Native GTX 1080 Ti (80.1 FPS in this run; earlier measured 108): 584 G cycles, 471 G instr (IPC 0.81), task-clock 173 s (8.7 cores), 2.49 M ctx switches, **0.27 M page faults (~170/frame)**. Per frame: ICD 479 M cycles vs native 365 M (+31 %), page faults 23x. The ICD run uses *less* total CPU than native yet is 40 % slower: the machine is not CPU-saturated, threads are waiting.
- **Hub GPU during Cyberpunk** (nvidia-smi, 0.5 s samples): mean utilization **11.8 %** while active (max 35 %), 118 W, SM clock 1890 MHz (P2), so the remote GPU is mostly idle and not clock-limited.
- **Kernel page-fault cost** in the earlier ROTTR perf data: asm_exc_page_fault 4.15 % of all samples inclusive (do_wp_page 1.07 %, do_anonymous_page 0.6 %), i.e. ~0.3 core: faults are ~23x more frequent than native but cheap in CPU.
- **Hub NVIDIA descriptor sizes** (vulkaninfo): sampled/storage/combined image and input attachment descriptors are **4 bytes**, uniform buffer 8, storage buffer 16, acceleration structure 8. A token scheme for images must fit in 4 bytes (agy's "variant D").
- **Decisive upper bound for descriptor tokens** (`GPU_ICD_DIAG_FAKE_DESC=2`: every image descriptor query is answered locally with the last real reply of the same size: valid GPU index, wrong texture, zero round trips for images): Cyberpunk **41.6 and 41.6 FPS** vs 39-40 baseline = **+4-6 %**. The earlier all-zero variant (=1) gave 27.8 and was misleading. Even removing 100 % of the image-descriptor round trips (all ~4.5 per frame, the biggest synchronous item) gains only ~5 %, so a multi-day token implementation is **not justified**; agy's own criterion for his test T1 (<45 FPS: the main brake is elsewhere) applies.
- The v2 protocol design (agy: `agy-v2.md`, local Qwen: weaker, generic) predicts 65-75 FPS from removing ~12 ms/frame of descriptor round trips; this measurement contradicts that premise for Cyberpunk. The rest of the 14 ms/frame gap between native (11.4 ms) and remote (25.6 ms) is still unaccounted for.


## Day 4 (cont. 2) — test hipotez agy o brakujących ~14 ms/klatkę (Cyberpunk, 2026-12-24)

Agy (`agy-gap.md`) zaproponował ranking; trzy pierwsze testy wykonane istniejącymi flagami. Baza: 39–40 FPS.

| Test | Hipoteza | FPS |
|---|---|---|
| `GPU_ICD_TUNER=0 HOTPUSH=1 DIAG_WAITDELAY_US=5000` | plateau 34 FPS to artefakt tunera; `vkWaitSemaphores` na ścieżce krytycznej | **34,5** (to samo plateau co z tunerem: 33,8) |
| `TUNER=0 HOTPUSH=0 LAZY_FAKE=1` | górna granica: brak czekań i leniwych pobrań | ~~37,8~~ (zanieczyszczony: zostały `WAITDELAY=5000`) → **czysto: 31,8** (gorzej) |
| `NICE_SPINNERS=19` | kontencja planisty (11 spinujących `redDispatcher*`) | ~~37,4~~ (zanieczyszczony) → **czysto: 38,1** (neutralnie) |
| `NICE_SPINNERS=20` (SCHED_IDLE) | j.w. | ~~36,8~~ (zanieczyszczony, nie powtórzony) |

Wniosek: hipotezy #1 (seryjne czekanie na fence'y/leniwe pobrania) i #3 (planista) obalone pomiarem; plateau 34 FPS nie jest artefaktem tunera. Zostają #2 (błędy stron UFFD_WP, 23× więcej niż natywnie) i #4 (ścieżka wideo; 720p vs 1080p nie zmienia FPS, więc mało prawdopodobna).
Uwaga: w trakcie pulpit klienta restartował się samoczynnie (lawina PCIe AER z karty Realtek 04:00.0, ślad w journalu bootu -1); po ustabilizowaniu testy powtórzono.

### Profil przełączeń kontekstu (Cyberpunk, 8 s, `perf record -e context-switches -g`, bez roota)

Skrypt `perfoff.sh` na pulpicie (zdarzenie programowe zamiast tracepointów; `perf_event_paranoid=-1`). 179 tys. przełączeń / 8 s (~22 tys./s).
- GameThread 18,5% przełączeń (~100 na klatkę): `__futex_wait` 7,5% (czekanie wine na inne wątki), `schedule_hrtimeout_range` 3,4% (sen z limitem czasu).
- `vkd3d_queue`/`vkd3d_fence`: `futex_wait` (część w `gpu_icd::fwd::lock_state`, 0,8%/0,8%), `anon_pipe_read` — czekanie na odpowiedź ICD.
- **Zero** przełączeń w `handle_userfault`, `rwsem_*`, `down_read`, `mmap_lock`, `do_user_addr_fault`. Hipoteza agy #2 (wątki gry śpią na blokadzie pamięci przez UFFD_WP/MADV_DONTNEED) **obalona**.
- Błędy stron (`page-faults`, 218 tys./8 s ≈ 27 tys./s) w >95% w `redDispatcher*` pod jednym adresem w kodzie gry (0x143ac9373), nie w ICD.
- Statystyki ICD: obiegi po sieci/46 s: WaitSemaphores 302 tys., GetDescriptorEXT 41,7 tys., reszta <4 tys.; blokujące wątki `vkd3d_fence` ~11–14 ms/oczekiwanie.

**Korekta (ten sam dzień): `tools/cp-bench.sh` zostawiał ustawione klucze w konfiguracji gry**, więc przebiegi `lazyfake`, `nice19`, `nice20` i pierwszy profil `offcpu` miały nałożone wcześniejsze ustawienia (`WAITDELAY=5000`, `TUNER=0`, `HOTPUSH=0`, `LAZY_FAKE=1`) i są nieważne (przekreślone wyżej). Poprawka: skrypt po przebiegu (także przerwanym) usuwa klucze, które ustawił. Przebiegi czyste: `nice19-clean` 38,1; `lazyfake-clean` 31,8; `offcpu-clean` 38,0. Czysty profil przełączeń (`offcpu-clean`) daje ten sam wniosek co poprzedni: 0 przełączeń w `handle_userfault`/`rwsem`/`mmap_lock`; błędy stron w `redDispatcher*` pod jednym adresem w grze. `tuner0-wd5000` (34,5) był czysty.
