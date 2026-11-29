mod support;

use serde_json::{Value, json};

fn option(id: &str, extra: Value) -> Value {
    let mut row = json!({"id":id,"gameId":"curated","title":"Game","titleId":"PPSA11111",
        "platform":"ps5","format":"Game folder","sourceId":"archive","sizeBytes":2000});
    row.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    row
}

fn apply(data: Value, expression: &str) -> Value {
    support::evaluate(&format!(
        r#"
        import {{groupBrowseGames,groupGames}} from "./src/catalog.ts";
        import {{browseGames,choiceCounts,defaultFilters,releaseMatches}} from "./src/browse.ts";
        import {{releaseState}} from "./src/collection.ts";
        import {{formatLabel,releaseSize,releaseVersion}} from "./src/types.ts";
        import {{downloadArchiveLabel,downloadFormatLabel,downloadSections,preferredRelease,pspkgDownloadOptions,sortDownloadLinks}} from "./src/downloadChoice.ts";
        const d={data}, ids=a=>a.map(x=>x.id), set=(...args)=>new Set(args);
        console.log(JSON.stringify({expression}));
    "#
    ))
}

#[test]
fn dates_group_by_platform_and_use_the_best_regional_date() {
    let mut rows = vec![];
    for (name, date, source, id) in [
        ("Regional", "2024-12-01", "", "Regional"),
        ("Regional", "2021-02-01", "padrino", "Regional"),
        ("Regional", "2020-05-02", "atlas", "eu"),
        ("Regional", "2020-05-01", "atlas", "jp"),
        ("Newer", "2022-01-01", "", "Newer"),
        ("Alpha", "2022-01-01", "padrino", "Alpha"),
        ("Undated", "", "", "Undated"),
        ("Upcoming", "2999-01-01", "", "Upcoming"),
        ("Later", "2999-02-01", "", "Later"),
    ] {
        rows.push(option(
            id,
            json!({"gameId":id,"title":name,"releaseDate":date,"releaseDateSource":source}),
        ));
    }
    for _ in 0..2 {
        let result = apply(
            json!(rows),
            r#"(() => {
            const {games,byId}=groupBrowseGames(groupGames(d)), regional=byId.get("Regional");
            return [regional.releaseDate,regional.releaseDateSource,browseGames(games,defaultFilters,set()).map(g=>g.title)];
        })()"#,
        );
        assert_eq!(
            result,
            json!([
                "2020-05-01",
                "atlas",
                ["Alpha", "Newer", "Regional", "Upcoming", "Later", "Undated"]
            ])
        );
        rows.reverse();
    }
}

#[test]
fn regional_releases_filter_individually_on_a_shared_browse_card() {
    let us = option(
        "us",
        json!({"region":"USA","title":"My Game","cover":"/api/v1/art/us/cover"}),
    );
    let eu = option(
        "eu",
        json!({"gameId":"regional","titleId":"PPSA22222","title":" MY  GAME™ ","region":"EUR","cover":"https://example.org/poster.jpg","sourceId":"remote"}),
    );
    let ps4 = option(
        "ps4",
        json!({"gameId":"ps4","title":"My Game","platform":"ps4","titleId":"CUSA33333"}),
    );
    let deluxe = option(
        "deluxe",
        json!({"gameId":"deluxe","title":"My Game Deluxe","titleId":"PPSA44444"}),
    );
    let result = apply(
        json!([us, eu, ps4, deluxe]),
        r#"(() => {
        const catalog=groupGames(d),{games,byId}=groupBrowseGames(catalog),card=byId.get("regional");
        const filters={...defaultFilters,source:["remote"],query:"PPSA22222"};
        return [ids(games),card===byId.get("curated"),ids(card.releases),ids(catalog[0].releases),
           ids(browseGames(games,filters,set())),preferredRelease(card.releases,filters,null).id,
           ids(browseGames(games,{...filters,region:"USA"},set())),
           [...choiceCounts(games,defaultFilters,set(),set(),"platform",["","ps4","ps5"]).values()]];
    })()"#,
    );
    assert_eq!(
        result,
        json!([
            ["curated", "ps4", "deluxe"],
            true,
            ["us", "eu"],
            ["us"],
            ["curated"],
            "eu",
            [],
            [3, 1, 2]
        ])
    );
}

