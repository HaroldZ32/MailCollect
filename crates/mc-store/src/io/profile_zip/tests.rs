use std::io::Cursor;

use super::*;

fn fixture() -> Payloads {
    let mut all = Payloads::default();
    for path in PAYLOAD_FILES {
        let mut file = tempfile::tempfile().expect("temporary payload");
        file.write_all(path.as_bytes())
            .expect("write synthetic payload");
        all.insert(path, file).expect("unique payload");
    }
    all
}

#[test]
fn round_trip_six_named_payloads() {
    let mut copy = read(write(fixture()).expect("zip writer")).expect("valid archive");
    for path in PAYLOAD_FILES {
        let mut actual = String::new();
        copy.take(path)
            .expect("payload")
            .read_to_string(&mut actual)
            .expect("read synthetic payload");
        assert_eq!(path, actual);
    }
}

fn archive_bytes() -> Vec<u8> {
    let mut bytes = Vec::new();
    write(fixture())
        .expect("zip writer")
        .read_to_end(&mut bytes)
        .expect("read archive");
    bytes
}

#[test]
fn rejects_duplicate_central_names_mismatched_local_names_and_flagged_encryption() {
    let bytes = archive_bytes();
    let central = |raw: &[u8]| {
        raw.windows(4)
            .position(|magic| magic == b"PK\x01\x02")
            .expect("ZIP directory")
    };
    let mut duplicate = bytes.clone();
    let start = central(&duplicate);
    let target = duplicate[start..]
        .windows(12)
        .position(|name| name == b"settings.json".get(..12).expect("prefix"))
        .expect("entry")
        + start;
    duplicate[target..target + 13].copy_from_slice(b"manifest.json");
    assert!(read(Cursor::new(duplicate)).is_err());
    let mut renamed = bytes.clone();
    renamed[30] = b'X';
    assert!(read(Cursor::new(renamed)).is_err());
    let mut encrypted = bytes.clone();
    encrypted[start + 8] |= 1;
    assert!(read(Cursor::new(encrypted)).is_err());
}

#[test]
fn rejects_executable_entries_corruption_and_truncated_archives() {
    let bytes = archive_bytes();
    let mut executable = bytes.clone();
    let start = executable
        .windows(4)
        .position(|magic| magic == b"PK\x01\x02")
        .expect("ZIP directory");
    executable[start + 40] |= 1;
    assert!(read(Cursor::new(executable)).is_err());
    let mut corrupted = bytes.clone();
    let trusted = ZipArchive::new(Cursor::new(&bytes)).expect("archive");
    let mut trusted = trusted;
    let begin = trusted
        .by_index(0)
        .expect("first member")
        .data_start()
        .expect("first member data position");
    corrupted[usize::try_from(begin).expect("fixture offset fits usize")] ^= 0xff;
    assert!(read(Cursor::new(corrupted)).is_err());
    assert!(read(Cursor::new(&bytes[..bytes.len() - 1])).is_err());
}

#[test]
fn valid_zip_with_wrong_logical_digest_is_rejected() {
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default();
    let mut entries = Vec::new();
    for path in PAYLOAD_FILES {
        archive.start_file(path, options).expect("file header");
        let mut data = Cursor::new(path.as_bytes());
        entries.push(copy_entry(&mut data, &mut archive, path, MAX_ARCHIVE).expect("entry"));
    }
    entries.first_mut().expect("one file").sha256 = "0".repeat(64);
    archive
        .start_file(MANIFEST, options)
        .expect("manifest header");
    serde_json::to_writer(
        &mut archive,
        &Manifest {
            schema_version: 1,
            files: entries,
        },
    )
    .expect("manifest body");
    assert!(matches!(
        read(archive.finish().expect("finished ZIP")),
        Err(Error::Invalid)
    ));
}

#[test]
#[ignore = "explicit large streaming fixture"]
fn hundred_mib_expands_into_anonymous_files() {
    const TOTAL: u64 = 100 * 1024 * 1024;
    let mut fixtures = fixture();
    let mut contacts = fixtures
        .take("contacts.vcf")
        .expect("old fixture placeholder");
    contacts.set_len(0).expect("reset only fixture file");
    contacts.rewind().expect("rewind fixture");
    let row =
        b"BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Example\r\nEMAIL:name@example.test\r\nEND:VCARD\r\n";
    let block = row.repeat(1024);
    let mut size = 0;
    let mut expected = Sha256::new();
    while size < TOTAL {
        contacts
            .write_all(&block)
            .expect("append generated valid vCard");
        expected.update(&block);
        size += block.len() as u64;
    }
    fixtures
        .insert("contacts.vcf", contacts)
        .expect("replace fixture payload");
    let archive = write(fixtures).expect("streaming compressed ZIP");
    let archive_size = archive.metadata().expect("metadata").len();
    let mut output = read(archive).expect("verify compressed ZIP");
    let mut contacts = output.take("contacts.vcf").expect("6-file archive member");
    let actual = copy_entry(&mut contacts, &mut std::io::sink(), "contacts.vcf", size)
        .expect("stream reread");
    let digest = expected
        .finalize()
        .into_iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(actual.sha256, digest);
    assert_eq!(actual.size, size);
    println!("profile ZIP compressed={archive_size} contacts={size} SHA-256={digest}");
}
