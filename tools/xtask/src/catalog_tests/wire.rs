use super::*;
use flate2::{Compression, write::GzEncoder};
use orbit_archive::catalog_wire::{self, Header, PART_NAMES as NAMES};

pub(super) fn varint(bytes: &mut Vec<u8>, mut value: u64) {
    while value >= 128 {
        bytes.push((value as u8 & 127) | 128);
        value >>= 7;
    }
    bytes.push(value as u8);
}

pub(crate) fn integer(bytes: &mut Vec<u8>, tag: u64, value: u64) {
    varint(bytes, tag * 8);
    varint(bytes, value);
}

pub(crate) fn string(bytes: &mut Vec<u8>, tag: u64, value: impl AsRef<[u8]>) {
    let value = value.as_ref();
    varint(bytes, tag * 8 + 2);
    varint(bytes, value.len() as u64);
    bytes.extend(value);
}

fn package_bytes(header: &[u8], rows: &[Vec<u8>], expected: &Header) -> Result<Vec<u8>> {
    let mut message = Vec::new();
    string(&mut message, 1, header);
    for row in rows {
        string(&mut message, 2, row);
    }
    let mut original = rows.iter();
    catalog_wire::visit_package(&message, expected, rows.len(), |row| {
        original.next().is_some_and(|value| value == row)
    })?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&message)?;
    Ok(encoder.finish()?)
}

pub(crate) struct WireArchives {
    manifest: Value,
    pub files: [Vec<u8>; 4],
}

impl WireArchives {
    pub fn new(
        revision: u64,
        packages: [&[Vec<u8>]; 4],
        indexes: usize,
        release_links: usize,
        addon_links: usize,
    ) -> Result<Self> {
        let source_hash = "1".repeat(64);
        let mut header = Vec::new();
        integer(&mut header, 1, 1);
        string(&mut header, 2, &source_hash);
        integer(&mut header, 3, revision);
        let expected = Header {
            revision: revision.try_into()?,
            probes: 0,
            source_hash: &source_hash,
        };
        let mut result = Self {
            manifest: json!({
                "schemaVersion": 1, "sourceManifestSha256": source_hash,
                "packagedAtUnixSeconds": revision, "probeRecords": 0,
                "counts": {
                    "games": packages[0].len(), "releaseLocationGroups": packages[1].len(),
                    "addons": packages[2].len(), "franchises": packages[3].len(),
                    "releaseLinks": release_links, "addonLinks": addon_links, "playStationPackageIndexes": indexes
                },
            }),
            files: [
                package_bytes(&header, packages[0], &expected)?,
                package_bytes(&header, packages[1], &expected)?,
                package_bytes(&header, packages[2], &expected)?,
                package_bytes(&header, packages[3], &expected)?,
            ],
        };
        result.update_digests();
        Ok(result)
    }

    pub fn update_digests(&mut self) {
        self.manifest["files"] = NAMES
            .into_iter()
            .zip(&self.files)
            .map(|(name, file)| {
                (
                    name.to_owned(),
                    json!({"bytes": file.len(), "sha256": catalog_wire::digest(file).iter().map(|byte| format!("{byte:02x}")).collect::<String>()}),
                )
            })
            .collect::<serde_json::Map<_, _>>()
            .into();
    }

    pub fn http_files(&self) -> Vec<(String, Vec<u8>)> {
        NAMES
            .into_iter()
            .zip(&self.files)
            .map(|(name, file)| (format!("/data/{name}"), file.clone()))
            .chain(std::iter::once((
                "/data/manifest.json".into(),
                self.manifest.to_string().into_bytes(),
            )))
            .collect()
    }

    pub(super) fn serve(&self, server: &Fixture) {
        for (name, file) in NAMES.into_iter().zip(&self.files) {
            server.download(format!("/data/{name}"), Reply::new(200, file));
        }
        server.download("/data/manifest.json", Reply::json(self.manifest.clone()));
    }
}
