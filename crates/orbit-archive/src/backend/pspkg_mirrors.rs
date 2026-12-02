//! Same-file checks and ordered, persistent routes for PSPKG choices.
use std::ffi::{CStr, CString};

use crate::pspkg::PspkgLink;

use super::{
    release::{Release, set, text},
    remote_catalog::pspkg_platform,
    remote_html::capture_url,
    remote_url::browser_provider,
};

const CAPACITY: usize = 2048;

// Route kind followed by a four-digit byte length and the complete URL.
pub(super) fn encode(route: (bool, &CStr), buffer: &mut Vec<u8>) -> bool {
    let (page, url) = route;
    if buffer.len() + url.count_bytes() + 5 >= CAPACITY {
        return false;
    }
    buffer.push(if page { b'P' } else { b'F' });
    buffer.extend_from_slice(format!("{:04}", url.count_bytes()).as_bytes());
    buffer.extend_from_slice(url.to_bytes());
    true
}

fn decode(remaining: &mut &[u8]) -> Option<(bool, CString)> {
    let (header, data) = remaining.split_at_checked(5)?;
    let page = match header[0] {
        b'P' => true,
        b'F' => false,
        _ => return None,
    };
    let size = std::str::from_utf8(&header[1..])
        .ok()?
        .parse::<usize>()
        .ok()?;
    let (url, tail) = data.split_at_checked(size)?;
    let address = CString::new(url).ok()?;
    let allowed = if page {
        page_fallback(url)
    } else {
        let mut locator = Release::empty();
        set(&mut locator.source, b"pspkg");
        browser_provider(url).is_empty() && capture_url(&locator, &address)
    };
    if !allowed {
        return None;
    }
    *remaining = tail;
    Some((page, address))
}

/// Whether a provider page can be an ordered fallback route.
pub(super) fn page_fallback(url: &[u8]) -> bool {
    url.len() < 256 && !matches!(browser_provider(url).to_bytes(), b"" | b"pspkg")
}

/// A provider page discovered on a PSPKG page and listed as a catalogue source.
/// Its fallbacks are the same file on other hosts (same PSPKG section, or the
/// same file name and size), so the size may still be the providers' estimate.
fn discovered(release: &Release) -> bool {
    text(&release.remote_catalog_id) == c"protobuf"
        && release.remote_choice[0] == 0
        && release.remote_provider_page[0] == 0
        && (release.size > 0 || release.display_size > 0)
}

pub(super) fn valid(release: &Release) -> bool {
    let encoded = text(&release.pspkg_mirrors);
    if encoded.is_empty() {
        return release.pspkg_mirrors[0] == 0;
    }
    let listed = pspkg_platform(text(&release.remote_catalog_id)).is_some()
        && release.remote_choice[0] != 0
        && release.size > 0
        && release.filename[0] != 0;
    if !release.remote_page || !(listed || discovered(release)) {
        return false;
    }
    let mut buffer = encoded.to_bytes();
    while !buffer.is_empty() {
        if decode(&mut buffer).is_none() {
            return false;
        }
    }
    true
}

fn mirror_key(release: &Release) -> Option<&str> {
    let key = if release.remote_choice[0] != 0 {
        text(&release.remote_choice).to_bytes().get(..14)?
    } else {
        // Discovered sources have no PSPKG choice; their catalogue ID is a hash.
        release.id().to_bytes().strip_prefix(b"rs-pb-")?.get(..14)?
    };
    std::str::from_utf8(key).ok()
}

fn mirror_number(release: &Release, id: &CStr) -> Option<usize> {
    let suffix = id.to_str().ok()?.strip_prefix("rs-p-")?;
    let (key, number) = suffix.split_once('-')?;
    if mirror_key(release)? != key {
        return None;
    }
    number.parse::<usize>().ok().filter(|number| *number != 0)
}

