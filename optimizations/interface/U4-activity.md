# U4 · Download activity and history

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths relative to src/. Static findings and proposed checks.

<a id="u41"></a>

## U4.1 · Stop refreshing the whole service for unchanged link checks

[Source step 02](../PLAN.md#step-02) · 1 system · U4

[`App.tsx:811–817`](../../src/App.tsx#L811) and [`Downloads.tsx:181–182`](../../src/Downloads.tsx#L181) pass orbit.refresh to [`AddLinks.tsx:79–105`](../../src/AddLinks.tsx#L79). follow waits 700 ms between requests, sets status and triggers refresh for every matching reply, even unchanged checks. Errors or another batch ID can loop until unmount. [`useOrbit.ts:104–111,154–162,209`](../../src/useOrbit.ts#L104) already joins overlapping refreshes and polls independently. Each non-overlapping refresh can request system and activity again.

Handle terminal POST replies directly. Compare batch and item state before publishing. Refresh for newly queued jobs and completion, coalescing both on the same reply. Keep normal browser-handoff updates responsive. Back off repeated errors, pause hidden polling and resume immediately on visibility. Surface superseded batches with a status retry, never replay a submission. Compare /links and /system counts, time to handoff and final queue visibility through stalled, mixed, replaced and completed batches. Coordinate with R1 polling metrics. Preserve batched link submission and [`HistoryRemoval.tsx:44`](../../src/HistoryRemoval.tsx#L44) bulk removal.

<a id="u42"></a>

## U4.2 · Consolidate action policy and defer hidden buttons

[Source step 27](../PLAN.md#step-27) · 1 system · U4

[`Downloads.tsx:109–135`](../../src/Downloads.tsx#L109) already indexes game identity and groups jobs once per input. Store then reimplements action rules (:535–623) from [`jobs.ts:102–149`](../../src/jobs.ts#L102). [`CrossbarDownloads.tsx:99–108,139–185,281–303`](../../src/interfaces/CrossbarDownloads.tsx#L99) under interfaces/ builds actions and button elements for every row even though [`interfaces/CrossbarList.tsx:116`](../../src/interfaces/CrossbarList.tsx#L116) displays only focused actions. [`interfaces/PanoramaDownloads.tsx:112–117,169–175,215–223,307–310`](../../src/interfaces/PanoramaDownloads.tsx#L112) builds actions for every tile and recomputes them for section actions. Both scan drives again inside jobActions.

Have one policy return commands and disabled states using the already resolved drive. Keep theme order, queue accessibility labels and dialogs in adapters. Explicitly preserve Store exclusions for streamed packages and cancelled partials and review removingFiles differences before sharing defaults. In Crossbar pass a deferred action component using current job props. In Panorama resolve only requested actions and reuse them within the render. Check command parity and disabled states across retry, disconnect, password, shutdown, removal and queue edges. Count action builds and allocated buttons per focus move and poll independently of U3.4.

<a id="u43"></a>

## U4.3 · Compute download counters once per snapshot

[Source step 67](../PLAN.md#step-67) · 3 systems · U1, U3, U4

[`App.tsx:388`](../../src/App.tsx#L388) filters jobs for an active count each render. [`interfaces/Shell.tsx:102–110`](../../src/interfaces/Shell.tsx#L102) useDownloadSummary memoizes but filters twice and reduces three times. [`interfaces/CrossbarDownloads.tsx:296–298`](../../src/interfaces/CrossbarDownloads.tsx#L296) filters Active and reduces again. These are overlapping totals with different denominators.

Provide a memoized summary at App keyed by jobs and pass it to shell and Downloads. In one pass count running and downloading separately, accumulate speed only for downloading, clamp received per running job and keep the downloading-only arithmetic mean of progress separate from the shell's byte-weighted fraction. Compute the extra mean only where consumed. Compare traversals and temporary arrays per snapshot and unrelated focus change. Verify unequal file sizes, unknown totals, extraction, retry and empty queues. Leave view grouping local to mounted Downloads.

<details>
<summary>File inventory · 11 primary files</summary>

**`src`**

[AddLinks.tsx](../../src/AddLinks.tsx) · [DownloadLimit.tsx](../../src/DownloadLimit.tsx) · [DownloadRetrySettings.tsx](../../src/DownloadRetrySettings.tsx) · [Downloads.tsx](../../src/Downloads.tsx) · [HistoryRemoval.tsx](../../src/HistoryRemoval.tsx) · [QueuePosition.tsx](../../src/QueuePosition.tsx) · [jobs.ts](../../src/jobs.ts) · [queue-position.d.mts](../../src/queue-position.d.mts) · [queue-position.mjs](../../src/queue-position.mjs)

**`src/interfaces`**

[CrossbarDownloads.tsx](../../src/interfaces/CrossbarDownloads.tsx) · [PanoramaDownloads.tsx](../../src/interfaces/PanoramaDownloads.tsx)

</details>
