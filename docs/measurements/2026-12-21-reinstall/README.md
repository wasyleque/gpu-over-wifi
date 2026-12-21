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
