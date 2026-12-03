use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::{CStr, c_char};

use crate::pspkg;

use super::{
    release::{Release, text},
    remote_catalog::pspkg_platform,
    remote_metadata::{CAPACITY, mirror_metadata},
    remote_routes::LiveCatalog,
    remote_saved::provider_link_url,
};

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Metadata {
    pub(super) id: *const c_char,
    pub(super) filename: *const c_char,
    pub(super) format: *const c_char,
    pub(super) compression: *const c_char,
    pub(super) size: i64,
    pub(super) exact: bool,
}

fn cstring(raw: *const c_char, _metadata: &[Metadata]) -> &CStr {
    unsafe { CStr::from_ptr(raw) }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum EvidenceKind {
    Url,
    Declared,
    Checksum,
    ExactFile,
    NamedSize,
    VersionSize,
}

use EvidenceKind::{Checksum, Declared, ExactFile, NamedSize, Url, VersionSize};

struct Evidence<'a> {
    kind: EvidenceKind,
    route: &'a Release,
    index: usize,
    key: &'a [u8],
    format: &'a CStr,
    compression: &'a CStr,
    selector: &'a CStr,
    size: i64,
}

impl Evidence<'_> {
    fn cmp_key(&self, other: &Self) -> Ordering {
        let order = (
            self.kind,
            text(&self.route.title_id),
            text(&self.route.platform),
            self.key,
        )
            .cmp(&(
                other.kind,
                text(&other.route.title_id),
                text(&other.route.platform),
                other.key,
            ));
        if order.is_ne() {
            return order;
        }
        if self.kind == Url {
            return (self.selector, self.format, self.compression).cmp(&(
                other.selector,
                other.format,
                other.compression,
            ));
        }
        if self.kind >= Checksum {
            if self.kind <= ExactFile {
                let order = text(&self.route.remote_edition).cmp(text(&other.route.remote_edition));
                if order.is_ne() {
                    return order;
                }
            }
            let order = (self.format, self.compression).cmp(&(other.format, other.compression));
            if order.is_ne() {
                return order;
            }
            if self.kind <= ExactFile {
                let order = text(&self.route.remote_region).cmp(text(&other.route.remote_region));
                if order.is_ne() {
                    return order;
                }
            }
            return self.size.cmp(&other.size);
        }
        Ordering::Equal
    }

    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_key(other)
            .then_with(|| {
                if self.kind == Url {
                    route_rank(other.route).cmp(&route_rank(self.route))
                } else {
                    Ordering::Equal
                }
            })
            .then_with(|| self.route.id().cmp(other.route.id()))
            .then(self.index.cmp(&other.index))
    }
}

fn route_rank(r: &Release) -> u8 {
    let format = match text(&r.format).to_bytes() {
        b"FPKG" => 2,
        b"Unknown" => 0,
        _ => 1,
    };
    16 * u8::from(r.sha256[0] != 0)
        + 4 * format
        + 2 * u8::from(r.archive_password[0] != 0)
        + u8::from(text(&r.remote_catalog_id) == c"padrino")
}

pub(super) fn size_bucket(size: i64) -> i64 {
    if size < 1_000_000 {
        return size;
    }
    let step = if size < 1_000_000_000 {
        100_000
    } else {
        100_000_000
    };
    (size / step + i64::from(size % step >= step / 2)).saturating_mul(step)
}

#[unsafe(no_mangle)]
extern "C" fn orbit_remote_mirror_size_bucket(size: i64) -> i64 {
    size_bucket(size)
}

fn version(release: &Release, filename: &CStr) -> Vec<u8> {
    let raw = text(&release.remote_version).to_bytes();
    let maximum = release.remote_version.len();
    if raw.is_empty() {
        return pspkg::version(b"", filename.to_bytes(), false, maximum)
            .map_or_else(Vec::new, |version| version.as_bytes().to_vec());
    }
    let first = raw
        .iter()
        .position(|byte| !b"vV ".contains(byte))
        .unwrap_or(raw.len());
    let mut raw = &raw[first..];
    while raw.starts_with(b"0") && raw.get(1).is_some_and(u8::is_ascii_digit) {
        raw = &raw[1..];
    }
    let Some(dot) = raw.iter().position(|&byte| byte == b'.') else {
        return raw.to_vec();
    };
    if raw.len() - dot == 4 && raw.ends_with(b"0") && raw[dot + 1..].iter().all(u8::is_ascii_digit)
    {
        raw[..raw.len() - 1].to_vec()
    } else {
        raw.to_vec()
    }
}

struct Facts<'a> {
    filename: &'a CStr,
    format: &'a CStr,
    compression: &'a CStr,
    checksum: &'a CStr,
    version: Vec<u8>,
    size: i64,
    exact: bool,
}

