//! UTF-8 vCard 3.0/4.0 interchange with bounded logical records.

use std::io::{self, BufRead, Write};

pub const MAX_CARD: usize = 256 * 1024;
pub const MAX_UPLOAD: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("could not read or write vCard")]
    Io(#[from] io::Error),
    #[error("invalid UTF-8 vCard record")]
    Invalid,
    #[error("vCard exceeds its size limit")]
    Limit,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Member {
    Uid(String),
    Mailbox(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Card {
    Contact {
        uid: Option<String>,
        name: String,
        emails: Vec<String>,
    },
    Group {
        uid: Option<String>,
        name: String,
        members: Vec<Member>,
    },
}

pub struct Reader<R> {
    input: R,
    total: u64,
}

impl<R: BufRead> Reader<R> {
    pub const fn new(input: R) -> Self {
        Self { input, total: 0 }
    }

    pub fn next_card(&mut self) -> Result<Option<Card>, Error> {
        let mut bytes = Vec::new();
        loop {
            if !self.line(&mut bytes, MAX_CARD)? {
                return Ok(None);
            }
            let line = trim_end(&bytes)
                .strip_prefix(b"\xef\xbb\xbf")
                .unwrap_or(trim_end(&bytes));
            if !line.is_empty() {
                if !line.eq_ignore_ascii_case(b"BEGIN:VCARD") {
                    return Err(Error::Invalid);
                }
                break;
            }
            bytes.clear();
        }
        let mut remaining = MAX_CARD - bytes.len();
        let mut logical = Vec::new();
        let mut builder = Builder::default();
        loop {
            bytes.clear();
            if !self.line(&mut bytes, remaining)? {
                return Err(Error::Invalid);
            }
            remaining -= bytes.len();
            let line = trim_end(&bytes);
            if let Some(b' ' | b'\t') = line.first() {
                if logical.is_empty() {
                    return Err(Error::Invalid);
                }
                logical.extend_from_slice(&line[1..]);
                continue;
            }
            if !logical.is_empty() {
                builder.add(&logical)?;
                logical.clear();
            }
            if line.eq_ignore_ascii_case(b"END:VCARD") {
                return builder.finish().map(Some);
            }
            if !line.is_empty() {
                logical.extend_from_slice(line);
            }
        }
    }

    fn line(&mut self, out: &mut Vec<u8>, limit: usize) -> Result<bool, Error> {
        loop {
            let chunk = self.input.fill_buf()?;
            if chunk.is_empty() {
                return Ok(!out.is_empty());
            }
            let newline = chunk.iter().position(|byte| *byte == b'\n');
            let take = newline.map_or(chunk.len(), |index| index + 1);
            self.total += take as u64;
            if take > limit - out.len() || self.total > MAX_UPLOAD {
                return Err(Error::Limit);
            }
            out.extend_from_slice(&chunk[..take]);
            self.input.consume(take);
            if newline.is_some() {
                return Ok(true);
            }
        }
    }
}

fn trim_end(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

#[derive(Default)]
struct Builder {
    version: Option<bool>,
    name: Option<String>,
    uid: Option<String>,
    group: Option<bool>,
    emails: Vec<String>,
    members: Vec<Member>,
}

impl Builder {
    fn add(&mut self, line: &[u8]) -> Result<(), Error> {
        let line = std::str::from_utf8(line).map_err(|_| Error::Invalid)?;
        if line.chars().any(|ch| ch.is_control() && ch != '\t') {
            return Err(Error::Invalid);
        }
        let (property, raw) = property(line).ok_or(Error::Invalid)?;
        let name = property.split(';').next().ok_or(Error::Invalid)?;
        let name = name.rsplit('.').next().ok_or(Error::Invalid)?;
        match name.to_ascii_uppercase().as_str() {
            "VERSION" if self.version.is_none() => {
                self.version = Some(match raw {
                    "3.0" => false,
                    "4.0" => true,
                    _ => return Err(Error::Invalid),
                })
            }
            "FN" if self.name.is_none() => self.name = Some(unescape(raw)?),
            "UID" if self.uid.is_none() => self.uid = Some(uid(&unescape(raw)?)),
            "EMAIL" => {
                let email = mailbox(&unescape(raw)?)?;
                if !self.emails.iter().any(|known| {
                    mc_shared::contacts::email_key(known) == mc_shared::contacts::email_key(&email)
                }) {
                    self.emails.push(email);
                }
            }
            "KIND" if self.group.is_none() => self.group = Some(raw.eq_ignore_ascii_case("group")),
            "MEMBER" => self.members.push(member(raw)?),
            "FN" | "UID" | "VERSION" | "KIND" | "BEGIN" | "END" => return Err(Error::Invalid),
            _ => {}
        }
        Ok(())
    }

    fn finish(self) -> Result<Card, Error> {
        let v4 = self.version.ok_or(Error::Invalid)?;
        let name = self
            .name
            .filter(|name| !name.trim().is_empty())
            .ok_or(Error::Invalid)?;
        if self.uid.as_ref().is_some_and(|uid| uid.is_empty()) {
            return Err(Error::Invalid);
        }
        if self.group == Some(true) {
            if !v4 || !self.emails.is_empty() {
                return Err(Error::Invalid);
            }
            return Ok(Card::Group {
                uid: self.uid,
                name,
                members: self.members,
            });
        }
        if self.emails.is_empty() || !self.members.is_empty() {
            return Err(Error::Invalid);
        }
        Ok(Card::Contact {
            uid: self.uid,
            name,
            emails: self.emails,
        })
    }
}

fn property(line: &str) -> Option<(&str, &str)> {
    let mut quoted = false;
    for (index, byte) in line.bytes().enumerate() {
        match byte {
            b'"' => quoted = !quoted,
            b':' if !quoted => return Some((&line[..index], &line[index + 1..])),
            _ => {}
        }
    }
    None
}

fn uid(value: &str) -> String {
    let value = value.trim();
    let raw = value.strip_prefix("urn:uuid:").unwrap_or(value);
    uuid::Uuid::parse_str(raw).map_or_else(|_| value.to_owned(), |uuid| uuid.to_string())
}

fn prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())
        .filter(|part| part.eq_ignore_ascii_case(prefix))?;
    value.get(prefix.len()..)
}

fn mailbox(value: &str) -> Result<String, Error> {
    let value = value.trim();
    let value = prefix(value, "mailto:").unwrap_or(value);
    let (name, host) = value.split_once('@').ok_or(Error::Invalid)?;
    if name.is_empty()
        || host.is_empty()
        || host.contains('@')
        || value
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '<' | '>'))
    {
        return Err(Error::Invalid);
    }
    Ok(value.to_owned())
}

