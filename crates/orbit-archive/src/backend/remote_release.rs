use std::ffi::CStr;

use sha2::{Digest, Sha256};

use crate::image_format::ImageFormat;

use super::{
    provider_network::public_url,
    release::{Release, set, text},
    remote_catalog::pspkg_platform,
    remote_file::{classify_file, compression, extension, valid_filename},
    remote_url::{browser_provider, external_page},
};

pub(super) fn identifier(id: &[u8]) -> bool {
    !id.is_empty()
        && id
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(byte))
}

pub(super) fn lower_hash(value: &[u8]) -> bool {
    value.len() == 64
        && value
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

impl Release {
    fn valid(&self) -> bool {
        let source = text(&self.remote_catalog_id).to_bytes();
        let title_id = text(&self.title_id).to_bytes();
        let platform = text(&self.platform).to_bytes();
        let browser = text(&self.browser_url);
        let url = text(&self.url);
        let archived = source == b"protobuf";
        if !identifier(source)
            || ((!archived || !title_id.is_empty()) && !identifier(title_id))
            || text(&self.title).is_empty()
            || (platform == b"ps4" && title_id.starts_with(b"PPSA"))
            || (platform == b"ps5" && title_id.starts_with(b"CUSA"))
            || ((!archived || !platform.is_empty()) && !matches!(platform, b"ps4" | b"ps5"))
            || ((!browser.is_empty() || self.remote_page) && !public_url(Some(browser), false))
            || ((!self.remote_page || !url.is_empty()) && !public_url(Some(url), false))
        {
            return false;
        }
        let choice = text(&self.remote_choice).to_bytes();
        let pspkg = self.remote_page && pspkg_platform(text(&self.remote_catalog_id)).is_some();
        if !choice.is_empty() && !(pspkg && lower_hash(choice)) {
            return false;
        }
        if !super::pspkg_mirrors::valid(self) {
            return false;
        }
        let page = text(&self.remote_provider_page).to_bytes();
        if !page.is_empty() {
            let provider = browser_provider(page);
            if !pspkg
                || browser_provider(browser.to_bytes()) != c"pspkg"
                || provider == c"pspkg"
                || (provider.is_empty() && (choice.is_empty() || !external_page(page)))
            {
                return false;
            }
        }

        let pending = self.remote_page && url.is_empty();
        let format = text(&self.format);
        let filename = text(&self.filename);
        let archive = text(&self.compression);
        let checksum = text(&self.sha256).to_bytes();
        let image = ImageFormat::from_name(format.to_bytes());
        let suffix = extension(filename.to_bytes());
        if !text(&self.archive_password).is_empty() && !pending && archive.is_empty() {
            return false;
        }
        if self.remote_image_suffix_added
            && (!self.remote_page
                || url.is_empty()
                || !archive.is_empty()
                || !image.is_some_and(|image| {
                    suffix.is_some_and(|ext| {
                        ext != filename.to_bytes() && ext == image.suffix().to_bytes()
                    })
                }))
        {
            return false;
        }
        let detected = archive_suffix(archive);
        let package_format = matches!(format.to_bytes(), b"PKG" | b"FPKG");
        if pending && filename.is_empty() {
            return detected.is_some()
                && self.extracted_size == 0
                && checksum.is_empty()
                && (package_format
                    || matches!(format.to_bytes(), b"Unknown" | b"Game folder")
                    || image.is_some());
        }
        if !valid_filename(filename)
            || !(package_format
                || image.is_some()
                || (format == c"Game folder" && !archive.is_empty()))
        {
            return false;
        }
        if self.remote_page {
            let Some(mut detected) = detected else {
                return false;
            };
            if archive.is_empty() {
                detected = image.map_or(b".pkg", |image| image.suffix().to_bytes());
            }
            if !classify_file(filename, self.filename.len(), true, Some(detected), format)
                .is_ok_and(|class| class.archive == archive && class.format == format)
            {
                return false;
            }
        } else if !suffix.is_some_and(|ext| {
            compression(ext) == archive
                && (!archive.is_empty()
                    || ext.eq_ignore_ascii_case(b".pkg")
                    || ext.eq_ignore_ascii_case(b".fpkg")
                    || image
                        .is_some_and(|image| ext.eq_ignore_ascii_case(image.suffix().to_bytes())))
        }) {
            return false;
        }
        (!archive.is_empty() || self.extracted_size == 0)
            && (checksum.is_empty()
                || (checksum.len() == 64 && checksum.iter().all(u8::is_ascii_hexdigit)))
    }
}

fn archive_suffix(archive: &CStr) -> Option<&'static [u8]> {
    match archive.to_bytes() {
        b"" => Some(b""),
        b"zip" => Some(b".zip"),
        b"rar" => Some(b".rar"),
        b"7z" => Some(b".7z"),
        _ => None,
    }
}

pub(super) fn validate_release(r: &Release) -> bool {
    r.valid()
}

