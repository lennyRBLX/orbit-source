mod support;

use serde_json::json;
use support::evaluate;

#[test]
fn metadata_batches_cover_only_visible_titles_once() {
    // Only changed catalogue lists are needed. Reject a racing replacement
    // before parsing it, then reload both projections for a new instance.
    {
        let result = evaluate(
            r#"
            import { catalogueViews, loadViews } from "./src/catalog/views.ts";
            const system = {version:"1", instanceId:"one", catalogueRevision:1,
              gamesRevision:"g1", addonsRevision:"a1"};
            const calls = [], seen = [];
            let stale = false;
            globalThis.fetch = async url => {
              const games = url === "/api/v1/catalog";
              calls.push(games ? "games" : "addons");
              const view = games ? system.gamesRevision : system.addonsRevision;
              if (!view && !games) return Response.json({}, {status:404});
              const headers = new Headers();
              if (view) headers.set("X-Orbit-View-Revision", stale && games ? "future" : view);
              return Response.json([], {headers});
            };
            let loaded = {key:"", target:""};
            async function poll() {
              const next = catalogueViews(system);
              try {
                const lists = await loadViews(next, loaded, new AbortController().signal);
                seen.push([!!lists.games, !!lists.addons]);
                loaded = next;
              } catch (error) { seen.push(error.status); }
            }
            await poll(); await poll();
            system.gamesRevision = "g2"; await poll();
            system.addonsRevision = "a2"; await poll();
            system.gamesRevision = "g3"; system.addonsRevision = "a3";
            stale = true; await poll(); stale = false; await poll();
            system.instanceId = "two"; await poll();
            delete system.gamesRevision; delete system.addonsRevision; await poll();
            console.log(JSON.stringify({calls, seen}));
            "#,
        );
        assert_eq!(
            result,
            json!({
                "calls":["games","addons","games","addons","games","addons","games","addons","games","addons","games","addons"],
                "seen":[[true,true],[false,false],[true,false],[false,true],409,[true,true],[true,true],[true,true]],
            }),
        );
    }
    // visible batches request only their package metadata
    {
        let result = evaluate(
            r#"
            import { CATALOG_STEP, catalogueMetadataBatches } from "./src/catalog/collect.ts";
            const games = Array.from({ length: CATALOG_STEP * 2 + 1 }, (_, i) => ({
              id: "game-" + i,
              releases: i === 0 ? [{id: "legacy"}] :
                [{id: "anchor-" + i, catalogueOnly: true}, {id: "unopened-choice-" + i}],
            }));
            const first = catalogueMetadataBatches(games.slice(0, CATALOG_STEP));
            const second = catalogueMetadataBatches(games.slice(0, 2 * CATALOG_STEP));
            const all = catalogueMetadataBatches(games);
            const afterFilter = catalogueMetadataBatches(games.filter(g => g.id === "game-34"));
            console.log(JSON.stringify({first, second, all, afterFilter}));
            "#,
        );
        let anchors = |ids: std::ops::Range<usize>| {
            ids.map(|n| format!("anchor-{n}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        assert_eq!(
            result,
            json!({
                "first": [anchors(1..32)],
                "second": [anchors(1..32), anchors(32..64)],
                "all": [anchors(1..32), anchors(32..64), "anchor-64"],
                "afterFilter": ["anchor-34"],
            }),
        );
    }
    // title metadata batches share overlapping releases and respect scope
    {
        let result = evaluate(
            r#"
            import { fetchTitleDetails } from "./src/catalog/collect.ts";
            const calls = [];
            globalThis.fetch = async url => {
              const target = new URL(url, "http://fixture");
              const ids = (target.searchParams.get("ids") ?? target.searchParams.get("release")).split(",");
              calls.push(ids);
              const row = release => ({releases: [{id: release}], pspkg: []});
              const result = target.pathname.endsWith("/community-titles")
                ? {titles: Object.fromEntries(ids.map(id => [id, row(id)]))} : row(ids[0]);
              return Response.json(result);
            };
            const ids = Array.from({length: 34}, (_, index) => "id-" + index);
            const first = Promise.all(ids.map(id => fetchTitleDetails(id, "catalogue-1")));
            const overlap = fetchTitleDetails(ids[0], "catalogue-1");
            const titles = await first;
            const shared = await overlap === titles[0];
            const cached = await fetchTitleDetails(ids[33], "catalogue-1") === titles[33];
            const renewed = await fetchTitleDetails(ids[0], "catalogue-2") !== titles[0];
            console.log(JSON.stringify({counts: calls.map(ids => ids.length), shared, cached, renewed}));
            "#,
        );
        assert_eq!(
            result,
            json!({"counts": [32, 2, 1], "shared": true, "cached": true, "renewed": true}),
        );
    }
}

#[test]
fn download_metadata_stays_per_source() {
    // pspkg only games remain discoverable without fabricating a download
    {
        let result = evaluate(
            r#"
            import { browseGames, catalogueAnchor, choiceCounts, defaultFilters } from "./src/catalog/qualify.ts";
            import { pageMetadataIds } from "./src/catalog/collect.ts";
            const packaged = {
              id: "base", title: "Packaged Game", releases: [
                {id: "base-anchor", titleId: "PPSA10000", catalogueOnly: true, downloadCount: 0,
                 pspkgIndexCount: 1, platform: "ps5", downloadFormats: [], downloadSources: []},
              ],
            };
            const ordinary = {
              id: "ordinary", title: "Ordinary Game", releases: [
                {id: "ordinary-anchor", titleIds: ["PPSA10001", "PPSA10002"], catalogueOnly: true,
                 downloadCount: 2, platform: "ps5", downloadFormats: ["PKG"], downloadSources: ["remote"]},
              ],
            };
            const games = [packaged, ordinary];
            const ids = (filters) => browseGames(games, {...defaultFilters, ...filters}, new Set()).map(g => g.id);
            const counts = [...choiceCounts(games, defaultFilters, new Set(), new Set(), "format", ["", "PKG"])];
            console.log(JSON.stringify({
              ps5: ids({platform: "ps5"}), pkg: ids({format: ["PKG"]}),
              anotherTitleId: ids({query: "PPSA10002"}), counts, ids: pageMetadataIds(games),
              discovery: catalogueAnchor(packaged).pspkgIndexCount,
            }));
            "#,
        );
        assert_eq!(
            result,
            json!({
                "ps5": ["ordinary", "base"], "pkg": ["ordinary"], "anotherTitleId": ["ordinary"],
                "counts": [["", 2], ["PKG", 1]], "ids": "base-anchor,ordinary-anchor", "discovery": 1,
            }),
        );
    }
    // console variants require separate download sources
    {
        let result = evaluate(
            r#"
            import { groupGames } from "./src/catalog/categorize.ts";
            import { browseGames, defaultFilters } from "./src/catalog/qualify.ts";
            const entry = (gameId, title, platform, downloadCount, pspkgIndexCount = 0) => ({
              id: gameId + "-" + platform, gameId, title, platform,
              catalogueOnly: true, downloadCount, pspkgIndexCount,
            });
            const games = groupGames([
              entry("same-id", "Same ID", "ps4", 0),
              entry("same-id", "Same ID", "ps5", 1),
              entry("distinct-ps5", "Same Title™", "ps5", 0),
              entry("distinct-ps4", "Same Title", "ps4", 0, 1),
              entry("two-options", "Two Options", "ps4", 1),
              entry("two-options", "Two Options", "ps5", 1),
              entry("standalone-ps4", "Standalone PS4", "ps4", 0),
              entry("upcoming-ps4", "Upcoming", "ps4", 0),
              entry("upcoming-ps5", "Upcoming", "ps5", 0),
              entry("different-edition", "Upcoming Remastered", "ps4", 1),
              entry("legacy", "Legacy", "ps4", undefined),
            ]);
            const ids = platform => browseGames(games, {...defaultFilters, platform}, new Set()).map(g => g.id);
            console.log(JSON.stringify({
              releases: Object.fromEntries(games.map(g => [g.id, g.releases.map(r => r.platform)])),
              ps4: ids("ps4"), ps5: ids("ps5"),
            }));
            "#,
        );
        assert_eq!(
            result,
            json!({
                "releases": {
                    "same-id": ["ps5"], "distinct-ps4": ["ps4"], "two-options": ["ps4", "ps5"],
                    "upcoming-ps5": ["ps5"], "different-edition": ["ps4"], "legacy": ["ps4"]
                },
                "ps4": ["legacy", "distinct-ps4", "two-options", "different-edition"],
                "ps5": ["same-id", "two-options", "upcoming-ps5"]
            }),
        );
    }
    // compact facets do not combine fields from different downloads
    {
        let result = evaluate(
            r#"
            import { browseGames, choiceCounts, defaultFilters } from "./src/catalog/qualify.ts";
            const games = [{
              id: "game", title: "Fixture", releases: [{
                id: "anchor", catalogueOnly: true, platform: "ps5",
                downloadFacets: [
                  ["Game folder", "rar", "remote", "uncovered.test", 1],
                  ["PKG", "", "remote", "cdn.covered.test", 4],
                ],
              }],
            }];
            const covered = new Set(["covered.test"]);
            const filters = {...defaultFilters, format: ["PKG"], source: ["torbox"]};
            const count = (size) => browseGames(games, {...filters, size}, new Set(), new Set(), covered).length;
            const sizes = [...choiceCounts(games, filters, new Set(), new Set(), "size",
              ["", "small", "large"], covered)];
            console.log(JSON.stringify({small: count("small"), large: count("large"), sizes}));
            "#,
        );
        assert_eq!(
            result,
            json!({"small": 0, "large": 1, "sizes": [["", 1], ["small", 0], ["large", 1]]}),
        );
    }
}

#[test]
fn artwork_cache_shares_work_and_keeps_route_variants() {
    // A suspended browser resumes with one idle timer. A reclaimed lease stays alive.
    {
        let result = evaluate(
            r#"
            import { acquireArtwork, cachedArtwork } from "./src/artworkCache.ts";
            import { artworkRequest, gameArtwork } from "./src/artworkRoute.ts";
            globalThis.window ??= globalThis;
            let now = 1000;
            Date.now = () => now;
            const timers = new Map();
            let serial = 0;
            globalThis.setTimeout = (callback, delay) => {
              timers.set(++serial, {callback, due: now + delay});
              return serial;
            };
            globalThis.clearTimeout = id => timers.delete(id);
            const advance = duration => {
              now += duration;
              for (const [id, timer] of [...timers]) {
                if (timer.due > now) continue;
                timers.delete(id);
                timer.callback();
              }
            };
            const revoked = [];
            const revoke = URL.revokeObjectURL.bind(URL);
            URL.revokeObjectURL = url => { revoked.push(url); revoke(url); };
            globalThis.fetch = async () => new Response(new Uint8Array([1]), {headers: {"content-type": "image/png"}});
            const cover = id => artworkRequest(gameArtwork(id, "cover"), "cover");
            const a = cover("first"), b = cover("second");
            const first = acquireArtwork(a), second = acquireArtwork(b);
            const [one, two] = await Promise.all([first.ready, second.ready]);
            first.release();
            second.release();
            const timersWhileIdle = timers.size;
            advance(5 * 60_000);
            const reopened = acquireArtwork(a);
            advance(20 * 60_000);
            const retained = await reopened.ready === one && cachedArtwork(a) === one && !revoked.includes(one);
            const expired = revoked.length === 1 && revoked[0] === two && !cachedArtwork(b);
            reopened.release();
            advance(15 * 60_000);
            console.log(JSON.stringify({timersWhileIdle, retained, expired,
              final: revoked.length === 2 && revoked[1] === one && !timers.size}));
            "#,
        );
        assert_eq!(
            result,
            json!({"timersWhileIdle": 1, "retained": true, "expired": true, "final": true}),
        );
    }
    // artwork requests share active work and keep recent results
    {
        let result = evaluate(
            r#"
            import { acquireArtwork, cachedArtwork } from "./src/artworkCache.ts";
            import { artworkRequest, gameArtwork } from "./src/artworkRoute.ts";
            const calls = [];
            const nextResponse = new Map();
            const request = id => artworkRequest(gameArtwork(id, "cover"), "cover");
            const defer = ({path}) => new Promise(resolve => nextResponse.set(path.split("?")[0], resolve));
            const image = (bytes = 1) => new Response(new Uint8Array(bytes), {headers: {"content-type":"image/png"}});
            globalThis.fetch = (url, options) => {
              const path = url.split("?")[0];
              calls.push({ path, request: new URL(url, "http://fixture").searchParams.get("request"),
                cache: options.cache });
              const started = nextResponse.get(path);
              if (started) {
                nextResponse.delete(path);
                return new Promise((resolve, reject) => started({resolve, reject, signal: options.signal}));
              }
              return Promise.resolve(image(path.includes("large-") ? 9 * 1024 * 1024 : 1));
            };
            const revoked = [];
            const revoke = URL.revokeObjectURL.bind(URL);
            URL.revokeObjectURL = url => { revoked.push(url); revoke(url); };
            const source = request("some-game");
            const first = acquireArtwork(source);
            const concurrent = acquireArtwork(source);
            const one = await first.ready;
            const two = await concurrent.ready;
            first.release();
            const stillUsed = revoked.length === 0;
            concurrent.release();
            const reopening = acquireArtwork(source);
            const three = await reopening.ready;
            reopening.release();

            const delayedSource = request("delayed");
            const sharedStarted = defer(delayedSource);
            const waiting = acquireArtwork(delayedSource);
            const sharedResponse = await sharedStarted;
            waiting.release();
            const attached = acquireArtwork(delayedSource);
            sharedResponse.resolve(image());
            const sharedAfterRelease = await attached.ready === await waiting.ready;
            attached.release();

            const slowSource = request("delayed-retry");
            const abandonedStarted = defer(slowSource);
            const abandoned = acquireArtwork(slowSource);
            const abandonedResponse = await abandonedStarted;
            const abandonedDone = abandoned.ready.catch(() => {});
            abandoned.release();
            await new Promise(resolve => abandonedResponse.signal.addEventListener("abort", resolve, {once: true}));
            const retryStarted = defer(slowSource);
            const retry = acquireArtwork(slowSource);
            (await retryStarted).resolve(image());
            const retried = await retry.ready;
            retry.release();
            abandonedResponse.reject(new Error("Cancelled"));
            await abandonedDone;
            const retryCached = cachedArtwork(slowSource) === retried;

            const invalid = acquireArtwork(request("undecodable"));
            const secondInvalid = acquireArtwork(request("undecodable"));
            const invalidUrl = await invalid.ready;
            const invalidated = secondInvalid.reject(invalidUrl) && invalid.reject(invalidUrl);
            secondInvalid.release();
            const pinnedUntilRelease = !revoked.includes(invalidUrl);
            invalid.release();
            const rejected = invalidated && pinnedUntilRelease && revoked.includes(invalidUrl)
              && cachedArtwork(request("undecodable")) === undefined;

            const pinnedSource = request("kept");
            const pinned = acquireArtwork(pinnedSource);
            const pinnedUrl = await pinned.ready;
            for (let index = 0; index < 96; index++) {
              const lease = acquireArtwork(request("new-" + index));
              await lease.ready;
              lease.release();
            }
            const evicted = revoked.includes(one) && cachedArtwork(source) === undefined;
            const largeFirst = acquireArtwork(request("large-first"));
            const largeFirstUrl = await largeFirst.ready;
            largeFirst.release();
            const largeSecond = acquireArtwork(request("large-second"));
            const largeSecondUrl = await largeSecond.ready;
            largeSecond.release();
            console.log(JSON.stringify({
              requests: calls.slice(0, 4).map(({path, cache}) => [path, cache]),
              freshLease: calls[2].request !== calls[3].request,
              shared: one === two, stillUsed, reopened: one === three, sharedAfterRelease, retryCached, rejected,
              kept: !revoked.includes(pinnedUrl) && cachedArtwork(pinnedSource) === pinnedUrl,
              evicted, byteLimit: revoked.includes(largeFirstUrl) && !revoked.includes(largeSecondUrl),
            }));
            pinned.release();
            "#,
        );
        assert_eq!(
            result,
            json!({
                "requests": [
                    ["/api/v1/art/some-game/cover", "no-store"],
                    ["/api/v1/art/delayed/cover", "no-store"],
                    ["/api/v1/art/delayed-retry/cover", "no-store"],
                    ["/api/v1/art/delayed-retry/cover", "no-store"]
                ],
                "freshLease": true, "shared": true, "stillUsed": true, "reopened": true,
                "sharedAfterRelease": true, "retryCached": true, "rejected": true, "kept": true,
                "evicted": true, "byteLimit": true,
            }),
        );
    }
    // shared artwork cache keeps route variants and logo policy
    {
        let result = evaluate(
            r#"
            import { acquireArtwork } from "./src/artworkCache.ts";
            import { artworkRequest, gameArtwork } from "./src/artworkRoute.ts";
            const provider = "https://assets.example.com/art.png";
            const fallback = "https://assets.example.com/fallback.png";
            const cover = artworkRequest(provider, "cover", fallback);
            const hero = artworkRequest(provider, "hero", fallback);
            const icon = rev => artworkRequest("/api/v1/art/PPSA10000/icon?v=" + rev, "cover");
            const logo = id => artworkRequest(gameArtwork(id, "text-logo"), "text-logo");
            const busy = logo("busy");
            const jpeg = logo("jpeg");
            const pending = logo("pending");
            const requests = new Map();
            globalThis.fetch = (url) => {
              const target = new URL(url, "http://fixture");
              const request = target.searchParams.get("request");
              target.searchParams.delete("request");
              const path = target.pathname + target.search;
              const calls = requests.get(path) || [];
              calls.push(request);
              requests.set(path, calls);
              if (path === busy.path || (path === cover.path && calls.length === 1))
                return Promise.resolve(new Response(null, {status: 503}));
              if (path === pending.path && calls.length === 1)
                return Promise.resolve(new Response(null, {status: 202}));
              return Promise.resolve(new Response(new Uint8Array([1]), {
                headers: {"content-type": path === jpeg.path ? "image/jpeg" : "image/png"},
              }));
            };
            const bake = async input => {
              const lease = acquireArtwork(input);
              try { return await lease.ready; } catch { return null; } finally { lease.release(); }
            };
            const [coverUrl, heroUrl, iconA, iconB, busyLogo, jpegLogo, loadedLogo] = await Promise.all([
              bake(cover), bake(hero), bake(icon("0000000000000000")), bake(icon("ffffffffffffffff")),
              bake(busy), bake(jpeg), bake(pending),
            ]);
            const cachedFailure = await bake(jpeg) === null && requests.get(jpeg.path).length === 1;
            const coverCalls = requests.get(cover.path);
            const logoCalls = requests.get(pending.path);
            console.log(JSON.stringify({
              variant: !!coverUrl && !!heroUrl && coverUrl !== heroUrl && !!iconA && !!iconB && iconA !== iconB,
              retry: coverCalls.length === 2 && coverCalls[0] === coverCalls[1],
              terminal: busyLogo === null && requests.get(busy.path).length === 1 && jpegLogo === null,
              pending: !!loadedLogo && logoCalls.length === 2 && logoCalls[0] === logoCalls[1], cachedFailure,
            }));
            "#,
        );
        assert_eq!(
            result,
            json!({"variant":true, "retry":true, "terminal":true, "pending":true, "cachedFailure":true}),
        );
    }
}

#[test]
fn visible_artwork_is_fetched_first_and_collected_promptly() {
    // Coalesce due cover tickets, leave bodies for the original GET and
    // fall back on a missing status endpoint. A lone cover skips status.
    {
        let result = evaluate(
            r#"
            import { acquireArtwork } from "./src/artworkCache.ts";
            import { artworkRequest, gameArtwork } from "./src/artworkRoute.ts";
            let now = 0;
            Date.now = () => now;
            const tasks = new Map();
            let serial = 0;
            globalThis.clearTimeout = id => tasks.delete(id);
            globalThis.setTimeout = (callback, delay) => {
              const id = ++serial;
              tasks.set(id, callback);
              if (delay < 60_000) queueMicrotask(() => {
                if (tasks.delete(id)) { now += delay; callback(); }
              });
              return id;
            };
            const status = [];
            const reads = new Map();
            globalThis.fetch = async url => {
              const target = new URL(url, "http://fixture");
              if (target.pathname === "/api/v1/artwork/status") {
                const tickets = target.searchParams.get("tickets").split(",");
                status.push(tickets.length);
                return status.length === 1 ? Response.json({pending: 3}) : new Response(null, {status: 404});
              }
              const name = target.pathname.split("/")[4];
              const count = (reads.get(name) || 0) + 1;
              reads.set(name, count);
              if (count === 1) return Response.json({pending: true, ticket: name.repeat(66)}, {status: 202});
              return new Response(new Uint8Array([1]), {headers: {"content-type": "image/png"}});
            };
            async function load(name) {
              const lease = acquireArtwork(artworkRequest(gameArtwork(name, "cover"), "cover"));
              try { return !!(await lease.ready); } finally { lease.release(); }
            }
            const first = await load("a");
            const pair = await Promise.all([load("b"), load("c")]);
            console.log(JSON.stringify({first, pair, status, reads: [...reads]}));
            "#,
        );
        assert_eq!(
            result,
            json!({"first":true,"pair":[true,true],"status":[2,2],"reads":[["a",2],["b",2],["c",2]]}),
        );
    }
    // visible previews get the next available artwork slot
    {
        let result = evaluate(
            r#"
            import { acquireArtwork } from "./src/artworkCache.ts";
            import { artworkRequest } from "./src/artworkRoute.ts";
            const calls = [];
            const pending = [];
            globalThis.fetch = url => {
              const path = new URL(url, "http://fixture").pathname;
              calls.push(path.split("/").slice(-2).join("/"));
              return new Promise(resolve => pending.push(() => resolve(new Response(
                new Uint8Array([1]), {headers: {"content-type": "image/png"}},
              ))));
            };
            const art = role => acquireArtwork(artworkRequest("/api/v1/art/" + role, "thumbnail"));
            const leases = [
              art("one/cover"), art("two/cover"), art("three/cover"),
              art("queued/cover"), art("detail/preview-0"),
            ];
            for (const lease of leases.slice(0, 3)) {
              pending.shift()();
              await lease.ready;
              lease.release();
            }
            pending.shift()();
            pending.shift()();
            await Promise.all(leases.slice(3).map(async lease => {
              await lease.ready;
              lease.release();
            }));
            console.log(JSON.stringify(calls));
            "#,
        );
        assert_eq!(
            result,
            json!([
                "one/cover",
                "two/cover",
                "three/cover",
                "detail/preview-0",
                "queued/cover"
            ])
        );
    }
    // covers and previews collect pending results promptly
    {
        let result = evaluate(
            r#"
            import { acquireArtwork } from "./src/artworkCache.ts";
            import { artworkRequest, gameArtwork } from "./src/artworkRoute.ts";
            const cover = id => artworkRequest(gameArtwork(id, "cover"), "cover");
            const pending = cover("pending");
            const preview = artworkRequest("/api/v1/art/example/preview-0", "thumbnail");
            const busy = cover("busy");
            const failed = cover("failed");
            const missing = artworkRequest("https://assets.example.com/missing.png", "cover");
            const calls = new Map();
            const delays = [];
            const schedule = globalThis.setTimeout;
            globalThis.setTimeout = (callback, delay) => {
              if (delay === 60_000) return schedule(callback, delay);
              delays.push(delay);
              return schedule(callback, 0);
            };
            let now = Date.now();
            Date.now = () => now;
            globalThis.fetch = async url => {
              const target = new URL(url, "http://fixture");
              target.searchParams.delete("request");
              const path = target.pathname + target.search;
              const count = (calls.get(path) ?? 0) + 1;
              calls.set(path, count);
              if ([pending.path, preview.path].includes(path) && count <= 7)
                return new Response(null, {status: 202});
              if (path === busy.path && count <= 7) return new Response(null, {status: 503});
              if (path === failed.path && count === 1) return new Response(null, {status: 502});
              if (path === missing.path && count === 1) return new Response(null, {status: 404});
              return new Response(new Uint8Array([1]), {headers: {"content-type": "image/png"}});
            };
            const load = async request => {
              const lease = acquireArtwork(request);
              try { return !!(await lease.ready); } catch { return false; } finally { lease.release(); }
            };
            const pendingLoaded = await load(pending);
            const pendingDelays = delays.splice(0);
            const previewLoaded = await load(preview);
            const previewDelays = delays.splice(0);
            const busyLoaded = await load(busy);
            const busyDelays = delays.splice(0);
            const firstFailed = [await load(failed), await load(missing)];
            const recentFailed = [await load(failed), await load(missing)];
            const callsBeforeExpiry = [calls.get(failed.path), calls.get(missing.path)];
            now += 30_000;
            const retried = [await load(failed), await load(missing)];
            console.log(JSON.stringify({
              pendingLoaded, pendingDelays, previewLoaded, previewDelays, busyLoaded, busyDelays,
              firstFailed, recentFailed, callsBeforeExpiry, retried,
            }));
            "#,
        );
        assert_eq!(
            result,
            json!({
                "pendingLoaded": true, "pendingDelays": [150, 300, 600, 1200, 1500, 1500, 1500],
                "previewLoaded": true, "previewDelays": [150, 300, 600, 750, 750, 750, 750],
                "busyLoaded": true, "busyDelays": [150, 300, 600, 1200, 2400, 4800, 5000],
                "firstFailed": [false, false], "recentFailed": [false, false],
                "callsBeforeExpiry": [1, 1], "retried": [true, true],
            }),
        );
    }
}

#[test]
fn activity_cache_keeps_inventory_progress_and_rejects_stale_favorites() {
    // A matching status response must reuse both arrays and publish fresh work.
    let result = evaluate(
        r#"
        import { restoreInventory } from "./src/snapshot.ts";
        import { FavoriteCache } from "./src/favorites.ts";
        const inventory = {
          inventoryRevision: "console.i1", games: [{titleId:"PPSA12345", sizeBytes:10}],
          capabilities: ["pkg_install"], action: null, refreshAfter: 0,
        };
        const base = restoreInventory(inventory, null);
        const status = {inventoryRevision:"console.i1", inventoryUnchanged:true,
          action:{state:"running"}, refreshAfter:3};
        const update = restoreInventory(status, base, "console.i1");
        const resized = restoreInventory({...inventory, inventoryRevision:"console.i2",
          games:[{titleId:"PPSA12345", sizeBytes:18}], capabilities:[]}, update, "console.i1");
        const calls = [], publishes = [];
        let legacy = false;
        globalThis.fetch = async (url, options) => {
          const body = options.body ? JSON.parse(options.body) : null;
          calls.push(body?.gameIds ?? body?.gameId ?? "read");
          if (legacy) {
            if (body?.gameId === "second") return Response.json({error:"Could not save favourites."}, {status:503});
            return Response.json(["second", "unrelated"]);
          }
          return Response.json({favoritesRevision:"console.f2",favorites:["unrelated"]});
        };
        const cache = new FavoriteCache();
        const full = {favoritesRevision:"console.f1", favorites:["first","second","unrelated"]};
        const publish = ids => publishes.push(ids);
        cache.poll().apply("console", full, publish);
        const old = cache.poll();
        old.apply("console", {favoritesRevision:"console.f1", favoritesUnchanged:true}, publish);
        const change = cache.change(["first","second","first"], false, publish);
        const during = cache.poll();
        await change;
        for (const poll of [old, during]) poll.apply("console", full, publish);
        const after = cache.poll().query;
        cache.reset();
        const reset = cache.poll().query;
        legacy = true;
        cache.poll().apply("legacy", {favorites:full.favorites}, publish);
        let failed = false;
        try { await cache.change(["first", "second"], false, publish); } catch { failed = true; }
        console.log(JSON.stringify({
          reuse: update.games === base.games && update.capabilities === base.capabilities,
          action:update.action.state, refresh:update.refreshAfter,
          changed:[resized.games[0].sizeBytes, resized.capabilities.length],
          missing:restoreInventory(status, null, "console.i1"),
          mismatch:restoreInventory(status, base, "restart.i1"),
          calls, publishes, after, reset, failed,
        }));
        "#,
    );
    assert_eq!(
        result,
        json!({
            "reuse":true, "action":"running", "refresh":3, "changed":[18,0],
            "missing":null, "mismatch":null, "after":"&favoritesRevision=console.f2",
            "calls":[["first","second"],"first","second","read"], "reset":"", "failed":true,
            "publishes":[["first","second","unrelated"],["unrelated"],["first","second","unrelated"],["second","unrelated"]],
        })
    );
}