fn member(value: &str) -> Result<Member, Error> {
    if let Some(raw) = prefix(value, "urn:uuid:") {
        return uuid::Uuid::parse_str(raw)
            .map(|uuid| Member::Uid(uuid.to_string()))
            .map_err(|_| Error::Invalid);
    }
    if prefix(value, "mailto:").is_some() {
        return mailbox(value).map(Member::Mailbox);
    }
    Err(Error::Invalid)
}

fn unescape(value: &str) -> Result<String, Error> {
    let mut output = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        output.push(if ch == '\\' {
            match chars.next() {
                Some('n' | 'N') => '\n',
                Some(ch @ ('\\' | ';' | ',')) => ch,
                _ => return Err(Error::Invalid),
            }
        } else {
            ch
        });
    }
    Ok(output)
}

pub fn write_card(output: &mut impl Write, card: &Card) -> Result<(), Error> {
    let (uid, name) = match card {
        Card::Contact { uid, name, .. } | Card::Group { uid, name, .. } => (uid, name),
    };
    let mut record = Vec::new();
    record.extend_from_slice(b"BEGIN:VCARD\r\nVERSION:4.0\r\n");
    line(&mut record, "FN:", name)?;
    if let Some(uid) = uid {
        line(&mut record, "UID:", uid)?;
    }
    match card {
        Card::Contact { emails, .. } => {
            for mail in emails {
                line(&mut record, "EMAIL:", mail)?;
            }
        }
        Card::Group { members, .. } => {
            record.extend_from_slice(b"KIND:group\r\n");
            for item in members {
                let (prefix, value) = match item {
                    Member::Uid(id) => ("MEMBER:urn:uuid:", id),
                    Member::Mailbox(mail) => ("MEMBER:mailto:", mail),
                };
                line(&mut record, prefix, value)?;
            }
        }
    }
    record.extend_from_slice(b"END:VCARD\r\n");
    if record.len() > MAX_CARD {
        return Err(Error::Limit);
    }
    output.write_all(&record)?;
    Ok(())
}

fn line(output: &mut Vec<u8>, prefix: &str, value: &str) -> Result<(), Error> {
    output.extend_from_slice(prefix.as_bytes());
    let mut width = prefix.len();
    for ch in value.chars() {
        let mut utf8 = [0u8; 4];
        let escaped = match ch {
            '\n' => "\\n",
            '\\' => "\\\\",
            ';' => "\\;",
            ',' => "\\,",
            ch if ch.is_control() => return Err(Error::Invalid),
            ch => ch.encode_utf8(&mut utf8),
        };
        if width + escaped.len() > 75 {
            output.extend_from_slice(b"\r\n ");
            width = 1;
        }
        output.extend_from_slice(escaped.as_bytes());
        width += escaped.len();
        if output.len() > MAX_CARD {
            return Err(Error::Limit);
        }
    }
    output.extend_from_slice(b"\r\n");
    Ok(())
}

#[cfg(test)]
mod tests;
