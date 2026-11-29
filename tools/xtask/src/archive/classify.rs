use anyhow::{Result, ensure};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;

pub static TITLES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:PPSA|CUSA)[0-9]{5}[0-9]*").unwrap());

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub path: String,
    pub size_bytes: u64,
    pub directory: bool,
    pub special: bool,
    pub encrypted: bool,
    pub crc32: Option<u32>,
}

pub fn classify(entries: &mut [Entry], title_id: &str) -> Result<Value> {
    let mut seen = HashSet::new();
    for entry in entries.iter_mut() {
        entry.path = entry.path.replace('\\', "/");
        let path = entry.path.as_str();
        let drive = path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && path.as_bytes().get(1) == Some(&b':');
        ensure!(
            !path.is_empty()
                && !path.starts_with('/')
                && !drive
                && !path.chars().any(|ch| ch < ' ')
                && !path.split('/').any(|s| matches!(s, "." | "..")),
            "unsafe_path"
        );
        ensure!(
            seen.insert(
                path.trim_end_matches('/')
                    .nfc()
                    .case_fold()
                    .collect::<String>()
            ),
            "duplicate_path"
        );
        ensure!(!entry.special, "link_or_special_entry");
    }
    let files: Vec<_> = entries.iter().filter(|entry| !entry.directory).collect();
    let mut total = 0_u64;
    let mut ignored = 0;
    let mut content = HashSet::new();
    let paths: HashSet<_> = files.iter().map(|entry| entry.path.as_str()).collect();
    static NOTE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:read[ _-]?me|notes?|password|info|instructions)(?:[ ._-][^/]*)?\.(?:txt|nfo)$").unwrap()
    });
    for f in &files {
        let name = f.path.rsplit('/').next().unwrap_or("");
        if f.path.split('/').any(|p| p == "__MACOSX")
            || name == ".DS_Store"
            || name.starts_with("._")
        {
            ignored += 1;
            continue;
        }
        total = total.saturating_add(f.size_bytes);
        if f.size_bytes > 65536 || !NOTE.is_match(name) {
            content.insert(f.path.as_str());
        }
    }
    ensure!(
        total > 0 && total <= 9_007_199_254_740_991,
        "invalid_extracted_size"
    );
    let matches_title = |path: &str| {
        TITLES
            .find_iter(&path.to_ascii_uppercase())
            .any(|m| m.as_str() == title_id)
    };
    let packages = paths
        .iter()
        .any(|path| extension(path, &["pkg", "fpkg", "ffpkg"]));
    let images = paths
        .iter()
        .copied()
        .filter(|path| extension(path, &["exfat", "ffpfsc"]))
        .collect::<Vec<_>>();
    let mut reason = Some("layout_requires_review");
    let mut format = None;
    let mut subtype = None;
    let mut asset_compression = None;
    let mut companions = BTreeSet::new();
    if let [image] = images.as_slice()
        && content.len() == 1
        && content.contains(image)
    {
        if matches_title(image) {
            format = Some(if extension(image, &["exfat"]) {
                "exFAT"
            } else {
                "FFPFSC"
            });
            reason = None;
        } else {
            reason = Some("title_identity_requires_review");
        }
    } else if images.is_empty() && title_id.starts_with("PPSA") {
        let roots: Vec<_> = paths
            .iter()
            .filter_map(|path| {
                let root = path.strip_suffix("eboot.bin")?;
                (root.is_empty() || root.ends_with('/')).then_some(root)
            })
            .filter(|root| paths.contains(format!("{root}sce_sys/param.json").as_str()))
            .collect();
        static BACKPORT: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?i)^backports?(?:[ _(-][^/]*)?$").unwrap());
        static FAKELIB: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^fakelib/[A-Za-z0-9_.-]+\.sprx$").unwrap());
        let fake_roots: HashSet<_> = paths
            .iter()
            .filter_map(|path| path.split_once('/'))
            .filter_map(|(root, rest)| FAKELIB.is_match(rest).then_some(root))
            .collect();
        if let [root] = roots.as_slice()
            && matches_title(root)
            && content.iter().all(|path| {
                if path.starts_with(root) {
                    return true;
                }
                let Some((label, relative)) = path.split_once('/') else {
                    return false;
                };
                let valid = BACKPORT.is_match(label)
                    && !TITLES.is_match(&label.to_ascii_uppercase())
                    && paths.contains(format!("{label}/eboot.bin").as_str())
                    && fake_roots.contains(label)
                    && extension(relative, &["bin", "prx", "sprx", "index"])
                    && (paths.contains(format!("{root}{relative}").as_str())
                        || relative == "ampr_emu.index"
                        || FAKELIB.is_match(relative));
                if valid {
                    companions.insert(format!("{label}/"));
                }
                valid
            })
        {
            format = Some("Game folder");
            reason = None;
            static ZSTD: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r"(?i)^ampr_zstd(?:-[0-9]+)?\.pak$").unwrap());
            if paths.contains(format!("{root}ampr_emu.index").as_str())
                && paths.iter().any(|path| {
                    path.get(root.len()..)
                        .is_some_and(|name| ZSTD.is_match(name))
                        && path
                            .get(..root.len())
                            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(root))
                })
            {
                asset_compression = Some("ZSTD");
            } else if paths.iter().any(|path| extension(path, &["lz4"])) {
                subtype = Some("LZ4");
            }
        }
    }
    if packages && format.is_none() {
        reason = Some("package_type_requires_review");
    }
    let mut result = json!({"format": format, "contentFormat": subtype, "reason": reason,
        "regularFiles": files.len(), "extractedBytes": total, "files": files, "complete": true});
    if ignored > 0 {
        result["ignoredMetadataFiles"] = json!(ignored);
    }
    if let Some(algorithm) = asset_compression {
        result["assetCompression"] = json!(algorithm);
    }
    if format.is_some() && !companions.is_empty() {
        result["companionRoots"] = json!(companions);
        result["companionCompatibilityVerified"] = json!(false);
    }
    Ok(result)
}

pub fn extension(path: &str, wanted: &[&str]) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, suffix)| wanted.iter().any(|s| suffix.eq_ignore_ascii_case(s)))
}
