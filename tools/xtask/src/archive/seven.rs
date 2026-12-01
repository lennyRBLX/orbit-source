use aes::Aes256;
use aes::cipher::KeyInit;
use anyhow::{Result, anyhow, bail, ensure};
use lzma_rust2::{Lzma2Reader, LzmaReader};
use sha2::{Digest, Sha256};
use std::io::Read;

use super::bytes::{Bytes, cbc_decrypt};
use super::range::Archive;
use orbit_archive::seven_header::{SIGNATURE_HEADER_SIZE, StartHeader, StartHeaderError};
use orbit_archive::{Entry, MAX_ENTRIES, is_special_seven};

const MAX_HEADER: u64 = 64 * 1024 * 1024;
const MAX_KDF_POWER: u8 = 20;
const AES: &[u8] = b"\x06\xf1\x07\x01";
const COPY: &[u8] = b"\x00";
const LZMA: &[u8] = b"\x03\x01\x01";
const LZMA2: &[u8] = b"\x21";

pub struct Manifest {
    pub entries: Vec<Entry>,
    pub stored: Vec<Option<u64>>,
    pub password: Option<String>,
}

#[derive(Default)]
struct Pack {
    offset: u64,
    sizes: Vec<u64>,
    checksums: Vec<Option<u32>>,
}

struct Coder<'a> {
    method: &'a [u8],
    properties: &'a [u8],
    inputs: usize,
    outputs: usize,
}

struct Folder<'a> {
    coders: Vec<Coder<'a>>,
    binds: Vec<(usize, usize)>,
    packed: Vec<usize>,
    outputs: usize,
    unpacked: Vec<u64>,
    final_output: usize,
    crc: Option<u32>,
    members: Vec<(u64, Option<u32>)>,
}

struct Streams<'a> {
    pack: Pack,
    folders: Vec<Folder<'a>>,
    has_substreams: bool,
}

fn bounded(bytes: &mut Bytes<'_>, max: usize) -> Result<usize> {
    let value = bytes.seven_int()?;
    ensure!(value <= max as u64, "7z_parser_count_limit");
    Ok(value as usize)
}

fn tag(bytes: &mut Bytes<'_>, id: u8) -> Result<()> {
    ensure!(bytes.u8()? == id, "invalid_7z_headers");
    Ok(())
}

fn flags(bytes: &mut Bytes<'_>, count: usize) -> Result<Vec<bool>> {
    let vector = bytes.take(count.div_ceil(8))?;
    Ok((0..count)
        .map(|i| vector[i / 8] & (0x80 >> (i % 8)) != 0)
        .collect())
}

fn defined(bytes: &mut Bytes<'_>, count: usize) -> Result<Vec<bool>> {
    match bytes.u8()? {
        0 => flags(bytes, count),
        1 => Ok(vec![true; count]),
        _ => bail!("invalid_7z_defined_flags"),
    }
}

fn checksums(bytes: &mut Bytes<'_>, count: usize) -> Result<Vec<Option<u32>>> {
    defined(bytes, count)?
        .into_iter()
        .map(|set| {
            if set {
                Ok(Some(bytes.u32()?))
            } else {
                Ok(None)
            }
        })
        .collect()
}

fn pack(bytes: &mut Bytes<'_>) -> Result<Pack> {
    tag(bytes, 6)?;
    let offset = bytes.seven_int()?;
    let count = bounded(bytes, MAX_ENTRIES)?;
    ensure!(count > 0, "invalid_7z_payload_sizes");
    tag(bytes, 9)?;
    ensure!(count <= bytes.rest.len(), "truncated_archive_header");
    let sizes = (0..count)
        .map(|_| bytes.seven_int())
        .collect::<Result<_>>()?;
    let sums = if bytes.rest.first() == Some(&10) {
        bytes.u8()?;
        checksums(bytes, count)?
    } else {
        vec![None; count]
    };
    tag(bytes, 0)?;
    Ok(Pack {
        offset,
        sizes,
        checksums: sums,
    })
}

