//! Validate actual ZIP entries before the decompressor indexes names.

use std::collections::BTreeSet;
use std::io::{Read, Seek, SeekFrom};

use super::{Error, MANIFEST, PAYLOAD_FILES};

const FILES: usize = PAYLOAD_FILES.len() + 1;
const EOCD_LEN: usize = 22;
const MAX_TAIL: usize = EOCD_LEN + u16::MAX as usize;

struct Entry {
    name: Vec<u8>,
    local: u64,
    flags: u16,
    method: u16,
    crc: u32,
    compressed: u32,
    plain: u32,
}

pub(super) fn validate(input: &mut (impl Read + Seek), size: u64) -> Result<(), Error> {
    let tail_len = size.min(MAX_TAIL as u64) as usize;
    let mut tail = vec![0; tail_len];
    input.seek(SeekFrom::End(-(tail_len as i64)))?;
    input.read_exact(&mut tail)?;
    let end_record = tail
        .windows(4)
        .enumerate()
        .rev()
        .find_map(|(index, magic)| {
            if magic != b"PK\x05\x06" {
                return None;
            }
            let record = tail.get(index..)?;
            (record.len() >= EOCD_LEN && record.len() == EOCD_LEN + usize::from(word(record, 20)))
                .then_some(record)
        })
        .ok_or(Error::Invalid)?;
    // All supported sizes fit ZIP32, including the entire central directory.
    if word(end_record, 4) != 0
        || word(end_record, 6) != 0
        || usize::from(word(end_record, 8)) != FILES
        || usize::from(word(end_record, 10)) != FILES
    {
        return Err(Error::Invalid);
    }
    let central = u64::from(dword(end_record, 16));
    let end = size - end_record.len() as u64;
    if central + u64::from(dword(end_record, 12)) != end {
        return Err(Error::Invalid);
    }
    let mut entries = Vec::with_capacity(FILES);
    let mut names = BTreeSet::new();
    input.seek(SeekFrom::Start(central))?;
    for _ in 0..FILES {
        let mut head = [0; 46];
        input.read_exact(&mut head)?;
        let name_len = usize::from(word(&head, 28));
        let flags = word(&head, 8);
        let method = word(&head, 10);
        if &head[..4] != b"PK\x01\x02"
            || !(1..=32).contains(&name_len)
            || flags & !0x080e != 0
            || !matches!(method, 0 | 8)
            || word(&head, 34) != 0
        {
            return Err(Error::Invalid);
        }
        let mut name = vec![0; name_len];
        input.read_exact(&mut name)?;
        if !std::iter::once(MANIFEST)
            .chain(PAYLOAD_FILES)
            .any(|path| path.as_bytes() == name)
            || !names.insert(name.clone())
        {
            return Err(Error::Invalid);
        }
        let local = u64::from(dword(&head, 42));
        let compressed = dword(&head, 20);
        let plain = dword(&head, 24);
        if local >= central || u64::from(compressed) > size || u64::from(plain) > super::MAX_ARCHIVE
        {
            return Err(Error::Invalid);
        }
        entries.push(Entry {
            name,
            local,
            flags,
            method,
            crc: dword(&head, 16),
            compressed,
            plain,
        });
        let extras = i64::from(word(&head, 30)) + i64::from(word(&head, 32));
        if input.seek(SeekFrom::Current(extras))? > end {
            return Err(Error::Invalid);
        }
    }
    if input.stream_position()? != end {
        return Err(Error::Invalid);
    }
    entries.sort_by_key(|entry| entry.local);
    let mut expected = 0;
    for entry in entries {
        if entry.local != expected {
            return Err(Error::Invalid);
        }
        expected = local_end(input, &entry, central)?;
    }
    if expected != central {
        return Err(Error::Invalid);
    }
    Ok(())
}

fn local_end(input: &mut (impl Read + Seek), entry: &Entry, central: u64) -> Result<u64, Error> {
    input.seek(SeekFrom::Start(entry.local))?;
    let mut head = [0; 30];
    input.read_exact(&mut head)?;
    if &head[..4] != b"PK\x03\x04"
        || word(&head, 6) != entry.flags
        || word(&head, 8) != entry.method
        || usize::from(word(&head, 26)) != entry.name.len()
    {
        return Err(Error::Invalid);
    }
    let mut name = vec![0; entry.name.len()];
    input.read_exact(&mut name)?;
    if name != entry.name {
        return Err(Error::Invalid);
    }
    let descriptor = entry.flags & 8 != 0;
    if !descriptor
        && (dword(&head, 14), dword(&head, 18), dword(&head, 22))
            != (entry.crc, entry.compressed, entry.plain)
    {
        return Err(Error::Invalid);
    }
    let data_start = input.stream_position()? + u64::from(word(&head, 28));
    let end = data_start + u64::from(entry.compressed);
    if end > central {
        return Err(Error::Invalid);
    }
    if !descriptor {
        return Ok(end);
    }
    input.seek(SeekFrom::Start(end))?;
    let mut data = [0; 12];
    input.read_exact(&mut data)?;
    let values = if &data[..4] == b"PK\x07\x08" {
        let mut plain = [0; 4];
        input.read_exact(&mut plain)?;
        (dword(&data, 4), dword(&data, 8), u32::from_le_bytes(plain))
    } else {
        (dword(&data, 0), dword(&data, 4), dword(&data, 8))
    };
    if values != (entry.crc, entry.compressed, entry.plain) {
        return Err(Error::Invalid);
    }
    Ok(input.stream_position()?)
}

fn word(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([data[offset], data[offset + 1]])
}

fn dword(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}
