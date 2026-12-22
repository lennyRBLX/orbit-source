# Source implementation and host checks

[Numbered plan](PLAN.md) · [Original measurements](PROFILE.md)

This log follows the system counts in the plan. Measurements are from temporary host fixtures. They exclude the live console, real accounts, production downloads and device-specific filesystem behavior. Timings describe the named workload only.

## Single-system changes

| Steps | Implementation |
|---|---|
| 01–02 | Share unchanged snapshots with deferred copying. Request system activity on queue transitions and completion. |
| 03–08 | Check shutdown settings first, expose pool counters, index admission candidates, combine metadata lookup and enqueue, expire public responses, share Archive listings and release obsolete plain and compressed catalogue views outside both locks before the next capture. |
| 09–12 | Expire idle artwork leases with one timer, account for actual body capacity, retain only populated verified routes and elect one reader per account page. |
| 13–16 | Use a session clock for updates, refresh support off the request path, reuse QR rows, avoid identical feed writes and keep file list order across progress updates. |
| 17–22 | Index previous library sizes, return exact case matches early, revalidate compact installation polls, recycle stream blocks, skip obsolete state renders and switch favorite restoration to a borrowed set at 32 entries. |
| 23–27 | Build orderings on demand, preserve row identity, gate chooser work, index add-on matches and share job command eligibility. |
| 28–33 | Bound formatter reuse, select focus in one pass, coalesce title fitting, limit Cinema geometry reads, suppress hidden work and mount a window of 40 Crossbar items plus labels and outgoing focus. |
| 34–36 | Avoid the saved image read for Payload Manager disable, reuse range scratch and move writer blocks within the existing byte budget. |
| 37–39 | Start the extraction writer after preflight with the declared total, keep extrema and layout candidates, borrow 7z names, move RAR listings and flush at most eight pending parent descriptors on eviction or before publication. |

### Host observations

| Workload | Before | After |
|---|---:|---:|
| Equal JSON snapshots, 6,296 games, median elapsed | 20.665 ms | 13.766 ms |
| Restore 16 unique favorites | 704 ns | 422 ns |
| Restore 128 unique favorites | 27.242 µs | 5.695 µs |
| Restore 8,192 unique favorites | 83.02 ms | 0.325 ms |
| Writer, 128 files in one directory | 1 parent sync, 523 ms | 1 parent sync, 523 ms |
| Writer, same files rotating among four directories | 128 syncs, 1,008 ms | 4 syncs, 532 ms |
| Writer, same files rotating among twelve directories | 128 syncs, 1,012 ms | 128 syncs, 990 ms |

The Deno fixture used the audit's game rows and 21 samples after three warmups. Each equal result preserved the previous root. The Rust comparisons used optimized host builds and five samples. The favorites harness used the original and revised restore functions with a fixed 8,192-row host table and synthetic IDs. The writer harness used the actual writer and member implementations with host file descriptor adapters, 1 KiB files, real file and directory syncs and a byte comparison after every trial. These counts exclude path creation and final publication. At twelve alternating parents the eight-slot FIFO has no hits. Individual file durability is unchanged.

### Tools and fixtures, steps 40–47

* The streamed header matched byte for byte. Rejected input preserved the previous file. Peak RSS on the mixed fixture fell from 32,489,472 to 10,403,840 bytes. Both fixture manifests validated independently.
* The local Clang fixture compiled six objects initially, zero on an unchanged build, two for an affected header and six after changing flags. The shared-unit guard rejected an embedded-runtime macro in a header.
* Quick Open reads only uncovered spans. The hints replay covered idle, changed, deleted, replaced and final files. The research fixture wrote four checkpoints for 33 captures and an error, then resumed.
* The streaming fixture verified 32 MiB plus 128 bytes, including rejection of corruption at 64 KiB and trailing data. An offline 61-second busy history went from 62 to 33 polls with one second of detection lag. The timeout history went from 95 to 49 polls. No live benchmark was run.

## Two-system changes

* **48** — The transfer attempt owns the curl header list through cleanup. An isolated failure-injection harness exercised two validators, a missing validator, early drop and allocation failure. No live list remained. Only a validated immediate fallback with a matching route, response and empty partial can reuse a probe. A transient storage redirect or missing validator requires a fresh check.
* **49–50** — Write the catalogue header and borrowed parts through the same atomic writer, then publish the artwork lookup with the catalogue index. Cache framing and duplicate-owner checks passed.
* **51–52** — Include initial installation options and predecessor in durable admission. Schedule optional account requests separately.
* **53–55** — File listings snapshot active installation paths once. Actions keep live checks. Library guards request only relevant paths and block on allocation failure. Queue membership and receipt transitions advance one shared pruning generation. A worker acknowledges it under both locks only after a successful pass.
* **56–57** — Grow captured pages from 4 KiB to the existing 1 MiB cap, excluding the terminator. Clear old data on growth and redirects. A collection retains successful public page metadata by complete URL until its last choice is processed, then clears the keys.
* **58–60** — Batch due artwork tickets, share the frontend build recipe and serial-suite bundle, and inspect and spool ELF files in one streaming pass.

