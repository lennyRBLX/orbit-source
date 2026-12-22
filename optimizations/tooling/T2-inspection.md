# T2 · Archive inspection and research

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths start at orbit-source/tools/xtask/src. Static inspection only.

<a id="t21"></a>

## T2.1 · Budget Quick Open against missing bytes

[Source step 43](../PLAN.md#step-43) · 1 system · T2

[`archive/quick_open.rs:123–136`](../../tools/xtask/src/archive/quick_open.rs#L123) (prefetch) merges header ranges and checks the entire list against spare requests and bytes before [`archive/range.rs:211–229`](../../tools/xtask/src/archive/range.rs#L211) (prefetch) skips single-block cache hits. Adjacent cached blocks covering one span still cause a reread. Partial hits fetch full spans. In contrast, read at :173–209 stops at the next cached offset. File::fetch at :35–51 seeks and reads each span even within an eight-span batch. These are local reads in the file inspector.

Plan uncovered intervals against the cache before judging each gap candidate. Compare split and contiguous plans when splitting would spend extra requests. Execute the chosen plan through existing fetch checks with the traversal reserve, range caps, retries and eight-span batching intact. Preserve full original-header verification. Compare recorded spans, budget failures and file lists for adjacent, partial and cold blocks in the existing RAR5 fixture, including invalid index fallback.

<a id="t22"></a>

## T2.2 · Skip idle hint passes

[Source step 44](../PLAN.md#step-44) · 1 system · T2

[`archive_hints.rs:161–197`](../../tools/xtask/src/archive_hints.rs#L161) (run) rereads and parses the full report, computes evidence for every row and atomically replaces the output every 15 seconds while active. PATTERNS and evidence already reuse compiled expressions and deduplicate components within one result (:24–94).

Keep a digest of the last successfully processed input and skip decoding, matching and publication on identical bytes if the output still matches the last published file. Recompute after deletion or replacement. This keeps one input read per tick and avoids relying on coarse timestamps. Preserve final-phase handling and the input/output alias check. Count evidence calls and replacements over unchanged ticks, a same-size edit and completion. Compare the last output to one-shot generation.

<a id="t23"></a>

## T2.3 · Reduce repeated research checkpoint work

[Source step 45](../PLAN.md#step-45) · 1 system · T2

[`research.rs:228–301`](../../tools/xtask/src/research.rs#L228) (save, scan) scans existing rows with retain and pretty-serializes the growing report into an unbuffered temporary File after every result. For n fresh IDs that writes n(n+1)/2 row instances before finalization. The done set already avoids completed IDs on resume and HttpReader reuses one client (:395–427).

Buffer serialization and explicitly flush before persist. Track IDs already present to avoid retain for fresh rows. For offline BrowserCaptures only, consider checkpointing batches with mandatory saves on stop, error and completion if replay of the last local batch is acceptable. Keep per-page HTTP checkpoints, pacing, no-clobber creation, path validation and progress semantics. Compare write calls, serialized bytes and resumed output for fresh, duplicate, failed and interrupted captures. Buffering alone reduces calls but leaves the byte count unchanged.

<details>
<summary>File inventory · 11 primary files</summary>

**`tools/xtask/src`**

[archive_hints.rs](../../tools/xtask/src/archive_hints.rs) · [research.rs](../../tools/xtask/src/research.rs)

**`tools/xtask/src/archive`**

[bytes.rs](../../tools/xtask/src/archive/bytes.rs) · [classify.rs](../../tools/xtask/src/archive/classify.rs) · [mod.rs](../../tools/xtask/src/archive/mod.rs) · [package.rs](../../tools/xtask/src/archive/package.rs) · [quick_open.rs](../../tools/xtask/src/archive/quick_open.rs) · [range.rs](../../tools/xtask/src/archive/range.rs) · [rar.rs](../../tools/xtask/src/archive/rar.rs) · [seven.rs](../../tools/xtask/src/archive/seven.rs) · [tests.rs](../../tools/xtask/src/archive/tests.rs)

</details>
