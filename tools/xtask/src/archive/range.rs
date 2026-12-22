use anyhow::{Result, anyhow, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::time::{Duration, Instant};

pub struct Part {
    pub data: Vec<u8>,
    pub etag: Option<String>,
    pub modified: Option<String>,
}

pub struct Progress {
    pub bytes: u64,
    pub requests: usize,
    pub retries: usize,
}

pub trait Source {
    fn fetch(
        &mut self,
        spans: &[Range<u64>],
        etag: Option<&str>,
        time_left: Duration,
    ) -> Result<Vec<Part>>;

    fn progress(&mut self, _progress: &Progress, _phase: &str) -> Result<()> {
        Ok(())
    }
}

impl Source for File {
    fn fetch(&mut self, spans: &[Range<u64>], _: Option<&str>, _: Duration) -> Result<Vec<Part>> {
        spans
            .iter()
            .map(|span| {
                self.seek(SeekFrom::Start(span.start))?;
                let mut data = vec![0; (span.end - span.start) as usize];
                self.read_exact(&mut data)?;
                Ok(Part {
                    data,
                    etag: None,
                    modified: None,
                })
            })
            .collect()
    }
}

pub struct Limits {
    pub bytes: u64,
    pub requests: usize,
    pub seconds: u64,
    pub block: u64,
    pub retries: usize,
    pub prefetch: bool,
}

pub struct Archive<'a> {
    pub size: u64,
    pub limits: Limits,
    pub progress: Progress,
    pub evidence: Vec<Value>,
    stop: Instant,
    source: &'a mut dyn Source,
    etag: Option<String>,
    modified: Option<String>,
    cache: BTreeMap<u64, Vec<u8>>,
}

impl<'a> Archive<'a> {
    pub fn new(source: &'a mut dyn Source, size: u64, limits: Limits) -> Self {
        let stop = Instant::now() + Duration::from_secs(limits.seconds);
        Self {
            size,
            limits,
            progress: Progress {
                bytes: 0,
                requests: 0,
                retries: 0,
            },
            stop,
            source,
            etag: None,
            modified: None,
            cache: BTreeMap::new(),
            evidence: Vec::new(),
        }
    }

    pub fn time_left(&self) -> Result<Duration> {
        self.stop
            .checked_duration_since(Instant::now())
            .ok_or_else(|| anyhow!("archive_inspection_time_budget"))
    }

    fn cached(&self, start: u64) -> Option<(u64, &[u8])> {
        self.cache
            .range(..=start)
            .rev()
            .take_while(|(offset, _)| start - **offset < 1024 * 1024)
            .find(|(offset, bytes)| start - **offset < bytes.len() as u64)
            .map(|(offset, bytes)| (*offset, bytes.as_slice()))
    }

    fn fetch(&mut self, spans: &[Range<u64>], phase: &str) -> Result<()> {
        let total: u64 = spans.iter().map(|span| span.end - span.start).sum();
        let mut result = None;
        for attempt in 0..=self.limits.retries {
            let remaining = self.time_left()?;
            ensure!(
                self.progress.requests + spans.len() <= self.limits.requests
                    && total <= self.limits.bytes - self.progress.bytes,
                "archive_request_or_byte_budget"
            );
            self.progress.requests += spans.len();
            self.progress.bytes += total;
            if attempt > 0 {
                self.progress.retries += 1;
                self.source
                    .progress(&self.progress, "retrying archive headers")?;
            } else if spans.len() > 1 || self.progress.requests % 16 == 0 {
                self.source.progress(&self.progress, phase)?;
            }
            match self.source.fetch(spans, self.etag.as_deref(), remaining) {
                Ok(parts) => {
                    result = Some(parts);
                    break;
                }
                Err(error)
                    if error.to_string() == "network_request_failed"
                        && attempt < self.limits.retries =>
                {
                    let delay = Duration::from_secs([2, 5][attempt]);
                    ensure!(self.time_left()? > delay, "archive_inspection_time_budget");
                    std::thread::sleep(delay);
                }
                Err(error) => return Err(error),
            }
        }
        self.time_left()?;
        let result = result.ok_or_else(|| anyhow!("incomplete_range_batch"))?;
        ensure!(result.len() == spans.len(), "incomplete_range_batch");
        for (span, part) in spans.iter().zip(result) {
            ensure!(
                part.data.len() as u64 == span.end - span.start,
                "incomplete_range_read"
            );
            ensure!(
                (self.etag.is_none() || self.etag == part.etag)
                    && (self.modified.is_none() || self.modified == part.modified),
                "remote_file_changed"
            );
            if part
                .etag
                .as_ref()
                .is_some_and(|etag| !etag.starts_with("W/"))
            {
                self.etag = part.etag;
            }
            if part.modified.is_some() {
                self.modified = part.modified;
            }
            self.evidence.push(json!({"start": span.start, "end": span.end - 1, "sha256": format!("{:x}", Sha256::digest(&part.data))}));
            self.cache.insert(span.start, part.data);
        }
        Ok(())
    }

    pub fn read(&mut self, start: u64, length: u64, read_ahead: bool) -> Result<Vec<u8>> {
        ensure!(
            start <= self.size && length <= self.size - start,
            "archive_read_out_of_bounds"
        );
        ensure!(length <= self.limits.bytes, "archive_parser_oversized_read");
        let mut data = Vec::with_capacity(length as usize);
        let mut pos = start;
        let end = start + length;
        while pos < end {
            self.time_left()?;
            if let Some((offset, bytes)) = self.cached(pos) {
                let local = (pos - offset) as usize;
                let count = (end - pos).min((bytes.len() - local) as u64) as usize;
                data.extend_from_slice(&bytes[local..local + count]);
                pos += count as u64;
            } else {
                let requested = (end - pos).min(65536);
                let budget = self.limits.bytes - self.progress.bytes;
                let length = if read_ahead {
                    requested.max(self.limits.block.min(budget))
                } else {
                    requested
                };
                let next = self
                    .cache
                    .range(pos..)
                    .next()
                    .map_or(self.size, |(offset, _)| *offset);
                self.fetch(
                    &[pos..(pos + length.min(next - pos))],
                    "reading archive headers",
                )?;
            }
        }
        Ok(data)
    }

    pub(super) fn uncovered(&self, spans: &[Range<u64>]) -> Result<Vec<Range<u64>>> {
        let mut missing = Vec::new();
        for span in spans {
            ensure!(
                span.start < span.end && span.end <= self.size && span.end - span.start <= 65536,
                "invalid_prefetch_range"
            );
            let mut pos = span.start;
            while pos < span.end {
                if let Some((offset, bytes)) = self.cached(pos) {
                    pos = offset + bytes.len() as u64;
                } else {
                    let end = self
                        .cache
                        .range(pos..span.end)
                        .next()
                        .map_or(span.end, |(&offset, _)| offset);
                    missing.push(pos..end);
                    pos = end;
                }
            }
        }
        Ok(missing)
    }

    pub(super) fn prefetch(&mut self, spans: &[Range<u64>]) -> Result<usize> {
        for batch in spans.chunks(8) {
            self.fetch(batch, "prefetching original headers")?;
        }
        Ok(spans.len())
    }
}
