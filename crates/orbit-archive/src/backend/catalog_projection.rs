use std::ffi::{CStr, CString, c_char};
use std::ptr::{self, NonNull};

use super::{
    Anchor, Archive, Game, Group, OptionRow, anchor_identity, json_children,
    orbit_catalog_active_locked, orbit_catalog_anchor_by_id, orbit_catalog_browse_row,
    orbit_catalog_franchise_start, orbit_catalog_game_by_id, orbit_catalog_game_by_index,
    orbit_catalog_option_by_id, read_slice, title_platform,
};
use crate::backend::{
    catalog_wire::{self, Link, Wire},
    json::{self, Json},
    provider_network::public_url,
    release::{Release, set, text},
    remote_metadata::remote_link_listed_locked,
    remote_saved::{archive_route, remote_link_host},
};

const NONE: u32 = u32::MAX;
const MAX_GAME_LINKS: usize = 2048;
const ADDON_TYPES: [&CStr; 6] = [
    c"unspecified",
    c"dlc",
    c"backport",
    c"fix",
    c"mod",
    c"cheat",
];

unsafe extern "C" {
    fn cJSON_AddObjectToObject(object: *mut Json, key: *const c_char) -> *mut Json;
    fn cJSON_CreateNumber(value: f64) -> *mut Json;
    fn cJSON_DeleteItemFromArray(array: *mut Json, index: std::ffi::c_int);
    fn catalog_remote_choice_locked(
        release: *const Release,
        group: *const *const Release,
        count: usize,
    ) -> *mut Json;
}

// A borrowed node is scoped to the surrounding projection or caller's JSON tree.
#[derive(Clone, Copy)]
struct Node(*mut Json);

impl Node {
    fn member(self, key: &CStr) -> Node {
        Node(unsafe { json::cJSON_GetObjectItemCaseSensitive(self.0, key.as_ptr()) }.cast_mut())
    }

    fn text(&self, key: &CStr) -> &CStr {
        unsafe { json::text(self.0, key) }
    }

    fn string(&self) -> Option<&CStr> {
        let value = unsafe { json::cJSON_GetStringValue(self.0) };
        (!value.is_null()).then(|| unsafe { CStr::from_ptr(value) })
    }

    fn children(self) -> impl Iterator<Item = Node> {
        unsafe { json::children(self.0) }.map(|node| Node(node.cast_mut()))
    }

    fn len(self) -> usize {
        unsafe { json::cJSON_GetArraySize(self.0) }.max(0) as usize
    }

    fn number(self) -> Option<f64> {
        unsafe { self.0.as_ref() }.map(|node| node.number)
    }

    fn add_number(self, key: &CStr, value: f64) -> Option<()> {
        if !self.member(key).0.is_null() {
            return None;
        }
        Node(unsafe { json::cJSON_AddNumberToObject(self.0, key.as_ptr(), value) }).present()
    }

    fn add_text(self, key: &CStr, value: &CStr) -> Option<()> {
        Node(unsafe { json::cJSON_AddStringToObject(self.0, key.as_ptr(), value.as_ptr()) })
            .present()
    }

    fn add_flag(self, key: &CStr, value: bool) -> Option<()> {
        Node(unsafe { json::cJSON_AddBoolToObject(self.0, key.as_ptr(), i32::from(value)) })
            .present()
    }

    fn array(self, key: &CStr) -> Option<Node> {
        let array = Node(unsafe { json::cJSON_AddArrayToObject(self.0, key.as_ptr()) });
        array.present().map(|()| array)
    }

    fn object(self, key: &CStr) -> Option<Node> {
        let object = Node(unsafe { cJSON_AddObjectToObject(self.0, key.as_ptr()) });
        object.present().map(|()| object)
    }

    fn present(self) -> Option<()> {
        (!self.0.is_null()).then_some(())
    }

    fn copy_member(self, from: Node, key: &CStr) -> Option<()> {
        let value = from.member(key);
        if value.0.is_null() {
            return Some(());
        }
        let copy = Owned::new(unsafe { json::cJSON_Duplicate(value.0, 1) })?;
        if unsafe { json::cJSON_AddItemToObject(self.0, key.as_ptr(), copy.node().0) } == 0 {
            return None;
        }
        copy.into_raw();
        Some(())
    }

    fn push(self, item: Owned) -> Option<()> {
        if unsafe { json::cJSON_AddItemToArray(self.0, item.node().0) } == 0 {
            return None;
        }
        item.into_raw();
        Some(())
    }

    fn push_text(self, value: &CStr) -> Option<()> {
        self.push(Owned::new(unsafe {
            json::cJSON_CreateString(value.as_ptr())
        })?)
    }
}

