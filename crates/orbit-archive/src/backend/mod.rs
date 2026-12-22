mod announcements;
mod archive_account;
mod artwork;
mod autoboot;
mod boot;
mod boot_fixture;
mod browser_agent;
mod browser_capture;
mod browser_match;
mod browser_pspkg;
mod pspkg_sources;
mod browser_scan;
mod browser_services;
mod browser_session;
mod bundle;
mod catalog;
mod catalog_index;
mod catalog_refresh;
mod catalog_view;
mod catalog_wire;
mod content_range;
mod debrid_account;
mod debrid_reply;
mod debrid_resolve;
mod debrid_transport;
mod debrid_web;
mod diagnostics;
mod download_policy;
mod extract;
mod favorites;
mod files_tree;
mod files_view;
mod firmware;
mod fs;
mod game_verify;
mod history;
mod http;
mod http_catalog;
mod http_favorites;
mod http_files;
mod http_listener;
mod http_pairing;
mod http_queue;
mod http_response;
mod http_routes;
mod http_settings;
mod http_system;
mod json;
#[cfg(feature = "launcher")]
pub mod launcher;
mod library_command;
mod library_installed;
mod library_projection;
mod library_refresh;
mod library_replace_command;
mod library_replacement;
mod library_reservation;
mod library_state;
mod library_storage_job;
mod library_verify;
mod library_versions;
mod library_view;
mod library_worker;
mod link_drive;
mod link_worker;
mod links;
mod notify;
mod ntfy;
mod package_platform;
mod package_reclaim;
mod package_stream;
mod package_ws;
mod package_receipts;
mod power;
mod private_state;

mod process_identity;
mod provider_network;
mod providers;
mod ps5_browser;
#[cfg(all(feature = "ps5", target_os = "freebsd"))]
mod ps5_fs;
mod pspkg_mirrors;
mod public_feed;
mod queue;
mod queue_link;
mod queue_storage;
mod rar;
mod release;
mod remote_capture;
mod remote_catalog;
mod remote_diagnostics;
mod remote_fetch;
mod remote_file;
mod remote_handoff;
mod remote_html;
mod remote_map;
mod remote_markup;
mod remote_metadata;
mod remote_metadata_view;
mod remote_mirrors;
mod remote_patches;
mod remote_probe;
mod remote_pspkg_listing;
mod remote_public;
mod remote_release;
mod remote_routes;
mod remote_saved;
mod remote_status;
mod remote_url;
mod retry_after;
mod service;
mod seven;
mod shadowmount_config;
mod shadowmount_transport;
mod sources;
mod space;
mod state_codec;
mod state_file;
mod state_lock;
mod state_restore;
mod state_snapshot;
mod storage;
mod support;
mod text;
mod transfer_attempt;
mod transfer_curl;
mod transfer_disk;
mod transfer_extract;
mod transfer_finish;
mod transfer_http;
mod transfer_job;
mod transfer_mirror;
mod transfer_probe;
mod transfer_ranges;
mod transfer_state;
mod transfer_validation;
mod transfer_worker;
mod transfer_writer;
mod updates;
mod viking_cookies;
mod viking_pass;
mod viking_session;
mod writer;
mod zip;

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::RawFd;
use std::os::unix::fs::FileExt;

use crate::{PathIndex, normalize_path};

// ZIP and RAR own their second-pass metadata. 7z already retains the names.
type Entry<'a> = crate::Entry<std::borrow::Cow<'a, str>>;

const DAMAGED: &str = "The archive is damaged or uses an unsupported compression method.";
const UNREADABLE: &str = "Could not read the archive from the drive. Check the drive, then retry.";
const PASSWORD: &str =
    "The archive password is missing or incorrect. The downloaded archive was kept.";
const MEMORY: &str = "Not enough memory to extract this archive on the PS5.";
const MULTIPART: &str = "Multi-part archives aren't supported.";
const TOO_MANY: &str = "The archive has too many entries.";
const CONFLICT: &str = "The archive contains conflicting file names. Nothing was extracted.";
const CHECKSUM: &str = "The archive is damaged: an extracted file failed its checksum.";
const UNSUPPORTED: &str = "The archive uses a compression method Orbit can't extract.";

