use std::cell::Cell;
use std::fs::File;

use sevenz_rust2::{Archive, ArchiveEntry, BlockDecoder, Error, Password};

use super::*;
use crate::seven_header::{SIGNATURE_HEADER_SIZE, StartHeader, StartHeaderError};
use crate::{MAX_ENTRIES, is_special_seven};

const MEMORY_LIMIT_KIB: usize = 256 * 1024;
const BAD_SIGNATURE: &str = "This download is not a readable 7z archive.";

fn metadata(entry: &ArchiveEntry, encrypted: bool) -> Entry<'_> {
    let attributes = if entry.has_windows_attributes {
        entry.windows_attributes
    } else {
        0
    };
    Entry {
        path: entry.name.as_str().into(),
        size_bytes: if entry.is_directory { 0 } else { entry.size },
        directory: entry.is_directory,
        special: entry.is_anti_item || is_special_seven(attributes, entry.is_directory),
        encrypted,
        crc32: entry.has_crc.then_some(entry.crc as u32),
    }
}

fn failure(error: Error, unreadable: &Cell<bool>, sink: &Sink<'_>, encrypted: bool) -> Failure {
    if let Err(stopped) = sink.poll() {
        return stopped;
    }
    if unreadable.get() {
        return Failure::Decoder(UNREADABLE);
    }
    match error {
        Error::PasswordRequired | Error::MaybeBadPassword(_) => Failure::Password,
        Error::ChecksumVerificationFailed if encrypted => Failure::Password,
        Error::ChecksumVerificationFailed => Failure::Decoder(CHECKSUM),
        Error::BadSignature(_) => Failure::Decoder(BAD_SIGNATURE),
        Error::UnsupportedCompressionMethod(_) | Error::Unsupported(_) => {
            Failure::Decoder(UNSUPPORTED)
        }
        Error::MaxMemLimited { .. } => Failure::Decoder(MEMORY),
        Error::EntryLimitExceeded { .. } => Failure::Decoder(TOO_MANY),
        _ => Failure::Decoder(DAMAGED),
    }
}

fn stream(
    data: &mut dyn Read,
    entry: Option<&Entry>,
    buffer: &mut [u8],
    sink: &Sink<'_>,
) -> Result<io::Result<()>> {
    if let Some(entry) = entry {
        sink.begin(entry)?;
    }
    loop {
        sink.poll()?;
        match data.read(buffer) {
            Ok(0) => break,
            Ok(count) if entry.is_some() => sink.write(&buffer[..count])?,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Ok(Err(error)),
        }
    }
    if entry.is_some() {
        sink.end()?;
    }
    Ok(Ok(()))
}

fn preflight_header(input: &mut Input<'_, '_>) -> Result<()> {
    if input.size < SIGNATURE_HEADER_SIZE as u64 {
        // Let the decoder distinguish a short signature from a truncated header.
        return Ok(());
    }
    let mut prefix = [0; SIGNATURE_HEADER_SIZE];
    input
        .read_exact(&mut prefix)
        .map_err(|error| failure(error.into(), input.unreadable, input.sink, false))?;
    // Serve these same bytes when sevenz-rust2 reads the signature header.
    input.prefix = Some(prefix);

    let header = StartHeader::parse(&prefix).map_err(|error| {
        Failure::Decoder(match error {
            StartHeaderError::Signature => BAD_SIGNATURE,
            StartHeaderError::Checksum => CHECKSUM,
            StartHeaderError::Incomplete | StartHeaderError::Version => DAMAGED,
        })
    })?;
    // sevenz-rust2 can recover a missing start header from the end of the file.
    let StartHeader::Present(next) = header else {
        return Ok(());
    };
    if next.size() > input.size {
        return Err(Failure::Decoder(DAMAGED));
    }
    if next.size() > (MEMORY_LIMIT_KIB as u64) * 1024 {
        return Err(Failure::Decoder(MEMORY));
    }
    // Check the whole span before sevenz-rust2 allocates the header buffer.
    next.range(input.size).ok_or(Failure::Decoder(DAMAGED))?;
    Ok(())
}

pub(super) fn decode(file: &File, password: &str, sink: &Sink<'_>, inspect: bool) -> Result<()> {
    let size = (&*file)
        .seek(SeekFrom::End(0))
        .map_err(|_| Failure::Decoder(UNREADABLE))?;
    let unreadable = Cell::new(false);
    let mut input = Input {
        file,
        size,
        position: 0,
        prefix: None,
        sink,
        unreadable: &unreadable,
    };
    preflight_header(&mut input)?;
    let password = Password::from(password);
    let archive = Archive::read_with_memory_limit(&mut input, &password, MEMORY_LIMIT_KIB)
        .map_err(|error| failure(error, &unreadable, sink, false))?;
    if archive.files.len() > MAX_ENTRIES {
        return Err(Failure::Decoder(TOO_MANY));
    }

    let mut checked = Vec::new();
    for (index, file) in archive.files.iter().enumerate() {
        let entry = metadata(file, archive.is_file_encrypted(index));
        let include = sink.check(&entry)?;
        if !inspect {
            checked.push(include);
        }
    }
    sink.finish_checks()?;
    if inspect {
        return Ok(());
    }

    let mut buffer = vec![0; 64 * 1024];
    for (block, &start) in archive.stream_map.block_first_file_index.iter().enumerate() {
        sink.poll()?;
        let decoder = BlockDecoder::new_with_memory_limit(
            1,
            MEMORY_LIMIT_KIB,
            block,
            &archive,
            &password,
            &mut input,
        );
        let end = start + decoder.entry_count();
        let entries = &checked[start..end];
        let Some(last) = entries.iter().rposition(|&include| include) else {
            continue;
        };
        let encrypted = archive.is_file_encrypted(start + last);
        if encrypted && password.is_empty() {
            return Err(Failure::Password);
        }
        let mut index = 0;
        let mut callback_result = Ok(());
        let decoded = decoder.for_each_entries(&mut |_, data| {
            let entry = entries[index].then(|| {
                let i = start + index;
                metadata(&archive.files[i], archive.is_file_encrypted(i))
            });
            match stream(data, entry.as_ref(), &mut buffer, sink) {
                Ok(result) => result?,
                Err(error) => {
                    callback_result = Err(error);
                    return Ok(false);
                }
            }
            index += 1;
            // Continue through the last member of an included block so the
            // decoder verifies both the checksum and the block's final size.
            Ok(index <= last || index == entries.len())
        });
        callback_result?;
        decoded.map_err(|error| failure(error, &unreadable, sink, encrypted))?;
        if index <= last {
            return Err(Failure::Decoder(DAMAGED));
        }
    }
    for (i, &include) in checked.iter().enumerate() {
        if include && archive.stream_map.file_block_index[i].is_none() {
            let entry = metadata(&archive.files[i], archive.is_file_encrypted(i));
            sink.begin(&entry)?;
            sink.end()?;
        }
    }
    Ok(())
}