struct Owned(NonNull<Json>);

impl Owned {
    fn new(raw: *mut Json) -> Option<Self> {
        NonNull::new(raw).map(Self)
    }

    fn object() -> Option<Self> {
        Self::new(unsafe { json::cJSON_CreateObject() })
    }

    fn array() -> Option<Self> {
        Self::new(unsafe { json::cJSON_CreateArray() })
    }

    fn node(&self) -> Node {
        Node(self.0.as_ptr())
    }

    fn into_raw(self) -> *mut Json {
        let ptr = self.0.as_ptr();
        std::mem::forget(self);
        ptr
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.0.as_ptr()) };
    }
}

fn buffer(bytes: &[u8]) -> &CStr {
    CStr::from_bytes_until_nul(bytes).unwrap_or(c"")
}

fn platform_name(platform: u32) -> &'static CStr {
    match platform {
        1 => c"ps4",
        2 => c"ps5",
        _ => c"",
    }
}

fn platform_index(platform: &CStr) -> u32 {
    match platform.to_bytes() {
        b"ps4" => 1,
        b"ps5" => 2,
        _ => 0,
    }
}

fn title_matches(id: &CStr, platform: u32) -> bool {
    title_platform(id.to_bytes()).is_some_and(|actual| platform == 0 || platform == actual)
}

fn title_ids(game: &Game, platform: u32) -> impl Iterator<Item = &CStr> {
    json_children(game.metadata, c"titleIds").filter_map(move |node| {
        let value = unsafe { json::cJSON_GetStringValue(node) };
        if value.is_null() {
            return None;
        }
        let id = unsafe { CStr::from_ptr(value) };
        title_matches(id, platform).then_some(id)
    })
}

fn base_release(game: &Game, group: Option<&Group>, platform: u32) -> Release {
    let mut release = Release::empty();
    set(&mut release.source, b"remote");
    set(&mut release.remote_catalog_id, b"protobuf");
    let title_id = title_ids(game, platform).next().unwrap_or(c"");
    let game = Node(game.metadata);
    let mut title = game.text(c"title");
    let mut game_id = game.text(c"id");
    if let Some(group) = group.filter(|group| !group.addon_id.is_null()) {
        set(&mut release.base_title, title.to_bytes());
        set(&mut release.base_game_id, game_id.to_bytes());
        game_id = unsafe { CStr::from_ptr(group.addon_id) };
        title = unsafe { CStr::from_ptr(group.addon_title) };
        set(&mut release.addon_id, game_id.to_bytes());
        let kind = group.types.trailing_zeros() as usize;
        let kind = ADDON_TYPES
            .get(kind)
            .copied()
            .filter(|&kind| kind != c"unspecified")
            .unwrap_or(c"dlc");
        set(&mut release.addon_type, kind.to_bytes());
    }
    set(&mut release.game_id, game_id.to_bytes());
    set(&mut release.title, title.to_bytes());
    set(&mut release.title_id, title_id.to_bytes());
    set(&mut release.platform, platform_name(platform).to_bytes());
    set(&mut release.format, b"Unknown");
    release
}

fn mentions_title(value: &[u8], id: &[u8]) -> bool {
    value.windows(id.len()).enumerate().any(|(at, word)| {
        word == id
            && (at == 0 || !value[at - 1].is_ascii_alphanumeric())
            && value
                .get(at + id.len())
                .is_none_or(|byte| !byte.is_ascii_alphanumeric())
    })
}

fn option_title<'a>(game: &'a Game, platform: u32, link: &Link) -> &'a CStr {
    let mut fallback = c"";
    let mut matching = c"";
    let mut several = false;
    let mut conflicting = false;
    for id in title_ids(game, platform) {
        if buffer(&link.title_id) == id {
            return id;
        }
        several |= !fallback.is_empty() && fallback != id;
        fallback = id;
        if [&link.filename[..], &link.url[..]]
            .iter()
            .any(|value| mentions_title(buffer(value).to_bytes(), id.to_bytes()))
        {
            conflicting |= !matching.is_empty() && matching != id;
            matching = id;
        }
    }
    if conflicting {
        c""
    } else if !matching.is_empty() {
        matching
    } else if several {
        c""
    } else {
        fallback
    }
}

fn route(release: &mut Release, link: &Link) -> bool {
    archive_route(
        release,
        buffer(&link.url),
        buffer(&link.filename),
        buffer(&link.extension).to_bytes(),
        link.size as i64,
        link.estimate,
    )
}

fn group_at(archive: &Archive, index: u32) -> &Group {
    &(unsafe { read_slice(archive.groups, archive.group_count) })[index as usize]
}