fn folder<'a>(bytes: &mut Bytes<'a>) -> Result<Folder<'a>> {
    let count = bounded(bytes, 4)?;
    ensure!(count > 0, "invalid_7z_coder");
    let mut coders = Vec::new();
    let (mut inputs, mut outputs) = (0, 0);
    for _ in 0..count {
        let flags = bytes.u8()?;
        let id_size = usize::from(flags & 15);
        ensure!(flags & 0xc0 == 0 && id_size > 0, "unsupported_7z_coder");
        let method = bytes.take(id_size)?;
        let multi = flags & 0x10 != 0;
        let input_count = if multi { bounded(bytes, 8)? } else { 1 };
        let output_count = if multi { bounded(bytes, 8)? } else { 1 };
        ensure!(input_count > 0 && output_count > 0, "invalid_7z_coder");
        inputs += input_count;
        outputs += output_count;
        let properties = if flags & 0x20 != 0 {
            let size = bounded(bytes, 1024)?;
            bytes.take(size)?
        } else {
            &[]
        };
        coders.push(Coder {
            method,
            properties,
            inputs: input_count,
            outputs: output_count,
        });
    }
    let binding_count = outputs - 1;
    ensure!(binding_count < inputs, "invalid_7z_folder_bindings");
    let (mut input_map, mut output_map) = ([false; 32], [false; 32]);
    let mut binds = Vec::new();
    for _ in 0..binding_count {
        let input = bounded(bytes, inputs - 1)?;
        let output = bounded(bytes, outputs - 1)?;
        ensure!(
            !input_map[input] && !output_map[output],
            "invalid_7z_folder_bindings"
        );
        input_map[input] = true;
        output_map[output] = true;
        binds.push((input, output));
    }
    let packed_count = inputs - binding_count;
    let mut packed = Vec::new();
    if packed_count == 1 {
        packed.push(
            input_map[..inputs]
                .iter()
                .position(|&bound| !bound)
                .unwrap(),
        );
    } else {
        for _ in 0..packed_count {
            let index = bounded(bytes, inputs - 1)?;
            ensure!(!input_map[index], "invalid_7z_folder_bindings");
            input_map[index] = true;
            packed.push(index);
        }
    }
    // Starting at the final output must visit every coder exactly once or via
    // a shared acyclic dependency. Cyclic/disconnected stream descriptions
    // cannot establish a standalone manifest.
    let final_output = output_map[..outputs]
        .iter()
        .position(|&bound| !bound)
        .unwrap();
    let mut output_owner = Vec::with_capacity(outputs);
    let mut input_offsets = Vec::new();
    let mut offset = 0;
    for (id, coder) in coders.iter().enumerate() {
        input_offsets.push(offset);
        offset += coder.inputs;
        output_owner.extend(std::iter::repeat_n(id, coder.outputs));
    }
    let mut dependencies = [[false; 4]; 4];
    for &(input, output) in &binds {
        let owner = input_offsets.partition_point(|&offset| offset <= input) - 1;
        dependencies[owner][output_owner[output]] = true;
    }
    let root = output_owner[final_output];
    let mut closure = dependencies;
    for k in 0..count {
        for i in 0..count {
            for j in 0..count {
                closure[i][j] |= closure[i][k] && closure[k][j];
            }
        }
    }
    ensure!(
        (0..count).all(|id| !closure[id][id] && (id == root || closure[root][id])),
        "invalid_7z_folder_bindings"
    );
    Ok(Folder {
        coders,
        binds,
        packed,
        outputs,
        unpacked: Vec::new(),
        final_output,
        crc: None,
        members: Vec::new(),
    })
}

fn unpack<'a>(bytes: &mut Bytes<'a>) -> Result<Vec<Folder<'a>>> {
    tag(bytes, 7)?;
    tag(bytes, 11)?;
    let count = bounded(bytes, MAX_ENTRIES)?;
    ensure!(
        count > 0 && count <= bytes.rest.len(),
        "invalid_7z_payload_sizes"
    );
    tag(bytes, 0).map_err(|_| anyhow!("external_7z_folders"))?;
    let mut folders = (0..count)
        .map(|_| folder(bytes))
        .collect::<Result<Vec<_>>>()?;
    tag(bytes, 12)?;
    for folder in &mut folders {
        folder.unpacked = (0..folder.outputs)
            .map(|_| bytes.seven_int())
            .collect::<Result<_>>()?;
    }
    if bytes.rest.first() == Some(&10) {
        bytes.u8()?;
        let values = checksums(bytes, count)?;
        for (folder, crc) in folders.iter_mut().zip(values) {
            folder.crc = crc;
        }
    }
    tag(bytes, 0)?;
    Ok(folders)
}

