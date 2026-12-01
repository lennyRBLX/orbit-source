//! PSPKG listing choices and verified field labels from bounded markup.
use std::{
    collections::HashSet,
    ffi::{CStr, CString, c_char},
    mem, ptr,
};

use crate::{
    image_format::ImageFormat,
    pspkg::{
        ContentKind, content_kind, link_ids, named_kind, page_identity, title_id_offset, version,
    },
};

use super::{
    http_response::Request,
    json::{self, Json},
    release::{Release, set, text},
    remote_capture::resolved_url,
    remote_file::{label_format, multipart_number, set_file_format},
    remote_html::{Choice, Html, Tag, capture_url, safe_name, word},
    remote_metadata::FileMetadata,
    remote_url::{browser_provider, external_page, filename},
    text::valid_text,
};

const CHOICES: usize = 256;

fn has_label(labels: &[u8], needle: &[u8]) -> bool {
    labels
        .split(|byte| matches!(byte, b'\t'..=b'\r' | b' '))
        .any(|label| label.eq_ignore_ascii_case(needle))
}

fn any_name(name: &[u8], options: &[&[u8]]) -> bool {
    options
        .iter()
        .any(|choice| name.eq_ignore_ascii_case(choice))
}

fn void_element(name: &[u8]) -> bool {
    any_name(
        name,
        &[
            b"area", b"base", b"br", b"col", b"embed", b"hr", b"img", b"input", b"link", b"meta",
            b"param", b"source", b"track", b"wbr",
        ],
    )
}

fn nearby_labels(parents: &[Tag<'_>]) -> (bool, ContentKind) {
    let (mut eligible, mut kind) = (false, ContentKind::Unknown);
    for parent in parents.iter().rev().take(3) {
        if parent.is(b"body") || parent.is(b"html") {
            break;
        }
        let label = parent.body::<1402>();
        let label = text(&label).to_bytes();
        if label.iter().filter(|&&byte| byte & 0xc0 != 0x80).count() > 350 {
            continue;
        }
        let local = named_kind(label);
        eligible |= local != ContentKind::Unknown || word(label, b"pkg") || word(label, b"fpkg");
        if kind == ContentKind::Unknown && local != ContentKind::Unknown {
            let anchors = parent.inner().map_or(0, |inner| {
                inner
                    .split(|&byte| byte == b'<')
                    .skip(1)
                    .filter(|tag| {
                        tag.first()
                            .is_some_and(|byte| byte.eq_ignore_ascii_case(&b'a'))
                            && tag
                                .get(1)
                                .is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'-')
                    })
                    .take(2)
                    .count()
            });
            if anchors == 1 {
                kind = local;
            }
        }
    }
    (eligible, kind)
}

struct Listing<'a> {
    page: &'a CStr,
    heading: Option<&'a CStr>,
    public: bool,
    edition: [c_char; 256],
    group: [c_char; 128],
    password: [c_char; 129],
    size: Choice,
    edition_container: usize,
    edition_depth: usize,
    group_depth: usize,
    body_depth: usize,
}

impl<'a> Listing<'a> {
    fn new(page: &'a CStr, heading: Option<&'a CStr>, public: bool) -> Self {
        let mut listing = Self {
            page,
            heading,
            public,
            edition: [0; 256],
            group: [0; 128],
            password: [0; 129],
            size: Choice::default(),
            edition_container: 0,
            edition_depth: 0,
            group_depth: 0,
            body_depth: 0,
        };
        listing.reset_edition();
        listing
    }

    fn reset_edition(&mut self) {
        set(&mut self.edition, self.heading.unwrap_or(c"").to_bytes());
        self.edition_depth = 0;
    }

    fn close(&mut self, depth: usize) {
        if depth < self.edition_depth {
            self.reset_edition();
        }
        if depth < self.group_depth {
            self.group[0] = 0;
            self.group_depth = 0;
        }
        if depth < self.body_depth {
            self.body_depth = 0;
        }
        if depth < self.edition_container {
            self.edition_container = 0;
            self.size = Choice::default();
            self.password[0] = 0;
        }
    }

