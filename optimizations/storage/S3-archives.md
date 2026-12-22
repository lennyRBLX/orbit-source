# S3 · Archive inspection and extraction

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Static audit of orbit-source. Bare Rust filenames are relative to `crates/orbit-archive/src/backend/`. Other paths start at the repository root. Validation below is proposed.

<a id="s32"></a>

## S3.2 · Defer writer startup until validation succeeds

[Source step 37](../PLAN.md#step-37) · 1 system · S3

[`extract.rs:445–480`](../../crates/orbit-archive/src/backend/extract.rs#L445) `extract_attempt` starts a thread before decoding for each attempt, including failures before any output. [`writer.rs:11–12,38–62`](../../crates/orbit-archive/src/backend/writer.rs#L11) `Writer::start` reserves four reusable blocks, each up to 4 MiB, at full capacity when expected is zero. This figure describes reserved capacity. Resident memory was not measured here.

Let Staging own an optional writer started on first output after checks. Use the checked declared total ([`extract.rs:367`](../../crates/orbit-archive/src/backend/extract.rs#L367)) to size unknown-length work. Keep the bounded pool, finish any started worker on every exit, preserve error precedence and discard failed staging. Count starts, reserved bytes and peak memory on malformed, empty, retry and successful inputs. Verify cancellation and disk failures never publish.

<a id="s31"></a>

## S3.1 · Keep only layout evidence during inspection

[Source step 38](../PLAN.md#step-38) · 1 system · S3

[`extract.rs:533–619`](../../crates/orbit-archive/src/backend/extract.rs#L533) `Inspection::check/layout` retains every lowercased file path and size, sorts them all, then uses the extremes for root containment and searches for matching boots. Ordinary assets dominate retained names in asset-heavy archives.

Track file count, total bytes, lexical extremes and only parameter and boot candidates by root. Reuse the normalized path for ASCII folding. For duplicate candidate names retain the current ordering and lookup semantics or fall back to the existing layout algorithm. Preserve single-file image/package recognition, clutter and safety checks, overflow handling and cancellation. Compare retained path bytes and classification on large inventories, conflicting roots, empty boots and duplicate names.

<a id="s33"></a>

## S3.3 · Reduce duplicate member metadata

[Source step 38](../PLAN.md#step-38) · 1 system · S3

[`seven.rs:13–26,130–190`](../../crates/orbit-archive/src/backend/seven.rs#L13) `decode` retains owned copies of included paths alongside archive.files. Store inclusion bits and borrow names from the parsed archive when streaming, including blockless entries. Adapt the entry view to avoid a second string allocation. In [`rar.rs:185–220`](../../crates/orbit-archive/src/backend/rar.rs#L185) `decode` move the listing entry into checked after recording flags needed for processing, avoiding the listing clone as [`zip.rs:141–169`](../../crates/orbit-archive/src/backend/zip.rs#L141) already does.

Preserve preflight before writes, RAR and ZIP second-pass comparisons, solid block ordering and checksum completion. Compare path allocations and peak memory for many short members and long paths. Check excluded, empty, damaged and unsafe members across formats.

<a id="s34"></a>

## S3.4 · Batch parent syncs across interleaved directories

[Source step 39](../PLAN.md#step-39) · 1 system · S3

[`writer.rs:145–189`](../../crates/orbit-archive/src/backend/writer.rs#L145) `write_files` already merges consecutive parent syncs. Alternating parents force a sync on each switch. If traces show this pattern, retain a small bounded set of dirty parent descriptors keyed by device and inode, syncing on eviction and before successful finish. Keep per-file sync and close, propagate errors before publication and cap descriptor pressure. Compare sync counts, elapsed time and descriptor peaks for grouped versus alternating entries. Reject if delayed directory sync conflicts with the required durability boundary.

<details>
<summary>File inventory · 9 primary files</summary>

**`backend`**

[extract.h](../../backend/extract.h)

**`crates/orbit-archive/src`**

[lib.rs](../../crates/orbit-archive/src/lib.rs) · [seven_header.rs](../../crates/orbit-archive/src/seven_header.rs)

**`crates/orbit-archive/src/backend`**

[extract.rs](../../crates/orbit-archive/src/backend/extract.rs) · [rar.rs](../../crates/orbit-archive/src/backend/rar.rs) · [seven.rs](../../crates/orbit-archive/src/backend/seven.rs) · [writer.rs](../../crates/orbit-archive/src/backend/writer.rs) · [zip.rs](../../crates/orbit-archive/src/backend/zip.rs)

**`src`**

[ArchiveSetting.tsx](../../src/ArchiveSetting.tsx)

</details>