fn substreams(bytes: &mut Bytes<'_>, folders: &mut [Folder<'_>]) -> Result<()> {
    tag(bytes, 8)?;
    let counts = if bytes.rest.first() == Some(&13) {
        bytes.u8()?;
        (0..folders.len())
            .map(|_| bounded(bytes, MAX_ENTRIES))
            .collect::<Result<Vec<_>>>()?
    } else {
        vec![1; folders.len()]
    };
    ensure!(
        counts.iter().map(|&count| count as u64).sum::<u64>() <= MAX_ENTRIES as u64,
        "7z_parser_count_limit"
    );
    let has_sizes = bytes.rest.first() == Some(&9);
    if has_sizes {
        bytes.u8()?;
    }
    let mut crc_slots = 0;
    for (folder, count) in folders.iter_mut().zip(counts) {
        let mut remaining = folder.unpacked[folder.final_output];
        ensure!(
            (count > 0 || remaining == 0) && (count <= 1 || has_sizes),
            "invalid_7z_payload_sizes"
        );
        for _ in 1..count {
            let size = bytes.seven_int()?;
            remaining = remaining
                .checked_sub(size)
                .ok_or_else(|| anyhow!("invalid_7z_payload_sizes"))?;
            folder.members.push((size, None));
        }
        if count > 0 {
            folder
                .members
                .push((remaining, if count == 1 { folder.crc } else { None }));
        }
        if count != 1 || folder.crc.is_none() {
            crc_slots += count;
        }
    }
    if bytes.rest.first() == Some(&10) {
        bytes.u8()?;
        let values = checksums(bytes, crc_slots)?;
        let mut values = values.into_iter();
        for folder in folders {
            if folder.members.len() != 1 || folder.crc.is_none() {
                for (_, crc) in &mut folder.members {
                    *crc = values.next().unwrap();
                }
            }
        }
    }
    tag(bytes, 0)
}

fn streams<'a>(bytes: &mut Bytes<'a>) -> Result<Streams<'a>> {
    let pack = pack(bytes)?;
    let mut folders = unpack(bytes)?;
    let has_substreams = bytes.rest.first() == Some(&8);
    if has_substreams {
        substreams(bytes, &mut folders)?;
    } else {
        for folder in &mut folders {
            folder
                .members
                .push((folder.unpacked[folder.final_output], folder.crc));
        }
    }
    tag(bytes, 0)?;
    ensure!(
        folders
            .iter()
            .map(|folder| folder.packed.len())
            .sum::<usize>()
            == pack.sizes.len(),
        "invalid_7z_payload_sizes"
    );
    Ok(Streams {
        pack,
        folders,
        has_substreams,
    })
}

enum Codec {
    Copy,
    Lzma(u8, u32),
    Lzma2(u32),
    Aes(u8, Vec<u8>, [u8; 16]),
}

fn codec(coder: &Coder<'_>) -> Result<Codec> {
    let props = coder.properties;
    let dict_limit = MAX_HEADER as u32;
    match coder.method {
        COPY if props.is_empty() => Ok(Codec::Copy),
        LZMA => {
            ensure!(
                props.len() == 5 && props[0] < 225,
                "invalid_7z_header_codec"
            );
            let dict_size = u32::from_le_bytes(props[1..5].try_into()?);
            ensure!(dict_size <= dict_limit, "7z_header_dictionary_limit");
            Ok(Codec::Lzma(props[0], dict_size))
        }
        LZMA2 => {
            ensure!(
                props.len() == 1 && props[0] <= 40,
                "invalid_7z_header_codec"
            );
            let prop = props[0];
            let dict_size = if prop == 40 {
                u32::MAX
            } else {
                (2 | u32::from(prop & 1)) << (prop / 2 + 11)
            };
            ensure!(dict_size <= dict_limit, "7z_header_dictionary_limit");
            Ok(Codec::Lzma2(dict_size))
        }
        AES => {
            ensure!(
                props.len() >= 2 && props[0] & 0xc0 != 0,
                "invalid_7z_header_encryption"
            );
            let power = props[0] & 0x3f;
            ensure!(power <= MAX_KDF_POWER, "7z_header_password_cost_limit");
            let salt_size = usize::from((props[0] >> 7) + (props[1] >> 4));
            let iv_size = usize::from(((props[0] >> 6) & 1) + (props[1] & 15));
            ensure!(
                salt_size <= 16 && iv_size <= 16 && props.len() == 2 + salt_size + iv_size,
                "invalid_7z_header_encryption"
            );
            let mut iv = [0; 16];
            iv[..iv_size].copy_from_slice(&props[2 + salt_size..]);
            Ok(Codec::Aes(power, props[2..2 + salt_size].to_vec(), iv))
        }
        _ => bail!("unsupported_7z_header_codec"),
    }
}