fn game_at(archive: &Archive, index: u32) -> &Game {
    &(unsafe { read_slice(archive.games, archive.game_count) })[index as usize]
}

fn option_release(archive: &Archive, option: &OptionRow) -> Option<(Release, Link)> {
    let group = group_at(archive, option.group);
    let game = game_at(archive, group.game);
    let mut release = base_release(game, Some(group), group.platform);
    let link = unsafe { catalog_wire::read_link(option.wire, ptr::null_mut()) }?;
    set(
        &mut release.title_id,
        option_title(game, group.platform, &link).to_bytes(),
    );
    set(
        &mut release.remote_version,
        buffer(&link.version).to_bytes(),
    );
    route(&mut release, &link).then_some((release, link))
}

fn game_metadata(archive: &mut Archive, wire: Wire) -> Option<()> {
    let game = unsafe { &mut *archive.games.add(archive.game_count) };
    archive.game_count += 1;
    game.ordinaries = [NONE; 3];
    game.metadata = unsafe { json::cJSON_CreateObject() };
    game.platforms = unsafe {
        catalog_wire::read_game(
            wire,
            game.metadata,
            &mut archive.index_count,
            archive.manifest.pspkg_indexes,
            Release::empty().title.len(),
        )
    }?;
    Some(())
}

fn location_group(archive: &mut Archive, wire: Wire, addon: bool) -> Option<()> {
    let meta = catalog_wire::group_metadata(unsafe { wire.slice() }, addon)?;
    let game = if meta.kind == 2 {
        unsafe { orbit_catalog_game_by_id(archive, buffer(&meta.id).as_ptr()) }
    } else {
        unsafe {
            orbit_catalog_game_by_index(
                archive,
                buffer(&meta.id).as_ptr(),
                platform_name(meta.platform).as_ptr(),
            )
        }
    };
    let game_index = unsafe { game.as_ref() }.filter(|game| {
        addon || meta.owner[0] == 0 || buffer(&meta.owner) == Node(game.metadata).text(c"id")
    })?;
    let game_index = unsafe { ptr::from_ref(game_index).offset_from(archive.games) } as u32;
    let index = archive.group_count as u32;
    archive.group_count += 1;
    let group = unsafe { &mut *archive.groups.add(index as usize) };
    *group = Group {
        game: game_index,
        next: NONE,
        first: archive.option_count as u32,
        count: 0,
        platform: meta.platform,
        types: meta.types,
        addon_id: ptr::null_mut(),
        addon_title: ptr::null_mut(),
    };
    let game = unsafe { &mut *archive.games.add(game_index as usize) };
    if group.platform != 0 {
        game.platforms |= 1 << group.platform;
    }
    if addon {
        group.addon_id = unsafe { libc::strdup(buffer(&meta.owner).as_ptr()) };
        group.addon_title = unsafe { libc::strdup(buffer(&meta.title).as_ptr()) };
        if group.addon_id.is_null() || group.addon_title.is_null() {
            return None;
        }
    } else {
        group.next = std::mem::replace(&mut game.ordinaries[group.platform as usize], index);
    }

    let category = usize::from(addon);
    let complete = unsafe {
        catalog_wire::visit_links(wire, addon, |wire| {
            let count = archive.link_count[category];
            archive.link_count[category] += 1;
            if count >= archive.manifest.links[category] || group.count as usize >= MAX_GAME_LINKS {
                return false;
            }
            let Some(link) = catalog_wire::read_link(wire, ptr::null_mut()) else {
                return false;
            };
            let mut release = base_release(game, Some(group), group.platform);
            if route(&mut release, &link) {
                archive.options.add(archive.option_count).write(OptionRow {
                    wire,
                    id: release.id,
                    group: index,
                });
                archive.option_count += 1;
                group.count += 1;
            }
            true
        })
    };
    complete.then_some(())
}

fn franchise_title(archive: &Archive, name: &CStr, title: &CStr) -> Option<()> {
    let start = unsafe { orbit_catalog_franchise_start(archive, title.as_ptr()) };
    for &game in &unsafe { read_slice(archive.games_by_title, archive.game_count) }[start..] {
        let game = Node(unsafe { (*game).metadata });
        if game.text(c"title") != title {
            break;
        }
        let collections = game.member(c"collections");
        let collections = if collections.0.is_null() {
            game.array(c"collections")?
        } else {
            collections
        };
        if !collections
            .children()
            .any(|item| item.string() == Some(name))
        {
            collections.push_text(name)?;
        }
    }
    Some(())
}

