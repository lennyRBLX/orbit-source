//! Install a downloaded PKG without needing its size free a second time.
//!
//! The PS5 installer always writes its own copy of a package
//! (`/user/app/<title>/app.pkg`). Installing a package already on the drive
//! would need its whole size free again. Orbit instead hands the file to the
//! installer as a stream (like a link installation) and, once the drive runs
//! low, gives up the parts of the file the installer has already read.
//!
//! The file is divided into fixed chunks. Freeing a chunk moves the file's
//! last physical chunk into its place and shortens the file, so the space
//! returns to the drive at once without rewriting the rest. A map from package
//! chunk to file position keeps every remaining byte readable.
//!
//! Nothing is freed until the installer has read past a chunk by a safety
//! margin, the drive is actually low, and the drive's free space has been seen
//! shrinking as the installer writes (the installer writes to this drive).
//! Before the first chunk is freed the file is renamed so nothing else takes
//! it for an intact package. Until then it stays untouched: an installation
//! that ShadowMountPlus or the PS5 refuses or interrupts early leaves the
//! package as it was.

use std::ffi::CStr;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use super::package_stream::RangeSource;

/// The installer's ranges are at most 4 MiB.
const RANGE_LIMIT: i64 = 4 * 1024 * 1024;
/// Bytes moved per read and write while freeing a chunk.
const COPY_PIECE: usize = 8 * 1024 * 1024;

/// How freeing behaves. `DEFAULT` on the PS5; tests use small sizes.
#[derive(Clone, Copy, Debug)]
pub(super) struct Config {
    /// The unit freed at once.
    pub(super) chunk: i64,
    /// Keep at least this much free on the drive.
    pub(super) reserve: u64,
    /// Never free bytes closer than this behind where the installer reads.
    pub(super) lag: i64,
    /// Bytes served before the drive's free space can show the installer
    /// writes to it.
    pub(super) confirm_after: i64,
    /// A read position not advanced for this long no longer holds chunks back.
    pub(super) idle: Duration,
}

impl Config {
    pub(super) const DEFAULT: Self = Self {
        chunk: 32 * 1024 * 1024,
        reserve: 4 * 1024 * 1024 * 1024,
        lag: 256 * 1024 * 1024,
        confirm_after: 256 * 1024 * 1024,
        idle: Duration::from_secs(120),
    };
}

/// The drive's free bytes, `None` when it can't be read.
pub(super) trait Space {
    fn free(&mut self) -> Option<u64>;
}

/// Free space of the drive holding an open file.
pub(super) struct DriveSpace(pub(super) std::os::fd::RawFd);

impl Space for DriveSpace {
    fn free(&mut self) -> Option<u64> {
        super::fs::available(self.0).ok()
    }
}

/// One place the installer reads in order (it reads the start of the body
/// and a few regions near the end at the same time).
#[derive(Clone, Copy, Debug)]
struct Cursor {
    end: i64,
    seen: Instant,
}

/// A request continues a cursor when it starts this close to the cursor's
/// end. The installer keeps up to four ranges outstanding, answered in any order.
const CONTINUES: i64 = 16 * 1024 * 1024;
const CURSOR_LIMIT: usize = 16;

pub(super) struct Reclaim<S: Space> {
    file: File,
    total: i64,
    config: Config,
    space: S,
    /// Package chunk -> its position in the file, `None` once freed.
    map: Vec<Option<u32>>,
    /// File position -> the package chunk stored there.
    slots: Vec<u32>,
    cursors: Vec<Cursor>,
    /// Ranges of each chunk the installer has read, merged; emptied once the
    /// whole chunk has been read.
    covered: Vec<Vec<(i64, i64)>>,
    /// Every byte of the chunk has been read at least once.
    read: Vec<bool>,
    out: Vec<u8>,
    served: i64,
    /// Free space when the first range was served.
    free_at_start: Option<u64>,
    /// The installer writes to the drive holding the file.
    same_drive: bool,
    /// Called once before the first chunk is freed; false forbids freeing.
    before_freeing: Option<Box<dyn FnMut() -> bool + Send>>,
    freeing_allowed: bool,
    freed: u64,
}

