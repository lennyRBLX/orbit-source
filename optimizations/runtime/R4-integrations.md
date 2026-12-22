# R4 · Feeds, updates, diagnostics and notifications

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Rust basenames resolve under `crates/orbit-archive/src/backend/`. Other paths start at the repository root.

<a id="r44"></a>

## R4.4 · Coordinate automatic checks with the settings panel

[Source step 13](../PLAN.md#step-13) · 1 system · R4

[`src/App.tsx:466–475,1048`](../../src/App.tsx#L466) mounts UpdateNotice even when hidden by autoOpen. Its automatic POST repeats after two seconds when busy ([`src/UpdateNotice.tsx:29–67`](../../src/UpdateNotice.tsx#L29)), alongside the two-second GET in [`src/Updates.tsx:28–58`](../../src/Updates.tsx#L28) mounted by [`src/AutoStart.tsx:311`](../../src/AutoStart.tsx#L311). [`updates.rs:675–685`](../../crates/orbit-archive/src/backend/updates.rs#L675) already suppresses redundant upstream checks, but updates_status still reads saved version on autoboot and builds JSON ([`updates.rs:599–655`](../../crates/orbit-archive/src/backend/updates.rs#L599)).

Share one per-session status store and timer. Use the automatic check response when due, otherwise one status GET while busy or observing restart. Honor cooldowns, pause idle hidden polling and refresh on visibility return. Keep explicit confirmation actions independent and preserve restart disconnect handling. Compare local requests, saved-version reads and notice freshness with settings open, hidden and reopening. R3.3 addresses the independent power caller.

<a id="r41"></a>

## R4.1 · Move support refresh outside the status lock

[Source step 14](../PLAN.md#step-14) · 1 system · R4

[`support.rs:295–324`](../../crates/orbit-archive/src/backend/support.rs#L295) (status) holds STATE through fetch, parse, disk replacement and response construction. In the [single listener loop](../../crates/orbit-archive/src/backend/http_listener.rs#L306), a synchronous refresh can delay unrelated routes as well as the next support read. Reuse the single-worker, stale-response pattern in [`announcements.rs:387–425`](../../crates/orbit-archive/src/backend/announcements.rs#L387) (State::poll), sharing scheduling and completion logic while preserving separate parsing, limits, refresh windows and 404 rules. Return cached or fallback links immediately with a refreshing flag. Adapt the one-shot load at [`src/Support.tsx:12–18`](../../src/Support.tsx#L12) to recheck only while visible, mounted and pending. Join at shutdown before closing the directory. Measure initial response latency, extra local polls and upstream requests with concurrent opens, slow responses and failed refreshes.

<a id="r42"></a>

## R4.2 · Reuse support QR rows

[Source step 14](../PLAN.md#step-14) · 1 system · R4

[`support.rs:225–266,311–321`](../../crates/orbit-archive/src/backend/support.rs#L225) (links_json) encodes each URL even on memory hits. [`src/Support.tsx:19–22`](../../src/Support.tsx#L19) rebuilds the SVG path on render. Cache immutable QR rows with the current parsed links only and memoize the selected path by row identity. Return separately owned JSON per caller. Compare QR encoder calls, response CPU and retained bytes across repeated opens and URL changes.

<a id="r43"></a>

## R4.3 · Skip identical feed writes

[Source step 15](../PLAN.md#step-15) · 1 system · R4

Both [`support.rs:311–317`](../../crates/orbit-archive/src/backend/support.rs#L311) (status) and [`announcements.rs:367–380`](../../crates/orbit-archive/src/backend/announcements.rs#L367) (refresh) replace and sync on each valid 200. Centralize a bounded byte comparison against the persisted file before replacement. Keep validation, atomic writes for missing or changed bytes, retry after failed writes and announcement 404 removal. Measure reads versus avoided syncs on unchanged and changed fixtures. This local comparison does not reduce upstream traffic.

<a id="r45"></a>

## R4.5 · Reuse a private notification connection within a burst

[Source step 68](../PLAN.md#step-68) · 4 systems · D3, R4, S2, S4

[`ntfy.rs:261–288`](../../crates/orbit-archive/src/backend/ntfy.rs#L261) drains messages sequentially, but [`transfer_curl.rs:880–915`](../../crates/orbit-archive/src/backend/transfer_curl.rs#L880) (post_notification) creates and drops a local easy handle per message. Public feed and update requests already select Pool::Other ([`transfer_curl.rs:715,794`](../../crates/orbit-archive/src/backend/transfer_curl.rs#L715)). Preserve LAN isolation. Keep an exclusive easy handle in the sender only while draining the same target and configuration, resetting all request options before borrowed headers, credentials and body expire. Destroy on configuration change, idle, cancellation or failure. Keep test sends isolated and never replay uncertain POSTs. Compare accepted sockets and delivered order on a local keep-alive fixture, forced close and credential rotation. Coordinate once with D3. No global tunnel or cookie sharing.

<details>
<summary>File inventory · 24 primary files</summary>

**`backend`**

[announcements.h](../../backend/announcements.h) · [diagnostics_access.c](../../backend/diagnostics_access.c) · [notify_access.c](../../backend/notify_access.c) · [ntfy.h](../../backend/ntfy.h) · [support.h](../../backend/support.h) · [updates_access.c](../../backend/updates_access.c)

**`config`**

[notification-messages.json](../../config/notification-messages.json)

**`crates/orbit-archive/src/backend`**

[announcements.rs](../../crates/orbit-archive/src/backend/announcements.rs) · [diagnostics.rs](../../crates/orbit-archive/src/backend/diagnostics.rs) · [notify.rs](../../crates/orbit-archive/src/backend/notify.rs) · [ntfy.rs](../../crates/orbit-archive/src/backend/ntfy.rs) · [public_feed.rs](../../crates/orbit-archive/src/backend/public_feed.rs) · [support.rs](../../crates/orbit-archive/src/backend/support.rs) · [updates.rs](../../crates/orbit-archive/src/backend/updates.rs)

**`src`**

[AnnouncementNotice.tsx](../../src/AnnouncementNotice.tsx) · [Diagnostics.tsx](../../src/Diagnostics.tsx) · [NotificationSetting.tsx](../../src/NotificationSetting.tsx) · [NtfySetting.tsx](../../src/NtfySetting.tsx) · [Support.tsx](../../src/Support.tsx) · [UpdateNotice.tsx](../../src/UpdateNotice.tsx) · [Updates.tsx](../../src/Updates.tsx) · [support-default.json](../../src/support-default.json) · [support.css](../../src/support.css) · [updateStatus.ts](../../src/updateStatus.ts)

</details>
