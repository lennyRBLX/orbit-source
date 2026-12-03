mod support;

use serde_json::{Value, json};

fn run(fixtures: &Value, expression: &str) -> Value {
    support::evaluate(&format!(
        r#"
        import {{browseGames, catalogueFranchises, choiceCounts, defaultFilters, discoverRows, searchGames}} from "./src/catalog/qualify.ts";
        import {{gameState, groupById, installedGameIds}} from "./src/collection.ts";
        import {{groupGames, groupBrowseGames}} from "./src/catalog/categorize.ts";
        const data = {fixtures}, ids = a => a.map(x => x.id);
        const favorites = new Set(["one","three"]), installed = new Set(["one"]), hosts = new Set(["example.org"]);
        const browse = (games, filters) => browseGames(games, {{...defaultFilters, ...filters}}, favorites, installed, hosts);
        console.log(JSON.stringify({expression}));
    "#
    ))
}

fn games() -> Value {
    let us = json!({"sourceId":"a","format":"PKG","region":"USA","platform":"ps5","sizeBytes":10e9,"titleId":"PPSA11111"});
    let mut eu = us.clone();
    eu.as_object_mut().unwrap().extend(json!({"sourceId":"b","region":"EUR","sizeBytes":50e9,"titleId":"PPSA22222","tags":["exclusive"],"compression":"zip","torboxHosts":["sub.example.org"]}).as_object().unwrap().clone());
    let mut homebrew = us.clone();
    homebrew["homebrew"] = json!(true);
    homebrew["region"] = json!("");
    homebrew["sizeBytes"] = json!(0);
    let mut ps4 = eu.clone();
    ps4["platform"] = json!("ps4");
    ps4["sizeBytes"] = json!(100e9);
    json!([
        {"id":"one","title":"Alpha","baseGameTitle":"Base","genre":"RPG / Racing","collections":["Series B","Series A","Series A"],"releases":[us,eu,eu],
         "insights":{"metacritic":{"score":80},"howLongToBeat":{"mainMinutes":300,"extrasMinutes":1200}}},
        {"id":"two","title":"Beta","releases":[homebrew]},
        {"id":"three","title":"Delta","addonType":"content-pack","collections":["Series A"],"releases":[ps4]},
        {"id":"empty","title":"No options","releases":[]}
    ])
}

