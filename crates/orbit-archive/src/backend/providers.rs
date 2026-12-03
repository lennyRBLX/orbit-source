//! Provider-specific page and download admission. Keep generated URLs bound to
//! the selected filename, and defer response identity checks to the transfer.
use std::ffi::{CStr, c_char};

use crate::{
    image_format::ImageFormat,
    title_id::{Platform, filename_matches},
};

use super::{
    extract::copy_text,
    links::link_url_allowed,
    provider_network::{provider_transfer_url_allowed, public_url},
    release::{Release, set, text},
    remote_saved::same_file_name,
    remote_url::{browser_provider, filename as url_filename, percent_decode},
};

const ARCHIVE_PATH: &[u8] = b"https://archive.org/download/";
const NETWORK_CHECK: &CStr = c"https://raw.githubusercontent.com/DaveGamble/cJSON/v1.7.19/LICENSE";
const LOOPBACK: &[u8] = b"http://127.0.0.1:";

unsafe extern "C" {
    fn orbit_backend_test_mode() -> bool;
}

fn browser_source(source: &[u8]) -> bool {
    matches!(
        source,
        b"vikingfile" | b"akirabox" | b"datanodes" | b"1fichier" | b"pspkg"
    ) || hosted_source(source)
}

/// Providers whose page needs the console browser (a countdown, a captcha or
/// a script-driven Download button). Their file routes are matched by host in
/// `hosted_route`.
fn hosted_source(source: &[u8]) -> bool {
    matches!(
        source,
        b"datavaults" | b"filekeeper" | b"rootz" | b"sharer" | b"gofile"
    )
}

/// Connections per download each provider is documented or reported to
/// accept. More than this risks refused ranges, throttling or IP bans.
/// - TorBox: its help centre recommends 4 or fewer for download managers.
/// - AkiraBox: recommends Hyper Download Manager, 8 connections per file free.
/// - 1fichier and Rapidgator: free downloads take a single connection.
/// - The rest publish no figure; 4 matches the downloaders used with them.
const PROVIDER_CONNECTIONS: &[(&[u8], &[&[u8]], u32)] = &[
    (b"vikingfile", &[b"vikingfile.com", b"vik1ngfile.site", b"vik1ngf1le.online"], 4),
    (b"akirabox", &[b"akirabox.com", b"akirabox.to"], 8),
    (b"filekeeper", &[b"filekeeper.net"], 4),
    (b"datanodes", &[b"datanodes.to", b"datanodes.co"], 4),
    (b"datavaults", &[b"datavaults.co"], 4),
    (b"1fichier", &[b"1fichier.com", b"alterupload.com", b"cjoint.net", b"desfichiers.com", b"dfichiers.com", b"megadl.fr", b"mesfichiers.org", b"piecejointe.net", b"pjointe.com", b"tenvoi.com", b"dl4free.com"], 1),
    (b"rapidgator", &[b"rapidgator.net", b"rg.to"], 1),
    (b"gofile", &[b"gofile.io"], 4),
    (b"mediafire", &[b"mediafire.com"], 4),
    (b"buzzheavier", &[b"buzzheavier.com", b"ffdl.cybar.to"], 4),
    (b"rootz", &[b"rootz.so"], 4),
    (b"archive", &[b"archive.org"], 4),
];
const TORBOX_CONNECTIONS: u32 = 4;
/// Direct links, PSPKG file mirrors and other servers without a known limit.
pub(super) const DEFAULT_CONNECTIONS: u32 = 8;

fn url_host(url: &[u8]) -> &[u8] {
    let rest = url
        .strip_prefix(b"https://")
        .or_else(|| url.strip_prefix(b"http://"))
        .unwrap_or_default();
    let end = rest
        .iter()
        .position(|&byte| matches!(byte, b'/' | b'?' | b':' | b'#'))
        .unwrap_or(rest.len());
    &rest[..end]
}

fn host_matches(host: &[u8], domain: &[u8]) -> bool {
    host.eq_ignore_ascii_case(domain)
        || (host.len() > domain.len()
            && host[host.len() - domain.len() - 1] == b'.'
            && suffix(host, domain))
}

