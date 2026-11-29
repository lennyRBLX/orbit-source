mod support;

use serde_json::{Value, json};

fn run(fixtures: &Value, expression: &str) -> Value {
    support::evaluate(&format!(
        r#"
        import {{browseGames, choiceCounts, defaultFilters, discoverRows, searchGames}} from "./src/browse.ts";
        import {{gameState, groupById, installedGameIds}} from "./src/collection.ts";
        import {{groupGames, groupBrowseGames}} from "./src/catalog.ts";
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
        {"id":"one","title":"Alpha","baseGameTitle":"Base","genre":"RPG / Racing","releases":[us,eu,eu],
         "insights":{"metacritic":{"score":80},"howLongToBeat":{"mainMinutes":300,"extrasMinutes":1200}}},
        {"id":"two","title":"Beta","releases":[homebrew]},
        {"id":"three","title":"Delta","addonType":"content-pack","releases":[ps4]},
        {"id":"empty","title":"No options","releases":[]}
    ])
}

#[test]
fn filter_counts_match_the_games_displayed_for_each_choice() {
    let choices = json!({"platform":["","ps4","ps5","homebrew"],"source":["","a","b","torbox"],
        "format":["","PKG","ZIP","ZSTD"],"tags":["","exclusive"],"genres":["","Role Playing Games","Driving/Racing"],
        "region":["","USA","EUR","unknown"],"size":["","small","medium","large","huge"],
        "hideInstalled":["","hide"],"addonType":["","content-pack"],"minimumScore":["","70","80","90"],
        "playtimeRange":["","under5","5to10","20to40"]});
    let selections = json!([{},{"query":"ppsa111","tags":["exclusive"],"source":["a"]},
        {"collection":"favorites","region":"EUR","size":"medium"},
        {"platform":"ps5","source":["torbox"],"format":["ZIP","obsolete"],"playStyle":"extras"},
        {"genres":["Driving/Racing"],"hideInstalled":true},{"minimumScore":"80","playtimeRange":"5to10"}]);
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

#[test]
fn search_sort_and_regional_title_ids() {
    let result = run(
        &games(),
        r#"(() => {
        const sorted = browse(data,{sort:"size-desc"});
        const renamed = {...data[0],title:"Renamed",releases:[data[0].releases[0]]};
        return [ids(sorted),searchGames(sorted,"   ") === sorted,
          ids(searchGames(sorted,"  PpSa22222 ")),ids(searchGames(sorted,"alpha base ppsa11111")),
          ids(browse(data,{region:"USA",query:"ppsa22222"})),ids(searchGames([renamed],"alpha")),
          ids(searchGames([renamed],"renamed"))];
    })()"#,
    );
    assert_eq!(
        result,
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

#[test]
fn installed_games_match_available_base_packages_on_the_right_platform() {
    let result = run(
        &games(),
        r#"(() => {
        const [us,eu] = data[0].releases;
        const catalog=[{id:"regional",releases:[us,eu]},{id:"other",releases:[{...eu,platform:"ps4"}]},
          {id:"addon",releases:[{...eu,addonId:"extra"}]},{id:"legacy",releases:[{titleId:"CUSA77777"}]}];
        const library=[{titleId:eu.titleId,platform:"ps5",onDrive:true},
          {titleId:eu.titleId,platform:"ps4",onDrive:false,installed:false},{titleId:"CUSA77777",platform:"ps4",installed:true}];
        return [[...installedGameIds(catalog,library)],installedGameIds(catalog,[]).size];
    })()"#,
    );
    assert_eq!(result, json!([["regional", "legacy"], 0]));
}

#[test]
fn home_rails_limit_picks_and_keep_stable_ties() {
    let result = run(
        &Value::Null,
        r#"(() => {
        const make=(id,fields)=>({id,title:"Tie",releases:[],...fields});
        const pins=Array.from({length:41},(_,i)=>make("pin"+i,{newOnOrbitRank:1}));
        const latest=Array.from({length:21},(_,i)=>make("latest"+i,{releaseDate:"2026-03-01"}));
        const recent=Array.from({length:42},(_,i)=>make("recent"+i,{addedAt:new Date(Date.UTC(2026,1,i+1)).toISOString(),releaseDate:i%2?"2026-04-01":undefined}));
        const full=discoverRows([...pins,...latest],"2026-03-01");
        const mixed=discoverRows([make("invalid",{addedAt:"invalid",newOnOrbitRank:101}),
          make("pin",{newOnOrbitRank:7,releaseDate:"2026-03-01"}),...latest,...recent],"2026-03-01");
        return [ids(full.newlyAdded),ids(full.latestGames),ids(mixed.newlyAdded),ids(mixed.latestGames)];
    })()"#,
    );
    let seq = |prefix: &str, n| (0..n).map(|i| format!("{prefix}{i}")).collect::<Vec<_>>();
    let mixed = std::iter::once("pin".to_owned())
        .chain([1, 0].into_iter().flat_map(|parity| {
            (3..42)
                .rev()
                .filter(move |i| i % 2 == parity)
                .map(|i| format!("recent{i}"))
        }))
        .collect::<Vec<_>>();
    assert_eq!(
        result,
        json!([seq("pin", 40), seq("latest", 20), mixed, seq("latest", 20)])
    );
}

#[test]
fn badges_choose_active_job_and_available_library_copy() {
    let result = run(
        &games(),
        r#"(() => {
        const r={...data[0].releases[0],id:"main",filename:"one.pkg"}, alt={...r,id:"alt",filename:"alt.pkg"};
        const game={releases:[r,alt]}, job={releaseId:alt.id,titleId:alt.titleId,format:alt.format,filename:alt.filename,total:alt.sizeBytes};
        const complete={...job,status:"complete"},active={...job,status:"downloading"}, library=[{...r,path:"/folder/one.pkg",onDrive:true}];
        const badge=jobs=>gameState(game,groupById(jobs,j=>j.releaseId),groupById(library,l=>l.titleId));
        return [badge([complete,active]).job===active,badge([complete]).libraryGame===library[0],badge([active,{...active}]).job===active];
    })()"#,
    );
    assert_eq!(result, json!([true, true, true]));
}
