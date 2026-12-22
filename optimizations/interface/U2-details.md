# U2 · Details, sources and add-ons

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths relative to src/. Static review with proposed checks.

<a id="u21"></a>

## U2.1 · Prepare versions only for a visible chooser

[Source step 25](../PLAN.md#step-25) · 1 system · U2

[`Details.tsx:202–262`](../../src/Details.tsx#L202) joins platform and community releases with nested find/some, overlays provider facts, ranks and partitions on every render. [`downloadChoice.ts:109–113,130–150`](../../src/downloadChoice.ts#L109) already computes ranking keys once per link per sort. [`Details.tsx:656–707`](../../src/Details.tsx#L656) builds Store sourceList JSX including releaseState and repeated labels before theme branches, even if neither Store consumer (:786,1853) is mounted. Crossbar, Panorama and Cinema separately map choices (:1070,1347,1578). This creates elements that never mount.

Index first community matches by ID and original game IDs in a set. Preserve platform, duplicate and fallback order. Memoize overlays by actual release, provider, listing and browser inputs. Keep unsorted availability and preferred selection live (:277–288). Move ranking and shared label preparation behind the active chooser, keeping theme markup separate and updating dynamic presence, locale, account and firmware flags. Compare join comparisons, sort calls and option allocations on progress-only renders, then verify ranking, missing providers, saved selection and focus across themes.

<a id="u23"></a>

## U2.3 · Gate the latest-version lookup

[Source step 25](../PLAN.md#step-25) · 1 system · U2

[`Details.tsx:291–295`](../../src/Details.tsx#L291) calls useCurrentGameVersion on eligible details entry. Only the chooser labels at :688,1075,1358,1598 consume the result. On cache miss [`catalog/collect.ts:299–336`](../../src/catalog/collect.ts#L299) requests /game-version and can poll pending replies even if no chooser opens.

Use the U2.1 visibility condition to pass an empty game ID until needed, including immediate Panorama display and automatic handoff opening. Keep the scoped release key, expiry, bounded retries and abort cleanup. Check backend request counts for open-and-back, open chooser, rapid platform switch and warm reopen. Measure time to Latest label since gating delays cold results. Trace downstream via [`crates/orbit-archive/src/backend/http_routes.rs:177,342`](../../crates/orbit-archive/src/backend/http_routes.rs#L177) and [`artwork.rs:511–539`](../../crates/orbit-archive/src/backend/artwork.rs#L511) game_version_get (C3), separating avoided client requests from C2 patch work. No backend change required.

<a id="u22"></a>

## U2.2 · Match add-ons once per title and platform

[Source step 26](../PLAN.md#step-26) · 1 system · U2

[`Details.tsx:330–336`](../../src/Details.tsx#L330) invokes useEverything even with a closed checklist. [`GetEverything.tsx:95–99,137–154`](../../src/GetEverything.tsx#L95) scans the catalogue for anchors, maps all add-ons after hydration and calls checklistRows, which invokes addonOptions again ([`bundle.ts:20–29,50–67`](../../src/bundle.ts#L20)). The rows memo depends on release identity, which U2.1 can recreate. Progress joins each item via rows.find (:158–162).

Collect matching anchors and direct choices together per catalogue, normalized title ID and platform. Hydrate only matching candidates, then recheck actual title and platform on expanded releases. Retain order, multi-ID anchors, direct DLC, installed-game exclusion, closed offer text and active progress. Index rows by first release ID for progress. Measure visited releases and allocations through open, tick changes, retry and close. Count shared identity savings only once with U2.1. Existing hydration already gates on open and feeds grouped requests to the scoped cache ([`GetEverything.tsx:105–134`](../../src/GetEverything.tsx#L105), [`catalog/collect.ts:119–144`](../../src/catalog/collect.ts#L119)).

<details>
<summary>File inventory · 10 primary files</summary>

**`src`**

[AddonInfo.tsx](../../src/AddonInfo.tsx) · [Details.tsx](../../src/Details.tsx) · [GameDetailsMedia.tsx](../../src/GameDetailsMedia.tsx) · [GameInsights.tsx](../../src/GameInsights.tsx) · [GameSheet.tsx](../../src/GameSheet.tsx) · [GetEverything.tsx](../../src/GetEverything.tsx) · [bundle.ts](../../src/bundle.ts) · [details.css](../../src/details.css) · [downloadChoice.ts](../../src/downloadChoice.ts) · [insights.ts](../../src/insights.ts)

</details>
