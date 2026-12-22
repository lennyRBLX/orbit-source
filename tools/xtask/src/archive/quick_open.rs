use anyhow::{Result, anyhow, ensure};
use serde_json::{Value, json};
use std::ops::Range;

use super::{
    bytes::Bytes,
    range::Archive,
    rar::{Key, locator, quick_open_data},
};

fn records(data: &[u8], offset: u64) -> Result<Vec<Range<u64>>> {
    let mut ranges: Vec<Range<u64>> = Vec::new();
    let mut data = Bytes::new(data);
    while !data.rest.is_empty() {
        if data.rest.len() < 16 && data.rest.iter().all(|&byte| byte == 0) {
            break;
        }
        let crc = data.u32()?;
        let crc_start = data.rest;
        let size = data.rar_int()?;
        ensure!(
            size != 0 && size <= data.rest.len() as u64,
            "index_crc_or_size"
        );
        let mut fields = Bytes::new(data.take(size as usize)?);
        ensure!(
            crc32fast::hash(&crc_start[..crc_start.len() - data.rest.len()]) == crc,
            "index_crc_or_size"
        );
        let flags = fields.rar_int()?;
        let distance = fields.rar_int()?;
        let len = fields.rar_int()?;
        let start = offset
            .checked_sub(distance)
            .ok_or_else(|| anyhow!("invalid_index_range"))?;
        ensure!(
            flags == 0
                && (1..=65536).contains(&len)
                && len as usize == fields.rest.len()
                && start >= 8
                && len <= offset - start
                && ranges.last().is_none_or(|r| r.end <= start),
            "invalid_index_range"
        );
        ranges.push(start..start + len);
        ensure!(ranges.len() <= 100_000, "too_many_index_records");
    }
    ensure!(!ranges.is_empty(), "empty_index");
    Ok(ranges)
}

fn merge(ranges: &[Range<u64>], gap: u64) -> Vec<Range<u64>> {
    let mut merged: Vec<Range<u64>> = Vec::new();
    for range in ranges {
        if let Some(last) = merged.last_mut()
            && range.start - last.end <= gap
            && range.end - last.start <= 65536
        {
            last.end = range.end;
        } else {
            merged.push(range.clone());
        }
    }
    merged
}

pub(super) fn plan(fp: &Archive<'_>, index: &[Range<u64>]) -> Result<Option<Vec<Range<u64>>>> {
    let requests = fp.limits.requests.saturating_sub(fp.progress.requests + 8);
    let bytes = fp.limits.bytes.saturating_sub(fp.progress.bytes + 65536);
    let fits = |spans: &[Range<u64>]| {
        spans.len() <= requests && spans.iter().map(|r| r.end - r.start).sum::<u64>() <= bytes
    };
    let missing = fp.uncovered(index)?;
    for gap in [1024, 4096, 16384, 65536] {
        let merged = merge(&missing, gap);
        if merged.len() > requests {
            continue;
        }
        // Prefer splitting around cached islands. Only read through one
        // when the extra seeks would consume the traversal reserve.
        let split = fp.uncovered(&merged)?;
        if fits(&split) {
            return Ok(Some(split));
        }
        if fits(&merged) {
            return Ok(Some(merged));
        }
    }
    Ok(None)
}

pub fn prefetch(
    fp: &mut Archive<'_>,
    main_start: u64,
    extra: &[u8],
    passwords: &[&str],
    key: &Key<'_>,
) -> Result<Value> {
    let index = (|| {
        let offset = main_start
            .checked_add(locator(extra)?)
            .ok_or_else(|| anyhow!("invalid_locator"))?;
        let (data, encryption) = quick_open_data(fp, main_start, offset, key)?;
        let Some(encryption) = encryption else {
            return records(&data, offset);
        };
        let mut decrypted = Vec::with_capacity(data.len());
        for password in passwords {
            decrypted.clear();
            decrypted.extend_from_slice(&data);
            encryption.decrypt(fp, password, &mut decrypted)?;
            if let Ok(index) = records(&decrypted, offset) {
                return Ok(index);
            }
        }
        Err(anyhow!("index_password_unavailable"))
    })();
    let index = match index {
        Ok(index) => index,
        Err(error) => {
            let code = error.to_string();
            if !matches!(
                code.as_str(),
                "invalid_rar_headers"
                    | "invalid_rar_extra"
                    | "truncated_archive_header"
                    | "oversized_rar_integer"
                    | "index_crc_or_size"
                    | "invalid_index_range"
                    | "too_many_index_records"
                    | "invalid_locator"
                    | "unsupported_index"
                    | "unsupported_index_encryption"
                    | "not_present"
                    | "index_password_unavailable"
                    | "empty_index"
                    | "archive_parser_oversized_read"
                    | "invalid_rar_data_bounds"
                    | "unknown_extracted_size"
                    | "invalid_rar_filename"
                    | "split_entry"
            ) {
                return Err(error);
            }
            return Ok(json!({"used": false, "reason": code}));
        }
    };
    if let Some(spans) = plan(fp, &index)? {
        let fetched = fp.prefetch(&spans)?;
        return Ok(
            json!({"used": true, "indexRecords": index.len(), "prefetchRequests": fetched,
                "originalHeadersVerifiedBy": "Full standard-header traversal; index copies are never trusted"}),
        );
    }
    Ok(json!({"used": false, "reason": "index_prefetch_budget"}))
}