#[test]
fn homebrew_filters_and_queue_match_use_the_specific_option() {
    let data = json!([
        option("main", json!({})),
        option("mirror", json!({"sourceId":"remote"})),
        option(
            "app",
            json!({"gameId":"app","sourceId":"remote","homebrew":true,"filename":"app.pkg","format":"PKG","sizeBytes":0})
        )
    ]);
    let result = apply(
        data,
        r#"(() => {
        const [g,h]=groupGames(d),[a,b,c]=d, page={...c,filename:"",format:"Unknown",browserAvailable:true};
        const job={releaseId:c.id,titleId:c.titleId,filename:c.filename,format:c.format,total:2048,status:"complete"};
        const resolved={...job,filename:"game.zip",format:"Game folder",total:3482,status:"queued"};
        const match=(row,filters)=>releaseMatches(row,{...defaultFilters,...filters});
        return [ids(g.releases),h.homebrew,h.platform,match(b,{source:["remote"],platform:"ps5"}),match(a,{source:["remote"]}),
          match(c,{platform:"homebrew"}),match(c,{platform:"ps5"}),match(c,{size:"small"}),
          releaseState(c,[job],[])?.job===job,!!releaseState({...c,sizeBytes:4096},[job],[]),
          releaseState(page,[resolved],[])?.job===resolved,!!releaseState({...page,id:"other"},[resolved],[])];
    })()"#,
    );
    assert_eq!(
        result,
        json!([
            ["main", "mirror"],
            true,
            "ps5",
            true,
            false,
            true,
            false,
            false,
            true,
            false,
            true,
            false
        ])
    );
}

#[test]
fn provider_labels_and_version_prefixes() {
    let result = apply(
        json!([{"version":"02.120"},{"version":"v02.120"},{"version":"VV02.120"},{"resolvedVersion":"02.120"},{"version":"01.00","resolvedVersion":"02.120"},{}]),
        r#"[d.map(releaseVersion),[{format:"Unknown"},{format:"Unknown",compression:"zip"},{format:"PKG",compression:"rar"}].map(formatLabel)]"#,
    );
    assert_eq!(
        result,
        json!([
            ["v02.120", "v02.120", "v02.120", "v02.120", "v01.00", ""],
            ["Download", "ZIP", "RAR · PKG"]
        ])
    );
}

#[test]
fn preferred_mirror_and_size_follow_delivery() {
    let data = json!([
        option("main", json!({})),
        option(
            "mirror",
            json!({"sourceId":"remote","torboxHost":"buzzheavier.com","sizeBytes":0,"torboxSizeBytes":118400000000u64})
        )
    ]);
    let result = apply(
        data,
        r#"(() => {
        const [a,b]=d,h=set("buzzheavier.com"),last={source:a.sourceId,format:a.format};
        const cached={...b,id:"cached",torboxCached:true}, undersized={...cached,torboxSizeBytes:9,sizeEstimateBytes:109700000000};
        const preferred=(rows,f)=>preferredRelease(rows,f,last,h).id;
        return [preferred(d),preferred(d,{...defaultFilters,source:["archive"]}),releaseSize(b,true),releaseSize(b),
           preferred([b,cached]),preferred([undersized,b]),releaseSize(undersized,true),releaseSize({...cached,torboxSizeBytes:500000000},true)];
    })()"#,
    );
    assert_eq!(
        result,
        json!([
            "mirror",
            "main",
            "118.4 GB",
            "Unknown size",
            "cached",
            "mirror",
            "≈109.7 GB",
            "500.0 MB"
        ])
    );
}

fn assert_order(rows: Value, expected: &[&str]) {
    let result = apply(
        rows,
        r#"[d,d.map(x=>({...x,sourceId:"remote"}))].map(rows=>ids(sortDownloadLinks(rows,r=>r.torboxAvailable!==false)))"#,
    );
    assert_eq!(result, json!([expected, expected]));
}

#[test]
fn options_order_by_title_id_version_delivery_and_format() {
    assert_order(
        json!([{"id":"missing","version":"4.0","format":"PKG","filename":"game.pkg"},{"id":"empty","titleId":"","version":"3.0","format":"PKG"},
        {"id":"older","titleId":"PPSA11111","version":"1.0","format":"Game folder"},{"id":"blank","titleId":" ","version":"2.0","format":"PKG"},
        {"id":"newer","titleId":"PPSA11111","version":"1.1","format":"Game folder"}]),
        &["newer", "older", "missing", "empty", "blank"],
    );
    let fields = [
        ("folder", json!({"torboxCached":true})),
        (
            "older",
            json!({"version":"2.9","format":"PKG","torboxCached":true}),
        ),
        ("available", json!({"format":"PKG"})),
        (
            "unavailable",
            json!({"format":"PKG","torboxCached":true,"torboxAvailable":false}),
        ),
        ("lz4", json!({"contentFormat":"LZ4","torboxCached":true})),
        ("ffpkg", json!({"format":"FFPKG","torboxCached":true})),
        (
            "zstd",
            json!({"assetCompression":"ZSTD","torboxCached":true}),
        ),
        (
            "pkg",
            json!({"version":"v02.10.0","format":"PKG","torboxCached":true}),
        ),
        ("newer", json!({"version":null,"resolvedVersion":"v2.11"})),
        (
            "unknown",
            json!({"version":null,"format":"PKG","torboxCached":true}),
        ),
    ];
    let rows = fields
        .into_iter()
        .map(|(id, extra)| {
            let mut row = option(id, extra);
            row.as_object_mut()
                .unwrap()
                .entry("version")
                .or_insert(json!("2.10"));
            row
        })
        .collect::<Vec<_>>();
    assert_order(
        json!(rows),
        &[
            "newer",
            "ffpkg",
            "pkg",
            "zstd",
            "lz4",
            "folder",
            "available",
            "unavailable",
            "older",
            "unknown",
        ],
    );
}