    fn track(&mut self, tag: &Tag<'_>, depth: usize) -> bool {
        let classes = tag.attribute::<128>(c"class");
        let classes = text(&classes).to_bytes();
        if has_label(classes, b"dpx-edition") {
            self.edition_container = depth;
        }
        if has_label(classes, b"dpx-edition-body") {
            self.body_depth = depth;
        }
        let scoped = self.heading.is_some() || self.edition_container != 0;
        let group = has_label(classes, b"dpx-group-label");
        if scoped && has_label(classes, b"dpx-meta-size") {
            let mut candidates = FileMetadata::EMPTY;
            self.size.offer(
                &mut candidates,
                text(&tag.body::<128>()).to_bytes(),
                3,
                false,
                false,
            );
        } else if scoped && has_label(classes, b"dpx-password") {
            self.password = tag.plain::<129>();
            if !valid_text(text(&self.password).to_bytes()) {
                self.password[0] = 0;
            }
        } else if group {
            self.group = tag.body();
            self.group_depth = depth.saturating_sub(1);
        }
        if !group
            && (has_label(classes, b"dpx-edition-title")
                || any_name(tag.name(), &[b"h2", b"h3", b"h4"]))
        {
            self.edition = tag.body();
            self.group[0] = 0;
            self.edition_depth = if self.edition_container != 0 {
                self.edition_container
            } else {
                depth.saturating_sub(1)
            };
            return true;
        }
        false
    }

    fn candidate(&self, tag: &Tag<'_>, parents: &[Tag<'_>]) -> Option<Candidate> {
        let raw = tag.attribute::<2048>(c"href");
        let raw = text(&raw);
        if raw.is_empty() {
            return None;
        }
        let classes = tag.attribute::<128>(c"class");
        let scoped = self.body_depth != 0
            || (self.heading.is_some() && has_label(text(&classes).to_bytes(), b"dpx-dl-btn"));
        let url = resolved_url(self.page, raw, 2048).or_else(|| {
            (scoped && raw.to_bytes().contains(&b'#') && external_page(raw.to_bytes()))
                .then(|| raw.to_owned())
        })?;
        let directory = self
            .page
            .to_bytes()
            .iter()
            .rposition(|&byte| byte == b'/')
            .map(|pos| &self.page.to_bytes()[..=pos]);
        let intermediate = directory
            .and_then(|directory| url.to_bytes().strip_prefix(directory))
            .is_some_and(|route| route.starts_with(b"download.php?"));
        if intermediate && self.public {
            let page = self.page.to_str().ok()?;
            let identity = page_identity(page)?;
            if self.body_depth == 0
                || link_ids(
                    url.to_str().ok()?,
                    page,
                    identity.platform,
                    identity.game_id,
                )
                .is_none()
            {
                return None;
            }
        }
        let label = tag.body::<128>();
        let mut nearby = ContentKind::Unknown;
        let mut external = false;
        if !intermediate {
            let mut locator = Release::empty();
            set(&mut locator.source, b"pspkg");
            if !capture_url(&locator, &url) {
                if !scoped || !external_page(url.to_bytes()) {
                    return None;
                }
                external = true;
            }
            let (context, kind) = nearby_labels(parents);
            nearby = kind;
            let edition = text(&self.edition).to_bytes();
            let label_text = text(&label).to_bytes();
            if self.heading.is_none()
                && self.body_depth == 0
                && self.group[0] == 0
                && !context
                && named_kind(edition) == ContentKind::Unknown
                && !word(edition, b"pkg")
                && named_kind(label_text) == ContentKind::Unknown
                && !word(label_text, b"pkg")
                && !word(label_text, b"fpkg")
            {
                return None;
            }
        }
        let provider = browser_provider(url.to_bytes());
        let mut name = tag.attribute::<160>(c"download");
        if name[0] == 0 {
            name = tag.attribute(c"data-filename");
        }
        if name[0] == 0
            && provider.is_empty()
            && !intermediate
            && let Some(found) = filename(&url, name.len())
        {
            set(&mut name, &found);
        }
        let mut file = Release::empty();
        if !safe_name(text(&name))
            || set_file_format(&mut file, text(&name), true, None, true).is_err()
        {
            name[0] = 0;
        }
        Some(Candidate {
            url,
            provider,
            label,
            name,
            file_format: file.format,
            intermediate,
            external,
            nearby,
        })
    }
}

