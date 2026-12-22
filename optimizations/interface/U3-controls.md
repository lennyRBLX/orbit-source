# U3 · Navigation, themes and shared controls

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths relative to src/. Static findings and suggested measurements.

<a id="u35"></a>

## U3.5 · Reuse locale formatters

[Source step 28](../PLAN.md#step-28) · 1 system · U3

[`i18n.ts:136–144,201–214`](../../src/i18n.ts#L136) reuses default number and plural rules but constructs Intl formatters for each options-bearing number and each date. Repeated examples include [`types.ts:470–478`](../../src/types.ts#L470) bytes, [`interfaces/Shell.tsx:757`](../../src/interfaces/Shell.tsx#L757), [`GameDetailsMedia.tsx:15`](../../src/GameDetailsMedia.tsx#L15), [`Downloads.tsx:498`](../../src/Downloads.tsx#L498), [`FileActions.tsx:33–35`](../../src/FileActions.tsx#L33) and [`Library.tsx:35`](../../src/Library.tsx#L35).

Cache formatters for common option sets by kind, locale and canonical option values, keeping uncommon combinations uncached. Clear on catalogue change and refresh local-zone dates when the system zone changes. Keep UTC dates distinct. Compare constructor counts per queue poll and catalogue scroll plus exact localized output for decimal, percent, unit and date formats after switching languages. Attribute formatter savings here once across views.

<a id="u31"></a>

## U3.1 · Select one focus target without sorting

[Source step 29](../PLAN.md#step-29) · 1 system · U3

[`controller.ts:163–207`](../../src/controller.ts#L163) move filters all focusable controls, allocates candidate records, then sorts qualifying targets just to use the first one. Keep the best candidate in a single traversal after current-element validation. Reject primary distances ≤4, prefer overlap, then lower score, retaining DOM order on ties. Preserve modal scope, inert checks, scroll handling and first-control fallback. Compare focus traces and allocation counts on held arrows in long pages and dialogs. This removes sorting but still reads each candidate's geometry.

<a id="u32"></a>

## U3.2 · Bound Cinema title measurement

[Source step 30](../PLAN.md#step-30) · 1 system · U3

[`interfaces/CinemaParts.tsx:65–116`](../../src/interfaces/CinemaParts.tsx#L65) useTwoLines and useOneLine alternate font writes with geometry reads in two-pixel steps, run immediately and again on fonts.ready, and refit on every resize. Use one fitter with separate line policies. Skip duplicate work when fonts already settled, coalesce resize callbacks per frame and cancel stale title callbacks. For long titles search the existing step sizes by binary search where wrapping is monotonic, verifying the result and retaining the fallback at minimum size. Record layout events per rapid title change and check long localized titles, font swaps, two-line fallback and fixed stage height.

<a id="u33"></a>

## U3.3 · Navigate Cinema locally

[Source step 31](../PLAN.md#step-31) · 1 system · U3

[`interfaces/CinemaParts.tsx:219–255`](../../src/interfaces/CinemaParts.tsx#L219) key reconstructs every line from every frame and reads grid offsets even for one horizontal step. Its own arrow handler bypasses the generic selection in U3.1. Check the adjacent frame and same-line offset for horizontal moves. For vertical moves walk to the adjacent line and read each candidate's left edge once, including across strip boundaries. Retain RTL direction, nearest-column ties, stage escape, scrolling and list growth. Compare DOM reads per move at increasing depths, after resize and at incomplete final rows.

<a id="u36"></a>

## U3.6 · Suspend hidden catalogue work in theme shells

[Source step 32](../PLAN.md#step-32) · 1 system · U3

[`interfaces/Shell.tsx:357–374`](../../src/interfaces/Shell.tsx#L357) Body selects one panel and deliberately keeps a hidden catalogue behind details. CrossbarShell (:778–844,918) still builds rows and searches preview data on Library and Downloads, where Body never mounts the list. CinemaShell (:544–568) guards section creation but still searches home lists and Browse results regardless of tab.

Guard row creation, preview searches and focus effects by the panel Body selects. Keep hooks unconditional, retain growth and last preview by key and freeze the hidden panel's props while details are open. Reconcile changes before restoring focus, including removed titles and lost pairing. Compare row factory calls and hidden subtree commits on unrelated polls, then verify return position and backdrop after a catalogue update. U1.1 addresses upstream ordering, U3.4 addresses visible DOM size.

<a id="u34"></a>

## U3.4 · Window long Crossbar lists

[Source step 33](../PLAN.md#step-33) · 1 system · U3

[`interfaces/CrossbarList.tsx:43–73,87–119`](../../src/interfaces/CrossbarList.tsx#L43) retains selection by key but renders every row in a translated rail. Only actions are focus-gated. Long lists come from [`interfaces/Shell.tsx:805–818,852`](../../src/interfaces/Shell.tsx#L805), [`CrossbarDownloads.tsx:313`](../../src/interfaces/CrossbarDownloads.tsx#L313), [`CrossbarFiles.tsx:249`](../../src/interfaces/CrossbarFiles.tsx#L249) and [`CrossbarLibrary.tsx:178`](../../src/interfaces/CrossbarLibrary.tsx#L178) (all under interfaces/). Incremental loading does not retire older mounted rows.

Keep full logical keys and mount only nearby rows plus overscan for long lists. Include labels and the outgoing focus target, compensate for changed offsets before paint and mount a requested key before focusing it. Preserve accessibility positions, animated travel, neighbour selection after deletion and return from folders. Leave short lists alone. Compare mounted nodes, heap and missed focus during rapid key repeats, wheel movement and job completion. This limits mounted content, separate from U4 row preparation.

<details>
<summary>File inventory · 27 primary files</summary>

**`.`**

[index.html](../../index.html)

**`src`**

[CatalogueUpdates.tsx](../../src/CatalogueUpdates.tsx) · [LanguageSetting.tsx](../../src/LanguageSetting.tsx) · [Loader.tsx](../../src/Loader.tsx) · [PadSymbol.tsx](../../src/PadSymbol.tsx) · [Rich.tsx](../../src/Rich.tsx) · [Select.tsx](../../src/Select.tsx) · [components.tsx](../../src/components.tsx) · [controller.ts](../../src/controller.ts) · [i18n.ts](../../src/i18n.ts) · [loader.css](../../src/loader.css) · [main.tsx](../../src/main.tsx) · [platform.ts](../../src/platform.ts) · [returnPlace.ts](../../src/returnPlace.ts) · [styles.css](../../src/styles.css) · [types.ts](../../src/types.ts)

**`src/interfaces`**

[Appearance.tsx](../../src/interfaces/Appearance.tsx) · [CinemaParts.tsx](../../src/interfaces/CinemaParts.tsx) · [CrossbarList.tsx](../../src/interfaces/CrossbarList.tsx) · [Glyph.tsx](../../src/interfaces/Glyph.tsx) · [PanoramaParts.tsx](../../src/interfaces/PanoramaParts.tsx) · [Ring.tsx](../../src/interfaces/Ring.tsx) · [SettingsPage.tsx](../../src/interfaces/SettingsPage.tsx) · [Shell.tsx](../../src/interfaces/Shell.tsx) · [choice.ts](../../src/interfaces/choice.ts) · [interfaces.css](../../src/interfaces/interfaces.css) · [menuKeys.ts](../../src/interfaces/menuKeys.ts)

</details>
