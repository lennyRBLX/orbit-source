use anyhow::{Result, anyhow, bail, ensure};
use regex::bytes::Regex;
use serde_json::{Value, json};

use super::classify::{TITLES, extension};
use super::range::Archive;
use orbit_archive::Entry;

pub fn probe(
    fp: &mut Archive<'_>,
    entries: &[Entry],
    stored: &[Option<u64>],
    title: &str,
) -> Result<Vec<Value>> {
    let is_package = |entry: &Entry| extension(&entry.path, &["pkg", "fpkg"]);
    let packages = entries
        .iter()
        .zip(stored)
        .filter(|(entry, _)| !entry.directory && is_package(entry))
        .collect::<Vec<_>>();
    ensure!(
        (1..=16).contains(&packages.len()),
        "package_count_unsupported"
    );
    for entry in entries.iter().filter(|entry| !entry.directory) {
        if is_package(entry) {
            let mut titles = TITLES.find_iter(&entry.path);
            ensure!(
                titles.next().is_some_and(|m| m.as_str() == title)
                    && titles.all(|m| m.as_str() == title),
                "package_filename_title_mismatch"
            );
        } else {
            ensure!(
                (entry.size_bytes <= 65536
                    && (extension(&entry.path, &["txt", "nfo", "sha256", "sfv", "md5", "ini"])
                        || entry.path == "verify_checksum.bat"))
                    || (entry.path == "_SHA256/SharpSFV.exe" && entry.size_bytes <= 1024 * 1024),
                "package_mixed_payload_requires_review"
            );
        }
    }
    let content_id = Regex::new(&format!(
        r"(?-u)^[A-Z]{{2}}[0-9]{{4}}-{}_[0-9]{{2}}-[A-Za-z0-9_-]{{1,16}}$",
        regex::escape(title)
    ))?;
    let mut evidence = Vec::new();
    let mut base_package = false;
    for (entry, start) in packages {
        let start = start.ok_or_else(|| anyhow!("package_member_compressed_or_encrypted"))?;
        let size = entry.size_bytes;
        ensure!(size >= 0x10000, "package_too_small");
        let header = fp.read(start, 0xa8, false)?;
        let u64_at =
            |offset| -> u64 { u64::from_le_bytes(header[offset..offset + 8].try_into().unwrap()) };
        if &header[..4] == b"\x7fLIH" {
            ensure!(u64_at(0x18) == size, "package_patch_size_mismatch");
            evidence.push(json!({"path": entry.path, "sizeBytes": size, "kind": "PS5 LIH patch companion",
                "headerOffset": start, "contentIdentityVerified": false, "completeIntegrityTested": false}));
            continue;
        }
        ensure!(
            &header[..4] == b"\x7fFIH",
            "package_not_ps5_finalized_image"
        );
        ensure!(header[5] == 0, "package_not_debug_image");
        let (pfs_start, pfs_size, cnt_start) = (u64_at(0x10), u64_at(0x18), u64_at(0x58));
        ensure!(
            pfs_start == 0x10000
                && pfs_size > 0
                && cnt_start <= size
                && size - cnt_start >= 0x70
                && cnt_start >= pfs_start
                && pfs_size <= cnt_start - pfs_start,
            "package_segment_bounds_invalid"
        );
        let cnt = fp.read(start + cnt_start, 0x70, false)?;
        ensure!(
            &cnt[..4] == b"\x7fCNT",
            "package_metadata_container_invalid"
        );
        let identity = cnt[0x40..0x70].split(|&b| b == 0).next().unwrap();
        ensure!(content_id.is_match(identity), "package_content_id_mismatch");
        evidence.push(json!({"path": entry.path, "sizeBytes": size, "kind": "PS5 debug finalized image",
            "contentId": std::str::from_utf8(identity)?, "signedByte": header[5], "headerOffset": start,
            "metadataOffset": start + cnt_start, "completeIntegrityTested": false}));
        base_package = true;
    }
    if !base_package {
        bail!("base_debug_package_missing");
    }
    Ok(evidence)
}