#[derive(Debug)]
enum Failure {
    Decoder(&'static str),
    Password,
    Callback(c_int),
    Output(String),
}

type Result<T> = std::result::Result<T, Failure>;

trait Output {
    fn stopped(&self) -> bool;
    fn check(&mut self, entry: &Entry) -> Result<bool>;
    fn begin(&mut self, _entry: &Entry) -> Result<()> {
        Err(Failure::Decoder(DAMAGED))
    }
    fn write(&mut self, _data: &[u8]) -> Result<()> {
        Err(Failure::Decoder(DAMAGED))
    }
    fn end(&mut self) -> Result<()> {
        Err(Failure::Decoder(DAMAGED))
    }
}

struct Sink<'a> {
    output: RefCell<&'a mut dyn Output>,
    paths: RefCell<PathIndex>,
}

impl Sink<'_> {
    fn poll(&self) -> Result<()> {
        if self.output.borrow().stopped() {
            Err(Failure::Callback(1))
        } else {
            Ok(())
        }
    }

    fn check(&self, entry: &Entry) -> Result<bool> {
        self.poll()?;
        if !self.output.borrow_mut().check(entry)? {
            return Ok(false);
        }
        if entry.special {
            return Err(Failure::Decoder(DAMAGED));
        }
        let path = normalize_path(&entry.path).ok_or(Failure::Decoder(DAMAGED))?;
        if !self.paths.borrow_mut().insert(&path, entry.directory) {
            return Err(Failure::Decoder(CONFLICT));
        }
        Ok(true)
    }

    fn finish_checks(&self) -> Result<()> {
        let paths = self.paths.take();
        if !paths.has_valid_parents() {
            return Err(Failure::Decoder(CONFLICT));
        }
        Ok(())
    }

    fn begin(&self, entry: &Entry) -> Result<()> {
        self.poll()?;
        self.output.borrow_mut().begin(entry)
    }

    fn write(&self, data: &[u8]) -> Result<()> {
        self.poll()?;
        self.output.borrow_mut().write(data)
    }

    fn end(&self) -> Result<()> {
        self.poll()?;
        self.output.borrow_mut().end()
    }
}

struct Input<'a, 'output> {
    file: &'a File,
    size: u64,
    position: u64,
    prefix: Option<[u8; crate::seven_header::SIGNATURE_HEADER_SIZE]>,
    sink: &'a Sink<'output>,
    unreadable: &'a Cell<bool>,
}

impl Read for Input<'_, '_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.sink
            .poll()
            .map_err(|_| io::Error::other("cancelled"))?;
        if let Some(prefix) = &self.prefix
            && self.position < prefix.len() as u64
        {
            let remaining = &prefix[self.position as usize..];
            let count = buffer.len().min(remaining.len());
            buffer[..count].copy_from_slice(&remaining[..count]);
            self.position += count as u64;
            return Ok(count);
        }
        let read = self
            .file
            .read_at(buffer, self.position)
            .inspect_err(|error| {
                if error.kind() != io::ErrorKind::Interrupted {
                    self.unreadable.set(true);
                }
            })?;
        self.position += read as u64;
        Ok(read)
    }
}

impl Seek for Input<'_, '_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.sink
            .poll()
            .map_err(|_| io::Error::other("cancelled"))?;
        self.position = match position {
            SeekFrom::Start(value) => Some(value),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.size.checked_add_signed(offset),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

fn decode_archive(
    file: &File,
    kind: &[u8],
    password: &str,
    output: &mut dyn Output,
    inspect: bool,
) -> Result<()> {
    let sink = Sink {
        output: RefCell::new(output),
        paths: RefCell::default(),
    };
    sink.poll()?;
    match kind {
        b"7z" => seven::decode(file, password, &sink, inspect),
        b"zip" => zip::decode(file, password, &sink, inspect),
        b"rar" => rar::decode(file, password, &sink, inspect),
        _ => Err(Failure::Decoder("Unsupported archive type.")),
    }
}

#[cfg(test)]
mod tests;
