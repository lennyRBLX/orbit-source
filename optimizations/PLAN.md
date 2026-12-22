# orbit-source implementation plan

[System index](README.md) · [Host measurements](PROFILE.md) · [Order across both repositories](README.md#order) · [Implementation and host checks](IMPLEMENTATION.md)

**69 proposed changes.** Follow the numbered rows from the fewest affected systems to the most. Open the finding IDs for source locations, tradeoffs, safeguards and failure checks. Rows with multiple IDs consolidate shared work. Within each group, start with measured costs and reusable prerequisites, then tackle the changes with more uncertainty. The numbers indicate sequence only.

Keep each step independently reversible. Record baseline counts on fixed input, make the smallest change described, then repeat the same check. Retain a change only if the target improves and outputs, error behavior and resource limits are preserved. For a combined row, validate each part before attributing additional savings.

<a id="scope-1"></a>

## 1 system

| Step | Systems | Findings | Change | Acceptance check |
|---:|---|---|---|---|
| <a id="step-01"></a>01 | R1 | [R1.1](runtime/R1-service.md#r11) | Defer parent copies during snapshot comparison and handle dense JSON arrays by index. | Equal input returns the old tree with fewer temporary objects. Changed leaves, deletions and key order stay correct. |
| <a id="step-02"></a>02 | U4 | [U4.1](interface/U4-activity.md#u41) | Stop requesting system activity on unchanged link checks. Refresh once for queue changes and completion. | No extra system GET per unchanged reply. Preserve handoff latency and never resubmit a batch. |
| <a id="step-03"></a>03 | R3 | [R3.2](runtime/R3-platform.md#r32) | Check shutdown preferences before constructing background status. Preserve keep-awake and final locked recheck. | Zero status trees on disabled ticks. Keep countdown cancellation, epoch and race behavior. |
| <a id="step-04"></a>04 | D3 | [D3.1](delivery/D3-transport.md#d31) | Expose actual pool features and attachment failures in aggregate diagnostics before extending reuse. | A local keep-alive fixture distinguishes socket accepts from HTTP calls for each pool. Simulate partial setup. |
| <a id="step-05"></a>05 | D2 | [D2.1](delivery/D2-queue.md#d21) | Index reusable jobs during bundle admission and retain the later live recheck. | One queue pass for a large bundle. Match prior space totals and cancellation rules. |
| <a id="step-06"></a>06 | C2 | [C2.1](catalogue/C2-metadata.md#c21) | Replace the eligible two-step cache query with one lookup-or-enqueue under lock. | One cache lock per eligible lookup. Keep pending, expiry, exhaustion and wake behavior. |
| <a id="step-07"></a>07 | C2 | [C2.2](catalogue/C2-metadata.md#c22) · [C2.3](catalogue/C2-metadata.md#c23) | Expire idle responses during worker maintenance, then reuse the bounded public cache for sibling Archive listings. | Release idle bodies and share a fresh public listing. Verify per-file selection and account separation. |
| <a id="step-08"></a>08 | C1 | [C1.2](catalogue/C1-catalogue.md#c12) | Detach obsolete plain and compressed views before the next capture. Drop cache references outside the locks. | Lower retained capacity on refresh. Active readers survive invalidation, failed renders and firmware changes. |
| <a id="step-09"></a>09 | C3 | [C3.2](catalogue/C3-artwork.md#c32) | Use a single expiry timer for unleased web artwork. | Expired idle URLs are revoked, active leases survive suspension and reacquisition. |
| <a id="step-10"></a>10 | C3 | [C3.1](catalogue/C3-artwork.md#c31) | Use bounded geometric body growth and account for retained capacity. | Fewer reallocations with fragmented images. Preserve exact lengths, handoff and memory cap. |
| <a id="step-11"></a>11 | C4 | [C4.1](catalogue/C4-handoff.md#c41) | Store only populated verified routes, scrub owned results and reuse batch scratch. | Remove empty 2 KiB slots while preserving selection order, cancellation and cookie isolation. |
| <a id="step-12"></a>12 | D1 | [D1.1](delivery/D1-accounts.md#d11) | Cache bounded account pages by revision and offset, elect one reader per page and release locks during I/O. | No duplicate overlapping page reads. Preserve rate limits, cancellation and changed-key rejection. |
| <a id="step-13"></a>13 | R4 | [R4.4](runtime/R4-integrations.md#r44) | Drive automatic and settings checks from one session timer and status store. | No duplicate busy timers. Preserve explicit confirmation, cooldown and restart behavior. |
| <a id="step-14"></a>14 | R4 | [R4.1](runtime/R4-integrations.md#r41) · [R4.2](runtime/R4-integrations.md#r42) | Refresh support asynchronously and retain QR rows with the immutable parsed links. | Cached links return without waiting for I/O. One refresh per window and one encoding per unchanged URL. |
| <a id="step-15"></a>15 | R4 | [R4.3](runtime/R4-integrations.md#r43) | Share the unchanged-body check before syncing support and announcement files. | Fewer syncs on repeated bodies. Preserve 404 handling and recovery after failed writes. |
| <a id="step-16"></a>16 | S1 | [S1.1](storage/S1-files.md#s11) | Memoize directory ordering and avoid a terminal listing reload for size-only results. | No re-sort per progress tick. Keep numeric order and reload after mutation or partial error. |
| <a id="step-17"></a>17 | S2 | [S2.1](storage/S2-library.md#s21) | Build a short-lived first-row map for preserved inventory sizes. | Linear matching on disjoint inventories, identical duplicate-key behavior and shorter lock holds. |
| <a id="step-18"></a>18 | S2 | [S2.2](storage/S2-library.md#s22) | Return on an exact directory component while fully checking folded-only matches. | Fewer directory visits and identical repair eligibility on ambiguous, missing or cancelled walks. |
| <a id="step-19"></a>19 | S4 | [S4.1](storage/S4-installation.md#s41) | Project only current install poll fields and revalidate the live job before cleanup. | Copied bytes no longer grow with sibling packages. Keep reclaim, recovery and stale-job guards. |
| <a id="step-20"></a>20 | S4 | [S4.2](storage/S4-installation.md#s42) | Choose eviction victims in place and recycle unreferenced blocks within the stream budget. | Fewer allocations without extra provider requests, altered byte order or a higher capacity limit. |
| <a id="step-21"></a>21 | R2 | [R2.1](runtime/R2-persistence.md#r21) | Check the synced generation before printing obsolete snapshots. Keep the final writer check. | Skipped print only after a newer durable save. Retry after failed directory sync. |
| <a id="step-22"></a>22 | R2 | [R2.2](runtime/R2-persistence.md#r22) | Use an ordered, capacity-bounded restore path for favorites if list sizes justify a temporary set. | First occurrence wins. Compare full and typical lists for CPU and extra heap. |
| <a id="step-23"></a>23 | U1 | [U1.1](interface/U1-browsing.md#u11) | Delay Browse and Discover orderings until a consuming panel needs them. | No unused full sorts after an unrelated refresh. Check first-entry delay, scroll and ordering. |
| <a id="step-24"></a>24 | U1 | [U1.2](interface/U1-browsing.md#u12) | Retain unchanged metadata projections by page and scope, discarding obsolete pages. | Merge work tracks changed rows. Preserve retry, priority and the existing 32-ID batches. |
| <a id="step-25"></a>25 | U2 | [U2.1](interface/U2-details.md#u21) · [U2.3](interface/U2-details.md#u23) | Index option joins, then gate chooser preparation and version requests on the same visibility decision. | No version request for a never-opened chooser. Preserve immediate themes, ranking and first label latency. |
| <a id="step-26"></a>26 | U2 | [U2.2](interface/U2-details.md#u22) | Match add-on candidates once and index checklist progress by release ID. | Fewer scans on progress changes. Preserve multi-ID, platform, installed and retry behavior. |
| <a id="step-27"></a>27 | U4 | [U4.2](interface/U4-activity.md#u42) | Centralize job command eligibility and build only consumed buttons. | Parity by theme and state, including streamed packages, cancelled partials and disconnected drives. |
| <a id="step-28"></a>28 | U3 | [U3.5](interface/U3-controls.md#u35) | Cache a bounded set of common locale formatters. | Fewer constructions with exact output after locale, time zone and options changes. |
| <a id="step-29"></a>29 | U3 | [U3.1](interface/U3-controls.md#u31) | Keep the best spatial focus candidate in one pass. | Same target sequence on ties and dialogs, without allocating and sorting all candidates. |
| <a id="step-30"></a>30 | U3 | [U3.2](interface/U3-controls.md#u32) | Share the title fitter and coalesce resize and font events. | Fewer layout reads, no clipping on localized, late-loaded or multi-line titles. |
| <a id="step-31"></a>31 | U3 | [U3.3](interface/U3-controls.md#u33) | Navigate Cinema using adjacent frames and neighboring lines only. | Bound geometry reads per step while retaining RTL, screen edges and list growth. |
| <a id="step-32"></a>32 | U3 | [U3.6](interface/U3-controls.md#u36) | Skip inactive shell row factories and searches while retaining return state. | Zero hidden row work on unrelated polls. Restore valid focus, preview and backdrop. |
| <a id="step-33"></a>33 | U3 | [U3.4](interface/U3-controls.md#u34) | Window long Crossbar rails after suppressing hidden work. | Mounted rows stay bounded as the list grows. Verify rapid focus, accessibility and deletion. |
| <a id="step-34"></a>34 | R3 | [R3.1](runtime/R3-platform.md#r31) | Skip the saved image read on Payload Manager disable only. | Zero image bytes read for this branch. Keep enable and autoload matching guards. |
| <a id="step-35"></a>35 | D4 | [D4.1](delivery/D4-downloads.md#d41) | Reuse USB range arrays and connection scratch across batches while preserving stable callback addresses. | Fewer allocations per group with safe final tails, cancellation and handle teardown. |
| <a id="step-36"></a>36 | D4 | [D4.2](delivery/D4-downloads.md#d42) | Hand owned blocks to the writer and recycle them after disk completion. | Remove a payload copy without exceeding the queue budget or advancing checkpoints before sync. |
| <a id="step-37"></a>37 | S3 | [S3.2](storage/S3-archives.md#s32) | Create a bounded writer only when a validated attempt first produces output. | No writer or block reservation before first output. Join on all exits and never publish failed staging. |
| <a id="step-38"></a>38 | S3 | [S3.1](storage/S3-archives.md#s31) · [S3.3](storage/S3-archives.md#s33) | Retain only necessary layout evidence and borrow or move per-format entry names. | Lower path memory with identical root detection, duplicate handling, checksum and preflight decisions. |
| <a id="step-39"></a>39 | S3 | [S3.4](storage/S3-archives.md#s34) | Measure alternating parent syncs. Batch only when the durability boundary can be preserved. | Fewer syncs on alternating paths, bounded descriptors and no publication after a late sync failure. |
| <a id="step-40"></a>40 | T1 | [T1.2](tooling/T1-builds.md#t12) | Write generated asset arrays incrementally to the atomic temporary file. | Byte-identical header, lower peak memory and intact old output on error. |
| <a id="step-41"></a>41 | T1 | [T1.4](tooling/T1-builds.md#t14) | Cache staged checksums within an immutable packaging run only. | Hash unchanged staged files once and independently verify both sorted manifests. |
| <a id="step-42"></a>42 | T1 | [T1.1](tooling/T1-builds.md#t11) | Cache native objects by platform, flags, toolchain and header dependencies. | A one-file edit rebuilds its dependency closure only. Keep embedded and test variants independent. |
| <a id="step-43"></a>43 | T2 | [T2.1](tooling/T2-inspection.md#t21) | Charge Quick Open for uncovered ranges before selecting a prefetch plan. | No redundant fully cached reads, preserve byte and request reserves and original-header verification. |
| <a id="step-44"></a>44 | T2 | [T2.2](tooling/T2-inspection.md#t22) | Skip unchanged hint analysis and publication if both input and output still match. | No idle rewrites, correct recovery after deleted output and same-size edits. |
| <a id="step-45"></a>45 | T2 | [T2.3](tooling/T2-inspection.md#t23) | Buffer and flush checkpoints, avoid fresh-ID rescans and gate any batching to replayable offline inputs. | Fewer writes and identical resume behavior. Keep network checkpoints per page. |
| <a id="step-46"></a>46 | T3 | [T3.1](tooling/T3-diagnostics.md#t31) · [T3.2](tooling/T3-diagnostics.md#t32) | Stream large fixture bodies and narrow both fixture locks to request capture and selection. | Lower fixture RSS and lock duration. Preserve range order, delayed response semantics and corruption detection. |
| <a id="step-47"></a>47 | T3 | [T3.3](tooling/T3-diagnostics.md#t33) | Replay busy benchmark histories offline and bound backoff by the trial deadline. | Fewer status reads within a defined detection delay. Never repeat a run request. |

<a id="scope-2"></a>

## 2 systems

| Step | Systems | Findings | Change | Acceptance check |
|---:|---|---|---|---|
| <a id="step-48"></a>48 | D4, S4 | [D4.3](delivery/D4-downloads.md#d43) | Give validators one owner first. Then carry proven identity into immediate download fallback only when disk and source still agree. | No leaked or stale header on replacement. One preflight for an eligible fallback and a fresh probe on uncertainty. |
| <a id="step-49"></a>49 | C1, R2 | [C1.3](catalogue/C1-catalogue.md#c13) | Write the cache header and borrowed parts through the existing atomic state-file path. | Eliminate the 4,275,739-byte concatenation for the pinned input. Compare exact cache bytes and failed replace behavior. |
| <a id="step-50"></a>50 | C1, S2 | [C1.5](catalogue/C1-catalogue.md#c15) · [S2.3](storage/S2-library.md#s23) | Build one generation-bound artwork lookup with separate archive ambiguity and curated first-match rules. | No catalogue-wide scan per library row. Preserve the real multi-owner ID, missing art fallback and swap safety. |
| <a id="step-51"></a>51 | D2, R2 | [D2.2](delivery/D2-queue.md#d22) | Commit initial install options and predecessor with new job admission. | One durable save for a new job. Restore exact flags and roll back all changes on failure. |
| <a id="step-52"></a>52 | D1, D2 | [D1.2](delivery/D1-accounts.md#d12) | Queue optional account creates behind one deadline-aware worker after successful admission. | Bound threads and pending bytes. Preserve foreground slots and drop stale optional work. |
| <a id="step-53"></a>53 | S1, S4 | [S1.2](storage/S1-files.md#s12) | Snapshot in-flight install paths once per directory, retaining live validation for actions. | One package lock per listing. Match parent, sibling and state-change behavior. |
| <a id="step-54"></a>54 | S1, S2 | [S1.3](storage/S1-files.md#s13) | Provide a path-only library projection to file guards. | No deep public inventory copy for a listing. On errors keep destructive actions guarded. |
| <a id="step-55"></a>55 | D2, S4 | [S4.3](storage/S4-installation.md#s43) | Invalidate receipt pruning on membership and eligibility changes, including restore and failures. | Unchanged polls skip receipt scans. Settlement and job removal still prune in either order. |
| <a id="step-56"></a>56 | C2, C4 | [C2.4](catalogue/C2-metadata.md#c24) | Grow captured pages to a checked cap with the terminator and sample intact. | Lower capacity for short pages, with correct redirect reset, truncation and sensitive-buffer cleanup. |
| <a id="step-57"></a>57 | C2, C4 | [C4.2](catalogue/C4-handoff.md#c42) | Memoize successful public metadata for converging routes within one collection. | One eligible lookup per final page. Keep choice identity, login and challenge handling separate. |
| <a id="step-58"></a>58 | C3, R1 | [C3.3](catalogue/C3-artwork.md#c33) | Batch due artwork status tickets only for multi-image pending grids. Retain legacy single-image polling. | Fewer local requests and candidate scans. No extra fast-path hop, stale ticket acceptance or duplicate body consumption. |
| <a id="step-59"></a>59 | T1, T3 | [T3.4](tooling/T3-diagnostics.md#t34) | Use one frontend command builder and cache one successful unminified bundle per serial browser suite. | One Deno build for the same input. Keep profiles, optional files and mutable state per case. |
| <a id="step-60"></a>60 | T1, T3 | [T1.3](tooling/T1-builds.md#t13) · [T3.5](tooling/T3-diagnostics.md#t35) | Use one streaming ELF reader with optional staging and marker checks for release and diagnostic tools. | Verify exact snapshot identity, boundary markers, failed copies and memory against local byte sinks only. |

<a id="scope-3"></a>

## 3 systems

| Step | Systems | Findings | Change | Acceptance check |
|---:|---|---|---|---|
| <a id="step-61"></a>61 | R1, R2, S2 | [R1.2](runtime/R1-service.md#r12) · [S2.4](storage/S2-library.md#s24) | Adopt one optional unchanged-response convention for favorites and inventory with independent revision counters. | An authorized matching client skips unchanged arrays. Preserve progress, manual refresh, reconnect and old clients. |
| <a id="step-62"></a>62 | U1, R1, R2 | [U1.3](interface/U1-browsing.md#u13) | Remove grouped aliases in one authorized mutation, one save and one UI update using the favorites revision. | One POST for multiple aliases on new services. No partial commit or stale poll resurrection. |
| <a id="step-63"></a>63 | C1, C2, R1 | [R1.3](runtime/R1-service.md#r13) | Track separate catalogue projection revisions using the earlier view cache. Mark both dirty on uncertain changes. | Fetch only affected lists when provable. Never commit mixed generations or suppress a mirror change. |
| <a id="step-64"></a>64 | C2, C3, C4 | [C4.3](catalogue/C4-handoff.md#c43) | Reuse short-lived validated patch rows across enrichment and latest-version queries. | Fewer page and list requests with identical platform, region and version choices. Keep form tokens out. |
| <a id="step-65"></a>65 | D1, D3, D4 | [D3.2](delivery/D3-transport.md#d32) | Load one filtered cookie source per authenticated range batch and populate isolated handles. | One database load per eligible batch. Refresh on retry or context change, never share credentials globally. |
| <a id="step-66"></a>66 | C2, C4, D3 | [D3.3](delivery/D3-transport.md#d33) | Classify capture failure before scheduling a ban-detection request. | Zero diagnostic GETs for local or pre-HTTP failure. Keep cancellation and ambiguous HTTP classification. |
| <a id="step-67"></a>67 | U1, U3, U4 | [U4.3](interface/U4-activity.md#u43) | Share a single memoized queue summary with distinct count and progress definitions. | One traversal per jobs snapshot. Preserve arithmetic and byte-weighted percentages separately. |

<a id="scope-4"></a>

## 4 systems

| Step | Systems | Findings | Change | Acceptance check |
|---:|---|---|---|---|
| <a id="step-68"></a>68 | D3, R4, S2, S4 | [R4.5](runtime/R4-integrations.md#r45) · [S4.4](storage/S4-installation.md#s44) | Reuse one reset-and-retire helper for exclusive worker handles. Keep the notification burst and each ShadowMount worker isolated. | Fewer accepted sockets on compatible keep-alive fixtures at unchanged request count. Never replay uncertain submissions. |

<a id="scope-5"></a>

## 5 systems

| Step | Systems | Findings | Change | Acceptance check |
|---:|---|---|---|---|
| <a id="step-69"></a>69 | C4, R3, R4, S1, S4 | [R3.3](runtime/R3-platform.md#r33) | After the disabled-tick guard, replace remaining JSON blocker checks with read-only owner predicates. | No status trees on enabled ticks. Match all transitional states, treat unknown as busy and avoid nested locks. |

## Review decisions

- **Connection reuse.** Start with D3.1. Public and Other already request DNS, TLS session and connection sharing. Local deliberately bypasses those pools. Keep one exclusive handle per compatible worker in step 68. Never combine account cookies, installation submissions, notifications and public downloads into a global session. The code provides no evidence that adding a tunnel would reduce work. Keep the installer WebSocket and its lifetime separate.
- **Request counts.** U4.1 cuts client refresh triggers. R1.2 and S2.4 shrink surviving replies. R1.3 avoids entire list fetches. C3.3 affects browser polling, while C4.3 affects upstream calls. Track local GETs, provider GETs, connection accepts and bytes independently. Count each avoided call once.
- **Shared logic.** Use one lookup entry point with separate ownership rules for archive and curated titles. Reuse the existing atomic writer for catalogue cache slices. Keep the two revision counters in step 61 independent. Keep per-theme rendering and a single job-command policy. T1.3 and T3.5 share the snapshot reader, with separate release and diagnostic policies.
- **Scope of validation.** A shared helper changes one system when its caller contract stays unchanged. A change to a caller and the service contract counts both. A combined step uses the union of its component systems. Verify downstream consumers even when they require no edits.
- **Rollout.** Ship the accepting side of optional API fields first. Old clients must keep receiving full replies. Switch the reader only after stale, cancelled, re-paired and older-service cases pass. Keep the previous path available until fixture parity is established. Revert by step if memory, responsiveness, data durability or isolation regresses.

<a id="held"></a>

## Decisions outside the queue

| Discovery | Systems | Decision |
|---|---|---|
| [C1.1](catalogue/C1-catalogue.md#c11) | C1 | Defer the package ownership index. No group in the pinned publication takes this branch. Recheck if non-ID groups become common. |
| [C1.4](catalogue/C1-catalogue.md#c14) | C1, P6 | Reject reuse of old compressed parts under the current format. All parts must carry the new revision. Keep full validation. |

## Validation during implementation

Read [TOOLS.md](../TOOLS.md) and select the narrowest applicable row in [TESTS.md](../TESTS.md) before changing tests. The table groups future checks to avoid rebuilding or running the same suite for each finding. Use one cached build per unchanged target and feature set. Reuse immutable inputs and isolate directories, mutable queues and account state. Run the nearest case first, then only the affected neighbors.

| Work | First check and related cases |
|---|---|
| C1–C4, R1, R2 | Reuse wire, projection, cache and artwork fixtures. Batch affected `cargo xtask test catalog` cases as needed, including atomic refresh and restore. Use local fixtures only. |
| U1–U4 and client polling | Replay the [profile](PROFILE.md) for data operations. Select affected browse, pagination or download-choice cases in one xtask test process. Use Firefox only for interactions requiring a renderer, one thread and one profile per case. |
| D1–D4 | Start with the affected transfer, range, queue or curl-pool case. Use one local links integration pass only for combined admission, delivery and restart work. Verify successful and failed checkpoints. |
| S1–S4 | Select verification, extraction, receipt or stream cases by the changed path. Run the local replacement fixture only for lifecycle changes. Exclude the real-volume reclaim suite. |
| R3, R4 and tooling | Replay saved status transitions, local message sinks and temporary build fixtures. Compare bytes, cache hits and invocation counts. Keep console diagnostics static or replayed from files. |

The discovery documents give each step's success and failure conditions. Collect a before/after result for the same fixture, resolve disagreements before widening scope and skip speculative changes when the measured cost is absent. No live console, external provider or release operation is part of this validation plan.
