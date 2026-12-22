use super::range::{Archive, Limits, Part, Source};
use super::{Compression, inspect};
use anyhow::Result;
use std::ops::Range;
use std::time::Duration;

struct Fixture {
    data: Vec<u8>,
    reads: Vec<Range<u64>>,
}

impl Source for Fixture {
    fn fetch(&mut self, spans: &[Range<u64>], _: Option<&str>, _: Duration) -> Result<Vec<Part>> {
        self.reads.extend_from_slice(spans);
        Ok(spans
            .iter()
            .map(|span| Part {
                data: self.data[span.start as usize..span.end as usize].to_vec(),
                etag: Some("\"fixture\"".into()),
                modified: None,
            })
            .collect())
    }
}

fn limits() -> Limits {
    Limits {
        bytes: 1024 * 1024,
        requests: 256,
        seconds: 15,
        block: 0,
        retries: 0,
        prefetch: true,
    }
}

fn number(mut value: u64) -> Vec<u8> {
    let mut encoded = Vec::new();
    while value >= 128 {
        encoded.push(value as u8 | 128);
        value >>= 7;
    }
    encoded.push(value as u8);
    encoded
}

fn rar5_header(body: &[u8]) -> Vec<u8> {
    let mut header = number(body.len() as u64);
    header.extend(body);
    let mut result = crc32fast::hash(&header).to_le_bytes().to_vec();
    result.extend(header);
    result
}

fn rar5_entry(path: &str, payload: usize, kind: u8) -> Vec<u8> {
    let mut body = vec![kind, 2];
    body.extend(number(payload as u64));
    body.push(0);
    body.extend(number(payload as u64));
    body.extend([0, 0, 0]);
    body.extend(number(path.len() as u64));
    body.extend(path.as_bytes());
    rar5_header(&body)
}

fn rar5_quick_open() -> (Fixture, usize, Range<u64>) {
    let file = rar5_entry("PPSA12345.exfat", 100_000, 2);
    let mut relative_offset = 200_000;
    let main = loop {
        let mut locator = vec![1, 1];
        locator.extend(number(relative_offset));
        let mut extra = number(locator.len() as u64);
        extra.extend(locator);
        let mut main = vec![1, 1, extra.len() as u8, 0];
        main.extend(extra);
        let main = rar5_header(&main);
        let next = (main.len() + file.len() + 100_000) as u64;
        if relative_offset == next {
            break main;
        }
        relative_offset = next;
    };
    let mut data = orbit_archive::RAR5_SIGNATURE.to_vec();
    data.extend(main);
    let file_pos = data.len();
    data.extend(&file);
    let payload_start = data.len() as u64;
    data.resize(data.len() + 100_000, 0x20);
    let qpos = data.len();
    let mut record = vec![0];
    record.extend(number((qpos - file_pos) as u64));
    record.extend(number(file.len() as u64));
    // The copied header should never be trusted. Its contents deliberately
    // differ while the index record itself has a valid CRC.
    record.extend(std::iter::repeat_n(0, file.len()));
    let index = rar5_header(&record);
    data.extend(rar5_entry("QO", index.len(), 3));
    data.extend(index);
    data.extend(rar5_header(&[5, 0, 0]));
    (
        Fixture {
            data,
            reads: Vec::new(),
        },
        file_pos,
        payload_start..qpos as u64,
    )
}

#[test]
fn rar5_quick_open_uses_original_headers() -> Result<()> {
    let (mut fixture, _, payload) = rar5_quick_open();
    let size = fixture.data.len() as u64;
    let mut fp = Archive::new(&mut fixture, size, limits());
    let result = inspect(&mut fp, "PPSA12345", Compression::All, None, false)?;
    assert_eq!(result["format"], "exFAT");
    assert_eq!(result["quickOpenPrefetch"]["used"], true);
    assert_eq!(result["quickOpenPrefetch"]["indexRecords"], 1);
    assert!(
        fixture
            .reads
            .iter()
            .all(|r| r.end <= payload.start || r.start >= payload.end)
    );

    // Adjacent hits cover the prefix. Split at the cached island when
    // requests allow it, and never spend the traversal reserve.
    let (mut fixture, file_pos, _) = rar5_quick_open();
    let mut fp = Archive::new(&mut fixture, size, limits());
    let start = file_pos as u64;
    for offset in [0, 2, 6] {
        fp.read(start + offset, 2, false)?;
    }
    let header = [start..start + 10];
    let split = [start + 4..start + 6, start + 8..start + 10];
    fp.limits.bytes = fp.progress.bytes + 65536 + 4;
    fp.limits.requests = fp.progress.requests + 8 + 2;
    assert_eq!(super::quick_open::plan(&fp, &header)?.unwrap(), split);
    fp.limits.requests -= 1;
    assert!(super::quick_open::plan(&fp, &header)?.is_none());
    fp.limits.bytes += 2;
    assert_eq!(
        super::quick_open::plan(&fp, &header)?.unwrap(),
        [start + 4..start + 10]
    );
    fp.limits.requests += 1;
    fp.prefetch(&split)?;
    assert!(super::quick_open::plan(&fp, &header)?.unwrap().is_empty());
    assert_eq!(&fixture.reads[3..], &split);

    let (mut fixture, file_pos, _) = rar5_quick_open();
    fixture.data[file_pos] ^= 1;
    let size = fixture.data.len() as u64;
    let mut fp = Archive::new(&mut fixture, size, limits());
    let error = inspect(&mut fp, "PPSA12345", Compression::All, None, false).unwrap_err();
    assert_eq!(error.to_string(), "invalid_rar_headers");
    Ok(())
}

fn seven_number(value: u64) -> Vec<u8> {
    let mut bytes = vec![0xff];
    bytes.extend(value.to_le_bytes());
    bytes
}