The streaming ELF fixture moved the terminated version marker across every split of a 64 KiB chunk. Source bytes, staged bytes, modified time, length and digest agreed. A wrong marker, bad magic and a failing output sink were rejected without opening a socket. The native library-replacement driver passed version matching, cancellation, exact-copy removal and recovery. The host checks also covered cache expiry, wrong artwork ownership, initial queue setup and optional account queue deadlines.

## Three-system changes

* **61–62** — Use independent favorites and inventory revisions. Apply grouped removals in one transaction. Keep the full-response path for clients without a revision.
* **63** — Distinguish game and add-on generations. Require matching response revisions before displaying a refreshed catalogue. Invalidate both projections when scope is unknown.
* **64** — Cache validated enrichment rows for up to 30 seconds, 64 titles and 256 rows per title. A query for the latest version alone does not seed that cache, preserving immediate refresh after a version-only query.
* **65** — Use one filtered browser source per range preparation or due retry pass. The temporary host fixture used the SQLite reader with generated data, a counted open and separate in-memory sinks. Over 50 batches of eight targets, opens fell from 400 to 50 and setup elapsed time from 26.4 ms to 6.6 ms. A change of browser context reopened the source. A different user or expired record failed the authenticated path. No real browser profiles were read.
* **66** — Keep diagnosis for ambiguous HTTP and range failures. Do not issue a second request on local setup errors, pre-HTTP failures or cancellation.
* **67** — Compute queue totals, counts and progress in one pass per snapshot. Keep arithmetic and byte-weighted progress separate.

The sandboxed host served 128 saved favorites with an activity response of 3,856 bytes on the first request and 1,948 bytes with a matching revision. For 64 library items the corresponding sizes were 33,224 and 363 bytes. A manual refresh still returned the full list. A measured size change advanced the inventory independently. The same run checked origin and input rejection, failed-save rollback, one grouped commit, retry, single-ID compatibility and restart.

## Four-system change

**68** — The notification sender and each local service reader own separate curl handles. The sender retires its handle on idle or a settings change. Readers key reuse by port. Completion resets borrowed request settings and failures retire the handle. Submission paths stay single-shot. In the local keep-alive check, four requests used three connections, with the first two sharing a connection and separate connections after a key change and a forced retirement. The public and other remote pools remained separate.

## Five-system change

**69** — After the disabled check, shutdown polling uses the current package, file, update and browser state directly. The checks take one owner's lock at a time, then recheck the queue and schedule. Missing receipt storage, unknown package states, removal in progress and unconfirmed installs block shutdown. This eliminates four JSON status trees from each enabled tick that reaches all four owners. That count comes from the old call sites. Device shutdown timing remains unmeasured.

## Integration checks

The [store snapshot](../../orbit-store-ps5/optimizations/IMPLEMENTATION.md) at revision `1797964726` exposed a compatibility problem. Two games also supplied four-letter product prefixes outside CUSA and PPSA. The decoder now counts well-formed auxiliary codes toward its 64-entry limit and omits them from platform and artwork matching. Malformed and excessive IDs still reject the replacement and preserve the last good cache. Existing store data stayed byte-identical.

The instrumented macOS test host could only contact a local fixture. It loaded the supplied 6,456 games, produced 7,143 platform-specific browse rows and 1,770 add-ons, and matched the 283 franchise count. The whole process reached 69,451,776 bytes maximum RSS and 59,753,048 bytes peak memory footprint as reported by `/usr/bin/time -l`. This is a single post-change observation. A separate generated package ran through the private download route in the same batch.

* All 89 backend unit tests passed. The native catalogue driver passed all 27 cases using the real queue and unconfigured account adapters. Recovery retains a byte-exact backup when skipping a download with an unsafe validator.
* The links, icons and library replacement fixtures passed. Thumbnail fallback reused one TCP connection. The local icon request used a separate pool. Neither sent cookies or authorization. Listener recovery and its receive buffer are checked through diagnostics.
* The tooling and frontend batch passed. A subsequent targeted run covered the new activity, artwork, inventory and catalogue checks. A normal host build included the TypeScript check. An unchanged repeat compiled zero C translation units.
* All six serial Firefox cases passed across the initial batch and targeted reruns. The failures exposed a nested Back action that closed the entire download sheet, a deferred focus change that could interrupt search and fixture assumptions about menus and loading. The tests now follow visible inline choices and wait for the relevant data or enabled action. Separate Crossbar and Cinema checks passed with real keyboard focus. A temporary copy selected these layouts because production starts in Store. Crossbar reached row 48 with at most 40 mounted items in this run. The checks also exercised resize, Back and selection after removal.
* Host checks exclude live shutdown, actual device filesystem behavior, the dedicated drive reclaim scenario and public providers. The host linker warned that some Rust standard library objects targeted a newer macOS version. The local binary linked and ran.

## Community Fork .14 release build

The PS5 payload and its embedded runtime compiled with the checksum-verified temporary SDK v0.43, LLVM and LLD 19, and Rust 1.100.0. The ELF checks covered x86-64 architecture, the terminated version marker and byte identity of the embedded runtime. All four PSPKG parser checks passed. No payload was installed and no live PS5 was contacted.

The final [catalogue revision](../../orbit-store-ps5/optimizations/IMPLEMENTATION.md#community-fork-14-release-check) excludes the two auxiliary codes from the published PlayStation ID lists for compatibility with .13. Both the original .13 decoder and the .14 host loaded all 8,913 game and add-on rows.