/// Connections per download for `release`: its provider's limit, or TorBox's.
pub(super) fn recommended_connections(release: &Release, torbox: bool) -> u32 {
    if torbox {
        return TORBOX_CONNECTIONS;
    }
    let source = text(&release.source).to_bytes();
    if let Some((_, _, count)) = PROVIDER_CONNECTIONS.iter().find(|(name, _, _)| *name == source) {
        return *count;
    }
    // Catalogue and PSPKG listings name the provider by their page or file URL.
    for url in [
        &release.remote_provider_page[..],
        &release.browser_url[..],
        &release.url[..],
    ] {
        let host = url_host(text(url).to_bytes());
        if host.is_empty() {
            continue;
        }
        if let Some((_, _, count)) = PROVIDER_CONNECTIONS
            .iter()
            .find(|(_, hosts, _)| hosts.iter().any(|domain| host_matches(host, domain)))
        {
            return *count;
        }
    }
    DEFAULT_CONNECTIONS
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn provider_connections(release: *const Release, torbox: bool) -> u32 {
    unsafe { release.as_ref() }.map_or(DEFAULT_CONNECTIONS, |release| {
        recommended_connections(release, torbox)
    })
}

fn alnum(input: &[u8]) -> bool {
    input.iter().all(u8::is_ascii_alphanumeric)
}

fn suffix(input: &[u8], suffix: &[u8]) -> bool {
    input.len() > suffix.len() && input[input.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

fn starts_nocase(input: &[u8], prefix: &[u8]) -> bool {
    input
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn split_byte(bytes: &[u8], byte: u8) -> Option<(&[u8], &[u8])> {
    let index = bytes.iter().position(|&value| value == byte)?;
    Some((&bytes[..index], &bytes[index + 1..]))
}

fn https_parts(url: &[u8]) -> Option<(&[u8], &[u8])> {
    let address = url.strip_prefix(b"https://")?;
    let slash = address.iter().position(|&byte| byte == b'/')?;
    Some(address.split_at(slash))
}

fn archive_extension(compression: &[u8]) -> Option<&'static [u8]> {
    match compression {
        b"zip" => Some(b".zip"),
        b"7z" => Some(b".7z"),
        b"rar" => Some(b".rar"),
        _ => None,
    }
}

fn browser_format(release: &Release, name: &[u8]) -> bool {
    let format = text(&release.format).to_bytes();
    let compression = text(&release.compression).to_bytes();
    if release.archive_unverified
        && (format != b"Unknown" || release.extracted_size != 0 || compression.is_empty())
    {
        return false;
    }

    let unpacked = if matches!(format, b"FPKG" | b"PKG") {
        Some(b".pkg".as_slice())
    } else {
        ImageFormat::from_name(format).map(|format| format.suffix().to_bytes())
    };
    if unpacked.is_none()
        && !release.archive_unverified
        && (format != b"Game folder"
            || compression.is_empty()
            || !text(&release.title_id).to_bytes().starts_with(b"PPSA"))
    {
        return false;
    }

    if compression.is_empty() {
        return unpacked.is_some_and(|extension| suffix(name, extension));
    }
    if release.extracted_size <= 0 && !release.archive_unverified {
        return false;
    }
    archive_extension(compression).is_some_and(|extension| {
        // The RAR decoder follows metadata even when the published suffix is .7z.
        suffix(name, extension) || (compression == b"rar" && suffix(name, b".7z"))
    })
}

fn flat_filename(name: &[u8]) -> bool {
    !name.is_empty()
        && !name.iter().any(|&byte| matches!(byte, b'/' | b'\\'))
        && !name.windows(2).any(|part| part == b"..")
}

fn browser_file(release: &Release) -> bool {
    let title = text(&release.title_id).to_bytes();
    let name = text(&release.filename).to_bytes();
    let pspkg = release.remote_page
        && matches!(
            (text(&release.remote_catalog_id).to_bytes(), title.get(..2)),
            (b"pspkg-ps5", Some(b"P5")) | (b"pspkg-ps4", Some(b"P4"))
        )
        && title.len() == 14
        && title[2..]
            .iter()
            .all(|&b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let normal_id = Platform::from_title_id(title).is_some();

    browser_source(text(&release.source).to_bytes())
        && (pspkg || normal_id)
        && flat_filename(name)
        && name.iter().all(|&byte| byte >= 32 && byte != 127)
        && (release.remote_page || browser_format(release, name))
        && (pspkg || filename_matches(name, title))
}

fn browser_page(source: &[u8], address: &[u8]) -> bool {
    match source {
        b"1fichier" => address
            .strip_prefix(b"https://1fichier.com/?")
            .is_some_and(|token| token.len() == 20 && alnum(token)),
        b"vikingfile" => [
            b"https://vik1ngfile.site/f/".as_slice(),
            b"https://vikingfile.com/f/",
            b"https://vik1ngf1le.online/f/",
            b"https://v1kingf1le.online/f/",
        ]
        .iter()
        .find_map(|prefix| address.strip_prefix(*prefix))
        .is_some_and(|token| token.len() == 10 && alnum(token)),
        b"datanodes" => {
            address.starts_with(b"https://") && browser_provider(address) == c"datanodes"
        }
        source if hosted_source(source) => {
            address.starts_with(b"https://") && browser_provider(address).to_bytes() == source
        }
        _ => [b"https://akirabox.com/".as_slice(), b"https://akirabox.to/"]
            .iter()
            .find_map(|prefix| address.strip_prefix(*prefix))
            .and_then(|path| path.strip_suffix(b"/file"))
            .is_some_and(|token| token.len() == 12 && alnum(token)),
    }
}

fn printable_url(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|byte| (33..127).contains(byte) && *byte != b'\\')
}

fn decoded_segment(segment: &[u8]) -> bool {
    percent_decode(segment, true, 2048).is_some_and(|decoded| {
        !matches!(decoded.as_slice(), b"" | b"." | b"..")
            && !decoded.iter().any(|&byte| matches!(byte, b'/' | b'\\'))
    })
}

fn decoded_name(name: &[u8], form: bool, cap: usize) -> Option<Vec<u8>> {
    if form && name.contains(&b'+') {
        let form = name
            .iter()
            .map(|&b| if b == b'+' { b' ' } else { b })
            .collect::<Vec<_>>();
        percent_decode(&form, true, cap)
    } else {
        percent_decode(name, true, cap)
    }
}

fn fichier_route(host: &[u8], path: &[u8]) -> bool {
    host.strip_prefix(b"a-")
        .and_then(|host| host.strip_suffix(b".1fichier.com"))
        .is_some_and(|label| {
            !label.is_empty()
                && label
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        })
        && (10..=256).contains(&(path.len() - 1))
        && alnum(&path[1..])
}

fn generated_route(source: &[u8], url: &[u8], expected_name: &[u8]) -> bool {
    let Some((host, path)) = https_parts(url) else {
        return false;
    };
    if host.len() > 253 || url.contains(&b'#') {
        return false;
    }
    if source == b"1fichier" {
        return fichier_route(host, path);
    }
    if hosted_source(source) {
        return hosted_route(source, host, path, url, expected_name);
    }

    let akira = source == b"akirabox";
    if akira
        && !expected_name.is_empty()
        && akira_mirror_route(url, host, path, b"", expected_name, 2048)
    {
        return true;
    }
    let gateway = source == b"datanodes" && host == b"tunnel5.dlproxy.uk";
    let allowed = if akira {
        matches!(host, b"akirabox.com" | b"akirabox.to") && path.starts_with(b"/download/")
    } else {
        source == b"datanodes"
            && (gateway || host == b"datanodes.to" || host.ends_with(b".datanodes.to"))
    };
    if !allowed
        || !host
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        || !printable_url(url)
    {
        return false;
    }

    let (body, query) = split_byte(&path[1..], b'?').unwrap_or((&path[1..], b""));
    if !body.split(|&b| b == b'/').all(decoded_segment) {
        return false;
    }
    let Some(last) = body.iter().rposition(|&b| b == b'/') else {
        return false;
    };
    let name = &body[last + 1..];
    if gateway {
        return last == 8
            && (32..=1024).contains(&name.len())
            && query
                .strip_prefix(b"sig=")
                .is_some_and(|token| !token.is_empty() && !token.contains(&b'&'));
    }
    decoded_name(name, akira, 2048).is_some_and(|name| same_file_name(expected_name, &name))
}

/// `host` is `domain` itself or one of its subdomains, with an optional port.
fn domain_host<'a>(host: &'a [u8], domain: &[u8]) -> Option<&'a [u8]> {
    let name = match split_byte(host, b':') {
        Some((name, port)) => {
            (!port.is_empty() && port.len() <= 5 && port.iter().all(u8::is_ascii_digit))
                .then_some(name)?
        }
        None => host,
    };
    if !name
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
    {
        return None;
    }
    if name == domain {
        return Some(b"");
    }
    let label = name.strip_suffix(domain)?.strip_suffix(b".")?;
    (!label.is_empty() && !label.starts_with(b".") && !label.ends_with(b"-")).then_some(label)
}

fn route_name(path: &[u8], cap: usize) -> Option<Vec<u8>> {
    let body = split_byte(path, b'?').map_or(path, |(body, _)| body);
    let leaf = &body[body.iter().rposition(|&b| b == b'/')? + 1..];
    (!leaf.is_empty())
        .then(|| percent_decode(leaf, true, cap))
        .flatten()
        .filter(|name| !name.is_empty())
}

/// File routes of the browser-handoff providers. Each route stays on the
/// provider's own file servers. Pages are refused earlier in `capture_url`.
fn hosted_route(source: &[u8], host: &[u8], path: &[u8], url: &[u8], expected: &[u8]) -> bool {
    let body = split_byte(path, b'?').map_or(path, |(body, _)| body);
    if !printable_url(url)
        || body.len() < 2
        || !body[1..].split(|&b| b == b'/').all(decoded_segment)
    {
        return false;
    }
    let named = || route_name(path, 2048).is_some_and(|name| same_file_name(expected, &name));
    match source {
        // XFileSharing hands out /d/<hash>/<name> style routes on its file
        // servers. The bare domain only serves pages, the account and the
        // two-segment /<code>/<name> page, so it needs a deeper route.
        b"datavaults" | b"filekeeper" => {
            let domain: &[u8] = if source == b"datavaults" {
                b"datavaults.co"
            } else {
                b"filekeeper.net"
            };
            let Some(label) = domain_host(host, domain) else {
                return false;
            };
            let deep = body[1..].split(|&b| b == b'/').count() >= 3;
            (if label.is_empty() {
                deep && !host.contains(&b':')
            } else {
                label != b"www"
            }) && named()
        }
        b"gofile" => {
            domain_host(host, b"gofile.io")
                .is_some_and(|label| !matches!(label, b"" | b"www" | b"api"))
                && body.starts_with(b"/download/")
                && named()
        }
        // Sharer's Download button asks its grant API for a short-lived
        // link on dl.sharer.sh. The link does not carry the file name, so
        // the transfer verifies the response identity.
        b"sharer" => host == b"dl.sharer.sh" && body.len() > 8,
        b"rootz" => {
            matches!(host, b"rootz.so" | b"www.rootz.so")
                && body
                    .strip_prefix(b"/api/files/proxy-download/")
                    .is_some_and(|id| {
                        (4..=64).contains(&id.len())
                            && id
                                .iter()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    })
        }
        _ => false,
    }
}

fn archive_storage(url: &[u8], name: &[u8]) -> bool {
    let Some((host, path)) = https_parts(url) else {
        return false;
    };
    let Some(server) = host.strip_prefix(b"ia").and_then(|host| {
        host.strip_suffix(b".us.archive.org")
            .or_else(|| host.strip_suffix(b".ca.archive.org"))
    }) else {
        return false;
    };
    if server.len() != 6
        || !server.iter().all(u8::is_ascii_digit)
        || !flat_filename(name)
        || !printable_url(path)
        || path.iter().any(|b| matches!(b, b'?' | b'#'))
    {
        return false;
    }
    let Some((volume, item_path)) = split_byte(&path[1..], b'/') else {
        return false;
    };
    let Some((item, encoded)) = item_path
        .strip_prefix(b"items/")
        .and_then(|path| split_byte(path, b'/'))
    else {
        return false;
    };
    (1..=4).contains(&volume.len())
        && volume.iter().all(u8::is_ascii_digit)
        && item.first().is_some_and(u8::is_ascii_alphanumeric)
        && item.len() <= 255
        && item
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(b))
        && !item.windows(2).any(|part| part == b"..")
        && !encoded.is_empty()
        && !encoded.contains(&b'/')
        && percent_decode(encoded, true, 2048).is_some_and(|value| value == name)
}