pub(super) unsafe fn project_part(archive: *mut Archive, compressed: Wire, part: usize) -> bool {
    let manifest = unsafe { (*archive).manifest };
    let message = unsafe { ptr::addr_of_mut!((*archive).messages[part]) };
    unsafe {
        catalog_wire::open_part(compressed, part, &manifest, message, |wire| {
            match part {
                0 => game_metadata(&mut *archive, wire),
                3 => catalog_wire::franchise(wire.slice(), |name, title| {
                    franchise_title(&*archive, name, title).is_some()
                }),
                _ => location_group(&mut *archive, wire, part == 2),
            }
            .is_some()
        })
    }
}

fn route_for_art(meta: Node, kind: &str) -> CString {
    let name = meta.text(c"id").to_bytes();
    let mut route = b"/api/v1/art/".to_vec();
    route.extend_from_slice(name);
    route.push(b'/');
    route.extend_from_slice(kind.as_bytes());
    CString::new(route).expect("artwork route contains no NUL")
}

fn art_route(entry: Node, meta: Node, key: &CStr, kind: &str) -> Option<()> {
    if !meta.text(key).is_empty() {
        entry.add_text(key, &route_for_art(meta, kind))?;
    }
    Some(())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_archive_add_text_logo(entry: *mut Json, meta: *const Json) -> bool {
    art_route(Node(entry), Node(meta.cast_mut()), c"textLogo", "text-logo").is_some()
}

fn same_art_path(left: &[u8], right: &[u8]) -> bool {
    fn path(value: &[u8]) -> &[u8] {
        value
            .split(|&byte| matches!(byte, b'?' | b'#'))
            .next()
            .unwrap_or_default()
    }
    path(left) == path(right)
}

fn artwork_is_icon(meta: Node, url: &CStr) -> bool {
    let bytes = url.to_bytes();
    [c"iconUrl", c"iconFallbackUrl", c"iconAlternateUrl"]
        .iter()
        .any(|key| same_art_path(meta.text(key).to_bytes(), bytes))
        || bytes
            .iter()
            .rposition(|&byte| byte == b'/')
            .is_some_and(|slash| {
                bytes
                    .get(slash..slash + 7)
                    .is_some_and(|leaf| leaf.eq_ignore_ascii_case(b"/icon0."))
            })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_archive_art_is_icon(meta: *const Json, url: *const c_char) -> bool {
    !url.is_null() && artwork_is_icon(Node(meta.cast_mut()), unsafe { CStr::from_ptr(url) })
}

fn insight_link(entry: Node, game: Node, key: &CStr, provider: &[u8]) -> Option<()> {
    let url = game.text(key);
    if let Some(host) = url.to_bytes().strip_prefix(b"https://")
        && host
            .strip_prefix(b"www.")
            .unwrap_or(host)
            .starts_with(provider)
        && url.count_bytes() < 2048
        && public_url(Some(url), false)
    {
        entry.add_text(c"url", url)?;
    }
    Some(())
}

fn insights(entry: Node, game: Node, full: bool) -> Option<()> {
    let score = game.member(c"metacriticScore").number();
    let hours = [
        c"mainStoryHours",
        c"mainPlusExtrasHours",
        c"completionistHours",
    ];
    let timings = hours.map(|key| game.member(key).number());
    if score.is_none() && timings.iter().all(Option::is_none) {
        return Some(());
    }
    let out = entry.object(c"insights")?;
    if let Some(score) = score {
        let critic = out.object(c"metacritic")?;
        critic.add_number(c"score", score)?;
        let platform = game.text(c"metacriticPlatform");
        if matches!(platform.to_bytes(), b"ps4" | b"ps5") {
            critic.add_text(c"platform", platform)?;
        }
        if full {
            critic.add_text(c"checkedAt", game.text(c"metacriticCheckedAt"))?;
            insight_link(critic, game, c"metacriticUrl", b"metacritic.com/game/")?;
        }
    }
    if timings.iter().any(Option::is_some) {
        let playtime = out.object(c"howLongToBeat")?;
        for (key, hours) in [c"mainMinutes", c"extrasMinutes", c"completionistMinutes"]
            .into_iter()
            .zip(timings)
        {
            if let Some(hours) = hours {
                playtime.add_number(key, (hours * 60.0).round())?;
            }
        }
        if full {
            playtime.add_text(c"checkedAt", game.text(c"completionHoursCheckedAt"))?;
            insight_link(
                playtime,
                game,
                c"howLongToBeatUrl",
                b"howlongtobeat.com/game/",
            )?;
        }
    }
    Some(())
}

fn game_detail_metadata(entry: Node, meta: Node) -> Option<()> {
    for key in [
        c"releaseDate",
        c"themeColor",
        c"developerName",
        c"maturityLabel",
        c"playStationRating",
        c"playStationRatingCount",
        c"releaseRegions",
        c"playStationStoreCountries",
    ] {
        entry.copy_member(meta, key)?;
    }
    art_route(entry, meta, c"keyArt", "key-art")?;
    if !meta.text(c"keyArt").is_empty() {
        entry.add_text(c"thumbnailUrl", &route_for_art(meta, "detail-thumbnail"))?;
    }
    art_route(entry, meta, c"backgroundUrl", "background")?;
    let previews = entry.array(c"previewUrls")?;
    for (slot, image) in meta.member(c"previewUrls").children().enumerate() {
        if image
            .string()
            .is_some_and(|url| !url.is_empty() && !artwork_is_icon(meta, url))
        {
            previews.push_text(&route_for_art(meta, &format!("preview-{slot}")))?;
        }
    }
    if previews.len() == 1 {
        unsafe { cJSON_DeleteItemFromArray(previews.0, 0) };
    }
    Some(())
}

fn game_view(entry: Node, game: &Game, group: Option<&Group>, full: bool) -> Option<()> {
    let meta = Node(game.metadata);
    for key in [c"releaseDate", c"collections", c"titleIds"] {
        entry.copy_member(meta, key)?;
    }
    if let Some(group) = group.filter(|group| !group.addon_id.is_null()) {
        let types = entry.array(c"addonTypes")?;
        for (bit, label) in ADDON_TYPES.into_iter().enumerate() {
            if group.types & (1 << bit) != 0 {
                types.push_text(label)?;
            }
        }
    } else {
        entry.copy_member(meta, c"releaseRegions")?;
        if full {
            entry.copy_member(meta, c"playStationStoreCountries")?;
        }
        entry.copy_member(meta, c"themeColor")?;
        insights(entry, meta, full)?;
        art_route(entry, meta, c"textLogo", "text-logo")?;
    }
    if full {
        let fallback = meta.text(c"iconFallbackUrl");
        if !meta.text(c"iconUrl").is_empty() || !fallback.is_empty() {
            entry.add_text(c"cover", &route_for_art(meta, "cover"))?;
        }
        if !fallback.is_empty() {
            entry.add_text(c"coverFallback", fallback)?;
        }
        entry.add_text(c"artworkLayout", c"ambient")?;
    }
    Some(())
}

fn size_mask(size: u64) -> u32 {
    match size {
        0 => 0,
        1..10_000_000_000 => 1,
        10_000_000_000..50_000_000_000 => 2,
        50_000_000_000..100_000_000_000 => 4,
        _ => 8,
    }
}

#[derive(Default)]
struct BrowseFacets {
    formats: Vec<CString>,
    sources: Vec<CString>,
    hosts: Vec<CString>,
    tuples: Vec<([CString; 4], u32)>,
    min_size: u64,
}

fn unique(values: &mut Vec<CString>, value: &CStr) {
    if !values.iter().any(|existing| existing.as_c_str() == value) {
        values.push(value.to_owned());
    }
}

impl BrowseFacets {
    fn add(&mut self, release: &Release, host: &CStr, size: u64) {
        let format = text(&release.format);
        let compression = text(&release.compression);
        let source = text(&release.source);
        unique(&mut self.formats, format);
        if !compression.is_empty() {
            unique(&mut self.formats, compression);
        }
        unique(&mut self.sources, source);
        if !host.is_empty() {
            unique(&mut self.hosts, host);
        }
        if size != 0 && (self.min_size == 0 || size < self.min_size) {
            self.min_size = size;
        }
        let values = [format, compression, source, host];
        let mask = size_mask(size);
        if let Some((_, bits)) = self
            .tuples
            .iter_mut()
            .find(|(tuple, _)| tuple.iter().map(CString::as_c_str).eq(values))
        {
            *bits |= mask;
        } else {
            self.tuples.push((values.map(CStr::to_owned), mask));
        }
    }

    fn write(&self, entry: Node) -> Option<()> {
        for (key, values) in [
            (c"downloadFormats", &self.formats),
            (c"downloadSources", &self.sources),
            (c"downloadHosts", &self.hosts),
        ] {
            let array = entry.array(key)?;
            for value in values {
                array.push_text(value)?;
            }
        }
        let facets = entry.array(c"downloadFacets")?;
        for (tuple, bits) in &self.tuples {
            let facet = Owned::array()?;
            for value in tuple {
                facet.node().push_text(value)?;
            }
            facet
                .node()
                .push(Owned::new(unsafe { cJSON_CreateNumber(f64::from(*bits)) })?)?;
            facets.push(facet)?;
        }
        Some(())
    }
}

fn visit_options(
    archive: &Archive,
    game: &Game,
    addon: Option<&Group>,
    platform: u32,
    count: &mut usize,
    mut visit: impl FnMut(&OptionRow, &Group, Release, Link) -> Option<()>,
) -> Option<()> {
    let mut visit_group = |group: &Group| {
        let first = group.first as usize;
        let end = first + group.count as usize;
        for option in &unsafe { read_slice(archive.options, archive.option_count) }[first..end] {
            let first = unsafe { orbit_catalog_option_by_id(archive, option.id.as_ptr()) };
            if !ptr::eq(first, option) {
                continue;
            }
            let (release, link) = option_release(archive, option)?;
            *count += 1;
            if *count > MAX_GAME_LINKS {
                return None;
            }
            visit(option, group, release, link)?;
        }
        Some(())
    };
    if let Some(addon) = addon {
        return visit_group(addon);
    }
    for (p, &start) in game.ordinaries.iter().enumerate() {
        if p != 0 && p != platform as usize {
            continue;
        }
        let mut next = start;
        while next != NONE {
            let group = group_at(archive, next);
            visit_group(group)?;
            next = group.next;
        }
    }
    Some(())
}

fn host(release: &Release) -> [c_char; 254] {
    let mut host = [0; 254];
    unsafe { remote_link_host(release, host.as_mut_ptr(), host.len()) };
    host
}

fn write_identity(entry: Node, release: &Release) -> Option<()> {
    for (key, value) in [
        (c"id", release.id()),
        (c"gameId", text(&release.game_id)),
        (c"title", text(&release.title)),
        (c"platform", text(&release.platform)),
        (c"titleId", text(&release.title_id)),
    ] {
        entry.add_text(key, value)?;
    }
    Some(())
}

fn browse_entry(
    archive: &Archive,
    game: &Game,
    group: Option<&Group>,
    platform: u32,
    release: &Release,
) -> Option<Owned> {
    let row = Owned::object()?;
    let entry = row.node();
    write_identity(entry, release)?;
    entry.add_text(c"format", c"Unknown")?;
    entry.add_text(c"sourceId", c"remote")?;
    entry.add_flag(c"catalogueOnly", true)?;
    game_view(entry, game, group, false)?;
    if group.is_some() {
        for (key, value) in [
            (c"addonId", text(&release.addon_id)),
            (c"baseGameId", text(&release.base_game_id)),
            (c"baseGameTitle", text(&release.base_title)),
            (c"addonType", text(&release.addon_type)),
        ] {
            entry.add_text(key, value)?;
        }
    }

    let mut count = 0;
    let mut facets = BrowseFacets::default();
    visit_options(
        archive,
        game,
        group,
        platform,
        &mut count,
        |_, _, release, link| {
            facets.add(&release, text(&host(&release)), link.size);
            Some(())
        },
    )?;
    facets.write(entry)?;
    entry.add_number(c"downloadCount", count as f64)?;
    if group.is_none() {
        let indexes = Node(game.metadata)
            .member(c"packageIndexes")
            .children()
            .filter(|index| platform == 0 || index.text(c"platform") == platform_name(platform))
            .count();
        entry.add_number(c"pspkgIndexCount", indexes as f64)?;
    }
    if facets.min_size != 0 {
        entry.add_number(c"sizeEstimateBytes", facets.min_size as f64)?;
    }
    Some(row)
}

pub(super) unsafe fn add_anchor(
    archive: *mut Archive,
    game: *const Game,
    group: *const Group,
    platform: u32,
) -> bool {
    let archive = unsafe { &mut *archive };
    let (game_ref, group_ref) = unsafe { (&*game, group.as_ref()) };
    let mut release = base_release(game_ref, group_ref, platform);
    let id = anchor_identity(
        release.addon_id[0] != 0,
        text(&release.platform),
        text(&release.game_id),
    );
    set(&mut release.id, &id[..id.len() - 1]);
    let game_index = unsafe { game.offset_from(archive.games) } as u32;
    let group_index = if group.is_null() {
        NONE
    } else {
        unsafe { group.offset_from(archive.groups) as u32 }
    };
    unsafe {
        archive.anchors.add(archive.anchor_count).write(Anchor {
            id: release.id,
            game: game_index,
            group: group_index,
            platform,
        });
    }
    archive.anchor_count += 1;

    let Some(row) = browse_entry(archive, game_ref, group_ref, platform, &release) else {
        return false;
    };
    let line = unsafe { json::cJSON_PrintUnformatted(row.node().0) };
    if line.is_null() {
        return false;
    }
    let result = unsafe {
        orbit_catalog_browse_row(&mut archive.browse[usize::from(!group.is_null())], line)
    };
    unsafe { json::cJSON_free(line.cast()) };
    result
}

fn read_anchor<'a>(
    archive: &'a Archive,
    anchor: &Anchor,
) -> (Release, &'a Game, Option<&'a Group>) {
    let game = game_at(archive, anchor.game);
    let group = (anchor.group != NONE).then(|| group_at(archive, anchor.group));
    let mut release = base_release(game, group, anchor.platform);
    release.id = anchor.id;
    release.source[0] = 0; // Browse anchors are never download identities.
    (release, game, group)
}

fn anchor_page_row(archive: &Archive, anchor: &Anchor) -> Option<Owned> {
    let (release, game, group) = read_anchor(archive, anchor);
    let row = Owned::object()?;
    write_identity(row.node(), &release)?;
    game_view(row.node(), game, group, true)?;
    Some(row)
}

pub(super) unsafe fn page_row(archive: *const Archive, anchor: *const Anchor) -> *mut Json {
    anchor_page_row(unsafe { &*archive }, unsafe { &*anchor })
        .map_or(ptr::null_mut(), Owned::into_raw)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_archive_find_locked(id: *const c_char, release: *mut Release) -> bool {
    let Some(archive) = (unsafe { orbit_catalog_active_locked().as_ref() }) else {
        return false;
    };
    if id.is_null() || release.is_null() {
        return false;
    }
    let id = unsafe { CStr::from_ptr(id) };
    let id_bytes = id.to_bytes();
    let id = id.as_ptr();
    let selected = if id_bytes.len() == 23 && id_bytes.starts_with(b"pc-") {
        unsafe { orbit_catalog_anchor_by_id(archive, id).as_ref() }
            .map(|anchor| read_anchor(archive, anchor).0)
    } else if id_bytes.len() == 22 && id_bytes.starts_with(b"rs-pb-") {
        unsafe { orbit_catalog_option_by_id(archive, id).as_ref() }
            .and_then(|option| option_release(archive, option).map(|(release, _)| release))
    } else {
        None
    };
    // A file discovered on a PSPKG page wins over the catalogue's copy of the
    // same route: it carries the other hosts to fall back through.
    let selected = crate::backend::pspkg_sources::find(unsafe { CStr::from_ptr(id) }).or(selected);
    if let Some(selected) = selected {
        unsafe { release.write(selected) };
        true
    } else {
        false
    }
}

fn game_identity(release: &Release) -> &CStr {
    let base = text(&release.base_game_id);
    if base.is_empty() {
        text(&release.game_id)
    } else {
        base
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_pspkg_indices_locked(selected: *const Release) -> *const Json {
    let Some(release) = (unsafe { selected.as_ref() }) else {
        return ptr::null();
    };
    let archive = orbit_catalog_active_locked();
    let Some(game) =
        (unsafe { orbit_catalog_game_by_id(archive, game_identity(release).as_ptr()).as_ref() })
    else {
        return ptr::null();
    };
    Node(game.metadata).member(c"packageIndexes").0
}

fn selected_group<'a>(archive: &'a Archive, release: &Release) -> Option<&'a Group> {
    if release.addon_id[0] == 0 {
        return None;
    }
    let id = release.id().as_ptr();
    if let Some(anchor) = unsafe { orbit_catalog_anchor_by_id(archive, id).as_ref() }
        && anchor.group != NONE
    {
        return Some(group_at(archive, anchor.group));
    }
    unsafe { orbit_catalog_option_by_id(archive, id).as_ref() }
        .map(|option| group_at(archive, option.group))
}

fn listing(index: Node) -> Option<Owned> {
    let row = Owned::object()?;
    let id = [
        b"pspkg-".as_slice(),
        index.text(c"platform").to_bytes(),
        b"-",
        index.text(c"indexId").to_bytes(),
    ]
    .concat();
    let id = CString::new(&id[..id.len().min(63)]).expect("package index ID contains no NUL");
    row.node().add_text(c"id", &id)?;
    row.node()
        .add_text(c"title", index.text(c"catalogueTitle"))?;
    row.node().add_text(c"platform", index.text(c"platform"))?;
    row.node().add_flag(c"titleIdMatch", false)?;
    Some(row)
}

fn detail_view(detail: Node, archive: &Archive, selected: &Release, game: &Game) -> Option<()> {
    let platform = platform_index(text(&selected.platform));
    let group = selected_group(archive, selected);
    let choices = detail.member(c"releases");
    let pspkg = detail.member(c"pspkg");
    let mut count = choices.len();
    let meta = Node(game.metadata);
    let mut indexed = false;
    if group.is_none() {
        for index in meta.member(c"packageIndexes").children() {
            if platform == 0 || index.text(c"platform") == text(&selected.platform) {
                pspkg.push(listing(index)?)?;
                indexed = true;
            }
        }
    }
    unsafe { json::cJSON_DeleteItemFromObjectCaseSensitive(detail.0, c"pspkgIndexed".as_ptr()) };
    detail.add_flag(c"pspkgIndexed", indexed)?;
    if selected.addon_id[0] == 0 {
        game_detail_metadata(detail, meta)?;
        insights(detail, meta, true)?;
        art_route(detail, meta, c"textLogo", "text-logo")?;
    }
    // A file found again through PSPKG replaces the catalogue's copy of it:
    // the merged source carries every host it can fall back through.
    let discovered = if group.is_none() {
        crate::backend::pspkg_sources::for_game(game_identity(selected), platform_name(platform))
    } else {
        Vec::new()
    };
    visit_options(
        archive,
        game,
        group,
        platform,
        &mut count,
        |option, group, mut release, link| {
            let host = host(&release);
            if !unsafe { remote_link_listed_locked(&release) } {
                return Some(());
            }
            let host = text(&host);
            if !host.is_empty() && host.count_bytes() < release.remote_label.len() {
                set(&mut release.remote_label, host.to_bytes());
            }
            if discovered.iter().any(|found| found.release.id() == release.id()) {
                return Some(());
            }
            let choice =
                Owned::new(unsafe { catalog_remote_choice_locked(&release, ptr::null(), 0) })?;
            unsafe { catalog_wire::read_link(option.wire, choice.node().0) }?;
            if link.size != 0 && !link.estimate && release.display_size != 0 {
                choice.node().add_flag(c"sizeEstimateExact", true)?;
            }
            game_view(
                choice.node(),
                game_at(archive, group.game),
                Some(group),
                false,
            )?;
            choices.push(choice)
        },
    )?;
    // Files discovered on PSPKG pages, one source per file.
    {
        for found in discovered {
            let mut release = found.release;
            if !unsafe { remote_link_listed_locked(&release) } {
                continue;
            }
            let label = host(&release);
            let label = text(&label);
            if !label.is_empty() && label.count_bytes() < release.remote_label.len() {
                set(&mut release.remote_label, label.to_bytes());
            }
            let choice =
                Owned::new(unsafe { catalog_remote_choice_locked(&release, ptr::null(), 0) })?;
            game_view(choice.node(), game, None, false)?;
            // One source per file: the hosts it falls back through, in order.
            let providers = choice.node().array(c"providers")?;
            for provider in &found.providers {
                providers.push_text(provider)?;
            }
            let keywords = choice.node().array(c"keywords")?;
            for keyword in &found.keywords {
                keywords.push_text(keyword)?;
            }
            choices.push(choice)?;
        }
    }
    Some(())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_archive_detail_locked(
    detail: *mut Json,
    selected: *const Release,
) -> bool {
    let archive = orbit_catalog_active_locked();
    let (Some(archive), Some(selected)) = (unsafe { (archive.as_ref(), selected.as_ref()) }) else {
        return true;
    };
    if detail.is_null() {
        return true;
    }
    let Some(game) =
        (unsafe { orbit_catalog_game_by_id(archive, game_identity(selected).as_ptr()).as_ref() })
    else {
        return true;
    };
    detail_view(Node(detail), archive, selected, game).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_mentions_require_ascii_word_boundaries() {
        assert!(mentions_title(b"game [PPSA12345].pkg", b"PPSA12345"));
        assert!(!mentions_title(
            b"https://host/xPPSA12345/file.pkg",
            b"PPSA12345"
        ));
        assert!(!mentions_title(b"PPSA123456.zip", b"PPSA12345"));
    }

    #[test]
    fn browse_facets_merge_matching_tuples_and_keep_the_smallest_known_size() {
        let mut release = Release::empty();
        set(&mut release.format, b"PKG");
        set(&mut release.source, b"remote");
        let mut facets = BrowseFacets::default();
        for size in [0, 5_000_000_000, 10_000_000_000, 100_000_000_000] {
            facets.add(&release, c"example.org", size);
        }
        facets.add(&release, c"second.example.org", 50_000_000_000);
        assert_eq!(facets.formats.len(), 1);
        assert_eq!(facets.sources.len(), 1);
        assert_eq!(facets.hosts.len(), 2);
        assert_eq!(facets.tuples[0].1, 1 | 2 | 8);
        assert_eq!(facets.tuples[1].1, 4);
        assert_eq!(facets.min_size, 5_000_000_000);
    }

    #[test]
    fn artwork_identity_ignores_query_and_fragment() {
        assert!(same_art_path(
            b"https://host/icon.jpg?size=small",
            b"https://host/icon.jpg#large"
        ));
        assert!(!same_art_path(
            b"https://host/icon.jpg",
            b"https://host/banner.jpg"
        ));
    }
}
