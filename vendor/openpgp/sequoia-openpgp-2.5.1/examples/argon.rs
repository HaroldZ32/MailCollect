//! Encrypt a message using a password protected with Argon2.

use std::env;
use std::io::Write as _;
use std::time::SystemTime;

use anyhow::Context;

use sequoia_openpgp as openpgp;
use openpgp::Packet;
use openpgp::PacketPile;
use openpgp::crypto::S2K;
use openpgp::packet::SKESK;
use openpgp::parse::Parse;
use openpgp::serialize::stream::Encryptor;
use openpgp::serialize::stream::LiteralWriter;
use openpgp::serialize::stream::Message;

fn main() -> openpgp::Result<()> {
    let args: Vec<_> = env::args().collect();

    let s2k = if args.len() == 1 {
        S2K::argon2_defaults().expect("can argon2")
    } else if args.len() == 4 {
        let t = args[1].parse().context("Parsing t")?;
        let p = args[2].parse().context("Parsing p")?;
        let m = args[3].parse().context("Parsing m")?;

        S2K::argon2(t, p, m).context("Constructing argon s2k")?
    } else {
        eprintln!("Usage: {} [T_PASSES P_PARALLELISM M_LOG2_MEMORY]", args[0]);
        std::process::exit(1);
    };

    let &S2K::Argon2 {
        t, p, m, ..
    } = &s2k else {
        panic!("Should have gotten an Argon2 S2K specifier");
    };

    const PASSWORD: &str = "12345";
    const MESSAGE: &[u8] = b"foo";

    // Encrypt.
    let start = SystemTime::now();

    let mut encrypted_message = vec![];
    let message = Message::new(&mut encrypted_message);
    let message = Encryptor::with_passwords(message, Some(PASSWORD))
        .s2k(s2k.clone())
        .build()
        .expect("Can build message");
    let mut message = LiteralWriter::new(message).build()
        .expect("can create a literal writer");

    message.write_all(MESSAGE)
        .expect("can write to encryptor");
    message.finalize()
        .expect("can encrypt message");

    let ms = SystemTime::now().duration_since(start).unwrap()
        .as_millis();
    println!("t={} p={} m={}: {}.{:0>3}s",
             t, p, m, ms / 1000, ms % 1000);

    // Check the SKESK packet.
    let pp = PacketPile::from_bytes(&encrypted_message)
        .expect("can parse encrypted message");
    let Packet::SKESK(skesk) = pp.into_children().next()
        .expect("have a packet")
    else {
        panic!("Expected an SKESK packet");
    };

    let got_s2k = match skesk {
        SKESK::V4(ref skesk) => skesk.s2k(),
        SKESK::V6(ref skesk) => skesk.s2k(),
        _ => panic!("Unsupported SKESK version"),
    };
    assert_eq!(&s2k, got_s2k);

    Ok(())
}