struct Candidate {
    url: CString,
    provider: &'static CStr,
    label: [c_char; 128],
    name: [c_char; 160],
    file_format: [c_char; 12],
    intermediate: bool,
    external: bool,
    nearby: ContentKind,
}

struct Evidence {
    kind: &'static CStr,
    filter: &'static CStr,
    part: Option<f64>,
}

impl Candidate {
    fn evidence(&self, listing: &Listing<'_>) -> Evidence {
        let group = text(&listing.group).to_bytes();
        let scope = if group.is_empty() && self.nearby == ContentKind::AddOn {
            b"addon"
        } else {
            group
        };
        let edition = text(&listing.edition).to_bytes();
        let label = text(&self.label).to_bytes();
        let name = text(&self.name).to_bytes();
        let kind = match content_kind(label, name, scope, edition) {
            ContentKind::Unknown => self.nearby,
            kind => kind,
        };
        let kind = if kind == ContentKind::Unknown {
            c"unknown"
        } else {
            kind.name()
        };
        let part = [label, name, edition].into_iter().find_map(|value| {
            multipart_number(value).map(|start| {
                value[start..]
                    .iter()
                    .take_while(|byte| byte.is_ascii_digit())
                    .fold(0i64, |value, byte| {
                        value
                            .saturating_mul(10)
                            .saturating_add(i64::from(byte - b'0'))
                    }) as f64
            })
        });
        let mentioned = |wording| word(edition, wording) || word(label, wording);
        let filter = if mentioned(b"zstd") || mentioned(b"lz4") {
            c"unsupported-format"
        } else if part.is_some() || mentioned(b"multipart") {
            c"multipart"
        } else {
            c""
        };
        Evidence { kind, filter, part }
    }

    fn json(&self, listing: &Listing<'_>, evidence: &Evidence) -> Request {
        let node = Request(unsafe { json::cJSON_CreateObject() });
        let edition = text(&listing.edition);
        let group = text(&listing.group);
        let label = text(&self.label);
        let filename = text(&self.name);
        let format = text(&self.file_format);
        let display = if ImageFormat::from_name(format.to_bytes()).is_some() {
            format
        } else {
            let edition_format = label_format(edition.to_bytes());
            let group_format = label_format(group.to_bytes());
            [edition_format, group_format]
                .into_iter()
                .find(|value| !value.is_empty() && *value != c"Game folder")
                .unwrap_or_else(|| label_format(label.to_bytes()))
        };
        let mentioned =
            |wording| word(edition.to_bytes(), wording) || word(label.to_bytes(), wording);
        let mut choice = listing.size;
        let mut sizes = FileMetadata::EMPTY;
        choice.offer(&mut sizes, edition.to_bytes(), 2, false, false);
        choice.offer(&mut sizes, label.to_bytes(), 2, false, false);
        unsafe {
            for (key, value) in [
                (c"url", self.url.as_c_str()),
                (c"name", self.provider),
                (c"label", label),
                (c"contentKind", evidence.kind),
                (c"filterReason", evidence.filter),
            ] {
                json::add_text(node.0, key, value);
            }
            for (key, value) in [
                (c"edition", edition),
                (c"group", group),
                (c"archivePassword", text(&listing.password)),
                (c"filename", filename),
            ] {
                if !value.is_empty() {
                    json::add_text(node.0, key, value);
                }
            }
            if !display.is_empty() && display != c"Game folder" {
                json::add_text(node.0, c"format", display);
            }
            if let Some(compression) = [c"ZSTD", c"LZ4", c"RAR", c"ZIP", c"7z"]
                .into_iter()
                .find(|key| mentioned(key.to_bytes()))
            {
                json::add_text(node.0, c"compression", compression);
            }
            if let Some(region) = [c"EUR", c"USA", c"JPN", c"ASIA", c"WORLD"]
                .into_iter()
                .find(|key| word(edition.to_bytes(), key.to_bytes()))
            {
                json::add_text(node.0, c"region", region);
            }
            if let Some(version) = version(edition.to_bytes(), filename.to_bytes(), false, 32)
                .and_then(|version| CString::new(version).ok())
            {
                json::add_text(node.0, c"version", &version);
            }
            if let Some(part) = evidence.part {
                json::cJSON_AddNumberToObject(node.0, c"part".as_ptr(), part);
            }
            if self.intermediate {
                json::cJSON_AddTrueToObject(node.0, c"intermediate".as_ptr());
            }
            if self.external {
                json::cJSON_AddTrueToObject(node.0, c"externalPage".as_ptr());
            }
            json::cJSON_AddBoolToObject(
                node.0,
                c"metadataEligible".as_ptr(),
                (evidence.filter.is_empty() && !self.intermediate && !self.external).into(),
            );
            if choice.size != 0 && !choice.ambiguous {
                json::cJSON_AddNumberToObject(
                    node.0,
                    c"sizeEstimateBytes".as_ptr(),
                    choice.size as f64,
                );
            }
            if let Some(offset) = title_id_offset(edition.to_bytes()) {
                let id = CString::new(&edition.to_bytes()[offset..offset + 9])
                    .expect("validated title ID");
                json::add_text(node.0, c"titleId", &id);
            }
        }
        node
    }
}

