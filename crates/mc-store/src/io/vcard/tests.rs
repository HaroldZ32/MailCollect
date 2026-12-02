use std::io::{BufReader, Cursor};

use super::*;

#[test]
fn reads_3_0_and_4_0_folding_and_groups_then_round_trips_utf8() {
    let raw = concat!(
        "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:示例\\, 人员\r\n\t追加\r\nitem1.EMAIL;TYPE=WORK:USER@example.test\r\nEND:VCARD\r\n",
        "BEGIN:VCARD\r\nVERSION:4.0\r\nKIND:group\r\nFN:周会组\r\nMEMBER:mailto:user@example.test\r\nEND:VCARD\r\n"
    );
    let mut reader = Reader::new(BufReader::with_capacity(4, Cursor::new(raw)));
    let contact = reader.next_card().expect("contact").expect("present");
    let group = reader.next_card().expect("group").expect("present");
    assert!(reader.next_card().expect("eof").is_none());
    assert!(
        matches!(&contact, Card::Contact { name, emails, .. } if name == "示例, 人员追加" && emails == &["USER@example.test"])
    );
    assert!(
        matches!(&group, Card::Group { members, .. } if members == &[Member::Mailbox("user@example.test".to_owned())])
    );
    let mut file = Vec::new();
    for card in [&contact, &group] {
        write_card(&mut file, card).expect("write vCard");
    }
    let mut reader = Reader::new(Cursor::new(file));
    assert_eq!(
        reader.next_card().expect("round trip the contact"),
        Some(contact)
    );
    assert_eq!(
        reader.next_card().expect("round trip the group"),
        Some(group)
    );
    assert!(reader.next_card().expect("eof").is_none());
}

#[test]
fn utf8_is_folded_at_char_boundaries_and_invalid_records_fail() {
    let card = Card::Contact {
        uid: None,
        name: "蓝鲸".repeat(60),
        emails: vec!["a@example.test".to_owned()],
    };
    let mut encoded = Vec::new();
    write_card(&mut encoded, &card).expect("encode");
    assert!(
        std::str::from_utf8(&encoded)
            .expect("UTF-8")
            .lines()
            .all(|line| line.len() <= 75)
    );
    assert_eq!(
        Reader::new(Cursor::new(encoded)).next_card().expect("read"),
        Some(card)
    );
    for invalid in [
        b"BEGIN:VCARD\r\nVERSION:2.0\r\nEND:VCARD\r\n".as_slice(),
        b"BEGIN:VCARD\nVERSION:4.0\nFN:\xff\nEND:VCARD\n",
        b"BEGIN:VCARD\nVERSION:4.0\nFN:No end\n",
    ] {
        assert!(matches!(
            Reader::new(Cursor::new(invalid)).next_card(),
            Err(Error::Invalid)
        ));
    }
}
