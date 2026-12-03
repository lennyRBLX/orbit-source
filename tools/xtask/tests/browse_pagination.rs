mod support;

use serde_json::json;
use support::evaluate;

#[test]
fn metadata_batches_cover_only_visible_titles_once() {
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
        assert_eq!(result, json!(["one/cover", "two/cover", "three/cover", "detail/preview-0", "queued/cover"]));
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