fn decode(
    fp: &Archive<'_>,
    packed: &[u8],
    codecs: &[Codec],
    sizes: &[u64],
    password: Option<&str>,
) -> Result<Vec<u8>> {
    let mut data = packed.to_vec();
    for (codec, &expected) in codecs.iter().zip(sizes) {
        fp.time_left()?;
        match codec {
            Codec::Copy => {}
            Codec::Lzma(prop, dict) => {
                let reader =
                    LzmaReader::new_with_props(data.as_slice(), expected, *prop, *dict, None)?;
                data = decode_stream(fp, reader, expected)?;
            }
            Codec::Lzma2(dict) => {
                let reader = Lzma2Reader::new(data.as_slice(), *dict, None);
                data = decode_stream(fp, reader, expected)?;
            }
            Codec::Aes(power, salt, iv) => {
                ensure!(
                    data.len() % 16 == 0
                        && data.len() as u64 >= expected
                        && data.len() as u64 - expected < 16,
                    "invalid_7z_header_encryption"
                );
                let password: Vec<_> = password
                    .ok_or_else(|| anyhow!("header_password_required"))?
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect();
                let mut sha = Sha256::new();
                for round in 0..(1_u64 << power) {
                    if round % 16384 == 0 {
                        fp.time_left()?;
                    }
                    sha.update(salt);
                    sha.update(&password);
                    sha.update(round.to_le_bytes());
                }
                cbc_decrypt(&Aes256::new_from_slice(&sha.finalize())?, *iv, &mut data);
                data.truncate(expected as usize);
            }
        }
        ensure!(data.len() as u64 == expected, "invalid_7z_decoded_size");
    }
    Ok(data)
}

fn decode_stream(fp: &Archive<'_>, mut reader: impl Read, expected: u64) -> Result<Vec<u8>> {
    let mut data = Vec::with_capacity(expected as usize);
    let mut block = [0; 65536];
    loop {
        fp.time_left()?;
        let count = reader.read(&mut block)?;
        if count == 0 {
            return Ok(data);
        }
        ensure!(
            count as u64 <= expected - data.len() as u64,
            "invalid_7z_decoded_size"
        );
        data.extend_from_slice(&block[..count]);
    }
}

