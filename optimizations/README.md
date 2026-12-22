# orbit-source optimization audit

**[Implementation and checks](IMPLEMENTATION.md) · [Implementation plan](PLAN.md) · [Local profile](PROFILE.md) · [Combined order](#order)**

23 systems · 80 discoveries · 69 implementation steps · `b1ffdff`

This is the consumer, runtime, web UI and developer tooling audit. The independent [publisher audit](../../orbit-store-ps5/optimizations/README.md) covers the catalogue producer. C entry points and Rust implementations share ownership. Small adapters, settings, assets and UI helpers sit with the system they serve. Diagnostics and build harnesses form part of tooling.

**Start with snapshot copies, redundant activity refreshes and idle status construction.** The measured snapshot comparison and the 4,275,739-byte cache copy are concrete baselines. The plan keeps queue durability, authorization and route identity intact. The connection review favors existing compatible pools and narrow worker reuse.

[Host reproduction instructions](REPRODUCE.md) include the isolated Rust and Deno drivers. The static review covers the other systems. No runtime or network speedup is claimed.

## Systems

Each system has one discovery document. The file lists give primary ownership for navigation. Shared files can appear in another system’s evidence. The inventory maps code and build inputs, with findings focused on performance-sensitive paths.

### Catalogue and discovery services

| System and discoveries | Findings | Scope |
|---|---:|---|
| [C1 · Catalogue decoding, indexing and views](catalogue/C1-catalogue.md) | 5 | Wire validation, refresh, disk cache, lookup indexes and HTTP projections |
| [C2 · Metadata, sources and mirrors](catalogue/C2-metadata.md) | 4 | Provider routing, PSPKG parsing, public pages, cache expiry and scheduling |
| [C3 · Artwork delivery and caching](catalogue/C3-artwork.md) | 3 | Image collection, response ownership, browser leases and pending requests |
| [C4 · Browser handoff and provider choices](catalogue/C4-handoff.md) | 3 | Browser sessions, listing selection, verified choices and handoff |

### Download delivery

| System and discoveries | Findings | Scope |
|---|---:|---|
| [D1 · Accounts, cookies and delivery policy](delivery/D1-accounts.md) | 2 | Account lookups, delivery limits, cookie lifetimes and settings |
| [D2 · Queue admission, links and bundles](delivery/D2-queue.md) | 2 | Job admission, space checks, bundles, saved links and history |
| [D3 · HTTP connections and validation](delivery/D3-transport.md) | 3 | Curl pools, request policy, probes, range validation and trust settings |
| [D4 · Download execution and disk writes](delivery/D4-downloads.md) | 3 | Attempt lifecycle, retries, parallel ranges, disk writes and fallback |

### Storage and installation

| System and discoveries | Findings | Scope |
|---|---:|---|
| [S1 · File browsing, drives and space](storage/S1-files.md) | 3 | Directory views, paths, drive admission, operations and reservations |
| [S2 · Library inventory and verification](storage/S2-library.md) | 4 | Inventory, replacement, version lookup, repair and client views |
| [S3 · Archive inspection and extraction](storage/S3-archives.md) | 4 | Member validation, staging, extraction and durable publication |
| [S4 · Installation, streaming and receipts](storage/S4-installation.md) | 4 | Package scanning, reclamation, installer transport and read-ahead |

### Runtime and services

| System and discoveries | Findings | Scope |
|---|---:|---|
| [R1 · HTTP service, pairing and polling](runtime/R1-service.md) | 3 | Listener, routes, authorization, client requests and shared polling |
| [R2 · Persistent state and favorites](runtime/R2-persistence.md) | 2 | Snapshots, atomic saves, restore, private state and favorites |
| [R3 · Startup, launcher and power](runtime/R3-platform.md) | 3 | Service lifecycle, startup files, process identity, firmware and power |
| [R4 · Feeds, updates, diagnostics and notifications](runtime/R4-integrations.md) | 5 | Diagnostics, feeds, QR generation, notifications and update checks |

### Web interface

| System and discoveries | Findings | Scope |
|---|---:|---|
| [U1 · Browsing and discovery](interface/U1-browsing.md) | 3 | Catalogue grouping, filters, rails, visible metadata and collection actions |
| [U2 · Details, sources and add-ons](interface/U2-details.md) | 3 | Details, media, source ranking, version labels and bundle selection |
| [U3 · Navigation, themes and shared controls](interface/U3-controls.md) | 6 | Theme shells, navigation, shared components, localization and layout |
| [U4 · Download activity and history](interface/U4-activity.md) | 3 | Job display, link submission, command policy, progress and history |

### Build and developer tools

| System and discoveries | Findings | Scope |
|---|---:|---|
| [T1 · Builds, assets and packaging](tooling/T1-builds.md) | 4 | Native builds, web bundling, translation tooling, embedding and release |
| [T2 · Archive inspection and research](tooling/T2-inspection.md) | 3 | Header reads, range budgets, hints and research checkpoints |
| [T3 · Diagnostics and test harnesses](tooling/T3-diagnostics.md) | 5 | Fixtures, local drivers, browser runs and offline review of console tools |

<a id="order"></a>

## Order across both repositories

The first pass stays within individual systems. Later passes widen the change one system at a time. The two repositories can progress independently within each row. Finish or explicitly defer each row before taking on the next. The step numbers are local to each plan.

| Systems affected per step | orbit-store-ps5 | orbit-source | Steps |
|---:|---|---|---:|
| 1 | [01–10](../../orbit-store-ps5/optimizations/PLAN.md#scope-1) | [01–47](PLAN.md#scope-1) | 57 |
| 2 | [11–14](../../orbit-store-ps5/optimizations/PLAN.md#scope-2) | [48–60](PLAN.md#scope-2) | 17 |
| 3 | — | [61–67](PLAN.md#scope-3) | 7 |
| 4 | — | [68](PLAN.md#scope-4) | 1 |
| 5 | — | [69](PLAN.md#scope-5) | 1 |

The review produced 97 findings. Two catalogue proposals [stay out of the queue](PLAN.md#held). The other 95 findings are consolidated into 83 steps. Each finding appears in one step. Cross-repository links assume sibling checkouts.

## Review basis

GPT-6.3 Astra agents used medium reasoning and wrote one document per system during discovery. The final review reconciled overlaps, checked key paths against code and compared the catalogue assumptions with host data. Counts describe distinct systems whose implementation or contract changes in that step. Callers that only require regression checks are excluded. Static assets, historical release notes, lockfiles and generated output were not treated as standalone systems. No product changes, deployments or console operations were performed.