#[test]
fn filename_extensions_outrank_container_format() {
    let rows = json!([{"id":"zip","filename":"game.pkg.ZiP","format":"PKG"},{"id":"rar","filename":"game.RAR","format":"FFPKG"},
        {"id":"7z","filename":"game.7Z"},{"id":"partial","filename":"game.PKG.part"},{"id":"ffpkg","filename":"game.FfPkG"},
        {"id":"pkg","filename":"game.PkG","version":"v03.0.0"},{"id":"newer-archive","filename":"game.zip","version":"3.1"},
        {"id":"cached-archive","filename":"game.rar","torboxCached":true},{"id":"unavailable-package","filename":"game.pkg","torboxAvailable":false},
        {"id":"unknown-archive","filename":"game.zip","version":"unknown"},{"id":"unknown-package","filename":"game.pkg","version":""}]);
    let rows = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let mut x = json!({"version":"3.0","format":"Unknown","torboxAvailable":true});
            x.as_object_mut()
                .unwrap()
                .extend(r.as_object().unwrap().clone());
            x
        })
        .collect::<Vec<_>>();
    assert_order(
        json!(rows),
        &[
            "newer-archive",
            "cached-archive",
            "ffpkg",
            "pkg",
            "zip",
            "rar",
            "7z",
            "partial",
            "unavailable-package",
            "unknown-package",
            "unknown-archive",
        ],
    );
    let result = apply(
        json!(rows),
        r#"[d.slice(0,3).map(downloadArchiveLabel),d.slice(0,3).map(downloadFormatLabel),downloadArchiveLabel({filename:"game.zip.001"})]"#,
    );
    let labels = ["ZIP · Game folder", "RAR · Game folder", "7z · Game folder"];
    assert_eq!(result, json!([labels, labels, null]));
}

#[test]
fn pspkg_options_keep_their_own_delivery_state_and_queue_identity() {
    let link = json!({"id":"1","optionId":"provider-1","titleId":"PPSA11111","label":"Mirror","edition":"Base","region":"EUR","version":"1.5",
        "format":"","compression":"","reason":"","filename":"game.7z","contentKind":"addon","group":"Backports","providerHost":"files.example",
        "torboxAvailable":true,"torboxCached":true,"sizeBytes":1000000000,"sizeExact":true});
    let data = json!({"release":option("main",json!({"version":"1.2"})),"link":link});
    let result = apply(
        data,
        r#"(() => {
        const g=groupGames([d.release])[0], l=d.link, convert=links=>pspkgDownloadOptions(g,"listing",links);
        const opts=convert([l,{...l,id:"2",optionId:"provider-2",version:"1.0",torboxAvailable:false,reason:"verify-required"},
          {...l,id:"3",optionId:undefined,reason:"verify-required"},{...l,id:"4",optionId:undefined,reason:"multipart"}]);
        const all=[d.release,...opts], [unknown]=convert([{...l,optionId:"unknown",contentKind:"unknown"}]);
        const sorted=rows=>sortDownloadLinks(rows,r=>!!r.torboxCached),job={releaseId:"provider-1",titleId:"listing-id",filename:"verified.7z",status:"queued"};
        return [ids(opts),opts[0].pspkgListingId,opts[0].pspkgGroup,ids(opts.filter(r=>releaseMatches(r,{...defaultFilters,source:["torbox"],format:["7z"],region:"EUR"},set("files.example")))),
          ids(sorted(all)),releaseState(opts[0],[job],[])?.job===job,!!releaseState(opts[0],[],[{titleId:"PPSA11111",platform:"ps5",installed:true}]),
          downloadSections(sorted([...all,unknown])).map(s=>[s.kind,ids(s.options)])];
    })()"#,
    );
    assert_eq!(
        result,
        json!([
            ["provider-1", "provider-2"],
            "listing",
            "Backports",
            ["provider-1"],
            ["provider-1", "main", "provider-2"],
            true,
            false,
            [
                ["game", ["main"]],
                ["addon", ["provider-1", "provider-2"]],
                ["unknown", ["unknown"]]
            ]
        ])
    );
    assert_order(
        json!([{"id":"1","version":"2.0","format":"PKG","torboxAvailable":false},{"id":"2","version":"2.0","format":"ZSTD","torboxAvailable":true},
        {"id":"3","version":"1.0","format":"PKG","torboxAvailable":true,"torboxCached":true},{"id":"4","version":"2.0","format":"Game folder","torboxAvailable":true,"torboxCached":true},
        {"id":"5","version":"2.0","format":"FFPKG","torboxAvailable":true}]),
        &["4", "5", "2", "1", "3"],
    );
}