pub(super) fn viking_host(host: &[u8]) -> bool {
    host.strip_suffix(b".vikingfile.com").is_some_and(|label| {
        (2..=4).contains(&label.len())
            && label
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

fn viking_signature(query: &[u8]) -> bool {
    let Some((token, tail)) = query
        .strip_prefix(b"md5=")
        .and_then(|query| split_byte(query, b'&'))
    else {
        return false;
    };
    (8..=64).contains(&token.len())
        && token
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && tail.strip_prefix(b"expires=").is_some_and(|seconds| {
            (9..=12).contains(&seconds.len()) && seconds.iter().all(u8::is_ascii_digit)
        })
}

fn parameter<'a>(header: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    header
        .windows(name.len())
        .enumerate()
        .find_map(|(index, key)| {
            (key.eq_ignore_ascii_case(name)
                && (index == 0 || matches!(header[index - 1], b';' | b' ')))
            .then(|| &header[index + name.len()..])
        })
}

fn header_filename(header: &[u8], cap: usize) -> Option<Vec<u8>> {
    if let Some(value) = parameter(header, b"filename*=") {
        if !starts_nocase(value, b"UTF-8") {
            return None;
        }
        let at = value.windows(2).position(|pair| pair == b"''")?;
        let value = &value[at + 2..];
        let value = split_byte(value, b';').map_or(value, |(name, _)| name);
        return percent_decode(value, true, cap).filter(|name| !name.is_empty());
    }
    let value = parameter(header, b"filename=")?;
    if let Some(mut quoted) = value.strip_prefix(b"\"") {
        let mut decoded = Vec::new();
        while let Some((&byte, rest)) = quoted.split_first() {
            if byte == b'"' {
                return (!decoded.is_empty() && decoded.len() < cap).then_some(decoded);
            }
            if decoded.len() + 1 >= cap {
                return None;
            }
            quoted = if byte == b'\\' {
                let (&escaped, next) = rest.split_first()?;
                decoded.push(escaped);
                next
            } else {
                decoded.push(byte);
                rest
            };
        }
        return None;
    }
    let length = value
        .iter()
        .position(|b| matches!(b, b';' | b' '))
        .unwrap_or(value.len());
    (length != 0 && length < cap).then(|| value[..length].to_vec())
}

fn disposition_name(url: &[u8], cap: usize) -> Option<Vec<u8>> {
    let (_, query) = split_byte(url, b'?')?;
    let encoded = query
        .split(|&byte| byte == b'&')
        .find_map(|parameter| parameter.strip_prefix(b"response-content-disposition="))?;
    let encoded = split_byte(encoded, b'#').map_or(encoded, |(query, _)| query);
    let once = percent_decode(encoded, true, 1024)?;
    if let Some(name) = header_filename(&once, cap) {
        return Some(name);
    }
    if !once.contains(&b'%') {
        return None;
    }
    let twice = percent_decode(&once, true, 1024)?;
    header_filename(&twice, cap)
}

const STORAGE_REGIONS: [&[u8]; 2] = [b".s3.bhs.io.cloud.ovh.net", b".s3.sbg.io.cloud.ovh.net"];
const STORAGE_KEYS: [&[u8]; 6] = [
    b"X-Amz-Algorithm",
    b"X-Amz-Credential",
    b"X-Amz-Date",
    b"X-Amz-SignedHeaders",
    b"X-Amz-Signature",
    b"response-content-disposition",
];

fn storage_query(query: &[u8]) -> bool {
    let mut seen = 0_u8;
    for pair in query.split(|&byte| byte == b'&') {
        let Some((key, value)) = split_byte(pair, b'=') else {
            return false;
        };
        if key.is_empty() || !printable_url(value) {
            return false;
        }
        if let Some(index) = STORAGE_KEYS.iter().position(|&known| known == key) {
            let flag = 1 << index;
            if seen & flag != 0 || (index == 0 && value != b"AWS4-HMAC-SHA256") {
                return false;
            }
            seen |= flag;
        } else if !starts_nocase(key, b"X-Amz-") && !key.starts_with(b"response-") && key != b"x-id"
        {
            return false;
        }
    }
    seen == (1 << STORAGE_KEYS.len()) - 1
}

fn viking_storage(url: &[u8], expected: &[u8], capacity: usize) -> bool {
    let Some((host, path)) = https_parts(url) else {
        return false;
    };
    let Some(bucket) = STORAGE_REGIONS
        .iter()
        .find_map(|region| host.strip_suffix(*region))
    else {
        return false;
    };
    if url.contains(&b'#')
        || !(1..=63).contains(&bucket.len())
        || !bucket
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return false;
    }
    let Some((object, query)) = split_byte(&path[1..], b'?') else {
        return false;
    };
    (1..512).contains(&object.len())
        && object
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~%".contains(b))
        && object.iter().any(|&b| b != b'.')
        && storage_query(query)
        && disposition_name(url, capacity).is_some_and(|name| same_file_name(expected, &name))
}

fn viking_direct(url: &[u8], expected: &[u8], cap: usize) -> bool {
    if viking_storage(url, expected, cap) {
        return true;
    }
    let Some((host, path)) = https_parts(url) else {
        return false;
    };
    let signed = viking_host(host);
    let path = if signed {
        path.strip_prefix(b"/download/")
    } else if matches!(host, b"vikingfile.com" | b"vik1ngf1le.online") {
        path.strip_prefix(b"/d/")
    } else {
        None
    };
    let Some((token, name)) = path.and_then(|path| split_byte(path, b'/')) else {
        return false;
    };
    if token.len() != 10 || !alnum(token) {
        return false;
    }
    let (name, query) = if signed {
        let Some((name, query)) = split_byte(name, b'?') else {
            return false;
        };
        (name, Some(query))
    } else {
        (name, None)
    };
    printable_url(name)
        && !name.iter().any(|&b| matches!(b, b'?' | b'#' | b'/'))
        && percent_decode(name, true, 2048).is_some_and(|name| same_file_name(expected, &name))
        && query.is_none_or(viking_signature)
}

fn archive_format(release: &Release) -> bool {
    let format = text(&release.format).to_bytes();
    let compression = text(&release.compression).to_bytes();
    matches!(format, b"FFPFSC" | b"exFAT" | b"FPKG" | b"PKG")
        || (release.archive_unverified && !compression.is_empty())
        || (format == b"Game folder"
            && text(&release.title_id).to_bytes().starts_with(b"PPSA")
            && release.extracted_size > 0
            && archive_extension(compression).is_some())
}

fn url_supported(release: &Release) -> bool {
    let source = text(&release.source).to_bytes();
    let url = text(&release.url);
    let bits = url.to_bytes();
    if source == b"remote" {
        return public_url(Some(url), false);
    }
    if source == b"link" {
        return unsafe { link_url_allowed(url.as_ptr()) };
    }
    if release.id() == c"orbit-network-check" {
        return url == NETWORK_CHECK;
    }
    let name = text(&release.filename).to_bytes();
    if source == b"archive" {
        return bits.len() > ARCHIVE_PATH.len()
            && (bits.starts_with(ARCHIVE_PATH) || archive_storage(bits, name))
            && archive_format(release);
    }
    browser_file(release)
        && if source == b"vikingfile" {
            viking_direct(bits, name, release.filename.len())
        } else {
            generated_route(source, bits, name)
        }
}

fn supported(release: &Release, test: bool) -> bool {
    let source = text(&release.source).to_bytes();
    let url = text(&release.url);
    if test {
        // Host test binaries may parse a real catalogue, but transfer only fixtures.
        return url.to_bytes().starts_with(LOOPBACK)
            && (matches!(source, b"archive" | b"remote" | b"direct-url" | b"link")
                || browser_source(source));
    }
    if source == b"direct-url" {
        public_url(Some(url), true)
    } else {
        url_supported(release)
    }
}

fn browser_supported(release: &Release, test: bool) -> bool {
    let source = text(&release.source).to_bytes();
    let page = text(&release.browser_url);
    browser_source(source)
        && ((test && page.to_bytes().starts_with(LOOPBACK))
            || (browser_page(source, page.to_bytes())
                && (browser_file(release) || (release.remote_page && release.filename[0] == 0))
                && (text(&release.url) == page || url_supported(release))))
}

fn page_bound_filename(release: &Release) -> Option<Vec<u8>> {
    let source = text(&release.source).to_bytes();
    let page = text(&release.browser_url).to_bytes();
    if !release.remote_page || !browser_page(source, page) {
        return None;
    }
    let (_, page) = https_parts(page)?;
    let (_, path) = https_parts(text(&release.url).to_bytes())?;
    let akira = source == b"akirabox";
    let (bound, route, length) = match source {
        b"vikingfile" => (
            page.strip_prefix(b"/f/")?,
            path.strip_prefix(b"/d/")
                .or_else(|| path.strip_prefix(b"/download/"))?,
            10,
        ),
        b"akirabox" => (&page[1..], path.strip_prefix(b"/download/")?, 12),
        b"datanodes" => (&page[1..], &path[1..], 12),
        b"datavaults" | b"filekeeper" | b"gofile" => {
            return route_name(path, release.filename.len());
        }
        _ => return None,
    };
    let (id, tail) = split_byte(route, b'/')?;
    if bound.get(..length) != Some(id) && !(akira && akira_signed_token(id)) {
        return None;
    }
    let end = tail
        .iter()
        .position(|b| matches!(b, b'?' | b'#'))
        .unwrap_or(tail.len());
    let name = &tail[..end];
    if name.is_empty() || name.len() >= 3 * release.filename.len() || name.contains(&b'/') {
        return None;
    }
    decoded_name(name, akira, release.filename.len())
}

fn pspkg_file_candidate(url: &CStr) -> bool {
    let bytes = url.to_bytes();
    if !public_url(Some(url), false) || bytes.contains(&b'#') {
        return false;
    }
    let address = bytes
        .windows(3)
        .position(|prefix| prefix == b"://")
        .map_or(bytes, |at| &bytes[at + 3..]);
    let Some((host, path)) = split_byte(address, b'/') else {
        return false;
    };
    if host.eq_ignore_ascii_case(b"pspkg.com") {
        return false;
    }
    let path = split_byte(path, b'?').map_or(path, |(path, _)| path);
    let known = [b".pkg".as_slice(), b".fpkg", b".zip", b".7z", b".rar"]
        .iter()
        .any(|extension| {
            // The leading slash counted as part of the native path's length.
            path.len() >= extension.len()
                && path[path.len() - extension.len()..].eq_ignore_ascii_case(extension)
        });
    known
        || url_filename(url, 160).is_some_and(|name| {
            name.iter()
                .rposition(|&b| b == b'.')
                .is_some_and(|dot| dot != 0 && ImageFormat::from_suffix(&name[dot..]).is_some())
        })
}

fn pspkg_capture(release: &Release, url: &CStr) -> bool {
    if release.remote_choice[0] == 0 {
        let provider = browser_provider(url.to_bytes());
        return if provider.is_empty() {
            pspkg_file_candidate(url)
        } else {
            provider != c"pspkg"
        };
    }
    // Browser-only steps stay tied to the advertised title. The caller still
    // verifies the actual file response before queueing it.
    let title = text(&release.title_id).to_bytes();
    if title.len() != 9 {
        return false;
    }
    let Some(name) = disposition_name(url.to_bytes(), 160).or_else(|| url_filename(url, 160))
    else {
        return false;
    };
    name.windows(title.len())
        .position(|part| part.eq_ignore_ascii_case(title))
        .is_some_and(|index| {
            !name
                .get(index + title.len())
                .is_some_and(u8::is_ascii_digit)
        })
        && (pspkg_file_candidate(url) || unsafe { provider_transfer_url_allowed(url.as_ptr()) })
}

fn capture_url(release: &Release, url: &CStr, test: bool) -> bool {
    let source = text(&release.source).to_bytes();
    if source == b"link" && release.browser_url[0] != 0 {
        return link_page_capture(release, url);
    }
    if !browser_source(source) || url.count_bytes() >= release.url.len() {
        return false;
    }
    if source == b"pspkg" {
        return pspkg_capture(release, url);
    }
    // A provider page is where the user presses Download, never the file.
    if url == text(&release.browser_url)
        || (url.to_bytes().starts_with(b"https://") && !browser_provider(url.to_bytes()).is_empty())
    {
        return false;
    }
    if source == b"rootz" && !rootz_bound(text(&release.browser_url).to_bytes(), url.to_bytes()) {
        return false;
    }
    let mut resolved = *release;
    set(&mut resolved.url, url.to_bytes());
    if resolved.filename[0] == 0 {
        let Some(name) = page_bound_filename(&resolved) else {
            return false;
        };
        set(&mut resolved.filename, &name);
    }
    supported(&resolved, test)
}

/// Rootz proxies a file by the page's short id or by its longer stored file
/// id, which only the page knows. Any other short id belongs to another page.
fn rootz_bound(page: &[u8], url: &[u8]) -> bool {
    let Some(short) = page.split(|&b| b == b'/').next_back() else {
        return false;
    };
    let id = url
        .split(|&b| b == b'?')
        .next()
        .and_then(|route| route.split(|&b| b == b'/').next_back())
        .unwrap_or_default();
    id == short || id.len() >= 16
}

pub(super) fn link_page_capture(release: &Release, url: &CStr) -> bool {
    if !unsafe { link_url_allowed(url.as_ptr()) } || url.count_bytes() >= release.url.len() {
        return false;
    }
    let page = text(&release.browser_url).to_bytes();
    let source = browser_provider(page);
    if crate::pspkg::fixture_origin_allowed() {
        let Some((origin, token)) = page.split(|&b| b == b'/').next_back().and_then(|token| {
            page.windows(b"/pspkg-provider/vikingfile.com/f/".len())
                .position(|part| part == b"/pspkg-provider/vikingfile.com/f/")
                .map(|at| (&page[..at], token))
        }) else {
            return false;
        };
        let expected = [origin, b"/pspkg-provider/vikingfile.com/d/", token, b"/"].concat();
        return url.to_bytes().starts_with(&expected)
            && url_filename(url, release.filename.len()).is_some_and(|name| {
                text(&release.filename).is_empty() || text(&release.filename).to_bytes() == name
            });
    }
    let Some((host, path)) = https_parts(url.to_bytes()) else {
        return false;
    };
    let expected = text(&release.filename).to_bytes();
    match source.to_bytes() {
        b"vikingfile" => {
            if let Some(name) = disposition_name(url.to_bytes(), release.filename.len()) {
                let expected = if expected.is_empty() { &name } else { expected };
                if viking_storage(url.to_bytes(), expected, release.filename.len()) {
                    return true;
                }
            }
            let Some(token) = page.split(|&b| b == b'/').next_back() else {
                return false;
            };
            let path = if viking_host(host) {
                path.strip_prefix(b"/download/")
            } else if matches!(host, b"vikingfile.com" | b"vik1ngf1le.online") {
                path.strip_prefix(b"/d/")
            } else {
                None
            };
            let Some((actual, _)) = path.and_then(|path| split_byte(path, b'/')) else {
                return false;
            };
            if actual != token {
                return false;
            }
            let name = url_filename(url, release.filename.len());
            name.is_some_and(|name| {
                let expected = if expected.is_empty() { &name } else { expected };
                viking_direct(url.to_bytes(), expected, release.filename.len())
            })
        }
        b"akirabox" => {
            let Some(token) = page.split(|&b| b == b'/').rev().nth(1) else {
                return false;
            };
            if akira_mirror_route(url.to_bytes(), host, path, token, expected, release.filename.len()) {
                return true;
            }
            let Some((actual, tail)) = path
                .strip_prefix(b"/download/")
                .and_then(|path| split_byte(path, b'/'))
            else {
                return false;
            };
            if actual != token && !akira_signed_token(actual) {
                return false;
            }
            let leaf = tail.split(|&b| b == b'?').next().unwrap_or_default();
            let name = decoded_name(leaf, true, release.filename.len());
            name.is_some_and(|name| {
                let expected = if expected.is_empty() { &name } else { expected };
                generated_route(b"akirabox", url.to_bytes(), expected)
            })
        }
        _ => false,
    }
}

/// The signed token AkiraBox puts in `/download/<token>/<name>` in place of
/// the page ID once its redirects finish: long and URL-safe.
fn akira_signed_token(segment: &[u8]) -> bool {
    (32..=1024).contains(&segment.len())
        && segment
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A file host AkiraBox hands its downloads to: a subdomain of its own sites
/// (not the pages themselves) or signed object storage.
fn akira_file_host(host: &[u8]) -> bool {
    let subdomain = |domain: &[u8]| {
        host.len() > domain.len() + 1
            && host.ends_with(domain)
            && host[host.len() - domain.len() - 1] == b'.'
            && !host.starts_with(b"www.")
    };
    subdomain(b"akirabox.com")
        || subdomain(b"akirabox.to")
        || subdomain(b"akirabox.xyz")
        || STORAGE_REGIONS.iter().any(|region| host.ends_with(region))
        || host.ends_with(b".r2.cloudflarestorage.com")
}

/// An AkiraBox download served from another host than `/download/<id>/<name>`
/// on its own site: it must name the same file, by a signed attachment name or
/// the last path segment, or carry the file's page ID with a matching name.
/// The capture still checks the file's size before queueing it.
fn akira_mirror_route(
    url: &[u8],
    host: &[u8],
    path: &[u8],
    token: &[u8],
    expected: &[u8],
    cap: usize,
) -> bool {
    if !akira_file_host(host)
        || url.contains(&b'#')
        || !printable_url(url)
        || !host
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        return false;
    }
    let matches = |name: &[u8]| expected.is_empty() || same_file_name(expected, name);
    if let Some(name) = disposition_name(url, cap) {
        return matches(&name);
    }
    let body = path[1..].split(|&b| b == b'?').next().unwrap_or_default();
    if !body.split(|&b| b == b'/').all(decoded_segment) {
        return false;
    }
    let leaf = body.rsplit(|&b| b == b'/').next().unwrap_or_default();
    let Some(name) = decoded_name(leaf, true, cap) else {
        return false;
    };
    // With a known file name the name decides; without one the route must
    // also carry the page's ID.
    matches(&name)
        && (!expected.is_empty() || body.split(|&b| b == b'/').any(|part| part == token))
}

pub(super) fn link_page_signed_filename(url: &CStr, capacity: usize) -> Option<Vec<u8>> {
    let name = disposition_name(url.to_bytes(), capacity)?;
    viking_storage(url.to_bytes(), &name, capacity).then_some(name)
}

fn link_url(release: &Release, test: bool) -> &CStr {
    if release.remote_page && release.remote_provider_page[0] != 0 {
        return text(&release.remote_provider_page);
    }
    let source = text(&release.source).to_bytes();
    if release.remote_page
        || (source != b"pspkg" && browser_source(source) && browser_supported(release, test))
    {
        text(&release.browser_url)
    } else {
        text(&release.url)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn provider_browser_source(source: *const c_char) -> bool {
    !source.is_null() && browser_source(unsafe { CStr::from_ptr(source) }.to_bytes())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn provider_viking_file_server(host: *const c_char, length: usize) -> bool {
    !host.is_null() && viking_host(unsafe { std::slice::from_raw_parts(host.cast(), length) })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn provider_url_supported(release: *const Release) -> bool {
    unsafe { release.as_ref() }.is_some_and(url_supported)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn provider_supported(release: *const Release) -> bool {
    unsafe { release.as_ref() }
        .is_some_and(|release| supported(release, unsafe { orbit_backend_test_mode() }))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn provider_browser_supported(release: *const Release) -> bool {
    unsafe { release.as_ref() }
        .is_some_and(|release| browser_supported(release, unsafe { orbit_backend_test_mode() }))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn provider_capture_url(
    release: *const Release,
    candidate: *const c_char,
) -> bool {
    !candidate.is_null()
        && unsafe { release.as_ref() }.is_some_and(|release| {
            capture_url(release, unsafe { CStr::from_ptr(candidate) }, unsafe {
                orbit_backend_test_mode()
            })
        })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn provider_header_filename(
    header: *const c_char,
    out: *mut c_char,
    cap: usize,
) -> bool {
    if header.is_null() || out.is_null() || cap == 0 {
        return false;
    }
    header_filename(unsafe { CStr::from_ptr(header) }.to_bytes(), cap).is_some_and(|name| {
        unsafe { copy_text(out, cap, &name) };
        true
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn provider_content_filename(
    header: *const c_char,
    out: *mut c_char,
    cap: usize,
) -> bool {
    unsafe { provider_header_filename(header, out, cap) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn provider_disposition_name(
    url: *const c_char,
    out: *mut c_char,
    cap: usize,
) -> bool {
    if url.is_null() || out.is_null() || cap == 0 {
        return false;
    }
    disposition_name(unsafe { CStr::from_ptr(url) }.to_bytes(), cap).is_some_and(|name| {
        unsafe { copy_text(out, cap, &name) };
        true
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn provider_link_url(release: *const Release) -> *const c_char {
    unsafe { release.as_ref() }.map_or(c"".as_ptr(), |release| {
        link_url(release, unsafe { orbit_backend_test_mode() }).as_ptr()
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn provider_torbox_url(
    release: *const Release,
    canonical: *mut c_char,
) -> *const c_char {
    let Some(release) = (unsafe { release.as_ref() }) else {
        return c"".as_ptr();
    };
    let url = if release.remote_choice[0] != 0
        && release.remote_provider_page[0] == 0
        && release.url[0] != 0
    {
        text(&release.url)
    } else if text(&release.source) == c"link" && release.browser_url[0] != 0 {
        text(&release.browser_url)
    } else {
        link_url(release, unsafe { orbit_backend_test_mode() })
    };
    if !canonical.is_null() {
        for alias in [
            b"https://v1kingf1le.online/".as_slice(),
            b"https://vik1ngf1le.online/",
        ] {
            if starts_nocase(url.to_bytes(), alias) {
                let mut url = url.to_bytes();
                url = &url[alias.len()..];
                let value = [b"https://vikingfile.com/", url].concat();
                unsafe { copy_text(canonical, release.url.len(), &value) };
                return canonical;
            }
        }
    }
    url.as_ptr()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::links::page_release;

    #[test]
    fn provider_routes_stay_on_their_provider_and_never_the_page() {
        // pasted provider pages accept only their own generated route
        {
            let viking = page_release(c"https://vik1ngf1le.online/f/kktIQt2AM6").unwrap();
            assert!(link_page_capture(
                &viking,
                c"https://vik1ngf1le.online/d/kktIQt2AM6/CODENAME-VICE-Compressed.7z"
            ));
            assert!(!link_page_capture(
                &viking,
                c"https://vik1ngf1le.online/d/AAAAAAAAAA/CODENAME-VICE-Compressed.7z"
            ));
            let signed = c"https://orbit.s3.bhs.io.cloud.ovh.net/object?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=key&X-Amz-Date=20261201T000000Z&X-Amz-SignedHeaders=host&X-Amz-Signature=abc&response-content-disposition=attachment%3B%20filename%3D%22CODENAME-VICE-Compressed.7z%22";
            assert!(link_page_capture(&viking, signed));
            assert_eq!(
                link_page_signed_filename(signed, 256).as_deref(),
                Some(b"CODENAME-VICE-Compressed.7z".as_slice())
            );
            let akira = page_release(c"https://akirabox.to/k0emb954lGVb/file").unwrap();
            assert!(link_page_capture(
                &akira,
                c"https://akirabox.to/download/k0emb954lGVb/CODENAME-VICE-Compressed.7z"
            ));
            assert!(!link_page_capture(
                &akira,
                c"https://akirabox.to/download/AAAAAAAAAAAA/CODENAME-VICE-Compressed.7z"
            ));
        }
        // captured routes are never the page itself
        {
            let datavaults = locator(
                b"datavaults",
                b"https://datavaults.co/031dx2d6gmvo",
                b"PPSA03190",
                b"PPSA03190.exfat",
            );
            assert!(!captures(
                &datavaults,
                c"https://datavaults.co/031dx2d6gmvo/PPSA03190.exfat"
            ));
            assert!(!captures(
                &datavaults,
                c"https://datavaults.co/031dx2d6gmvo"
            ));
            assert!(captures(
                &datavaults,
                c"https://s3.datavaults.co:183/d/abcdefghijkl0123/PPSA03190.exfat"
            ));
            assert!(captures(
                &datavaults,
                c"https://datavaults.co/d/abcdefghijkl0123/PPSA03190.exfat"
            ));
            assert!(!captures(
                &datavaults,
                c"https://s3.datavaults.co/d/abcdefghijkl0123/Other.exfat"
            ));
            assert!(!captures(
                &datavaults,
                c"https://datavaults.co.evil.to/d/abcdefghijkl0123/PPSA03190.exfat"
            ));

            let datanodes = locator(
                b"datanodes",
                b"https://datanodes.to/p67rpqj70uly",
                b"PPSA38500",
                b"CODENAME-VICE.7z",
            );
            assert!(!captures(
                &datanodes,
                c"https://datanodes.to/p67rpqj70uly/CODENAME-VICE.7z"
            ));
            assert!(captures(
                &datanodes,
                c"https://dl3.datanodes.to/files/abcdef/CODENAME-VICE.7z"
            ));
        }
        // hosted routes stay on their provider
        {
            let name = b"Grand_Theft_Auto_VI_[PPSA38500]_[v01.002]-[PSPKG.com].pkg";
            let filekeeper = locator(
                b"filekeeper",
                b"https://filekeeper.net/7qfq2jpsh9r3",
                b"PPSA38500",
                name,
            );
            assert!(captures(
                &filekeeper,
                c"https://fs3.filekeeper.net/d/abcdef0123456789/Grand_Theft_Auto_VI_%5BPPSA38500%5D_%5Bv01.002%5D-%5BPSPKG.com%5D.pkg"
            ));
            assert!(!captures(&filekeeper, c"https://filekeeper.net/download"));
            assert!(!captures(
                &filekeeper,
                c"https://www.filekeeper.net/d/abcdef0123456789/Grand_Theft_Auto_VI_%5BPPSA38500%5D_%5Bv01.002%5D-%5BPSPKG.com%5D.pkg"
            ));

            let gofile = locator(
                b"gofile",
                b"https://gofile.io/d/5ee5EnOb",
                b"PPSA38500",
                b"CODENAME-VICE.7z",
            );
            assert!(captures(
                &gofile,
                c"https://store7.gofile.io/download/web/0a1b2c3d-4e5f-6789-abcd-ef0123456789/CODENAME-VICE.7z"
            ));
            assert!(!captures(
                &gofile,
                c"https://api.gofile.io/download/web/0a1b2c3d/CODENAME-VICE.7z"
            ));
            assert!(!captures(&gofile, c"https://gofile.io/d/5ee5EnOb"));

            let sharer = locator(
                b"sharer",
                b"https://sharer.sh/4tWYZkY",
                b"PPSA38500",
                b"13_DLCs_Scene[PSPKG.com].zip",
            );
            assert!(captures(
                &sharer,
                c"https://dl.sharer.sh/f/4tWYZkY/abcdef0123456789?expires=1"
            ));
            assert!(!captures(&sharer, c"https://dl.sharer.sh/"));
            assert!(!captures(&sharer, c"https://sharer.sh/4tWYZkY"));
            assert!(!captures(
                &sharer,
                c"https://status.sharer.sh/incidents/1234"
            ));

            let rootz = locator(
                b"rootz",
                b"https://rootz.so/d/10DTs0",
                b"PPSA21022",
                b"PPSA21022 backport files.zip",
            );
            assert!(captures(
                &rootz,
                c"https://rootz.so/api/files/proxy-download/10DTs0"
            ));
            assert!(captures(
                &rootz,
                c"https://rootz.so/api/files/proxy-download/0a1b2c3d-4e5f-6789-abcd-ef0123456789"
            ));
            assert!(!captures(
                &rootz,
                c"https://rootz.so/api/files/proxy-download/10MEZU"
            ));
            assert!(!captures(&rootz, c"https://rootz.so/d/10DTs0"));
        }
        // unnamed hosted captures take the route name
        {
            let mut gofile = locator(
                b"gofile",
                b"https://gofile.io/d/5ee5EnOb",
                b"PPSA38500",
                b"",
            );
            gofile.filename[0] = 0;
            assert!(captures(
                &gofile,
                c"https://store7.gofile.io/download/web/0a1b2c3d/CODENAME-VICE.7z"
            ));
            let mut sharer = locator(b"sharer", b"https://sharer.sh/4tWYZkY", b"PPSA38500", b"");
            sharer.filename[0] = 0;
            assert!(!captures(
                &sharer,
                c"https://dl.sharer.sh/f/4tWYZkY/abcdef0123456789"
            ));
        }
    }

    fn locator(source: &[u8], page: &[u8], title: &[u8], name: &[u8]) -> Release {
        let mut release = Release::empty();
        set(&mut release.source, source);
        set(&mut release.browser_url, page);
        set(&mut release.url, page);
        set(&mut release.title_id, title);
        set(&mut release.filename, name);
        set(&mut release.format, b"Unknown");
        release.remote_page = true;
        release
    }

    fn captures(release: &Release, url: &CStr) -> bool {
        capture_url(release, url, false)
    }

    fn release(source: &[u8], page: &[u8], url: &[u8]) -> Release {
        let mut release = Release::empty();
        set(&mut release.source, source);
        set(&mut release.remote_provider_page, page);
        set(&mut release.url, url);
        release
    }

    #[test]
    fn akirabox_accepts_its_mirrors_signed_routes_and_file_hosts() {
        // akirabox mirror accepts its own name for the same file
        {
            let akira = locator(
                b"akirabox",
                b"https://akirabox.to/N2p3D0r5p3Ma/file",
                b"PPSA38500",
                b"GTA_VI_Ultimate_PPSA38500_01.002.001_FW4.XX_ALL_DLCs_ALL_Fixes [PSPKG.com].pkg",
            );
            assert!(captures(
                &akira,
                c"https://akirabox.to/download/N2p3D0r5p3Ma/GTA_VI_Ultimate_PPSA38500_01.002.001_FW4.XX_ALL_DLCs_ALL_Fixes.pkg"
            ));
            assert!(!captures(
                &akira,
                c"https://akirabox.to/download/N2p3D0r5p3Ma/GTA_VI_Ultimate_PPSA38500_01.001.000.pkg"
            ));
        }
        // akirabox accepts its signed download route
        {
            let akira = locator(
                b"akirabox",
                b"https://akirabox.com/LJlGnZ71AG15/file",
                b"PPSA27158",
                b"[DLPSGAME.COM]-[PPSA27158](01.013)_5.xx_squallsama.rar",
            );
            assert!(captures(&akira, AKIRA_SIGNED));
            assert!(!captures(&akira, AKIRA_SIGNED_OTHER));
            // A pasted AkiraBox page knows no file name until the route names it.
            let pasted = crate::backend::links::page_release(c"https://akirabox.com/LJlGnZ71AG15/file").unwrap();
            assert!(link_page_capture(&pasted, AKIRA_SIGNED));
        }
        // akirabox accepts the same file from its file hosts
        {
            let akira = locator(
                b"akirabox",
                b"https://akirabox.to/N2p3D0r5p3Ma/file",
                b"PPSA38500",
                b"GTA_VI_Ultimate_PPSA38500_01.002.001_FW4.XX_ALL_DLCs_ALL_Fixes [PSPKG.com].pkg",
            );
            for url in [
                c"https://dl3.akirabox.to/N2p3D0r5p3Ma/GTA_VI_Ultimate_PPSA38500_01.002.001_FW4.XX_ALL_DLCs_ALL_Fixes.pkg?expires=99999999999&sig=abc",
                c"https://eufb.akirabox.xyz/f/GTA_VI_Ultimate_PPSA38500_01.002.001_FW4.XX_ALL_DLCs_ALL_Fixes.pkg",
                c"https://bucket.r2.cloudflarestorage.com/obj?X-Amz-Signature=abc&response-content-disposition=attachment%3B%20filename%3D%22GTA_VI_Ultimate_PPSA38500_01.002.001_FW4.XX_ALL_DLCs_ALL_Fixes.pkg%22",
            ] {
                assert!(captures(&akira, url), "{url:?}");
            }
            for url in [
                // Another file, a static asset, AkiraBox's own pages, other hosts.
                c"https://dl3.akirabox.to/N2p3D0r5p3Ma/GTA_VI_Ultimate_PPSA38500_01.001.000.pkg",
                c"https://cdn.akirabox.to/_next/static/chunks/app.js",
                c"https://www.akirabox.to/GTA_VI_Ultimate_PPSA38500_01.002.001_FW4.XX_ALL_DLCs_ALL_Fixes.pkg",
                c"https://akirabox.to.evil.test/GTA_VI_Ultimate_PPSA38500_01.002.001_FW4.XX_ALL_DLCs_ALL_Fixes.pkg",
                c"https://notakirabox.to/GTA_VI_Ultimate_PPSA38500_01.002.001_FW4.XX_ALL_DLCs_ALL_Fixes.pkg",
            ] {
                assert!(!captures(&akira, url), "{url:?}");
            }
        }
    }

    /// AkiraBox's download route as the PS5 browser ends at it: an opaque
    /// signed token instead of the page ID, then the encoded file name.
    const AKIRA_SIGNED: &CStr = c"https://akirabox.com/download/e1.8NkcTS1rDQ5CY8UKh6XcyhQne167iC4L_mDs-L4qtwXljBYh94oTYD-B0JjsJzsUjsF1-vi9ktVQ9X_rJXKLHNGkSFSHNEIfj2aQXlf3PXfyXhCrq9rCr5s_VsRi2vb0gPJXqdiSvFlwOHgWOYWYMPMCUzg4yCpJ3SIpSxwFaYmk0hUamGwK8KMBW6vwsL1UhP7sFo9qVsJj8qP8Rs11WFGbxfM-wJyn6qyOrme6QGgGEMHGgpsTCm7TfQSEW2jZwc5qj_TZkujGgcqH8wrPnGgdZ1tH0XmelqGXBLe1xWwvHHcBz0EaXMBj-CSgVOhdXCnTBvUPcL70VNOQHnSMaScwmLkQqIAX8TMIrBOaIv7gdUYpGqsOtlSXvuBR54oZvCwgmv2LCYSgKZGY37K0iK-VRgYFZTOSIstHwpr0DzhS4XEFRrWzcYZG/%5BDLPSGAME.COM%5D-%5BPPSA27158%5D%2801.013%29_5.xx_squallsama.rar";
    const AKIRA_SIGNED_OTHER: &CStr = c"https://akirabox.com/download/e1.8NkcTS1rDQ5CY8UKh6XcyhQne167iC4L_mDs-L4qtwXljBYh94oTYD-B0JjsJzsUjsF1-vi9ktVQ9X_rJXKLHNGkSFSHNEIfj2aQXlf3PXfyXhCrq9rCr5s_VsRi2vb0gPJXqdiSvFlwOHgWOYWYMPMCUzg4yCpJ3SIpSxwFaYmk0hUamGwK8KMBW6vwsL1UhP7sFo9qVsJj8qP8Rs11WFGbxfM-wJyn6qyOrme6QGgGEMHGgpsTCm7TfQSEW2jZwc5qj_TZkujGgcqH8wrPnGgdZ1tH0XmelqGXBLe1xWwvHHcBz0EaXMBj-CSgVOhdXCnTBvUPcL70VNOQHnSMaScwmLkQqIAX8TMIrBOaIv7gdUYpGqsOtlSXvuBR54oZvCwgmv2LCYSgKZGY37K0iK-VRgYFZTOSIstHwpr0DzhS4XEFRrWzcYZG/%5BDLPSGAME.COM%5D-%5BPPSA27158%5D%2801.013%29_5.xx_other.rar";

    #[test]
    fn providers_choose_browser_handoff_and_connection_counts() {
        // handoff providers use the browser
        {
            for source in [
                b"datavaults".as_slice(),
                b"filekeeper",
                b"rootz",
                b"sharer",
                b"gofile",
            ] {
                assert!(browser_source(source));
            }
            let page = locator(
                b"datavaults",
                b"https://datavaults.co/031dx2d6gmvo/PPSA03190.exfat",
                b"PPSA03190",
                b"PPSA03190.exfat",
            );
            assert!(browser_supported(&page, false));
            assert_eq!(link_url(&page, false), text(&page.browser_url));
            let wrong = locator(
                b"sharer",
                b"https://gofile.io/d/5ee5EnOb",
                b"PPSA03190",
                b"PPSA03190.exfat",
            );
            assert!(!browser_supported(&wrong, false));
        }
        // uses each providers recommended connections
        {
            assert_eq!(recommended_connections(&release(b"vikingfile", b"", b""), false), 4);
            assert_eq!(recommended_connections(&release(b"1fichier", b"", b""), false), 1);
            assert_eq!(
                recommended_connections(&release(b"remote", b"https://akirabox.to/abc/file", b""), false),
                8
            );
            assert_eq!(
                recommended_connections(&release(b"pspkg", b"", b"https://cdn1.vik1ngf1le.online/d/x"), false),
                4
            );
            assert_eq!(
                recommended_connections(&release(b"link", b"", b"https://example.com/game.pkg"), false),
                DEFAULT_CONNECTIONS
            );
            assert_eq!(recommended_connections(&release(b"akirabox", b"", b""), true), 4);
            assert!(!host_matches(b"notakirabox.to", b"akirabox.to"));
        }
    }
}
