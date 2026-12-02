//! Bounded streaming mboxrd framing. RFC 5322 payload bytes retain their line endings.

use std::io::{self, BufRead, Write};

pub const MAX_MESSAGE: usize = 32 * 1024 * 1024;
pub const MAX_ARCHIVE: u64 = 2 * 1024 * 1024 * 1024;
const SEPARATOR: &[u8] = b"From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("could not read or write mbox")]
    Io(#[from] io::Error),
    #[error("invalid mbox separator or empty message")]
    Framing,
    #[error("mbox exceeds its size limit")]
    Limit,
}

/// The caller owns archive storage. At most one bounded MIME record is returned per call.
pub struct Reader<R> {
    input: R,
    line: Vec<u8>,
    consumed: u64,
    started: bool,
    done: bool,
}

impl<R: BufRead> Reader<R> {
    #[must_use]
    pub fn new(input: R) -> Self {
        Self {
            input,
            line: Vec::new(),
            consumed: 0,
            started: false,
            done: false,
        }
    }

    pub fn next_message(&mut self) -> Result<Option<Vec<u8>>, Error> {
        if self.done {
            return Ok(None);
        }
        if !self.started {
            if !self.read_line()? || !is_separator(&self.line) {
                return Err(Error::Framing);
            }
            self.started = true;
        }
        let mut record = Vec::new();
        let mut blank = None;
        loop {
            let present = self.read_line()?;
            if !present || self.line.starts_with(b"From ") {
                if present && !is_separator(&self.line) {
                    return Err(Error::Framing);
                }
                self.done = !present;
                return if record.is_empty() {
                    Err(Error::Framing)
                } else {
                    Ok(Some(record))
                };
            }
            if let Some(previous) = blank.take() {
                push(&mut record, previous)?;
            }
            match self.line.as_slice() {
                b"\n" => blank = Some(b"\n".as_slice()),
                b"\r\n" => blank = Some(b"\r\n".as_slice()),
                line if line.starts_with(b">") && needs_quote(line) => {
                    push(&mut record, &line[1..])?
                }
                line => push(&mut record, line)?,
            }
        }
    }

    fn read_line(&mut self) -> Result<bool, Error> {
        self.line.clear();
        loop {
            let chunk = self.input.fill_buf()?;
            if chunk.is_empty() {
                return Ok(!self.line.is_empty());
            }
            let end = chunk.iter().position(|byte| *byte == b'\n');
            let take = end.map_or(chunk.len(), |index| index + 1);
            self.consumed += take as u64;
            if self.consumed > MAX_ARCHIVE || take > MAX_MESSAGE + 1 - self.line.len() {
                return Err(Error::Limit);
            }
            self.line.extend_from_slice(&chunk[..take]);
            self.input.consume(take);
            if end.is_some() {
                return Ok(true);
            }
        }
    }
}

fn push(record: &mut Vec<u8>, bytes: &[u8]) -> Result<(), Error> {
    if bytes.len() > MAX_MESSAGE - record.len() {
        return Err(Error::Limit);
    }
    record.extend_from_slice(bytes);
    Ok(())
}

fn is_separator(line: &[u8]) -> bool {
    let Some(envelope) = line.strip_prefix(b"From ") else {
        return false;
    };
    if line.len() > 512 || !envelope.ends_with(b"\n") {
        return false;
    }
    let mut fields = envelope
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
    let Some(sender) = fields.next() else {
        return false;
    };
    let Some(day) = fields.next() else {
        return false;
    };
    let Some(month) = fields.next() else {
        return false;
    };
    !sender.iter().any(|byte| byte.is_ascii_control())
        && matches!(
            day,
            b"Mon" | b"Tue" | b"Wed" | b"Thu" | b"Fri" | b"Sat" | b"Sun"
        )
        && matches!(
            month,
            b"Jan"
                | b"Feb"
                | b"Mar"
                | b"Apr"
                | b"May"
                | b"Jun"
                | b"Jul"
                | b"Aug"
                | b"Sep"
                | b"Oct"
                | b"Nov"
                | b"Dec"
        )
        && fields
            .next()
            .is_some_and(|value| value.len() <= 2 && value.iter().all(u8::is_ascii_digit))
        && fields.next().is_some_and(|time| {
            time.len() == 8
                && time[2] == b':'
                && time[5] == b':'
                && time
                    .iter()
                    .all(|byte| byte.is_ascii_digit() || *byte == b':')
        })
        && fields.any(|year| year.len() == 4 && year.iter().all(u8::is_ascii_digit))
}

fn needs_quote(line: &[u8]) -> bool {
    let offset = line.iter().take_while(|byte| **byte == b'>').count();
    line[offset..].starts_with(b"From ")
}

/// Writes one record in standard mboxrd form. A unterminated MIME line is
/// completed with LF because the next envelope must start on its own line.
pub fn write_message(output: &mut impl Write, message: &[u8]) -> Result<(), Error> {
    if message.is_empty() {
        return Err(Error::Framing);
    }
    if message.len() > MAX_MESSAGE {
        return Err(Error::Limit);
    }
    output.write_all(SEPARATOR)?;
    for line in message.split_inclusive(|byte| *byte == b'\n') {
        if needs_quote(line) {
            output.write_all(b">")?;
        }
        output.write_all(line)?;
    }
    if !message.ends_with(b"\n") {
        output.write_all(b"\n")?;
    }
    output.write_all(if message.ends_with(b"\r\n") {
        b"\r\n"
    } else {
        b"\n"
    })?;
    Ok(())
}

#[cfg(test)]
mod tests;
