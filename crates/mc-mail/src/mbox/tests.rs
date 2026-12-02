use std::io::{BufReader, Cursor};

use super::*;

#[test]
fn preserve_multiple_messages_endings_blank_lines_and_from_quoting() {
    let a = b"From: test@example.test\r\nSubject: A\r\n\r\nFrom a sentence\r\n>From a quote\r\n>>From twice\r\n\r\n";
    let b = b"From: test@example.test\nSubject: B\n\nAnother message\n";
    let mut archive = Vec::new();
    write_message(&mut archive, a).expect("write first message");
    write_message(&mut archive, b).expect("write second message");
    assert!(archive.windows(7).any(|run| run == b">>From "));
    let mut reader = Reader::new(BufReader::with_capacity(3, Cursor::new(archive)));
    assert_eq!(
        reader.next_message().expect("first").as_deref(),
        Some(a.as_slice())
    );
    assert_eq!(
        reader.next_message().expect("second").as_deref(),
        Some(b.as_slice())
    );
    assert!(reader.next_message().expect("eof").is_none());
}

#[test]
fn invalid_framing_is_rejected() {
    for raw in [
        b"".as_slice(),
        b"not an mbox\n",
        SEPARATOR,
        b"From sender Wed Dec 1 nonsense 2026\n",
    ] {
        let mut reader = Reader::new(Cursor::new(raw));
        assert!(matches!(reader.next_message(), Err(Error::Framing)));
    }
}

#[test]
fn record_limit_counts_recovered_bytes_across_small_buffer_reads() {
    let mut input = SEPARATOR.to_vec();
    input.extend_from_slice(&vec![b'x'; MAX_MESSAGE + 1]);
    let mut reader = Reader::new(BufReader::new(Cursor::new(input)));
    assert!(matches!(reader.next_message(), Err(Error::Limit)));
}