#[test]
fn browse_filters_count_regions_and_franchises_from_catalogue_metadata() {
    // filter counts match the games displayed for each choice
    {
        let choices = json!({"platform":["","ps4","ps5","homebrew"],"source":["","a","b","torbox"],
            "franchise":["","Series A","Series B"],"format":["","PKG","ZIP","ZSTD"],"tags":["","exclusive"],"genres":["","Role Playing Games","Driving/Racing"],
            "region":["","USA","EUR","unknown"],"size":["","small","medium","large","huge"],
            "hideInstalled":["","hide"],"addonType":["","content-pack"],"minimumScore":["","70","80","90"],
            "playtimeRange":["","under5","5to10","20to40"]});
        let selections = json!([{},{"query":"ppsa111","tags":["exclusive"],"source":["a"]},
            {"collection":"favorites","region":"EUR","size":"medium"},
            {"platform":"ps5","source":["torbox"],"format":["ZIP","obsolete"],"playStyle":"extras"},
            {"franchise":"Series A","genres":["Driving/Racing"],"hideInstalled":true},{"minimumScore":"80","playtimeRange":"5to10"}]);
        let result = run(
            &json!({"games":games(),"choices":choices,"selections":selections}),
            r#"
            data.selections.flatMap(selected => Object.entries(data.choices).flatMap(([key, values]) => {
                const f = {...defaultFilters,...selected};
                const counts = choiceCounts(data.games, f, favorites, installed, key, values, hosts);
                return values.map(value => {
                    const choice = Array.isArray(f[key]) ? (value ? [value] : []) : key === "hideInstalled" ? value === "hide" : value;
                    return [selected,key,value,counts.get(value),browse(data.games,{...f,[key]:choice}).length];
                });
            }))"#,
        );
        for row in result.as_array().unwrap() {
            assert_eq!(row[3], row[4], "{row}");
        }
    }
    // browse region choices use catalogue markets and count each card once
    {
        let result = run(
            &Value::Null,
            r#"(() => {
              const row = (gameId, releaseRegions, extra = {}) => ({
                gameId, title: gameId, platform: "ps5", catalogueOnly: true,
                downloadFacets: [["PKG", "", "remote", "example.org", 1]],
                releaseRegions, ...extra,
              });
              const games = groupGames([
                row("multi", ["USA", "EUR"], {region: "USA"}),
                row("multi", ["EUR"], {platform: "ps4"}),
                row("japan", ["JPN"]), row("asia", ["ASIA"]),
                row("korea", ["KOR"]), row("china", ["CHN"]), row("world", ["WORLD"]),
                row("legacy", undefined, {region: "USA"}), row("unknown", []),
              ]);
              const values = ["", "USA", "EUR", "JPN", "ASIA", "KOR", "CHN", "WORLD", "unknown"];
              const counts = choiceCounts(games, defaultFilters, favorites, installed, "region", values);
              return {
                results: values.map(region => [counts.get(region), ids(browse(games, {region}))]),
                combined: ids(browse(games, {platform: "ps4", region: "EUR", format: ["PKG"]})),
                mismatch: ids(browse(games, {platform: "ps4", region: "USA", format: ["PKG"]})),
              };
            })()"#,
        );
        assert_eq!(
            result["results"],
            json!([
                [8, ["asia", "china", "japan", "korea", "legacy", "multi", "unknown", "world"]],
                [3, ["legacy", "multi", "world"]],
                [2, ["multi", "world"]],
                [2, ["japan", "world"]],
                [4, ["asia", "china", "korea", "world"]],
                [2, ["korea", "world"]],
                [2, ["china", "world"]],
                [1, ["world"]],
                [1, ["unknown"]]
            ])
        );
        assert_eq!(result["combined"], json!(["multi"]));
        assert_eq!(result["mismatch"], json!([]));
    }
    // browse keeps franchises and regional search after grouping
    {
        let result = run(
            &games(),
            r#"(() => {
            const rows = [
              {...data[0].releases[0], gameId:"one", title:"Alpha"},
              {...data[0].releases[1], gameId:"regional", title:"Alpha", collections:["Series B","Series A"]},
              {...data[2].releases[0], gameId:"three", title:"Delta", collections:["Series A"]},
            ];
            const games = groupBrowseGames(groupGames(rows)).games;
            const names = catalogueFranchises(games);
            const counts = choiceCounts(games, defaultFilters, favorites, installed, "franchise", names);
            const sorted = browse(data,{sort:"size-desc"});
            const renamed = {...data[0],title:"Renamed",releases:[data[0].releases[0]]};
            return {
              franchises: [names,[...counts],ids(browse(games,{franchise:"Series B"})),ids(browse(games,{franchise:"Missing"}))],
              search: [ids(sorted),searchGames(sorted,"   ") === sorted,
                ids(searchGames(sorted,"  PpSa22222 ")),ids(searchGames(sorted,"alpha base ppsa11111")),
                ids(browse(data,{region:"USA",query:"ppsa22222"})),ids(searchGames([renamed],"alpha")),
                ids(searchGames([renamed],"renamed"))],
            };
        })()"#,
        );
        assert_eq!(
            result["franchises"],
            json!([
                ["Series A", "Series B"],
                [["Series A", 2], ["Series B", 1]],
                ["one"],
                []
            ])
        );
        assert_eq!(
            result["search"],
            json!([
                ["three", "one", "two"],
                true,
                ["three", "one"],
                ["one"],
                ["one"],
                [],
                ["one"]
            ])
        );
    }
}