pub(super) fn routes<'a>(release: &'a Release, after: &CStr) -> impl Iterator<Item = Release> + 'a {
    let start = if after.is_empty() {
        0
    } else {
        mirror_number(release, after).unwrap_or(256)
    };
    let mut buffer = text(&release.pspkg_mirrors).to_bytes();
    let key = mirror_key(release);
    // A discovered source opens its provider page directly; a PSPKG listing keeps
    // its PSPKG page and names the provider page separately.
    let direct_page = discovered(release);
    let mut number = 0;
    std::iter::from_fn(move || {
        loop {
            let (page, address) = decode(&mut buffer)?;
            number += 1;
            if number <= start {
                continue;
            }
            let mut mirror = *release;
            set(
                &mut mirror.id,
                format!("rs-p-{}-{number:03}", key?).as_bytes(),
            );
            mirror.pspkg_mirrors[0] = 0;
            mirror.url[0] = 0;
            mirror.remote_provider_page[0] = 0;
            if page && direct_page {
                set(&mut mirror.browser_url, address.to_bytes());
            } else if page {
                set(&mut mirror.remote_provider_page, address.to_bytes());
            } else {
                set(&mut mirror.url, address.to_bytes());
            }
            // Browser authentication belongs to its current provider.
            mirror.viking_context = 0;
            mirror.viking_user = 0;
            mirror.viking_authenticated = false;
            return Some(mirror);
        }
    })
}

pub(super) fn route(release: &Release, id: &CStr) -> Option<Release> {
    let number = mirror_number(release, id)?;
    let selected = routes(release, c"").nth(number - 1)?;
    (selected.id() == id).then_some(selected)
}

pub(super) fn target(link: &PspkgLink) -> Option<(bool, &CStr)> {
    if link.option_id[0] == 0 || link.reason[0] != 0 || link.external_page {
        return None;
    }
    let provider = text(&link.provider);
    if !provider.is_empty() {
        return Some((true, provider));
    }
    (!link.intermediate).then(|| (false, text(&link.url)))
}

fn compatible(first: &PspkgLink, other: &PspkgLink) -> bool {
    [
        (&first.title_id[..], &other.title_id[..]),
        (&first.version, &other.version),
        (&first.region, &other.region),
        (&first.format, &other.format),
        (&first.content_kind, &other.content_kind),
    ]
    .into_iter()
    .all(|(left, right)| left[0] == 0 || right[0] == 0 || text(left) == text(right))
        && text(&first.archive_password) == text(&other.archive_password)
        && text(&first.compression) == text(&other.compression)
        && first.archive_requires_login == other.archive_requires_login
}

fn same_file(first: &PspkgLink, other: &PspkgLink) -> bool {
    first.size_exact
        && other.size_exact
        && first.size > 0
        && first.size == other.size
        && first.filename[0] != 0
        && text(&first.filename) == text(&other.filename)
}

pub(super) fn merge(links: &mut [PspkgLink]) {
    for first in 0..links.len() {
        let (originals, rest) = links.split_at_mut(first + 1);
        let original = &originals[first];
        let Some(primary) = target(original).filter(|_| original.mirror_of == 0) else {
            continue;
        };
        let mut routes = Vec::new();
        let mut seen = vec![primary.1.to_owned()];
        for link in rest {
            let Some(route) = target(link).filter(|_| link.mirror_of == 0) else {
                continue;
            };
            if !compatible(original, link) {
                continue;
            }
            let same_target = route == primary
                && (original.filename[0] == 0
                    || link.filename[0] == 0
                    || text(&original.filename) == text(&link.filename))
                && (!original.size_exact || !link.size_exact || original.size == link.size);
            if same_target
                || (same_file(original, link)
                    && (seen.iter().any(|url| url.as_c_str() == route.1)
                        || encode(route, &mut routes)))
            {
                if !seen.iter().any(|url| url.as_c_str() == route.1) {
                    seen.push(route.1.to_owned());
                }
                link.mirror_of = (first + 1) as u16;
            }
        }
    }
}

pub(super) fn attach(release: &mut Release, links: &[PspkgLink], index: usize) {
    let (Some(primary), Some(primary_target)) =
        (links.get(index), links.get(index).and_then(target))
    else {
        return;
    };
    let mut routes = Vec::new();
    let mut seen = vec![primary_target.1];
    for link in links
        .iter()
        .filter(|link| usize::from(link.mirror_of) == index + 1)
    {
        let Some(route) = target(link) else {
            continue;
        };
        if same_file(primary, link) && !seen.contains(&route.1) && encode(route, &mut routes) {
            seen.push(route.1);
        }
    }
    if !routes.is_empty() {
        set(&mut release.pspkg_mirrors, &routes);
        set(&mut release.filename, text(&primary.filename).to_bytes());
        release.size = primary.size;
    }
}