impl<S: Space> Reclaim<S> {
    pub(super) fn new(
        file: File,
        total: i64,
        config: Config,
        space: S,
        before_freeing: Box<dyn FnMut() -> bool + Send>,
    ) -> Option<Self> {
        if total <= 0 || config.chunk <= 0 || config.chunk % RANGE_LIMIT != 0 {
            return None;
        }
        let count = usize::try_from((total + config.chunk - 1) / config.chunk).ok()?;
        u32::try_from(count).ok()?;
        Some(Self {
            file,
            total,
            config,
            space,
            map: (0..count as u32).map(Some).collect(),
            slots: (0..count as u32).collect(),
            cursors: Vec::new(),
            covered: vec![Vec::new(); count],
            read: vec![false; count],
            out: Vec::new(),
            served: 0,
            free_at_start: None,
            same_drive: false,
            before_freeing: Some(before_freeing),
            freeing_allowed: true,
            freed: 0,
        })
    }

    /// Bytes of the file given back to the drive so far.
    #[cfg(test)]
    pub(super) fn freed(&self) -> u64 {
        self.freed
    }

    /// The file was renamed and parts of it were freed: it is no longer a package.
    pub(super) fn consumed(&self) -> bool {
        self.before_freeing.is_none() && self.freed > 0
    }

    /// The file's current length.
    pub(super) fn file_length(&self) -> i64 {
        match self.slots.last() {
            Some(&last) => (self.slots.len() as i64 - 1) * self.config.chunk + self.chunk_len(last),
            None => 0,
        }
    }

    fn chunk_len(&self, chunk: u32) -> i64 {
        let start = i64::from(chunk) * self.config.chunk;
        self.config.chunk.min(self.total - start)
    }

    /// Record that `offset..offset+size` was read, chunk by chunk.
    fn note_coverage(&mut self, offset: i64, size: i64) {
        let mut at = offset;
        while at < offset + size {
            let chunk = (at / self.config.chunk) as usize;
            let start = chunk as i64 * self.config.chunk;
            let end = (start + self.config.chunk).min(offset + size);
            if !self.read[chunk] {
                let length = self.chunk_len(chunk as u32);
                let ranges = &mut self.covered[chunk];
                ranges.push((at - start, end - start));
                ranges.sort_unstable();
                let mut merged: Vec<(i64, i64)> = Vec::with_capacity(ranges.len());
                for &(from, to) in ranges.iter() {
                    match merged.last_mut() {
                        Some(last) if from <= last.1 => last.1 = last.1.max(to),
                        _ => merged.push((from, to)),
                    }
                }
                if merged.len() == 1 && merged[0] == (0, length) {
                    self.read[chunk] = true;
                    merged = Vec::new();
                }
                *ranges = merged;
            }
            at = end;
        }
    }

    fn note_read(&mut self, offset: i64, size: i64) {
        self.note_coverage(offset, size);
        let now = Instant::now();
        // The package header is read again at any time; it is never freed.
        if offset < self.config.chunk {
            return;
        }
        let end = offset + size;
        if let Some(cursor) = self
            .cursors
            .iter_mut()
            .filter(|cursor| offset <= cursor.end + CONTINUES && end >= cursor.end - CONTINUES)
            .min_by_key(|cursor| (cursor.end - offset).abs())
        {
            cursor.end = cursor.end.max(end);
            cursor.seen = now;
        } else {
            if self.cursors.len() >= CURSOR_LIMIT
                && let Some(oldest) = (0..self.cursors.len()).min_by_key(|&i| self.cursors[i].seen)
            {
                self.cursors.swap_remove(oldest);
            }
            self.cursors.push(Cursor { end, seen: now });
        }
        // Merge cursors that caught up with each other, keeping the one behind.
        self.cursors.sort_by_key(|cursor| cursor.end);
        self.cursors.dedup_by(|later, earlier| {
            if later.end - earlier.end <= CONTINUES {
                earlier.seen = earlier.seen.max(later.seen);
                true
            } else {
                false
            }
        });
    }

    /// Package bytes below this are behind every place the installer reads,
    /// including the range being answered now, by the safety margin.
    fn floor(&self, reading: i64) -> i64 {
        let now = Instant::now();
        self.cursors
            .iter()
            .filter(|cursor| now.duration_since(cursor.seen) < self.config.idle)
            .map(|cursor| cursor.end)
            .min()
            .unwrap_or(0)
            .min(reading)
            - self.config.lag
    }

    /// The lowest chunk safe to free, if any: read in full, and behind every
    /// place the installer is reading by the safety margin.
    fn candidate(&self, reading: i64) -> Option<u32> {
        let floor = self.floor(reading);
        // Chunk 0 holds the package header.
        (1..self.map.len() as u32).find(|&chunk| {
            self.read[chunk as usize]
                && self.map[chunk as usize].is_some()
                && i64::from(chunk) * self.config.chunk + self.chunk_len(chunk) <= floor
        })
    }

