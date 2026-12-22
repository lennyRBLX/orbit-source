# D4 · Download execution and disk writes

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths start at `crates/orbit-archive/src/backend/`. Static review only.

<a id="d41"></a>

## D4.1 · Reuse USB batch storage

[Source step 35](../PLAN.md#step-35) · 1 system · D4

[`transfer_ranges.rs:564`](../../crates/orbit-archive/src/backend/transfer_ranges.rs#L564) usb_ranges already keeps one byte buffer and `orbit_transfer_run_ranges` (620) one curl multi handle per run. Each chunk group still builds Batch (408), allocates handles, flags and part vectors, initializes parts, then initializes each used Transfer again ([`transfer_state.rs:510`](../../crates/orbit-archive/src/backend/transfer_state.rs#L510) orbit_transfer_part_init). Batch::run (458) collects another connection vector.

Reserve these arrays once outside the loop, clear completed connections and reset used slots in place, including a short final group. Remove handles before reinitializing callback targets, keep their addresses stable, preserve cleanup on abort and recreate credential-bearing Easy handles. Count allocations per group, peak bytes and throughput on a synthetic multi-group transfer with short reads and cancellation. D3.2 covers credential loading independently.

<a id="d42"></a>

## D4.2 · Hand filled blocks to the writer

[Source step 36](../PLAN.md#step-36) · 1 system · D4

[`transfer_writer.rs:291`](../../crates/orbit-archive/src/backend/transfer_writer.rs#L291) start_job reserves 8 MiB across queues plus a 256 KiB scratch block (constants 15–17). transfer_writer_enqueue (378) copies bytes into a deque. write_loop (233–272) copies them again into scratch under the queue mutex before pwrite. USB also stages validated intervals first ([`transfer_http.rs:588`](../../crates/orbit-archive/src/backend/transfer_http.rs#L588), [`transfer_ranges.rs:531`](../../crates/orbit-archive/src/backend/transfer_ranges.rs#L531)).

Use a bounded pool of owned blocks, fill per-range tails and move ready blocks to the writer. Recycle after writing. Keep incomplete tails flushable at drain, close and coalescing timeout. Charge in-flight blocks to the budget, allow small per-range quotas and preserve backpressure, range order and sync-before-checkpoint. A slow disk may expose more producer stalls. Compare copied bytes, queue wait, peak memory and write count with interleaved ranges, short writes and a failed checkpoint.

<a id="d43"></a>

## D4.3 · Carry completed stream checks into immediate download fallback

[Source step 48](../PLAN.md#step-48) · 2 systems · D4, S4

[`transfer_attempt.rs:693–733`](../../crates/orbit-archive/src/backend/transfer_attempt.rs#L693) stream performs preflight and source_identity before falling back for unsupported ranges or package shape. download_instead (782) returns only resolution state. Attempt::run (617–655) opens the partial and repeats preflight and identity. A second validator allocation overwrites self.headers (440), while [`transfer_finish.rs:136`](../../crates/orbit-archive/src/backend/transfer_finish.rs#L136) frees only the final pointer. If the second response has no validator the old header can remain.

Return a typed fallback with the validated size, validators, route and range result. Reuse only on immediate fallback to the same unchanged source with no partial progress or saved layout, retaining disk checks and conditional requests. Reprobe on uncertainty and when platform readiness failed before the check. Own the header list with one cleanup path and release it before replacement, including transitions to no validator. Compare probe counts and live list allocations for range refusal, missing validators, changed routes and resumes. Keep configure_ranges (458) caching its one probe across both decisions.

**Ownership check.** The fallback at lines 719–732 can reach the second identity check at line 650. The risk needs a successful first header allocation and a qualifying fallback. Reuse the existing owning [`transfer_curl.rs:356–377`](../../crates/orbit-archive/src/backend/transfer_curl.rs#L356) `Headers` wrapper if feasible. Give it one owner across Attempt and Finish and remove the raw free only after all borrowers release it. First exercise successive validators, a missing second validator, cancellation and allocation failure with probe reuse disabled. Enable reuse independently only after those cases pass.

<details>
<summary>File inventory · 12 primary files</summary>

**`backend`**

[transfer.c](../../backend/transfer.c) · [transfer_writer.h](../../backend/transfer_writer.h)

**`crates/orbit-archive/src/backend`**

[transfer_attempt.rs](../../crates/orbit-archive/src/backend/transfer_attempt.rs) · [transfer_disk.rs](../../crates/orbit-archive/src/backend/transfer_disk.rs) · [transfer_extract.rs](../../crates/orbit-archive/src/backend/transfer_extract.rs) · [transfer_finish.rs](../../crates/orbit-archive/src/backend/transfer_finish.rs) · [transfer_job.rs](../../crates/orbit-archive/src/backend/transfer_job.rs) · [transfer_mirror.rs](../../crates/orbit-archive/src/backend/transfer_mirror.rs) · [transfer_ranges.rs](../../crates/orbit-archive/src/backend/transfer_ranges.rs) · [transfer_state.rs](../../crates/orbit-archive/src/backend/transfer_state.rs) · [transfer_worker.rs](../../crates/orbit-archive/src/backend/transfer_worker.rs) · [transfer_writer.rs](../../crates/orbit-archive/src/backend/transfer_writer.rs)

</details>
