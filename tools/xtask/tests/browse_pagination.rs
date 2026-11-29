mod support;

use serde_json::json;
use support::evaluate;

#[test]
fn visible_pages_request_only_their_package_metadata() {
    let result = evaluate(
        r#"
        import { browsePage, CATALOG_STEP } from "./src/browse.ts";
        import { pageMetadataIds } from "./src/catalog.ts";
        const games = Array.from({ length: CATALOG_STEP * 2 + 1 }, (_, i) => ({
          id: "game-" + i,
          releases: i === 0 ? [{id: "legacy"}] :
            [{id: "anchor-" + i, catalogueOnly: true}, {id: "unopened-choice-" + i}],
        }));
        const summary = ({page, pageCount, games}) => ({
          page, pageCount, tiles: games.length, metadata: pageMetadataIds(games),
          previousDisabled: page === 0, nextDisabled: page + 1 === pageCount,
        });
        const first = summary(browsePage(games, 0));
        const second = summary(browsePage(games, 1));
        const last = summary(browsePage(games, 2));
        const afterFilter = summary(browsePage(games.filter(g => g.id === "game-34"), 2));
        console.log(JSON.stringify({first, second, last, afterFilter}));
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
            "first": {"page": 0, "pageCount": 3, "tiles": 32, "metadata": anchors(1..32),
                      "previousDisabled": true, "nextDisabled": false},
            "second": {"page": 1, "pageCount": 3, "tiles": 32, "metadata": anchors(32..64),
                       "previousDisabled": false, "nextDisabled": false},
            "last": {"page": 2, "pageCount": 3, "tiles": 1, "metadata": "anchor-64",
                     "previousDisabled": false, "nextDisabled": true},
            "afterFilter": {"page": 0, "pageCount": 1, "tiles": 1, "metadata": "anchor-34",
                            "previousDisabled": true, "nextDisabled": true},
        }),
    );
}

#[test]
fn pspkg_only_games_remain_discoverable_without_fabricating_a_download() {
    let result = evaluate(
        r#"
        import { browseGames, choiceCounts, defaultFilters } from "./src/browse.ts";
        import { catalogueAnchor, pageMetadataIds } from "./src/catalog.ts";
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

#[test]
fn compact_facets_do_not_combine_fields_from_different_downloads() {
    let result = evaluate(
        r#"
        import { browseGames, choiceCounts, defaultFilters } from "./src/browse.ts";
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

#[test]
fn artwork_requests_share_only_active_consumers() {
    let result = evaluate(
        r#"
        import { acquireArtwork } from "./src/artworkCache.ts";
        const calls = [];
        globalThis.fetch = (url, options) => {
          calls.push({ path: url.split("?")[0], request: new URL(url, "http://fixture").searchParams.get("request"),
            cache: options.cache });
          return Promise.resolve(new Response(new Uint8Array([1]), {headers: {"content-type":"image/png"}}));
        };
        const revoked = [];
        URL.revokeObjectURL = url => revoked.push(url);
        const source = "/api/v1/art/some-game/cover";
        const first = acquireArtwork(source, undefined, "cover");
        const concurrent = acquireArtwork(source, undefined, "cover");
        const one = await first.ready;
        const two = await concurrent.ready;
        first.release();
        const stillUsed = revoked.length === 0;
        concurrent.release();
        const reopening = acquireArtwork(source, undefined, "cover");
        const three = await reopening.ready;
        reopening.release();
        console.log(JSON.stringify({
          requests: calls.map(({path, cache}) => [path, cache]),
          freshLease: calls[0].request && calls[1].request && calls[0].request !== calls[1].request,
          shared: one === two, stillUsed, reopened: one !== three,
          revoked: revoked[0] === one && revoked[1] === three && revoked.length === 2,
        }));
        "#,
    );
    assert_eq!(
        result,
        json!({
            "requests": [["/api/v1/art/some-game/cover", "no-store"], ["/api/v1/art/some-game/cover", "no-store"]],
            "freshLease": true, "shared": true, "stillUsed": true, "reopened": true, "revoked": true,
        }),
    );
}
