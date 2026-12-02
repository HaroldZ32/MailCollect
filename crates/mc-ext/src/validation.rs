use std::collections::BTreeSet;

use mc_shared::extensions::{MAX_MANIFEST, MAX_MODULE, Manifest};
use wasmparser::{Encoding, Parser, Payload};

use crate::Error;

/// Parses and normalizes the supplied v1 manifest.
pub fn manifest(bytes: &[u8]) -> Result<Manifest, Error> {
    if bytes.len() > MAX_MANIFEST {
        return Err(Error::InvalidPackage);
    }
    let mut manifest: Manifest =
        serde_json::from_slice(bytes).map_err(|_| Error::InvalidPackage)?;
    let canonical: BTreeSet<_> = manifest.capabilities().collect();
    let declared: BTreeSet<_> = manifest.permissions.iter().copied().collect();
    if manifest.api_version != 1
        || !id(&manifest.id, 64, b".-")
        || manifest.version.len() > 64
        || semver::Version::parse(&manifest.version).is_err()
        || canonical != declared
        || manifest.permissions.len() != declared.len()
        || manifest.commands.len() > 16
        || manifest.columns.len() > 16
        || manifest.transforms.len() > 16
    {
        return Err(Error::InvalidPackage);
    }
    normalize(&mut manifest.name)?;
    let mut names = BTreeSet::new();
    for (key, label) in manifest
        .commands
        .iter_mut()
        .map(|item| (&item.id, &mut item.label))
        .chain(
            manifest
                .columns
                .iter_mut()
                .chain(&mut manifest.transforms)
                .map(|item| (&item.id, &mut item.label)),
        )
    {
        if !id(key, 32, b"_-") || !names.insert(key) {
            return Err(Error::InvalidPackage);
        }
        normalize(label)?;
    }
    Ok(manifest)
}

fn normalize(value: &mut String) -> Result<(), Error> {
    let normalized = value.trim();
    if normalized.is_empty()
        || normalized.chars().count() > 80
        || value.chars().any(char::is_control)
    {
        return Err(Error::InvalidPackage);
    }
    if value.len() != normalized.len() {
        *value = normalized.to_owned();
    }
    Ok(())
}

fn id(value: &str, max: usize, punctuation: &[u8]) -> bool {
    let mut bytes = value.bytes();
    value.len() <= max
        && bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || punctuation.contains(&byte)
        })
}

pub(super) fn module(bytes: &[u8]) -> Result<(), Error> {
    if bytes.is_empty() || bytes.len() > MAX_MODULE {
        return Err(Error::InvalidPackage);
    }
    let mut memory_count = 0;
    for payload in Parser::new(0).parse_all(bytes) {
        match payload.map_err(|_| Error::InvalidPackage)? {
            Payload::Version {
                encoding: Encoding::Module,
                ..
            } => {}
            Payload::Version { .. } | Payload::StartSection { .. } => {
                return Err(Error::InvalidPackage);
            }
            Payload::ImportSection(section) if section.count() != 0 => {
                return Err(Error::InvalidPackage);
            }
            Payload::MemorySection(section) => {
                for memory in section {
                    let memory = memory.map_err(|_| Error::InvalidPackage)?;
                    memory_count += 1;
                    if memory_count != 1
                        || memory.memory64
                        || memory.shared
                        || memory.initial > 256
                        || memory.page_size_log2.is_some()
                    {
                        return Err(Error::InvalidPackage);
                    }
                }
            }
            _ => {}
        }
    }
    if memory_count == 1 {
        Ok(())
    } else {
        Err(Error::InvalidPackage)
    }
}