    /// Free chunks while the drive is below the reserve.
    fn make_room(&mut self, reading: i64) -> Result<(), Vec<u8>> {
        let Some(free) = self.space.free() else {
            return Ok(());
        };
        let start = *self.free_at_start.get_or_insert(free);
        // Freeing only helps when the installer writes to this drive: its
        // free space must have shrunk by at least half of what was served.
        if !self.same_drive
            && self.served >= self.config.confirm_after
            && start.saturating_sub(free) >= (self.served as u64) / 2
        {
            self.same_drive = true;
        }
        if !self.same_drive || !self.freeing_allowed {
            return Ok(());
        }
        let mut free = free;
        while free < self.config.reserve {
            let Some(chunk) = self.candidate(reading) else {
                break;
            };
            if let Some(mut confirm) = self.before_freeing.take()
                && !confirm()
            {
                self.freeing_allowed = false;
                return Ok(());
            }
            self.release(chunk)?;
            free = match self.space.free() {
                Some(free) => free,
                None => break,
            };
        }
        Ok(())
    }

    /// Give `chunk`'s space back: move the file's last chunk into its place,
    /// then shorten the file.
    fn release(&mut self, chunk: u32) -> Result<(), Vec<u8>> {
        let Some(slot) = self.map[chunk as usize] else {
            return Ok(());
        };
        let last = self.slots.len() as u32 - 1;
        if slot != last {
            let moved = self.slots[last as usize];
            let length = self.chunk_len(moved) as usize;
            let from = u64::from(last) * self.config.chunk as u64;
            let to = u64::from(slot) * self.config.chunk as u64;
            let mut buffer = vec![0; COPY_PIECE.min(length)];
            let mut done = 0;
            while done < length {
                let piece = (length - done).min(buffer.len());
                self.file
                    .read_exact_at(&mut buffer[..piece], from + done as u64)
                    .map_err(|_| b"Could not read the package while making room.".to_vec())?;
                self.file
                    .write_all_at(&buffer[..piece], to + done as u64)
                    .map_err(|_| b"Could not write the package while making room.".to_vec())?;
                done += piece;
            }
            self.file
                .sync_data()
                .map_err(|_| b"Could not save the package while making room.".to_vec())?;
            self.map[moved as usize] = Some(slot);
            self.slots[slot as usize] = moved;
        }
        self.map[chunk as usize] = None;
        self.slots.pop();
        let before = self.file.metadata().map(|meta| meta.len()).unwrap_or(0);
        self.file
            .set_len(self.file_length() as u64)
            .map_err(|_| b"Could not shorten the package while making room.".to_vec())?;
        self.freed += before.saturating_sub(self.file_length() as u64);
        Ok(())
    }

    fn copy_out(&mut self, offset: i64, size: i64) -> Result<(), Vec<u8>> {
        self.out.resize(size as usize, 0);
        let mut done = 0;
        while done < size {
            let at = offset + done;
            let chunk = (at / self.config.chunk) as usize;
            let within = at % self.config.chunk;
            let length = (self.config.chunk - within).min(size - done);
            let Some(slot) = self.map[chunk] else {
                return Err(FREED_AGAIN.to_bytes().to_vec());
            };
            let position = i64::from(slot) * self.config.chunk + within;
            self.file
                .read_exact_at(
                    &mut self.out[done as usize..(done + length) as usize],
                    position as u64,
                )
                .map_err(|_| b"Could not read the package file.".to_vec())?;
            done += length;
        }
        Ok(())
    }
}

pub(super) const FREED_AGAIN: &CStr = /* i18n */
    c"The PS5 installer asked again for part of the package Orbit had already freed to make room.";

impl<S: Space> RangeSource for Reclaim<S> {
    fn ready(&mut self, offset: i64, size: i64) -> Result<bool, Vec<u8>> {
        if offset < 0
            || size <= 0
            || size > RANGE_LIMIT
            || offset.checked_add(size).is_none_or(|end| end > self.total)
        {
            return Err(b"The PS5 installer asked for a range outside the package.".to_vec());
        }
        self.note_read(offset, size);
        // The header is read again at any time and never holds freeing back.
        let reading = if offset < self.config.chunk { i64::MAX } else { offset };
        self.make_room(reading)?;
        self.copy_out(offset, size)?;
        self.served += size;
        Ok(true)
    }

    fn out(&self) -> &[u8] {
        &self.out
    }