impl<'a> Facts<'a> {
    fn new(release: &'a Release, metadata: &'a [Metadata], file: Option<&Metadata>) -> Self {
        let (name, format, compression, size, exact) =
            file.map_or((c"", c"", c"", 0, false), |f| {
                (
                    cstring(f.filename, metadata),
                    cstring(f.format, metadata),
                    cstring(f.compression, metadata),
                    f.size,
                    f.exact,
                )
            });
        let filename = if !name.is_empty() {
            name
        } else if release.filename[0] != 0 {
            text(&release.filename)
        } else if !release.remote_filename_synthetic {
            text(&release.remote_filename)
        } else {
            c""
        };
        Self {
            filename,
            format: if format.is_empty() {
                text(&release.format)
            } else {
                format
            },
            compression: if name.is_empty() {
                text(&release.compression)
            } else {
                compression
            },
            checksum: text(&release.sha256),
            version: version(release, filename),
            size: if release.size > 0 {
                release.size
            } else if size > 0 {
                size
            } else {
                release.display_size
            },
            exact: release.size > 0 || (exact && size > 0),
        }
    }

    fn evidence(
        &'a self,
        route: &'a Release,
        url: &'a CStr,
        index: usize,
        out: &mut Vec<Evidence<'a>>,
    ) {
        if pspkg_platform(text(&route.remote_catalog_id)).is_some() {
            return;
        }
        let mut add = |kind, key: &'a [u8], selector, size| {
            out.push(Evidence {
                kind,
                route,
                index,
                key,
                format: self.format,
                compression: self.compression,
                selector,
                size,
            });
        };
        let filename = self.filename.to_bytes();
        let url = url.to_bytes();
        let selector = if url.starts_with(b"https://archive.org/details/")
            && !route.remote_filename_synthetic
        {
            text(&route.remote_filename)
        } else {
            c""
        };
        if !url.is_empty() {
            add(Url, url, selector, 0);
        }
        if route.mirror_key[0] != 0 {
            add(Declared, text(&route.mirror_key).to_bytes(), c"", 0);
        }
        if !self.checksum.is_empty() {
            add(Checksum, self.checksum.to_bytes(), c"", self.size);
        } else if self.exact && !filename.is_empty() {
            add(ExactFile, filename, c"", self.size);
        }
        if self.size > 0 && !matches!(self.format.to_bytes(), b"" | b"Unknown") {
            let size = size_bucket(self.size);
            if !filename.is_empty() {
                add(NamedSize, filename, c"", size);
            }
            if !self.version.is_empty() {
                add(VersionSize, &self.version, c"", size);
            }
        }
    }
}

struct Group<'a> {
    parent: usize,
    alias: Option<usize>,
    checksum: &'a CStr,
    version: &'a [u8],
    size: i64,
    exact: bool,
    shared: bool,
}