fn stored_seven(path: &str, payload: &[u8]) -> Fixture {
    let size = seven_number(payload.len() as u64);
    let mut header = vec![1, 4, 6, 0, 1, 9];
    header.extend(&size);
    header.extend([0, 7, 11, 1, 0, 1, 1, 0, 12]);
    header.extend(&size);
    header.extend([0, 8, 0, 0, 5, 1, 17]);
    let name: Vec<_> = path
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    header.extend(seven_number((name.len() + 1) as u64));
    header.push(0);
    header.extend(name);
    header.extend([0, 0]);
    let mut start = (payload.len() as u64).to_le_bytes().to_vec();
    start.extend((header.len() as u64).to_le_bytes());
    start.extend(crc32fast::hash(&header).to_le_bytes());
    let mut data = orbit_archive::SEVEN_SIGNATURE.to_vec();
    data.extend([0, 4]);
    data.extend(crc32fast::hash(&start).to_le_bytes());
    data.extend(start);
    data.extend(payload);
    data.extend(header);
    Fixture {
        data,
        reads: Vec::new(),
    }
}

#[test]
fn seven_zip_reads_fixed_headers_and_rejects_unsafe_members() -> Result<()> {
    // seven zip reads only fixed package headers
    {
        let mut pkg = vec![0; 0x10300];
        pkg[..4].copy_from_slice(b"\x7fFIH");
        pkg[0x10..0x18].copy_from_slice(&0x10000_u64.to_le_bytes());
        pkg[0x18..0x20].copy_from_slice(&0x20_u64.to_le_bytes());
        pkg[0x58..0x60].copy_from_slice(&0x10020_u64.to_le_bytes());
        pkg[0x10020..0x10024].copy_from_slice(b"\x7fCNT");
        let id = b"UP0001-PPSA12345_00-FIXTURE";
        pkg[0x10060..0x10060 + id.len()].copy_from_slice(id);
        let mut fixture = stored_seven("PPSA12345.pkg", &pkg);
        let size = fixture.data.len() as u64;
        let mut fp = Archive::new(&mut fixture, size, limits());
        let result = inspect(&mut fp, "PPSA12345", Compression::All, None, true)?;
        assert_eq!(result["format"], "FPKG");
        assert_eq!(
            result["packageHeaders"][0]["completeIntegrityTested"],
            false
        );
        assert_eq!(fixture.reads[..2], [0..8, 8..32]);
        assert_eq!(fixture.reads[2], 32 + pkg.len() as u64..size);
        assert_eq!(fixture.reads[3..], [32..32 + 0xa8, 0x10040..0x100b0]);
    }
    // seven zip rejects invalid headers and unsafe members
    {
        let mut fixture = stored_seven("../PPSA12345.exfat", &[0]);
        let size = fixture.data.len() as u64;
        let mut fp = Archive::new(&mut fixture, size, limits());
        assert_eq!(
            inspect(&mut fp, "PPSA12345", Compression::All, None, false)
                .unwrap_err()
                .to_string(),
            "unsafe_path"
        );
        fixture.data[32 + 1] ^= 1;
        let mut fp = Archive::new(&mut fixture, size, limits());
        assert_eq!(
            inspect(&mut fp, "PPSA12345", Compression::All, None, false)
                .unwrap_err()
                .to_string(),
            "invalid_7z_next_crc"
        );

        let mut trailing_bytes = stored_seven("PPSA12345.exfat", &[0]);
        trailing_bytes.data.push(0);
        let mut missing_start = stored_seven("PPSA12345.exfat", &[0]);
        missing_start.data[8..32].fill(0);
        let mut oversized = stored_seven("PPSA12345.exfat", &[0]);
        let declared_size = 64 * 1024 * 1024 + 1_u64;
        oversized.data[20..28].copy_from_slice(&declared_size.to_le_bytes());
        let crc = crc32fast::hash(&oversized.data[12..32]);
        oversized.data[8..12].copy_from_slice(&crc.to_le_bytes());
        let trailing_size = trailing_bytes.data.len() as u64;
        let missing_size = missing_start.data.len() as u64;
        for (fixture, size, expected) in [
            (
                &mut trailing_bytes,
                trailing_size,
                "invalid_7z_header_bounds",
            ),
            (&mut missing_start, missing_size, "invalid_7z_start_crc"),
            (
                &mut oversized,
                33 + declared_size,
                "invalid_7z_header_bounds",
            ),
        ] {
            let mut fp = Archive::new(fixture, size, limits());
            let error = inspect(&mut fp, "PPSA12345", Compression::All, None, false).unwrap_err();
            assert_eq!(error.to_string(), expected);
            assert_eq!(fixture.reads, [0..8, 8..32]);
        }
    }
    Ok(())
}

#[test]
fn seven_zip_header_budget_blocks_fetches_but_allows_cached_reads() {
    let size = stored_seven("PPSA12345.exfat", &[0]).data.len() as u64;
    let mut request_cap = limits();
    request_cap.requests = 2;
    let mut byte_cap = limits();
    // Inspection skips the one-byte payload. Give it one byte fewer than the headers need.
    byte_cap.bytes = size - 2;
    for cap in [request_cap, byte_cap] {
        let mut fixture = stored_seven("PPSA12345.exfat", &[0]);
        let mut fp = Archive::new(&mut fixture, size, cap);
        let error = inspect(&mut fp, "PPSA12345", Compression::All, None, false).unwrap_err();
        assert_eq!(error.to_string(), "archive_request_or_byte_budget");
        assert_eq!(
            fp.read(0, 6, false).unwrap(),
            orbit_archive::SEVEN_SIGNATURE
        );
        assert_eq!(fixture.reads, [0..8, 8..32]);
    }
}