fn links(html: &CStr, page: &CStr, heading: Option<&CStr>, public: bool) -> *mut Json {
    let array = unsafe { json::cJSON_CreateArray() };
    if array.is_null() {
        return array;
    }
    let html = Html(html);
    let mut listing = Listing::new(page, heading, public);
    let mut parents: Vec<Tag<'_>> = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor = 0;
    while seen.len() < CHOICES {
        let Some(tag) = html.next(&mut cursor) else {
            break;
        };
        if let Some(closing) = tag.closing() {
            if let Some(depth) = parents.iter().rposition(|parent| parent.is(closing)) {
                parents.truncate(depth);
            }
            listing.close(parents.len());
            continue;
        }
        let anchor = tag.is(b"a");
        if !anchor && !tag.name().is_empty() && !tag.self_closed() && !void_element(tag.name()) {
            if parents.len() == 64 {
                break;
            }
            parents.push(tag);
        }
        if listing.track(&tag, parents.len()) || !anchor {
            continue;
        }
        let Some(link) = listing.candidate(&tag, &parents) else {
            continue;
        };
        let evidence = link.evidence(&listing);
        let key = (
            link.url.clone(),
            text(&listing.edition).to_owned(),
            evidence.kind,
            evidence.filter,
        );
        if !seen.insert(key) {
            continue;
        }
        let node = link.json(&listing, &evidence);
        if unsafe { json::cJSON_AddItemToArray(array, node.0) } != 0 {
            mem::forget(node);
        }
    }
    array
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_pspkg_links(
    html: *const c_char,
    page: *const c_char,
) -> *mut Json {
    unsafe { links(CStr::from_ptr(html), CStr::from_ptr(page), None, true) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_pspkg_session_links(
    html: *const c_char,
    page: *const c_char,
    heading: *const c_char,
) -> *mut Json {
    let heading = (!heading.is_null()).then(|| unsafe { CStr::from_ptr(heading) });
    unsafe { links(CStr::from_ptr(html), CStr::from_ptr(page), heading, false) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_remote_pspkg_field_labels(html: *const c_char) -> *mut Json {
    let output = unsafe { json::cJSON_CreateObject() };
    if output.is_null() {
        return ptr::null_mut();
    }
    let page = Html(unsafe { CStr::from_ptr(html) });
    let mut cursor = 0;
    let mut edition = [0; 128];
    let mut count = 0;
    while count < CHOICES {
        let Some(tag) = page.next(&mut cursor) else {
            break;
        };
        let classes = tag.attribute::<96>(c"class");
        let classes = text(&classes).to_bytes();
        if has_label(classes, b"dpx-edition-title") {
            edition = tag.body();
        } else if has_label(classes, b"dpx-gate") {
            let id = tag.attribute::<32>(c"data-field-id");
            let id = text(&id);
            if !id.is_empty()
                && id.to_bytes().iter().all(u8::is_ascii_digit)
                && unsafe { json::cJSON_GetObjectItemCaseSensitive(output, id.as_ptr()) }.is_null()
            {
                unsafe { json::add_text(output, id, text(&edition)) };
                count += 1;
            }
        }
    }
    output
}