fn root(groups: &mut [Group<'_>], mut index: usize) -> usize {
    while groups[index].parent != index {
        let parent = groups[index].parent;
        groups[index].parent = groups[parent].parent;
        index = groups[index].parent;
    }
    index
}

fn conflict(a: &Group<'_>, b: &Group<'_>) -> bool {
    let size_conflict = if a.exact && b.exact {
        a.size != b.size
    } else {
        size_bucket(a.size) != size_bucket(b.size)
    };
    (a.size != 0 && b.size != 0 && size_conflict)
        || (!a.checksum.is_empty() && !b.checksum.is_empty() && a.checksum != b.checksum)
        || (!a.version.is_empty() && !b.version.is_empty() && a.version != b.version)
}

fn merge(groups: &mut [Group<'_>], evidence: &[Evidence<'_>]) {
    for (index, member) in evidence.iter().enumerate().skip(1) {
        let b = root(groups, member.index);
        for anchor in &evidence[..index] {
            let a = root(groups, anchor.index);
            if conflict(&groups[a], &groups[b]) {
                continue;
            }
            if member.kind == Url {
                groups[member.index].alias = Some(anchor.index);
            }
            if a != b {
                groups[b].parent = a;
                groups[a].shared = true;
                if groups[a].size == 0 || (!groups[a].exact && groups[b].exact) {
                    groups[a].size = groups[b].size;
                    groups[a].exact = groups[b].exact;
                }
                if groups[a].checksum.is_empty() {
                    groups[a].checksum = groups[b].checksum;
                }
                if groups[a].version.is_empty() {
                    groups[a].version = groups[b].version;
                }
            }
            break;
        }
    }
}

#[derive(Default)]
struct Assignment {
    group: [c_char; 24],
    alias: [c_char; 24],
}

fn group_assignments(
    rows: &[Release],
    metadata: &[Metadata],
    url: impl Fn(&Release) -> &CStr,
) -> Option<Vec<Assignment>> {
    let mut files = HashMap::new();
    files.try_reserve(metadata.len()).ok()?;
    for file in metadata {
        files.insert(cstring(file.id, metadata), file);
    }
    let mut facts = Vec::new();
    facts.try_reserve_exact(rows.len()).ok()?;
    facts.extend(
        rows.iter()
            .map(|row| Facts::new(row, metadata, files.get(row.id()).copied())),
    );
    let mut groups = Vec::new();
    groups.try_reserve_exact(rows.len()).ok()?;
    groups.extend(facts.iter().enumerate().map(|(index, row)| Group {
        parent: index,
        alias: None,
        checksum: row.checksum,
        version: &row.version,
        size: row.size,
        exact: row.exact,
        shared: false,
    }));
    let mut evidence = Vec::new();
    evidence
        .try_reserve_exact(rows.len().checked_mul(5)?)
        .ok()?;
    for (index, (route, facts)) in rows.iter().zip(&facts).enumerate() {
        facts.evidence(route, url(route), index, &mut evidence);
    }
    evidence.sort_unstable_by(Evidence::cmp);
    let mut start = 0;
    while start < evidence.len() {
        let end = (start + 1..evidence.len())
            .find(|&index| evidence[start].cmp_key(&evidence[index]).is_ne())
            .unwrap_or(evidence.len());
        merge(&mut groups, &evidence[start..end]);
        start = end;
    }

    let mut assignments = Vec::new();
    assignments.try_reserve_exact(rows.len()).ok()?;
    for index in 0..rows.len() {
        let root = root(&mut groups, index);
        let assignment = if groups[root].shared {
            Assignment {
                group: rows[root].id,
                alias: groups[index].alias.map_or([0; 24], |alias| rows[alias].id),
            }
        } else {
            Assignment::default()
        };
        assignments.push(assignment);
    }
    Some(assignments)
}

pub(super) fn rebuild_mirrors_locked() -> bool {
    let catalog = LiveCatalog;
    let (data, count) = catalog.storage();
    if count == 0 {
        return false;
    }
    let mut metadata = [std::mem::MaybeUninit::<Metadata>::uninit(); CAPACITY];
    let assignments = unsafe {
        let initialized = mirror_metadata(&mut metadata);
        let metadata =
            std::slice::from_raw_parts(metadata.as_ptr().cast::<Metadata>(), initialized);
        group_assignments(catalog.rows(), metadata, |route| {
            CStr::from_ptr(provider_link_url(route))
        })
    };
    let mut changed = false;
    let rows = unsafe { std::slice::from_raw_parts_mut(data, count) };
    for (index, route) in rows.iter_mut().enumerate() {
        let fallback = Assignment::default();
        let assignment = assignments
            .as_ref()
            .map_or(&fallback, |assignments| &assignments[index]);
        changed |= text(&route.remote_group) != text(&assignment.group)
            || text(&route.remote_alias) != text(&assignment.alias);
        route.remote_group = assignment.group;
        route.remote_alias = assignment.alias;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_urls_choose_the_best_alias_and_incompatible_files_stay_separate() {
        use super::super::release::set;

        let row = |id: &[u8], url: &[u8], size, format: &[u8]| {
            let mut row = Release::empty();
            set(&mut row.id, id);
            set(&mut row.url, url);
            set(&mut row.title_id, b"PPSA12345");
            set(&mut row.format, format);
            set(&mut row.mirror_key, b"shared-input");
            row.size = size;
            row
        };
        let routes = [
            row(b"pkg", b"https://example/a", 1_000_000, b"FPKG"),
            row(b"alias", b"https://example/a", 1_000_000, b"FPKG"),
            row(b"alternate", b"https://example/b", 1_000_000, b"FPKG"),
            row(b"different-size", b"https://example/c", 1_000_001, b"FPKG"),
        ];
        let result = group_assignments(&routes, &[], |row| text(&row.url)).unwrap();
        assert_eq!(text(&result[0].alias), c"alias");
        assert_eq!(text(&result[1].alias), c"");
        assert_eq!(text(&result[0].group), c"alias");
        assert_eq!(text(&result[2].group), c"alias");
        assert_eq!(text(&result[3].group), c"");
    }

    #[test]
    fn mirror_sizes_round_and_disagree_at_the_right_boundaries() {
        // approximate sizes round to decimal tenths
        {
            assert_eq!(size_bucket(999_999), 999_999);
            assert_eq!(size_bucket(1_049_999), 1_000_000);
            assert_eq!(size_bucket(1_050_000), 1_100_000);
            assert_eq!(size_bucket(1_050_000_000), 1_100_000_000);
        }
        // exact and approximate mirror evidence disagree at different boundaries
        {
            let a = Group {
                parent: 0,
                alias: None,
                checksum: c"",
                version: b"1.25",
                size: 1_000_000,
                exact: true,
                shared: false,
            };
            let mut b = Group {
                parent: 1,
                alias: None,
                checksum: c"",
                version: b"1.25",
                size: 1_049_999,
                exact: false,
                shared: false,
            };
            assert!(!conflict(&a, &b));
            b.exact = true;
            assert!(conflict(&a, &b));
            b.size = a.size;
            assert!(!conflict(&a, &b));
            b.version = b"1.24";
            assert!(conflict(&a, &b));
        }
    }
}