    fn wait(&self, timeout: Duration) {
        std::thread::sleep(timeout.min(Duration::from_millis(20)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    const MIB: i64 = 1024 * 1024;

    /// A drive of `free` bytes the installer writes to as it reads.
    struct Simulated {
        file: Arc<File>,
        capacity: u64,
        /// What the installer has written.
        written: Arc<AtomicU64>,
        /// Everything else on the drive, besides the package file.
        other: u64,
    }

    impl Space for Simulated {
        fn free(&mut self) -> Option<u64> {
            let file = self.file.metadata().ok()?.len();
            let used = file + self.written.load(Ordering::Relaxed) + self.other;
            Some(self.capacity.saturating_sub(used))
        }
    }

    fn config() -> Config {
        Config {
            chunk: 8 * MIB,
            reserve: 24 * MIB as u64,
            lag: 16 * MIB,
            confirm_after: 16 * MIB,
            idle: Duration::from_secs(60),
        }
    }

    fn byte(at: i64) -> u8 {
        ((at / 4093) ^ (at * 31)) as u8
    }

    fn package(name: &str, size: i64) -> (std::path::PathBuf, File) {
        let dir = std::env::temp_dir().join(format!("orbit-reclaim-{}-{name}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("game.pkg");
        let data: Vec<u8> = (0..size).map(byte).collect();
        std::fs::write(&path, &data).unwrap();
        let file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        (path, file)
    }

    /// Read `range` and check it against the original package.
    fn check<S: Space>(source: &mut Reclaim<S>, offset: i64, size: i64) -> Result<(), Vec<u8>> {
        assert!(source.ready(offset, size)?);
        let expected: Vec<u8> = (offset..offset + size).map(byte).collect();
        assert!(source.out() == expected.as_slice(), "wrong bytes at {offset}");
        Ok(())
    }

    struct Run {
        source: Reclaim<Simulated>,
        written: Arc<AtomicU64>,
        renamed: Arc<AtomicBool>,
        path: std::path::PathBuf,
        capacity: u64,
    }

    fn start(name: &str, size: i64, free_besides_package: u64) -> Run {
        let (path, file) = package(name, size);
        let file = Arc::new(file);
        let written = Arc::new(AtomicU64::new(0));
        let renamed = Arc::new(AtomicBool::new(false));
        let capacity = size as u64 + free_besides_package;
        let space = Simulated {
            file: Arc::clone(&file),
            capacity,
            written: Arc::clone(&written),
            other: 0,
        };
        let flag = Arc::clone(&renamed);
        let source = Reclaim::new(
            file.try_clone().unwrap(),
            size,
            config(),
            space,
            Box::new(move || {
                flag.store(true, Ordering::SeqCst);
                true
            }),
        )
        .unwrap();
        Run { source, written, renamed, path, capacity }
    }

    impl Run {
        /// The installer reads a range and writes it to the drive.
        fn install(&mut self, offset: i64, size: i64) -> Result<(), Vec<u8>> {
            check(&mut self.source, offset, size)?;
            self.written.fetch_add(size as u64, Ordering::Relaxed);
            let free = self.source.space.free().unwrap();
            assert!(free > 0, "the drive filled up at {offset}");
            Ok(())
        }
    }

    impl Drop for Run {
        fn drop(&mut self) {
            if let Some(dir) = self.path.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn installs_a_package_larger_than_the_free_space() {
        // 200 MiB package, 60 MiB free besides it: a plain install needs 200.
        let size = 200 * MIB + 12345;
        let mut run = start("larger", size, 60 * MIB as u64);
        // Header and the end of the package first, as the installer does.
        run.install(0, 64 * 1024).unwrap();
        run.install(size - 3 * MIB, 3 * MIB).unwrap();
        let mut at = 64 * 1024;
        while at < size - 3 * MIB {
            let length = (4 * MIB).min(size - 3 * MIB - at);
            run.install(at, length).unwrap();
            // The header is read again now and then.
            if at % (40 * MIB) == 0 {
                run.install(0, 4096).unwrap();
            }
            at += length;
        }
        assert!(run.renamed.load(Ordering::SeqCst));
        assert!(run.source.consumed());
        assert!(run.source.freed() > 100 * MIB as u64);
        assert!(run.source.file_length() < size);
        let used = run.source.file_length() as u64 + run.written.load(Ordering::Relaxed);
        assert!(used <= run.capacity);
    }

    #[test]
    fn leaves_the_package_untouched_while_space_suffices() {
        let size = 100 * MIB;
        let mut run = start("roomy", size, 200 * MIB as u64);
        let mut at = 0;
        while at < size {
            run.install(at, 4 * MIB).unwrap();
            at += 4 * MIB;
        }
        assert!(!run.renamed.load(Ordering::SeqCst));
        assert_eq!(run.source.freed(), 0);
        assert_eq!(std::fs::metadata(&run.path).unwrap().len() as i64, size);
        assert!(std::fs::read(&run.path).unwrap() == (0..size).map(byte).collect::<Vec<_>>());
    }

    #[test]
    fn keeps_the_package_whenever_freeing_is_unsafe() {
        // frees nothing when the installer writes elsewhere
        {
            let size = 100 * MIB;
            let mut run = start("elsewhere", size, 20 * MIB as u64);
            let mut at = 0;
            while at < size {
                // Nothing written to this drive (a USB drive holding the package).
                check(&mut run.source, at, 4 * MIB).unwrap();
                at += 4 * MIB;
            }
            assert!(!run.renamed.load(Ordering::SeqCst));
            assert_eq!(run.source.freed(), 0);
        }
        // a refused rename keeps the package
        {
            let size = 100 * MIB;
            let (path, file) = package("refused", size);
            let file = Arc::new(file);
            let written = Arc::new(AtomicU64::new(0));
            let space = Simulated {
                file: Arc::clone(&file),
                capacity: size as u64 + 30 * MIB as u64,
                written: Arc::clone(&written),
                other: 0,
            };
            let mut source =
                Reclaim::new(file.try_clone().unwrap(), size, config(), space, Box::new(|| false))
                    .unwrap();
            let mut at = 0;
            while at < size {
                check(&mut source, at, 4 * MIB).unwrap();
                written.fetch_add(4 * MIB as u64, Ordering::Relaxed);
                at += 4 * MIB;
            }
            assert_eq!(source.freed(), 0);
            assert!(std::fs::read(&path).unwrap() == (0..size).map(byte).collect::<Vec<_>>());
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
        // never frees a chunk the installer skipped
        {
            let size = 120 * MIB;
            let mut run = start("skipped", size, 48 * MIB as u64);
            let mut at = 0;
            while at < size {
                // Chunk 5 (40..48 MiB) is padding the installer never reads.
                if !(40 * MIB..48 * MIB).contains(&at) {
                    run.install(at, 4 * MIB).unwrap();
                }
                at += 4 * MIB;
            }
            assert!(run.source.consumed());
            check(&mut run.source, 40 * MIB, 4 * MIB).unwrap();
            check(&mut run.source, 44 * MIB, 4 * MIB).unwrap();
        }
        // a region read near the end is kept until the body reaches it
        {
            let size = 160 * MIB;
            let mut run = start("streams", size, 56 * MIB as u64);
            // The installer reads a region near the end alongside the body.
            let mut body = 8 * MIB;
            let mut tail = size - 16 * MIB;
            while tail < size {
                run.install(body, 2 * MIB).unwrap();
                run.install(tail, 2 * MIB).unwrap();
                body += 2 * MIB;
                tail += 2 * MIB;
            }
            while body < size - 16 * MIB {
                run.install(body, 2 * MIB).unwrap();
                body += 2 * MIB;
            }
            assert!(run.source.freed() > 0);
            // The tail region was never freed: it is still readable.
            check(&mut run.source, size - 16 * MIB, 4 * MIB).unwrap();
            check(&mut run.source, size - 4 * MIB, 4 * MIB).unwrap();
        }
        // rejects ranges outside the package
        {
            let mut run = start("outside", 20 * MIB, 100 * MIB as u64);
            assert!(run.source.ready(20 * MIB - 10, 20).is_err());
            assert!(run.source.ready(-1, 10).is_err());
            assert!(run.source.ready(0, 5 * MIB).is_err());
        }
    }

    #[test]
    fn reports_a_range_it_already_freed() {
        let size = 120 * MIB;
        let mut run = start("again", size, 40 * MIB as u64);
        let mut at = 0;
        while at < size {
            run.install(at, 4 * MIB).unwrap();
            at += 4 * MIB;
        }
        assert!(run.source.consumed());
        // An installer restarting from the beginning finds the body gone.
        let error = check(&mut run.source, 20 * MIB, 4 * MIB).unwrap_err();
        assert_eq!(error, FREED_AGAIN.to_bytes());
        // The header is kept.
        check(&mut run.source, 0, 4096).unwrap();
    }
}