pub fn inspect(fp: &mut Archive<'_>, passwords: &[&str]) -> Result<Manifest> {
    ensure!(
        fp.size >= SIGNATURE_HEADER_SIZE as u64,
        "incomplete_7z_header"
    );
    let start = fp.read(0, SIGNATURE_HEADER_SIZE as u64, false)?;
    let header = StartHeader::parse(&start).map_err(|error| {
        anyhow!(match error {
            StartHeaderError::Incomplete => "incomplete_7z_header",
            StartHeaderError::Signature => "not_7z",
            StartHeaderError::Version => "unsupported_7z_version",
            StartHeaderError::Checksum => "invalid_7z_start_crc",
        })
    })?;
    let StartHeader::Present(header) = header else {
        bail!("invalid_7z_start_crc");
    };
    let range = header
        .range(fp.size)
        .ok_or_else(|| anyhow!("invalid_7z_header_bounds"))?;
    ensure!(
        (1..=MAX_HEADER).contains(&header.size()) && range.end == fp.size,
        "invalid_7z_header_bounds"
    );
    let next = range.start;
    let data = fp.read(next, header.size(), false)?;
    ensure!(header.verifies(&data), "invalid_7z_next_crc");
    match data[0] {
        1 => manifest(&data, next),
        0x17 => {
            let mut descriptors = Bytes::new(&data[1..]);
            let streams = streams(&mut descriptors)?;
            ensure!(descriptors.rest.is_empty(), "invalid_7z_encoded_header");
            ensure!(
                streams.pack.sizes.len() == 1
                    && streams.folders.len() == 1
                    && !streams.has_substreams,
                "unsupported_7z_header_streams"
            );
            let folder = &streams.folders[0];
            let count = folder.coders.len();
            ensure!(
                folder.packed == [0]
                    && folder
                        .binds
                        .iter()
                        .copied()
                        .eq((1..count).map(|i| (i, i - 1)))
                    && folder
                        .coders
                        .iter()
                        .all(|c| c.inputs == 1 && c.outputs == 1),
                "unsupported_7z_header_codec"
            );
            ensure!(
                folder.unpacked.iter().all(|&n| n <= MAX_HEADER),
                "7z_decoded_header_limit"
            );
            let codecs = folder
                .coders
                .iter()
                .map(codec)
                .collect::<Result<Vec<_>>>()?;
            let encrypted = codecs
                .iter()
                .filter(|c| matches!(c, Codec::Aes(..)))
                .count();
            ensure!(
                encrypted <= 1
                    && codecs
                        .iter()
                        .filter(|c| matches!(c, Codec::Lzma(..) | Codec::Lzma2(..)))
                        .count()
                        <= 1,
                "unsupported_7z_header_codec"
            );
            let packed_start = streams
                .pack
                .offset
                .checked_add(SIGNATURE_HEADER_SIZE as u64)
                .ok_or_else(|| anyhow!("invalid_7z_header_bounds"))?;
            let packed_size = streams.pack.sizes[0];
            ensure!(
                packed_start < next && (1..=next - packed_start).contains(&packed_size),
                "invalid_7z_header_bounds"
            );
            ensure!(packed_size <= fp.limits.bytes, "7z_packed_header_limit");
            let packed = fp.read(packed_start, packed_size, false)?;
            ensure!(
                streams.pack.checksums[0].is_none_or(|crc| crc32fast::hash(&packed) == crc),
                "invalid_7z_packed_crc"
            );
            let decode_header = |password| {
                let data = decode(fp, &packed, &codecs, &folder.unpacked, password)?;
                ensure!(
                    folder.crc.is_none_or(|crc| crc32fast::hash(&data) == crc),
                    "invalid_7z_decoded_crc"
                );
                manifest(&data, packed_start)
            };
            if encrypted == 0 {
                return decode_header(None);
            }
            for password in passwords {
                match decode_header(Some(password)) {
                    Ok(mut result) => {
                        result.password = Some((*password).to_owned());
                        return Ok(result);
                    }
                    Err(error) if error.to_string() == "archive_inspection_time_budget" => {
                        return Err(error);
                    }
                    Err(_) => {}
                }
            }
            bail!("header_password_required")
        }
        _ => bail!("unsupported_7z_header"),
    }
}

