use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::{self, JoinHandle};

use super::fs;

const BLOCK_BYTES: usize = 4 * 1024 * 1024;
const BLOCKS: usize = 4;

type WriteFailure = (io::Error, Arc<str>);

enum Write {
    Data {
        file: Arc<File>,
        path: Arc<str>,
        block: Vec<u8>,
        offset: u64,
    },
    Finish {
        file: Option<Arc<File>>,
        parent: OwnedFd,
        path: Arc<str>,
    },
}

pub struct Writer {
    sender: SyncSender<Write>,
    spare: Receiver<Vec<u8>>,
    worker: JoinHandle<Result<(), WriteFailure>>,
    block_size: usize,
}

impl Writer {
    pub fn start(expected: u64) -> io::Result<Self> {
        let block_size = if expected == 0 {
            BLOCK_BYTES
        } else {
            (expected.div_ceil(BLOCKS as u64).min(BLOCK_BYTES as u64)) as usize
        };
        let (sender, receiver) = sync_channel(64);
        let (returned, spare) = sync_channel(BLOCKS);
        for _ in 0..BLOCKS {
            let mut block = Vec::new();
            block
                .try_reserve_exact(block_size)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            // The pool starts empty and has exactly BLOCKS slots.
            let _ = returned.send(block);
        }
        let worker = thread::Builder::new()
            .name("archive writer".into())
            .spawn(move || write_files(&receiver, &returned))?;
        Ok(Self {
            sender,
            spare,
            worker,
            block_size,
        })
    }

    pub fn finish(self) -> Result<(), WriteFailure> {
        drop(self.sender);
        // Keep the returned-block receiver alive until every queued write is complete.
        self.worker
            .join()
            .unwrap_or_else(|_| Err((io::Error::other("archive writer stopped"), Arc::from("."))))
    }
}

pub struct Member {
    pub path: Arc<str>,
    pub file: Option<Arc<File>>,
    pub parent: OwnedFd,
    pub size: u64,
    pub written: u64,
    offset: u64,
    block: Option<Vec<u8>>,
}

impl Member {
    pub fn new(path: String, file: Option<OwnedFd>, parent: OwnedFd, size: u64) -> Self {
        Self {
            path: path.into(),
            file: file.map(|fd| Arc::new(File::from(fd))),
            parent,
            size,
            written: 0,
            offset: 0,
            block: None,
        }
    }

    pub fn write(&mut self, writer: &Writer, mut data: &[u8]) -> Option<()> {
        self.written += data.len() as u64;
        while !data.is_empty() {
            if self.block.is_none() {
                self.block = Some(writer.spare.recv().ok()?);
            }
            let block = self.block.as_mut()?;
            let part = data.len().min(writer.block_size - block.len());
            block.extend_from_slice(&data[..part]);
            data = &data[part..];
            if block.len() == writer.block_size {
                self.flush(writer)?;
            }
        }
        Some(())
    }

    fn flush(&mut self, writer: &Writer) -> Option<()> {
        if let Some(block) = self.block.take() {
            let start = self.offset;
            self.offset += block.len() as u64;
            let file = self.file.as_ref()?.clone();
            writer
                .sender
                .send(Write::Data {
                    file,
                    path: self.path.clone(),
                    block,
                    offset: start,
                })
                .ok()?;
        }
        Some(())
    }

    pub fn finish(mut self, writer: &Writer) -> Option<()> {
        self.flush(writer)?;
        writer
            .sender
            .send(Write::Finish {
                file: self.file,
                parent: self.parent,
                path: self.path,
            })
            .ok()
    }
}

fn write_files(queue: &Receiver<Write>, spare: &SyncSender<Vec<u8>>) -> Result<(), WriteFailure> {
    // No staged output is published until finish joins this worker. Keep a
    // bounded FIFO of dirty directories, syncing on eviction and at the join.
    const PARENTS: usize = 8;
    let mut pending =
        std::collections::VecDeque::<(OwnedFd, u64, u64, Arc<str>)>::with_capacity(PARENTS);
    for item in queue {
        match item {
            Write::Data {
                file,
                path,
                mut block,
                offset,
            } => {
                file.write_all_at(&block, offset)
                    .map_err(|error| (error, path))?;
                block.clear();
                let _ = spare.send(block);
            }
            Write::Finish { file, parent, path } => {
                if let Some(file) = file {
                    file.sync_all().map_err(|error| (error, path.clone()))?;
                    let file = Arc::try_unwrap(file).map_err(|_| {
                        (
                            io::Error::other("writer still holds the file"),
                            path.clone(),
                        )
                    })?;
                    fs::close(file.into()).map_err(|error| (error, path.clone()))?;
                }
                let info = fs::metadata(parent.as_raw_fd(), None)
                    .map_err(|error| (error, path.clone()))?;
                if pending
                    .iter()
                    .any(|(_, dev, ino, _)| *dev == info.device && *ino == info.inode)
                {
                    continue;
                }
                if pending.len() == PARENTS
                    && let Some((fd, _, _, dirty)) = pending.pop_front()
                {
                    fs::sync(fd.as_raw_fd()).map_err(|error| (error, dirty))?;
                }
                pending.push_back((parent, info.device, info.inode, path));
            }
        }
    }
    for (fd, _, _, path) in pending {
        fs::sync(fd.as_raw_fd()).map_err(|error| (error, path))?;
    }
    Ok(())
}
