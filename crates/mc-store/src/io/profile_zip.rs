//! Profile ZIP v1 materialized as bounded anonymous files, never extracted by path.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

mod directory;

pub const MAX_ARCHIVE: u64 = 2 * 1024 * 1024 * 1024;
const MAX_MANIFEST: u64 = 64 * 1024;
const MANIFEST: &str = "manifest.json";
pub const PAYLOAD_FILES: [&str; 6] = [
    "profile.json",
    "settings.json",
    "contacts.vcf",
    "calendar.ics",
    "rules.json",
    "themes.json",
];

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("could not read or write profile archive")]
    Io(#[from] io::Error),
    #[error("invalid profile ZIP structure or manifest")]
    Invalid,
    #[error("profile ZIP exceeds its size limit")]
    Limit,
}

impl From<zip::result::ZipError> for Error {
    fn from(value: zip::result::ZipError) -> Self {
        match value {
            zip::result::ZipError::Io(error) if error.kind() == io::ErrorKind::StorageFull => {
                Self::Io(error)
            }
            _ => Self::Invalid,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    schema_version: u8,
    files: Vec<Entry>,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    sha256: String,
    size: u64,
}

/// Validated payloads are still at the original archive byte level. Semantic
/// DTO parsing and forward-only transactional merge belong to the caller.
#[derive(Default)]
pub struct Payloads(BTreeMap<String, File>);

impl Payloads {
    pub fn insert(&mut self, path: &str, file: File) -> Result<(), Error> {
        if !PAYLOAD_FILES.contains(&path) || self.0.contains_key(path) {
            return Err(Error::Invalid);
        }
        self.0.insert(path.to_owned(), file);
        Ok(())
    }

    pub fn take(&mut self, path: &str) -> Result<File, Error> {
        self.0.remove(path).ok_or(Error::Invalid)
    }
}

/// Reads and checks every compressed entry and its length and SHA-256 before exposing any payloads.
pub fn read(mut input: impl Read + Seek) -> Result<Payloads, Error> {
    let size = input.seek(SeekFrom::End(0))?;
    if size > MAX_ARCHIVE {
        return Err(Error::Limit);
    }
    directory::validate(&mut input, size)?;
    input.rewind()?;
    let mut archive = ZipArchive::new(input)?;
    if archive.offset() != 0 || archive.len() != PAYLOAD_FILES.len() + 1 {
        return Err(Error::Invalid);
    }
    archive.validate_header_consistency()?;
    let mut manifest = None;
    let mut entries = BTreeMap::new();
    let mut payloads = Payloads::default();
    let mut remaining = MAX_ARCHIVE;
    for index in 0..archive.len() {
        let mut file = archive.by_index(index)?;
        let path = file.name()?.into_owned();
        if !file.is_file()
            || file.encrypted()
            || file
                .unix_mode()
                .is_some_and(|mode| mode & 0o111 != 0 || !matches!(mode & 0o170000, 0 | 0o100000))
            || file.name_raw() != path.as_bytes()
            || file.size() > remaining
        {
            return Err(Error::Invalid);
        }
        let expected = file.size();
        if path == MANIFEST {
            if expected > MAX_MANIFEST || manifest.is_some() {
                return Err(Error::Invalid);
            }
            let mut bytes = Vec::new();
            let entry = copy_entry(&mut file, &mut bytes, &path, MAX_MANIFEST.min(remaining))?;
            if entry.size != expected {
                return Err(Error::Invalid);
            }
            remaining -= entry.size;
            manifest =
                Some(serde_json::from_slice::<Manifest>(&bytes).map_err(|_| Error::Invalid)?);
        } else {
            if !PAYLOAD_FILES.contains(&path.as_str()) {
                return Err(Error::Invalid);
            }
            let mut tmp = tempfile::tempfile()?;
            let entry = copy_entry(&mut file, &mut tmp, &path, remaining)?;
            if entry.size != expected {
                return Err(Error::Invalid);
            }
            remaining -= entry.size;
            entries.insert(path.clone(), entry);
            tmp.rewind()?;
            payloads.insert(&path, tmp)?;
        }
    }
    let manifest = manifest.ok_or(Error::Invalid)?;
    if manifest.schema_version != 1 || manifest.files.len() != PAYLOAD_FILES.len() {
        return Err(Error::Invalid);
    }
    let mut names = BTreeSet::new();
    for entry in manifest.files {
        if entries.get(&entry.path) != Some(&entry) || !names.insert(entry.path) {
            return Err(Error::Invalid);
        }
    }
    Ok(payloads)
}

/// Writes a new archive and manifest. The caller receives no archive until it finishes.
pub fn write(mut payloads: Payloads) -> Result<File, Error> {
    let mut writer = ZipWriter::new(tempfile::tempfile()?);
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o600);
    let mut files = Vec::with_capacity(PAYLOAD_FILES.len());
    let mut remaining = MAX_ARCHIVE;
    for path in PAYLOAD_FILES {
        let mut file = payloads.take(path)?;
        file.rewind()?;
        writer.start_file(path, options)?;
        let entry = copy_entry(&mut file, &mut writer, path, remaining)?;
        remaining -= entry.size;
        files.push(entry);
    }
    let manifest = serde_json::to_vec(&Manifest {
        schema_version: 1,
        files,
    })
    .map_err(|_| Error::Invalid)?;
    if manifest.len() as u64 > remaining {
        return Err(Error::Limit);
    }
    writer.start_file(MANIFEST, options)?;
    writer.write_all(&manifest)?;
    let mut file = writer.finish()?;
    if file.seek(SeekFrom::End(0))? > MAX_ARCHIVE {
        return Err(Error::Limit);
    }
    file.rewind()?;
    Ok(file)
}

fn copy_entry(
    input: &mut impl Read,
    output: &mut impl Write,
    path: &str,
    limit: u64,
) -> Result<Entry, Error> {
    let mut digest = Sha256::new();
    let mut size = 0;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        size += count as u64;
        if size > limit {
            return Err(Error::Limit);
        }
        digest.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
    }
    let mut hash = String::with_capacity(64);
    for byte in digest.finalize() {
        write!(&mut hash, "{byte:02x}").map_err(|_| Error::Invalid)?;
    }
    Ok(Entry {
        path: path.to_owned(),
        size,
        sha256: hash,
    })
}

#[cfg(test)]
mod tests;
