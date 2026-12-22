# Host profile

[Audit index](README.md) · [Implementation order](PLAN.md) · [Reproduction](REPRODUCE.md)

**Two measured costs inform the first changes.** An equal catalogue comparison took 16.60 ms of process CPU on a reduced fixture. Cache replacement builds a second contiguous 4,275,739-byte buffer for this publication. The first is a measured operation and the second is an exact byte count from the writer. Neither predicts PS5 performance.

## Catalogue reader

Apple M4 Mac, Rust 1.100.0 release, source `b1ffdff`, store data `1f16960`. The temporary program imported [catalog_wire.rs](../crates/orbit-archive/src/catalog_wire.rs). Each operation ran once to warm up and 15 times on the same input. One part was active at a time. Values are median CPU milliseconds, with elapsed medians in parentheses. The standalone wire process reached 22,216,704 bytes RSS. File loading and output allocation were outside timed operations.

| Part | Rows | Compressed → wire bytes | Digest | Inflate and CRC | Visit rows |
|---|---:|---:|---:|---:|---:|
| Games | 6,296 | 2,168,494 → 7,136,336 | 0.836 (0.837) | 14.008 (14.277) | 0.089 (0.090) |
| Release locations | 4,116 | 1,628,582 → 7,705,188 | 0.638 (0.650) | 11.195 (11.326) | 0.040 (0.040) |
| Add-ons | 1,723 | 291,111 → 1,343,582 | 0.113 (0.113) | 2.397 (2.452) | 0.012 (0.012) |
| Franchises | 281 | 13,468 → 34,745 | 0.005 (0.006) | 0.049 (0.050) | 0.001 (0.002) |

The visitor checked row counts and header structure with each file's own header, passing row slices to a no-op consumer. It excludes JSON construction, indexing and projection. Verified each compressed hash against the tracked manifest separately. The runtime's independent manifest checks must stay in place.

- [C1.3](catalogue/C1-catalogue.md#c13) — [write_cache](../crates/orbit-archive/src/backend/catalog_refresh.rs#L166) concatenates 4,101,656 compressed bytes, 174,055 manifest bytes and 28 framing bytes. The temporary copy coexists with the source buffers. This gives a concrete allocation target, independent of OS page residency.
- [C1.5](catalogue/C1-catalogue.md#c15) and [S2.3](storage/S2-library.md#s23) — The games carry 4,701 title ID occurrences, 4,700 distinct IDs and one ID with multiple owners. A valid miss or unique hit in [catalog_archive_game_for_title_locked](../crates/orbit-archive/src/backend/catalog_index.rs#L426) examines all 6,296 game rows to exclude ambiguity. Preserve a separate ambiguous result even if a first-match map would be simpler.
- [C1.1](catalogue/C1-catalogue.md#c11) — All 4,116 release and 1,723 add-on groups use kind 2. The linear package-index branch ran zero times in a replay of the selector. Leave it alone for this workload.
- [C1.4](catalogue/C1-catalogue.md#c14) — Every new revision changes the embedded header in each part. Production [open_part](../crates/orbit-archive/src/backend/catalog_wire.rs#L188) and [header](../crates/orbit-archive/src/catalog_wire.rs#L105) require the publication revision. Reusing old parts would fail validation.

## UI operations

Deno 2.9.8, V8 15.0, local modules only. The fixture keeps each published game's ID, title, date, title IDs and regions. It creates one catalogue-only release per game, with zero size and download count one. This yielded 6,296 game objects and 6,175 grouped cards. Query `star` matched 117 cards. Three warmups and 21 samples per operation. Process CPU includes V8 background work and can exceed elapsed time.

| Operation | Median CPU ms | Median elapsed ms |
|---|---:|---:|
| [shareSnapshot](../src/snapshot.ts#L3) on equal independent objects | 16.600 | 16.823 |
| [groupGames](../src/catalog/categorize.ts#L65) | 2.958 | 3.154 |
| [groupBrowseGames](../src/catalog/categorize.ts#L121) | 3.117 | 3.105 |
| [browseGames](../src/catalog/qualify.ts#L356) default filters | 4.223 | 2.501 |
| Size descending, all sizes tied | 1.432 | 1.618 |
| [discoverRows](../src/catalog/qualify.ts#L114) | 0.674 | 0.391 |
| [choiceCounts](../src/catalog/qualify.ts#L224) for regions | 2.400 | 2.428 |
| [searchGames](../src/catalog/qualify.ts#L330) warm | 0.492 | 0.498 |

The first elapsed-only pass gave 28.496 ms for the equal snapshot. After high host contention in that run, a second pass added process CPU timing and yielded the table above. A repeat using an independently exported, byte-identical fixture gave 22.484 ms elapsed and 21.775 ms CPU. This spread is a reason to compare allocation counts and repeated medians. Deno reached 267,550,720 bytes RSS including the runtime, copies and all benchmark tasks. The UI already skips catalogue work when identity and remote generation match. R1.1 measures a full equal refresh. Ordinary activity polls handle smaller inputs. R1.3 can avoid some refreshes entirely. Measure the remaining calls after each change to avoid adding their savings twice.

Neither profile runs the host service, a browser renderer, real transfers or a PS5. The network, storage, queue and install recommendations are based on code paths. Their proposed counters and fixture checks are future work. No game, provider or console endpoint was contacted.

While the review was in progress, the store working tree changed its staging inputs, games file and manifest. The final Rust measurements use isolated Git exports at the pinned revisions. The UI input was byte-identical to a fresh export. No local edits were reverted.
