use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
    time::SystemTime,
};

pub struct Artifact {
    pub size: u64,
    pub sha256: String,
    pub modified: SystemTime,
}

// Validate, hash and optionally spool the exact same bytes. A path replacement
// is harmless. A short read or a changing open file invalidates the snapshot.
pub fn inspect(
    path: &Path,
    mut snapshot: Option<&mut dyn Write>,
    version: Option<&str>,
) -> Result<Artifact> {
    const CHUNK: usize = 64 * 1024;
    let mut input = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let before = input.metadata()?;
    let modified = before.modified()?;
    ensure!(
        before.is_file() && before.len() >= 4,
        "Invalid ELF artifact"
    );
    let marker = version.map(|version| format!("Orbit-Store/{version}\0"));
    let mut needle = marker.as_deref().map(str::as_bytes);
    let mut buffer = vec![0; CHUNK + needle.map_or(0, <[u8]>::len)];
    let mut digest = Sha256::new();
    let mut size = 0;
    let mut overlap = 0;
    while size < before.len() {
        let count = (before.len() - size).min(CHUNK as u64) as usize;
        let end = overlap + count;
        let chunk = &mut buffer[overlap..end];
        input.read_exact(chunk)?;
        if size == 0 {
            ensure!(chunk.starts_with(b"\x7fELF"), "Invalid ELF artifact");
        }
        digest.update(&*chunk);
        if let Some(sink) = &mut snapshot {
            sink.write_all(chunk)?;
        }
        size += count as u64;
        if let Some(bytes) = needle {
            if buffer[..end].windows(bytes.len()).any(|w| w == bytes) {
                needle = None;
                overlap = 0;
            } else {
                // Only the suffix can start a marker spanning the next read.
                overlap = end.min(bytes.len() - 1);
                buffer.copy_within(end - overlap..end, 0);
            }
        }
    }
    let after = input.metadata()?;
    ensure!(
        after.len() == size && after.modified()? == modified,
        "ELF changed while reading {}",
        path.display()
    );
    ensure!(needle.is_none(), "ELF has the wrong version");
    if let Some(sink) = snapshot {
        sink.flush()?;
    }
    Ok(Artifact {
        size,
        sha256: format!("{:x}", digest.finalize()),
        modified,
    })
}