fn manifest(data: &[u8], payload_end: u64) -> Result<Manifest> {
    let mut bytes = Bytes::new(data);
    tag(&mut bytes, 1)?;
    if bytes.rest.first() == Some(&2) {
        bytes.u8()?;
        while bytes.u8()? != 0 {
            let length = bounded(&mut bytes, MAX_HEADER as usize)?;
            bytes.take(length)?;
        }
    }
    ensure!(
        bytes.rest.first() != Some(&3),
        "external_7z_metadata_streams"
    );
    let streams = if bytes.rest.first() == Some(&4) {
        bytes.u8()?;
        Some(streams(&mut bytes)?)
    } else {
        None
    };
    tag(&mut bytes, 5).map_err(|_| anyhow!("empty_7z_archive"))?;
    let count = bounded(&mut bytes, MAX_ENTRIES)?;
    ensure!(count > 0, "7z_file_count_limit");
    let (mut names, mut empty, mut empty_file, mut attributes) = (None, None, None, None);
    let mut seen = [false; 26];
    loop {
        let kind = bytes.u8()?;
        if kind == 0 {
            break;
        }
        ensure!(
            matches!(kind, 14 | 15 | 17..=21 | 25),
            "unsupported_7z_file_property"
        );
        ensure!(
            kind == 25 || !std::mem::replace(&mut seen[kind as usize], true),
            "duplicate_7z_file_property"
        );
        let size = bounded(&mut bytes, MAX_HEADER as usize)?;
        let mut field = Bytes::new(bytes.take(size)?);
        match kind {
            14 => empty = Some(flags(&mut field, count)?),
            15 => {
                let streams: &Vec<bool> = empty
                    .as_ref()
                    .ok_or_else(|| anyhow!("invalid_7z_file_properties"))?;
                let number = streams.iter().filter(|&&stream| stream).count();
                empty_file = Some(flags(&mut field, number)?);
            }
            17 => {
                tag(&mut field, 0).map_err(|_| anyhow!("external_7z_file_properties"))?;
                ensure!(
                    field.rest.len() % 2 == 0 && count <= field.rest.len() / 2,
                    "invalid_7z_file_properties"
                );
                let mut paths = Vec::new();
                let mut path = Vec::new();
                while !field.rest.is_empty() {
                    let unit = field.u16()?;
                    if unit == 0 {
                        paths.push(
                            String::from_utf16(&path)
                                .map_err(|_| anyhow!("invalid_7z_filename"))?,
                        );
                        path.clear();
                        ensure!(paths.len() <= count, "invalid_7z_file_properties");
                    } else {
                        path.push(unit);
                    }
                }
                ensure!(
                    path.is_empty() && paths.len() == count,
                    "invalid_7z_file_properties"
                );
                names = Some(paths);
            }
            18..=21 => {
                let defined = defined(&mut field, count)?;
                tag(&mut field, 0).map_err(|_| anyhow!("external_7z_file_properties"))?;
                if kind == 21 {
                    attributes = Some(
                        defined
                            .into_iter()
                            .map(|flag| if flag { field.u32() } else { Ok(0) })
                            .collect::<Result<Vec<_>>>()?,
                    );
                } else {
                    field.take(defined.iter().filter(|&&set| set).count() * 8)?;
                }
            }
            25 => {
                field.take(field.rest.len())?;
            }
            _ => unreachable!(),
        }
        ensure!(field.rest.is_empty(), "invalid_7z_file_properties");
    }
    tag(&mut bytes, 0)?;
    ensure!(bytes.rest.is_empty(), "invalid_7z_headers");
    let names = names.ok_or_else(|| anyhow!("unnamed_7z_members"))?;
    let empty = empty.unwrap_or_else(|| vec![false; count]);
    let attributes = attributes.unwrap_or_else(|| vec![0; count]);
    let mut empty_file = empty_file.into_iter().flatten();
    let mut members = Vec::new();
    if let Some(streams) = streams {
        let mut position = streams
            .pack
            .offset
            .checked_add(SIGNATURE_HEADER_SIZE as u64)
            .ok_or_else(|| anyhow!("invalid_7z_payload_bounds"))?;
        ensure!(position <= payload_end, "invalid_7z_payload_bounds");
        let one_pack_per_folder = streams.pack.sizes.len() == streams.folders.len();
        let mut sizes = streams.pack.sizes.into_iter();
        for folder in streams.folders {
            let packed = sizes
                .by_ref()
                .take(folder.packed.len())
                .try_fold(0_u64, |n, size| {
                    n.checked_add(size)
                        .ok_or_else(|| anyhow!("invalid_7z_payload_bounds"))
                })?;
            ensure!(
                packed <= payload_end - position,
                "invalid_7z_payload_bounds"
            );
            let stored = one_pack_per_folder
                && folder.coders.len() == 1
                && folder.coders[0].method == COPY
                && folder.coders[0].properties.is_empty()
                && folder.coders[0].inputs == 1
                && folder.coders[0].outputs == 1
                && folder.packed == [0]
                && folder.binds.is_empty()
                && folder.unpacked[folder.final_output] == packed;
            let encrypted = folder.coders.iter().any(|c| c.method == AES);
            let mut offset = position;
            for (size, crc) in folder.members {
                let start = stored.then_some(offset);
                if stored {
                    ensure!(size <= payload_end - offset, "package_member_out_of_bounds");
                    offset += size;
                }
                members.push((size, crc, encrypted, start));
            }
            position += packed;
        }
    }
    ensure!(
        empty.iter().filter(|&&empty| !empty).count() == members.len(),
        "invalid_7z_payload_sizes"
    );
    let mut members = members.into_iter();
    let (mut entries, mut stored) = (Vec::with_capacity(count), Vec::with_capacity(count));
    for ((path, empty), attr) in names.into_iter().zip(empty).zip(attributes) {
        let (size_bytes, crc32, encrypted, offset) = if empty {
            (0, None, false, None)
        } else {
            members.next().unwrap()
        };
        let directory = if empty {
            !empty_file.next().unwrap_or(false)
        } else {
            false
        };
        let special = is_special_seven(attr, directory);
        entries.push(Entry {
            path,
            size_bytes,
            directory,
            special,
            encrypted,
            crc32,
        });
        stored.push(offset);
    }
    Ok(Manifest {
        entries,
        stored,
        password: None,
    })
}
