# T3 · Diagnostics and test harnesses

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths start at orbit-source/tools/xtask. Static inspection only. [`src/catalog_tests/mod.rs:465–473`](../../tools/xtask/src/catalog_tests/mod.rs#L465) already selects or builds a driver once per suite. Reuse immutable inputs while keeping per-case processes and mutable state isolated.

<a id="t31"></a>

## T3.1 · Stream the parallel fixture and its verification

[Source step 46](../PLAN.md#step-46) · 1 system · T3

[`src/integration.rs:23–30,218–265,433–465`](../../tools/xtask/src/integration.rs#L23) (Provider::get, Fixture::start) generates a Vec for the entire requested parallel range under the provider lock. Ordinary archive and UFS paths clone the full object before copying the requested slice. check_parallel_download (:731–760) then reads all 32 MiB + 128 bytes into memory while retaining a borrow through the range-log mutex guard.

Borrow stored fixtures until selecting the slice. Generate parallel bytes from absolute offsets with a bounded Read body outside the lock, following the existing large-body approach (:115–151). Snapshot the range count under a short lock and verify the saved file in chunks with absolute offsets and an exact EOF check. Keep range metadata, error codes and order assertions. Compare peak RSS and lock time, and confirm a corrupt byte at a chunk boundary or extra tail fails.

<a id="t32"></a>

## T3.2 · Release the catalogue route lock before sending

[Source step 46](../PLAN.md#step-46) · 1 system · T3

[`src/catalog_tests/mod.rs:43–79,100–134,156–164`](../../tools/xtask/src/catalog_tests/mod.rs#L43) (Reply, Routes::respond, Fixture::new) holds the route mutex through the optional delay, full body clone and socket write. Even reading recorded requests can block on a delayed consumer.

Use shared immutable body storage and a cursor with explicit length. Record and select a reply snapshot under the mutex, then unlock before waiting or sending. Preserve the single-worker ordering, request capture cap and deliberate delay. Check whether any caller relies on the log implying response completion and give those cases explicit completion tracking. Compare cloned bytes and log access latency during an existing delayed reply. This complements T3.1 in a separate server.

<a id="t33"></a>

## T3.3 · Reduce repeated benchmark history reads

[Source step 47](../PLAN.md#step-47) · 1 system · T3

[`src/benchmark.rs:55,160–166,209–236,276–296,326–339`](../../tools/xtask/src/benchmark.rs#L55) (Console::trial, status, new_result) polls after /run and then at one-second intervals plus request time. Each poll decodes full results before checking busy. run at :646–656 already shares one HTTP client. The benchmark and Orbit have separate ports and credentials.

Back off only consecutive busy polls within the existing trial deadline and an explicit acceptable completion-detection delay. Reset on each new trial. Keep the full terminal history comparison, response cap, authentication, queue and browser checks and unchanged stop timing. Do not retry /run. Compare status request counts, response bytes and completion lag on replayed short, long and timed-out sequences, including history rollover and unexpected changes.

<a id="t34"></a>

## T3.4 · Reuse one frontend bundle per Firefox suite

[Source step 59](../PLAN.md#step-59) · 2 systems · T1, T3

[`tests/browse_browser.rs:693–728`](../../tools/xtask/tests/browse_browser.rs#L693) (build_frontend) spawns Deno for the same entry and flags at ten call sites (:735,819,935,1145,1624,1654,1732,1800,1872,1930). [`src/web.rs:15–31`](../../tools/xtask/src/web.rs#L15) (bundle) repeats the arguments with production minification.

Share the command builder with an explicit minification option. Cache only successful unminified asset bytes by relative filename in a process-local once cell for a fixed checkout, then materialize them into each fresh directory. This retains one bundle in RAM. Keep optional artwork (:1872–1879), Firefox profiles, cookies, traffic and fixture state separate. Avoid cross-run staleness and preserve serial execution. Count Deno processes, compare asset hashes and suite duration, and verify failed bundles never seed the cache.

<a id="t35"></a>

## T3.5 · Share ELF streaming validation

[Source step 60](../PLAN.md#step-60) · 2 systems · T1, T3

Overlaps T1.3. Count the common reader once.

[`src/console.rs:27–58`](../../tools/xtask/src/console.rs#L27) (send) reads the entire ELF before hashing and sending. [`src/benchmark.rs:136–153`](../../tools/xtask/src/benchmark.rs#L136) (payload_sha256) already streams magic and hash. Factor a bounded reader with optional snapshot sink and optional release marker checks for [`src/release.rs:213–223`](../../tools/xtask/src/release.rs#L213).

For send, spool the validated bytes to a private temporary file before opening the socket, rewind and copy that exact snapshot. This adds disk I/O and requires temporary space. Keep explicit authorization, pre-send digest, timeouts, single send and shutdown. Compare RSS and digest using local byte sinks, including invalid magic, short writes and path replacement. Never reopen a changed source for the second pass.

<details>
<summary>File inventory · 28 primary files</summary>

**`backend`**

[transfer_benchmark.h](../../backend/transfer_benchmark.h)

**`crates/orbit-archive/src/backend`**

[boot_fixture.rs](../../crates/orbit-archive/src/backend/boot_fixture.rs) · [tests.rs](../../crates/orbit-archive/src/backend/tests.rs) · [transfer_benchmark.rs](../../crates/orbit-archive/src/backend/transfer_benchmark.rs)

**`tests`**

[library_replacement_driver.rs](../../tests/library_replacement_driver.rs) · [pspkg.rs](../../tests/pspkg.rs) · [remote_catalog_driver.rs](../../tests/remote_catalog_driver.rs)

**`tools/native-tests`**

[Cargo.toml](../../tools/native-tests/Cargo.toml) · [build.rs](../../tools/native-tests/build.rs)

**`tools/native-tests/src`**

[lib.rs](../../tools/native-tests/src/lib.rs)

**`tools/xtask/src`**

[benchmark.rs](../../tools/xtask/src/benchmark.rs) · [console.rs](../../tools/xtask/src/console.rs) · [host_tests.rs](../../tools/xtask/src/host_tests.rs) · [integration.rs](../../tools/xtask/src/integration.rs) · [trace.rs](../../tools/xtask/src/trace.rs)

**`tools/xtask/src/catalog_tests`**

[catalogue.rs](../../tools/xtask/src/catalog_tests/catalogue.rs) · [live.rs](../../tools/xtask/src/catalog_tests/live.rs) · [metadata.rs](../../tools/xtask/src/catalog_tests/metadata.rs) · [mod.rs](../../tools/xtask/src/catalog_tests/mod.rs) · [pspkg.rs](../../tools/xtask/src/catalog_tests/pspkg.rs) · [runtime.rs](../../tools/xtask/src/catalog_tests/runtime.rs) · [wire.rs](../../tools/xtask/src/catalog_tests/wire.rs)

**`tools/xtask/src/host_tests`**

[library_replacement.rs](../../tools/xtask/src/host_tests/library_replacement.rs)

**`tools/xtask/tests`**

[browse.rs](../../tools/xtask/tests/browse.rs) · [browse_browser.rs](../../tools/xtask/tests/browse_browser.rs) · [browse_pagination.rs](../../tools/xtask/tests/browse_pagination.rs) · [download_choices.rs](../../tools/xtask/tests/download_choices.rs)

**`tools/xtask/tests/support`**

[mod.rs](../../tools/xtask/tests/support/mod.rs)

</details>