pub(super) fn hex(digest: impl AsRef<[u8]>, out: &mut Vec<u8>) {
    const HEX: &[u8] = b"0123456789abcdef";
    for &byte in digest.as_ref() {
        out.push(HEX[(byte >> 4) as usize]);
        out.push(HEX[(byte & 0x0f) as usize]);
    }
}

fn update_joined(hasher: &mut Sha256, parts: &[&[u8]]) {
    if let Some((first, rest)) = parts.split_first() {
        hasher.update(first);
        for part in rest {
            hasher.update(b"\n");
            hasher.update(part);
        }
    }
}

fn community_identity(r: &Release) -> (Vec<u8>, Vec<u8>) {
    let source = text(&r.remote_catalog_id).to_bytes();
    let route = if r.remote_page {
        text(&r.browser_url)
    } else {
        text(&r.url)
    }
    .to_bytes();
    let title_id = text(&r.title_id).to_bytes();
    let mut hash = Sha256::new();
    hash.update(source);
    hash.update(b"/");
    if r.remote_page {
        update_joined(&mut hash, &[route, title_id]);
    } else {
        update_joined(
            &mut hash,
            &[
                route,
                text(&r.filename).to_bytes(),
                title_id,
                text(&r.sha256).to_bytes(),
            ],
        );
    }
    let (version, region, edition) = (
        text(&r.remote_version).to_bytes(),
        text(&r.remote_region).to_bytes(),
        text(&r.remote_edition).to_bytes(),
    );
    if [version, region, edition]
        .iter()
        .any(|part| !part.is_empty())
    {
        update_joined(&mut hash, &[b"", version, region]);
        if !edition.is_empty() {
            update_joined(&mut hash, &[b"", edition]);
        }
    }
    let (format, archive) = (
        text(&r.remote_format_hint).to_bytes(),
        text(&r.remote_compression_hint).to_bytes(),
    );
    if !format.is_empty() || !archive.is_empty() {
        update_joined(&mut hash, &[b"", format, archive]);
    }
    if !text(&r.remote_choice).to_bytes().is_empty() {
        update_joined(&mut hash, &[b"", text(&r.remote_choice).to_bytes()]);
    }
    let mut release_id = [b"rs-".as_slice(), &source[..source.len().min(6)], b"-"].concat();
    hex(&hash.finalize()[..6], &mut release_id);
    (
        release_id,
        [b"rs-".as_slice(), source, b"-", title_id].concat(),
    )
}

pub(super) fn identify_community(r: &mut Release) {
    let (id, game_id) = community_identity(r);
    set(&mut r.id, &id);
    set(&mut r.game_id, &game_id);
}

pub(super) fn choice_id(id: &CStr, url: &CStr, index: usize) -> Vec<u8> {
    let mut hash = Sha256::new();
    update_joined(
        &mut hash,
        &[id.to_bytes(), url.to_bytes(), index.to_string().as_bytes()],
    );
    let mut choice = Vec::with_capacity(64);
    hex(hash.finalize(), &mut choice);
    choice
}

pub(super) fn identify_archive(r: &mut Release) {
    let mut hash = Sha256::new();
    update_joined(
        &mut hash,
        &[
            if r.addon_id[0] != 0 {
                b"addon"
            } else {
                b"game"
            },
            text(&r.game_id).to_bytes(),
            text(&r.platform).to_bytes(),
            if r.remote_page {
                text(&r.browser_url).to_bytes()
            } else {
                text(&r.url).to_bytes()
            },
        ],
    );
    let mut id = b"rs-pb-".to_vec();
    hex(&hash.finalize()[..8], &mut id);
    set(&mut r.id, &id);
}

pub(super) fn direct_id(url: &CStr, cap: usize) -> Option<Vec<u8>> {
    if url.count_bytes() >= cap || !public_url(Some(url), true) {
        return None;
    }
    let mut id = b"url-".to_vec();
    hex(&Sha256::digest(url.to_bytes())[..9], &mut id);
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_ids_match_saved_queue_format() {
        let url = c"https://example.org/name.pkg";
        let mut input = Release::empty();
        set(&mut input.remote_catalog_id, b"community-feed");
        set(&mut input.url, url.to_bytes());
        set(&mut input.filename, b"name.pkg");
        set(&mut input.title_id, b"PPSA12345");
        set(&mut input.remote_version, b"1.2");
        set(&mut input.remote_region, b"EUR");
        set(&mut input.remote_edition, b"Deluxe");
        set(&mut input.remote_format_hint, b"FPKG");
        set(&mut input.remote_compression_hint, b"zip");
        set(&mut input.remote_choice, b"choice");
        let (id, game) = community_identity(&input);
        assert_eq!(id, b"rs-commun-b7753de020aa");
        assert_eq!(game, b"rs-community-feed-PPSA12345");

        let mut release = Release::empty();
        set(&mut release.game_id, b"example-id");
        set(&mut release.platform, b"ps5");
        set(&mut release.url, url.to_bytes());
        identify_archive(&mut release);
        assert_eq!(release.id(), c"rs-pb-cbb848582d0f3305");
    }
}
